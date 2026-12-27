use super::*;

// ── Select channel expressions evaluate exactly once ────────
// The channel expr used to be re-evaluated at probe, unregister, recv, AND
// on every wakeup re-probe — a side-effecting expression could register one
// channel and receive from another. Now: coop selects stash the pointer in a
// frame slot at entry; task-stack selects in a stack slot before the retry loop.

#[test]
fn seval_01_coop_select_single_eval_across_wakeup() {
    // pick() logs each evaluation. The select parks (empty channel), a later
    // send wakes it — the resume must NOT re-run pick(): exactly one "e".
    let (out, ok) = compile_and_run_with_test_sync(
        "class Src { pub ch: Channel<i64>; pub fn pick(self) -> Channel<i64> { println(\"e\"); return self.ch; } }\nfn worker(s: &mut Src) -> i64 { let mut got = 0; select { let v = s.pick().recv() => { got = v; } } return got; }\nfn produce(ch: &mut Channel<i64>, id: i64) { while !test_task_parked(id) { yield(); } ch.send(5); }\nfn main() { let ch = Channel<i64>::new(); let mut s = new Src(ch); test_observe_next_task(); let w = spawn worker(&mut s); let p = (match ch { captured_argument0 => match test_observed_task() { captured_argument1 => spawn (|| { let mut local_channel0=captured_argument0; produce(&mut local_channel0, captured_argument1) })() } }); println(w.join()); p.join(); }",
        &[],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "e\n5\n", "pick() must run exactly once");
}

#[test]
fn seval_02_sync_select_single_eval_across_retries() {
    // Sync select without default retries by driving the scheduler; the
    // channel expression must still be evaluated only once.
    let (out, ok) = compile_and_run_with_test_sync(
        "class Src { pub ch: Channel<i64>; pub fn pick(self) -> Channel<i64> { println(\"e\"); return self.ch; } }\nfn produce(ch: &mut Channel<i64>, id: i64) { while test_channel_waits() <= id { yield(); } ch.send(9); }\nfn exercise() { let ch = Channel<i64>::new(); let s = new Src(ch); test_observe_next_task(); let p = (match ch { captured_argument0 => match test_channel_waits() { captured_argument1 => spawn (|| { let mut local_channel0=captured_argument0; produce(&mut local_channel0, captured_argument1) })() } }); let mut got = 0; select { let v = s.pick().recv() => { got = v; } } println(got); }\nfn main() { exercise(); }",
        &[],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "e\n9\n", "pick() must run exactly once across retries");
}

#[test]
fn select_retry_uses_one_probe_graph_and_one_park_site() {
    // Every function runs on a task: a select without `default` parks the
    // task once per idle round, so the case count never multiplies the wait
    // dispatch and the retry re-enters the same probe graph.
    for cases in [1, 8, 64] {
        let declarations = (0..cases)
            .map(|i| format!("let c{i} = Channel<i64>::new();"))
            .collect::<String>();
        let arms = (0..cases)
            .map(|i| format!("let v = c{i}.recv() => {{ println(v); }}"))
            .collect::<String>();
        let source = format!("fn main() {{ {declarations} select {{ {arms} }} }}");
        let calls = compile_and_collect_relocation_targets_all(&source, &[]);
        let project = TestProject::new("select_probe_shape", &[("main.wi", &source)]);
        let lowered = project.emit_lir("main.wi");
        assert!(
            lowered.status.success(),
            "{}",
            String::from_utf8_lossy(&lowered.stderr)
        );
        let lir = String::from_utf8_lossy(&lowered.stdout);
        assert_eq!(
            lir.matches("SelectIdleWait {").count(),
            1,
            "{cases} cases must share one wait instruction: {lir}"
        );
        assert_eq!(
            calls
                .iter()
                .filter(|call| call.as_str() == "willow_select_park")
                .count(),
            0,
            "frame suspension must not retain a native park stack"
        );
        let probes = calls
            .iter()
            .filter(|call| call.as_str() == "willow_channel_recv_ready")
            .count();
        assert_eq!(
            probes,
            if cases <= 2 { cases } else { 0 },
            "retry must reuse the existing case probe graph"
        );
        assert_eq!(
            calls
                .iter()
                .filter(|call| call.as_str() == "willow_channel_select_probe")
                .count(),
            usize::from(cases > 2),
            "large channel-only selects share one ownership lease"
        );
    }
    let calls = compile_and_collect_relocation_targets_all(
        "fn main() { let c = Channel<i64>::new(); select { let v = c.recv() => {} default => {} } }",
        &[],
    );
    assert!(
        !calls.iter().any(|call| call == "willow_select_park"),
        "a select with a default case never waits"
    );
}

#[test]
fn sync_select_handoff_example_runs_with_one_and_many_workers() {
    for workers in ["1", "5"] {
        let (out, ok) = compile_and_run_with_env(
            include_str!("../../../example/select_sync_handoff.wi"),
            &[("WILLOW_WORKERS", workers)],
        );
        assert!(ok, "{out}");
        assert_eq!(out, "42\n");
    }
}

#[test]
fn select_ownership_example_preserves_every_value_under_gc_stress() {
    for workers in ["1", "8"] {
        let (out, ok) = compile_and_run_with_env(
            include_str!("../../../example/select_ownership.wi"),
            &[
                ("WILLOW_WORKERS", workers),
                ("WILLOW_GC_STRESS", "alloc,scheduler,minor"),
            ],
        );
        assert!(ok, "{out}");
        assert_eq!(out, "400\n1000\n");
    }
}

#[test]
fn leased_select_evaluates_aliased_channel_expressions_once_across_wakeup() {
    let (out, ok) = compile_and_run_with_test_sync(
        r#"
class Source {
    pub channel: Channel<i64>;
    pub fn pick(self) -> Channel<i64> { println("evaluated"); return self.channel; }
}
fn receive(source: &mut Source) -> i64 {
    let mut answer = 0;
    select {
        let value = source.pick().recv() => { answer = value; }
        let value = source.pick().recv() => { answer = value; }
        let value = source.pick().recv() => { answer = value; }
        let value = source.pick().recv() => { answer = value; }
    }
    return answer;
}
fn send(channel: &mut Channel<i64>, receiver: i64) {
    while !test_task_parked(receiver) { yield(); }
    channel.send(9);
}
fn main() {
    let channel = Channel<i64>::new();
    test_observe_next_task();
    let mut source = new Source(channel);
    let receiver = spawn receive(&mut source);
    let producer = (match channel { captured_argument0 => match test_observed_task() { captured_argument1 => spawn (|| { let mut local_channel0=captured_argument0; send(&mut local_channel0, captured_argument1) })() } });
    println(receiver.join());
    producer.join();
}
"#,
        &[("WILLOW_WORKERS", "8")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "evaluated\nevaluated\nevaluated\nevaluated\n9\n");
}

#[test]
fn bounded_receive_select_preserves_default_positions_and_typed_roots() {
    let source = r#"
fn exercise() {
    let numbers = Channel<i64>::new();
    let texts = Channel<String>::new();
    let flags = Channel<bool>::new();
    let decimals = Channel<f64>::new();
    numbers.send(42);
    select {
        default => { println("wrong default"); }
        let v = texts.recv() => { println(v); }
        let v = numbers.recv() => { println(v); }
    }
    texts.send("rooted payload");
    select {
        let v = numbers.recv() => { println(v); }
        default => { println("wrong default"); }
        let v = texts.recv() => {
            let noise = Channel<String>::new();
            noise.send("allocation");
            println(v);
        }
        let v = flags.recv() => { println(v); }
    }
    flags.send(true);
    select {
        let v = numbers.recv() => { println(v); }
        let v = texts.recv() => { println(v); }
        let v = flags.recv() => { println(v); }
        let v = decimals.recv() => { println(v); }
        default => { println("wrong default"); }
    }
    decimals.send(3.5);
    select {
        let v = decimals.recv() => { println(v); }
        let v = numbers.recv() => { println(v); }
    }
    select {
        let v = numbers.recv() => { println(v); }
        default => { println("empty"); }
        let v = texts.recv() => { println(v); }
    }
}
fn main() { let task = spawn exercise(); task.join(); }
"#;
    for workers in ["1", "8"] {
        let (out, ok) = compile_and_run_with_env(
            source,
            &[
                ("WILLOW_WORKERS", workers),
                ("WILLOW_GC_STRESS", "alloc,scheduler,minor"),
            ],
        );
        assert!(ok, "{out}");
        assert_eq!(out, "42\nrooted payload\ntrue\n3.5\nempty\n");
    }
}
