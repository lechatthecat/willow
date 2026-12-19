use super::*;
#[test]
fn contextual_calls_and_ternaries_fifty_thousand_deep_on_one_mib() {
    std::thread::Builder::new()
        .stack_size(1024 * 1024)
        .spawn(|| {
            let tokens = crate::lexer::Lexer::new(
                "fn id(x: i64) -> i64 { return x; } fn f() -> i64 { return 7; }",
            )
            .tokenize()
            .unwrap();
            let (mut program, errors) = crate::parser::Parser::new(tokens).parse();
            assert!(errors.is_empty());
            let span = Span::dummy();
            let mut expression = Expr {
                kind: ExprKind::Integer { value: 7 },
                span,
                id: ExprId::fresh(),
            };
            for index in 0..50_000 {
                expression = if index % 2 == 0 {
                    Expr {
                        kind: ExprKind::Call {
                            data: Box::new(CallExpr {
                                type_args: Vec::new(),
                                callee: "id".into(),
                                args: vec![CallArg::value(expression)],
                                spawn: None,
                            }),
                        },
                        span,
                        id: ExprId::fresh(),
                    }
                } else {
                    Expr {
                        kind: ExprKind::Ternary {
                            data: Box::new(TernaryExpr {
                                condition: Expr {
                                    kind: ExprKind::Bool { value: true },
                                    span,
                                    id: ExprId::fresh(),
                                },
                                then_expr: expression,
                                else_expr: Expr {
                                    kind: ExprKind::Integer { value: 0 },
                                    span,
                                    id: ExprId::fresh(),
                                },
                            }),
                        },
                        span,
                        id: ExprId::fresh(),
                    }
                };
            }
            let Item::Function(function) = &mut program.items[1] else {
                unreachable!()
            };
            function.body.stmts = vec![Stmt::Return(ReturnStmt {
                value: Some(expression),
                span,
            })];
            let mut checker = TypeChecker::new();
            checker.check_program(&program);
            assert!(checker.errors.is_empty(), "{:?}", checker.errors);
            assert!(checker.expr_types.len() >= 100_000);
            drop(checker);
            drop(program);
        })
        .unwrap()
        .join()
        .unwrap();
}

fn nested_checker_sources(depth: usize) -> [String; 3] {
    let nested = |prefix: &str, leaf: &str, suffix: &str| {
        format!("{}{leaf}{}", prefix.repeat(depth), suffix.repeat(depth))
    };
    [
        format!(
            "fn gid<T>(x: T) -> T {{ return x; }} fn f() -> i64 {{ return {}; }}",
            nested("gid(", "7", ")")
        ),
        format!(
            "fn f() -> bool {{ return {}; }}",
            nested("match 1 { x if ", "true", " => true, _ => false }")
        ),
        format!(
            "fn apply<T>(x: T, f: fn(T) -> T) -> T {{ return f(x); }} fn f() -> i64 {{ return {}; }}",
            nested("apply(1, |a: i64| ", "a", ")")
        ),
    ]
}

/// Deepest executor nesting while checking `source`.
fn checker_run_nesting(source: &str) -> usize {
    let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
    let (program, errors) = crate::parser::Parser::new(tokens).parse();
    assert!(errors.is_empty(), "{errors:?}");
    let mut checker = TypeChecker::new();
    crate::compiler_stack::take_max_run_nesting();
    checker.check_program(&program);
    let nesting = crate::compiler_stack::take_max_run_nesting();
    assert!(checker.errors.is_empty(), "{:?}", checker.errors);
    drop(checker);
    drop(program);
    nesting
}

/// generic calls, match guards and callable lambdas each
/// re-entered a synchronous checker wrapper per nesting level.
#[test]
fn generic_calls_guards_and_callable_lambdas_deep_on_one_mib() {
    std::thread::Builder::new()
        .stack_size(1024 * 1024)
        .spawn(|| {
            for source in nested_checker_sources(2_000) {
                checker_run_nesting(&source);
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

/// Executor nesting is independent of source nesting depth for every
/// shape: each level is a heap child, not a fresh `compiler_stack::run`.
#[test]
fn nested_checker_shapes_keep_constant_executor_nesting() {
    for (shape, (one, many)) in nested_checker_sources(1)
        .iter()
        .zip(nested_checker_sources(64))
        .enumerate()
    {
        let (one, many) = (checker_run_nesting(one), checker_run_nesting(&many));
        println!("WILLOW_CHECKER_RUN_NESTING shape={shape} depth1={one} depth64={many}");
        assert_eq!(one, many, "shape {shape}");
    }
}
