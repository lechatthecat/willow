use super::*;

#[test]
fn call_storage_fresh_initialization_invalidates_on_new_producers() {
    for kind in 0..6 {
        let mut access = Access {
            producer_changes: Some(HashSet::new()),
            ..Default::default()
        };
        let mut targets = Targets::default();
        let value = ExprId::fresh();
        let parent = ExprId::fresh();
        access.store_role(value, parent, Role::Any);
        let id = access.keys[&Key::Value(parent)];
        targets.initializations(&mut access, 0, 0);
        assert!(!targets.changed.any);
        assert!(targets.initializers.contains_key(&id));
        // Both ends already exist. A new producer must wake consumers even
        // when no newly allocated node points back to an old port.
        targets.ports.entry(id).or_default().insert(7);
        let nodes = access.nodes.len();
        let slots = access.slots.len();
        match kind {
            0 => access.alias(value, parent),
            1 => access.select(value, parent, Role::Element),
            2 => access.edge(
                Key::BindingContents(Span::new(0, 1, 1, 1)),
                Key::Value(parent),
            ),
            3 => {
                access.note_producer(id);
                access.nodes[id].external = true;
            }
            4 => {
                access.note_producer(id);
                access.nodes[id].origin = Some(Span::new(0, 1, 1, 1));
            }
            5 => access.store_role(value, parent, Role::Any),
            _ => unreachable!(),
        }
        targets.initializations(&mut access, nodes, slots);
        assert!(targets.changed.any, "producer kind {kind}");
        if kind != 5 {
            assert!(!targets.initializers.contains_key(&id));
            assert!(targets.pending.contains(&7));
        }
    }
}

#[test]
fn call_storage_retired_writer_restores_checks() {
    let mut access = Access::default();
    let span = Span::new(0, 1, 1, 1);
    let f = ExprId::fresh();
    access.schedule(f, std::iter::empty(), ExprId::fresh(), span);
    let mut tree = Dispatch::new(&access);
    let writer = Some(Callback::Lambda(ExprId::fresh(), None));
    let reader = Some(Callback::Lambda(ExprId::fresh(), None));
    access.events.extend([
        Action::Control(Boundary::Enter),
        Action::Write(0),
        Action::Control(Boundary::Leave),
        Action::Control(Boundary::Enter),
        Action::Control(Boundary::Leave),
    ]);
    access
        .required
        .push((0, span, AccessReason::ElementWrite, Some(2)));
    tree.checks.push((1, 0..1));
    tree.frames[0].known.insert(writer, 1..4);
    tree.frames[0].live = vec![writer];
    // The first change discovers the reader and retires the writer.
    assert_eq!(tree.frames[0].replace(vec![reader]).len(), 2);
    tree.frames[0].known.insert(reader, 4..6);
    let (before, _) = tree.render(&access.events);
    assert!(!before.iter().any(|e| matches!(e, Action::Write(_))));
    // Both targets are now materialized. Only membership changes.
    assert_eq!(tree.frames[0].replace(vec![writer]).len(), 1);
    assert!(tree.frames[0].replace(vec![writer]).is_empty());
    let (after, points) = tree.render(&access.events);
    tree.finish(&mut access, after, &points);
    assert_eq!(access.required.len(), 1);
    let point = access.required[0].3.unwrap();
    assert!(matches!(access.events[point], Action::Write(0)));
}

#[test]
fn allocating_getter_subscriptions_own_distinct_sites() {
    use crate::semantic::array_method_effects::returns::order::Program;
    let body = Program {
        nodes: vec![
            Term::Parameter(0),
            Term::Site(false, vec![(Role::Field("row".into()), 0)]),
            Term::Join(vec![1]),
        ],
        exits: vec![2],
        ..Default::default()
    };
    let plan = Plan {
        root: 0,
        entry_panic: false,
        bodies: Arc::new(vec![body].into()),
        write_labels: Default::default(),
    };
    let analysis = Analysis::get(&plan);
    assert!(analysis.factories.contains_key(&0));
    let mut access = Access::default();
    let input = ExprId::fresh();
    for _ in 0..2 {
        bind_getter(
            &analysis.getters,
            &plan,
            &mut access,
            0,
            &[input],
            ExprId::fresh(),
        );
    }
    assert_eq!(access.nodes.iter().filter(|node| node.site).count(), 2);
    assert!(access.nodes.iter().all(|node| !node.repeated));
}

#[test]
fn captured_and_protected_cell_replay_requires_definite_write_capability() {
    let mut access = Access {
        active: true,
        ..Default::default()
    };
    let base = ExprId::fresh();
    let value = ExprId::fresh();
    let call = Span::new(4, 5, 1, 5);
    access.replay_write(base, &Role::cell(), value, &None, call, &HashMap::new());
    assert_eq!(access.required.len(), 1);
    assert_eq!(access.required[0].2, AccessReason::CellWrite);
    let origin = Span::new(0, 1, 1, 1);
    let diagnostic = access.required[0].2.diagnostic(call, origin);
    assert_eq!(diagnostic.code, ErrorCode::E0301);
    assert!(diagnostic.labels.iter().any(|label| label.span == origin));
    assert!(diagnostic.helps.iter().any(|help| help.contains("&mut")));
    assert!(!diagnostic.undetermined);
}

#[test]
fn inferred_callable_modes_are_invocation_local() {
    use crate::semantic::array_method_effects::returns::order::Program;
    let at = Span::new(10, 12, 1, 1);
    for inferred in [false, true] {
        let plan = Plan {
            root: 0,
            entry_panic: false,
            bodies: Arc::new(
                vec![Program {
                    nodes: vec![Term::Parameter(0)],
                    borrowed_parameters: std::collections::BTreeMap::from([(0, at)]),
                    inferred_parameters: if inferred {
                        std::collections::BTreeSet::from([0])
                    } else {
                        Default::default()
                    },
                    ..Default::default()
                }]
                .into(),
            ),
            write_labels: Default::default(),
        };
        for order in [[true, false, true], [false, true, false]] {
            let mut access = Access::default();
            let input = ExprId::fresh();
            let source = access.node(Key::Value(input));
            access.nodes[source].origin = Some(at);
            for mutable in order {
                let values = access.bind_nodes(
                    &plan,
                    (0, if mutable { &[0] } else { &[] }),
                    &[input],
                    ExprId::fresh(),
                    None,
                    false,
                );
                let node = access.node(Key::Value(values[0]));
                assert_eq!(
                    access.nodes[node].callable_loan.is_some(),
                    !inferred || !mutable
                );
                assert_eq!(access.nodes[source].origin, Some(at));
                assert!(access.nodes[source].callable_loan.is_none());
            }
        }
    }
}

#[test]
fn conditional_storage_mixed_write_preserves_both_obligations() {
    use crate::semantic::array_method_effects::returns::order::WriteWitness;
    let at = Span::new(1, 3, 1, 2);
    for (borrowed_receiver, borrowed_payload) in [(false, false), (false, true), (true, false)] {
        let mut access = Access {
            active: true,
            publication_contract: true,
            ..Default::default()
        };
        let (base, value) = (ExprId::fresh(), ExprId::fresh());
        for (expr, borrowed) in [(base, borrowed_receiver), (value, borrowed_payload)] {
            let id = access.node(Key::Value(expr));
            access.note_producer(id);
            access.nodes[id].origin = borrowed.then_some(at);
        }
        let labels = HashMap::from([(at, WriteWitness::Mixed)]);
        access.replay_write(base, &Role::Element, value, &Some(at), at, &labels);
        let ds = access.solve();
        if borrowed_payload {
            assert!(
                ds.iter()
                    .any(|(_, _, r)| *r == AccessReason::Transfer(Some(at))),
                "{ds:?}"
            );
        } else if borrowed_receiver {
            assert!(
                ds.iter()
                    .any(|(_, _, r)| matches!(r, AccessReason::AggregateWrite(_))),
                "{ds:?}"
            );
        } else {
            assert!(ds.is_empty(), "{ds:?}");
        }
    }
}

#[test]
fn environment_snapshots_preserve_formal_and_opaque_producers() {
    for kinds in [&[true][..], &[false][..], &[true, false][..]] {
        for depth in [0, 1, 4] {
            let mut source = Access::default();
            let mut root = ExprId::fresh();
            for &symbolic in kinds {
                let producer = ExprId::fresh();
                let node = source.node(Key::Value(producer));
                source.note_producer(node);
                source.nodes[node].site = true;
                source.nodes[node].external = true;
                source.nodes[node].symbolic = symbolic;
                source.alias(producer, root);
            }
            for _ in 0..depth {
                let next = ExprId::fresh();
                source.alias(root, next);
                root = next;
            }
            let root = source.keys[&Key::Value(root)];
            let mut graph = source.storage(true, &source.events, &source.stores);
            graph.index_contents();
            source.index_symbolic_invocations(&graph);
            assert!(!graph.sites(root).is_empty());
            let mut snapshot = Snapshot {
                source: &source,
                graph: &graph,
                point: 0,
                origin: Some(Span::new(1, 2, 1, 2)),
                publication_origin: None,
                values: HashMap::new(),
                sites: HashMap::new(),
                pending: Vec::new(),
                seen: HashSet::new(),
                expanded: HashSet::new(),
            };
            let mut imported = Access::default();
            let value = snapshot.import(&mut imported, root);
            let graph = imported.storage(true, &imported.events, &imported.stores);
            imported.index_symbolic_invocations(&graph);
            let value = imported.keys[&Key::Value(value)];
            assert_eq!(
                imported.symbolic_invocations.contains(&value),
                kinds.iter().all(|&kind| kind),
                "producer kinds {kinds:?}, alias depth {depth}",
            );
            assert!(graph.incomplete(value));
        }
    }
}
