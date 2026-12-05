//! String pattern diagnostics and deterministic coverage scaling.
use super::exhaustiveness::USEFULNESS_OPS;
use crate::diagnostics::{Diagnostic, ErrorCode, Severity};

fn check(source: &str) -> Vec<Diagnostic> {
    let (program, errors) =
        crate::parser::Parser::new(crate::lexer::Lexer::new(source).tokenize().unwrap()).parse();
    assert!(errors.is_empty(), "{errors:?}");
    let mut checker = super::TypeChecker::new();
    crate::register_prelude(&mut checker).unwrap();
    checker.check_program(&program);
    checker.errors
}

#[test]
fn string_patterns_require_an_unguarded_fallback() {
    for arms in [
        r#""a" => 1"#,
        r#""a" => 1, "b" => 2"#,
        r#""a" => 1, _ if true => 2"#,
        r#"x if x == "a" => 1"#,
    ] {
        let errors = check(&format!(
            "fn f(s: String) -> i64 {{ return match s {{ {arms} }}; }} fn main() {{}}"
        ));
        assert_eq!(errors.len(), 1, "{arms}: {errors:?}");
        assert_eq!(errors[0].code, ErrorCode::E1206);
        assert!(errors[0].message.contains("wildcard arm"));
    }
}

#[test]
fn string_pattern_duplicate_and_catchall_warnings_follow_match_policy() {
    for arms in [
        r#""a" => 1, "a" => 2, _ => 0"#,
        r#""a" => 1, "a" if false => 2, _ => 0"#,
        r#""\n" => 1, "
" => 2, _ => 0"#,
        r#"_ => 0, "a" => 1"#,
        r#"value => 0, "a" => 1"#,
    ] {
        let errors = check(&format!(
            "fn f(s: String) -> i64 {{ return match s {{ {arms} }}; }} fn main() {{}}"
        ));
        assert_eq!(errors.len(), 1, "{arms}: {errors:?}");
        assert_eq!(errors[0].code, ErrorCode::W1201);
        assert_eq!(errors[0].severity, Severity::Warning);
    }
    for arms in [
        r#""a" if false => 1, "a" => 2, _ => 0"#,
        r#"_ if false => 1, "a" => 2, fallback => fallback.len()"#,
        r#""é" => 1, "é" => 2, _ => 0"#,
    ] {
        assert!(
            check(&format!(
                "fn f(s: String) -> i64 {{ return match s {{ {arms} }}; }} fn main() {{}}"
            ))
            .is_empty(),
            "{arms}"
        );
    }
}

#[test]
fn string_pattern_type_errors_point_to_the_literal_without_coverage_cascades() {
    for ty in ["i64", "bool", "char", "f64", "Option<i64>"] {
        let source = format!(
            "fn f(value: {ty}) -> i64 {{ return match value {{ \"wrong\" => 1, _ => 0 }}; }} fn main() {{}}"
        );
        let errors = check(&source);
        assert_eq!(errors.len(), 1, "{source}: {errors:?}");
        assert_eq!(errors[0].code, ErrorCode::E1205);
        let span = errors[0].primary_span().unwrap();
        assert_eq!(&source[span.start..span.end], "\"wrong\"");
    }
    for pattern in ["1", "true", "'a'"] {
        let errors = check(&format!(
            "fn main() {{ println(match \"a\" {{ {pattern} => 1, _ => 0 }}); }}"
        ));
        assert_eq!(errors.len(), 1, "{pattern}: {errors:?}");
        assert_eq!(errors[0].code, ErrorCode::E1205);
    }
}

#[test]
fn string_patterns_in_nested_payloads_check_coverage_and_types() {
    for (source, code) in [
        (
            r#"fn f(s: Option<String>) -> i64 { return match s { Some("a") => 1, None => 0 }; }"#,
            ErrorCode::E1202,
        ),
        (
            r#"fn f(s: Option<String>) -> i64 { return match s { Some("a") => 1, Some("a") => 2, _ => 0 }; }"#,
            ErrorCode::W1201,
        ),
        (
            r#"fn f(s: Option<i64>) -> i64 { return match s { Some("a") => 1, _ => 0 }; }"#,
            ErrorCode::E1205,
        ),
    ] {
        let errors = check(&format!("{source} fn main() {{}}"));
        assert_eq!(errors.len(), 1, "{source}: {errors:?}");
        assert_eq!(errors[0].code, code);
    }
}

#[test]
fn string_pattern_arm_results_and_guards_keep_their_type_checks() {
    for (source, code) in [
        (
            r#"fn main() { println(match "a" { "a" => 1, _ => true }); }"#,
            ErrorCode::E1201,
        ),
        (
            r#"fn main() { println(match "a" { "a" if 1 => 1, _ => 0 }); }"#,
            ErrorCode::E0203,
        ),
    ] {
        let errors = check(source);
        assert_eq!(errors.len(), 1, "{source}: {errors:?}");
        assert_eq!(errors[0].code, code);
    }
}

#[test]
fn string_pattern_coverage_is_linear_even_with_many_guarded_catchalls() {
    for count in [8, 32, 128] {
        for length in [1, 64, 1024] {
            for guarded in [false, true] {
                let mut arms = String::new();
                for i in 0..count {
                    if guarded {
                        arms.push_str("_ if false => 0,");
                    }
                    arms.push_str(&format!("\"{}{i}\" => {i},", "x".repeat(length)));
                }
                let source = format!(
                    "fn f(s: String) -> i64 {{ return match s {{ {arms} _ => -1 }}; }} fn main() {{}}"
                );
                USEFULNESS_OPS.with(|ops| ops.set(0));
                let errors = check(&source);
                assert!(errors.is_empty(), "{errors:?}");
                let ops = USEFULNESS_OPS.with(|ops| ops.get());
                assert_eq!(ops, count * if guarded { 2 } else { 1 } + 1);
                eprintln!(
                    "string coverage arms={count} length={length} guarded={guarded} rows={ops}"
                );
            }
        }
    }
}

#[test]
fn string_pattern_nested_coverage_avoids_guarded_wildcard_cross_product() {
    for count in [8, 32, 128] {
        let arms = (0..count)
            .map(|i| format!("Some(_) if false => 0, Some(\"value{i}\") => {i},"))
            .collect::<String>();
        let source = format!(
            "fn f(s: Option<String>) -> i64 {{ return match s {{ {arms} Some(_) => -1, None => -2 }}; }} fn main() {{}}"
        );
        USEFULNESS_OPS.with(|ops| ops.set(0));
        let errors = check(&source);
        assert!(errors.is_empty(), "{errors:?}");
        let ops = USEFULNESS_OPS.with(|ops| ops.get());
        assert!(ops <= 5 * count + 8, "arms={count}, ops={ops}");
        eprintln!("nested string coverage arms={count} guarded=true rows={ops}");
    }
}
