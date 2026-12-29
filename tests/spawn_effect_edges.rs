#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

use willow_compiler::semantic::{
    call_graph::{CallGraph, CallSites},
    effects::{EffectProblem, RuntimeEffects},
    ids::FunctionId,
};

// Independent reachability oracle: a spawned edge never enters the parent's
// suspension path. Other effects still follow all edges.
#[test]
fn exhaustive_spawn_edge_suspension_reachability() {
    let symbols = willow_compiler::semantic::ids::SymbolInterner::new();
    let _scope = symbols.enter();
    for encoded in 0..81 {
        let mut rest = encoded;
        let mut edges = [[0; 2]; 2];
        let mut graph = CallGraph::default();
        for (caller, row) in edges.iter_mut().enumerate() {
            let mut sites = CallSites::default();
            for (callee, edge) in row.iter_mut().enumerate() {
                *edge = rest % 3;
                rest /= 3;
                if *edge != 0 {
                    sites.record_target(FunctionId::free(format!("f{callee}")), *edge == 2);
                }
            }
            graph.merge(FunctionId::free(format!("f{caller}")), sites);
        }
        for seeds in 0..4 {
            for effect in [RuntimeEffects::MAY_SUSPEND, RuntimeEffects::MAY_ALLOCATE] {
                let mut problem = EffectProblem::<usize>::new();
                for node in 0..2 {
                    let id = FunctionId::free(format!("f{node}"));
                    problem = problem.body(id);
                    if seeds & (1 << node) != 0 {
                        problem = problem.seed(id, effect, Some(node));
                    }
                }
                let facts = problem.solve(&graph);
                for root in 0..2 {
                    let mut seen = [false; 2];
                    let mut pending = vec![root];
                    let mut expected = false;
                    while let Some(node) = pending.pop() {
                        if std::mem::replace(&mut seen[node], true) {
                            continue;
                        }
                        expected |= seeds & (1 << node) != 0;
                        for (callee, &edge) in edges[node].iter().enumerate() {
                            if edge == 1 || (edge == 2 && effect != RuntimeEffects::MAY_SUSPEND) {
                                pending.push(callee);
                            }
                        }
                    }
                    let actual = facts
                        .get(&FunctionId::free(format!("f{root}")))
                        .unwrap()
                        .intersects(effect);
                    assert_eq!(
                        actual, expected,
                        "graph={encoded}, seeds={seeds}, root={root}, effect={effect:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn ordinary_call_wins_over_spawn_in_both_merge_orders() {
    let symbols = willow_compiler::semantic::ids::SymbolInterner::new();
    let _scope = symbols.enter();
    let target = FunctionId::free("leaf");
    for reverse in [false, true] {
        let mut first = CallSites::default();
        let mut second = CallSites::default();
        first.record_target(target, reverse);
        second.record_target(target, !reverse);
        first.merge(second);
        assert!(
            first
                .transmission_mask(&target)
                .contains(RuntimeEffects::MAY_SUSPEND)
        );
        assert_eq!(first.targets.len(), 1);
        assert!(first.spawned_only.is_empty());
    }
}

fn source_errors(source: &str) -> Vec<willow_compiler::diagnostics::Diagnostic> {
    let symbols = willow_compiler::semantic::ids::SymbolInterner::new();
    let _scope = symbols.enter();
    let tokens = willow_compiler::lexer::Lexer::new(source)
        .tokenize()
        .unwrap();
    let (program, parse_errors) = willow_compiler::parser::Parser::new(tokens).parse();
    assert!(parse_errors.is_empty(), "{parse_errors:?}");
    let mut checker = willow_compiler::semantic::TypeChecker::new();
    checker.set_enforce_send_sync(true);
    checker.check_program(&program);
    checker
        .errors
        .into_iter()
        .filter(|error| error.severity == willow_compiler::diagnostics::Severity::Error)
        .collect()
}

#[test]
fn spawned_wait_does_not_violate_parent_no_suspend_contract() {
    let errors = source_errors(
        "fn wait() { sleep(1); } @effects(no_suspend) fn parent() { spawn wait(); } fn main() { parent(); }",
    );
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn ordinary_wait_still_violates_parent_no_suspend_contract() {
    let errors = source_errors(
        "fn wait() { sleep(1); } @effects(no_suspend) fn parent() { spawn wait(); wait(); } fn main() { parent(); }",
    );
    assert!(
        errors
            .iter()
            .any(|error| error.code == willow_compiler::diagnostics::ErrorCode::E2610),
        "{errors:?}"
    );
}

#[test]
fn spawn_argument_wait_stays_in_parent() {
    let errors = source_errors(
        "fn operand() -> i64 { sleep(1); return 1; } fn work(n: i64) {} @effects(no_suspend) fn parent() { spawn work(operand()); } fn main() { parent(); }",
    );
    assert!(
        errors
            .iter()
            .any(|error| error.code == willow_compiler::diagnostics::ErrorCode::E2610),
        "{errors:?}"
    );
}

#[test]
fn spawned_function_value_wait_does_not_violate_parent_contract() {
    let errors = source_errors(
        "fn wait() { sleep(1); } @effects(no_suspend) fn parent() { let f = wait; spawn f(); } fn main() { parent(); }",
    );
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn builtin_wait_effects_respect_task_boundaries_and_user_shadows() {
    for builtin in ["sleep(1)", "yield()"] {
        for spawned in [false, true] {
            let prefix = if spawned { "spawn " } else { "" };
            let source = format!(
                "@effects(no_suspend) fn parent() {{ {prefix}{builtin}; }} fn main() {{ parent(); }}"
            );
            let errors = source_errors(&source);
            let violates = errors
                .iter()
                .any(|error| error.code == willow_compiler::diagnostics::ErrorCode::E2610);
            assert_eq!(violates, !spawned, "{source}: {errors:?}");
        }
    }
    for declaration in ["fn sleep(n: i64) {}", "fn yield() {}"] {
        let call = if declaration.contains("sleep") {
            "sleep(1)"
        } else {
            "yield()"
        };
        let source = format!(
            "{declaration} @effects(no_suspend) fn parent() {{ {call}; }} fn main() {{ parent(); }}"
        );
        let errors = source_errors(&source);
        assert!(errors.is_empty(), "{source}: {errors:?}");
    }
}

#[test]
fn mixed_builtin_wait_diagnostic_points_to_ordinary_call() {
    for body in ["spawn sleep(1); sleep(2);", "sleep(2); spawn sleep(1);"] {
        let source =
            format!("@effects(no_suspend) fn parent() {{ {body} }} fn main() {{ parent(); }}");
        let errors = source_errors(&source);
        let diagnostic = errors
            .iter()
            .find(|error| error.code == willow_compiler::diagnostics::ErrorCode::E2610)
            .expect("contract violation");
        let expected = source.find("sleep(2)").unwrap();
        assert!(
            diagnostic
                .labels
                .iter()
                .any(|label| label.span.start == expected
                    && label.message == "root operation `sleep`"),
            "{diagnostic:?}"
        );
    }
}

#[test]
fn select_timeout_requires_resolved_builtin_identity() {
    for declaration in [
        "fn sleep(ms: i64) {} fn main() { select { sleep(1) => {} } }",
        "fn main() { let sleep = |ms: i64| {}; select { sleep(1) => {} } }",
        "fn main(sleep: fn(i64) -> void) { select { sleep(1) => {} } }",
    ] {
        let errors = source_errors(declaration);
        assert!(
            errors
                .iter()
                .any(|error| error.code == willow_compiler::diagnostics::ErrorCode::E0102),
            "{errors:?}"
        );
    }
    assert!(source_errors("fn main() { select { sleep(1) => {} } }").is_empty());
}

#[test]
fn spawned_join_method_preserves_non_sync_handle_restriction() {
    let errors = source_errors(
        "fn leaf() -> i64 { yield(); return 9; } fn main() { let first = spawn leaf(); let waiter = spawn first.join(); }",
    );
    assert_eq!(
        errors
            .iter()
            .filter(|error| error.code == willow_compiler::diagnostics::ErrorCode::E2402)
            .count(),
        1,
        "{errors:?}"
    );
}

#[test]
fn spawned_variadic_join_preserves_operand_safety_and_parent_effects() {
    use willow_compiler::diagnostics::ErrorCode;

    for (call, captures) in [
        ("join(first)", 1),
        ("join(first, second)", 2),
        ("first.join()", 1),
        ("first.join_result()", 1),
    ] {
        for spawned in [false, true] {
            let source = format!(
                "enum Cancelled {{ Cancelled }} enum Result<T, E> {{ Ok(T), Err(E) }} \
                 fn leaf() -> i64 {{ yield(); return 9; }} \
                 @effects(no_suspend) fn parent(first: Task<i64>, second: Task<i64>) {{ \
                 {}{call}; }} fn main() {{}}",
                if spawned { "spawn " } else { "" },
            );
            let errors = source_errors(&source);
            assert_eq!(
                errors.iter().filter(|e| e.code == ErrorCode::E2402).count(),
                if spawned { captures } else { 0 },
                "{source}: {errors:?}"
            );
            assert_eq!(
                errors.iter().any(|e| e.code == ErrorCode::E2610),
                !spawned,
                "{source}: {errors:?}"
            );
            assert!(
                errors
                    .iter()
                    .all(|e| matches!(e.code, ErrorCode::E2402 | ErrorCode::E2610)),
                "{source}: {errors:?}"
            );
        }
    }

    // Argument evaluation still runs in the parent before publication.
    let errors = source_errors(
        "fn leaf() -> i64 { return 1; } \
         fn task() -> Task<i64> { yield(); return spawn leaf(); } \
         @effects(no_suspend) fn parent() { spawn join(task()); } fn main() {}",
    );
    assert!(
        errors.iter().any(|e| e.code == ErrorCode::E2402),
        "{errors:?}"
    );
    assert!(
        errors.iter().any(|e| e.code == ErrorCode::E2610),
        "{errors:?}"
    );
}

#[test]
fn spawned_variadic_join_cannot_escape_borrowed_payloads() {
    use willow_compiler::diagnostics::ErrorCode;

    for (declaration, initializer, argument, access) in [
        (
            "fn read(x: &i64) -> i64 { yield(); return x; }",
            "let x = 1;",
            "&x",
            "println(x);",
        ),
        (
            "fn read(x: Array<i64>) -> i64 { yield(); return x[0]; }",
            "let x = [1];",
            "x",
            "println(x[0]);",
        ),
    ] {
        for joined in [false, true] {
            // Even joining the wrapper later cannot turn an illegal sharing
            // of a Task handle into a valid task-boundary capture.
            let source = format!(
                "import std::collections::Array; {declaration} fn main() {{ \
                 {initializer} let t = spawn read({argument}); \
                 let j = spawn join(t); {} {access} j.join(); }}",
                if joined { "t.join();" } else { "" },
            );
            let errors = source_errors(&source);
            assert!(
                errors.iter().any(|e| e.code == ErrorCode::E2402),
                "{source}: {errors:?}"
            );
        }
        let source = format!(
            "import std::collections::Array; {declaration} fn main() {{ \
             {initializer} let t = spawn read({argument}); t.join(); {access} }}",
        );
        let errors = source_errors(&source);
        assert!(errors.is_empty(), "{source}: {errors:?}");
    }

    let errors = source_errors(
        "fn join(value: i64) -> i64 { return value; } \
         @effects(no_suspend) fn parent() { spawn join(1); } fn main() {}",
    );
    assert!(errors.is_empty(), "resolved user join: {errors:?}");
}

#[test]
fn task_registration_checks_actual_spawn_boundary() {
    use willow_compiler::diagnostics::ErrorCode;
    for (owner, operation) in [("TaskScope", "add"), ("CancellationToken", "attach")] {
        for spawned in [false, true] {
            let source = format!(
                "fn leaf() -> i64 {{ return 1; }} fn main() {{ \
                 let owner = {owner}::new(); let t = spawn leaf(); \
                 let registered = {}owner.{operation}(t); registered.join(); }}",
                if spawned { "spawn " } else { "" },
            );
            let errors = source_errors(&source);
            assert_eq!(
                errors.iter().filter(|e| e.code == ErrorCode::E2402).count(),
                usize::from(spawned),
                "{source}: {errors:?}"
            );
            assert!(
                errors.iter().all(|e| e.code == ErrorCode::E2402),
                "{source}: {errors:?}"
            );
        }
    }
}

#[test]
fn spawned_builtin_callbacks_check_the_actual_capture_type() {
    use willow_compiler::diagnostics::ErrorCode;
    for (value, method, parameter, result) in [
        ("Option::Some(1)", "map", "x: i64", "n + x"),
        (
            "Option::Some(1)",
            "and_then",
            "x: i64",
            "Option::Some(n + x)",
        ),
        ("Option::Some(1)", "or_else", "", "Option::Some(n)"),
        ("Result::Ok(1)", "map", "x: i64", "n + x"),
        ("Result::Err(1)", "map_err", "x: i64", "n + x"),
        ("Result::Ok(1)", "and_then", "x: i64", "Result::Ok(n + x)"),
        ("Result::Err(1)", "or_else", "x: i64", "Result::Ok(n + x)"),
    ] {
        let value_type = if value.starts_with("Option") {
            "Option<i64>"
        } else {
            "Result<i64, i64>"
        };
        let callback_result = if result.starts_with("Result") {
            format!("let output: Result<i64, i64> = {result}; return output;")
        } else {
            format!("return {result};")
        };
        for spawned in [false, true] {
            for mutable in [false, true] {
                let source = format!(
                    "enum Option<T> {{ Some(T), None }} enum Result<T, E> {{ Ok(T), Err(E) }} \
                     fn main() {{ let {}n = 4; let value: {value_type} = {value}; \
                     let callback = |{parameter}| {{ {} {callback_result} }}; \
                     let result = {}value.{method}(callback); {} println(n); }}",
                    if mutable { "mut " } else { "" },
                    if mutable { "n = n + 1;" } else { "" },
                    if spawned { "spawn " } else { "" },
                    if spawned { "result.join();" } else { "" },
                );
                let errors = source_errors(&source);
                assert_eq!(
                    errors.iter().filter(|e| e.code == ErrorCode::E2402).count(),
                    usize::from(spawned && mutable),
                    "{source}: {errors:?}"
                );
                assert!(
                    errors.iter().all(|e| e.code == ErrorCode::E2402),
                    "{source}: {errors:?}"
                );
            }
        }
    }
}

#[test]
fn spawned_builtin_transfers_preserve_exclusive_ownership_checks() {
    use willow_compiler::diagnostics::ErrorCode;
    for (setup, operation) in [
        ("let owner = Channel<Array<i64>>::with_capacity(1);", "send"),
        ("let owner = BlockingCell::new([0]);", "set"),
    ] {
        for reused in [false, true] {
            let source = format!(
                "import std::collections::Array; fn main() {{ {setup} let x = [1]; \
                 let t = spawn owner.{operation}(x); t.join(); {} }}",
                if reused { "println(x[0]);" } else { "" },
            );
            let errors = source_errors(&source);
            if reused {
                assert!(
                    errors.iter().any(|e| e.code == ErrorCode::E2408),
                    "{source}: {errors:?}"
                );
            } else {
                assert!(errors.is_empty(), "{source}: {errors:?}");
            }
        }
    }

    // Shared-reader cells require a Sync payload even for their write entry.
    let errors = source_errors(
        "import std::collections::Array; fn main() { let owner = BlockingRwCell::new([0]); \
         let t = spawn owner.write([1]); t.join(); }",
    );
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].code, ErrorCode::E2402, "{errors:?}");
    assert!(source_errors("fn main() { let owner = BlockingRwCell::new(0); let t = spawn owner.write(1); t.join(); }").is_empty());

    for (owner, read) in [("BlockingCell", "get"), ("BlockingRwCell", "read")] {
        for prefix in ["", "spawn "] {
            let source = format!(
                "fn main() {{ let owner = {owner}::new(1); let value = {prefix}owner.{read}(); }}"
            );
            let errors = source_errors(&source);
            assert!(errors.is_empty(), "{source}: {errors:?}");
        }
    }

    // Reading a mutable payload still escapes the cell's protection, whether
    // the read itself executes in this task or in a child.
    for prefix in ["", "spawn "] {
        let errors = source_errors(&format!(
            "import std::collections::Array; fn main() {{ let owner = BlockingCell::new([0]); \
             let value = {prefix}owner.get(); }}",
        ));
        assert!(
            errors.iter().any(|e| e.code == ErrorCode::E2408),
            "{errors:?}"
        );
    }
}

#[test]
fn free_join_completes_owned_payload_loans_in_argument_order() {
    for body in [
        "let t = spawn read(x); join(t); println(x[0]);",
        "let y = [2]; let a = spawn read(x); let b = spawn read(y); join(a, b); println(x[0] + y[0]);",
        "let t = spawn read(x); let j = spawn value(join(t)); println(x[0]); j.join();",
        "let t = spawn read(x); let j = spawn value(t.join()); println(x[0]); j.join();",
        "let scope = TaskScope::new(); scope.add(spawn read(x)); join(scope.finish()); println(x[0]);",
    ] {
        let source = format!(
            "import std::collections::Array; fn read(x: Array<i64>) -> i64 {{ yield(); return x[0]; }} fn value(x: i64) -> i64 {{ return x; }} fn main() {{ let x = [1]; {body} }}"
        );
        let errors = source_errors(&source);
        assert!(errors.is_empty(), "{source}: {errors:?}");
    }
}

#[test]
fn enum_construction_cannot_bypass_spawn_capture_contracts() {
    use willow_compiler::diagnostics::ErrorCode;
    for (declaration, constructor, result) in [
        (
            "enum Option<T> { Some(T), None }",
            "Option::Some",
            "Option<Array<i64>>",
        ),
        (
            "enum Option<T> { Some(T), None }",
            "Some",
            "Option<Array<i64>>",
        ),
        (
            "enum Wrapped { Item(Array<i64>) }",
            "Wrapped::Item",
            "Wrapped",
        ),
        (
            "enum Wrapped<T> { Item(T) }",
            "Wrapped::Item",
            "Wrapped<Array<i64>>",
        ),
    ] {
        for spawned in [false, true] {
            let annotation = if spawned {
                format!("Task<{result}>")
            } else {
                result.to_owned()
            };
            let source = format!(
                "import std::collections::Array; {declaration} fn main() {{ let x = [1]; \
                 let value: {annotation} = {}{constructor}(x); x[0] = 2; {} }}",
                if spawned { "spawn " } else { "" },
                if spawned { "value.join();" } else { "" },
            );
            let errors = source_errors(&source);
            assert_eq!(
                errors.iter().filter(|e| e.code == ErrorCode::E2402).count(),
                usize::from(spawned),
                "{source}: {errors:?}"
            );
            assert!(
                errors.iter().all(|e| e.code == ErrorCode::E2402),
                "{source}: {errors:?}"
            );
        }
    }
    for constructor in ["Some", "Option::Some"] {
        let errors = source_errors(&format!(
            "enum Option<T> {{ Some(T), None }} fn main() {{ let value: Option<i64> = spawn {constructor}(1); }}"
        ));
        assert!(
            errors.iter().any(|e| e.code == ErrorCode::E0201),
            "{errors:?}"
        );
    }
}

#[test]
fn indirect_spawn_checks_arguments_as_well_as_the_callable() {
    use willow_compiler::diagnostics::ErrorCode;
    for spawned in [false, true] {
        let source = format!(
            "fn run(f: &mut fn() -> i64) -> i64 {{ return f(); }} fn main() {{ \
             let mut x = 1; let mut callback = || {{ x = x + 1; return x; }}; let invoke = run; \
             let value = {}invoke(&mut callback); {} println(x); }}",
            if spawned { "spawn " } else { "" },
            if spawned { "value.join();" } else { "" },
        );
        let errors = source_errors(&source);
        assert_eq!(
            errors.iter().filter(|e| e.code == ErrorCode::E2402).count(),
            usize::from(spawned),
            "{source}: {errors:?}"
        );
        assert_eq!(
            errors.iter().filter(|e| e.code == ErrorCode::E1707).count(),
            usize::from(spawned),
            "{source}: {errors:?}"
        );
        assert!(
            errors
                .iter()
                .all(|e| matches!(e.code, ErrorCode::E2402 | ErrorCode::E1707)),
            "{source}: {errors:?}"
        );

        let source = format!(
            "import std::collections::Array; fn read(x: Array<i64>) {{ yield(); println(x[0]); }} \
             fn main() {{ let x = [1]; let f = read; {}f(x); x[0] = 2; {} }}",
            if spawned { "let child = spawn " } else { "" },
            if spawned { "child.join();" } else { "" },
        );
        let errors = source_errors(&source);
        if spawned {
            assert_eq!(errors.len(), 1, "{source}: {errors:?}");
            assert!(
                errors.iter().all(|e| e.code == ErrorCode::E2408),
                "{source}: {errors:?}"
            );
            assert!(
                errors
                    .iter()
                    .any(|e| e.message.contains("statically known callee")),
                "{errors:?}"
            );
            assert!(
                !errors
                    .iter()
                    .any(|e| e.message.contains("unavailable until")),
                "{errors:?}"
            );
        } else {
            assert!(errors.is_empty(), "{source}: {errors:?}");
        }
    }
    assert!(source_errors("fn run(f: fn() -> i64) -> i64 { return f(); } fn main() { let x = 1; let callback = || x; let invoke = run; let child = spawn invoke(callback); child.join(); }").is_empty());
}
