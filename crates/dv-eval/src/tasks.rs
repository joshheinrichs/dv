//! Lazy, memoised, parallel, cached evaluation (docs/design.md).
//!
//! A [`LazySet`] is `lazy_attrs(fn, args)`; each attribute is a [`Task`] computing
//! `fn(name, args)` in a fresh heap, at most once per run. Forcing a task that has not started
//! runs it on the forcing thread; one that runs elsewhere is waited for; a group is first handed
//! to the pool so its members run in parallel.
//!
//! While a task runs, what it reads is recorded in its frame's [`Trace`]. With a cache, a task's
//! stored result is reused when every input of its trace still holds, checked in order; inputs
//! that are other tasks compare by result fingerprint, so a dependency that re-evaluates to the
//! same value does not invalidate its dependents.

use crate::cache::{CtxJ, Entry};
use crate::context::Key;
use crate::data::{Data, Func, Mode};
use crate::engine::{Engine, Loader};
use crate::globals::{list_dir, list_dir_having};
use crate::trace::{Input, Trace, dir_hash, file_hash, tree_hash};
use dv_store::StorePath;
use starlark::environment::{FrozenModule, Module};
use starlark::eval::Evaluator;
use starlark::values::{FrozenValue, OwnedFrozenValue};
use std::cell::RefCell;
use rustc_hash::FxHashMap as HashMap;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::{self, ThreadId};

pub struct LazySet {
    /// fingerprint of (function, args): equal sets are one set
    pub id: Arc<str>,
    pub func: Arc<Func>,
    pub args: Data,
    /// `args` as a value, made once: what each task is called with
    frozen_args: std::sync::OnceLock<Result<OwnedFrozenValue, String>>,
    tasks: Mutex<HashMap<String, Arc<Task>>>,
    engine: Weak<Engine>,
}

/// A task's value and the fingerprint dependents compare.
pub struct Done {
    value: OwnedFrozenValue,
    fingerprint: Arc<str>,
    /// what the task added to the registry, to take back if nothing else can mention it
    pub(crate) keys: Box<[Key]>,
    /// results `value` points into, if it is not data
    _uses: Vec<Arc<Done>>,
}

/// What a task made. The memory is that of whoever holds it: the task itself may drop it.
type TaskResult = Result<Arc<Done>, Arc<str>>;

enum State {
    /// not evaluated yet, or its result was dropped
    New,
    Queued,
    Running(ThreadId),
    Done {
        result: TaskResult,
        /// another evaluation has seen the result: what that made may mention what this one did
        asked: bool,
        /// used since the last sweep
        used: bool,
    },
}

pub struct Task {
    pub set: Arc<LazySet>,
    pub name: Arc<str>,
    state: Mutex<State>,
    done: Condvar,
    /// to be read by whoever started it, who says when it was: not dropped until then
    wanted: AtomicBool,
}

impl LazySet {
    pub fn task(self: &Arc<Self>, name: &str) -> Arc<Task> {
        let mut tasks = self.tasks.lock().unwrap();
        if let Some(t) = tasks.get(name) {
            return t.clone();
        }
        let t = Arc::new(Task { set: self.clone(), name: name.into(), state: Mutex::new(State::New), done: Condvar::new(), wanted: false.into() });
        tasks.insert(name.to_string(), t.clone());
        t
    }

    /// Forget the tasks that only the set knows: named but never evaluated, or their results
    /// dropped. One that is named again starts anew.
    pub(crate) fn forget_tasks(&self) {
        self.tasks.lock().unwrap().retain(|_, t| Arc::strong_count(t) > 1);
    }
}

impl Task {
    pub fn id(&self) -> String {
        format!("{}/{}", self.set.id, self.name)
    }

    /// `pkgs.zlib`: the set function's name, then the attribute.
    pub fn display(&self) -> String {
        format!("{}.{}", self.set.func.name, self.name)
    }

    fn engine(&self) -> Arc<Engine> {
        self.set.engine.upgrade().expect("engine alive while its tasks run")
    }

    /// The value, computing it here if nobody has started. Recorded as an input of the evaluation
    /// that asked, which holds the result until it ends: the value is good until then.
    pub fn force(self: &Arc<Self>) -> Result<FrozenValue, Arc<str>> {
        // SAFETY: the frame, or `pinned`, holds the result
        let value = |d: &Done| unsafe { d.value.unchecked_frozen_value() };
        // a package reads the same dependency many times: looked up and recorded once
        if let Some(v) = STACK.with(|s| s.borrow().last()?.results.get(&self.address()).map(|(_, d)| value(d))) {
            return Ok(v);
        }
        // `None`: outside any evaluation
        let recorded = STACK.with(|s| s.borrow().last().map(|f| f.trace.is_some()));
        let d = self.result(recorded != Some(false))?;
        let v = value(&d);
        if recorded == Some(true) {
            // a later run checks this input before anything has made the set: it is found by id
            self.engine().persist_set(&self.set);
            record(Input::Task { set: self.set.id.clone(), name: self.name.clone(), fingerprint: d.fingerprint.clone() });
        }
        STACK.with(|s| match s.borrow_mut().last_mut() {
            Some(f) => drop(f.results.insert(self.address(), (self.clone(), d))),
            None => self.engine().pinned.lock().unwrap().push(d),
        });
        Ok(v)
    }

    fn address(self: &Arc<Self>) -> usize {
        Arc::as_ptr(self) as usize
    }

    /// The result, computing it here if nobody has started. `asks`: another evaluation will see it.
    fn result(self: &Arc<Self>, asks: bool) -> TaskResult {
        let me = thread::current().id();
        let engine = loop {
            let mut st = self.state.lock().unwrap();
            match &mut *st {
                State::Done { result, asked, used } => {
                    *asked |= asks;
                    *used = true;
                    return result.clone();
                }
                State::New | State::Queued => {
                    *st = State::Running(me);
                    break self.engine();
                }
                State::Running(t) if *t == me => return Err(cycle_error(self)),
                State::Running(t) => {
                    // no state lock held while the cycle check looks at other tasks
                    let owner = *t;
                    drop(st);
                    let engine = self.engine();
                    engine.waits.begin(me, self, owner)?;
                    let mut st = self.state.lock().unwrap();
                    while matches!(*st, State::Running(_)) {
                        st = self.done.wait(st).unwrap();
                    }
                    drop(st);
                    engine.waits.end(me);
                }
            }
        };
        let result = self.compute(&engine).map(Arc::new);
        *self.state.lock().unwrap() = State::Done { result: result.clone(), asked: asks, used: true };
        self.done.notify_all();
        engine.finished(self);
        result
    }

    /// The result has been read by whoever `start`ed the task.
    pub fn read(&self) {
        self.wanted.store(false, Ordering::Relaxed);
    }

    /// Take the result, if no other evaluation has seen it. Then nothing that is left can mention
    /// what the task made: its `keys` are to be forgotten.
    pub(crate) fn take_unasked(&self) -> Option<Arc<Done>> {
        self.take_result(|asked, _| !asked)
    }

    /// Take a result others have seen, if it has not been used since the last sweep.
    pub(crate) fn take_unused(&self) -> Option<Arc<Done>> {
        self.take_result(|_, used| !std::mem::take(used))
    }

    /// Take the result, if there is one, nobody is still to read it, and `when(asked, used)`. If
    /// it is needed after all it is made again.
    fn take_result(&self, when: impl FnOnce(bool, &mut bool) -> bool) -> Option<Arc<Done>> {
        let mut st = self.state.lock().unwrap();
        let State::Done { result: Ok(d), asked, used } = &mut *st else { return None };
        if self.wanted.load(Ordering::Relaxed) || !when(*asked, used) {
            return None;
        }
        let d = d.clone();
        *st = State::New;
        Some(d)
    }

    fn running_on(&self) -> Option<ThreadId> {
        match &*self.state.lock().unwrap() {
            State::Running(t) => Some(*t),
            _ => None,
        }
    }

    fn compute(self: &Arc<Self>, engine: &Arc<Engine>) -> Result<Done, Arc<str>> {
        let p = crate::prof::span(crate::prof::Phase::Validate);
        let valid = engine.cache.as_ref().and_then(|c| c.get_entry(&self.set.id, &self.name, engine)).filter(|e| self.still_valid(engine, e));
        drop(p);
        if let Some(entry) = valid {
            let _p = crate::prof::span(crate::prof::Phase::Restore);
            match self.restore(engine, &entry) {
                Ok(d) => {
                    engine.stats.cached.fetch_add(1, Ordering::Relaxed);
                    return Ok(d);
                }
                Err(e) => log::debug!("{}: cache entry unusable: {e:#}", self.display()),
            }
        }
        engine.stats.evaluated.fetch_add(1, Ordering::Relaxed);
        self.run(engine)
    }

    /// Every input of `entry`'s trace, in order, still as recorded.
    fn still_valid(&self, engine: &Arc<Engine>, entry: &Entry) -> bool {
        entry.trace.inputs.iter().all(|i| {
            let ok = input_holds(engine, i);
            if !ok {
                log::debug!("{}: changed: {i:?}", self.display());
            }
            ok
        })
    }

    fn restore(&self, engine: &Arc<Engine>, entry: &Entry) -> anyhow::Result<Done> {
        let keys = engine.replay(&entry.ctx)?;
        for d in &entry.trace.drvs {
            engine.ensure_drv(d)?;
        }
        for (sp, path, kept) in &entry.trace.sources {
            let kept = kept.as_ref().map(|k| k.iter().cloned().collect());
            engine.register_source(StorePath::parse(sp)?, crate::engine::Source { path: path.clone(), kept });
        }
        let mut sets = vec![];
        entry.result.sets(&mut sets);
        Ok(Done {
            value: entry.result.freeze(engine)?,
            fingerprint: entry.fingerprint.as_str().into(),
            keys: if sets.is_empty() { keys.into() } else { Box::default() },
            _uses: vec![],
        })
    }

    fn run(self: &Arc<Self>, engine: &Arc<Engine>) -> Result<Done, Arc<str>> {
        STACK.with(|s| s.borrow_mut().push(Frame::new(Some(self.clone()), Some(Trace::default()))));
        let p = crate::prof::span(crate::prof::Phase::Task);
        let r = self.call(engine);
        drop(p);
        let _p = crate::prof::span(crate::prof::Phase::Result);
        let mut frame = STACK.with(|s| s.borrow_mut().pop()).expect("frame");
        let failed = |e: anyhow::Error| Arc::from(format!("while evaluating {}:\n{e:#}", self.display()));
        let returned = match (r, frame.pending.take()) {
            (_, Some(e)) | (Err(e), None) => return Err(failed(e)),
            (Ok(v), None) => v,
        };
        let trace = frame.trace.take().unwrap_or_default();
        let keys = frame.keys.take().unwrap_or_default().into();
        let data = match returned {
            Returned::Data(d) => d,
            // its dependents can never be validated: a fingerprint nothing will match. It may
            // point into the modules the task held, which stay loaded, and the results it used
            Returned::Other(value, e) => {
                log::debug!("{}: result not cacheable: {e:#}", self.display());
                let fingerprint = format!("uncacheable:{:?}:{}", std::time::SystemTime::now(), self.id()).into();
                return Ok(Done { value, fingerprint, keys, _uses: frame.uses() });
            }
        };
        let value = data.freeze(engine).map_err(failed)?;
        let fingerprint = data.fingerprint(Mode::Content(engine));
        // `data` still holds the functions `value` points to
        engine.release(frame.modules);
        if let Some(cache) = &engine.cache {
            engine.persist_sets(&data);
            let entry = Entry { display: self.display(), fingerprint: fingerprint.clone(), ctx: engine.contexts_of(&data), result: data, trace };
            cache.put_entry(&self.set.id, &self.name, &entry);
        }
        Ok(Done { value, fingerprint: fingerprint.into(), keys, _uses: vec![] })
    }

    fn call(&self, engine: &Arc<Engine>) -> anyhow::Result<Returned> {
        let set = &self.set;
        let f = set.func.value(engine)?;
        // the code that runs: the function's module, and any function among the arguments
        let mut funcs = vec![set.func.clone()];
        set.args.funcs(&mut funcs);
        for f in funcs {
            engine.load(&f.module)?;
            record(Input::Module { path: f.module.clone(), closure: engine.closure(&f.module).unwrap_or_default() });
        }
        let loader = Loader { engine: engine.clone(), dir: set.func.module.parent().unwrap().to_path_buf() };
        let ctx = engine.ctx();
        Module::with_temp_heap(|module| {
            let not_data = {
                let mut eval = Evaluator::new(&module);
                eval.set_loader(&loader);
                eval.extra = Some(&ctx);
                let heap = module.heap();
                let args = [heap.alloc(&*self.name), {
                    let a = set.args_value(engine)?;
                    module.frozen_heap().add_reference(a.owner());
                    // SAFETY: the module holds a reference to the args' heap
                    unsafe { a.unchecked_frozen_value() }.to_value()
                }];
                if let Some(mode) = &*crate::prof::STARLARK {
                    eval.enable_profile(mode)?;
                }
                let v = eval.eval_function(f.to_value(), &args, &[]).map_err(|e| e.into_anyhow())?;
                if crate::prof::STARLARK.is_some() {
                    crate::prof::add_starlark(eval.gen_profile().map_err(|e| e.into_anyhow())?);
                }
                match Data::from_value(v, &|f| engine.func(f, None)) {
                    Ok(d) => return Ok(Returned::Data(d)),
                    Err(e) => {
                        module.set_extra_value(v);
                        e
                    }
                }
            };
            let frozen = module.freeze().map_err(|e| anyhow::anyhow!("{e:?}"))?;
            Ok(Returned::Other(frozen.owned_extra_value().expect("just set"), not_data))
        })
    }
}

/// What a task's function returned: data, or a value that is not (a lambda, say) and why.
enum Returned {
    Data(Data),
    Other(OwnedFrozenValue, anyhow::Error),
}

/// What a thread is evaluating: a task, a module (`task: None`), or a cache check
/// (`trace: None`); and the first error a lazy value hit where Starlark could not take it
/// (`get_attr`, `str`).
struct Frame {
    task: Option<Arc<Task>>,
    pending: Option<anyhow::Error>,
    trace: Option<Trace>,
    /// the modules a task loaded for itself
    modules: Vec<(PathBuf, FrozenModule)>,
    /// the results it forced, and their tasks, by the address of the task
    results: HashMap<usize, (Arc<Task>, Arc<Done>)>,
    /// what it added to the registry; `None` once it made a lazy set, which may mention that
    keys: Option<Vec<Key>>,
}

impl Frame {
    fn new(task: Option<Arc<Task>>, trace: Option<Trace>) -> Frame {
        Frame { task, pending: None, trace, modules: vec![], results: HashMap::default(), keys: Some(vec![]) }
    }

    /// What a value made in it may point into.
    fn uses(self) -> Vec<Arc<Done>> {
        self.results.into_values().map(|(_, d)| d).collect()
    }
}

thread_local! {
    static STACK: RefCell<Vec<Frame>> = const { RefCell::new(Vec::new()) };
}

/// Run `f` as a module frame: collects pending errors, and returns what the module read, and the
/// results it may point into.
pub fn with_frame<T>(f: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<(T, Trace, Vec<Arc<Done>>)> {
    in_frame(Some(Trace::default()), f).map(|(v, mut frame)| (v, frame.trace.take().unwrap_or_default(), frame.uses()))
}

/// Run `f`, which reads results only to show them: they are held while it runs, and it counts as
/// no evaluation that has seen them.
pub fn reading<T>(f: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
    in_frame(None, f).map(|(v, _)| v)
}

fn in_frame<T>(trace: Option<Trace>, f: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<(T, Frame)> {
    STACK.with(|s| s.borrow_mut().push(Frame::new(None, trace)));
    let r = f();
    let mut frame = STACK.with(|s| s.borrow_mut().pop()).expect("frame");
    match frame.pending.take() {
        Some(e) => Err(e),
        None => r.map(|v| (v, frame)),
    }
}

/// Whether a task's own code is running, not a module's top level.
pub(crate) fn in_task() -> bool {
    STACK.with(|s| s.borrow().last().is_some_and(|f| f.task.is_some()))
}

/// The module at `path`, if the running task holds it.
pub(crate) fn held(path: &Path) -> Option<FrozenModule> {
    STACK.with(|s| s.borrow().last()?.modules.iter().find(|(p, _)| p == path).map(|(_, m)| m.clone()))
}

pub(crate) fn hold(path: &Path, m: &FrozenModule) {
    if in_task() {
        STACK.with(|s| s.borrow_mut().last_mut().expect("a task").modules.push((path.to_path_buf(), m.clone())));
    }
}

/// Record an error the running Starlark code cannot be given; its frame fails with it.
pub fn record_pending(e: anyhow::Error) {
    STACK.with(|s| {
        if let Some(f) = s.borrow_mut().last_mut()
            && f.pending.is_none()
        {
            f.pending = Some(e);
        }
    });
}

fn with_top(f: impl FnOnce(&mut Frame)) {
    STACK.with(|s| {
        s.borrow_mut().last_mut().map(f);
    });
}

fn with_trace(f: impl FnOnce(&mut Trace)) {
    with_top(|top| {
        top.trace.as_mut().map(f);
    });
}

/// Record an input of the running task or module.
pub fn record(i: Input) {
    with_trace(|t| t.push(i));
}

pub fn record_drv(p: &StorePath) {
    with_trace(|t| t.drvs.push(p.clone()));
}

/// What is running added `keys` to the registry.
pub fn record_keys(keys: &[Key]) {
    with_top(|f| f.keys.iter_mut().for_each(|k| k.extend_from_slice(keys)));
}

pub fn record_source(p: &StorePath, path: &std::path::Path, kept: Option<Vec<PathBuf>>) {
    with_trace(|t| t.sources.push((p.to_string(), path.to_path_buf(), kept)));
}

fn cycle_error(t: &Task) -> Arc<str> {
    let chain: Vec<String> = STACK.with(|s| s.borrow().iter().filter_map(|f| f.task.as_ref().map(|t| t.display())).collect());
    Arc::from(format!("infinite recursion: {} -> {}", chain.join(" -> "), t.display()))
}

/// Which task each blocked thread waits for, to find cycles that span threads.
#[derive(Default)]
pub struct Waits(Mutex<HashMap<ThreadId, Arc<Task>>>);

impl Waits {
    fn begin(&self, me: ThreadId, task: &Arc<Task>, owner: ThreadId) -> Result<(), Arc<str>> {
        let mut w = self.0.lock().unwrap();
        let mut path = vec![task.display()];
        let mut t = owner;
        loop {
            if t == me {
                return Err(Arc::from(format!("infinite recursion between threads: {}", path.join(" -> "))));
            }
            let Some(next) = w.get(&t) else { break };
            path.push(next.display());
            match next.running_on() {
                Some(o) => t = o,
                None => break,
            }
        }
        w.insert(me, task.clone());
        Ok(())
    }

    fn end(&self, me: ThreadId) {
        self.0.lock().unwrap().remove(&me);
    }
}

/// Threads that take queued tasks. A task forced before a worker takes it runs on the forcer.
#[derive(Default)]
pub struct Pool {
    queue: Mutex<VecDeque<Arc<Task>>>,
    ready: Condvar,
    shutdown: AtomicBool,
}

pub const STACK_SIZE: usize = 256 << 20;

impl Pool {
    pub fn start(self: &Arc<Self>, jobs: usize) {
        for i in 0..jobs {
            let pool = self.clone();
            thread::Builder::new()
                .name(format!("dv-{i}"))
                .stack_size(STACK_SIZE)
                .spawn(move || pool.work())
                .expect("spawn worker");
        }
    }

    pub fn stop(&self) {
        self.shutdown.store(true, Ordering::Relaxed);
        self.ready.notify_all();
    }

    fn work(&self) {
        loop {
            let task = {
                let mut q = self.queue.lock().unwrap();
                loop {
                    if self.shutdown.load(Ordering::Relaxed) {
                        return;
                    }
                    if let Some(t) = q.pop_front() {
                        break t;
                    }
                    q = self.ready.wait(q).unwrap();
                }
            };
            if matches!(*task.state.lock().unwrap(), State::Queued) {
                let _ = task.result(false);
            }
        }
    }
}

/// Give the pool those of `tasks` that nobody has started.
fn queue<'t>(engine: &Engine, tasks: impl IntoIterator<Item = &'t Arc<Task>>) {
    let new = |t: &&Arc<Task>| {
        let mut st = t.state.lock().unwrap();
        let new = matches!(*st, State::New);
        if new {
            *st = State::Queued;
        }
        new
    };
    let new: Vec<Arc<Task>> = tasks.into_iter().filter(new).cloned().collect();
    let n = new.len();
    if n > 0 {
        engine.pool.queue.lock().unwrap().extend(new);
    }
    for _ in 0..n.min(engine.jobs) {
        engine.pool.ready.notify_one();
    }
}

/// Force all of `tasks`, in parallel where the pool has threads free.
pub fn force_all(engine: &Engine, tasks: &[Arc<Task>]) -> Vec<Result<FrozenValue, Arc<str>>> {
    let held = |t: &&Arc<Task>| STACK.with(|s| s.borrow().last().is_some_and(|f| f.results.contains_key(&t.address())));
    queue(engine, tasks.iter().skip(1).filter(|t| !held(t)));
    tasks.iter().map(|t| t.force()).collect()
}

/// Begin evaluating `tasks` on the pool. Each result is kept until it is [`Task::read`].
pub fn start<'t>(engine: &Engine, tasks: impl IntoIterator<Item = &'t Arc<Task>>) {
    queue(engine, tasks.into_iter().inspect(|t| t.wanted.store(true, Ordering::Relaxed)));
}

impl Engine {
    /// The set `lazy_attrs(func, args)` denotes, shared with every equal call.
    pub fn lazy_set(self: &Arc<Self>, func: Arc<Func>, args: Data) -> Arc<LazySet> {
        let mut canon = String::new();
        Data::Func(func.clone()).write_canonical(&mut canon, Mode::Identity);
        args.write_canonical(&mut canon, Mode::Identity);
        let id: Arc<str> = dv_store::Hash::sha256(canon).to_nix32().into();
        let mut sets = self.lazy_sets.lock().unwrap();
        let new = || {
            // the set stays, and its arguments may mention what the running task made
            with_top(|f| f.keys = None);
            Arc::new(LazySet { id: id.clone(), func, args, frozen_args: Default::default(), tasks: Mutex::default(), engine: Arc::downgrade(self) })
        };
        sets.entry(id.clone()).or_insert_with(new).clone()
    }

    /// A set by id: made this run, or described in the cache.
    pub fn set_by_id(self: &Arc<Self>, id: &str) -> anyhow::Result<Arc<LazySet>> {
        if let Some(s) = self.lazy_sets.lock().unwrap().get(id) {
            return Ok(s.clone());
        }
        let desc = self.cache.as_ref().and_then(|c| c.get_set(id, self)).ok_or_else(|| anyhow::anyhow!("unknown lazy set {id}"))?;
        self.replay(&desc.ctx)?;
        let set = self.lazy_set(Arc::new(Func::new(desc.module, desc.func)), desc.args);
        anyhow::ensure!(&*set.id == id, "lazy set {id} is now {}", set.id);
        Ok(set)
    }

    /// Describe `set` in the cache (once), so that cached results can refer to it by id.
    pub fn persist_set(&self, set: &LazySet) {
        let Some(cache) = &self.cache else { return };
        {
            let mut p = self.persisted.lock().unwrap();
            if p.contains(&set.id) {
                return;
            }
            p.insert(set.id.clone());
        }
        self.persist_sets(&set.args);
        cache.put_set(
            &set.id,
            &crate::cache::SetDesc {
                module: set.func.module.clone(),
                func: set.func.name.clone(),
                args: set.args.clone(),
                ctx: self.contexts_of(&set.args),
            },
        );
    }

    /// Describe every set `data` refers to.
    pub fn persist_sets(&self, data: &Data) {
        let mut sets = vec![];
        data.sets(&mut sets);
        for s in sets {
            self.persist_set(&s);
        }
    }

    /// The registry entries `data`'s strings mention, to register again when it is loaded.
    pub fn contexts_of(&self, data: &Data) -> Vec<(String, CtxJ)> {
        let mut strings = vec![];
        data.strings(&mut strings);
        let mut out = vec![];
        for s in strings {
            self.registry.entries_in(s, &mut out);
        }
        let mut drvs = vec![];
        data.drvs(&mut drvs);
        for d in drvs {
            self.registry.entries_in(&d.drv_path.to_string(), &mut out);
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out.dedup_by(|a, b| a.0 == b.0);
        out.into_iter().map(|(k, c)| (k, CtxJ::from(&c))).collect()
    }
}

/// Whether what an evaluation read is still so. Tasks it names are forced (from the cache, if
/// they hold), without becoming inputs of whoever is running here.
pub(crate) fn input_holds(engine: &Arc<Engine>, i: &Input) -> bool {
    STACK.with(|s| s.borrow_mut().push(Frame::new(None, None)));
    let ok = match i {
        Input::Module { path, closure } => engine.module_closure(path).as_ref() == Some(closure),
        Input::File { path, hash } => file_hash(path) == *hash,
        Input::Exists { path, exists } => std::fs::symlink_metadata(path).is_ok() == *exists,
        Input::Dir { path, having: None, hash } => list_dir(path).is_ok_and(|l| dir_hash(&l) == *hash),
        Input::Dir { path, having: Some(file), hash } => list_dir_having(path, file, engine.jobs).is_ok_and(|l| dir_hash(&l) == *hash),
        Input::Tree { path, decisions, nar } => tree_hash(path, decisions.as_ref()).as_ref() == Some(nar),
        Input::StorePath { path } => std::path::Path::new(path).exists(),
        Input::Task { set, name, fingerprint } => engine.set_by_id(set).is_ok_and(|s| match s.task(name).result(true) {
            Ok(d) => d.fingerprint == *fingerprint,
            Err(e) => {
                log::debug!("{name} failed: {e}");
                false
            }
        }),
    };
    STACK.with(|s| s.borrow_mut().pop());
    ok
}

impl LazySet {
    /// The args as a frozen value, shared by every task of the set. `lazy_attrs` called with it
    /// again finds this set by identity.
    fn args_value(self: &Arc<Self>, engine: &Arc<Engine>) -> anyhow::Result<&OwnedFrozenValue> {
        let r = self.frozen_args.get_or_init(|| {
            let v = self.args.freeze(engine).map_err(|e| format!("{e:#}"))?;
            if let Ok(f) = self.func.value(engine) {
                // SAFETY: the set holds the args' heap, and sets live as long as the engine
                let a = unsafe { v.unchecked_frozen_value() };
                let key = (f.to_value().identity(), a.to_value().identity());
                engine.sets_by_value.write().unwrap().insert(key, self.clone());
            }
            Ok(v)
        });
        r.as_ref().map_err(|e| anyhow::anyhow!("{e}"))
    }
}
