use super::*;

fn session(n: usize) -> QuerySession {
    let location = |i: usize| Location {
        display: None,
        path: if i.is_multiple_of(2) {
            "refs-b.wi"
        } else {
            "refs-a.wi"
        }
        .into(),
        start: i * 10,
        end: i * 10 + 2,
    };
    let function = |id: &str, synthetic: bool, callees: Vec<String>| Function {
        synthetic_kind: Default::default(),
        identity: None,
        source_name: None,
        body_id: None,
        body_location: None,
        rename_calls: vec![],
        rename_imports: vec![],
        id: id.into(),
        module: "refs".into(),
        name: id.into(),
        locations: vec![],
        synthetic,
        fingerprint: String::new(),
        body_fingerprint: String::new(),
        callees,
        runtime_effects: 0,
        unknown: false,
        unresolved: vec![],
    };
    let ty = Type::Fn(vec![], Box::new(Type::Void), None);
    let mut facts = SemanticFacts::default();
    for (id, kind) in [
        ("root", "function"),
        ("binding", "binding"),
        ("constant", "const"),
    ] {
        facts.symbols.push(symbols::Symbol {
            origin: Default::default(),
            identity: None,
            id: id.into(),
            name: id.into(),
            source_name: Some(id.into()),
            details: Default::default(),
            kind: kind.into(),
            location: None,
            ty: Some(ty.clone()),
        });
    }
    facts.flows.push(Flow {
        function: "caller".into(),
        nodes: vec![FlowNode {
            location: location(0),
            successors: vec![],
            loop_header: false,
        }],
        entry: 0,
        complete: true,
    });
    for i in (0..n).rev() {
        let loc = location(i);
        let expression = |target: &str| Expression {
            function: "caller".into(),
            location: loc.clone(),
            ty: (i % 2 == 0).then(|| ty.clone()),
            target: Some(target.into()),
            operation: (i % 3 != 0).then(|| Operation::Call(target.into())),
            fingerprint: format!("expression-{i}-{target}"),
            flow: 0,
            node: 0,
            occurrences: vec![0],
        };
        if i % 4 == 0 {
            facts.expressions.push(expression("root"));
            facts.expressions.push(expression("dispatch"));
        } else if i % 4 != 2 {
            facts.expressions.push(expression("dispatch"));
        }
        if i % 4 >= 2 {
            facts.references.push(symbols::Reference {
                identity: None,
                target: "root".into(),
                location: loc.clone(),
                role: if i % 2 == 0 { "import" } else { "call" }.into(),
                ty: Some(ty.clone()),
            });
        }
        // A declaration query deliberately preserves duplicate token facts.
        for _ in 0..2 {
            facts.references.push(symbols::Reference {
                identity: None,
                target: "constant".into(),
                location: loc.clone(),
                role: "value".into(),
                ty: None,
            });
        }
    }
    facts.references.push(symbols::Reference {
        identity: None,
        target: "binding".into(),
        location: location(n),
        role: "call".into(),
        ty: None,
    });
    let mut snapshot = Snapshot {
        edit_context: None,
        version: 1,
        compiler: storage::compiler_stamp(),
        compatibility: String::new(),
        workspace: ".".into(),
        revision: String::new(),
        sources: BTreeMap::from([
            ("refs-a.wi".into(), String::new()),
            ("refs-b.wi".into(), String::new()),
        ]),
        functions: vec![
            function("root", false, vec![]),
            function("dispatch", true, vec!["root".into()]),
            function("caller", false, vec!["dispatch".into()]),
        ],
        semantic: facts,
    };
    snapshot.revision = snapshot.digest().unwrap();
    QuerySession::new(snapshot).unwrap()
}

#[test]
fn capped_references_match_full_merge_and_bound_record_materialization() {
    for n in [8, 128, 1024] {
        let mut session = session(n);
        for target in ["root", "constant", "missing", "binding"] {
            for limit in [0, 1, 50, n * 2] {
                let mut expected = session.function_references(target);
                let QueryData::References { references, .. } = &mut expected.data else {
                    unreachable!()
                };
                let total = references.len();
                references.truncate(limit);
                REFERENCE_RECORDS_MATERIALIZED.set(0);
                let (actual, actual_total) = session.references_query(target, Some(limit));
                let materialized = REFERENCE_RECORDS_MATERIALIZED.get();
                assert_eq!(actual_total, total);
                assert_eq!(
                    serde_json::to_vec(&actual).unwrap(),
                    serde_json::to_vec(&expected).unwrap(),
                    "n={n} target={target} limit={limit}"
                );
                assert!(
                    materialized <= 2 * total.min(limit),
                    "n={n} target={target} limit={limit} records={materialized}"
                );
                if target == "root" {
                    assert_eq!(total, n);
                    let QueryData::References {
                        unresolved_candidates,
                        coverage,
                        ..
                    } = &actual.data
                    else {
                        unreachable!()
                    };
                    assert_eq!(unresolved_candidates.as_ref().unwrap().len(), 1);
                    assert!(
                        coverage
                            .as_ref()
                            .unwrap()
                            .contains("possible virtual dispatch")
                    );
                }
            }
            let (all, total) = session.references_query(target, None);
            assert_eq!(
                serde_json::to_vec(&all).unwrap(),
                serde_json::to_vec(&session.function_references(target)).unwrap()
            );
            let QueryData::References { references, .. } = all.data else {
                unreachable!()
            };
            assert_eq!(total, references.len());
        }
    }
}
