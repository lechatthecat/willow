//! Diagnostic recovery regressions.
use super::*;
use crate::{lexer::Lexer, parser::Parser};

fn diagnostics(source: &str) -> Vec<Diagnostic> {
    let (mut program, errors) = Parser::new(Lexer::new(source).tokenize().unwrap()).parse();
    if !errors.is_empty() {
        return errors;
    }
    let mut imports = crate::import_phase(&program, std::path::Path::new("example"));
    let mut diagnostics = imports.outcome.diagnostics;
    let desugar = crate::desugar_phase(&mut program, &mut imports.graph.files);
    assert_eq!(desugar.error_count, 0, "{:?}", desugar.diagnostics);
    let artifacts = crate::module::artifacts::UnitArtifacts::new().unwrap();
    let checked = crate::typecheck_phase(
        &program,
        &imports.graph.files,
        &artifacts,
        &crate::CompilerOptions::debug(),
        None,
    )
    .unwrap();
    diagnostics.extend(checked.checker.errors.clone());
    diagnostics
}

#[test]
fn unconditional_loop_identifier_compatibility() {
    for source in [
        "fn main() { loop {} }",
        "fn main() { loop { break; } }",
        "fn main() { if true { loop {} } }",
        "fn main() { let mut loop = 0; loop = 1; println(loop); }",
        "fn main() { while true { break; } }",
        "fn main() { let loop = 1; println(loop); }",
        "fn main() { let loop = true; if loop {} }",
        "fn main() { let loop = true; while loop { break; } }",
        "fn main() { let loop = true; match loop { true => println(1), false => println(0) } }",
        "fn main() { let loop = [1]; for value in loop { println(value); } }",
        "fn main() { let loop = true; if true && loop {} }",
        "fn main() { let loop: Option<i64> = Some(1); if let Some(value) = loop { println(value); } }",
        "fn loop() -> i64 { return 1; } fn main() { println(loop()); }",
    ] {
        assert!(
            diagnostics(source).is_empty(),
            "{source}: {:?}",
            diagnostics(source)
        );
    }
}

#[test]
fn invalid_patterns_do_not_cascade() {
    for (scrutinee, arms) in [
        (
            "f64::parse(\"1\")",
            "Option::Some(x) => x, Option::None => 0.0",
        ),
        ("f64::parse(\"1\")", "Some(x) => x, None => 0.0"),
        (
            "f64::parse(\"1\")",
            "Option::Some(x) if x > 0.0 => x, Option::None => 0.0",
        ),
        (
            "f64::parse(\"1\")",
            "Option::Some(x) => match x { true => 1.0 }, _ => 0.0",
        ),
        ("true", "Option::Some(x) => x"),
        ("1", "Some(x) => x"),
        ("true", "1 => 2"),
        ("1", "true => 2"),
    ] {
        let source = format!("fn main() {{ let value = match {scrutinee} {{ {arms} }}; }}");
        let errors = diagnostics(&source);
        assert!(!errors.is_empty(), "{source}");
        assert!(
            errors.iter().all(|d| d.code == ErrorCode::E0201),
            "{source}: {errors:?}"
        );
    }
}

#[test]
fn independent_errors_and_valid_exhaustiveness_survive() {
    for (source, code) in [
        (
            "fn main() { match f64::parse(\"1\") { Some(x) => println(missing), _ => println(0) } }",
            ErrorCode::E0350,
        ),
        (
            "fn main() { match true { true => println(1) } }",
            ErrorCode::E1202,
        ),
        (
            "fn main() { match 1 { 1 => println(1) } }",
            ErrorCode::E1202,
        ),
        (
            "fn main() { match f64::parse(\"1\") { Ok(x) => println(x) } }",
            ErrorCode::E1202,
        ),
    ] {
        let errors = diagnostics(source);
        assert!(
            errors.iter().any(|d| d.code == code),
            "{source}: {errors:?}"
        );
    }
}

#[test]
fn collection_imports_and_unresolved_warnings() {
    for annotation in ["FrozenMap<i64, i64>", "FrozenArray<i64>"] {
        let name = annotation.split('<').next().unwrap();
        let source = format!(
            "import std::collections::{name}; fn take(value: {annotation}) {{}} fn main() {{}}"
        );
        assert!(
            diagnostics(&source).is_empty(),
            "{source}: {:?}",
            diagnostics(&source)
        );
    }
    for source in [
        "import std::collections::{FrozenArray, FrozenMap}; fn take(a: FrozenArray<i64>, m: FrozenMap<i64, i64>) {} fn main() {}",
        "import std::collections::FrozenMap as Snapshot; fn take(m: Snapshot<i64, i64>) {} fn main() {}",
    ] {
        assert!(
            diagnostics(source).is_empty(),
            "{source}: {:?}",
            diagnostics(source)
        );
    }
    for source in [
        "import std::collections::Missing; fn main() {}",
        "import std::collections::Missing as Nope; fn main() {}",
        "import std::missing; fn main() {}",
        "import std::collections::{FrozenMap, Missing}; fn take(m: FrozenMap<i64, i64>) {} fn main() {}",
    ] {
        let errors = diagnostics(source);
        assert!(
            errors.iter().any(|d| d.severity == Severity::Error),
            "{source}: {errors:?}"
        );
        assert!(
            !errors.iter().any(|d| d.code == ErrorCode::W2003),
            "{source}: {errors:?}"
        );
    }
    let errors = diagnostics("import std::collections::FrozenMap; fn main() {}");
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].code, ErrorCode::W2003);
}

#[test]
fn recovery_visits_each_binding_once() {
    use super::check_lambda_match::INVALID_PATTERN_BINDINGS;
    for arms in [8, 32, 128] {
        let source = format!(
            "fn main() {{ match f64::parse(\"1\") {{ {} }} }}",
            "Option::Some(x) => println(x),".repeat(arms)
        );
        INVALID_PATTERN_BINDINGS.with(|count| count.set(0));
        let errors = diagnostics(&source);
        assert_eq!(errors.len(), arms, "{errors:?}");
        assert!(errors.iter().all(|d| d.code == ErrorCode::E0201));
        assert_eq!(INVALID_PATTERN_BINDINGS.with(|count| count.get()), arms);
    }
}

#[test]
fn unconditional_loop_semantic_perspectives() {
    // Every control runs through the same downstream representation.
    for (name, source, valid) in [
        (
            "unreachable break conservative",
            "fn f() -> i64 { LOOP { continue; break; } }",
            false,
        ),
        (
            "false branch break conservative",
            "fn f() -> i64 { LOOP { if false { break; } } }",
            false,
        ),
        (
            "unreachable constructor read",
            "class C { pub x: i64; pub init(self) { LOOP {} println(self.x); } }",
            true,
        ),
        (
            "diverging value function",
            "fn f() -> i64 { LOOP {} }",
            true,
        ),
        (
            "continue diverges",
            "fn f() -> i64 { LOOP { continue; } }",
            true,
        ),
        ("return", "fn f() -> i64 { LOOP { return 7; } }", true),
        (
            "break needs return",
            "fn f() -> i64 { LOOP { break; } }",
            false,
        ),
        (
            "conditional break",
            "fn f(b: bool) -> i64 { LOOP { if b { break; } } }",
            false,
        ),
        (
            "break followed by return",
            "fn f() -> i64 { LOOP { break; } return 3; }",
            true,
        ),
        (
            "nested break stays inner",
            "fn f() -> i64 { LOOP { LOOP { break; } } }",
            true,
        ),
        (
            "nested for break",
            "fn f() -> i64 { LOOP { for i in 0..2 { break; } } }",
            true,
        ),
        (
            "nested while break",
            "fn f() -> i64 { LOOP { while true { break; } } }",
            true,
        ),
        (
            "outer break",
            "fn f() -> i64 { LOOP { LOOP { break; } break; } }",
            false,
        ),
        (
            "match break",
            "fn f(b: bool) -> i64 { LOOP { match b { true => { break; }, false => { continue; } } } }",
            false,
        ),
        (
            "value match continue",
            "fn f() { LOOP { let n = match true { true => { continue; }, false => 1 }; println(n); break; } }",
            true,
        ),
        (
            "defer return",
            "fn f() -> i64 { LOOP { defer { println(1); } return 2; } }",
            true,
        ),
        (
            "lambda cannot break outer",
            "fn f() { LOOP { let g = || { break; }; break; } }",
            false,
        ),
        (
            "lambda own loop",
            "fn f() { let g = || -> i64 { LOOP {} }; }",
            true,
        ),
        (
            "waiting divergence",
            "fn f() -> i64 { LOOP { yield(); } }",
            true,
        ),
        ("scope", "fn f() -> i64 { { LOOP {} } }", true),
        (
            "both branches diverge",
            "fn f(b: bool) -> i64 { if b { LOOP {} } else { return 2; } }",
            true,
        ),
        (
            "one branch diverges",
            "fn f(b: bool) -> i64 { if b { LOOP {} } }",
            false,
        ),
        (
            "constructor assigned on break",
            "class C { pub x: i64; pub init(self) { LOOP { self.x = 7; break; } } }",
            true,
        ),
        (
            "constructor missing on break",
            "class C { pub x: i64; pub init(self) { LOOP { break; } } }",
            false,
        ),
        (
            "constructor conditional missing",
            "class C { pub x: i64; pub init(self, b: bool) { LOOP { if b { break; } self.x = 7; break; } } }",
            false,
        ),
        (
            "constructor divergent",
            "class C { pub x: i64; pub init(self) { LOOP {} } }",
            true,
        ),
        (
            "unrelated before and after",
            "fn f() { println(1); LOOP { break; } println(2); }",
            true,
        ),
    ] {
        let mut codes = Vec::new();
        for spelling in ["loop", "while true"] {
            let source = format!("{} fn main() {{}}", source.replace("LOOP", spelling));
            let errors: Vec<_> = diagnostics(&source)
                .into_iter()
                .filter(|d| d.severity == Severity::Error)
                .collect();
            assert_eq!(errors.is_empty(), valid, "{name} ({spelling}): {errors:?}");
            codes.push(errors.iter().map(|d| d.code).collect::<Vec<_>>());
        }
        assert_eq!(codes[0], codes[1], "{name}");
    }
}

#[test]
fn unconditional_loop_malformed_controls() {
    for source in [
        "fn main() { loop {",
        "fn main() { loop { break 1; } }",
        "fn main() { loop { continue outer; } }",
        "fn main() { let x = loop {}; }",
        "fn main() { break; }",
        "fn main() { continue; }",
    ] {
        let found = diagnostics(source);
        assert!(
            found.iter().any(|d| d.severity == Severity::Error),
            "{source}"
        );
        assert!(
            !found
                .iter()
                .any(|d| d.message.contains("`loop { ... }` is not supported"))
        );
    }
}

#[test]
fn unconditional_loop_depth_and_fanout_counts() {
    use crate::parser::ast::{ExprKind, Item, Stmt};
    for shape in ["depth", "fanout"] {
        for n in [8, 16, 32, 64] {
            for spelling in ["loop", "while true"] {
                let body = if shape == "depth" {
                    format!(
                        "{}{}",
                        format!("{spelling} {{").repeat(n),
                        "break; }".repeat(n)
                    )
                } else {
                    format!("{spelling} {{ break; }}").repeat(n)
                };
                let source = format!("fn main() {{ {body} }}");
                let tokens = Lexer::new(&source).tokenize().unwrap();
                let token_count = tokens.len();
                let (program, found) = Parser::new(tokens).parse();
                assert!(found.is_empty(), "{found:?}");
                let Item::Function(function) = &program.items[0] else {
                    panic!("function")
                };
                let mut pending = vec![&function.body];
                let mut loops = 0;
                let mut statements = 0;
                while let Some(block) = pending.pop() {
                    for stmt in &block.stmts {
                        statements += 1;
                        if let Stmt::While(stmt) = stmt {
                            assert!(matches!(stmt.cond.kind, ExprKind::Bool { value: true }));
                            loops += 1;
                            pending.push(&stmt.body);
                        }
                    }
                }
                assert_eq!(loops, n);
                assert_eq!(statements, 2 * n);
                eprintln!(
                    "{shape} {spelling} n={n} tokens={token_count} loops={loops} statements={statements}"
                );
            }
        }
    }
}
