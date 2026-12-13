use super::support::*;
use std::time::Duration;

fn run(source: &str, env: &[(&str, &str)], expected: &str) {
    let (out, ok, timeout) = compile_and_run_with_env_timeout(source, env, Duration::from_secs(60));
    assert!(ok && !timeout, "{out}");
    assert_eq!(out, expected);
}

#[test]
fn completed_results_example_single_multi_worker_and_gc() {
    for workers in ["1", "5"] {
        run(
            include_str!("../../example/completed_task_results.wi"),
            &[("WILLOW_WORKERS", workers), ("WILLOW_GC_STRESS", "alloc")],
            "125250\n2\n1\n",
        );
    }
}

#[test]
fn completed_results_empty_completed_duplicate_alias_dynamic_and_repeat_join() {
    run(
        r#"
import std::tasks::Results;
fn work(n: i64) -> i64 { return n; }
fn main() {
    Results<i64>::group(|set: Results<i64>| {
        if set.next().is_some() { panic("empty collection"); }
        let task = spawn work(7); println(task.join());
        if !set.add(task) || set.add(task) { panic("duplicate membership"); }
        let alias = set;
        match alias.next() { Some(Ok(n)) => println(n), _ => panic("missing result"), }
        if set.next().is_some() || alias.next().is_some() { panic("double result"); }
        println(task.join());
        set.add(spawn work(8));
        match set.next() { Some(Ok(n)) => println(n), _ => panic("missing dynamic result"), }
    });
}
"#,
        &[("WILLOW_WORKERS", "5")],
        "7\n7\n7\n8\n",
    );
}

#[test]
fn completed_results_application_failure_cancel_and_success_are_distinct() {
    run(
        r#"
import std::tasks::{Results, GroupError};
fn value(n: i64) -> Result<i64, String> { if n < 0 { return Err("failed"); } return Ok(n); }
fn blocked(ready: Channel<i64>) -> Result<i64, String> {
    ready.send(1); let gate = Channel<i64>::new(); gate.recv(); return Ok(0);
}
fn main() {
    let ready = Channel<i64>::new();
    match Results<Result<i64, String>>::group(|set: Results<Result<i64, String>>| {
        let task = spawn blocked(ready); set.add(task); ready.recv(); task.cancel();
        set.add(spawn value(-1)); set.add(spawn value(42));
        let mut success = 0; let mut failed = 0; let mut cancelled = 0;
        while let Some(result) = set.next() {
            match result {
                Ok(Ok(n)) => { success = success + n; },
                Ok(Err(message)) => { if message != "failed" { panic("lost error"); } failed = failed + 1; },
                Err(Cancelled) => { cancelled = cancelled + 1; },
            }
        }
        println(success); println(failed); println(cancelled);
    }) { Err(GroupError::Cancelled) => println("drained"), _ => panic("lost cancellation"), }
}
"#,
        &[("WILLOW_WORKERS", "5"), ("WILLOW_GC_STRESS", "alloc")],
        "42\n1\n1\ndrained\n",
    );
}

#[test]
fn completed_results_early_return_failure_and_body_panic_drain() {
    for action in ["return;", "panic(\"body failed\");"] {
        run(
            &format!(
                r#"
import std::tasks::Results;
fn worker(done: AtomicI64, ready: Channel<i64>, gate: Channel<i64>) -> i64 {{
    defer done.add(1); ready.send(1); gate.recv(); return 1;
}}
fn main() {{
    let done = AtomicI64::new(0); let ready = Channel<i64>::new(); let gate = Channel<i64>::new();
    Results<i64>::group(|set: Results<i64>| {{
        for i in 0..12 {{ set.add(spawn worker(done, ready, gate)); }}
        for i in 0..12 {{ ready.recv(); }}
        for i in 0..12 {{ gate.send(1); }}
        {action}
    }});
    println(done.load());
}}
"#
            ),
            &[("WILLOW_WORKERS", "5")],
            "12\n",
        );
    }
}

#[test]
fn completed_results_waiter_cancellation_drains_child_defers_and_pending_next() {
    let (out, ok) = compile_and_run_with_test_sync(
        r#"
import std::tasks::Results;
fn child(done: AtomicI64, ready: Channel<i64>) -> i64 {
    defer done.add(1); ready.send(1); let gate = Channel<i64>::new(); gate.recv(); return 1;
}
fn parent(done: AtomicI64, entered: Channel<i64>) {
    let ready = Channel<i64>::new();
    Results<i64>::group(|set: Results<i64>| {
        for i in 0..12 { set.add(spawn child(done, ready)); }
        for i in 0..12 { ready.recv(); }
        entered.send(test_current_task());
        set.next();
    });
}
fn main() {
    let done = AtomicI64::new(0); let entered = Channel<i64>::new();
    let task = spawn parent(done, entered); let id = entered.recv();
    while !test_task_parked(id) { yield(); }
    task.cancel();
    match task.join_result() { Err(Cancelled) => println(done.load()), _ => panic("lost cancellation"), }
}
"#,
        &[("WILLOW_WORKERS", "5"), ("WILLOW_GC_STRESS", "alloc")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "12\n");
}

#[test]
fn completed_results_gc_heap_values_survive_queued_and_collected_lifetimes() {
    run(
        r#"
import std::tasks::Results;
import std::collections::Array;
class Value { pub text: String; }
fn make(i: i64) -> Value { return new Value("kept" + i.to_string()); }
fn main() {
    let values: Array<Value> = [];
    Results<Value>::group(|set: Results<Value>| {
        for i in 0..64 { let task = spawn make(i); task.join(); set.add(task); }
        gc_collect();
        while let Some(result) = set.next() {
            match result { Ok(value) => values.push(value), _ => panic("lost value"), }
            gc_collect();
        }
    });
    gc_collect();
    let mut total = 0;
    for value in values { if !value.text.starts_with("kept") { panic("lost root"); } total = total + 1; }
    println(total);
}
"#,
        &[("WILLOW_WORKERS", "5"), ("WILLOW_GC_STRESS", "alloc")],
        "64\n",
    );
}

#[test]
fn completed_results_wait_effect_direct_helper_defer_and_implicit_drain() {
    for body in [
        "set.next();",
        "helper(set);",
        "defer { set.next(); }",
        "Results<i64>::group(|inner: Results<i64>| {});",
    ] {
        let (ok, err) = compile_with_compiler_env(
            &format!(
                r#"
import std::tasks::Results;
fn helper(set: Results<i64>) {{ set.next(); }}
fn main() {{
    let mutex = Mutex::new(0);
    Results<i64>::group(|set: Results<i64>| {{ lock mutex as value {{ {body} }} }});
}}
"#
            ),
            &[],
        );
        assert!(
            !ok && err.contains("E2604") && err.contains("-->"),
            "{body}: {err}"
        );
        assert!(err.contains("Task.join"), "missing wait witness: {err}");
    }
}

#[test]
fn completed_results_type_constructor_and_send_safety_rejections() {
    for source in [
        "fn main() { let set = new Results<i64>(TaskScope::new()); }",
        "fn string() -> String { return \"x\"; } fn main() { Results<i64>::group(|set: Results<i64>| { set.add(spawn string()); }); }",
        "fn consume(set: Results<i64>) { set.next(); } fn main() { Results<i64>::group(|set: Results<i64>| { let task = spawn consume(set); task.join(); }); }",
        "fn consume(set: Results<i64>) { set.next(); } fn main() { Results<i64>::group(|set: Results<i64>| { let task = spawn consume(set); set.next(); task.join(); }); }",
        "fn consume(set: Results<i64>) { set.next(); } fn main() { Results<i64>::group(|set: Results<i64>| { spawn consume(set); }); }",
        "fn borrowed(x: &mut i64) -> i64 { yield(); return x; } fn main() { Results<i64>::group(|set: Results<i64>| { let mut x = 1; set.add(spawn borrowed(&mut x)); }); }",
        "fn main() { let scope = TaskScope::new(); scope.track(1); }",
    ] {
        let (ok, err) =
            compile_with_compiler_env(&format!("import std::tasks::Results; {source}"), &[]);
        assert!(
            !ok && err.contains("error["),
            "accepted unsafe source: {source}: {err}"
        );
    }
}

#[test]
fn completed_results_escaped_collection_is_closed_and_late_task_is_drained() {
    run(
        r#"
import std::tasks::Results;
import std::collections::Array;
fn work(ready: Channel<i64>, done: AtomicI64) -> i64 {
    defer done.add(1); ready.send(1); let gate = Channel<i64>::new(); gate.recv(); return 1;
}
fn main() {
    let escaped: Array<Results<i64>> = [];
    Results<i64>::group(|set: Results<i64>| { escaped.push(set); });
    let set = escaped[0];
    if set.next().is_some() { panic("closed collection returned a value"); }
    let ready = Channel<i64>::new(); let done = AtomicI64::new(0);
    let task = spawn work(ready, done); ready.recv();
    if set.add(task) { panic("closed collection accepted a task"); }
    println(done.load());
}
"#,
        &[("WILLOW_WORKERS", "5")],
        "1\n",
    );
}

#[test]
fn completed_results_child_panic_is_raised_by_next_and_recovered_by_group() {
    let source = r#"
import std::tasks::{Results, GroupError};
fn bad() -> i64 { panic("result child failed"); }
fn main() {
    match Results<i64>::group(|set: Results<i64>| { set.add(spawn bad()); }) {
        Ok(_) => println("uncollected child finished"),
        Err(_) => panic("scope completion must not raise a child panic"),
    }
    match Results<i64>::group(|set: Results<i64>| {
        set.add(spawn bad());
        set.next();
        println("unreachable after failed next");
    }) {
        Err(GroupError::Panicked(info)) => println(info.message),
        _ => panic("next must raise the child panic at the group boundary"),
    }
    match Results<i64>::group(|set: Results<i64>| {
        set.add(spawn bad());
        if true {
            defer match recover() { Some(info) => println(info.message), None => {} }
            set.next();
            println("unreachable before recovery");
        }
        println(set.next().is_none());
    }) {
        Ok(_) => println("recovered callback completed"),
        Err(_) => panic("a recovered panic must not fail the group"),
    }
}
"#;
    for workers in ["1", "5"] {
        run(
            source,
            &[("WILLOW_WORKERS", workers)],
            "uncollected child finished\nresult child failed\nresult child failed\ntrue\nrecovered callback completed\n",
        );
    }
}

#[test]
fn completed_results_private_generic_factory_preserves_visibility() {
    let provider = r#"
pub class Box<T> {
    value: T;
    init(self, value: T) { self.value = value; }
    pub static fn make(value: T) -> Box<T> { return new Box(value); }
    pub fn get(self) -> T { return self.value; }
}
"#;
    let (out, ok) = compile_temp_project_and_run(
        &[
            ("src/box.wi", provider),
            (
                "src/main.wi",
                r#"
import box::Box; fn main() { println(Box<i64>::make(42).get()); }
"#,
            ),
        ],
        "src/main.wi",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "42\n");
    let err = compile_temp_project_error_stderr(
        &[
            ("src/box.wi", provider),
            (
                "src/main.wi",
                r#"
import box::Box; fn main() { let value = new Box<i64>(42); }
"#,
            ),
        ],
        "src/main.wi",
    );
    assert!(err.contains("E0402"), "{err}");
}

#[test]
fn completed_results_release_frames_after_success_panic_and_waiter_cancel() {
    for mode in ["success", "panic", "cancel"] {
        let action = match mode {
            "success" => "while set.next().is_some() {}",
            "panic" => "panic(\"body failed\");",
            _ => "entered.send(test_current_task()); set.next();",
        };
        let wait = if mode == "cancel" {
            "gate.recv();"
        } else {
            "yield();"
        };
        let call = if mode == "cancel" {
            "let parent = spawn parent(entered); let id = entered.recv(); while !test_task_parked(id) { yield(); } parent.cancel(); parent.join_result();"
        } else {
            "parent(entered);"
        };
        let (out, ok) = compile_and_run_with_virtual_time(
            &format!(
                r#"
import std::tasks::Results;
import std::time;
fn child(gate: Channel<i64>) -> String {{ {wait} return "value" + "!"; }}
fn parent(entered: Channel<i64>) {{
    let gate = Channel<i64>::new();
    Results<String>::group(|set: Results<String>| {{
        for i in 0..12 {{ set.add(spawn child(gate)); }}
        {action}
    }});
}}
fn batch() {{ let entered = Channel<i64>::new(); {call} }}
fn main() {{
    for i in 0..8 {{ batch(); }}
    let target = test_frames_created() - 1;
    let deadline = time::now_ns() + 30000000000;
    while test_frames_reclaimed() < target {{
        if time::now_ns() >= deadline {{ panic("retained result frame"); }}
        yield(); gc_collect();
    }}
    gc_task_frame_diagnostics();
}}
"#
            ),
            &[("WILLOW_WORKERS", "5")],
        );
        assert!(ok && out.contains("task_frames_rooted: 1"), "{mode}: {out}");
    }
}

#[test]
fn completed_results_success_cancel_race_observes_one_terminal_result_per_task() {
    run(
        r#"
import std::tasks::Results;
fn work(gate: Channel<i64>, ready: Channel<i64>, done: AtomicI64) -> i64 {
    defer done.add(1); ready.send(1); gate.recv(); return 1;
}
fn main() {
    let done = AtomicI64::new(0);
    for batch in 0..16 {
        let token = CancellationToken::new();
        let ready = Channel<i64>::new(); let gate = Channel<i64>::new();
        Results<i64>::group(|set: Results<i64>| {
            for i in 0..16 { set.add(token.attach(spawn work(gate, ready, done))); }
            for i in 0..16 { ready.recv(); }
            for i in 0..16 { gate.send(1); }
            token.cancel();
            let mut count = 0;
            while let Some(result) = set.next() {
                match result { Ok(n) => { if n != 1 { panic("wrong value"); } }, Err(Cancelled) => {}, }
                count = count + 1;
            }
            if count != 16 { panic("lost or duplicate result"); }
        });
    }
    println(done.load());
}
"#,
        &[("WILLOW_WORKERS", "5"), ("WILLOW_GC_STRESS", "alloc")],
        "256\n",
    );
}

#[test]
fn completed_results_wait_rejection_and_cancelled_wait_registration_can_be_reused() {
    let (out, ok) = compile_and_run_with_test_sync(
        r#"
fn work(gate: Channel<i64>) -> i64 { gate.recv(); return 5; }
fn main() {
    let scope = TaskScope::new(); let gate = Channel<i64>::new();
    let task = spawn work(gate); println(scope.track(task));
    test_observe_next_task();
    let first = scope.next_index();
    // The first native poll publishes its waiter before parking. The protocol
    // hook observes the scheduler state instead of assuming any delay.
    let id = test_observed_task();
    while !test_task_parked(id) { yield(); }
    println(scope.next_index().join());
    first.cancel(); first.join_result();
    gate.send(1);
    println(scope.next_index().join());
    println(scope.next_index().join());
    scope.finish().join(); println(task.join());
}
"#,
        &[("WILLOW_WORKERS", "5")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "0\n-2\n0\n-1\n5\n");
}
