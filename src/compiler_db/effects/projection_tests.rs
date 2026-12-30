use super::*;
use crate::semantic::call_graph::CheckedDispatch;
use crate::semantic::wait_summary::dispatch::{Class, Inventory};

fn id(name: impl AsRef<str>) -> FunctionId {
    FunctionId::free(name)
}
fn pure() -> Arc<EffectEquation<EffectWitness>> {
    Arc::new(EffectEquation {
        seed: EffectSummary::default(),
        edges: vec![],
    })
}
fn body(inputs: &mut Inputs, owner: FunctionId, equation: EffectEquation<EffectWitness>) {
    inputs.equations.insert(owner, Arc::new(equation));
    inputs.roots.insert(owner, owner);
}
fn seed(owner: FunctionId, bit: RuntimeEffects, concrete: bool) -> EffectEquation<EffectWitness> {
    EffectEquation {
        seed: EffectSummary::new(
            bit,
            concrete.then_some(EffectWitness::Allocation {
                owner,
                source: (0, 1, 2),
            }),
        ),
        edges: vec![],
    }
}
fn all() -> RuntimeEffects {
    RuntimeEffects::ALL.union(RuntimeEffects::MAY_CHECKED_PANIC)
}

#[test]
fn projection_own_and_exported_roots_keep_masks_and_unknown_controls() {
    let unit = UnitId::ENTRY;
    let producer = crate::module::ModuleId(1);
    let callable = id("apply");
    let root = id("closed");
    let caller = id("caller");
    let remote = id("remote");
    for role in [Role::Own, Role::ExportedRoot] {
        for mask in [all(), all().difference(RuntimeEffects::MAY_SUSPEND)] {
            for missing in [false, true] {
                let queries = EffectQueries::default();
                let mut provider = Inputs::default();
                body(
                    &mut provider,
                    callable,
                    seed(callable, RuntimeEffects::MAY_ALLOCATE, true),
                );
                body(
                    &mut provider,
                    root,
                    seed(root, RuntimeEffects::MAY_SUSPEND, true),
                );
                provider.roots.insert(callable, root);
                if !missing {
                    provider.own.insert(callable, callable);
                }
                if missing && role == Role::ExportedRoot {
                    provider.roots.remove(&callable);
                }
                let mut local = Inputs::default();
                local.equations.insert(remote, pure());
                local.references.insert(
                    remote,
                    Reference::Callable {
                        unit: producer,
                        owner: callable,
                        role,
                    },
                );
                body(
                    &mut local,
                    caller,
                    EffectEquation {
                        seed: EffectSummary::default(),
                        edges: vec![(remote, mask)],
                    },
                );
                queries
                    .contract_projection
                    .borrow_mut()
                    .extend([(unit, Arc::new(local)), (producer, Arc::new(provider))]);
                queries.invalidate_contract_projection();
                let facts = queries.current_contract_effects();
                let summary = &facts[&(unit, caller)];
                if missing {
                    assert_eq!(summary.effects(), all().intersection(mask));
                    assert!(summary.witness(RuntimeEffects::MAY_ALLOCATE).is_none());
                } else {
                    let expected = if role == Role::Own {
                        RuntimeEffects::MAY_ALLOCATE
                    } else {
                        RuntimeEffects::MAY_SUSPEND
                    }
                    .intersection(mask);
                    assert_eq!(summary.effects(), expected);
                }
            }
        }
    }
}

#[test]
fn projection_refinement_preserves_original_certainty_and_unrelated_unknown() {
    for bit in
        crate::semantic::effects::witnessed_effects().filter(|bit| bit.bits() & Judged::BITS != 0)
    {
        for original_kind in 0..3 {
            for mode in 0..4 {
                let original = match original_kind {
                    0 => Judged {
                        proven: bit.bits(),
                        ..Default::default()
                    },
                    1 => Judged {
                        bound: bit.bits(),
                        ..Default::default()
                    },
                    _ => Judged {
                        unknown: bit.bits(),
                        ..Default::default()
                    },
                };
                let projected = match mode {
                    0 => EffectSummary::default(),
                    1 => seed(id("leaf"), bit, false).seed,
                    2 => seed(id("leaf"), bit, true).seed,
                    _ => EffectSummary::new(bit, Some(EffectWitness::External(id("missing")))),
                };
                let result = refine(original, &projected);
                assert_eq!(result.proven, original.proven);
                if original_kind != 2 {
                    assert_eq!(result, original);
                } else if mode == 0 {
                    assert_eq!(result, Judged::default());
                } else if mode == 2 {
                    assert_eq!(result.bound, bit.bits());
                    assert_eq!(result.unknown, 0);
                } else {
                    assert_eq!(result, original);
                }
            }
        }
    }
}

#[test]
fn projection_partial_replacements_never_reuse_retired_or_shared_synthetic_evidence() {
    let a = id("a");
    let b = id("b");
    let shared =
        FunctionId::synthetic_free("shared", crate::qualified_name::SyntheticKind::Judgment);
    let mut initial = Inputs::default();
    initial.equations.insert(shared, pure());
    for owner in [a, b] {
        body(
            &mut initial,
            owner,
            EffectEquation {
                seed: EffectSummary::default(),
                edges: vec![(shared, all())],
            },
        );
    }
    for owner in [a, b] {
        let queries = EffectQueries::default();
        let mut current = initial.clone();
        for mode in 0..5 {
            let mut replacement = Inputs::default();
            body(
                &mut replacement,
                owner,
                seed(owner, RuntimeEffects::MAY_ALLOCATE, mode == 1),
            );
            replacement.equations.insert(shared, pure());
            replacement.roots.insert(owner, shared);
            match mode {
                0 => {}
                1 | 3 => current.replace_owners(&[(owner, owner)], Some(&replacement)),
                2 => current.replace_owners(&[(owner, owner)], None),
                _ => current = initial.clone(),
            }
            queries
                .contract_projection
                .borrow_mut()
                .insert(UnitId::ENTRY, Arc::new(current.clone()));
            queries.invalidate_contract_projection();
            let facts = queries.current_contract_effects();
            let other = if owner == a { b } else { a };
            assert_eq!(facts[&(UnitId::ENTRY, other)].effects(), all());
            assert!(
                facts[&(UnitId::ENTRY, other)]
                    .witness(RuntimeEffects::MAY_ALLOCATE)
                    .is_none()
            );
            if mode == 2 {
                assert!(!facts.contains_key(&(UnitId::ENTRY, owner)));
            } else {
                assert_eq!(facts[&(UnitId::ENTRY, owner)].effects(), all());
            }
        }
    }
}

#[test]
fn projection_sparse_dispatch_depth_and_fanout_keep_linear_solver_work() {
    for depth in [1, 8, 32, 128] {
        for fanout in [1, 8, 32, 128] {
            let queries = EffectQueries::default();
            let mut inputs = Inputs::default();
            let mut inventory = Inventory::default();
            let receiver = TypeId::local("Base");
            let method = FunctionId::method(receiver, "step");
            inventory.classes.insert(
                receiver,
                Class {
                    name: receiver,
                    base: None,
                    methods: [method].into(),
                },
            );
            body(
                &mut inputs,
                method,
                seed(method, RuntimeEffects::NONE, false),
            );
            let mut base = receiver;
            for n in 0..depth + fanout {
                let class = TypeId::local(format!("C{n}"));
                let method = FunctionId::method(class, "step");
                inventory.classes.insert(
                    class,
                    Class {
                        name: class,
                        base: Some(if n < depth { base } else { receiver }),
                        methods: [method].into(),
                    },
                );
                body(
                    &mut inputs,
                    method,
                    seed(method, RuntimeEffects::MAY_ALLOCATE, true),
                );
                base = class;
            }
            let caller = id("invoke");
            body(
                &mut inputs,
                caller,
                seed(caller, RuntimeEffects::NONE, false),
            );
            inputs.dispatch.insert(
                caller,
                Arc::new(
                    [(
                        CheckedDispatch {
                            kind: DispatchKind::Class {
                                receiver,
                                method: "step".into(),
                                open: true,
                            },
                            spawned: false,
                        },
                        Span::dummy(),
                    )]
                    .into(),
                ),
            );
            queries
                .wait_declarations
                .borrow_mut()
                .insert(UnitId::ENTRY, Arc::new(inventory));
            queries
                .contract_projection
                .borrow_mut()
                .insert(UnitId::ENTRY, Arc::new(inputs));
            crate::semantic::effects::REACHABLE_EDGE_VISITS.with(|v| v.set(0));
            queries.invalidate_contract_projection();
            let facts = queries.current_contract_effects();
            let visits = crate::semantic::effects::REACHABLE_EDGE_VISITS.with(|v| v.get());
            assert_eq!(
                facts[&(UnitId::ENTRY, caller)].effects(),
                RuntimeEffects::MAY_ALLOCATE
            );
            assert!(
                visits <= 8 * (depth + fanout + 2),
                "depth={depth} fanout={fanout} visits={visits}"
            );
            println!("projection depth={depth} fanout={fanout} visits={visits}");
        }
    }
}

#[test]
fn projection_keeps_unrelated_unknowns_and_requires_complete_dispatch_inputs() {
    let receiver = TypeId::local("Base");
    let method = FunctionId::method(receiver, "step");
    let caller = id("invoke");
    for missing in 0..3 {
        for unrelated in [RuntimeEffects::NONE, RuntimeEffects::MAY_IO, all()] {
            let queries = EffectQueries::default();
            let mut inputs = Inputs::default();
            if missing != 2 {
                body(
                    &mut inputs,
                    method,
                    seed(method, RuntimeEffects::NONE, false),
                );
            }
            body(&mut inputs, caller, seed(caller, unrelated, false));
            inputs.dispatch.insert(
                caller,
                Arc::new(
                    [(
                        CheckedDispatch {
                            kind: DispatchKind::Class {
                                receiver,
                                method: "step".into(),
                                open: true,
                            },
                            spawned: false,
                        },
                        Span::dummy(),
                    )]
                    .into(),
                ),
            );
            if missing != 1 {
                queries.wait_declarations.borrow_mut().insert(
                    UnitId::ENTRY,
                    Arc::new(Inventory {
                        classes: [(
                            receiver,
                            Class {
                                name: receiver,
                                base: None,
                                methods: [method].into(),
                            },
                        )]
                        .into(),
                        ..Default::default()
                    }),
                );
            }
            queries
                .contract_projection
                .borrow_mut()
                .insert(UnitId::ENTRY, Arc::new(inputs));
            let facts = queries.current_contract_effects();
            let summary = &facts[&(UnitId::ENTRY, caller)];
            assert_eq!(
                summary.effects(),
                if missing == 0 { unrelated } else { all() }
            );
            assert!(summary.witness(RuntimeEffects::MAY_IO).is_none());
        }
    }
}

#[test]
fn projection_keyed_interfaces_share_wildcards_without_unrelated_targets() {
    use crate::semantic::interface_instances::Selection;
    let method = FunctionId::method(TypeId::local("Reader"), "step");
    let caller = id("invoke");
    let selected = id("selected");
    let noise = id("noise");
    for wildcard in [false, true] {
        for reverse in [false, true] {
            for key in ["i64", "bool", "absent"] {
                let queries = EffectQueries::default();
                let mut inputs = Inputs::default();
                body(
                    &mut inputs,
                    selected,
                    seed(selected, RuntimeEffects::MAY_ALLOCATE, true),
                );
                body(
                    &mut inputs,
                    noise,
                    seed(noise, RuntimeEffects::MAY_SUSPEND, true),
                );
                body(
                    &mut inputs,
                    caller,
                    seed(caller, RuntimeEffects::NONE, false),
                );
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
                let mut targets = vec![
                    (
                        selected,
                        Selection {
                            keys: ["i64".into()].into(),
                            complete: true,
                        },
                    ),
                    (
                        noise,
                        Selection {
                            keys: ["bool".into()].into(),
                            complete: true,
                        },
                    ),
                ];
                if wildcard {
                    targets.push((selected, Selection::default()));
                }
                if reverse {
                    targets.reverse();
                }
                queries.wait_declarations.borrow_mut().insert(
                    UnitId::ENTRY,
                    Arc::new(Inventory {
                        interfaces: [(method, targets)].into(),
                        ..Default::default()
                    }),
                );
                queries
                    .contract_projection
                    .borrow_mut()
                    .insert(UnitId::ENTRY, Arc::new(inputs));
                let facts = queries.current_contract_effects();
                let expected = match key {
                    "i64" => RuntimeEffects::MAY_ALLOCATE,
                    "bool" => {
                        if wildcard {
                            RuntimeEffects::MAY_ALLOCATE.union(RuntimeEffects::MAY_SUSPEND)
                        } else {
                            RuntimeEffects::MAY_SUSPEND
                        }
                    }
                    _ => {
                        if wildcard {
                            RuntimeEffects::MAY_ALLOCATE
                        } else {
                            all()
                        }
                    }
                };
                assert_eq!(
                    facts[&(UnitId::ENTRY, caller)].effects(),
                    expected,
                    "{wildcard}/{reverse}/{key}"
                );
                assert!(Arc::ptr_eq(&facts, &queries.current_contract_effects()));
            }
        }
    }
}

#[test]
fn projection_retained_terminal_storage_is_bounded_after_retargeting() {
    let owner = id("owner");
    let mut current = Inputs::default();
    for n in 0..128 {
        let target = id(format!("external{n}"));
        let mut next = Inputs::default();
        body(
            &mut next,
            owner,
            EffectEquation {
                seed: EffectSummary::default(),
                edges: vec![(target, all())],
            },
        );
        next.equations.insert(target, pure());
        next.references.insert(target, Reference::Opaque);
        current.replace_owners(&[(owner, owner)], Some(&next));
        current.compact();
        assert_eq!(current.equations.len(), 2);
        assert_eq!(current.references.len(), 1);
        assert!(current.references.contains_key(&target));
    }
}
