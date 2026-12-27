#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

//! Spawn evaluates its operands in the parent before publishing the child.
#[allow(dead_code, reason = "Reuse the focused integration process harness")]
#[path = "integration/support.rs"]
mod support;

fn runs(source: &str, expected: &str) {
    let (out, ok) = support::compile_and_run_with_env(source, &[("RUST_BACKTRACE", "1")]);
    assert!(ok, "{out}");
    assert_eq!(out, expected);
}

#[test]
fn spawn_cfg_ternary_arguments_finish_in_parent_order() {
    runs(
        "fn choose(yes: bool) -> bool { yield(); println(1); return yes; }
         fn arg(n: i64) -> i64 { yield(); println(n); return n; }
         fn child(a: i64, b: i64) -> i64 { yield(); println(4); return a + b; }
         fn run(yes: bool) { let t = spawn child(choose(yes) ? arg(2) : arg(8), arg(3)); println(t.join()); }
         fn main() { run(true); run(false); }",
        "1\n2\n3\n4\n5\n1\n8\n3\n4\n11\n",
    );
}

#[test]
fn spawn_cfg_match_argument_publishes_only_after_selected_arm() {
    runs(
        "fn choose() -> i64 { yield(); println(1); return 2; }
         fn arg(n: i64) -> i64 { yield(); println(n); return n; }
         fn child(n: i64) -> i64 { yield(); println(4); return n; }
         fn main() { let t = spawn child(match choose() { 2 => arg(3), _ => arg(9) }); println(t.join()); }",
        "1\n3\n4\n3\n",
    );
}

#[test]
fn spawn_cfg_propagation_failure_does_not_publish_child() {
    runs(
        "fn arg(ok: bool) -> Result<i64, String> { yield(); println(1); if ok { return Result::Ok(7); } return Result::Err(\"no\"); }
         fn child(n: i64) -> i64 { yield(); println(2); return n; }
         fn run(ok: bool) -> Result<i64, String> { let t = spawn child(arg(ok)?); return Result::Ok(t.join()); }
         fn main() { println(match run(false) { Ok(n) => n, Err(_) => -1 }); println(match run(true) { Ok(n) => n, Err(_) => -1 }); }",
        "1\n-1\n1\n2\n7\n",
    );
}

#[test]
fn spawn_cfg_reference_argument_precedes_conditional_value() {
    runs(
        "fn choose() -> bool { yield(); println(1); return true; }
         fn child(n: &i64, extra: i64) -> i64 { yield(); println(2); return n + extra; }
         fn main() { let n = 7; let t = spawn child(&n, choose() ? 3 : 4); let value = t.join(); println(value); }",
        "1\n2\n10\n",
    );
}

#[test]
fn spawn_cfg_gc_arguments_survive_conditional_evaluation() {
    let (out, ok) = support::compile_and_run_gc_stress(
        "fn choose() -> bool { yield(); return true; }
         fn text(n: i64) -> String { return \"value:\" + n.to_string(); }
         fn child(a: String, b: String) -> String { yield(); return a + b; }
         fn main() { let t = spawn child(text(1), choose() ? text(2) : text(3)); println(t.join()); }",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "value:1value:2\n");
}

#[test]
fn multi_join_later_operand_panic_preserves_started_task_and_capture() {
    let (out, ok) = support::compile_and_run_gc_stress(
        r#"
fn first(payload: String, ready: &mut Channel<i64>, gate: &mut Channel<i64>, done: &mut Channel<String>) -> String {
    ready.send(1);
    gate.recv();
    done.send(payload);
    return payload;
}
fn later(ready: &mut Channel<i64>) -> Task<i64> {
    ready.recv();
    yield();
    panic("later operand");
}
fn main() {
    let ready = Channel<i64>::new();
    let gate = Channel<i64>::new();
    let done = Channel<String>::new();
    if true {
        defer match recover() { Some(info) => println(info.message), None => {} };
        let (text, number) = join((match "kept:" + 7.to_string() { captured_argument0 => match ready { captured_argument1 => match gate { captured_argument2 => match done { captured_argument3 => spawn (|| { let mut local_channel1=captured_argument1; let mut local_channel2=captured_argument2; let mut local_channel3=captured_argument3; first(captured_argument0, &mut local_channel1, &mut local_channel2, &mut local_channel3) })() } } } }), (match ready { captured_argument0 => (|| { let mut local_channel0=captured_argument0; later(&mut local_channel0) })() }));
        println(text);
        println(number);
    }
    println("resumed");
    gate.send(1);
    println(done.recv());
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "later operand\nresumed\nkept:7\n");
}

#[test]
fn multi_join_suspending_later_operand_finishes_before_waiting() {
    runs(
        r#"
fn first(payload: String, ready: &mut Channel<i64>, gate: &mut Channel<i64>) -> String {
    ready.send(1);
    gate.recv();
    return payload;
}
fn second() -> i64 { yield(); return 42; }
fn later(ready: &mut Channel<i64>, gate: &mut Channel<i64>) -> Task<i64> {
    ready.recv();
    yield();
    gate.send(1);
    return spawn second();
}
fn main() {
    let ready = Channel<i64>::new();
    let gate = Channel<i64>::new();
    let (text, number) = join((match "kept:" + 7.to_string() { captured_argument0 => match ready { captured_argument1 => match gate { captured_argument2 => spawn (|| { let mut local_channel1=captured_argument1; let mut local_channel2=captured_argument2; first(captured_argument0, &mut local_channel1, &mut local_channel2) })() } } }), (match ready { captured_argument0 => match gate { captured_argument1 => (|| { let mut local_channel0=captured_argument0; let mut local_channel1=captured_argument1; later(&mut local_channel0, &mut local_channel1) })() } }));
    println(text);
    println(number);
}
"#,
        "kept:7\n42\n",
    );
}

#[test]
fn spawn_cfg_call_forms_keep_publication_in_lowered_ir() {
    use willow_compiler::ir::lowered::{LirInst, LirRvalue};
    let symbols = willow_compiler::semantic::ids::SymbolInterner::new();
    let _scope = symbols.enter();
    for (source, form) in [
        (
            "fn child(n: i64) -> i64 { yield(); return n; } fn run(flag: bool) { let t = spawn child(flag ? 1 : 2); t.join(); }",
            "direct",
        ),
        (
            "fn run(f: fn(i64) -> i64, flag: bool) { let t = spawn f(flag ? 1 : 2); t.join(); }",
            "indirect",
        ),
        (
            "class Worker { pub fn child(self, n: i64) -> i64 { yield(); return n; } } fn run(w: Worker, flag: bool) { let t = spawn w.child(flag ? 1 : 2); t.join(); }",
            "method",
        ),
        (
            "class Worker { pub static fn child(n: i64) -> i64 { yield(); return n; } } fn run(flag: bool) { let t = spawn Worker::child(flag ? 1 : 2); t.join(); }",
            "static",
        ),
    ] {
        let tokens = willow_compiler::lexer::Lexer::new(source)
            .tokenize()
            .unwrap();
        let (ast, errors) = willow_compiler::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{form}: {errors:?}");
        let (hir, errors) = willow_compiler::ir::lower::lower_program(&ast);
        assert!(errors.is_empty(), "{form}: {errors:?}");
        let lir = willow_compiler::ir::lowered::lower_program(&hir);
        let run = lir
            .functions
            .iter()
            .find(|f| f.name.is_free_named("run"))
            .unwrap();
        let calls: Vec<_> = run
            .blocks
            .iter()
            .flat_map(|b| &b.instrs)
            .filter_map(|inst| {
                if let LirInst::Compute { value, .. } = inst {
                    Some(value)
                } else {
                    None
                }
            })
            .collect();
        let publications = calls
            .iter()
            .filter(|call| {
                matches!(
                    (form, call),
                    ("direct", LirRvalue::StartTask { .. })
                        | ("indirect", LirRvalue::IndirectCall { spawn: true, .. })
                        | ("method", LirRvalue::MethodCall { spawn: true, .. })
                        | ("static", LirRvalue::StaticCall { spawn: true, .. })
                )
            })
            .count();
        assert_eq!(publications, 1, "{form}: {calls:?}");
    }
}

#[test]
fn spawn_cfg_generated_work_scales_with_arguments_and_sites() {
    use willow_compiler::ir::lowered::{LirInst, LirRvalue};
    let symbols = willow_compiler::semantic::ids::SymbolInterner::new();
    let _scope = symbols.enter();
    for (sites, arguments) in [(1, 1), (8, 1), (64, 1), (1, 8), (1, 64), (8, 8)] {
        let params = (0..arguments)
            .map(|i| format!("p{i}: i64"))
            .collect::<Vec<_>>()
            .join(",");
        let mut source =
            format!("fn child({params}) -> i64 {{ yield(); return p0; }} fn run(flag: bool) {{");
        for site in 0..sites {
            let args = (0..arguments)
                .map(|i| format!("flag ? {i} : {}", i + 1))
                .collect::<Vec<_>>()
                .join(",");
            source.push_str(&format!(
                "let t{site} = spawn child({args}); t{site}.join();"
            ));
        }
        source.push('}');
        let tokens = willow_compiler::lexer::Lexer::new(&source)
            .tokenize()
            .unwrap();
        let (ast, errors) = willow_compiler::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let (hir, errors) = willow_compiler::ir::lower::lower_program(&ast);
        assert!(errors.is_empty(), "{errors:?}");
        let lir = willow_compiler::ir::lowered::lower_program(&hir);
        let run = lir
            .functions
            .iter()
            .find(|f| f.name.is_free_named("run"))
            .unwrap();
        let instructions: Vec<_> = run.blocks.iter().flat_map(|b| &b.instrs).collect();
        let publications = instructions
            .iter()
            .filter(|i| {
                matches!(
                    i,
                    LirInst::Compute {
                        value: LirRvalue::StartTask { .. },
                        ..
                    }
                )
            })
            .count();
        assert_eq!(publications, sites);
        assert!(run.blocks.len() <= 4 * sites * arguments + 1);
        assert!(instructions.len() <= 30 * sites * (arguments + 1));
        println!(
            "sites={sites}, arguments={arguments}, publications={publications}, blocks={}, instructions={}",
            run.blocks.len(),
            instructions.len()
        );
    }
}
