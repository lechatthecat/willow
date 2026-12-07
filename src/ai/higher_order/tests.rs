use super::*;

fn location(start: usize) -> Location {
    Location {
        display: None,
        path: "main.wi".into(),
        start,
        end: start + 1,
    }
}
fn function(id: &str, callees: Vec<String>) -> Function {
    Function {
        id: id.into(),
        name: id.into(),
        module: "main".into(),
        source_name: None,
        identity: None,
        body_id: None,
        body_location: None,
        rename_calls: vec![],
        rename_imports: vec![],
        locations: vec![location(0)],
        synthetic: true,
        synthetic_kind: crate::qualified_name::SyntheticKind::Source,
        fingerprint: String::new(),
        body_fingerprint: String::new(),
        callees,
        runtime_effects: 0,
        unknown: false,
        unresolved: vec![],
    }
}
fn site(target: &str, start: usize, indirect: bool) -> semantic::EffectCall {
    semantic::EffectCall {
        target: target.into(),
        indirect: indirect.then(|| "f".into()),
        fallback: vec![],
        location: location(start),
        task_site: None,
    }
}

/// Independent dimensions: call sites, distinct function arguments and HOF
/// body size. Increasing all three must not copy/reanalyze body × callers.
#[test]
fn higher_order_residual_and_substitution_work_is_bounded() {
    for n in [8usize, 32, 128, 512] {
        for distinct in [false, true] {
            let mut s = Snapshot {
                edit_context: None,
                version: 1,
                compiler: String::new(),
                compatibility: String::new(),
                workspace: String::new(),
                revision: String::new(),
                sources: BTreeMap::from([("main.wi".into(), "x".repeat(n + 1))]),
                functions: vec![
                    function("hof", vec!["bucket".into()]),
                    function("bucket", vec![]),
                    function("main", vec!["hof".into()]),
                ],
                semantic: SemanticFacts::default(),
            };
            // Populated, shared candidates exercise removal of redundant direct
            // graph edges as well as the shared bucket edge.
            for i in 0..n {
                let candidate = format!("candidate{i}");
                s.functions[0].callees.push(candidate.clone());
                s.functions[1].callees.push(candidate.clone());
                s.functions.push(function(&candidate, vec![]));
            }
            let targets = if distinct { n } else { 1 };
            for i in 0..targets {
                s.functions.push(function(&format!("value{i}"), vec![]));
            }
            s.semantic.higher_order.insert(
                "hof".into(),
                Body {
                    unrepresented_indirect: false,
                    params: vec![0],
                    calls: (0..n)
                        .map(|i| Call {
                            forwarded: vec![],
                            location: location(i),
                            target: Value::Parameter(0),
                            args: vec![],
                        })
                        .collect(),
                },
            );
            s.semantic.effect_calls.insert(
                "hof".into(),
                (0..n).map(|i| site("bucket", i, true)).collect(),
            );
            s.semantic.higher_order.insert(
                "main".into(),
                Body {
                    unrepresented_indirect: false,
                    params: vec![],
                    calls: (0..n)
                        .map(|i| Call {
                            forwarded: vec![],
                            location: location(i),
                            target: Value::Known("hof".into()),
                            args: vec![Value::Known(format!("value{}", i % targets))],
                        })
                        .collect(),
                },
            );
            s.semantic.effect_calls.insert(
                "main".into(),
                (0..n).map(|i| site("hof", i, false)).collect(),
            );
            save_bases(&mut s);
            let (projected, work) = project_counted(&s);
            assert_eq!(work.residuals, 1);
            assert_eq!(work.contexts, targets);
            assert_eq!(work.substitutions, targets);
            assert_eq!(work.template_sites, n);
            assert_eq!(work.sites, 2 * n);
            assert_eq!(work.candidate_index_visits, n);
            assert_eq!(work.candidate_membership_checks, n);
            let residual = projected
                .functions
                .iter()
                .find(|f| f.id == "$hof-body:hof")
                .unwrap();
            assert!(residual.callees.is_empty());
            assert_eq!(projected.functions.len(), s.functions.len() + 1 + targets);
            println!("hof sites={n} body_calls={n} distinct={distinct} {work:?}");
        }
    }
}

#[test]
fn higher_order_recursive_templates_share_contexts() {
    for n in [8usize, 32, 128] {
        let mut s = Snapshot {
            edit_context: None,
            version: 1,
            compiler: String::new(),
            compatibility: String::new(),
            workspace: String::new(),
            revision: String::new(),
            sources: BTreeMap::from([("main.wi".into(), "x".repeat(n + 1))]),
            functions: vec![
                function("main", vec!["h0".into()]),
                function("value", vec![]),
                function("bucket", vec![]),
            ],
            semantic: SemanticFacts::default(),
        };
        for i in 0..n {
            let id = format!("h{i}");
            let next = format!("h{}", (i + 1) % n);
            s.functions
                .push(function(&id, vec![next.clone(), "bucket".into()]));
            s.semantic.higher_order.insert(
                id.clone(),
                Body {
                    unrepresented_indirect: false,
                    params: vec![0],
                    calls: vec![
                        Call {
                            forwarded: vec![],
                            location: location(0),
                            target: Value::Known(next.clone()),
                            args: vec![Value::Parameter(0)],
                        },
                        Call {
                            forwarded: vec![],
                            location: location(1),
                            target: Value::Parameter(0),
                            args: vec![],
                        },
                    ],
                },
            );
            s.semantic
                .effect_calls
                .insert(id, vec![site(&next, 0, false), site("bucket", 1, true)]);
        }
        // Every root is also a direct known call. The worklist must close the
        // cycle even beyond the ordinary recursion-stack depth.
        s.semantic.higher_order.insert(
            "main".into(),
            Body {
                unrepresented_indirect: false,
                params: vec![],
                calls: (0..n)
                    .map(|i| Call {
                        forwarded: vec![],
                        location: location(i),
                        target: Value::Known(format!("h{i}")),
                        args: vec![Value::Known("value".into())],
                    })
                    .collect(),
            },
        );
        s.semantic.effect_calls.insert(
            "main".into(),
            (0..n).map(|i| site(&format!("h{i}"), i, false)).collect(),
        );
        save_bases(&mut s);
        let (_, work) = project_counted(&s);
        assert_eq!(work.residuals, n);
        assert_eq!(work.contexts, n);
        assert_eq!(work.substitutions, 2 * n);
        println!("hof cycle={n} {work:?}");
    }
}

#[test]
fn higher_order_unrepresented_boundary_keeps_shared_bucket() {
    let mut s = Snapshot {
        edit_context: None,
        version: 1,
        compiler: String::new(),
        compatibility: String::new(),
        workspace: String::new(),
        revision: String::new(),
        sources: BTreeMap::from([("main.wi".into(), "xx".into())]),
        functions: vec![
            function("hof", vec!["bucket".into()]),
            function("bucket", vec![]),
            function("main", vec!["hof".into()]),
            function("value", vec![]),
        ],
        semantic: SemanticFacts::default(),
    };
    s.functions[1].unknown = true;
    s.functions[1].runtime_effects = RuntimeEffects::ALL.bits();
    s.semantic.higher_order.insert(
        "hof".into(),
        Body {
            params: vec![0],
            unrepresented_indirect: true,
            calls: vec![Call {
                forwarded: vec![],
                location: location(0),
                target: Value::Parameter(0),
                args: vec![],
            }],
        },
    );
    s.semantic
        .effect_calls
        .insert("hof".into(), vec![site("bucket", 0, true)]);
    s.semantic.higher_order.insert(
        "main".into(),
        Body {
            params: vec![],
            unrepresented_indirect: false,
            calls: vec![Call {
                forwarded: vec![],
                location: location(1),
                target: Value::Known("hof".into()),
                args: vec![Value::Known("value".into())],
            }],
        },
    );
    s.semantic
        .effect_calls
        .insert("main".into(), vec![site("hof", 1, false)]);
    save_bases(&mut s);
    let (projected, work) = project_counted(&s);
    assert_eq!(work.contexts, 0);
    assert!(projected.functions[2].unknown);
    assert_eq!(
        projected.functions[2].runtime_effects,
        RuntimeEffects::ALL.bits()
    );
}

#[test]
fn higher_order_replacement_indexes_populated_shared_buckets() {
    for n in [8usize, 32, 128, 512] {
        let candidates: Vec<_> = (0..n).map(|i| format!("candidate{i}")).collect();
        let mut edges = candidates.clone();
        edges.push("bucket".into());
        let mut p = Projector {
            snapshot: Snapshot {
                edit_context: None,
                version: 1,
                compiler: String::new(),
                compatibility: String::new(),
                workspace: String::new(),
                revision: String::new(),
                sources: BTreeMap::new(),
                functions: vec![
                    function("caller", edges),
                    function("bucket", candidates.clone()),
                ],
                semantic: SemanticFacts::default(),
            },
            originals: HashMap::from([("caller".into(), 0), ("bucket".into(), 1)]),
            templates: HashMap::new(),
            complete: HashMap::new(),
            memo: HashMap::new(),
            pending: vec![],
            work: Work::default(),
            candidate_buckets: HashMap::new(),
        };
        // N rewritten sites share N candidates. One retained direct invocation
        // must survive even if it is also a candidate of the removed bucket.
        let mut sites: Vec<_> = (0..n).map(|i| site("bucket", i, true)).collect();
        sites.push(site("candidate0", n, false));
        p.snapshot
            .semantic
            .effect_calls
            .insert("caller".into(), sites);
        p.index_candidates();
        let updates = (0..n)
            .map(|i| (("main.wi".into(), i, i + 1), ("context".into(), vec![])))
            .collect();
        p.replace_sites("caller", &updates);
        assert_eq!(p.snapshot.functions[0].callees, ["candidate0", "context"]);
        assert_eq!(p.work.candidate_index_visits, n);
        assert_eq!(p.work.candidate_membership_checks, n - 1);
        // Additional owners have only a shared bucket edge, as produced by
        // indirect inference. They must not each expand its N candidates.
        for owner in 0..n {
            let id = format!("owner{owner}");
            p.originals.insert(id.clone(), p.snapshot.functions.len());
            p.snapshot
                .functions
                .push(function(&id, vec!["bucket".into()]));
            p.snapshot
                .semantic
                .effect_calls
                .insert(id.clone(), vec![site("bucket", 0, true)]);
            p.replace_sites(&id, &updates);
            assert_eq!(p.snapshot.functions[p.originals[&id]].callees, ["context"]);
        }
        assert_eq!(p.work.candidate_index_visits, n);
        assert_eq!(p.work.candidate_membership_checks, n - 1);
        println!(
            "hof replacement sites={n} candidates={n} additional_owners={n} {:?}",
            p.work
        );
    }
}

#[test]
fn higher_order_callback_opaque_boundary_retains_argument_obligation() {
    let mut s = Snapshot {
        edit_context: None,
        version: 1,
        compiler: String::new(),
        compatibility: String::new(),
        workspace: String::new(),
        revision: String::new(),
        sources: BTreeMap::from([("main.wi".into(), "xx".into())]),
        functions: vec![
            function(
                "invoke",
                vec!["callback-bucket".into(), "argument-bucket".into()],
            ),
            function("callback-bucket", vec!["opaque".into()]),
            function("argument-bucket", vec![]),
            function("opaque", vec![]),
            function("value", vec![]),
            function("main", vec!["invoke".into()]),
        ],
        semantic: SemanticFacts::default(),
    };
    s.functions[2].unknown = true;
    s.functions[2].runtime_effects = RuntimeEffects::ALL.bits();
    s.semantic.higher_order.insert(
        "invoke".into(),
        Body {
            params: vec![0, 1],
            unrepresented_indirect: false,
            calls: vec![Call {
                location: location(0),
                target: Value::Parameter(0),
                args: vec![Value::Parameter(1)],
                forwarded: vec!["argument-bucket".into()],
            }],
        },
    );
    s.semantic
        .effect_calls
        .insert("invoke".into(), vec![site("callback-bucket", 0, true)]);
    s.semantic.higher_order.insert(
        "main".into(),
        Body {
            params: vec![],
            unrepresented_indirect: false,
            calls: vec![Call {
                location: location(1),
                target: Value::Known("invoke".into()),
                args: vec![Value::Known("opaque".into()), Value::Known("value".into())],
                forwarded: vec![],
            }],
        },
    );
    s.semantic
        .effect_calls
        .insert("main".into(), vec![site("invoke", 1, false)]);
    save_bases(&mut s);
    let (projected, work) = project_counted(&s);
    assert_eq!(work.contexts, 1);
    assert!(projected.functions[5].unknown);
    assert_eq!(
        projected.functions[5].runtime_effects,
        RuntimeEffects::ALL.bits()
    );
}
