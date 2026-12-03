use super::*;

// ── The awaited expression is evaluated ONCE, and awaitability follows the
// TYPE, not the syntax ────────────────────────────────────────
// Cooperative resume re-enters the poll fn at a resume block. It used to
// RE-EMIT the awaited expression there, so anything but a call/method-call ran
// twice: `await tasks[next()]` could observe a side effect twice and, worse,
// resume on a DIFFERENT task than it suspended on, reading an unresolved
// result slot. Every non-`Var` await now gets a frame slot and reloads it.
// Perspectives: 1 an index await calls its subscript once, 2 it yields the
// value of the task it actually awaited, 3 a field-read await resumes on the
// same task, 4 a ternary await likewise, 5 a `TaskResult<T>` hoisted into a
// local is awaitable, 6 it is selectable, 7 it maps a cancelled task to
// `Err`, 8 the plain-`Task` select case still binds bare `T`, 9 a
// `JoinHandle<T>` local is awaitable, 10 a `JoinHandle<T>` is selectable,
// 11 a user `result()` method returning Task stays plain in select, 12 a user
// method returning TaskResult is evaluated before a cancellation-aware await.

#[test]
fn tone_01_indexed_await_evaluates_the_subscript_once() {
    let (out, ok) = compile_and_run_with_test_sync(
        "import std::collections::Array;\nfn w(n: i64, caller: i64) -> i64 { while !test_task_parked(caller) { yield(); } return n; }\nfn pick(i: i64) -> i64 { println(\"pick\"); return i; }\nfn main() { let tasks: Array<Task<i64>> = [spawn w(20, test_current_task()), spawn w(1, test_current_task())]; let v = tasks[pick(0)].join(); println(v); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    // One "pick" — not one per resume.
    assert_eq!(out, "pick\n20\n");
}

#[test]
fn tone_02_indexed_await_yields_the_task_it_suspended_on() {
    // The subscript would select a different (unresolved) task if it were
    // re-evaluated after the resume, so the value pins the identity.
    let (out, ok) = compile_and_run_with_test_sync(
        "import std::collections::Array;\nfn w(n: i64, caller: i64) -> i64 { while !test_task_parked(caller) { yield(); } return n; }\nfn main() { let mut i = 0; let tasks: Array<Task<i64>> = [spawn w(20, test_current_task()), spawn w(1, test_current_task())]; let v = tasks[i].join(); i = 1; println(v); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "20\n");
}

#[test]
fn tone_03_field_read_await_resumes_on_the_same_task() {
    let (out, ok) = compile_and_run_with_test_sync(
        "class Holder { pub t: Task<i64>; }\nfn w(n: i64, caller: i64) -> i64 { while !test_task_parked(caller) { yield(); } return n; }\nfn main() { let h = new Holder(spawn w(20, test_current_task())); println(h.t.join()); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "20\n");
}

#[test]
fn tone_04_ternary_await_resumes_on_the_same_task() {
    let (out, ok) = compile_and_run_with_test_sync(
        "fn w(n: i64, caller: i64) -> i64 { while !test_task_parked(caller) { yield(); } return n; }\nfn main() { let a = spawn w(20, test_current_task()); let b = spawn w(1, test_current_task()); let flag = true; println((flag ? a : b).join()); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "20\n");
}

#[test]
fn tone_05_task_result_in_a_local_is_awaitable() {
    let (out, ok) = compile_and_run_with_test_sync(
        "fn w(caller: i64) -> i64 { while !test_task_parked(caller) { yield(); } return 7; }\nfn main() { let t = spawn w(test_current_task()); let view = t.join_result(); match view { Ok(v) => println(v), Err(e) => println(-1), } }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "7\n");
}

#[test]
fn tone_06_task_result_in_a_local_is_selectable() {
    // Through a local the case must reach the same lowering as an inline
    // `.result()` via the awaited type.
    let (out, ok) = compile_and_run_with_test_sync(
        "fn w(caller: i64) -> i64 { while !test_task_parked(caller) { yield(); } return 7; }\nfn main() { let t = spawn w(test_current_task()); let view = t; select { let r = view.join_result() => { match r { Ok(v) => println(v), Err(e) => println(-1), } } sleep(60000) => { println(\"late\"); } } }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "7\n");
}

#[test]
fn tone_07_task_result_local_maps_cancellation_to_err() {
    let (out, ok) = compile_and_run(
        "fn w() -> i64 { let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv(); return 7; }\nfn main() { let t = spawn w(); let view = t; t.cancel(); match view.join_result() { Ok(v) => println(v), Err(e) => println(-1), } }",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "-1\n");
}

#[test]
fn tone_08_plain_task_select_case_still_binds_the_bare_value() {
    // The type-driven decision must not make every case cancel-aware.
    let (out, ok) = compile_and_run_with_test_sync(
        "fn w(caller: i64) -> i64 { while !test_task_parked(caller) { yield(); } return 7; }\nfn main() { let t = spawn w(test_current_task()); select { let v = t.join() => { println(v + 1); } sleep(60000) => { println(\"late\"); } } }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "8\n");
}

#[test]
fn tone_09_join_handle_is_awaitable() {
    // JoinHandle<T> preserves the Task<T> join contract.
    let (out, ok) = compile_and_run_with_test_sync(
        "fn w(caller: i64) -> i64 { while !test_task_parked(caller) { yield(); } return 7; }\nfn main() { let h: JoinHandle<i64> = spawn w(test_current_task()); println(h.join()); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "7\n");
}

#[test]
fn tone_10_join_handle_is_selectable() {
    let (out, ok) = compile_and_run_with_test_sync(
        "fn w(caller: i64) -> i64 { while !test_task_parked(caller) { yield(); } return 7; }\nfn main() { let h: JoinHandle<i64> = spawn w(test_current_task()); select { let v = h.join() => { println(v); } sleep(60000) => { println(\"late\"); } } }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "7\n");
}

#[test]
fn tone_11_user_result_method_returning_task_stays_plain_in_select() {
    // The method name alone must not make this cancellation-aware. Its return
    // type is Task<i64>, so the binding is the bare i64 value.
    let (out, ok) = compile_and_run_with_test_sync(
        "fn w(caller: i64) -> i64 { while !test_task_parked(caller) { yield(); } return 7; }\nclass Wrapper { pub fn result(self) -> Task<i64> { return spawn w(test_current_task()); } }\nfn main() { let wrapper = new Wrapper(); select { let v = wrapper.result().join() => { println(v + 1); } sleep(60000) => { println(0); } } }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "8\n");
}

#[test]
fn tone_12_user_method_returning_task_result_is_evaluated_before_await() {
    // Cancellation-awareness comes from TaskResult<i64>, but the method call
    // itself must still run; the Wrapper receiver is not the task frame.
    let (out, ok) = compile_and_run_with_test_sync(
        "fn w(caller: i64) -> i64 { while !test_task_parked(caller) { yield(); } return 7; }\nclass Wrapper { pub fn view(self) -> Task<i64> { println(\"view\"); return spawn w(test_current_task()); } }\nfn main() { let wrapper = new Wrapper(); match wrapper.view().join_result() { Ok(v) => println(v + 1), Err(e) => println(0), } }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "view\n8\n");
}
