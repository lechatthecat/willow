use super::*;

// ── Return-position channel recv is a real suspend point ────
// `return ch.recv();` used to fall into the SYNC recv path: it block-drove
// the scheduler from inside its own poll (nested run), could not park, could
// not be cancelled, and aborted 'recv would block' at idle. Now it suspends
// like let/assign/expr-position recv. 20 perspectives: 1 value delivery,
// 2 parks (no abort) + cancellable, 3 clean exit unawaited, 4 close() ->
// type default, 5 String channel, 6 f64 channel, 7 bool channel, 8 two
// sequential return-recv consumers, 9 return-recv task awaited through an
// async chain, 10 defer flushes on the return-recv exit, 11 mixed let+return
// positions in one fn, 12 producer/consumer roundtrip, 13 GC stress,
// 14 is_cancelled true after cancel while parked, 15 10s-idle cancel is
// prompt (no block-drive hang), 16 sync-fn return recv unchanged (value),
// 17 ordinary await returns the delivered value, 18 cancellation-aware await
// returns Err for a cancelled parked consumer, 19 send BEFORE first poll
// (buffered) still returns, 20 two
// channels, inner selected by arg.

#[test]
fn rrecv_01_value() {
    let (out, ok) = compile_and_run_with_test_sync(
        "fn c(ch: &mut Channel<i64>, ready: &mut Channel<i64>) -> i64 { ready.send(test_current_task()); return ch.recv(); }\nfn main() { let ready = Channel<i64>::new(); let ch = Channel<i64>::new(); let h = spawn (|| { let mut local_channel0 = ch; let mut local_channel1 = ready; c(&mut local_channel0, &mut local_channel1) })(); let id = ready.recv(); while !test_task_parked(id) { yield(); } ch.send(42); println(h.join()); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "42\n");
}

#[test]
fn rrecv_02_parks_and_cancellable() {
    let (out, ok) = compile_and_run_with_test_sync(
        "fn c(ch: &mut Channel<i64>, ready: &mut Channel<i64>) -> i64 { ready.send(test_current_task()); return ch.recv(); }\nfn main() { let ready = Channel<i64>::new(); let ch = Channel<i64>::new(); let h = spawn (|| { let mut local_channel0 = ch; let mut local_channel1 = ready; c(&mut local_channel0, &mut local_channel1) })(); let id = ready.recv(); while !test_task_parked(id) { yield(); } h.cancel(); h.join_result(); println(h.is_cancelled()); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "true\n");
}

#[test]
fn rrecv_03_clean_exit_unawaited() {
    let (out, ok) = compile_and_run_with_test_sync(
        "fn c(ch: &mut Channel<i64>, ready: &mut Channel<i64>, done: &mut AtomicI64) -> i64 { defer done.add(1); ready.send(test_current_task()); return ch.recv(); }\nfn main() { let ready = Channel<i64>::new(); let ch = Channel<i64>::new(); let done = AtomicI64::new(0); let h = (match ch { captured_argument0 => match ready { captured_argument1 => match done { captured_argument2 => spawn (|| { let mut local_channel0=captured_argument0; let mut local_channel1=captured_argument1; let mut local_channel2=captured_argument2; c(&mut local_channel0, &mut local_channel1, &mut local_channel2) })() } } }); let id = ready.recv(); while !test_task_parked(id) { yield(); } h.cancel(); while done.load() < 1 { yield(); } println(7); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "7\n");
}

#[test]
fn rrecv_04_close_wakes_then_closed_empty_panics() {
    let (out, ok) = compile_and_run_with_test_sync(
        "fn c(ch: &mut Channel<i64>, ready: &mut Channel<i64>) -> i64 { ready.send(test_current_task()); return ch.recv(); }\nfn main() { let ready = Channel<i64>::new(); let ch = Channel<i64>::new(); let h = spawn (|| { let mut local_channel0 = ch; let mut local_channel1 = ready; c(&mut local_channel0, &mut local_channel1) })(); let id = ready.recv(); while !test_task_parked(id) { yield(); } ch.close(); println(h.join()); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(!ok, "{out}");
    assert!(out.contains("recv on closed empty channel"), "{out}");
}

#[test]
fn rrecv_05_string_channel() {
    let (out, ok) = compile_and_run_with_test_sync(
        "fn c(ch: &mut Channel<String>, ready: &mut Channel<i64>) -> String { ready.send(test_current_task()); return ch.recv(); }\nfn main() { let ready = Channel<i64>::new(); let ch = Channel<String>::new(); let h = spawn (|| { let mut local_channel0 = ch; let mut local_channel1 = ready; c(&mut local_channel0, &mut local_channel1) })(); let id = ready.recv(); while !test_task_parked(id) { yield(); } ch.send(\"hi\"); println(h.join()); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "hi\n");
}

#[test]
fn rrecv_06_f64_channel() {
    let (out, ok) = compile_and_run_with_test_sync(
        "fn c(ch: &mut Channel<f64>, ready: &mut Channel<i64>) -> f64 { ready.send(test_current_task()); return ch.recv(); }\nfn main() { let ready = Channel<i64>::new(); let ch = Channel<f64>::new(); let h = spawn (|| { let mut local_channel0 = ch; let mut local_channel1 = ready; c(&mut local_channel0, &mut local_channel1) })(); let id = ready.recv(); while !test_task_parked(id) { yield(); } ch.send(2.5); println(h.join()); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "2.5\n");
}

#[test]
fn rrecv_07_bool_channel() {
    let (out, ok) = compile_and_run_with_test_sync(
        "fn c(ch: &mut Channel<bool>, ready: &mut Channel<i64>) -> bool { ready.send(test_current_task()); return ch.recv(); }\nfn main() { let ready = Channel<i64>::new(); let ch = Channel<bool>::new(); let h = spawn (|| { let mut local_channel0 = ch; let mut local_channel1 = ready; c(&mut local_channel0, &mut local_channel1) })(); let id = ready.recv(); while !test_task_parked(id) { yield(); } ch.send(true); println(h.join()); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "true\n");
}

#[test]
fn rrecv_08_two_sequential_consumers() {
    let (out, ok) = compile_and_run_with_test_sync(
        "fn c(ch: &mut Channel<i64>, ready: &mut Channel<i64>) -> i64 { ready.send(test_current_task()); return ch.recv(); }\nfn main() { let ready = Channel<i64>::new(); let ch = Channel<i64>::new(); let a = spawn (|| { let mut local_channel0 = ch; let mut local_channel1 = ready; c(&mut local_channel0, &mut local_channel1) })(); let b = spawn (|| { let mut local_channel0 = ch; let mut local_channel1 = ready; c(&mut local_channel0, &mut local_channel1) })(); let id = ready.recv(); while !test_task_parked(id) { yield(); } let second_id = ready.recv(); while !test_task_parked(second_id) { yield(); } ch.send(1); ch.send(2); println(a.join() + b.join()); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "3\n");
}

#[test]
fn rrecv_09_through_async_chain() {
    let (out, ok) = compile_and_run_with_test_sync(
        "fn c(ch: &mut Channel<i64>, ready: &mut Channel<i64>) -> i64 { ready.send(test_current_task()); return ch.recv(); }\nfn outer(ch: &mut Channel<i64>, ready: &mut Channel<i64>) -> i64 { ready.send(test_current_task()); let v = (match ch { captured_argument0 => match ready { captured_argument1 => (|| { let mut local_channel0=captured_argument0; let mut local_channel1=captured_argument1; c(&mut local_channel0, &mut local_channel1) })() } }); return v * 2; }\nfn main() { let ready = Channel<i64>::new(); let ch = Channel<i64>::new(); let h = spawn (|| { let mut local_channel0 = ch; let mut local_channel1 = ready; outer(&mut local_channel0, &mut local_channel1) })(); let id = ready.recv(); while !test_task_parked(id) { yield(); } let second_id = ready.recv(); while !test_task_parked(second_id) { yield(); } ch.send(21); println(h.join()); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "42\n");
}

#[test]
fn rrecv_10_defer_flushes() {
    let (out, ok) = compile_and_run_with_test_sync(
        "fn cl() { println(1); }\nfn c(ch: &mut Channel<i64>, ready: &mut Channel<i64>) -> i64 { ready.send(test_current_task()); defer cl(); return ch.recv(); }\nfn main() { let ready = Channel<i64>::new(); let ch = Channel<i64>::new(); let h = spawn (|| { let mut local_channel0 = ch; let mut local_channel1 = ready; c(&mut local_channel0, &mut local_channel1) })(); let id = ready.recv(); while !test_task_parked(id) { yield(); } ch.send(5); println(h.join()); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "1\n5\n");
}

#[test]
fn rrecv_11_mixed_positions() {
    let (out, ok) = compile_and_run_with_test_sync(
        "fn c(ch: &mut Channel<i64>, ready: &mut Channel<i64>) -> i64 { ready.send(test_current_task()); let a = ch.recv(); ready.send(test_current_task()); return ch.recv(); }\nfn main() { let ready = Channel<i64>::new(); let ch = Channel<i64>::new(); let h = spawn (|| { let mut local_channel0 = ch; let mut local_channel1 = ready; c(&mut local_channel0, &mut local_channel1) })(); let id = ready.recv(); while !test_task_parked(id) { yield(); } ch.send(1); let next_id = ready.recv(); while !test_task_parked(next_id) { yield(); } ch.send(9); println(h.join()); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "9\n");
}

#[test]
fn rrecv_12_producer_roundtrip() {
    let (out, ok) = compile_and_run(
        "fn produce(ch: &mut Channel<i64>) { ch.send(3); ch.send(4); ch.close(); }\nfn consume(ch: &mut Channel<i64>) -> i64 { return ch.recv(); }\nfn main() { let ch = Channel<i64>::new(); let p = spawn (|| { let mut local_channel0 = ch; produce(&mut local_channel0) })(); let a = spawn (|| { let mut local_channel0 = ch; consume(&mut local_channel0) })(); let b = spawn (|| { let mut local_channel0 = ch; consume(&mut local_channel0) })(); println(a.join() + b.join()); p.join(); }",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "7\n");
}

#[test]
fn rrecv_13_gc_stress() {
    let (out, ok) = compile_and_run_with_test_sync(
        "fn c(ch: &mut Channel<String>, ready: &mut Channel<i64>) -> String { ready.send(test_current_task()); return ch.recv(); }\nfn main() { let ready = Channel<i64>::new(); let ch = Channel<String>::new(); let h = spawn (|| { let mut local_channel0 = ch; let mut local_channel1 = ready; c(&mut local_channel0, &mut local_channel1) })(); let id = ready.recv(); while !test_task_parked(id) { yield(); } ch.send(\"a\" + \"b\"); println(h.join()); }",
        &[("WILLOW_WORKERS", "5"), ("WILLOW_GC_STRESS", "alloc")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "ab\n");
}

#[test]
fn rrecv_14_cancel_while_parked() {
    let (out, ok) = compile_and_run_with_test_sync(
        "fn c(ch: &mut Channel<i64>, ready: &mut Channel<i64>) -> i64 { ready.send(test_current_task()); return ch.recv(); }\nfn main() { let ready = Channel<i64>::new(); let ch = Channel<i64>::new(); let h = spawn (|| { let mut local_channel0 = ch; let mut local_channel1 = ready; c(&mut local_channel0, &mut local_channel1) })(); let id = ready.recv(); while !test_task_parked(id) { yield(); } h.cancel(); h.join_result(); println(h.is_cancelled()); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "true\n");
}

#[test]
fn rrecv_15_idle_cancel_prompt() {
    // Nothing else runs: a block-driving recv would hang or abort here.
    let (out, ok) = compile_and_run_with_test_sync(
        "fn c(ch: &mut Channel<i64>, ready: &mut Channel<i64>) -> i64 { ready.send(test_current_task()); return ch.recv(); }\nfn main() { let ready = Channel<i64>::new(); let ch = Channel<i64>::new(); let h = spawn (|| { let mut local_channel0 = ch; let mut local_channel1 = ready; c(&mut local_channel0, &mut local_channel1) })(); let id = ready.recv(); while !test_task_parked(id) { yield(); } h.cancel(); h.join_result(); println(2); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "2\n");
}

#[test]
fn rrecv_16_sync_fn_unchanged() {
    let (out, ok) = compile_and_run(
        "fn produce(ch: &mut Channel<i64>) { ch.send(6); }\nfn take(ch: &mut Channel<i64>) -> i64 { return ch.recv(); }\nfn main() { let ch = Channel<i64>::new(); let p = spawn (|| { let mut local_channel0 = ch; produce(&mut local_channel0) })(); println((match ch { captured_argument0 => (|| { let mut local_channel0=captured_argument0; take(&mut local_channel0) })() })); p.join(); }",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "6\n");
}

#[test]
fn rrecv_17_await_returns_delivered_value() {
    let (out, ok) = compile_and_run_with_test_sync(
        "fn c(ch: &mut Channel<i64>, ready: &mut Channel<i64>) -> i64 { ready.send(test_current_task()); return ch.recv(); }\nfn main() { let ready = Channel<i64>::new(); let ch = Channel<i64>::new(); let h = spawn (|| { let mut local_channel0 = ch; let mut local_channel1 = ready; c(&mut local_channel0, &mut local_channel1) })(); let id = ready.recv(); while !test_task_parked(id) { yield(); } ch.send(8); println(h.join()); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "8\n");
}

#[test]
fn rrecv_18_await_result_err_on_cancel() {
    let (out, ok) = compile_and_run_with_test_sync(
        "fn c(ch: &mut Channel<i64>, ready: &mut Channel<i64>) -> i64 { ready.send(test_current_task()); return ch.recv(); }\nfn main() { let ready = Channel<i64>::new(); let ch = Channel<i64>::new(); let h = spawn (|| { let mut local_channel0 = ch; let mut local_channel1 = ready; c(&mut local_channel0, &mut local_channel1) })(); let id = ready.recv(); while !test_task_parked(id) { yield(); } h.cancel(); match h.join_result() { Ok(v) => println(v), Err(e) => println(9), } }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "9\n");
}

#[test]
fn rrecv_19_send_before_first_poll() {
    let (out, ok) = compile_and_run(
        "fn c(ch: &mut Channel<i64>) -> i64 { return ch.recv(); }\nfn main() { let ch = Channel<i64>::new(); ch.send(55); let h = spawn (|| { let mut local_channel0 = ch; c(&mut local_channel0) })(); println(h.join()); }",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "55\n");
}

#[test]
fn rrecv_20_two_channels() {
    let (out, ok) = compile_and_run_with_test_sync(
        "fn c(ch: &mut Channel<i64>, ready: &mut Channel<i64>) -> i64 { ready.send(test_current_task()); return ch.recv(); }\nfn main() { let ready = Channel<i64>::new(); let x = Channel<i64>::new(); let y = Channel<i64>::new(); let a = spawn (|| { let mut local_channel0 = x; let mut local_channel1 = ready; c(&mut local_channel0, &mut local_channel1) })(); let b = spawn (|| { let mut local_channel0 = y; let mut local_channel1 = ready; c(&mut local_channel0, &mut local_channel1) })(); let id = ready.recv(); while !test_task_parked(id) { yield(); } let second_id = ready.recv(); while !test_task_parked(second_id) { yield(); } x.send(1); y.send(2); println(a.join()); println(b.join()); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "1\n2\n");
}

// Review fixes on the recv suspend arms: is_channel_recv
// matched by NAME only, so a user-defined `recv()` method was hijacked into
// the channel runtime (with an i64 element-type fallback). The arms are now
// gated on the receiver actually typing as Channel<T>. 21 user recv() in
// return position dispatches to the class method, 22 user recv() in let
// position, 23 user recv() in expr-stmt position, 24 channel recv unchanged
// alongside a user recv in the same program.

#[test]
fn rrecv_21_user_recv_return_position() {
    let (out, ok, timed_out) = compile_and_run_with_env_timeout(
        "class Reader { pub base: i64; pub fn recv(self) -> i64 { return self.base + 1; } }\nfn f(x: Reader) -> i64 { return x.recv(); }\nfn main() { println(f(new Reader(41))); }",
        &[("WILLOW_WORKERS", "5")],
        std::time::Duration::from_secs(3),
    );
    assert!(
        !timed_out,
        "user-defined recv() was treated as a channel:\n{out}"
    );
    assert!(ok, "{out}");
    assert_eq!(out, "42\n");
}

#[test]
fn rrecv_22_user_recv_let_position() {
    let (out, ok, timed_out) = compile_and_run_with_env_timeout(
        "class Reader { pub base: i64; pub fn recv(self) -> i64 { return self.base * 2; } }\nfn f(x: Reader) -> i64 { let v = x.recv(); return v; }\nfn main() { println(f(new Reader(5))); }",
        &[("WILLOW_WORKERS", "5")],
        std::time::Duration::from_secs(3),
    );
    assert!(
        !timed_out,
        "user-defined recv() was treated as a channel:\n{out}"
    );
    assert!(ok, "{out}");
    assert_eq!(out, "10\n");
}

#[test]
fn rrecv_23_user_recv_expr_position() {
    let (out, ok, timed_out) = compile_and_run_with_env_timeout(
        "class Reader { pub n: i64; pub fn recv(self) -> i64 { println(self.n); return self.n; } }\nfn f(x: Reader) { x.recv(); }\nfn main() { f(new Reader(7)); }",
        &[("WILLOW_WORKERS", "5")],
        std::time::Duration::from_secs(3),
    );
    assert!(
        !timed_out,
        "user-defined recv() was treated as a channel:\n{out}"
    );
    assert!(ok, "{out}");
    assert_eq!(out, "7\n");
}

#[test]
fn rrecv_24_channel_and_user_recv_coexist() {
    let (out, ok) = compile_and_run_with_test_sync(
        "class Reader { pub b: i64; pub fn recv(self) -> i64 { return self.b; } }\nfn c(ch: &mut Channel<i64>, ready: &mut Channel<i64>, r: Reader) -> i64 { ready.send(test_current_task()); let a = ch.recv(); return a + r.recv(); }\nfn main() { let ready = Channel<i64>::new(); let ch = Channel<i64>::new(); let h = (match ch { captured_argument0 => match ready { captured_argument1 => match new Reader(2) { captured_argument2 => spawn (|| { let mut local_channel0=captured_argument0; let mut local_channel1=captured_argument1; c(&mut local_channel0, &mut local_channel1, captured_argument2) })() } } }); let id = ready.recv(); while !test_task_parked(id) { yield(); } ch.send(40); println(h.join()); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "42\n");
}

#[test]
fn rrecv_25_channel_consumer_example_is_repeatable_with_five_workers() {
    let source = fs::read_to_string("example/channel_consumer.wi").unwrap();
    let expected = "consumer 1 done\n42\nconsumer 2 done\ntrue\n";

    // The old example started both consumers before sending one value. With
    // five workers either waiter could consume it, leaving `await served`
    // parked forever. Repeat enough times to exercise parallel scheduling,
    // while bounding every run so a regression fails instead of hanging CI.
    for iteration in 1..=20 {
        let (out, ok, timed_out) = compile_and_run_with_env_timeout(
            &source,
            &[("WILLOW_WORKERS", "5")],
            std::time::Duration::from_secs(3),
        );
        assert!(
            !timed_out,
            "channel_consumer hung on iteration {iteration}:\n{out}"
        );
        assert!(
            ok,
            "channel_consumer failed on iteration {iteration}:\n{out}"
        );
        assert_eq!(out, expected, "iteration {iteration}");
    }
}

#[test]
fn rrecv_26_nested_arithmetic_and_call_argument_suspend() {
    let (out, ok) = compile_and_run_with_test_sync(
        "fn add(a: i64, b: i64) -> i64 { return a + b; }\nfn c(ch: &mut Channel<i64>, ready: &mut Channel<i64>) -> i64 { ready.send(test_current_task()); return 1 + add(ch.recv(), 2) * 3; }\nfn main() { let ready = Channel<i64>::new(); let ch = Channel<i64>::new(); let h = spawn (|| { let mut local_channel0 = ch; let mut local_channel1 = ready; c(&mut local_channel0, &mut local_channel1) })(); let id = ready.recv(); while !test_task_parked(id) { yield(); } ch.send(4); println(h.join()); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "19\n");
}

#[test]
fn rrecv_27_short_circuit_does_not_probe_unselected_recv() {
    let (out, ok, timed_out) = compile_and_run_with_env_timeout(
        "fn c(ch: &mut Channel<bool>) -> bool { return false && ch.recv(); }\nfn main() { let ch = Channel<bool>::new(); println((match ch { captured_argument0 => (|| { let mut local_channel0=captured_argument0; c(&mut local_channel0) })() })); }",
        &[("WILLOW_WORKERS", "5")],
        std::time::Duration::from_secs(3),
    );
    assert!(!timed_out, "short-circuited recv was evaluated:\n{out}");
    assert!(ok, "{out}");
    assert_eq!(out, "false\n");
}

#[test]
fn rrecv_28_ternary_only_suspends_selected_branch() {
    let (out, ok) = compile_and_run_with_test_sync(
        "fn c(use_left: bool, left: &mut Channel<i64>, right: &mut Channel<i64>, ready: &mut Channel<i64>) -> i64 { ready.send(test_current_task()); return use_left ? left.recv() : right.recv(); }\nfn main() { let ready = Channel<i64>::new(); let a = Channel<i64>::new(); let b = Channel<i64>::new(); let h = spawn (|| { let mut local_channel1 = a; let mut local_channel2 = b; let mut local_channel3 = ready; c(false, &mut local_channel1, &mut local_channel2, &mut local_channel3) })(); let id = ready.recv(); while !test_task_parked(id) { yield(); } b.send(8); println(h.join()); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "8\n");
}

#[test]
fn rrecv_29_while_condition_recv_is_rechecked_after_each_wake() {
    let (out, ok) = compile_and_run_with_test_sync(
        "fn c(ch: &mut Channel<i64>, ready: &mut Channel<i64>) -> i64 { ready.send(test_current_task()); let mut n = 0; while ch.recv() > 0 { n = n + 1; ready.send(test_current_task()); } return n; }\nfn main() { let ready = Channel<i64>::new(); let ch = Channel<i64>::new(); let h = spawn (|| { let mut local_channel0 = ch; let mut local_channel1 = ready; c(&mut local_channel0, &mut local_channel1) })(); let id = ready.recv(); while !test_task_parked(id) { yield(); } ch.send(1); let second_id = ready.recv(); while !test_task_parked(second_id) { yield(); } ch.send(1); let third_id = ready.recv(); while !test_task_parked(third_id) { yield(); } ch.send(0); println(h.join()); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "2\n");
}

#[test]
fn rrecv_30_await_inside_poll_parks_and_is_cancellable() {
    let (out, ok) = compile_and_run_with_test_sync(
        "fn child(ch: &mut Channel<i64>) -> i64 { return ch.recv(); }\nfn parent(ch: &mut Channel<i64>, ready: &mut Channel<i64>) -> i64 { ready.send(test_current_task()); let child_channel=ch; let h = spawn (|| { let mut local_channel0 = child_channel; child(&mut local_channel0) })(); return 1 + h.join(); }\nfn main() { let ready = Channel<i64>::new(); let ch = Channel<i64>::new(); let h = spawn (|| { let mut local_channel0 = ch; let mut local_channel1 = ready; parent(&mut local_channel0, &mut local_channel1) })(); let id = ready.recv(); while !test_task_parked(id) { yield(); } h.cancel(); h.join_result(); println(h.is_cancelled()); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "true\n");
}

#[test]
fn rrecv_31_select_inside_poll_parks_and_wakes() {
    let (out, ok) = compile_and_run_with_test_sync(
        "fn choose(a: &mut Channel<i64>, b: &mut Channel<i64>, ready: &mut Channel<i64>) { ready.send(test_current_task()); select { let v = a.recv() => { println(v); } let v = b.recv() => { println(v + 1); } } }\nfn main() { let ready = Channel<i64>::new(); let a = Channel<i64>::new(); let b = Channel<i64>::new(); let h = spawn (|| { let mut local_channel0 = a; let mut local_channel1 = b; let mut local_channel2 = ready; choose(&mut local_channel0, &mut local_channel1, &mut local_channel2) })(); let id = ready.recv(); while !test_task_parked(id) { yield(); } b.send(41); h.join(); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "42\n");
}

#[test]
fn rrecv_32_parked_select_is_cancellable() {
    let (out, ok) = compile_and_run_with_test_sync(
        "fn choose(a: &mut Channel<i64>, b: &mut Channel<i64>, ready: &mut Channel<i64>) { ready.send(test_current_task()); select { let v = a.recv() => { println(v); } let v = b.recv() => { println(v); } } }\nfn main() { let ready = Channel<i64>::new(); let a = Channel<i64>::new(); let b = Channel<i64>::new(); let h = spawn (|| { let mut local_channel0 = a; let mut local_channel1 = b; let mut local_channel2 = ready; choose(&mut local_channel0, &mut local_channel1, &mut local_channel2) })(); let id = ready.recv(); while !test_task_parked(id) { yield(); } h.cancel(); h.join_result(); println(h.is_cancelled()); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "true\n");
}
