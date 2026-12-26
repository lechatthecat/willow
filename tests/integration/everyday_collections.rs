use super::support::*;

#[test]
fn everyday_collections_example() {
    for run in [
        compile_and_run,
        compile_and_run_release,
        compile_and_run_gc_stress,
    ] {
        let (output, success) = run(include_str!("../../example/everyday_collections.wi"));
        assert!(success, "{output}");
        assert_eq!(output, "6\n0\n2.5\nfalse\ntrue\ntrue\n");
    }
}

#[test]
fn everyday_collections_boundaries() {
    let cases = [
        ("empty integer", "\"\".parse_int().is_none()"),
        ("sign only", "\"+\".parse_int().is_none()"),
        ("positive sign", "\"+12\".parse_int().unwrap() == 12"),
        ("negative sign", "\"-12\".parse_i64().unwrap() == -12"),
        (
            "maximum",
            "\"9223372036854775807\".parse_int().unwrap() == 9223372036854775807",
        ),
        (
            "minimum",
            "\"-9223372036854775808\".parse_int().unwrap().to_string() == \"-9223372036854775808\"",
        ),
        (
            "positive overflow",
            "\"9223372036854775808\".parse_int().is_none()",
        ),
        (
            "negative overflow",
            "\"-9223372036854775809\".parse_int().is_none()",
        ),
        ("leading whitespace", "\" 1\".parse_int().is_none()"),
        ("trailing whitespace", "\"1 \".parse_int().is_none()"),
        ("nondigit", "\"1x\".parse_int().is_none()"),
        (
            "trim composition",
            "\" 1 \".trim().parse_int().unwrap() == 1",
        ),
        (
            "float exponent",
            "\"-1.25e2\".parse_f64().unwrap() == -125.0",
        ),
        ("float empty", "\"\".parse_f64().is_none()"),
        ("float overflow", "\"1e9999\".parse_f64().is_none()"),
        ("float nan", "\"NaN\".parse_f64().is_none()"),
        ("float infinity", "\"inf\".parse_f64().is_none()"),
        ("float whitespace", "\" 1.5\".parse_f64().is_none()"),
        ("float underflow", "\"1e-9999\".parse_f64().unwrap() == 0.0"),
        ("empty string", "\"\".is_empty()"),
        ("nonempty string", "!\"x\".is_empty()"),
        ("nonempty array", "![1].is_empty()"),
    ];
    let mut source = String::from("fn main() {\n");
    for (_, expression) in &cases {
        source.push_str(&format!("println({expression});\n"));
    }
    source.push('}');
    let (out, success) = compile_and_run(&source);
    assert!(success, "{out}");
    for ((label, _), line) in cases.iter().zip(out.lines()) {
        assert_eq!(line, "true", "{label}");
    }
    assert_eq!(out.lines().count(), cases.len());
}

#[test]
fn everyday_map_representations() {
    let source = r#"
import std::collections::Map;
import std::collections::Array;
fn main() {
    let counts: Map<String,i64> = Map::new();
    println(counts.is_empty());
    println(counts.increment("a", 4));
    println(counts.increment("a", -1));
    println(counts.get_or("a", 8));
    println(counts.get_or("b", 8));
    let frozen = counts.freeze();
    println(frozen.get_or("a", 9));
    println(frozen.get_or("b", 9));
    println(frozen.is_empty());
    let names: Map<i64,String> = Map::new();
    names.insert(1, "present");
    println(names.get_or(1, "default"));
    println(names.get_or(2, "default"));
    let pairs: Map<i64,Option<i64>> = Map::new();
    pairs.insert(1, Some(42));
    println(pairs.get_or(1, Some(9)).unwrap());
    println(pairs.get_or(2, Some(9)).unwrap());
    let arrays: Map<i64,Array<i64>> = Map::new();
    arrays.insert(1, [5]);
    println(arrays.get_or(1, [7])[0]);
    println(arrays.get_or(2, [7])[0]);
}
"#;
    for run in [compile_and_run, compile_and_run_gc_stress] {
        let (out, success) = run(source);
        assert!(success, "{out}");
        assert_eq!(
            out,
            "true\n4\n3\n3\n8\n3\n9\nfalse\npresent\ndefault\n42\n9\n5\n7\n"
        );
    }
}

#[test]
fn everyday_collections_reject_invalid_calls() {
    for body in [
        "let m: Map<i64,i64> = Map::new(); m.get_or(true, 0);",
        "let m: Map<i64,i64> = Map::new(); m.get_or(1, false);",
        "let m: Map<i64,i64> = Map::new(); m.get_or(1);",
        "let m: Map<i64,i64> = Map::new(); m.increment(1, false);",
        "let m: Map<i64,String> = Map::new(); m.increment(1, 1);",
        "let m: Map<i64,i64> = Map::new(); m.freeze().increment(1, 1);",
        "let m: Map<i64,i64> = Map::new(); m.freeze().get_or(1, false);",
        "let m: Map<i64,i64> = Map::new(); m.freeze().get_or(1);",
        "let m = Map::new(); m.get_or(1, 0);",
        "1.parse_int();",
        "true.parse_f64();",
        "[1].is_empty(1);",
    ] {
        let source = format!("import std::collections::Map; fn main() {{ {body} }}");
        assert!(expect_compile_error(&source), "{body}");
    }
}

#[test]
fn everyday_get_or_preserves_fallback_access() {
    for expression in ["m.get_or(0, a)", "m.freeze().get_or(0, a)"] {
        let source = format!(
            "import std::collections::Map; import std::collections::Array; fn bad(a: Array<i64>) {{ let m: Map<i64,Array<i64>> = Map::new(); let result = {expression}; result.push(1); }} fn main() {{ bad([0]); }}"
        );
        let error = compile_error_stderr(&source);
        assert!(
            error.contains("read-only array argument"),
            "{expression}: {error}"
        );
    }
}

#[test]
fn everyday_fallback_equivalent_access() {
    for expression in [
        "m.get_or(0, a)",
        "m.freeze().get_or(0, a)",
        "Option::Some(a).unwrap_or(a)",
    ] {
        let source = format!(
            "import std::collections::Map; import std::collections::Array; fn good(a: &mut Array<i64>) {{ let m: Map<i64,Array<i64>> = Map::new(); let result = {expression}; result.push(1); }} fn main() {{ let mut a = [0]; good(&mut a); println(a.len()); }}"
        );
        let (out, ok) = compile_and_run(&source);
        assert!(ok, "{expression}: {out}");
        assert_eq!(out, "2\n");
    }
}

#[test]
fn everyday_lock_read_and_write_controls() {
    let source = r#"
import std::collections::Map;
fn main() {
 let m:Map<i64,i64>=Map::new();
 let gate=RwLock::new(m);
 lock read gate as value { println(value.get_or(0,7)); println(value.is_empty()); println("3".parse_int().unwrap()); println("2.5".parse_f64().unwrap()); }
 lock write gate as value { println(value.increment(0,2)); }
 lock read gate as value { println(value.get_or(0,7)); }
}
"#;
    let (out, ok) = compile_and_run(source);
    assert!(ok, "{out}");
    assert_eq!(out, "7\ntrue\n3\n2.5\n2\n2\n");
    // Lock checking enforces no-wait, not deep immutability of referenced maps.
    for operation in [
        "m.get_or(0, 7)",
        "m.increment(0, 1)",
        "s.parse_int().unwrap_or(0)",
        "s.parse_f64().is_some()",
        "m.is_empty()",
        "s.is_empty()",
    ] {
        let invalid = format!(
            "import std::collections::Map; fn waiting(m:Map<i64,i64>,s:String,c:BlockingCell<i64>) {{ {operation}; c.get(); }} fn main(){{let m:Map<i64,i64>=Map::new();let gate=RwLock::new(m);let c=BlockingCell::new(0);lock read gate as value {{waiting(value,\"1\",c);}}}}"
        );
        let error = compile_error_stderr(&invalid);
        assert!(error.contains("E2604"), "{operation}: {error}");
    }
}

#[test]
fn everyday_increment_preserves_readonly_access() {
    for operation in [
        "a[0].increment(0,1);",
        "let alias=a[0]; alias.increment(0,1);",
        "update(a[0]);",
    ] {
        let source = format!(
            "import std::collections::Map; import std::collections::Array; fn update(m:Map<i64,i64>) {{m.increment(0,1);}} fn bad(a:Array<Map<i64,i64>>) {{ {operation} }} fn main() {{ let m:Map<i64,i64>=Map::new(); bad([m]); }}"
        );
        let error = compile_error_stderr(&source);
        assert!(
            error.contains("read-only array argument"),
            "{operation}: {error}"
        );
    }
}
