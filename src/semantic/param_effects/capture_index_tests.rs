use super::*;

#[test]
fn evaluated_edges_keep_direct_masks_after_virtual_aggregation() {
    let target = FunctionId::free("target");
    for reverse in [false, true] {
        for direct_spawned in [false, true] {
            for virtual_spawned in [false, true] {
                for cert in [Cert::Bound, Cert::Proven] {
                    let mut edges = [
                        Edge {
                            mask: None,
                            direct: Some(direct_spawned),
                            cert,
                            span: Span::new(2, 3, 1, 2),
                            spawned: direct_spawned,
                            via: None,
                        },
                        Edge {
                            mask: None,
                            direct: None,
                            cert: Cert::Proven,
                            span: Span::new(0, 1, 1, 0),
                            spawned: virtual_spawned,
                            via: None,
                        },
                    ];
                    if reverse {
                        edges.reverse();
                    }
                    let mut effects = Effects::default();
                    for edge in edges {
                        effects.insert_edge(target, edge);
                    }
                    assert_eq!(effects.edges[&target].direct, Some(direct_spawned));
                    assert_eq!(
                        effects.edges[&target].spawned,
                        direct_spawned && virtual_spawned
                    );
                }
            }
        }
    }
}

#[test]
fn callback_path_evidence_tracks_selected_occurrences_without_guessing() {
    let caller = FunctionId::free("caller");
    let target = FunctionId::free("callback");
    let helper = FunctionId::free("apply");
    let other = FunctionId::free("other");
    for count in [1, 8, 32, 128] {
        for reverse in [false, true] {
            for alternative in [None, Some(helper), Some(other)] {
                let mut graphs = Graphs::default();
                let mut spans: Vec<_> = (0..count).map(|i| Span::new(i, i + 1, 1, i + 1)).collect();
                if reverse {
                    spans.reverse();
                }
                for span in spans {
                    graphs.callback_path(caller, target, span, Some(helper));
                    graphs.callback_path(caller, target, span, alternative);
                    assert_eq!(
                        graphs.callback_paths[&(caller, target, span)],
                        if alternative == Some(helper) {
                            Some(helper)
                        } else {
                            None
                        }
                    );
                    // A later observation cannot make ambiguous evidence unique again.
                    graphs.callback_path(caller, target, span, Some(helper));
                    assert_eq!(
                        graphs.callback_paths[&(caller, target, span)],
                        if alternative == Some(helper) {
                            Some(helper)
                        } else {
                            None
                        }
                    );
                    let mut effects = Effects::default();
                    effects.insert_edge(
                        target,
                        Edge {
                            mask: None,
                            direct: Some(false),
                            cert: Cert::Bound,
                            span,
                            spawned: false,
                            via: Some(other),
                        },
                    );
                    effects.insert_edge(
                        target,
                        Edge {
                            mask: None,
                            direct: Some(false),
                            cert: Cert::Proven,
                            span,
                            spawned: true,
                            via: Some(helper),
                        },
                    );
                    let selected = effects.edges[&target];
                    assert_eq!(selected.cert, Cert::Proven);
                    assert_eq!(selected.via, Some(helper));
                    assert!(!selected.spawned);
                }
                assert_eq!(graphs.callback_paths.len(), count);
            }
        }
    }
}

#[test]
fn cloned_lambda_origins_preserve_owner_identity_and_linear_capture() {
    let tokens = crate::lexer::Lexer::new(
        "fn template() { let f = |x: i64| { let g = |y: i64| x + y; return g(x); }; }",
    )
    .tokenize()
    .unwrap();
    let (template, errors) = crate::parser::Parser::new(tokens).parse();
    assert!(errors.is_empty(), "{errors:?}");
    let Item::Function(function) = &template.items[0] else {
        panic!()
    };
    let spans: Vec<_> = AstWalk::new(AstEvent::Block(&function.body))
        .filter_map(|event| match event {
            AstEvent::Lambda(lambda) => Some(lambda.span),
            _ => None,
        })
        .collect();
    assert_eq!(spans.len(), 2);
    for count in [1, 8, 32] {
        for reverse in [false, true] {
            let mut program = template.clone();
            program.items.clear();
            let mut origins = HashMap::new();
            let mut expected = HashSet::new();
            for i in 0..count {
                let mut copy = function.clone();
                copy.name = format!("instance_{i}");
                let owner = FunctionId::free_from_source_name(&copy.name);
                let outer = FunctionId::lambda(BodyId::fresh());
                let inner = FunctionId::lambda(BodyId::fresh());
                origins.insert((Some(owner), spans[0]), Some(outer));
                origins.insert((Some(outer), spans[1]), Some(inner));
                expected.extend([owner, outer, inner]);
                program.items.push(Item::Function(copy));
            }
            if reverse {
                program.items.reverse();
            }
            let calls = IdMap::default();
            let types = IdMap::default();
            let hierarchy = ClassHierarchy::default();
            let inputs = Inputs {
                program: &program,
                calls: &calls,
                types: &types,
                origins,
                super_calls: HashMap::new(),
                memberwise: HashMap::new(),
                indirect: HashSet::new(),
                local_target: &|id| id,
                hierarchy: &hierarchy,
                foreign: &|_| None,
                generic_unions: HashSet::new(),
                partial: None,
                instance: &|_, _| None,
            };
            let bodies = capture(&inputs, &CallGraph::default(), &[]);
            assert_eq!(bodies.len(), count * 3);
            assert_eq!(
                bodies.iter().map(|body| body.id).collect::<HashSet<_>>(),
                expected
            );
            assert_eq!(
                bodies.iter().map(|body| body.scope.len()).sum::<usize>(),
                count * 6
            );
        }
    }
}

#[test]
fn relocated_body_comparison_preserves_callback_classification() {
    let owner = FunctionId::free("owner");
    let before = Span::new(0, 1, 2, 0);
    let after = Span::new(0, 11, 12, 0);
    let body = Body {
        declared_interactions: None,
        id: owner,
        scope: vec![owner],
        returns: vec![],
        sites: vec![Site {
            interaction_bound: false,
            projection_virtual: false,
            span: before,
            callee: Callee::Opaque { method: None },
            args: vec![Operand::Hole((owner, 0))],
            arg_spans: vec![before],
            spawned: false,
        }],
    };
    let mut moved = body.clone();
    moved.sites[0].span = after;
    moved.sites[0].arg_spans[0] = after;
    assert!(body.same_evaluation(&moved, &HashSet::from([before]), &HashSet::from([after])));
    assert!(!body.same_evaluation(&moved, &HashSet::from([before]), &HashSet::new()));
    moved.sites[0].projection_virtual = true;
    assert!(!body.same_evaluation(&moved, &HashSet::from([before]), &HashSet::from([after])));
    moved.sites[0].projection_virtual = false;
    moved.sites[0].spawned = true;
    assert!(!body.same_evaluation(&moved, &HashSet::from([before]), &HashSet::from([after])));
}

#[test]
fn evaluation_cache_accounting_tracks_inputs_and_dependency_indexes() {
    let a = FunctionId::free("reader");
    let b = FunctionId::free("dependency");
    let mut cache = EvaluationCache {
        bodies: Vec::new(),
        foreign: HashMap::new(),
        indirect: HashSet::new(),
        summaries: im::Vector::new(),
        stages: owner_stages::summaries::Store::default(),
        captures: im::OrdMap::new(),
        reads: BodyReads::default(),
    };
    assert_eq!(cache.retained_entries(), 0);
    cache.reads.replace(a, [b].into_iter().collect());
    assert_eq!(cache.retained_entries(), 4, "two rows and two edges");
    cache.reads.replace(a, im::OrdSet::new());
    assert_eq!(cache.retained_entries(), 0);
    let fields = Arc::new(vec![("callback".into(), Operand::Known(b))]);
    cache.bodies.push(Body {
        declared_interactions: None,
        id: a,
        scope: vec![a],
        sites: Vec::new(),
        returns: vec![Operand::Fields(Arc::clone(&fields))],
    });
    assert_eq!(cache.retained_entries(), 5);
    cache.bodies[0].returns.push(Operand::Fields(fields));
    assert_eq!(
        cache.retained_entries(),
        6,
        "shared fields are visited once"
    );
    let mut capture = CaptureIndex::default();
    capture.slot((b, 0));
    cache.captures.insert(a, Arc::new(capture));
    assert_eq!(cache.retained_entries(), 9, "capture row, slot and hole");
}

#[test]
fn body_read_replacement_removes_stale_edges_and_preserves_snapshot() {
    let a = FunctionId::free("reader");
    let b = FunctionId::free("old_dependency");
    let c = FunctionId::free("new_dependency");
    let mut accepted = BodyReads::default();
    accepted.replace(a, [b].into_iter().collect());
    let mut candidate = accepted.clone();
    candidate.replace(a, [c].into_iter().collect());
    assert!(accepted.readers[&b].contains(&a));
    assert!(!accepted.readers.contains_key(&c));
    assert!(!candidate.readers.contains_key(&b));
    assert!(candidate.readers[&c].contains(&a));
    candidate.replace(a, im::OrdSet::new());
    assert!(candidate.dependencies.is_empty());
    assert!(candidate.readers.is_empty());
}

#[test]
fn capture_slots_release_history_without_renumbering_live_bindings() {
    let owner = FunctionId::free("capture_owner");
    let mut index = CaptureIndex::default();
    for i in 0..512 {
        assert_eq!(index.slot((owner, i)), i);
    }
    let accepted = index.clone();
    let live = BTreeSet::from([(owner, 511)]);
    index.retain(&live);
    assert_eq!(index.holes.len(), 1);
    assert_eq!(index.slot((owner, 511)), 511);
    for i in 512..1024 {
        assert_eq!(index.slot((owner, i)), 0);
        assert_eq!(index.holes.len(), 2);
        index.retain(&live);
    }
    assert_eq!(index.holes.len(), 1);
    assert_eq!(accepted.holes.len(), 512);
    assert_eq!(index.slot((owner, 511)), 511);
}

#[test]
fn capture_slots_keep_identity_when_earlier_holes_arrive() {
    let owner = FunctionId::free("capture_owner");
    let mut index = CaptureIndex::default();
    assert_eq!(index.slot((owner, 2)), 0);
    assert_eq!(index.slot((owner, 0)), 1);
    assert_eq!(index.slot((owner, 1)), 2);
    assert_eq!(index.slot((owner, 2)), 0);
    assert_eq!(
        index.holes,
        BTreeMap::from([(0, (owner, 2)), (1, (owner, 0)), (2, (owner, 1))])
    );
}
