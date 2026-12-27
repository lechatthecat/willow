use crate::support::*;

// ── CancellationToken + TaskScope ────────────────────────────
// Token attachment and scope addition are identity adapters over an existing
// eager Task. Waiting remains `await task` / `await task.result()`; scope exit
// is the explicit `await scope.finish()` operation.

#[test]
fn structured_01_token_cancels_multiple_tasks_and_runs_defers() {
    let (out, ok) = compile_and_run_with_env(
        r#"
fn worker(done: &mut AtomicI64, ready: &mut AtomicI64) {
    defer done.add(1);
    yield();
    ready.add(1);
    let gate = Channel<i64>::new();
    gate.recv();
}

fn main() {
    let done = AtomicI64::new(0);
    let ready = AtomicI64::new(0);
    let token = CancellationToken::new();
    let first = token.attach((match done { captured_argument0 => match ready { captured_argument1 => spawn (|| { let mut local_channel0=captured_argument0; let mut local_channel1=captured_argument1; worker(&mut local_channel0, &mut local_channel1) })() } }));
    let second = token.attach((match done { captured_argument0 => match ready { captured_argument1 => spawn (|| { let mut local_channel0=captured_argument0; let mut local_channel1=captured_argument1; worker(&mut local_channel0, &mut local_channel1) })() } }));
    while ready.load() < 2 { yield(); }
    token.cancel();
    match first.join_result() { Ok(value) => println("bad"), Err(Cancelled) => println("first"), }
    match second.join_result() { Ok(value) => println("bad"), Err(Cancelled) => println("second"), }
    println(done.load());
}
"#,
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "first\nsecond\n2\n");
}

#[test]
fn structured_02_late_attachment_to_cancelled_token_is_cancelled() {
    let (out, ok) = compile_and_run(
        r#"
fn slow() -> i64 { let gate = Channel<i64>::new(); gate.recv(); return 1; }
fn main() {
    let token = CancellationToken::new();
    token.cancel();
    let task = token.attach(spawn slow());
    match task.join_result() { Ok(value) => println(value), Err(Cancelled) => println("cancelled"), }
    println(token.is_cancelled());
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "cancelled\ntrue\n");
}

#[test]
fn structured_03_parent_token_cancels_child_token_participants() {
    let (out, ok) = compile_and_run(
        r#"
fn slow() { let gate = Channel<i64>::new(); gate.recv(); }
fn main() {
    let parent = CancellationToken::new();
    let child = parent.child();
    let task = child.attach(spawn slow());
    parent.cancel();
    match task.join_result() { Ok(value) => println("bad"), Err(Cancelled) => println("child"), }
    println(child.is_cancelled());
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "child\ntrue\n");
}

#[test]
fn structured_04_child_token_cancellation_does_not_propagate_upward() {
    let (out, ok) = compile_and_run(
        r#"
fn value() -> i64 { yield(); return 7; }
fn main() {
    let parent = CancellationToken::new();
    let child = parent.child();
    let parent_task = parent.attach(spawn value());
    child.cancel();
    println(parent_task.join());
    println(parent.is_cancelled());
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "7\nfalse\n");
}

#[test]
fn structured_05_scope_finish_waits_for_all_children() {
    let (out, ok) = compile_and_run_with_test_sync(
        r#"
fn add(total: &mut AtomicI64, value: i64, gate: &mut Channel<i64>) {
    gate.recv();
    total.add(value);
}
fn main() {
    let total = AtomicI64::new(0);
    let gate = Channel<i64>::new();
    let scope = TaskScope::new();
    let first = scope.add((match total { captured_argument0 => match 10 { captured_argument1 => match gate { captured_argument2 => spawn (|| { let mut local_channel0=captured_argument0; let mut local_channel2=captured_argument2; add(&mut local_channel0, captured_argument1, &mut local_channel2) })() } } }));
    let second = scope.add((match total { captured_argument0 => match 20 { captured_argument1 => match gate { captured_argument2 => spawn (|| { let mut local_channel0=captured_argument0; let mut local_channel2=captured_argument2; add(&mut local_channel0, captured_argument1, &mut local_channel2) })() } } }));
    test_observe_next_task();
    let finishing = scope.finish();
    let id = test_observed_task();
    if id <= 0 { panic("scope finish did not spawn its task"); }
    while !test_task_parked(id) { yield(); }
    gate.send(1);
    gate.send(1);
    match finishing.join() { Ok(value) => println(total.load()), Err(Cancelled) => println(-1), }
    first.join();
    second.join();
}
"#,
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "30\n");
}

#[test]
fn structured_06_scope_cancel_finish_returns_cancelled() {
    let (out, ok) = compile_and_run(
        r#"
fn slow(ready: &mut AtomicBool) { yield(); ready.store(true); let gate = Channel<i64>::new(); gate.recv(); }
fn main() {
    let ready = AtomicBool::new(false);
    let scope = TaskScope::new();
    let task = scope.add((match ready { captured_argument0 => spawn (|| { let mut local_channel0=captured_argument0; slow(&mut local_channel0) })() }));
    while !ready.load() { yield(); }
    scope.cancel();
    match scope.finish().join() { Ok(value) => println("bad"), Err(Cancelled) => println("cancelled"), }
    println(task.is_cancelled());
    println(scope.is_cancelled());
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "cancelled\ntrue\ntrue\n");
}

#[test]
fn structured_07_parent_scope_finish_includes_nested_scope() {
    let (out, ok) = compile_and_run_with_test_sync(
        r#"
fn set(value: &mut AtomicI64, gate: &mut Channel<i64>) { gate.recv(); value.add(1); }
fn main() {
    let value = AtomicI64::new(0);
    let gate = Channel<i64>::new();
    let parent = TaskScope::new();
    let child = parent.child();
    parent.add((match value { captured_argument0 => match gate { captured_argument1 => spawn (|| { let mut local_channel0=captured_argument0; let mut local_channel1=captured_argument1; set(&mut local_channel0, &mut local_channel1) })() } }));
    child.add((match value { captured_argument0 => match gate { captured_argument1 => spawn (|| { let mut local_channel0=captured_argument0; let mut local_channel1=captured_argument1; set(&mut local_channel0, &mut local_channel1) })() } }));
    test_observe_next_task();
    let finishing = parent.finish();
    let id = test_observed_task();
    if id <= 0 { panic("scope finish did not spawn its task"); }
    while !test_task_parked(id) { yield(); }
    gate.send(1);
    gate.send(1);
    match finishing.join() { Ok(done) => println(value.load()), Err(Cancelled) => println(-1), }
}
"#,
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "2\n");
}

#[test]
fn structured_08_finish_closes_scope_to_late_tasks() {
    let (out, ok) = compile_and_run(
        r#"
fn slow() -> i64 { let gate = Channel<i64>::new(); gate.recv(); return 1; }
fn main() {
    let scope = TaskScope::new();
    let finishing = scope.finish();
    let late = scope.add(spawn slow());
    match finishing.join() { Ok(value) => println("finished"), Err(Cancelled) => println("bad"), }
    match late.join_result() { Ok(value) => println(value), Err(Cancelled) => println("late-cancelled"), }
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "finished\nlate-cancelled\n");
}

#[test]
fn structured_09_scope_cancel_cleans_channel_waiter() {
    let (out, ok) = compile_and_run_with_test_sync(
        r#"
fn receive(channel: &mut Channel<i64>) -> i64 { return channel.recv(); }
fn main() {
    let channel = Channel<i64>::new();
    let scope = TaskScope::new();
    test_observe_next_task();
    scope.add(spawn (|| { let mut local_channel0 = channel; receive(&mut local_channel0) })());
    let id = test_observed_task();
    if id <= 0 { panic("channel receiver did not spawn its task"); }
    while !test_task_parked(id) { yield(); }
    scope.cancel();
    match scope.finish().join() { Ok(value) => println("bad"), Err(Cancelled) => println("cancelled"), }
    channel.send(42);
    println(channel.recv());
}
"#,
        &[],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "cancelled\n42\n");
}

#[test]
fn structured_10_token_cancel_cleans_netpoll_waiter() {
    let (out, ok) = compile_and_run_with_test_sync(
        r#"
import std::net;
fn main() {
    match net::bind("127.0.0.1:0") {
        Ok(listener) => {
            let token = CancellationToken::new();
            test_observe_next_task();
            let accepting = token.attach(net::accept_async(listener));
            let id = test_observed_task();
            if id <= 0 { panic("accept did not spawn its task"); }
            while !test_task_parked(id) { yield(); }
            token.cancel();
            match accepting.join_result() { Ok(stream) => println("bad"), Err(Cancelled) => println("cancelled"), }
        }
        Err(error) => println("bind failed"),
    }
}
"#,
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "cancelled\n");
}

#[test]
fn structured_11_token_cancel_cleans_blocking_pool_task() {
    let (out, ok) = compile_and_run(
        r#"
import std::fs;
fn main() {
    let path = fs::temp_path("willow_scope_blocking");
    fs::write_string(path, "payload");
    let token = CancellationToken::new();
    let reading = token.attach(fs::read_to_string_async(path));
    token.cancel();
    match reading.join_result() { Ok(value) => println("completed"), Err(Cancelled) => println("cancelled"), }
    fs::remove_file(path);
}
"#,
    );
    assert!(ok, "{out}");
    assert!(
        out == "cancelled\n" || out == "completed\n",
        "completion racing cancellation must stay safe: {out}"
    );
}

#[test]
fn structured_12_nested_scope_gc_stress_multi_worker() {
    let (out, ok) = compile_and_run_with_env(
        r#"
fn text(value: String) -> String { yield(); return value + "!"; }
fn main() {
    let parent = TaskScope::new();
    let child = parent.child();
    let first = parent.add(spawn text("a" + "b"));
    let second = child.add(spawn text("c" + "d"));
    match parent.finish().join() { Ok(value) => println("done"), Err(Cancelled) => println("bad"), }
    println(first.join());
    println(second.join());
}
"#,
        &[
            ("WILLOW_WORKERS", "5"),
            ("WILLOW_GC_STRESS", "alloc"),
            ("WILLOW_TASK_BUDGET", "1"),
        ],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "done\nab!\ncd!\n");
}

#[test]
fn structured_13_non_task_attachment_is_rejected() {
    let (ok, stderr) = compile_with_compiler_env(
        "fn main() { let token = CancellationToken::new(); token.attach(1); }",
        &[],
    );
    assert!(!ok);
    assert!(stderr.contains("expects `Task<T>`"), "{stderr}");
}

#[test]
fn structured_14_concurrent_finish_calls_report_one_cancelled_outcome() {
    let (out, ok) = compile_and_run_with_env(
        r#"
fn slow() { let gate = Channel<i64>::new(); gate.recv(); }
fn main() {
    let scope = TaskScope::new();
    scope.add(spawn slow());
    let first = scope.finish();
    let second = scope.finish();
    scope.cancel();
    match first.join() { Ok(value) => println("bad"), Err(Cancelled) => println("first"), }
    match second.join() { Ok(value) => println("bad"), Err(Cancelled) => println("second"), }
}
"#,
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "first\nsecond\n");
}

#[test]
fn structured_15_scope_traces_unbound_completed_task_frames() {
    let (out, ok) = compile_and_run_with_test_sync(
        r#"
fn text(ready: &mut Channel<i64>) -> String {
    ready.send(test_current_task());
    yield();
    return "kept" + "!";
}
fn main() {
    let scope = TaskScope::new();
    let ready = Channel<i64>::new();
    scope.add(spawn (|| { let mut local_channel0 = ready; text(&mut local_channel0) })());
    let id = ready.recv();
    while !test_task_finished(id) { yield(); }
    gc_collect();
    match scope.finish().join() { Ok(value) => println("kept"), Err(Cancelled) => println("bad"), }
}
"#,
        &[("WILLOW_GC_STRESS", "alloc"), ("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "kept\n");
}
