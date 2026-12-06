//! Join calls retain their spelling until ordinary name resolution.
use super::ast::*;
use crate::parser::ast::ExprKind;

fn parse(source: &str) -> Program {
    let tokens = crate::lexer::Lexer::new(source).tokenize().expect("lex");
    let (program, errors) = super::Parser::new(tokens).parse();
    assert!(errors.is_empty(), "{source}: {errors:?}");
    program
}

#[test]
fn join_calls_never_synthesize_callable_declarations() {
    for source in [
        "fn main() { join(a); join(a, b); join(a, b, c); }",
        "fn join(a: i64, b: i64) -> i64 { return a + b; } fn main() { println(join(1, 2)); }",
        "import util::join; fn main() { println(join(1, 2)); }",
        "fn main() { let join = |a: i64, b: i64| a + b; println(join(1, 2)); }",
        "fn apply(join: fn(i64, i64) -> i64) -> i64 { return join(1, 2); }",
    ] {
        let program = parse(source);
        assert!(
            program
                .items
                .iter()
                .all(|item| !matches!(item, Item::Function(f) if f.name.starts_with('$')))
        );
        for item in &program.items {
            if let Item::Function(function) = item {
                for event in crate::parser::iter::AstWalk::new(
                    crate::parser::iter::AstEvent::Block(&function.body),
                ) {
                    if let crate::parser::iter::AstEvent::Expr(Expr {
                        kind: ExprKind::Call { data: call },
                        ..
                    }) = event
                    {
                        assert!(!call.callee.starts_with("$join"));
                    }
                }
            }
        }
    }
}

#[test]
fn join_tuple_shapes_are_shared_without_deciding_binding_identity() {
    let program = parse("fn main() { join(a,b); join(c,d); join(a,b,c); }");
    let tuples: Vec<_> = program
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Enum(e) => Some(e.name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(tuples, ["$Tuple2", "$Tuple3"]);
}
