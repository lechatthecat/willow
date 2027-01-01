use super::*;

#[test]
fn named_callable_identity_preserves_value_metadata() {
    // Each attribute is varied independently and in both encounter orders.
    for variant in 0..13 {
        for reversed in [false, true] {
            let mut access = Access::default();
            let name = Span::new(1, 2, 1, 1);
            let origin = Span::new(3, 4, 1, 3);
            let mut a = Node {
                target: Some(Callback::Named(name)),
                ..Default::default()
            };
            let b = Node {
                target: Some(Callback::Named(name)),
                ..Default::default()
            };
            match variant {
                0 => {}
                1 => a.site = true,
                2 => a.produced = true,
                3 => a.external = true,
                4 => a.symbolic = true,
                5 => a.origin = Some(origin),
                6 => a.publication_origin = Some(origin),
                7 => a.callable_loan = Some(origin),
                8 => a.repeated = true,
                9 => a.closed_targets = true,
                10 => {
                    access.symbolic_invocations.insert(usize::from(reversed));
                }
                11 => a.static_storage = true,
                _ => a.target = Some(Callback::Named(origin)),
            }
            access.nodes = if reversed { vec![b, a] } else { vec![a, b] };
            for ordered in [false, true] {
                // Exercise both upper and ordered builds. The write targets a
                // separate real allocation and cannot change either function.
                access.nodes.truncate(2);
                access.nodes.push(Node {
                    site: true,
                    ..Default::default()
                });
                let events = if ordered {
                    vec![Action::Write(0)]
                } else {
                    vec![]
                };
                let stores = if ordered {
                    vec![(0, 2, name, Role::Any)]
                } else {
                    vec![]
                };
                let graph = access.storage(true, &events, &stores);
                assert_eq!(graph.sites(0).len(), 1, "variant={variant}");
                assert_eq!(graph.sites(1).len(), 1, "variant={variant}");
                assert_eq!(
                    graph.sites(0) == graph.sites(1),
                    variant == 0,
                    "variant={variant} reversed={reversed} ordered={ordered}"
                );
            }
        }
    }
}

#[test]
fn callable_identity_seeds_do_not_link_value_producers() {
    let mut graph = Storage::new(4);
    graph.seed(0, 0);
    graph.seed(1, 0);
    graph.site(2);
    graph.copy(2, 0);
    graph.copy(1, 3);
    graph.solve();
    assert!(graph.sites(0).contains(&2));
    assert_eq!(graph.sites(1), [0]);
    assert_eq!(graph.sites(3), [0]);

    let mut access = Access::default();
    let name = Span::new(1, 2, 1, 1);
    access.nodes = vec![
        Node {
            target: Some(Callback::Named(name)),
            ..Default::default()
        },
        Node {
            target: Some(Callback::Named(name)),
            ..Default::default()
        },
        Node {
            external: true,
            ..Default::default()
        },
    ];
    access.link(2, 0);
    let graph = access.storage(true, &[], &[]);
    assert!(graph.incomplete(0));
    assert!(!graph.incomplete(1));
    assert_ne!(graph.sites(0), graph.sites(1));
}

#[test]
fn named_callable_storage_keeps_captured_views_and_effects() {
    for repeated_first in [false, true] {
        for value in ["pure", "flag ? pure : pure", "flag ? pure : loud"] {
            for captures in ["let held=pure;", "let held=||pure(1);"] {
                let outside = format!("let out={value};let saved=||out(1);saved();");
                let inside = format!("for i in 0..2{{let inner={value};inner(i);}}");
                let body = if repeated_first {
                    format!("{inside}{outside}")
                } else {
                    format!("{outside}{inside}")
                };
                let source = format!(
                    "fn pure(x:i64)->i64{{x}} fn loud(x:i64)->i64{{println(x);x}} @effects(no_io) fn test(flag:bool){{{captures}{body}}}"
                );
                let diagnostics = super::super::check::check_source(&source);
                let errors: Vec<_> = diagnostics
                    .into_iter()
                    .filter(|d| d.severity == Severity::Error)
                    .collect();
                assert_eq!(
                    errors.is_empty(),
                    !value.contains("loud"),
                    "{source}: {errors:?}"
                );
                assert!(
                    errors.iter().all(|d| d.code == ErrorCode::E2610),
                    "{errors:?}"
                );
            }
        }
    }
}
