#![allow(clippy::unwrap_used, reason = "Focused integration assertions")]
#[allow(dead_code, reason = "Shared process harness")]
#[path = "integration/support.rs"]
mod support;

fn runs(source: &str, expected: &str) {
    let (out, ok) = support::compile_and_run(source);
    assert!(ok, "{source}: {out}");
    assert_eq!(out, expected, "{source}");
}

#[test]
fn collection_display_nested_orders_and_controls() {
    runs(
        r#"fn main() {
        println("before");
        let strings = ["/", "a\n\"b", "日本語"];
        println(strings);
        let map: Map<String, Array<String>> = Map::new();
        map.insert("/", strings);
        println(map);
        println([map]);
        let opt: Option<Map<String, Array<String>>> = Some(map);
        println(opt);
        let absent: Option<String> = None;
        println(absent);
        let scalar: Option<i64> = Some(42);
        println(scalar);
        let options: Array<Option<i64>> = [scalar, None];
        println(options);
        let nested: Option<Option<i64>> = Some(scalar);
        println(nested);
        let inner_none: Option<Option<String>> = Some(None);
        println(inner_none);
        println(strings.freeze());
        println(map.freeze());
        println("after", 7, true);
    }"#,
        "before\n[\"/\", \"a\\n\\\"b\", \"日本語\"]\n{\"/\": [\"/\", \"a\\n\\\"b\", \"日本語\"]}\n[{\"/\": [\"/\", \"a\\n\\\"b\", \"日本語\"]}]\nSome({\"/\": [\"/\", \"a\\n\\\"b\", \"日本語\"]})\nNone\nSome(42)\n[Some(42), None]\nSome(Some(42))\nSome(None)\n[\"/\", \"a\\n\\\"b\", \"日本語\"]\n{\"/\": [\"/\", \"a\\n\\\"b\", \"日本語\"]}\nafter 7 true\n",
    );
}

#[test]
fn collection_prelude_explicit_aliases_and_signatures() {
    for imports in [
        "",
        "import std::collections::Array; import std::collections::Map;",
    ] {
        runs(
            &format!(
                "{imports} fn echo(xs: Array<i64>) -> Array<i64> {{ return xs; }} fn main() {{ let m: Map<String,i64> = Map::new(); m.insert(\"/\",33390); println(echo([1,2]),m); }}"
            ),
            "[1, 2] {\"/\": 33390}\n",
        );
    }
    runs(
        "import std::collections::Array as Items; import std::collections::Map as Dict; fn main() { let xs: Items<i64> = [1]; let m: Dict<i64,i64> = Dict::new(); m.insert(2,3); println(xs,m); }",
        "[1] {2: 3}\n",
    );
}

#[test]
fn collection_display_empty_nested_and_map_option() {
    runs(
        "fn main() { let xs: Array<String> = []; println(xs); let m: Map<String,Option<String>> = Map::new(); m.insert(\"b\",None); m.insert(\"a\",Some(\"x\")); println(m); println([[1],[2]]); let o: Option<Array<i64>> = None; println(o); }",
        "[]\n{\"a\": Some(\"x\"), \"b\": None}\n[[1], [2]]\nNone\n",
    );
}

#[test]
fn stderr_output_aliases_and_newline_flags() {
    let dir = std::env::temp_dir().join(format!("willow-console-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let source = dir.join("console.wi");
    let binary = dir.join(if cfg!(windows) {
        "console.exe"
    } else {
        "console"
    });
    std::fs::write(
        &source,
        r#"import std::io::eprint as write;
        fn main() { print("out"); println(1,true); write("err"); eprintln(2,true);
        std::io::eprint(); std::io::eprintln(); }"#,
    )
    .unwrap();
    let compiled = std::process::Command::new(env!("CARGO_BIN_EXE_willow"))
        .arg("build")
        .arg(&source)
        .arg("-o")
        .arg(&binary)
        .output()
        .unwrap();
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let result = std::process::Command::new(&binary).output().unwrap();
    assert!(result.status.success());
    assert_eq!(result.stdout, b"out1 true\n");
    assert_eq!(result.stderr, b"err2 true\n\n");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn collection_display_survives_gc_stress() {
    let (out, ok) = support::compile_and_run_gc_stress(
        r#"fn main() {
        let xs = ["a", "b"];
        let m: Map<String,Array<String>> = Map::new(); m.insert("key",xs);
        let o: Option<Map<String,Array<String>>> = Some(m);
        println(o); gc_collect(); println(xs); println(m);
    }"#,
    );
    assert!(ok, "{out}");
    assert_eq!(
        out,
        "Some({\"key\": [\"a\", \"b\"]})\n[\"a\", \"b\"]\n{\"key\": [\"a\", \"b\"]}\n"
    );
}

#[test]
fn collection_prelude_preserves_local_names() {
    runs(
        "class Array { pub value: i64; } class Map { pub value: i64; } fn main() { let a = new Array(3); let m = new Map(4); println(a.value,m.value); }",
        "3 4\n",
    );
}

#[test]
fn collection_display_stored_pairs_and_deep_options() {
    runs(
        r#"fn main() {
        let m: Map<String, Option<i64>> = Map::new();
        m.insert("some",Some(9)); m.insert("none",None);
        println(m);
        let pair: Option<i64> = Some(5);
        let middle: Option<Option<i64>> = Some(pair);
        let outer: Option<Option<Option<i64>>> = Some(middle);
        println(outer.to_string());
        let empty: Option<Option<Option<i64>>> = None;
        println(empty);
        let words: Array<Option<String>> = [Some("x"),None];
        let optional: Option<Array<Option<String>>> = Some(words);
        println(optional);
        println(m.get("some").unwrap());
    }"#,
        "{\"none\": None, \"some\": Some(9)}\nSome(Some(Some(5)))\nNone\nSome([Some(\"x\"), None])\nSome(9)\n",
    );
}
