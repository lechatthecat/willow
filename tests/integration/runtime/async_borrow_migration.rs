use super::*;
use std::time::Duration;

// Scalar borrows held across a task wait. Each task runs on its own native
// stack, which a parked task carries to whichever worker resumes it, so a
// borrowed slot keeps its address across parks, preemption and migration.
// These run the ordinary runtime with two workers, a one-step budget and GC
// stress and check the values every borrower observed.

#[test]
fn task_owned_shadow_roots_survive_preemption() {
    let project = TestProject::new(
        "task_owned_shadow_roots",
        &[(
            "main.wi",
            include_str!("../../../tests/regressions/task_owned_shadow_roots.wi"),
        )],
    );
    for release in [false, true] {
        let args: &[&str] = if release { &["--release"] } else { &[] };
        let compiled = project.compile_with_args("main.wi", args);
        assert!(
            compiled.status.success(),
            "{}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        for stress in ["", "relocate"] {
            let out = project.run_with_env_timeout(
                &[
                    ("WILLOW_WORKERS", "2"),
                    ("WILLOW_TASK_BUDGET", "1"),
                    ("WILLOW_GC_STRESS", stress),
                ],
                Duration::from_secs(30),
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{stderr}");
            assert_eq!(String::from_utf8_lossy(&out.stdout), "76\n");
        }
    }
}

fn run_two_workers(project: &TestProject, expected: &str, stress: &str) {
    let out = project.run_with_env_timeout(
        &[
            ("WILLOW_WORKERS", "2"),
            ("WILLOW_TASK_BUDGET", "1"),
            ("WILLOW_GC_STRESS", stress),
        ],
        Duration::from_secs(120),
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected, "{stderr}");
}

#[test]
fn borrowed_slots_survive_task_waits_on_two_workers() {
    // 24 explicit perspectives: i64/f64/bool × shared/mutable × direct,
    // forwarded, deferred access, and scope-owned task. Every marked task
    // must park, resume on a distinct OS thread and retain a heap-owned slot.
    let mut source = String::new();
    let mut main = String::from("fn main() {");
    let mut expected = String::new();
    for (ty, initial, updated) in [
        ("i64", "41", "42"),
        ("f64", "2.5", "4.25"),
        ("bool", "false", "true"),
    ] {
        for mutable in [false, true] {
            for shape in 0..4 {
                let name = format!("probe_{ty}_{mutable}_{shape}");
                let mode = if mutable { "&mut" } else { "&" };
                let access = if mutable {
                    format!("x = {updated};")
                } else {
                    "println(x);".into()
                };
                let body = if shape == 2 {
                    format!("defer {{ {access} }} sleep(10);")
                } else {
                    format!("sleep(10); {access}")
                };
                source.push_str(&format!(
                    "fn {name}(marker: i64, x: {mode} {ty}) {{ {body} }}"
                ));
                let call = if shape == 1 {
                    source.push_str(&format!("fn forward_{name}(marker: i64, x: {mode} {ty}) {{ sleep(10); let t = spawn {name}(marker, {mode} x); t.join(); }}"));
                    format!("forward_{name}")
                } else {
                    name.clone()
                };
                main.push_str(&format!("if true {{ let mut x = {initial};"));
                if shape == 3 {
                    main.push_str(&format!(
                        "let s = TaskScope::new(); s.add(spawn {call}(731207731, {mode} x)); s.finish().join();"
                    ));
                } else {
                    main.push_str(&format!(
                        "let t = spawn {call}(731207731, {mode} x); t.join();"
                    ));
                }
                main.push_str("println(x); }");
                if !mutable {
                    expected.push_str(&format!("{initial}\n"));
                }
                expected.push_str(&format!("{}\n", if mutable { updated } else { initial }));
            }
        }
    }
    source.push_str(&main);
    source.push('}');
    let project = TestProject::new("borrow_migration", &[("main.wi", &source)]);
    for release in [false, true] {
        let args: &[&str] = if release { &["--release"] } else { &[] };
        let out = project.compile_with_args("main.wi", args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        for stress in ["", "minor", "relocate"] {
            run_two_workers(&project, &expected, stress);
        }
    }

    // Repeated equivalent calls, fan-out to distinct slots in one caller frame
    // and nested chains of borrowing tasks.
    for count in [1, 8, 32] {
        for fanout in [false, true] {
            let mut source = String::from(
                "fn update(marker: i64, x: &mut i64) { sleep(10); x = x + 1; } fn main() {",
            );
            let expected = if fanout {
                source.push_str("let s = TaskScope::new();");
                for i in 0..count {
                    source.push_str(&format!(
                        "let mut x{i} = {i}; s.add(spawn update(731207731, &mut x{i}));"
                    ));
                }
                source.push_str("s.finish().join();");
                for i in 0..count {
                    source.push_str(&format!("println(x{i});"));
                }
                (1..=count).map(|n| format!("{n}\n")).collect::<String>()
            } else {
                source.push_str("let mut x = 0;");
                for _ in 0..count {
                    source
                        .push_str("if true { let t = spawn update(731207731, &mut x); t.join(); }");
                }
                source.push_str("println(x);");
                format!("{count}\n")
            };
            source.push('}');
            let project = TestProject::new("borrow_migration_scaling", &[("main.wi", &source)]);
            let out = project.compile_with_args("main.wi", &[]);
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            run_two_workers(&project, &expected, "");
        }

        let mut source = String::from("fn f0(marker: i64, x: &mut i64) { sleep(10); x = x + 1; }");
        for depth in 1..count {
            source.push_str(&format!("fn f{depth}(marker: i64, x: &mut i64) {{ sleep(10); let t = spawn f{}(marker, &mut x); t.join(); x = x + 1; }}", depth - 1));
        }
        source.push_str(&format!(
            "fn main() {{ let mut x = 0; let t = spawn f{}(731207731, &mut x); t.join(); println(x); }}",
            count - 1
        ));
        let project = TestProject::new("borrow_migration_chain", &[("main.wi", &source)]);
        let out = project.compile_with_args("main.wi", &[]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        run_two_workers(&project, &format!("{count}\n"), "relocate");
    }

    let (out, ok) = compile_and_run(include_str!(
        "../../../tests/regressions/async_borrow_migration.wi"
    ));
    assert!(ok, "{out}");
    assert_eq!(out, "42\n");
}

#[test]
fn mut_borrow_survives_sync_preemption_on_two_workers() {
    let source = "fn heavy(x: &mut i64) { let mut i = 0; while i < 10000 { x = x + 1; i = i + 1; } }\n        fn work(marker: i64, x: &mut i64) { heavy(&mut x); sleep(10); heavy(&mut x); }\n        fn main() { let mut x = 0; let t = spawn work(731207731, &mut x); t.join(); println(x); }";
    let project = TestProject::new("mut_sync_migrate", &[("main.wi", source)]);
    for release in [false, true] {
        let args: &[&str] = if release { &["--release"] } else { &[] };
        let out = project.compile_with_args("main.wi", args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        for stress in ["", "minor", "relocate"] {
            run_two_workers(&project, "20000\n", stress);
        }
    }
}
