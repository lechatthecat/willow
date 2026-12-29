//! String literal patterns, through the CLI and both native codegen modes.
//!
//! Explicit perspectives (checker/runtime tests cover diagnostics and counts):
//!  1 minimal literal scrutinee; 2 variable; 3 computed scrutinee;
//!  4 first/middle/last arm; 5 wildcard miss; 6 empty string; 7 Unicode/emoji;
//!  8 newline/tab/quote/backslash escapes; 9 embedded NUL and suffix after NUL;
//! 10 separately allocated equal contents; 11 no Unicode normalization;
//! 12 case sensitivity; 13 same-length prefix miss; 14 different lengths;
//! 15 agreement with if/else ==; 16 scrutinee side effects exactly once;
//! 17 guard side effects only after a match; 18 duplicate guarded literals;
//! 19 binding fallback; 20 nested Option/Result/tuple payload;
//! 21 if let/while let/let else; 22 GC while a failed guard retains scrutinee;
//! 23 suspended scrutinee/guard/body; 24 closures and generic monomorphization;
//! 25 enum/numeric/bool match regressions; 26 runnable example;
//! 27 duplicate-arm warning; 28 type mismatch; 29 missing fallback;
//! 30 linear emitted tests across arm counts/lengths and no pattern allocation;
//! 31 cross-module literal collection; 32 repeated match inside a loop.
use crate::support::*;

fn runs(source: &str, expected: &str) {
    let (out, ok) = compile_and_run(source);
    assert!(ok, "{out}");
    assert_eq!(out, expected, "debug");
    let (out, ok) = compile_and_run_release(source);
    assert!(ok, "{out}");
    assert_eq!(out, expected, "release");
}

#[test]
fn string_patterns_minimal_and_example() {
    runs(
        r#"fn main() { println(match "economy" { "economy" => 1, _ => 0 }); }"#,
        "1\n",
    );
    runs(
        include_str!("../../example/string_patterns.wi"),
        "1\n2\n3\n4\n5\n0\n",
    );
}

#[test]
fn string_patterns_equal_if_else_for_content_and_escapes() {
    runs(
        r#"
fn classify(s: String) -> i64 {
    return match s {
        "" => 1, "economy" => 2, "express" => 3, "速達📦" => 4,
        "line\n\t\"\\" => 5, "a\0b" => 6, "é" => 7, "é" => 8, _ => 0
    };
}
fn workaround(s: String) -> i64 {
    if s == "" { return 1; }
    else if s == "economy" { return 2; }
    else if s == "express" { return 3; }
    else if s == "速達📦" { return 4; }
    else if s == "line\n\t\"\\" { return 5; }
    else if s == "a\0b" { return 6; }
    else if s == "é" { return 7; }
    else if s == "é" { return 8; }
    else { return 0; }
}
fn main() {
    let values = ["", "economy", "ex" + "press", "速達" + "📦",
        "line\n\t\"\\", "a\0" + "b", "é", "é", "a\0c", "a",
        "Economy", "economx", "economyy", "other"];
    let mut i = 0;
    while i < values.len() {
        let s = values[i];
        let actual = classify(s);
        println(actual);
        if actual != workaround(s) { panic("match disagrees with =="); }
        i = i + 1;
    }
}
"#,
        "1\n2\n3\n4\n5\n6\n7\n8\n0\n0\n0\n0\n0\n0\n",
    );
}

#[test]
fn string_patterns_evaluate_once_and_preserve_guard_order() {
    runs(
        r#"
class Counter { pub reads: i64; pub guards: i64; }
fn input(c: &mut Counter) -> String { c.reads = c.reads + 1; return "eco" + "nomy"; }
fn guard(c: &mut Counter) -> bool { c.guards = c.guards + 1; return false; }
fn main() {
    let mut c = new Counter(0, 0);
    println(match input(&mut c) {
        "miss" if guard(&mut c) => 0,
        "economy" if guard(&mut c) => 1,
        "economy" => 2,
        _ => 3
    });
    println(c.reads);
    println(c.guards);
    println(match "unknown" { "a" => 0, s => s.len() });
    println(match "economy" { "economy" => 10, "economy" => 20, _ => 0 });
}
"#,
        "2\n1\n1\n7\n10\n",
    );
}

#[test]
fn string_patterns_nested_let_forms_closures_and_generics() {
    runs(
        r#"
fn choose<T>(s: String, yes: T, no: T) -> T {
    return match s { "yes" => yes, _ => no };
}
fn nested(v: Option<Result<(String, i64), String>>) -> i64 {
    return match v {
        Some(Ok(("a", n))) => n,
        Some(Ok((_, n))) => -n,
        Some(Err("bad")) => 30,
        Some(Err(_)) => 40,
        None => 50
    };
}
fn must(s: String) -> i64 { let Some("ok") = Option::Some(s) else { return 0; }; return 1; }
fn main() {
    println(nested(Some(Ok(("a", 10)))));
    println(nested(Some(Ok(("b", 20)))));
    println(nested(Some(Err("bad"))));
    println(nested(Some(Err("other"))));
    println(nested(None));
    if let "ok" = "o" + "k" { println(60); } else { println(0); }
    if let "ok" = "no" { println(0); } else { println(70); }
    let words = ["go", "go", "stop"];
    let mut i = 0;
    while let "go" = words[i] { i = i + 1; }
    println(i);
    println(must("ok")); println(must("no"));
    let base = 80;
    let f = |s: String| match s { "hit" => base, _ => 0 };
    println(f("hit"));
    println(choose("yes", 90, 0));
    println(choose("no", "unused", "done"));
}
"#,
        "10\n-20\n30\n40\n50\n60\n70\n2\n1\n0\n80\n90\ndone\n",
    );
}

const GC_ASYNC: &str = r#"
fn input() -> String { yield(); return "eco" + "nomy"; }
fn reject() -> bool { gc_minor_collect(); yield(); gc_collect(); return false; }
fn body(s: String) -> String { yield(); gc_minor_collect(); return s + "!"; }
fn classify_async(s: String) -> String {
    return match s {
        "economy" if reject() => "bad",
        "miss" => "wrong",
        "economy" => body(s),
        fallback => body(fallback)
    };
}
fn main() {
    println(classify_async(input()));
    println(classify_async("un" + "known"));
    let o: Option<String> = Some(input());
    println(match o { Some("economy") if reject() => 0, Some("economy") => 1, _ => 2 });
}
"#;

#[test]
fn string_patterns_survive_collection_and_suspension() {
    runs(GC_ASYNC, "economy!\nunknown!\n1\n");
    let (out, ok) = compile_and_run_with_env(GC_ASYNC, &[("WILLOW_GC_STRESS", "minor")]);
    assert!(ok, "{out}");
    assert_eq!(out, "economy!\nunknown!\n1\n");
}

#[test]
fn string_patterns_keep_enum_numeric_and_bool_matches() {
    runs(
        r#"
enum Kind { A, B(i64) }
fn number(n: i64) -> i64 { return match n { -1 => 10, 0 => 20, _ => 30 }; }
fn kind(k: Kind) -> i64 { return match k { Kind::A => 40, Kind::B(2) => 50, Kind::B(n) => n }; }
fn main() {
    println(number(-1)); println(number(0)); println(number(1));
    println(kind(Kind::A)); println(kind(Kind::B(2))); println(kind(Kind::B(60)));
    println(match true { true => 70, false => 0 });
    println(match "x" { "x" => 80, _ => 0 });
}
"#,
        "10\n20\n30\n40\n50\n60\n70\n80\n",
    );
}

#[test]
fn string_patterns_cli_diagnostics() {
    assert_compile_error_contains(
        r#"fn main() { println(match "a" { "a" => 1 }); }"#,
        &["E1202", "wildcard arm"],
    );
    assert_compile_error_contains(
        r#"fn main() { println(match 1 { "a" => 1, _ => 0 }); }"#,
        &["E0201", "String scrutinee"],
    );
}

#[test]
fn string_patterns_emit_one_allocation_free_test_per_arm() {
    for count in [1, 8, 32] {
        for length in [1, 64, 1024] {
            let arms = (0..count)
                .map(|i| format!("\"{}{i}\" => {i},", "x".repeat(length)))
                .collect::<String>();
            let source = format!(
                "fn pick(s: String) -> i64 {{ return match s {{ {arms} _ => -1 }}; }} \
                 fn main() {{ println(pick(\"miss\")); }}"
            );
            for release in [false, true] {
                let calls = compile_and_collect_relocations_by_function(&source, &[], release);
                let body: Vec<_> = calls
                    .iter()
                    .filter(|(function, _)| function == "pick")
                    .map(|(_, target)| target.as_str())
                    .collect();
                let tests = body
                    .iter()
                    .filter(|name| name.ends_with("willow_string_eq_literal"))
                    .count();
                assert_eq!(tests, count, "{calls:?}");
                assert!(
                    !body.iter().any(|name| name.contains("string_literal_slot")
                        || name.contains("string_alloc")
                        || name.contains("gc_alloc")),
                    "{body:?}"
                );
                eprintln!(
                    "string codegen arms={count} length={length} release={release} comparisons={tests} pattern_allocations=0"
                );
            }
        }
    }
}

#[test]
fn string_patterns_check_minimal_and_collect_imported_literals() {
    let project = TestProject::new(
        "string_patterns",
        &[
            (
                "main.wi",
                r#"import service; fn main() { println(service::classify("eco" + "nomy")); }"#,
            ),
            (
                "service.wi",
                r#"pub fn classify(s: String) -> i64 { return match s { "economy" => 1, _ => 0 }; }"#,
            ),
            (
                "minimal.wi",
                r#"fn main() { println(match "economy" { "economy" => 1, _ => 0 }); }"#,
            ),
        ],
    );
    let checked = project.check("minimal.wi");
    assert!(checked.status.success(), "{checked:?}");
    for args in [&[][..], &["--release"][..]] {
        let compiled = project.compile_with_args("main.wi", args);
        assert!(compiled.status.success(), "{compiled:?}");
        let output = project.run_with_env_timeout(&[], std::time::Duration::from_secs(30));
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8(output.stdout).unwrap(), "1\n");
    }
}
