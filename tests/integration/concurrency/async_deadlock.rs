use super::*;

#[test]
fn async_deadlock_reports_both_mutually_waiting_tasks() {
    let source = r#"fn inbox() -> Channel<i64> { return Channel<i64>::new(); }
fn counterpart(request: &mut Channel<i64>, reply: &mut Channel<i64>) {
    reply.send(request.recv());
}
fn main() {
    let request = inbox();
    let reply = inbox();
    let peer = spawn (|| { let mut local_channel0 = request; let mut local_channel1 = reply; counterpart(&mut local_channel0, &mut local_channel1) })();
    request.send(reply.recv());
    peer.join();
}
"#;
    let project = TestProject::new("mutual_channel_wait", &[("main.wi", source)]);
    let compiled = project.compile("main.wi");
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    for workers in ["1", "4"] {
        let output = project.run_with_env_timeout(
            &[("WILLOW_WORKERS", workers)],
            std::time::Duration::from_secs(10),
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert_eq!(stderr.matches("\n  task ").count(), 2, "{stderr}");
        for (name, line) in [("main", 9), ("$lambda.0", 3)] {
            let task = stderr
                .split("\n  task ")
                .skip(1)
                .find(|entry| entry.contains(&format!("({name})")))
                .unwrap_or_else(|| panic!("missing {name}: {stderr}"));
            let wait = task.lines().next().unwrap();
            assert!(
                wait.contains("blocked on channel/select at ")
                    && wait.contains(&format!("main.wi:{line}:")),
                "{task}"
            );
            assert!(task.contains("RecvWait -> channel 0x"), "{task}");
        }
    }
}

#[test]
fn async_deadlock_reports_every_join_in_a_mutual_task_cycle() {
    // The sending contracts keep spawned handles independent of borrowed
    // inputs. Transfer each handle once; main waits for a completion message
    // instead of trying to join a handle it has already transferred.
    let source = r#"class Queues { pub static a: Channel<Task<void>> = Channel<Task<void>>::new(); pub static b: Channel<Task<void>> = Channel<Task<void>>::new(); pub static done: Channel<i64> = Channel<i64>::new(); }
@sending fn left() {
    Queues::a.recv().join();
    Queues::done.send(1);
}
@sending fn right() {
    Queues::b.recv().join();
}
fn main() {
    let a = Queues::a;
    let b = Queues::b;
    let done = Queues::done;
    let x = spawn left();
    let y = spawn right();
    a.send(y);
    b.send(x);
    done.recv();
}
"#;
    let project = TestProject::new("mutual_task_wait", &[("main.wi", source)]);
    let compiled = project.compile("main.wi");
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    for workers in ["1", "4"] {
        let output = project.run_with_env_timeout(
            &[("WILLOW_WORKERS", workers)],
            std::time::Duration::from_secs(10),
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert_eq!(stderr.matches("\n  task ").count(), 3, "{stderr}");
        for (id, name, line, target) in [
            (1, "main", 17, None),
            (2, "left", 3, Some(3)),
            (3, "right", 7, Some(2)),
        ] {
            let task = stderr
                .split("\n  task ")
                .skip(1)
                .find(|entry| entry.starts_with(&format!("{id} ({name})")))
                .unwrap_or_else(|| panic!("missing {name}: {stderr}"));
            let wait = task.lines().next().unwrap();
            let operation = if target.is_some() {
                "await"
            } else {
                "channel/select"
            };
            assert!(
                wait.contains(&format!("blocked on {operation} at "))
                    && wait.contains(&format!("main.wi:{line}:")),
                "{task}"
            );
            if let Some(target) = target {
                assert!(task.contains(&format!("await -> task {target}")), "{task}");
            } else {
                assert!(task.contains("RecvWait -> channel 0x"), "{task}");
            }
        }
    }
}

#[test]
fn async_deadlock_reports_unfinished_main() {
    let cases = [
        r#"
fn worker(c: &mut Channel<i64>) -> i64 { return c.recv(); }
fn main() {
    let c = Channel<i64>::new();
    let t = spawn (|| { let mut local_channel0 = c; worker(&mut local_channel0) })();
    println("waiting");
    println(t.join());
    println("UNREACHABLE");
}
"#,
        r#"
fn main() {
    let c = Channel<i64>::new();
    println(c.recv());
    println("UNREACHABLE");
}
"#,
        r#"
fn main() -> Result<void, String> {
    let c = Channel<i64>::new();
    println(c.recv());
    println("UNREACHABLE");
    return Result::Ok();
}
"#,
        r#"
fn main() {
    let c = Channel<i64>::new();
    select { let v = c.recv() => { println(v); } }
    println("UNREACHABLE");
}

"#,
        r#"
fn relay(x: &mut Channel<i64>, y: &mut Channel<i64>) { y.send(x.recv()); }
fn main() {
    let x = Channel<i64>::new(); let y = Channel<i64>::new();
    let a = spawn (|| { let mut local_channel0 = x; let mut local_channel1 = y; relay(&mut local_channel0, &mut local_channel1) })(); let b = spawn (|| { let mut local_channel0 = y; let mut local_channel1 = x; relay(&mut local_channel0, &mut local_channel1) })();
    a.join(); b.join();
    println("UNREACHABLE");
}
"#,
        r#"
fn main() {
    let c = Channel<i64>::with_capacity(1);
    c.send(1); c.send(2);
    println("UNREACHABLE");
}
"#,
        r#"
fn main() {
    let c = Channel<i64>::new();
    c.recv_opt();
    println("UNREACHABLE");
}
"#,
        r#"
fn receiver(c: &mut Channel<i64>) { c.recv(); }
fn middle(c: &mut Channel<i64>) { let captured=c;let t = spawn (|| { let mut local_channel0 = captured; receiver(&mut local_channel0) })(); t.join(); }
fn main() {
    let c = Channel<i64>::new(); let t = spawn (|| { let mut local_channel0 = c; middle(&mut local_channel0) })(); t.join();
    println("UNREACHABLE");
}
"#,
        r#"
fn main() {
    let a = Channel<i64>::new(); let b = Channel<i64>::new();
    select { let x = a.recv() => {} let y = b.recv() => {} }
    println("UNREACHABLE");
}
"#,
        r#"
fn receiver(c: &mut Channel<i64>) { c.recv(); }
fn main() {
    let a = Channel<i64>::new(); let b = Channel<i64>::new();
    let t = spawn (|| { let mut local_channel0 = a; receiver(&mut local_channel0) })();
    select { let x = t.join() => {} let y = b.recv() => {} }
    println("UNREACHABLE");
}
"#,
    ];
    for (case, source) in cases.iter().enumerate() {
        // Keep exercising the runtime fallback: a returned channel is outside
        // the closed local region checked by the compiler's E2607 analysis.
        let source = format!(
            "fn dynamic_inbox() -> Channel<i64> {{ return Channel<i64>::new(); }}\n{}",
            source.replace("Channel<i64>::new()", "dynamic_inbox()")
        );
        let project = TestProject::new("async_deadlock", &[("main.wi", &source)]);
        let compiled = project.compile("main.wi");
        assert!(
            compiled.status.success(),
            "{}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        for workers in ["1", "4"] {
            let output = project.run_with_env_timeout(
                &[("WILLOW_WORKERS", workers)],
                std::time::Duration::from_secs(10),
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "case={case}, workers={workers}");
            assert!(stderr.contains("deadlock"), "{stderr}");
            let operation = if matches!(case, 0 | 4 | 7 | 9) {
                "blocked on await"
            } else {
                "blocked on channel/select"
            };
            assert!(stderr.contains(operation), "case={case}: {stderr}");
            assert_eq!(output.status.code(), Some(1), "{stderr}");
            assert!(stderr.contains("witness (registered waits"), "{stderr}");
            assert!(stderr.contains("-> channel 0x"), "case={case}: {stderr}");
            if matches!(case, 0 | 4 | 7 | 9) {
                assert!(stderr.contains("await -> task "), "{stderr}");
            }
            if case == 5 {
                assert!(stderr.contains("SendWait"), "{stderr}");
            }
            if case == 7 {
                assert_eq!(stderr.matches("await -> task ").count(), 2, "{stderr}");
                assert_eq!(stderr.matches("\n  task ").count(), 3, "{stderr}");
            }
            if case == 4 {
                assert_eq!(stderr.matches("\n  task ").count(), 3, "{stderr}");
                assert_eq!(stderr.matches("RecvWait -> channel").count(), 2, "{stderr}");
            }
            if case == 8 {
                assert_eq!(stderr.matches("RecvWait -> channel").count(), 2, "{stderr}");
            }
            assert!(
                stderr.contains("main") && stderr.contains("task"),
                "{stderr}"
            );
            assert!(!String::from_utf8_lossy(&output.stdout).contains("UNREACHABLE"));
        }
    }
}

#[test]
fn permanent_wait_compile_witnesses() {
    let worker = "fn waiter(ch: Channel<Task<void>>) { let t = ch.recv(); t.join(); }";
    let cases = [
        "fn main() { let ch = Channel<i64>::new(); println(ch.recv()); }".to_string(),
        format!(
            "{worker} fn main() {{ let c = Channel<Task<void>>::new(); let t = spawn waiter(c); c.send(t); t.join(); }}"
        ),
        format!(
            "{worker} fn main() {{ let a = Channel<Task<void>>::new(); let b = Channel<Task<void>>::new(); let x = spawn waiter(a); let y = spawn waiter(b); a.send(y); b.send(x); x.join(); }}"
        ),
    ];
    for source in cases {
        let project = TestProject::new("permanent_wait", &[("main.wi", &source)]);
        // Repeat to exercise both fresh and cached type/body inputs.
        for _ in 0..2 {
            let output = project.compile("main.wi");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{source}");
            assert!(
                stderr.contains("E2607") && stderr.contains("witness"),
                "{stderr}"
            );
            assert!(!stderr.contains("E2402"), "{stderr}");
        }
    }
}

#[test]
fn permanent_wait_output_aliases_keep_cached_witnesses() {
    for (imports, output) in [
        ("", "print"),
        ("", "std::io::print"),
        ("", "std::io::println"),
        ("import std::io as out;", "out::print"),
        ("import std::io as out;", "out::println"),
        ("import std::io::print as write;", "write"),
        ("import std::io::println as line;", "line"),
    ] {
        let source =
            format!("{imports} fn main() {{ let ch = Channel<i64>::new(); {output}(ch.recv()); }}");
        let project = TestProject::new("output_wait_witness", &[("main.wi", &source)]);
        for _ in 0..2 {
            let result = project.compile("main.wi");
            let stderr = String::from_utf8_lossy(&result.stderr);
            assert!(!result.status.success(), "{source}");
            assert!(
                stderr.contains("E2607") && stderr.contains("witness"),
                "{source}: {stderr}"
            );
            assert!(!stderr.contains("E2402"), "{stderr}");
        }
    }
}

#[test]
fn permanent_wait_valid_example() {
    let project = TestProject::new(
        "permanent_wait_escapes",
        &[(
            "main.wi",
            include_str!("../../../tests/regressions/permanent_wait_escapes.wi"),
        )],
    );
    let output = project.compile("main.wi");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for workers in ["1", "4"] {
        let output = project.run_with_env_timeout(
            &[("WILLOW_WORKERS", workers)],
            std::time::Duration::from_secs(10),
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "42\ntrue\ntimeout\ndefault\ntask timeout\n"
        );
    }
}

#[test]
fn permanent_wait_imported_body_is_unknown() {
    let project = TestProject::new(
        "permanent_wait_import",
        &[
            ("main.wi", "import worker; fn main() { worker::block(); }"),
            (
                "worker.wi",
                "pub fn block() { let ch = Channel<i64>::new(); ch.recv(); }",
            ),
        ],
    );
    let output = project.compile("main.wi");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Do not execute: acceptance means unknown, not proven safe.
}

#[test]
fn permanent_wait_imported_main_is_not_entry() {
    let project = TestProject::new(
        "permanent_wait_imported_main",
        &[
            (
                "main.wi",
                "import worker; fn wrapper() { worker::main(); } fn main() { let t = spawn wrapper(); select { let v = t.join() => {} sleep(1) => {} } }",
            ),
            (
                "worker.wi",
                "pub fn main() { let ch = Channel<i64>::new(); ch.recv(); }",
            ),
        ],
    );
    let output = project.compile("main.wi");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn async_deadlock_preserves_wake_sources_and_detached_exit() {
    let cases = [
        // Empty main and completed/retired main must not look blocked.
        ("fn main() {}", ""),
        ("fn main() { yield(); println(42); }", "42\n"),
        (include_str!("../../../example/async_sleep.wi"), "42\n"),
        // Returning main never waits for detached blocked, sleeping, or
        // runnable tasks to finish. Observe the actual peer state before returning.
        (
            r#"
fn blocked(c: &mut Channel<i64>, ready: &mut Channel<i64>) { ready.send(test_current_task()); c.recv(); }
fn main() {
    let c = Channel<i64>::new(); let ready = Channel<i64>::new(); let t = spawn (|| { let mut local_channel0 = c; let mut local_channel1 = ready; blocked(&mut local_channel0, &mut local_channel1) })();
    let id = ready.recv(); while !test_task_parked(id) { yield(); } println(42);
}
"#,
            "42\n",
        ),
        (
            r#"
fn later(ready: &mut Channel<i64>) { ready.send(test_current_task()); sleep(30); println("UNREACHABLE"); }
fn main() { test_set_time(0); let ready = Channel<i64>::new(); let t = spawn (|| { let mut local_channel0 = ready; later(&mut local_channel0) })(); let id = ready.recv(); while !test_task_parked(id) { yield(); } println(42); }
"#,
            "42\n",
        ),
        (
            r#"
fn spin(started: &mut AtomicBool) { started.store(true); while true { yield(); } }
fn main() { let started = AtomicBool::new(false); let _t = spawn (|| {let mut local=started;spin(&mut local);})(); while !started.load() { yield(); } println(42); }
"#,
            "42\n",
        ),
        // A timer can make another task runnable, which then wakes main.
        (
            r#"
fn producer(c: &mut Channel<i64>, caller: i64) { while !test_task_parked(caller) { yield(); } sleep(10); c.send(42); }
fn main() {
    let c = Channel<i64>::new(); let t = (match c { captured_argument0 => match test_current_task() { captured_argument1 => spawn (|| { let mut local_channel0=captured_argument0; producer(&mut local_channel0, captured_argument1) })() } });
    println(c.recv()); t.join();
}
"#,
            "42\n",
        ),
        (
            r#"
fn main() {
    let c = Channel<i64>::new();
    select { let v = c.recv() => { println(v); } sleep(10) => { println(42); } }
}
"#,
            "42\n",
        ),
        (
            r#"
fn main() {
    let c = Channel<i64>::new();
    select { let v = c.recv() => { println(v); } default => { println(42); } }
}
"#,
            "42\n",
        ),
    ];
    for (case, (source, expected)) in cases.iter().enumerate() {
        if matches!(case, 3 | 4 | 6) {
            for workers in ["1", "4"] {
                let run = if case == 4 {
                    compile_and_run_with_virtual_time_output
                } else {
                    compile_and_run_with_test_sync_output
                };
                let (out, stderr, ok) = run(
                    source,
                    &[("WILLOW_WORKERS", workers), ("WILLOW_GC_STRESS", "alloc")],
                );
                assert!(ok, "case={case}, workers={workers}: {stderr}");
                assert_eq!(out, *expected, "case={case}");
                assert!(!stderr.contains("deadlock"), "{stderr}");
            }
            continue;
        }
        let project = TestProject::new("async_main_progress", &[("main.wi", source)]);
        let compiled = project.compile("main.wi");
        assert!(
            compiled.status.success(),
            "{}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        for workers in ["1", "4"] {
            let output = project.run_with_env_timeout(
                &[("WILLOW_WORKERS", workers), ("WILLOW_GC_STRESS", "alloc")],
                std::time::Duration::from_secs(10),
            );
            assert!(
                output.status.success(),
                "case={case}, workers={workers}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                *expected,
                "case={case}"
            );
            assert!(!String::from_utf8_lossy(&output.stderr).contains("deadlock"));
        }
    }
}

#[test]
fn async_deadlock_valid_protocol_example() {
    let project = TestProject::new(
        "channel_wait_protocol",
        &[(
            "main.wi",
            include_str!("../../../example/channel_wait_protocol.wi"),
        )],
    );
    let compiled = project.compile("main.wi");
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    for workers in ["1", "4"] {
        let output = project.run_with_env_timeout(
            &[("WILLOW_WORKERS", workers), ("WILLOW_GC_STRESS", "alloc")],
            std::time::Duration::from_secs(10),
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert!(!stderr.contains("deadlock"), "{stderr}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "42\ntrue\n");
    }
}
