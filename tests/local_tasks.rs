#![allow(
    clippy::unwrap_used,
    reason = "Focused compiler/runtime regression fixtures"
)]
#[allow(dead_code, reason = "Reuse the integration process harness")]
#[path = "integration/support.rs"]
mod support;

fn runs(source: &str, expected: &str) {
    let (out, ok, timed_out) = support::compile_and_run_with_env_timeout(
        source,
        &[("WILLOW_WORKERS", "4")],
        std::time::Duration::from_secs(30),
    );
    assert!(ok && !timed_out, "{out}");
    assert_eq!(out, expected);
}

#[test]
fn local_executor_mutable_closure_example() {
    runs(include_str!("../example/local_tasks.wi"), "41\n42\n42\n");
}

#[test]
fn local_executor_join_yield_gc_and_repeat_join() {
    runs(
        r#"
fn work(text: String) -> String { yield(); gc_collect(); return text + ":done"; }
fn main() { local { let t = spawn work("root:" + 42.to_string());
    gc_minor_collect(); println(t.join()); println(t.join()); } }
"#,
        "root:42:done\nroot:42:done\n",
    );
}

#[test]
fn local_executor_factory_operands_and_conditional_calls() {
    runs(
        r#"
fn arg(n: i64) -> i64 { yield(); println(n); return n; }
fn choose() -> bool { yield(); return true; }
fn work(n: i64) -> i64 { yield(); return n; }
fn main() { local { let t = spawn work(choose() ? arg(7) : arg(9)); println(t.join()); } }
"#,
        "7\n7\n",
    );
}

#[test]
fn local_executor_non_send_callable_argument_and_result() {
    runs(
        r#"
fn apply(f: fn() -> i64) -> fn() -> i64 { yield(); return f; }
fn main() {
    let mut count = 4;
    let f = || { count = count + 1; return count; };
    local { let t = spawn apply(f); let result = t.join(); println(result()); }
    yield(); println(f());
}
"#,
        "5\n6\n",
    );
}

#[test]
fn local_executor_nested_scopes_and_same_task_calls() {
    runs(
        r#"
fn inner(n: i64) -> i64 {
    local { let t = spawn leaf(n); return t.join(); }
}
fn leaf(n: i64) -> i64 { yield(); return n + 1; }
fn main() { local { let t = spawn inner(40); println(t.join());
    local { let t = spawn inner(41); println(t.join()); } } }
"#,
        "41\n42\n",
    );
}

#[test]
fn local_executor_cancel_and_join_result() {
    runs(
        r#"
class Signals { pub static ready:Channel<i64>=Channel<i64>::new(); pub static gate:Channel<i64>=Channel<i64>::new(); pub static done:Channel<i64>=Channel<i64>::new(); }
fn child() { let ready=Signals::ready;let gate=Signals::gate;let done=Signals::done;
    defer { done.send(9); }
    ready.send(1); gate.recv();
}
fn main() {
    let ready = Signals::ready; let gate = Signals::gate; let done = Signals::done;
    local { let t = spawn child(); ready.recv(); t.cancel();
        println(match t.join_result() { Ok(_) => 0, Err(Cancelled) => 1 });
        println(t.is_cancelled()); }
    println(done.recv());
}
"#,
        "1\ntrue\n9\n",
    );
}

#[test]
fn local_executor_exit_drains_started_children() {
    runs(
        r#"
class Signals { pub static ready:Channel<i64>=Channel<i64>::new(); pub static gate:Channel<i64>=Channel<i64>::new(); pub static done:Channel<i64>=Channel<i64>::new(); }
fn child() { let ready=Signals::ready;let gate=Signals::gate;let done=Signals::done;
    defer { yield(); done.send(9); }
    ready.send(1); gate.recv();
}
fn main() {
    let ready = Signals::ready; let gate = Signals::gate; let done = Signals::done;
    local { let t = spawn child(); ready.recv(); }
    println(done.recv());
}
"#,
        "9\n",
    );
}

#[test]
fn local_executor_early_return_break_and_continue_cleanup() {
    runs(
        r#"
class Signals { pub static ready:Channel<i64>=Channel<i64>::new(); pub static gate:Channel<i64>=Channel<i64>::new(); pub static done:Channel<i64>=Channel<i64>::new(); }
fn child() { let ready=Signals::ready;let gate=Signals::gate;let done=Signals::done;
    defer { done.send(1); } ready.send(1); gate.recv();
}
fn early() { let ready=Signals::ready;let gate=Signals::gate;let done=Signals::done;
    local { let t = spawn child(); ready.recv(); return; }
}
fn main() {
    let ready = Signals::ready; let gate = Signals::gate; let done = Signals::done;
    early(); println(done.recv());
    let mut n = 0;
    while n < 2 { n = n + 1; local { let t = spawn child(); ready.recv(); continue; } }
    println(done.recv()); println(done.recv());
    while true { local { let t = spawn child(); ready.recv(); break; } }
    println(done.recv());
}
"#,
        "1\n1\n1\n1\n",
    );
}

#[test]
fn local_executor_panic_exit_preserves_recovery_and_drains() {
    runs(
        r#"
class Signals { pub static ready:Channel<i64>=Channel<i64>::new(); pub static gate:Channel<i64>=Channel<i64>::new(); pub static done:Channel<i64>=Channel<i64>::new(); }
fn child() { let ready=Signals::ready;let gate=Signals::gate;let done=Signals::done;
    defer { yield(); done.send(9); } ready.send(1); gate.recv();
}
fn main() {
    let ready = Signals::ready; let gate = Signals::gate; let done = Signals::done;
    if true {
        defer match recover() { Some(info) => println(info.message), None => {} };
        local { let t = spawn child(); ready.recv(); panic("owner"); }
    }
    println(done.recv());
}
"#,
        "owner\n9\n",
    );
}

#[test]
fn local_executor_parent_cancellation_drains_children() {
    runs(
        r#"
class Signals { pub static ready:Channel<i64>=Channel<i64>::new(); pub static gate:Channel<i64>=Channel<i64>::new(); pub static done:Channel<i64>=Channel<i64>::new(); }
fn child() { let ready=Signals::ready;let gate=Signals::gate;let done=Signals::done;
    defer { yield(); done.send(9); } ready.send(1); gate.recv();
}
fn parent() { let ready=Signals::ready;let gate=Signals::gate;let done=Signals::done;
    local { let t = spawn child(); gate.recv(); }
}
fn main() {
    let ready = Signals::ready; let gate = Signals::gate; let done = Signals::done;
    let p = spawn parent(); ready.recv(); p.cancel(); p.join_result(); println(done.recv());
}
"#,
        "9\n",
    );
}

#[test]
fn local_executor_direct_method_static_and_function_value_dispatch() {
    runs(
        r#"
class Counter { value: i64; pub init(self, n: i64) { self.value = n; }
    pub fn add(self, n: i64) -> i64 { yield(); self.value = self.value + n; return self.value; }
    pub static fn value(n: i64) -> i64 { yield(); return n; }
}
fn value(n: i64) -> i64 { yield(); return n; }
fn main() { let c = new Counter(40); let f = value;
    local { let a = spawn c.add(2); println(a.join());
        let b = spawn Counter::value(7); println(b.join());
        let d = spawn f(8); println(d.join()); } }
"#,
        "42\n7\n8\n",
    );
}

#[test]
fn local_executor_empty_nested_and_unused_creation() {
    runs(
        "fn work() -> i64 { return 3; } fn main() { local { local {} spawn work(); } println(1); }",
        "1\n",
    );
}

#[test]
fn local_executor_negative_escape_perspectives() {
    let prefix = "fn work() -> i64 { yield(); return 42; } ";
    for (name, body) in [
        (
            "return",
            "fn leak() -> LocalTask<i64> { local { let t = spawn work(); return t; } } fn main() {}",
        ),
        (
            "array",
            "fn main() { local { let t = spawn work(); let a = [t]; } }",
        ),
        (
            "option",
            "fn main() { local { let t = spawn work(); let a = Some(t); } }",
        ),
        (
            "call",
            "fn take(t: LocalTask<i64>) {} fn main() { local { let t = spawn work(); take(t); } }",
        ),
        (
            "generic",
            "fn take<T>(t: T) {} fn main() { local { let t = spawn work(); take(t); } }",
        ),
        (
            "lambda_capture",
            "fn main() { local { let t = spawn work(); let f = || t.join(); } }",
        ),
        (
            "channel",
            "fn main() { local { let t = spawn work(); let c = Channel<LocalTask<i64>>::new(); c.send(t); } }",
        ),
        (
            "task_coercion",
            "fn main() { local { let t: Task<i64> = spawn work(); t.join(); } }",
        ),
        (
            "spawn_capture",
            "fn take(t: LocalTask<i64>) {} fn main() { local { let t = spawn work(); let other = spawn take(t); other.join(); } }",
        ),
        (
            "ffi_argument",
            "extern rust { fn take(t: LocalTask<i64>); } fn main() { local { let t = spawn work(); take(t); } }",
        ),
        (
            "ffi_result",
            "extern rust { fn get() -> LocalTask<i64>; } fn main() { local { let t = get(); t.join(); } }",
        ),
        (
            "function_value",
            "fn take(t: LocalTask<i64>) {} fn main() { let f = take; local { let t = spawn work(); f(t); } }",
        ),
        (
            "lambda_spawn_escape",
            "fn main() { local { let t = spawn work(); let f = || { t.join(); }; let u = spawn f(); u.join(); } }",
        ),
        (
            "field",
            "class Box { t: LocalTask<i64>; init(self, t: LocalTask<i64>) { self.t = t; } } fn main() { local { let t = spawn work(); let b = new Box(t); } }",
        ),
        (
            "assign",
            "fn main() { local { let mut t = spawn work(); let a = spawn work(); t = a; } }",
        ),
    ] {
        let source = format!("{prefix}{body}");
        let output = support::compile_with_compiler_env(&source, &[]);
        assert!(!output.0, "{name} unexpectedly accepted: {}", output.1);
        assert!(
            !output.1.contains("error[E0700]"),
            "{name} did not reach its semantic rejection: {}",
            output.1
        );
        assert!(
            output.1.contains("LocalTask"),
            "{name} must diagnose the local capability: {}",
            output.1
        );
        assert!(
            !output.1.contains("panicked at"),
            "{name} caused compiler panic: {}",
            output.1
        );
    }
}

#[test]
fn local_executor_normal_spawn_still_rejects_mutable_closure() {
    support::assert_compile_error_contains(
        "fn main() { let mut x = 0; let f = || { x = x + 1; }; let t = spawn f(); t.join(); }",
        &["error[E2402]"],
    );
}

#[test]
fn local_executor_annotation_alias_and_contextual_keyword() {
    runs(
        "fn local() -> i64 { return 4; } fn main() { let n = local(); local { let t: LocalTask<i64> = spawn local(); let alias = t; println(alias.join() + n); } }",
        "8\n",
    );
}

#[test]
fn local_executor_reference_cells_survive_scope_and_gc() {
    runs(
        r#"
fn update(x: &mut i64, text: &String) { yield(); gc_minor_collect(); x = x + text.len(); }
fn main() { let mut n = 40; let text = "x" + "y";
    local { let t = spawn update(&mut n, &text); t.join(); } println(n); }
"#,
        "42\n",
    );
}

#[test]
fn local_executor_gc_stress_preserves_mutable_capture_and_result() {
    let source = r#"
fn apply(f: fn() -> String) -> String { yield(); gc_minor_collect(); return f(); }
fn main() { let mut text = "owner:" + 40.to_string(); let f = || { text = text + ":kept"; return text; };
    local { let t = spawn apply(f); gc_collect(); println(t.join()); } println(text); }
"#;
    let (out, ok) = support::compile_and_run_gc_stress_all(source);
    assert!(ok, "{out}");
    assert_eq!(out, "owner:40:kept\nowner:40:kept\n");
}

#[test]
fn local_executor_module_and_generic_callee() {
    let (out, ok) = support::compile_temp_project_and_run(
        &[
            (
                "worker.wi",
                "pub fn identity<T>(value: T) -> T { yield(); return value; } pub fn run() -> i64 { local { let t = spawn identity(42); return t.join(); } }",
            ),
            (
                "main.wi",
                "import worker; fn main() { println(worker::run()); }",
            ),
        ],
        "main.wi",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "42\n");
}

#[test]
fn local_executor_virtual_dispatch_with_local_receiver() {
    runs(
        r#"
interface Value { fn read(self) -> i64; }
class Counter implements Value { n: i64; pub init(self, n: i64) { self.n = n; }
    pub fn read(self) -> i64 { yield(); self.n = self.n + 1; return self.n; } }
fn main() { let value: Value = new Counter(41);
    local { let t = spawn value.read(); println(t.join()); } }
"#,
        "42\n",
    );
}

#[test]
fn local_executor_release_mode_uses_local_publication() {
    let (out, ok) = support::compile_and_run_release(include_str!("../example/local_tasks.wi"));
    assert!(ok, "{out}");
    assert_eq!(out, "41\n42\n42\n");
}

#[test]
fn local_executor_non_send_result_cannot_cross_channel_or_ordinary_spawn() {
    let prefix = r#"fn factory() -> fn() -> i64 { let mut n = 0; return || { n = n + 1; return n; }; }
fn call(f: fn() -> i64) -> i64 { return f(); }
"#;
    for tail in [
        "fn main() { local { let t = spawn factory(); let f = t.join(); let c = Channel<fn() -> i64>::new(); c.send(f); } }",
        "fn main() { let mut f = factory(); local { let t = spawn factory(); f = t.join(); } let t = spawn call(f); t.join(); }",
    ] {
        let (ok, stderr) = support::compile_with_compiler_env(&format!("{prefix}{tail}"), &[]);
        assert!(!ok, "non-Send result escaped: {stderr}");
        assert!(stderr.contains("error[E240"), "{stderr}");
    }
}

#[test]
fn local_executor_publication_and_scope_code_scale_linearly() {
    for count in [1, 8, 32] {
        let mut source =
            String::from("fn leaf(n: i64) -> i64 { yield(); return n; } fn main() { local {");
        for index in 0..count {
            source.push_str(&format!(
                "let t{index} = spawn leaf({index}); println(t{index}.join());"
            ));
        }
        source.push_str("} }");
        let symbols = support::compile_and_collect_relocations_by_section(&source, &[], false);
        let calls = |symbol: &str| {
            symbols
                .iter()
                .filter(|(section, name)| {
                    section == "text" && name.trim_start_matches('_') == symbol
                })
                .count()
        };
        assert_eq!(calls("willow_frame_spawn_local"), count);
        assert_eq!(calls("willow_local_executor_enter"), 1);
        let exits = calls("willow_local_executor_exit");
        assert!(
            (1..=4).contains(&exits),
            "one shared cleanup per scope: {exits}"
        );
        println!("local spawns={count} publications={count} enter=1 exit={exits}");
    }
}

#[test]
fn local_executor_nested_scope_code_scales_with_depth() {
    for depth in [1, 8, 32] {
        let source = format!(
            "fn main() {{ {} println(42); {} }}",
            "local {".repeat(depth),
            "}".repeat(depth)
        );
        let symbols = support::compile_and_collect_relocations_by_section(&source, &[], false);
        let calls = |symbol: &str| {
            symbols
                .iter()
                .filter(|(section, name)| {
                    section == "text" && name.trim_start_matches('_') == symbol
                })
                .count()
        };
        assert_eq!(calls("willow_local_executor_enter"), depth);
        let exits = calls("willow_local_executor_exit");
        assert!(
            exits >= depth && exits <= 4 * depth,
            "depth={depth} exits={exits}"
        );
        println!("local depth={depth} enter={depth} exits={exits}");
    }
}

#[test]
fn local_executor_builtin_spawn_and_shared_array() {
    runs(
        r#"
import std::collections::Array;
fn append(a: &mut Array<i64>, n: i64) { yield(); a.push(n); }
fn main() { let mut a: Array<i64> = []; local { let t = spawn append(&mut a, 41); t.join();
    let u = spawn append(&mut a, 42); u.join(); let v = spawn yield(); v.join(); } println(a[1]); }
"#,
        "42\n",
    );
}

#[test]
fn local_executor_static_initializer_and_constructor() {
    runs(
        r#"
fn value() -> i64 { local { let t = spawn leaf(); return t.join(); } }
fn leaf() -> i64 { yield(); return 42; }
class Value { pub static n: i64 = value(); pub n: i64;
    pub init(self) { local { let t = spawn leaf(); self.n = t.join(); } } }
fn main() { println(Value::n); let v = new Value(); println(v.n); }
"#,
        "42\n42\n",
    );
}

#[test]
fn local_executor_child_recovery_and_propagation_cleanup() {
    runs(
        r#"
fn fallible() -> Result<i64, String> { let ready=Signals::ready;let gate=Signals::gate;let done=Signals::done;
    local { let t = spawn child(); ready.recv();
        let value: Result<i64, String> = Err("stop"); return Ok(value?); }
}
class Signals { pub static ready:Channel<i64>=Channel<i64>::new(); pub static gate:Channel<i64>=Channel<i64>::new(); pub static done:Channel<i64>=Channel<i64>::new(); }
fn child() { let ready=Signals::ready;let gate=Signals::gate;let done=Signals::done;
    defer { done.send(7); } ready.send(1); gate.recv();
}
fn main() { let mut count = 40; let f = || { count = count + 1; return count; };
    let recovered=||{defer {match recover(){Some(_)=>{println(f());},None=>{}}} panic("child");};
    local { let t = spawn recovered(); t.join(); } println(count);
    let ready = Signals::ready; let gate = Signals::gate; let done = Signals::done;
    println(match fallible() { Ok(_) => "bad", Err(s) => s }); println(done.recv());
}
"#,
        "41\n41\nstop\n7\n",
    );
}
