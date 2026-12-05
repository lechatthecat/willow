//! Interface return protocols require a proof covering every actual slot body.
use super::support::*;

#[test]
fn interface_leaf_return_dependent_sites_keep_linear_machine_code() {
    for targets in [1, 4, 8] {
        let source = |sites: usize| {
            let classes: String = (0..targets).map(|i| format!(
                "class V{i} implements Value {{ pub n: i64; pub fn get(self, x: i64) -> i64 {{ return self.n + x; }} }}"
            )).collect();
            format!(
                "interface Value {{ fn get(self, x: i64) -> i64; }} {classes}
                fn probe(v: Value) -> i64 {{ let mut n = 1; {} return n; }}
                fn main() {{ println(probe(new V0(3))); }}",
                "n = n + v.get(n);".repeat(sites)
            )
        };
        let bytes = [1, 9, 65].map(|sites| {
            compile_and_measure_text_bytes_with_overflow(&source(sites), true, Some(false))
        });
        let short = (bytes[1] - bytes[0]) / 8;
        let long = (bytes[2] - bytes[1]) / 56;
        eprintln!("interface targets={targets}, sites=[1,9,65], text_bytes={bytes:?}");
        assert!(long * 4 <= short * 5, "targets={targets}: {bytes:?}");
        let (out, ok) = compile_and_run_release_unchecked(&source(9));
        assert!(ok, "{out}");
        assert_eq!(out, "2045\n");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn interface_leaf_return_checks_scale_only_for_nonleaf_slots() {
    for classes in [1, 4, 8] {
        for mixed in [false, true] {
            for release in [false, true] {
                let mut source = String::from(
                    "import std::collections::Array;\ninterface Value { fn get(self) -> i64; }\n",
                );
                for class in 0..classes {
                    let body = if mixed && class == classes - 1 {
                        "let mut n = self.n; while n > 0 { n = 0; } return n;"
                    } else {
                        "return self.n;"
                    };
                    source.push_str(&format!(
                        "class V{class} implements Value {{ pub n: i64; pub fn get(self) -> i64 {{ {body} }} }}\n"
                    ));
                }
                source.push_str("fn main() { let values: Array<Value> = [];\n");
                for class in 0..classes {
                    source.push_str(&format!("values.push(new V{class}({class}));\n"));
                }
                source.push_str("println(0);\n");
                let mut expected = String::from("0\n");
                for calls in [16, 64, 256] {
                    source.push_str(&format!(
                        "if true {{ let mut i = 0; let mut sum = 0; while i < {calls} {{\n\
                         sum = sum + values[i % {classes}].get(); i = i + 1;\n\
                         }} println(sum); }}\n"
                    ));
                    let sum: i64 = (0..calls)
                        .map(|i| {
                            let value = i % classes;
                            if mixed && value == classes - 1 {
                                0
                            } else {
                                value
                            }
                        })
                        .sum();
                    expected.push_str(&format!("{sum}\n"));
                }
                source.push('}');
                let id = unique_test_id();
                let input = temp_path(format!("interface_return_{id}.wi"));
                let binary = temp_path(format!("interface_return_{id}"));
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
                    "classes={classes}, mixed={mixed}, release={release}, calls=[16,64,256], checks={:?}",
                    &counts[1..]
                );
                for (&count, calls) in counts[1..].iter().zip([16, 64, 256]) {
                    if mixed {
                        assert!(count >= calls, "{stderr}");
                    } else {
                        assert_eq!(count, 0, "{stderr}");
                    }
                }
            }
        }
    }
}

#[test]
fn interface_leaf_return_preserves_mixed_panic_and_checked_overflow() {
    for body in ["panic(\"failed\");", "return self.n + 1;"] {
        let source = format!(
            r#"
interface Value {{ fn get(self) -> i64; }}
class Leaf implements Value {{ pub fn get(self) -> i64 {{ return 42; }} }}
class Fault implements Value {{ pub n: i64; pub fn get(self) -> i64 {{ {body} }} }}
fn run(v: Value) {{ defer {{ if let Some(e) = recover() {{ println("recovered"); }} }} println(v.get()); }}
fn main() {{ run(new Leaf()); run(new Fault(9223372036854775807)); println("done"); }}
"#
        );
        for (out, ok) in [compile_and_run(&source), compile_and_run_release(&source)] {
            assert!(ok, "{out}");
            assert_eq!(out, "42\nrecovered\ndone\n");
        }
    }
}

#[test]
fn interface_leaf_return_preserves_nonleaf_cancellation() {
    let source = r#"
interface Work extends Sync { fn run(self); }
class Worker implements Work {
    pub ready: AtomicBool;
    pub fn run(self) { self.ready.store(true); while true {} }
}
class Leaf implements Work { pub fn run(self) {} }
fn worker(work: Work, continued: AtomicBool) {
    defer println("cleanup");
    work.run();
    continued.store(true);
}
fn main() {
    let ready = AtomicBool::new(false);
    let continued = AtomicBool::new(false);
    let task = spawn worker(new Worker(ready), continued);
    while !ready.load() { yield(); }
    task.cancel();
    task.join_result();
    println(continued.load());
}
"#;
    let project = TestProject::new("interface_cancel", &[("main.wi", source)]);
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

#[test]
fn interface_leaf_return_late_unit_target_keeps_unwind_protocol() {
    for interface in [true, false] {
        let (value, leaf, fault) = if interface {
            (
                "pub interface Value { fn get(self) -> i64; }",
                "pub class Leaf implements Value { pub fn get(self) -> i64 { return 42; } }",
                "class Fault implements Value { pub fn get(self) -> i64 { panic(\"late target\"); } }",
            )
        } else {
            (
                "pub open class Value { pub open fn get(self) -> i64 { return 42; } }",
                "pub class Leaf extends Value {}",
                "class Fault extends Value { pub override fn get(self) -> i64 { panic(\"late target\"); } }",
            )
        };
        let provider = format!(
            "module values; {value} {leaf} pub fn read(v: Value) -> i64 {{ return v.get(); }}"
        );
        let consumer = format!(
            r#"
import values::Value;
import values::Leaf;
import values::read;
{fault}
fn run(v: Value) {{
    defer {{ if let Some(e) = recover() {{ println("recovered"); }} }}
    println(read(v));
}}
fn main() {{ run(new Leaf()); run(new Fault()); println("done"); }}
"#
        );
        let project = TestProject::new(
            "late_dispatch_target",
            &[("values.wi", &provider), ("main.wi", &consumer)],
        );
        for args in [&[][..], &["--release"][..]] {
            let compiled = project.compile_with_args("main.wi", args);
            assert!(compiled.status.success(), "{compiled:?}");
            let out = project.run_with_env_timeout(
                &[("WILLOW_GC_STRESS", "all")],
                std::time::Duration::from_secs(20),
            );
            assert!(out.status.success(), "interface={interface}: {out:?}");
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                "42\nrecovered\ndone\n"
            );
        }
    }
}

#[test]
fn interface_leaf_return_runnable_example_and_disabled_effects() {
    let source = include_str!("../../example/interface_leaf_calls.wi");
    for (out, ok) in [
        compile_and_run(source),
        compile_and_run_release_unchecked(source),
        compile_and_run_gc_stress_all(source),
        compile_and_run_with_env(source, &[("WILLOW_PANIC_EFFECTS", "0")]),
    ] {
        assert!(ok, "{out}");
        assert_eq!(out, "42\n43\n42\n");
    }
}
