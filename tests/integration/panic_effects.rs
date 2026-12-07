//! Panic-effect analysis — conservative may-panic analysis and fast-path coverage.

use super::support::{
    CompileWithEnv, TestProject, compile_and_collect_panic_events,
    compile_and_collect_panic_events_all, compile_and_collect_panic_events_mode,
    compile_and_collect_panic_events_with_overflow, compile_and_run_release,
    compile_and_run_with_env, compile_release_unchecked_with_compiler_env,
    compile_release_with_compiler_env, compile_with_compiler_env,
};

const PURE_RECURSION: &str = r#"
fn fib(n: i64) -> i64 {
    if n <= 1 { return n; }
    return fib(n - 1) + fib(n - 2);
}
fn main() { println(fib(10)); }
"#;

const SNAPSHOT_CHAIN: &str = r#"
fn step(n: i64) -> i64 { if n < 0 { panic("negative"); } return n + 1; }
fn chain(n: i64) -> i64 {
    let a = step(n);
    let b = step(a);
    let c = step(b);
    return c;
}
fn main() { println(chain(0)); }
"#;

#[test]
fn panic_snapshots_reduce_three_surviving_straight_line_reads() {
    for release in [false, true] {
        let optimized = compile_and_collect_panic_events_mode(SNAPSHOT_CHAIN, &[], release);
        let baseline = compile_and_collect_panic_events_mode(
            SNAPSHOT_CHAIN,
            &[("WILLOW_PANIC_SNAPSHOT_REUSE", "0")],
            release,
        );
        let count = |names: &[String]| {
            names
                .iter()
                .filter(|name| name.as_str() == "inline_panic_depth")
                .count()
        };
        assert!(count(&optimized) > 0, "may-panic calls must retain checks");
        let expected_reduction = if release { 2 } else { 0 };
        assert!(
            count(&baseline) >= count(&optimized) + expected_reduction,
            "expected stable-region read reduction, release={release}: baseline={}, optimized={}",
            count(&baseline),
            count(&optimized)
        );
    }
}

#[test]
fn panic_snapshots_do_not_add_reads_to_pure_calls() {
    // Pure only with overflow checks off: checked `+`/`-` make `fib` may-panic.
    let targets =
        compile_and_collect_panic_events_with_overflow(PURE_RECURSION, &[], true, Some(false));
    assert!(!has_target(&targets, "inline_panic_depth"));
    let targets = compile_and_collect_panic_events_mode(PURE_RECURSION, &[], false);
    assert!(has_target(&targets, "inline_panic_depth"));
}

#[test]
fn panic_snapshots_recover_then_raise_again_and_panic_in_second_call() {
    let source = r#"
fn step(n: i64) -> i64 { if n < 0 { panic("negative"); } return n + 1; }
fn active_helper() {
    defer match recover() {
        Some(_) => {
            println(step(1));
            if true {
                defer match recover() { Some(info) => println(info.message), None => {} }
                println(step(2));
                println(step(-1));
                println(999);
            }
            println(step(3));
        },
        None => {}
    }
    panic("outer");
}
fn main() { active_helper(); println(42); }
"#;
    for reuse in ["0", "1"] {
        let (out, ok) = compile_and_run_with_env(source, &[("WILLOW_PANIC_SNAPSHOT_REUSE", reuse)]);
        assert!(ok, "{out}");
        assert_eq!(out, "2\n3\nnegative\n4\n42\n");
    }
    let (out, ok) = compile_and_run_release(source);
    assert!(ok, "{out}");
    assert_eq!(out, "2\n3\nnegative\n4\n42\n");
}

#[test]
fn panic_snapshots_preserve_control_flow_and_active_panic_entry() {
    let fixtures = [
        (
            r#"
fn step(n: i64) -> i64 { if n < 0 { panic("negative"); } return n + 1; }
fn choose(flag: bool) -> i64 {
    let mut value = 0;
    if flag { value = step(1); } else { value = step(2); value = step(value); }
    return step(value);
}
fn main() { println(choose(true)); println(choose(false)); }
"#,
            "3\n5\n",
        ),
        (
            r#"
fn step(n: i64) -> i64 { if n == 2 { panic("iteration"); } return n + 1; }
fn main() {
    let mut i = 0;
    while i < 4 {
        if true {
            defer match recover() { Some(info) => println(info.message), None => {} }
            println(step(i));
        }
        i = i + 1;
    }
    println(42);
}
"#,
            "1\n2\niteration\n4\n42\n",
        ),
        (
            r#"
fn step(n: i64) -> i64 { if n < 0 { panic("negative"); } return n + 1; }
fn chain(n: i64) -> i64 { let a = step(n); let b = step(a); return step(b); }
fn action() {
    defer {
        println(chain(0));
        match recover() { Some(info) => println(info.message), None => {} }
        println(chain(1));
    }
    panic("outer");
}
fn main() { action(); println(42); }
"#,
            "3\nouter\n4\n42\n",
        ),
        (
            r#"
class Math {
    pub value: i64;
    pub init(self, value: i64) { if value < 0 { panic("negative"); } self.value = value; }
    pub fn step(self) -> i64 { if self.value < 0 { panic("negative"); } return self.value + 1; }
    pub static fn next(n: i64) -> i64 { if n < 0 { panic("negative"); } return n + 1; }
}
fn early(n: i64) -> i64 {
    if n == 0 { return Math::next(n); }
    let a = Math::next(n); let b = Math::next(a); return Math::next(b);
}
fn main() { let item = new Math(1); println(item.step()); println(early(0)); println(early(1)); }
"#,
            "2\n1\n4\n",
        ),
    ];
    for (source, expected) in fixtures {
        for reuse in ["0", "1"] {
            let (out, ok) = compile_and_run_with_env(
                source,
                &[
                    ("WILLOW_PANIC_SNAPSHOT_REUSE", reuse),
                    ("WILLOW_GC_STRESS", "alloc"),
                ],
            );
            assert!(ok, "{out}");
            assert_eq!(out, expected);
        }
        let (out, ok) = compile_and_run_release(source);
        assert!(ok, "{out}");
        assert_eq!(out, expected);
    }
}

#[test]
fn nested_recovery_can_panic_again_inside_the_inner_deferred_action() {
    let source = r#"
fn action() {
    defer match recover() {
        Some(_) => {
            if true {
                defer match recover() { Some(info) => println(info.message), None => {} }
                defer { panic("inner defer"); }
                panic("inner body");
            }
            println("resumed");
        },
        None => {}
    }
    panic("outer");
}
fn main() {
    if true {
        defer match recover() { Some(info) => println(info.message), None => {} }
        action();
    }
    println(42);
}
"#;
    for reuse in ["0", "1"] {
        let (out, ok) = compile_and_run_with_env(source, &[("WILLOW_PANIC_SNAPSHOT_REUSE", reuse)]);
        assert!(ok, "{out}");
        assert_eq!(out, "inner defer\ninner body\n42\n");
    }
}

const SELF_DISPATCH_PANIC: &str = r#"
open class Base {
    pub open fn hook(self) -> i64 { return 1; }
    pub fn run(self) -> i64 { return self.hook(); }
}

class Child extends Base {
    pub override fn hook(self) -> i64 {
        panic("child hook");
        return 0;
    }
}

fn exercise() {
    if true {
        defer match recover() {
            Some(info) => println("recovered:" + info.message),
            None => println("clean")
        }
        println(new Child().run());
    }
    println("after");
}

fn main() { exercise(); }
"#;

fn has_target(targets: &[String], name: &str) -> bool {
    targets.iter().any(|target| target == name)
}

#[test]
fn pe_01_pure_recursive_function_is_reported_no_panic() {
    // With overflow checks off, `i64` arithmetic cannot panic, so `fib` is pure.
    let log = [("WILLOW_PANIC_EFFECTS_LOG", "1")];
    let (ok, stderr) = compile_release_unchecked_with_compiler_env(PURE_RECURSION, &log);
    assert!(ok, "{stderr}");
    assert!(stderr.contains("[panic-effects] fib: no-panic"), "{stderr}");
    // Checked `+`/`-` can raise an overflow panic in every build mode.
    for compile in [compile_with_compiler_env, compile_release_with_compiler_env] {
        let (ok, stderr) = compile(PURE_RECURSION, &log);
        assert!(ok, "{stderr}");
        assert!(
            stderr.contains("[panic-effects] fib: may-panic"),
            "{stderr}"
        );
    }
}

#[test]
fn pe_02_transitive_explicit_panic_is_reported_may_panic() {
    let source = r#"
fn leaf() { panic("boom"); }
fn middle() { leaf(); }
fn top() { middle(); }
fn main() {}
"#;
    let (ok, stderr) = compile_with_compiler_env(source, &[("WILLOW_PANIC_EFFECTS_LOG", "1")]);
    assert!(ok, "{stderr}");
    for function in ["leaf", "middle", "top"] {
        assert!(
            stderr.contains(&format!("[panic-effects] {function}: may-panic")),
            "{stderr}"
        );
    }
}

#[test]
fn pe_03_proven_pure_call_graph_emits_no_panic_depth_relocation() {
    let targets =
        compile_and_collect_panic_events_with_overflow(PURE_RECURSION, &[], true, Some(false));
    assert!(!has_target(&targets, "inline_panic_depth"), "{targets:?}");
    // Task-aware synchronous cancellation restores GC roots independently of
    // panic propagation. Its root-depth relocation does not make this pure
    // call graph require a panic-depth check.
}

#[test]
fn pe_04_analysis_off_restores_conservative_depth_checks() {
    let targets =
        compile_and_collect_panic_events(PURE_RECURSION, &[("WILLOW_PANIC_EFFECTS", "0")]);
    assert!(has_target(&targets, "inline_panic_depth"), "{targets:?}");
    // Disabling panic effects must not disable the independent zero-root proof.
    assert!(!has_target(&targets, "root_depth"), "{targets:?}");
}

#[test]
fn pe_zero_root_panicking_chain_omits_root_unwind_calls() {
    let source = r#"
fn divide(n: i64) -> i64 { return 42 / n; }
fn recurse(n: i64) -> i64 {
    if n <= 1 { return divide(n); }
    return recurse(n - 1);
}
class Math { pub static fn calculate(n: i64) -> i64 { return recurse(n); } }
fn main() { println(Math::calculate(2)); }
"#;
    for release in [false, true] {
        for env in [&[][..], &[("WILLOW_PANIC_EFFECTS", "0")][..]] {
            let targets = compile_and_collect_panic_events_mode(source, env, release);
            assert!(has_target(&targets, "inline_panic_depth"), "{targets:?}");
            for name in ["root_depth", "root_pop", "root_push"] {
                assert!(
                    !has_target(&targets, name),
                    "unexpected {name}: {targets:?}"
                );
            }
        }
    }
}

#[test]
fn pe_zero_root_proof_keeps_reference_and_unknown_cleanup() {
    // Each fixture has an empty main: the helper alone must retain the entry
    // snapshot and abnormal-return pop, even with panic effects disabled.
    let fixtures = [
        "fn control(n: i64) -> i64 { let s = \"root\"; return 1 / n; }",
        "class Box {} fn control(n: i64) -> i64 { let b = new Box(); return 1 / n; }",
        "import std::collections::Array; fn control(n: i64) -> i64 { let a: Array<i64> = [1]; return 1 / n; }",
        "import std::collections::Map; fn control(n: i64) -> i64 { let m: Map<i64, i64> = Map::new(); return 1 / n; }",
        "fn control(n: i64) -> i64 { let c = Channel<i64>::new(); return 1 / n; }",
        "interface Value { fn get(self) -> i64; } fn control(v: Value) -> i64 { return v.get(); }",
        "fn control(f: fn(i64) -> i64) -> i64 { return f(0); }",
        "fn control(n: &i64) -> i64 { return 1 / n; }",
        "fn make() -> String { return \"root\"; } fn control() { make(); }",
        "fn control(n: i64) -> i64 { defer { let s = \"root\"; println(s); } return 1 / n; }",
        "fn control(n: i64) -> i64 { match n { 0 => { let s = \"root\"; println(s); }, _ => {} } return 1 / n; }",
        "fn control(n: i64) -> i64 { let mut i = 0; while i < n { let s = \"root\"; println(s); i = i + 1; } return 1 / n; }",
        "class Control { pub fn divide(self, n: i64) -> i64 { return 1 / n; } }",
        "fn control() { panic(\"explicit\"); }",
    ];
    for fixture in fixtures {
        let source = format!("{fixture}\nfn main() {{}}");
        for release in [false, true] {
            let targets = compile_and_collect_panic_events_mode(
                &source,
                &[("WILLOW_PANIC_EFFECTS", "0")],
                release,
            );
            for name in ["root_depth", "root_pop"] {
                assert!(
                    has_target(&targets, name),
                    "missing {name} for {fixture}: {targets:?}"
                );
            }
        }
    }
}

#[test]
fn pe_zero_root_panic_returns_preserve_typed_abi_and_recovery() {
    let source = r#"
fn fail() { panic("explicit"); }
fn integer(n: i64) -> i64 { return 1 / n; }
fn floating() -> f64 { fail(); return 2.5; }
fn boolean() -> bool { fail(); return true; }
fn empty() { fail(); }
class Math { pub static fn divide(n: i64) -> i64 { return integer(n); } }
fn exercise(which: i64) {
    defer match recover() {
        Some(info) => println("recovered"),
        None => println("missed")
    }
    if which == 0 { println(integer(0)); }
    if which == 1 { println(floating()); }
    if which == 2 { println(boolean()); }
    if which == 3 { empty(); }
    if which == 4 { println(Math::divide(0)); }
    println("unreachable");
}
fn main() {
    let mut i = 0;
    while i < 5 { exercise(i); i = i + 1; }
    println("after");
}
"#;
    let expected = "recovered\n".repeat(5) + "after\n";
    for env in [
        &[][..],
        &[("WILLOW_PANIC_EFFECTS", "0")][..],
        &[
            ("WILLOW_GC_STRESS", "alloc"),
            ("WILLOW_GC_VERIFY_BARRIER", "1"),
        ][..],
    ] {
        let (out, ok) = compile_and_run_with_env(source, env);
        assert!(ok, "{out}");
        assert_eq!(out, expected);
    }
    let (out, ok) = compile_and_run_release(source);
    assert!(ok, "{out}");
    assert_eq!(out, expected);
}

#[test]
fn pe_05_runtime_guard_keeps_the_check() {
    let source = r#"
import std::collections::Array;
fn first(xs: Array<i64>) -> i64 { return xs[0]; }
fn main() { println(first([7])); }
"#;
    let targets = compile_and_collect_panic_events(source, &[]);
    assert!(has_target(&targets, "inline_panic_depth"), "{targets:?}");
}

#[test]
fn pe_06_indirect_function_value_call_stays_conservative() {
    let source = r#"
fn plus_one(n: i64) -> i64 { return n + 1; }
fn apply(f: fn(i64) -> i64, n: i64) -> i64 { return f(n); }
fn main() { println(apply(plus_one, 41)); }
"#;
    let targets = compile_and_collect_panic_events(source, &[]);
    assert!(has_target(&targets, "inline_panic_depth"), "{targets:?}");
}

#[test]
fn pe_07_interface_dispatch_stays_conservative() {
    let source = r#"
interface Value { fn get(self) -> i64; }
class Number implements Value {
    pub n: i64;
    pub fn get(self) -> i64 { return self.n; }
}
fn read(value: Value) -> i64 { return value.get(); }
fn main() { println(read(new Number(42))); }
"#;
    let targets = compile_and_collect_panic_events(source, &[]);
    assert!(has_target(&targets, "inline_panic_depth"), "{targets:?}");
}

#[test]
fn pe_08_safe_static_method_omits_its_call_check() {
    let source = r#"
class Math { pub static fn twice(n: i64) -> i64 { return n * 2; } }
fn main() { println(Math::twice(21)); }
"#;
    let targets = compile_and_collect_panic_events_with_overflow(source, &[], true, Some(false));
    assert!(!has_target(&targets, "inline_panic_depth"), "{targets:?}");
}

#[test]
fn pe_09_safe_constructor_omits_its_call_check() {
    let source = r#"
class Crate {
    pub init(self) {}
}
fn make() -> Crate { return new Crate(); }
fn main() { let value = make(); println(42); }
"#;
    let targets = compile_and_collect_panic_events(source, &[]);
    assert!(!has_target(&targets, "inline_panic_depth"), "{targets:?}");
}

#[test]
fn pe_10_all_safe_class_dispatch_targets_omit_shared_check() {
    let source = r#"
open class Base { pub open fn value(self) -> i64 { return 20; } }
class Child extends Base { pub override fn value(self) -> i64 { return 22; } }
fn read(value: Base) -> i64 { return value.value(); }
fn main() { println(read(new Child())); }
"#;
    let (ok, stderr) = compile_with_compiler_env(source, &[("WILLOW_PANIC_EFFECTS_LOG", "1")]);
    assert!(ok, "{stderr}");
    assert!(
        stderr.contains("[panic-effects] Base.value: no-panic"),
        "{stderr}"
    );
    assert!(
        stderr.contains("[panic-effects] Child.value: no-panic"),
        "{stderr}"
    );
    let optimized = compile_and_collect_panic_events_all(source, &[]);
    let baseline = compile_and_collect_panic_events_all(source, &[("WILLOW_PANIC_EFFECTS", "0")]);
    let optimized_checks = optimized
        .iter()
        .filter(|target| target.as_str() == "inline_panic_depth")
        .count();
    let baseline_checks = baseline
        .iter()
        .filter(|target| target.as_str() == "inline_panic_depth")
        .count();
    assert!(
        optimized_checks < baseline_checks,
        "optimized={optimized_checks}, baseline={baseline_checks}"
    );
}

#[test]
fn pe_11_one_panicking_override_keeps_shared_dispatch_check() {
    let source = r#"
open class Base { pub open fn value(self) -> i64 { return 20; } }
class Child extends Base {
    pub override fn value(self) -> i64 { panic("child"); return 0; }
}
fn read(value: Base) -> i64 { return value.value(); }
fn main() { println(read(new Base())); }
"#;
    let targets = compile_and_collect_panic_events(source, &[]);
    assert!(has_target(&targets, "inline_panic_depth"), "{targets:?}");
}

#[test]
fn pe_12_analysis_on_off_has_identical_pure_output() {
    let (optimized, optimized_ok) = compile_and_run_with_env(PURE_RECURSION, &[]);
    let (baseline, baseline_ok) =
        compile_and_run_with_env(PURE_RECURSION, &[("WILLOW_PANIC_EFFECTS", "0")]);
    assert!(optimized_ok && baseline_ok);
    assert_eq!(optimized, "55\n");
    assert_eq!(optimized, baseline);
}

#[test]
fn pe_13_analysis_on_off_has_identical_recovery_output() {
    let source = r#"
fn request(fail: bool) {
    if true {
        defer match recover() {
            Some(info) => println("recovered:" + info.message),
            None => println("clean")
        }
        if fail { panic("boom"); }
        println("body");
    }
    println("after");
}
fn main() { request(false); request(true); }
"#;
    let (optimized, optimized_ok) = compile_and_run_with_env(source, &[]);
    let (baseline, baseline_ok) =
        compile_and_run_with_env(source, &[("WILLOW_PANIC_EFFECTS", "0")]);
    assert!(optimized_ok && baseline_ok, "{optimized}\n{baseline}");
    assert_eq!(optimized, baseline);
}

// The effect summary is computed before codegen, so a recursive pure function
// has to reach the same conclusion under GC stress, where every allocation is a
// collection point and a dropped panic-depth snapshot would show.
#[test]
fn pe_14_a_purely_recursive_program_is_stable_under_gc_stress() {
    let (plain, plain_ok) = compile_and_run_with_env(PURE_RECURSION, &[]);
    assert!(plain_ok, "{plain}");
    let (stressed, stressed_ok) =
        compile_and_run_with_env(PURE_RECURSION, &[("WILLOW_GC_STRESS", "alloc")]);
    assert!(stressed_ok, "{stressed}");
    assert_eq!(plain, stressed);
}

#[test]
fn pe_15_cross_module_pure_summary_reaches_entry_call_site() {
    let project = TestProject::new(
        "panic_effect_module",
        &[
            (
                "math.wi",
                "module math; pub fn add(a: i64, b: i64) -> i64 { return a + b; }",
            ),
            (
                "main.wi",
                "import math; fn main() { println(math::add(20, 22)); }",
            ),
        ],
    );
    let compile =
        project.compile_release_unchecked_with_env("main.wi", &[("WILLOW_PANIC_EFFECTS_LOG", "1")]);
    let stderr = String::from_utf8_lossy(&compile.stderr);
    assert!(compile.status.success(), "{stderr}");
    assert!(
        stderr.contains("[panic-effects] math.add: no-panic"),
        "{stderr}"
    );
    let run = project.run();
    assert!(run.status.success());
    assert_eq!(String::from_utf8_lossy(&run.stdout), "42\n");
}

#[test]
fn pe_16_cross_module_static_method_alias_carries_no_panic_summary() {
    let project = TestProject::new(
        "panic_effect_module_method",
        &[
            (
                "math.wi",
                "module math; pub class Math { pub static fn twice(n: i64) -> i64 { return n * 2; } }",
            ),
            (
                "main.wi",
                "import math::Math; fn main() { println(Math::twice(21)); }",
            ),
        ],
    );
    let compile =
        project.compile_release_unchecked_with_env("main.wi", &[("WILLOW_PANIC_EFFECTS_LOG", "1")]);
    let stderr = String::from_utf8_lossy(&compile.stderr);
    assert!(compile.status.success(), "{stderr}");
    assert!(
        stderr.contains("[panic-effects] math.Math.twice: no-panic"),
        "{stderr}"
    );
    let run = project.run();
    assert!(run.status.success());
    assert_eq!(String::from_utf8_lossy(&run.stdout), "42\n");
}

#[test]
fn pe_17_cross_module_panicking_summary_propagates_to_entry_wrapper() {
    let project = TestProject::new(
        "panic_effect_module_panic",
        &[
            (
                "danger.wi",
                "module danger; pub fn fail() { panic(\"module panic\"); }",
            ),
            (
                "main.wi",
                "import danger::fail; fn wrapper() { fail(); } fn main() {}",
            ),
        ],
    );
    let compile = project.compile_with_env("main.wi", &[("WILLOW_PANIC_EFFECTS_LOG", "1")]);
    let stderr = String::from_utf8_lossy(&compile.stderr);
    assert!(compile.status.success(), "{stderr}");
    assert!(
        stderr.contains("[panic-effects] danger.fail: may-panic"),
        "{stderr}"
    );
    assert!(
        stderr.contains("[panic-effects] wrapper: may-panic"),
        "{stderr}"
    );
}

// virtual-dispatch effect analysis perspectives 18-24: the integration layer pins the logged
// summary, emitted checks, runtime recovery, optimizer on/off parity,
// AST/LIR selection parity, grandchild propagation, and debug/release parity.
#[test]
fn pe_18_virtual_self_call_with_panicking_override_marks_caller_may_panic() {
    let (ok, stderr) =
        compile_with_compiler_env(SELF_DISPATCH_PANIC, &[("WILLOW_PANIC_EFFECTS_LOG", "1")]);
    assert!(ok, "{stderr}");
    assert!(
        stderr.contains("[panic-effects] Base.run: may-panic"),
        "{stderr}"
    );
}

#[test]
fn pe_19_virtual_self_call_propagates_child_panic_to_recover() {
    let (out, ok) = compile_and_run_with_env(SELF_DISPATCH_PANIC, &[]);
    assert!(ok, "{out}");
    assert_eq!(out, "recovered:child hook\nafter\n");
}

#[test]
fn pe_20_virtual_self_call_matches_when_effect_optimization_is_disabled() {
    let (optimized, optimized_ok) = compile_and_run_with_env(SELF_DISPATCH_PANIC, &[]);
    let (baseline, baseline_ok) =
        compile_and_run_with_env(SELF_DISPATCH_PANIC, &[("WILLOW_PANIC_EFFECTS", "0")]);
    assert!(optimized_ok && baseline_ok, "{optimized}\n{baseline}");
    assert_eq!(optimized, baseline);
}

#[test]
fn pe_21_all_safe_virtual_self_targets_still_remove_shared_checks() {
    let source = r#"
open class Base {
    pub open fn hook(self) -> i64 { return 20; }
    pub fn run(self) -> i64 { return self.hook(); }
}
class Child extends Base {
    pub override fn hook(self) -> i64 { return 22; }
}
fn main() { println(new Child().run()); }
"#;
    let (ok, stderr) = compile_with_compiler_env(source, &[("WILLOW_PANIC_EFFECTS_LOG", "1")]);
    assert!(ok, "{stderr}");
    assert!(
        stderr.contains("[panic-effects] Base.run: no-panic"),
        "{stderr}"
    );
    let optimized = compile_and_collect_panic_events_all(source, &[]);
    let baseline = compile_and_collect_panic_events_all(source, &[("WILLOW_PANIC_EFFECTS", "0")]);
    let optimized_checks = optimized
        .iter()
        .filter(|target| target.as_str() == "inline_panic_depth")
        .count();
    let baseline_checks = baseline
        .iter()
        .filter(|target| target.as_str() == "inline_panic_depth")
        .count();
    assert!(
        optimized_checks < baseline_checks,
        "optimized={optimized_checks}, baseline={baseline_checks}"
    );
}

#[test]
fn pe_22_virtual_self_call_includes_grandchild_override() {
    let source = r#"
open class Base {
    pub open fn hook(self) -> i64 { return 1; }
    pub fn run(self) -> i64 { return self.hook(); }
}
open class Middle extends Base {}
class Leaf extends Middle {
    pub override fn hook(self) -> i64 { panic("leaf"); return 0; }
}
fn main() {}
"#;
    let (ok, stderr) = compile_with_compiler_env(source, &[("WILLOW_PANIC_EFFECTS_LOG", "1")]);
    assert!(ok, "{stderr}");
    assert!(
        stderr.contains("[panic-effects] Base.run: may-panic"),
        "{stderr}"
    );
}

#[test]
fn pe_23_virtual_self_call_survives_gc_stress() {
    // The recovery carries an `info.message` allocated on the panic path, so a
    // collection at every allocation is what would show a missing root.
    let (out, ok) = compile_and_run_with_env(SELF_DISPATCH_PANIC, &[("WILLOW_GC_STRESS", "alloc")]);
    assert!(ok, "{out}");
    assert_eq!(out, "recovered:child hook\nafter\n");
}

#[test]
fn pe_24_virtual_self_call_agrees_in_release() {
    let (debug, debug_ok) = compile_and_run_with_env(SELF_DISPATCH_PANIC, &[]);
    let (release, release_ok) = compile_and_run_release(SELF_DISPATCH_PANIC);
    assert!(debug_ok && release_ok, "{debug}\n{release}");
    assert_eq!(debug, release);
}

// --- Shared structural AST walk ---
//
// The effect summary reads the shared walk in `parser::iter` rather than its
// own traversal. A child slot the walk never reaches makes a hazardous
// function summarize as NO_PANIC, its caller drops the panic-depth snapshot,
// and a recovery that should fire silently does not. These perspectives pin
// the slots from outside the compiler.

const SHARED_AST_WALK: &str = include_str!("../../tests/regressions/shared_ast_walk.wi");

const SHARED_AST_WALK_OUTPUT: &str = "ternary <- ternary\n\
binary <- binary\n\
array-element <- array-element\n\
match-arm <- match-arm\n\
method-argument <- method-argument\n\
new-argument <- new-argument\n\
static-argument <- static-argument\n\
unary-operand <- unary-operand\n\
nested-statement <- nested-statement\n\
control survived with 42\n\
control <- clean\n\
5\n";

#[test]
fn pe_25_walk_reaches_a_hazard_in_every_nested_expression_slot() {
    let (ok, stderr) = compile_release_unchecked_with_compiler_env(
        SHARED_AST_WALK,
        &[("WILLOW_PANIC_EFFECTS_LOG", "1")],
    );
    assert!(ok, "{stderr}");
    for function in [
        "hidden_in_ternary",
        "hidden_in_binary",
        "hidden_in_array_element",
        "hidden_in_match_arm",
        "hidden_in_method_argument",
        "hidden_in_new_argument",
        "hidden_in_static_argument",
        "hidden_in_unary_operand",
        "hidden_in_nested_statement",
    ] {
        assert!(
            stderr.contains(&format!("[panic-effects] {function}: may-panic")),
            "the walk never reached the hazard in `{function}`:\n{stderr}"
        );
    }
    // The controls: same shape, no hazard. If these flipped to may-panic the
    // may-panic assertions above would prove nothing.
    for function in ["hidden_nowhere", "looper", "Cell.of"] {
        assert!(
            stderr.contains(&format!("[panic-effects] {function}: no-panic")),
            "`{function}` has no hazard and must summarize as no-panic:\n{stderr}"
        );
    }
}

#[test]
fn pe_26_walk_summaries_match_unconditional_panic_checks() {
    let (summarized, summarized_ok) = compile_and_run_with_env(SHARED_AST_WALK, &[]);
    let (unconditional, unconditional_ok) =
        compile_and_run_with_env(SHARED_AST_WALK, &[("WILLOW_PANIC_EFFECTS", "0")]);
    assert!(
        summarized_ok && unconditional_ok,
        "{summarized}\n{unconditional}"
    );
    assert_eq!(summarized, SHARED_AST_WALK_OUTPUT);
    assert_eq!(summarized, unconditional);
}

#[test]
fn pe_27_walk_summaries_hold_under_gc_stress() {
    let (out, ok) = compile_and_run_with_env(SHARED_AST_WALK, &[("WILLOW_GC_STRESS", "alloc")]);
    assert!(ok, "{out}");
    assert_eq!(out, SHARED_AST_WALK_OUTPUT);
}

#[test]
fn pe_28_walk_summaries_agree_in_release() {
    let (release, release_ok) = compile_and_run_release(SHARED_AST_WALK);
    assert!(release_ok, "{release}");
    assert_eq!(release, SHARED_AST_WALK_OUTPUT);
}

#[test]
fn pe_29_walk_reaches_a_hazard_in_every_nested_statement_slot() {
    let source = r#"
import std::collections::Array;

fn boom(tag: String) -> i64 {
    panic(tag);
    return 0;
}

fn in_while_body(n: i64) -> i64 {
    let mut i = 0;
    while i < n {
        let caught = boom("while");
        i = i + 1;
    }
    return i;
}

fn in_for_body() -> i64 {
    let xs: Array<i64> = [1, 2];
    for x in xs {
        let caught = boom("for");
    }
    return 1;
}

fn in_match_scrutinee(n: i64) -> i64 {
    return match boom("scrutinee") {
        1 => 1,
        _ => 2
    };
}

fn in_assignment(n: i64) -> i64 {
    let mut total = 0;
    total = boom("assignment");
    return total;
}

fn in_defer_body() -> i64 {
    defer {
        let caught = boom("defer");
    }
    return 1;
}

fn no_hazard(n: i64) -> i64 {
    let mut total = 0;
    let mut i = 0;
    while i < n {
        total = total + i;
        i = i + 1;
    }
    return total;
}

fn main() {
    println(no_hazard(3));
}
"#;
    let (ok, stderr) =
        compile_release_unchecked_with_compiler_env(source, &[("WILLOW_PANIC_EFFECTS_LOG", "1")]);
    assert!(ok, "{stderr}");
    for function in [
        "in_while_body",
        "in_for_body",
        "in_match_scrutinee",
        "in_assignment",
        "in_defer_body",
    ] {
        assert!(
            stderr.contains(&format!("[panic-effects] {function}: may-panic")),
            "the walk never reached the hazard in `{function}`:\n{stderr}"
        );
    }
    assert!(
        stderr.contains("[panic-effects] no_hazard: no-panic"),
        "a loop with no hazard must stay no-panic:\n{stderr}"
    );
}

/// A lambda body is a separate callable. A panic inside one that is never
/// invoked does not belong to the function that merely defines it — the walk
/// stops at the lambda instead of folding its body into the enclosing summary.
#[test]
fn pe_30_uninvoked_lambda_body_panic_does_not_escape_its_definer() {
    let source = r#"
fn defines_only(n: i64) -> i64 {
    let unused: fn(i64) -> i64 = |x: i64| -> i64 {
        panic("never invoked");
        return x;
    };
    return n + 1;
}

fn main() {
    println(defines_only(1));
}
"#;
    let (ok, stderr) =
        compile_release_unchecked_with_compiler_env(source, &[("WILLOW_PANIC_EFFECTS_LOG", "1")]);
    assert!(ok, "{stderr}");
    assert!(
        stderr.contains("[panic-effects] defines_only: no-panic"),
        "{stderr}"
    );
}

/// Invoking a local function value is a different matter: the walk cannot know
/// what it holds, so the call is conservative and the definer may panic. This
/// is the fail-closed direction, and it is what keeps the skip above sound.
#[test]
fn pe_31_invoked_local_function_value_keeps_its_caller_conservative() {
    let source = r#"
fn invokes(n: i64) -> i64 {
    let op: fn(i64) -> i64 = |x: i64| -> i64 { return x + 1; };
    return op(n);
}

fn main() {
    println(invokes(1));
}
"#;
    let (ok, stderr) = compile_with_compiler_env(source, &[("WILLOW_PANIC_EFFECTS_LOG", "1")]);
    assert!(ok, "{stderr}");
    assert!(
        stderr.contains("[panic-effects] invokes: may-panic"),
        "{stderr}"
    );
}

/// A lambda body's own summary comes from the same checked call graph as a
/// named body: a call to a panicking function makes the lifted lambda
/// may-panic, a pure body proves it no-panic, and the definer stays no-panic
/// whether or not the value is ever invoked.
/// A copied interface default is checked once; its lambdas' facts come from
/// the canonical body, not from a missing per-copy node.
#[test]
fn pe_33_injected_default_lambdas_share_the_canonical_body_facts() {
    let source = r#"
fn boom(n: i64) -> i64 { if n < 0 { panic("negative"); } return n; }
interface Value {
    fn value(self) -> i64 {
        let risky = |x: i64| { return boom(x); };
        let safe = |x: i64| { return x; };
        return safe(1);
    }
}
class A implements Value {}
class B implements Value {}
fn main() { let a = new A(); let b = new B(); println(a.value() + b.value()); }
"#;
    let (ok, stderr) = compile_with_compiler_env(source, &[("WILLOW_PANIC_EFFECTS_LOG", "1")]);
    assert!(ok, "{stderr}");
    for (index, expected) in [
        (0, "may-panic"),
        (1, "no-panic"),
        (2, "may-panic"),
        (3, "no-panic"),
    ] {
        assert!(
            stderr.contains(&format!("[panic-effects] $lambda.{index}: {expected}")),
            "{stderr}"
        );
    }
}

#[test]
fn pe_33_cross_unit_default_lambdas_use_the_source_unit_facts() {
    let project = TestProject::new(
        "panic_effect_default_origin",
        &[
            (
                "values.wi",
                r#"
module values;
pub fn boom(n: i64) -> i64 { if n < 0 { panic("negative"); } return n; }
pub fn pure(n: i64) -> i64 { return n; }
pub interface Value {
    fn value(self) -> i64 {
        let risky = |x: i64| { return boom(x); };
        let safe = |x: i64| { return pure(x); };
        return safe(1);
    }
}
"#,
            ),
            (
                "main.wi",
                r#"
import values::Value;
import values::boom;
import values::pure;
class A implements Value {}
class B implements Value {}
fn main() { println(new A().value() + new B().value()); }
"#,
            ),
        ],
    );
    let compile = project.compile_with_env(
        "main.wi",
        &[
            ("WILLOW_PANIC_EFFECTS_LOG", "1"),
            ("WILLOW_QUERY_STATS", "1"),
            // Count one compile: the default persistent cache population
            // re-runs the frontend to measure its admission.
            ("WILLOW_QUERY_CACHE", "0"),
        ],
    );
    let stderr = String::from_utf8_lossy(&compile.stderr);
    assert!(compile.status.success(), "{stderr}");
    for (index, expected) in [
        (0, "may-panic"),
        (1, "no-panic"),
        (2, "may-panic"),
        (3, "no-panic"),
    ] {
        assert!(
            stderr.contains(&format!("[panic-effects] $lambda.{index}: {expected}")),
            "{stderr}"
        );
    }
    // One solve per unit: the bundled collections module is a unit too.
    assert!(stderr.contains("effect_solves=3 "), "{stderr}");
    assert!(stderr.contains("effect_io_solves=2 "), "{stderr}");
    let run = project.run();
    assert!(run.status.success());
    assert_eq!(run.stdout, b"2\n");
}

// An injected default copy is checked and lowered in its provider's scope, so its free call
// binds to the provider's `pure`, not to the
// destination's panicking function of the same name.
#[test]
fn pe_33_cross_unit_default_copy_binds_free_calls_in_the_provider_scope() {
    let project = TestProject::new(
        "panic_effect_default_copy_binding",
        &[
            (
                "values.wi",
                r#"
module values;
fn pure(n: i64) -> i64 { return n; }
pub interface Value {
    fn value(self) -> i64 { let f = |x: i64| { return pure(x); }; return f(1); }
}
"#,
            ),
            (
                "main.wi",
                r#"
import values::Value;
fn pure(n: i64) -> i64 { panic("copy binding"); return n; }
class A implements Value {}
fn main() { let a = new A(); println(a.value()); }
"#,
            ),
        ],
    );
    let compile = project.compile_with_env("main.wi", &[("WILLOW_PANIC_EFFECTS_LOG", "1")]);
    let stderr = String::from_utf8_lossy(&compile.stderr);
    assert!(compile.status.success(), "{stderr}");
    assert!(
        stderr.contains("[panic-effects] $lambda.0: no-panic"),
        "{stderr}"
    );
    let run = project.run();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(run.stdout, b"1\n");
}

#[test]
fn pe_33_cross_unit_default_copy_keeps_its_type_dependent_guards() {
    let project = TestProject::new(
        "panic_effect_default_copy_types",
        &[
            (
                "values.wi",
                r#"
module values;
fn value() -> i64 { return 1; }
pub interface Value {
    fn define(self) { let f = || { let x = value(); return x + x; }; }
}
"#,
            ),
            (
                "main.wi",
                r#"
import values::Value;
fn value() -> String { return "text"; }
class A implements Value {}
fn main() { let a = new A(); }
"#,
            ),
        ],
    );
    let compile = project.compile_with_env("main.wi", &[("WILLOW_PANIC_EFFECTS_LOG", "1")]);
    let stderr = String::from_utf8_lossy(&compile.stderr);
    assert!(compile.status.success(), "{stderr}");
    assert!(
        stderr.contains("[panic-effects] $lambda.0: may-panic"),
        "{stderr}"
    );
}

#[test]
fn pe_35_frontend_external_facts_follow_function_and_class_aliases() {
    let project = TestProject::new(
        "panic_effect_semantic_imports",
        &[
            (
                "values.wi",
                r#"
module values;
pub fn pure(n: i64) -> i64 { return n; }
pub class Plain { pub n: i64; }
pub class Math {
    pub static fn safe(n: i64) -> i64 { return n * 2; }
    pub static fn risky(n: i64) -> i64 { if n < 0 { panic("negative"); } return n; }
}
"#,
            ),
            (
                "main.wi",
                r#"
import values as v;
import values::pure as identity;
import values::Math as Calc;
import values::Plain;
fn constructor_wrapper() { let value = new Plain(1); }
fn safe_wrapper() -> i64 { return Calc::safe(identity(2)) + v::pure(1); }
fn risky_wrapper() -> i64 { return Calc::risky(1); }
fn main() { println(safe_wrapper()); }
"#,
            ),
        ],
    );
    let compile =
        project.compile_release_unchecked_with_env("main.wi", &[("WILLOW_PANIC_EFFECTS_LOG", "1")]);
    let stderr = String::from_utf8_lossy(&compile.stderr);
    assert!(compile.status.success(), "{stderr}");
    assert!(
        stderr.contains("[panic-effects] safe_wrapper: no-panic"),
        "{stderr}"
    );
    assert!(
        stderr.contains("[panic-effects] risky_wrapper: may-panic"),
        "{stderr}"
    );
    assert!(
        stderr.contains("[panic-effects] constructor_wrapper: no-panic"),
        "{stderr}"
    );
    let run = project.run();
    assert!(run.status.success());
    assert_eq!(run.stdout, b"5\n");
}

#[test]
fn pe_34_nested_lambda_facts_use_contextual_body_identities() {
    for (expression, effect) in [("x + 1", "no-panic"), ("1 / x", "may-panic")] {
        let source = format!(
            r#"
fn nested() {{
    let outer = || {{ let inner = |x: i64| {{ return {expression}; }}; return inner(1); }};
}}
fn main() {{ nested(); println(1); }}
"#
        );
        let (ok, stderr) = compile_release_unchecked_with_compiler_env(
            &source,
            &[("WILLOW_PANIC_EFFECTS_LOG", "1")],
        );
        assert!(ok, "{stderr}");
        // Both nested identities have checked bodies: the outer reaches the
        // inner's actual bound. Constructing them does not execute either.
        for lambda in ["$lambda.0", "$lambda.1"] {
            assert!(
                stderr.contains(&format!("[panic-effects] {lambda}: {effect}")),
                "{stderr}"
            );
        }
        assert!(
            stderr.contains("[panic-effects] nested: no-panic"),
            "{stderr}"
        );
    }
}

#[test]
fn pe_32_lambda_bodies_get_their_own_resolved_call_edges() {
    let source = r#"
fn boom(n: i64) -> i64 { if n < 0 { panic("negative"); } return n; }
fn pure(n: i64) -> i64 { return n * 2; }
fn defines(n: i64) -> i64 {
    let risky: fn(i64) -> i64 = |x: i64| -> i64 { return boom(x); };
    let safe: fn(i64) -> i64 = |x: i64| -> i64 { return pure(x); };
    let leaf = |x: i64| { return x; };
    return n + 1;
}

fn main() {
    println(defines(1));
}
"#;
    let (ok, stderr) =
        compile_release_unchecked_with_compiler_env(source, &[("WILLOW_PANIC_EFFECTS_LOG", "1")]);
    assert!(ok, "{stderr}");
    assert!(
        stderr.contains("[panic-effects] $lambda.0: may-panic"),
        "{stderr}"
    );
    assert!(
        stderr.contains("[panic-effects] $lambda.1: no-panic"),
        "{stderr}"
    );
    // A lambda with no call sites owns an empty graph node, not a missing one.
    assert!(
        stderr.contains("[panic-effects] $lambda.2: no-panic"),
        "{stderr}"
    );
    assert!(
        stderr.contains("[panic-effects] defines: no-panic"),
        "{stderr}"
    );
}

#[test]
fn string_concat_keeps_panic_checks_and_balanced_roots() {
    let source = r#"
fn concat(a: String, b: String) -> String { return a + b; }
fn main() { println(concat("hello", " world")); }
"#;
    for release in [false, true] {
        let targets = compile_and_collect_panic_events_mode(source, &[], release);
        assert!(has_target(&targets, "willow_string_concat"));
        assert!(has_target(&targets, "inline_panic_depth"));
    }
    let (out, ok) = compile_and_run_with_env(source, &[("WILLOW_GC_STRESS", "alloc")]);
    assert!(ok, "{out}");
    assert_eq!(out, "hello world\n");
}

#[test]
fn inline_panic_snapshots_have_zero_runtime_relocations() {
    use super::support::compile_and_collect_relocation_targets_mode;
    for release in [false, true] {
        let targets = compile_and_collect_relocation_targets_mode(
            include_str!("../../tests/regressions/inline_panic_depth.wi"),
            &[],
            release,
        );
        assert!(
            !targets
                .iter()
                .any(|name| matches!(name.as_str(), "willow_panic_depth" | "willow_panic_active")),
            "{targets:?}"
        );
        for sites in [1, 2, 8, 32] {
            let source = format!(
                "fn step(n: i64) -> i64 {{ if n < 0 {{ panic(\"bad\"); }} return n; }} fn main() {{ let mut n = 1; {} println(n); }}",
                "n = step(n);".repeat(sites)
            );
            let targets = compile_and_collect_relocation_targets_mode(&source, &[], release);
            assert!(
                !targets.iter().any(|name| matches!(
                    name.as_str(),
                    "willow_panic_depth" | "willow_panic_active"
                )),
                "{targets:?}"
            );
        }
    }
}

// literals have allocation effects, without recoverable panic.
#[test]
fn array_literal_allocation_only_calls_and_effects() {
    let count =
        |events: &[String], target: &str| events.iter().filter(|name| *name == target).count();
    for release in [false, true] {
        for expression in ["[]", "[1, 2, 3]", "Array::new()"] {
            let source = format!(
                "import std::collections::Array; fn make() -> Array<i64> {{ return {expression}; }} fn main() {{ let a = make(); }}"
            );
            let events = compile_and_collect_panic_events_mode(&source, &[], release);
            assert_eq!(count(&events, "willow_array_new_literal"), 1, "{events:?}");
            if expression == "Array::new()" {
                assert!(
                    events
                        .iter()
                        .any(|name| name.starts_with("$std.collections.Array$mono$")
                            && name.ends_with(".new")),
                    "{events:?}"
                );
            } else {
                // Cold scalar-store fault paths retain their checked ABI calls.
                // Only those calls may need panic snapshots, never allocation.
                assert_eq!(
                    count(&events, "inline_panic_depth"),
                    count(&events, "willow_array_set") * 2,
                    "{events:?}"
                );
            }
            assert!(!has_target(&events, "willow_array_new"), "{events:?}");
            assert!(!has_target(&events, "willow_panic_depth"), "{events:?}");
            let compile = if release {
                compile_release_with_compiler_env
            } else {
                compile_with_compiler_env
            };
            let (ok, stderr) = compile(&source, &[("WILLOW_PANIC_EFFECTS_LOG", "1")]);
            assert!(ok, "{stderr}");
            assert!(
                stderr.contains("[panic-effects] make: no-panic"),
                "{stderr}"
            );
        }
    }
}

#[test]
fn array_literal_child_panics_still_propagate() {
    let source = r#"
fn fail() -> i64 { panic("element"); return 0; }
fn main() {
    if true {
        defer match recover() { Some(info) => println(info.message), None => {} }
        let a = [1, fail(), 3];
        println(999);
    }
    println(42);
}
"#;
    let (out, ok) = super::support::compile_and_run(source);
    assert!(ok, "{out}");
    assert_eq!(out, "element\n42\n");
    let (out, ok) = compile_and_run_release(source);
    assert!(ok, "{out}");
    assert_eq!(out, "element\n42\n");
}

#[test]
fn array_literal_allocation_example_preserves_roots_and_active_panic() {
    let source = include_str!("../../tests/regressions/array_literal_allocation.wi");
    let expected = "0\ntrue\nabcd\n8\n2016\n36\nouter\n42\n";
    for run in [super::support::compile_and_run, compile_and_run_release] {
        let (out, ok) = run(source);
        assert!(ok, "{out}");
        assert_eq!(out, expected);
    }
    for stress in ["minor", "relocate", "alloc"] {
        let (out, ok) = compile_and_run_with_env(source, &[("WILLOW_GC_STRESS", stress)]);
        assert!(ok, "{stress}: {out}");
        assert_eq!(out, expected, "{stress}");
    }
}

/// `f64 **` lowers to a guard-free float power, while
/// `i64 **` keeps the runtime negative-exponent guard and, for a literal
/// exponent, only the debug multiplication overflow checks.
#[test]
fn pe_power_classification_follows_operand_type_and_exponent_shape() {
    let source = r#"
fn fbig() -> f64 { return 2.0 ** 1100.0; }
fn fvar(x: f64, y: f64) -> f64 { return x ** y; }
fn ivar(x: i64, e: i64) -> i64 { return x ** e; }
fn ilit(x: i64) -> i64 { return x ** 3; }
fn ione(x: i64) -> i64 { return x ** 1; }
fn izero(x: i64) -> i64 { return x ** 0; }
fn gf<T>(t: T, x: f64) -> f64 { return x ** 2.0; }
fn gi<T>(t: T, x: i64, e: i64) -> i64 { return x ** e; }
fn cf(x: f64) -> fn(f64) -> f64 { return |y: f64| -> f64 { return y ** x; }; }
fn ci(x: i64) -> fn(i64) -> i64 { return |y: i64| -> i64 { return y ** x; }; }
fn main() {
    println(fbig()); println(fvar(-4.0, 0.5)); println(ivar(2, 3)); println(ilit(2));
    println(ione(2)); println(izero(2)); println(gf(1, 3.0)); println(gi("a", 2, 3));
    let f = cf(0.5); let g = ci(3); println(f(-4.0)); println(g(2));
}
"#;
    let env = [("WILLOW_PANIC_EFFECTS_LOG", "1")];
    let modes: [(CompileWithEnv, bool); 3] = [
        (compile_with_compiler_env, false),
        (compile_release_with_compiler_env, false),
        (compile_release_unchecked_with_compiler_env, true),
    ];
    for (compile, unchecked) in modes {
        let (ok, stderr) = compile(source, &env);
        assert!(ok, "{stderr}");
        let fact = |name: &str| {
            stderr
                .lines()
                .find_map(|line| {
                    let rest = line.strip_prefix("[panic-effects] ")?;
                    let (function, fact) = rest.split_once(": ")?;
                    (function == name
                        || function
                            .strip_prefix(name)
                            .is_some_and(|tail| tail.starts_with("$mono$")))
                    .then(|| fact.to_string())
                })
                .unwrap_or_else(|| panic!("no fact for {name}: {stderr}"))
        };
        for (function, panics) in [
            ("fbig", false),
            ("fvar", false),
            ("gf", false),
            ("$lambda.0", false),
            ("ivar", true),
            ("gi", true),
            ("$lambda.1", true),
            // Literal exponents only multiply, which wraps with checks off.
            ("ilit", !unchecked),
            ("ione", false),
            ("izero", false),
        ] {
            let expected = if panics { "may-panic" } else { "no-panic" };
            assert_eq!(fact(function), expected, "{function} unchecked={unchecked}");
        }
    }
    let (stdout, ok) = compile_and_run_release(source);
    assert!(ok, "{stdout}");
    assert_eq!(stdout, "Infinity\nNaN\n8\n8\n2\n1\n9.0\n8\nNaN\n8\n");
}

#[test]
fn array_length_queries_and_codegen_preserve_real_panic_paths() {
    let source = r#"
import std::collections::Array;
fn length(xs: Array<i64>) -> i64 { return xs.len(); }
fn frozen_length(xs: FrozenArray<i64>) -> i64 { return xs.len(); }
fn indexed(xs: Array<i64>) -> i64 { return xs[9]; }
fn checked(xs: Array<i64>, n: i64) -> i64 { return xs.len() + n; }
fn catch_index(xs: Array<i64>) {
    defer match recover() { Some(_) => println(99), None => {} }
    println(indexed(xs));
}
fn main() {
    let xs = [1, 2, 3];
    println(length(xs));
    println(frozen_length(xs.freeze()));
    catch_index(xs);
    println(checked(xs, 4));
}
"#;
    for compile in [compile_with_compiler_env, compile_release_with_compiler_env] {
        let (ok, stderr) = compile(source, &[("WILLOW_PANIC_EFFECTS_LOG", "1")]);
        assert!(ok, "{stderr}");
        for function in ["length", "frozen_length"] {
            assert!(
                stderr.contains(&format!("[panic-effects] {function}: no-panic")),
                "{stderr}"
            );
        }
        for function in ["indexed", "checked"] {
            assert!(
                stderr.contains(&format!("[panic-effects] {function}: may-panic")),
                "{stderr}"
            );
        }
    }
    let (output, ok) = compile_and_run_release(source);
    assert!(ok, "{output}");
    assert_eq!(output, "3\n3\n99\n7\n");
}
