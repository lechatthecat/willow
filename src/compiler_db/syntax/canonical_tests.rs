use super::*;
use crate::diagnostics::FileId;
use crate::parser::ast::ExprKind;
use crate::parser::ast::*;

fn parse(source: &str) -> Program {
    let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
    let (program, errors) = crate::parser::Parser::new(tokens).parse();
    assert!(errors.is_empty(), "{source}: {errors:?}");
    program
}

#[test]
fn typed_keys_preserve_semantic_changes_across_expression_forms() {
    // Independent syntax distinctions, including values adjacent to a Span
    // and user fields named like internal metadata.
    for (old, new) in [
        ("1", "2"),
        ("1.0", "2.0"),
        ("true", "false"),
        ("\"first\"", "\"second\""),
        ("'a'", "'b'"),
        ("x", "y"),
        ("1 + 2", "1 - 2"),
        ("-1", "!true"),
        ("read()", "write()"),
        ("read(1)", "read(1, 2)"),
        ("read(1, 2)", "read(2, 1)"),
        ("value.first", "value.second"),
        ("value.read()", "value.write()"),
        ("Library::read()", "Library::write()"),
        ("Library::first", "Library::second"),
        ("new A()", "new B()"),
        ("A { id: 1 }", "A { id: 2 }"),
        ("[1, 2]", "[2, 1]"),
        ("values[0]", "values[1]"),
        ("read()", "spawn read()"),
        ("|x: i64| x", "|x: i64| 1"),
        ("match x { 0 => 1, _ => 2 }", "match x { 0 => 2, _ => 1 }"),
    ] {
        let a = parse(&format!("fn f() {{ let value = {old}; }}"));
        let shifted = parse(&format!(
            "\n// location only\nfn f() {{ let value = {old}; }}"
        ));
        let b = parse(&format!("fn f() {{ let value = {new}; }}"));
        assert_eq!(semantic(&a), semantic(&shifted), "{old}");
        assert_ne!(semantic(&a), semantic(&b), "{old} -> {new}");
        assert_ne!(without_ids(&a), without_ids(&shifted));
        assert_ne!(without_spans(&a), without_spans(&shifted));
    }
}

#[test]
fn typed_metadata_cannot_erase_shape_lookalikes_or_numeric_payloads() {
    #[derive(serde::Serialize)]
    #[serde(rename = "Span")]
    struct Coordinates {
        file_id: u32,
        start: usize,
        end: usize,
        line: usize,
        col: usize,
    }
    #[derive(serde::Serialize)]
    struct UserData {
        id: u64,
    }
    let a = Coordinates {
        file_id: 0,
        start: 1,
        end: 2,
        line: 3,
        col: 4,
    };
    let b = Coordinates { start: 9, ..a };
    assert_ne!(semantic(&a), semantic(&b));
    #[derive(serde::Serialize)]
    #[serde(rename = "ExprId")]
    struct UserIdentity(u64);
    assert_ne!(semantic(&UserIdentity(1)), semantic(&UserIdentity(2)));

    assert_ne!(semantic(&UserData { id: 1 }), semantic(&UserData { id: 2 }));
    let a = Span::new(1, 2, 3, 4);
    let b = Span::in_file(crate::diagnostics::FileId(7), 8, 9, 10, 11);
    assert_eq!(semantic(&a), semantic(&b));
    assert_ne!(semantic(&(a, 10_u64)), semantic(&(b, 11_u64)));
    assert_ne!(semantic(&Some(a)), semantic(&None::<Span>));
    assert_eq!(semantic(&Some(a)), semantic(&Some(b)));
    assert_eq!(semantic(&ExprId::fresh()), semantic(&ExprId::fresh()));
    assert_eq!(semantic(&PatternId::fresh()), semantic(&PatternId::fresh()));
    assert_eq!(semantic(&BodyId::fresh()), semantic(&BodyId::fresh()));
    assert_ne!(semantic(&ExprId::fresh()), semantic(&BodyId::fresh()));
    assert_ne!(semantic(&FileId(1)), semantic(&FileId(2)));
    let id = ExprId::fresh();
    assert_ne!(
        semantic(&HashMap::from([(id, 1)])),
        semantic(&HashMap::from([(ExprId::fresh(), 1)]))
    );
    assert_ne!(
        semantic(&vec![vec![1, 2], vec![3]]),
        semantic(&vec![vec![1], vec![2, 3]])
    );
}

#[test]
fn typed_keys_preserve_float_bits_and_large_integers() {
    let span = Span::dummy();
    for (a, b) in [
        (0.0_f64, -0.0_f64),
        (f64::INFINITY, f64::NEG_INFINITY),
        (
            f64::from_bits(0x7ff8000000000001),
            f64::from_bits(0x7ff8000000000002),
        ),
    ] {
        assert_ne!(
            semantic(&Expr {
                kind: ExprKind::Float { value: a },
                span,
                id: ExprId::fresh()
            }),
            semantic(&Expr {
                kind: ExprKind::Float { value: b },
                span,
                id: ExprId::fresh()
            })
        );
    }
    assert_ne!(
        semantic(&Expr {
            kind: ExprKind::Integer { value: i128::MAX },
            span,
            id: ExprId::fresh()
        }),
        semantic(&Expr {
            kind: ExprKind::Integer {
                value: i128::MAX - 1
            },
            span,
            id: ExprId::fresh()
        })
    );
}

#[test]
fn typed_coordinate_transport_and_tagged_artifact_are_exact() {
    let old = Span::new(1, 2, 1, 2);
    let new = Span::new(10, 20, 2, 3);
    let mut map = Correspondence::default();
    map.spans.insert(old, new);
    let data = serde_json::json!({"file_id": 0, "start": 1, "end": 2, "line": 1, "col": 2});
    assert_eq!(map.remap(&data).unwrap(), data);
    assert_eq!(map.remap(&old).unwrap(), new);
    let wire = artifact((Some(old), data.clone())).unwrap();
    let moved = map.remap(&wire).unwrap();
    let decoded: (Option<Span>, Value) = decode_artifact(moved).unwrap();
    assert_eq!(decoded, (Some(new), data));
}

#[test]
fn canonical_map_order_and_coordinate_order_are_deterministic() {
    let a = Span::new(1, 2, 1, 1);
    let b = Span::new(3, 4, 1, 3);
    let left = HashMap::from([("left", a), ("right", b)]);
    let right = HashMap::from([("right", b), ("left", a)]);
    let left = input(&left);
    let right = input(&right);
    assert_eq!(left.semantic, right.semantic);
    assert_eq!(left.spans, right.spans);
}

#[test]
fn canonical_work_is_linear_for_deep_and_wide_syntax() {
    for deep in [false, true] {
        for count in [8, 32, 128, 512, 2048] {
            let span = Span::dummy();
            let leaf = || Expr {
                kind: ExprKind::Integer { value: 1 },
                span,
                id: ExprId::fresh(),
            };
            let tree = if deep {
                let mut expr = leaf();
                for _ in 0..count {
                    expr = Expr {
                        kind: ExprKind::Binary {
                            data: Box::new(BinaryExpr {
                                lhs: expr,
                                rhs: leaf(),
                                op: BinOp::Add,
                            }),
                        },
                        span,
                        id: ExprId::fresh(),
                    };
                }
                expr
            } else {
                Expr {
                    kind: ExprKind::ArrayLiteral {
                        elements: (0..count).map(|_| leaf()).collect(),
                    },
                    span,
                    id: ExprId::fresh(),
                }
            };
            key::EVENTS.set(0);
            let key = key::encode(&tree, key::Mode::default()).0;
            let events = key::EVENTS.get();
            assert!(events <= count * 100 + 100, "{deep} {count}: {events}");
            assert!(key.len() <= count * 2000 + 2000);
            println!(
                "canonical deep={deep} nodes={count} events={events} bytes={}",
                key.len()
            );
        }
    }
}

#[test]
fn duplicate_declarations_never_share_body_ids() {
    for (before, after) in [
        ("fn f() {} fn f() {}", "fn f() {}"),
        ("fn f() {}", "fn f() {} fn f() {}"),
    ] {
        let a = parse(before);
        let mut b = parse(after);
        let expected = without_spans(&b);
        let mut correspondence = Correspondence::default();
        correspondence.reconcile(&a, &mut b);
        assert_eq!(without_spans(&b), expected);
        assert!(correspondence.unchanged.is_empty());
    }
}

#[test]
fn metadata_type_names_preserve_the_public_json_wire() {
    let span = Span::in_file(FileId(7), 1, 9, 2, 3);
    assert_eq!(
        serde_json::to_value(span).unwrap(),
        serde_json::json!({"file_id":7,"start":1,"end":9,"line":2,"col":3})
    );
    for id in [
        serde_json::to_value(ExprId::fresh()).unwrap(),
        serde_json::to_value(PatternId::fresh()).unwrap(),
        serde_json::to_value(BodyId::fresh()).unwrap(),
    ] {
        assert!(id.is_u64());
    }
}
