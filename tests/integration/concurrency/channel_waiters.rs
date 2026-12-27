use super::*;

// ── Many waiters on one channel ─────────────────────────────
//
// End-to-end coverage the unit tests cannot give: real generated code parking
// hundreds of tasks on a single channel, cancelling some of them, and mixing
// recv and send waiters. Perspectives 29-32 of wait-queue scaling (1-15 cover
// `WaiterQueue`, 16-28 the scheduler's blocked-syscall counter).

/// 29. hundreds of consumers park on ONE channel and every value is taken
///     exactly once, whichever consumer wins it.
#[test]
fn manywait_29_hundreds_of_consumers_share_one_channel() {
    let (out, ok) = compile_and_run_with_test_sync(
        r#"
fn consume(work: &mut Channel<i64>, done: &mut Channel<i64>, ready: &mut Channel<i64>) {
    ready.send(test_current_task());
    let mut total = 0;
    let mut value = work.recv();
    while value != 0 {
        total = total + value;
        value = work.recv();
    }
    done.send(total);
}

fn main() {
    let work = Channel<i64>::new();
    let done = Channel<i64>::new();

    let ready = Channel<i64>::new();
    let mut spawned = 0;
    while spawned < 200 {
        spawn (|| { let mut local_channel0 = work; let mut local_channel1 = done; let mut local_channel2 = ready; consume(&mut local_channel0, &mut local_channel1, &mut local_channel2) })();
        spawned = spawned + 1;
    }

    let mut registered = 0;
    while registered < 200 {
        let id = ready.recv();
        while !test_task_parked(id) { yield(); }
        registered = registered + 1;
    }
    let mut i = 1;
    while i <= 500 {
        work.send(i);
        i = i + 1;
    }
    let mut stops = 0;
    while stops < 200 {
        work.send(0);
        stops = stops + 1;
    }
    work.close();

    let mut total = 0;
    let mut collected = 0;
    while collected < 200 {
        total = total + done.recv();
        collected = collected + 1;
    }
    println(total);
}
"#,
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "125250\n"); // 1 + 2 + ... + 500
}

/// 30. cancelling waiters parked on a shared channel deregisters them, so the
///     survivors still receive every value (a stale entry would swallow a
///     wake).
#[test]
fn manywait_30_cancelled_waiters_do_not_swallow_wakes() {
    let (out, ok) = compile_and_run_with_test_sync(
        r#"
fn park_forever(work: &mut Channel<i64>, ready: &mut Channel<i64>) {
    ready.send(test_current_task());
    work.recv();
}

fn take_one(work: &mut Channel<i64>, done: &mut Channel<i64>, ready: &mut Channel<i64>) {
    ready.send(test_current_task());
    done.send(work.recv());
}

fn main() {
    let work = Channel<i64>::new();
    let done = Channel<i64>::new();

    // Observe every registration before cancellation, even on a loaded host.
    let ready = Channel<i64>::new();
    let mut parked = [spawn (|| { let mut local_channel0 = work; let mut local_channel1 = ready; park_forever(&mut local_channel0, &mut local_channel1) })()];
    let mut spawned = 1;
    while spawned < 100 {
        parked.push(spawn (|| { let mut local_channel0 = work; let mut local_channel1 = ready; park_forever(&mut local_channel0, &mut local_channel1) })());
        spawned = spawned + 1;
    }
    let mut registered = 0;
    while registered < 100 {
        let id = ready.recv();
        while !test_task_parked(id) { yield(); }
        registered = registered + 1;
    }
    let mut i = 0;
    while i < 100 {
        parked[i].cancel();
        parked[i].join_result();
        i = i + 1;
    }

    // One live consumer must still be woken by the send.
    let live = spawn (|| { let mut local_channel0 = work; let mut local_channel1 = done; let mut local_channel2 = ready; take_one(&mut local_channel0, &mut local_channel1, &mut local_channel2) })();
    let live_id = ready.recv();
    while !test_task_parked(live_id) { yield(); }
    work.send(7);
    println(done.recv());
    live.join();
}
"#,
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "7\n");
}

/// 31. many producers park on ONE full bounded channel; each freed slot wakes
///     one producer until the queue drains, with no loss or duplication.
#[test]
fn manywait_31_many_producers_park_on_one_bounded_channel() {
    let (out, ok) = compile_and_run_with_test_sync(
        r#"
fn produce(work: &mut Channel<i64>, ready: &mut Channel<i64>, value: i64) {
    ready.send(test_current_task());
    work.send(value);
}

fn main() {
    let work = Channel<i64>::with_capacity(2);
    let ready = Channel<i64>::new();
    work.send(0);
    work.send(0);

    let mut spawned = 0;
    while spawned < 150 {
        spawn (|| { let mut local_channel0 = work; let mut local_channel1 = ready; produce(&mut local_channel0, &mut local_channel1, 1) })();
        spawned = spawned + 1;
    }

    let mut registered = 0;
    while registered < 150 {
        let id = ready.recv();
        while !test_task_parked(id) { yield(); }
        registered = registered + 1;
    }
    // Drain the two setup values only after every producer is parked.
    work.recv();
    work.recv();
    let mut total = 0;
    let mut received = 0;
    while received < 150 {
        total = total + work.recv();
        received = received + 1;
    }
    println(total);
}
"#,
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "150\n");
}

/// 32. a select loop repeatedly registers and unregisters on the same
///     channels; the waiter queues must not grow without bound or start
///     dropping wakes.
#[test]
fn manywait_32_repeated_select_registration_stays_correct() {
    let (out, ok) = compile_and_run_with_test_sync(
        r#"
fn feed(ch: &mut Channel<i64>, rounds: &mut Channel<i64>, count: i64) {
    let mut i = 0;
    while i < count {
        let selecting = rounds.recv();
        while !test_task_parked(selecting) { yield(); }
        ch.send(1);
        i = i + 1;
    }
    ch.close();
}

fn main() {
    let live = Channel<i64>::new();
    let idle = Channel<i64>::new();

    let rounds = Channel<i64>::new();
    let selecting = test_current_task();
    let feeder = spawn (|| { let mut local_channel0 = live; let mut local_channel1 = rounds; feed(&mut local_channel0, &mut local_channel1, 200) })();

    // Every loser iteration re-registers on `idle` and unregisters again.
    let mut taken = 0;
    let mut spins = 0;
    while taken < 200 {
        rounds.send(selecting);
        select {
            let v = live.recv() => { taken = taken + v; }
            let v = idle.recv() => { spins = spins + v; }
        }
    }
    feeder.join();
    println(taken);
    println(spins);
}
"#,
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "200\n0\n");
}
