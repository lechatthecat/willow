//! Exact builtin diagnostic snapshots, including rejected callback result types.
// Import lints are covered independently; these snapshots pin builtin diagnostics.
fn check_source(source: &str) -> Vec<crate::diagnostics::Diagnostic> {
    super::check_source(source)
        .into_iter()
        .filter(|diagnostic| diagnostic.code != crate::diagnostics::ErrorCode::W2003)
        .collect()
}

#[test]
fn builtin_contract_diagnostics() {
    // Each family covers too few/many arguments, nested errors, references,
    // scalar mismatches and contextually typed closures. Hash the complete
    // ordered diagnostics (including codes, labels, spans and help), not just
    // the message count. On mismatch print every case for investigation.
    let families: &[(&str, &[&str], u64)] = &[
        (
            "Option<i64>",
            &[
                "is_some",
                "is_none",
                "unwrap",
                "expect",
                "unwrap_or",
                "map",
                "and_then",
                "or_else",
            ],
            15849613423478033560,
        ),
        (
            "Result<i64, String>",
            &[
                "is_ok",
                "is_err",
                "unwrap",
                "unwrap_err",
                "expect",
                "unwrap_or",
                "map",
                "map_err",
                "and_then",
                "or_else",
            ],
            7858046392966487879,
        ),
        (
            "Channel<i64>",
            &["send", "recv", "recv_opt", "close"],
            10403964192775492642,
        ),
        (
            "Task<i64>",
            &["result", "cancel", "is_cancelled", "join", "try_join"],
            10537222751096498416,
        ),
        (
            "CancellationToken",
            &[
                "cancel",
                "is_cancelled",
                "child",
                "finish",
                "attach",
                "add",
                "missing",
            ],
            2847126413160735468,
        ),
        (
            "TaskScope",
            &[
                "cancel",
                "is_cancelled",
                "child",
                "finish",
                "attach",
                "add",
                "missing",
            ],
            10925712408818600136,
        ),
        (
            "AtomicI64",
            &[
                "load",
                "store",
                "add",
                "sub",
                "swap",
                "compare_exchange",
                "missing",
            ],
            4704753603444930468,
        ),
        (
            "AtomicBool",
            &["load", "store", "add", "swap", "compare_exchange"],
            3618124293146838480,
        ),
        (
            "BlockingCell<i64>",
            &["get", "set", "missing"],
            16970925007227607880,
        ),
        (
            "BlockingRwCell<i64>",
            &["read", "write", "missing"],
            13966647284097667792,
        ),
        (
            "Map<String, i64>",
            &[
                "insert",
                "get",
                "remove",
                "contains",
                "keys",
                "values",
                "entries",
                "len",
                "freeze",
                "to_string",
            ],
            12442968574138407087,
        ),
        (
            "Array<i64>",
            &["push", "pop", "len", "get", "set"],
            13329729263296275650,
        ),
        (
            "i64",
            &["to_string", "send", "recv", "close"],
            8882434852455269549,
        ),
    ];
    let mut mismatches = Vec::new();
    for (ty, methods, expected) in families {
        let mut snapshot = String::new();
        for method in *methods {
            for args in [
                "",
                "1",
                "true",
                "\"x\"",
                "1, 2",
                "unknown",
                "unknown, other",
                "&v",
                "|n: i64| n",
                "|n: bool| n",
                "|| 1",
                "|n| n",
            ] {
                let source = format!(
                    "import std::collections::{{Array, Map}}; fn test(x: {ty}, v: i64) {{ x.{method}({args}); }}"
                );
                let diagnostics = check_source(&source);
                snapshot.push_str(&format!("{method}({args}): {diagnostics:?}\n"));
            }
        }
        let hash = snapshot.bytes().fold(0xcbf29ce484222325u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
        });
        if hash != *expected {
            mismatches.push(format!(
                "{ty}: hash={hash}, expected={expected}\n{snapshot}"
            ));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn builtin_contract_constructors() {
    for marker in ["", "effect unused;"] {
        let mut snapshot = String::new();
        for target in [
            "Map<String, i64>::new",
            "Channel<i64>::new",
            "Channel<i64>::with_capacity",
            "Mutex<i64>::new",
            "RwLock<i64>::new",
            "BlockingCell<i64>::new",
            "BlockingRwCell<i64>::new",
            "AtomicI64::new",
            "AtomicBool::new",
            "CancellationToken::new",
            "TaskScope::new",
            "f64::from_i64",
            "f64::trunc_to_i64",
            "i64::parse",
            "f64::parse",
            "f64::to_string",
        ] {
            for args in [
                "",
                "1",
                "true",
                "\"x\"",
                "1, 2",
                "unknown",
                "unknown, other",
                "&v",
            ] {
                let source = format!(
                    "import std::collections::Map; fn test(v: i64) {{ {target}({args}); }}{marker}"
                );
                snapshot.push_str(&format!("{target}({args}): {:?}\n", check_source(&source)));
            }
        }
        let hash = snapshot.bytes().fold(0xcbf29ce484222325u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
        });
        assert_eq!(hash, 16352752200734884218, "{snapshot}");
    }
}

#[test]
fn builtin_contract_work_is_linear_in_calls_and_arguments() {
    use super::builtin_methods::BUILTIN_WORK;
    for calls in [1, 8, 64] {
        for args in [1, 8, 64] {
            let arguments = vec!["missing"; args].join(",");
            let body = format!("x.unwrap({arguments});").repeat(calls);
            let source = format!("fn test(x: Option<i64>) {{ {body} }}");
            BUILTIN_WORK.with(|work| work.set((0, 0)));
            let diagnostics = check_source(&source);
            assert_eq!(diagnostics.len(), calls * (args + 1));
            assert_eq!(BUILTIN_WORK.with(|work| work.get()), (calls, calls * args));
            println!(
                "calls={calls}, arguments={args}, arity checks={calls}, discarded expression checks={}",
                calls * args
            );
        }
    }
}

#[test]
fn builtin_contract_combinators_retain_bypassed_payloads() {
    for body in [
        "let x: Result<i64, String> = Err(\"kept\"); let y: Result<i64, String> = x.and_then(|v: i64| { return Ok(v); });",
        "let x: Result<String, i64> = Ok(\"kept\"); let y: Result<String, i64> = x.or_else(|v: i64| { return Err(v); });",
    ] {
        let source = format!(
            "enum Option<T> {{ Some(T), None }} enum Result<T, E> {{ Ok(T), Err(E) }} fn main() {{ {body} }}"
        );
        assert!(
            check_source(&source).is_empty(),
            "{source}: {:?}",
            check_source(&source)
        );
    }
    for body in [
        "let x: Result<i64, String> = Ok(1); x.and_then(|v: i64| { return v; });",
        "let x: Option<i64> = Some(1); x.and_then(|v: i64| { return v; });",
        "let x: Result<i64, String> = Ok(1); x.and_then(|v: i64| -> Result<i64, bool> { return Err(true); });",
        "let x: Result<String, i64> = Err(1); x.or_else(|v: i64| -> Result<bool, i64> { return Ok(true); });",
        "let x: Option<i64> = Some(1); x.or_else(|| -> Option<String> { return Some(\"bad\"); });",
    ] {
        let source = format!(
            "enum Option<T> {{ Some(T), None }} enum Result<T, E> {{ Ok(T), Err(E) }} fn main() {{ {body} }}"
        );
        let diagnostics = check_source(&source);
        assert_eq!(diagnostics.len(), 1, "{source}: {diagnostics:?}");
        assert!(
            format!("{diagnostics:?}").contains("E0201"),
            "{source}: {diagnostics:?}"
        );
    }
}

#[test]
fn constructor_catalog_contexts_and_errors() {
    for (ty, valid, invalid) in [
        ("Map<String, i64>", "Map::new()", "Map::new(1)"),
        ("Channel<i64>", "Channel::new()", "Channel::new(1)"),
        (
            "Channel<i64>",
            "Channel::with_capacity(1)",
            "Channel::with_capacity(true)",
        ),
        ("Mutex<i64>", "Mutex::new(1)", "Mutex<i64>::new(true)"),
        ("RwLock<i64>", "RwLock::new(1)", "RwLock<i64>::new(true)"),
        (
            "BlockingCell<i64>",
            "BlockingCell::new(1)",
            "BlockingCell<i64>::new(true)",
        ),
        (
            "BlockingRwCell<i64>",
            "BlockingRwCell::new(1)",
            "BlockingRwCell<i64>::new(true)",
        ),
        ("AtomicI64", "AtomicI64::new(1)", "AtomicI64::new(true)"),
        ("AtomicBool", "AtomicBool::new(true)", "AtomicBool::new(1)"),
        (
            "CancellationToken",
            "CancellationToken::new()",
            "CancellationToken::new(1)",
        ),
        ("TaskScope", "TaskScope::new()", "TaskScope::new(1)"),
    ] {
        for (call, succeeds) in [(valid, true), (invalid, false)] {
            let source =
                format!("import std::collections::Map; fn test() {{ let value: {ty} = {call}; }}");
            let errors: Vec<_> = check_source(&source)
                .into_iter()
                .filter(|d| d.severity == crate::diagnostics::Severity::Error)
                .collect();
            assert_eq!(errors.is_empty(), succeeds, "{source}: {errors:?}");
        }
    }
}

#[test]
fn builtin_catalog_fs_blocking_effects() {
    use crate::diagnostics::{ErrorCode, Severity};
    for (name, args, blocking) in [
        ("temp_path", "\"name\"", false),
        ("read_to_string", "\"path\"", true),
        ("write_string", "\"path\", \"contents\"", true),
        ("exists", "\"path\"", true),
        ("remove_file", "\"path\"", true),
        ("read_to_string_async", "\"path\"", false),
        ("write_string_async", "\"path\", \"contents\"", false),
        ("exists_async", "\"path\"", false),
        ("remove_file_async", "\"path\"", false),
    ] {
        for (import, callee) in [
            ("import std::fs;".to_string(), format!("fs::{name}")),
            (
                "import std::fs as files;".to_string(),
                format!("files::{name}"),
            ),
        ] {
            let source = format!(
                "{import} fn test() {{ let m=Mutex::new(0); lock m as value {{ {callee}({args}); }} }}"
            );
            let errors: Vec<_> = check_source(&source)
                .into_iter()
                .filter(|d| d.severity == Severity::Error)
                .collect();
            assert_eq!(
                errors.iter().any(|d| d.code == ErrorCode::E2604),
                blocking,
                "{source}: {errors:?}"
            );
            assert!(
                errors.iter().all(|d| d.code == ErrorCode::E2604),
                "{source}: {errors:?}"
            );
        }
    }
}

#[test]
fn builtin_catalog_fs_item_import_metadata() {
    for item in crate::stdlib_schema::module("fs").unwrap().items {
        for alias in [false, true] {
            let local = if alias { "operation" } else { item.name };
            let source = if alias {
                format!("import std::fs::{} as operation; fn test() {{}}", item.name)
            } else {
                format!("import std::fs::{}; fn test() {{}}", item.name)
            };
            let (program, errors) =
                crate::parser::Parser::new(crate::lexer::Lexer::new(&source).tokenize().unwrap())
                    .parse();
            assert!(errors.is_empty());
            let mut checker = super::TypeChecker::new();
            checker.check_program(&program);
            assert_eq!(
                checker.imported_blocking_std_functions.get(local).copied(),
                item.blocking_operation,
                "{source}"
            );
        }
    }
}
