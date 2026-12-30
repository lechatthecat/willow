use super::*;
use crate::diagnostics::Span;

fn call(target: FunctionId, kind: Option<DispatchKind>, spawned: bool, offset: usize) -> CallSites {
    let mut sites = CallSites::default();
    sites.classify_call(
        &[target],
        kind,
        crate::parser::ast::ExprId::fresh(),
        Span::new(offset, offset + 1, 1, offset),
        spawned,
    );
    sites.record_target(target, spawned);
    sites
}

#[test]
fn projection_keeps_direct_and_virtual_masks_in_every_merge_order() {
    let target = FunctionId::method(TypeId::local("Base"), "f");
    let kind = DispatchKind::Class {
        receiver: TypeId::local("Base"),
        method: "f".into(),
        open: true,
    };
    for reverse in [false, true] {
        for direct_spawned in [false, true] {
            for virtual_spawned in [false, true] {
                for unknown in 0..3 {
                    let direct = call(target, None, direct_spawned, 4);
                    let mut virtual_call = call(target, Some(kind.clone()), virtual_spawned, 8);
                    if unknown > 0 {
                        virtual_call.has_unknown = true;
                        virtual_call
                            .projection
                            .as_mut()
                            .unwrap()
                            .boundary_unknown_only = true;
                    }
                    let mut merged = CallSites::default();
                    let mut calls = vec![direct, virtual_call];
                    if unknown == 2 {
                        calls.push(CallSites {
                            has_unknown: true,
                            ..Default::default()
                        });
                    }
                    if reverse {
                        calls.reverse();
                    }
                    for sites in calls {
                        merged.merge(sites);
                    }
                    assert_eq!(merged.targets, BTreeSet::from([target]));
                    assert_eq!(
                        merged.spawned_only.contains(&target),
                        direct_spawned && virtual_spawned
                    );
                    assert_eq!(merged.has_unknown, unknown > 0);
                    let projection = merged.projection.unwrap();
                    assert_eq!(projection.direct_targets, BTreeSet::from([target]));
                    assert_eq!(
                        projection.direct_spawned_only.contains(&target),
                        direct_spawned
                    );
                    assert_eq!(projection.boundary_unknown_only, unknown == 1);
                    assert_eq!(projection.dispatch.len(), 1);
                    assert!(projection.dispatch.contains_key(&CheckedDispatch {
                        kind: kind.clone(),
                        spawned: virtual_spawned,
                    }));
                }
            }
        }
    }
}

#[test]
fn projection_shares_keyed_slots_and_preserves_their_source_witness() {
    let target = FunctionId::method(TypeId::local("Reader"), "f");
    for reverse in [false, true] {
        let mut calls = Vec::new();
        for key in ["i64", "bool"] {
            for spawned in [false, true] {
                for offset in [12, 3, 9] {
                    calls.push(call(
                        target,
                        Some(DispatchKind::Interface {
                            method: target,
                            key: Some(key.into()),
                        }),
                        spawned,
                        offset,
                    ));
                }
            }
        }
        if reverse {
            calls.reverse();
        }
        let mut merged = CallSites::default();
        for sites in calls {
            merged.merge(sites);
        }
        let projection = merged.projection.unwrap();
        assert!(projection.direct_targets.is_empty());
        assert_eq!(projection.dispatch.len(), 4);
        assert!(projection.dispatch.values().all(|span| span.start == 3));
    }
}

#[test]
fn legacy_edges_and_unknowns_never_become_removable_virtual_inputs() {
    let target = FunctionId::free("legacy");
    let legacy = CallSites {
        targets: BTreeSet::from([target]),
        has_unknown: true,
        ..Default::default()
    };
    let mut merged = legacy.clone();
    merged.merge(legacy.clone());
    assert!(merged.projection.is_none());
    merged.merge(call(
        target,
        Some(DispatchKind::Interface {
            method: target,
            key: None,
        }),
        true,
        4,
    ));
    let projection = merged.projection.unwrap();
    assert!(projection.direct_targets.contains(&target));
    assert!(!projection.direct_spawned_only.contains(&target));
    assert!(!projection.boundary_unknown_only);
}
