use super::*;
fn original(session: &DirectSession, nodes: &mut Vec<super::graph::ImpactNode>) -> usize {
    let mut visits = 0;
    let mut positions = HashMap::new();
    let mut projected: Vec<super::graph::ImpactNode> = Vec::with_capacity(nodes.len());
    for mut node in std::mem::take(nodes) {
        visits += 1;
        if let Some(source) = session.source_methods.get(&node.id) {
            let source = &session.snapshot().semantic.symbols[*source];
            node.id.clone_from(&source.id);
            // A lowered copy's identity can contain internal names. The
            // selector below is the source-facing identity of this node.
            node.identity.clone_from(&source.identity);
        }
        if let Some(&position) = positions.get(&node.id) {
            let prior: &mut super::graph::ImpactNode = &mut projected[position];
            prior.distance = prior.distance.min(node.distance);
            prior.graph_distance = prior.graph_distance.min(node.graph_distance);
            prior.level = (prior.distance + 1).min(3);
            for (old, mut new) in prior.effects.iter_mut().zip(node.effects) {
                visits += 1;
                use super::effect_states::State;
                let rank = |state| match state {
                    State::None => 0,
                    State::Unknown => 1,
                    State::May => 2,
                };
                let mut reasons = std::mem::take(&mut old.unknown_reasons);
                for reason in std::mem::take(&mut new.unknown_reasons) {
                    if !reasons.iter().any(|r| r.code == reason.code) {
                        reasons.push(reason);
                    }
                }
                if rank(new.state) > rank(old.state)
                    || old.state == State::None && new.assumption.is_some()
                {
                    // Absence remains conditional if any copy needed a contract.
                    *old = new;
                }
                old.unknown_reasons = reasons;
            }
        } else {
            positions.insert(node.id.clone(), projected.len());
            projected.push(node);
        }
    }
    *nodes = projected;
    visits
}

fn original_sort(session: &DirectSession, nodes: &mut [super::graph::ImpactNode]) {
    nodes.sort_by_cached_key(|node| {
        let lambda = session
            .lambda_symbols
            .get(&node.id)
            .and_then(|s| s.location.as_ref());
        (
            node.distance,
            lambda.is_some(),
            lambda.map_or_else(
                || node.selector.as_deref().unwrap_or_default().to_owned(),
                |l| l.path.clone(),
            ),
            lambda.map_or(0, |l| l.start),
        )
    });
}

fn session(n: usize, methods: bool) -> DirectSession {
    let mut snapshot = Snapshot {
        edit_context: None,
        version: 1,
        compiler: storage::compiler_stamp(),
        compatibility: String::new(),
        workspace: "/virtual".into(),
        revision: String::new(),
        sources: BTreeMap::from([("/virtual/methods.wi".into(), hash("source"))]),
        functions: Vec::new(),
        semantic: Default::default(),
    };
    for i in 0..n {
        for variant in 0..3 {
            let id = format!("f{i}-{variant}");
            let location = Location {
                display: None,
                path: "/virtual/methods.wi".into(),
                start: i * 10 + if variant == 0 { 0 } else { 2 },
                end: i * 10 + if variant == 0 { 1 } else { 4 },
            };
            snapshot.functions.push(Function {
                synthetic_kind: if variant == 2 {
                    crate::qualified_name::SyntheticKind::InterfaceDefault
                } else {
                    crate::qualified_name::SyntheticKind::Source
                },
                identity: None,
                source_name: None,
                body_id: None,
                body_location: None,
                rename_calls: vec![],
                rename_imports: vec![],
                id: id.clone(),
                module: location.path.clone(),
                name: id.clone(),
                locations: vec![location.clone()],
                synthetic: false,
                fingerprint: String::new(),
                body_fingerprint: String::new(),
                callees: vec![],
                runtime_effects: 0,
                unknown: false,
                unresolved: vec![],
            });
            if methods && variant == 1 {
                snapshot.semantic.symbols.push(symbols::Symbol {
                    origin: Default::default(),
                    identity: None,
                    id,
                    name: format!("method{i}"),
                    source_name: Some(format!("Owner{i}::method{i}")),
                    details: Default::default(),
                    kind: SymbolKind::Method,
                    location: Some(location),
                    ty: None,
                });
            }
        }
    }
    snapshot.revision = snapshot.digest().unwrap();
    DirectSession::new(snapshot).unwrap()
}
#[test]
fn mixed_method_projection_preserves_bytes_and_skips_ordinary_deduplication() {
    for n in [8, 32, 128, 1024] {
        let session = session(n, true);
        assert_eq!(session.source_methods.len(), 2 * n);
        // Every possible projected ID belongs to the mapped domain, so
        // unmapped function IDs cannot collide with projected methods.
        for &source in session.source_methods.values() {
            let id = &session.snapshot().semantic.symbols[source].id;
            assert_eq!(session.source_methods.get(id), Some(&source));
        }
        for ordinary_only in [false, true] {
            for reverse in [false, true] {
                let mut nodes: Vec<_> = session
                    .snapshot()
                    .functions
                    .iter()
                    .enumerate()
                    .filter(|(_, function)| {
                        !ordinary_only || !session.source_methods.contains_key(&function.id)
                    })
                    .map(|(i, function)| super::super::graph::ImpactNode {
                        interactions: None,
                        identity: function.identity.clone(),
                        id: function.id.clone(),
                        level: 3,
                        distance: n * 3 - i,
                        graph_distance: n * 3 - i,
                        effects: super::super::effect_states::Analysis::typed_unavailable(),
                        selector: None,
                        kind: None,
                        relation: None,
                    })
                    .collect();
                if reverse {
                    nodes.reverse();
                }
                let mut expected = nodes.clone();
                let expected_visits = original(&session, &mut expected);
                METHOD_NODE_DEDUPLICATIONS.set(0);
                let visits = session.project_method_nodes(&mut nodes);
                assert_eq!(visits, expected_visits);
                assert_eq!(
                    serde_json::to_vec(&nodes).unwrap(),
                    serde_json::to_vec(&expected).unwrap()
                );
                assert_eq!(
                    METHOD_NODE_DEDUPLICATIONS.get(),
                    if ordinary_only { 0 } else { 2 * n }
                );
                assert_eq!(nodes.len(), if ordinary_only { n } else { 2 * n });
            }
        }
    }
}
#[test]
fn impact_borrowed_sort_preserves_cached_key_order_and_ties() {
    for n in [8, 32, 128, 1024] {
        for lambdas in [false, true] {
            let mut session = session(1, true);
            let mut nodes = Vec::new();
            for i in 0..n {
                let id = format!("node-{i}");
                if lambdas && i % 3 == 0 {
                    session.lambda_symbols.insert(
                        id.clone(),
                        symbols::Symbol {
                            origin: Default::default(),
                            identity: None,
                            id: id.clone(),
                            name: id.clone(),
                            source_name: None,
                            details: Default::default(),
                            kind: SymbolKind::Function,
                            location: (i % 2 == 0).then(|| Location {
                                display: None,
                                path: format!("/virtual/{}.wi", i % 5),
                                start: i % 7,
                                end: i % 7 + 1,
                            }),
                            ty: None,
                        },
                    );
                }
                nodes.push(super::super::graph::ImpactNode {
                    interactions: None,
                    identity: None,
                    id,
                    level: 3,
                    distance: i % 5,
                    graph_distance: i % 5,
                    effects: vec![],
                    selector: (i % 4 != 0).then(|| format!("selector-{}", i % 3)),
                    kind: None,
                    relation: None,
                });
            }
            for reverse in [false, true] {
                let mut actual = nodes.clone();
                if reverse {
                    actual.reverse();
                }
                let mut expected = actual.clone();
                original_sort(&session, &mut expected);
                IMPACT_SORT_KEY_COPIES.set(0);
                session.sort_impact_nodes(&mut actual);
                assert_eq!(
                    serde_json::to_vec(&actual).unwrap(),
                    serde_json::to_vec(&expected).unwrap()
                );
                if !lambdas {
                    assert_eq!(IMPACT_SORT_KEY_COPIES.get(), 0);
                }
            }
        }
    }
}

#[test]
fn ordinary_impact_projection_retains_its_vector_without_deduplication() {
    for n in [8, 32, 128, 1024] {
        let session = session(n, false);
        assert!(session.source_methods.is_empty());
        let mut nodes: Vec<_> = session
            .snapshot()
            .functions
            .iter()
            .enumerate()
            .map(|(i, function)| super::super::graph::ImpactNode {
                interactions: None,
                identity: None,
                id: function.id.clone(),
                level: 3,
                distance: i % 5,
                graph_distance: i % 5,
                effects: vec![],
                selector: None,
                kind: None,
                relation: None,
            })
            .collect();
        let mut expected = nodes.clone();
        let expected_visits = original(&session, &mut expected);
        let allocation = nodes.as_ptr();
        METHOD_NODE_DEDUPLICATIONS.set(0);
        assert_eq!(session.project_method_nodes(&mut nodes), expected_visits);
        assert_eq!(nodes.as_ptr(), allocation);
        assert_eq!(METHOD_NODE_DEDUPLICATIONS.get(), 0);
        assert_eq!(
            serde_json::to_vec(&nodes).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
    }
}
