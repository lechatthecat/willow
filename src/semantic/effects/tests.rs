//! Test perspectives for the shared effect fixpoint.
//!
//! e01 an empty problem solves to no facts
//! e02 a seed with no graph node is its own summary
//! e03 a direct edge carries the callee's effect to the caller
//! e04 the effect travels the whole length of a chain
//! e05 a chain with no seed anywhere stays provably pure
//! e06 a self-recursive body with no seed stays provably pure
//! e07 a mutually recursive pair with no seed stays provably pure
//! e08 one seed anywhere in a cycle reaches every member
//! e09 `has_unknown` contributes the unknown-callee effects
//! e10 a consumer that can prove unknown callees harmless says so
//! e11 a declared body with no graph node picks up `missing_body`
//! e12 an edge leaving the universe picks up `external_callee`
//! e13 the transmission mask also applies to an external callee
//! e14 a mask can pass allocation while blocking suspension (the async rule)
//! e15 a masked effect still belongs to the callee's own summary
//! e16 `default_transmit` applies where no per-callee mask exists
//! e17 witnesses join by `min`, so the smaller one wins
//! e18 each effect bit carries its own witness
//! e19 a witness survives transitive propagation
//! e20 an effect with no witness is still reported
//! e21 insertion order does not change the result
//! e22 `EffectFacts::intersects` is fail-closed for an unknown id
//! e23 `witness` answers for the lowest queried bit that is present
//! e24 a diamond yields one summary whose witness is the minimum
//! e25 repeated seeds for one id union rather than replace
//! e26 `cycle_members` finds self, mutual, and longer cycles
//! e27 `cycle_members` does not mistake a diamond for a cycle
//! e28 a deep chain does not overflow the compiler's own stack

use super::*;
use crate::semantic::call_graph::CallSites;
use crate::semantic::ids::TypeId;

const PANIC: RuntimeEffects = RuntimeEffects::MAY_PANIC;
const BLOCK: RuntimeEffects = RuntimeEffects::MAY_BLOCK;
const SUSPEND: RuntimeEffects = RuntimeEffects::MAY_SUSPEND;
const ALLOC: RuntimeEffects = RuntimeEffects::MAY_ALLOCATE;
const NONE: RuntimeEffects = RuntimeEffects::NONE;

fn id(name: &str) -> FunctionId {
    FunctionId::free(name)
}

/// A graph node whose body calls `targets` and resolved every call site.
fn calls(graph: &mut CallGraph, caller: &str, targets: &[&str]) {
    graph.merge(
        id(caller),
        CallSites {
            effect_masks: Default::default(),
            unknown_effect_mask: None,
            unsupported_initialization: Default::default(),
            call_spans: Default::default(),
            indirect_spans: Default::default(),
            unknown_span: None,
            virtual_spans: Default::default(),
            virtual_calls: Default::default(),
            projection: None,
            targets: targets.iter().map(|name| id(name)).collect(),
            spawned_only: Default::default(),
            has_unknown: false,
        },
    );
}

fn unresolved(graph: &mut CallGraph, caller: &str) {
    graph.merge(
        id(caller),
        CallSites {
            effect_masks: Default::default(),
            unknown_effect_mask: None,
            unsupported_initialization: Default::default(),
            call_spans: Default::default(),
            indirect_spans: Default::default(),
            unknown_span: None,
            virtual_spans: Default::default(),
            virtual_calls: Default::default(),
            projection: None,
            targets: BTreeSet::new(),
            spawned_only: Default::default(),
            has_unknown: true,
        },
    );
}

/// A problem that trusts what it cannot see, so a test isolates one knob.
fn permissive<W: Clone + Ord>() -> EffectProblem<W> {
    EffectProblem::new()
        .external_callee(NONE)
        .unknown_callee(NONE)
        .missing_body(NONE)
}

fn effects_of<W: Clone + Ord>(facts: &EffectFacts<W>, name: &str) -> RuntimeEffects {
    facts
        .get(&id(name))
        .map(EffectSummary::effects)
        .unwrap_or(NONE)
}

#[test]
fn spawned_call_masks_are_per_caller_and_preserve_other_effects() {
    let mut graph = CallGraph::default();
    calls(&mut graph, "direct", &["leaf"]);
    calls(&mut graph, "leaf", &[]);
    let mut spawned = CallSites::default();
    spawned.record_target(id("leaf"), true);
    graph.merge(id("spawned"), spawned.clone());
    graph.merge(id("mixed"), spawned);
    calls(&mut graph, "mixed", &["leaf"]);
    let all = RuntimeEffects::ALL.union(RuntimeEffects::MAY_CHECKED_PANIC);
    let problem = permissive()
        .default_transmit(all)
        .seed(id("leaf"), all, Some(1u8));
    let cold = problem.clone().solve(&graph);
    let reachable = problem.solve_reachable(&graph);
    assert_eq!(cold.summaries, reachable.summaries);
    assert_eq!(effects_of(&cold, "spawned"), all.difference(SUSPEND));
    for name in ["leaf", "direct", "mixed"] {
        assert_eq!(effects_of(&cold, name), all);
    }
}

#[test]
fn spawned_edges_break_suspension_cycles_without_losing_parent_waits() {
    for depth in [2, 16, 128] {
        let names: Vec<_> = (0..depth).map(|i| format!("node{i}")).collect();
        let mut graph = CallGraph::default();
        for i in 0..depth {
            let mut sites = CallSites::default();
            sites.record_target(id(&names[(i + 1) % depth]), i == 0);
            graph.merge(id(&names[i]), sites);
        }
        let make = || permissive().seed(id(&names[depth - 1]), SUSPEND.union(ALLOC), Some(1u8));
        let cold = make().solve(&graph);
        assert_eq!(cold.summaries, make().solve_reachable(&graph).summaries);
        assert_eq!(effects_of(&cold, &names[0]), ALLOC);
        for name in &names[1..] {
            assert!(effects_of(&cold, name).contains(SUSPEND));
        }
        let parent_wait = make().seed(id(&names[0]), SUSPEND, Some(2));
        assert!(effects_of(&parent_wait.solve(&graph), &names[0]).contains(SUSPEND));
    }
}

#[test]
fn spawned_edge_mode_changes_recompute_incremental_suspension() {
    let make_graph = |spawned: bool| {
        let mut graph = CallGraph::default();
        let mut sites = CallSites::default();
        sites.record_target(id("leaf"), spawned);
        graph.merge(id("caller"), sites);
        calls(&mut graph, "parent", &["caller"]);
        calls(&mut graph, "leaf", &[]);
        graph
    };
    let make = || permissive().seed(id("leaf"), SUSPEND.union(ALLOC), Some(1u8));
    let mut warm = None;
    for spawned in [true, false, true, false] {
        let graph = make_graph(spawned);
        let next = make().solve_incremental(&graph, warm.as_ref());
        let cold = make().solve(&graph);
        assert_eq!(next.facts.summaries, cold.summaries);
        assert_eq!(cold.summaries, make().solve_reachable(&graph).summaries);
        for name in ["caller", "parent"] {
            assert_eq!(effects_of(&cold, name).contains(SUSPEND), !spawned);
            assert!(effects_of(&cold, name).contains(ALLOC));
        }
        warm = Some(next);
    }
}

#[test]
fn spawned_external_masks_intersect_policy_and_keep_unknown_fail_closed() {
    let mut graph = CallGraph::default();
    let mut sites = CallSites::default();
    sites.record_target(id("external"), true);
    graph.merge(id("caller"), sites);
    let make = || EffectProblem::<u8>::new().transmit(id("external"), SUSPEND.union(ALLOC));
    assert_eq!(effects_of(&make().solve(&graph), "caller"), ALLOC);
    assert_eq!(effects_of(&make().solve_reachable(&graph), "caller"), ALLOC);
    unresolved(&mut graph, "caller");
    assert_eq!(
        effects_of(&make().solve(&graph), "caller"),
        RuntimeEffects::ALL
    );
    assert_eq!(
        effects_of(&make().solve_reachable(&graph), "caller"),
        RuntimeEffects::ALL
    );
}

#[test]
fn retained_equation_delta_is_independent_of_unrelated_inventory() {
    for count in [8, 32, 128] {
        let mut graph = CallGraph::default();
        calls(&mut graph, "caller", &["leaf"]);
        calls(&mut graph, "leaf", &[]);
        for i in 0..count {
            calls(&mut graph, &format!("unrelated_{i}"), &[]);
        }
        let mut solution = permissive::<u8>().solve_incremental(&graph, None);
        for effect in [PANIC, NONE, BLOCK, NONE] {
            REACHABLE_EDGE_VISITS.with(|v| v.set(0));
            solution.apply_delta(vec![(
                id("leaf"),
                Some(EffectEquation {
                    seed: EffectSummary::new(effect, Some(1)),
                    edges: vec![],
                }),
            )]);
            let visits = REACHABLE_EDGE_VISITS.with(|v| v.get());
            assert_eq!(solution.compared, 1);
            assert_eq!(solution.recomputed, 2);
            assert!(visits <= 5, "unrelated={count} visits={visits}");
            let cold = permissive().seed(id("leaf"), effect, Some(1)).solve(&graph);
            assert_eq!(solution.facts.summaries, cold.summaries);
            println!(
                "retained_delta unrelated={count} equations=1 recomputed=2 edge_visits={visits}"
            );
        }
    }
}

#[test]
fn component_summaries_cut_off_unchanged_seeds_and_share_forwarded_facts() {
    for count in [2000, 4000, 8000] {
        let ids: Vec<_> = (0..count).map(|i| id(&format!("cutoff_{i}"))).collect();
        let mut graph = CallGraph::default();
        for (i, function) in ids.iter().enumerate() {
            graph.merge(
                *function,
                CallSites {
                    targets: ids.get(i + 1).copied().into_iter().collect(),
                    ..Default::default()
                },
            );
        }
        let problem = permissive::<usize>()
            .seed(ids[count - 1], BLOCK, Some(1))
            .seed(ids[count - 2], BLOCK, Some(100));
        REACHABLE_EDGE_VISITS.with(|v| v.set(0));
        let mut solution = problem.clone().solve_incremental(&graph, None);
        let cold_visits = REACHABLE_EDGE_VISITS.with(|v| v.get());
        assert_eq!(solution.recomputed, count);
        assert!(cold_visits <= 4 * count);
        assert!(Arc::ptr_eq(
            &solution.facts.summaries[&ids[0]],
            &solution.facts.summaries[&ids[count - 1]]
        ));
        let restored = solution.store().restore().unwrap();
        assert!(Arc::ptr_eq(
            &restored.facts.summaries[&ids[0]],
            &restored.facts.summaries[&ids[count - 1]]
        ));
        let mut equation = solution.equation(ids[count - 2]).unwrap().clone();
        equation.seed = EffectSummary::new(BLOCK, Some(200));
        REACHABLE_EDGE_VISITS.with(|v| v.set(0));
        solution.apply_delta(vec![(ids[count - 2], Some(equation))]);
        let edit_visits = REACHABLE_EDGE_VISITS.with(|v| v.get());
        assert_eq!(solution.recomputed, 1);
        assert!(solution.affected.is_empty());
        assert!(edit_visits <= 3);
        assert_eq!(
            solution.facts.summaries,
            problem.solve_reachable(&graph).summaries
        );
        println!(
            "component-cutoff nodes={count} cold_edges={cold_visits} unchanged_seed_edges={edit_visits} recomputed=1"
        );
    }
}

#[test]
fn component_order_reuses_index_for_downward_edges_and_masks() {
    let mut graph = CallGraph::default();
    calls(&mut graph, "caller", &["leaf"]);
    calls(&mut graph, "leaf", &[]);
    for i in 0..2000 {
        calls(&mut graph, &format!("unrelated_{i}"), &[]);
    }
    let mut solution = permissive::<u8>().solve_incremental(&graph, None);
    let topology = Arc::clone(&solution.components);
    let caller = id("caller");
    let mut equation = solution.equation(caller).unwrap().clone();
    equation.edges.clear();
    solution.apply_delta(vec![(caller, Some(equation.clone()))]);
    assert!(Arc::ptr_eq(&topology, &solution.components));
    equation.edges.push((id("leaf"), NONE));
    solution.apply_delta(vec![(caller, Some(equation.clone()))]);
    assert!(Arc::ptr_eq(&topology, &solution.components));
    equation.edges[0].1 = BLOCK;
    solution.apply_delta(vec![(caller, Some(equation))]);
    assert!(Arc::ptr_eq(&topology, &solution.components));
    assert_eq!(solution.recomputed, 1);
    assert!(solution.affected.is_empty());
}

#[test]
fn component_order_repair_preserves_the_index_and_detects_new_cycles() {
    let mut graph = CallGraph::default();
    for i in 0..2000 {
        calls(&mut graph, &format!("node_{i}"), &[]);
    }
    let mut solution = permissive::<u8>().solve_incremental(&graph, None);
    let topology = Arc::clone(&solution.components);
    let caller = topology.nodes(0)[0];
    let callee = topology.cold.members.last().unwrap()[0];
    let mut call = solution.equation(caller).unwrap().clone();
    call.edges.push((callee, NONE));
    assert!(solution.order_replacement(caller, &call));
    solution.apply_delta(vec![(caller, Some(call))]);
    assert!(Arc::ptr_eq(&topology, &solution.components));
    assert_eq!(solution.ranks.len(), 2);
    assert_eq!(solution.recomputed, 1);
    assert!(solution.affected.is_empty());
    assert!(solution.callers[&callee].contains(&caller));
    let mut cycle = solution.equation(callee).unwrap().clone();
    cycle.edges.push((caller, NONE));
    assert!(!solution.order_replacement(callee, &cycle));
}

#[test]
fn component_order_batches_overlapping_fanin_and_fanout() {
    for size in [16, 64, 256, 1024] {
        let mut graph = CallGraph::default();
        for i in 0..(2 * size + 2) {
            calls(&mut graph, &format!("node_{i}"), &[]);
        }
        let mut solution = permissive::<u8>().solve_incremental(&graph, None);
        let index = Arc::clone(&solution.components);
        let node = |i: usize| index.nodes(i)[0];
        let caller = node(0);
        let shared = node(size + 1);
        for i in 1..=size {
            for (from, to) in [(node(i), caller), (node(i + size + 1), shared)] {
                let mut eq = solution.equation(from).unwrap().clone();
                eq.edges.push((to, NONE));
                solution.apply_delta(vec![(from, Some(eq))]);
            }
        }
        let mut next = solution.equation(caller).unwrap().clone();
        next.edges
            .extend((1..=size).map(|i| (node(i + size + 1), NONE)));
        REACHABLE_EDGE_VISITS.with(|v| v.set(0));
        assert!(solution.order_replacement(caller, &next));
        let visits = REACHABLE_EDGE_VISITS.with(|v| v.get());
        assert_eq!(visits, 3 * size);
        println!("batch-order readers={size} targets={size} visits={visits}");
        solution.apply_delta(vec![(caller, Some(next))]);
        assert!(Arc::ptr_eq(&index, &solution.components));
        assert!(solution.affected.is_empty());
        for (&from, eq) in &solution.equations {
            for (to, _) in &eq.edges {
                assert!(solution.component_rank(from) > solution.component_rank(*to));
            }
        }
        let mut cycle = solution.equation(shared).unwrap().clone();
        cycle.edges.push((node(1), NONE));
        assert!(!solution.order_replacement(shared, &cycle));
    }
}

#[test]
fn component_fanout_and_masked_cycle_deltas_match_reachability() {
    for shape in ["fanout", "cycle", "masked-cycle"] {
        for count in [32, 128, 2000] {
            let ids: Vec<_> = (0..count).map(|i| id(&format!("component_{i}"))).collect();
            let mut graph = CallGraph::default();
            for i in 0..count {
                let target = if shape == "fanout" {
                    (i != 0).then_some(ids[0])
                } else {
                    Some(ids[(i + 1) % count])
                };
                graph.merge(
                    ids[i],
                    CallSites {
                        targets: target.into_iter().collect(),
                        ..Default::default()
                    },
                );
            }
            let make = |effect| {
                let problem = permissive::<usize>().seed(ids[0], effect, Some(1));
                if shape == "masked-cycle" {
                    problem.transmit(ids[count / 2], PANIC)
                } else {
                    problem
                }
            };
            let mut solution = make(BLOCK).solve_incremental(&graph, None);
            for effect in [PANIC, NONE, BLOCK.union(PANIC)] {
                let mut equation = solution.equation(ids[0]).unwrap().clone();
                equation.seed = EffectSummary::new(effect, Some(1));
                REACHABLE_EDGE_VISITS.with(|v| v.set(0));
                solution.apply_delta(vec![(ids[0], Some(equation))]);
                let visits = REACHABLE_EDGE_VISITS.with(|v| v.get());
                assert!(visits <= 20 * count, "{shape} {count}: {visits}");
                assert_eq!(
                    solution.facts.summaries,
                    make(effect).solve_reachable(&graph).summaries
                );
                println!("component-delta shape={shape} nodes={count} edges={visits}");
            }
        }
    }
}

#[test]
fn retained_equation_delta_handles_topology_masks_and_persistence() {
    for count in [8, 32, 128] {
        for shape in ["chain", "fanout", "cycle", "multi_exit"] {
            let names: Vec<_> = (0..count).map(|i| format!("node_{i}")).collect();
            let mut graph = CallGraph::default();
            for (i, name) in names.iter().enumerate() {
                let targets: Vec<_> = match shape {
                    "chain" => names.get(i + 1).into_iter().map(String::as_str).collect(),
                    "fanout" if i > 0 => vec![names[0].as_str()],
                    "cycle" => vec![names[(i + 1) % count].as_str()],
                    "multi_exit" if i > 1 => vec![names[0].as_str(), names[1].as_str()],
                    _ => vec![],
                };
                calls(&mut graph, name, &targets);
            }
            let mut solution = permissive::<u8>().solve_incremental(&graph, None);
            let root = id(&names[0]);
            for effect in [PANIC, NONE, BLOCK, RuntimeEffects::MAY_CHECKED_PANIC, NONE] {
                let mut equation = (*solution.equations[&root]).clone();
                equation.seed = EffectSummary::new(effect, Some(1));
                solution.apply_delta(vec![(root, Some(equation))]);
                let cold = permissive().seed(root, effect, Some(1)).solve(&graph);
                assert_eq!(solution.facts.summaries, cold.summaries, "{shape}/{count}");
                let bytes = serde_json::to_vec(&solution.store()).unwrap();
                solution = serde_json::from_slice::<StoredEffectSolution<u8>>(&bytes)
                    .unwrap()
                    .restore()
                    .unwrap();
            }
            // Remove every outgoing edge of one node, then delete it. Both
            // changes must drop obsolete reverse edges without losing callers.
            let detached = id(&names[count - 1]);
            let mut equation = (*solution.equations[&detached]).clone();
            equation.edges.clear();
            solution.apply_delta(vec![(detached, Some(equation))]);
            let affected: Vec<_> = solution
                .callers
                .get(&detached)
                .into_iter()
                .flatten()
                .copied()
                .collect();
            let mut changes = vec![(detached, None)];
            for caller in affected {
                let mut equation = (*solution.equations[&caller]).clone();
                equation.edges.retain(|(callee, _)| *callee != detached);
                changes.push((caller, Some(equation)));
            }
            solution.apply_delta(changes);
            assert!(!solution.facts.summaries.contains_key(&detached));
            assert!(!solution.callers.contains_key(&detached));
            assert!(
                solution
                    .callers
                    .values()
                    .all(|callers| !callers.contains(&detached))
            );
            solution.apply_delta(vec![(
                detached,
                Some(EffectEquation {
                    seed: EffectSummary::new(BLOCK, Some(2)),
                    edges: vec![(root, NONE)],
                }),
            )]);
            assert_eq!(solution.recomputed, 1);
            assert_eq!(solution.facts.get(&detached).unwrap().effects(), BLOCK);
        }
    }
}

#[test]
fn checked_panic_witness_survives_solve_store_and_delta() {
    let checked = RuntimeEffects::MAY_CHECKED_PANIC;
    let mut graph = CallGraph::default();
    calls(&mut graph, "caller", &["leaf"]);
    calls(&mut graph, "leaf", &[]);
    let make = |effect| {
        permissive::<u8>()
            .default_transmit(checked)
            .seed(id("leaf"), effect, Some(7))
    };
    let cold = make(checked).solve(&graph);
    let reachable = make(checked).solve_reachable(&graph);
    let initial = make(checked).solve_incremental(&graph, None);
    for facts in [&cold, &reachable, &initial.facts] {
        assert_eq!(facts.get(&id("caller")).unwrap().witness(checked), Some(&7));
    }
    let bytes = serde_json::to_vec(&initial.store()).unwrap();
    let stored: StoredEffectSolution<u8> = serde_json::from_slice(&bytes).unwrap();
    let restored = stored.restore().unwrap();
    assert_eq!(
        restored.facts.get(&id("caller")).unwrap().witness(checked),
        Some(&7)
    );
    let removed = make(NONE).solve_incremental(&graph, Some(&restored));
    assert!(
        !removed
            .facts
            .get(&id("caller"))
            .unwrap()
            .intersects(checked)
    );
}

#[test]
fn effect_summary_wire_preserves_numeric_witness_keys() {
    for effects in [
        RuntimeEffects::NONE,
        RuntimeEffects::IO_CONSOLE,
        RuntimeEffects::MAY_CHECKED_PANIC,
        RuntimeEffects::IO_CONSOLE.union(RuntimeEffects::MAY_CHECKED_PANIC),
    ] {
        for witness in [None, Some(7u8)] {
            for atom in [
                None,
                Some(InteractionAtom::Unknown),
                Some(InteractionAtom::Marker(
                    crate::semantic::ids::TypeId::local("db"),
                )),
                Some(InteractionAtom::Parameter(FunctionId::free("apply"), 0)),
            ] {
                let mut summary = EffectSummary::new(effects, witness);
                if let Some(atom) = atom {
                    summary.add_interaction(atom, witness.as_ref());
                }
                let bytes = serde_json::to_vec(&summary).unwrap();
                let restored: EffectSummary<u8> = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(summary, restored);
                let value = serde_json::to_value(&summary).unwrap();
                assert_eq!(
                    value.as_array().unwrap().len(),
                    if summary.interactions.is_some() { 3 } else { 2 }
                );
                assert_eq!(summary, serde_json::from_value(value).unwrap());
                let mut bytes = Vec::new();
                ciborium::into_writer(&summary, &mut bytes).unwrap();
                let restored: EffectSummary<u8> = ciborium::from_reader(bytes.as_slice()).unwrap();
                assert_eq!(summary, restored);
            }
        }
    }
    for invalid in [
        "[]",
        "[0]",
        "[0,{},[],0]",
        "[0,{},null]",
        "[0,{\"32\":1}]",
        "[0,{\"0\":1}]",
    ] {
        assert!(
            serde_json::from_str::<EffectSummary<u8>>(invalid).is_err(),
            "{invalid}"
        );
    }
}

#[test]
fn persistent_effect_solution_roundtrip_and_invalidation() {
    for count in [8, 32, 128] {
        for shape in ["chain", "fanout", "cycle"] {
            let mut graph = CallGraph::default();
            for i in 0..count {
                let next = match shape {
                    "fanout" if i > 0 => Some(0),
                    "chain" if i + 1 < count => Some(i + 1),
                    "cycle" => Some((i + 1) % count),
                    _ => None,
                };
                let next = next.map(|i| format!("node_{i}"));
                calls(
                    &mut graph,
                    &format!("node_{i}"),
                    &next.as_deref().into_iter().collect::<Vec<_>>(),
                );
            }
            calls(&mut graph, "isolated", &[]);
            let make = |effect| permissive::<u8>().seed(id("node_0"), effect, Some(1));
            let initial = make(PANIC.union(RuntimeEffects::MAY_CHECKED_PANIC))
                .solve_incremental(&graph, None);
            let stored = initial.store();
            // Default edge masks omit checked-panic: empty, seeded and
            // transmitted facts are at most three distinct summaries.
            assert!(
                stored.summaries.len() <= 3,
                "equivalent facts and seeds share storage"
            );
            let mut invalid: serde_json::Value = serde_json::to_value(&stored).unwrap();
            invalid["facts"][0][1] = serde_json::json!(usize::MAX);
            assert!(
                serde_json::from_value::<StoredEffectSolution<u8>>(invalid)
                    .unwrap()
                    .restore()
                    .is_err()
            );
            let bytes = serde_json::to_vec(&stored).unwrap();
            let restored: StoredEffectSolution<u8> = serde_json::from_slice(&bytes).unwrap();
            let restored = restored.restore().unwrap();
            assert_eq!(restored.facts.summaries, initial.facts.summaries);
            let same = make(PANIC.union(RuntimeEffects::MAY_CHECKED_PANIC))
                .solve_incremental(&graph, Some(&restored));
            assert_eq!(same.recomputed, 0);
            let removed = make(NONE).solve_incremental(&graph, Some(&restored));
            assert_eq!(removed.facts.summaries, make(NONE).solve(&graph).summaries);
            let added = make(PANIC.union(RuntimeEffects::MAY_CHECKED_PANIC))
                .seed(id("isolated"), BLOCK, Some(2))
                .solve_incremental(&graph, Some(&restored));
            assert_eq!(added.recomputed, 1);
            let mut corrupt: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            corrupt["facts"].as_array_mut().unwrap().pop();
            assert!(
                serde_json::from_value::<StoredEffectSolution<u8>>(corrupt)
                    .unwrap()
                    .restore()
                    .is_err()
            );
        }
    }
}

#[test]
fn review_incremental_fixed_point_reuses_unrelated_and_clears_cycles() {
    for count in [8, 32, 128] {
        for shape in ["chain", "fanout", "cycle"] {
            let mut graph = CallGraph::default();
            let names: Vec<_> = (0..count).map(|i| format!("node_{i}")).collect();
            for (i, name) in names.iter().enumerate() {
                let next = match shape {
                    "fanout" if i > 0 => Some(names[0].as_str()),
                    "chain" => names.get(i + 1).map(String::as_str),
                    "cycle" => Some(names[(i + 1) % count].as_str()),
                    _ => None,
                };
                calls(&mut graph, name, &next.into_iter().collect::<Vec<_>>());
            }
            calls(&mut graph, "isolated", &[]);
            let make =
                |effect| permissive::<&'static str>().seed(id(&names[0]), effect, Some("origin"));
            let first = make(PANIC).solve_incremental(&graph, None);
            let same = make(PANIC).solve_incremental(&graph, Some(&first));
            assert_eq!(same.recomputed, 0);
            let removed = make(NONE).solve_incremental(&graph, Some(&same));
            let cold = make(NONE).solve(&graph);
            assert_eq!(removed.facts.summaries, cold.summaries);
            assert_eq!(removed.recomputed, if shape == "chain" { 1 } else { count });
            assert!(removed.facts.iter().all(|(_, fact)| fact.is_empty()));
            let isolated = make(NONE)
                .seed(id("isolated"), BLOCK, Some("local"))
                .solve_incremental(&graph, Some(&removed));
            assert_eq!(isolated.recomputed, 1);
            println!(
                "review_solver shape={shape} nodes={count} unchanged=0 isolated=1 removed={}",
                removed.recomputed
            );
        }
    }
}

#[test]
fn review_incremental_edges_masks_missing_and_witness_changes_match_cold() {
    let mut graph = CallGraph::default();
    calls(&mut graph, "caller", &["leaf"]);
    calls(&mut graph, "leaf", &[]);
    let initial = permissive()
        .seed(id("leaf"), BLOCK, Some("z"))
        .solve_incremental(&graph, None);
    let make = || {
        permissive()
            .seed(id("leaf"), BLOCK, Some("a"))
            .transmit(id("leaf"), NONE)
    };
    let masked = make().solve_incremental(&graph, Some(&initial));
    assert_eq!(masked.facts.summaries, make().solve(&graph).summaries);
    assert!(masked.facts.get(&id("caller")).unwrap().is_empty());
    let mut missing = CallGraph::default();
    calls(&mut missing, "caller", &["missing"]);
    let make = || {
        EffectProblem::<&str>::new()
            .external_callee(PANIC)
            .body(id("caller"))
    };
    let incremental = make().solve_incremental(&missing, Some(&masked));
    assert_eq!(
        incremental.facts.summaries,
        make().solve(&missing).summaries
    );
    assert!(
        incremental
            .facts
            .get(&id("caller"))
            .unwrap()
            .intersects(PANIC)
    );
}

#[test]
fn e01_empty_problem_solves_to_no_facts() {
    let facts = permissive::<&'static str>().solve(&CallGraph::default());
    assert!(facts.is_empty());
    assert_eq!(facts.len(), 0);
}

#[test]
fn e02_a_seed_without_a_graph_node_is_its_own_summary() {
    let facts = permissive()
        .seed(id("leaf"), PANIC, Some("boom"))
        .solve(&CallGraph::default());
    let summary = facts.get(&id("leaf")).expect("seeded id is in the facts");
    assert_eq!(summary.effects(), PANIC);
    assert_eq!(summary.witness(PANIC), Some(&"boom"));
}

#[test]
fn e03_a_direct_edge_carries_the_callee_effect() {
    let mut graph = CallGraph::default();
    calls(&mut graph, "caller", &["callee"]);
    calls(&mut graph, "callee", &[]);
    let facts = permissive::<&'static str>()
        .seed(id("callee"), PANIC, None)
        .solve(&graph);
    assert_eq!(effects_of(&facts, "caller"), PANIC);
}

#[test]
fn e04_the_effect_travels_the_whole_chain() {
    let mut graph = CallGraph::default();
    calls(&mut graph, "a", &["b"]);
    calls(&mut graph, "b", &["c"]);
    calls(&mut graph, "c", &["d"]);
    calls(&mut graph, "d", &[]);
    let facts = permissive::<&'static str>()
        .seed(id("d"), BLOCK, None)
        .solve(&graph);
    for name in ["a", "b", "c", "d"] {
        assert_eq!(effects_of(&facts, name), BLOCK, "{name}");
    }
}

#[test]
fn e05_a_chain_with_no_seed_stays_pure() {
    let mut graph = CallGraph::default();
    calls(&mut graph, "a", &["b"]);
    calls(&mut graph, "b", &["c"]);
    calls(&mut graph, "c", &[]);
    let facts = permissive::<&'static str>().solve(&graph);
    for name in ["a", "b", "c"] {
        assert!(effects_of(&facts, name).is_empty(), "{name}");
    }
}

#[test]
fn e06_self_recursion_without_a_seed_stays_pure() {
    let mut graph = CallGraph::default();
    calls(&mut graph, "spin", &["spin"]);
    let facts = permissive::<&'static str>().solve(&graph);
    assert!(effects_of(&facts, "spin").is_empty());
}

#[test]
fn e07_mutual_recursion_without_a_seed_stays_pure() {
    let mut graph = CallGraph::default();
    calls(&mut graph, "ping", &["pong"]);
    calls(&mut graph, "pong", &["ping"]);
    let facts = permissive::<&'static str>().solve(&graph);
    assert!(effects_of(&facts, "ping").is_empty());
    assert!(effects_of(&facts, "pong").is_empty());
}

#[test]
fn e08_one_seed_in_a_cycle_reaches_every_member() {
    let mut graph = CallGraph::default();
    calls(&mut graph, "ping", &["pong"]);
    calls(&mut graph, "pong", &["ping", "hazard"]);
    calls(&mut graph, "hazard", &[]);
    let facts = permissive::<&'static str>()
        .seed(id("hazard"), SUSPEND, Some("await"))
        .solve(&graph);
    assert_eq!(effects_of(&facts, "ping"), SUSPEND);
    assert_eq!(effects_of(&facts, "pong"), SUSPEND);
    assert_eq!(
        facts.get(&id("ping")).unwrap().witness(SUSPEND),
        Some(&"await")
    );
}

#[test]
fn e09_has_unknown_contributes_the_unknown_callee_effects() {
    let mut graph = CallGraph::default();
    unresolved(&mut graph, "indirect");
    calls(&mut graph, "caller", &["indirect"]);
    let facts = permissive::<&'static str>()
        .unknown_callee(PANIC)
        .solve(&graph);
    assert_eq!(effects_of(&facts, "indirect"), PANIC);
    assert_eq!(effects_of(&facts, "caller"), PANIC);
}

#[test]
fn e10_a_consumer_may_prove_unknown_callees_harmless() {
    let mut graph = CallGraph::default();
    unresolved(&mut graph, "indirect");
    let facts = permissive::<&'static str>().solve(&graph);
    assert!(effects_of(&facts, "indirect").is_empty());
}

#[test]
fn e11_a_declared_body_missing_from_the_graph_is_conservative() {
    let facts = permissive::<&'static str>()
        .missing_body(RuntimeEffects::ALL)
        .body(id("never_walked"))
        .solve(&CallGraph::default());
    assert_eq!(effects_of(&facts, "never_walked"), RuntimeEffects::ALL);
}

#[test]
fn e12_an_edge_leaving_the_universe_is_conservative() {
    let mut graph = CallGraph::default();
    calls(&mut graph, "caller", &["separately_compiled"]);
    let facts = permissive::<&'static str>()
        .external_callee(PANIC.union(BLOCK))
        .solve(&graph);
    assert_eq!(effects_of(&facts, "caller"), PANIC.union(BLOCK));
    assert!(facts.get(&id("separately_compiled")).is_none());
}

#[test]
fn e13_the_mask_also_applies_to_an_external_callee() {
    let mut graph = CallGraph::default();
    calls(&mut graph, "caller", &["separately_compiled"]);
    let facts = permissive::<&'static str>()
        .external_callee(PANIC.union(BLOCK))
        .transmit(id("separately_compiled"), BLOCK)
        .solve(&graph);
    assert_eq!(effects_of(&facts, "caller"), BLOCK);
}

#[test]
fn e14_a_mask_passes_allocation_while_blocking_suspension() {
    // Explicit spawn allocates a Task in the caller, but suspension
    // inside the spawned body does not suspend the caller.
    let mut graph = CallGraph::default();
    calls(&mut graph, "caller", &["spawned"]);
    calls(&mut graph, "spawned", &[]);
    let facts = permissive::<&'static str>()
        .seed(id("spawned"), SUSPEND.union(ALLOC), None)
        .transmit(id("spawned"), RuntimeEffects::ALL.difference(SUSPEND))
        .solve(&graph);
    assert_eq!(effects_of(&facts, "caller"), ALLOC);
}

#[test]
fn e15_a_masked_effect_still_belongs_to_the_callee() {
    let mut graph = CallGraph::default();
    calls(&mut graph, "caller", &["spawned"]);
    calls(&mut graph, "spawned", &[]);
    let facts = permissive::<&'static str>()
        .seed(id("spawned"), SUSPEND, None)
        .transmit(id("spawned"), NONE)
        .solve(&graph);
    assert_eq!(effects_of(&facts, "spawned"), SUSPEND);
    assert!(effects_of(&facts, "caller").is_empty());
}

#[test]
fn e16_default_transmit_applies_without_a_per_callee_mask() {
    let mut graph = CallGraph::default();
    calls(&mut graph, "caller", &["callee"]);
    calls(&mut graph, "callee", &[]);
    let facts = permissive::<&'static str>()
        .seed(id("callee"), SUSPEND.union(ALLOC), None)
        .default_transmit(ALLOC)
        .solve(&graph);
    assert_eq!(effects_of(&facts, "caller"), ALLOC);
}

#[test]
fn e17_witnesses_join_by_min() {
    let mut graph = CallGraph::default();
    calls(&mut graph, "caller", &["left", "right"]);
    calls(&mut graph, "left", &[]);
    calls(&mut graph, "right", &[]);
    let facts = permissive()
        .seed(id("left"), PANIC, Some("zulu"))
        .seed(id("right"), PANIC, Some("alpha"))
        .solve(&graph);
    assert_eq!(
        facts.get(&id("caller")).unwrap().witness(PANIC),
        Some(&"alpha")
    );
}

#[test]
fn e18_each_effect_bit_carries_its_own_witness() {
    let facts = permissive()
        .seed(id("body"), PANIC, Some("divide"))
        .seed(id("body"), BLOCK, Some("recv"))
        .solve(&CallGraph::default());
    let summary = facts.get(&id("body")).unwrap();
    assert_eq!(summary.witness(PANIC), Some(&"divide"));
    assert_eq!(summary.witness(BLOCK), Some(&"recv"));
}

#[test]
fn e19_a_witness_survives_transitive_propagation() {
    let mut graph = CallGraph::default();
    calls(&mut graph, "a", &["b"]);
    calls(&mut graph, "b", &["c"]);
    calls(&mut graph, "c", &[]);
    let facts = permissive()
        .seed(id("c"), BLOCK, Some("lock_acquire"))
        .solve(&graph);
    assert_eq!(
        facts.get(&id("a")).unwrap().witness(BLOCK),
        Some(&"lock_acquire")
    );
}

#[test]
fn e20_an_effect_with_no_witness_is_still_reported() {
    let mut graph = CallGraph::default();
    unresolved(&mut graph, "indirect");
    let facts = permissive::<&'static str>()
        .unknown_callee(PANIC)
        .solve(&graph);
    let summary = facts.get(&id("indirect")).unwrap();
    assert!(summary.contains(PANIC));
    assert_eq!(summary.witness(PANIC), None);
}

#[test]
fn e21_insertion_order_does_not_change_the_result() {
    let mut graph = CallGraph::default();
    calls(&mut graph, "root", &["left", "right"]);
    calls(&mut graph, "left", &["shared"]);
    calls(&mut graph, "right", &["shared"]);
    calls(&mut graph, "shared", &[]);
    let forward = permissive()
        .seed(id("left"), PANIC, Some("m"))
        .seed(id("right"), PANIC, Some("b"))
        .seed(id("shared"), PANIC, Some("y"))
        .solve(&graph);
    let reverse = permissive()
        .seed(id("shared"), PANIC, Some("y"))
        .seed(id("right"), PANIC, Some("b"))
        .seed(id("left"), PANIC, Some("m"))
        .solve(&graph);
    let collect = |facts: &EffectFacts<&'static str>| {
        facts
            .iter()
            .map(|(id, summary)| (*id, summary.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(collect(&forward), collect(&reverse));
    assert_eq!(forward.get(&id("root")).unwrap().witness(PANIC), Some(&"b"));
}

#[test]
fn e22_lookup_of_an_unknown_id_is_fail_closed() {
    let facts = permissive::<&'static str>().solve(&CallGraph::default());
    assert!(facts.intersects(&id("never_seen"), PANIC));
    assert!(facts.intersects(&FunctionId::method(TypeId::local("C"), "m"), BLOCK));
}

#[test]
fn e23_witness_answers_for_the_lowest_queried_bit_present() {
    // MAY_ALLOCATE is bit 0 and MAY_PANIC is bit 5, so a query covering
    // both resolves to the allocation witness.
    let facts = permissive()
        .seed(id("body"), ALLOC, Some("alloc_site"))
        .seed(id("body"), PANIC, Some("panic_site"))
        .solve(&CallGraph::default());
    let summary = facts.get(&id("body")).unwrap();
    assert_eq!(summary.witness(ALLOC.union(PANIC)), Some(&"alloc_site"));
    assert_eq!(summary.witness(PANIC), Some(&"panic_site"));
    assert_eq!(summary.witness(BLOCK), None);
}

#[test]
fn e24_a_diamond_yields_one_summary_with_the_minimum_witness() {
    let mut graph = CallGraph::default();
    calls(&mut graph, "root", &["left", "right"]);
    calls(&mut graph, "left", &["sink"]);
    calls(&mut graph, "right", &["sink"]);
    calls(&mut graph, "sink", &[]);
    let facts = permissive()
        .seed(id("sink"), PANIC, Some("sink_site"))
        .seed(id("right"), PANIC, Some("early_site"))
        .solve(&graph);
    let summary = facts.get(&id("root")).unwrap();
    assert_eq!(summary.effects(), PANIC);
    assert_eq!(summary.witness(PANIC), Some(&"early_site"));
}

#[test]
fn e25_repeated_seeds_for_one_id_union() {
    let facts = permissive::<&'static str>()
        .seed(id("body"), PANIC, None)
        .seed(id("body"), BLOCK, None)
        .solve(&CallGraph::default());
    assert_eq!(effects_of(&facts, "body"), PANIC.union(BLOCK));
}

#[test]
fn e26_cycle_members_finds_self_mutual_and_longer_cycles() {
    let mut graph = CallGraph::default();
    calls(&mut graph, "self_call", &["self_call"]);
    calls(&mut graph, "ping", &["pong"]);
    calls(&mut graph, "pong", &["ping"]);
    calls(&mut graph, "one", &["two"]);
    calls(&mut graph, "two", &["three"]);
    calls(&mut graph, "three", &["one"]);
    calls(&mut graph, "straight", &["leaf"]);
    calls(&mut graph, "leaf", &[]);
    let members = cycle_members(&graph, std::iter::empty());
    for name in ["self_call", "ping", "pong", "one", "two", "three"] {
        assert!(members.contains(&id(name)), "{name}");
    }
    assert!(!members.contains(&id("straight")));
    assert!(!members.contains(&id("leaf")));
}

#[test]
fn e27_cycle_members_does_not_mistake_a_diamond_for_a_cycle() {
    let mut graph = CallGraph::default();
    calls(&mut graph, "root", &["left", "right"]);
    calls(&mut graph, "left", &["sink"]);
    calls(&mut graph, "right", &["sink"]);
    calls(&mut graph, "sink", &[]);
    assert!(cycle_members(&graph, std::iter::empty()).is_empty());
}

#[test]
fn e28_a_deep_chain_does_not_overflow_the_compiler_stack() {
    const DEPTH: usize = 20_000;
    let mut graph = CallGraph::default();
    let names: Vec<String> = (0..DEPTH).map(|step| format!("f{step:06}")).collect();
    for step in 0..DEPTH {
        let targets: Vec<&str> = names
            .get(step + 1)
            .map(|next| vec![next.as_str()])
            .unwrap_or_default();
        calls(&mut graph, &names[step], &targets);
    }
    assert!(cycle_members(&graph, std::iter::empty()).is_empty());
    let facts = permissive::<&'static str>()
        .seed(id(&names[DEPTH - 1]), PANIC, None)
        .solve(&graph);
    assert_eq!(effects_of(&facts, &names[0]), PANIC);
}
