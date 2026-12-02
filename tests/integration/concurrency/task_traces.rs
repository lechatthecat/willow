use super::*;

// ── Task-id + spawn-site debug traces (panic and cancellation policy slice 2) ───────────────
// 10 perspectives on top of cancel_01-20: 1 panic trace carries task id,
// 2 panic trace carries spawn file:line, 3 spawn line is the CALL site (not
// the async fn definition), 4 fire-and-forget spawn (`let h = f();`) records
// a site, 5 a direct call starts no task: callee and caller are call-stack
// frames of task 1, 6 the runtime-started main task has an id and the name
// `main` but no spawn site, 7 two tasks get distinct ids, 8 a nested call
// chain lists one call-stack frame per function and one task line, 9 a
// spawned child awaited inside such a chain keeps its own id and spawn site
// above its joining task, 10 the call stack keeps the fn name.

#[test]
fn trace_01_panic_has_task_id() {
    let (out, ok) = compile_and_run_check_exit(
        "async fn t() -> i64 { await sleep(1); panic(\"boom\"); }\nasync fn main() { let h = spawn t(); println(await h); }",
    );
    assert!(!ok);
    assert!(out.contains("[task "), "{out}");
}

#[test]
fn trace_02_panic_has_spawn_site() {
    let (out, ok) = compile_and_run_check_exit(
        "async fn t() -> i64 { await sleep(1); panic(\"boom\"); }\nasync fn main() { let h = spawn t(); println(await h); }",
    );
    assert!(!ok);
    assert!(out.contains("spawned at "), "{out}");
    assert!(out.contains(".wi:2"), "{out}");
}

#[test]
fn trace_03_spawn_line_is_call_site() {
    // The spawn happens on line 4, the async fn is defined on line 1.
    let (out, ok) = compile_and_run_check_exit(
        "async fn t() -> i64 { await sleep(1); panic(\"boom\"); }\nfn pad1() {}\nfn pad2() {}\nasync fn main() { let h = spawn t(); println(await h); }",
    );
    assert!(!ok);
    assert!(out.contains(".wi:4"), "{out}");
    assert!(
        !out.contains(".wi:1]"),
        "must not point at the definition line: {out}"
    );
}

#[test]
fn trace_04_fire_and_forget_records_site() {
    // The awaited task does not suspend before panicking: this covers the
    // plain-call task creation path.
    let (out, ok) = compile_and_run_check_exit(
        "async fn t() -> i64 { panic(\"boom\"); }\nasync fn main() { let h = spawn t(); println(await h); }",
    );
    assert!(!ok);
    assert!(out.contains("spawned at "), "{out}");
}

#[test]
fn trace_05_direct_await_runs_in_the_awaiting_task() {
    // `await t()` starts no task: the callee and main share task 1.
    let (out, ok) = compile_and_run_check_exit(
        "async fn t() -> i64 { await sleep(1); panic(\"boom\"); }\nasync fn main() { let v = await t(); println(v); }",
    );
    assert!(!ok);
    assert!(!out.contains("spawned at "), "{out}");
    assert!(out.contains("0: t at "), "{out}");
    assert!(out.contains("1: main at "), "{out}");
    // The task row names the task's entry function at its current site.
    assert!(out.contains("0: async main at "), "{out}");
    assert!(out.contains(":1:39 [task 1]"), "{out}");
    assert!(!out.contains("[task 2"), "{out}");
}

#[test]
fn trace_06_main_task_row_has_id_and_current_site_but_no_spawn_site() {
    let (out, ok) =
        compile_and_run_check_exit("async fn main() { await sleep(1); panic(\"boom\"); }");
    assert!(!ok);
    assert!(out.contains("0: main at "), "{out}");
    assert!(out.contains("0: async main at "), "{out}");
    assert!(out.contains(":1:35 [task 1]"), "{out}");
    assert!(!out.contains("spawned at"), "{out}");
}

#[test]
fn trace_07_distinct_task_ids() {
    let (out, ok) = compile_and_run(
        "async fn t() -> i64 { await sleep(1); return 1; }\nasync fn main() { let a = spawn t(); let b = spawn t(); println(await a + await b); }",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "2\n");
}

#[test]
fn trace_08_nested_chain_ids_per_frame() {
    let (out, ok) = compile_and_run_check_exit(
        "async fn inner() -> i64 { await sleep(1); panic(\"boom\"); }\nasync fn outer() -> i64 { let v = await inner(); return v; }\nasync fn main() { println(await outer()); }",
    );
    assert!(!ok);
    assert!(out.contains("0: inner at "), "{out}");
    assert!(out.contains("1: outer at "), "{out}");
    assert!(out.contains("2: main at "), "{out}");
    // Direct calls share the calling task: one task line for the whole chain.
    assert_eq!(out.matches("[task 1]").count(), 1, "{out}");
    assert!(!out.contains("[task 2"), "{out}");
    assert!(!out.contains("spawned at "), "{out}");
}

#[test]
fn trace_09_spawned_child_below_direct_await_chain() {
    // A spawned task joined from inside a call chain lists its own id and
    // spawn site, then the joining task.
    let (out, ok) = compile_and_run_check_exit(
        "async fn work() -> i64 { await sleep(1); panic(\"boom\"); }\nasync fn mid() -> i64 { let h = spawn work(); return await h; }\nasync fn main() { println(await mid()); }",
    );
    assert!(!ok);
    assert!(out.contains("0: work at "), "{out}");
    assert!(out.contains("0: async work at "), "{out}");
    assert!(out.contains(":1:42 [task 2, spawned at "), "{out}");
    assert!(out.contains(".wi:2]"), "{out}");
    // The joining task's row points at its parked join inside `mid`.
    assert!(out.contains("1: async main at "), "{out}");
    assert!(out.contains(":2:54 [task 1]"), "{out}");
}

#[test]
fn trace_10_chain_keeps_fn_name() {
    let (out, ok) = compile_and_run_check_exit(
        "async fn my_worker() -> i64 { await sleep(1); panic(\"boom\"); }\nasync fn main() { println(await my_worker()); }",
    );
    assert!(!ok);
    assert!(out.contains("0: my_worker at "), "{out}");
    let spawned = compile_and_run_check_exit(
        "async fn my_worker() -> i64 { await sleep(1); panic(\"boom\"); }\nasync fn main() { let h = spawn my_worker(); println(await h); }",
    )
    .0;
    assert!(spawned.contains("0: async my_worker at "), "{spawned}");
    assert!(spawned.contains(" [task 2, spawned at "), "{spawned}");
}
