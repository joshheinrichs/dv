use std::io::Write;
use clap::{Parser, Subcommand};
use dv_eval::Engine;
use dv_eval::engine::Root;
use dv_eval::tasks::{STACK_SIZE, Task, reading, start};
use anyhow::Context;
use dv_eval::values::{Drv, LazyAttrs, Ref};
use starlark::environment::Module;
use starlark::values::{Value, ValueLike};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

#[derive(Parser)]
#[command(about = "Nix derivations from Starlark")]
struct Cli {
    /// evaluation threads (default: one per CPU)
    #[arg(short, long, global = true)]
    jobs: Option<usize>,
    /// where results are cached between runs (default: $XDG_CACHE_HOME/dv)
    #[arg(long, global = true)]
    cache: Option<PathBuf>,
    /// evaluate everything again, and cache nothing
    #[arg(long, global = true)]
    no_cache: bool,
    /// print how many tasks were evaluated and how many came from the cache
    #[arg(long, global = true)]
    stats: bool,
    /// above this much memory, drop results that can be evaluated again (K, M, G or T; 0: never)
    #[arg(long, global = true, default_value = if cfg!(target_os = "linux") { "4G" } else { "0" }, value_parser = bytes)]
    max_memory: usize,
    #[command(subcommand)]
    cmd: Cmd,
}

/// `512M`, `4G`, or `0`.
fn bytes(s: &str) -> Result<usize, String> {
    let shift = |c| "KMGT".find(c).map(|i| 10 * (i + 1));
    let (n, shift) = match s.char_indices().last().and_then(|(i, c)| Some((&s[..i], shift(c)?))) {
        Some(x) => x,
        None if s == "0" => return Ok(0),
        None => return Err("a number and K, M, G or T, as in 4G".into()),
    };
    let n: usize = n.parse().map_err(|e| format!("{e}"))?;
    n.checked_mul(1 << shift).ok_or("too much".into())
}

#[derive(Subcommand)]
enum Cmd {
    /// Evaluate FILE and print the .drv path of each -A attribute (a dotted path into its globals)
    Instantiate {
        file: PathBuf,
        #[arg(short = 'A', long = "attr")]
        attrs: Vec<String>,
        /// the directory `//` refers to (default: the file's)
        #[arg(long)]
        root: Option<PathBuf>,
        /// write every .drv the evaluation made into DIR, named as in the store
        #[arg(long)]
        dump: Option<PathBuf>,
    },
}

/// How many attributes are evaluated ahead of the one to print next: enough to keep every thread
/// busy, few enough that their results do not pile up behind a slow one.
const AHEAD: usize = 8192;

/// One `-A`: an attribute, or with `names` those attributes of it (`pkgs.*`).
struct Wanted {
    path: String,
    names: Option<Arc<Vec<String>>>,
}

impl Wanted {
    fn parse(a: &str, root: &Root, engine: &Arc<Engine>) -> anyhow::Result<Wanted> {
        let Some(path) = a.strip_suffix(".*") else {
            return Ok(Wanted { path: a.to_string(), names: None });
        };
        with_attr(root, path, engine, |v| {
            let set = v.downcast_ref::<LazyAttrs>().with_context(|| format!("{path} is not a lazy set"))?;
            let names = set.names.clone().with_context(|| format!("{path} does not list its names"))?;
            Ok(Wanted { path: path.to_string(), names: Some(names) })
        })
    }

    fn len(&self) -> usize {
        self.names.as_ref().map_or(1, |n| n.len())
    }

    fn attrs(&self) -> impl Iterator<Item = String> {
        let attr = |i| match &self.names {
            Some(names) => format!("{}.{}", self.path, names[i]),
            None => self.path.clone(),
        };
        (0..self.len()).map(attr)
    }
}

/// `f` of the value at `path`, a dotted path into the globals of `root`.
fn with_attr<T>(root: &Root, path: &str, engine: &Arc<Engine>, f: impl FnOnce(Value) -> anyhow::Result<T>) -> anyhow::Result<T> {
    let head = path.split('.').next().unwrap();
    reading(|| Module::with_temp_heap(|m| f(select(root.get(head, m.heap(), engine)?, path, m.heap())?)))
}

/// What evaluates `pkgs.a`, and the first step to `pkgs.a.b`, if `pkgs` is a lazy set.
fn task_of(root: &Root, path: &str, engine: &Arc<Engine>) -> Option<Arc<Task>> {
    let mut parts = path.split('.');
    Module::with_temp_heap(|m| {
        let v = root.get(parts.next()?, m.heap(), engine).ok()?.get_attr(parts.next()?, m.heap()).ok()??;
        Some(v.downcast_ref::<Ref>()?.task.clone())
    })
}

/// Follow `a.b.c`, forcing lazy references on the way and at the end.
fn select<'v>(mut v: Value<'v>, path: &str, heap: starlark::values::Heap<'v>) -> anyhow::Result<Value<'v>> {
    let force = |v: Value<'v>| match v.downcast_ref::<Ref>() {
        Some(r) => r.value(),
        None => Ok(v),
    };
    for part in path.split('.').skip(1) {
        v = force(v)?.get_attr_error(part, heap).map_err(|e| e.into_anyhow())?;
    }
    force(v)
}

fn cache_dir(cli: &Cli) -> Option<PathBuf> {
    if cli.no_cache {
        return None;
    }
    cli.cache.clone().or_else(|| {
        let base = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
        Some(base.join("dv"))
    })
}

fn main() -> anyhow::Result<()> {
    init_log();
    let cli = Cli::parse();
    // evaluation recurses through tasks on the stack
    std::thread::Builder::new().stack_size(STACK_SIZE).spawn(move || run(cli))?.join().unwrap()
}

fn run(cli: Cli) -> anyhow::Result<()> {
    let jobs = cli.jobs.unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()));
    let cache = cache_dir(&cli);
    match &cli.cmd {
        Cmd::Instantiate { file, attrs, root, dump } => {
            let file = std::path::absolute(file)?;
            let root = root.as_ref().map(std::path::absolute).transpose()?.unwrap_or_else(|| file.parent().unwrap().to_path_buf());
            if let Some(dir) = dump {
                std::fs::create_dir_all(dir)?;
            }
            let max_memory = (cli.max_memory > 0).then_some(cli.max_memory);
            let engine = Engine::new(root, jobs, cache, dump.clone(), max_memory)?;
            let module = engine.load_root(&file)?;
            let wanted = attrs.iter().map(|a| Wanted::parse(a, &module, &engine)).collect::<anyhow::Result<Vec<_>>>()?;
            // with several attributes each line says which, and one that fails does not stop the rest
            let many = wanted.iter().map(Wanted::len).sum::<usize>() > 1;
            let mut attrs = wanted.iter().flat_map(Wanted::attrs);
            let mut ahead: VecDeque<(String, Option<Arc<Task>>)> = VecDeque::new();
            let mut failed = 0;
            let mut stdout = std::io::BufWriter::with_capacity(1 << 16, std::io::stdout().lock());
            loop {
                if ahead.len() <= AHEAD / 2 {
                    let more: Vec<_> = attrs.by_ref().take(AHEAD - ahead.len()).map(|a| (task_of(&module, &a, &engine), a)).map(|(t, a)| (a, t)).collect();
                    start(&engine, more.iter().filter_map(|(_, t)| t.as_ref()));
                    ahead.extend(more);
                }
                let Some((a, task)) = ahead.pop_front() else { break };
                let r = with_attr(&module, &a, &engine, |v| {
                    Ok(match v.downcast_ref::<Drv>() {
                        Some(d) => d.drv_path.to_string(),
                        None => v.to_string(),
                    })
                });
                match r {
                    Ok(s) if many => writeln!(stdout, "{a}\t{s}")?,
                    Ok(s) => writeln!(stdout, "{s}")?,
                    Err(e) if many => {
                        failed += 1;
                        writeln!(stdout, "{a}\terror")?;
                        eprintln!("error: {a}: {e:#}");
                    }
                    Err(e) => return Err(e),
                }
                if let Some(t) = task {
                    t.read();
                }
            }
            stdout.flush()?;
            engine.dump_cached()?;
            if cli.stats {
                eprintln!(
                    "tasks: {} evaluated, {} from the cache, {} dropped to save memory; {} derivations",
                    engine.stats.evaluated.load(Ordering::Relaxed),
                    engine.stats.cached.load(Ordering::Relaxed),
                    engine.stats.dropped.load(Ordering::Relaxed),
                    engine.registry.count()
                );
            }
            if let Some(r) = dv_eval::prof::report() {
                eprint!("{r}");
            }
            #[cfg(feature = "count-allocs")]
            eprintln!(
                "allocations: {} ({} MB)",
                counting::ALLOCS.load(std::sync::atomic::Ordering::Relaxed),
                counting::BYTES.load(std::sync::atomic::Ordering::Relaxed) >> 20
            );
            dv_eval::prof::write_starlark()?;
            if let Some(c) = &engine.cache {
                c.flush();
            }
            // freeing every module, value and derivation one by one only to exit: the OS does it at once
            std::mem::forget(engine);
            if failed > 0 {
                anyhow::bail!("{failed} of {} attributes failed", wanted.iter().map(Wanted::len).sum::<usize>());
            }
        }
    }
    Ok(())
}

/// `DV_LOG=debug` (or info, trace): the engine's log on stderr.
struct Logger(log::LevelFilter);

impl log::Log for Logger {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= self.0 && m.target().starts_with("dv")
    }

    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            eprintln!("[{}] {}", r.level(), r.args());
        }
    }

    fn flush(&self) {}
}

fn init_log() {
    let Ok(level) = std::env::var("DV_LOG") else { return };
    let level = level.parse().unwrap_or(log::LevelFilter::Debug);
    if log::set_boxed_logger(Box::new(Logger(level))).is_ok() {
        log::set_max_level(level);
    }
}

// glibc's malloc was a fifth of evaluation time: many small, short-lived allocations from
// many threads, which is mimalloc's case
#[cfg(not(feature = "count-allocs"))]
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// mimalloc, counting: `--features count-allocs`
#[cfg(feature = "count-allocs")]
mod counting {
    use std::alloc::{GlobalAlloc, Layout};
    use std::sync::atomic::{AtomicU64, Ordering};

    pub static ALLOCS: AtomicU64 = AtomicU64::new(0);
    pub static BYTES: AtomicU64 = AtomicU64::new(0);

    pub struct Counting;

    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, l: Layout) -> *mut u8 {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            dv_eval::prof::ALLOCS.fetch_add(1, Ordering::Relaxed);
            BYTES.fetch_add(l.size() as u64, Ordering::Relaxed);
            unsafe { mimalloc::MiMalloc.alloc(l) }
        }
        unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
            unsafe { mimalloc::MiMalloc.dealloc(p, l) }
        }
        unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            dv_eval::prof::ALLOCS.fetch_add(1, Ordering::Relaxed);
            BYTES.fetch_add(n as u64, Ordering::Relaxed);
            unsafe { mimalloc::MiMalloc.realloc(p, l, n) }
        }
    }

    #[global_allocator]
    static ALLOC: Counting = Counting;
}
