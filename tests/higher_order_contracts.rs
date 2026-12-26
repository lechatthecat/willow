#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

//! Effect contracts over higher-order calls: each function parameter that a
//! body calls stays open until a caller supplies a concrete function value,
//! within one file, across modules, and under a Willow lock.
use std::{fs, path::PathBuf, process::Command};

const UTIL: &str = r#"module util;
pub fn apply(f: fn(i64) -> i64, x: i64) -> i64 { return f(x); }
pub fn twice(f: fn(i64) -> i64, x: i64) -> i64 { return apply(f, apply(f, x)); }
pub fn gapply<T>(f: fn(T) -> T, x: T) -> T { return f(x); }
pub fn ignore(f: fn(i64) -> i64, x: i64) -> i64 { return x; }
pub fn logged(f: fn(i64) -> i64, x: i64) -> i64 { println(x); return f(x); }
pub fn keep(f: fn(i64) -> i64, x: i64) -> i64 { let g = f; return g(x); }
pub fn pick(f: fn(i64) -> i64, g: fn(i64) -> i64, x: i64) -> i64 { return g(x); }
pub fn make(n: i64) -> fn(i64) -> i64 { return |v: i64| v + n; }
pub fn loud() -> fn(i64) -> i64 { return |v: i64| { println(v); return v; }; }
pub class Runner { pub n: i64; pub fn run(self, f: fn(i64) -> i64) -> i64 { return f(self.n); } }
pub fn pass(f: fn(i64) -> i64) -> fn(i64) -> i64 { return f; }
pub fn wrap(f: fn(i64) -> i64) -> fn(i64) -> i64 { return |v: i64| f(v); }
pub fn wrap2(f: fn(i64) -> i64, g: fn(i64) -> i64) -> fn(i64) -> i64 { return |v: i64| g(v) + 1; }
pub fn inc(v: i64) -> i64 { return v + 1; }
pub fn named() -> fn(i64) -> i64 { return inc; }
pub fn caller() -> fn(fn(i64) -> i64) -> i64 { return |h: fn(i64) -> i64| h(1); }
pub fn capture(f: fn(i64) -> i64) -> fn(fn(i64) -> i64) -> i64 { return |h: fn(i64) -> i64| h(f(1)); }
"#;

const LOUD: &str = "|v: i64| { println(v); return v; }";

struct Fixture(PathBuf);
impl Fixture {
    fn new(main: &str, util: bool) -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "willow-higher-order-contracts-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("main.wi"), main).unwrap();
        if util {
            fs::write(root.join("util.wi"), UTIL).unwrap();
        }
        Self(root)
    }
    fn check(&self) -> (bool, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(&self.0)
            .args(["check", "main.wi"])
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.success(), text)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Copy, Debug)]
enum Expect {
    Ok,
    /// The contract is broken by a concrete function value, named by caller.
    Violated(&'static str),
    /// The contract depends on a function value the compiler cannot see.
    Unproven(&'static str),
    /// A waiting function value is reachable while a lock is held.
    LockWait,
}

fn assert_case(name: &str, main: &str, util: bool, expect: Expect) {
    let (ok, text) = Fixture::new(main, util).check();
    match expect {
        Expect::Ok => assert!(ok && text.contains("check ok"), "{name}: {text}"),
        Expect::Violated(function) => {
            assert!(!ok, "{name}: {text}");
            assert!(
                text.contains(&format!("violated by `{function}`")),
                "{name}: {text}"
            );
            assert!(
                text.contains("certainty: compiler-proven"),
                "{name}: {text}"
            );
            assert!(!text.contains("cannot be proven"), "{name}: {text}");
            assert_eq!(
                text.matches("error[E2610]").count(),
                1,
                "{name}: unrelated callers must not acquire the violation: {text}"
            );
        }
        Expect::Unproven(function) => {
            assert!(!ok, "{name}: {text}");
            assert!(
                text.contains(&format!("cannot be proven for `{function}`")),
                "{name}: {text}"
            );
            assert!(!text.contains("violated by"), "{name}: {text}");
        }
        Expect::LockWait => {
            assert!(!ok, "{name}: {text}");
            assert!(text.contains("E2604"), "{name}: {text}");
            assert!(
                text.contains("certainty: compiler-proven"),
                "{name}: {text}"
            );
        }
    }
}

const APPLY: &str = "fn apply(f: fn(i64) -> i64, x: i64) -> i64 { return f(x); }\n";

#[test]
fn higher_order_contracts_single_file() {
    use Expect::{Ok, Violated};
    let cases: Vec<(&str, String, Expect)> = vec![
        (
            "callback_without_io_in_caller",
            "fn apply(f: fn(i64) -> i64, x: i64) -> i64 { f(x) }\n\
                 @effects(no_io)\nfn clean(x: i64) -> i64 { apply(|v| v + 1, x) }\n\
                 fn other(x: i64) -> i64 { apply(|v| { println(v); v + 2 }, x) }\n\
                 fn main() { println(clean(1) + other(1)); }\n"
                .to_string(),
            Ok,
        ),
        (
            "callback_with_io_breaks_its_own_caller",
            "fn apply(f: fn(i64) -> i64, x: i64) -> i64 { f(x) }\n\
                 @effects(no_io)\nfn clean(x: i64) -> i64 { apply(|v| v + 1, x) }\n\
                 @effects(no_io)\nfn other(x: i64) -> i64 { apply(|v| { println(v); v + 2 }, x) }\n\
                 fn main() { println(clean(1) + other(1)); }\n"
                .to_string(),
            Violated("other"),
        ),
        (
            "nested_forwarding",
            format!(
                "{APPLY}fn twice(f: fn(i64) -> i64, x: i64) -> i64 {{ return apply(f, apply(f, x)); }}\n\
                 @effects(no_io) fn clean(x: i64) -> i64 {{ return twice(|v: i64| v + 1, x); }}\n\
                 fn noisy(x: i64) -> i64 {{ return twice({LOUD}, x); }}\n\
                 fn main() {{ println(clean(1) + noisy(1)); }}\n"
            ),
            Ok,
        ),
        (
            "nested_forwarding_violation",
            format!(
                "{APPLY}fn twice(f: fn(i64) -> i64, x: i64) -> i64 {{ return apply(f, apply(f, x)); }}\n\
                 @effects(no_io) fn other(x: i64) -> i64 {{ return twice({LOUD}, x); }}\n\
                 fn main() {{ println(other(1)); }}\n"
            ),
            Violated("other"),
        ),
        (
            "returned_closure",
            format!(
                "{APPLY}fn make(n: i64) -> fn(i64) -> i64 {{ return |v: i64| v + n; }}\n\
                 fn loud() -> fn(i64) -> i64 {{ return {LOUD}; }}\n\
                 @effects(no_io) fn clean(x: i64) -> i64 {{ return apply(make(1), x); }}\n\
                 fn main() {{ println(clean(1) + apply(loud(), 2)); }}\n"
            ),
            Ok,
        ),
        (
            "returned_closure_violation",
            format!(
                "{APPLY}fn loud() -> fn(i64) -> i64 {{ return {LOUD}; }}\n\
                 @effects(no_io) fn other(x: i64) -> i64 {{ return apply(loud(), x); }}\n\
                 fn main() {{ println(other(1)); }}\n"
            ),
            Violated("other"),
        ),
        (
            "closure_stored_then_passed",
            format!(
                "{APPLY}@effects(no_io) fn clean(x: i64) -> i64 {{ let f = |v: i64| v * 2; return apply(f, x); }}\n\
                 fn main() {{ let g = {LOUD}; println(clean(1) + apply(g, 1)); }}\n"
            ),
            Ok,
        ),
        (
            "closure_stored_then_passed_violation",
            format!(
                "{APPLY}@effects(no_io) fn other(x: i64) -> i64 {{ let f = {LOUD}; return apply(f, x); }}\n\
                 fn main() {{ println(other(1)); }}\n"
            ),
            Violated("other"),
        ),
        (
            "generic_callback",
            "fn gapply<T>(f: fn(T) -> T, x: T) -> T { return f(x); }\n\
             @effects(no_io) fn clean(x: i64) -> i64 { return gapply(|v: i64| v + 1, x); }\n\
             fn main() { println(clean(1) + gapply(|v: i64| { println(v); return v; }, 2)); }\n"
                .to_string(),
            Ok,
        ),
        (
            "generic_callback_violation",
            format!(
                "fn gapply<T>(f: fn(T) -> T, x: T) -> T {{ return f(x); }}\n\
                 @effects(no_io) fn other(x: i64) -> i64 {{ return gapply({LOUD}, x); }}\n\
                 fn main() {{ println(other(1)); }}\n"
            ),
            Violated("other"),
        ),
        (
            "named_function_value",
            format!(
                "{APPLY}fn inc(v: i64) -> i64 {{ return v + 1; }}\nfn say(v: i64) -> i64 {{ println(v); return v; }}\n\
                 @effects(no_io) fn clean(x: i64) -> i64 {{ return apply(inc, x); }}\n\
                 fn main() {{ println(clean(1) + apply(say, 1)); }}\n"
            ),
            Ok,
        ),
        (
            "named_function_value_violation",
            format!(
                "{APPLY}fn say(v: i64) -> i64 {{ println(v); return v; }}\n\
                 @effects(no_io) fn other(x: i64) -> i64 {{ return apply(say, x); }}\n\
                 fn main() {{ println(other(1)); }}\n"
            ),
            Violated("other"),
        ),
        (
            "unused_parameter_hole",
            format!(
                "fn ignore(f: fn(i64) -> i64, x: i64) -> i64 {{ return x; }}\n\
                 @effects(no_io) fn clean(x: i64) -> i64 {{ return ignore({LOUD}, x); }}\n\
                 fn main() {{ println(clean(1)); }}\n"
            ),
            Ok,
        ),
        (
            "two_holes_only_called_one_counts",
            format!(
                "fn pick(f: fn(i64) -> i64, g: fn(i64) -> i64, x: i64) -> i64 {{ return g(x); }}\n\
                 @effects(no_io) fn clean(x: i64) -> i64 {{ return pick({LOUD}, |v: i64| v, x); }}\n\
                 @effects(no_io) fn other(x: i64) -> i64 {{ return pick(|v: i64| v, {LOUD}, x); }}\n\
                 fn main() {{ println(clean(1) + other(1)); }}\n"
            ),
            Violated("other"),
        ),
        (
            "recursive_forwarding",
            format!(
                "fn walk(f: fn(i64) -> i64, n: i64) -> i64 {{ if n == 0 {{ return f(0); }} return walk(f, n - 1); }}\n\
                 @effects(no_io) fn clean(x: i64) -> i64 {{ return walk(|v: i64| v + 1, x); }}\n\
                 fn main() {{ println(clean(3) + walk({LOUD}, 2)); }}\n"
            ),
            Ok,
        ),
        (
            "recursive_forwarding_violation",
            format!(
                "fn walk(f: fn(i64) -> i64, n: i64) -> i64 {{ if n == 0 {{ return f(0); }} return walk(f, n - 1); }}\n\
                 @effects(no_io) fn other(x: i64) -> i64 {{ return walk({LOUD}, x); }}\n\
                 fn main() {{ println(other(3)); }}\n"
            ),
            Violated("other"),
        ),
        (
            "unrelated_calls_before_and_after",
            format!(
                "{APPLY}fn pure(v: i64) -> i64 {{ return v * 3; }}\n\
                 @effects(no_io) fn clean(x: i64) -> i64 {{ let a = pure(x); let b = apply(|v: i64| v + a, x); return pure(b); }}\n\
                 fn main() {{ println(apply({LOUD}, 1)); println(clean(1)); println(apply({LOUD}, 2)); }}\n"
            ),
            Ok,
        ),
        (
            "direct_io_beside_callback",
            format!(
                "{APPLY}@effects(no_io) fn other(x: i64) -> i64 {{ println(x); return apply(|v: i64| v + 1, x); }}\n\
                 fn main() {{ println(other(1)); }}\n"
            ),
            Violated("other"),
        ),
        (
            "interface_dispatch",
            format!(
                "interface Step {{ fn step(self, v: i64) -> i64; }}\n\
                 class Quiet implements Step {{ pub fn step(self, v: i64) -> i64 {{ return v + 1; }} }}\n\
                 fn run(s: Step, f: fn(i64) -> i64, x: i64) -> i64 {{ return f(s.step(x)); }}\n\
                 @effects(no_io) fn clean(x: i64) -> i64 {{ return run(new Quiet(), |v: i64| v, x); }}\n\
                 fn main() {{ println(clean(1) + run(new Quiet(), {LOUD}, 1)); }}\n"
            ),
            Ok,
        ),
        (
            "callback_parameter_of_public_root",
            format!(
                "{APPLY}@effects(no_io) pub fn relay(f: fn(i64) -> i64) -> i64 {{ return apply(f, 1); }}\n\
                 fn main() {{ println(relay(|v: i64| v)); }}\n"
            ),
            Ok,
        ),
    ];
    for (name, main, expect) in cases {
        assert_case(name, &main, false, expect);
    }
}

#[test]
fn higher_order_contracts_across_modules() {
    use Expect::{Ok, Unproven, Violated};
    let cases: Vec<(&str, String, Expect)> = vec![
        (
            "imported_apply",
            "import util::apply;\n\
             @effects(no_io) fn clean(x: i64) -> i64 { return apply(|v: i64| v + 1, x); }\n\
             fn main() { println(clean(1)); }\n"
                .to_string(),
            Ok,
        ),
        (
            "imported_apply_violation",
            format!(
                "import util::apply;\n\
                 @effects(no_io) fn other(x: i64) -> i64 {{ return apply({LOUD}, x); }}\n\
                 fn main() {{ println(other(1)); }}\n"
            ),
            Violated("other"),
        ),
        (
            "imported_nested",
            "import util::twice;\n\
             @effects(no_io) fn clean(x: i64) -> i64 { return twice(|v: i64| v + 1, x); }\n\
             fn main() { println(clean(1)); }\n"
                .to_string(),
            Ok,
        ),
        (
            "imported_nested_violation",
            format!(
                "import util::twice;\n\
                 @effects(no_io) fn other(x: i64) -> i64 {{ return twice({LOUD}, x); }}\n\
                 fn main() {{ println(other(1)); }}\n"
            ),
            Violated("other"),
        ),
        (
            "imported_generic",
            "import util::gapply;\n\
             @effects(no_io) fn clean(x: i64) -> i64 { return gapply(|v: i64| v + 1, x); }\n\
             fn main() { println(clean(1)); }\n"
                .to_string(),
            Ok,
        ),
        (
            "imported_generic_violation",
            format!(
                "import util::gapply;\n\
                 @effects(no_io) fn other(x: i64) -> i64 {{ return gapply({LOUD}, x); }}\n\
                 fn main() {{ println(other(1)); }}\n"
            ),
            Violated("other"),
        ),
        (
            "imported_unused_hole",
            format!(
                "import util::ignore;\n\
                 @effects(no_io) fn clean(x: i64) -> i64 {{ return ignore({LOUD}, x); }}\n\
                 fn main() {{ println(clean(1)); }}\n"
            ),
            Ok,
        ),
        (
            "imported_own_io",
            "import util::logged;\n\
             @effects(no_io) fn clean(x: i64) -> i64 { return logged(|v: i64| v + 1, x); }\n\
             fn main() { println(clean(1)); }\n"
                .to_string(),
            Violated("clean"),
        ),
        (
            "imported_alias_inside_dependency",
            "import util::keep;\n\
             @effects(no_io) fn clean(x: i64) -> i64 { return keep(|v: i64| v + 1, x); }\n\
             fn main() { println(clean(1)); }\n"
                .to_string(),
            Ok,
        ),
        (
            "imported_two_holes",
            format!(
                "import util::pick;\n\
                 @effects(no_io) fn clean(x: i64) -> i64 {{ return pick({LOUD}, |v: i64| v, x); }}\n\
                 fn main() {{ println(clean(1)); }}\n"
            ),
            Ok,
        ),
        (
            "imported_two_holes_violation",
            format!(
                "import util::pick;\n\
                 @effects(no_io) fn other(x: i64) -> i64 {{ return pick(|v: i64| v, {LOUD}, x); }}\n\
                 fn main() {{ println(other(1)); }}\n"
            ),
            Violated("other"),
        ),
        (
            "imported_through_local_relay",
            "import util::apply;\n\
             fn relay(f: fn(i64) -> i64) -> i64 { return apply(f, 1); }\n\
             @effects(no_io) fn clean(x: i64) -> i64 { return relay(|v: i64| v + x); }\n\
             fn main() { println(clean(1)); }\n"
                .to_string(),
            Ok,
        ),
        (
            "imported_stored_closure",
            "import util::apply;\n\
             @effects(no_io) fn clean(x: i64) -> i64 { let f = |v: i64| v + 1; return apply(f, x); }\n\
             fn main() { println(clean(1)); }\n"
                .to_string(),
            Ok,
        ),
        (
            "imported_named_function",
            "import util::apply;\n\
             fn inc(v: i64) -> i64 { return v + 1; }\n\
             @effects(no_io) fn clean(x: i64) -> i64 { return apply(inc, x); }\n\
             fn main() { println(clean(1)); }\n"
                .to_string(),
            Ok,
        ),
        (
            "qualified_module_call",
            "import util;\n\
             @effects(no_io) fn clean(x: i64) -> i64 { return util::apply(|v: i64| v + 1, x); }\n\
             fn main() { println(clean(1)); }\n"
                .to_string(),
            Ok,
        ),
        (
            "qualified_module_call_violation",
            format!(
                "import util;\n\
                 @effects(no_io) fn other(x: i64) -> i64 {{ return util::apply({LOUD}, x); }}\n\
                 fn main() {{ println(other(1)); }}\n"
            ),
            Violated("other"),
        ),
        (
            "imported_method",
            "import util::Runner;\n\
             @effects(no_io) fn clean(x: i64) -> i64 { let r = new Runner(x); return r.run(|v: i64| v + 1); }\n\
             fn main() { println(clean(1)); }\n"
                .to_string(),
            Ok,
        ),
        (
            "imported_method_violation",
            format!(
                "import util::Runner;\n\
                 @effects(no_io) fn other(x: i64) -> i64 {{ let r = new Runner(x); return r.run({LOUD}); }}\n\
                 fn main() {{ println(other(1)); }}\n"
            ),
            Violated("other"),
        ),
        (
            "public_root_parameter_into_dependency",
            "import util::apply;\n\
             @effects(no_io) pub fn relay(f: fn(i64) -> i64) -> i64 { return apply(f, 1); }\n\
             fn main() { println(relay(|v: i64| v)); }\n"
                .to_string(),
            Ok,
        ),
        (
            "public_root_parameter_with_io",
            "import util::apply;\n\
             @effects(no_io) pub fn relay(f: fn(i64) -> i64) -> i64 { return apply(f, 1); }\n\
             fn main() { println(relay(|v: i64| { println(v); return v; })); }\n"
                .to_string(),
            Unproven("relay"),
        ),
    ];
    for (name, main, expect) in cases {
        assert_case(name, &main, true, expect);
    }
}

/// Function values returned by a callable of another module: closed
/// closures, the argument passed through, closures over the call's
/// arguments, and closures that invoke their own parameters.
#[test]
fn higher_order_contracts_returned_across_modules() {
    use Expect::{Ok, Violated};
    let case = |imports: &str, contract: &str, body: String| {
        format!(
            "{imports}\n@effects(no_io) fn {contract}(x: i64) -> i64 {{ {body} }}\n\
             fn main() {{ println({contract}(1)); }}\n"
        )
    };
    let cases: Vec<(&str, String, Expect)> = vec![
        (
            "closed_closure",
            case(
                "import util::make;\nimport util::apply;",
                "clean",
                "let f = make(1); return apply(f, x);".into(),
            ),
            Ok,
        ),
        (
            "closed_closure_violation",
            case(
                "import util::loud;\nimport util::apply;",
                "other",
                "let f = loud(); return apply(f, x);".into(),
            ),
            Violated("other"),
        ),
        (
            "named_function_returned",
            case(
                "import util::named;",
                "clean",
                "let f = named(); return f(x);".into(),
            ),
            Ok,
        ),
        (
            "argument_passed_through",
            case(
                "import util::pass;",
                "clean",
                "let f = pass(|v: i64| v + 1); return f(x);".into(),
            ),
            Ok,
        ),
        (
            "argument_passed_through_violation",
            case(
                "import util::pass;",
                "other",
                format!("let f = pass({LOUD}); return f(x);"),
            ),
            Violated("other"),
        ),
        (
            "closure_over_argument",
            case(
                "import util::wrap;",
                "clean",
                "let f = wrap(|v: i64| v + 1); return f(x);".into(),
            ),
            Ok,
        ),
        (
            "closure_over_argument_violation",
            case(
                "import util::wrap;",
                "other",
                format!("let f = wrap({LOUD}); return f(x);"),
            ),
            Violated("other"),
        ),
        (
            "closure_over_argument_nested",
            case(
                "import util::wrap;\nimport util::apply;",
                "clean",
                "return apply(wrap(wrap(|v: i64| v + 1)), x);".into(),
            ),
            Ok,
        ),
        (
            "closure_over_argument_nested_violation",
            case(
                "import util::wrap;\nimport util::apply;",
                "other",
                format!("return apply(wrap(wrap({LOUD})), x);"),
            ),
            Violated("other"),
        ),
        (
            "closure_ignores_one_argument",
            case(
                "import util::wrap2;",
                "clean",
                format!("let f = wrap2({LOUD}, |v: i64| v); return f(x);"),
            ),
            Ok,
        ),
        (
            "closure_uses_other_argument",
            case(
                "import util::wrap2;",
                "other",
                format!("let f = wrap2(|v: i64| v, {LOUD}); return f(x);"),
            ),
            Violated("other"),
        ),
        (
            "closure_invokes_own_parameter",
            case(
                "import util::caller;",
                "clean",
                "let f = caller(); return f(|v: i64| v);".into(),
            ),
            Ok,
        ),
        (
            "closure_invokes_own_parameter_violation",
            case(
                "import util::caller;",
                "other",
                format!("let f = caller(); return f({LOUD});"),
            ),
            Violated("other"),
        ),
        (
            "closure_invokes_both_parameters",
            case(
                "import util::capture;",
                "clean",
                "let f = capture(|v: i64| v); return f(|v: i64| v + x);".into(),
            ),
            Ok,
        ),
        (
            "closure_invokes_both_parameters_violation",
            case(
                "import util::capture;",
                "other",
                format!("let f = capture({LOUD}); return f(|v: i64| v);"),
            ),
            Violated("other"),
        ),
    ];
    for (name, main, expect) in cases {
        assert_case(name, &main, true, expect);
    }
}

#[test]
fn higher_order_lock_judgment() {
    let wait = "fn slow(x: i64) -> i64 { let ch = Channel<i64>::new(); return ch.recv(); }\n";
    let safe = "fn safe(x: i64) -> i64 { return x; }\n";
    for (name, main, util, expect) in [
        (
            "local_pure_callback_under_lock",
            format!(
                "{APPLY}{safe}{wait}fn elsewhere() -> i64 {{ return apply(slow, 2); }}\n\
                 fn main() {{ let m = Mutex::new(0); lock m as v {{ let r = apply(safe, 1); }} }}\n"
            ),
            false,
            Expect::Ok,
        ),
        (
            "local_waiting_callback_under_lock",
            format!(
                "{APPLY}{wait}fn main() {{ let m = Mutex::new(0); lock m as v {{ let r = apply(slow, 1); }} }}\n"
            ),
            false,
            Expect::LockWait,
        ),
        (
            "imported_pure_callback_under_lock",
            format!(
                "import util::apply;\n{safe}\
                 fn main() {{ let m = Mutex::new(0); lock m as v {{ let r = apply(safe, 1); }} }}\n"
            ),
            true,
            Expect::Ok,
        ),
        (
            "imported_closure_over_waiting_argument_under_lock",
            format!(
                "import util::wrap;\n{wait}\
                 fn main() {{ let m = Mutex::new(0); lock m as v {{ let f = wrap(slow); let r = f(1); }} }}\n"
            ),
            true,
            Expect::LockWait,
        ),
        (
            "imported_closure_over_pure_argument_under_lock",
            format!(
                "import util::wrap;\n{safe}\
                 fn main() {{ let m = Mutex::new(0); lock m as v {{ let f = wrap(safe); let r = f(1); }} }}\n"
            ),
            true,
            Expect::Ok,
        ),
        (
            "imported_waiting_callback_under_lock",
            format!(
                "import util::apply;\n{wait}\
                 fn main() {{ let m = Mutex::new(0); lock m as v {{ let r = apply(slow, 1); }} }}\n"
            ),
            true,
            Expect::LockWait,
        ),
    ] {
        assert_case(name, &main, util, expect);
    }
}

#[test]
fn higher_order_combined_return_variable_generic_module_controls() {
    for (callback, expect) in [
        ("|v: i64| v + 1", Expect::Ok),
        (LOUD, Expect::Violated("caller")),
    ] {
        let source = format!(
            "import util::wrap;\nimport util::gapply;\nimport util::twice;\n\
             @effects(no_io) fn caller(x: i64) -> i64 {{\n\
                 let returned = wrap({callback});\n\
                 let local = returned;\n\
                 let before = x + 3;\n\
                 let answer = twice(|v: i64| gapply(local, v), before);\n\
                 return answer - 3;\n\
             }}\nfn main() {{ println(caller(1)); }}\n"
        );
        assert_case("combined higher-order forms", &source, true, expect);
    }
}

#[test]
fn higher_order_many_returned_targets_preserve_known_effects() {
    for io in [false, true] {
        let mut source = String::new();
        for i in 0..40 {
            let effect = if io && i == 39 { "println(v);" } else { "" };
            source.push_str(&format!(
                "fn f{i}(v:i64)->i64 {{ {effect} return v+{i}; }}\n"
            ));
        }
        source.push_str("fn pick(n:i64)->fn(i64)->i64 {\n");
        for i in 0..39 {
            source.push_str(&format!("if n=={i} {{ return f{i}; }}\n"));
        }
        source.push_str("return f39; }\n@effects(no_io) fn clean(n:i64)->i64 { let f=pick(n); return f(1); }\nfn main(){println(clean(1));}\n");
        assert_case(
            "many returned targets",
            &source,
            false,
            if io {
                Expect::Unproven("clean")
            } else {
                Expect::Ok
            },
        );
    }
}

#[test]
fn higher_order_residual_return_depth_controls() {
    for depth in [8, 32] {
        for imported in [false, true] {
            for (callback, expect) in [
                ("|v: i64| v + 1", Expect::Ok),
                (LOUD, Expect::Violated("caller")),
            ] {
                let mut source = if imported {
                    "import util::wrap;\n".to_owned()
                } else {
                    "fn wrap(f: fn(i64) -> i64) -> fn(i64) -> i64 { return |v: i64| f(v); }\n"
                        .to_owned()
                };
                source.push_str("@effects(no_io) fn caller(x: i64) -> i64 {\n");
                source.push_str(&format!("let f0 = {callback};\n"));
                for level in 1..=depth {
                    source.push_str(&format!("let f{level} = wrap(f{});\n", level - 1));
                }
                source.push_str(&format!(
                    "return f{depth}(x); }}\nfn main() {{ println(caller(1)); }}\n"
                ));
                assert_case("residual return depth", &source, imported, expect);
            }
        }
    }
}
