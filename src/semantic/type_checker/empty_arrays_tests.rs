use super::*;

const PREFIX: &str =
    "import std::collections::Array; class Item { pub value: i64; } fn work() -> i64 { return 7; }";

#[test]
fn empty_arrays_later_use_perspectives() {
    let cases = [
        ("integer push", "fn f() { let mut xs = []; xs.push(1); }"),
        ("string push", "fn f() { let xs = []; xs.push(\"a\"); }"),
        ("boolean push", "fn f() { let xs = []; xs.push(true); }"),
        ("float push", "fn f() { let xs = []; xs.push(1.5); }"),
        (
            "class push",
            "fn f() { let xs = []; xs.push(new Item(1)); }",
        ),
        (
            "task push",
            "fn f() { let xs = []; xs.push(spawn work()); for t in xs { t.join(); } }",
        ),
        ("nested push", "fn f() { let xs = []; xs.push([1]); }"),
        (
            "function push",
            "fn f() { let xs = []; xs.push(work); xs.push(|| 2); }",
        ),
        (
            "index supplies context",
            "fn index(xs: Array<i8>) -> i64 { return 0; } fn f() { let xs = []; xs[index(xs)] = 1; }",
        ),
        ("index assignment", "fn f() { let xs = []; xs[0] = 1; }"),
        (
            "ternary assignment",
            "fn f() { let mut xs = []; xs = true ? [] : [1]; }",
        ),
        (
            "ternary sibling",
            "fn f() { let xs = []; let ys = true ? xs : [1]; }",
        ),
        (
            "match sibling",
            "fn f() { let xs = []; let ys = match true { true => xs, false => [1] }; }",
        ),
        ("assignment", "fn f() { let mut xs = []; xs = [1]; }"),
        (
            "string assignment",
            "fn f() { let mut xs = []; xs = [\"s\"]; }",
        ),
        (
            "variable assignment",
            "fn f() { let ys = [true]; let mut xs = []; xs = ys; }",
        ),
        (
            "call assignment",
            "fn make() -> Array<i64> { return [1]; } fn f() { let mut xs = []; xs = make(); }",
        ),
        (
            "shared reference",
            "fn take(xs: &Array<i64>) {} fn f() { let xs = []; take(&xs); }",
        ),
        (
            "mutable reference",
            "fn take(xs: &mut Array<i64>) { xs = [1]; } fn f() { let mut xs = []; take(&mut xs); }",
        ),
        (
            "generic reference",
            "fn take<T>(xs: &Array<T>, value: T) {} fn f() { let xs = []; take(&xs, 1); }",
        ),
        (
            "passing",
            "fn take(xs: Array<i64>) {} fn f() { let xs = []; take(xs); }",
        ),
        (
            "string passing",
            "fn take(xs: Array<String>) {} fn f() { let xs = []; take(xs); }",
        ),
        (
            "method passing",
            "class C { pub fn take(self, xs: Array<i64>) {} } fn f() { let xs = []; new C().take(xs); }",
        ),
        (
            "static passing",
            "class C { pub static fn take(xs: Array<i64>) {} } fn f() { let xs = []; C::take(xs); }",
        ),
        (
            "constructor passing",
            "class C { pub xs: Array<i64>; } fn f() { let xs = []; let c = new C(xs); }",
        ),
        (
            "callable passing",
            "fn f() { let take = |xs: Array<i64>| xs.len(); let xs = []; take(xs); }",
        ),
        (
            "annotated alias",
            "fn f() { let xs = []; let ys: Array<i64> = xs; }",
        ),
        ("return", "fn f() -> Array<i64> { let xs = []; return xs; }"),
        (
            "len before push",
            "fn f() { let xs = []; println(xs.len()); xs.push(1); }",
        ),
        (
            "nested evidence",
            "fn f() { let xs = []; if true { xs.push(1); } }",
        ),
        (
            "shadowing",
            "fn f() { let xs = []; if true { let xs = []; xs.push(\"s\"); } xs.push(1); }",
        ),
        (
            "loop binding",
            "fn f() { for i in 0..2 { let xs = []; xs.push(i); } }",
        ),
        (
            "lambda binding",
            "fn f() { let g = || { let xs = []; xs.push(1); }; g(); }",
        ),
        (
            "alias chain",
            "fn f() { let xs = []; let ys = xs; let zs = ys; zs.push(1); println(xs[0]); }",
        ),
        (
            "alias shadow",
            "fn f() { let xs = []; let ys = xs; if true { let xs = [true]; ys.push(1); } println(xs[0]); }",
        ),
        (
            "empty assignment",
            "fn f() { let mut xs = []; xs = []; xs.push(1); }",
        ),
        (
            "empty variable assignment",
            "fn f() { let mut xs = []; let ys = []; xs = ys; xs.push(1); }",
        ),
        (
            "ternary initializer",
            "fn f() { let xs = true ? [] : []; xs.push(1); }",
        ),
        (
            "match initializer",
            "fn f() { let xs = match true { true => [], false => [] }; xs.push(1); }",
        ),
        (
            "generic passing",
            "fn take<T>(xs: Array<T>, value: T) {} fn f() { let xs = []; take(xs, 1); }",
        ),
        (
            "explicit generic passing",
            "fn take<T>(xs: Array<T>) {} fn f() { let xs = []; take<i64>(xs); }",
        ),
        (
            "multiple bindings",
            "fn f() { let xs = []; let ys = []; ys.push(true); xs.push(1); }",
        ),
    ];
    for (name, source) in cases {
        let errors = check_source(&format!("{PREFIX} {source}"));
        assert!(
            !errors.iter().any(|d| d.severity == Severity::Error),
            "{name}: {errors:?}"
        );
    }
}

#[test]
fn empty_arrays_ambiguous_scopes() {
    for source in [
        "fn f() { let xs = []; }",
        "fn f() { let xs = []; println(xs.len()); }",
        "fn f() { for i in 0..1 { let xs = []; } }",
        "fn f() { let g = || { let xs = []; }; }",
        "fn f() { let xs = []; if true { let xs = []; xs.push(1); } }",
        "fn f() { let _ = []; }",
    ] {
        let errors = check_source(&format!("{PREFIX} {source}"));
        let errors: Vec<_> = errors
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .collect();
        assert_eq!(errors.len(), 1, "{source}: {errors:?}");
        assert_eq!(errors[0].code, ErrorCode::E1001);
        assert!(
            errors[0]
                .message
                .contains("cannot infer array element type")
        );
    }
}

#[test]
fn empty_arrays_conflicts_and_mutability() {
    for source in [
        "fn f() { let xs = []; xs.push(1); xs.push(true); }",
        "fn f() { let mut xs = []; xs = [1]; xs = [true]; }",
        "fn take(xs: Array<String>) {} fn f() { let xs = []; xs.push(1); take(xs); }",
        "fn f() { let xs = []; xs = [1]; }",
        "fn f() { let xs = []; xs.push(); }",
        "fn f() { let xs = []; xs.push(1, 2); }",
        "fn f() { let xs = []; xs.push(missing); }",
        "fn f() { let xs = []; let value = xs[0]; xs.push(1); }",
        "fn f() { let xs = []; for value in xs { let x = value; } xs.push(1); }",
        "fn f() { let xs = []; xs.push(println(1)); xs.push(2); }",
        "fn f() { let xs = []; xs.push([]); xs.push([1]); }",
        "fn f() { let xs = []; let g = || xs.len(); xs.push(1); g(); }",
        "fn f() { let xs = []; let g = || xs.push(1); g(); }",
    ] {
        let errors = check_source(&format!("{PREFIX} {source}"));
        assert!(
            errors.iter().any(|d| d.severity == Severity::Error),
            "{source}"
        );
        assert!(
            errors.iter().all(|d| d.code != ErrorCode::E0800),
            "{errors:?}"
        );
    }
}

#[test]
fn empty_arrays_refinement_work_is_linear() {
    use super::empty_arrays::REFINED_USES;
    for n in [8, 32, 128, 512] {
        for repeated in [false, true] {
            let mut source = format!("{PREFIX} fn f() {{");
            if repeated {
                source.push_str("let xs = [];");
                source.push_str(&"println(xs.len());".repeat(n));
                source.push_str("xs.push(1);");
            } else {
                for i in 0..n {
                    source.push_str(&format!("let x{i} = []; x{i}.push(1);"));
                }
            }
            source.push('}');
            REFINED_USES.with(|count| count.set(0));
            let errors = check_source(&source);
            assert!(
                !errors.iter().any(|d| d.severity == Severity::Error),
                "{errors:?}"
            );
            let actual = REFINED_USES.with(|count| count.get());
            assert_eq!(actual, if repeated { n + 2 } else { 2 * n });
            eprintln!("empty array refinement n={n} repeated={repeated} uses={actual}");
        }
    }
}

#[test]
fn empty_arrays_alias_and_deep_scope_work_is_linear() {
    use super::empty_arrays::REFINED_USES;
    let mut baseline_nesting = None;
    for n in [8, 32, 128, 512] {
        for shape in ["chain", "deep", "fanout"] {
            let deep = shape == "deep";
            let mut source = format!("{PREFIX} fn f() {{ let x0 = [];");
            for i in 1..=n {
                if deep {
                    source.push_str("if true {");
                }
                source.push_str(&format!(
                    "let x{i} = x{};",
                    if shape == "fanout" { 0 } else { i - 1 }
                ));
            }
            source.push_str(&format!("x{n}.push(1);"));
            if deep {
                source.push_str(&"}".repeat(n));
            }
            source.push('}');
            REFINED_USES.with(|count| count.set(0));
            crate::compiler_stack::take_max_run_nesting();
            let errors = check_source(&source);
            let nesting = crate::compiler_stack::take_max_run_nesting();
            assert_eq!(nesting, *baseline_nesting.get_or_insert(nesting));
            assert!(
                !errors.iter().any(|d| d.severity == Severity::Error),
                "{errors:?}"
            );
            let actual = REFINED_USES.with(|count| count.get());
            assert_eq!(actual, n + 2);
            eprintln!(
                "empty array aliases n={n} shape={shape} uses={actual} executor_nesting={nesting}"
            );
        }
    }
}

#[test]
fn empty_arrays_record_concrete_declarations_and_expressions() {
    let source =
        format!("{PREFIX} fn f() {{ let xs = []; let ys = xs; println(ys.len()); ys.push(1); }}");
    let (program, parse) =
        crate::parser::Parser::new(crate::lexer::Lexer::new(&source).tokenize().unwrap()).parse();
    assert!(parse.is_empty());
    let mut checker = TypeChecker::new();
    checker.check_program(&program);
    assert!(
        !checker.errors.iter().any(|d| d.severity == Severity::Error),
        "{:?}",
        checker.errors
    );
    for name in ["xs", "ys"] {
        let declaration = checker
            .analysis_symbols
            .declarations
            .iter()
            .find(|d| d.name == name)
            .unwrap();
        assert_eq!(declaration.ty, Some(Type::Array(Box::new(Type::I64))));
    }
    assert!(
        !checker
            .expr_types
            .values()
            .any(super::check_lambda_match::has_array_placeholder)
    );
}

fn resolution_case(setup: &str, body: &str, accepted: bool) {
    let source = format!("{PREFIX} {setup} fn f() {{ {body} }}");
    let (program, parse) =
        crate::parser::Parser::new(crate::lexer::Lexer::new(&source).tokenize().unwrap()).parse();
    assert!(parse.is_empty(), "{parse:?}");
    let mut checker = TypeChecker::new();
    checker.check_program(&program);
    let errors: Vec<_> = checker
        .errors
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .collect();
    assert_eq!(errors.is_empty(), accepted, "{body}: {errors:?}");
    if accepted {
        assert!(
            !checker
                .expr_types
                .values()
                .any(super::check_lambda_match::has_array_placeholder),
            "unresolved expression metadata: {body}"
        );
    }
    assert!(
        errors.iter().all(|d| d.code != ErrorCode::E0800),
        "{errors:?}"
    );
}

#[test]
fn empty_arrays_resolution_assignment() {
    for (element, value, accepted) in [("i64", "7", true), ("bool", "true", false)] {
        resolution_case(
            &format!("fn value(xs: Array<i64>) -> Array<{element}> {{ return [{value}]; }}"),
            "let mut xs = []; xs = value(xs);",
            accepted,
        );
    }
}

#[test]
fn empty_arrays_resolution_branches() {
    for (element, value, accepted) in [("i64", "7", true), ("bool", "true", false)] {
        let setup = format!("fn value(xs: Array<i64>) -> Array<{element}> {{ return [{value}]; }}");
        for expression in [
            "true ? xs : value(xs)",
            "true ? value(xs) : xs",
            "match true { true => xs, false => value(xs) }",
            "match true { true => value(xs), false => xs }",
            "match 0 { 0 => xs, 1 => [], _ => value(xs) }",
            "true ? (true ? xs : []) : value(xs)",
            "true ? (match true { true => xs, false => [] }) : value(xs)",
        ] {
            resolution_case(
                &setup,
                &format!("let xs = []; let ys = {expression};"),
                accepted,
            );
        }
    }
}

#[test]
fn empty_arrays_resolution_push() {
    for (element, value, accepted) in [("i64", "7", true), ("bool", "true", false)] {
        resolution_case(
            &format!("fn value(xs: Array<i64>) -> {element} {{ return {value}; }}"),
            "let xs = []; xs.push(value(xs));",
            accepted,
        );
    }
}

#[test]
fn empty_arrays_resolution_indices() {
    resolution_case(
        "fn index(xs: Array<i64>) -> i64 { return 0; }",
        "let xs = []; let result: i64 = xs[index(xs)];",
        true,
    );
    for (element, value, accepted) in [("i64", "7", true), ("bool", "true", false)] {
        resolution_case(
            &format!("fn value(xs: Array<i64>) -> {element} {{ return {value}; }}"),
            "let xs = []; xs[0] = value(xs);",
            accepted,
        );
    }
}

#[test]
fn empty_arrays_resolution_nested_literals() {
    for (element, value, accepted) in [("i64", "7", true), ("bool", "true", false)] {
        let setup = format!("fn value(xs: Array<i64>) -> Array<{element}> {{ return [{value}]; }}");
        for expression in ["[xs, value(xs)]", "[value(xs), xs]", "[[], xs, value(xs)]"] {
            resolution_case(
                &setup,
                &format!("let xs = []; let ys = {expression};"),
                accepted,
            );
        }
    }
    for body in [
        "let xs = []; let ys = [xs]; xs.push(7);",
        "let xs = []; let ys = [[xs]]; xs.push(7);",
        "let ys = [[]];",
        "let ys = match true { true => [[]], false => [[]] };",
        "let ys = match true { true => (|| { let bad = [[]]; return bad; })(), false => [[1]] };",
    ] {
        resolution_case("", body, false);
    }
    resolution_case("", "let xs = []; let ys = [xs, [7]]; xs.push(8);", true);
    for arms in [
        "true => [[]], false => [[1]]",
        "true => [[1]], false => [[]]",
    ] {
        resolution_case("", &format!("let ys = match true {{ {arms} }};"), true);
    }
}

#[test]
fn empty_arrays_resolution_reconciliation_is_linear() {
    use super::empty_arrays::RECONCILED_VALUES;
    for n in [8, 32, 128, 512] {
        for shape in ["literal", "match"] {
            let expression = if shape == "literal" {
                format!("[{}value(xs)]", "xs,".repeat(n))
            } else {
                let arms = (0..n).map(|i| format!("{i} => xs,")).collect::<String>();
                format!("match 0 {{ {arms} _ => value(xs) }}")
            };
            RECONCILED_VALUES.with(|count| count.set(0));
            resolution_case(
                "fn value(xs: Array<i64>) -> Array<i64> { return [7]; }",
                &format!("let xs = []; let ys = {expression};"),
                true,
            );
            let visits = RECONCILED_VALUES.with(|count| count.get());
            assert_eq!(visits, n + usize::from(shape == "literal"));
            eprintln!("array reconciliation shape={shape} n={n} visits={visits}");
        }
    }
}

#[test]
fn empty_arrays_boundaries_compound_receivers() {
    for receiver in [
        "(true ? xs : xs)",
        "(match true { true => xs, false => xs })",
    ] {
        for operation in [
            format!("let y = {receiver}[0];"),
            format!("for y in {receiver} {{}}"),
        ] {
            resolution_case("", &format!("let xs = []; {operation} xs.push(1);"), false);
            resolution_case("", &format!("let xs = []; xs.push(1); {operation}"), true);
        }
    }
}

#[test]
fn empty_arrays_boundaries_enum_storage() {
    let setup = "enum Option<T> { Some(T), None } enum Wrap<T> { Value(T) }";
    for value in [
        "Option::Some(xs)",
        "Wrap::Value(xs)",
        "Option::Some(Option::Some(xs))",
    ] {
        resolution_case(
            setup,
            &format!("let xs = []; let y = {value}; xs.push(1);"),
            false,
        );
        resolution_case(
            setup,
            &format!("let xs = []; xs.push(1); let y = {value};"),
            true,
        );
    }
    for typed_first in [false, true] {
        let before = if typed_first { "xs.push(1);" } else { "" };
        resolution_case(
            &format!("{setup} fn take<T>(value: Option<T>) {{}}"),
            &format!("let xs = []; {before} take(Option::Some(xs)); xs.push(1);"),
            typed_first,
        );
    }
    resolution_case(
        setup,
        "let xs = []; let y: Option<Array<i64>> = Option::Some(xs); xs.push(1);",
        true,
    );
    resolution_case(
        setup,
        "let xs = []; let y = Option<Array<i64>>::Some(xs); xs.push(1);",
        true,
    );
}

#[test]
fn empty_arrays_boundaries_generic_arguments() {
    for mode in ["", "&", "&mut "] {
        for reverse in [false, true] {
            for (scalar, value, accepted) in [("i64", "1", true), ("bool", "true", false)] {
                let formal = format!("xs: {mode}Array<T>");
                let params = if reverse {
                    format!("x: T, {formal}")
                } else {
                    format!("{formal}, x: T")
                };
                let arg = format!("{mode}xs");
                let args = if reverse {
                    format!("val(xs), {arg}")
                } else {
                    format!("{arg}, val(xs)")
                };
                let setup = format!(
                    "fn take<T>({params}) {{}} fn val(xs: Array<i64>) -> {scalar} {{ return {value}; }}"
                );
                resolution_case(&setup, &format!("let mut xs = []; take({args});"), accepted);
            }
        }
    }
}

#[test]
fn empty_arrays_boundaries_argument_refresh_is_linear() {
    use super::empty_arrays::REFRESHED_GENERIC_ARGUMENTS;
    for n in [8, 32, 128, 512] {
        for reference in [false, true] {
            let mode = if reference { "&" } else { "" };
            let params = (0..n)
                .map(|i| format!("a{i}: {mode}Array<T>,"))
                .collect::<String>();
            let args = format!("{}val(xs)", format!("{mode}xs,").repeat(n));
            let setup = format!(
                "fn take<T>({params} x: T) {{}} fn val(xs: Array<i64>) -> i64 {{ return 1; }}"
            );
            REFRESHED_GENERIC_ARGUMENTS.with(|count| count.set(0));
            resolution_case(&setup, &format!("let xs = []; take({args});"), true);
            let refreshed = REFRESHED_GENERIC_ARGUMENTS.with(|count| count.get());
            assert_eq!(refreshed, n);
            eprintln!("array generic refresh reference={reference} n={n} arguments={refreshed}");
        }
    }
}

#[test]
fn empty_arrays_dependencies_compounds() {
    for expr in [
        "(true ? xs : xs)",
        "(match true { true => xs, false => xs })",
        "(true ? (true ? xs : []) : [])",
    ] {
        for body in [
            format!("let xs = []; {expr}; xs.push(1);"),
            format!("let xs = []; let y = {expr}[val(xs)];"),
            format!("let xs = []; {expr}[val(xs)] = 2;"),
            format!("let xs = []; {expr}[0] = val(xs);"),
            format!("let xs = []; {expr}[0] = 2;"),
        ] {
            resolution_case("fn val(xs: Array<i64>) -> i64 { return 0; }", &body, true);
        }
    }
}

#[test]
fn empty_arrays_dependencies_bindings_and_literals() {
    for expression in ["true ? xs : ys", "match true { true => xs, false => ys }"] {
        resolution_case(
            "",
            &format!("let xs = []; let ys = []; {expression}; xs.push(1); ys.push(2);"),
            true,
        );
        resolution_case(
            "",
            &format!("let xs = []; let ys = []; {expression}; xs.push(1); ys.push(true);"),
            false,
        );
        resolution_case(
            "fn take<T>(xs: Array<T>, x: T) {}",
            &format!("let xs = []; let ys = []; take({expression}, 1);"),
            true,
        );
    }
    resolution_case("", "let xs = []; true ? xs : []; xs.push(1);", true);
    resolution_case(
        "",
        "let xs = []; match true { true => [], false => xs }; xs.push(1);",
        true,
    );
}

#[test]
fn empty_arrays_dependencies_generic_branches() {
    for expr in [
        "true ? xs : xs",
        "match true { true => xs, false => xs }",
        "true ? xs : []",
    ] {
        for reversed in [false, true] {
            let params = if reversed {
                "x: T, xs: Array<T>"
            } else {
                "xs: Array<T>, x: T"
            };
            for (value, ret, accepted) in [
                ("1", "i64", true),
                ("val(xs)", "i64", true),
                ("val(xs)", "bool", false),
            ] {
                let return_value = if ret == "bool" { "true" } else { "1" };
                let args = if reversed {
                    format!("{value}, {expr}")
                } else {
                    format!("{expr}, {value}")
                };
                resolution_case(
                    &format!(
                        "fn take<T>({params}) {{}} fn val(xs: Array<i64>) -> {ret} {{ return {return_value}; }}"
                    ),
                    &format!("let xs = []; take({args});"),
                    accepted,
                );
            }
        }
    }
}

#[test]
fn empty_arrays_dependencies_discarded_ambiguity() {
    for expr in [
        "[]",
        "[].len()",
        "(true ? [] : []).len()",
        "true ? [] : []",
        "match true { true => [], false => [] }",
        "true ? (true ? [] : []) : []",
    ] {
        resolution_case("", &format!("{expr};"), false);
        resolution_case("", &format!("if true {{ {expr}; }}"), false);
    }
}

#[test]
fn empty_arrays_dependencies_graph_work_is_linear() {
    use super::empty_arrays::{REFINED_USES, REGISTERED_ARRAY_VALUES};
    for n in [8, 32, 128, 512] {
        let deep = format!("{}xs{};", "true ? (".repeat(n), ") : xs".repeat(n));
        let arms = (0..n).map(|i| format!("{i} => xs,")).collect::<String>();
        for (shape, expression, expected) in [
            ("deep", deep, 2 * n + 3),
            ("wide", format!("match 0 {{ {arms} _ => xs }};"), n + 4),
            ("repeated", "true ? xs : xs;".repeat(n), 3 * n + 2),
        ] {
            REGISTERED_ARRAY_VALUES.with(|count| count.set(0));
            REFINED_USES.with(|count| count.set(0));
            resolution_case("", &format!("let xs = []; {expression} xs.push(1);"), true);
            let registered = REGISTERED_ARRAY_VALUES.with(|count| count.get());
            let refined = REFINED_USES.with(|count| count.get());
            assert_eq!(registered, expected, "{shape}/{n}");
            assert_eq!(refined, expected, "{shape}/{n}");
            eprintln!(
                "array dependency graph shape={shape} n={n} registered={registered} refined={refined}"
            );
        }
    }
}

#[test]
fn empty_arrays_dependencies_methods() {
    for expr in [
        "(true ? xs : xs)",
        "(match true { true => xs, false => xs })",
    ] {
        resolution_case(
            "",
            &format!("let xs = []; println({expr}.len()); xs.push(1);"),
            true,
        );
        resolution_case(
            "",
            &format!("let xs = []; {expr}.push(1); println(xs[0]);"),
            true,
        );
        resolution_case(
            "fn value(xs: Array<i64>) -> bool { return true; }",
            &format!("let xs = []; {expr}.push(value(xs));"),
            false,
        );
    }
}

#[test]
fn empty_arrays_dependencies_nested_methods_are_linear() {
    use super::empty_arrays::{DELAYED_ARRAY_METHODS, REFINED_USES, REGISTERED_ARRAY_VALUES};
    for n in [8, 32, 128, 512] {
        let receiver = format!("{}xs{}", "(".repeat(n), ".len() == 0 ? xs : xs)".repeat(n));
        DELAYED_ARRAY_METHODS.with(|count| count.set(0));
        REGISTERED_ARRAY_VALUES.with(|count| count.set(0));
        REFINED_USES.with(|count| count.set(0));
        resolution_case(
            "",
            &format!("let xs = []; println({receiver}.len()); xs.push(1);"),
            true,
        );
        let methods = DELAYED_ARRAY_METHODS.with(|count| count.get());
        let registered = REGISTERED_ARRAY_VALUES.with(|count| count.get());
        let refined = REFINED_USES.with(|count| count.get());
        assert_eq!(methods, n + 1);
        assert_eq!(registered, 3 * n + 3);
        assert_eq!(refined, registered);
        eprintln!(
            "nested array methods n={n} methods={methods} registered={registered} refined={refined}"
        );
    }
}

#[test]
fn empty_arrays_provenance_deferred_results() {
    for value in [
        "match true { true => [], false => [] }",
        "match true { true => (true ? [] : []), false => [] }",
    ] {
        resolution_case("", &format!("defer {value};"), false);
    }
    for value in [
        "match true { true => xs, false => [] }",
        "match true { true => (true ? xs : []), false => xs }",
    ] {
        resolution_case(
            "",
            &format!("let xs = []; defer {value}; xs.push(1);"),
            true,
        );
        resolution_case("", &format!("let xs = []; defer {value};"), false);
    }
}

#[test]
fn empty_arrays_provenance_void_stores() {
    for receiver in [
        "xs",
        "[]",
        "(true ? xs : [])",
        "(match true { true => [], false => xs })",
    ] {
        for value in [
            "println(1)",
            "noop()",
            "true ? noop() : noop()",
            "match true { true => noop(), false => noop() }",
        ] {
            resolution_case(
                "fn noop() {}",
                &format!("let xs = []; {receiver}[0] = {value}; xs.push(1);"),
                false,
            );
        }
    }
}

#[test]
fn empty_arrays_provenance_void_elements() {
    for body in [
        "let xs: Array<void> = [];",
        "let xs: Array<void> = []; xs[0] = println(1);",
        "let xs: [i64; 1] = [println(1)];",
        "take([println(1)]);",
    ] {
        resolution_case("fn take<T>(xs: [T; 1]) {}", body, false);
    }
    for value in [
        "println(1)",
        "noop()",
        "true ? noop() : noop()",
        "match true { true => noop(), false => noop() }",
    ] {
        for init in [
            format!("[{value}]"),
            format!("true ? [{value}] : []"),
            format!("match true {{ true => [], false => [{value}] }}"),
            format!("[1, {value}]"),
            format!("[{value}, 1]"),
        ] {
            resolution_case(
                "fn noop() {}",
                &format!("let xs = {init}; xs.push(1);"),
                false,
            );
        }
        resolution_case(
            "fn noop() {}",
            &format!("let xs: Array<i64> = [{value}];"),
            false,
        );
    }
    resolution_case(
        "fn make() -> Array<void> { return []; }",
        "let xs = make(); xs.push(1);",
        false,
    );
    resolution_case("fn noop() {}", "let xs = [noop]; xs.push(|| {});", true);
    resolution_case("", r#"let xs: Array<i64> = [panic("stop")];"#, true);
}

#[test]
fn empty_arrays_provenance_work_is_linear() {
    use super::check_collections::ARRAY_ELEMENT_CHECKS;
    use super::empty_arrays::{REFINED_USES, REGISTERED_ARRAY_VALUES};
    for n in [8, 32, 128, 512] {
        REGISTERED_ARRAY_VALUES.with(|count| count.set(0));
        REFINED_USES.with(|count| count.set(0));
        resolution_case(
            "",
            &format!(
                "let xs = []; {} xs.push(1);",
                "defer match true { true => xs, false => [] };".repeat(n)
            ),
            true,
        );
        let registered = REGISTERED_ARRAY_VALUES.with(|count| count.get());
        let refined = REFINED_USES.with(|count| count.get());
        assert_eq!(registered, 3 * n + 2);
        assert_eq!(refined, registered);
        eprintln!("deferred arrays n={n} registered={registered} refined={refined}");
        for annotation in ["", ": Array<i64>"] {
            ARRAY_ELEMENT_CHECKS.with(|count| count.set(0));
            REGISTERED_ARRAY_VALUES.with(|count| count.set(0));
            let errors = check_source(&format!(
                "{PREFIX} fn noop() {{}} fn f() {{ let xs{annotation} = [{}]; }}",
                "noop(),".repeat(n)
            ));
            let errors: Vec<_> = errors
                .iter()
                .filter(|d| d.severity == Severity::Error)
                .collect();
            assert_eq!(errors.len(), n, "{errors:?}");
            assert!(errors.iter().all(|d| d.code == ErrorCode::E0201));
            assert_eq!(ARRAY_ELEMENT_CHECKS.with(|count| count.get()), n);
            assert_eq!(REGISTERED_ARRAY_VALUES.with(|count| count.get()), 0);
            eprintln!(
                "void elements n={n} annotation={annotation:?} checks={n} diagnostics={n} placeholders=0"
            );
        }
    }
}

#[test]
fn empty_arrays_origins_reject_noninferable_operands() {
    let declarations = "fn make() -> Array<void> { return []; } fn take(xs: Array<i64>) {} fn generic<T>(xs: Array<T>, x: T) {}";
    for value in [
        "make()",
        "true ? [] : make()",
        "true ? make() : []",
        "match true { true => [], false => make() }",
        "match true { true => make(), false => [] }",
        "true ? (false ? [] : make()) : []",
        "true ? [1] : make()",
    ] {
        for body in [
            format!("let xs = {value}; xs.push(1);"),
            format!("let mut xs = []; xs = {value}; xs.push(1);"),
            format!("take({value});"),
            format!("generic({value}, 1);"),
        ] {
            let errors = check_source(&format!("{PREFIX} {declarations} fn f() {{ {body} }}"));
            assert!(
                errors
                    .iter()
                    .any(|d| d.severity == Severity::Error && d.code == ErrorCode::E0201),
                "{body}: {errors:?}"
            );
        }
    }
}

#[test]
fn empty_arrays_origins_indexed_callable_storage() {
    for value in [
        "work",
        "|| 2",
        "true ? work : work",
        "match true { true => work, false => work }",
    ] {
        for receiver in [
            "xs",
            "(true ? xs : xs)",
            "(match true { true => xs, false => xs })",
        ] {
            resolution_case(
                "fn take(xs: Array<fn() -> i64>) {}",
                &format!(
                    "let xs = []; if false {{ {receiver}[0] = {value}; }} take(xs); let n = 3; xs.push(|| n);"
                ),
                true,
            );
        }
    }
    resolution_case(
        "fn take(xs: Array<fn() -> i64>) {}",
        "let xs = [work]; xs[0] = work; take(xs);",
        true,
    );
}

#[test]
fn empty_arrays_origins_callable_and_graph_work() {
    use super::empty_arrays::{REFINED_USES, REGISTERED_ARRAY_VALUES};
    for n in [8, 32, 128, 512] {
        let params = vec![Type::I64; n];
        let before = params.as_ptr();
        let normalized = TypeChecker::new().array_element_storage_type(Type::Fn(
            params,
            Box::new(Type::I64),
            None,
        ));
        let Type::Closure(params, _, _) = &normalized else {
            panic!("callable storage must admit local closures")
        };
        assert_eq!(params.as_ptr(), before, "parameter signature was copied");
        REGISTERED_ARRAY_VALUES.with(|count| count.set(0));
        REFINED_USES.with(|count| count.set(0));
        let body = (0..n)
            .map(|i| format!("let xs{i} = []; if false {{ xs{i}[0] = work; }} take(xs{i});"))
            .collect::<String>();
        resolution_case("fn take(xs: Array<fn() -> i64>) {}", &body, true);
        let registered = REGISTERED_ARRAY_VALUES.with(|count| count.get());
        let refined = REFINED_USES.with(|count| count.get());
        assert_eq!(registered, 2 * n);
        assert_eq!(refined, registered);
        eprintln!(
            "indexed callable arrays n={n} registered={registered} refined={refined}; signature parameters moved={n}"
        );
    }
}

#[test]
fn empty_arrays_origins_preserve_contextual_constructors() {
    for expr in ["Array::new()", "std::collections::Array::new()"] {
        resolution_case(
            "fn take(xs: Array<i64>) {}",
            &format!("take({expr}); let xs: Array<i64> = {expr};"),
            true,
        );
    }
    for value in ["Factory::new()", "new Factory().make()"] {
        let declarations = "class Factory { pub static fn new() -> Array<void> { return []; } pub fn make(self) -> Array<void> { return []; } } fn take(xs: Array<i64>) {}";
        resolution_case(declarations, &format!("take({value});"), false);
    }
    resolution_case(
        "fn take(xs: Array<i64>) {} fn source(xs: Array<void>) { take(xs); }",
        "",
        false,
    );
}

#[test]
fn nested_match_array_context_index_is_linear() {
    use super::empty_arrays::CONTEXTUAL_ARRAY_VISITS;
    for depth in [4, 16, 64, 128] {
        let mut expression = "[[]]".to_owned();
        for _ in 0..depth {
            expression = format!("match true {{ true => ({expression}), false => [[1]] }}");
        }
        CONTEXTUAL_ARRAY_VISITS.with(|count| count.set(0));
        resolution_case("", &format!("let values = {expression};"), true);
        let visits = CONTEXTUAL_ARRAY_VISITS.with(|count| count.get());
        assert!(visits <= 5 * depth + 2, "depth={depth} visits={visits}");
        assert!(visits >= depth);
    }
}
