use super::*;
use crate::query_stats::{Counter, Session, count};

fn id(name: impl AsRef<str>) -> FunctionId {
    FunctionId::free(name)
}
fn all() -> RuntimeEffects {
    RuntimeEffects::ALL.union(RuntimeEffects::MAY_CHECKED_PANIC)
}
fn equation(owner: FunctionId, location: Option<usize>) -> EffectEquation<EffectWitness> {
    EffectEquation {
        seed: location.map_or_else(EffectSummary::default, |at| {
            EffectSummary::new(
                RuntimeEffects::MAY_ALLOCATE,
                Some(EffectWitness::Allocation {
                    owner,
                    source: (0, at, at + 1),
                }),
            )
        }),
        edges: vec![],
    }
}
fn body(inputs: &mut Inputs, owner: FunctionId, eq: EffectEquation<EffectWitness>) {
    inputs.equations.insert(owner, Arc::new(eq));
    inputs.own.insert(owner, owner);
    inputs.roots.insert(owner, owner);
}
fn install(queries: &EffectQueries, unit: UnitId, inputs: Inputs) {
    queries
        .contract_projection
        .borrow_mut()
        .insert(unit, Arc::new(inputs));
    queries.touch_contract_projection(unit);
}
fn oracle(queries: &EffectQueries) -> Arc<Facts> {
    let actual = queries.current_contract_effects();
    let cold = queries.cold_projection();
    assert_eq!(*actual, *cold.facts);
    let equations: BTreeMap<_, _> = cold
        .defined
        .iter()
        .chain(cold.incoming.keys())
        .filter_map(|&id| cold.solution.equation(id).map(|eq| (id, eq.clone())))
        .collect();
    let independent = crate::semantic::effects::EffectProblem::solve_equations_reachable(equations);
    for (&root, owners) in &cold.roots {
        for owner in owners {
            assert_eq!(
                actual.get(owner),
                Some(
                    &independent
                        .get(&root)
                        .cloned()
                        .unwrap_or_else(|| unknown().seed)
                )
            );
        }
    }
    assert!(Arc::ptr_eq(&actual, &queries.current_contract_effects()));
    actual
}

#[test]
fn retained_projection_reference_lifecycle_matches_cold() {
    let unit = UnitId::ENTRY;
    let provider = crate::module::ModuleId(1);
    let (owner, root, remote, caller) = (id("owner"), id("root"), id("remote"), id("caller"));
    for role in [Role::Own, Role::ExportedRoot] {
        for masked in [false, true] {
            let queries = EffectQueries::default();
            let mut input = Inputs::default();
            input
                .equations
                .insert(remote, Arc::new(equation(remote, None)));
            input.references.insert(
                remote,
                Reference::Callable {
                    unit: provider,
                    owner,
                    role,
                },
            );
            body(
                &mut input,
                caller,
                EffectEquation {
                    seed: EffectSummary::default(),
                    edges: vec![(
                        remote,
                        if masked {
                            all().difference(RuntimeEffects::MAY_ALLOCATE)
                        } else {
                            all()
                        },
                    )],
                },
            );
            install(&queries, unit, input);
            let first = oracle(&queries);
            assert!(first[&(unit, caller)].intersects(RuntimeEffects::MAY_IO));
            let mut before = first.clone();
            for step in 0..9 {
                let mut input = queries
                    .projection_unit(provider)
                    .unwrap_or_default()
                    .as_ref()
                    .clone();
                match step {
                    0 | 4 | 8 => {
                        body(&mut input, owner, equation(owner, Some(1)));
                        body(&mut input, root, equation(root, None));
                        input.roots.insert(owner, root);
                    }
                    1 => {
                        input
                            .equations
                            .insert(root, Arc::new(equation(root, Some(2))));
                    }
                    2 => {
                        input
                            .equations
                            .insert(owner, Arc::new(equation(owner, Some(10))));
                    }
                    3 => {
                        input.equations.remove(&root);
                    }
                    5 => {
                        input.roots.remove(&owner);
                        input.own.remove(&owner);
                    }
                    6 => {
                        input.roots.insert(owner, root);
                        input.own.insert(owner, owner);
                    }
                    7 => {
                        input.equations.remove(&owner);
                    }
                    _ => unreachable!(),
                }
                install(&queries, provider, input);
                let after = oracle(&queries);
                let changed: HashSet<_> = changed_keys(&before, &after).collect();
                assert_eq!(
                    changed.contains(&(unit, caller)),
                    before.get(&(unit, caller)) != after.get(&(unit, caller))
                );
                before = after;
            }
            // An immutable consumer baseline must survive several edits.
            assert!(first[&(unit, caller)].intersects(RuntimeEffects::MAY_IO));
            assert!(!before[&(unit, caller)].intersects(RuntimeEffects::MAY_IO));
            assert!(changed_keys(&first, &before).any(|key| key == (unit, caller)));
        }
    }
}

#[test]
fn retained_projection_unrelated_units_and_owners_do_not_increase_edit_work() {
    let owner = id("owner");
    let mut expected = None;
    for modules in [1, 8, 32] {
        for functions in [8, 32, 128] {
            let queries = EffectQueries::default();
            for n in 0..modules {
                let mut input = Inputs::default();
                body(&mut input, owner, equation(owner, None));
                for f in 0..functions {
                    let id = id(format!("noise{f}"));
                    body(&mut input, id, equation(id, None));
                }
                input.dispatch.insert(id("empty_metadata"), Arc::default());
                input.initialize_index();
                install(&queries, crate::module::ModuleId(n), input);
            }
            oracle(&queries);
            assert_eq!(
                queries.current_projection_state().defined.len(),
                modules as usize * (functions + 1)
            );
            let _stats = Session::start(true, false);
            let region = EffectQueries::default();
            let mut edited = Inputs::default();
            body(&mut edited, owner, equation(owner, Some(4)));
            // Missing and present-but-empty slot inventories are equivalent;
            // a region can materialize this entry without changing dispatch.
            edited.dispatch.insert(owner, Arc::default());
            install(&region, UnitId::ENTRY, edited);
            queries.replace_projection_owners(UnitId::ENTRY, &[(owner, owner)], &region);
            let facts = queries.current_contract_effects();
            assert!(facts[&(UnitId::ENTRY, owner)].intersects(RuntimeEffects::MAY_ALLOCATE));
            let work = [
                Counter::ProjectionInputs,
                Counter::ProjectionEquations,
                Counter::ProjectionRoots,
                Counter::ProjectionCleanup,
                Counter::ProjectionCold,
            ]
            .map(count);
            assert_eq!(work[4], 0, "ordinary edit rebuilt the projection");
            assert!(
                work[0] <= 4 && work[1] <= 2 && work[2] == 1 && work[3] <= 2,
                "{work:?}"
            );
            if let Some(expected) = expected {
                assert_eq!(work, expected);
            } else {
                expected = Some(work);
            }
            println!("modules={modules} functions={functions} projection_work={work:?}");
            oracle(&queries);
        }
    }
}

#[test]
fn retained_projection_terminal_cycles_and_rejection_keep_storage_bounded() {
    let owner = id("owner");
    let queries = EffectQueries::default();
    let mut initial = Inputs::default();
    body(&mut initial, owner, equation(owner, None));
    initial.initialize_index();
    install(&queries, UnitId::ENTRY, initial);
    let baseline = oracle(&queries);
    let mut retained = None;
    for n in 0..96 {
        let mut replacement = Inputs::default();
        let a = id(format!("terminal{n}a"));
        let b = id(format!("terminal{n}b"));
        body(
            &mut replacement,
            owner,
            EffectEquation {
                seed: EffectSummary::default(),
                edges: vec![(a, all())],
            },
        );
        replacement.equations.insert(
            a,
            Arc::new(EffectEquation {
                seed: EffectSummary::default(),
                edges: vec![(b, all())],
            }),
        );
        replacement.equations.insert(
            b,
            Arc::new(EffectEquation {
                seed: equation(owner, Some(n + 1)).seed,
                edges: vec![(a, all())],
            }),
        );
        let region = EffectQueries::default();
        install(&region, UnitId::ENTRY, replacement);
        queries.replace_projection_owners(UnitId::ENTRY, &[(owner, owner)], &region);
        let facts = oracle(&queries);
        let state = queries.current_projection_state();
        assert_eq!(state.inputs[&UnitId::ENTRY].equations.len(), 3);
        assert_eq!(state.defined.len(), 3);
        assert_eq!(state.solution.facts.len(), 3);
        assert_eq!(state.incoming.len(), 2);
        if n == 0 {
            retained = Some(Arc::clone(&facts));
        }
        // A disposable candidate must not mutate the accepted maps or facts.
        let mut rejected = state.inputs[&UnitId::ENTRY].as_ref().clone();
        rejected.retire(owner);
        let rejected = state
            .update(&[(UnitId::ENTRY, Arc::new(rejected))])
            .unwrap();
        assert!(rejected.facts.is_empty());
        assert!(rejected.solution.facts.is_empty());
        assert!(rejected.inputs[&UnitId::ENTRY].equations.is_empty());
        assert_eq!(state.defined.len(), 3);
        assert!(Arc::ptr_eq(&facts, &queries.current_contract_effects()));
    }
    assert!(baseline[&(UnitId::ENTRY, owner)].effects().is_empty());
    assert!(retained.unwrap()[&(UnitId::ENTRY, owner)].intersects(RuntimeEffects::MAY_ALLOCATE));
}

#[test]
fn retained_projection_structural_diff_skips_shared_subtrees() {
    #[derive(Clone)]
    struct Value(usize, std::rc::Rc<std::cell::Cell<usize>>);
    impl PartialEq for Value {
        fn eq(&self, other: &Self) -> bool {
            self.1.set(self.1.get() + 1);
            self.0 == other.0
        }
    }
    for size in [128, 4096, 65536] {
        let comparisons = std::rc::Rc::new(std::cell::Cell::new(0));
        let old: im::OrdMap<_, _> = (0..size)
            .map(|n| (n, Value(n, comparisons.clone())))
            .collect();
        let mut new = old.clone();
        new.insert(size / 2, Value(size, comparisons.clone()));
        comparisons.set(0);
        assert_eq!(changed_keys(&old, &new).collect::<Vec<_>>(), [size / 2]);
        assert!(
            comparisons.get() <= 64 * (size.ilog2() as usize + 1),
            "size={size} comparisons={}",
            comparisons.get()
        );
    }
}

#[test]
fn retained_projection_dispatch_fallback_and_missing_body_keep_unknown() {
    use crate::semantic::call_graph::CheckedDispatch;
    use crate::semantic::interface_instances::Selection;
    use crate::semantic::wait_summary::dispatch::Inventory;
    let queries = EffectQueries::default();
    let method = FunctionId::method(TypeId::local("Reader"), "step");
    let caller = id("caller");
    let leaf = id("leaf");
    queries.wait_declarations.borrow_mut().insert(
        UnitId::ENTRY,
        Arc::new(Inventory {
            interfaces: [(
                method,
                vec![(
                    leaf,
                    Selection {
                        keys: ["i64".into()].into(),
                        complete: true,
                    },
                )],
            )]
            .into(),
            ..Default::default()
        }),
    );
    let mut inputs = Inputs::default();
    body(&mut inputs, caller, equation(caller, None));
    body(&mut inputs, leaf, equation(leaf, None));
    for (key, body_present, expected_unknown, structural) in [
        ("i64", true, false, true),
        ("i64", false, true, false),
        ("i64", true, false, false),
        ("bool", true, true, true),
        ("i64", true, false, true),
    ] {
        if body_present {
            inputs
                .equations
                .insert(caller, Arc::new(equation(caller, None)));
        } else {
            inputs.equations.remove(&caller);
        }
        inputs.dispatch.insert(
            caller,
            Arc::new(
                [(
                    CheckedDispatch {
                        kind: DispatchKind::Interface {
                            method,
                            key: Some(key.into()),
                        },
                        spawned: false,
                    },
                    Span::dummy(),
                )]
                .into(),
            ),
        );
        let _stats = Session::start(true, false);
        install(&queries, UnitId::ENTRY, inputs.clone());
        let actual = queries.current_contract_effects();
        assert_eq!(
            actual[&(UnitId::ENTRY, caller)].effects(),
            if expected_unknown {
                all()
            } else {
                RuntimeEffects::NONE
            }
        );
        assert_eq!(count(Counter::ProjectionCold) != 0, structural);
        oracle(&queries);
    }
}

#[test]
fn retained_projection_releases_unobserved_history_and_preserves_consumers() {
    let queries = EffectQueries::default();
    let owner = id("owner");
    let mut inputs = Inputs::default();
    body(&mut inputs, owner, equation(owner, None));
    install(&queries, UnitId::ENTRY, inputs.clone());
    let first = oracle(&queries);
    body(&mut inputs, owner, equation(owner, Some(1)));
    install(&queries, UnitId::ENTRY, inputs.clone());
    let middle = oracle(&queries);
    let weak = Arc::downgrade(&middle);
    drop(middle);
    body(&mut inputs, owner, equation(owner, Some(4)));
    install(&queries, UnitId::ENTRY, inputs);
    let last = oracle(&queries);
    assert!(
        weak.upgrade().is_none(),
        "an internal journal retained an unobserved revision"
    );
    assert_eq!(
        changed_keys(&first, &last).collect::<Vec<_>>(),
        [(UnitId::ENTRY, owner)]
    );
    assert_eq!(
        first[&(UnitId::ENTRY, owner)].effects(),
        RuntimeEffects::NONE
    );
    assert_eq!(
        last[&(UnitId::ENTRY, owner)].witness(RuntimeEffects::MAY_ALLOCATE),
        equation(owner, Some(4))
            .seed
            .witness(RuntimeEffects::MAY_ALLOCATE)
    );
}
