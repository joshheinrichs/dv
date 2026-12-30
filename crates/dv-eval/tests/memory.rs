//! Dropping results (`--max-memory`) changes nothing but how often they are made.

use dv_eval::Engine;
use dv_eval::tasks::{STACK_SIZE, Task, reading, start};
use dv_eval::values::{Drv, LazyAttrs, Ref};
use starlark::environment::Module;
use starlark::values::{Value, ValueLike};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const ROOT: &str = r#"
def drv(name, **kw):
    return derivation(name = name, system = "x86_64-linux", builder = "/bin/sh", **kw)

def tests(name, args):
    return drv(name, dep = args["dep"])

def call(name, args):
    kind, n = name.split("-")
    pkgs = lazy_attrs(call, args)
    # both make it; only what comes from `twin` is used by others
    if kind == "alone":
        return drv(name, deps = [drv("common-" + n)])
    if kind == "twin":
        return struct(common = drv("common-" + n), own = drv(name))
    if kind == "shared":
        return drv(name, __contentAddressed = True, outputHashMode = "recursive", outputHashAlgo = "sha256")
    # hands on a string of another package's derivation
    if kind == "relay":
        return struct(text = "%s/lib" % pkgs["shared-" + n], deep = pkgs["shared-" + n].drv_path)
    # a string of its own derivation, in a set that outlives its result
    if kind == "maker":
        return lazy_attrs(tests, {"dep": "%s/bin" % drv(name)})
    twin, relay = pkgs["twin-" + n], pkgs["relay-" + n]
    return drv(name, deps = [twin.common, twin.own], text = relay.text, deep = relay.deep)

pkgs = lazy_attrs(call, {})
"#;

const N: usize = 40;

#[derive(Clone, Copy, PartialEq)]
enum Sweep {
    Never,
    /// between the stages
    Between,
    /// all the time, on a thread of its own
    Always,
}

#[test]
fn dropping_changes_no_derivation() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("root.star"), ROOT).unwrap();
    let kept = run(tmp.path(), 0, None, Sweep::Never);
    for sweep in [Sweep::Between, Sweep::Always] {
        for jobs in [0, 4] {
            let cache = tmp.path().join(format!("cache-{jobs}-{}", sweep as u8));
            assert_eq!(run(tmp.path(), jobs, None, sweep), kept, "{jobs} jobs");
            assert_eq!(run(tmp.path(), jobs, Some(cache.clone()), sweep), kept, "{jobs} jobs, filling the cache");
            assert_eq!(run(tmp.path(), jobs, Some(cache.clone()), sweep), kept, "{jobs} jobs, from the cache");
            assert_eq!(run(tmp.path(), jobs, Some(cache), Sweep::Never), kept, "{jobs} jobs, from the cache, dropping nothing");
        }
    }
}

/// The `.drv` paths of what is made in stages, the later of results the earlier made.
fn run(root: &Path, jobs: usize, cache: Option<PathBuf>, sweep: Sweep) -> Vec<String> {
    let root = root.to_path_buf();
    let work = move || {
        let e = Engine::new(root.clone(), jobs, cache, None, (sweep != Sweep::Never).then_some(usize::MAX)).unwrap();
        let done = AtomicBool::new(false);
        let out = std::thread::scope(|s| {
            if sweep == Sweep::Always {
                s.spawn(|| {
                    while !done.load(Ordering::Relaxed) {
                        e.sweep();
                    }
                });
            }
            let out = catch_unwind(AssertUnwindSafe(|| stages(&e, &root, sweep == Sweep::Between)));
            done.store(true, Ordering::Relaxed);
            out.unwrap_or_else(|panic| resume_unwind(panic))
        });
        let dropped = e.stats.dropped.load(Ordering::Relaxed);
        assert!(if sweep == Sweep::Never { dropped == 0 } else { dropped > N }, "{dropped} dropped");
        out
    };
    std::thread::Builder::new().stack_size(STACK_SIZE).spawn(work).unwrap().join().unwrap()
}

fn stages(e: &Arc<Engine>, root: &Path, sweep: bool) -> Vec<String> {
    let m = e.load(&root.join("root.star")).unwrap();
    let task = |name: String| {
        Module::with_temp_heap(|module| {
            let set = unsafe { m.get("pkgs").unwrap().unchecked_frozen_value() }.to_value();
            set.get_attr_error(&name, module.heap()).unwrap().downcast_ref::<Ref>().unwrap().task.clone()
        })
    };
    // the result of each, and of a set the task `x` in it
    let read = |tasks: &[Arc<Task>], out: &mut Vec<String>| -> Vec<Arc<Task>> {
        start(e, tasks);
        let show = |v: Value, out: &mut Vec<String>| match v.downcast_ref::<LazyAttrs>() {
            Some(l) => Some(l.set.task("x")),
            None => {
                out.push(v.downcast_ref::<Drv>().map_or(v.to_string(), |d| d.drv_path.to_string()));
                None
            }
        };
        let found = tasks.iter().filter_map(|t| {
            let r = reading(|| Ok(show(t.force().map_err(|e| anyhow::anyhow!("{e}"))?.to_value(), out)));
            t.read();
            r.unwrap_or_else(|e| panic!("{e:#}"))
        });
        found.collect()
    };
    let mut out = vec![];
    for kinds in [&["alone", "user1", "maker"][..], &["alone", "user2"], &["user3", "user1"], &["alone", "user4"]] {
        let tasks: Vec<_> = kinds.iter().flat_map(|k| (0..N).map(move |i| format!("{k}-{i}"))).map(task).collect();
        let more = read(&tasks, &mut out);
        drop(tasks);
        if sweep {
            e.sweep();
        }
        // what makers made is gone, and mentioned here
        read(&more, &mut out);
    }
    out
}
