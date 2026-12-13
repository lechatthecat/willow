use super::support::*;
use std::time::Duration;

// Every waiting regression has a hang guard; scheduling is controlled only by
// channels, atomic signals and joins, never sleeps or exact scheduling counts.
fn run(source: &str, env: &[(&str, &str)], expected: &str) {
    let (out, ok, timed_out) =
        compile_and_run_with_env_timeout(source, env, Duration::from_secs(60));
    assert!(ok && !timed_out, "{out}");
    assert_eq!(out, expected);
}

#[test]
fn task_groups_empty_single_many_dynamic_and_repeated_groups() {
    run(
        r#"
import std::tasks::group;
fn add(total: AtomicI64) { yield(); total.add(1); }
fn batch(n: i64) {
    let total = AtomicI64::new(0);
    match group(|scope: TaskScope| {
        for i in 0..n { scope.add(spawn add(total)); }
    }) {
        Ok(done) => println(total.load()),
        Err(error) => panic("unexpected failure"),
    }
}
fn main() { batch(0); batch(1); batch(64); batch(257); batch(1); }
"#,
        &[("WILLOW_WORKERS", "1")],
        "0\n1\n64\n257\n1\n",
    );
}

#[test]
fn task_groups_transfers_single_and_multiple_workers() {
    for workers in ["1", "5"] {
        run(
            include_str!("../../example/task_group_transfers.wi"),
            &[("WILLOW_WORKERS", workers)],
            "922\n1078\n2000\n",
        );
    }
}

#[test]
fn task_groups_completed_duplicate_alias_and_double_wait() {
    run(
        r#"
import std::tasks::group;
fn add(total: AtomicI64) { total.add(1); }
fn main() {
    let total = AtomicI64::new(0);
    group(|scope: TaskScope| {
        let task = spawn add(total);
        task.join();
        let alias = scope;
        scope.add(task);
        alias.add(task);
        let first = scope.finish();
        let second = alias.finish();
        first.join(); second.join();
        task.join();
    });
    println(total.load());
}
"#,
        &[("WILLOW_WORKERS", "5"), ("WILLOW_GC_STRESS", "alloc")],
        "1\n",
    );
}

#[test]
fn task_groups_early_body_return_and_caller_return_drain() {
    run(
        r#"
import std::tasks::{group, GroupError};
fn add(total: AtomicI64) { yield(); total.add(1); }
fn launch(total: AtomicI64) -> Result<void, GroupError> {
    return group(|scope: TaskScope| {
        for i in 0..12 { scope.add(spawn add(total)); }
        return;
    });
}
fn main() {
    let total = AtomicI64::new(0);
    launch(total);
    println(total.load());
}
"#,
        &[("WILLOW_WORKERS", "5")],
        "12\n",
    );
}

const WAITING_WORKER: &str = r#"
fn work(done: AtomicI64, ready: AtomicI64, gate: Channel<i64>) {
    defer done.add(1);
    ready.add(1);
    gate.recv();
}
"#;

#[test]
fn task_groups_child_cancellation_waits_for_remaining_children_before_error() {
    run(
        &format!(
            r#"
import std::tasks::group;
{WAITING_WORKER}
fn main() {{
    let done = AtomicI64::new(0); let ready = AtomicI64::new(0);
    let gate = Channel<i64>::new();
    match group(|scope: TaskScope| {{
        let first = scope.add(spawn work(done, ready, Channel<i64>::new()));
        for i in 0..12 {{ scope.add(spawn work(done, ready, gate)); }}
        while ready.load() < 13 {{ yield(); }}
        first.cancel();
        for i in 0..12 {{ gate.send(1); }}
    }}) {{
        Ok(done) => panic("lost child cancellation"),
        Err(error) => println(done.load()),
    }}
}}
"#
        ),
        &[("WILLOW_WORKERS", "5")],
        "13\n",
    );
}

#[test]
fn task_groups_token_cancellation_drains_all_registered_defers() {
    run(
        &format!(
            r#"
import std::tasks::group;
{WAITING_WORKER}
fn main() {{
    let done = AtomicI64::new(0); let ready = AtomicI64::new(0);
    let token = CancellationToken::new();
    match group(|scope: TaskScope| {{
        for i in 0..12 {{ scope.add(token.attach(spawn work(done, ready, Channel<i64>::new()))); }}
        while ready.load() < 12 {{ yield(); }}
        token.cancel();
    }}) {{
        Ok(done) => panic("lost token cancellation"),
        Err(error) => println(done.load()),
    }}
}}
"#
        ),
        &[("WILLOW_WORKERS", "5"), ("WILLOW_GC_STRESS", "alloc")],
        "12\n",
    );
}

#[test]
fn task_groups_caller_cancel_during_body_or_join_drains_before_notification() {
    for during_body in [false, true] {
        let (out, ok) = compile_and_run_with_test_sync(
            &format!(
                r#"
import std::tasks::group;
{WAITING_WORKER}
fn parent(done: AtomicI64, ready: AtomicI64, entered: Channel<i64>) {{
    group(|scope: TaskScope| {{
        for i in 0..12 {{ scope.add(spawn work(done, ready, Channel<i64>::new())); }}
        while ready.load() < 12 {{ yield(); }}
        entered.send(test_current_task());
        if {during_body} {{ let gate = Channel<i64>::new(); gate.recv(); }}
    }});
}}
fn main() {{
    let done = AtomicI64::new(0); let ready = AtomicI64::new(0);
    let entered = Channel<i64>::new();
    let parent = spawn parent(done, ready, entered);
    let id = entered.recv();
    while !test_task_parked(id) {{ yield(); }}
    parent.cancel();
    match parent.join_result() {{
        Ok(done) => panic("parent was not cancelled"),
        Err(Cancelled) => println(done.load()),
    }}
}}
"#
            ),
            &[("WILLOW_WORKERS", "5"), ("WILLOW_GC_STRESS", "alloc")],
        );
        assert!(ok, "during_body={during_body}: {out}");
        assert_eq!(out, "12\n");
    }
}

#[test]
fn task_groups_body_panic_drains_before_error_and_preserves_location() {
    run(
        &format!(
            r#"
import std::tasks::{{group, GroupError}};
{WAITING_WORKER}
fn main() {{
    let done = AtomicI64::new(0); let ready = AtomicI64::new(0);
    match group(|scope: TaskScope| {{
            for i in 0..12 {{ scope.add(spawn work(done, ready, Channel<i64>::new())); }}
            while ready.load() < 12 {{ yield(); }}
            panic("body failed");
        }}) {{
        Err(GroupError::Panicked(info)) => {{
            gc_collect();
            if !info.file.contains("willow_timeout_test") || info.line <= 0 || info.column <= 0 {{
                panic("lost original location");
            }}
            println(info.message); println(done.load());
        }},
        _ => panic("lost callback panic"),
    }}
    println("after");
}}
"#
        ),
        &[("WILLOW_WORKERS", "5")],
        "body failed\n12\nafter\n",
    );
}

#[test]
fn task_groups_child_recovered_panic_completes_normally() {
    run(
        r#"
import std::tasks::group;
fn work(done: AtomicI64) {
    defer done.add(1);
    defer match recover() { Some(info) => {}, None => {} }
    panic("handled by child");
}
fn main() {
    let done = AtomicI64::new(0);
    match group(|scope: TaskScope| { scope.add(spawn work(done)); }) {
        Ok(value) => println(done.load()),
        Err(error) => panic("unexpected failure"),
    }
}
"#,
        &[],
        "1\n",
    );
}

#[test]
fn task_groups_child_panic_is_retained_until_join_and_recovered_by_group() {
    let source = r#"
import std::tasks::{group, GroupError};
fn bad(done: AtomicI64) { defer done.add(1); panic("group child failed"); }
fn main() {
    let done = AtomicI64::new(0);
    let task = spawn bad(done);
    match group(|scope: TaskScope| { scope.add(task); }) {
        Ok(_) => println("scope finished", done.load()),
        Err(_) => panic("scope completion must not raise a child panic"),
    }
    for i in 0..2 {
        defer match recover() { Some(info) => println(info.message), None => {} }
        task.join_result();
        println("unreachable after failed join");
    }
    match group(|scope: TaskScope| {
        let child = scope.add(spawn bad(done));
        child.join();
        println("unreachable in callback");
    }) {
        Err(GroupError::Panicked(info)) => println(info.message, done.load()),
        _ => panic("joined child panic must reach the group boundary"),
    }
    println("caller continued");
}
"#;
    for workers in ["1", "5"] {
        run(
            source,
            &[("WILLOW_WORKERS", workers)],
            "scope finished 1\ngroup child failed\ngroup child failed\ngroup child failed 2\ncaller continued\n",
        );
    }
}

#[test]
fn task_groups_nested_scopes_and_nested_groups() {
    run(
        r#"
import std::tasks::group;
fn add(total: AtomicI64) { total.add(1); }
fn main() {
    let total = AtomicI64::new(0);
    group(|parent: TaskScope| {
        let child = parent.child();
        for i in 0..12 { child.add(spawn add(total)); }
        group(|inner: TaskScope| { inner.add(spawn add(total)); });
    });
    println(total.load());
}
"#,
        &[("WILLOW_WORKERS", "5"), ("WILLOW_GC_STRESS", "alloc")],
        "13\n",
    );
}

#[test]
fn task_groups_cancelled_scope_rejects_late_registration_without_losing_handle() {
    run(
        r#"
import std::tasks::group;
fn work() { let gate = Channel<i64>::new(); gate.recv(); }
fn main() {
    group(|scope: TaskScope| {
        scope.finish().join();
        let late = scope.add(spawn work());
        match late.join_result() {
            Ok(done) => panic("late task was accepted"),
            Err(Cancelled) => println("late rejected"),
        }
    });
}
"#,
        &[],
        "late rejected\n",
    );
}

#[test]
fn task_groups_gc_keeps_unbound_frames_and_captured_values() {
    run(
        r#"
import std::tasks::group;
fn work(text: String, done: AtomicI64) {
    yield(); gc_collect();
    if text != "kept!" { panic("lost capture"); }
    done.add(1);
}
fn main() {
    let done = AtomicI64::new(0);
    for batch in 0..4 {
        group(|scope: TaskScope| {
            for i in 0..24 { scope.add(spawn work("kept" + "!", done)); }
            gc_collect();
        });
        gc_collect();
    }
    println(done.load());
}
"#,
        &[("WILLOW_WORKERS", "5"), ("WILLOW_GC_STRESS", "alloc")],
        "96\n",
    );
}

#[test]
fn task_groups_wait_effect_direct_helper_deferred_and_function_value_rejected() {
    for expression in [
        "group(body);",
        "helper();",
        "defer { group(body); }",
        "let wait = group; wait(body);",
        "let s = TaskScope::new(); s.finish().join();",
    ] {
        let source = format!(
            "import std::tasks::group;\nfn body(s: TaskScope) {{}}\nfn helper() {{ group(body); }}\nfn main() {{ let m = Mutex::new(0); lock m as value {{ {expression} }} }}"
        );
        let (ok, stderr) = compile_with_compiler_env(&source, &[]);
        assert!(!ok && stderr.contains("E2604"), "{expression}: {stderr}");
        assert!(
            stderr.contains("Task.join") || stderr.contains("this function value may wait"),
            "missing wait witness: {stderr}"
        );
        assert!(stderr.contains("-->"), "missing location: {stderr}");
    }
}

#[test]
fn task_groups_wait_outside_lock_and_body_only_lock_are_accepted() {
    run(
        r#"
import std::tasks::group;
fn main() {
    let m = Mutex::new(0);
    lock m as mut value { value = 1; }
    group(|s: TaskScope| { lock m as mut value { value = value + 1; } });
    lock m as value { println(value); }
}
"#,
        &[],
        "2\n",
    );
}

#[test]
fn task_groups_borrowed_callback_local_cannot_escape_or_be_released_by_alias() {
    for body in [
        "let mut x = 0; scope.add(spawn borrow(&mut x));",
        "let mut x = 0; scope.add(spawn borrow(&mut x)); return;",
        "let mut x = 0; let alias = scope; alias.add(spawn borrow(&mut x)); scope.finish().join();",
    ] {
        let (ok, stderr) = compile_with_compiler_env(
            &format!(
                "import std::tasks::group; fn borrow(x: &mut i64) {{ yield(); }} fn main() {{ group(|scope: TaskScope| {{ {body} }}); }}"
            ),
            &[],
        );
        assert!(!ok && stderr.contains("E1708"), "{stderr}");
    }
}

#[test]
fn task_groups_borrowed_task_with_local_explicit_join_is_accepted() {
    run(
        r#"
import std::tasks::group;
fn borrow(x: &mut i64) { x = 42; }
fn main() {
    group(|scope: TaskScope| {
        let mut x = 0;
        let task = spawn borrow(&mut x);
        task.join();
        scope.add(task);
        println(x);
    });
}
"#,
        &[],
        "42\n",
    );
}

#[test]
fn task_groups_result_propagation_occurs_after_cleanup() {
    run(
        &format!(
            r#"
import std::tasks::{{group, GroupError}};
{WAITING_WORKER}
fn run(done: AtomicI64) -> Result<i64, GroupError> {{
    let ready = AtomicI64::new(0);
    group(|scope: TaskScope| {{
        scope.add(spawn work(done, ready, Channel<i64>::new()));
        while ready.load() < 1 {{ yield(); }}
        scope.cancel();
    }})?;
    return Ok(-1);
}}
fn main() {{
    let done = AtomicI64::new(0);
    match run(done) {{ Ok(value) => panic("lost failure"), Err(GroupError::Cancelled) => println(done.load()), _ => panic("wrong failure"), }}
}}
"#
        ),
        &[],
        "1\n",
    );
}

#[test]
fn task_groups_void_results_forward_bindings_and_evaluate_arguments_once() {
    for optimized in [false, true] {
        let source = r#"
enum Failure { Bad(String) }
enum UnitValue { Unit(void) }
fn mark(count: AtomicI64) { yield(); count.add(1); }
fn scalar(count: AtomicI64) -> Result<void, i64> { return Ok(mark(count)); }
fn heap(count: AtomicI64) -> Result<void, Failure> { return Ok(mark(count)); }
fn cfg(count: AtomicI64, flag: bool) -> Result<void, Failure> {
    return Ok(if flag { mark(count) } else { mark(count) });
}
fn forward(value: Result<void, i64>) -> Result<void, Failure> {
    match value { Ok(done) => return Ok(done), Err(error) => return Err(Failure::Bad("bad")), }
}
fn main() {
    let count = AtomicI64::new(0);
    forward(scalar(count)); heap(count); cfg(count, true); cfg(count, false);
    let optional: Option<void> = Some(mark(count));
    match optional { Some(unit) => { let again: Option<void> = Some(unit); }, None => panic("missing unit"), }
    let unit = UnitValue::Unit(mark(count));
    match unit { UnitValue::Unit(done) => { let again = UnitValue::Unit(done); }, }
    println(count.load());
}
"#;
        let (out, ok) = if optimized {
            compile_and_run_release(source)
        } else {
            compile_and_run_with_env(source, &[("WILLOW_GC_STRESS", "alloc")])
        };
        assert!(ok, "optimized={optimized}: {out}");
        assert_eq!(out, "6\n");
    }
}

#[test]
fn task_groups_void_payload_panic_does_not_construct_success() {
    run(
        r#"
enum Failure { Bad(String) }
fn fail() { panic("void argument failed"); }
fn make() -> Result<void, Failure> { return Ok(fail()); }
fn main() {
    if true {
        defer match recover() { Some(info) => println(info.message), None => {} }
        make();
        println("incorrect success");
    }
    println("after");
}
"#,
        &[],
        "void argument failed\nafter\n",
    );
}

#[test]
fn task_groups_release_frames_and_scope_roots_after_success_failure_and_cancel() {
    for mode in ["success", "panic", "cancel"] {
        let action = match mode {
            "success" => "",
            "panic" => "panic(\"body failed\");",
            _ => "entered.send(test_current_task()); let gate = Channel<i64>::new(); gate.recv();",
        };
        let batch = if mode == "cancel" {
            "let parent = spawn parent(done, entered); let id = entered.recv(); while !test_task_parked(id) { yield(); } parent.cancel(); parent.join_result();"
        } else {
            "parent(done, entered);"
        };
        let expected = 8 * (13 + usize::from(mode == "cancel"));
        let (out, ok) = compile_and_run_with_virtual_time(
            &format!(
                r#"
import std::tasks::group;
import std::time;
fn work(done: AtomicI64) {{ yield(); done.add(1); }}
fn parent(done: AtomicI64, entered: Channel<i64>) {{
    group(|scope: TaskScope| {{
        for i in 0..12 {{ scope.add(spawn work(done)); }}
        {action}
    }});
}}
fn batch(done: AtomicI64) {{
    let entered = Channel<i64>::new();
    {batch}
}}
fn main() {{
    let done = AtomicI64::new(0);
    for i in 0..8 {{ batch(done); }}
    // No new tasks are created below. Keep only main's own live frame.
    let target = test_frames_created() - 1;
    let deadline = time::now_ns() + 30000000000;
    while test_frames_reclaimed() < target {{
        if time::now_ns() >= deadline {{ panic("group retained a task frame"); }}
        yield(); gc_collect();
    }}
    gc_task_frame_diagnostics();
}}
"#
            ),
            &[("WILLOW_WORKERS", "5")],
        );
        assert!(ok, "mode={mode}: {out}");
        let report = out
            .lines()
            .find(|line| line.starts_with("task_frame_lifetime_v1 "))
            .unwrap_or_else(|| panic!("missing frame diagnostics: {out}"));
        let count = |field: &str| -> usize {
            report
                .split_once(&format!("{field}: "))
                .unwrap_or_else(|| panic!("missing {field}: {out}"))
                .1
                .split(|c: char| !c.is_ascii_digit())
                .next()
                .unwrap()
                .parse()
                .unwrap()
        };
        let reclaimed = count("task_frames_reclaimed");
        assert!(reclaimed >= expected, "{out}");
        assert_eq!(reclaimed, count("frames_created") - 1, "{out}");
        assert_eq!(count("task_frames_rooted"), 1, "{out}");
        assert_eq!(count("scope_owner_releases"), 96, "{out}");
        eprintln!("group_frames mode={mode} reclaimed={reclaimed} rooted=1 scope_releases=96");
    }
}
