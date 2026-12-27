use super::support::*;
use std::time::Duration;

#[test]
fn shared_sync_cancellation_nested_gc_captures_and_call_edges() {
    for workers in ["1", "4"] {
        for budget in ["1", "32"] {
            let (out, ok) = compile_and_run_with_runtime_env(
                include_str!("../../tests/regressions/shared_cancellation_cleanup.wi"),
                &[
                    ("WILLOW_WORKERS", workers),
                    ("WILLOW_TASK_BUDGET", budget),
                    ("WILLOW_GC_STRESS", "alloc,scheduler"),
                ],
                Duration::from_secs(20),
            );
            assert!(ok, "workers={workers} budget={budget}: {out}");
            assert_eq!(out, "shared cleanup\nouter cleanup\nasync cleanup\ndone\n");
        }
    }
}

#[test]
fn native_sync_stack_recursive_helpers_return_exact_results() {
    let (out, ok) = compile_and_run_with_runtime_env(
        r#"
fn fib(n: i64) -> i64 {
    if n <= 1 { return n; }
    return fib(n - 1) + fib(n - 2);
}
fn main() { println(fib(15)); }
"#,
        &[("WILLOW_TASK_BUDGET", "3")],
        Duration::from_secs(20),
    );
    assert!(ok, "{out}");
    assert_eq!(out, "610\n");
}

#[test]
fn native_sync_stack_more_busy_helpers_than_workers_do_not_starve_timers() {
    let (out, ok) = compile_and_run_with_runtime_env(
        r#"
fn busy() { while true {} }
fn worker(started: AtomicI64) { started.add(1); busy(); }
fn main() {
    let started = AtomicI64::new(0);
    let a = spawn worker(started); let b = spawn worker(started); let c = spawn worker(started);
    let d = spawn worker(started); let e = spawn worker(started); let f = spawn worker(started);
    while started.load() < 6 { yield(); }
    sleep(20);
    println(42);
    a.cancel(); b.cancel(); c.cancel(); d.cancel(); e.cancel(); f.cancel();
    a.join_result(); b.join_result(); c.join_result(); d.join_result(); e.join_result(); f.join_result();
}
"#,
        &[("WILLOW_WORKERS", "5"), ("WILLOW_TASK_BUDGET", "3")],
        Duration::from_secs(20),
    );
    assert!(ok, "{out}");
    assert_eq!(out, "42\n");
}

#[test]
fn native_sync_stack_cancellation_runs_sync_and_async_defers_once() {
    let (out, ok) = compile_and_run_with_runtime_env(
        r#"
fn helper(ready: AtomicBool) {
    defer { println(1); }
    ready.store(true); while true {}
}
fn worker(ready: AtomicBool) { defer { println(2); } helper(ready); }
fn main() {
    let ready = AtomicBool::new(false);
    let task = spawn worker(ready);
    while !ready.load() { yield(); }
    task.cancel();
    let _ = task.join_result();
    println(3);
}
"#,
        &[("WILLOW_TASK_BUDGET", "3")],
        Duration::from_secs(20),
    );
    assert!(ok, "{out}");
    assert_eq!(out, "1\n2\n3\n");
}

#[test]
fn native_sync_stack_recursive_string_roots_survive_gc_stress() {
    let (out, ok) = compile_and_run_with_runtime_env(
        r#"
fn recurse(n: i64) -> i64 {
    let text = "alive" + "!";
    if n == 0 { if text == "alive!" { return 6; } return 0; }
    let result = recurse(n - 1);
    if text == "alive!" { return result + 6; }
    return 0;
}
fn main() { println(recurse(50)); }
"#,
        &[
            ("WILLOW_TASK_BUDGET", "3"),
            ("WILLOW_GC_STRESS", "alloc,scheduler"),
        ],
        Duration::from_secs(20),
    );
    assert!(ok, "{out}");
    assert_eq!(out, "306\n");
}

#[test]
fn native_sync_stack_panic_in_cancellation_defer_is_fatal() {
    let (out, ok, timed_out) = compile_and_run_with_env_timeout(
        r#"
fn helper(ready: AtomicBool) { defer { panic("cancel-cleanup-panic"); } ready.store(true); while true {} }
fn worker(ready: AtomicBool) { helper(ready); }
fn main() {
    let ready = AtomicBool::new(false); let task = spawn worker(ready); while !ready.load() { yield(); } task.cancel(); let _ = task.join_result();
}
"#,
        &[("WILLOW_TASK_BUDGET", "3")],
        Duration::from_secs(20),
    );
    assert!(!ok);
    assert!(!timed_out, "{out}");
    assert!(out.contains("cancel-cleanup-panic"), "{out}");
}

#[test]
fn native_sync_stack_recover_in_defer_does_not_revoke_cancellation() {
    let (out, ok) = compile_and_run_with_runtime_env(
        r#"
fn cleanup() {
    defer match recover() {
        Some(info) => println(info.message),
        None => println("missing panic")
    }
    panic("recovered-cleanup");
}
fn helper(ready: AtomicBool) { defer { cleanup(); } ready.store(true); while true {} }
fn worker(ready: AtomicBool) { helper(ready); println("must not resume"); }
fn main() {
    let ready = AtomicBool::new(false); let task = spawn worker(ready); while !ready.load() { yield(); } task.cancel(); let _ = task.join_result(); println(9);
}
"#,
        &[("WILLOW_TASK_BUDGET", "3")],
        Duration::from_secs(20),
    );
    assert!(ok, "{out}");
    assert_eq!(out, "recovered-cleanup\n9\n");
}

#[test]
fn native_sync_stack_imported_typed_method_with_loop_is_supported() {
    let (out, ok) = compile_temp_project_and_run(
        &[
            (
                "worker.wi",
                r#"
pub class Work {
    pub init(self) {}
    pub fn heavy(self, n: i64) -> i64 {
        let mut i = 0;
        while i < n { i = i + 1; }
        return i;
    }
}
"#,
            ),
            (
                "main.wi",
                r#"
import worker::Work;
fn run(work: Work) -> i64 { return work.heavy(100); }
fn main() { let work = new Work(); println(run(work)); }
"#,
            ),
        ],
        "main.wi",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "100\n");
}

#[test]
fn native_sync_stack_cancellation_inside_normal_defer_preserves_outer_cleanup() {
    let (out, ok) = compile_and_run_with_runtime_env(
        r#"
fn lengthy_cleanup(ready: AtomicBool) {
    println("cleanup-start");
    ready.store(true);
    while true {}
    println("must not finish cleanup");
}
fn normal_return(ready: AtomicBool) { defer { lengthy_cleanup(ready); } }
fn worker(ready: AtomicBool) {
    defer match recover() {
        Some(info) => println(info.message),
        None => println("no panic")
    }
    normal_return(ready);
    println("must not resume");
}
fn main() {
    let ready = AtomicBool::new(false); let task = spawn worker(ready); while !ready.load() { yield(); } task.cancel(); let _ = task.join_result(); println(9);
}
"#,
        &[("WILLOW_TASK_BUDGET", "1")],
        Duration::from_secs(20),
    );
    assert!(ok, "{out}");
    assert_eq!(out, "cleanup-start\nno panic\n9\n");
}

#[test]
fn prepared_method_frame_survives_await_and_ternary_argument_panic() {
    let (out, ok, timed_out) = compile_and_run_with_env_timeout(
        r#"
class Sink { pub init(self) {} pub fn consume(self, value: i64) -> i64 { return value; } }
fn number() -> i64 { yield(); return 1; }
fn explode() -> i64 { panic("prepared-argument"); return 0; }
fn main() {
    let sink = new Sink();
    println(sink.consume((number()) == 1 ? explode() : 0));
}
"#,
        &[("WILLOW_TASK_BUDGET", "1")],
        Duration::from_secs(20),
    );
    assert!(!ok, "{out}");
    assert!(!timed_out, "{out}");
    assert!(out.contains("runtime panic: prepared-argument"), "{out}");
    assert!(out.contains("0: explode at "), "{out}");
    // `consume` has not started while its argument is evaluated: the
    // prepared frame stays balanced across suspension but is not shown.
    assert!(out.contains(":7:44"), "{out}");
    assert!(out.contains("1: main at "), "{out}");
    assert!(!out.contains(": consume"), "{out}");
}

#[test]
fn prepared_method_frame_does_not_leak_from_suspended_task() {
    let (out, ok, timed_out) = compile_and_run_with_env_timeout(
        r#"
class Sink { pub init(self) {} pub fn waiting_method(self, value: i64) -> i64 { return value; } }
fn slow(ready: AtomicBool) -> i64 { ready.store(true); let gate = Channel<i64>::new(); gate.recv(); return 1; }
fn parked(ready: AtomicBool) { let sink = new Sink(); println(sink.waiting_method(slow(ready))); }
fn unrelated_failure() { panic("separate-task"); }
fn main() { let ready = AtomicBool::new(false); let _task = spawn parked(ready); while !ready.load() { yield(); } unrelated_failure(); }
"#,
        &[("WILLOW_WORKERS", "1"), ("WILLOW_TASK_BUDGET", "1")],
        Duration::from_secs(20),
    );
    assert!(!ok, "{out}");
    assert!(!timed_out, "{out}");
    assert!(out.contains("runtime panic: separate-task"), "{out}");
    assert!(out.contains(": unrelated_failure"), "{out}");
    assert!(!out.contains(": waiting_method"), "{out}");
}

#[test]
fn native_sync_stack_scalar_recursion_remains_cancellable() {
    let (out, ok) = compile_and_run_with_runtime_env(
        r#"
fn fib(n: i64) -> i64 {
    if n < 2 { return n; }
    return fib(n - 1) + fib(n - 2);
}
fn run(ready: &mut Channel<i64>) {
    defer { println("sync cleanup"); }
    ready.send(1);
    println(fib(40));
}
fn worker(ready: &mut Channel<i64>) { defer { println("async cleanup"); } run(&mut ready); }
fn main() {
    let ready = Channel<i64>::new();
    let task = spawn (|| { let mut local_channel0 = ready; worker(&mut local_channel0) })();
    ready.recv();
    task.cancel();
    task.join_result();
    println("done");
}
"#,
        &[("WILLOW_WORKERS", "1"), ("WILLOW_TASK_BUDGET", "3")],
        Duration::from_secs(20),
    );
    assert!(ok, "{out}");
    assert_eq!(out, "sync cleanup\nasync cleanup\ndone\n");
}

#[test]
fn native_sync_stack_boundary_value_shapes() {
    // Distinct boundary transports: scalar, float, string, closure, indirect
    // function, class receiver, interface receiver, reference, sequential calls,
    // and a call after a cooperative suspension.
    for (source, expected) in [
        (
            "fn plus(x: i64) -> i64 { return x + 1; } fn main() { println(plus(41)); }",
            "42\n",
        ),
        (
            "fn plus(x: f64) -> f64 { return x + 0.5; } fn main() { println(plus(1.5)); }",
            "2.0\n",
        ),
        (
            "fn suffix(x: String) -> String { return x + \"!\"; } fn main() { println(suffix(\"hello\")); }",
            "hello!\n",
        ),
        (
            "fn capture(base: i64) -> i64 { let add = |x: i64| base + x; return add(2); } fn main() { println(capture(40)); }",
            "42\n",
        ),
        (
            "fn add(x: i64) -> i64 { return x + 1; } fn invoke() -> i64 { let callback: fn(i64) -> i64 = add; return callback(41); } fn main() { println(invoke()); }",
            "42\n",
        ),
        (
            "class Box { pub value: i64; pub fn get(self) -> i64 { return self.value; } } fn main() { let b = new Box(42); println(b.get()); }",
            "42\n",
        ),
        (
            "interface Value { fn get(self) -> i64; } class Box implements Value { pub value: i64; pub fn get(self) -> i64 { return self.value; } } fn invoke() -> i64 { let b: Value = new Box(42); return b.get(); } fn main() { println(invoke()); }",
            "42\n",
        ),
        (
            "fn update(x: &mut i64) { x = x + 1; } fn main() { let mut x = 41; update(&mut x); println(x); }",
            "42\n",
        ),
        (
            "fn add(x: i64) -> i64 { return x + 1; } fn main() { let a = add(40); println(add(a)); }",
            "42\n",
        ),
        (
            "fn add(x: i64) -> i64 { return x + 1; } fn main() { let x = 41; sleep(1); println(add(x)); }",
            "42\n",
        ),
    ] {
        let (out, ok) = compile_and_run_with_runtime_env(
            source,
            &[("WILLOW_TASK_BUDGET", "1"), ("WILLOW_GC_STRESS", "alloc")],
            Duration::from_secs(20),
        );
        assert!(ok, "{source}: {out}");
        assert_eq!(out, expected, "{source}");
    }
}

#[test]
fn native_sync_stack_async_normal_defer_is_cancellable() {
    let (out, ok) = compile_and_run_with_runtime_env(
        r#"
fn busy() { while true {} }
fn worker(ready: AtomicBool) {
    defer { println("outer cleanup"); }
    defer { println("cleanup start"); ready.store(true); busy(); println("must not resume"); }
}
fn main() {
    let ready = AtomicBool::new(false); let task = spawn worker(ready); while !ready.load() { yield(); } task.cancel(); let _ = task.join_result(); println(9);
}
"#,
        &[("WILLOW_TASK_BUDGET", "1")],
        Duration::from_secs(20),
    );
    assert!(ok, "{out}");
    assert_eq!(out, "cleanup start\nouter cleanup\n9\n");
}

#[test]
fn native_sync_stack_async_defer_captures_and_recovery() {
    for (source, expected) in [
        (
            r#"
fn add(value: i64) -> i64 { return value + 1; }
fn main() {
    let mut value = 40;
    defer { println(value); }
    defer { value = add(value); }
    yield();
}
"#,
            "41\n",
        ),
        (
            r#"
fn explode() { panic("cleanup failure"); }
fn main() {
    defer match recover() { Some(info) => println(info.message), None => println("missing") }
    defer { explode(); }
}
"#,
            "cleanup failure\n",
        ),
        (
            r#"
fn add(value: i64) -> i64 { return value + 1; }
fn main() {
    defer { defer { println(add(40)); } println(add(41)); }
}
"#,
            "42\n41\n",
        ),
    ] {
        let (out, ok) = compile_and_run_with_runtime_env(
            source,
            &[("WILLOW_TASK_BUDGET", "1")],
            Duration::from_secs(20),
        );
        assert!(ok, "{out}");
        assert_eq!(out, expected);
    }
}

#[test]
fn native_sync_stack_panic_survives_suspended_cleanup() {
    let (out, ok) = compile_and_run_with_runtime_env(
        r#"
fn explode() -> i64 {
    defer { let mut n = 0; while n < 100 { n = n + 1; } }
    panic("suspended panic"); return 7;
}
fn main() {
    defer match recover() { Some(info) => println(info.message), None => println("missing") }
    println(explode());
    println("must not resume");
}
"#,
        &[("WILLOW_TASK_BUDGET", "1")],
        Duration::from_secs(20),
    );
    assert!(ok, "{out}");
    assert_eq!(out, "suspended panic\n");
}

#[test]
fn native_sync_stack_option_callback_is_cancellable() {
    let (out, ok) = compile_and_run_with_runtime_env(
        r#"
fn busy(n: i64, ready: AtomicBool) -> i64 { ready.store(true); while true {} return n; }
fn worker(ready: AtomicBool) { let value: Option<i64> = Some(1); value.map(|n| busy(n, ready)); }
fn main() {
    let ready = AtomicBool::new(false); let task = spawn worker(ready); while !ready.load() { yield(); } task.cancel(); let _ = task.join_result(); println(42);
}
"#,
        &[("WILLOW_TASK_BUDGET", "1")],
        Duration::from_secs(20),
    );
    assert!(ok, "{out}");
    assert_eq!(out, "42\n");
}

#[test]
fn native_sync_stack_error_conversion_is_cancellable() {
    let (out, ok) = compile_and_run_with_runtime_env(
        r#"
class Converted { pub code: i64; }
class Original implements Into<Converted> {
    pub code: i64;
    pub ready: AtomicBool;
    pub fn into(self) -> Converted { self.ready.store(true); while true {} return new Converted(self.code); }
}
fn worker(ready: AtomicBool) -> Result<i64, Converted> {
    let value: Result<i64, Original> = Err(new Original(7, ready));
    let number = value?;
    return Ok(number);
}
fn main() {
    let ready = AtomicBool::new(false); let task = spawn worker(ready); while !ready.load() { yield(); } task.cancel(); let _ = task.join_result(); println(42);
}
"#,
        &[("WILLOW_TASK_BUDGET", "1")],
        Duration::from_secs(20),
    );
    assert!(ok, "{out}");
    assert_eq!(out, "42\n");
}

#[test]
fn native_sync_stack_async_cleanup_loop_is_cancellable() {
    let (out, ok) = compile_and_run_with_runtime_env(
        r#"
fn worker(ready: AtomicBool) {
    defer { println("outer cleanup"); }
    defer { println("cleanup start"); ready.store(true); while true {} }
}
fn main() {
    let ready = AtomicBool::new(false); let task = spawn worker(ready); while !ready.load() { yield(); } task.cancel(); let _ = task.join_result(); println(42);
}
"#,
        &[("WILLOW_TASK_BUDGET", "1")],
        Duration::from_secs(20),
    );
    assert!(ok, "{out}");
    assert_eq!(out, "cleanup start\nouter cleanup\n42\n");
}

#[test]
fn task_sync_preemption_one_ms_sleeper_example() {
    // Separate budget-driven and time-driven cases. A large budget cannot
    // realistically expire during this timeout, so that case proves the clock.
    for (budget, quantum) in [
        ("1", "100000"),
        ("3", "100000"),
        ("1024", "10"),
        ("1000000000000", "1"),
    ] {
        let (out, ok) = compile_and_run_with_runtime_env(
            include_str!("../../example/task_sync_preemption.wi"),
            &[
                ("WILLOW_WORKERS", "1"),
                ("WILLOW_TASK_BUDGET", budget),
                ("WILLOW_TIME_QUANTUM_MS", quantum),
            ],
            Duration::from_secs(20),
        );
        assert!(ok, "budget={budget} quantum={quantum}: {out}");
        assert_eq!(out, "42\n");
    }
}

#[test]
fn task_sync_preemption_control_flow_and_recursive_scc() {
    for (name, helper) in [
        (
            "continue",
            "fn busy(done: AtomicBool, started: AtomicBool) { started.store(true); while true { if done.load() { break; } continue; } }",
        ),
        (
            "nested loops",
            "fn busy(done: AtomicBool, started: AtomicBool) { started.store(true); while !done.load() { for i in 0..100 { if done.load() { return; } } } }",
        ),
        (
            "self recursion",
            "fn recurse(done: AtomicBool, n: i64) -> i64 { if done.load() || n < 2 { return n; } return recurse(done, n-1) + recurse(done, n-2); } fn busy(done: AtomicBool, started: AtomicBool) { started.store(true); recurse(done, 45); }",
        ),
        (
            "mutual recursion",
            "fn left(done: AtomicBool, n: i64) -> i64 { if done.load() || n < 2 { return n; } return right(done, n-1) + right(done, n-2); } fn right(done: AtomicBool, n: i64) -> i64 { if done.load() || n < 2 { return n; } return left(done, n-1) + left(done, n-2); } fn busy(done: AtomicBool, started: AtomicBool) { started.store(true); left(done, 45); }",
        ),
    ] {
        let source = format!(
            r#"{helper}
fn start(done: AtomicBool, started: AtomicBool) {{ busy(done, started); }}
fn worker(done: AtomicBool, started: AtomicBool) {{ start(done, started); }}
fn main() {{
    let done = AtomicBool::new(false); let started = AtomicBool::new(false);
    let task = spawn worker(done, started);
    while !started.load() {{ yield(); }}
    done.store(true); task.join(); println(42);
}}
"#
        );
        let (out, ok) = compile_and_run_with_runtime_env(
            &source,
            &[("WILLOW_WORKERS", "1"), ("WILLOW_TASK_BUDGET", "64")],
            Duration::from_secs(20),
        );
        assert!(ok, "{name}: {out}");
        assert_eq!(out, "42\n", "{name}");
    }
}

#[test]
fn unwind_reason_sync_cancel_example_lifo_lock_and_scope() {
    let project = TestProject::new(
        "unwind_reason_cancel",
        &[("main.wi", include_str!("../../example/task_sync_cancel.wi"))],
    );
    for release in [false, true] {
        let args = if release { vec!["--release"] } else { vec![] };
        let compiled = project.compile_with_args("main.wi", &args);
        assert!(
            compiled.status.success(),
            "{}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        for workers in ["1", "4"] {
            let out = project.run_with_env_timeout(
                &[
                    ("WILLOW_WORKERS", workers),
                    ("WILLOW_TASK_BUDGET", "1"),
                    ("WILLOW_GC_STRESS", "alloc,scheduler"),
                ],
                Duration::from_secs(30),
            );
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                "sync inner\nsync outer\nlock defer\nasync outer\n42\n"
            );
        }
    }
}
