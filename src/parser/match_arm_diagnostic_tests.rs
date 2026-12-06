use super::*;
use crate::lexer::Lexer;
use crate::parser::ast::ExprKind;

fn errors(source: &str) -> Vec<Diagnostic> {
    Parser::new(Lexer::new(source).tokenize().unwrap())
        .parse()
        .1
}

#[test]
fn match_arm_targeted_diagnostics() {
    // Control flow, all assignment operators and lvalue shapes, and tail shapes.
    for (body, message, help, marker) in [
        (
            "break",
            "`break` in a match arm requires a block",
            "{ break; }",
            "break",
        ),
        (
            "continue",
            "`continue` in a match arm requires a block",
            "{ continue; }",
            "continue",
        ),
        (
            "n = v",
            "assignment in a match arm requires a block",
            "wrap the assignment in a block",
            "=",
        ),
        (
            "n += v",
            "assignment in a match arm requires a block",
            "wrap the assignment in a block",
            "+=",
        ),
        (
            "n -= v",
            "assignment in a match arm requires a block",
            "wrap the assignment in a block",
            "-=",
        ),
        (
            "n *= v",
            "assignment in a match arm requires a block",
            "wrap the assignment in a block",
            "*=",
        ),
        (
            "n /= v",
            "assignment in a match arm requires a block",
            "wrap the assignment in a block",
            "/=",
        ),
        (
            "n %= v",
            "assignment in a match arm requires a block",
            "wrap the assignment in a block",
            "%=",
        ),
        (
            "n &= v",
            "assignment in a match arm requires a block",
            "wrap the assignment in a block",
            "&=",
        ),
        (
            "n |= v",
            "assignment in a match arm requires a block",
            "wrap the assignment in a block",
            "|=",
        ),
        (
            "n ^= v",
            "assignment in a match arm requires a block",
            "wrap the assignment in a block",
            "^=",
        ),
        (
            "n <<= v",
            "assignment in a match arm requires a block",
            "wrap the assignment in a block",
            "<<=",
        ),
        (
            "n >>= v",
            "assignment in a match arm requires a block",
            "wrap the assignment in a block",
            ">>=",
        ),
        (
            "obj.field += v",
            "assignment in a match arm requires a block",
            "wrap the assignment in a block",
            "+=",
        ),
        (
            "a[i] = v",
            "assignment in a match arm requires a block",
            "wrap the assignment in a block",
            "=",
        ),
        (
            "C::field = v",
            "assignment in a match arm requires a block",
            "wrap the assignment in a block",
            "=",
        ),
        (
            "{ let y = 1; y }",
            "block arms cannot yield a value",
            "helper function and call it as an expression arm",
            "y }",
        ),
        ("{ 1 }", "block arms cannot yield a value", "add `;`", "1"),
        (
            "{ f() }",
            "block arms cannot yield a value",
            "helper function",
            "f()",
        ),
        (
            "{ (n + v) }",
            "block arms cannot yield a value",
            "helper function",
            "(n + v)",
        ),
    ] {
        let prefix = "fn main() { match true { true => ";
        let source = format!("{prefix}{body}, false => {{}} }} }}");
        let diagnostics = errors(&source);
        let error = diagnostics
            .iter()
            .find(|e| e.message == message)
            .unwrap_or_else(|| panic!("{source}: {diagnostics:?}"));
        assert!(error.helps.iter().any(|h| h.contains(help)), "{error:?}");
        if message.starts_with("assignment") {
            // The fixes wrap exactly the statement that was written.
            let mut fixed = source.clone();
            for fix in error.fix_suggestions.iter().rev() {
                fixed.replace_range(fix.span.start..fix.span.end, &fix.replacement);
            }
            assert!(fixed.contains(&format!("=> {{ {body}; }},")), "{fixed}");
        }
        assert_eq!(
            error.primary_span().unwrap().start,
            prefix.len() + body.find(marker).unwrap(),
            "{source}"
        );
        assert!(
            diagnostics
                .iter()
                .all(|e| !e.helps.iter().any(|h| h.contains("rename"))),
            "{diagnostics:?}"
        );
    }
}

#[test]
fn block_arm_value_error_covers_the_whole_trailing_expression() {
    // Operators, calls, paths, prefixes and postfix chains; the label starts
    // at the first token of the value and ends at its last.
    for value in [
        "1 + i64::max(a, b)",
        "a * b + c",
        "g(1) + 2",
        "g(1, h(2))",
        "i64::max(a, b)",
        "-n",
        "!flag",
        "x.len()",
        "s.trim().len() + 1",
        "a[0] + 1",
        "(n + v) * 2",
        "n == v",
        "a && b",
        "a || b && c",
        "n << 2",
        "\"s\" + \"t\"",
        "[1, 2]",
        "obj.field",
        "n",
        "Point { x: 1 }.x",
    ] {
        for lead in ["", "let y = 1; ", "println(1); g(2); "] {
            let prefix = format!("fn main() {{ match true {{ true => {{ {lead}");
            let source = format!("{prefix}{value} }}, false => {{}} }} }}");
            let diagnostics = errors(&source);
            let error = diagnostics
                .iter()
                .find(|e| e.message == "block arms cannot yield a value")
                .unwrap_or_else(|| panic!("{source}: {diagnostics:?}"));
            let span = error.primary_span().unwrap();
            assert_eq!(
                (span.start, span.end),
                (prefix.len(), prefix.len() + value.len()),
                "{source}: {:?}",
                &source[span.start..span.end]
            );
            assert_eq!(diagnostics.len(), 1, "{source}: {diagnostics:?}");
        }
    }
}

#[test]
fn match_arm_valid_and_context_boundaries() {
    for body in [
        "{ break; }",
        "{ continue; }",
        "{ n += v; }",
        "{ n = v; }",
        "return",
        "return v",
        "n == v",
        "n >= v",
        "n >> v",
        "helper()",
        "if true { 1 } else { 2 }",
        "{ let y = 1; y; }",
        "{ match false { _ => {} } n; }",
    ] {
        let source = format!("fn main() {{ while true {{ match true {{ _ => {body} }} }} }}");
        assert!(
            errors(&source).is_empty(),
            "{source}: {:?}",
            errors(&source)
        );
    }
    for source in [
        "fn main() { 1 }",
        "fn main() { match true { _ => {} } 1 }",
        "fn main() { match true { _ => { match false { _ => {} } } } 1 }",
    ] {
        assert!(errors(source).is_empty(), "{source}: {:?}", errors(source));
    }
    for (source, expected) in [
        (
            "fn main() { match true { _ => { let y = 1 } } }",
            "expected `;` after statement",
        ),
        (
            "fn main() { match true { _ => { while true { 1 } } } }",
            "tail position",
        ),
    ] {
        let diagnostics = errors(source);
        assert!(
            diagnostics.iter().any(|e| e.message.contains(expected)),
            "{source}: {diagnostics:?}"
        );
        assert!(
            diagnostics
                .iter()
                .all(|e| !e.message.contains("block arms")),
            "{diagnostics:?}"
        );
    }
    let source = "fn main() { match true { _ => { match false { _ => { 2 } } 3 } } }";
    assert_eq!(
        errors(source)
            .iter()
            .filter(|e| e.message == "block arms cannot yield a value")
            .count(),
        2
    );
}

#[test]
fn match_arm_diagnostic_reads_scale_linearly() {
    for body in [
        "break",
        "n += v",
        "{ let y = 1; y }",
        "{ match false { _ => { 2 } } 3 }",
    ] {
        let mut samples = Vec::new();
        for n in [8, 16, 32, 64] {
            let source = format!(
                "fn main() {{ {} }}",
                format!("match true {{ _ => {body} }} ").repeat(n)
            );
            PARSER_TOKEN_READS.with(|c| c.set(0));
            let diagnostics = errors(&source);
            assert!(!diagnostics.is_empty());
            samples.push((n, PARSER_TOKEN_READS.with(|c| c.get())));
        }
        let slope = (samples[1].1 - samples[0].1) / 8;
        for pair in samples.windows(2) {
            assert_eq!(pair[1].1 - pair[0].1, slope * (pair[1].0 - pair[0].0));
        }
        eprintln!("{body}: {samples:?}");
    }
}

#[test]
fn match_arm_nested_depth_scales_and_restores_after_error() {
    let mut samples = Vec::new();
    for depth in [8, 16, 32, 64] {
        let source = format!(
            "fn main() {{ {} {} }}",
            "match true { _ => { ".repeat(depth),
            "1 } } ".repeat(depth),
        );
        PARSER_TOKEN_READS.with(|c| c.set(0));
        let diagnostics = errors(&source);
        assert_eq!(diagnostics.len(), depth);
        assert!(
            diagnostics
                .iter()
                .all(|e| e.message == "block arms cannot yield a value")
        );
        samples.push((depth, PARSER_TOKEN_READS.with(|c| c.get())));
    }
    let slope = (samples[1].1 - samples[0].1) / 8;
    for pair in samples.windows(2) {
        assert_eq!(pair[1].1 - pair[0].1, slope * (pair[1].0 - pair[0].0));
    }
    eprintln!("nested depth: {samples:?}");

    // An early parse_block error must restore the caller's context.
    let tokens = Lexer::new("match true { _ => { fn next() {} }")
        .tokenize()
        .unwrap();
    let mut parser = Parser::new(tokens);
    parser.match_arm_block_depth = Some(42);
    assert!(parser.parse_match_expr().is_err());
    assert_eq!(parser.match_arm_block_depth, Some(42));
}

#[test]
fn block_arm_control_tail_metadata_and_clone() {
    use super::iter::{AstEvent, AstWalk};
    for (body, expected) in [
        ("{ match true { _ => 1 } }", 1),
        ("{ match true { _ => 1 }; }", 0),
        ("{ match true { _ => 1 } println(0); }", 0),
        ("{ if true { match true { _ => 1 } } }", 0),
        ("{ while true { match true { _ => 1 } } }", 0),
        ("{ let (a, b) = (1, 2); match true { _ => a } }", 1),
    ] {
        let source = format!("match true {{ _ => {body} }}");
        let mut parser = Parser::new(Lexer::new(&source).tokenize().unwrap());
        let expr = parser.parse_match_expr().unwrap();
        for root in [&expr, &expr.clone()] {
            let marked: Vec<_> = AstWalk::new(AstEvent::Expr(root))
                .filter_map(|event| match event {
                    AstEvent::Expr(Expr {
                        kind: ExprKind::Match { data: m },
                        span: _m_span,
                        ..
                    }) if m.block_arm_tail => Some(*_m_span),
                    _ => None,
                })
                .collect();
            assert_eq!(marked.len(), expected, "{source}");
            for m in marked {
                assert!(source[m.start..m.end].starts_with("match true"));
                assert!(source[m.start..m.end].ends_with('}'));
            }
        }
        assert_eq!(parser.match_arm_block_depth, None);
    }
}

#[test]
fn block_arm_control_tail_parser_work_scales_linearly() {
    for shape in ["wide", "deep", "if"] {
        let mut samples = Vec::new();
        for n in [8, 16, 32, 64] {
            let body = match shape {
                "wide" => "match true { _ => { match true { _ => 1 } } } ".repeat(n),
                "deep" => format!("{}1{}", "match true { _ => { ".repeat(n), " } }".repeat(n)),
                _ => format!("{}1{}", "if true { ".repeat(n), " }".repeat(n)),
            };
            let source = format!("fn main() {{ match true {{ _ => {{ {body} }} }} }}");
            let tokens = Lexer::new(&source).tokenize().unwrap();
            PARSER_TOKEN_READS.with(|c| c.set(0));
            let (_, diagnostics) = Parser::new(tokens).parse();
            if shape == "wide" {
                assert!(diagnostics.is_empty(), "{diagnostics:?}");
            } else {
                assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
                assert_eq!(diagnostics[0].message, "block arms cannot yield a value");
            }
            samples.push((n, PARSER_TOKEN_READS.with(|c| c.get())));
        }
        let slope = (samples[1].1 - samples[0].1) / 8;
        for pair in samples.windows(2) {
            assert_eq!(pair[1].1 - pair[0].1, slope * (pair[1].0 - pair[0].0));
        }
        eprintln!("{shape}: {samples:?}");
    }
}

#[test]
fn block_arm_control_conditional_context_restores_on_failure() {
    let mut parser = Parser::new(Lexer::new("if true { fn next() {}").tokenize().unwrap());
    parser.match_arm_block_depth = Some(0);
    parser.match_arm_conditional_depth = Some(42);
    assert!(parser.parse_if().is_err());
    assert_eq!(parser.match_arm_block_depth, Some(0));
    assert_eq!(parser.match_arm_conditional_depth, Some(42));
    assert!(errors("fn main() { if true { 1 } else { 2 } }").is_empty());
    for source in [
        "fn main() { if true { 1 } else { 2 } println(3); }",
        "fn main() { match true { _ => { while true { if true { 1 } } } } }",
    ] {
        let diagnostics = errors(source);
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("tail position"))
        );
        assert!(
            diagnostics
                .iter()
                .all(|d| d.message != "block arms cannot yield a value")
        );
    }
}

#[test]
fn match_arm_reports_assignment_and_break_together() {
    let source = r#"fn main() {
        let xs: Array<Result<i64, String>> = [Ok(1), Err("x")];
        let mut n = 0;
        for r in xs {
            match r { Ok(v) => n = n + v, Err(_) => break, }
        }
        println(n);
    }"#;
    let diagnostics = errors(source);
    assert_eq!(diagnostics.len(), 2, "{diagnostics:?}");
    assert_eq!(
        diagnostics[0].message,
        "assignment in a match arm requires a block"
    );
    assert_eq!(
        diagnostics[1].message,
        "`break` in a match arm requires a block"
    );
}

#[test]
fn match_arm_recovery_preserves_later_diagnostics() {
    // Operators, lvalue shapes, nested delimiters and optional arm commas.
    for body in [
        "n = v",
        "n += v",
        "n -= v",
        "n *= v",
        "n /= v",
        "n %= v",
        "n &= v",
        "n |= v",
        "n ^= v",
        "n <<= v",
        "n >>= v",
        "obj.field = v",
        "a[i] = v",
        "C::field = v",
        "n = f(1, 2)",
        "n = [1, 2]",
        "n = (1, 2)",
        "n = if true { 1 } else { 2 }",
        "n = match true { true => 1, false => 2 }",
        "break",
        "continue",
    ] {
        for separator in [",", ""] {
            let source = format!(
                "fn main() {{ match true {{ true => {body}{separator} false => break }} }}"
            );
            let diagnostics = errors(&source);
            assert_eq!(diagnostics.len(), 2, "{source}: {diagnostics:?}");
            assert!(diagnostics[0].message.contains("requires a block"));
            assert_eq!(
                diagnostics[1].message,
                "`break` in a match arm requires a block"
            );
        }
    }
    for (arms, expected) in [
        ("true => break, false => n = 1", 2),
        (
            "true => n = match false { _ => continue }, false => break",
            3,
        ),
        ("true => { 1 }, false => break", 2),
        ("true => break, false => { 1 }", 2),
        ("true => n = 1, false => {}", 1),
        ("true => {}, false => break,", 1),
    ] {
        let source = format!("fn main() {{ match true {{ {arms} }} }} fn next() {{}}");
        let (program, diagnostics) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
        assert_eq!(diagnostics.len(), expected, "{source}: {diagnostics:?}");
        assert_eq!(program.items.len(), 2, "recovery lost a function");
    }
    for source in [
        "fn main() { match true { _ => n = } }",
        "fn main() { match true { _ => break",
        "fn main() { match true { _ => n = f(1,",
    ] {
        assert!(!errors(source).is_empty(), "{source}");
    }
}

#[test]
fn match_arm_recovery_work_scales_linearly() {
    for shape in ["wide", "rhs", "deep"] {
        let mut samples = Vec::new();
        for n in [8, 16, 32, 64] {
            let (body, count) = match shape {
                "wide" => (
                    format!(
                        "match true {{ {} }}",
                        "_ => n = f(1, 2), _ => break,".repeat(n)
                    ),
                    2 * n,
                ),
                "rhs" => (
                    format!(
                        "match true {{ _ => n = f({}), _ => break }}",
                        vec!["1"; n].join(",")
                    ),
                    2,
                ),
                _ => (
                    format!(
                        "{}0{}",
                        "match true { _ => n = ".repeat(n),
                        ", _ => break }".repeat(n)
                    ),
                    2 * n,
                ),
            };
            let source = format!("fn main() {{ {body} }}");
            let tokens = Lexer::new(&source).tokenize().unwrap();
            PARSER_TOKEN_READS.with(|c| c.set(0));
            let (_, diagnostics) = Parser::new(tokens).parse();
            assert_eq!(diagnostics.len(), count, "{diagnostics:?}");
            samples.push((n, PARSER_TOKEN_READS.with(|c| c.get())));
        }
        let slope = (samples[1].1 - samples[0].1) / 8;
        for pair in samples.windows(2) {
            assert_eq!(pair[1].1 - pair[0].1, slope * (pair[1].0 - pair[0].0));
        }
        eprintln!("recovery {shape}: {samples:?}");
    }
}
