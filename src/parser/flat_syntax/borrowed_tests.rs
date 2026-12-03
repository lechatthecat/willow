use super::*;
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
            let leaf = || Expr::String("retained payload".into(), Span::dummy(), ExprId::fresh());
            let expr = if deep {
                let mut expr = leaf();
                for _ in 0..count {
                    expr = Expr::Index(
                        Box::new(expr),
                        Box::new(leaf()),
                        Span::dummy(),
                        ExprId::fresh(),
                    );
                }
                expr
            } else {
                Expr::ArrayLiteral(
                    (0..count).map(|_| leaf()).collect(),
                    Span::dummy(),
                    ExprId::fresh(),
                )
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
    let expr = Expr::ArrayLiteral(
        vec![Expr::String(
            "original".into(),
            Span::dummy(),
            ExprId::fresh(),
        )],
        Span::dummy(),
        ExprId::fresh(),
    );
    let before = serde_json::to_vec(&expr).unwrap();
    assert!(serde_json::to_writer(Reject, &expr).is_err());
    assert_eq!(serde_json::to_vec(&expr).unwrap(), before);
}
