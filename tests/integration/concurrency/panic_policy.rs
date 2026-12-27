use super::*;

// Unhandled main/join panics report and exit; spawned failures remain on
// their handles until joined. Completion order never chooses the report.

#[test]
fn ppol_01_awaited_task_aborts_with_message() {
    let (out, ok) = compile_and_run_check_exit(
        "fn t() -> i64 { yield(); panic(\"boom\"); }\nfn main() { let h = spawn t(); println(h.join()); }",
    );
    assert!(!ok);
    assert!(out.contains("runtime panic: boom"), "{out}");
}

#[test]
fn ppol_02_abnormal_exit() {
    let (_, ok) = compile_and_run_check_exit(
        "fn t() { yield(); panic(\"x\"); }\nfn main() { let h = spawn t(); h.join(); println(1); }",
    );
    assert!(!ok);
}

#[test]
fn ppol_03_panic_in_main_task() {
    let (out, ok) = compile_and_run_check_exit("fn main() { yield(); panic(\"main-boom\"); }");
    assert!(!ok);
    assert!(out.contains("runtime panic: main-boom"), "{out}");
}

#[test]
fn ppol_04_deep_chain_reported() {
    let (out, ok) = compile_and_run_check_exit(
        "fn a() -> i64 { yield(); panic(\"deep\"); }\nfn b() -> i64 { return a(); }\nfn c() -> i64 { return b(); }\nfn main() { println(c()); }",
    );
    assert!(!ok);
    assert!(out.contains("0: a at "), "{out}");
    assert!(out.contains("1: b at "), "{out}");
    assert!(out.contains("2: c at "), "{out}");
    assert!(out.contains("3: main at "), "{out}");
}

#[test]
fn ppol_05_format_args() {
    let (out, ok) = compile_and_run_check_exit(
        "fn t(n: i64) { yield(); panic(\"worker {} died\", n); }\nfn main() { let h = spawn t(42); h.join(); }",
    );
    assert!(!ok);
    assert!(out.contains("worker 42 died"), "{out}");
}

#[test]
fn ppol_06_unjoined_task_panic_is_retained() {
    let (out, ok) = compile_and_run_with_test_sync(
        "fn t(ready: &mut Channel<i64>) { ready.send(test_current_task()); panic(\"orphan\"); }\nfn main() { let ready = Channel<i64>::with_capacity(1); let h = spawn (|| { let mut local_channel0 = ready; t(&mut local_channel0) })(); let id=ready.recv(); while !test_task_finished(id) { yield(); } println(9); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "9\n");
}

#[test]
fn ppol_07_panic_inside_async_loop() {
    let (out, ok) = compile_and_run_check_exit(
        "fn t() { for i in 0..10 { yield(); if i == 3 { panic(\"at {}\", i); } } }\nfn main() { let h = spawn t(); h.join(); }",
    );
    assert!(!ok);
    assert!(out.contains("at 3"), "{out}");
}

#[test]
fn ppol_08_panic_in_method_from_task() {
    let (out, ok) = compile_and_run_check_exit(
        "class W { pub fn go(self) -> i64 { panic(\"method-boom\"); } }\nfn t() -> i64 { yield(); let w = new W(); return w.go(); }\nfn main() { let h = spawn t(); println(h.join()); }",
    );
    assert!(!ok);
    assert!(out.contains("method-boom"), "{out}");
}

#[test]
fn ppol_09_message_exactly_once() {
    let (out, ok) = compile_and_run_check_exit(
        "fn t() { yield(); panic(\"once\"); }\nfn main() { let h = spawn t(); h.join(); }",
    );
    assert!(!ok);
    assert_eq!(out.matches("runtime panic: once").count(), 1, "{out}");
}

#[test]
fn ppol_10_panic_while_siblings_sleep() {
    let (out, ok) = compile_and_run_with_virtual_time(
        "fn sleeper(ready: &mut Channel<i64>) { ready.send(test_current_task()); sleep(30); }\nfn bad() { yield(); panic(\"among-workers\"); }\nfn main() { test_set_time(0); let ready = Channel<i64>::new(); let a = spawn (|| { let mut local_channel0 = ready; sleeper(&mut local_channel0) })(); let b = spawn (|| { let mut local_channel0 = ready; sleeper(&mut local_channel0) })(); let first = ready.recv(); let second = ready.recv(); while !test_task_parked(first) || !test_task_parked(second) { yield(); } let c = spawn bad(); c.join(); }",
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(!ok);
    assert!(out.contains("among-workers"), "{out}");
}
