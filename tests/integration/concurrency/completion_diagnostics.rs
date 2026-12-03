use super::*;

// Task completion is explicit. Both join select forms are supported; the
// obsolete polling spelling try_join remains an ordinary unknown method.

#[test]
fn tmig_01_join_on_a_task_returns_its_value() {
    let (out, ok) = compile_and_run(
        "fn w() -> i64 { yield(); return 1; } fn main() { println((spawn w()).join()); }",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "1\n");
}

#[test]
fn tmig_02_join_in_a_select_case_binds_its_value() {
    let (out, ok) = compile_and_run(
        "fn w() -> i64 { yield(); return 1; } fn main() { let h = spawn w(); select { let v = h.join() => { println(v); } } }",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "1\n");
}

#[test]
fn bare_join_select_case_waits_for_completion() {
    let (out, ok) = compile_and_run(
        "fn w() -> i64 { yield(); return 1; } fn main() { let h = spawn w(); select { h.join() => { println(1); } } }",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "1\n");
}

#[test]
fn tmig_03_try_join_on_a_task_is_unsupported() {
    let (ok, stderr) = compile_with_compiler_env(
        "fn w() -> i64 { return 1; }\nfn main() { let value = (spawn w()).try_join(); }",
        &[],
    );
    assert!(!ok);
    assert!(
        stderr.contains("no method `try_join` on type `Task<i64>`"),
        "{stderr}"
    );
}

#[test]
fn tmig_04_try_join_on_a_join_handle_is_unsupported() {
    let (ok, stderr) = compile_with_compiler_env(
        "fn inspect(h: JoinHandle<i64>) { let value = h.try_join(); }\nfn main() {}",
        &[],
    );
    assert!(!ok);
    assert!(stderr.contains("no method `try_join` on type"), "{stderr}");
}

#[test]
fn tmig_05_try_join_in_a_select_case_is_unsupported() {
    let (ok, stderr) = compile_with_compiler_env(
        "fn w() -> i64 { return 1; }\nfn main() { let h = spawn w(); select { let v = h.try_join() => { println(1); } } }",
        &[],
    );
    assert!(!ok);
    assert!(stderr.contains("error[E0103]"), "{stderr}");
}

#[test]
fn tmig_06_bare_try_join_select_case_is_unsupported() {
    let (ok, stderr) = compile_with_compiler_env(
        "fn w() -> i64 { return 1; }\nfn main() { let h = spawn w(); select { h.try_join() => { println(1); } } }",
        &[],
    );
    assert!(!ok);
    assert!(stderr.contains("error[E0103]"), "{stderr}");
}

#[test]
fn tmig_07_user_class_may_define_try_join() {
    let (out, ok) = compile_and_run(
        "class Probe { pub fn try_join(self) -> i64 { return 7; } }\nfn main() { println(new Probe().try_join()); }",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "7\n");
}
