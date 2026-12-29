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
fn add(total: &mut AtomicI64) { yield(); total.add(1); }
fn batch(n: i64) {
    let total = AtomicI64::new(0); let mut group_body_1: fn(&mut TaskScope) = |scope: &mut TaskScope| {
        for i in 0..n { scope.add((match total { captured_argument0 => spawn (|| { let mut local_channel0=captured_argument0; add(&mut local_channel0) })() })); }
    };
    match group(&mut group_body_1) {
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
fn add(total: &mut AtomicI64) { total.add(1); }
fn main() {
    let total = AtomicI64::new(0); let mut group_body_1: fn(&mut TaskScope) = |scope: &mut TaskScope| {
        let task = (match total { captured_argument0 => spawn (|| { let mut local_channel0=captured_argument0; add(&mut local_channel0) })() });
        task.join();
        let alias = scope;
        scope.add(task);
        alias.add(task);
        let first = scope.finish();
        let second = alias.finish();
        first.join(); second.join();
        task.join();
    };
    group(&mut group_body_1);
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
fn add(total: &mut AtomicI64) { yield(); total.add(1); }
fn launch(total: &mut AtomicI64) -> Result<void, GroupError> { let mut group_body_1: fn(&mut TaskScope) = |scope: &mut TaskScope| {
        for i in 0..12 { scope.add((match total { captured_argument0 => spawn (|| { let mut local_channel0=captured_argument0; add(&mut local_channel0) })() })); }
        return;
    };
    return group(&mut group_body_1);
}
fn main() {
    let total = AtomicI64::new(0);
    (match total { captured_argument0 => (|| { let mut local_channel0=captured_argument0; launch(&mut local_channel0) })() });
    println(total.load());
}
"#,
        &[("WILLOW_WORKERS", "5")],
        "12\n",
    );
}

const WAITING_WORKER: &str = r#"
fn work(done: &mut AtomicI64, ready: &mut AtomicI64, gate: &mut Channel<i64>) {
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
    let gate = Channel<i64>::new(); let mut group_body_1: fn(&mut TaskScope) = |scope: &mut TaskScope| {{
        let first = scope.add((match done {{ captured_done => match ready {{ captured_ready => match Channel<i64>::new() {{ captured_gate => spawn (||{{let mut local_done=captured_done;let mut local_ready=captured_ready;let mut local_gate=captured_gate;work(&mut local_done,&mut local_ready,&mut local_gate);}})() }} }} }}));
        for i in 0..12 {{ scope.add((match done {{ captured_done => match ready {{ captured_ready => match gate {{ captured_gate => spawn (||{{let mut local_done=captured_done;let mut local_ready=captured_ready;let mut local_gate=captured_gate;work(&mut local_done,&mut local_ready,&mut local_gate);}})() }} }} }})); }}
        while ready.load() < 13 {{ yield(); }}
        first.cancel();
        for i in 0..12 {{ gate.send(1); }}
    }};
    match group(&mut group_body_1) {{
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
    let token = CancellationToken::new(); let mut group_body_1: fn(&mut TaskScope) = |scope: &mut TaskScope| {{
        for i in 0..12 {{ scope.add(token.attach((match done {{ captured_done => match ready {{ captured_ready => match Channel<i64>::new() {{ captured_gate => spawn (||{{let mut local_done=captured_done;let mut local_ready=captured_ready;let mut local_gate=captured_gate;work(&mut local_done,&mut local_ready,&mut local_gate);}})() }} }} }}))); }}
        while ready.load() < 12 {{ yield(); }}
        token.cancel();
    }};
    match group(&mut group_body_1) {{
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
fn parent(done: &mut AtomicI64, ready: &mut AtomicI64, entered: &mut Channel<i64>) {{ let mut group_body_1: fn(&mut TaskScope) = |scope: &mut TaskScope| {{
        for i in 0..12 {{ scope.add((match done {{ captured_done => match ready {{ captured_ready => match Channel<i64>::new() {{ captured_gate => spawn (||{{let mut local_done=captured_done;let mut local_ready=captured_ready;let mut local_gate=captured_gate;work(&mut local_done,&mut local_ready,&mut local_gate);}})() }} }} }})); }}
        while ready.load() < 12 {{ yield(); }}
        entered.send(test_current_task());
        if {during_body} {{ let gate = Channel<i64>::new(); gate.recv(); }}
    }};
    group(&mut group_body_1);
}}
fn main() {{
    let done = AtomicI64::new(0); let ready = AtomicI64::new(0);
    let entered = Channel<i64>::new();
    let parent = (match done {{ captured_argument0 => match ready {{ captured_argument1 => match entered {{ captured_argument2 => spawn (|| {{ let mut local_channel0=captured_argument0; let mut local_channel1=captured_argument1; let mut local_channel2=captured_argument2; parent(&mut local_channel0, &mut local_channel1, &mut local_channel2) }})() }} }} }});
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
    let done = AtomicI64::new(0); let ready = AtomicI64::new(0); let mut group_body_1: fn(&mut TaskScope) = |scope: &mut TaskScope| {{
            for i in 0..12 {{ scope.add((match done {{ captured_done => match ready {{ captured_ready => match Channel<i64>::new() {{ captured_gate => spawn (||{{let mut local_done=captured_done;let mut local_ready=captured_ready;let mut local_gate=captured_gate;work(&mut local_done,&mut local_ready,&mut local_gate);}})() }} }} }})); }}
            while ready.load() < 12 {{ yield(); }}
            panic("body failed");
        }};
    match group(&mut group_body_1) {{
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
fn work(done: &mut AtomicI64) {
    defer done.add(1);
    defer match recover() { Some(info) => {}, None => {} }
    panic("handled by child");
}
fn main() {
    let done = AtomicI64::new(0); let mut group_body_1: fn(&mut TaskScope) = |scope: &mut TaskScope| { scope.add((match done { captured_argument0 => spawn (|| { let mut local_channel0=captured_argument0; work(&mut local_channel0) })() })); };
    match group(&mut group_body_1) {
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
fn bad(done: &mut AtomicI64) { defer done.add(1); panic("group child failed"); }
fn main() {
    let done = AtomicI64::new(0);
    let task = (match done { captured_argument0 => spawn (|| { let mut local_channel0=captured_argument0; bad(&mut local_channel0) })() }); let mut group_body_1: fn(&mut TaskScope) = |scope: &mut TaskScope| { scope.add(task); };
    match group(&mut group_body_1) {
        Ok(_) => println("scope finished", done.load()),
        Err(_) => panic("scope completion must not raise a child panic"),
    }
    for i in 0..2 {
        defer match recover() { Some(info) => println(info.message), None => {} }
        task.join_result();
        println("unreachable after failed join");
    } let mut group_body_2: fn(&mut TaskScope) = |scope: &mut TaskScope| {
        let child = scope.add((match done { captured_argument0 => spawn (|| { let mut local_channel0=captured_argument0; bad(&mut local_channel0) })() }));
        child.join();
        println("unreachable in callback");
    };
    match group(&mut group_body_2) {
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
fn add(total: &mut AtomicI64) { total.add(1); }
fn main() {
    let total = AtomicI64::new(0); let mut group_body_1: fn(&mut TaskScope) = |parent: &mut TaskScope| {
        let child = parent.child();
        for i in 0..12 { child.add((match total { captured_argument0 => spawn (|| { let mut local_channel0=captured_argument0; add(&mut local_channel0) })() })); } let mut group_body_2: fn(&mut TaskScope) = |inner: &mut TaskScope| { inner.add((match total { captured_argument0 => spawn (|| { let mut local_channel0=captured_argument0; add(&mut local_channel0) })() })); };
        group(&mut group_body_2);
    };
    group(&mut group_body_1);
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
fn main() { let mut group_body_1: fn(&mut TaskScope) = |scope: &mut TaskScope| {
        scope.finish().join();
        let late = scope.add(spawn work());
        match late.join_result() {
            Ok(done) => panic("late task was accepted"),
            Err(Cancelled) => println("late rejected"),
        }
    };
    group(&mut group_body_1);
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
fn work(text: String, done: &mut AtomicI64) {
    yield(); gc_collect();
    if text != "kept!" { panic("lost capture"); }
    done.add(1);
}
fn main() {
    let done = AtomicI64::new(0);
    for batch in 0..4 { let mut group_body_1: fn(&mut TaskScope) = |scope: &mut TaskScope| {
            for i in 0..24 { scope.add((match "kept" + "!" { captured_argument0 => match done { captured_argument1 => spawn (|| { let mut local_channel1=captured_argument1; work(captured_argument0, &mut local_channel1) })() } })); }
            gc_collect();
        };
        group(&mut group_body_1);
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
        "let mut callback: fn(&mut TaskScope) = body; group(&mut callback);",
        "helper();",
        "defer { let mut callback: fn(&mut TaskScope) = body; group(&mut callback); }",
        "let wait = group; let mut callback: fn(&mut TaskScope) = body; wait(&mut callback);",
        "let s = TaskScope::new(); s.finish().join();",
    ] {
        let source = format!(
            "import std::tasks::group;\nfn body(s: &mut TaskScope) {{}}\nfn helper() {{ let mut callback: fn(&mut TaskScope) = body; group(&mut callback); }}\nfn main() {{ let m = Mutex::new(0); lock m as value {{ {expression} }} }}"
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
    lock m as mut value { value = 1; } let mut group_body_1: fn(&mut TaskScope) = |s: &mut TaskScope| { lock m as mut value { value = value + 1; } };
    group(&mut group_body_1);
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
                "import std::tasks::group; fn borrow(x: &mut i64) {{ yield(); }} fn main() {{ let mut group_body_1: fn(&mut TaskScope) = |scope: &mut TaskScope| {{ {body} }};  group(&mut group_body_1); }}"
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
fn main() { let mut group_body_1: fn(&mut TaskScope) = |scope: &mut TaskScope| {
        let mut x = 0;
        let task = spawn borrow(&mut x);
        task.join();
        scope.add(task);
        println(x);
    };
    group(&mut group_body_1);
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
fn run(done: &mut AtomicI64) -> Result<i64, GroupError> {{
    let ready = AtomicI64::new(0); let mut group_body_1: fn(&mut TaskScope) = |scope: &mut TaskScope| {{
        scope.add((match done {{ captured_done => match ready {{ captured_ready => match Channel<i64>::new() {{ captured_gate => spawn (||{{let mut local_done=captured_done;let mut local_ready=captured_ready;let mut local_gate=captured_gate;work(&mut local_done,&mut local_ready,&mut local_gate);}})() }} }} }}));
        while ready.load() < 1 {{ yield(); }}
        scope.cancel();
    }};
    group(&mut group_body_1)?;
    return Ok(-1);
}}
fn main() {{
    let done = AtomicI64::new(0);
    match (match done {{ captured_argument0 => (|| {{ let mut local_channel0=captured_argument0; run(&mut local_channel0) }})() }}) {{ Ok(value) => panic("lost failure"), Err(GroupError::Cancelled) => println(done.load()), _ => panic("wrong failure"), }}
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
fn mark(count: &mut AtomicI64) { yield(); count.add(1); }
fn scalar(count: &mut AtomicI64) -> Result<void, i64> { return Ok((match count { captured_argument0 => (|| { let mut local_channel0=captured_argument0; mark(&mut local_channel0) })() })); }
fn heap(count: &mut AtomicI64) -> Result<void, Failure> { return Ok((match count { captured_argument0 => (|| { let mut local_channel0=captured_argument0; mark(&mut local_channel0) })() })); }
fn cfg(count: &mut AtomicI64, flag: bool) -> Result<void, Failure> {
    return Ok(if flag { (match count { captured_argument0 => (|| { let mut local_channel0=captured_argument0; mark(&mut local_channel0) })() }) } else { (match count { captured_argument0 => (|| { let mut local_channel0=captured_argument0; mark(&mut local_channel0) })() }) });
}
fn forward(value: Result<void, i64>) -> Result<void, Failure> {
    match value { Ok(done) => return Ok(done), Err(error) => return Err(Failure::Bad("bad")), }
}
fn main() {
    let count = AtomicI64::new(0);
    forward((match count { captured_argument0 => (|| { let mut local_channel0=captured_argument0; scalar(&mut local_channel0) })() })); (match count { captured_argument0 => (|| { let mut local_channel0=captured_argument0; heap(&mut local_channel0) })() }); (match count { captured_argument0 => match true { captured_argument1 => (|| { let mut local_channel0=captured_argument0; cfg(&mut local_channel0, captured_argument1) })() } }); (match count { captured_argument0 => match false { captured_argument1 => (|| { let mut local_channel0=captured_argument0; cfg(&mut local_channel0, captured_argument1) })() } });
    let optional: Option<void> = Some((match count { captured_argument0 => (|| { let mut local_channel0=captured_argument0; mark(&mut local_channel0) })() }));
    match optional { Some(unit) => { let again: Option<void> = Some(unit); }, None => panic("missing unit"), }
    let unit = UnitValue::Unit((match count { captured_argument0 => (|| { let mut local_channel0=captured_argument0; mark(&mut local_channel0) })() }));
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
            "let captured_done=done;let parent=spawn (||{let mut local_done=captured_done;let mut local_entered=entered;parent(&mut local_done,&mut local_entered);})(); let id = entered.recv(); while !test_task_parked(id) { yield(); } parent.cancel(); parent.join_result();"
        } else {
            "let mut local_done=done;let mut local_entered=entered;parent(&mut local_done,&mut local_entered);"
        };
        let expected = 8 * (13 + usize::from(mode == "cancel"));
        let (out, ok) = compile_and_run_with_virtual_time(
            &format!(
                r#"
import std::tasks::group;
import std::time;
fn work(done: &mut AtomicI64) {{ yield(); done.add(1); }}
fn parent(done: &mut AtomicI64, entered: &mut Channel<i64>) {{ let mut group_body_1: fn(&mut TaskScope) = |scope: &mut TaskScope| {{
        for i in 0..12 {{ scope.add((match done {{ captured_argument0 => spawn (|| {{ let mut local_channel0=captured_argument0; work(&mut local_channel0) }})() }})); }}
        {action}
    }};
    group(&mut group_body_1);
}}
fn batch(done: &mut AtomicI64) {{
    let entered = Channel<i64>::new();
    {batch}
}}
fn main() {{
    let done = AtomicI64::new(0);
    for i in 0..8 {{ (match done {{ captured_argument0 => (|| {{ let mut local_channel0=captured_argument0; batch(&mut local_channel0) }})() }}); }}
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
