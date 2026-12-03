use super::{ErrorCode, check_source};
use crate::diagnostics::Severity;

#[test]
fn discarded_task_warning_cases() {
    for body in [
        "factory();",
        "factory();",
        "if true { factory(); }",
        "while false { factory(); }",
        "let task = spawn work(); task;",
        "true ? spawn work() : spawn work();",
        "factory(); factory();",
        "let task = spawn work(); let view = task; view;",
        "let s = TaskScope::new(); let t = s.add(spawn work()); t; s.finish().join();",
        "let s = TaskScope::new(); s.finish();",
    ] {
        let source = format!(
            "fn work() -> i64 {{ return 1; }} fn factory() -> Task<i64> {{ return spawn work(); }} fn main() {{ {body} }}"
        );
        let diagnostics = check_source(&source);
        assert!(!diagnostics.is_empty(), "missing warning: {source}");
        for diagnostic in &diagnostics {
            assert_eq!(
                diagnostic.severity,
                Severity::Warning,
                "{source}: {diagnostics:?}"
            );
            assert_eq!(diagnostic.code, ErrorCode::W0802);
            assert!(diagnostic.primary_span().is_some());
            assert!(
                diagnostic
                    .helps
                    .iter()
                    .any(|help| help.contains(".join()") && help.contains("let _"))
            );
        }
        assert_eq!(
            diagnostics.len(),
            if body == "factory(); factory();" {
                2
            } else {
                1
            },
            "{source}"
        );
    }
}

#[test]
fn discarded_task_consumed_values_are_quiet() {
    for body in [
        "work();",
        "sleep(1);",
        "yield();",
        "let task = spawn work(); task.join();",
        "let task = spawn sleep(1); task.join();",
        "let _ = spawn work();",
        "let _detached = spawn work();",
        "spawn work();",
        "spawn work(); spawn work();",
        "(spawn work());",
        "if true { spawn work(); }",
        "while false { spawn work(); }",
        "let value = work();",
        "println(work());",
        "1;",
        "plain();",
        "let value = 1; value;",
        "if true { work(); }",
        "while false { work(); }",
        "let s = TaskScope::new(); s.add(spawn work()); s.finish().join();",
        "let s = TaskScope::new(); let c = s.child(); c.add(spawn work()); s.finish().join();",
        "let s = TaskScope::new(); if true { s.add(spawn work()); } s.finish().join();",
    ] {
        let source = format!(
            "fn plain() -> i64 {{ return 1; }} fn work() -> i64 {{ return 1; }} fn main() {{ {body} }}"
        );
        let diagnostics = check_source(&source);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
    }
}

#[test]
fn discarded_task_call_forms_and_value_contexts() {
    for (source, expected) in [
        ("fn work() {} fn main() { spawn work(); }", 0),
        (
            "fn work<T>(value: T) -> T { return value; } fn main() { spawn work(1); }",
            0,
        ),
        (
            "class C { pub fn work(self) -> i64 { return 1; } } fn main() { let c = new C(); spawn c.work(); }",
            0,
        ),
        (
            "fn work() -> i64 { return 1; } fn factory() -> Task<i64> { return spawn work(); } fn main() { factory(); }",
            1,
        ),
        (
            "fn work() -> i64 { return 1; } fn factory() -> Task<i64> { return spawn work(); } fn main() { factory().join(); }",
            0,
        ),
        (
            "fn work() -> i64 { return 1; } fn main() { let task = match true { true => spawn work(), false => spawn work() }; task.join(); }",
            0,
        ),
        (
            "fn work() -> i64 { return 1; } fn main() { match true { true => spawn work(), false => spawn work() }; }",
            1,
        ),
        (
            "fn work() -> i64 { return 1; } fn main() { let task = spawn work(); task.join_result(); }",
            0,
        ),
        (
            "fn work() -> i64 { return 1; } fn consume(task: Task<i64>) {} fn main() { consume(spawn work()); }",
            0,
        ),
    ] {
        let diagnostics = check_source(source);
        assert_eq!(diagnostics.len(), expected, "{source}: {diagnostics:?}");
        assert!(
            diagnostics.iter().all(|d| d.code == ErrorCode::W0802),
            "{source}: {diagnostics:?}"
        );
    }
}

#[test]
fn discarded_task_diagnostics_scale_with_statements() {
    for count in [1, 8, 64, 256] {
        let source = format!(
            "fn work() -> i64 {{ return 1; }} fn factory() -> Task<i64> {{ return spawn work(); }} fn main() {{ {} }}",
            "factory();".repeat(count)
        );
        let diagnostics = check_source(&source);
        assert_eq!(diagnostics.len(), count);
        for (index, diagnostic) in diagnostics.iter().enumerate() {
            assert_eq!(diagnostic.code, ErrorCode::W0802);
            let span = diagnostic.primary_span().unwrap();
            assert_eq!(&source[span.start..span.end], "factory");
            if index > 0 {
                assert!(span.start > diagnostics[index - 1].primary_span().unwrap().start);
            }
        }
    }
}

#[test]
fn discarded_task_invalid_calls_do_not_add_warnings() {
    for body in ["sleep(true);", "sleep();", "missing();", "spawn work(1);"] {
        let source = format!("fn work() {{}} fn main() {{ {body} }}");
        let diagnostics = check_source(&source);
        assert!(diagnostics.iter().any(|d| d.severity == Severity::Error));
        assert!(
            !diagnostics.iter().any(|d| d.code == ErrorCode::W0802),
            "{diagnostics:?}"
        );
    }
}
