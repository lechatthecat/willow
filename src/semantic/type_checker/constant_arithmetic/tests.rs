use super::*;

fn errors(source: &str) -> Vec<Diagnostic> {
    super::super::check_source(source)
        .into_iter()
        .filter(|d| d.severity == Severity::Error)
        .collect()
}

#[test]
fn constant_zero_divisors_and_overflows_are_located_errors() {
    for (expression, message) in [
        ("1 / 0", "division by constant zero"),
        ("1 % 0", "remainder by constant zero"),
        ("1 / -0", "division by constant zero"),
        ("1 % (3 - 3)", "remainder by constant zero"),
        ("1 / (2 * 0)", "division by constant zero"),
        ("1 / (1 / 2)", "division by constant zero"),
        ("1 / (4 % 2)", "division by constant zero"),
        ("1 / (1 & 2)", "division by constant zero"),
        ("1 / (2 ^ 2)", "division by constant zero"),
        ("1 / (0 | 0)", "division by constant zero"),
        ("1 / (1 >> 2)", "division by constant zero"),
        ("1 / (0 << 2)", "division by constant zero"),
        ("1 / ((1 << 63) << 1)", "division by constant zero"),
        ("1 / (0 ** 2)", "division by constant zero"),
        ("1 / !(-1)", "division by constant zero"),
        ("1 / ZERO", "division by constant zero"),
        ("x / 0", "division by constant zero"),
        ("x % ZERO", "remainder by constant zero"),
        ("-9223372036854775808 / -1", "constant integer overflow"),
        (
            "(-9223372036854775807 - 1) / (0 - 1)",
            "constant integer overflow",
        ),
        ("-9223372036854775808 % -1", "constant integer overflow"),
        ("MIN / NEG", "constant integer overflow"),
    ] {
        let source = format!(
            "const ZERO: i64 = 0; const MIN: i64 = -9223372036854775808; const NEG: i64 = -1; fn f(x: i64) -> i64 {{ return {expression}; }} fn main() {{}}"
        );
        let diagnostics = errors(&source);
        assert_eq!(diagnostics.len(), 1, "{expression}: {diagnostics:?}");
        let diagnostic = &diagnostics[0];
        assert_eq!(diagnostic.code, ErrorCode::E0202);
        assert!(diagnostic.message.contains(message), "{diagnostic:?}");
        let span = diagnostic.labels[0].span;
        let start = source.find("return ").unwrap() + "return ".len();
        assert!(span.start >= start && span.end <= start + expression.len());
    }
}

#[test]
fn constant_division_power_full_exponent_range() {
    for exponent in [
        0,
        1,
        u64::from(u32::MAX) - 1,
        u64::from(u32::MAX),
        u64::from(u32::MAX) + 1,
        u64::from(u32::MAX) + 2,
        i64::MAX as u64 - 1,
        i64::MAX as u64,
        u64::MAX - 1,
        u64::MAX,
    ] {
        for ty in ["i64", "u64"] {
            if ty == "i64" && exponent > i64::MAX as u64 {
                continue;
            }
            for op in ["/", "%"] {
                for (divisor, expected) in [
                    (format!("0 ** {exponent}"), usize::from(exponent != 0)),
                    (format!("(1 ** {exponent}) - 1"), 1),
                ] {
                    let source = format!("fn main() {{ let x: {ty} = 1 {op} ({divisor}); }}");
                    let diagnostics = errors(&source);
                    assert_eq!(diagnostics.len(), expected, "{source}: {diagnostics:?}");
                    if expected != 0 {
                        assert_eq!(diagnostics[0].code, ErrorCode::E0202);
                        assert!(diagnostics[0].message.contains("by constant zero"));
                    }
                }
                if ty == "i64" {
                    let source = format!(
                        "fn main() {{ let x = -9223372036854775808 {op} ((-1) ** {exponent}); }}"
                    );
                    let diagnostics = errors(&source);
                    assert_eq!(
                        diagnostics.len(),
                        (exponent & 1) as usize,
                        "{source}: {diagnostics:?}"
                    );
                    if exponent & 1 != 0 {
                        assert!(diagnostics[0].message.contains("constant integer overflow"));
                    }
                }
            }
        }
    }
}

#[test]
fn constant_division_power_preserves_overflow_and_invalid_exponent_policy() {
    for expression in [
        "1 / ((2 ** 4294967295) * 0)",
        "1 / ((2 ** 4294967296) * 0)",
        "1 / ((2 ** 9223372036854775807) * 0)",
        "1 / (((-2) ** 4294967297) * 0)",
        "1 / ((2 ** 63) * 0)",
        "1 / ((0 ** (0 - 1)) * 0)",
        "1 / ((1 ** (0 - 1)) * 0)",
        "1 / (((-1) ** (0 - 1)) * 0)",
    ] {
        let diagnostics = errors(&format!("fn main() {{ let x = {expression}; }}"));
        assert!(diagnostics.is_empty(), "{expression}: {diagnostics:?}");
    }
    // The signed minimum is still representable at bits - 1 for a negative base.
    let diagnostics = errors("fn main() { let x = ((-2) ** 63) / -1; }");
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert!(diagnostics[0].message.contains("constant integer overflow"));
}

#[test]
fn constant_division_preserves_dynamic_float_and_policy_dependent_expressions() {
    for source in [
        "fn f(x: i64, y: i64) -> i64 { return x / y; }",
        "fn f(x: i64, y: i64) -> i64 { return x % y; }",
        "fn f(x: i64) -> i64 { return x / -1; }",
        "fn f(x: i64) -> i64 { return x % -1; }",
        "fn f() { let zero = 0; let x = 1 / zero; }",
        "const ZERO: i64 = 0; fn f(ZERO: i64) -> i64 { return 1 / ZERO; }",
        "fn f() { let mut zero = 0; zero = 1; let x = 1 / zero; }",
        "fn zero() -> i64 { return 0; } fn f() { let x = 1 / zero(); }",
        "fn f() { let x = 1.0 / 0.0; let y = 1.0 % 0.0; }",
        "fn f() { let x = 0 / 1; let y = -7 % 2; }",
        "fn f() { let x = -9223372036854775808 / 1; }",
        "fn f() { let x = 1 / ((9223372036854775807 + 1) * 0); }",
        "fn f() { let x = 1 / ((1 << 64) - 1); }",
    ] {
        let diagnostics = errors(&format!("{source} fn main() {{}}"));
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
    }
}

#[test]
fn constant_division_checks_all_integer_widths_and_contexts() {
    for (ty, min) in [
        ("i8", "-128"),
        ("i16", "-32768"),
        ("i32", "-2147483648"),
        ("i64", "-9223372036854775808"),
    ] {
        for op in ["/", "%"] {
            let diagnostics = errors(&format!("fn main() {{ let x: {ty} = {min} {op} -1; }}"));
            assert_eq!(diagnostics.len(), 1, "{ty} {op}: {diagnostics:?}");
            assert!(diagnostics[0].message.contains("constant integer overflow"));
        }
    }
    for ty in ["i8", "i16", "i32", "i64", "u8", "u16", "u32", "u64"] {
        for op in ["/", "%"] {
            let diagnostics = errors(&format!("fn main() {{ let x: {ty} = 1 {op} 0; }}"));
            assert_eq!(diagnostics.len(), 1, "{ty} {op}: {diagnostics:?}");
            assert!(diagnostics[0].message.contains("by constant zero"));
        }
    }
    for body in [
        "if false { let x = 1 / 0; }",
        "let f = || 1 / 0;",
        "defer { let x = 1 % 0; }",
        "let xs = [1 / 0];",
        "let mut x = 1; x /= 0;",
        "let mut x = 1; x %= 0;",
        "let x = 1 / (1 / 0);",
    ] {
        let diagnostics = errors(&format!("fn main() {{ {body} }}"));
        assert_eq!(diagnostics.len(), 1, "{body}: {diagnostics:?}");
        assert!(diagnostics[0].message.contains("by constant zero"));
    }
}

#[test]
fn constant_division_walk_counts_are_linear_for_deep_and_wide_trees() {
    for size in [8, 64, 512] {
        // Left-deep divisions must not rescan each growing prefix.
        for expression in [
            format!("1{}", " / 1".repeat(size)),
            format!("1 / (0{})", " + 0".repeat(size)),
        ] {
            VISITS.with(|visits| visits.set(0));
            let diagnostics = errors(&format!("fn main() {{ let x = {expression}; }}"));
            let expected = usize::from(expression.contains("(0"));
            assert_eq!(diagnostics.len(), expected);
            let visits = VISITS.with(|visits| visits.get());
            assert_eq!(visits, 4 * (size + expected) + 1, "size={size}");
        }
        for (expression, visits_per_expression) in
            [("1 / 0", 5), ("1 / (0 ** 9223372036854775807)", 9)]
        {
            VISITS.with(|visits| visits.set(0));
            let body = (0..size)
                .map(|i| format!("let x{i} = {expression};\n"))
                .collect::<String>();
            assert_eq!(errors(&format!("fn main() {{ {body} }}")).len(), size);
            assert_eq!(
                VISITS.with(|visits| visits.get()),
                visits_per_expression * size
            );
        }
    }
}
