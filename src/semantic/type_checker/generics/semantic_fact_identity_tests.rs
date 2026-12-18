use super::*;
use crate::{
    lexer::Lexer,
    parser::{
        Parser,
        iter::{AstEvent, AstWalk},
    },
};

#[test]
fn specialization_updates_the_header_of_every_expression_kind() {
    use crate::parser::ownership::NodeMut;
    let fixtures: Vec<serde_json::Value> = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/expression_wire.json"
    ))
    .unwrap();
    let mut kinds = HashSet::new();
    let mut ids = FreshIds::default();
    for fixture in fixtures {
        let source = fixture["source"].as_str().unwrap();
        let (mut program, errors) = Parser::new(Lexer::new(source).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{source}: {errors:?}");
        let Item::Function(function) = &mut program.items[0] else {
            panic!("fixture function");
        };
        let mut pending: Vec<_> = function.body.stmts.iter_mut().map(NodeMut::Stmt).collect();
        while let Some(mut node) = pending.pop() {
            if let NodeMut::Expr(expr) = &mut node {
                kinds.insert(std::mem::discriminant(&expr.kind));
                let old_id = expr.id;
                let old_span = expr.span;
                fresh_expr(expr, &mut ids);
                assert_ne!(expr.id, old_id, "{source}");
                assert_eq!(expr.span, old_span);
                assert_eq!(ids.expr(old_id), expr.id);
            }
            node.for_each_child(|child| pending.push(child));
        }
    }
    let mut print = Expr {
        kind: ExprKind::Print {
            expr: Box::new(Expr {
                kind: ExprKind::Integer { value: 1 },
                span: Span::dummy(),
                id: ExprId::fresh(),
            }),
            newline: true,
        },
        span: Span::dummy(),
        id: ExprId::fresh(),
    };
    let old_id = print.id;
    fresh_expr(&mut print, &mut ids);
    assert_ne!(print.id, old_id);
    kinds.insert(std::mem::discriminant(&print.kind));
    assert_eq!(kinds.len(), 24);
}

#[test]
fn semantic_facts_specialization_never_reuses_template_node_ids() {
    let source = "fn identity<T>(x: T) -> T { let f = |v: T| v; return match true { true => f(x), false => x }; }";
    let (program, errors) = Parser::new(Lexer::new(source).tokenize().unwrap()).parse();
    assert!(errors.is_empty());
    let collect = |item: &Item| {
        let Item::Function(function) = item else {
            panic!()
        };
        let mut exprs = HashSet::new();
        let mut patterns = HashSet::new();
        let mut bodies = HashSet::new();
        for event in AstWalk::new(AstEvent::Block(&function.body)) {
            match event {
                AstEvent::Expr(expr) => {
                    assert!(exprs.insert(expr.id()));
                }
                AstEvent::Pattern(pattern) => {
                    assert!(patterns.insert(pattern.id()));
                }
                AstEvent::Block(block) => {
                    assert!(bodies.insert(block.id));
                }
                _ => {}
            }
        }
        (exprs, patterns, bodies)
    };
    let template = &program.items[0];
    let (mut exprs, mut patterns, mut bodies) = collect(template);
    for ty in [Type::I64, Type::Bool, Type::String] {
        let mut instance = template.clone();
        substitute_item(&mut instance, &HashMap::from([("T".into(), ty)]));
        let (new_exprs, new_patterns, new_bodies) = collect(&instance);
        assert!(exprs.is_disjoint(&new_exprs));
        assert!(patterns.is_disjoint(&new_patterns));
        assert!(bodies.is_disjoint(&new_bodies));
        exprs.extend(new_exprs);
        patterns.extend(new_patterns);
        bodies.extend(new_bodies);
    }
}
