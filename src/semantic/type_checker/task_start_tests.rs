//! Colorless calls return ordinary values; only `spawn` creates a task.
//! These are checker/parser perspectives. Runtime task identities, operand
//! evaluation order and scheduler behavior need execution tests as well.

use super::{ErrorCode, TypeChecker, check_source};
use crate::diagnostics::{Diagnostic, Severity};

const WORK: &str = "fn work(n: i64) -> i64 { return n + 1; } \
    fn plain(n: i64) -> i64 { return n; } \
    class Svc { pub n: i64; pub init(self) { self.n = 1; } \
        pub fn run(self) -> i64 { return self.n; } \
        pub static fn make() -> i64 { return 2; } \
        pub static fn count() -> i64 { return 3; } \
        pub fn size(self) -> i64 { return self.n; } } \
    fn pass<T>(value: T) -> T { return value; }";

#[test]
fn task_start_capture_work_is_linear_and_each_path_checks_once() {
    for count in [1, 16, 64, 256] {
        let body = (0..count)
            .map(|n| {
                format!(
                    "let a{n} = spawn work(1, 2, 3); a{n}.join(); \
             let b{n} = spawn indirect(1, 2, 3); b{n}.join(); \
             let c{n}: Task<Option<i64>> = spawn Some(1); c{n}.join(); \
             work(1, 2, 3); indirect(1, 2, 3);"
                )
            })
            .collect::<String>();
        let source = format!(
            "enum Option<T> {{ Some(T), None }} fn work(a: i64, b: i64, c: i64) -> i64 {{ return a + b + c; }} \
             fn main() {{ let indirect = work; {body} }}"
        );
        let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
        let (program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let mut checker = TypeChecker::new();
        checker.set_enforce_send_sync(true);
        super::send_sync::SPAWN_CAPTURE_WORK.with(|work| work.set((0, 0)));
        checker.check_program(&program);
        assert!(
            !checker.errors.iter().any(|e| e.severity == Severity::Error),
            "{:?}",
            checker.errors
        );
        assert_eq!(checker.local.spawned_calls.len(), count * 3);
        assert_eq!(checker.local.checked_spawn_captures.len(), count * 2);
        super::send_sync::SPAWN_CAPTURE_WORK
            .with(|work| assert_eq!(work.get(), (count * 6, count)));
    }
}

fn diagnostics(body: &str) -> (String, Vec<Diagnostic>) {
    let imports = if body.contains("Array<") {
        "import std::collections::Array;"
    } else {
        ""
    };
    let source = format!("{imports} {WORK} fn main() {{ {body} }}");
    let diagnostics = check_source(&source);
    (source, diagnostics)
}

fn codes(diagnostics: &[Diagnostic]) -> Vec<ErrorCode> {
    diagnostics.iter().map(|d| d.code).collect()
}

fn assert_clean(body: &str) {
    let (_, found) = diagnostics(body);
    assert!(found.is_empty(), "{body}: {found:?}");
}

fn assert_source_clean(source: &str) {
    let found = check_source(source);
    assert!(found.is_empty(), "{source}: {found:?}");
}

/// Parse only: removed syntax must not silently reach semantic checking.
fn parse_errors(source: &str) -> Vec<Diagnostic> {
    let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
    crate::parser::Parser::new(tokens).parse().1
}

/// Apply every edit in the diagnostic, back to front.
fn apply_fixes(source: &str, diagnostics: &[Diagnostic]) -> String {
    let mut fixes: Vec<_> = diagnostics
        .iter()
        .flat_map(|d| &d.fix_suggestions)
        .collect();
    fixes.sort_by_key(|fix| std::cmp::Reverse(fix.span.start));
    let mut out = source.to_owned();
    for fix in fixes {
        out.replace_range(fix.span.start..fix.span.end, &fix.replacement);
    }
    out
}

fn checked_boundaries(source: &str) -> Vec<Diagnostic> {
    let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
    let (program, errors) = crate::parser::Parser::new(tokens).parse();
    assert!(errors.is_empty(), "{errors:?}");
    let mut checker = TypeChecker::new();
    checker.set_enforce_send_sync(true);
    checker.check_program(&program);
    checker.errors
}

#[test]
fn task_start_ordinary_free_call_returns_value() {
    assert_clean("let value: i64 = work(1); println(value);");
}

#[test]
fn task_start_ordinary_method_and_static_calls_return_values() {
    assert_clean(
        "let s = new Svc(); let a: i64 = s.run(); let b: i64 = Svc::make(); println(a + b);",
    );
}

#[test]
fn task_start_generic_calls_keep_their_value_types() {
    assert_clean("let a: i64 = pass(3); let b: i64 = pass<i64>(4); println(a + b);");
}

#[test]
fn task_start_parenthesized_receiver_keeps_ordinary_call_semantics() {
    assert_clean("let n: i64 = (new Svc()).run(); println(n);");
}

#[test]
fn task_start_ordinary_call_value_positions_need_no_task_operator() {
    for body in [
        "let values: Array<i64> = [work(1), work(2)]; println(values[0]);",
        "let f = || { return work(1); }; let n: i64 = f(); println(n);",
        "let n: i64 = match true { true => work(1), false => work(2) }; println(n);",
        "let n: i64 = plain(work(1)); println(n);",
    ] {
        assert_clean(body);
    }
    assert_source_clean(&format!("{WORK} fn main() -> i64 {{ return work(1); }}"));
}

#[test]
fn task_start_ordinary_call_does_not_implicitly_produce_task() {
    let (_, found) = diagnostics("let task: Task<i64> = work(1); task.join();");
    assert!(
        found.iter().any(|d| d.severity == Severity::Error),
        "{found:?}"
    );
    assert!(
        !found.iter().any(|d| d.code == ErrorCode::W0803),
        "{found:?}"
    );
}

#[test]
fn task_start_cpu_function_can_be_called_or_spawned() {
    assert_clean(
        "let direct: i64 = plain(1); let task: Task<i64> = spawn plain(2); let value: i64 = task.join(); println(direct + value);",
    );
}

#[test]
fn task_start_spawned_methods_and_static_calls_have_task_types() {
    assert_clean(
        "let s = new Svc(); let a: Task<i64> = spawn s.run(); let b: Task<i64> = spawn Svc::count(); println(a.join() + b.join());",
    );
}

#[test]
fn task_start_spawned_generic_calls_have_task_types() {
    assert_clean(
        "let a: Task<i64> = spawn pass(3); let b: Task<String> = spawn pass<String>(\"ok\"); println(a.join()); println(b.join());",
    );
}

#[test]
fn task_start_generic_spawn_infers_from_the_inner_task_result() {
    for body in [
        "let task: Task<Array<i64>> = spawn pass([]); println(task.join().len());",
        "let task: Task<Array<i64>> = if true { spawn pass([]) } else { spawn pass([1]) }; println(task.join().len());",
        "let inner = spawn work(1); let outer: Task<Task<i64>> = spawn pass(inner); println(outer.join().join());",
    ] {
        assert_clean(body);
    }
    assert_source_clean(
        "import std::collections::Array; class Echo<T> { pub static fn pass(value: T) -> T { return value; } } fn main() { let t: Task<Array<i64>> = spawn Echo<Array<i64>>::pass([]); println(t.join().len()); }",
    );
}

#[test]
fn task_start_contextual_generic_spawn_checks_task_local_captures() {
    let source = "fn invoke<T>(f: fn() -> T) -> T { return f(); } fn main() { let mut n = 0; let f = || { n = n + 1; return n; }; let task: Task<i64> = spawn invoke(f); println(task.join()); }";
    let found = checked_boundaries(source);
    assert!(
        found.iter().any(|d| d.code == ErrorCode::E2402),
        "{found:?}"
    );
}

#[test]
fn task_start_function_value_supports_direct_and_spawned_calls() {
    assert_clean(
        "let f: fn(i64) -> i64 = work; let a: i64 = f(1); let task: Task<i64> = spawn f(2); println(a + task.join());",
    );
}

#[test]
fn task_start_closure_supports_direct_and_spawned_calls() {
    assert_clean(
        "let f: fn(i64) -> i64 = |n| n + 1; let a: i64 = f(1); let task: Task<i64> = spawn f(2); println(a + task.join());",
    );
}

#[test]
fn task_start_virtual_targets_keep_declared_result_type() {
    assert_source_clean(
        "open class Base { pub open fn run(self) -> i64 { return 1; } } class Child extends Base { pub override fn run(self) -> i64 { yield(); return 2; } } fn main() { let b: Base = new Child(); let a: i64 = b.run(); let t: Task<i64> = spawn b.run(); println(a + t.join()); }",
    );
}

#[test]
fn task_start_interface_targets_keep_declared_result_type() {
    assert_source_clean(
        "interface Worker { fn run(self) -> i64; } class Local implements Worker { pub fn run(self) -> i64 { yield(); return 2; } } fn main() { let w: Worker = new Local(); let a: i64 = w.run(); let t: Task<i64> = spawn w.run(); println(a + t.join()); }",
    );
}

#[test]
fn task_start_task_returning_function_is_not_implicitly_joined() {
    assert_source_clean(&format!(
        "{WORK} fn start() -> Task<i64> {{ return spawn work(1); }} fn main() {{ let task: Task<i64> = start(); let n: i64 = task.join(); println(n); }}"
    ));
}

#[test]
fn task_start_spawning_task_returning_function_does_not_flatten() {
    assert_source_clean(&format!(
        "{WORK} fn start() -> Task<i64> {{ return spawn work(1); }} fn main() {{ let outer: Task<Task<i64>> = spawn start(); let inner: Task<i64> = outer.join(); let n: i64 = inner.join(); println(n); }}"
    ));
}

#[test]
fn task_start_task_returning_override_preserves_nested_result() {
    assert_source_clean(
        "fn work() -> i64 { return 1; } open class Base { pub open fn start(self) -> Task<i64> { return spawn work(); } } class Child extends Base { pub override fn start(self) -> Task<i64> { return spawn work(); } } fn main() { let b: Base = new Child(); let direct: Task<i64> = b.start(); println(direct.join()); let outer: Task<Task<i64>> = spawn b.start(); println(outer.join().join()); }",
    );
}

#[test]
fn task_start_transitive_waits_and_recursion_have_no_color() {
    assert_source_clean(
        "fn wait_value(n: i64) -> i64 { sleep(1); return n; } fn recurse(n: i64) -> i64 { if n == 0 { return wait_value(n); } return recurse(n - 1); } fn main() { let a: i64 = recurse(3); let t: Task<i64> = spawn recurse(4); println(a + t.join()); }",
    );
}

#[test]
fn task_start_waiting_argument_remains_a_value_operand() {
    assert_source_clean(&format!(
        "{WORK} fn argument() -> i64 {{ yield(); return 1; }} fn main() {{ let t: Task<i64> = spawn work(argument()); println(t.join()); }}"
    ));
}

#[test]
fn task_start_single_and_multiple_join_preserve_result_types() {
    assert_clean(
        "let a = spawn work(1); let one: i64 = join(a); let b = spawn work(2); let c = spawn pass(\"ok\"); let (number, text) = join(b, c); let n: i64 = number; let s: String = text; println(one + n); println(s);",
    );
}

#[test]
fn task_start_join_name_shadowing_keeps_user_meaning() {
    assert_source_clean(
        "fn join(a: i64, b: i64) -> i64 { return a + b; } fn main() { let value: i64 = join(1, 2); println(value); }",
    );
    assert_source_clean(
        "class Value { pub fn join(self) -> i64 { return 3; } } fn main() { let value: i64 = new Value().join(); println(value); }",
    );
}

#[test]
fn task_start_select_task_join_is_a_readiness_operation() {
    assert_clean(
        "let t = spawn work(1); select { let v = t.join() => { let n: i64 = v; println(n); } sleep(1) => {} }",
    );
    assert_clean("select { let v = (spawn work(1)).join() => { println(v); } default => {} }");
}

#[test]
fn task_start_select_join_rejects_an_ordinary_value() {
    let (_, found) =
        diagnostics("select { let v = work(1).join() => { println(v); } sleep(1) => {} }");
    assert_eq!(codes(&found), [ErrorCode::E0805], "{found:?}");
    assert!(found[0].message.contains("needs a task"), "{found:?}");
}

#[test]
fn task_start_join_result_preserves_cancellation_observation() {
    // This checker-only harness has no prelude module loader.
    for body in [
        "let t = spawn work(1); let result = t.join_result(); match result { Result::Ok(value) => { println(value); }, Result::Err(_) => {} }",
        "let t = spawn work(1); select { let result = t.join_result() => { match result { Result::Ok(value) => { println(value); }, Result::Err(_) => {} } } sleep(1) => {} }",
    ] {
        assert_source_clean(&format!(
            "enum Result<T,E> {{ Ok(T), Err(E) }} {WORK} fn main() {{ {body} }}"
        ));
    }
}

#[test]
fn task_start_detach_scope_loop_and_defer_forms_are_quiet() {
    for body in [
        "spawn work(1);",
        "let _task = spawn work(1);",
        "for i in 0..3 { spawn work(i); }",
        "let mut total = 0; for i in 0..3 { total = total + work(i); } println(total);",
        "let scope = TaskScope::new(); scope.add(spawn work(1)); scope.finish().join();",
        "defer spawn work(1);",
        "defer work(1);",
        "let tasks = [spawn work(1), spawn work(2)]; tasks[0].join(); tasks[1].join();",
    ] {
        assert_clean(body);
    }
}

#[test]
fn task_start_spawn_operand_errors_are_parse_errors() {
    let source = "fn work() -> i64 { return 1; } fn main() { let t = spawn work(); let u = spawn t; t.join(); }";
    let errors = parse_errors(source);
    assert_eq!(codes(&errors), [ErrorCode::E0818], "{errors:?}");
    assert!(errors[0].helps[0].contains("spawn f(args)"));

    let source =
        "fn work() -> i64 { return 1; } fn main() { let t = spawn spawn work(); t.join(); }";
    let errors = parse_errors(source);
    assert_eq!(codes(&errors), [ErrorCode::E0818], "{errors:?}");
    let repaired = apply_fixes(source, &errors);
    assert!(repaired.contains("let t = spawn work();"), "{repaired}");
    assert!(parse_errors(&repaired).is_empty(), "{repaired}");
    assert_source_clean(&repaired);
    assert!(!parse_errors("fn main() { let spawn = 1; }").is_empty());
}

#[test]
fn task_start_removed_async_declaration_has_checked_removal_fix() {
    let source = "async fn work() -> i64 { return 1; } fn main() { println(work()); }";
    let errors = parse_errors(source);
    assert_eq!(codes(&errors), [ErrorCode::E0816], "{errors:?}");
    assert_eq!(errors[0].severity, Severity::Error);
    assert!(errors[0].message.contains("removed"));
    assert_source_clean(&apply_fixes(source, &errors));
}

#[test]
fn task_start_removed_call_site_async_requires_explicit_choice() {
    let source = "fn work() -> i64 { return 1; } fn main() { async work(); }";
    let errors = parse_errors(source);
    assert_eq!(codes(&errors), [ErrorCode::E0816], "{errors:?}");
    assert!(
        errors[0]
            .helps
            .iter()
            .any(|h| h.contains("current task") && h.contains("spawn")),
        "{errors:?}"
    );
    assert!(
        errors[0].fix_suggestions.is_empty(),
        "must not choose sequential or concurrent execution silently"
    );
}

#[test]
fn task_start_removed_await_fixes_preserve_call_or_handle_intent() {
    for (body, expected) in [
        ("let n = await work(1); println(n);", "let n = work(1);"),
        (
            "let t = spawn work(1); println(await t);",
            "println(t.join());",
        ),
        (
            "println(await spawn work(1));",
            "println((spawn work(1)).join());",
        ),
        (
            "let t = spawn work(1); let r = await t.result();",
            "let r = t.join_result();",
        ),
    ] {
        let source = format!("{WORK} fn main() {{ {body} }}");
        let errors = parse_errors(&source);
        assert_eq!(codes(&errors), [ErrorCode::E0817], "{body}: {errors:?}");
        let repaired = apply_fixes(&source, &errors);
        assert!(repaired.contains(expected), "{repaired}");
        assert_source_clean(&repaired);
    }
}

#[test]
fn task_start_invalid_calls_keep_their_own_errors_without_cascades() {
    for body in [
        "let t = spawn missing(1); t.join();",
        "let t = spawn work(true); t.join();",
    ] {
        let (_, found) = diagnostics(body);
        assert_eq!(found.len(), 1, "{body}: {found:?}");
        assert_eq!(found[0].severity, Severity::Error, "{found:?}");
    }
}

#[test]
fn task_start_generic_body_warns_once_across_instantiations() {
    assert_source_clean(
        "fn inner<T>(value: T) -> T { return value; } fn outer<T>(value: T) -> T { return inner(value); } fn main() { outer(1); outer(\"a\"); outer(true); }",
    );
    let source = "fn work(n: i64) -> i64 { return n; } fn hold<T>(value: T) -> T { let t = spawn work(1); return value; } fn main() { hold(1); hold(\"a\"); hold(true); }";
    let found = check_source(source);
    assert_eq!(codes(&found), [ErrorCode::W0803], "{found:?}");
}

#[test]
fn task_start_unused_spawned_local_warns_at_binding_with_join_help() {
    let (source, found) = diagnostics("let t = spawn work(1);");
    assert_eq!(codes(&found), [ErrorCode::W0803], "{found:?}");
    assert_eq!(found[0].severity, Severity::Warning);
    let span = found[0].primary_span().unwrap();
    assert!(
        source[span.start..span.end].starts_with("let t"),
        "{found:?}"
    );
    assert!(found[0].helps[0].contains("t.join()"), "{found:?}");
}

#[test]
fn task_start_unused_spawn_warning_tracks_shadowing_and_lambda_bodies() {
    for body in [
        "let t = spawn work(1); if true { let t = spawn work(2); } t.join();",
        "let f = || { let t = spawn work(1); return 1; }; f();",
    ] {
        let (_, found) = diagnostics(body);
        assert_eq!(codes(&found), [ErrorCode::W0803], "{body}: {found:?}");
    }
}

#[test]
fn task_start_using_task_alias_cancel_or_capture_suppresses_unused_warning() {
    for body in [
        "let t = spawn work(1); let u = t; u.join();",
        "let t = spawn work(1); t.cancel();",
        "let t = spawn work(1); let f = || { return t; }; f().join();",
        "let t = work; println(1);",
    ] {
        assert_clean(body);
    }
}

#[test]
fn task_start_diagnostic_counts_and_order_scale_with_call_sites() {
    for count in [1, 16, 128, 512] {
        let ordinary = "if true { let n: i64 = work(1); println(n); }".repeat(count);
        assert_clean(&ordinary);
        let unused = "if true { let t = spawn work(1); }".repeat(count);
        let (_, found) = diagnostics(&unused);
        assert_eq!(found.len(), count, "count={count}: {found:?}");
        assert!(found.iter().all(|d| d.code == ErrorCode::W0803));
        assert!(
            found
                .windows(2)
                .all(|w| w[0].primary_span().unwrap().start < w[1].primary_span().unwrap().start)
        );
    }
}

#[test]
fn task_start_same_task_mutable_capture_is_allowed_across_wait() {
    let source = "fn main() { let mut n = 0; let f = || { n = n + 1; yield(); return n; }; let value: i64 = f(); println(value); }";
    let found = checked_boundaries(source);
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn task_start_spawn_rejects_task_local_callee_even_when_immediately_joined() {
    let source = "fn main() { let mut n = 0; let f = || { n = n + 1; return n; }; let t = spawn f(); println(t.join()); }";
    let found = checked_boundaries(source);
    assert!(
        found.iter().any(|d| d.code == ErrorCode::E2402),
        "{found:?}"
    );
}

#[test]
fn task_start_spawn_rejects_non_send_result_without_restricting_direct_call() {
    let function =
        "fn local() -> fn(i64) -> i64 { let mut n = 0; return |x| { n = n + x; return n; }; }";
    let direct = format!("{function} fn main() {{ let value = local(); println(value(3)); }}");
    let found = checked_boundaries(&direct);
    assert!(found.is_empty(), "{found:?}");
    let spawned = format!(
        "{function} fn main() {{ let t = spawn local(); let value = t.join(); println(value(3)); }}"
    );
    let found = checked_boundaries(&spawned);
    assert!(
        found.iter().any(|d| d.code == ErrorCode::E2402),
        "{found:?}"
    );
}
