#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

#[allow(
    dead_code,
    reason = "Reuse the native GC-stress harness for focused lifetime checks"
)]
#[path = "integration/support.rs"]
mod support;

use willow_compiler::ir::lowered::{LirFunction, LirInst, LirLocalId};

fn inspect(source: &str, inspect: impl FnOnce(&LirFunction)) {
    let symbols = willow_compiler::semantic::ids::SymbolInterner::new();
    let _scope = symbols.enter();
    let tokens = willow_compiler::lexer::Lexer::new(source)
        .tokenize()
        .unwrap();
    let (ast, errors) = willow_compiler::parser::Parser::new(tokens).parse();
    assert!(errors.is_empty(), "{errors:?}");
    let (hir, errors) = willow_compiler::ir::lower::lower_program(&ast);
    assert!(errors.is_empty(), "{errors:?}");
    let lir = willow_compiler::ir::lowered::lower_program(&hir);
    inspect(
        lir.functions
            .iter()
            .find(|f| f.name.is_free_named("main"))
            .unwrap(),
    );
}

fn clear_count(function: &LirFunction, local: LirLocalId) -> usize {
    function.blocks.iter().flat_map(|block| &block.instrs).filter(|instruction| {
        matches!(instruction, LirInst::ClearScopeRoots { locals } if locals.contains(&local))
    }).count()
}

#[test]
fn source_roots_clear_at_last_use_with_linear_store_counts() {
    for count in [1, 8, 64, 256] {
        let mut source = String::from("class Payload { pub value: i64; } fn main() {");
        for i in 0..count {
            source.push_str(&format!(
                "let p{i} = new Payload({i}); yield(); println(p{i}.value);"
            ));
        }
        source.push_str("yield(); }");
        inspect(&source, |main| {
            let roots: Vec<_> = main
                .locals
                .iter()
                .filter(|l| !l.synthetic && l.name.starts_with('p'))
                .collect();
            assert_eq!(roots.len(), count);
            for root in roots {
                assert_eq!(
                    clear_count(main, root.id),
                    1,
                    "one last-use clear without a duplicate lexical store for {}",
                    root.name
                );
            }
        });
    }
}

#[test]
fn task_borrows_and_cleanup_captures_keep_lexical_roots() {
    for use_site in [
        "let t = spawn read(&p); t.join();",
        "defer { println(p); }",
        "let t = spawn read(&p); if true { t.join(); } else { yield(); }",
    ] {
        inspect(
            &format!(
                "fn read(x: &String) -> String {{ yield(); return x; }} fn main() {{ let p: String = \"kept\"; {use_site} yield(); }}"
            ),
            |main| {
                let p = main.locals.iter().find(|l| l.name == "p").unwrap();
                assert_eq!(clear_count(main, p.id), 1, "{use_site}");
            },
        );
    }
}

#[test]
fn ordinary_borrows_finish_before_last_use_clear() {
    inspect(
        "fn read(x: &String) -> String { yield(); return x; } fn main() { let p: String = \"kept\"; println(read(&p)); yield(); }",
        |main| {
            let p = main.locals.iter().find(|l| l.name == "p").unwrap();
            assert_eq!(clear_count(main, p.id), 1);
        },
    );
}

#[test]
fn branch_without_a_read_gets_an_edge_clear() {
    inspect(
        "fn choose() -> bool { yield(); return true; } fn main() { let p: String = \"kept\"; if choose() { println(p); } else { yield(); } yield(); }",
        |main| {
            let p = main.locals.iter().find(|l| l.name == "p").unwrap();
            assert_eq!(
                clear_count(main, p.id),
                2,
                "read branch and dead edge both clear before their next wait"
            );
        },
    );
}

#[test]
fn owned_parameters_clear_at_last_use_without_clearing_reference_parameters() {
    for count in [1, 8, 64, 256] {
        let parameters = (0..count)
            .map(|i| format!("p{i}: String"))
            .collect::<Vec<_>>()
            .join(", ");
        let reads = (0..count)
            .map(|i| format!("println(p{i});"))
            .collect::<String>();
        for body in [String::from("yield();"), format!("{reads} yield();")] {
            inspect(&format!("fn main({parameters}) {{ {body} }}"), |main| {
                let parameters: Vec<_> = main.locals.iter().filter(|l| l.parameter).collect();
                assert_eq!(parameters.len(), count);
                for parameter in parameters {
                    assert_eq!(clear_count(main, parameter.id), 1);
                }
            });
        }
    }
    for body in ["println(p); yield();", "yield();"] {
        inspect(&format!("fn main(p: &String) {{ {body} }}"), |main| {
            let p = main.locals.iter().find(|l| l.name == "p").unwrap();
            assert_eq!(clear_count(main, p.id), 0);
        });
    }
}

#[test]
fn gc_dead_value_parameters_release_payload_before_unrelated_wait() {
    for (use_value, call, read) in [
        ("println(value.len());", "consume", true),
        ("", "consume", false),
        ("println(value.len());", "indirect", true),
        (
            "if true { println(value.len()); } else { yield(); }",
            "consume",
            true,
        ),
        (
            "if false { println(value.len()); } else { yield(); }",
            "consume",
            false,
        ),
    ] {
        let source = format!(
            r#"
fn payload() -> String {{
    let mut value = "x";
    for i in 0..20 {{ value = value + value; }}
    return value;
}}
class Signals {{ pub ready:Channel<i64>; pub hold:Channel<i64>; }}
fn consume(value: String, signals:&mut Signals) {{
    let ready=signals.ready;let hold=signals.hold;
    {use_value}
    ready.send(1);
    hold.recv();
}}
fn main() {{
    let ready = Channel<i64>::new();
    let hold = Channel<i64>::new();
    let indirect = consume;
    let mut signals=new Signals(ready,hold);
    let task = spawn {call}(payload(), &mut signals);
    ready.recv();
    gc_collect(); gc_collect();
    println(gc_allocated_bytes() < 65536);
    hold.send(1);
    task.join();
}}
"#
        );
        // Debug builds keep parameters readable by a debugger for the whole
        // body, so last-use release is a release-build property.
        let (output, ok) =
            support::compile_and_run_release_with_env(&source, &[("WILLOW_WORKERS", "1")]);
        assert!(ok, "{output}");
        let expected = if read { "1048576\ntrue\n" } else { "true\n" };
        assert_eq!(output, expected, "{call} / {use_value}");
    }
}

#[test]
fn gc_parameter_cleanup_borrows_and_reused_captures_remain_live() {
    for body in [
        "defer { println(value.len()); } ready.send(1); hold.recv();",
        "let mut child_signals=new Signals(ready,hold);let task = spawn reader(&value, &mut child_signals); task.join();",
    ] {
        let source = format!(
            r#"
fn payload() -> String {{
    let mut value = "x";
    for i in 0..20 {{ value = value + value; }}
    return value;
}}
fn reader(value: &String, signals:&mut Signals) {{
    let ready=signals.ready;let hold=signals.hold;
    ready.send(1); hold.recv(); println(value.len());
}}
class Signals {{ pub ready:Channel<i64>; pub hold:Channel<i64>; }}
fn consume(value: String, signals:&mut Signals) {{
    let ready=signals.ready;let hold=signals.hold; {body} }}
fn main() {{
    let ready = Channel<i64>::new();
    let hold = Channel<i64>::new();
    let mut signals=new Signals(ready,hold);
    let task = spawn consume(payload(), &mut signals);
    ready.recv();
    gc_collect(); gc_collect();
    println(gc_allocated_bytes() >= 1048576);
    hold.send(1); task.join();
    let captured = "kept:" + 7.to_string();
    let read = || {{ yield(); println(captured); }};
    read(); gc_collect(); read();
}}
"#
        );
        let (output, ok) = support::compile_and_run_gc_stress(&source);
        assert!(ok, "{output}");
        assert_eq!(output, "true\n1048576\nkept:7\nkept:7\n", "{body}");
    }
}

#[test]
fn gc_source_roots_cross_waits_mutable_borrows_and_cleanup_edges() {
    let source = r#"
        fn read(x: &String) -> String { let noise = "allocation:" + x; yield(); return x; }
        fn change(x: &mut String) { yield(); x = x + "!"; yield(); }
        fn run(yes: bool) {
            let mut p = "kept:" + yes.to_string();
            if yes { println(read(&p)); } else { yield(); }
            change(&mut p);
            defer { yield(); println(p); }
            let task = spawn read(&p);
            println(task.join());
        }
        fn edge(yes: bool) {
            let p = "edge:" + yes.to_string();
            if yes { println(read(&p)); } else { yield(); }
            yield();
        }
        fn via(x: String) -> String { return read(&x); }
        fn via_other(x: String) -> String { yield(); return read(&x); }
        fn indirect(yes: bool) {
            let reader = yes ? via : via_other;
            let p = "indirect:" + yes.to_string();
            println(reader(p));
            let task = spawn reader(p);
            println(task.join());
        }
        fn main() { run(true); run(false); edge(true); edge(false); indirect(true); indirect(false); }
    "#;
    let (output, ok) = support::compile_and_run_gc_stress(source);
    assert!(ok, "{output}");
    assert_eq!(
        output,
        "kept:true\nkept:true!\nkept:true!\nkept:false!\nkept:false!\nedge:true\nindirect:true\nindirect:true\nindirect:false\nindirect:false\n"
    );
}
