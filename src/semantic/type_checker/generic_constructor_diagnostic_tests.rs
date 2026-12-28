use super::*;
use crate::{lexer::Lexer, parser::Parser};

fn errors(source: &str) -> Vec<Diagnostic> {
    let source = format!("import std::collections::Array; import std::collections::Map; {source}");
    let (program, parse) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
    assert!(parse.is_empty(), "{parse:?}");
    let mut checker = TypeChecker::new();
    crate::register_prelude(&mut checker).unwrap();
    checker.check_program(&program);
    checker
        .errors
        .into_iter()
        .filter(|d| d.severity == Severity::Error)
        .collect()
}

#[test]
fn generic_constructor_diagnostics_missing_channel_context() {
    for expression in ["Channel::new()", "Channel::with_capacity(2)"] {
        for body in [
            format!("let c = {expression};"),
            format!("let c = {expression}; c.send(1);"),
            format!("{expression};"),
            format!("let c = Mutex::new({expression});"),
        ] {
            let diagnostics = errors(&format!("fn f() {{ {body} }}"));
            assert!(
                diagnostics
                    .iter()
                    .any(|d| d.message.contains("cannot infer type argument")
                        && d.helps.iter().any(|h| h.contains("Channel<T>"))),
                "{body}: {diagnostics:?}"
            );
        }
    }
}

#[test]
fn generic_constructor_diagnostics_context_and_explicit_controls() {
    for body in [
        "fn f() { let c = Channel<i64>::new(); }",
        "fn f() { let c = Channel<void>::new(); }",
        "fn f(b: bool) { let c: Channel<i64> = b ? Channel::new() : Channel::with_capacity(1); }",
        "fn f() { let c: Channel<Map<String, i64>> = Channel::new(); }",
        "fn f() { let m: Map<String, Channel<i64>> = Map::new(); }",
        "fn f() { let a: Array<i64> = Array::new(); }",
        "fn f() { let c = Channel<i64>::with_capacity(2); c.send(1); }",
        "fn f() { let c: Channel<i64> = Channel::new(); }",
        "fn f() { let c: Channel<String> = Channel::with_capacity(2); c.send(\"x\"); }",
        "fn f() -> Channel<i64> { return Channel::new(); }",
        "fn g(c: Channel<i64>) {} fn f() { g(Channel::new()); }",
        "fn g(c: Channel<i64>) {} fn f() { g(Channel::with_capacity(2)); }",
        "fn f() { let c: Mutex<Channel<i64>> = Mutex::new(Channel::new()); }",
        "fn f() { let c: Channel<Array<i64>> = Channel::with_capacity(2); c.send([1]); }",
        "fn f() { let c: Array<Channel<i64>> = [Channel::new()]; }",
        "fn f() { let a = []; a.push(1); }",
        "fn f() { let m = Map::new(); m.insert(1, true); }",
        "fn f() { let m = Mutex::new(1); let r = RwLock::new(true); }",
        "fn f() { let m = BlockingCell::new(1); let r = BlockingRwCell::new(true); }",
        "fn f() { let x = 1 + 2; let c: Channel<i64> = Channel::new(); let y = x + 3; }",
    ] {
        let diagnostics = errors(body);
        assert!(diagnostics.is_empty(), "{body}: {diagnostics:?}");
    }
}

#[test]
fn generic_constructor_diagnostics_known_builtin_members() {
    for name in [
        "Channel",
        "Map",
        "Mutex",
        "RwLock",
        "BlockingCell",
        "BlockingRwCell",
        "Future",
        "Task",
        "LocalTask",
        "JoinHandle",
        "Option",
        "Result",
        "TaskResult",
        "Range",
        "Array",
        "FrozenArray",
        "FrozenMap",
    ] {
        let diagnostics = errors(&format!("fn f() {{ {name}::missing(); }}"));
        assert!(!diagnostics.is_empty(), "{name}");
        assert!(
            !diagnostics
                .iter()
                .any(|d| d.message.contains("unknown name")),
            "{name}: {diagnostics:?}"
        );
    }
    for name in ["Channel", "Channel<i64>"] {
        let diagnostics = errors(&format!("fn f() {{ {name}::bounded(2); }}"));
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("no associated function")
                    && d.helps
                        .iter()
                        .any(|h| h.contains("did you mean `with_capacity`"))),
            "{diagnostics:?}"
        );
    }
}

#[test]
fn generic_constructor_diagnostics_negative_controls() {
    for body in [
        "fn f() { let c: Channel<String> = Channel<i64>::new(); }",
        "fn f() { let c: Channel<i64> = Channel::with_capacity(true); }",
        "fn f() { let c: Channel<i64> = Channel::new(1); }",
        "fn f() { let c = Channel<i64, bool>::new(); }",
        "fn f() { let c = Channel<i64>::with_capacity(2); c.send(true); }",
        "fn f() { let a = Array::new(); }",
        "fn f() { let a = Array::new(); a.push(1); }",
        "fn f() { let m = Map::new(); }",
    ] {
        assert!(!errors(body).is_empty(), "{body}");
    }
    assert!(
        errors("fn f() { Nonexistent::new(); }")
            .iter()
            .any(|d| d.message.contains("unknown name"))
    );
}

#[test]
fn generic_constructor_diagnostics_map_escape_requires_context() {
    for body in [
        "Map::new();",
        "let m = Mutex::new(Map::new());",
        "let m = [Map::new()];",
    ] {
        let diagnostics = errors(&format!("fn f() {{ {body} }}"));
        assert!(
            diagnostics.iter().any(|d| d.message.contains("Map<K, V>")),
            "{body}: {diagnostics:?}"
        );
    }
}
