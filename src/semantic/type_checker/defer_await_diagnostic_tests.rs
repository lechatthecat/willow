//! Removed await syntax remains a migration diagnostic inside cleanup. Ordinary
//! waiting cleanup is supported; panic-unwind scheduler guards are runtime
//! obligations and must not become a blanket ban on normal-return cleanup.
use crate::diagnostics::{Diagnostic, ErrorCode, Severity};

const PRELUDE: &str = "fn bump(n: i64) -> i64 { yield(); return n + 1; }
fn pair(a: i64, b: i64) -> i64 { yield(); return a + b; }
fn tidy(n: i64) { println(n); }
class Svc {
    pub n: i64;
    pub fn stop(self) -> i64 { yield(); return self.n; }
    pub static fn shutdown() -> i64 { yield(); return 0; }
}
";

const REMOVED: &str = "`await` has been removed";
const ASYNC_CALL: &str = REMOVED;
const AWAIT: &str = REMOVED;
const HELP: &str =
    "start or join the task explicitly before leaving the scope, or defer a synchronous helper";

fn check(items: &str) -> (String, Vec<Diagnostic>) {
    let source = format!("{PRELUDE}{items}");
    let tokens = crate::lexer::Lexer::new(&source).tokenize().expect("lex");
    let (program, parse_errors) = crate::parser::Parser::new(tokens).parse();
    if !parse_errors.is_empty() {
        return (source, parse_errors);
    }
    let mut checker = crate::semantic::TypeChecker::new();
    crate::register_prelude(&mut checker).expect("prelude");
    checker.check_program(&program);
    let errors = checker
        .errors
        .into_iter()
        .filter(|d| d.severity == Severity::Error)
        .collect();
    (source, errors)
}

fn in_async_main(body: &str) -> (String, Vec<Diagnostic>) {
    check(&format!("fn main() {{ {body} }}"))
}

/// `(message, covered text)` of each deferred-async error, in report order.
fn defer_errors(source: &str, errors: &[Diagnostic]) -> Vec<(String, String)> {
    errors
        .iter()
        .filter(|d| matches!(d.code, ErrorCode::E0905 | ErrorCode::E0817))
        .map(|d| {
            let span = d.primary_span().expect("primary span");
            let task_wait = source[span.end..].trim_start().starts_with("t;");
            let help = if d.code != ErrorCode::E0817 {
                HELP
            } else if task_wait {
                "wait for a started `Task<T>` with `.join()`, or for all of several tasks with `join(a, b)`"
            } else {
                "if the call returns a `Task<T>`, wait for the task with `.join()`"
            };
            assert!(d.helps.iter().any(|h| h == help), "{d:?}");
            if d.code == ErrorCode::E0817 {
                assert_eq!(d.fix_suggestions.len(), if task_wait { 2 } else { 1 }, "{d:?}");
                assert_eq!(d.fix_suggestions[0].replacement, "");
                assert!(source[d.fix_suggestions[0].span.start..d.fix_suggestions[0].span.end].starts_with("await"));
                if task_wait {
                    let join = &d.fix_suggestions[1];
                    assert_eq!(join.replacement, ".join()");
                    assert_eq!(join.span.start, join.span.end);
                    assert_eq!(&source[join.span.start - 1..join.span.start], "t");
                }
            }
            (d.message.clone(), source[span.start..span.end].to_string())
        })
        .collect()
}

#[test]
fn deferred_await_reports_one_error_with_the_async_cleanup_help() {
    for (name, body, message) in [
        (
            "function call",
            "defer await bump(1); println(1);",
            ASYNC_CALL,
        ),
        (
            "call with async argument",
            "defer await pair(1, 2); println(1);",
            ASYNC_CALL,
        ),
        (
            "method call",
            "let s = new Svc(1); defer await s.stop(); println(1);",
            ASYNC_CALL,
        ),
        (
            "static call",
            "defer await Svc::shutdown(); println(1);",
            ASYNC_CALL,
        ),
        (
            "task variable",
            "let t = spawn bump(1); defer await t; println(1);",
            AWAIT,
        ),
        (
            "inside a nested block",
            "if true { defer await bump(1); println(1); }",
            ASYNC_CALL,
        ),
        (
            "inside a loop",
            "for i in 0..2 { defer await bump(i); }",
            ASYNC_CALL,
        ),
    ] {
        let (source, errors) = in_async_main(body);
        assert_eq!(
            defer_errors(&source, &errors),
            [(message.to_string(), "await".to_string())],
            "{name}: {errors:?}"
        );
        assert_eq!(errors.len(), 1, "{name}: {errors:?}");
    }
}

#[test]
fn deferred_await_in_a_sync_function_reports_only_the_defer() {
    // Removed syntax has the same migration in every callable context.
    for items in [
        "fn sync() { defer await bump(1); } fn main() { sync(); }",
        "fn sync() { let s = new Svc(1); defer await s.stop(); } fn main() { sync(); }",
    ] {
        let (source, errors) = check(items);
        assert_eq!(
            defer_errors(&source, &errors),
            [(ASYNC_CALL.to_string(), "await".to_string())],
            "{items}: {errors:?}"
        );
        assert_eq!(errors.len(), 1, "{items}: {errors:?}");
    }
}

#[test]
fn awaited_calls_inside_a_deferred_block_report_the_suspension_once() {
    for (name, body) in [
        ("awaited call", "defer { await bump(3); }"),
        (
            "awaited call bound",
            "defer { let x = await bump(1); println(x); }",
        ),
        (
            "awaited method",
            "let s = new Svc(1); defer { await s.stop(); }",
        ),
        ("awaited task", "let t = spawn bump(1); defer { await t; }"),
        ("two awaits", "defer { await bump(1); await bump(2); }"),
        (
            "await in a nested branch",
            "defer { if true { println(await bump(1)); } }",
        ),
    ] {
        let (source, errors) = in_async_main(body);
        let found = defer_errors(&source, &errors);
        let expected = body.matches("await ").count();
        assert_eq!(found.len(), expected, "{name}: {errors:?}");
        assert!(
            found
                .iter()
                .all(|entry| entry == &(REMOVED.to_string(), "await".to_string())),
            "{name}: {found:?}"
        );
        assert_eq!(errors.len(), expected, "{name}: {errors:?}");
    }
}

#[test]
fn deferred_select_uses_supported_normal_return_path() {
    for body in [
        "let ch: Channel<i64> = Channel::new(); defer select { let v = ch.recv() => { println(v); } };",
        "let ch: Channel<i64> = Channel::new(); defer { select { let v = ch.recv() => { println(v); } } }",
        "let t = spawn bump(1); defer select { let v = t.join() => { println(v); } };",
        "let ch: Channel<i64> = Channel::new(); defer { match recover() { Some(_) => {}, None => {} } select { let v = ch.recv() => { println(v); } } }",
    ] {
        let (_, errors) = in_async_main(body);
        assert!(errors.is_empty(), "{body}: {errors:?}");
    }
}

#[test]
fn explicit_spawn_inside_cleanup_is_distinct_from_waiting_for_completion() {
    for body in [
        "defer spawn bump(4);",
        "let s = new Svc(1); defer spawn s.stop();",
        "defer spawn Svc::shutdown();",
        "let f = bump; defer spawn f(4);",
        "defer { spawn bump(4); }",
        "defer { let t = spawn bump(4); println(t.join()); }",
        "let s = new Svc(1); defer { let t = spawn s.stop(); println(t.join()); }",
        "defer { let t = spawn Svc::shutdown(); match t.join_result() { Ok(v) => { println(v); }, Err(_) => { println(-1); } } }",
        "defer { let f = bump; let t = spawn f(4); println(t.join()); }",
    ] {
        let (_, errors) = in_async_main(body);
        assert!(errors.is_empty(), "{body}: {errors:?}");
    }
}

#[test]
fn separate_mistakes_are_each_reported() {
    for (body, expected) in [
        ("defer { await bump(1); spawn bump(2); }", vec![REMOVED]),
        (
            "defer await bump(1); defer await bump(2); println(0);",
            vec![ASYNC_CALL, ASYNC_CALL],
        ),
        (
            "let t = spawn bump(0); defer await t; defer spawn bump(1); println(0);",
            vec![AWAIT],
        ),
    ] {
        let (source, errors) = in_async_main(body);
        let found: Vec<_> = defer_errors(&source, &errors)
            .into_iter()
            .map(|(m, _)| m)
            .collect();
        assert_eq!(found, expected, "{body}: {errors:?}");
    }
}

#[test]
fn operand_errors_are_still_reported_beside_the_defer() {
    let (source, errors) = in_async_main("defer await bump(missing); println(0);");
    assert_eq!(
        defer_errors(&source, &errors),
        [(ASYNC_CALL.to_string(), "await".to_string())],
        "{errors:?}"
    );
    assert_eq!(errors.len(), 1, "{errors:?}");
    // Once syntax is repaired, the independent operand error is retained.
    let (_, repaired) = in_async_main("defer bump(missing); println(0);");
    assert_eq!(repaired.len(), 1, "{repaired:?}");
    assert!(
        repaired.iter().any(|d| d.message.contains("missing")),
        "{repaired:?}"
    );
}

#[test]
fn synchronous_cleanup_and_the_suggested_rewrite_are_accepted() {
    for body in [
        "defer tidy(1); println(0);",
        "defer { tidy(1); tidy(2); }",
        "println(bump(1)); defer tidy(2);",
        "let t = spawn bump(1); defer tidy(0); println(t.join());",
    ] {
        let (_, errors) = in_async_main(body);
        assert!(errors.is_empty(), "{body}: {errors:?}");
    }
}

#[test]
fn many_deferred_awaits_report_one_error_each() {
    for size in [4usize, 64] {
        let mut body = String::new();
        for i in 0..size {
            body.push_str(&format!("defer await bump({i}); "));
        }
        let (source, errors) = in_async_main(&body);
        assert_eq!(defer_errors(&source, &errors).len(), size, "{size}");
        assert_eq!(errors.len(), size, "{size}: {errors:?}");
    }
}

#[test]
fn ordinary_waiting_cleanup_uses_supported_normal_return_path() {
    for body in [
        "defer bump(1);",
        "defer { bump(1); bump(2); }",
        "let s = new Svc(1); defer s.stop();",
        "defer Svc::shutdown();",
        "if true { defer bump(1); }",
        "for i in 0..2 { defer bump(i); }",
        "defer { if true { println(bump(1)); } }",
        "defer yield();",
        "defer sleep(0);",
        "let f = bump; defer f(1);",
        "let f = |n: i64| { yield(); return n; }; defer f(1);",
        "defer tidy(bump(1));",
    ] {
        let (_, errors) = in_async_main(body);
        assert!(errors.is_empty(), "{body}: {errors:?}");
    }
}

#[test]
fn task_results_and_registration_waits_are_not_cleanup_restrictions() {
    for items in [
        "fn identity(t: Task<i64>) -> Task<i64> { return t; } fn main() { let t = spawn bump(1); defer identity(t); }",
        "fn main() { let t = spawn bump(1); defer tidy(t.join()); }",
        "fn main() { let t = spawn bump(1); defer t.join(); }",
        "fn main() { let t = spawn bump(1); defer t.join_result(); }",
        "fn main() { let a = spawn bump(1); let b = spawn bump(2); defer join(a, b); }",
        "fn main() { let ch: Channel<i64> = Channel::new(); defer ch.recv(); }",
        "fn main() { let ch: Channel<i64> = Channel::new(); defer ch.recv_opt(); }",
        "fn main() { let ch: Channel<i64> = Channel::new(); defer ch.send(1); }",
    ] {
        let (_, errors) = check(items);
        assert!(errors.is_empty(), "{items}: {errors:?}");
    }
}
