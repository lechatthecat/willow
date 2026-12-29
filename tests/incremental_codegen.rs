#![allow(clippy::unwrap_used, reason = "test fixtures fail loudly")]

#[allow(
    dead_code,
    reason = "Reuse the deadline-bounded native process harness"
)]
#[path = "integration/process.rs"]
mod process;
use process::TestCommand as _;

use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

struct Fixture(PathBuf);
impl Fixture {
    fn new(source: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "willow-machine-cache-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir_all(&root).unwrap();
        let this = Self(root);
        this.write(source);
        this
    }
    fn write(&self, source: &str) {
        fs::write(self.0.join("main.wi"), source).unwrap();
    }
    fn build(&self, flags: &[&str], enabled: bool) -> BTreeMap<String, usize> {
        let result = Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(&self.0)
            .args(["build", "main.wi", "-o", "app"])
            .args(if flags.contains(&"--debug") {
                &[][..]
            } else {
                &["--release"][..]
            })
            .args(flags)
            .env("WILLOW_QUERY_CACHE", "0")
            .env("WILLOW_CODEGEN_CACHE", if enabled { "1" } else { "0" })
            .env("WILLOW_CODEGEN_CACHE_DIR", self.0.join("cache"))
            .env("WILLOW_QUERY_STATS", "1")
            .env("WILLOW_KEEP_OBJECT", "1")
            .test_output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(result.status.success(), "{stderr}");
        let line = stderr
            .lines()
            .find_map(|s| s.strip_prefix("[codegen-cache] "))
            .unwrap();
        line.split_whitespace()
            .map(|part| {
                let (key, value) = part.split_once('=').unwrap();
                (key.to_owned(), value.parse().unwrap())
            })
            .collect()
    }
    fn run(&self) -> String {
        let result = Command::new(self.0.join("app")).test_output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    }
    fn warm(&self, flags: &[&str]) -> BTreeMap<String, usize> {
        let stats = self.build(flags, true);
        assert_eq!(stats["regenerated"], 0, "{stats:?}");
        assert_eq!(stats["functions"], stats["reused"]);
        assert_eq!(stats["written_bytes"], 0);
        stats
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn incremental_codegen_rebuild_and_edit_scaling() {
    for shape in ["independent", "chain", "fanout"] {
        for size in [16, 64, 256] {
            let source = |value: u8| {
                let mut source = format!("fn item0() -> i64 {{ return {value}; }}\n");
                for i in 1..size {
                    let expr = match shape {
                        "chain" => format!("item{}()", i - 1),
                        "fanout" => "item0()".into(),
                        _ => "1".into(),
                    };
                    source += &format!("fn item{i}() -> i64 {{ return {expr}; }}\n");
                }
                source + &format!("fn main() {{ println(item{}()); }}", size - 1)
            };
            let fixture = Fixture::new(&source(1));
            let cold = fixture.build(&[], true);
            assert!(cold["functions"] >= size);
            assert!(cold["regenerated"] > 0);
            fixture.warm(&[]);
            fixture.write(&source(2));
            let edit = fixture.build(&[], true);
            // Scalar leaf inlining makes item1 depend on item0's body. The
            // fan-out callers share that same changed instruction stencil.
            assert_eq!(
                edit["regenerated"],
                if shape == "independent" { 1 } else { 2 },
                "{shape}/{size}: {edit:?}"
            );
            assert_eq!(
                fixture.run(),
                if shape == "independent" { "1\n" } else { "2\n" }
            );
            fixture.warm(&[]);
        }
    }
}

#[test]
fn incremental_codegen_relocations_and_dependency_edits() {
    let cases = [
        (
            "literal",
            "fn value() -> i64 { return 1; } fn main() { println(value()); }",
            "fn value() -> i64 { return 2; } fn main() { println(value()); }",
            "2\n",
        ),
        (
            "callee",
            "fn left() -> i64 { return 1; } fn right() -> i64 { return 2; } fn main() { println(left()); }",
            "fn left() -> i64 { return 1; } fn right() -> i64 { return 2; } fn main() { println(right()); }",
            "2\n",
        ),
        (
            "signature",
            "fn value(x: i64) -> i64 { return x; } fn main() { println(value(1)); }",
            "fn value(x: i64, y: i64) -> i64 { return x + y; } fn main() { println(value(1, 2)); }",
            "3\n",
        ),
        (
            "string",
            "fn main() { println(\"old\"); }",
            "fn main() { println(\"new\"); }",
            "new\n",
        ),
        (
            "string_ids",
            "fn main() { println(\"old\"); }",
            "fn unused() { println(\"extra\"); } fn main() { println(\"new\"); }",
            "new\n",
        ),
        (
            "reorder",
            "fn left() -> i64 { return 1; } fn right() -> i64 { return 2; } fn main() { println(left()); println(right()); }",
            "fn right() -> i64 { return 2; } fn left() -> i64 { return 1; } fn main() { println(left()); println(right()); }",
            "1\n2\n",
        ),
        (
            "remove",
            "fn unused() -> i64 { return 9; } fn value() -> i64 { return 1; } fn main() { println(value()); }",
            "fn value() -> i64 { return 2; } fn main() { println(value()); }",
            "2\n",
        ),
        (
            "coordinates",
            "fn value() -> i64 { return 1; } fn main() { println(value()); }",
            "// moved\n\nfn value() -> i64 { return 1; }\nfn main() { println(value()); }",
            "1\n",
        ),
        (
            "effect",
            "fn value() -> i64 { return 1; } fn main() { println(value()); }",
            "fn value() -> i64 { println(\"effect\"); return 2; } fn main() { println(value()); }",
            "effect\n2\n",
        ),
        (
            "array",
            "fn main() { let a = [1, 2]; println(a[1]); }",
            "fn main() { let a = [1, 3, 4]; println(a[2]); }",
            "4\n",
        ),
        (
            "class_layout",
            "class Pair { pub a: i64; pub b: i64; } fn main() { let p = new Pair(1, 2); println(p.b); }",
            "class Pair { pub extra: i64; pub a: i64; pub b: i64; } fn main() { let p = new Pair(9, 1, 3); println(p.b); }",
            "3\n",
        ),
        (
            "method",
            "class Box { pub fn value(self) -> i64 { return 1; } } fn main() { println(new Box().value()); }",
            "class Box { pub fn value(self) -> i64 { return 2; } } fn main() { println(new Box().value()); }",
            "2\n",
        ),
        (
            "virtual",
            "open class Base { pub open fn value(self) -> i64 { return 1; } } class Child extends Base { pub override fn value(self) -> i64 { return 2; } } fn call(b: Base) -> i64 { return b.value(); } fn main() { println(call(new Child())); }",
            "open class Base { pub open fn value(self) -> i64 { return 1; } } class Child extends Base { pub override fn value(self) -> i64 { return 3; } } fn call(b: Base) -> i64 { return b.value(); } fn main() { println(call(new Child())); }",
            "3\n",
        ),
        (
            "interface",
            "interface Value { fn value(self) -> i64; } class Box implements Value { pub fn value(self) -> i64 { return 1; } } fn call(b: Value) -> i64 { return b.value(); } fn main() { println(call(new Box())); }",
            "interface Value { fn value(self) -> i64; } class Box implements Value { pub fn value(self) -> i64 { return 2; } } fn call(b: Value) -> i64 { return b.value(); } fn main() { println(call(new Box())); }",
            "2\n",
        ),
        (
            "generic",
            "fn identity<T>(x: T) -> T { return x; } fn main() { println(identity(1)); }",
            "fn identity<T>(x: T) -> T { return x; } fn main() { println(identity(2)); println(identity(\"text\")); }",
            "2\ntext\n",
        ),
        (
            "closure",
            "fn main() { let x = 1; let f = |a: i64| a + x; println(f(3)); }",
            "fn main() { let x = 2; let f = |a: i64| a + x; println(f(3)); }",
            "5\n",
        ),
        (
            "channel",
            "fn send(ch: &mut Channel<i64>) { ch.send(1); } fn main() { let ch = Channel<i64>::new(); let task = (match ch { captured_argument0 => spawn (|| { let mut local_channel0=captured_argument0; send(&mut local_channel0) })() }); println(ch.recv()); task.join(); }",
            "fn send(ch: &mut Channel<i64>) { ch.send(2); } fn main() { let ch = Channel<i64>::new(); let task = (match ch { captured_argument0 => spawn (|| { let mut local_channel0=captured_argument0; send(&mut local_channel0) })() }); println(ch.recv()); task.join(); }",
            "2\n",
        ),
        (
            "suspension",
            "fn value() -> i64 { return 1; } fn main() { println(value()); }",
            "fn value() -> i64 { let ch = Channel<i64>::new(); ch.send(2); return ch.recv(); } fn main() { println(value()); }",
            "2\n",
        ),
    ];
    for (name, before, after, expected) in cases {
        let fixture = Fixture::new(before);
        fixture.build(&[], true);
        fixture.warm(&[]);
        fixture.write(after);
        let edit = fixture.build(&[], true);
        assert!(edit["reused"] > 0, "{name}: {edit:?}");
        assert_eq!(fixture.run(), expected, "{name}");
        fixture.warm(&[]);
        fixture.build(&[], false);
        assert_eq!(fixture.run(), expected, "uncached {name}");
    }
}

#[test]
fn incremental_codegen_modes_and_corruption() {
    let fixture = Fixture::new(
        "fn square(x: i64) -> i64 { return x * x; } fn main() { println(square(3)); }",
    );
    for flags in [
        &[][..],
        &["--debug"][..],
        &["--release", "--debug-info"][..],
        &["--overflow-checks", "false"][..],
    ] {
        let stats = fixture.build(flags, true);
        assert!(stats["regenerated"] > 0);
        fixture.warm(flags);
        assert_eq!(fixture.run(), "9\n");
    }
    // Corruption is an ordinary miss, with recovery to valid reusable slots.
    for dir in fs::read_dir(fixture.0.join("cache")).unwrap() {
        for file in fs::read_dir(dir.unwrap().path()).unwrap() {
            fs::write(file.unwrap().path(), b"broken cache").unwrap();
        }
    }
    assert!(fixture.build(&[], true)["regenerated"] > 0);
    fixture.warm(&[]);
    assert_eq!(fixture.run(), "9\n");
    let disabled = fixture.build(&[], false);
    assert_eq!(disabled["reused"], 0);
    assert_eq!(disabled["written_bytes"], 0);
}

#[test]
fn incremental_codegen_imports_and_new_declarations() {
    let fixture = Fixture::new("import helper; fn main() { println(helper::value()); }");
    let helper = fixture.0.join("helper.wi");
    fs::write(&helper, "pub fn value() -> i64 { return 1; }").unwrap();
    fixture.build(&[], true);
    fixture.warm(&[]);
    fs::write(
        &helper,
        "pub fn added() -> i64 { return 8; } pub fn value() -> i64 { return 2; }",
    )
    .unwrap();
    let edit = fixture.build(&[], true);
    assert!(edit["regenerated"] <= 3, "{edit:?}");
    assert_eq!(fixture.run(), "2\n");
    fixture.warm(&[]);
    fixture.build(&[], false);
    assert_eq!(fixture.run(), "2\n");
}

#[test]
fn incremental_codegen_restores_object_and_debug_metadata() {
    let fixture = Fixture::new(include_str!("../example/incremental_build.wi"));
    let object_path = if cfg!(all(target_os = "windows", target_env = "msvc")) {
        fixture.0.join("app.obj")
    } else {
        fixture.0.join("app.o")
    };
    for flags in [&[][..], &["--debug-info"][..], &["--debug"][..]] {
        fixture.build(flags, true);
        let cold = fs::read(&object_path).unwrap();
        fixture.warm(flags);
        assert_eq!(fs::read(&object_path).unwrap(), cold, "warm {flags:?}");
        fixture.build(flags, false);
        assert_eq!(fs::read(&object_path).unwrap(), cold, "uncached {flags:?}");
        assert_eq!(fixture.run(), "84\n");
    }
}

#[test]
fn incremental_codegen_restores_trailing_debug_storage_at_offset_zero() {
    // Cached frame metadata omits trailing stack slots at offset zero. Here
    // the debug storage of `main` is the last slot of its frame.
    let functions = "fn id(x: i64) -> i64 { return x; } fn get(x: &i64) -> i64 { return x; } fn set(x: &mut i64) { x = 7; }";
    for (body, expected) in [
        ("let a = 1; println(a);", "1\n"),
        (
            "let mut x = 1; let a = id(get(&x)); set(&mut x); println(a); println(x);",
            "1\n7\n",
        ),
        (
            "let mut x = 1; let a = id(get(&x)); let b = id(get(&x)); set(&mut x); println(a + b); println(x);",
            "2\n7\n",
        ),
    ] {
        let fixture = Fixture::new(&format!("{functions} fn main() {{ {body} }}"));
        fixture.build(&["--debug"], true);
        assert_eq!(fixture.run(), expected);
        fixture.warm(&["--debug"]);
        assert_eq!(fixture.run(), expected, "warm: {body}");
    }
}

#[test]
fn incremental_codegen_optimized_call_audit_uses_fresh_ir() {
    let fixture = Fixture::new(include_str!("../example/incremental_build.wi"));
    fixture.build(&[], true);
    let mut previous = None;
    for _ in 0..2 {
        let result = Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(&fixture.0)
            .args(["build", "main.wi", "--release", "-o", "app"])
            .env("WILLOW_QUERY_CACHE", "0")
            .env("WILLOW_CODEGEN_CACHE", "1")
            .env("WILLOW_CODEGEN_CACHE_DIR", fixture.0.join("cache"))
            .env("WILLOW_PANIC_DEPTH_LOAD_LOG", "1")
            .env("WILLOW_QUERY_STATS", "1")
            .test_output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(result.status.success(), "{stderr}");
        let stats = stderr
            .lines()
            .find(|line| line.starts_with("[codegen-cache] "))
            .unwrap();
        assert!(stats.contains(" reused=0 "), "{stats}");
        assert!(stats.ends_with("written_bytes=0"), "{stats}");
        let mut calls: Vec<_> = stderr
            .lines()
            .filter(|line| line.starts_with("[call-site]"))
            .map(str::to_owned)
            .collect();
        assert!(!calls.is_empty());
        calls.sort();
        if let Some(previous) = &previous {
            assert_eq!(&calls, previous);
        }
        previous = Some(calls);
    }
    // Diagnostic invocations leave the existing machine-code cache intact.
    fixture.warm(&[]);
}
