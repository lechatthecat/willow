use super::*;
use std::collections::BTreeSet;

fn dependencies(incoming: Vec<Vec<usize>>, ports: usize) -> Dependencies {
    Dependencies {
        incoming,
        selectors: HashMap::new(),
        ports,
    }
}

#[test]
fn shared_callback_watches_bound_depth_fanout_and_observers() {
    for depth in [1, 8, 32] {
        for width in [1, 4, 16] {
            for observers in [1, 8, 32] {
                for cycle in [false, true] {
                    use crate::semantic::array_method_effects::returns::order::CALLBACK_DEPENDENCY_WORK;
                    let before = CALLBACK_DEPENDENCY_WORK.get();
                    let mut incoming = vec![vec![]; depth + width + 1];
                    for (id, inputs) in incoming.iter_mut().enumerate().take(depth + 1).skip(1) {
                        inputs.push(id - 1);
                    }
                    for inputs in &mut incoming[depth + 1..] {
                        inputs.push(depth);
                    }
                    if cycle {
                        incoming[0].push(depth);
                    }
                    let deps = dependencies(incoming, 1);
                    let edges: usize = deps.incoming.iter().map(Vec::len).sum();
                    let graph = Storage::new(deps.incoming.len());
                    let mut watchers = Watchers::default();
                    let mut pending = BTreeSet::new();
                    watchers.next_epoch();
                    let certificate = watchers.register(
                        &deps,
                        &graph,
                        &Changes::default(),
                        &HashSet::new(),
                        &mut pending,
                    );
                    for leaf in 0..width {
                        for observer in 0..observers {
                            watchers.subscribe(
                                &certificate,
                                depth + 1 + leaf,
                                leaf * observers + observer,
                                &mut pending,
                            );
                        }
                    }
                    assert!(pending.is_empty());
                    assert_eq!(watchers.nodes.len(), 1 + deps.incoming.len());
                    assert_eq!(watchers.edges, edges + 1);
                    assert_eq!(watchers.subscriptions, width * observers);
                    watchers.port(0, &mut pending);
                    assert_eq!(pending, (0..width * observers).collect());
                    for id in 0..deps.incoming.len() {
                        assert!(!watchers.clean(&certificate, id));
                    }
                    watchers.port(0, &mut pending);
                    assert_eq!(pending.len(), width * observers);
                    assert!(
                        CALLBACK_DEPENDENCY_WORK.get() - before
                            <= 16 * (deps.incoming.len() + edges + width * observers + 1)
                    );
                    watchers.next_epoch();
                    pending.clear();
                    for id in 0..deps.incoming.len() {
                        assert!(watchers.clean(&certificate, id));
                    }
                    watchers.port(0, &mut pending);
                    assert_eq!(pending.len(), width * observers);
                }
            }
        }
    }
}

#[test]
fn shared_callback_watch_roles_and_registration_order_match_invalidation() {
    let roles = [Role::Field("a".into()), Role::Field("b".into()), Role::Any];
    for read in &roles {
        for write in &roles {
            for before_registration in [false, true] {
                let mut deps = dependencies(vec![vec![], vec![0]], 2);
                deps.selectors.insert(0, vec![read.clone()]);
                let mut changes = Changes::default();
                if before_registration {
                    if *write == Role::Any {
                        changes.any = true;
                    } else {
                        changes.roles.insert(write.clone());
                    }
                }
                let mut watchers = Watchers::default();
                let mut pending = BTreeSet::new();
                watchers.next_epoch();
                let certificate = watchers.register(
                    &deps,
                    &Storage::new(2),
                    &changes,
                    &HashSet::new(),
                    &mut pending,
                );
                if !before_registration {
                    watchers.role(write, &mut pending);
                }
                // A subscriber installed after invalidation must still wake.
                watchers.subscribe(&certificate, 1, 7, &mut pending);
                let matches = read == write || *read == Role::Any || *write == Role::Any;
                assert_eq!(pending.contains(&7), matches);
                assert_eq!(watchers.clean(&certificate, 1), !matches);
                watchers.next_epoch();
                pending.clear();
                watchers.role(write, &mut pending);
                assert_eq!(pending.contains(&7), matches);
            }
        }
    }
}

#[test]
fn shared_callback_watch_versions_isolate_auxiliary_ids_and_retain_old_observers() {
    let mut watchers = Watchers::default();
    let mut pending = BTreeSet::new();
    watchers.next_epoch();
    let old = watchers.register(
        &dependencies(vec![vec![], vec![], vec![0]], 2),
        &Storage::new(3),
        &Changes::default(),
        &HashSet::new(),
        &mut pending,
    );
    watchers.subscribe(&old, 2, 10, &mut pending);
    watchers.next_epoch();
    let new = watchers.register(
        &dependencies(vec![vec![], vec![], vec![]], 3),
        &Storage::new(3),
        &Changes::default(),
        &HashSet::new(),
        &mut pending,
    );
    watchers.subscribe(&new, 2, 20, &mut pending);
    watchers.port(2, &mut pending);
    assert_eq!(pending, BTreeSet::from([20]));
    assert!(watchers.clean(&old, 2));
    watchers.port(0, &mut pending);
    assert_eq!(pending, BTreeSet::from([10, 20]));
    assert!(!watchers.clean(&old, 2));
    watchers.next_epoch();
    pending.clear();
    watchers.port(0, &mut pending);
    // Registering another version from an already dirty input propagates to
    // edges added later, including a cycle, without confusing version IDs.
    let later = watchers.register(
        &dependencies(vec![vec![2], vec![0], vec![1]], 1),
        &Storage::new(3),
        &Changes::default(),
        &HashSet::from([0]),
        &mut pending,
    );
    watchers.subscribe(&later, 2, 30, &mut pending);
    assert_eq!(pending, BTreeSet::from([10, 30]));
}

#[test]
fn shared_callback_watch_blocks_incomplete_ancestors_and_replays_early_changes() {
    let deps = dependencies(vec![vec![], vec![0], vec![1], vec![]], 4);
    for unknown in [false, true] {
        for changed in [false, true] {
            let mut graph = Storage::new(4);
            if unknown {
                graph.resolve(std::iter::once(0));
            }
            let mut watchers = Watchers::default();
            let mut pending = BTreeSet::new();
            watchers.next_epoch();
            let ports = if changed {
                HashSet::from([0])
            } else {
                HashSet::new()
            };
            let certificate =
                watchers.register(&deps, &graph, &Changes::default(), &ports, &mut pending);
            for id in 0..3 {
                assert_eq!(watchers.clean(&certificate, id), !unknown && !changed);
            }
            assert!(watchers.clean(&certificate, 3));
            watchers.subscribe(&certificate, 2, 9, &mut pending);
            assert_eq!(pending.contains(&9), changed);
        }
    }
}
