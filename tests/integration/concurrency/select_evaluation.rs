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
        "class Src { pub ch: Channel<i64>; pub fn pick(self) -> Channel<i64> { println(\"e\"); return self.ch; } }\nfn worker(s: Src) -> i64 { let mut got = 0; select { let v = s.pick().recv() => { got = v; } } return got; }\nfn produce(ch: Channel<i64>, id: i64) { while !test_task_parked(id) { yield(); } ch.send(5); }\nfn main() { let ch = Channel<i64>::new(); let s = new Src(ch); test_observe_next_task(); let w = spawn worker(s); let p = spawn produce(ch, test_observed_task()); println(w.join()); p.join(); }",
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
        "class Src { pub ch: Channel<i64>; pub fn pick(self) -> Channel<i64> { println(\"e\"); return self.ch; } }\nfn produce(ch: Channel<i64>, id: i64) { while test_channel_waits() <= id { yield(); } ch.send(9); }\nfn exercise() { let ch = Channel<i64>::new(); let s = new Src(ch); test_observe_next_task(); let p = spawn produce(ch, test_channel_waits()); let mut got = 0; select { let v = s.pick().recv() => { got = v; } } println(got); }\nfn main() { exercise(); }",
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
            probes, cases,
            "retry must reuse the existing case probe graph"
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
