//! Return checks share the runtime epoch cache without weakening cancellation.
use super::support::*;

#[test]
fn cancellation_epoch_recursive_values_and_runnable_example() {
    let source = include_str!("../../example/recursive_return.wi");
    for (out, ok) in [
        compile_and_run(source),
        compile_and_run_release(source),
        compile_and_run_release_unchecked(source),
        compile_and_run_gc_stress_all(source),
    ] {
        assert!(ok, "{out}");
        assert_eq!(out, "6765\nbottom\ndone\n");
    }
}

#[test]
fn cancellation_epoch_recursive_cancel_unwinds_before_using_results() {
    let source = r#"
fn fib(n: i64) -> i64 {
    if n < 2 { return n; }
    return fib(n - 1) + fib(n - 2);
}
fn chain(n: i64, ready: AtomicBool, continued: AtomicBool) -> i64 {
    defer println(n);
    if n == 0 { ready.store(true); return fib(45); }
    let value = chain(n - 1, ready, continued);
    continued.store(true);
    return value + 1;
}
fn main() {
    let ready = AtomicBool::new(false);
    let continued = AtomicBool::new(false);
    let task = spawn chain(4, ready, continued);
    while !ready.load() { yield(); }
    task.cancel();
    task.join_result();
    println(continued.load());
}
"#;
    let project = TestProject::new("recursive_cancel", &[("main.wi", source)]);
    for args in [
        &[][..],
        &["--release"][..],
        &["--release", "--overflow-checks=false"][..],
    ] {
        let compiled = project.compile_with_args("main.wi", args);
        assert!(compiled.status.success(), "{compiled:?}");
        for budget in ["1", "256"] {
            let output = project.run_with_env_timeout(
                &[
                    ("WILLOW_WORKERS", "1"),
                    ("WILLOW_TASK_BUDGET", budget),
                    ("WILLOW_GC_STRESS", "alloc,scheduler"),
                ],
                std::time::Duration::from_secs(30),
            );
            assert!(output.status.success(), "{output:?}");
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                "0\n1\n2\n3\n4\nfalse\n"
            );
        }
    }
}

#[cfg(target_os = "linux")]
fn run_counted_returns(
    source: &str,
    release: bool,
    instrumentation: &[&str],
) -> std::process::Output {
    let id = unique_test_id();
    let input = temp_path(format!("recursive_return_{id}.wi"));
    let binary = temp_path(format!("recursive_return_{id}"));
    fs::write(&input, source).unwrap();
    let mut compile = Command::new(env!("CARGO_BIN_EXE_willow"));
    compile
        .args(["build", &input, "-o", &binary])
        .env("WILLOW_KEEP_OBJECT", "1");
    if release {
        compile.args(["--release", "--overflow-checks=false"]);
    }
    let output = compile.test_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let object = object_path(&binary);
    let runtime = build_runtime_staticlib(release);
    let mut linker = Command::new("cc");
    linker.args(instrumentation);
    let linked = linker
        .args(["tests/fixtures/closure_return_count.c", &object])
        .arg(runtime.as_ref())
        .args([
            "-no-pie",
            "-lm",
            "-lpthread",
            "-ldl",
            "-Wl,--wrap=willow_unwind_reason",
            "-Wl,--wrap=willow_println_i64",
            "-o",
            &binary,
        ])
        .test_output()
        .unwrap();
    assert!(linked.status.success(), "{linked:?}");
    let output = Command::new(&binary)
        .env("WILLOW_WORKERS", "1")
        .test_output()
        .unwrap();
    fs::remove_file(input).unwrap();
    fs::remove_file(object).unwrap();
    remove_output_artifacts(&binary);
    assert!(output.status.success(), "{output:?}");
    output
}

#[cfg(target_os = "linux")]
#[test]
fn cancellation_epoch_recursive_queries_do_not_scale_with_calls() {
    let source = r#"
fn fib(n: i64) -> i64 {
    if n < 2 { return n; }
    return fib(n - 1) + fib(n - 2);
}
fn main() { println(0); println(fib(8)); println(fib(16)); println(fib(24)); }
"#;
    for release in [false, true] {
        let output = run_counted_returns(source, release, &[]);
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "0\n21\n987\n46368\n"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        let counts: Vec<u64> = stderr
            .lines()
            .map(|line| {
                line.strip_prefix("RETURN_CHECKS ")
                    .unwrap()
                    .parse()
                    .unwrap()
            })
            .collect();
        assert_eq!(counts.len(), 4, "{stderr}");
        assert_eq!(&counts[1..], &[0, 0, 0], "{stderr}");
        eprintln!(
            "recursive return release={release}, n=[8,16,24], runtime queries={:?}",
            &counts[1..]
        );
    }
}

#[test]
fn cancellation_epoch_dependent_and_branching_sites_scale_linearly() {
    for branches in [false, true] {
        let source = |sites: usize| {
            let calls: String = (0..sites)
                .map(|i| {
                    if branches {
                        format!("if x == {i} {{ total = total + fib(x); }}")
                    } else {
                        "total = fib(total & 7);".to_owned()
                    }
                })
                .collect();
            format!(
                "fn fib(n: i64) -> i64 {{ if n < 2 {{ return n; }} return fib(n - 1) + fib(n - 2); }} fn probe(x: i64) -> i64 {{ let mut total = x; defer println(99); {calls} return total; }} fn main() {{ println(probe(3)); }}"
            )
        };
        let mut counts = Vec::new();
        for sites in [1, 9, 65] {
            let relocations =
                compile_and_collect_relocations_by_function(&source(sites), &[], true);
            let checks = relocations
                .iter()
                .filter(|(owner, target)| owner == "probe" && target == "willow_unwind_reason")
                .count();
            let cleanup = relocations
                .iter()
                .filter(|(owner, target)| owner == "probe" && target == "willow_println_i64")
                .count();
            let bytes =
                compile_and_measure_text_bytes_with_overflow(&source(sites), true, Some(false));
            counts.push((checks, cleanup, bytes));
        }
        eprintln!(
            "return sites branches={branches}, sites=[1,9,65], (checks,cleanup,bytes)={counts:?}"
        );
        assert!(counts[0].0 > 0, "the slow query must remain reachable");
        assert_eq!(counts[2].0 - counts[0].0, 8 * (counts[1].0 - counts[0].0));
        assert_eq!(counts[0].1, counts[1].1);
        assert_eq!(counts[1].1, counts[2].1, "cleanup is shared across returns");
        let short = (counts[1].2 - counts[0].2) / 8;
        let long = (counts[2].2 - counts[1].2) / 56;
        assert!(long * 4 <= short * 5, "{counts:?}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn cancellation_epoch_request_after_last_poll_is_observed_on_return() {
    // The C print wrapper requests cancellation after the final safepoint in
    // trigger. Only the generated return gate can prevent use of its result.
    let source = r#"
fn trigger(n: i64) -> i64 {
    if n > 0 { return trigger(n - 1) + 1; }
    println(777);
    return 42;
}
fn worker() {
    defer println(888);
    println(trigger(8));
    println(999);
}
fn main() {
    let task = spawn worker();
    task.join_result();
    println(111);
}
"#;
    for release in [false, true] {
        let output = run_counted_returns(source, release, &["-DREQUEST_CANCEL_AFTER_PRINT"]);
        assert_eq!(String::from_utf8_lossy(&output.stdout), "777\n888\n111\n");
        let stderr = String::from_utf8_lossy(&output.stderr);
        let checks: Vec<u64> = stderr
            .lines()
            .map(|line| {
                line.strip_prefix("RETURN_CHECKS ")
                    .unwrap()
                    .parse()
                    .unwrap()
            })
            .collect();
        assert_eq!(checks.len(), 3, "{stderr}");
        assert!(
            checks[1] > 0,
            "a changed epoch must query the runtime: {stderr}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn cancellation_epoch_string_build_queries_do_not_scale_with_allocations() {
    let source = r#"
fn build(n: i64) -> i64 {
    let mut total: i64 = 0;
    let mut i = 0 - n / 2;
    while i < n - n / 2 {
        let s = "k" + i.to_string() + ":" + (i * 7).to_string();
        total = total + s.len();
        i = i + 1;
    }
    return total;
}
fn main() {
    println(0);
    println(build(1));
    println(build(16));
    println(build(256));
    println(build(4096));
}
"#;
    let sizes = [1i64, 16, 256, 4096];
    let mut expected = String::from("0\n");
    for n in sizes {
        let bytes: usize = (-n / 2..n - n / 2)
            .map(|i| format!("k{i}:{}", i * 7).len())
            .sum();
        expected.push_str(&format!("{bytes}\n"));
    }
    for release in [false, true] {
        let output = run_counted_returns(
            source,
            release,
            &["-DCOUNT_STRING_CONCAT", "-Wl,--wrap=willow_string_concat_n"],
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let rows: Vec<_> = stderr.lines().collect();
        assert_eq!(rows.len(), 10, "{stderr}");
        for (row, n) in rows.chunks_exact(2).skip(1).zip(sizes) {
            assert_eq!(row[0], "RETURN_CHECKS 0", "{stderr}");
            assert_eq!(row[1], format!("CONCAT_CALLS {n}"), "{stderr}");
        }
        eprintln!("string build release={release}, sizes={sizes:?}\n{stderr}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn cancellation_epoch_string_build_observes_cancel_before_using_result() {
    // Inject at the runtime concat return, after the loop/entry poll. The
    // generated return gate must discard the result and run cleanup once.
    let source = r#"
fn worker(n: i64) {
    defer println(888);
    let s = "k" + n.to_string() + ":" + (n * 7).to_string();
    println(s.len());
    println(999);
}
fn main() {
    let task = spawn worker(42);
    task.join_result();
    println(111);
}
"#;
    for release in [false, true] {
        let output = run_counted_returns(
            source,
            release,
            &[
                "-DCOUNT_STRING_CONCAT",
                "-DREQUEST_CANCEL_AFTER_CONCAT",
                "-Wl,--wrap=willow_string_concat_n",
            ],
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), "888\n111\n");
        let stderr = String::from_utf8_lossy(&output.stderr);
        let rows: Vec<_> = stderr.lines().collect();
        assert_eq!(rows.len(), 4, "{stderr}");
        let checks: u64 = rows[0]
            .strip_prefix("RETURN_CHECKS ")
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            checks >= 1,
            "a changed epoch must query the runtime: {stderr}"
        );
        assert_eq!(rows[1], "CONCAT_CALLS 1", "{stderr}");
        assert_eq!(rows[3], "CONCAT_CALLS 0", "{stderr}");
    }
}
