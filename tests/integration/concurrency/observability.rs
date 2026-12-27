use crate::support::*;

// ── Runtime production observability ──────────────────────────

#[test]
fn observability_01_scheduler_trace_reports_lifecycle_and_timer_events() {
    let (out, trace, ok) = compile_and_run_with_virtual_time_output(
        r#"
fn work(ready: &mut Channel<i64>) -> i64 {
    ready.send(test_current_task());
    sleep(2);
    return 42;
}
fn main() {
    test_set_time(0);
    let ready = Channel<i64>::new();
    let task = spawn (|| { let mut local_channel0 = ready; work(&mut local_channel0) })();
    let id = ready.recv();
    while !test_task_parked(id) { yield(); }
    // The sleep is registered at 0; advancing to 3 makes its 2ms deadline due.
    test_set_time(3);
    println(task.join());
}
"#,
        &[("WILLOW_SCHED_TRACE", "1"), ("WILLOW_WORKERS", "5")],
    );
    assert!(
        ok,
        "scheduler trace fixture failed or timed out: {out}{trace}"
    );
    assert_eq!(out, "42\n");
    assert!(trace.contains("[sched]"), "{trace}");
    assert!(trace.contains("event=task_spawn"), "{trace}");
    assert!(trace.contains("event=task_poll"), "{trace}");
    assert!(trace.contains("event=timer_wake"), "{trace}");
    assert!(trace.contains("event=task_complete"), "{trace}");
    assert!(
        trace
            .lines()
            .any(|line| { line.contains("t_ns=3000000 ") && line.contains("event=timer_wake") }),
        "timer events must use the same virtual clock as scheduler deadlines: {trace}"
    );
}

#[test]
fn observability_02_task_trace_reports_cancelled_task_lifecycle() {
    let (out, ok, timed_out) = compile_and_run_with_env_timeout(
        r#"
fn work() { let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv(); }
fn main() {
    let task = spawn work();
    task.cancel();
    match task.join_result() {
        Ok(value) => println("bad"),
        Err(Cancelled) => println("cancelled"),
    }
}
"#,
        &[("WILLOW_TASK_TRACE", "1"), ("WILLOW_WORKERS", "5")],
        std::time::Duration::from_secs(15),
    );
    assert!(!timed_out, "task trace run timed out: {out}");
    assert!(ok, "{out}");
    assert!(
        out.starts_with("cancelled\n"),
        "program output changed: {out}"
    );
    assert!(out.contains("[task]"), "{out}");
    assert!(out.contains("event=task_cancel_requested"), "{out}");
    assert!(out.contains("event=task_cancelled"), "{out}");
}
