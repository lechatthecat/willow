#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

//! Execution perspectives for inferred suspension and explicit task publication.
#[allow(
    dead_code,
    reason = "Reuse the integration process harness for this focused target"
)]
#[path = "integration/support.rs"]
mod support;

macro_rules! runs {
    ($name:ident, $source:expr, $expected:expr) => {
        #[test]
        fn $name() {
            let (out, ok) = support::compile_and_run_with_env($source, &[("RUST_BACKTRACE", "1")]);
            assert!(ok, "{out}");
            assert_eq!(out, $expected);
        }
    };
}

runs!(
    ordinary_and_spawned_nested_waits,
    include_str!("../example/continuation_calls.wi"),
    "12\n42\n"
);
runs!(
    void_sleep_returns_to_caller,
    "fn wait() { sleep(1); } fn main() { wait(); println(7); }",
    "7\n"
);
runs!(
    yield_returns_scalar,
    "fn wait() -> i64 { yield(); return 9; } fn main() { println(wait()); }",
    "9\n"
);
runs!(
    waiting_pair_results_have_valid_native_failure_entries,
    "fn maybe(n: i64) -> Option<i64> { yield(); return n > 0 ? Some(n) : None; } fn checked(n: i64) -> Result<i64, String> { yield(); if n < 0 { panic(\"pair failure\"); } return Ok(n); } fn main() { println(maybe(7).unwrap()); println(maybe(0).is_none()); println(checked(9).unwrap()); if true { defer match recover() { Some(info) => println(info.message), None => {} }; println(checked(-1).unwrap()); } println(11); }",
    "7\ntrue\n9\npair failure\n11\n"
);
runs!(
    sequential_calls_resume_at_distinct_sites,
    "fn f(n: i64) -> i64 { yield(); return n; } fn main() { println(f(2) + f(3)); }",
    "5\n"
);
runs!(
    argument_waits_finish_before_spawn,
    "fn arg() -> i64 { yield(); println(1); return 4; } fn child(n: i64) -> i64 { println(2); return n; } fn main() { let t = spawn child(arg()); println(t.join()); }",
    "1\n2\n4\n"
);
runs!(
    native_leaf_spawn_has_a_separate_entry,
    "fn f(n: i64) -> i64 { return n + 1; } fn main() { let t = spawn f(8); println(t.join()); }",
    "9\n"
);
runs!(
    native_leaf_remains_callable_between_waits,
    "fn add(n: i64) -> i64 { return n + 2; } fn f() -> i64 { yield(); return add(5); } fn main() { println(f()); }",
    "7\n"
);
runs!(
    early_return_resumes_only_selected_branch,
    "fn f(n: i64) -> i64 { if n == 0 { yield(); return 2; } sleep(1); return 3; } fn main() { println(f(0)); println(f(1)); }",
    "2\n3\n"
);
runs!(
    loop_local_survives_each_yield,
    "fn f() -> i64 { let mut n = 0; while n < 4 { yield(); n = n + 1; } return n; } fn main() { println(f()); }",
    "4\n"
);
runs!(
    loop_break_preserves_continuation,
    "fn f() -> i64 { let mut n = 0; while true { yield(); n = n + 1; if n == 3 { break; } } return n; } fn main() { println(f()); }",
    "3\n"
);
runs!(
    recursive_calls_resume_in_reverse_order,
    "fn f(n: i64) -> i64 { if n == 0 { yield(); return 0; } let value = f(n - 1); return value + 1; } fn main() { println(f(32)); }",
    "32\n"
);
runs!(
    multiple_spawned_results_keep_argument_identity,
    "fn f(n: i64) -> i64 { yield(); return n; } fn main() { let a = spawn f(3); let b = spawn f(8); println(a.join()); println(b.join()); }",
    "3\n8\n"
);
runs!(
    completed_task_can_be_joined_again,
    "fn f() -> i64 { yield(); return 6; } fn main() { let t = spawn f(); println(t.join()); println(t.join()); }",
    "6\n6\n"
);
runs!(
    void_task_join_resumes,
    "fn f() { yield(); } fn main() { let t = spawn f(); t.join(); println(3); }",
    "3\n"
);
runs!(
    short_circuit_does_not_start_waiting_rhs,
    "fn f() -> bool { yield(); println(99); return true; } fn main() { if false && f() { println(98); } println(1); }",
    "1\n"
);
runs!(
    selected_short_circuit_rhs_waits,
    "fn f() -> bool { yield(); return true; } fn main() { if true && f() { println(1); } }",
    "1\n"
);
runs!(
    defer_runs_after_ordinary_child,
    "fn f() -> i64 { defer { println(2); } yield(); return 3; } fn main() { println(f()); }",
    "2\n3\n"
);
runs!(
    nested_defers_keep_order,
    "fn child() { defer { println(1); } yield(); } fn parent() { defer { println(2); } child(); } fn main() { parent(); }",
    "1\n2\n"
);
runs!(
    cleanup_calls_waiting_helper,
    "fn child() { yield(); println(2); } fn parent() { defer { child(); } yield(); println(1); } fn main() { parent(); println(3); }",
    "1\n2\n3\n"
);
runs!(
    function_value_keeps_return_abi,
    "fn child(n: i64) -> i64 { yield(); return n + 1; } fn apply(f: fn(i64) -> i64, n: i64) -> i64 { return f(n); } fn main() { println(apply(child, 8)); }",
    "9\n"
);

#[test]
fn gc_string_parameter_survives_ordinary_wait() {
    let (out, ok) = support::compile_and_run_gc_stress(
        "fn f(s: String) -> String { yield(); return s; } fn main() { println(f(\"kept\")); }",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "kept\n");
}

#[test]
fn gc_string_result_survives_spawn_and_join() {
    let (out, ok) = support::compile_and_run_gc_stress(
        "fn f(s: String) -> String { sleep(1); return s; } fn main() { let t = spawn f(\"kept\"); println(t.join()); }",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "kept\n");
}

#[test]
fn gc_dynamic_arguments_survive_frame_allocation() {
    let (out, ok) = support::compile_and_run_gc_stress(
        "fn f(s: String) -> String { yield(); return s; } fn make(n: i64) -> String { return \"value:\" + n.to_string(); } fn main() { println(f(make(7))); let t = spawn f(make(8)); println(t.join()); }",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "value:7\nvalue:8\n");
}

runs!(
    computed_return_survives_waiting_cleanup,
    "fn f(n: i64) -> i64 { defer { yield(); } yield(); return n + 1; } fn main() { println(f(6)); }",
    "7\n"
);
runs!(
    block_local_survives_waiting_cleanup,
    "fn f(n: i64) { let value = n + 1; if n > 0 { defer { yield(); } } println(value); } fn main() { f(6); }",
    "7\n"
);
runs!(
    channel_recv_resumes_ordinary_caller,
    "fn producer(ch: &mut Channel<i64>) { ch.send(7); } fn receive(ch: &mut Channel<i64>) -> i64 { return ch.recv(); } fn main() { let ch = Channel<i64>::new(); let t = (match ch { captured_argument0 => spawn (|| { let mut local_channel0=captured_argument0; producer(&mut local_channel0) })() }); println((match ch { captured_argument0 => (|| { let mut local_channel0=captured_argument0; receive(&mut local_channel0) })() })); t.join(); }",
    "7\n"
);
runs!(
    closed_channel_recv_opt_returns_none,
    "fn main() { let ch = Channel<i64>::new(); ch.close(); match ch.recv_opt() { Some(v) => { println(v); } None => { println(7); } } }",
    "7\n"
);
runs!(
    select_receive_waits_for_spawned_sender,
    "fn producer(ch: &mut Channel<i64>) { ch.send(8); } fn main() { let ch = Channel<i64>::new(); let t = (match ch { captured_argument0 => spawn (|| { let mut local_channel0=captured_argument0; producer(&mut local_channel0) })() }); select { let value = ch.recv() => { println(value); } } t.join(); }",
    "8\n"
);
runs!(
    select_timeout_resumes,
    "fn main() { select { sleep(1) => { println(9); } } }",
    "9\n"
);

runs!(
    resolved_function_value_spawn_keeps_publication,
    "fn child(n: i64) -> i64 { yield(); return n + 1; } fn main() { let f = child; let copy = f; let t = spawn copy(8); println(t.join()); println(copy(3)); }",
    "9\n4\n"
);

runs!(
    resolved_native_function_value_spawn_keeps_publication,
    "fn child(n: i64) -> i64 { return n + 1; } fn main() { let f = child; let copy = f; let t = spawn copy(8); println(t.join()); println(copy(3)); }",
    "9\n4\n"
);

runs!(
    free_single_join_returns_value,
    "fn f() -> i64 { yield(); return 7; } fn main() { println(join(spawn f())); }",
    "7\n"
);

runs!(
    free_multiple_join_preserves_result_order,
    "fn f(n: i64) -> i64 { yield(); return n; } fn main() { let (a, b) = join(spawn f(3), spawn f(8)); println(a); println(b); }",
    "3\n8\n"
);

runs!(
    free_join_resolves_at_each_scope,
    "fn f() -> i64 { yield(); return 7; } fn add(a: i64, b: i64) -> i64 { return a + b; } fn main() { println(join(spawn f())); if true { let join = add; println(join(2, 3)); } println(join(spawn f())); }",
    "7\n5\n7\n"
);

#[test]
fn gc_source_roots_survive_branches_cleanup_and_borrows() {
    let (out, ok) = support::compile_and_run_gc_stress(
        "fn read(s: &String) -> String { yield(); return s; } fn run(yes: bool) { let p = \"kept:\" + yes.to_string(); defer { yield(); println(p); } if yes { println(read(&p)); } else { yield(); } let t = spawn read(&p); println(t.join()); } fn main() { run(true); run(false); }",
    );
    assert!(ok, "{out}");
    assert_eq!(
        out,
        "kept:true\nkept:true\nkept:true\nkept:false\nkept:false\n"
    );
}

runs!(
    dual_entry_instance_method,
    "class Worker { pub fn read(self, n: i64) -> i64 { yield(); return n + 1; } } fn main() { let w = new Worker(); println(w.read(2)); let t = spawn w.read(8); println(t.join()); }",
    "3\n9\n"
);
runs!(
    dual_entry_static_method,
    "class Worker { pub static fn read(n: i64) -> i64 { yield(); return n + 1; } } fn main() { println(Worker::read(2)); let t = spawn Worker::read(8); println(t.join()); }",
    "3\n9\n"
);
runs!(
    dual_entry_indirect_named,
    "fn first(n: i64) -> i64 { yield(); return n + 1; } fn second(n: i64) -> i64 { return n + 2; } fn run(flag: bool) { let f = flag ? first : second; println(f(2)); let t = spawn f(8); println(t.join()); } fn main() { run(true); run(false); }",
    "3\n9\n4\n10\n"
);
runs!(
    dual_entry_interface,
    "interface Reader extends Sync { fn read(self, n: i64) -> i64; } class Worker implements Reader { pub fn read(self, n: i64) -> i64 { yield(); return n + 1; } } fn run(r: Reader) { println(r.read(2)); let t = spawn r.read(8); println(t.join()); } fn main() { run(new Worker()); }",
    "3\n9\n"
);
runs!(
    dual_entry_closure_capture,
    "fn main() { let n = 7; let f = |x: i64| -> i64 { yield(); return x + n; }; println(f(2)); let t = spawn f(8); println(t.join()); }",
    "9\n15\n"
);

runs!(
    dual_entry_virtual_override,
    "open class Base { pub open fn read(self, n: i64) -> i64 { return n + 1; } } class Waiting extends Base { pub override fn read(self, n: i64) -> i64 { yield(); return n + 2; } } fn run(w: Base) { println(w.read(2)); let t = spawn w.read(8); println(t.join()); } fn main() { run(new Base()); run(new Waiting()); }",
    "3\n9\n4\n10\n"
);
runs!(
    dual_entry_interface_widening,
    "interface Parent extends Sync { fn read(self) -> i64; } interface Child extends Parent { fn more(self) -> i64; } class Worker implements Child { pub fn read(self) -> i64 { yield(); return 3; } pub fn more(self) -> i64 { return 7; } } fn widened(p: Parent) { println(p.read()); let t = spawn p.read(); println(t.join()); } fn run(c: Child) { widened(c); println(c.more()); } fn main() { run(new Worker()); }",
    "3\n3\n7\n"
);
runs!(
    dual_entry_method_reference,
    "class Worker { pub fn read(self, n: &i64) -> i64 { yield(); return n + 1; } } fn main() { let w = new Worker(); let n = 8; println(w.read(&n)); let t = spawn w.read(&n); println(t.join()); }",
    "9\n9\n"
);
runs!(
    dual_entry_native_closure,
    "fn main() { let n = 7; let f = |x: i64| -> i64 { return x + n; }; let t = spawn f(8); println(t.join()); println(f(2)); }",
    "15\n9\n"
);
#[test]
fn dual_entry_closure_gc() {
    let (out, ok) = support::compile_and_run_gc_stress(
        "fn main() { let prefix = \"kept:\" + 7.to_string(); let f = |n: i64| -> String { yield(); return prefix + n.to_string(); }; println(f(2)); let t = spawn f(8); println(t.join()); }",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "kept:72\nkept:78\n");
}

runs!(
    computed_callee_spawn_preserves_selection_and_argument_order,
    "fn first(n: i64) -> i64 { yield(); return n + 1; } fn second(n: i64) -> i64 { return n + 2; } fn choose() -> bool { yield(); println(1); return true; } fn argument() -> i64 { yield(); println(2); return 7; } fn main() { let t = spawn (choose() ? first : second)(argument()); println(t.join()); }",
    "1\n2\n8\n"
);

#[test]
fn gc_embedded_children_reuse_reference_and_scalar_slots() {
    let source = "fn text(n: i64) -> String { let s = \"value:\" + n.to_string(); yield(); return s; } fn scalar(n: i64) -> i64 { yield(); return n + 1; } fn middle(n: i64) -> String { let s = text(n); println(scalar(n)); yield(); return s; } fn recursive(n: i64) -> String { if n == 0 { return middle(n); } yield(); let s = recursive(n - 1); println(scalar(n)); return s; } fn main() { println(recursive(4)); println(middle(8)); }";
    let (out, ok) = support::compile_and_run_gc_stress(source);
    assert!(ok, "{out}");
    assert_eq!(out, "1\n2\n3\n4\n5\nvalue:0\n9\nvalue:8\n");
}

runs!(
    spawned_builtin_wait_has_explicit_task_entry,
    "fn main() { let a = spawn sleep(1); let b = spawn yield(); a.join(); b.join(); println(7); }",
    "7\n"
);
runs!(
    spawned_builtin_receiver_and_arguments_run_once_in_parent_order,
    "fn receiver(ch: &mut Channel<i64>) -> Channel<i64> { println(1); yield(); return ch; }
     fn argument() -> i64 { println(2); yield(); return 7; }
     fn main() {
         let mut ch = Channel<i64>::new();
         let sender = spawn receiver(&mut ch).send(argument());
         println(3); println(ch.recv()); sender.join();
     }",
    "1\n2\n3\n7\n"
);
runs!(
    spawned_builtin_channel_receive_uses_child_task,
    "fn receiver(ch: &mut Channel<i64>) -> Channel<i64> { println(1); yield(); return ch; }
     fn main() {
         let mut ch = Channel<i64>::new(); let reader = spawn receiver(&mut ch).recv();
         println(2); ch.send(8); println(reader.join());
     }",
    "1\n2\n8\n"
);
#[test]
fn spawned_builtin_callback_runs_in_child_with_shared_capture() {
    let (out, ok) = support::compile_and_run_with_test_sync(
        "fn main() {
         let n = 4;
         let parent = test_current_task();
         let callback = |x: i64| { yield(); if test_current_task() == parent { return 0; } return x + n; };
         let child = spawn Option::Some(3).map(callback);
         println(child.join().unwrap());
     }",
        &[],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "7\n");
}
runs!(
    spawned_builtin_blocking_cell_scalar_reads_and_writes,
    "fn main() {
         let cell = BlockingCell::new(0);
         let writer = spawn cell.set(9); writer.join();
         let reader = spawn cell.get(); println(reader.join());
         let shared = BlockingRwCell::new(0);
         let shared_writer = spawn shared.write(11); shared_writer.join();
         let shared_reader = spawn shared.read(); println(shared_reader.join());
     }",
    "9\n11\n"
);
runs!(
    spawned_builtin_enum_construction_preserves_context_and_argument_order,
    "enum Wrapped<T> { Item(T) }
     fn argument(n: i64) -> i64 { println(n); yield(); return n; }
     fn main() {
         let a: Task<Option<i64>> = spawn Some(argument(1));
         let b: Task<Wrapped<i64>> = spawn Wrapped::Item(argument(2));
         println(3); println(a.join().unwrap());
         match b.join() { Wrapped::Item(n) => println(n) }
     }",
    "1\n2\n3\n1\n2\n"
);
runs!(
    spawned_builtin_lock_constructor_transfers_owned_payload,
    "fn main() {
         let data = [9]; let task = spawn Mutex::new(data); let owner = task.join();
         lock owner as value { println(value[0]); }
     }",
    "9\n"
);
#[test]
fn spawned_builtin_free_join_rejects_each_task_operand() {
    let errors = support::compile_error_stderr(
        "fn leaf(n: i64) -> i64 { yield(); return n; }
     fn argument(task: Task<i64>, label: i64) -> Task<i64> { println(label); yield(); return task; }
     fn main() {
         let first = spawn leaf(4); let second = spawn leaf(5);
         let waiter = spawn join(argument(first, 1), argument(second, 2));
         println(3); let (a, b) = waiter.join(); println(a + b);
     }",
    );
    assert_eq!(errors.matches("error[E2402]").count(), 2, "{errors}");
    assert_eq!(errors.matches("error[E").count(), 2, "{errors}");
}
runs!(
    parent_join_evaluates_operands_before_publishing_result_to_child,
    "fn leaf(n: i64) -> i64 { yield(); return n; }
     fn argument(task: Task<i64>, label: i64) -> Task<i64> { println(label); yield(); return task; }
     fn keep(pair: (i64, i64)) -> (i64, i64) { yield(); return pair; }
     fn main() {
         let first = spawn leaf(4); let second = spawn leaf(5);
         let waiter = spawn keep(join(argument(first, 1), argument(second, 2)));
         println(3); let (a, b) = waiter.join(); println(a + b);
     }",
    "1\n2\n3\n9\n"
);
runs!(
    spawned_builtin_spelling_user_target_retains_function_entry,
    "fn sleep(n: i64) -> i64 { yield(); return n + 1; }
     fn main() { let value = spawn sleep(4); println(value.join()); }",
    "5\n"
);
runs!(
    ordinary_waiting_constructor_uses_same_task,
    "class Worker { pub value: String; pub init(self, value: String) { self.value = value; yield(); } } fn main() { let w = new Worker(\"kept:\" + 7.to_string()); println(w.value); }",
    "kept:7\n"
);

runs!(
    spawned_builtin_output_has_void_task_result,
    "fn main() { let t = spawn println(7); t.join(); println(8); }",
    "7\n8\n"
);
runs!(
    spawned_builtin_static_constructor_has_task_result,
    "fn main() { let t = spawn Channel<i64>::new(); let ch = t.join(); ch.close(); println(ch.recv_opt().is_none()); }",
    "true\n"
);

#[test]
fn spawned_builtin_imported_body_uses_its_generated_entry() {
    let (out, ok) = support::compile_temp_project_and_run(
        &[
            (
                "src/jobs.wi",
                "module jobs; pub fn work() -> i64 { let t = spawn sleep(1); t.join(); return 7; }",
            ),
            (
                "src/main.wi",
                "import jobs; fn main() { let t = spawn jobs::work(); println(t.join()); }",
            ),
        ],
        "src/main.wi",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "7\n");
}

#[test]
fn spawned_builtin_copied_default_keeps_each_receiver_body_identity() {
    let (out, ok) = support::compile_temp_project_and_run(
        &[
            (
                "src/jobs.wi",
                "module jobs; pub interface Job { fn work(self) -> i64 { let t = spawn yield(); t.join(); return 7; } }",
            ),
            (
                "src/main.wi",
                "import jobs; class First implements jobs::Job {} class Second implements jobs::Job {} fn main() { println(new First().work()); println(new Second().work()); }",
            ),
        ],
        "src/main.wi",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "7\n7\n");
}

// Normal-return cleanup lends a native stack when a builtin must wait.
runs!(
    normal_cleanup_can_join_and_receive,
    "fn send(ch: &mut Channel<i64>) { ch.send(42); } fn run() { let ch = Channel<i64>::new(); let t = (match ch { captured_argument0 => spawn (|| { let mut local_channel0=captured_argument0; send(&mut local_channel0) })() }); defer { println(ch.recv()); t.join(); } } fn main() { run(); println(7); }",
    "42\n7\n"
);
#[test]
fn cleanup_local_borrow_survives_child_wait_and_relocation() {
    let (out, ok) = support::compile_and_run_gc_stress_mode(
        "fn read(value: &String) -> String { yield(); gc_collect(); return value; } fn run() { defer { let value = \"kept:\" + 42.to_string(); let child = spawn read(&value); println(child.join()); } } fn main() { run(); }",
        "relocate",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "kept:42\n");
}

#[test]
fn inferred_combinator_results_coerce_across_native_and_waiting_calls() {
    for wait in ["", "yield();"] {
        let source = format!(
            r#"
fn main() {{
    let ok: Result<i64, String> = Ok(7);
    let mapped = ok.and_then(|value: i64| {{ {wait} return Ok(value + 5); }});
    println(mapped.unwrap());
    let skipped: Result<i64, String> = Err("retained");
    let passed = skipped.and_then(|value: i64| {{ {wait} return Ok(value + 5); }});
    println(passed.unwrap_err());
    let err: Result<String, i64> = Err(7);
    let recovered = err.or_else(|value: i64| {{ {wait} return Err(value + 5); }});
    println(recovered.unwrap_err());
    let kept: Result<String, i64> = Ok("kept");
    let unchanged = kept.or_else(|value: i64| {{ {wait} return Err(value); }});
    gc_collect();
    println(unchanged.unwrap());
    let missing: Option<String> = Option::Some(1).and_then(|value: i64| -> Option<String> {{ {wait} return None; }});
    gc_collect();
    println(missing.is_none());
}}
"#
        );
        let (out, ok) = support::compile_and_run_gc_stress_mode(&source, "relocate");
        assert!(ok, "wait={wait}: {out}");
        assert_eq!(out, "12\nretained\n12\nkept\ntrue\n");
    }
}
runs!(
    deferred_waiting_argument_finishes_at_registration,
    "fn number() -> i64 { yield(); println(1); return 42; } fn run() { defer println(number()); println(2); } fn main() { run(); }",
    "1\n2\n42\n"
);

runs!(
    deferred_spawn_captures_arguments_before_publication,
    "class Signals { pub static channel:Channel<i64>=Channel<i64>::new(); } fn arg() -> i64 { println(1); yield(); return 42; } fn child(value: i64) { Signals::channel.send(value); } fn run() { defer spawn child(arg()); println(2); } fn main() { run(); println(Signals::channel.recv()); }",
    "1\n2\n42\n"
);
runs!(
    normal_cleanup_select_waits_on_explicit_child,
    "fn child(ch: &mut Channel<i64>) { ch.send(42); } fn run() { let ch = Channel<i64>::new(); let t = (match ch { captured_argument0 => spawn (|| { let mut local_channel0=captured_argument0; child(&mut local_channel0) })() }); defer { select { let value = ch.recv() => { println(value); } } t.join(); } } fn main() { run(); println(7); }",
    "42\n7\n"
);
#[test]
fn unrecovered_panic_cleanup_rejects_language_waits() {
    for operation in [
        "yield();",
        "sleep(60000);",
        "wait();",
        "channel.recv();",
        "task.join();",
        "select { let value = channel.recv() => { println(value); } }",
    ] {
        let source = format!(
            "fn wait() {{ yield(); }} fn child(channel: &mut Channel<i64>) {{ channel.recv(); }} fn bad() {{ let channel = Channel<i64>::new(); let task = (match channel {{ captured_argument0 => spawn (|| {{ let mut local_channel0=captured_argument0; child(&mut local_channel0) }})() }}); defer {{ {operation} println(99); }} panic(\"stop\"); }} fn main() {{ bad(); }}"
        );
        let (out, ok, timed_out) = support::compile_and_run_with_env_timeout(
            &source,
            &[],
            std::time::Duration::from_secs(15),
        );
        assert!(
            !timed_out,
            "unwind wait guard did not terminate: {source}: {out}"
        );
        assert!(!ok, "unrecovered unwind wait must fail: {source}: {out}");
        assert!(
            out.contains("suspension attempted from panic-unwinding defer"),
            "{source}: {out}"
        );
        assert!(!out.lines().any(|line| line == "99"), "{source}: {out}");
    }
}

#[test]
fn recovered_cleanup_can_yield_sleep_and_call_with_live_gc_values() {
    for workers in ["1", "4"] {
        for operation in ["yield();", "sleep(1);", "wait();"] {
            let source = format!(
                "fn wait() {{ yield(); }} fn run(n:i64) {{ let kept = \"kept:\" + n.to_string(); if true {{ defer {{ match recover() {{ Some(info) => println(info.message), None => {{}} }} {operation} gc_collect(); println(kept); }} panic(\"recovered\"); }} println(\"after\"); }} fn main() {{ run(42); }}"
            );
            let (out, ok) = support::compile_and_run_with_env(
                &source,
                &[
                    ("WILLOW_WORKERS", workers),
                    ("WILLOW_GC_STRESS", "relocate"),
                ],
            );
            assert!(ok, "workers={workers} operation={operation}: {out}");
            assert_eq!(out, "recovered\nkept:42\nafter\n");
        }
    }
}

#[test]
fn recovered_cleanup_parks_for_join_channel_and_select() {
    for workers in ["1", "4"] {
        for (setup, operation) in [
            ("", "println(channel.recv());"),
            (
                "let captured_channel=channel;let child=spawn (||{let mut local_channel=captured_channel;receive(&mut local_channel)})();",
                "println(child.join());",
            ),
            (
                "",
                "select { let value = channel.recv() => { println(value); } }",
            ),
        ] {
            let source = format!(
                r#"
fn receive(channel: &mut Channel<i64>) -> i64 {{ return channel.recv(); }}
fn run(channel: &mut Channel<i64>, identity: &mut Channel<i64>, n:i64) {{
    let kept = "kept:" + n.to_string();
    {setup}
    identity.send(test_current_task());
    if true {{
        defer {{
            match recover() {{ Some(info) => println(info.message), None => {{}} }}
            {operation}
            gc_collect();
            println(kept);
        }}
        panic("recovered");
    }}
    println("after");
}}
fn main() {{
    let channel = Channel<i64>::new();
    let identity = Channel<i64>::new();
    let task = (match channel {{ captured_argument0 => match identity {{ captured_argument1 => match 42 {{ captured_argument2 => spawn (|| {{ let mut local_channel0=captured_argument0; let mut local_channel1=captured_argument1; run(&mut local_channel0, &mut local_channel1, captured_argument2) }})() }} }} }});
    let id = identity.recv();
    while !test_task_parked(id) {{ yield(); }}
    channel.send(7);
    task.join();
}}
"#
            );
            let (out, ok) = support::compile_and_run_with_test_sync(
                &source,
                &[
                    ("WILLOW_WORKERS", workers),
                    ("WILLOW_GC_STRESS", "relocate"),
                ],
            );
            assert!(ok, "workers={workers} operation={operation}: {out}");
            assert_eq!(out, "recovered\n7\nkept:42\nafter\n");
        }
    }
}

#[test]
fn imported_native_function_and_static_method_need_no_continuation_frame() {
    let (out, ok) = support::compile_temp_project_and_run(
        &[
            (
                "src/metrics.wi",
                "module metrics; pub fn count() -> i64 { return gc_allocated_bytes(); } pub class Probe { pub static fn count() -> i64 { return gc_allocated_bytes(); } }",
            ),
            (
                "src/main.wi",
                "import metrics; fn main() { println(metrics::count()); println(metrics::Probe::count()); }",
            ),
        ],
        "src/main.wi",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "0\n0\n");
}

#[test]
fn erased_native_dispatch_does_not_allocate_callee_frames() {
    let source = r#"
fn now() -> i64 { return gc_allocated_bytes(); }
fn waiting() -> i64 { yield(); return gc_allocated_bytes(); }
fn call(f: fn() -> i64, n: i64) -> i64 {
    let mut total = 0;
    for i in 0..n { let before = gc_allocated_bytes(); total += f() - before; }
    return total;
}
interface Clock { fn now(self) -> i64; }
open class Native implements Clock {
    pub open fn now(self) -> i64 { return gc_allocated_bytes(); }
}
class Waiting extends Native {
    pub override fn now(self) -> i64 { yield(); return gc_allocated_bytes(); }
}
fn virtual_call(clock: Native) -> i64 { let before = gc_allocated_bytes(); return clock.now() - before; }
fn interface_call(clock: Clock) -> i64 { let before = gc_allocated_bytes(); return clock.now() - before; }
fn erase(clock: Native) -> Clock { return clock; }
fn main() {
    let offset = 0;
    let captured = || gc_allocated_bytes() + offset;
    println(call(now, 1)); println(call(now, 16)); println(call(now, 64));
    println(call(captured, 16)); println(call(waiting, 1) > 0);
    let native = new Native(); let waiting = new Waiting();
    println(virtual_call(native)); println(interface_call(erase(native)));
    println(virtual_call(waiting) > 0); println(interface_call(erase(waiting)) > 0);
}
"#;
    let (out, ok) = support::compile_and_run_with_runtime_env(
        source,
        &[("WILLOW_WORKERS", "4"), ("WILLOW_TASK_BUDGET", "1")],
        std::time::Duration::from_secs(30),
    );
    assert!(ok, "{out}");
    assert_eq!(out, "0\n0\n0\n0\ntrue\n0\n0\ntrue\ntrue\n");
}

#[test]
fn imported_closure_capability_uses_its_source_body() {
    let (out, ok) = support::compile_temp_project_and_run(
        &[
            (
                "src/jobs.wi",
                "module jobs; pub fn native(value: i64) -> fn() -> i64 { return || gc_allocated_bytes() + value; } pub fn waiting(value: i64) -> fn() -> i64 { return || { yield(); return gc_allocated_bytes() + value; }; }",
            ),
            (
                "src/main.wi",
                "import jobs; fn call(f: fn() -> i64, count: i64) -> i64 { let mut allocated = 0; for i in 0..count { let before = gc_allocated_bytes(); allocated = allocated + f() - before; } return allocated; } fn main() { let native = jobs::native(0); let waiting = jobs::waiting(0); println(call(native, 64)); println(call(waiting, 1) > 0); }",
            ),
        ],
        "src/main.wi",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "0\ntrue\n");
}

#[test]
fn recursive_continuations_remain_cancellable_without_reaching_a_wait() {
    let (out, ok, timed_out) = support::compile_and_run_with_env_timeout(
        "fn descend(n: i64, ready: &mut Channel<i64>) { if n == 8 { ready.send(1); } (match n + 1 { captured_argument0 => match ready { captured_argument1 => (|| { let mut local_channel1=captured_argument1; descend(captured_argument0, &mut local_channel1) })() } }); } fn worker(ready: &mut Channel<i64>) { defer println(7); (match 0 { captured_argument0 => match ready { captured_argument1 => (|| { let mut local_channel1=captured_argument1; descend(captured_argument0, &mut local_channel1) })() } }); } fn main() { let ready = Channel<i64>::new(); let task = (match ready { captured_argument0 => spawn (|| { let mut local_channel0=captured_argument0; worker(&mut local_channel0) })() }); ready.recv(); task.cancel(); task.join_result(); println(task.is_cancelled()); }",
        &[("WILLOW_WORKERS", "1"), ("WILLOW_TASK_BUDGET", "1")],
        std::time::Duration::from_secs(15),
    );
    assert!(!timed_out, "recursive continuation did not yield: {out}");
    assert!(ok, "{out}");
    assert_eq!(out, "7\ntrue\n");
}

#[test]
fn unwind_cleanup_allows_preemption_without_a_language_wait() {
    let (out, ok, timed_out) = support::compile_and_run_with_env_timeout(
        "fn maybe(wait: bool) { if wait { yield(); } println(7); } fn bad() { defer { match recover() { Some(_) => {}, None => {} } maybe(false); } panic(\"stop\"); } fn main() { bad(); println(8); }",
        &[("WILLOW_WORKERS", "1"), ("WILLOW_TASK_BUDGET", "1")],
        std::time::Duration::from_secs(15),
    );
    assert!(!timed_out, "ready cleanup helper did not finish: {out}");
    assert!(ok, "{out}");
    assert_eq!(out, "7\n8\n");
}

#[test]
fn stackless_panic_diagnostics_keep_each_recursive_activation_once() {
    for depth in [1, 8, 32] {
        let source = format!(
            "fn descend(n: i64) {{ if n == 0 {{ yield(); panic(\"deep failure\"); }} descend(n - 1); }} fn main() {{ descend({depth}); }}"
        );
        let (out, ok, timed_out) = support::compile_and_run_with_env_timeout(
            &source,
            &[("WILLOW_TASK_BUDGET", "1"), ("WILLOW_WORKERS", "4")],
            std::time::Duration::from_secs(30),
        );
        assert!(!timed_out, "{out}");
        assert!(!ok, "{out}");
        let call_stack = out.split("async stack").next().unwrap();
        assert_eq!(
            call_stack.matches(": descend at ").count(),
            depth + 1,
            "{out}"
        );
        assert_eq!(call_stack.matches(": main at ").count(), 1, "{out}");
    }
}

#[test]
fn imported_entry_capability_changes_in_both_directions_with_cached_analysis() {
    let project = support::TestProject::new(
        "entry_capability_revision",
        &[
            (
                "project.toml",
                "[project]\nname = \"entry_capability_revision\"\nversion = \"0.1.0\"\n",
            ),
            ("src/jobs.wi", ""),
            (
                "src/main.wi",
                "import jobs; fn invoke(f: fn() -> i64) -> i64 { return f(); } fn main() { println(jobs::read()); println(invoke(jobs::read)); println(new jobs::Reader().read()); println(jobs::Reader::read_static()); let t = spawn jobs::read(); println(t.join()); }",
            ),
        ],
    );
    // The public type signatures and importing source never change. Revisit
    // each mode from a warm disk cache, including a spawn-only wait edge.
    for (body, waiting) in [
        ("return 17;", false),
        ("yield(); return 17;", true),
        ("spawn wait(); return 17;", false),
        ("yield(); return 17;", true),
        ("return 17;", false),
    ] {
        project.write_file("src/jobs.wi", &format!("fn wait() {{ yield(); }} pub fn read() -> i64 {{ {body} }} pub class Reader {{ pub fn read(self) -> i64 {{ {body} }} pub static fn read_static() -> i64 {{ {body} }} }}"));
        for _ in 0..2 {
            let built = project.compile_with_env("src/main.wi", &[("WILLOW_KEEP_OBJECT", "1")]);
            assert!(
                built.status.success(),
                "{}",
                String::from_utf8_lossy(&built.stderr)
            );
            let symbols = project.defined_object_symbols();
            assert_eq!(
                symbols.iter().any(|name| name == "jobs.read$init_nested"),
                waiting,
                "{body}: {symbols:?}"
            );
            let output =
                project.run_with_env(&[("WILLOW_WORKERS", "4"), ("WILLOW_GC_STRESS", "relocate")]);
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                "17\n17\n17\n17\n17\n"
            );
        }
    }
}

#[test]
fn never_combinator_callbacks_preserve_recovered_assignment_and_skipped_payloads() {
    for wait in ["", "yield();"] {
        let callback_body = if wait.is_empty() {
            "panic(\"callback\")".to_string()
        } else {
            format!("{{ {wait} return panic(\"callback\"); }}")
        };
        let skipped_body = callback_body.replace("callback", "skipped");
        for (ty, original, receiver, method, callback, output, expected) in [
            (
                "Result<i64, String>",
                "Ok(7)",
                "Ok(1)",
                "and_then",
                "|value: i64|",
                "old.unwrap()",
                "7",
            ),
            (
                "Result<String, i64>",
                "Err(7)",
                "Err(1)",
                "or_else",
                "|value: i64|",
                "old.unwrap_err()",
                "7",
            ),
            (
                "Option<String>",
                "Some(\"kept\")",
                "Some(\"input\")",
                "and_then",
                "|value: String|",
                "old.unwrap()",
                "kept",
            ),
            (
                "Option<String>",
                "Some(\"kept\")",
                "None",
                "or_else",
                "||",
                "old.unwrap()",
                "kept",
            ),
            (
                "Result<i64, String>",
                "Ok(7)",
                "Ok(1)",
                "map",
                "|value: i64|",
                "old.unwrap()",
                "7",
            ),
            (
                "Result<String, i64>",
                "Err(7)",
                "Err(1)",
                "map_err",
                "|value: i64|",
                "old.unwrap_err()",
                "7",
            ),
            (
                "Option<String>",
                "Some(\"kept\")",
                "Some(\"input\")",
                "map",
                "|value: String|",
                "old.unwrap()",
                "kept",
            ),
        ] {
            let source = format!(
                r#"
fn run() {{
    let mut old: {ty} = {original};
    defer {{ recover(); yield(); gc_collect(); println({output}); }}
    let value: {ty} = {receiver};
    old = value.{method}({callback} {callback_body});
}}
fn main() {{ run(); }}
"#
            );
            let (out, ok) = support::compile_and_run_gc_stress_mode(&source, "relocate");
            assert!(ok, "{source}: {out}");
            assert_eq!(out, format!("{expected}\n"), "{source}");
        }
        let source = format!(
            r#"
fn main() {{
    let err: Result<i64, String> = Err("error");
    let a: Result<i64, String> = err.and_then(|v: i64| {skipped_body});
    let ok: Result<String, i64> = Ok("ok");
    let b: Result<String, i64> = ok.or_else(|v: i64| {skipped_body});
    let none: Option<i64> = None;
    let c: Option<String> = none.and_then(|v: i64| {skipped_body});
    let some: Option<String> = Some("some");
    let d = some.or_else(|| {skipped_body});
    gc_collect(); println(a.unwrap_err()); println(b.unwrap()); println(c.is_none()); println(d.unwrap());
}}
"#
        );
        let (out, ok) = support::compile_and_run_gc_stress_mode(&source, "relocate");
        assert!(ok, "{source}: {out}");
        assert_eq!(out, "error\nok\ntrue\nsome\n");
    }
}

runs!(
    mixed_function_value_loop,
    include_str!("../example/mixed_function_value_loop.wi"),
    "10000\n10000\n0\n"
);

#[test]
fn scalar_prefix_dispatch_preserves_selected_waiting_paths() {
    let source = r#"
fn plain(x: i64) -> i64 { x + 1 }
fn conditional(x: i64) -> i64 { if x < 0 { yield(); } x + 1 }
fn alternate(x: i64) -> i64 { if x > 2 { return x * 2; } sleep(1); return x + 2; }
fn call(f: fn(i64) -> i64, x: i64) -> i64 { f(x) }
fn main() {
    println(call(plain, 4));
    println(call(conditional, 4));
    println(call(conditional, -1));
    println(call(alternate, 4));
    println(call(alternate, 1));
}
"#;
    for release in [false, true] {
        let (out, ok) = if release {
            support::compile_and_run_release_unchecked(source)
        } else {
            support::compile_and_run_with_env(source, &[])
        };
        assert!(ok, "{out}");
        assert_eq!(out, "5\n5\n0\n8\n3\n");
    }
}

#[test]
fn scalar_prefix_dispatch_does_not_replay_observable_effects() {
    let source = r#"
fn effect(x: i64) -> i64 { println(x); if x < 0 { yield(); } x + 1 }
fn clean(x: i64) -> i64 { defer { println(7); } if x < 0 { yield(); } x + 1 }
fn call(f: fn(i64) -> i64, x: i64) -> i64 { f(x) }
fn main() { println(call(effect, -1)); println(call(effect, 1)); println(call(clean, -1)); println(call(clean, 1)); }
"#;
    let (out, ok) = support::compile_and_run_release_unchecked(source);
    assert!(ok, "{out}");
    assert_eq!(out, "-1\n0\n1\n2\n7\n0\n7\n2\n");
}

#[test]
fn scalar_prefix_dispatch_correctness_matrix() {
    let common = "import std::collections::Array; fn inc(x:i64)->i64 { x+1 } fn slow(x:i64)->i64 { if x<0 { yield(); } x+1 } fn apply(f:fn(i64)->i64,x:i64)->i64 { f(x) }";
    let cases = [
        (
            "sync target",
            "fn main(){ println(apply(inc,4)); println(apply(slow,4)); }",
            "5\n5\n",
        ),
        ("never waits", "fn main(){ println(apply(slow,4)); }", "5\n"),
        (
            "every call waits",
            "fn wait(x:i64)->i64 { yield(); x+1 } fn main(){ println(apply(wait,1)); println(apply(wait,2)); }",
            "2\n3\n",
        ),
        (
            "some calls wait",
            "fn main(){ println(apply(slow,-1)); println(apply(slow,1)); }",
            "0\n2\n",
        ),
        (
            "mixed array",
            "fn main(){ let fs:Array<fn(i64)->i64>=[inc,slow]; for f in fs { println(apply(f,2)); println(apply(f,-1)); } }",
            "3\n0\n3\n0\n",
        ),
        (
            "captured closure",
            "fn main(){ let k=7; let f=|x:i64| -> i64 { if x<0 { yield(); } return x+k; }; println(apply(f,1)); println(apply(f,-1)); }",
            "8\n6\n",
        ),
        (
            "class field",
            "class Box { pub f:fn(i64)->i64; } fn main(){ let b=new Box(slow); println(apply(b.f,1)); println(apply(b.f,-1)); }",
            "2\n0\n",
        ),
        (
            "interface",
            "interface Op extends Sync { fn run(self,x:i64)->i64; } class Impl implements Op { pub fn run(self,x:i64)->i64 { if x<0 { yield(); } return x+1; } } fn go(o:Op,x:i64)->i64 { o.run(x) } fn main(){ println(go(new Impl(),1)); println(go(new Impl(),-1)); }",
            "2\n0\n",
        ),
        (
            "generic",
            "fn twice<T>(f:fn(T)->T,x:T)->T { f(f(x)) } fn main(){ println(twice(slow,-1)); }",
            "1\n",
        ),
        (
            "nested",
            "fn outer(x:i64)->i64 { apply(slow,x) } fn main(){ println(apply(outer,-1)); println(apply(outer,2)); }",
            "0\n3\n",
        ),
        (
            "recursive",
            "fn recur(n:i64)->i64 { if n==0 { yield(); return 0; } return apply(recur,n-1)+1; } fn main(){ println(apply(recur,8)); }",
            "8\n",
        ),
        (
            "panic recovery",
            "fn boom(x:i64)->i64 { if x<0 { panic(\"caught\"); } yield(); x } fn main(){ if true { defer match recover(){Some(p)=>println(p.message),None=>{}}; println(apply(boom,-1)); } println(7); }",
            "caught\n7\n",
        ),
        (
            "deferred cleanup",
            "fn clean(x:i64)->i64 { defer { println(7); } if x<0 { yield(); } x+1 } fn main(){ println(apply(clean,1)); println(apply(clean,-1)); }",
            "7\n2\n7\n0\n",
        ),
        (
            "select timeout",
            "fn timer(x:i64)->i64 { select { sleep(1)=>{} } x+1 } fn main(){ println(apply(timer,1)); }",
            "2\n",
        ),
        (
            "spawned callers",
            "fn main(){ let a=spawn apply(slow,-1); let b=spawn apply(inc,1); println(a.join()); println(b.join()); }",
            "0\n2\n",
        ),
        (
            "waiting main",
            "fn main(){ yield(); println(apply(slow,1)); println(apply(slow,-1)); }",
            "2\n0\n",
        ),
        ("native main", "fn main(){ println(apply(inc,1)); }", "2\n"),
        (
            "channel function value",
            "fn call_owned(f:&mut fn(i64)->i64,x:i64)->i64{f(x)} fn main(){ let c=Channel<fn(i64)->i64>::with_capacity(1); c.send(slow); let mut f:fn(i64)->i64=c.recv(); println(call_owned(&mut f,-1)); }",
            "0\n",
        ),
        (
            "unused may wait",
            "fn unused(x:i64)->i64 { sleep(1); x } fn main(){ println(apply(inc,2)); }",
            "3\n",
        ),
        (
            "sleep call",
            "fn timer(x:i64)->i64 { sleep(1); x+1 } fn main(){ println(apply(timer,1)); }",
            "2\n",
        ),
        (
            "channel wait",
            "fn read(c:&mut Channel<i64>)->i64 { c.recv() } fn call(f:fn(&mut Channel<i64>)->i64,c:&mut Channel<i64>)->i64 { f(&mut c) } fn send(c:&mut Channel<i64>){ c.send(7); } fn main(){ let c=Channel<i64>::new(); let t=(match c { captured_argument0 => spawn (|| { let mut local_channel0=captured_argument0; send(&mut local_channel0) })() }); let mut input=c;println(call(read,&mut input)); t.join(); }",
            "7\n",
        ),
        (
            "lock acquisition",
            "fn read(m:Mutex<i64>)->i64 { lock m as v { return v; } } fn call(f:fn(Mutex<i64>)->i64,m:Mutex<i64>)->i64 { f(m) } fn main(){ let m=Mutex::new(7); let t=spawn call(read,m); println(call(read,m)); println(t.join()); }",
            "7\n7\n",
        ),
    ];
    for (name, body, expected) in cases {
        // Only include the callback helper in cases that supply its targets;
        // an unresolved by-value callback must not promise read-only effects.
        let common = if body.contains("apply(") {
            common.to_owned()
        } else {
            common.replace("fn apply(f:fn(i64)->i64,x:i64)->i64 { f(x) }", "")
        };
        let source = format!("{common} {body}");
        for release in [false, true] {
            let (out, ok) = if release {
                support::compile_and_run_release_unchecked(&source)
            } else {
                support::compile_and_run_with_env(&source, &[])
            };
            assert!(ok, "{name} release={release}: {out}");
            assert_eq!(out, expected, "{name} release={release}");
        }
    }
}

#[test]
fn scalar_prefix_dispatch_keeps_lock_diagnostics_in_spawned_callers() {
    for spawned in [false, true] {
        let main = if spawned {
            "let t=spawn run(); t.join();"
        } else {
            "run();"
        };
        let source = format!(
            "fn slow(x:i64)->i64 {{ if x<0 {{ yield(); }} x+1 }} fn apply(f:fn(i64)->i64,x:i64)->i64 {{ f(x) }} fn run() {{ let m=Mutex::new(1); lock m as v {{ println(apply(slow,v)); }} }} fn main(){{ {main} }}"
        );
        support::assert_compile_error_contains(&source, &["E2604"]);
    }
}

#[test]
fn scalar_prefix_dispatch_increasing_loop_counts() {
    for n in [1, 16, 256, 4096] {
        let source = format!(
            "fn inc(x:i64)->i64 {{ x+1 }} fn slow(x:i64)->i64 {{ if x<0 {{ yield(); }} x+1 }} fn repeat(f:fn(i64)->i64,n:i64)->i64 {{ let mut x=0; for _ in 0..n {{ x=f(x); }} x }} fn main(){{ println(repeat(inc,{n})); println(repeat(slow,{n})); }}"
        );
        let (out, ok) = support::compile_and_run_release_unchecked(&source);
        assert!(ok, "n={n}: {out}");
        assert_eq!(out, format!("{n}\n{n}\n"));
    }
}

#[test]
fn function_value_memory_bound_in_debug_and_release() {
    let source = include_str!("../example/bounded_function_value_loop.wi");
    for release in [false, true] {
        let (out, ok) = if release {
            support::compile_and_run_release_unchecked(source)
        } else {
            support::compile_and_run_with_env(source, &[])
        };
        assert!(ok, "release={release}: {out}");
        assert_eq!(out, "10000\n1000000\n0\n");
    }
}

#[test]
fn function_value_memory_scalar_loop_has_no_per_call_allocation() {
    let source = r#"
fn inc(x:i64)->i64 { x+1 }
fn slow(x:i64)->i64 { if x<0 { sleep(1); } x+1 }
fn via(f:fn(i64)->i64,n:i64)->i64 { let mut s=0; for _ in 0..n { s=f(s); } s }
fn main() {
    for n in [10000,1000000] {
        let before=gc_total_allocated_bytes();
        let a=via(inc,n);
        let b=via(slow,n);
        let after=gc_total_allocated_bytes();
        if a!=n || b!=n { panic("incorrect result"); }
        // Fixed entry/exit storage is permitted; per-call frames are not.
        println(after-before < 4096);
    }
}
"#;
    let (out, ok) = support::compile_and_run_release_unchecked(source);
    assert!(ok, "{out}");
    assert_eq!(out, "true\ntrue\n");
}

#[test]
fn function_value_memory_deep_spawned_recursion_and_live_gc() {
    let source = r#"
fn apply(f:fn(i64)->i64,n:i64)->i64 { f(n) }
fn recur(n:i64)->i64 {
    let kept="frame:"+n.to_string();
    if n==0 { yield(); gc_minor_collect(); gc_collect(); return 0; }
    let result=apply(recur,n-1);
    if kept != "frame:"+n.to_string() { panic("lost live frame reference"); }
    return result+1;
}
fn main() { let t=spawn apply(recur,2048); println(t.join()); }
"#;
    for release in [false, true] {
        let (out, ok) = if release {
            support::compile_and_run_release_unchecked(source)
        } else {
            support::compile_and_run_with_env(source, &[])
        };
        assert!(ok, "release={release}: {out}");
        assert_eq!(out, "2048\n");
    }
}
