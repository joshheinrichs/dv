//! Strings that need escaping, in `__json` and in the `.drv`, against the paths nix-instantiate
//! gives the same derivations.

use dv_eval::{Engine, values::Drv};
use starlark::values::ValueLike;

const FILE: &str = r#"
s = "q\" b\\ n\n r\r t\t b\x08 f\x0c \x01 \x1f \x7f é \\n \\\" /nix/store"
base = {"name": "escapes", "system": "x86_64-linux", "builder": "/bin/sh", "s": s}
structured = derivation(__structuredAttrs = True, **(base | {"k\"\n": [s, {"a\\": s}]}))
plain = derivation(args = [s], **base)
"#;

#[test]
fn escapes_match_nix() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("escapes.star");
    std::fs::write(&file, FILE).unwrap();
    let engine = Engine::new(tmp.path().to_path_buf(), 0, None, Some(tmp.path().to_path_buf()), None).unwrap();
    let m = engine.load(&file).unwrap();
    for (name, path) in [
        ("structured", "/nix/store/qg01p2kmr7rzgswz9qsd5drwvzqn5443-escapes.drv"),
        ("plain", "/nix/store/v1vhfwk9y6qi6nrc9d6z71rr87sy4n42-escapes.drv"),
    ] {
        let v = m.get(name).unwrap();
        let d = v.value().downcast_ref::<Drv>().unwrap();
        assert_eq!(d.drv_path.to_string(), path, "{name}");
        // and read back as it was written
        let text = std::fs::read_to_string(tmp.path().join(d.drv_path.base_name())).unwrap();
        assert_eq!(dv_store::aterm::parse("escapes", &text).unwrap().unparse(false, None).unwrap(), text, "{name}");
    }
}
