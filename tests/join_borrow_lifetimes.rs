#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

use willow_compiler::diagnostics::{Diagnostic, ErrorCode, Severity};

fn diagnostics(source: &str) -> Vec<Diagnostic> {
    let symbols = willow_compiler::semantic::ids::SymbolInterner::new();
    let _scope = symbols.enter();
    let tokens = willow_compiler::lexer::Lexer::new(source)
        .tokenize()
        .unwrap();
    let (program, errors) = willow_compiler::parser::Parser::new(tokens).parse();
    assert!(errors.is_empty(), "{source}: {errors:?}");
    let mut checker = willow_compiler::semantic::TypeChecker::new();
    checker.check_module_program(&program);
    let mut errors: Vec<_> = checker
        .errors
        .iter()
        .filter(|error| error.severity == Severity::Error)
        .cloned()
        .collect();
    errors.extend(willow_compiler::semantic::async_borrows::check(
        &program,
        &checker.expr_types,
        &checker.reference_arg_modes,
        &checker.builtin_calls,
    ));
    errors
}

fn source(body: &str) -> String {
    format!(
        "fn read(x: &i64) -> i64 {{ yield(); return x; }} fn write(x: &mut i64) -> i64 {{ yield(); x = 2; return x; }} fn take(v: i64) {{}} fn after(v: i64, x: &mut i64) {{ x = v; }} fn before(x: &mut i64, v: i64) {{ x = v; }} fn test(flag: bool) -> i64 {{ let mut x = 1; {body} return 0; }} fn main() {{}}"
    )
}

#[test]
fn nested_joins_discharge_after_their_expression_executes() {
    for body in [
        "let t = spawn read(&x); println(t.join());",
        "let t = spawn read(&x); println(join(t));",
        "let a = spawn read(&x); let b = spawn read(&x); let values = join(a, b);",
        "println(join(spawn read(&x)));",
        "let values = join(spawn read(&x), spawn read(&x));",
        "let t = spawn read(&x); take(1 + t.join());",
        "let t = spawn read(&x); let v = 1 + t.join();",
        "let t = 7; if flag { let t = spawn read(&x); let v = 1 + t.join(); take(v); } take(t);",
        "let t = spawn read(&x); return 1 + t.join();",
        "let t = spawn read(&x); if t.join() == 1 { return 1; }",
        "let t = spawn read(&x); let v = t.join() > 0 && flag;",
        "let t = spawn read(&x); let v = t.join() > 0 ? 1 : 2;",
        "let t = spawn read(&x); match t.join() { _ => {} }",
        "let t = spawn read(&x); match t.join_result() { _ => {} }",
        "let t = spawn write(&mut x); after(t.join(), &mut x);",
        "let t = spawn read(&x); take(t.join()); write(&mut x);",
        "let t = spawn read(&x); let v = flag && t.join() > 0; t.join();",
        "if flag { let t = spawn read(&x); println(t.join()); }",
        "let f = || { let y = 1; let t = spawn read(&y); println(t.join()); };",
    ] {
        let errors = diagnostics(&source(body));
        assert!(errors.is_empty(), "{body}: {errors:?}");
    }
}

#[test]
fn joining_in_initializer_does_not_permit_same_block_redeclaration() {
    let errors = diagnostics(&source("let t = spawn read(&x); let t = 1 + t.join();"));
    assert_eq!(
        errors.iter().map(|error| error.code).collect::<Vec<_>>(),
        vec![ErrorCode::E0351],
        "{errors:?}"
    );
}

#[test]
fn conditional_or_deferred_joins_do_not_discharge_outer_tasks() {
    for body in [
        "let t = spawn read(&x); let v = flag && t.join() > 0;",
        "let t = spawn read(&x); let v = flag && join(t) > 0;",
        "let t = spawn read(&x); let v = flag || t.join() > 0;",
        "let t = spawn read(&x); let v = flag ? t.join() : 0;",
        "let t = spawn read(&x); let v = flag ? 0 : t.join();",
        "let t = spawn read(&x); let v = match flag { true => t.join(), false => 0 };",
        "let t = spawn read(&x); if flag { println(t.join()); }",
        "let t = spawn read(&x); while flag { println(t.join()); }",
        "let t = spawn read(&x); defer { println(t.join()); }",
        "let t = spawn read(&x); defer println(t.join());",
        "let t = spawn read(&x); let f = || t.join();",
        "let t = spawn read(&x); let f = || { println(t.join()); };",
        "let t = spawn read(&x); let f = || t.join(); t.join();",
        "let t = spawn read(&x); let t = 1;",
        "let t = spawn read(&x); defer { println(t.join()); } t.join();",
    ] {
        let errors = diagnostics(&source(body));
        assert!(
            errors.iter().any(|error| error.code == ErrorCode::E1708),
            "{body}: {errors:?}"
        );
    }
}

#[test]
fn outstanding_loans_remain_until_the_join_runs() {
    for body in [
        "let t = spawn write(&mut x); before(&mut x, t.join());",
        "let t = spawn write(&mut x); let values = join(t, spawn write(&mut x));",
        "let values = join(spawn write(&mut x), spawn write(&mut x));",
        "let t = spawn write(&mut x); write(&mut x); t.join();",
        "let t = spawn write(&mut x); let v = flag && t.join() > 0; write(&mut x); t.join();",
        "let t = spawn read(&x); let v = flag ? t.join() : 0; write(&mut x); t.join();",
    ] {
        let errors = diagnostics(&source(body));
        assert!(
            errors.iter().any(|error| error.code == ErrorCode::E1706),
            "{body}: {errors:?}"
        );
    }
}

#[test]
fn joined_result_propagation_runs_before_exit_check() {
    let errors = diagnostics(
        "enum Result<T, E> { Ok(T), Err(E) } fn read(x: &i64) -> Result<i64, String> { yield(); return Result::Ok(x); } fn test() -> Result<i64, String> { let x = 1; let t = spawn read(&x); return Result::Ok(t.join()?); } fn main() {}",
    );
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn an_earlier_propagation_cannot_assume_a_later_join() {
    let errors = diagnostics(
        "enum Result<T, E> { Ok(T), Err(E) } fn read(x: &i64) -> i64 { yield(); return x; } fn failed() -> Result<i64, String> { return Result::Err(\"stop\"); } fn test() -> Result<i64, String> { let x = 1; let t = spawn read(&x); return Result::Ok(failed()? + t.join()); } fn main() {}",
    );
    assert!(
        errors.iter().any(|error| error.code == ErrorCode::E1708),
        "{errors:?}"
    );
    assert!(
        errors.iter().all(|error| error.code == ErrorCode::E1708),
        "{errors:?}"
    );
}

#[test]
fn cleanup_local_task_borrows_require_a_definite_join() {
    let errors = diagnostics(&source(
        "defer { let y = 1; let t = spawn read(&y); println(t.join()); }",
    ));
    assert!(errors.is_empty(), "{errors:?}");
    for body in [
        "defer { let y = 1; let t = spawn read(&y); }",
        "defer { let y = 1; let t = spawn read(&y); if flag { println(t.join()); } }",
    ] {
        let errors = diagnostics(&source(body));
        assert!(
            errors.iter().any(|error| error.code == ErrorCode::E1708),
            "{body}: {errors:?}"
        );
        assert!(
            errors.iter().all(|error| error.code == ErrorCode::E1708),
            "{body}: {errors:?}"
        );
    }
}

#[test]
fn child_joins_and_registration_do_not_discharge_parent_reference_loans() {
    for body in [
        "let t = spawn read(&x); let j = spawn join(t); j.join();",
        "let t = spawn read(&x); let j = spawn t.join(); j.join();",
        "let t = spawn read(&x); let j = spawn t.join_result(); j.join();",
        "let j = spawn join(spawn read(&x)); j.join();",
        "let s = TaskScope::new(); let t = spawn read(&x); spawn s.add(t); s.finish().join();",
        "let s = TaskScope::new(); s.add(spawn read(&x)); let j = spawn s.finish(); j.join();",
        "let s = TaskScope::new(); s.add(spawn read(&x)); let j = spawn join(s.finish()); j.join();",
        "let token = CancellationToken::new(); let t = spawn read(&x); spawn token.attach(t);",
    ] {
        let errors = diagnostics(&source(body));
        assert!(
            errors.iter().any(|error| error.code == ErrorCode::E1708),
            "{body}: {errors:?}"
        );
    }
}

#[test]
fn parent_argument_joins_complete_before_child_publication() {
    for body in [
        "let t = spawn read(&x); let j = spawn take(t.join()); write(&mut x); j.join();",
        "let t = spawn read(&x); let j = spawn take(join(t)); write(&mut x); j.join();",
        "let s = TaskScope::new(); s.add(spawn read(&x)); s.finish().join(); write(&mut x);",
        "let s = TaskScope::new(); s.add(spawn read(&x)); join(s.finish()); write(&mut x);",
    ] {
        let errors = diagnostics(&source(body));
        assert!(errors.is_empty(), "{body}: {errors:?}");
    }
}
