//! Integer overflow policy.
//!
//! Debug and release builds check `+ - * **` and prefix `-` on `i64` and raise
//! a recoverable panic by default; `--overflow-checks=false` makes them wrap.
//! `wrapping_*` / `checked_*` behave the same under every policy.
//!
//! Perspectives:
//!   1  `+` overflow panics in debug with the operator and its location
//!   2  `-` overflow panics in debug
//!   3  `*` overflow (positive) panics in debug
//!   4  `i64::MIN * -1` panics in debug
//!   5  negation of `i64::MIN` panics in debug
//!   6  `**` overflow (dynamic exponent) panics in debug
//!   7  `**` overflow (literal exponent) panics in debug
//!   8  constant-foldable overflow is not folded away: debug panics
//!   9  compound assignment `+= -= *=` is checked
//!  10  release builds panic on every one of the above by default; with
//!      `--overflow-checks=false` they wrap
//!  11  overflow panics are recoverable, and `defer` runs
//!  12  boundary values that fit never panic (incl. `(-2)**63`, `3**39`)
//!  13  loops that reach `i64::MAX` exactly do not panic
//!  14  `wrapping_*` wrap identically in debug and release
//!  15  `checked_*` return `None`/`Some` identically in debug and release
//!  16  methods on literal and chained receivers
//!  17  an uncaught overflow exits non-zero and reports `file:line:col`
//!  18  the faulting leaf keeps its call-stack frame (no debug inlining)
//!  19  an unused overflowing binding panics unless checks are disabled
//!  20  overflow inside an `async fn` faults its task
//!  21  overflow inside a class method
//!  22  `f64` arithmetic is unaffected
//!  23  checker rejects wrong arity / argument types / misuse of the result
//!  24  default debug and release objects reference the overflow raiser;
//!      unchecked and explicit-method-only programs do not
//!  25  division overflow (`MIN / -1`) still panics in release

use std::fs;
use std::process::Command;

use crate::support::*;

/// Build `source` in debug or release mode and run it.
/// Returns `(stdout, stderr, exited successfully)`.
fn run_mode(source: &str, release: bool) -> (String, String, bool) {
    run_policy(source, release, None)
}

fn run_policy(source: &str, release: bool, checks: Option<bool>) -> (String, String, bool) {
    let id = unique_test_id();
    let src_path = temp_path(format!("willow_overflow_{id}.wi"));
    let bin_path = temp_path(format!("willow_overflow_{id}"));
    fs::write(&src_path, source).unwrap();
    let mut args = vec!["build", &src_path, "-o", &bin_path];
    if release {
        args.push("--release");
    }
    if let Some(checks) = checks {
        args.push(if checks {
            "--overflow-checks=true"
        } else {
            "--overflow-checks=false"
        });
    }
    let built = Command::new(env!("CARGO_BIN_EXE_willow"))
        .args(&args)
        .output()
        .expect("failed to run compiler");
    let _ = fs::remove_file(&src_path);
    assert!(
        built.status.success(),
        "compile failed: {}",
        String::from_utf8_lossy(&built.stderr)
    );
    let out = Command::new(&bin_path)
        .output()
        .expect("failed to run binary");
    remove_output_artifacts(&bin_path);
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.success(),
    )
}

const MAX: &str = "9223372036854775807";
const MIN: &str = "-9223372036854775808";

/// `(guarded statement, debug output, release output)`. Each statement runs in
/// its own scope with a `recover()` defer, so one program covers every case.
const CASES: &[(&str, &str, &str)] = &[
    // 1
    ("println(add(max, 1));", "integer overflow: `+`", MIN),
    ("println(add(min, 0 - 1));", "integer overflow: `+`", MAX),
    // 2
    ("println(sub(min, 1));", "integer overflow: `-`", MAX),
    ("println(sub(max, 0 - 1));", "integer overflow: `-`", MIN),
    ("println(sub(0, min));", "integer overflow: `-`", MIN),
    // 3
    ("println(mul(max, 2));", "integer overflow: `*`", "-2"),
    (
        "println(mul(4294967296, 4294967296));",
        "integer overflow: `*`",
        "0",
    ),
    // 4
    ("println(mul(min, 0 - 1));", "integer overflow: `*`", MIN),
    // 5
    (
        "println(neg(min));",
        "integer overflow: negation of `i64::MIN`",
        MIN,
    ),
    (
        "println(-min);",
        "integer overflow: negation of `i64::MIN`",
        MIN,
    ),
    // 6
    ("println(pow(2, 63));", "integer overflow: `**`", MIN),
    (
        "println(pow(3, 40));",
        "integer overflow: `**`",
        "-6289078614652622815",
    ),
    ("println(pow(2, 64));", "integer overflow: `**`", "0"),
    // 7
    ("println(2 ** 63);", "integer overflow: `**`", MIN),
    ("println(max ** 2);", "integer overflow: `**`", "1"),
    // 8
    (
        "println(9223372036854775807 + 1);",
        "integer overflow: `+`",
        MIN,
    ),
    ("println(max + 1);", "integer overflow: `+`", MIN),
    (
        "println(-(0 - 9223372036854775807 - 1));",
        "integer overflow: negation of `i64::MIN`",
        MIN,
    ),
    // 9
    (
        "let mut x = max; x += 1; println(x);",
        "integer overflow: `+`",
        MIN,
    ),
    (
        "let mut x = min; x -= 1; println(x);",
        "integer overflow: `-`",
        MAX,
    ),
    (
        "let mut x = max; x *= 3; println(x);",
        "integer overflow: `*`",
        "9223372036854775805",
    ),
];

fn overflow_matrix_source() -> String {
    let mut source = String::from(
        "fn add(a: i64, b: i64) -> i64 { return a + b; }\n\
         fn sub(a: i64, b: i64) -> i64 { return a - b; }\n\
         fn mul(a: i64, b: i64) -> i64 { return a * b; }\n\
         fn neg(a: i64) -> i64 { return -a; }\n\
         fn pow(a: i64, b: i64) -> i64 { return a ** b; }\n\
         fn main() {\n\
             let max = 9223372036854775807;\n\
             let min = 0 - max - 1;\n",
    );
    for (statement, _, _) in CASES {
        source.push_str(
            "    if true {\n        \
             defer match recover() { Some(info) => println(info.message), None => {} }\n        ",
        );
        source.push_str(statement);
        source.push_str("\n    }\n");
    }
    source.push_str("    println(\"end\");\n}\n");
    source
}

fn expected(wrapped: bool) -> String {
    let mut out = String::new();
    for (_, debug, wrapped_out) in CASES {
        out.push_str(if wrapped { wrapped_out } else { debug });
        out.push('\n');
    }
    out.push_str("end\n");
    out
}

#[test]
fn integer_overflow_01_to_09_debug_panics_recoverably() {
    // Perspectives 1-9 and 11: every case is caught by its own `recover()`.
    let (out, err, ok) = run_mode(&overflow_matrix_source(), false);
    assert!(ok, "{out}\n{err}");
    assert_eq!(out, expected(false));
}

#[test]
fn integer_overflow_10_release_panics_by_default_and_opt_out_wraps() {
    let (out, err, ok) = run_mode(&overflow_matrix_source(), true);
    assert!(ok, "{out}\n{err}");
    assert_eq!(out, expected(false));
    let (out, err, ok) = run_policy(&overflow_matrix_source(), true, Some(false));
    assert!(ok, "{out}\n{err}");
    assert_eq!(out, expected(true));
}

#[test]
fn integer_overflow_11_defer_runs_before_recovery() {
    let source = "fn add(a: i64, b: i64) -> i64 {\n\
                      defer println(\"cleanup\");\n\
                      return a + b;\n\
                  }\n\
                  fn main() {\n\
                      if true {\n\
                          defer match recover() { Some(info) => println(\"recovered: \" + info.message), None => {} }\n\
                          println(add(9223372036854775807, 1));\n\
                      }\n\
                      println(\"after\");\n\
                  }\n";
    let (out, err, ok) = run_mode(source, false);
    assert!(ok, "{out}\n{err}");
    assert_eq!(out, "cleanup\nrecovered: integer overflow: `+`\nafter\n");
}

#[test]
fn integer_overflow_12_13_values_that_fit_never_panic() {
    let source = "fn add(a: i64, b: i64) -> i64 { return a + b; }\n\
                  fn sub(a: i64, b: i64) -> i64 { return a - b; }\n\
                  fn mul(a: i64, b: i64) -> i64 { return a * b; }\n\
                  fn neg(a: i64) -> i64 { return -a; }\n\
                  fn pow(a: i64, b: i64) -> i64 { return a ** b; }\n\
                  fn main() {\n\
                      let max = 9223372036854775807;\n\
                      let min = 0 - max - 1;\n\
                      println(add(max - 1, 1));\n\
                      println(sub(min + 1, 1));\n\
                      println(add(min, max));\n\
                      println(sub(0 - 1, max));\n\
                      println(mul(min, 1));\n\
                      println(mul(0, min));\n\
                      println(mul(3037000499, 3037000499));\n\
                      println(mul(0 - 4294967296, 2147483648));\n\
                      println(neg(max));\n\
                      println(pow(0 - 2, 63));\n\
                      println(pow(2, 62));\n\
                      println(pow(3, 39));\n\
                      println(pow(0 - 3, 39));\n\
                      println((0 - 2) ** 63);\n\
                      println(pow(1, max));\n\
                      println(pow(0 - 1, max));\n\
                      let mut n = 0;\n\
                      for i in (max - 3)..max { n = n + 1; }\n\
                      let mut j = max - 5;\n\
                      while j < max { j += 1; n = n + 1; }\n\
                      println(n);\n\
                      println(j);\n\
                  }\n";
    let expected = "9223372036854775807\n-9223372036854775808\n-1\n-9223372036854775808\n\
                    -9223372036854775808\n0\n9223372030926249001\n-9223372036854775808\n\
                    -9223372036854775807\n-9223372036854775808\n4611686018427387904\n\
                    4052555153018976267\n-4052555153018976267\n-9223372036854775808\n1\n-1\n\
                    8\n9223372036854775807\n";
    for (release, checks) in POLICIES {
        let (out, err, ok) = run_policy(source, *release, *checks);
        assert!(ok, "release={release}: {out}\n{err}");
        assert_eq!(out, expected, "release={release}");
    }
}

#[test]
fn integer_overflow_14_16_explicit_methods_ignore_build_mode() {
    let source = "fn show(value: Option<i64>) -> String {\n\
                      match value {\n\
                          Some(n) => { return \"Some(\" + n.to_string() + \")\"; }\n\
                          None => { return \"None\"; }\n\
                      }\n\
                  }\n\
                  fn main() {\n\
                      let max = 9223372036854775807;\n\
                      let min = 0 - max - 1;\n\
                      println(max.wrapping_add(1));\n\
                      println(min.wrapping_add(0 - 1));\n\
                      println(min.wrapping_sub(1));\n\
                      println(max.wrapping_mul(2));\n\
                      println(min.wrapping_mul(0 - 1));\n\
                      println(min.wrapping_neg());\n\
                      println(5.wrapping_neg());\n\
                      println(40.wrapping_add(2));\n\
                      println(show(max.checked_add(1)));\n\
                      println(show(max.checked_add(0 - 1)));\n\
                      println(show(min.checked_sub(1)));\n\
                      println(show(min.checked_sub(0 - 1)));\n\
                      println(show(min.checked_mul(0 - 1)));\n\
                      println(show(3037000499.checked_mul(3037000499)));\n\
                      println(show(min.checked_neg()));\n\
                      println(show(max.checked_neg()));\n\
                      println(show(7.checked_mul(6)));\n\
                      println(max.wrapping_add(1).wrapping_sub(1));\n\
                      println(show((max - 1).wrapping_add(2).checked_sub(1)));\n\
                  }\n";
    let expected = "-9223372036854775808\n9223372036854775807\n9223372036854775807\n-2\n\
                    -9223372036854775808\n-9223372036854775808\n-5\n42\n\
                    None\nSome(9223372036854775806)\nNone\nSome(-9223372036854775807)\nNone\n\
                    Some(9223372030926249001)\nNone\nSome(-9223372036854775807)\nSome(42)\n\
                    9223372036854775807\nNone\n";
    for (release, checks) in POLICIES {
        let (out, err, ok) = run_policy(source, *release, *checks);
        assert!(ok, "release={release}: {out}\n{err}");
        assert_eq!(out, expected, "release={release}");
    }
}

#[test]
fn integer_overflow_17_18_uncaught_reports_location_and_frame() {
    let source = "fn d(a: i64, b: i64) -> i64 { return a * b; }\n\
                  fn mid(a: i64) -> i64 { return d(a, a) + 1; }\n\
                  fn main() {\n\
                      println(\"start\");\n\
                      println(mid(4294967296));\n\
                  }\n";
    let (out, err, ok) = run_mode(source, false);
    assert!(!ok, "debug overflow must exit non-zero: {out}");
    assert_eq!(out, "start\n");
    assert!(
        err.contains("runtime panic: integer overflow: `*` at "),
        "{err}"
    );
    assert!(err.contains(".wi:1:40"), "location of `a * b`: {err}");
    assert!(err.contains("0: d at "), "leaf frame must survive: {err}");
    assert!(err.contains("1: mid at "), "{err}");

    let (out, err, ok) = run_mode(source, true);
    assert!(!ok, "release overflow must exit non-zero: {out}");
    assert_eq!(out, "start\n");
    assert!(
        err.contains("runtime panic: integer overflow: `*` at "),
        "{err}"
    );
    assert!(err.contains(".wi:1:40"), "location of `a * b`: {err}");

    let (out, err, ok) = run_policy(source, true, Some(false));
    assert!(ok, "unchecked release wraps: {out}\n{err}");
    assert_eq!(out, "start\n1\n");
}

#[test]
fn integer_overflow_19_unused_binding_is_checked_by_default() {
    let source = "fn main() {\n\
                      let max = 9223372036854775807;\n\
                      if true {\n\
                          defer match recover() { Some(info) => println(info.message), None => {} }\n\
                          let unused = max + 1;\n\
                          println(\"not reached in debug\");\n\
                      }\n\
                      println(\"end\");\n\
                  }\n";
    let (out, err, ok) = run_mode(source, false);
    assert!(ok, "{out}\n{err}");
    assert_eq!(out, "integer overflow: `+`\nend\n");
    let (out, err, ok) = run_mode(source, true);
    assert!(ok, "{out}\n{err}");
    assert_eq!(out, "integer overflow: `+`\nend\n");
    let (out, err, ok) = run_policy(source, true, Some(false));
    assert!(ok, "{out}\n{err}");
    assert_eq!(out, "not reached in debug\nend\n");
}

#[test]
fn integer_overflow_20_async_task_faults() {
    let source = "async fn bump(a: i64) -> i64 {\n\
                      return a + 1;\n\
                  }\n\
                  async fn main() {\n\
                      let task = spawn bump(9223372036854775807);\n\
                      println(await task);\n\
                  }\n";
    let (out, err, ok) = run_mode(source, false);
    assert!(!ok, "{out}");
    assert!(err.contains("integer overflow: `+` at "), "{err}");
    assert!(err.contains("async bump"), "{err}");
    let (out, err, ok) = run_mode(source, true);
    assert!(!ok, "{out}");
    assert!(err.contains("integer overflow: `+` at "), "{err}");
    let (out, err, ok) = run_policy(source, true, Some(false));
    assert!(ok, "{out}\n{err}");
    assert_eq!(out, "-9223372036854775808\n");
}

#[test]
fn integer_overflow_21_22_methods_and_floats() {
    let source = "class Counter {\n\
                      pub n: i64;\n\
                      pub fn twice(self) -> i64 { return self.n * 2; }\n\
                  }\n\
                  fn main() {\n\
                      println(new Counter(21).twice());\n\
                      let mut big = 1.0;\n\
                      for i in 0..400 { big = big * 10.0; }\n\
                      println(big > 1.0);\n\
                      println(0.0 - big < 0.0);\n\
                      if true {\n\
                          defer match recover() { Some(info) => println(info.message), None => {} }\n\
                          println(new Counter(9223372036854775807).twice());\n\
                      }\n\
                  }\n";
    let (out, err, ok) = run_mode(source, false);
    assert!(ok, "{out}\n{err}");
    assert_eq!(out, "42\ntrue\ntrue\ninteger overflow: `*`\n");
    let (out, err, ok) = run_mode(source, true);
    assert!(ok, "{out}\n{err}");
    assert_eq!(out, "42\ntrue\ntrue\ninteger overflow: `*`\n");
    let (out, err, ok) = run_policy(source, true, Some(false));
    assert!(ok, "{out}\n{err}");
    assert_eq!(out, "42\ntrue\ntrue\n-2\n");
}

#[test]
fn integer_overflow_23_checker_rejects_misuse() {
    assert_compile_error_contains(
        "fn main() { let a = 1; println(a.checked_add()); }",
        &["checked_add"],
    );
    assert_compile_error_contains(
        "fn main() { let a = 1; println(a.wrapping_add(1.5)); }",
        &["f64"],
    );
    assert_compile_error_contains(
        "fn main() { let a = 1; println(a.wrapping_neg(1)); }",
        &["wrapping_neg"],
    );
    assert_compile_error_contains(
        "fn main() { let a = 1; let b: i64 = a.checked_mul(2); println(b); }",
        &["Option"],
    );
    assert_compile_error_contains(
        "fn main() { let f = 1.0; println(f.wrapping_add(1.0)); }",
        &["wrapping_add"],
    );
}

#[test]
fn integer_overflow_24_raiser_follows_policy() {
    const CHECKED: &str = "fn add(a: i64, b: i64) -> i64 { return a + b; }\n\
                           fn main() { println(add(1, 2)); }\n";
    let raisers = |release, checks| {
        collect_codegen_events_with_overflow(CHECKED, &[], release, false, checks)
            .iter()
            .filter(|(_, name)| name == "willow_int_overflow_panic")
            .count()
    };
    assert!(raisers(false, None) > 0, "debug default is checked");
    assert!(raisers(true, None) > 0, "release default is checked");
    assert_eq!(raisers(true, Some(false)), 0, "unchecked release");

    // Generated code is linear in the number of checked sites: one raiser
    // call per site when checked, none when unchecked.
    for sites in [4, 32] {
        let mut source = String::new();
        for i in 0..sites {
            source.push_str(&format!("fn f{i}(a: i64) -> i64 {{ return a + {i}; }}\n"));
        }
        source.push_str("fn main() {\n");
        for i in 0..sites {
            source.push_str(&format!("    println(f{i}(1));\n"));
        }
        source.push_str("}\n");
        let count = |release, checks| {
            collect_codegen_events_with_overflow(&source, &[], release, false, checks)
                .iter()
                .filter(|(_, name)| name == "willow_int_overflow_panic")
                .count()
        };
        assert_eq!(count(false, None), sites, "debug sites={sites}");
        assert_eq!(count(true, None), sites, "release sites={sites}");
        assert_eq!(count(true, Some(false)), 0, "unchecked sites={sites}");
    }

    const EXPLICIT: &str = "fn f(a: i64, b: i64) -> i64 { return a.wrapping_mul(b); }\n\
                            fn main() { println(f(3, 4)); println(1.checked_add(2).is_some()); }\n";
    let explicit = compile_and_collect_relocation_targets_mode(EXPLICIT, &[], false);
    assert!(
        !explicit
            .iter()
            .any(|name| name == "willow_int_overflow_panic"),
        "explicit methods never panic: {explicit:?}"
    );
}

#[test]
fn integer_overflow_25_division_overflow_still_panics_in_release() {
    let source = "fn div(a: i64, b: i64) -> i64 { return a / b; }\n\
                  fn main() { let min = 0 - 9223372036854775807 - 1; println(div(min, 0 - 1)); }\n";
    let (out, err, ok) = run_mode(source, true);
    assert!(!ok, "{out}");
    assert!(err.contains("integer overflow"), "{err}");
}

/// Signed division truncates toward zero; remainder follows the dividend.
/// Exercise all sign pairs, small dividends, zero, exact multiples, both
/// endpoints and constant folding as well as calls with dynamic operands.
#[test]
fn integer_division_signed_matrix_both_modes() {
    let cases: &[(i64, i64, i64, i64)] = &[
        (7, 2, 3, 1),
        (-7, 2, -3, -1),
        (7, -2, -3, 1),
        (-7, -2, 3, -1),
        (1, 2, 0, 1),
        (-1, 2, 0, -1),
        (1, -2, 0, 1),
        (-1, -2, 0, -1),
        (0, 2, 0, 0),
        (0, -2, 0, 0),
        (8, 2, 4, 0),
        (-8, 2, -4, 0),
        (8, -2, -4, 0),
        (-8, -2, 4, 0),
        (i64::MIN, 1, i64::MIN, 0),
        (i64::MIN, 2, -4611686018427387904, 0),
        (i64::MIN, -2, 4611686018427387904, 0),
        (i64::MIN, i64::MAX, -1, -1),
        (i64::MAX, -1, -9223372036854775807, 0),
        (i64::MAX, i64::MIN, 0, i64::MAX),
        (i64::MIN, i64::MIN, 1, 0),
    ];
    let mut source = String::from(
        "fn div(a: i64, b: i64) -> i64 { return a / b; }\n\
         fn rem(a: i64, b: i64) -> i64 { return a % b; }\nfn main() {\n",
    );
    let mut expected = String::new();
    for &(a, b, q, r) in cases {
        source.push_str(&format!(
            "println(div({a}, {b})); println(rem({a}, {b}));\n\
             println(({a}) / ({b})); println(({a}) % ({b}));\n"
        ));
        expected.push_str(&format!("{q}\n{r}\n{q}\n{r}\n"));
    }
    source.push_str("}\n");
    // The lexer accepts positive i64 literals; construct MIN without an out-of-range token.
    let source = source.replace("-9223372036854775808", "(0 - 9223372036854775807 - 1)");
    for release in [false, true] {
        let (out, err, ok) = run_mode(&source, release);
        assert!(ok, "release={release}: {out}\n{err}");
        assert_eq!(out, expected, "release={release}");
    }
}

#[test]
fn integer_division_faults_recover_in_both_modes() {
    let mut source = String::from(
        "fn div(a: i64, b: i64) -> i64 { defer println(\"cleanup\"); return a / b; }\n\
         fn rem(a: i64, b: i64) -> i64 { defer println(\"cleanup\"); return a % b; }\n\
         fn main() {\n",
    );
    let mut expected = String::new();
    for (expression, message, cleanup) in [
        (
            "div((0 - 9223372036854775807 - 1), -1)",
            "integer overflow: `i64::MIN / -1`",
            true,
        ),
        (
            "rem((0 - 9223372036854775807 - 1), -1)",
            "integer overflow: `i64::MIN % -1`",
            true,
        ),
        ("div(7, 0)", "division by zero", true),
        ("rem(-7, 0)", "remainder by zero", true),
        (
            "(0 - 9223372036854775807 - 1) / (-1)",
            "integer overflow: `i64::MIN / -1`",
            false,
        ),
        (
            "(0 - 9223372036854775807 - 1) % (-1)",
            "integer overflow: `i64::MIN % -1`",
            false,
        ),
        ("7 / 0", "division by zero", false),
        ("(-7) % 0", "remainder by zero", false),
    ] {
        source.push_str(&format!(
            "if true {{ defer match recover() {{ Some(info) => println(info.message), None => {{}} }}\n\
             println({expression}); println(\"unreachable\"); }}\n"
        ));
        if cleanup {
            expected.push_str("cleanup\n");
        }
        expected.push_str(message);
        expected.push('\n');
    }
    source.push_str("println(\"after\"); }\n");
    expected.push_str("after\n");
    for release in [false, true] {
        let (out, err, ok) = run_mode(&source, release);
        assert!(ok, "release={release}: {out}\n{err}");
        assert_eq!(out, expected, "release={release}");
    }
}

#[test]
fn integer_division_example_both_modes() {
    for release in [false, true] {
        let (out, err, ok) = run_mode(include_str!("../../example/integer_division.wi"), release);
        assert!(ok, "release={release}: {out}\n{err}");
        assert_eq!(
            out,
            "-3\n-1\n-3\n1\ninteger overflow: `i64::MIN / -1`\ninteger overflow: `i64::MIN % -1`\nafter\n"
        );
    }
}

// Explicit true/false in both profiles as well as both defaults. Each case is
// independently compiled so optimization and panic analysis see the same policy.
const POLICIES: &[(bool, Option<bool>)] = &[
    (false, None),
    (true, None),
    (false, Some(true)),
    (false, Some(false)),
    (true, Some(true)),
    (true, Some(false)),
];

#[test]
fn overflow_override_arithmetic_matrix() {
    for &(release, checks) in POLICIES {
        let (out, err, ok) = run_policy(&overflow_matrix_source(), release, checks);
        assert!(ok, "release={release} checks={checks:?}: {err}");
        assert_eq!(
            out,
            expected(!checks.unwrap_or(true)),
            "release={release} checks={checks:?}"
        );
    }
}

#[test]
fn overflow_override_unused_expressions_cleanup_and_callers() {
    let statements = [
        "max + 1;",
        "min - 1;",
        "max * 2;",
        "2 ** 63;",
        "-min;",
        "let unused = max + 1;",
        "unused_leaf(max);",
        "let mut x = max; x += 1;",
        "let mut x = min; x -= 1;",
        "let mut x = max; x *= 2;",
        "let c = new Counter(max); c.bump();",
        "let a = [max]; a[0] += 1;",
        "let c = new Counter(max); c.n += 1;",
        "let f = |a: i64| a + 1; f(max);",
        "let f = |a: i64| -a; f(min);",
        "call_value(increment, max);",
    ];
    let mut source = String::from(
        r#"
fn unused_leaf(a: i64) { a + 1; }
fn increment(a: i64) -> i64 { return a + 1; }
fn call_value(f: fn(i64) -> i64, a: i64) -> i64 { return f(a); }
class Counter {
    pub n: i64;
    pub fn bump(self) -> i64 { return self.n + 1; }
}
fn main() {
    let max = 9223372036854775807;
    let min = -9223372036854775808;
"#,
    );
    for statement in statements {
        source.push_str("if true { defer match recover() { Some(info) => println(info.message), None => {} } defer println(\"cleanup\"); ");
        source.push_str(statement);
        source.push_str(" println(\"continued\"); }\n");
    }
    source.push_str("println(\"done\"); }");
    for &(release, checks) in POLICIES {
        let checked = checks.unwrap_or(true);
        let (out, err, ok) = run_policy(&source, release, checks);
        assert!(ok, "release={release} checks={checks:?}: {err}");
        assert_eq!(out.matches("cleanup\n").count(), statements.len(), "{out}");
        assert_eq!(
            out.matches("integer overflow:").count(),
            if checked { statements.len() } else { 0 },
            "{out}"
        );
        assert_eq!(
            out.matches("continued\n").count(),
            if checked { 0 } else { statements.len() },
            "{out}"
        );
        assert!(out.ends_with("done\n"), "{out}");
    }
}

#[test]
fn overflow_override_keeps_other_guards_and_covers_shifts() {
    let source = r#"
fn shl(a: i64, b: i64) -> i64 { return a << b; }
fn shr(a: i64, b: i64) -> i64 { return a >> b; }
fn div(a: i64, b: i64) -> i64 { return a / b; }
fn rem(a: i64, b: i64) -> i64 { return a % b; }
fn pow(a: i64, b: i64) -> i64 { return a ** b; }
fn main() {
    let min = -9223372036854775808;
    if true { defer match recover() { Some(_) => println("div zero"), None => {} } div(1, 0); }
    if true { defer match recover() { Some(_) => println("div overflow"), None => {} } div(min, -1); }
    if true { defer match recover() { Some(_) => println("rem zero"), None => {} } rem(1, 0); }
    if true { defer match recover() { Some(_) => println("rem overflow"), None => {} } rem(min, -1); }
    if true { defer match recover() { Some(_) => println("negative exponent"), None => {} } pow(2, -1); }
    if true { defer match recover() { Some(_) => println("bounds"), None => {} } let a = [1]; println(a[1]); }
    if true { defer match recover() { Some(_) => println("left shift"), None => {} } println(shl(1, 64)); }
    if true { defer match recover() { Some(_) => println("right shift"), None => {} } println(shr(-256, 65)); }
    if true { defer match recover() { Some(_) => println("unused shift"), None => {} } 1 << 64; println("after shift"); }
    if true { defer match recover() { Some(_) => println("narrow overflow"), None => {} } let mut x: i8 = 127; x += 1; println(x); }
    println(3 << 62);
    println(1.5 * 2.0);
    println(true && false || true);
}
"#;
    for &(release, checks) in POLICIES {
        let (out, err, ok) = run_policy(source, release, checks);
        assert!(ok, "release={release} checks={checks:?}: {err}");
        let shifts = if checks == Some(false) {
            "1\n-128\nafter shift\n-128\n"
        } else {
            "left shift\nright shift\nunused shift\nnarrow overflow\n"
        };
        assert_eq!(
            out,
            format!(
                "div zero\ndiv overflow\nrem zero\nrem overflow\nnegative exponent\nbounds\n{shifts}-4611686018427387904\n3.0\ntrue\n"
            )
        );
    }
}

#[test]
fn overflow_override_async_fault_and_uncaught_location() {
    let source = "async fn bump(a: i64) -> i64 { return a + 1; } async fn main() { println(await bump(9223372036854775807)); }";
    for &(release, checks) in POLICIES {
        let (out, err, ok) = run_policy(source, release, checks);
        if checks.unwrap_or(true) {
            assert!(!ok, "{out}");
            assert!(err.contains("integer overflow: `+` at "), "{err}");
            assert!(err.contains(".wi:1:"), "{err}");
        } else {
            assert!(ok, "{err}");
            assert_eq!(out, "-9223372036854775808\n");
        }
    }
}

#[test]
fn overflow_override_codegen_counts_are_linear() {
    for sites in [1, 4, 32] {
        // One live arithmetic site and one unused expression per function;
        // calls make the functions reachable while checked faults prevent inlining.
        let mut source = String::new();
        for i in 0..sites {
            source.push_str(&format!(
                "fn f{i}(a: i64) -> i64 {{ a * 2; return a + {i}; }}\n"
            ));
        }
        source.push_str("fn main() {\n");
        for i in 0..sites {
            source.push_str(&format!("println(f{i}(1));\n"));
        }
        source.push('}');
        for &(release, checks) in &[(false, Some(false)), (true, Some(true))] {
            let events = collect_codegen_events_with_overflow(&source, &[], release, false, checks);
            let count = events
                .iter()
                .filter(|(_, name)| name == "willow_int_overflow_panic")
                .count();
            assert_eq!(
                count,
                if checks == Some(true) { sites * 2 } else { 0 },
                "sites={sites} release={release}"
            );
        }
    }
}

#[test]
fn overflow_override_imports_transitive_recovery_and_run_command() {
    let root = std::env::temp_dir().join(format!("willow_overflow_modules_{}", unique_test_id()));
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("math.wi"),
        "pub fn add(a: i64) -> i64 { return a + 1; }",
    )
    .unwrap();
    fs::write(
        root.join("main.wi"),
        r#"
import math;
fn relay(a: i64) -> i64 { defer println("relay cleanup"); return math::add(a); }
fn main() {
    if true {
        defer match recover() { Some(info) => println(info.message), None => {} }
        println(relay(9223372036854775807));
    }
    println("done");
}
"#,
    )
    .unwrap();
    for (mode, checks, expected) in [
        (
            "--release",
            "true",
            "relay cleanup\ninteger overflow: `+`\ndone\n",
        ),
        (
            "--debug",
            "false",
            "relay cleanup\n-9223372036854775808\ndone\n",
        ),
        (
            "--release",
            "false",
            "relay cleanup\n-9223372036854775808\ndone\n",
        ),
        (
            "--debug",
            "true",
            "relay cleanup\ninteger overflow: `+`\ndone\n",
        ),
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_willow"))
            .arg("run")
            .arg(root.join("main.wi"))
            .args([mode, "--overflow-checks", checks])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&result.stdout),
            expected,
            "{mode} checks={checks}"
        );
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn overflow_override_example_runs_in_all_policies() {
    let source = include_str!("../../example/integer_overflow.wi");
    for &(release, checks) in POLICIES {
        let (out, err, ok) = run_policy(source, release, checks);
        assert!(ok, "{err}");
        assert!(
            out.starts_with("-9223372036854775808\n9223372036854775807\n-2\n"),
            "{out}"
        );
        let end = if checks.unwrap_or(true) {
            "recovered: integer overflow: `+`\ndone\n"
        } else {
            "-9223372036854775808\nno overflow\ndone\n"
        };
        assert!(out.ends_with(end), "{out}");
    }
}
