//! Bounded checked recursion: faults, trace policy and linear code size.
//! Perspectives: default debug/release, explicit checks, unchecked wrap, release
//! debug-info, base cases, copied base/return/argument guards, +, -, *, negation,
//! narrow signed/unsigned, left-to-right faults, locations, recursive frames,
//! caller cleanup/recovery, active panic, GC stress, cancellation, imports,
//! cache policy changes, and generated-code bounds.
use super::support::*;

const MODES: &[&[&str]] = &[
    &[],
    &["--release"],
    &["--release", "--overflow-checks=true"],
    &["--release", "--debug-info"],
];

#[test]
fn checked_recursion_example_and_unchecked_policy() {
    let source = include_str!("../../example/checked_recursion.wi");
    let project = TestProject::new("checked_recursion_example", &[("main.wi", source)]);
    for mode in MODES {
        let build = project.compile_with_args("main.wi", mode);
        assert!(build.status.success(), "{build:?}");
        let output = project.run_with_env(&[("WILLOW_GC_STRESS", "alloc,scheduler")]);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "6765\n3628800\ninteger overflow: `*`\ndone\n"
        );
    }
    let build = project.compile_with_args("main.wi", &["--release", "--overflow-checks=false"]);
    assert!(build.status.success(), "{build:?}");
    let output = project.run();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "6765\n3628800\n-4249290049419214848\nwrapped\ndone\n"
    );
}

#[test]
fn checked_recursion_faults_in_copied_bases_arguments_and_returns() {
    let functions = r#"
fn base(n: i64, x: i64) -> i64 {
    if n == 0 { return x + 1; }
    return base(n-1, x) + 1;
}
fn argument(n: i64, x: i64) -> i64 {
    if n == 0 { return x; }
    return argument(n-1, x-1) + 1;
}
fn result(n: i64) -> i64 {
    if n < 2 { return 9223372036854775807; }
    return result(n-1) + result(n-2);
}
fn negative(n: i64, x: i64) -> i64 {
    if n == 0 { return -x; }
    return negative(n-1, x) + 0;
}
fn shift(n: i64, x: i64) -> i64 {
    if n == 0 { return 1 << x; }
    return shift(n-1, x) + 0;
}
fn narrow(n: i64, x: i8) -> i8 {
    if n == 0 { return x + 1; }
    return narrow(n-1, x) + 0;
}
fn unsigned(n: i64, x: u64) -> u64 {
    if n == 0 { return x - 1; }
    return unsigned(n-1, x) + 0;
}
"#;
    let mut calls = String::new();
    let mut expected = String::new();
    // Faults on both sides of the bounded expansion boundary.
    for depth in 0..8 {
        for (expression, message) in [
            (
                format!("base({depth}, 9223372036854775807)"),
                "integer overflow: `+`",
            ),
            (
                format!("argument({}, -9223372036854775808)", depth + 1),
                "integer overflow: `-`",
            ),
            (format!("result({})", depth + 2), "integer overflow: `+`"),
            (
                format!("negative({depth}, -9223372036854775808)"),
                "integer overflow: negation of `i64::MIN`",
            ),
            (format!("narrow({depth}, 127)"), "integer overflow: `+`"),
            (
                format!("shift({depth}, 64)"),
                "integer overflow: `<<` shift amount outside 0..64",
            ),
            (format!("unsigned({depth}, 0)"), "integer overflow: `-`"),
        ] {
            calls.push_str(&format!("if true {{ defer match recover() {{ Some(info) => println(info.message), None => println(\"missed\") }} println({expression}); }}\n"));
            expected.push_str(message);
            expected.push('\n');
        }
    }
    calls.push_str("if true { defer match recover() { Some(info) => println(info.message), None => {} } println(base(3, 9223372036854775807) + shift(3, 64)); }\n");
    expected.push_str("integer overflow: `+`\ndone\n");
    let source = format!("{functions}\nfn main() {{ {calls} println(\"done\"); }}");
    let project = TestProject::new("checked_recursion_guards", &[("main.wi", &source)]);
    for mode in MODES {
        let build = project.compile_with_args("main.wi", mode);
        assert!(build.status.success(), "{build:?}");
        let out = project.run();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), expected, "{mode:?}");
    }
}

#[test]
fn checked_recursion_imported_fault_locations_and_trace_cache_policy() {
    let source = "pub fn grow(n: i64, x: i64) -> i64 {\n    if n == 0 { return x * 2; }\n    return grow(n - 1, x) + 1;\n}\n";
    let project = TestProject::new(
        "checked_recursion_trace",
        &[
            ("worker.wi", source),
            (
                "main.wi",
                "import worker; fn main() { println(worker::grow(6, 9223372036854775807)); }",
            ),
        ],
    );
    // Revisit both policies in the same project to exercise persisted artifacts.
    for mode in [
        &["--release"][..],
        &["--release", "--debug-info"][..],
        &[][..],
        &["--release"][..],
    ] {
        let build =
            project.compile_with_args_and_env("main.wi", mode, &[("WILLOW_QUERY_CACHE", "1")]);
        assert!(build.status.success(), "{build:?}");
        let out = project.run();
        assert!(!out.status.success(), "{out:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("integer overflow: `*`"), "{err}");
        assert!(err.contains("worker.wi:2:26"), "{err}");
        if mode.is_empty() || mode.contains(&"--debug-info") {
            assert!(
                err.matches("grow at ").count() >= 7,
                "every source frame: {err}"
            );
        }
    }
}

#[test]
fn checked_recursion_preserves_active_panic_cleanup_and_cancellation() {
    let source = r#"
fn product(n: i64) -> i64 {
    if n < 2 { return 1; }
    return n * product(n-1);
}
fn fib(n: i64) -> i64 {
    if n < 2 { return n; }
    return fib(n-1) + fib(n-2);
}
fn active() {
    defer match recover() { Some(info) => println(info.message), None => {} }
    defer {
        println(product(10));
        if true {
            defer match recover() { Some(info) => println(info.message), None => {} }
            product(21);
        }
    }
    panic("outer");
}
fn work(ready: AtomicBool, continued: AtomicBool) {
    defer println("cancel cleanup");
    ready.store(true);
    fib(45);
    continued.store(true);
}
fn main() {
    active();
    let ready = AtomicBool::new(false);
    let continued = AtomicBool::new(false);
    let task = spawn work(ready, continued);
    while !ready.load() { yield(); }
    task.cancel();
    task.join_result();
    println(continued.load());
}
"#;
    let project = TestProject::new("checked_recursion_cleanup", &[("main.wi", source)]);
    for mode in [&[][..], &["--release"][..]] {
        let build = project.compile_with_args("main.wi", mode);
        assert!(build.status.success(), "{build:?}");
        for budget in ["1", "256"] {
            let out = project.run_with_env_timeout(
                &[
                    ("WILLOW_WORKERS", "1"),
                    ("WILLOW_TASK_BUDGET", budget),
                    ("WILLOW_GC_STRESS", "alloc,scheduler"),
                ],
                std::time::Duration::from_secs(30),
            );
            assert!(out.status.success(), "{out:?}");
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                "3628800\ninteger overflow: `*`\nouter\ncancel cleanup\nfalse\n"
            );
        }
    }
}

#[test]
fn checked_recursion_generated_calls_and_guards_have_fixed_expansion_bound() {
    for count in [1, 4, 12] {
        let functions: String = (0..count).map(|i| format!(
            "fn tree{i}(n: i64) -> i64 {{ if n < 2 {{ return n; }} return tree{i}(n-1) + tree{i}(n-2); }}\n"
        )).collect();
        let calls: String = (0..count)
            .map(|i| format!("println(tree{i}(8));"))
            .collect();
        let source = format!("{functions} fn main() {{ {calls} }}");
        for (release, recursive_sites, guards) in [(false, 2, 3), (true, 8, 21)] {
            let events = compile_and_collect_relocations_by_function(&source, &[], release);
            for i in 0..count {
                let name = format!("tree{i}");
                let body: Vec<_> = events.iter().filter(|(owner, _)| owner == &name).collect();
                assert_eq!(
                    body.iter()
                        .filter(|(_, target)| target.trim_start_matches('_') == name)
                        .count(),
                    recursive_sites,
                    "{name}: {body:?}"
                );
                assert_eq!(
                    body.iter()
                        .filter(|(_, target)| target.trim_start_matches('_')
                            == "willow_int_overflow_panic")
                        .count(),
                    guards,
                    "{name}: {body:?}"
                );
            }
        }
    }
}
