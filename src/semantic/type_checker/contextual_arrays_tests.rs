use super::*;
use crate::parser::ast::ExprKind;
use crate::{lexer::Lexer, parser::Parser};

const PREFIX: &str = r#"
import std::collections::Array;
interface Search { fn value(self) -> i64; }
class A implements Search { pub fn value(self) -> i64 { return 1; } }
class B implements Search { pub fn value(self) -> i64 { return 2; } }
class Rock {}
"#;

#[test]
fn contextual_arrays_positive_perspectives() {
    let cases = [
        (
            "return",
            "fn f() -> Array<Search> { return [new A(), new B()]; }",
        ),
        (
            "let",
            "fn f() { let xs: Array<Search> = [new A(), new B()]; }",
        ),
        (
            "argument",
            "fn g(xs: Array<Search>) {} fn f() { g([new A(), new B()]); }",
        ),
        (
            "memberwise field",
            "class H { pub xs: Array<Search>; } fn f() { let h = new H([new A(), new B()]); }",
        ),
        (
            "static field",
            "class H { pub static xs: Array<Search> = [new A(), new B()]; }",
        ),
        (
            "field assignment",
            "class H { pub xs: Array<Search>; pub fn set(&mut self) { self.xs = [new A(), new B()]; } }",
        ),
        (
            "nested",
            "fn f() -> Array<Array<Search>> { return [[new A(), new B()], [new B()]]; }",
        ),
        ("empty", "fn f() -> Array<Search> { return []; }"),
        ("singleton", "fn f() -> Array<Search> { return [new A()]; }"),
        (
            "ternary",
            "fn f(b: bool) -> Array<Search> { return b ? [new A()] : [new B()]; }",
        ),
        (
            "match",
            "fn f(b: bool) -> Array<Search> { return match b { true => [new A()], false => [new B()] }; }",
        ),
        (
            "method argument",
            "class H { pub fn g(self, xs: Array<Search>) {} } fn f() { new H().g([new A(), new B()]); }",
        ),
        (
            "static argument",
            "class H { pub static fn g(xs: Array<Search>) {} } fn f() { H::g([new A(), new B()]); }",
        ),
        (
            "already interface",
            "fn f(a: Search) -> Array<Search> { return [a, new B()]; }",
        ),
        (
            "homogeneous inference",
            "fn f() { let xs = [new A(), new A()]; }",
        ),
        ("scalar", "fn f() -> Array<i64> { return [1, 2]; }"),
        (
            "nested empty",
            "fn f() -> Array<Array<Search>> { return [[], [new A(), new B()]]; }",
        ),
        (
            "parentheses",
            "fn f() -> Array<Search> { return ([new A(), new B()]); }",
        ),
        (
            "reversed",
            "fn f() -> Array<Search> { return [new B(), new A()]; }",
        ),
        (
            "array push",
            "fn f() { let xs: Array<Array<Search>> = []; xs.push([new A(), new B()]); }",
        ),
    ];
    for (name, body) in cases {
        let errors = check_source(&format!("{PREFIX}{body}"));
        assert!(
            !errors.iter().any(|d| d.severity == Severity::Error),
            "{name}: {errors:?}"
        );
    }
}

#[test]
fn contextual_arrays_reject_at_bad_element() {
    for body in [
        "fn f() -> Array<Search> { return [new A(), new Rock()]; }",
        "fn f() { let xs: Array<Search> = [new A(), new Rock()]; }",
        "fn g(xs: Array<Search>) {} fn f() { g([new A(), new Rock()]); }",
        "class H { pub xs: Array<Search>; } fn f() { let h = new H([new A(), new Rock()]); }",
        "class H { pub static xs: Array<Search> = [new A(), new Rock()]; }",
        "fn f() -> Array<Search> { return [new Rock(), new B()]; }",
        "fn f() -> Array<Array<Search>> { return [[new A(), new Rock()]]; }",
    ] {
        let source = format!("{PREFIX}{body}");
        let errors = check_source(&source);
        let errors: Vec<_> = errors
            .iter()
            .filter(|e| e.severity == Severity::Error)
            .collect();
        assert_eq!(errors.len(), 1, "{body}: {errors:?}");
        assert_eq!(errors[0].code, ErrorCode::E0201);
        assert_eq!(
            errors[0].primary_span().unwrap().start,
            source.find("new Rock()").unwrap()
        );
    }
}

#[test]
fn contextual_arrays_unannotated_help() {
    let errors = check_source(&format!(
        "{PREFIX}fn f() {{ let xs = [new A(), new B()]; }}"
    ));
    let error = errors.iter().find(|e| e.code == ErrorCode::E0201).unwrap();
    assert!(error.message.contains("expected `A`, found `B`"));
    assert!(
        error
            .helps
            .iter()
            .any(|h| h.contains("Array<InterfaceName>"))
    );
}

#[test]
fn contextual_arrays_element_checks_scale_linearly() {
    use super::check_collections::ARRAY_ELEMENT_CHECKS;
    for n in [8, 16, 32, 64] {
        for (shape, ty, literal, expected_visits) in [
            (
                "wide",
                "Array<Search>".to_string(),
                format!("[{}]", vec!["new A(), new B()"; n].join(",")),
                2 * n,
            ),
            (
                "nested fanout",
                "Array<Array<Search>>".to_string(),
                format!("[{}]", vec!["[new A(), new B()]"; n].join(",")),
                3 * n,
            ),
            (
                "deep",
                format!("{}Search{}", "Array<".repeat(n), ">".repeat(n)),
                format!("{}new A(){}", "[".repeat(n), "]".repeat(n)),
                n,
            ),
        ] {
            ARRAY_ELEMENT_CHECKS.with(|count| count.set(0));
            let errors = check_source(&format!("{PREFIX}fn f() -> {ty} {{ return {literal}; }}"));
            assert!(
                !errors.iter().any(|d| d.severity == Severity::Error),
                "{errors:?}"
            );
            let actual = ARRAY_ELEMENT_CHECKS.with(|count| count.get());
            assert_eq!(actual, expected_visits, "{shape} n={n}");
            eprintln!("array element checks: {shape} n={n}: {actual}");
        }
    }
}

#[test]
fn contextual_arrays_deep_recorded_type_size() {
    for depth in [8, 16, 32, 64] {
        let ty = format!("{}Search{}", "Array<".repeat(depth), ">".repeat(depth));
        let value = format!("{}new A(){}", "[".repeat(depth), "]".repeat(depth));
        let source = format!("{PREFIX}fn f() -> {ty} {{ return {value}; }}");
        let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
        let (program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty());
        let mut checker = TypeChecker::new();
        checker.check_program(&program);
        assert!(
            !checker.errors.iter().any(|d| d.severity == Severity::Error),
            "{:?}",
            checker.errors
        );
        let mut recorded_array_nodes = 0;
        for mut ty in checker.expr_types.values() {
            while let Type::Array(element) = ty {
                recorded_array_nodes += 1;
                ty = element;
            }
        }
        assert_eq!(recorded_array_nodes, depth * (depth + 1) / 2);
        eprintln!("owned array type nodes: depth={depth}: {recorded_array_nodes}");
    }
}

#[test]
fn buildgraph_contextual_match_twenty_perspectives() {
    use crate::parser::iter::{AstEvent, AstWalk};
    for scalar in ["i64", "f64", "bool", "String"] {
        for context in ["let", "return", "argument", "constructor", "assignment"] {
            let expr = "match true { true => [], false => [] }";
            let body = match context {
                "let" => format!("fn f() {{ let xs: Array<{scalar}> = {expr}; }}"),
                "return" => format!("fn f() -> Array<{scalar}> {{ return {expr}; }}"),
                "argument" => format!("fn g(xs: Array<{scalar}>) {{}} fn f() {{ g({expr}); }}"),
                "constructor" => format!(
                    "class H {{ pub xs: Array<{scalar}>; }} fn f() {{ let h = new H({expr}); }}"
                ),
                _ => format!("fn f() {{ let mut xs: Array<{scalar}> = []; xs = {expr}; }}"),
            };
            let source = format!("import std::collections::Array; {body}");
            let (program, parse) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
            assert!(parse.is_empty(), "{parse:?}");
            let mut checker = TypeChecker::new();
            checker.check_program(&program);
            assert!(
                !checker.errors.iter().any(|d| d.severity == Severity::Error),
                "{context}/{scalar}: {:?}",
                checker.errors
            );
            for item in &program.items {
                if let Item::Function(f) = item {
                    for event in AstWalk::new(AstEvent::Block(&f.body)) {
                        if let AstEvent::Expr(
                            e @ Expr {
                                kind: ExprKind::ArrayLiteral { .. },
                                ..
                            },
                        ) = event
                        {
                            assert_ne!(
                                checker.expr_types[&e.id()],
                                Type::Array(Box::new(Type::Void)),
                                "{context}/{scalar}"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn buildgraph_match_arm_work_is_linear() {
    use super::check_collections::ARRAY_ELEMENT_CHECKS;
    use super::check_lambda_match::EMPTY_ARRAY_REFINEMENTS;
    for n in [16, 64, 256, 1024] {
        let mut source =
            String::from("import std::collections::Array; fn f(n: i64) { let xs = match n {");
        for i in 0..n {
            source.push_str(&format!("{i} => [],"));
        }
        source.push_str("_ => [1] }; }");
        ARRAY_ELEMENT_CHECKS.with(|count| count.set(0));
        EMPTY_ARRAY_REFINEMENTS.with(|count| count.set(0));
        let errors = check_source(&source);
        assert!(
            !errors.iter().any(|d| d.severity == Severity::Error),
            "{errors:?}"
        );
        assert_eq!(ARRAY_ELEMENT_CHECKS.with(|count| count.get()), 1);
        assert_eq!(EMPTY_ARRAY_REFINEMENTS.with(|count| count.get()), n);
    }
}

#[test]
fn buildgraph_explicit_constructor_types_are_not_overridden() {
    for (ty, constructor) in [
        ("Map<String, i64>", "Map<i64, i64>::new()"),
        ("Map<String, i64>", "Map<String, String>::new()"),
        ("Map<String, i64>", "Map<i64>::new()"),
        ("Map<String, i64>", "Map<i64, i64, i64>::new()"),
        ("Map<String, i64>", "Map::new(1)"),
        ("Channel<String>", "Channel<i64>::new()"),
        ("Channel<String>", "Channel<i64>::with_capacity(1)"),
    ] {
        let source = format!(
            "import std::collections::Map; class H {{ pub value: {ty}; }} fn main() {{ let h = new H({constructor}); }}"
        );
        let errors = check_source(&source);
        assert!(
            errors.iter().any(|d| d.severity == Severity::Error),
            "{constructor}: expected a source error"
        );
        assert!(
            errors.iter().all(|d| d.code != ErrorCode::E0800),
            "{errors:?}"
        );
    }
}

#[test]
fn buildgraph_nested_empty_match_work_is_linear() {
    use super::check_lambda_match::EMPTY_ARRAY_REFINEMENTS;
    for n in [16, 64, 256, 1024] {
        let source = format!(
            "fn f() {{ let xs = match true {{ true => {}[]{} , false => [1] }}; }}",
            "match true { true => ".repeat(n),
            ", false => [] }".repeat(n)
        );
        EMPTY_ARRAY_REFINEMENTS.with(|count| count.set(0));
        let errors = check_source(&source);
        assert!(
            !errors.iter().any(|d| d.severity == Severity::Error),
            "{errors:?}"
        );
        assert_eq!(EMPTY_ARRAY_REFINEMENTS.with(|count| count.get()), 2 * n + 1);
    }
}

#[test]
fn freeze_inference_contexts() {
    // Two constructors across ten independent expected-type call paths.
    for (ty, value) in [
        ("FrozenMap<String, i64>", "Map::new().freeze()"),
        ("FrozenArray<i64>", "Array::new().freeze()"),
    ] {
        let cases = [
            format!("fn f() {{ let xs: {ty} = {value}; }}"),
            format!("fn f() -> {ty} {{ return {value}; }}"),
            format!("fn g(xs: {ty}) {{}} fn f() {{ g({value}); }}"),
            format!("class H {{ pub xs: {ty}; }} fn f() {{ let h = new H({value}); }}"),
            format!("class H {{ pub static xs: {ty} = {value}; }}"),
            format!("class H {{ pub xs: {ty}; pub fn set(&mut self) {{ self.xs = {value}; }} }}"),
            format!("fn f() {{ let mut xs: {ty} = {value}; xs = {value}; }}"),
            format!("fn f(b: bool) -> {ty} {{ return b ? {value} : {value}; }}"),
            format!(
                "fn f(b: bool) -> {ty} {{ return match b {{ true => {value}, false => {value} }}; }}"
            ),
            format!("class H {{ pub fn g(self, xs: {ty}) {{}} }} fn f() {{ new H().g({value}); }}"),
        ];
        for (context, body) in cases.iter().enumerate() {
            let errors = check_source(&format!(
                "import std::collections::Map; import std::collections::Array; {body}"
            ));
            assert!(
                !errors.iter().any(|d| d.severity == Severity::Error),
                "{ty}/{context}: {errors:?}"
            );
        }
    }
}

#[test]
fn freeze_inference_preserves_errors() {
    for body in [
        "fn f() -> FrozenMap<String, i64> { return Map<i64, i64>::new().freeze(); }",
        "fn f() -> FrozenMap<String, i64> { return Map<String, String>::new().freeze(); }",
        "fn f() -> FrozenArray<String> { return Array<i64>::new().freeze(); }",
        "fn f(xs: Array<i64>) -> FrozenArray<String> { return xs.freeze(); }",
        "fn f(xs: Map<i64, i64>) -> FrozenMap<String, i64> { return xs.freeze(); }",
        "fn f() -> FrozenArray<i64> { return [true].freeze(); }",
        "fn f() -> FrozenMap<String, i64> { return Map::new().freeze(1); }",
        "fn f() -> FrozenArray<i64> { return Array::new().freeze(1); }",
        "fn f() -> FrozenArray<i64> { return Array::new(1).freeze(); }",
        "fn f() -> FrozenArray<i64> { return Array<i64, bool>::new().freeze(); }",
        "fn f() -> FrozenMap<String, i64> { return Map::new(1).freeze(); }",
        "fn f() -> FrozenMap<String, i64> { return Map<i64>::new().freeze(); }",
        "fn f() -> FrozenArray<i64> { return missing.freeze(); }",
        "fn f() -> FrozenArray<i64> { return [1].freeze().freeze(); }",
    ] {
        let errors = check_source(&format!(
            "import std::collections::Map; import std::collections::Array; {body}"
        ));
        assert!(
            errors.iter().any(|d| d.severity == Severity::Error),
            "{body}"
        );
        assert!(
            errors.iter().all(|d| !d.message.contains("FrozenMap<void")
                && !d.message.contains("FrozenArray<void")),
            "{body}: {errors:?}"
        );
    }
}

#[test]
fn freeze_inference_unresolved_has_one_diagnostic() {
    for (value, code) in [
        ("Map::new().freeze()", ErrorCode::E1001),
        ("Array::new().freeze()", ErrorCode::E0201),
        ("[].freeze()", ErrorCode::E0201),
    ] {
        let errors = check_source(&format!(
            "import std::collections::Map; import std::collections::Array; fn f() {{ let x: i64 = {value}; }}"
        ));
        let errors: Vec<_> = errors
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .collect();
        assert_eq!(errors.len(), 1, "{value}: {errors:?}");
        assert_eq!(errors[0].code, code, "{errors:?}");
    }
}

#[test]
fn freeze_inference_nested_and_receiver_contexts() {
    for body in [
        "fn f(b: bool) -> FrozenMap<String, i64> { return (b ? Map::new() : Map::new()).freeze(); }",
        "fn f(b: bool) -> FrozenArray<i64> { return (b ? Array::new() : []).freeze(); }",
        "fn f(b: bool) -> FrozenMap<String, i64> { return (match b { true => Map::new(), false => Map::new() }).freeze(); }",
        "fn f() -> FrozenArray<FrozenMap<String, i64>> { return [Map::new().freeze()].freeze(); }",
        "fn f() -> FrozenArray<Array<i64>> { return [Array::new()].freeze(); }",
        "fn f() -> FrozenArray<i64> { return [1, 2].freeze(); }",
        "fn f() { let m = Map::new(); m.insert(1, true); let frozen = m.freeze(); }",
        "class C { pub fn freeze(self) -> FrozenArray<i64> { return [1].freeze(); } } fn f() -> FrozenArray<i64> { return new C().freeze(); }",
        "fn f() -> Array<i64> { return Array::new(); }",
        "fn f() { let xs = Array<i64>::new(); xs.push(1); }",
    ] {
        let errors = check_source(&format!(
            "import std::collections::Map; import std::collections::Array; {body}"
        ));
        assert!(
            !errors.iter().any(|d| d.severity == Severity::Error),
            "{body}: {errors:?}"
        );
    }
}

#[test]
fn freeze_inference_receiver_work_is_linear() {
    use super::check_collections::ARRAY_ELEMENT_CHECKS;
    for n in [8, 32, 128, 512] {
        for (shape, expression, count) in [
            ("wide", format!("[{}].freeze()", vec!["1"; n].join(",")), n),
            (
                "deep branches",
                format!(
                    "{}[1]{} .freeze()",
                    "(true ? ".repeat(n),
                    " : [1])".repeat(n)
                ),
                n + 1,
            ),
        ] {
            ARRAY_ELEMENT_CHECKS.with(|c| c.set(0));
            let errors = check_source(&format!(
                "import std::collections::Array; fn f() -> FrozenArray<i64> {{ return {expression}; }}"
            ));
            assert!(
                !errors.iter().any(|d| d.severity == Severity::Error),
                "{errors:?}"
            );
            let actual = ARRAY_ELEMENT_CHECKS.with(|c| c.get());
            assert_eq!(actual, count, "{shape}/{n}");
            eprintln!("freeze receiver elements: {shape} n={n} count={actual}");
        }
    }
}

#[test]
fn freeze_inference_records_call_targets_and_receiver_types() {
    use crate::parser::iter::{AstEvent, AstWalk};
    use crate::semantic::intrinsics::{Intrinsic, METHOD_LOOKUPS, MethodName};
    check_source("");
    METHOD_LOOKUPS.with(|counter| counter.set(0));
    let source = "import std::collections::Array; import std::collections::Map; class C { pub fn freeze(self) -> FrozenArray<i64> { return [1].freeze(); } } fn f() -> FrozenArray<i64> { return new C().freeze(); } fn g() -> FrozenMap<String, i64> { return Map::new().freeze(); } fn h() -> FrozenArray<i64> { return Array::new().freeze(); }";
    let (program, errors) = Parser::new(Lexer::new(source).tokenize().unwrap()).parse();
    assert!(errors.is_empty());
    assert_eq!(METHOD_LOOKUPS.with(|counter| counter.get()), 4);
    let mut checker = TypeChecker::new();
    checker.capture_call_sites = true;
    checker.check_program(&program);
    assert!(
        !checker.errors.iter().any(|d| d.severity == Severity::Error),
        "{:?}",
        checker.errors
    );
    let mut freezes = 0;
    for item in &program.items {
        if let Item::Function(f) = item {
            for event in AstWalk::new(AstEvent::Block(&f.body)) {
                if let AstEvent::Expr(Expr {
                    kind: ExprKind::MethodCall { data: call },

                    id: _call_id,
                    ..
                }) = event
                {
                    freezes += 1;
                    assert!(call.method.kind() == MethodName::Freeze);
                    match f.name.as_str() {
                        "f" => assert!(checker.builtin_calls.get(&_call_id.to_owned()).is_none()),
                        "g" => assert_eq!(
                            checker.builtin_calls.get(&_call_id.to_owned()),
                            Some(&Intrinsic::MapFreeze)
                        ),
                        _ => {}
                    }
                    assert!(checker.analysis_calls[&_call_id.to_owned()].is_some());
                    let receiver = &checker.expr_types[&call.object.id()];
                    assert!(!format!("{receiver:?}").contains("Void"));
                }
            }
        }
    }
    assert_eq!(METHOD_LOOKUPS.with(|counter| counter.get()), 4);
    assert_eq!(freezes, 3);
    let sites = &checker.resolved_calls[&FunctionId::free_from_source_name("f")];
    assert!(
        sites
            .targets
            .contains(&FunctionId::method(TypeId::local("C"), "freeze"))
    );
}

#[test]
fn freeze_inference_deep_type_storage_is_explicit() {
    use super::check_collections::ARRAY_ELEMENT_CHECKS;
    for depth in [8, 16, 32, 64] {
        let ty = format!("{}i64{}", "FrozenArray<".repeat(depth), ">".repeat(depth));
        let value = format!("{}1{}", "[".repeat(depth), "].freeze()".repeat(depth));
        let source =
            format!("import std::collections::Array; fn f() -> {ty} {{ return {value}; }}");
        let (program, parse) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
        assert!(parse.is_empty());
        ARRAY_ELEMENT_CHECKS.with(|c| c.set(0));
        let mut checker = TypeChecker::new();
        checker.check_program(&program);
        assert!(
            !checker.errors.iter().any(|d| d.severity == Severity::Error),
            "{:?}",
            checker.errors
        );
        assert_eq!(ARRAY_ELEMENT_CHECKS.with(|c| c.get()), depth);
        let mut nodes = 0;
        for mut ty in checker.expr_types.values() {
            loop {
                match ty {
                    Type::Array(element) => ty = element,
                    Type::Generic(name, args) if name == "FrozenArray" => ty = &args[0],
                    _ => break,
                }
                nodes += 1;
            }
        }
        assert_eq!(nodes, depth * (depth + 1));
        eprintln!("nested freezes depth={depth} element_checks={depth} owned_type_nodes={nodes}");
    }
}

#[test]
fn empty_array_binding_annotation_and_later_push() {
    for (element, value, setup, usage) in [
        ("String", "\"hello\"", "", "println(t);"),
        ("A", "new A()", "", "t.value();"),
        (
            "Task<i64>",
            "spawn worker()",
            "fn worker() -> i64 { return 1; }",
            "let result = t.join();",
        ),
    ] {
        for annotated in [false, true] {
            let annotation = if annotated {
                format!(": Array<{element}>")
            } else {
                String::new()
            };
            let source = format!(
                "{PREFIX} {setup} fn f() {{ let mut xs{annotation} = []; xs.push({value}); for t in xs {{ {usage} }} }}"
            );
            let (program, parse) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
            assert!(parse.is_empty(), "{parse:?}");
            let mut checker = TypeChecker::new();
            checker.check_program(&program);
            let errors: Vec<_> = checker
                .errors
                .iter()
                .filter(|d| d.severity == Severity::Error)
                .collect();
            assert!(errors.is_empty(), "{element}: {errors:?}");
        }
    }
}

#[test]
fn empty_array_binding_diagnostics_scale_per_binding() {
    for count in [1, 8, 64, 256] {
        let bindings = (0..count)
            .map(|i| format!("let xs{i} = []; println(xs{i}.len());"))
            .collect::<String>();
        let source = format!("import std::collections::Array; fn f() {{ {bindings} }}");
        let (program, parse) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
        assert!(parse.is_empty());
        let mut checker = TypeChecker::new();
        checker.check_program(&program);
        let errors: Vec<_> = checker
            .errors
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .collect();
        assert_eq!(errors.len(), count);
        assert!(
            errors
                .iter()
                .all(|d| d.message.contains("annotate the binding"))
        );
        eprintln!("empty array bindings={count} diagnostics={}", errors.len());
    }
}

#[test]
fn static_frozen_array_freeze_hint_perspectives() {
    let cases = [
        ("literal integer", "FrozenArray<i64>", "[1, 2]", false),
        ("literal singleton", "FrozenArray<i64>", "[1]", false),
        ("literal empty", "FrozenArray<i64>", "[]", false),
        ("literal bool", "FrozenArray<bool>", "[true]", false),
        ("literal string", "FrozenArray<String>", "[\"a\"]", false),
        ("nested array", "FrozenArray<Array<i64>>", "[[1]]", true),
        (
            "frozen element",
            "FrozenArray<FrozenArray<i64>>",
            "[[1].freeze()]",
            true,
        ),
        ("constructor", "FrozenArray<i64>", "Array<i64>::new()", true),
        ("literal parentheses", "FrozenArray<i64>", "([1, 2])", false),
        (
            "literal conditional",
            "FrozenArray<i64>",
            "true ? [1] : [2]",
            false,
        ),
        (
            "runtime conditional",
            "FrozenArray<i64>",
            "true ? [value()] : [2]",
            true,
        ),
        ("element mismatch", "FrozenArray<i64>", "[true]", false),
        ("scalar", "FrozenArray<i64>", "1", false),
        ("other target", "i64", "[1]", false),
        ("other frozen target", "FrozenMap<i64, i64>", "[1]", false),
        ("reverse", "Array<i64>", "[1].freeze()", false),
        (
            "frozen element mismatch",
            "FrozenArray<bool>",
            "[1].freeze()",
            false,
        ),
        (
            "fixed integer",
            "FrozenArray<i64>",
            "[1, 2].freeze()",
            false,
        ),
        ("fixed empty", "FrozenArray<i64>", "[].freeze()", false),
        ("fixed bool", "FrozenArray<bool>", "[true].freeze()", false),
        (
            "fixed nested",
            "FrozenArray<Array<i64>>",
            "[[1]].freeze()",
            false,
        ),
        (
            "fixed constructor",
            "FrozenArray<i64>",
            "Array<i64>::new().freeze()",
            false,
        ),
    ];
    for (name, ty, init, hint) in cases {
        let source = format!(
            "import std::collections::Array; fn value()->i64{{return 1;}} class C {{ pub static xs: {ty} = {init}; }}"
        );
        let (program, parse) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
        assert!(parse.is_empty(), "{name}: {parse:?}");
        let mut checker = TypeChecker::new();
        checker.check_program(&program);
        let mismatch = checker.errors.iter().find(|d| d.code == ErrorCode::E0201);
        assert_eq!(
            mismatch.is_some_and(|d| d.helps.iter().any(|h| h.contains(".freeze()"))),
            hint,
            "{name}: {:?}",
            checker.errors
        );
        if hint {
            assert!(mismatch.unwrap().message.contains("initializer"));
        }
        if name.starts_with("fixed") || name.starts_with("literal") {
            assert!(
                checker.errors.iter().all(|d| d.severity != Severity::Error),
                "{name}: {:?}",
                checker.errors
            );
        } else if name == "frozen element mismatch" {
            assert!(checker.errors.iter().any(|d| d.code == ErrorCode::E0201));
        } else {
            assert!(mismatch.is_some(), "{name}: {:?}", checker.errors);
        }
    }
}

#[test]
fn static_frozen_array_freeze_hint_scales_per_initializer() {
    for count in [1, 8, 64, 256] {
        let fields = (0..count)
            .map(|i| format!("pub static xs{i}: FrozenArray<i64> = [1, 2];"))
            .collect::<String>();
        let source = format!("class C {{ {fields} }}");
        let (program, parse) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
        assert!(parse.is_empty());
        let mut checker = TypeChecker::new();
        checker.check_program(&program);
        assert!(checker.errors.is_empty(), "{:?}", checker.errors);
        let source = source.replace("[1, 2]", "[value()]");
        let source = format!("fn value()->i64{{return 1;}} {source}");
        let (program, parse) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
        assert!(parse.is_empty());
        let mut checker = TypeChecker::new();
        checker.check_program(&program);
        assert_eq!(checker.errors.len(), count);
        assert!(checker.errors.iter().all(|d| d.code == ErrorCode::E0201
            && d.helps.len() == 1
            && d.helps[0].contains(".freeze()")));
        eprintln!("initializers={count} diagnostics={count} hints={count}");
    }
}

#[test]
fn enum_array_payload_contexts() {
    let declarations = "import std::collections::Array; enum Bag { Items(Array<i64>), None } enum Tree { Leaf(Array<i64>), Split(Tree) } enum Generic<T> { Items(Array<T>), None }";
    let cases = [
        ("direct", "let x = Bag::Items([]);"),
        ("nonempty", "let x = Bag::Items([1]);"),
        ("annotated", "let x: Bag = Bag::Items([]);"),
        ("nested", "let x = Tree::Split(Tree::Leaf([]));"),
        ("deep", "let x = Tree::Split(Tree::Split(Tree::Leaf([])));"),
        ("explicit generic", "let x = Generic<i64>::Items([]);"),
        (
            "context generic",
            "let x: Generic<i64> = Generic::Items([]);",
        ),
        ("generic nonempty", "let x = Generic::Items([1]);"),
        ("string", "let x = Generic<String>::Items([]);"),
        ("bool", "let x = Generic<bool>::Items([]);"),
        ("float", "let x = Generic<f64>::Items([]);"),
        ("nested arrays", "let x = Generic<Array<i64>>::Items([[]]);"),
        ("ternary", "let x = Bag::Items(true ? [] : []);"),
        (
            "match",
            "let x = Bag::Items(match true { true => [], false => [] });",
        ),
        ("parenthesized", "let x = Bag::Items(([]));"),
        ("variable", "let a: Array<i64> = []; let x = Bag::Items(a);"),
    ];
    for (name, body) in cases {
        let errors = check_source(&format!("{declarations} fn main() {{ {body} }}"));
        assert!(
            !errors.iter().any(|d| d.severity == Severity::Error),
            "{name}: {errors:?}"
        );
    }
    for body in [
        "let x = Generic::Items([]);",
        "let x = Bag::Items([true]);",
        "let x = Generic<i64>::Items([true]);",
        "let x = Bag::Items();",
        "let x = Bag::Items([], []);",
    ] {
        let errors = check_source(&format!("{declarations} fn main() {{ {body} }}"));
        assert!(
            errors.iter().any(|d| d.severity == Severity::Error),
            "{body}: {errors:?}"
        );
        assert!(
            !errors.iter().any(|d| d.code == ErrorCode::E0800),
            "{body}: {errors:?}"
        );
    }
}
