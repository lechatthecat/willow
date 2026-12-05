//! Deterministic return-protocol costs, plus portable callback consumers.
use super::support::*;

#[cfg(target_os = "linux")]
#[test]
fn leaf_closure_return_checks_do_not_scale_with_invocations() {
    // The non-leaf control has no panic effect, but its loop can observe
    // cancellation. A panic summary must never substitute for the leaf proof.
    for (body, leaf) in [
        ("x > n ? x : n", true),
        ("{ let mut y = x; while y > n { y = n; } return y; }", false),
    ] {
        for release in [false, true] {
            let mut source = format!(
                "import std::collections::Array;\n\
                 fn make(n: i64) -> fn(i64) -> i64 {{ return |x| {body}; }}\n\
                 fn main() {{ let fs: Array<fn(i64) -> i64> = [];\n\
                 let mut j = 0; while j < 16 {{ fs.push(make(j)); j = j + 1; }}\n\
                 println(0);\n"
            );
            let mut expected = String::from("0\n");
            for calls in [16, 64, 256] {
                source.push_str(&format!(
                    "if true {{ let mut i = 0; let mut sum = 0; while i < {calls} {{\n\
                     let f = fs[i % 16]; sum = sum + f(i); i = i + 1;\n\
                     }} println(sum); }}\n"
                ));
                let sum: i64 = (0..calls).map(|i| if leaf { i } else { i % 16 }).sum();
                expected.push_str(&format!("{sum}\n"));
            }
            source.push('}');
            let id = unique_test_id();
            let input = temp_path(format!("closure_return_{id}.wi"));
            let binary = temp_path(format!("closure_return_{id}"));
            fs::write(&input, source).unwrap();
            let mut compile = Command::new(env!("CARGO_BIN_EXE_willow"));
            compile
                .args(["build", &input, "-o", &binary])
                .env("WILLOW_KEEP_OBJECT", "1");
            if release {
                compile.arg("--release");
            }
            let output = compile.output().unwrap();
            assert!(output.status.success(), "{output:?}");
            let object = object_path(&binary);
            let runtime = build_runtime_staticlib(release);
            let link = Command::new("cc")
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
                .output()
                .unwrap();
            assert!(link.status.success(), "{link:?}");
            let output = Command::new(&binary)
                .env("WILLOW_WORKERS", "1")
                .output()
                .unwrap();
            fs::remove_file(input).unwrap();
            fs::remove_file(object).unwrap();
            remove_output_artifacts(&binary);
            assert!(output.status.success(), "{output:?}");
            assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let counts: Vec<u64> = stderr
                .lines()
                .map(|line| {
                    line.strip_prefix("RETURN_CHECKS ")
                        .expect("counter record")
                        .parse()
                        .unwrap()
                })
                .collect();
            assert_eq!(counts.len(), 4, "{stderr}");
            eprintln!(
                "leaf={leaf}, release={release}, calls=[16,64,256], checks={:?}",
                &counts[1..]
            );
            for (&count, calls) in counts[1..].iter().zip([16, 64, 256]) {
                if leaf {
                    assert_eq!(count, 0, "release={release}, calls={calls}: {stderr}");
                } else {
                    assert!(count >= calls, "release={release}, calls={calls}: {stderr}");
                }
            }
        }
    }
}

#[test]
fn leaf_closure_return_flags_work_in_combinators_and_parallel_map() {
    let source = include_str!("../../example/leaf_closure_callbacks.wi");
    for (out, ok) in [
        compile_and_run(source),
        compile_and_run_release_unchecked(source),
        compile_and_run_gc_stress_all(source),
    ] {
        assert!(ok, "{out}");
        assert_eq!(out, "41\n42\n[40, 40, 42]\n");
    }
}

#[test]
fn leaf_closure_return_preserves_nonleaf_cancellation() {
    let source = r#"
fn worker(ready: AtomicBool, continued: AtomicBool) {
    defer println("cleanup");
    let f = || { ready.store(true); while true {} };
    f();
    continued.store(true);
}
fn main() {
    let ready = AtomicBool::new(false);
    let continued = AtomicBool::new(false);
    let task = spawn worker(ready, continued);
    while !ready.load() { yield(); }
    task.cancel();
    task.join_result();
    println(continued.load());
}
"#;
    let project = TestProject::new("closure_cancel", &[("main.wi", source)]);
    for args in [&[][..], &["--release"][..]] {
        let compiled = project.compile_with_args("main.wi", args);
        assert!(compiled.status.success(), "{compiled:?}");
        for budget in ["1", "256"] {
            let out = project.run_with_env_timeout(
                &[("WILLOW_WORKERS", "1"), ("WILLOW_TASK_BUDGET", budget)],
                std::time::Duration::from_secs(20),
            );
            assert!(out.status.success(), "{out:?}");
            assert_eq!(String::from_utf8_lossy(&out.stdout), "cleanup\nfalse\n");
        }
    }
}
