thread_local! { pub(super) static HELP_TOKEN_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
use super::*;
use crate::lexer::Lexer;
use crate::parser::ast::ExprKind;

fn errors(source: &str) -> Vec<Diagnostic> {
    let tokens = Lexer::new(source).tokenize().unwrap();
    Parser::with_source(tokens, source).parse().1
}

#[test]
fn unsupported_postfix_call_perspectives() {
    for expression in [
        "pick(0)(5)",
        "pick()(5)",
        "pick(0)()",
        "(pick(0))(5)",
        "obj.pick(0)(5)",
        "Factory::pick(0)(5)",
        "pick(0)(5)(6)",
        "1 + pick(0)(5)",
        "outer(pick(0)(5))",
        "[pick(0)(5)]",
    ] {
        let source = format!("fn main() {{ println({expression}); }}");
        let diagnostics = errors(&source);
        let diagnostic = &diagnostics[0];
        assert_eq!(
            diagnostic.message, "calling a call result is not supported",
            "{source}: {diagnostics:?}"
        );
        assert!(
            diagnostic
                .helps
                .iter()
                .any(|s| s.contains("illustrative example"))
        );
        let span = diagnostic.labels[0].span;
        assert_eq!(&source[span.start as usize..span.end as usize], "(");
    }
}

#[test]
fn unsupported_postfix_cast_perspectives() {
    for statement in [
        "println(x as f64);",
        "let y = x as i64;",
        "return x as f64;",
        "x as f64;",
        "println((x as f64));",
        "let y = [x as f64];",
        "let y = a[x as i64];",
        "if x as bool {}",
        "while x as bool {}",
        "let y = yes ? x as f64 : z;",
        "let y = yes ? z : x as f64;",
        "lock m.get(x as f64) as v {}",
        "lock (x as f64) as v {}",
    ] {
        let source = format!("fn main() {{ {statement} }}");
        let diagnostics = errors(&source);
        let diagnostic = &diagnostics[0];
        assert_eq!(
            diagnostic.message, "`as` casts are not supported",
            "{source}: {diagnostics:?}"
        );
        assert!(diagnostic.helps.iter().any(|s| s.contains("f64 literal")));
        let span = diagnostic.labels[0].span;
        assert_eq!(&source[span.start as usize..span.end as usize], "as");
    }
}

#[test]
fn unsupported_postfix_preserves_supported_syntax() {
    for source in [
        "fn main() { let f = pick(0); f(5); }",
        "fn main() { println(pick(0)); }",
        "fn main() { obj.pick(0).run(5); }",
        "fn main() { let x = pick(0)[5]; }",
        "fn main() { lock m as v {} }",
        "fn main() { lock read m as v {} }",
        "fn main() { lock write m as mut v {} }",
        "fn main() { lock m.get() as v {} }",
        "fn main() { lock read as v {} }",
        "import std::math as math; fn main() {}",
    ] {
        assert!(errors(source).is_empty(), "{source}: {:?}", errors(source));
    }
}

#[test]
fn unsupported_postfix_preserves_missing_parenthesis() {
    assert_eq!(errors("fn main() { println(x; }")[0].code, ErrorCode::E0102);
}

#[test]
fn unsupported_postfix_token_reads_scale_linearly() {
    for statement in [
        "println(pick(0)(5));",
        "println(x as f64);",
        "let f = pick(0); f(5);",
    ] {
        let mut samples = Vec::new();
        for count in [8, 16, 32, 64] {
            let source = format!("fn main() {{ {} }}", statement.repeat(count));
            PARSER_TOKEN_READS.with(|v| v.set(0));
            let diagnostics = errors(&source);
            assert_eq!(
                diagnostics.len(),
                if statement.starts_with("let") {
                    0
                } else {
                    count
                }
            );
            samples.push((count, PARSER_TOKEN_READS.with(|v| v.get())));
        }
        let slope = (samples[1].1 - samples[0].1) / 8;
        for pair in samples.windows(2) {
            assert_eq!(pair[1].1 - pair[0].1, slope * (pair[1].0 - pair[0].0));
        }
        eprintln!("{statement}: {samples:?}");
    }
}

#[test]
fn generic_functions_accept_parameters_and_recover_malformed_lists() {
    for modifiers in ["", "pub ", "async ", "pub async "] {
        for parameters in ["T", "T, U", "Element", "T: Bound", ""] {
            let source = format!(
                "{modifiers}fn take3<{parameters}>(x: i64) {{ println(x); }} fn main() {{}}"
            );
            let (program, diagnostics) =
                Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
            let migrations = usize::from(modifiers.contains("async"));
            assert_eq!(
                diagnostics
                    .iter()
                    .filter(|error| error.code == ErrorCode::E0102
                        && error.message == "`async fn` has been removed")
                    .count(),
                migrations,
                "{source}: {diagnostics:?}"
            );
            for migration in diagnostics.iter().filter(|error| {
                error.code == ErrorCode::E0102 && error.message == "`async fn` has been removed"
            }) {
                assert_eq!(migration.message, "`async fn` has been removed");
                let span = migration.labels[0].span;
                assert_eq!(&source[span.start..span.end], "async");
            }
            if parameters == "T: Bound" {
                // An interface bound parses; whether `Bound` names an
                // interface is the checker's question.
                assert_eq!(diagnostics.len(), migrations, "{source}: {diagnostics:?}");
                assert_eq!(program.items.len(), 2, "{source}");
                let Item::Function(function) = &program.items[0] else {
                    panic!("expected generic function: {source}");
                };
                assert_eq!(function.type_params, ["T"]);
                assert_eq!(function.bounds.len(), 1, "{source}");
                assert_eq!(function.bounds[0].parameter, "T");
            } else if parameters.is_empty() {
                assert_eq!(
                    diagnostics.len(),
                    1 + migrations,
                    "{source}: {diagnostics:?}"
                );
                assert_eq!(program.items.len(), 1, "{source}");
            } else {
                assert_eq!(diagnostics.len(), migrations, "{source}: {diagnostics:?}");
                assert_eq!(program.items.len(), 2);
                let Item::Function(function) = &program.items[0] else {
                    panic!("expected generic function: {source}");
                };
                assert_eq!(
                    function.type_params,
                    parameters.split(", ").collect::<Vec<_>>()
                );
                assert_eq!(function.public(), modifiers.contains("pub"));
            }
            assert!(
                program
                    .items
                    .iter()
                    .any(|item| matches!(item, Item::Function(f) if f.name == "main"))
            );
        }
    }
}

#[test]
fn call_result_help_and_nested_recovery() {
    for expression in ["choose(1)(2)", "object.choose()(2)", "Factory::choose()(2)"] {
        for statement in [
            format!("{expression};"),
            format!("match v {{ A => {expression}, B => 0 }}"),
            format!("if true {{ {expression}; }}"),
        ] {
            let source = format!("fn broken() {{ {statement} }} pub fn following() {{}}");
            let (program, diagnostics) =
                Parser::with_source(Lexer::new(&source).tokenize().unwrap(), &source).parse();
            assert_eq!(diagnostics.len(), 1, "{source}: {diagnostics:?}");
            assert!(diagnostics[0].helps[0].contains("choose("));
            assert!(!diagnostics[0].helps[0].contains("pick"));
            assert!(program.items.iter().any(
                |item| matches!(item, Item::Function(f) if f.name == "following" && f.public())
            ));
        }
    }
}

#[test]
fn recovery_reads_scale_linearly() {
    for nested in [false, true] {
        let mut samples = Vec::new();
        for count in [8, 16, 32, 64] {
            let bad = "match value { Wrap::Value(Inner::Bad(1.5)) => 0 }";
            let source = if nested {
                format!(
                    "fn bad() {{ {} {bad} {} }}",
                    "if true {".repeat(count),
                    "}".repeat(count)
                )
            } else {
                format!("fn bad() {{ {bad} }}").repeat(count)
            };
            PARSER_TOKEN_READS.with(|v| v.set(0));
            let diagnostics = errors(&source);
            assert_eq!(
                diagnostics.len(),
                if nested { 1 } else { count },
                "{diagnostics:?}"
            );
            samples.push((count, PARSER_TOKEN_READS.with(|v| v.get())));
        }
        let slope = (samples[1].1 - samples[0].1) / 8;
        for pair in samples.windows(2) {
            assert_eq!(pair[1].1 - pair[0].1, slope * (pair[1].0 - pair[0].0));
        }
        eprintln!("recovery nested={nested}: {samples:?}");
    }
}

#[test]
fn generic_classes_accept_parameters_and_recover_malformed_lists() {
    for modifiers in ["", "pub ", "open ", "pub open "] {
        for header in [
            "<T>",
            "<T, U>",
            "<>",
            "<T: Bound>",
            "<T> extends Base implements Get<T>",
        ] {
            let source = format!(
                "{modifiers}class Box{header} {{ pub v: T; pub init(self, v: T) {{ self.v = v; }} pub fn get(self) -> T {{ if true {{ return self.v; }} return self.v; }} }} pub fn following() {{}}"
            );
            let (program, diagnostics) =
                Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
            if header == "<T: Bound>" {
                // An interface bound parses and is kept on the class.
                assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
                assert_eq!(program.items.len(), 2);
                let Item::Class(class) = &program.items[0] else {
                    panic!("expected generic class: {source}");
                };
                assert_eq!(class.type_params, ["T"]);
                assert_eq!(class.bounds.len(), 1, "{source}");
                assert_eq!(class.bounds[0].parameter, "T");
            } else if header == "<>" {
                assert_eq!(diagnostics.len(), 1, "{source}: {diagnostics:?}");
                assert_eq!(program.items.len(), 1);
            } else {
                assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
                assert_eq!(program.items.len(), 2);
                let Item::Class(class) = &program.items[0] else {
                    panic!("expected generic class: {source}");
                };
                assert_eq!(
                    class.type_params,
                    if header == "<T, U>" {
                        vec!["T", "U"]
                    } else {
                        vec!["T"]
                    }
                );
                assert_eq!(class.public(), modifiers.contains("pub"));
                assert_eq!(class.is_open(), modifiers.contains("open"));
                assert_eq!(class.base_class.is_some(), header.contains("extends"));
                assert_eq!(
                    class.implements.len(),
                    usize::from(header.contains("implements"))
                );
            }
            assert!(
                matches!(program.items.last(), Some(Item::Function(f)) if f.name == "following" && f.public())
            );
        }
    }
}

#[test]
fn supported_interfaces_and_classes() {
    for source in [
        "interface Get<T> { fn get(self) -> T; }",
        "pub interface Pair<T, U> { fn get(self) -> T; fn other(self) -> U; }",
        "class Box { pub v: i64; }",
        "class Box implements Get<i64> { pub fn get(self) -> i64 { return 1; } }",
    ] {
        assert!(errors(source).is_empty(), "{source}");
    }
}

#[test]
fn truncated_generic_class_remains_a_syntax_error() {
    for source in [
        "class Box<T>",
        "class Box<",
        "class Box<T> { pub fn get(self) { if true {} }",
    ] {
        let diagnostics = errors(source);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].severity, Severity::Error);
    }
}

#[test]
fn generic_class_token_reads_scale_linearly() {
    for shape in ["declarations", "depth", "members"] {
        let mut samples = Vec::new();
        for count in [8, 16, 32, 64] {
            let source = match shape {
                "declarations" => "class Box<T> { pub fn get(self) { } }".repeat(count),
                "depth" => format!(
                    "class Box<T> {{ fn get(self) {{ {} {} }} }}",
                    "if true {".repeat(count),
                    "}".repeat(count)
                ),
                _ => format!("class Box<T> {{ {} }}", "pub fn get(self) {}".repeat(count)),
            };
            PARSER_TOKEN_READS.with(|v| v.set(0));
            assert!(errors(&source).is_empty());
            samples.push((count, PARSER_TOKEN_READS.with(|v| v.get())));
        }
        let slope = (samples[1].1 - samples[0].1) / 8;
        for pair in samples.windows(2) {
            assert_eq!(pair[1].1 - pair[0].1, slope * (pair[1].0 - pair[0].0));
        }
        eprintln!("generic class {shape}: {samples:?}");
    }
}

#[test]
fn following_item_boundaries() {
    for following in [
        "open class Following {}",
        "pub open class Following {}",
        "const VALUE: i64 = 1;",
        "class Following {}",
        "interface Following<T> {}",
        "enum Following { Value }",
        "async fn following() {}",
    ] {
        let tokens = Lexer::new(following).tokenize().unwrap();
        let (expected, errors) = Parser::new(tokens).parse();
        let migrations = usize::from(following.starts_with("async"));
        assert_eq!(errors.len(), migrations, "{errors:?}");
        assert!(errors.iter().all(|error| error.code == ErrorCode::E0102
            && error.message == "`async fn` has been removed"));
        for malformed in [false, true] {
            let header = if malformed { "<>" } else { "<T>" };
            let source = format!("class Box{header} {{}} {following}");
            let (actual, errors) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
            assert_eq!(
                errors.len(),
                usize::from(malformed) + migrations,
                "{source}: {errors:?}"
            );
            let offset = usize::from(!malformed);
            assert_eq!(actual.items.len(), expected.items.len() + offset);
            match (&actual.items[offset], &expected.items[0]) {
                (Item::Class(class), Item::Class(expected)) => {
                    assert_eq!(class.is_open(), expected.is_open());
                    assert_eq!(class.public(), expected.public());
                }
                (Item::Function(function), Item::Function(expected)) => {
                    assert_eq!(function.name, expected.name);
                    assert_eq!(function.public(), expected.public());
                }
                _ => {}
            }
            assert_eq!(
                std::mem::discriminant(&actual.items[offset]),
                std::mem::discriminant(&expected.items[0])
            );
        }
    }
}

#[test]
fn closure_field_parenthesized_callee_perspectives() {
    for expression in [
        "(self.f)(1)",
        "((self.f))(1)",
        "(obj.f)()",
        "(obj.f)(1, 2)",
        "(obj.inner.f)(1)",
        "(objects[0].f)(1)",
        "(make().f)(1)",
        "(f)(1)",
        "((f))(1)",
        "(f)()",
        "(f)(1, 2)",
        "1 + (obj.f)(1)",
        "outer((obj.f)(1))",
        "[(obj.f)(1)]",
        "(obj.f)(1).value",
        "(obj.f)(1)[0]",
        "(obj.f)(1)?",
        "(obj.f)(other(1))",
        "(obj.f)(&value)",
        "(obj.f)(1,)",
    ] {
        let source = format!("fn main() {{ let result = {expression}; }}");
        assert!(
            errors(&source).is_empty(),
            "{source}: {:?}",
            errors(&source)
        );
    }
}

#[test]
fn closure_field_postfix_linear_ast_counts() {
    // Each suffix owns the previous receiver; no cloning of the growing prefix.
    for size in [16, 64, 256, 1024] {
        let source = format!("{}obj{}", "(".repeat(size), ".f)(0)".repeat(size));
        let tokens = Lexer::new(&source).tokenize().unwrap();
        let mut parser = Parser::new(tokens);
        let root = parser.parse_expr().unwrap();
        let mut node = &root;
        let mut calls = 0;
        let mut arguments = 0;
        while let Expr {
            kind: ExprKind::Match { data: binding },
            ..
        } = node
        {
            let MatchBody::Expr(body) = &binding.arms[0].body else {
                panic!()
            };
            let Expr {
                kind: ExprKind::Call { data: call },
                ..
            } = body.as_ref()
            else {
                panic!()
            };
            calls += 1;
            arguments += call.args.len();
            let Expr {
                kind:
                    ExprKind::FieldAccess {
                        object: receiver, ..
                    },
                ..
            } = binding.scrutinee.as_ref()
            else {
                panic!()
            };
            node = receiver;
        }
        assert!(matches!(node, Expr { kind: ExprKind::Var { name }, .. } if name == "obj"));
        assert_eq!((calls, arguments), (size, size));
        println!(
            "closure-field suffixes={size} calls={calls} arguments={arguments} receiver_leaves=1"
        );
    }
}

#[test]
fn spawn_computed_callable_keeps_parent_evaluation_and_marks_only_call() {
    for callee in ["object.callback", "choose() ? first : second"] {
        let source = format!("fn main() {{ let task = spawn ({callee})(argument()); }}");
        let (program, diagnostics) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
        let Item::Function(function) = &program.items[0] else {
            panic!("expected function")
        };
        let Stmt::Let(binding) = &function.body.stmts[0] else {
            panic!("expected let")
        };
        let Expr {
            kind: ExprKind::Match { data: capture },
            ..
        } = &binding.init
        else {
            panic!("callee must be evaluated exactly once before spawning")
        };
        assert_eq!(capture.arms.len(), 1);
        assert!(capture.arms[0].guard.is_empty());
        let Pattern::Binding { name, .. } = &capture.arms[0].pattern else {
            panic!("expected one callee binding")
        };
        let MatchBody::Expr(body) = &capture.arms[0].body else {
            panic!("expected call body")
        };
        let Expr {
            kind: ExprKind::Call { data: call },
            ..
        } = body.as_ref()
        else {
            panic!("expected indirect call")
        };
        assert_eq!(&call.callee, name);
        let spawn = call
            .spawn
            .expect("only the bound indirect call starts the task");
        assert_eq!(&source[spawn.start..spawn.end], "spawn");
        assert_eq!(call.args.len(), 1);
        assert!(
            matches!(&call.args[0].expr, Expr { kind: ExprKind::Call { data: argument },   .. } if argument.callee == "argument" && argument.spawn.is_none())
        );
        match capture.scrutinee.as_ref() {
            Expr {
                kind: ExprKind::FieldAccess { object, field },
                ..
            } => {
                assert!(
                    matches!(object.as_ref(), Expr { kind: ExprKind::Var { name }, .. } if name == "object")
                );
                assert_eq!(field, "callback");
            }
            Expr {
                kind: ExprKind::Ternary { data: selection },
                ..
            } => {
                assert!(
                    matches!(&selection.condition, Expr { kind: ExprKind::Call { data: condition },   .. } if condition.callee == "choose" && condition.spawn.is_none())
                );
                assert!(
                    matches!(&selection.then_expr, Expr { kind: ExprKind::Var { name }, .. } if name == "first")
                );
                assert!(
                    matches!(&selection.else_expr, Expr { kind: ExprKind::Var { name }, .. } if name == "second")
                );
            }
            other => panic!("unexpected callee selection: {other:?}"),
        }
    }
}

#[test]
fn call_result_help_preserves_source_and_recovery() {
    for (call, args) in [
        ("mk(3)", "(4)"),
        ("different(17)", "(29)"),
        ("mk()", "()"),
        ("(mk(3))", "(4)"),
        ("((mk(3)))", "(4)"),
        ("obj.mk(3)", "(4)"),
        ("Factory::mk(3)", "(4)"),
        ("obj.child.mk(3)", "(4)"),
        ("mk(one(3), two(4))", "(five(6), 7)"),
        ("mk(3,)", "(4,)"),
        ("mk([1, 2])", "([3, 4])"),
        ("mk(0xff)", "(0b11)"),
        ("mk(1_000)", "(2_000)"),
        ("mk(1.25)", "(2.5)"),
        ("mk(\"日本\")", "(\"é)\")"),
        ("mk(/* first */ 3)", "(/* second */ 4)"),
        ("mk(3)", "(// comment\n4)"),
        ("mk<i64>(3)", "(4)"),
        ("mk(3)", "(|x: i64| { return x; })"),
        ("mk(3)", "(yes ? one(4) : two(5))"),
    ] {
        let source = format!(
            "fn main() {{ before(); let f = 1; let result = {call} {args}; after(); }} fn later() {{}}"
        );
        let (program, diagnostics) =
            Parser::with_source(Lexer::new(&source).tokenize().unwrap(), &source).parse();
        assert_eq!(diagnostics.len(), 1, "{source}: {diagnostics:?}");
        let d = &diagnostics[0];
        assert!(!d.helps.is_empty(), "{source}: {d:?}");
        assert!(
            d.helps[0].contains(&format!("`let f = {call}; f{args}`")),
            "{source}: {d:?}"
        );
        assert!(d.helps[0].contains("illustrative example"));
        assert!(d.helps[0].contains("fresh local name"));
        assert!(d.fix_suggestions.is_empty());
        assert_eq!(
            d.labels[0].span.start,
            source.find(&format!(" {args};")).unwrap() + 1
        );
        assert_eq!(program.items.len(), 2);
        let Item::Function(main) = &program.items[0] else {
            panic!()
        };
        assert_eq!(main.body.stmts.len(), 3, "{source}: {:?}", main.body.stmts);
    }
}

#[test]
fn call_result_help_is_explanatory_in_expression_contexts() {
    for body in [
        "return mk(3)(4);",
        "let x = mk(3)(4);",
        "outer(mk(3)(4));",
        "let x = [mk(3)(4)];",
        "let x = 1 + mk(3)(4);",
        "let x = true ? mk(3)(4) : 0;",
        "mk(3)(4)(5);",
    ] {
        let ds = errors(&format!("fn main() {{ {body} }}"));
        assert!(ds[0].helps[0].contains("`let f = mk(3); f(4)`"));
        assert!(ds[0].helps[0].contains("adapt the surrounding expression"));
        assert!(ds[0].fix_suggestions.is_empty());
    }
    for source in [
        "fn main() { mk(3)(4; after(); }",
        "fn main() { mk(3)(",
        "fn main() { mk(3)(4 } fn later() {}",
    ] {
        let ds = errors(source);
        assert_eq!(
            ds[0].helps[0],
            "store the returned function in a local variable first, then call that variable"
        );
    }
    let ds = Parser::new(Lexer::new("fn main() { mk(3)(4); }").tokenize().unwrap())
        .parse()
        .1;
    assert!(!ds[0].helps[0].contains("illustrative"));
}

#[test]
fn call_result_help_scaling() {
    for shape in ["depth", "fanout", "statements", "valid"] {
        for n in [16, 32, 64, 128] {
            let body = match shape {
                "depth" => format!("mk(3)({}4{});", "(".repeat(n), ")".repeat(n)),
                "fanout" => format!("mk(3)({}4);", "4,".repeat(n)),
                "statements" => "mk(3)(4);".repeat(n),
                _ => "let f = mk(3); f(4);".repeat(n),
            };
            HELP_TOKEN_READS.with(|v| v.set(0));
            let ds = errors(&format!("fn main() {{ {body} }}"));
            let visits = HELP_TOKEN_READS.with(|v| v.get());
            let expected = match shape {
                "depth" | "fanout" => 2 * n + 3,
                "statements" => 3 * n,
                _ => 0,
            };
            assert_eq!(visits, expected);
            let bytes: usize = ds.iter().flat_map(|d| &d.helps).map(String::len).sum();
            assert!(bytes <= 300 * n);
            eprintln!("call help {shape} n={n} visits={visits} help_bytes={bytes}");
        }
    }
}
