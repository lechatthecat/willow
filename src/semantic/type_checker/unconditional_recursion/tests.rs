use super::*;
use crate::parser::ast::ExprKind;
use crate::semantic::type_checker::check_source;

fn warnings(source: &str, expected: usize) {
    let diagnostics = check_source(source);
    assert!(
        diagnostics.iter().all(|d| d.severity == Severity::Warning),
        "{source}: {diagnostics:?}"
    );
    let found: Vec<_> = diagnostics
        .iter()
        .filter(|d| d.code == ErrorCode::W0206)
        .collect();
    assert_eq!(found.len(), expected, "{source}: {diagnostics:?}");
    for d in found {
        assert_eq!(d.message, "function cannot return without recursing");
        assert_eq!(d.labels.len(), 1);
        assert!(d.primary_span().unwrap().line > 0);
        assert!(d.helps[0].contains("base case"));
        assert!(d.notes[0].contains("infinite loop"));
    }
}

#[test]
fn unconditional_recursion_direct_and_expression_paths() {
    for body in [
        "return f(b);",
        "f(b)",
        "return 1 + f(b);",
        "let x = f(b); return x;",
        "if b { return f(false); } else { return f(true); }",
        "if b { f(false); } return f(true);",
        "return b ? f(false) : f(true);",
        "let a = [1, f(b)]; return 0;",
        "println(f(b)); return 0;",
        "while true { return f(b); }",
        "while false { f(b); } return f(b);",
        "while f(b) > 0 { break; } return 0;",
        "for i in 0..f(b) {} return 0;",
        "while true { break; } return f(b);",
        "match b { true => { return f(false); }, false => { return f(true); } }",
        "return match b { true => f(false), false => f(true) };",
        "defer println(1); return f(b);",
        "defer { if b { panic(\"stop\"); } } return f(b);",
        "defer f(b); return 0;",
        "defer { f(b); } return 0;",
        "defer println(f(b)); return 0;",
    ] {
        warnings(
            &format!("fn f(b: bool) -> i64 {{ {body} }} fn main() {{}}"),
            1,
        );
    }
    warnings("fn f() { f(); } fn main() {}", 1);
    warnings("fn f() -> bool { return f() && false; } fn main() {}", 1);
    warnings("fn f() -> bool { return f() || true; } fn main() {}", 1);
}

#[test]
fn unconditional_recursion_conditional_and_escape_paths_are_quiet() {
    for body in [
        "if b { return 0; } return f(true);",
        "if b { return f(false); } return 0;",
        "return b ? 0 : f(true);",
        "return b ? f(true) : 0;",
        "return 0; f(b);",
        "panic(\"stop\"); return f(b);",
        "if b { panic(\"stop\"); } return f(b);",
        "while true {} return f(b);",
        "while true { continue; f(b); }",
        "while b { f(b); } return 0;",
        "while false { f(b); } return 0;",
        "for i in 0..0 { f(b); } return 0;",
        "for i in 0..10 { continue; } return f(b);",
        "match b { true => { return f(false); }, false => { return 0; } }",
        "let callback = || f(b); return 0;",
        "let task = spawn f(b); return 0;",
        "defer f(b); panic(\"stop\");",
        "defer f(b); while true {}",
        "defer f(b); defer panic(\"stop\"); return 0;",
    ] {
        warnings(
            &format!("fn f(b: bool) -> i64 {{ {body} }} fn main() {{}}"),
            0,
        );
    }
    warnings(
        "fn f(b: bool) -> bool { return b && f(b); } fn main() {}",
        0,
    );
    warnings(
        "fn f(b: bool) -> bool { return b || f(b); } fn main() {}",
        0,
    );
}

#[test]
fn unconditional_recursion_mutual_and_indirect_limit() {
    warnings(
        "fn f() -> i64 { return g(); } fn g() -> i64 { return f(); } fn main() {}",
        0,
    );
    warnings(
        "fn f() -> i64 { let alias = f; return alias(); } fn main() {}",
        0,
    );
    warnings(
        "fn f() -> i64 { let f = || 1; return f(); } fn main() {}",
        0,
    );
    warnings(
        "fn f(f: fn() -> i64) -> i64 { return f(); } fn main() {}",
        0,
    );
}

#[test]
fn unconditional_recursion_methods_and_generic_templates() {
    warnings(
        "class C { pub fn f(self) -> i64 { return self.f(); } } fn main() {}",
        1,
    );
    warnings(
        "class C { pub static fn f() -> i64 { return C::f(); } } fn main() {}",
        1,
    );
    warnings(
        "class C { pub fn f(self, b: bool) -> i64 { if b { return 1; } return self.f(true); } } fn main() {}",
        0,
    );
    warnings(
        "open class C { pub open fn f(self) -> i64 { return self.f(); } } fn main() {}",
        0,
    );
    warnings(
        "open class C { pub open fn f(self) -> i64 { return self.f(); } } class D extends C { pub override fn f(self) -> i64 { return 1; } } fn main() {}",
        0,
    );
    warnings("fn f<T>(x: T) -> T { return f(x); } fn main() {}", 1);
}

#[test]
fn unconditional_recursion_result_and_defer_exits() {
    warnings(
        "enum Result<T, E> { Ok(T), Err(E) } fn value() -> Result<i64, String> { return Ok(1); } fn f() -> Result<i64, String> { let x = value()?; return f(); } fn main() {}",
        0,
    );
    warnings(
        "enum Result<T, E> { Ok(T), Err(E) } fn f() -> Result<i64, String> { let x = f()?; return Ok(x); } fn main() {}",
        1,
    );
    warnings(
        "fn f() { defer f(); while true { break; } } fn main() {}",
        1,
    );
    warnings(
        "fn f() { while true { defer f(); break; } } fn main() {}",
        1,
    );
    warnings(
        "fn f() { while true { defer f(); continue; } } fn main() {}",
        1,
    );
    warnings(
        "fn f() { defer panic(\"stop\"); defer f(); } fn main() {}",
        1,
    );
}

#[test]
fn unconditional_recursion_errors_do_not_add_a_warning() {
    let diagnostics = check_source("fn f() -> i64 { f(true); return f(); } fn main() {}");
    assert!(diagnostics.iter().any(|d| d.severity == Severity::Error));
    assert!(!diagnostics.iter().any(|d| d.code == ErrorCode::W0206));
}

#[test]
fn unconditional_recursion_linear_syntax_counts() {
    use crate::{lexer::Lexer, parser::Parser};
    let mut counts = Vec::new();
    for n in [32, 64, 128] {
        let branches = "if b { println(1); } else { println(2); }".repeat(n);
        let defers = "defer println(0);".repeat(n);
        let source = format!("fn f(b: bool) {{ {branches} {defers} f(b); }}");
        let (program, errors) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let Item::Function(f) = &program.items[0] else {
            panic!()
        };
        let mut checker = TypeChecker::new();
        // Isolate analysis operation counts from the other compiler passes.
        for event in AstWalk::new(AstEvent::Block(&f.body)) {
            if let AstEvent::Expr(Expr {
                kind: ExprKind::Call { data: c },

                id: _c_id,
                ..
            }) = event
                && c.callee == "f"
            {
                checker.local.recursive_calls.insert(_c_id.to_owned());
            }
        }
        let (flow, count) = analyze(&checker, &f.body);
        assert_eq!(flow, RECURSE);
        counts.push(count);
    }
    assert_eq!(counts[2] - counts[1], 2 * (counts[1] - counts[0]));
    eprintln!("unconditional recursion syntax visits: {counts:?}");
}

#[test]
fn unconditional_recursion_guards_select_and_assignments() {
    for (body, count) in [
        ("return match b { _ if f(b) > 0 => 1, _ => 0 };", 1),
        ("return match b { true if f(b) > 0 => 1, _ => 0 };", 0),
        ("return match b { _ if b => f(false), _ => f(true) };", 1),
        ("let mut n = 0; n = f(b); return n;", 1),
        ("let a = [0]; a[0] = f(b); return 0;", 1),
        ("let a = [0]; return a[f(b)];", 1),
        ("select { default => { return f(b); } }", 1),
        (
            "select { sleep(1) => { return f(b); } default => { return 0; } }",
            0,
        ),
        ("if b { defer f(b); } else { return f(b); } return 0;", 1),
        ("while true { while true { break; } f(b); }", 1),
        ("while true { if b { break; } continue; } return f(b);", 0),
    ] {
        warnings(
            &format!("fn f(b: bool) -> i64 {{ {body} }} fn main() {{}}"),
            count,
        );
    }
}

#[test]
fn unconditional_recursion_deep_expression_counts() {
    use crate::{lexer::Lexer, parser::Parser};
    for n in [128, 256, 512] {
        let source = format!(
            "fn f() -> bool {{ return {}f(){}; }}",
            "!(".repeat(n),
            ")".repeat(n)
        );
        let (program, errors) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let Item::Function(f) = &program.items[0] else {
            panic!()
        };
        let mut checker = TypeChecker::new();
        for event in AstWalk::new(AstEvent::Block(&f.body)) {
            if let AstEvent::Expr(Expr {
                kind: ExprKind::Call { data: _c },

                id: _c_id,
                ..
            }) = event
            {
                checker.local.recursive_calls.insert(_c_id.to_owned());
            }
        }
        let (flow, count) = analyze(&checker, &f.body);
        assert_eq!(flow, RECURSE);
        assert_eq!(count, n + 2);
    }
}

#[test]
fn unconditional_recursion_generic_classes() {
    for (declaration, expected) in [
        (
            "class C<T> { pub fn f(self) -> i64 { return self.f(); } }",
            1,
        ),
        (
            "class C<T> { pub fn f(self) -> i64 { let alias = self; return alias.f(); } }",
            1,
        ),
        (
            "class C<T> { pub fn f(self) -> i64 { return 1 + self.f(); } }",
            1,
        ),
        (
            "class C<T> { pub fn f(self) -> i64 { if true { return self.f(); } else { return self.f(); } } }",
            1,
        ),
        (
            "class C<T> { pub fn f(self) -> i64 { if true { return 0; } return self.f(); } }",
            0,
        ),
        (
            "class C<T> { pub fn f(self) -> i64 { return self.g(); } fn g(self) -> i64 { return self.f(); } }",
            0,
        ),
        (
            "open class C<T> { pub open fn f(self) -> i64 { return self.f(); } }",
            0,
        ),
        (
            "class C<T> { pub fn f(self) -> i64 { let task = spawn self.f(); return 0; } }",
            0,
        ),
    ] {
        for main in [
            "fn main() {}",
            "fn main() { let c = new C<i64>(); println(c.f()); }",
            "fn main() { let a = new C<i64>(); let b = new C<bool>(); println(a.f()); println(b.f()); }",
        ] {
            warnings(&format!("{declaration} {main}"), expected);
        }
    }
}

#[test]
fn unconditional_recursion_abstract_receiver_identity_work_is_linear() {
    use crate::{
        lexer::Lexer,
        parser::Parser,
        semantic::ids::{FunctionId, METHOD_INTERN_REQUESTS, TypeId},
    };
    for count in [32, 64, 128] {
        let source = format!(
            "class SymbolicC {{ pub fn f(self) {{}} }} fn main() {{ {} }}",
            "c.f();".repeat(count)
        );
        let (program, errors) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
        assert!(errors.is_empty());
        let Item::Class(class) = &program.items[0] else {
            panic!()
        };
        let Item::Function(f) = &program.items[1] else {
            panic!()
        };
        let mut checker = TypeChecker::new();
        checker.register_class(class, None);
        checker.generics.abstract_check = true;
        checker.local.current_class = Some("SymbolicC".into());
        checker.local.current_effect_callable = Some(FunctionId::method(TypeId::local("C"), "f"));
        let target = FunctionId::method(TypeId::local("SymbolicC"), "f");
        let other = FunctionId::method(TypeId::local("OtherInstantiation"), "f");
        METHOD_INTERN_REQUESTS.with(|requests| requests.set(0));
        for event in AstWalk::new(AstEvent::Block(&f.body)) {
            if let AstEvent::Expr(
                e @ Expr {
                    kind: ExprKind::MethodCall { .. },
                    ..
                },
            ) = event
            {
                checker.record_recursive_call(e, &[other]);
                assert!(!checker.local.recursive_calls.contains(&e.id()));
                checker.record_recursive_call(e, &[target]);
            }
        }
        assert_eq!(checker.local.recursive_calls.len(), count);
        assert_eq!(
            METHOD_INTERN_REQUESTS.with(|requests| requests.get()),
            2 * count
        );
        eprintln!(
            "abstract receiver calls={} identity requests={}",
            2 * count,
            2 * count
        );
    }
}
