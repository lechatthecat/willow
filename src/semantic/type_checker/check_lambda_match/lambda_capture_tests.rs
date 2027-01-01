//! What a lambda takes from its enclosing function, and what that makes it.
//!
//! These regression tests were first written when a capture was an error
//! (it used to silently read 0). Closure conversion gave lambdas a real
//! environment, so the same 30 shapes now pin the OPPOSITE answer: the
//! capture is accepted, recorded in slot order, and carried by the callable
//! environment. The scan itself is the same code, so a container the
//! shared walk misses is still a silent wrong answer —
//! now a capture the environment never carries rather than a missed error.
//!
//! 1 read capture, 2 param use, 3 own `let`, 4 shadowing param, 5 block-
//! scoped `let`, 6 sibling-scope leak, 7 nested `if`, 8 loop body, 9 match
//! arm, 10 match binding, 11 `for` variable, 12 nested-lambda inner param,
//! 13 nested lambda captures the outer lambda's param, 14 free fn call,
//! 15 call argument, 16 ternary, 17 block body, 18 enclosing param,
//! 19 index expression, 20 range bound, 21 `defer` body, 22 `new`
//! argument, 23 array-literal element, 24 index-assignment target,
//! 25 `for` iterable, 26 `while` condition, 27 a `let` initializer is not
//! excused by its own binding, 28 match payload binding.
//!
//! Then the rules the environment brought with it:
//! 29 `self` is a reference capture, 30 immutable capture writes are E0301, 31 `let mut`
//! permits sharing, 32 the write is reported once, 33 a mutable capture
//! cannot cross an ordinary task boundary, 34 captures work in `fn` values,
//! 35 non-capturing lambdas also use `fn`, 36 calling a captured function
//! value captures it, 37 repeated mentions share one slot, 38 slots follow
//! first-mention order, 39 a field write THROUGH a capture is not a write
//! to it, 40 a capture two frames up rides both environments.
use crate::diagnostics::Diagnostic;
use crate::parser::ast::Item;
use crate::parser::iter::{AstEvent, AstWalk};

#[test]
fn deep_capture_scan_uses_a_one_megabyte_stack() {
    use super::*;
    std::thread::Builder::new()
        .stack_size(1024 * 1024)
        .spawn(|| {
            let mut checker = TypeChecker::new();
            let span = Span::new(0, 0, 1, 1);
            checker.symbols.push_scope();
            checker.symbols.define_var(
                "outer".into(),
                crate::semantic::symbols::VarInfo {
                    ty: Type::I64,
                    mutable: false,
                    is_param: false,
                    declaration_span: span,
                },
            );
            let mut expr = Expr {
                kind: ExprKind::Var {
                    name: "outer".into(),
                },
                span,
                id: ExprId::fresh(),
            };
            for _ in 0..50_000 {
                expr = Expr {
                    kind: ExprKind::TryPropagate {
                        expr: Box::new(expr),
                    },
                    span,
                    id: ExprId::fresh(),
                };
            }
            let lambda = Expr {
                id: ExprId::fresh(),
                span,
                kind: LambdaExpr {
                    params: Vec::new(),
                    return_type: None,
                    body: LambdaBody::Expr(Box::new(expr)),
                },
            };
            let mut scan = CaptureScan::new(&checker);
            scan.walk(AstEvent::Lambda(lambda.with_kind(&lambda.kind)));
            let captured = &scan.finished[&lambda.id];
            assert_eq!(
                captured
                    .names
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                ["outer"]
            );
            assert!(captured.writes.is_empty());
            assert_eq!(scan.scopes.len(), 1);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn nested_capture_scan_is_linear_in_syntax_and_environment_slots() {
    use super::CAPTURE_SCAN_STEPS;
    for depth in [16, 32, 64, 128] {
        let source = format!(
            "fn main() {{ let x = 1; {}{} }}",
            "let f = || { ".repeat(depth),
            "return x + x; }; ".repeat(depth),
        );
        CAPTURE_SCAN_STEPS.with(|steps| steps.set(0));
        let (errors, captures) = scan(&source);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(captures.len(), depth);
        assert!(captures.iter().all(|names| names == &["x"]));
        let steps = CAPTURE_SCAN_STEPS.with(|steps| steps.get());
        assert!((depth..=32 * depth).contains(&steps), "{depth}: {steps}");
        eprintln!(
            "capture syntax: depth={depth}, slots={}, steps={steps}",
            captures.len()
        );
    }
}

#[test]
fn capture_reference_scan_preserves_order_and_linear_work() {
    use super::*;
    for depth in [8, 16, 32, 64] {
        for calls in [1, 8, 32] {
            let source = format!(
                "fn pair(a: i64, b: &mut i64) {{ b = b + a; }} fn main() {{ let a = 1; let mut b = 0; {}{}{} }}",
                "let f = || { ".repeat(depth),
                "pair(a, &mut b); ".repeat(calls),
                "}; ".repeat(depth),
            );
            let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
            let (program, errors) = crate::parser::Parser::new(tokens).parse();
            assert!(errors.is_empty(), "{errors:?}");
            let mut checker = TypeChecker::new();
            crate::register_prelude(&mut checker).unwrap();
            CAPTURE_SCAN_STEPS.set(0);
            checker.check_program(&program);
            assert!(checker.errors.is_empty(), "{:?}", checker.errors);
            assert_eq!(checker.lambda_captures.len(), depth);
            for captures in checker.lambda_captures.values() {
                assert_eq!(captures.len(), 2);
                assert_eq!(captures[0].name, "a");
                assert!(!captures[0].mutable);
                assert_eq!(captures[1].name, "b");
                assert!(captures[1].mutable);
            }
            let steps = CAPTURE_SCAN_STEPS.get();
            assert!(steps <= 32 * (depth + calls), "{depth} {calls}: {steps}");
            eprintln!(
                "capture reference scan: depth={depth}, calls={calls}, slots={}, steps={steps}",
                2 * depth
            );
        }
    }
}

#[test]
fn capture_reference_scan_does_not_box_referents_or_readonly_uses() {
    use super::*;
    let source = "class Box { pub n: i64; } fn bump(n: &mut i64) {} fn read(n: &i64) {} fn main() { let b = new Box(1); let xs = [1]; let mut n = 1; let f = || { bump(&mut b.n); bump(&mut xs[0]); read(&n); }; }";
    let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
    let (program, errors) = crate::parser::Parser::new(tokens).parse();
    assert!(errors.is_empty(), "{errors:?}");
    let mut checker = TypeChecker::new();
    crate::register_prelude(&mut checker).unwrap();
    checker.check_program(&program);
    assert!(checker.errors.is_empty(), "{:?}", checker.errors);
    let captures = checker.lambda_captures.values().next().unwrap();
    assert_eq!(captures.len(), 3);
    assert!(captures.iter().all(|capture| !capture.mutable));
}

#[test]
fn nested_capture_writes_report_each_assignment_once() {
    let errors = check(
        "fn main() { let n = 0; let outer = || { let inner = || { n = 1; n = 2; }; inner(); }; outer(); }",
    );
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(
        errors
            .iter()
            .all(|error| error.code == crate::diagnostics::ErrorCode::E0301),
        "{errors:?}"
    );
    assert_ne!(errors[0].primary_span(), errors[1].primary_span());
}

#[test]
fn capture_reference_rejection_reports_each_write_once() {
    for declaration in ["let n = 0;", ""] {
        let parameter = if declaration.is_empty() {
            "n: &mut i64"
        } else {
            ""
        };
        let source = format!(
            "fn bump(n: &mut i64) {{}} fn bad({parameter}) {{ {declaration} let outer = || {{ let inner = || {{ bump(&mut n); bump(&mut n); }}; inner(); }}; }}",
        );
        let errors = check(&source);
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(
            errors
                .iter()
                .all(|error| error.code == crate::diagnostics::ErrorCode::E0301),
            "{errors:?}"
        );
        assert_ne!(errors[0].primary_span(), errors[1].primary_span());
    }
}

/// Check `src`, and report both its diagnostics and what each lambda
/// captures — outer lambdas first, and within one lambda in the order the
/// closure environment lays its slots out.
fn scan(src: &str) -> (Vec<Diagnostic>, Vec<Vec<String>>) {
    let tokens = crate::lexer::Lexer::new(src).tokenize().expect("lex");
    let (program, parse_errors) = crate::parser::Parser::new(tokens).parse();
    assert!(parse_errors.is_empty(), "parse errors: {parse_errors:?}");
    let mut checker = crate::semantic::TypeChecker::new();
    checker.set_enforce_send_sync(true);
    crate::register_prelude(&mut checker).expect("prelude");
    checker.check_program(&program);
    let mut captures = Vec::new();
    let mut collect_captures = |body| {
        for event in AstWalk::new(AstEvent::Block(body)) {
            if let AstEvent::Lambda(lambda) = event
                && let Some(slots) = checker.lambda_captures.get(&lambda.id)
            {
                captures.push(slots.iter().map(|slot| slot.name.clone()).collect());
            }
        }
    };
    for item in &program.items {
        match item {
            Item::Function(f) => collect_captures(&f.body),
            Item::Class(c) => {
                for method in &c.methods {
                    collect_captures(&method.body);
                }
            }
            _ => {}
        }
    }
    (checker.errors, captures)
}

fn check(src: &str) -> Vec<Diagnostic> {
    scan(src).0
}

fn ok(src: &str) {
    let d = check(src);
    assert!(d.is_empty(), "expected clean, got {d:?}");
}

/// `src` checks clean and its lambdas capture exactly `expected`, one row
/// per lambda in source order.
fn captures(src: &str, expected: &[&[&str]]) {
    let (diagnostics, actual) = scan(src);
    assert!(
        diagnostics.is_empty(),
        "expected clean, got {diagnostics:?}"
    );
    let expected: Vec<Vec<String>> = expected
        .iter()
        .map(|l| l.iter().map(|n| (*n).to_string()).collect())
        .collect();
    assert_eq!(actual, expected, "capture slots differ");
}

/// The one lambda in `src` captures exactly `names`.
fn captures_one(src: &str, names: &[&str]) {
    captures(src, &[names]);
}

fn no_capture(src: &str) {
    captures(src, &[&[]]);
}

fn err(src: &str, code: &str) {
    let d = check(src);
    assert!(
        d.iter().any(|d| format!("{:?}", d.code) == code),
        "expected {code}, got {d:?}"
    );
}

/// `src` reports exactly one diagnostic, with code `code`. Captures reach
/// the checker twice — once in the scan, once in the body check — so a rule
/// written in the wrong place reads as a duplicate rather than a miss.
fn only_err(src: &str, code: &str) {
    let d = check(src);
    assert_eq!(d.len(), 1, "expected exactly one diagnostic, got {d:?}");
    assert_eq!(format!("{:?}", d[0].code), code, "got {d:?}");
}

#[test]
fn c01_read_capture_is_recorded() {
    captures_one(
        "fn main() { let y = 10; let f = |x: i64| x + y; println(f(1)); }",
        &["y"],
    );
}

#[test]
fn c02_param_use_is_not_a_capture() {
    no_capture("fn main() { let f = |x: i64| x * 2; println(f(3)); }");
}

#[test]
fn c03_own_let_is_not_a_capture() {
    no_capture("fn main() { let f = |x: i64| { let d = x + 1; return d * 2; }; println(f(3)); }");
}

#[test]
fn c04_shadowing_param_is_not_a_capture() {
    // The lambda param shadows the outer local of the same name.
    no_capture("fn main() { let y = 10; let f = |y: i64| y * 2; println(f(3)); }");
}

#[test]
fn c05_block_scoped_let_is_not_a_capture() {
    no_capture(
        "fn main() { let f = |c: bool| { if c { let t = 1; return t; } return 0; }; println(f(true)); }",
    );
}

#[test]
fn c06_sibling_scope_leak_is_a_capture() {
    // `t` bound in the if-block is OUT of scope afterwards; the later use
    // reads the enclosing fn's `t`, so the environment must carry it.
    captures_one(
        "fn main() { let t = 9; let f = |c: bool| { if c { let t = 1; println(t); } return t; }; println(f(true)); }",
        &["t"],
    );
}

#[test]
fn c07_capture_in_nested_if() {
    captures_one(
        "fn main() { let y = 1; let f = |c: bool| { if c { return y; } return 0; }; println(f(true)); }",
        &["y"],
    );
}

#[test]
fn c08_capture_in_loop_body() {
    captures_one(
        "fn main() { let y = 1; let f = |n: i64| { let mut t = 0; for i in 0..n { t = t + y; } return t; }; println(f(3)); }",
        &["y"],
    );
}

#[test]
fn c09_capture_in_match_arm() {
    captures_one(
        "fn main() { let y = 1; let f = |o: Option<i64>| match o { Some(v) => v + y, None => 0, }; println(f(Some(1))); }",
        &["y"],
    );
}

#[test]
fn c10_match_binding_is_not_a_capture() {
    no_capture(
        "fn main() { let f = |o: Option<i64>| match o { Some(v) => v, None => 0, }; println(f(Some(1))); }",
    );
}

#[test]
fn c11_for_var_is_not_a_capture() {
    no_capture(
        "fn main() { let f = |n: i64| { let mut t = 0; for i in 0..n { t = t + i; } return t; }; println(f(3)); }",
    );
}

#[test]
fn c12_nested_lambda_inner_param_is_not_a_capture() {
    no_capture(
        "fn apply(g: fn(i64) -> i64, v: i64) -> i64 { return g(v); } \
        fn main() { let f = |x: i64| x + 1; println(apply(f, 2)); }",
    );
}

#[test]
fn c13_nested_lambda_capturing_outer_lambda_param() {
    // The inner lambda reads `a`, a local (param) of the OUTER lambda, so
    // the outer one has nothing to capture and the inner one has `a`.
    captures(
        "fn main() { let f = |a: i64| { let g = |b: i64| a + b; return g(1); }; println(f(2)); }",
        &[&[], &["a"]],
    );
}

#[test]
fn c14_free_fn_call_is_not_a_capture() {
    // A free function's name resolves to no variable, so there is nothing
    // to put in an environment.
    no_capture(
        "fn double(n: i64) -> i64 { return n * 2; } \
        fn main() { let f = |x: i64| double(x); println(f(3)); }",
    );
}

#[test]
fn c15_capture_in_call_args() {
    captures_one(
        "fn double(n: i64) -> i64 { return n * 2; } \
         fn main() { let y = 1; let f = |x: i64| double(x + y); println(f(3)); }",
        &["y"],
    );
}

#[test]
fn c16_capture_in_ternary() {
    captures_one(
        "fn main() { let y = 1; let f = |c: bool| c ? y : 0; println(f(true)); }",
        &["y"],
    );
}

#[test]
fn c17_block_bodied_capture() {
    captures_one(
        "fn main() { let y = 2; let f = |x: i64| { let t = x * y; return t; }; println(f(3)); }",
        &["y"],
    );
}

#[test]
fn c18_enclosing_param_capture() {
    captures_one(
        "fn g(y: i64) -> i64 { let f = |x: i64| x + y; return f(1); } fn main() { println(g(5)); }",
        &["y"],
    );
}

// --- Shared structural AST walk ---
//
// The scan reads the shared walk in `parser::iter`, so a slot the walk
// misses is a value the environment never carries — the body would read an
// empty slot at runtime — and a binding the walk forgets is a capture of a
// name the enclosing frame does not even have. These perspectives pin the
// containers the original hand-written scan had to remember.

#[test]
fn c19_capture_in_an_index_expression() {
    captures_one(
        "import std::collections::Array; \
         fn main() { let i = 1; let f = |xs: Array<i64>| xs[i]; println(f([1, 2])); }",
        &["i"],
    );
}

#[test]
fn c20_capture_in_a_range_bound() {
    captures_one(
        "fn main() { let hi = 3; let f = |lo: i64| { let mut t = 0; for k in lo..hi { t = t + k; } return t; }; println(f(0)); }",
        &["hi"],
    );
}

#[test]
fn c21_capture_in_a_defer_body() {
    captures_one(
        "fn main() { let y = 1; let f = |x: i64| { defer { println(y); } return x; }; println(f(1)); }",
        &["y"],
    );
}

#[test]
fn c22_capture_in_a_new_argument() {
    captures_one(
        "class Cell { pub value: i64; } \
         fn main() { let y = 1; let f = |x: i64| { let c = new Cell(y); return x; }; println(f(1)); }",
        &["y"],
    );
}

#[test]
fn c23_capture_in_an_array_literal_element() {
    captures_one(
        "import std::collections::Array; \
         fn main() { let y = 1; let f = |x: i64| { let xs: Array<i64> = [y]; return x; }; println(f(1)); }",
        &["y"],
    );
}

#[test]
fn c24_capture_as_an_index_assignment_target() {
    // Writing an ELEMENT of a captured array is a read of the array: the
    // capture is the reference, and the write lands on the same object the
    // enclosing function holds.
    captures_one(
        "import std::collections::Array; \
         fn main() { let xs: Array<i64> = [0]; let f = |x: i64| { xs[0] = x; return x; }; println(f(1)); }",
        &["xs"],
    );
}

/// The iterable of a `for` inside the lambda is evaluated in the lambda,
/// so naming an enclosing local there is a capture.
#[test]
fn c25_capture_in_a_for_iterable() {
    captures_one(
        "import std::collections::Array; \
         fn main() { let xs: Array<i64> = [1]; let f = |x: i64| { for k in xs { println(k); } return x; }; println(f(1)); }",
        &["xs"],
    );
}

#[test]
fn c26_capture_in_a_while_condition() {
    captures_one(
        "fn main() { let limit = 3; let f = |x: i64| { let mut i = 0; while i < limit { i = i + 1; } return x; }; println(f(1)); }",
        &["limit"],
    );
}

/// A `let` binds after its own initializer, so the initializer still names
/// the enclosing local — the shadowing does not retroactively excuse it.
#[test]
fn c27_let_initializer_capture_is_not_excused_by_the_binding() {
    captures_one(
        "fn main() { let y = 1; let f = |x: i64| { let y = y + x; return y; }; println(f(1)); }",
        &["y"],
    );
}

/// The enum payload binding of a match arm is bound by the arm, so using
/// it is not a capture (the walk binds pattern names).
#[test]
fn c28_match_payload_binding_is_not_a_capture() {
    no_capture(
        "fn main() { let f = |o: Option<i64>| match o { Some(v) => v, None => 0 }; println(f(Some(1))); }",
    );
}

// --- What an environment does and does not allow ---

/// The receiver is a normal reference capture, just like an alias.
#[test]
fn c29_self_capture_in_a_method_is_allowed() {
    captures_one(
        "class C { pub v: i64; pub fn m(self) -> i64 { let f = |x: i64| x + self.v; return f(1); } } \
         fn main() { }",
        &["self"],
    );
}

#[test]
fn receiver_capture_forms_and_scopes() {
    // Each row asserts the actual environment slots, not just acceptance.
    for (body, expected) in [
        ("let f = || self.v;", vec![vec!["self"]]),
        ("let me = self; let f = || me.v;", vec![vec!["me"]]),
        (
            "let me = self; let other = me; let f = || other.v;",
            vec![vec!["other"]],
        ),
        ("let f = || self.v + self.v;", vec![vec!["self"]]),
        ("let n = 2; let f = || n + self.v;", vec![vec!["n", "self"]]),
        ("let n = 2; let f = || self.v + n;", vec![vec!["self", "n"]]),
        ("let f = || self;", vec![vec!["self"]]),
        ("let f = || self.get();", vec![vec!["self"]]),
        (
            "let f = || { self.v = 4; return self.v; };",
            vec![vec!["self"]],
        ),
        (
            "let f = || { let me = self; return me.v; };",
            vec![vec!["self"]],
        ),
        (
            "let f = || { let g = || self.v; return g(); };",
            vec![vec!["self"], vec!["self"]],
        ),
        (
            "let me = self; let f = || { let g = || me.v; return g(); };",
            vec![vec!["me"], vec!["me"]],
        ),
        (
            "let f = || { let me = self; let g = || me.v; return g(); };",
            vec![vec!["self"], vec!["me"]],
        ),
        ("let me = self; let f = |me: i64| me + 1;", vec![vec![]]),
        (
            "let me = self; let f = || { let me = 2; return me; };",
            vec![vec![]],
        ),
        (
            "let me = self; let f = || { let me = me.v; return me; };",
            vec![vec!["me"]],
        ),
        ("let f: fn() -> i64 = || self.v;", vec![vec!["self"]]),
        (
            "let f = || { if true { return self.v; } return 0; };",
            vec![vec!["self"]],
        ),
        ("let f = || true ? self.v : self.v;", vec![vec!["self"]]),
        ("let f = || 1;", vec![vec![]]),
    ] {
        let src = format!(
            "class C {{ pub v: i64; pub fn get(self) -> i64 {{ return self.v; }} pub fn m(self) {{ {body} }} }} fn main() {{}}"
        );
        let refs: Vec<&[&str]> = expected.iter().map(Vec::as_slice).collect();
        captures(&src, &refs);
    }
    captures_one(
        "class C { pub v: i64; pub fn m(self) { let f = || self.v; } } fn main() {}",
        &["self"],
    );
}

#[test]
fn receiver_capture_fn_diagnostic_explains_supported_pattern() {
    for receiver in ["self", "me"] {
        // Any function value may capture the receiver ...
        ok(&format!(
            "class C {{ pub v: i64; pub fn m(self) {{ let me = self; let f: fn() -> i64 = || {receiver}.v; }} }} fn main() {{}}"
        ));
        // ... but one that may run on another task may not capture a
        // receiver that is not Sync.
        let diagnostics = check(&format!(
            "import std::collections::Array; fn run(f: fn() -> i64) -> i64 {{ return f(); }} class C {{ pub v: i64; pub items: Array<i64>; pub fn m(self) {{ let me = self; let _t = spawn run(|| {receiver}.v); }} }} fn main() {{}}"
        ));
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].code, crate::diagnostics::ErrorCode::E2402);
        let rendered = format!("{:?}", diagnostics[0]);
        assert!(
            rendered.contains(&format!("captured variable `{receiver}`")),
            "{rendered}"
        );
        assert!(rendered.contains("Send + Sync"), "{rendered}");
    }
    err(
        "class C { pub v: i64; pub fn m(self) { let f = || { self = new C(2); }; } } fn main() {}",
        "E0301",
    );
}

#[test]
fn receiver_capture_super_uses_one_receiver_slot() {
    captures_one(
        "open class A { pub fn value(self) -> i64 { return 1; } } class B extends A { pub fn m(self) { let f = || super.value() + self.value() + super.value(); } } fn main() {}",
        &["self"],
    );
    captures_one("fn main() { let super = 3; let f = || super; }", &["super"]);
}

#[test]
fn receiver_capture_slot_count_is_constant_for_repeated_uses() {
    for uses in [1, 8, 64, 256] {
        let expression = std::iter::repeat_n("self.v", uses)
            .collect::<Vec<_>>()
            .join(" + ");
        captures_one(
            &format!(
                "class C {{ pub v: i64; pub fn m(self) {{ let f = || {expression}; }} }} fn main() {{}}"
            ),
            &["self"],
        );
    }
}

#[test]
fn receiver_capture_nested_and_sibling_slot_counts() {
    for count in [1, 4, 16, 32] {
        let mut nested = "|| self.v".to_string();
        for _ in 1..count {
            nested = format!("|| {{ let inner = {nested}; return inner(); }}");
        }
        let siblings = (0..count)
            .map(|i| format!("let f{i} = || self.v;"))
            .collect::<String>();
        for body in [format!("let f = {nested};"), siblings] {
            let src =
                format!("class C {{ pub v: i64; pub fn m(self) {{ {body} }} }} fn main() {{}}");
            let expected: Vec<&[&str]> = vec![&["self"]; count];
            captures(&src, &expected);
        }
    }
}

/// An immutable outer binding cannot be assigned through a closure.
#[test]
fn c30_write_to_an_immutable_capture_is_rejected() {
    err(
        "fn main() { let y = 0; let f = |x: i64| { y = x; return x; }; println(f(1)); }",
        "E0301",
    );
}

/// A mutable local assigned by the closure is shared through a GC cell.
#[test]
fn c31_let_mut_allows_a_capture_write() {
    captures_one(
        "fn main() { let mut n = 1; let f = |x: i64| { n = n + x; return n; }; println(f(2)); }",
        &["n"],
    );
}

/// The body is checked again after the scan, where the target still
/// resolves to the enclosing function's immutable local. Only the capture
/// error should come out: the mutability one points at the wrong fix.
#[test]
fn c32_a_capture_write_is_reported_once() {
    only_err(
        "fn main() { let y = 0; let f = |x: i64| { y = x; return x; }; println(f(1)); }",
        "E0301",
    );
}

/// A function value that may run on another task cannot carry a
/// mutable capture.
#[test]
fn c33_a_task_local_lambda_is_not_a_shareable_value() {
    err(
        "fn apply(g: fn(i64) -> i64, v: i64) -> i64 { return g(v); } fn main() { let mut y = 1; let t = spawn apply(|x: i64| { y = y + x; return y; }, 2); }",
        "E2402",
    );
}

/// The same parameter type on a synchronous function takes a capturing
/// lambda: carrying the captures is what the environment is for.
#[test]
fn c34_a_capturing_lambda_is_a_closure_value() {
    captures_one(
        "fn apply(g: fn(i64) -> i64, v: i64) -> i64 { return g(v); } \
         fn main() { let y = 1; println(apply(|x: i64| x + y, 2)); }",
        &["y"],
    );
}

/// Nothing captured means nothing to carry, so the lambda stays a plain
/// `fn` value and a `fn` parameter still takes it.
#[test]
fn c35_a_non_capturing_lambda_stays_a_fn_value() {
    no_capture(
        "fn apply(g: fn(i64) -> i64, v: i64) -> i64 { return g(v); } \
         fn main() { println(apply(|x: i64| x + 1, 2)); }",
    );
}

/// The callee of a call is a name on the call node rather than a `Var` the
/// walk reaches, so calling a captured function value has to be noted by
/// hand — otherwise the environment would not carry the thing being called.
#[test]
fn c36_calling_a_captured_function_value_captures_it() {
    captures(
        "fn main() { let g = |x: i64| x * 2; let f = |x: i64| g(x) + 1; println(f(3)); }",
        &[&[], &["g"]],
    );
}

/// One slot per captured variable, however many times the body mentions it.
#[test]
fn c37_repeated_mentions_share_one_slot() {
    captures_one(
        "fn main() { let y = 2; let f = |x: i64| x + y * y + y; println(f(1)); }",
        &["y"],
    );
}

/// Slot order is first-mention order, which is what the environment layout
/// and the lifted body's parameter binding both read.
#[test]
fn c38_slots_follow_first_mention_order() {
    captures_one(
        "fn main() { let a = 1; let b = 2; let f = |x: i64| b + a + x + b; println(f(0)); }",
        &["b", "a"],
    );
}

/// A capture holds the same reference the enclosing function holds, so
/// writing a FIELD through it is an ordinary mutation, not a rebinding of
/// the capture.
#[test]
fn c39_a_field_write_through_a_capture_is_allowed() {
    captures_one(
        "class Cell { pub value: i64; } \
         fn main() { let c = new Cell(1); let f = |x: i64| { c.value = x; return x; }; println(f(2)); println(c.value); }",
        &["c"],
    );
}

/// An inner lambda cannot reach a frame two levels up, so the value rides
/// BOTH environments: the outer lambda captures it to hand it on.
#[test]
fn c40_a_capture_two_frames_up_rides_both_environments() {
    captures(
        "fn main() { let n = 5; let f = |x: i64| { let g = |y: i64| y + n; return g(x); }; println(f(1)); }",
        &[&["n"], &["n"]],
    );
}

#[test]
fn c41_a_capture_free_lambda_reports_no_slots() {
    ok("fn main() { let f = |x: i64| x; println(f(1)); }");
}

#[test]
fn shared_unindexed_lambda_syntax_preserves_callable_owners() {
    use super::*;
    for count in [1, 4, 16] {
        for depth in [1, 4, 16] {
            for reverse in [false, true] {
                let mut body = "println(1);".to_string();
                for i in 0..depth {
                    body = format!("let f{i}=|x:i64| {{ {body} }}; f{i}(1);");
                }
                let tokens = crate::lexer::Lexer::new(&format!("fn template() {{ {body} }}"))
                    .tokenize()
                    .unwrap();
                let (mut program, errors) = crate::parser::Parser::new(tokens).parse();
                assert!(errors.is_empty(), "{errors:?}");
                let Item::Function(template) = &program.items[0] else {
                    panic!()
                };
                let template = template.clone();
                program.items.clear();
                for i in 0..count {
                    let mut f = template.clone();
                    f.name = format!("owner{i}");
                    program.items.push(Item::Function(f));
                }
                if reverse {
                    program.items.reverse();
                }
                let mut checker = TypeChecker::new();
                crate::register_prelude(&mut checker).unwrap();
                checker.check_program(&program);
                assert!(checker.errors.is_empty(), "{:?}", checker.errors);
                let targets: std::collections::HashSet<_> =
                    checker.unindexed_lambdas.copies.values().copied().collect();
                assert_eq!(targets.len(), count * depth);
                assert_eq!(checker.unindexed_lambdas.sources.len(), depth);
                assert_eq!(checker.unindexed_lambdas.copies.len(), count * depth);
                assert!(checker.unindexed_lambdas.requests <= 4 * count * depth);
                eprintln!(
                    "unindexed-owners roots={count} depth={depth} reverse={reverse} requests={} sources={} contextual={}",
                    checker.unindexed_lambdas.requests,
                    checker.unindexed_lambdas.sources.len(),
                    checker.unindexed_lambdas.copies.len()
                );
            }
        }
    }
}
