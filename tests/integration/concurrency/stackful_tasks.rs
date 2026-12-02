use super::*;

// ── Stackful task execution model ──────────────────────────────────────────
// Every task runs on its own native stack; a wait parks the whole call chain
// and wakes it through the scheduler. Perspectives:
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
async fn leaf(c: Channel<i64>) -> i64 { let v = c.recv(); return v * 1000 + test_current_task(); }
async fn mid(c: Channel<i64>) -> i64 { return await leaf(c); }
async fn top(c: Channel<i64>) -> i64 { return await mid(c); }
async fn feeder(c: Channel<i64>, owner: i64, ran: AtomicI64) {
    while !test_task_parked(owner) { await yield(); }
    ran.store(1);
    c.send(7);
}
async fn main() {
    let me = test_current_task();
    let c = Channel<i64>::new();
    let ran = AtomicI64::new(0);
    let f = spawn feeder(c, me, ran);
    let got = await top(c);
    println(got - me == 7000);
    println(ran.load());
    await f;
}
"#,
        &[("WILLOW_WORKERS", "1")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "true\n1\n");
}

#[test]
fn stackful_03_nested_timer_wait_lets_peer_run() {
    let (out, ok) = compile_and_run_with_env(
        r#"
async fn nap() -> i64 { await sleep(20); return 1; }
async fn outer() -> i64 { return await nap() + 1; }
async fn peer(seen: AtomicI64) { seen.store(1); }
async fn main() {
    let seen = AtomicI64::new(0);
    let p = spawn peer(seen);
    println(await outer());
    println(seen.load());
    await p;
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
async fn serve(listener: TcpListener, ids: Channel<i64>) -> String {
    ids.send(test_current_task());
    let server = (await net::accept_async(listener)).unwrap();
    return (await net::read_async(server, 64)).unwrap();
}
async fn send_to(address: String, text: String) {
    let client = (await net::connect_async(address)).unwrap();
    (await net::write_async(client, text)).unwrap();
}
async fn main() {
    let a = net::bind("127.0.0.1:0").unwrap();
    let b = net::bind("127.0.0.1:0").unwrap();
    let ids = Channel<i64>::new();
    let ta = spawn serve(a, ids);
    let tb = spawn serve(b, ids);
    let first = ids.recv();
    let second = ids.recv();
    while !test_task_parked(first) || !test_task_parked(second) { await yield(); }
    println("both parked");
    await send_to(net::local_addr(b).unwrap(), "bee");
    await send_to(net::local_addr(a).unwrap(), "ay");
    println(await ta);
    println(await tb);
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
async fn burn(started: AtomicI64, n: i64) -> i64 {
    let id = test_current_task();
    started.add(1);
    while started.load() < 3 { }
    let mut acc = 0;
    let mut i = 0;
    while i < n { acc = acc + i % 7; i = i + 1; }
    return id;
}
async fn main() {
    let me = test_current_task();
    let started = AtomicI64::new(0);
    let a = spawn burn(started, 200000);
    let b = spawn burn(started, 300000);
    started.add(1);
    while started.load() < 3 { }
    let ia = await a;
    let ib = await b;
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
async fn hold(c: Channel<i64>) -> i64 { return c.recv(); }
async fn forward(c: Channel<i64>, out: Channel<i64>) -> i64 { let v = c.recv(); out.send(v); return v; }
async fn join_leaf(gate: Channel<i64>, out: Channel<i64>, ready: Channel<i64>) -> i64 {
    defer println("join leaf");
    let t = spawn forward(gate, out);
    ready.send(test_current_task());
    return await t;
}
async fn select_leaf(x: Channel<i64>, y: Channel<i64>, ready: Channel<i64>) -> i64 {
    defer println("select leaf");
    ready.send(test_current_task());
    select {
        let v = x.recv() => { return v; }
        let v = y.recv() => { return v; }
    }
    return 0;
}
async fn accept_leaf(l: TcpListener, ready: Channel<i64>) -> i64 {
    defer println("accept leaf");
    ready.send(test_current_task());
    let s = await net::accept_async(l);
    return 1;
}
async fn outer_join(gate: Channel<i64>, out: Channel<i64>, ready: Channel<i64>) -> i64 { defer println("join outer"); return await join_leaf(gate, out, ready); }
async fn outer_select(x: Channel<i64>, y: Channel<i64>, ready: Channel<i64>) -> i64 { defer println("select outer"); return await select_leaf(x, y, ready); }
async fn outer_accept(l: TcpListener, ready: Channel<i64>) -> i64 { defer println("accept outer"); return await accept_leaf(l, ready); }
async fn report(t: Task<i64>) {
    match await t.result() {
        Ok(v) => println("bad"),
        Err(Cancelled) => println("cancelled"),
    }
}
async fn main() {
    let ready = Channel<i64>::new();
    let gate = Channel<i64>::new();
    let bystander_gate = Channel<i64>::new();
    let bystander = spawn hold(bystander_gate);
    let out = Channel<i64>::new();

    let j = spawn outer_join(gate, out, ready);
    let jid = ready.recv();
    while !test_task_parked(jid) { await yield(); }
    j.cancel();
    await report(j);
    gate.send(5);
    println(out.recv());

    let x = Channel<i64>::new();
    let y = Channel<i64>::new();
    let s = spawn outer_select(x, y, ready);
    let sid = ready.recv();
    while !test_task_parked(sid) { await yield(); }
    s.cancel();
    await report(s);
    x.send(1);
    y.send(2);
    println(x.recv() + y.recv());

    let l = net::bind("127.0.0.1:0").unwrap();
    let a = spawn outer_accept(l, ready);
    let aid = ready.recv();
    while !test_task_parked(aid) { await yield(); }
    a.cancel();
    await report(a);

    bystander_gate.send(9);
    println(await bystander);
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
async fn recv_one(c: Channel<i64>, ready: Channel<i64>) -> i64 {
    ready.send(test_current_task());
    return c.recv();
}
async fn main() {
    let c = Channel<i64>::new();
    let ready = Channel<i64>::new();
    // Installs the event hook that counts parks.
    test_observe_next_task();
    let t = spawn recv_one(c, ready);
    let id = ready.recv();
    let mut round = 0;
    while round < 5 {
        while test_task_parks(id) <= round { await yield(); }
        test_wake_task(id);
        round = round + 1;
    }
    while !test_task_parked(id) { await yield(); }
    c.send(41);
    c.send(42);
    println(await t);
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
async fn quick(started: AtomicI64, cleanups: AtomicI64) -> i64 {
    started.add(1);
    defer cleanups.add(1);
    await yield();
    return 1;
}
async fn main() {
    let started = AtomicI64::new(0);
    let cleanups = AtomicI64::new(0);
    let mut i = 0;
    let mut settled = 0;
    while i < 300 {
        let t = spawn quick(started, cleanups);
        if i % 2 == 0 { await yield(); }
        t.cancel();
        match await t.result() {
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
async fn wander() -> bool {
    let id = test_current_task();
    let mut i = 0;
    while i < 2000 {
        await yield();
        if test_current_task() != id { return false; }
        i = i + 1;
    }
    return true;
}
async fn main() {
    let mut tasks = Array<Task<bool>>::new();
    let mut i = 0;
    while i < 16 { tasks.push(spawn wander()); i = i + 1; }
    let mut good = 0;
    for t in tasks { if await t { good = good + 1; } }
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
async fn hold(a: Box, b: Box, c: Channel<i64>) -> Box {
    let local = new Box(a.text + b.text);
    let n = c.recv();
    gc_minor_collect();
    gc_collect();
    return new Box(local.text + n.to_string());
}
async fn main() {
    let c = Channel<i64>::new();
    let t = spawn hold(make("a"), make("b"), c);
    gc_collect();
    c.send(3);
    let r = await t;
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
async fn down(c: Channel<i64>, depth: i64) -> i64 {
    if depth == 0 { return c.recv(); }
    return await down(c, depth - 1) + 1;
}
async fn main() {
    let c = Channel<i64>::new();
    let mut tasks = Array<Task<i64>>::new();
    let mut i = 0;
    while i < 2000 { tasks.push(spawn down(c, 32)); i = i + 1; }
    i = 0;
    while i < 2000 { c.send(i); i = i + 1; }
    let mut sum = 0;
    for t in tasks { sum = sum + await t; }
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
async fn deep(n: i64) -> i64 {
    let c = new Cell(n);
    if n == 0 { await yield(); return 0; }
    return await deep(n - 1) + c.v;
}
async fn main() {
    let mut total = 0;
    let mut i = 0;
    while i < 500 {
        let t = spawn deep(i % 40);
        total = total + await t;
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
async fn read_back(path: String) -> String {
    match await fs::read_to_string_async(path) {
        Ok(text) => return text,
        Err(e) => return "err",
    }
}
async fn fill(c: Channel<i64>, n: i64) { let mut i = 0; while i < n { c.send(i); i = i + 1; } }
async fn drain(c: Channel<i64>, n: i64) -> i64 { let mut s = 0; let mut i = 0; while i < n { s = s + c.recv(); i = i + 1; } return s; }
async fn nested_drain(c: Channel<i64>, n: i64) -> i64 { return await drain(c, n); }
async fn main() {
    let path = fs::temp_path("stackful_fs");
    fs::write_string(path, "file text").unwrap();
    println(await read_back(path));
    fs::remove_file(path).unwrap();
    let bounded = Channel<i64>::with_capacity(1);
    let p = spawn fill(bounded, 50);
    println(await nested_drain(bounded, 50));
    await p;
    let unbounded = Channel<i64>::new();
    let q = spawn fill(unbounded, 50);
    println(await nested_drain(unbounded, 50));
    await q;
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
async fn forever(c: Channel<i64>) -> i64 { return c.recv(); }
async fn id() -> i64 { return test_current_task(); }
async fn main() {
    let me = test_current_task();
    println(me != 0);
    println(await id() == me);
    let c = Channel<i64>::new();
    let detached = spawn forever(c);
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
async fn stuck(c: Channel<i64>) -> i64 { return c.recv(); }
async fn wait_for(t: Task<i64>) -> i64 { return await t; }
fn maybe_send(c: Channel<i64>, flag: AtomicI64) { if flag.load() > 0 { c.send(1); } }
async fn main() {
    let c = Channel<i64>::new();
    maybe_send(c, AtomicI64::new(0));
    let t = spawn stuck(c);
    println(await wait_for(t));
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
async fn inner(n: i64) -> i64 {
    defer println("inner defer");
    await sleep(1);
    if n > 0 { panic("boom"); }
    return n;
}
async fn guarded(n: i64) {
    defer match recover() {
        Some(info) => println("recovered " + info.message),
        None => println("clean"),
    }
    defer println("guard defer");
    println(await inner(n));
}
async fn main() {
    let a = spawn guarded(1);
    await a;
    let b = spawn guarded(0);
    await b;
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
