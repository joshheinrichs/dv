//! A package's file is let go when its task is done, unless something still points into it.

use dv_eval::Engine;
use dv_eval::tasks::STACK_SIZE;
use dv_eval::values::Ref;
use starlark::environment::Module;
use starlark::values::ValueLike;
use std::path::Path;

const ROOT: &str = r#"
def call(name, args):
    m = load_module("//pkgs/" + name.split("-")[0] + ".star")
    return m.build(name, lazy_attrs(call, args))

pkgs = lazy_attrs(call, {})
"#;

/// Each hands out something of its own file: a constant, a `partial` of its function, a lazy
/// set over it, a lambda. `use` reads them all from another task, `text` is loaded by many.
const PKGS: [(&str, &str); 6] = [
    ("const", "TABLE = {\"k%d\" % i: \"value-%d\" % i for i in range(50)}\ndef build(name, pkgs):\n    return struct(table = TABLE, name = name)"),
    ("partial", "def join(a, b):\n    return a + \"+\" + b\ndef build(name, pkgs):\n    return struct(f = partial(join, \"left\"))"),
    ("set", "SUFFIX = \"-made\"\ndef make(name, args):\n    return name + SUFFIX\ndef build(name, pkgs):\n    return struct(s = lazy_attrs(make, {}))"),
    ("lambda", "WORD = \"kept\"\ndef build(name, pkgs):\n    return struct(f = lambda x: x + WORD)"),
    ("text", "WORDS = [\"w%d\" % i for i in range(50)]\ndef build(name, pkgs):\n    return name + \":\" + \",\".join(WORDS[:3])"),
    (
        "use",
        "def build(name, pkgs):\n    n = name.split(\"-\")[1]\n    return \"|\".join([getattr(pkgs, \"const-\" + n).table[\"k7\"], getattr(pkgs, \"partial-\" + n).f(\"right\"), \
         force(getattr(getattr(pkgs, \"set-\" + n).s, \"x\" + n)), getattr(pkgs, \"lambda-\" + n).f(\"x\"), force(getattr(pkgs, \"text-\" + n))])",
    ),
];

#[test]
fn results_outlive_their_files() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    std::fs::create_dir(root.join("pkgs")).unwrap();
    std::fs::write(root.join("root.star"), ROOT).unwrap();
    for (name, body) in PKGS {
        std::fs::write(root.join("pkgs").join(name).with_extension("star"), body).unwrap();
    }
    let n = std::env::var("RELEASE_TEST_N").map_or(200, |n| n.parse().unwrap());
    for jobs in [0, 1, 8] {
        for (n, got) in run(&root, jobs, n).into_iter().enumerate() {
            assert_eq!(got, format!("value-7|left+right|x{n}-made|xkept|text-{n}:w0,w1,w2"), "{jobs} jobs");
        }
    }
}

fn run(root: &Path, jobs: usize, n: usize) -> Vec<String> {
    let root = root.to_path_buf();
    let work = move || {
        let e = Engine::new(root.clone(), jobs, None, None, None).unwrap();
        let m = e.load(&root.join("root.star")).unwrap();
        Module::with_temp_heap(|module| {
            let set = unsafe { m.get("pkgs").unwrap().unchecked_frozen_value() }.to_value();
            // the providers first, so that their files are gone when `use` runs
            let tasks: Vec<_> = ["const", "partial", "set", "lambda", "text", "use"]
                .iter()
                .flat_map(|p| (0..n).map(move |i| format!("{p}-{i}")))
                .map(|name| set.get_attr_error(&name, module.heap()).unwrap().downcast_ref::<Ref>().unwrap().task.clone())
                .collect();
            dv_eval::tasks::force_all(&e, &tasks);
            let value = |t| Ref { task: std::sync::Arc::clone(t) }.value().unwrap_or_else(|e| panic!("{e:#}")).unpack_str().unwrap().to_string();
            tasks[5 * n..].iter().map(value).collect()
        })
    };
    std::thread::Builder::new().stack_size(STACK_SIZE).spawn(work).unwrap().join().unwrap()
}
