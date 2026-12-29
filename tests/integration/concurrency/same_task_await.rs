use super::*;

// ── Same-task ordinary waiting calls ─────────────────────────────────────────────────
// `f(args)` runs `f` inside the calling task; `spawn f(args)` starts a
// separate scheduler task. Perspectives:
//  1. the callee sees the caller's task id
//  2. a ordinary waiting call reports no task spawn; an explicit spawn does
//  3. three nested calls share one id, after suspensions too
//  4. recursion 20 000 deep with a suspension at the leaf
//  5. instance, inherited and static methods
//  6. virtual dispatch to an overriding waiting method
//  7. generic waiting function and generic class method
//  8. a lambda value returning a spawned task keeps task semantics
//  9. joining a `Task` value still waits for a separate task
// 10. defers run innermost first on normal completion
// 11. cancellation unwinds every nested frame innermost first, exactly once
// 12. cancellation deregisters a channel wait inside a nested frame
// 13. a callee panic is recovered by the caller's defer, callee defers first
// 14. an unrecovered callee panic still fails the program with the chain
// 15. a spawned task's panic is raised at `join()`, where `defer` can recover it
// 16. GC objects held by nested frames survive collections across suspension
// 17. a busy nested loop is preempted on one worker
// 18. a channel deadlock inside a nested frame is still reported
// 19. run-queue pushes do not grow with the number of ordinary waiting calls
// 20. results of every type flow back (String, bool, f64, class, enum)
// 21. a ordinary waiting call inside a spawned task stays in that task
// 22. select over a spawned task inside a nested frame
// 23. a non-Sync class argument is accepted by a ordinary waiting call and shared
// 24. the same argument at `spawn` is still E2408
// 25. a non-Sync value lent to a spawned task stays unavailable until joined
// 26. an outstanding spawn loan still blocks a ordinary waiting call borrowing the value
// 27. repeated ordinary waiting calls with `&mut` arguments update the caller's local
// 28. `join(spawn a(), spawn b())` returns both results as a tuple
// 29. join of three tasks of different types
// 30. join operands start before the join waits (one task feeds the other)
// 31. a bare `join(...)` directly returns the result tuple
// 32. a user-defined `join` function is called unchanged
// 33. the runnable example under relocation GC, preemption and release
// 34. cancellation deregisters a lock wait inside a nested frame
// 35. cancellation deregisters a sleep inside a nested frame
// 36. cancellation runs native-stack cleanups (looping defers) of
//     every nested frame once, innermost first, also when preempted
// 37. interface, virtual, imported, generic and static callees keep the task
//     id; a task returned by a wrapper's explicit spawn stays separate
// 38. cancel at a later suspension point after ordinary waiting calls that completed
//     (synchronously or after suspending) leaves their stack words empty:
//     the unwind is a no-op and every cleanup runs once

#[test]
fn same_task_01_02_03_callee_shares_the_task_id_and_spawns_nothing() {
    let (out, ok) = compile_and_run_with_test_sync(
        r#"
fn leaf() -> i64 { yield(); return test_current_task(); }
fn mid() -> i64 { let before = test_current_task(); let id = leaf(); if before != id { return -1; } return id; }
fn top() -> i64 { yield(); return mid(); }
fn main() {
    let me = test_current_task();
    test_observe_next_task();
    let seen = top();
    println(seen == me);
    println(test_observed_task() == 0);
    println(test_current_task() == me);
    let t = spawn leaf();
    let other = t.join();
    println(other != me);
    println(test_observed_task() == other);
}
"#,
        &[],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "true\ntrue\ntrue\ntrue\ntrue\n");
}

#[test]
fn same_task_04_deep_recursion_with_leaf_suspension() {
    let (out, ok) = compile_and_run(
        r#"
fn depth(n: i64) -> i64 {
    if n == 0 { yield(); return 0; }
    return 1 + depth(n - 1);
}
fn main() { println(depth(20000)); }
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "20000\n");
}

#[test]
fn same_task_05_06_07_methods_virtual_and_generic_callees() {
    let (out, ok) = compile_and_run(
        r#"
open class Base {
    pub n: i64;
    pub fn plain(self) -> i64 { yield(); return self.n; }
    pub open fn kind(self) -> String { yield(); return "base"; }
    pub static fn make(n: i64) -> i64 { yield(); return n * 10; }
}
class Child extends Base {
    pub override fn kind(self) -> String { yield(); return "child"; }
}
class Holder<T> {
    pub tag: i64;
    pub fn get(self) -> i64 { yield(); return self.tag; }
}
fn tagged<T>(n: i64) -> i64 { yield(); return n + 100; }
fn main() {
    let b = new Base(1);
    let c: Base = new Child(2);
    println(b.plain());
    println(c.plain());
    println(b.kind());
    println(c.kind());
    println(Base::make(3));
    println(tagged<String>(4));
    println(new Holder<bool>(5).get());
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "1\n2\nbase\nchild\n30\n104\n5\n");
}

#[test]
fn same_task_08_09_task_values_keep_task_semantics() {
    let (out, ok) = compile_and_run_with_test_sync(
        r#"
fn id() -> i64 { yield(); return test_current_task(); }
fn main() {
    let me = test_current_task();
    let g = || spawn id();
    let a = g().join();
    let t = spawn id();
    let b = t.join();
    println(a != me);
    println(b != me);
    println(a != b);
}
"#,
        &[],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "true\ntrue\ntrue\n");
}

#[test]
fn same_task_10_defers_run_innermost_first() {
    let (out, ok) = compile_and_run(
        r#"
fn inner() -> i64 { defer println("inner"); yield(); return 1; }
fn middle() -> i64 { defer println("middle"); let v = inner(); println("middle body"); return v + 1; }
fn main() { defer println("main"); println(middle()); }
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "inner\nmiddle body\nmiddle\n2\nmain\n");
}

#[test]
fn same_task_11_12_cancel_unwinds_nested_frames_once() {
    let (out, ok) = compile_and_run_with_test_sync(
        r#"
fn leaf(ready: &mut Channel<i64>, hold: &mut Channel<i64>) -> i64 {
    defer println("leaf");
    ready.send(test_current_task());
    return hold.recv();
}
fn mid(ready: &mut Channel<i64>, hold: &mut Channel<i64>) -> i64 {
    defer println("mid");
    return (match ready { captured_argument0 => match hold { captured_argument1 => (|| { let mut local_channel0=captured_argument0; let mut local_channel1=captured_argument1; leaf(&mut local_channel0, &mut local_channel1) })() } });
}
fn top(ready: &mut Channel<i64>, hold: &mut Channel<i64>) -> i64 {
    defer println("top");
    return (match ready { captured_argument0 => match hold { captured_argument1 => (|| { let mut local_channel0=captured_argument0; let mut local_channel1=captured_argument1; mid(&mut local_channel0, &mut local_channel1) })() } });
}
fn main() {
    let ready = Channel<i64>::new();
    let hold = Channel<i64>::new();
    let t = spawn (|| { let mut local_channel0 = ready; let mut local_channel1 = hold; top(&mut local_channel0, &mut local_channel1) })();
    let id = ready.recv();
    while !test_task_parked(id) { yield(); }
    t.cancel();
    match t.join_result() {
        Ok(v) => println("bad"),
        Err(Cancelled) => println("cancelled"),
    }
    // The cancelled receive no longer holds a waiter: the value stays
    // buffered for the next receiver.
    hold.send(1);
    println(hold.recv());
}
"#,
        &[],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "leaf\nmid\ntop\ncancelled\n1\n");
}

#[test]
fn same_task_13_callee_panic_is_recovered_by_the_caller() {
    let (out, ok) = compile_and_run(
        r#"
fn boom() -> i64 {
    defer println("callee defer");
    yield();
    panic("deep");
}
fn guard() {
    defer match recover() {
        Some(info) => println("recovered: " + info.message),
        None => println("clean"),
    }
    let v = boom();
    println("unreachable {v}");
}
fn main() { guard(); println("after"); }
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "callee defer\nrecovered: deep\nafter\n");
}

#[test]
fn same_task_14_15_unrecovered_panic_is_fatal_and_joined_panic_recovers() {
    let (out, ok) = compile_and_run_check_exit(
        "fn inner() -> i64 { yield(); panic(\"lost\"); }\nfn outer() -> i64 { return inner(); }\nfn main() { println(outer()); println(\"after\"); }",
    );
    assert!(!ok, "{out}");
    assert!(out.contains("lost"), "{out}");
    assert!(out.contains("0: inner at "), "{out}");
    assert!(out.contains("1: outer at "), "{out}");
    assert!(!out.contains("after"), "{out}");
    let (out, ok) = compile_and_run_check_exit(
        "fn inner() -> i64 { yield(); panic(\"task\"); }\nfn main() { defer match recover() { Some(i) => println(\"caught\"), None => println(\"none\"), } let t = spawn inner(); println(t.join()); }",
    );
    // `join()` raises the task's panic in the joining task, where a
    // surrounding `defer` recovers it.
    assert!(ok, "{out}");
    assert_eq!(out, "caught\n");
}

#[test]
fn same_task_16_nested_frames_keep_gc_objects_across_suspension() {
    let (out, ok) = compile_and_run_gc_stress_all(
        r#"
class Cell { pub text: String; }
fn leaf(c: Cell, n: i64) -> String {
    let local = c.text + "-" + n.to_string();
    yield();
    gc_minor_collect();
    gc_collect();
    return local + c.text;
}
fn walk(n: i64) -> String {
    let c = new Cell("v" + n.to_string());
    if n == 0 { return leaf(c, n); }
    let below = walk(n - 1);
    gc_minor_collect();
    return below + "/" + c.text;
}
fn main() { println(walk(4)); }
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "v0-0v0/v1/v2/v3/v4\n");
}

#[test]
fn same_task_17_busy_nested_loop_is_preempted_on_one_worker() {
    let (out, ok, timed_out) = compile_and_run_with_env_timeout(
        r#"
fn setter(flag: AtomicBool) { flag.store(true); }
fn spin(flag: AtomicBool) -> i64 {
    let mut n = 0;
    while !flag.load() { n = n + 1; }
    return 1;
}
fn outer(flag: AtomicBool) -> i64 { return spin(flag); }
fn main() {
    let flag = AtomicBool::new(false);
    let s = spawn setter(flag);
    println(outer(flag));
    s.join();
}
"#,
        &[("WILLOW_WORKERS", "1")],
        std::time::Duration::from_secs(60),
    );
    assert!(!timed_out, "nested busy loop was never preempted: {out}");
    assert!(ok, "{out}");
    assert_eq!(out, "1\n");
}

#[test]
fn same_task_18_deadlock_inside_a_nested_frame_is_reported() {
    let (out, ok) = compile_and_run_check_exit(
        "fn wait(c: &mut Channel<i64>) -> i64 { return c.recv(); }\nfn outer(c: &mut Channel<i64>) -> i64 { return (match c { captured_argument0 => (|| { let mut local_channel0=captured_argument0; wait(&mut local_channel0) })() }); }\nfn main() { let c = Channel<i64>::new(); println((match c { captured_argument0 => (|| { let mut local_channel0=captured_argument0; outer(&mut local_channel0) })() })); println(\"UNREACHABLE\"); }",
    );
    assert!(!ok, "{out}");
    assert!(out.contains("deadlock"), "{out}");
    assert!(!out.contains("UNREACHABLE"), "{out}");
}

#[test]
fn same_task_19_run_queue_pushes_do_not_scale_with_direct_awaits() {
    // Counts, not time: a direct await enqueues nothing, a spawn enqueues once.
    let source = |n: i64| {
        format!(
            r#"
fn one(i: i64) -> i64 {{ return i; }}
fn main() {{
    let before = sched_local_pushes() + sched_global_pushes();
    let mut sum = 0;
    let mut i = 0;
    while i < {n} {{ sum = sum + one(i); i = i + 1; }}
    let direct = sched_local_pushes() + sched_global_pushes() - before;
    let start = sched_local_pushes() + sched_global_pushes();
    i = 0;
    while i < {n} {{ let t = spawn one(i); sum = sum + t.join(); i = i + 1; }}
    let spawned = sched_local_pushes() + sched_global_pushes() - start;
    println(direct);
    println(spawned >= {n});
    println(sum);
}}
"#
        )
    };
    let mut directs = Vec::new();
    for n in [100, 1000] {
        let (out, ok) = compile_and_run(&source(n));
        assert!(ok, "{out}");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[1], "true", "{out}");
        assert_eq!(lines[2], (n * (n - 1)).to_string(), "{out}");
        directs.push(lines[0].parse::<i64>().unwrap());
    }
    // Background wakeups may add a few pushes, never one per await.
    assert!(directs.iter().all(|d| *d <= 4), "{directs:?}");
}

#[test]
fn same_task_20_results_of_every_type_flow_back() {
    let (out, ok) = compile_and_run(
        r#"
class P { pub x: i64; }
enum Shape { Dot, Line(i64) }
fn s() -> String { yield(); return "a" + "b"; }
fn b() -> bool { yield(); return true; }
fn f() -> f64 { yield(); return 1.5; }
fn p() -> P { yield(); return new P(7); }
fn e() -> Shape { yield(); return Shape::Line(3); }
fn v() { yield(); println("void"); }
fn main() {
    println(s());
    println(b());
    println(f());
    println((p()).x);
    match e() { Shape::Line(n) => println(n), Shape::Dot => println("dot"), }
    v();
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "ab\ntrue\n1.5\n7\n3\nvoid\n");
}

#[test]
fn same_task_21_22_nested_frames_inside_a_spawned_task() {
    let (out, ok) = compile_and_run_with_test_sync(
        r#"
fn leaf() -> i64 { yield(); return test_current_task(); }
fn worker() -> i64 {
    let me = test_current_task();
    let seen = leaf();
    if seen != me { return -1; }
    let t = spawn leaf();
    select {
        let other = t.join() => { if other == me { return -2; } }
    }
    return 1;
}
fn main() { let t = spawn worker(); println(t.join()); }
"#,
        &[],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "1\n");
}

const COUNTER: &str = "class Counter { pub n: i64; }\nfn bump(c: &mut Counter) -> i64 { yield(); c.n = c.n + 1; return c.n; }\n";

#[test]
fn same_task_23_non_sync_argument_is_shared_by_a_direct_await() {
    let source = format!(
        "{COUNTER}fn main() {{ let mut c = new Counter(0); println(bump(&mut c)); println(bump(&mut c)); println(c.n); }}"
    );
    let (out, ok) = compile_and_run(&source);
    assert!(ok, "{out}");
    assert_eq!(out, "1\n2\n2\n");
}

#[test]
fn same_task_24_non_sync_argument_at_spawn_is_still_rejected() {
    let source = format!(
        "{COUNTER}fn shared() -> Counter {{ return new Counter(0); }}\nfn main() {{ let mut c = shared(); let t = spawn bump(&mut c); println(t.join()); }}"
    );
    let (ok, stderr) = compile_with_data_race_check(&source);
    assert!(!ok, "{stderr}");
    assert!(stderr.contains("error[E2402]"), "{stderr}");
    assert!(stderr.contains("spawned task"), "{stderr}");
    // The direct form of the same call compiles.
    let direct = format!(
        "{COUNTER}fn shared() -> Counter {{ return new Counter(0); }}\nfn main() {{ let mut c = shared(); println(bump(&mut c)); }}"
    );
    let (ok, stderr) = compile_with_data_race_check(&direct);
    assert!(ok, "{stderr}");
}

#[test]
fn same_task_25_spawn_loan_keeps_the_value_until_awaited() {
    let (ok, stderr) = compile_with_data_race_check(
        "import std::collections::Array;\nfn read(xs: Array<i64>) { yield(); let observed = xs[0]; }\nfn main() { let xs = [1, 2]; let t = spawn read(xs); xs.push(9); t.join(); }",
    );
    assert!(!ok, "{stderr}");
    assert!(stderr.contains("error[E2408]"), "{stderr}");
    let (out, ok) = compile_and_run(
        "import std::collections::Array;\nfn push(xs: &mut Array<i64>) { yield(); xs.push(3); }\nfn main() { let mut xs = [1, 2]; push(&mut xs); xs.push(9); println(xs.len()); }",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "4\n");
}

#[test]
fn same_task_26_outstanding_spawn_loan_blocks_a_direct_await() {
    let (ok, stderr) = compile_with_data_race_check(
        "fn read(x: &i64) -> i64 { yield(); return x; }\nfn bump(x: &mut i64) { x = x + 1; }\nfn main() { let mut x = 1; let t = spawn read(&x); bump(&mut x); println(t.join()); }",
    );
    assert!(!ok, "{stderr}");
    assert!(stderr.contains("error[E1706]"), "{stderr}");
}

#[test]
fn same_task_27_direct_awaits_update_mutable_references() {
    let (out, ok) = compile_and_run(
        "fn bump(x: &mut i64) { yield(); x = x + 1; }\nfn twice(x: &mut i64) { bump(&mut x); bump(&mut x); }\nfn main() { let mut x = 1; twice(&mut x); bump(&mut x); println(x); }",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "4\n");
}

#[test]
fn same_task_28_join_returns_both_results() {
    let (out, ok) = compile_and_run(
        "fn fetch_a() -> i64 { yield(); return 1; }\nfn fetch_b() -> String { yield(); return \"b\"; }\nfn main() { let (a, b) = join(spawn fetch_a(), spawn fetch_b()); println(a); println(b); }",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "1\nb\n");
}

#[test]
fn same_task_29_join_of_three_tasks() {
    let (out, ok) = compile_and_run(
        "fn n() -> i64 { yield(); return 7; }\nfn s() -> String { return \"s\"; }\nfn b() -> bool { sleep(1); return true; }\nfn main() { let (x, y, z) = join(spawn n(), spawn s(), spawn b()); println(x); println(y); println(z); let (p, q) = join(spawn n(), spawn n()); println(p + q); }",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "7\ns\ntrue\n14\n");
}

#[test]
fn same_task_30_join_operands_run_concurrently() {
    // The first task waits for a value only the second one sends: it finishes
    // only if both started before `join` waits for the first.
    let (out, ok) = compile_and_run(
        "fn receive(c: &mut Channel<i64>) -> i64 { return c.recv(); }\nfn send(c: &mut Channel<i64>) -> String { c.send(5); return \"sent\"; }\nfn main() { let c = Channel<i64>::new(); let (got, note) = join(spawn (|| { let mut local_channel0 = c; receive(&mut local_channel0) })(), (match c { captured_argument0 => spawn (|| { let mut local_channel0=captured_argument0; send(&mut local_channel0) })() })); println(got); println(note); }",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "5\nsent\n");
}

#[test]
fn same_task_31_join_directly_returns_tuple() {
    let (out, ok) = compile_and_run(
        "fn one() -> i64 { yield(); return 1; } fn main() { let (a, b) = join(spawn one(), spawn one()); println(a + b); }",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "2\n");
}

#[test]
fn same_task_32_user_defined_join_is_untouched() {
    let (out, ok) = compile_and_run(
        "fn join(a: i64, b: i64) -> i64 { return a + b; }\nfn main() { println(join(1, 2)); }",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "3\n");
    let (out, ok) = compile_and_run(
        "fn pair(join: i64) -> i64 { return join * 2; }\nfn main() { println(pair(4)); }",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "8\n");
}

#[test]
fn same_task_33_example_runs_with_relocation_preemption_and_release() {
    let source = include_str!("../../../example/same_task_await.wi");
    let expected = "1\n2\n2\n1000\n6\n10\n30\nitem 7\n";
    for workers in ["1", "4"] {
        let (output, ok) = compile_and_run_with_runtime_env(
            source,
            &[
                ("WILLOW_WORKERS", workers),
                ("WILLOW_TASK_BUDGET", "1"),
                ("WILLOW_GC_STRESS", "relocate"),
            ],
            std::time::Duration::from_secs(30),
        );
        assert!(ok, "{output}");
        assert_eq!(output, expected);
    }
    let (output, ok) = compile_and_run_release(source);
    assert!(ok, "{output}");
    assert_eq!(output, expected);
}

#[test]
fn same_task_34_35_lock_and_sleep_waits_in_nested_frames_are_cancelled() {
    let (out, ok) = compile_and_run_with_test_sync(
        r#"
fn holder(m: &mut Mutex<i64>, entered: &mut AtomicI64, gate: &mut AtomicI64) {
    lock m as mut value {
        entered.store(1);
        while gate.load() == 0 {}
        value = value + 1;
    }
}
fn wait_lock(m: &mut Mutex<i64>, ready: &mut Channel<i64>) -> i64 {
    defer println("lock leaf");
    ready.send(test_current_task());
    lock m as mut value { value = value + 100; return value; }
}
fn wait_sleep(ready: &mut Channel<i64>) -> i64 {
    defer println("sleep leaf");
    ready.send(test_current_task());
    sleep(100000000);
    return 0;
}
fn outer_lock(m: &mut Mutex<i64>, ready: &mut Channel<i64>) -> i64 {
    defer println("lock outer");
    return (match m { captured_argument0 => match ready { captured_argument1 => (|| { let mut local_mutex=captured_argument0; let mut local_channel1=captured_argument1; wait_lock(&mut local_mutex, &mut local_channel1) })() } });
}
fn outer_sleep(ready: &mut Channel<i64>) -> i64 {
    defer println("sleep outer");
    return (match ready { captured_argument0 => (|| { let mut local_channel0=captured_argument0; wait_sleep(&mut local_channel0) })() });
}
fn main() {
    let m = Mutex::new(0);
    let entered = AtomicI64::new(0);
    let gate = AtomicI64::new(0);
    let ready = Channel<i64>::new();
    let h = (match m { captured_argument0 => match entered { captured_argument1 => match gate { captured_argument2 => spawn (|| { let mut local_mutex=captured_argument0; let mut local_channel1=captured_argument1; let mut local_channel2=captured_argument2; holder(&mut local_mutex, &mut local_channel1, &mut local_channel2) })() } } });
    while entered.load() == 0 { yield(); }
    let t = (match m { captured_argument0 => match ready { captured_argument1 => spawn (|| { let mut local_mutex=captured_argument0; let mut local_channel1=captured_argument1; outer_lock(&mut local_mutex, &mut local_channel1) })() } });
    let id = ready.recv();
    while !test_task_parked(id) { yield(); }
    t.cancel();
    match t.join_result() {
        Ok(v) => println("bad"),
        Err(Cancelled) => println("lock cancelled"),
    }
    // The cancelled lock waiter is gone: the holder's release reaches main.
    gate.store(1);
    h.join();
    lock m as value { println(value); }

    let s = spawn (|| { let mut local_channel0 = ready; outer_sleep(&mut local_channel0) })();
    let sid = ready.recv();
    while !test_task_parked(sid) { yield(); }
    s.cancel();
    match s.join_result() {
        Ok(v) => println("bad"),
        Err(Cancelled) => println("sleep cancelled"),
    }
}
"#,
        &[],
    );
    assert!(ok, "{out}");
    assert_eq!(
        out,
        "lock leaf\nlock outer\nlock cancelled\n1\nsleep leaf\nsleep outer\nsleep cancelled\n"
    );
}

#[test]
fn same_task_36_cancel_runs_native_stack_cleanups_of_nested_frames() {
    // Defers that loop need a native task stack while
    // cancellation unwinds them; every nested frame still runs its cleanup
    // once, innermost first, also when the cleanup loop is preempted.
    let source = r#"
fn leaf(ready: &mut Channel<i64>, hold: &mut Channel<i64>, log: &mut AtomicI64) -> i64 {
    defer {
        let mut i = 0;
        while i < 5000 { i += 1; }
        log.store(log.load() * 10 + 1);
        println(i);
    }
    ready.send(test_current_task());
    return hold.recv();
}
fn mid(ready: &mut Channel<i64>, hold: &mut Channel<i64>, log: &mut AtomicI64) -> i64 {
    defer {
        log.store(log.load() * 10 + 2);
        println("mid");
    }
    return (match ready { captured_argument0 => match hold { captured_argument1 => match log { captured_argument2 => (|| { let mut local_channel0=captured_argument0; let mut local_channel1=captured_argument1; let mut local_channel2=captured_argument2; leaf(&mut local_channel0, &mut local_channel1, &mut local_channel2) })() } } });
}
fn top(ready: &mut Channel<i64>, hold: &mut Channel<i64>, log: &mut AtomicI64) -> i64 {
    defer {
        let mut i = 0;
        while i < 5000 { i += 1; }
        log.store(log.load() * 10 + 3);
        println("top");
    }
    return (match ready { captured_argument0 => match hold { captured_argument1 => match log { captured_argument2 => (|| { let mut local_channel0=captured_argument0; let mut local_channel1=captured_argument1; let mut local_channel2=captured_argument2; mid(&mut local_channel0, &mut local_channel1, &mut local_channel2) })() } } });
}
fn main() {
    let ready = Channel<i64>::new();
    let hold = Channel<i64>::new();
    let log = AtomicI64::new(0);
    let t = (match ready { captured_argument0 => match hold { captured_argument1 => match log { captured_argument2 => spawn (|| { let mut local_channel0=captured_argument0; let mut local_channel1=captured_argument1; let mut local_channel2=captured_argument2; top(&mut local_channel0, &mut local_channel1, &mut local_channel2) })() } } });
    let id = ready.recv();
    while !test_task_parked(id) { yield(); }
    t.cancel();
    match t.join_result() {
        Ok(v) => println("bad"),
        Err(Cancelled) => println("cancelled"),
    }
    println(log.load());
}
"#;
    for budget in [None, Some("1")] {
        let env: Vec<_> = budget
            .map(|b| ("WILLOW_TASK_BUDGET", b))
            .into_iter()
            .collect();
        let (out, ok) = compile_and_run_with_test_sync(source, &env);
        assert!(ok, "{budget:?}: {out}");
        assert_eq!(out, "5000\nmid\ntop\ncancelled\n123\n", "{budget:?}");
    }
}

#[test]
fn same_task_37_interface_imported_and_generic_callees_keep_the_task_id() {
    // A direct await of a declared-async callee runs it on the awaiting task
    // in every call form: free, module-qualified, imported generic, instance,
    // static and virtual class methods. An interface method is a declared
    // Task producer, so awaiting it joins the task its target returns, and a
    // task returned by a synchronous wrapper comes from an explicit `spawn`.
    let module = r#"module model;
import native::test_current_task;
pub interface Worker extends Sync { fn work(self, f: fn(i64) -> i64) -> i64; }
pub class Remote implements Worker {
    pub fn work(self, f: fn(i64) -> i64) -> i64 { yield(); return f(test_current_task()); }
}
pub fn fetch() -> i64 { yield(); return test_current_task(); }
pub fn fetch_generic<T>(n: i64) -> i64 { yield(); return test_current_task(); }
pub class Box<T> {
    pub tag: i64;
    pub fn read(self) -> i64 { yield(); return test_current_task(); }
    pub static fn make() -> i64 { yield(); return test_current_task(); }
}
"#;
    let (out, ok) = compile_and_run_with_test_sync_modules(
        r#"
import model;
import model::Worker;
import model::Remote;
import model::fetch;
import model::fetch_generic;
import model::Box;
interface Local extends Sync { fn work(self) -> i64; }
class Here implements Local { pub fn work(self) -> i64 { yield(); return test_current_task(); } }
open class Base { pub open fn kind(self) -> i64 { yield(); return 0; } }
class Derived extends Base { pub override fn kind(self) -> i64 { yield(); return test_current_task(); } }
fn leaf() -> i64 { yield(); return test_current_task(); }
fn generic<T>(n: i64) -> i64 { yield(); return test_current_task(); }
fn wrapper() -> Task<i64> { return spawn leaf(); }
fn keep(x: i64) -> i64 { return x; }
fn through(worker: Worker) -> i64 { return worker.work(keep); }
fn main() {
    let me = test_current_task();
    test_observe_next_task();
    let local: Local = new Here();
    let derived: Base = new Derived();
    let remote: Worker = new Remote();
    let seen = [
        local.work(),
        derived.kind(),
        remote.work(keep),
        through(new Remote()),
        fetch(),
        model::fetch(),
        fetch_generic<String>(1),
        new Box<i64>(1).read(),
        Box<bool>::make(),
        generic<bool>(1),
    ];
    let mut same = 0;
    for task in seen {
        if task == me { same += 1; }
    }
    println(same);
    println(test_observed_task() == 0);
    // A task created by an explicit spawn inside a synchronous wrapper is a
    // separate task even when awaited directly.
    println(wrapper().join() != me);
}
"#,
        &[("model.wi", module)],
    );
    assert!(ok, "{out}");
    // All ten ordinary calls share the task, including interface dispatch.
    assert_eq!(out, "10\ntrue\ntrue\n");
}

#[test]
fn same_task_38_cancel_after_completed_direct_awaits_unwinds_nothing_stale() {
    // Each completed site leaves a null stack word; scalars stay live across
    // the later suspension points. Cancelling at the final park must unwind
    // only that park's nested frames, in the outer frame and in a nested one.
    let source = r#"
fn quick(n: i64) -> i64 { return n * 2; }
fn slow(n: i64) -> i64 { yield(); return n + 1; }
fn park(ready: &mut Channel<i64>, hold: &mut Channel<i64>) -> i64 {
    defer { println("park"); }
    let a = quick(1);
    let b = slow(a);
    yield();
    let c = quick(b);
    ready.send(test_current_task());
    return a + b + c + hold.recv();
}
fn top(ready: &mut Channel<i64>, hold: &mut Channel<i64>) -> i64 {
    defer { println("top"); }
    let x = quick(5);
    let y = slow(x);
    yield();
    let z = quick(y);
    println(x + y + z);
    return x + (match ready { captured_argument0 => match hold { captured_argument1 => (|| { let mut local_channel0=captured_argument0; let mut local_channel1=captured_argument1; park(&mut local_channel0, &mut local_channel1) })() } });
}
fn main() {
    let ready = Channel<i64>::new();
    let hold = Channel<i64>::new();
    let t = spawn (|| { let mut local_channel0 = ready; let mut local_channel1 = hold; top(&mut local_channel0, &mut local_channel1) })();
    let id = ready.recv();
    while !test_task_parked(id) { yield(); }
    t.cancel();
    match t.join_result() {
        Ok(v) => println("bad"),
        Err(Cancelled) => println("cancelled"),
    }
}
"#;
    for budget in [None, Some("1")] {
        let env: Vec<_> = budget
            .map(|b| ("WILLOW_TASK_BUDGET", b))
            .into_iter()
            .collect();
        let (out, ok) = compile_and_run_with_test_sync(source, &env);
        assert!(ok, "{budget:?}: {out}");
        assert_eq!(out, "43\npark\ntop\ncancelled\n", "{budget:?}");
    }
}

#[test]
fn same_task_39_virtual_direct_await_follows_the_declared_slot() {
    // Overrides keep the declared result type. A scalar override may explicitly
    // spawn and join a child; Task-valued slots publish that child to callers.
    // Scalar, reference and void results cover every return shape.
    let source = r#"
import std::collections::Array;
fn leaf() -> i64 { yield(); return test_current_task(); }
fn leaf_s() -> String { yield(); return "spawned"; }
open class Base {
    pub open fn kind(self) -> i64 { yield(); return test_current_task(); }
    pub open fn name(self) -> String { yield(); return "base"; }
    pub open fn touch(self) { yield(); println("base touch"); }
}
class Spawning extends Base {
    pub override fn kind(self) -> i64 { return (spawn leaf()).join(); }
    pub override fn name(self) -> String { return (spawn leaf_s()).join(); }
}
class Direct extends Base {
    pub override fn kind(self) -> i64 { yield(); return test_current_task(); }
    pub override fn touch(self) { yield(); println("direct touch"); }
}
open class Producer { pub open fn kind(self) -> Task<i64> { return spawn leaf(); } }
class AsyncProducer extends Producer {
    pub override fn kind(self) -> Task<i64> { yield(); return spawn leaf(); }
}
fn main() {
    let me = test_current_task();
    let items: Array<Base> = [new Base(), new Spawning(), new Direct()];
    for b in items {
        println(b.kind() == me);
        println(b.name());
        b.touch();
    }
    let p: Producer = new AsyncProducer();
    println(p.kind().join() == me);
    println(new AsyncProducer().kind().join() == me);
    println(super_kind(new Direct()) == me);
}
fn super_kind(d: Direct) -> i64 { return d.kind(); }
"#;
    let expected = "true\nbase\nbase touch\nfalse\nspawned\nbase touch\ntrue\nbase\ndirect touch\nfalse\nfalse\ntrue\n";
    for budget in [None, Some("1")] {
        let env: Vec<_> = budget
            .map(|b| ("WILLOW_TASK_BUDGET", b))
            .into_iter()
            .collect();
        let (out, ok) = compile_and_run_with_test_sync(source, &env);
        assert!(ok, "{budget:?}: {out}");
        assert_eq!(out, expected, "{budget:?}");
    }
}
