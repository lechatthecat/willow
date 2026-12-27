use super::*;

// ── Ordinary calls and scheduler task identity ──────────────────────────────
// Inferred suspension preserves the ordinary call chain in compiler frames;
// native/foreign boundaries borrow execution stacks. Perspectives:
//  1. a wait three ordinary calls deep keeps the caller's task id
//  2. a peer task runs on the single worker while that chain is parked
//  3. the same for a timer wait in a nested call
//  4. two tasks parked in socket accept on one worker both make progress
//  5. two CPU-bound spawns plus the busy parent finish on one worker
//     (preemption) and on four workers (parallel), with distinct task ids
//  6. cancellation of a task parked in join unwinds its chain once
//  7. cancellation of a task parked in select removes both registrations
//  8. cancellation of a task parked in socket accept unwinds its chain
//  9. cancelling one parked task leaves a parked bystander untouched
// 10. spurious wakes of a parked receiver neither lose nor duplicate a value
// 11. the losing select arm leaves no waiter behind: a late value stays
//     buffered for the next receiver
// 12. cancel racing completion: each round reports Ok or Cancelled, and the
//     defer runs exactly once
// 13. a task migrating across four workers keeps its id over many yields
// 14. spawn arguments, parked locals and results survive full GC stress
// 15. many tasks parked at depth 32 all resume with correct results
// 16. repeated sequential spawns reuse stacks without leaking state
// 17. filesystem, bounded and unbounded channel waits inside nested calls
// 18. `main` has its own task id; an unjoined parked task does not keep the
//     program alive past `main`
// 19. a nested impossible wait in `main` is a reported deadlock
// 20. defers and panic recovery across nested calls on a spawned task

#[test]
fn stackful_01_02_nested_channel_wait_keeps_task_and_lets_peer_run() {
    let (out, ok) = compile_and_run_with_test_sync(
        r#"
fn leaf(c: &mut Channel<i64>) -> i64 { let v = c.recv(); return v * 1000 + test_current_task(); }
fn mid(c: &mut Channel<i64>) -> i64 { return (match c { captured_argument0 => (|| { let mut local_channel0=captured_argument0; leaf(&mut local_channel0) })() }); }
fn top(c: &mut Channel<i64>) -> i64 { return (match c { captured_argument0 => (|| { let mut local_channel0=captured_argument0; mid(&mut local_channel0) })() }); }
fn feeder(c: &mut Channel<i64>, owner: i64, ran: &mut AtomicI64) {
    while !test_task_parked(owner) { yield(); }
    ran.store(1);
    c.send(7);
}
fn main() {
    let me = test_current_task();
    let c = Channel<i64>::new();
    let ran = AtomicI64::new(0);
    let f = (match c { captured_argument0 => match me { captured_argument1 => match ran { captured_argument2 => spawn (|| { let mut local_channel0=captured_argument0; let mut local_channel2=captured_argument2; feeder(&mut local_channel0, captured_argument1, &mut local_channel2) })() } } });
    let got = (match c { captured_argument0 => (|| { let mut local_channel0=captured_argument0; top(&mut local_channel0) })() });
    println(got - me == 7000);
    println(ran.load());
    f.join();
}
"#,
        &[("WILLOW_WORKERS", "1")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "true\n1\n");
}

#[test]
fn stackful_03_nested_timer_wait_lets_peer_run() {
    let (out, ok) = compile_and_run_with_test_sync(
        r#"
fn nap(seen: &mut AtomicI64) -> i64 {
    sleep(20);
    while seen.load() == 0 { yield(); }
    return 1;
}
fn outer(seen: &mut AtomicI64) -> i64 { return (match seen { captured_argument0 => (|| { let mut local_channel0=captured_argument0; nap(&mut local_channel0) })() }) + 1; }
fn peer(owner: i64, seen: &mut AtomicI64) {
    while !test_task_parked(owner) { yield(); }
    seen.store(1);
}
fn main() {
    let seen = AtomicI64::new(0);
    let p = (match test_current_task() { captured_argument0 => match seen { captured_argument1 => spawn (|| { let mut local_channel1=captured_argument1; peer(captured_argument0, &mut local_channel1) })() } });
    println((match seen { captured_argument0 => (|| { let mut local_channel0=captured_argument0; outer(&mut local_channel0) })() }));
    println(seen.load());
    p.join();
}
"#,
        &[("WILLOW_WORKERS", "1")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "2\n1\n");
}

#[test]
fn stackful_04_two_socket_waits_progress_on_one_worker() {
    let (out, ok) = compile_and_run_with_test_sync(
        r#"
import std::net;
fn serve(listener: TcpListener, ids: &mut Channel<i64>) -> String {
    ids.send(test_current_task());
    let server = (net::accept_async(listener).join()).unwrap();
    return (net::read_async(server, 64).join()).unwrap();
}
fn send_to(address: String, text: String) {
    let client = (net::connect_async(address).join()).unwrap();
    (net::write_async(client, text).join()).unwrap();
}
fn main() {
    let a = net::bind("127.0.0.1:0").unwrap();
    let b = net::bind("127.0.0.1:0").unwrap();
    let ids = Channel<i64>::new();
    let ta = (match a { captured_argument0 => match ids { captured_argument1 => spawn (|| { let mut local_channel1=captured_argument1; serve(captured_argument0, &mut local_channel1) })() } });
    let tb = (match b { captured_argument0 => match ids { captured_argument1 => spawn (|| { let mut local_channel1=captured_argument1; serve(captured_argument0, &mut local_channel1) })() } });
    let first = ids.recv();
    let second = ids.recv();
    while !test_task_parked(first) || !test_task_parked(second) { yield(); }
    println("both parked");
    send_to(net::local_addr(b).unwrap(), "bee");
    send_to(net::local_addr(a).unwrap(), "ay");
    println(ta.join());
    println(tb.join());
}
"#,
        &[("WILLOW_WORKERS", "1")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "both parked\nay\nbee\n");
}

#[test]
fn stackful_05_cpu_spawns_with_busy_parent_on_one_and_four_workers() {
    let source = r#"
fn burn(started: &mut AtomicI64, n: i64) -> i64 {
    let id = test_current_task();
    started.add(1);
    while started.load() < 3 { }
    let mut acc = 0;
    let mut i = 0;
    while i < n { acc = acc + i % 7; i = i + 1; }
    return id;
}
fn main() {
    let me = test_current_task();
    let started = AtomicI64::new(0);
    let a = (match started { captured_argument0 => match 200000 { captured_argument1 => spawn (|| { let mut local_channel0=captured_argument0; burn(&mut local_channel0, captured_argument1) })() } });
    let b = (match started { captured_argument0 => match 300000 { captured_argument1 => spawn (|| { let mut local_channel0=captured_argument0; burn(&mut local_channel0, captured_argument1) })() } });
    started.add(1);
    while started.load() < 3 { }
    let ia = a.join();
    let ib = b.join();
    println(ia != ib && ia != me && ib != me);
}
"#;
    for workers in ["1", "4"] {
        let (out, ok) = compile_and_run_with_test_sync(source, &[("WILLOW_WORKERS", workers)]);
        assert!(ok, "workers={workers}: {out}");
        assert_eq!(out, "true\n", "workers={workers}");
    }
}

#[test]
fn stackful_06_07_08_09_cancel_parked_join_select_and_accept() {
    let (out, ok) = compile_and_run_with_test_sync(
        r#"
import std::net;
fn hold(c: &mut Channel<i64>) -> i64 { return c.recv(); }
fn forward(c: &mut Channel<i64>, out: &mut Channel<i64>) -> i64 { let v = c.recv(); out.send(v); return v; }
fn join_leaf(gate: &mut Channel<i64>, out: &mut Channel<i64>, ready: &mut Channel<i64>) -> i64 {
    defer println("join leaf");
    let child_gate=gate;let child_out=out;let t = spawn (|| { let mut local_channel0 = child_gate; let mut local_channel1 = child_out; forward(&mut local_channel0, &mut local_channel1) })();
    ready.send(test_current_task());
    return t.join();
}
fn select_leaf(x: &mut Channel<i64>, y: &mut Channel<i64>, ready: &mut Channel<i64>) -> i64 {
    defer println("select leaf");
    ready.send(test_current_task());
    select {
        let v = x.recv() => { return v; }
        let v = y.recv() => { return v; }
    }
    return 0;
}
fn accept_leaf(l: TcpListener, ready: &mut Channel<i64>) -> i64 {
    defer println("accept leaf");
    ready.send(test_current_task());
    let s = net::accept_async(l).join();
    return 1;
}
fn outer_join(gate: &mut Channel<i64>, out: &mut Channel<i64>, ready: &mut Channel<i64>) -> i64 { defer println("join outer"); return (match gate { captured_argument0 => match out { captured_argument1 => match ready { captured_argument2 => (|| { let mut local_channel0=captured_argument0; let mut local_channel1=captured_argument1; let mut local_channel2=captured_argument2; join_leaf(&mut local_channel0, &mut local_channel1, &mut local_channel2) })() } } }); }
fn outer_select(x: &mut Channel<i64>, y: &mut Channel<i64>, ready: &mut Channel<i64>) -> i64 { defer println("select outer"); return (match x { captured_argument0 => match y { captured_argument1 => match ready { captured_argument2 => (|| { let mut local_channel0=captured_argument0; let mut local_channel1=captured_argument1; let mut local_channel2=captured_argument2; select_leaf(&mut local_channel0, &mut local_channel1, &mut local_channel2) })() } } }); }
fn outer_accept(l: TcpListener, ready: &mut Channel<i64>) -> i64 { defer println("accept outer"); return (match l { captured_argument0 => match ready { captured_argument1 => (|| { let mut local_channel1=captured_argument1; accept_leaf(captured_argument0, &mut local_channel1) })() } }); }
fn report(t: Task<i64>) {
    match t.join_result() {
        Ok(v) => println("bad"),
        Err(Cancelled) => println("cancelled"),
    }
}
fn main() {
    let ready = Channel<i64>::new();
    let gate = Channel<i64>::new();
    let bystander_gate = Channel<i64>::new();
    let bystander = spawn (|| { let mut local_channel0 = bystander_gate; hold(&mut local_channel0) })();
    let out = Channel<i64>::new();

    let j = spawn (|| { let mut local_channel0 = gate; let mut local_channel1 = out; let mut local_channel2 = ready; outer_join(&mut local_channel0, &mut local_channel1, &mut local_channel2) })();
    let jid = ready.recv();
    while !test_task_parked(jid) { yield(); }
    j.cancel();
    report(j);
    gate.send(5);
    println(out.recv());

    let x = Channel<i64>::new();
    let y = Channel<i64>::new();
    let s = spawn (|| { let mut local_channel0 = x; let mut local_channel1 = y; let mut local_channel2 = ready; outer_select(&mut local_channel0, &mut local_channel1, &mut local_channel2) })();
    let sid = ready.recv();
    while !test_task_parked(sid) { yield(); }
    s.cancel();
    report(s);
    x.send(1);
    y.send(2);
    println(x.recv() + y.recv());

    let l = net::bind("127.0.0.1:0").unwrap();
    let a = (match l { captured_argument0 => match ready { captured_argument1 => spawn (|| { let mut local_channel1=captured_argument1; outer_accept(captured_argument0, &mut local_channel1) })() } });
    let aid = ready.recv();
    while !test_task_parked(aid) { yield(); }
    a.cancel();
    report(a);

    bystander_gate.send(9);
    println(bystander.join());
}
"#,
        &[],
    );
    assert!(ok, "{out}");
    assert_eq!(
        out,
        "join leaf\njoin outer\ncancelled\n5\nselect leaf\nselect outer\ncancelled\n3\naccept leaf\naccept outer\ncancelled\n9\n"
    );
}

#[test]
fn stackful_10_11_spurious_wakes_and_select_loser_registration() {
    let (out, ok) = compile_and_run_with_test_sync(
        r#"
fn recv_one(c: &mut Channel<i64>, ready: &mut Channel<i64>) -> i64 {
    ready.send(test_current_task());
    return c.recv();
}
fn main() {
    let c = Channel<i64>::new();
    let ready = Channel<i64>::new();
    // Installs the event hook that counts parks.
    test_observe_next_task();
    let t = spawn (|| { let mut local_channel0 = c; let mut local_channel1 = ready; recv_one(&mut local_channel0, &mut local_channel1) })();
    let id = ready.recv();
    let mut round = 0;
    while round < 5 {
        while test_task_parks(id) <= round { yield(); }
        test_wake_task(id);
        round = round + 1;
    }
    while !test_task_parked(id) { yield(); }
    c.send(41);
    c.send(42);
    println(t.join());
    println(c.recv());

    let x = Channel<i64>::new();
    let y = Channel<i64>::new();
    x.send(1);
    select {
        let v = x.recv() => { println(v); }
        let v = y.recv() => { println(-v); }
    }
    y.send(2);
    println(y.recv());
}
"#,
        &[],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "41\n42\n1\n2\n");
}

#[test]
fn stackful_12_cancel_racing_completion_runs_cleanup_once() {
    let (out, ok) = compile_and_run_with_env(
        r#"
fn quick(started: &mut AtomicI64, cleanups: &mut AtomicI64) -> i64 {
    started.add(1);
    defer cleanups.add(1);
    yield();
    return 1;
}
fn main() {
    let started = AtomicI64::new(0);
    let cleanups = AtomicI64::new(0);
    let mut i = 0;
    let mut settled = 0;
    while i < 300 {
        let t = (match started { captured_argument0 => match cleanups { captured_argument1 => spawn (|| { let mut local_channel0=captured_argument0; let mut local_channel1=captured_argument1; quick(&mut local_channel0, &mut local_channel1) })() } });
        if i % 2 == 0 { yield(); }
        t.cancel();
        match t.join_result() {
            Ok(v) => { settled = settled + v; }
            Err(Cancelled) => { settled = settled + 1; }
        }
        i = i + 1;
    }
    // A task cancelled before it starts never registers its defer; every
    // started task runs it exactly once.
    println(settled);
    println(cleanups.load() == started.load());
}
"#,
        &[("WILLOW_WORKERS", "4")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "300\ntrue\n");
}

#[test]
fn stackful_13_task_identity_is_stable_across_migration() {
    let (out, ok) = compile_and_run_with_test_sync(
        r#"
import std::collections::Array;
fn wander() -> bool {
    let id = test_current_task();
    let mut i = 0;
    while i < 2000 {
        yield();
        if test_current_task() != id { return false; }
        i = i + 1;
    }
    return true;
}
fn main() {
    let mut tasks = Array<Task<bool>>::new();
    let mut i = 0;
    while i < 16 { tasks.push(spawn wander()); i = i + 1; }
    let mut good = 0;
    for t in tasks { if t.join() { good = good + 1; } }
    println(good);
}
"#,
        &[("WILLOW_WORKERS", "4"), ("WILLOW_TASK_BUDGET", "1")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "16\n");
}

#[test]
fn stackful_14_spawn_arguments_parked_locals_and_results_under_gc_stress() {
    let (out, ok) = compile_and_run_gc_stress_all(
        r#"
class Box { pub text: String; }
fn make(tag: String) -> Box { gc_collect(); return new Box(tag + "!"); }
fn hold(a: Box, b: Box, c: &mut Channel<i64>) -> Box {
    let local = new Box(a.text + b.text);
    let n = c.recv();
    gc_minor_collect();
    gc_collect();
    return new Box(local.text + n.to_string());
}
fn main() {
    let c = Channel<i64>::new();
    let t = (match make("a") { captured_argument0 => match make("b") { captured_argument1 => match c { captured_argument2 => spawn (|| { let mut local_channel2=captured_argument2; hold(captured_argument0, captured_argument1, &mut local_channel2) })() } } });
    gc_collect();
    c.send(3);
    let r = t.join();
    gc_collect();
    println(r.text);
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "a!b!3\n");
}

#[test]
fn stackful_15_many_tasks_parked_deep_in_ordinary_calls() {
    let (out, ok) = compile_and_run(
        r#"
import std::collections::Array;
fn down(c: &mut Channel<i64>, depth: i64) -> i64 {
    if depth == 0 { return c.recv(); }
    return (match c { captured_argument0 => match depth - 1 { captured_argument1 => (|| { let mut local_channel0=captured_argument0; down(&mut local_channel0, captured_argument1) })() } }) + 1;
}
fn main() {
    let c = Channel<i64>::new();
    let mut tasks = Array<Task<i64>>::new();
    let mut i = 0;
    while i < 2000 { tasks.push((match c { captured_argument0 => match 32 { captured_argument1 => spawn (|| { let mut local_channel0=captured_argument0; down(&mut local_channel0, captured_argument1) })() } })); i = i + 1; }
    i = 0;
    while i < 2000 { c.send(i); i = i + 1; }
    let mut sum = 0;
    for t in tasks { sum = sum + t.join(); }
    println(sum);
}
"#,
    );
    assert!(ok, "{out}");
    // sum(0..2000) + 2000 * 32
    assert_eq!(out, "2063000\n");
}

#[test]
fn stackful_16_sequential_spawns_reuse_stacks_cleanly() {
    let (out, ok) = compile_and_run_gc_stress_mode(
        r#"
class Cell { pub v: i64; }
fn deep(n: i64) -> i64 {
    let c = new Cell(n);
    if n == 0 { yield(); return 0; }
    return deep(n - 1) + c.v;
}
fn main() {
    let mut total = 0;
    let mut i = 0;
    while i < 500 {
        let t = spawn deep(i % 40);
        total = total + t.join();
        i = i + 1;
    }
    println(total);
}
"#,
        "minor",
    );
    assert!(ok, "{out}");
    // deep(n) = n(n+1)/2; 500 rounds over n = i % 40 are 12 full cycles
    // (12 * 10660) plus n = 0..19 once more (1330).
    assert_eq!(out, "129250\n");
}

#[test]
fn stackful_17_fs_and_channel_waits_in_nested_calls() {
    let (out, ok) = compile_and_run_with_env(
        r#"
import std::fs;
fn read_back(path: String) -> String {
    match fs::read_to_string_async(path).join() {
        Ok(text) => return text,
        Err(e) => return "err",
    }
}
fn fill(c: &mut Channel<i64>, n: i64) { let mut i = 0; while i < n { c.send(i); i = i + 1; } }
fn drain(c: &mut Channel<i64>, n: i64) -> i64 { let mut s = 0; let mut i = 0; while i < n { s = s + c.recv(); i = i + 1; } return s; }
fn nested_drain(c: &mut Channel<i64>, n: i64) -> i64 { return (match c { captured_argument0 => match n { captured_argument1 => (|| { let mut local_channel0=captured_argument0; drain(&mut local_channel0, captured_argument1) })() } }); }
fn main() {
    let path = fs::temp_path("stackful_fs");
    fs::write_string(path, "file text").unwrap();
    println(read_back(path));
    fs::remove_file(path).unwrap();
    let bounded = Channel<i64>::with_capacity(1);
    let p = spawn (|| { let mut local_channel0 = bounded; fill(&mut local_channel0, 50) })();
    println((match bounded { captured_argument0 => match 50 { captured_argument1 => (|| { let mut local_channel0=captured_argument0; nested_drain(&mut local_channel0, captured_argument1) })() } }));
    p.join();
    let unbounded = Channel<i64>::new();
    let q = spawn (|| { let mut local_channel0 = unbounded; fill(&mut local_channel0, 50) })();
    println((match unbounded { captured_argument0 => match 50 { captured_argument1 => (|| { let mut local_channel0=captured_argument0; nested_drain(&mut local_channel0, captured_argument1) })() } }));
    q.join();
}
"#,
        &[("WILLOW_WORKERS", "1")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "file text\n1225\n1225\n");
}

#[test]
fn stackful_18_main_identity_and_unjoined_parked_task() {
    let (out, ok) = compile_and_run_with_test_sync(
        r#"
fn forever(c: &mut Channel<i64>) -> i64 { return c.recv(); }
fn id() -> i64 { return test_current_task(); }
fn main() {
    let me = test_current_task();
    println(me != 0);
    println(id() == me);
    let c = Channel<i64>::new();
    let detached = spawn (|| { let mut local_channel0 = c; forever(&mut local_channel0) })();
    println("main done");
}
"#,
        &[],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "true\ntrue\nmain done\n");
}

#[test]
fn stackful_19_nested_impossible_join_in_main_is_a_deadlock() {
    let (out, ok) = compile_and_run_check_exit(
        // The conditional sender keeps the channel open to static analysis,
        // so the wait is only found to be permanent at run time.
        r#"
fn stuck(c: &mut Channel<i64>) -> i64 { return c.recv(); }
fn wait_for(t: Task<i64>) -> i64 { return t.join(); }
fn maybe_send(c: &mut Channel<i64>, flag: &mut AtomicI64) { if flag.load() > 0 { c.send(1); } }
fn main() {
    let c = Channel<i64>::new();
    (match c { captured_argument0 => match AtomicI64::new(0) { captured_argument1 => (|| { let mut local_channel0=captured_argument0; let mut local_channel1=captured_argument1; maybe_send(&mut local_channel0, &mut local_channel1) })() } });
    let t = spawn (|| { let mut local_channel0 = c; stuck(&mut local_channel0) })();
    println(wait_for(t));
    println("UNREACHABLE");
}
"#,
    );
    assert!(!ok, "{out}");
    assert!(out.contains("runtime deadlock"), "{out}");
    assert!(out.contains("await -> task 2"), "{out}");
    assert!(!out.contains("UNREACHABLE"), "{out}");
}

#[test]
fn stackful_20_spawned_task_recovers_a_nested_panic_and_runs_defers_once() {
    let (out, ok) = compile_and_run(
        r#"
fn inner(n: i64) -> i64 {
    defer println("inner defer");
    sleep(1);
    if n > 0 { panic("boom"); }
    return n;
}
fn guarded(n: i64) {
    defer match recover() {
        Some(info) => println("recovered " + info.message),
        None => println("clean"),
    }
    defer println("guard defer");
    println(inner(n));
}
fn main() {
    let a = spawn guarded(1);
    a.join();
    let b = spawn guarded(0);
    b.join();
    println("end");
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(
        out,
        "inner defer\nguard defer\nrecovered boom\ninner defer\n0\nguard defer\nclean\nend\n"
    );
}
