use super::*;
use crate::parser::ast::ExprKind;
use crate::parser::ownership::CLONED_EXPR_NODES;

#[test]
fn borrowed_flat_wire_matches_owned_wire_across_syntax_forms() {
    // These are parser/wire tests: unresolved names deliberately leave semantic
    // decisions to the checker while exercising all executable edge shapes.
    let cases = [
        "let x = 42;",
        "let x = 'a';",
        "let x = 1.25;",
        "let x = true;",
        "let x = \"payload\";",
        "let x = name;",
        "let x = 1 + 2 * 3;",
        "let x = !flag;",
        "let x = call(1, other(2));",
        "let x = object.field;",
        "let x = object.method(1);",
        "let x = Factory::make(1);",
        "let x = Factory::value;",
        "let x = new Box(1);",
        "let x = Box { value: 1 };",
        "println(42);",
        "let x = flag ? 1 : 2;",
        "let x = 1..3;",
        "let x = |a: i64| a + 1;",
        "let x = |a: i64| { return a; };",
        "let x = match value { Some(v) if v > 0 => v, _ => { return 0; } };",
        "let x = call()?;",
        "let x = [1, 2, 3];",
        "let x = items[1];",
        "x = 1;",
        "object.field = 1;",
        "super.init(1, &value);",
        "Factory::value = 1;",
        "items[0] = 1;",
        "if flag { println(1); } else { println(2); }",
        "while flag { if other { break; } continue; }",
        "defer call(1);",
        "defer { println(1); }",
        "for item in items { println(item); }",
        "return;",
        "return 42;",
        "lock mutex as mut value { value = 1; }",
        "let x = spawn call(1);",
        "select { let value = channel.recv() => { println(value); } channel.send(1) => {} sleep(10) => {} default => {} }",
    ];
    for body in cases {
        let source = format!("fn main() {{ {body} }}");
        let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
        let (program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{body}: {errors:?}");
        let Item::Function(function) = &program.items[0] else {
            panic!("expected function: {body}");
        };
        let mut nodes: Vec<_> = function.body.stmts.iter().map(NodeRef::Stmt).collect();
        while let Some(node) = nodes.pop() {
            let (borrowed, owned) = match node {
                NodeRef::Expr(expr) => (
                    serde_json::to_vec(expr).unwrap(),
                    FlatSyntax::new(NodeOwned::Expr(expr.clone())),
                ),
                NodeRef::Stmt(stmt) => (
                    serde_json::to_vec(stmt).unwrap(),
                    FlatSyntax::new(NodeOwned::Stmt(Box::new(stmt.clone()))),
                ),
            };
            assert_eq!(borrowed, serde_json::to_vec(&owned).unwrap(), "{body}");
            let borrowed = FlatSyntaxRef::new(node);
            let old_key = crate::compiler_db::syntax::input(&owned);
            let new_key = crate::compiler_db::syntax::input(&borrowed);
            assert_eq!(old_key.semantic, new_key.semantic, "{body}");
            assert_eq!(old_key.spans, new_key.spans, "{body}");
            assert_eq!(
                crate::compiler_db::syntax::artifact(&owned).unwrap(),
                crate::compiler_db::syntax::artifact(&borrowed).unwrap(),
                "{body}"
            );
            node.for_each_child(|child| nodes.push(child));
        }
    }
}

#[test]
fn borrowed_flat_wire_copies_only_branch_shells_with_linear_work() {
    for deep in [false, true] {
        for count in [8, 32, 128, 512, 2048] {
            let leaf = || Expr {
                kind: ExprKind::String {
                    value: "retained payload".into(),
                },
                span: Span::dummy(),
                id: ExprId::fresh(),
            };
            let expr = if deep {
                let mut expr = leaf();
                for _ in 0..count {
                    expr = Expr {
                        kind: ExprKind::Index {
                            array: Box::new(expr),
                            index: Box::new(leaf()),
                        },
                        span: Span::dummy(),
                        id: ExprId::fresh(),
                    };
                }
                expr
            } else {
                Expr {
                    kind: ExprKind::ArrayLiteral {
                        elements: (0..count).map(|_| leaf()).collect(),
                    },
                    span: Span::dummy(),
                    id: ExprId::fresh(),
                }
            };
            CLONED_EXPR_NODES.set(0);
            SERIALIZED_EXPR_NODES.set(0);
            let wire = serde_json::to_vec(&expr).unwrap();
            let copies = CLONED_EXPR_NODES.get();
            let visits = SERIALIZED_EXPR_NODES.get();
            assert_eq!(copies, if deep { count } else { 1 });
            // Every real node and every placeholder is serialized exactly once.
            assert_eq!(visits, if deep { 4 * count + 1 } else { 2 * count + 1 });
            let restored: Expr = serde_json::from_slice(&wire).unwrap();
            assert_eq!(serde_json::to_vec(&restored).unwrap(), wire);
            println!(
                "borrowed wire deep={deep} width={count} copies={copies} visits={visits} bytes={}",
                wire.len()
            );
        }
    }
}

#[test]
fn borrowed_flat_wire_preserves_source_on_serializer_failure() {
    struct Reject;
    impl std::io::Write for Reject {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("intentional serialization failure"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let expr = Expr {
        kind: ExprKind::ArrayLiteral {
            elements: vec![Expr {
                kind: ExprKind::String {
                    value: "original".into(),
                },
                span: Span::dummy(),
                id: ExprId::fresh(),
            }],
        },
        span: Span::dummy(),
        id: ExprId::fresh(),
    };
    let before = serde_json::to_vec(&expr).unwrap();
    assert!(serde_json::to_writer(Reject, &expr).is_err());
    assert_eq!(serde_json::to_vec(&expr).unwrap(), before);
}

#[test]
fn expression_header_preserves_legacy_wire_and_semantic_keys() {
    let mut variants = std::collections::HashSet::new();
    let fixtures: Vec<serde_json::Value> =
        serde_json::from_str(include_str!("../../../tests/fixtures/expression_wire.json")).unwrap();
    for fixture in fixtures {
        let source = fixture["source"].as_str().unwrap();
        let wire = fixture["wire"].as_str().unwrap();
        let restored: Program = serde_json::from_str(wire).unwrap();
        assert_eq!(serde_json::to_string(&restored).unwrap(), wire, "{source}");
        let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
        let (parsed, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{source}: {errors:?}");
        assert_eq!(
            crate::compiler_db::syntax::without_ids(&parsed),
            crate::compiler_db::syntax::without_ids(&restored),
            "{source}",
        );
        let mut nodes = Vec::new();
        let Item::Function(function) = &restored.items[0] else {
            panic!("function")
        };
        nodes.extend(function.body.stmts.iter().map(NodeRef::Stmt));
        while let Some(node) = nodes.pop() {
            if let NodeRef::Expr(expr) = node {
                variants.insert(std::mem::discriminant(&expr.kind));
                assert_eq!(expr.id(), expr.id);
                assert_eq!(expr.span(), expr.span);
                let copy = expr.clone();
                assert_eq!(copy.id(), expr.id());
                assert_eq!(
                    serde_json::to_vec(&copy).unwrap(),
                    serde_json::to_vec(expr).unwrap()
                );
                if let ExprKind::Lambda { data } = &expr.kind {
                    let typed = expr.with_kind((**data).clone());
                    let typed_wire = serde_json::to_vec(&typed).unwrap();
                    let decoded: Expr<LambdaExpr> = serde_json::from_slice(&typed_wire).unwrap();
                    assert_eq!(decoded.id, expr.id);
                    assert_eq!(decoded.span, expr.span);
                    assert_eq!(serde_json::to_vec(&decoded).unwrap(), typed_wire);
                }
            }
            node.for_each_child(|child| nodes.push(child));
        }
    }
    // Print is compiler-built; parsed println calls use the ordinary Call form.
    assert_eq!(variants.len(), 23);
    println!(
        "Expr={} BinaryExpr={} CallExpr={} AstEvent={}",
        std::mem::size_of::<Expr>(),
        std::mem::size_of::<BinaryExpr>(),
        std::mem::size_of::<CallExpr>(),
        std::mem::size_of::<crate::parser::iter::AstEvent<'_>>()
    );
}

#[test]
fn expression_header_print_wire_uses_parent_identity_and_span() {
    let child = Expr {
        kind: ExprKind::Integer { value: 42 },
        span: Span::new(8, 10, 1, 9),
        id: ExprId::fresh(),
    };
    let root = Expr {
        kind: ExprKind::Print {
            expr: Box::new(child),
            newline: true,
        },
        span: Span::new(0, 11, 1, 1),
        id: ExprId::fresh(),
    };
    let wire = serde_json::to_value(&root).unwrap();
    let fields = wire["nodes"][0]["shell"]["Expr"]["Print"]
        .as_array()
        .unwrap();
    assert_eq!(fields.len(), 4);
    assert_eq!(fields[1], true);
    assert_eq!(fields[2], serde_json::to_value(root.span).unwrap());
    assert_eq!(fields[3], serde_json::to_value(root.id).unwrap());
    let restored: Expr = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(restored.id(), root.id());
    assert_eq!(restored.span(), root.span());
    assert_eq!(serde_json::to_value(restored).unwrap(), wire);
}
