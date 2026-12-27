use super::*;

// ── Terminal task frames reclaimed during a long drive ───────
// Finished task frames used to stay runtime roots until the outermost drive
// returned, so a long-running `async main` retained every frame it finished.
// Runtime-level perspectives live in willow_runtime's `frame_reclaim` and
// `scheduler_tests` (frame_reclaim_*); these cover the generated-code paths.

// Only spawned tasks and task scopes own frames: a direct `await f()` runs
// `f` as an ordinary call on the caller's stack, so the reclamation targets
// count one frame per spawn plus one per scope.
//
// Completion and grace periods are separate: a poll that was already running
// when a task completed must end before its frame can be unrooted. Bound each
// batch, await its scope, then explicitly yield; do not rely on an await of an
// already-ready task suspending, or on a fixed sleep draining a loaded runner.
const LONG_AWAIT_LOOP: &str = r#"
import std::time;
fn make(i: i64) -> i64 { return i; }
fn label(i: i64) -> String { return format("v{}", i); }
fn batch(start: i64, end: i64) -> i64 {
    let scope = TaskScope::new();
    let mut n = 0;
    let mut i = start;
    while i < end {
        n = n + make(i) + (label(i)).len();
        scope.add(spawn make(i));
        i = i + 1;
    }
    scope.finish().join();
    return n;
}
fn main() {
    let mut n = 0;
    let mut i = 0;
    while i < 20000 {
        let end = if i + BATCH < 20000 { i + BATCH } else { 20000 };
        n = n + batch(i, end);
        yield();
        i = end;
    }
    let deadline = time::now_ns() + 30000000000;
    gc_collect();
    while test_frames_reclaimed() < 20000 + (20000 + BATCH - 1) / BATCH {
        if time::now_ns() >= deadline {
            gc_task_frame_diagnostics();
            panic("terminal frame reclamation did not complete");
        }
        yield();
        gc_collect();
    }
    println(n);
    let bytes = gc_allocated_bytes();
    println(bytes < 200000);
    if bytes >= 200000 { println(bytes); gc_task_frame_diagnostics(); }
}
"#;

#[test]
fn frame_reclaim_int_01_parallel_workers_keep_heap_bounded() {
    // Completion batch size is independent of the runtime release threshold.
    for workers in ["1", "4", "8"] {
        for batch in [1, 7, 65, 257] {
            let source = LONG_AWAIT_LOOP.replace("BATCH", &batch.to_string());
            let (out, ok) =
                compile_and_run_with_virtual_time(&source, &[("WILLOW_WORKERS", workers)]);
            assert!(ok, "workers={workers} batch={batch}: {out}");
            assert_eq!(
                out, "200098890\ntrue\n",
                "workers={workers} batch={batch}: {out}"
            );
        }
    }
}

#[test]
fn frame_reclaim_int_02_released_frames_survive_minor_gc_stress() {
    // Every allocation runs a minor collection while frames are released
    // mid-drive: awaited results stay readable and nothing dangles.
    for workers in ["1", "4", "8"] {
        let (out, ok) = compile_and_run_with_env(
            "fn make(i: i64) -> i64 { return i; }\nfn label(i: i64) -> String { return format(\"v{}\", i); }\nfn main() { let mut n = 0; let mut i = 0; while i < 2000 { let a = spawn make(i); let b = spawn label(i); spawn make(i); yield(); n = n + a.join() + (b.join()).len(); i = i + 1; } println(n); }",
            &[("WILLOW_WORKERS", workers), ("WILLOW_GC_STRESS", "minor")],
        );
        assert!(ok, "{out}");
        assert_eq!(out, "2007890\n", "workers={workers}: {out}");
    }
}

const REPEATED_RESULT_AWAIT: &str = r#"
import std::time;
fn value(i: i64) -> i64 { return i; }
fn pending(ready: AtomicBool) -> i64 {
    ready.store(true);
    while true { yield(); }
    return 0;
}
fn batch(i: i64) -> i64 {
    let scope = TaskScope::new();
    let task = spawn value(i);
    scope.add(task);
    scope.finish().join();
    gc_collect();
    let mut n = 0;
    let mut j = 0;
    while j < 32 {
        n = n + task.join();
        match task.join_result() { Ok(v) => { n = n + v; }, Err(Cancelled) => { n = -99999; }, }
        j = j + 1;
    }
    let ready = AtomicBool::new(false);
    let stopped = spawn pending(ready);
    while !ready.load() { yield(); }
    stopped.cancel();
    j = 0;
    while j < 32 {
        match stopped.join_result() { Ok(v) => { n = -99999; }, Err(Cancelled) => {}, }
        j = j + 1;
    }
    return n;
}
fn main() {
    let mut i = 0;
    let mut n = 0;
    while i < 128 { n = n + batch(i); yield(); i = i + 1; }
    let deadline = time::now_ns() + 30000000000;
    gc_collect();
    while test_frames_reclaimed() < 3 * 128 {
        if time::now_ns() >= deadline {
            gc_task_frame_diagnostics();
            panic("terminal result frame reclamation did not complete");
        }
        yield();
        gc_collect();
    }
    println(n);
    println(gc_allocated_bytes() < 16384);
    if gc_allocated_bytes() >= 16384 { println(gc_allocated_bytes()); gc_task_frame_diagnostics(); }
}
"#;

#[test]
fn m2_int_repeated_result_await_and_scope_handles_do_not_retain_batches() {
    for workers in ["1", "4", "8"] {
        let (out, ok) = compile_and_run_with_virtual_time(
            REPEATED_RESULT_AWAIT,
            &[("WILLOW_WORKERS", workers)],
        );
        assert!(ok, "workers={workers}: {out}");
        assert_eq!(out, "520192\ntrue\n", "workers={workers}: {out}");
    }
}

#[test]
fn m2_int_reclamation_failure_outputs_process_local_lifecycle_fields() {
    // Exercise both real subprocess failure branches after the same absolute
    // lifecycle target as the success fixtures. Only the reported heap bound
    // becomes impossible; drain completion and exact lifecycle checks remain.
    let failures = [
        (
            "long_await",
            LONG_AWAIT_LOOP.replace("BATCH", "7").replace("200000", "0"),
        ),
        (
            "repeated_result",
            REPEATED_RESULT_AWAIT.replace("16384", "0"),
        ),
    ];
    for (case, source) in failures {
        for workers in ["1", "4", "8"] {
            let (out, ok) =
                compile_and_run_with_virtual_time(&source, &[("WILLOW_WORKERS", workers)]);
            assert!(ok, "case={case} workers={workers}: {out}");
            assert!(
                out.contains("\nfalse\n"),
                "failure branch was not exercised: {out}"
            );
            let lines: Vec<_> = out
                .lines()
                .filter(|line| line.starts_with("task_frame_lifetime_v1 "))
                .collect();
            assert_eq!(lines.len(), 1, "case={case} workers={workers}: {out}");
            let diagnostic = lines[0];
            assert!(diagnostic.len() <= 2048, "unbounded diagnostic: {out}");
            let counter = |field: &str| -> u64 {
                let prefix = format!("{field}: ");
                let value = diagnostic
                    .split_once(&prefix)
                    .unwrap_or_else(|| panic!("missing {field}: {out}"))
                    .1;
                value
                    .split(|c: char| !c.is_ascii_digit())
                    .next()
                    .unwrap()
                    .parse()
                    .unwrap_or_else(|_| panic!("invalid {field}: {out}"))
            };
            let allocated = counter("allocated_frame_bytes");
            let reclaimed = counter("reclaimed_frame_bytes");
            assert!(
                allocated > 0 && reclaimed > 0 && reclaimed <= allocated,
                "{out}"
            );
            for field in [
                "task_frames_running",
                "task_frames_terminal",
                "task_frames_rooted",
                "task_frames_retired",
                "task_frames_reclaimed",
                "quarantined_frames",
                "pending_drops",
                "frames_created",
                "metadata_removed_frames",
                "terminal_events",
                "terminal_frames_reclaimed",
                "scheduler_roots_added",
                "scheduler_roots_released",
                "quiescent_events",
                "scope_owner_releases",
                "quarantined_terminal_frames",
            ] {
                assert!(counter(field) <= counter("frames_created"), "{out}");
            }
            // The stackless root `main` keeps one frame; its poll exits show
            // the snapshot came from the running child process.
            assert!(
                counter("poll_exits") > 0,
                "snapshot must come from the running child process: {out}"
            );
            assert!(counter("task_frames_reclaimed") > 0, "{out}");
            let expected_frames = if case == "long_await" {
                20000 + 20000usize.div_ceil(7)
            } else {
                3 * 128
            } as u64;
            assert_eq!(counter("frames_created"), expected_frames + 1, "{out}");
            assert_eq!(counter("task_frames_reclaimed"), expected_frames, "{out}");
            assert_eq!(counter("task_frames_rooted"), 1, "{out}");
            assert_eq!(counter("task_frames_retired"), 0, "{out}");
            assert_eq!(counter("task_frames_terminal"), 0, "{out}");
            assert_eq!(counter("metadata_removed_bytes"), reclaimed, "{out}");
            assert_eq!(counter("quarantined_bytes"), 0, "{out}");
            assert!(
                counter("poll_exits") > 0 && counter("sweep_completions") > 0,
                "{out}"
            );
            println!("M2 failure case={case} workers={workers} {diagnostic}");
        }
    }
}

#[test]
fn m2_int_cancelled_channel_send_recv_release_frames_within_gc_bound() {
    let source = r#"
fn receive(channel: &mut Channel<i64>, entered: &mut Channel<i64>) {
    entered.send(test_current_task());
    channel.recv();
}
fn send(channel: &mut Channel<i64>, entered: &mut Channel<i64>) {
    entered.send(test_current_task());
    channel.send(2);
}
fn pair() {
    let empty = Channel<i64>::new();
    let full = Channel<i64>::with_capacity(1);
    full.send(1);
    let entered = Channel<i64>::new();
    let receiver = spawn (|| { let mut local_channel0 = empty; let mut local_channel1 = entered; receive(&mut local_channel0, &mut local_channel1) })();
    let sender = spawn (|| { let mut local_channel0 = full; let mut local_channel1 = entered; send(&mut local_channel0, &mut local_channel1) })();
    let first = entered.recv();
    let second = entered.recv();
    while !test_task_parked(first) || !test_task_parked(second) { yield(); }
    gc_collect();
    receiver.cancel();
    sender.cancel();
    receiver.join_result();
    sender.join_result();
}
fn main() {
    let mut count = 0;
    while count < COUNT { pair(); count = count + 1; }
    let mut cycles = 0;
    while test_frames_reclaimed() < 2 * COUNT && cycles < 8 {
        yield();
        gc_collect();
        cycles = cycles + 1;
    }
    if test_frames_reclaimed() != 2 * COUNT {
        gc_task_frame_diagnostics();
        panic("channel frame reclamation exceeded eight GC cycles");
    }
    println(true);
}
"#;
    for workers in ["1", "4", "8"] {
        for count in [1, 7, 65] {
            for stress in ["off", "minor"] {
                let (out, ok) = compile_and_run_with_virtual_time(
                    &source.replace("COUNT", &count.to_string()),
                    &[("WILLOW_WORKERS", workers), ("WILLOW_GC_STRESS", stress)],
                );
                assert!(ok, "workers={workers} count={count} stress={stress}: {out}");
                assert_eq!(
                    out, "true\n",
                    "workers={workers} count={count} stress={stress}: {out}"
                );
            }
        }
    }
}
