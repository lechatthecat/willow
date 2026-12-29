//! Rule identity is independent of the syntactic form that violates it.
use super::*;
use crate::{lexer::Lexer, parser::Parser, semantic::type_checker::TypeChecker};

fn diagnostics(source: &str) -> Vec<Diagnostic> {
    let tokens = match Lexer::new(source).tokenize() {
        Ok(tokens) => tokens,
        Err(errors) => return errors.to_vec(),
    };
    let (program, errors) = Parser::new(tokens).parse();
    if !errors.is_empty() {
        return errors;
    }
    let mut checker = TypeChecker::new();
    checker.check_program(&program);
    checker.errors
}

#[test]
fn consolidated_rule_perspectives_preserve_specific_evidence() {
    let cases = [
        (
            "string token",
            "fn f() { println(\"open); }",
            ErrorCode::E0050,
            "unterminated",
        ),
        ("comment token", "/* open", ErrorCode::E0050, "unterminated"),
        (
            "numeric spelling",
            "fn f() { let x = 0xG; }",
            ErrorCode::E0050,
            "literal",
        ),
        (
            "integer range",
            "fn f() { let x = 18446744073709551616; }",
            ErrorCode::E0052,
            "range",
        ),
        (
            "float range",
            "fn f() { let x = 1e999; }",
            ErrorCode::E0052,
            "range",
        ),
        (
            "const width",
            "const X: i32 = 2147483648;",
            ErrorCode::E0052,
            "outside",
        ),
        (
            "contextual width",
            "fn f() { let x: i32 = 2147483648; }",
            ErrorCode::E0052,
            "outside",
        ),
        (
            "semicolon",
            "fn f() { let x = 1 }",
            ErrorCode::E0102,
            "expected",
        ),
        (
            "removed async",
            "async fn f() {}",
            ErrorCode::E0102,
            "async",
        ),
        (
            "removed await",
            "fn f() { await g(); }",
            ErrorCode::E0102,
            "await",
        ),
        (
            "removed nil",
            "fn f() { let x = nil; }",
            ErrorCode::E0102,
            "nil",
        ),
        (
            "spawn operand",
            "fn f() { spawn 1; }",
            ErrorCode::E0102,
            "spawn",
        ),
        (
            "const evaluation",
            "const X: i64 = 1 + 2;",
            ErrorCode::E0109,
            "const",
        ),
        (
            "const type",
            "const X: bool = 1;",
            ErrorCode::E0201,
            "mismatched",
        ),
        (
            "condition",
            "fn f() { if 1 {} }",
            ErrorCode::E0201,
            "condition",
        ),
        (
            "ternary condition",
            "fn f() { let x = 1 ? 2 : 3; }",
            ErrorCode::E0201,
            "condition",
        ),
        (
            "constructor arity",
            "class C { pub x: i64; } fn f() { let c = new C(); }",
            ErrorCode::E0201,
            "argument",
        ),
        (
            "negative exponent",
            "fn f() { let x = 2 ** -1; }",
            ErrorCode::E0202,
            "negative exponent",
        ),
        (
            "immutable local",
            "fn f() { let x = 1; x = 2; }",
            ErrorCode::E0301,
            "immutable",
        ),
        (
            "immutable parameter",
            "fn f(x: i64) { x = 2; }",
            ErrorCode::E0301,
            "parameter",
        ),
        (
            "immutable capture",
            "fn f() { let x = 1; let g = || { x = 2; }; }",
            ErrorCode::E0301,
            "capture",
        ),
        (
            "missing collection",
            "fn f(x: MissingArray<i64>) {}",
            ErrorCode::E0350,
            "MissingArray",
        ),
        (
            "missing map",
            "fn f(x: MissingMap<i64, i64>) {}",
            ErrorCode::E0350,
            "MissingMap",
        ),
        (
            "missing class",
            "fn f() { let x = new Missing(); }",
            ErrorCode::E0350,
            "Missing",
        ),
        (
            "missing member",
            "class C {} fn f(c: C) { c.nope(); }",
            ErrorCode::E0350,
            "nope",
        ),
        (
            "private field",
            "class C { x: i64; } fn f(c: C) { println(c.x); }",
            ErrorCode::E0402,
            "private",
        ),
        (
            "class cycle",
            "open class A extends B {} open class B extends A {}",
            ErrorCode::E0423,
            "cycl",
        ),
        (
            "static receiver",
            "class C { pub static fn f() { println(self); } }",
            ErrorCode::E0550,
            "self",
        ),
        (
            "missing initialization",
            "class C { x: i64; pub init(self) {} }",
            ErrorCode::E0842,
            "initialized",
        ),
        (
            "early field read",
            "class C { x: i64; pub init(self) { println(self.x); self.x = 1; } }",
            ErrorCode::E0842,
            "before",
        ),
        (
            "option inference",
            "fn f() { let x = None; }",
            ErrorCode::E1001,
            "infer",
        ),
        (
            "lambda inference",
            "fn f() { let g = |x| x; }",
            ErrorCode::E1001,
            "infer",
        ),
        (
            "generic inference",
            "fn make<T>() -> T { panic(\"stop\"); } fn f() { let x = make(); }",
            ErrorCode::E1001,
            "infer",
        ),
        (
            "generic annotation inference",
            "class C<T> { pub value: T; } fn f(x: C) {}",
            ErrorCode::E1001,
            "explicit type arguments",
        ),
        (
            "generic enum annotation",
            "enum C<T> { Value(T) } fn f(x: C) {}",
            ErrorCode::E1001,
            "none were given",
        ),
        (
            "builtin annotation",
            "fn f(x: Channel) {}",
            ErrorCode::E1001,
            "requires type arguments",
        ),
        (
            "field receiver kind",
            "fn f(x: i64) { x.field; }",
            ErrorCode::E0835,
            "no fields",
        ),
        (
            "bool coverage",
            "fn f(x: bool) { match x { true => {} } }",
            ErrorCode::E1202,
            "exhaustive",
        ),
        (
            "open coverage",
            "fn f(x: i64) { match x { 1 => {} } }",
            ErrorCode::E1202,
            "exhaustive",
        ),
        (
            "argument mode",
            "fn take(x: i64) {} fn f() { let x = 1; take(&x); }",
            ErrorCode::E1702,
            "reference",
        ),
        (
            "assignment place",
            "fn f() { 1 = 2; }",
            ErrorCode::E1704,
            "assignment",
        ),
        (
            "effect obligation",
            "@effects(no_io) fn f() { println(1); }",
            ErrorCode::E2610,
            "effect",
        ),
        (
            "purity obligation",
            "@pure fn f() { println(1); }",
            ErrorCode::E2610,
            "pure",
        ),
    ];
    for (perspective, source, code, detail) in cases {
        let errors = diagnostics(source);
        let matching: Vec<_> = errors
            .iter()
            .filter(|d| d.code == code && d.message.contains(detail))
            .collect();
        assert!(!matching.is_empty(), "{perspective}: {source}: {errors:?}");
        for diagnostic in matching {
            assert_eq!(diagnostic.severity, Severity::Error, "{perspective}");
            let span = diagnostic.primary_span().expect("specific source evidence");
            assert!(
                span.start <= span.end && span.end <= source.len(),
                "{perspective}: {span:?}"
            );
            let copy: Diagnostic =
                serde_json::from_value(serde_json::to_value(diagnostic).unwrap()).unwrap();
            assert_eq!(copy.code, code);
            assert_eq!(copy.message, diagnostic.message);
            assert_eq!(copy.primary_span(), diagnostic.primary_span());
        }
    }
}

#[test]
fn consolidated_rule_count_scales_with_independent_violations() {
    for count in [1, 16, 64] {
        let source: String = (0..count)
            .map(|i| format!("fn f{i}(x: i64) {{ x = 2; }}\n"))
            .collect();
        let errors = diagnostics(&source);
        assert_eq!(errors.len(), count);
        assert!(errors.iter().all(|d| d.code == ErrorCode::E0301));
        let unique: std::collections::HashSet<_> =
            errors.iter().map(|d| d.primary_span().unwrap()).collect();
        assert_eq!(unique.len(), count);
        println!(
            "independent_functions={count} diagnostics={} distinct_spans={}",
            errors.len(),
            unique.len()
        );
    }
}

#[test]
fn consolidated_effect_evidence_survives_cache_without_public_metadata() {
    for purity in [false, true] {
        for undetermined in [false, true] {
            let mut diagnostic = Diagnostic::new(Severity::Error, ErrorCode::E2610, "reworded");
            diagnostic.purity_obligation = purity;
            diagnostic.undetermined = undetermined;
            let stored = serde_json::to_value(&diagnostic).unwrap();
            let replay: Diagnostic = serde_json::from_value(stored).unwrap();
            assert_eq!(replay, diagnostic);
            assert_eq!(replay.purity_obligation, purity);
            assert_eq!(replay.undetermined, undetermined);
            let public = serde_json::to_value(replay.public_view()).unwrap();
            assert!(public.get("purity_obligation").is_none());
            assert_eq!(public["code"], "E2610");
        }
    }
}

#[test]
fn consolidated_select_type_failure_suppresses_only_dependent_errors() {
    for independent in [false, true] {
        let source = format!(
            "fn f() {{ let x = 1; select {{ let value = x.recv() => {{ println(value); {} }} }} }}",
            if independent { "println(missing);" } else { "" }
        );
        let errors = diagnostics(&source);
        assert_eq!(
            errors.iter().filter(|d| d.code == ErrorCode::E0201).count(),
            1,
            "{errors:?}"
        );
        assert_eq!(
            errors.iter().filter(|d| d.code == ErrorCode::E0350).count(),
            usize::from(independent),
            "{errors:?}"
        );
        assert_eq!(errors.len(), 1 + usize::from(independent), "{errors:?}");
    }
}

#[test]
fn diagnostic_phase_matches_producer_and_survives_cache() {
    for (source, code, phase) in [
        (
            "fn f() { 18446744073709551616; }",
            ErrorCode::E0052,
            DiagnosticPhase::Lexing,
        ),
        ("/* open", ErrorCode::E0050, DiagnosticPhase::Lexing),
        ("fn f( {", ErrorCode::E0102, DiagnosticPhase::Parsing),
        (
            "module a; module a;",
            ErrorCode::E0351,
            DiagnosticPhase::Parsing,
        ),
        (
            "fn f() { 1 = 2; }",
            ErrorCode::E1704,
            DiagnosticPhase::Parsing,
        ),
        (
            "fn f() { let x: i32 = 2147483648; }",
            ErrorCode::E0052,
            DiagnosticPhase::Unspecified,
        ),
        (
            "const X: i32 = 2147483648;",
            ErrorCode::E0052,
            DiagnosticPhase::Parsing,
        ),
        (
            "const X: i64 = 1; fn f() { match 1 { X => {} } }",
            ErrorCode::E0102,
            DiagnosticPhase::Unspecified,
        ),
    ] {
        let found = diagnostics(source);
        let diagnostic = found
            .iter()
            .find(|d| d.code == code)
            .unwrap_or_else(|| panic!("{source}: {found:?}"));
        assert_eq!(diagnostic.phase, phase, "{source}: {diagnostic:?}");
        let stored = serde_json::to_value(diagnostic).unwrap();
        let replay: Diagnostic = serde_json::from_value(stored).unwrap();
        assert_eq!(replay, *diagnostic);
        let artifact = crate::compiler_db::syntax::artifact(diagnostic).unwrap();
        let artifact_replay: Diagnostic =
            crate::compiler_db::syntax::decode_artifact(artifact).unwrap();
        assert_eq!(artifact_replay, *diagnostic);
        assert_eq!(
            replay.is_syntax_error(),
            phase != DiagnosticPhase::Unspecified
        );
        let public = serde_json::to_value(replay.public_view()).unwrap();
        assert!(public.get("phase").is_none());
    }
    let legacy: Diagnostic = serde_json::from_value(serde_json::json!({
        "severity": "Error", "code": "E0052", "message": "range", "labels": [],
        "notes": [], "helps": [], "fix_suggestions": []
    }))
    .unwrap();
    assert!(!legacy.is_syntax_error());
    let warning = Diagnostic::new(Severity::Warning, ErrorCode::W2003, "unused")
        .with_phase(DiagnosticPhase::Parsing);
    assert!(!warning.is_syntax_error());
}

#[test]
fn prelude_collection_names_are_available_without_imports() {
    assert!(diagnostics("fn f(xs: Array<i64>, map: Map<i64, i64>) {}").is_empty());
}
