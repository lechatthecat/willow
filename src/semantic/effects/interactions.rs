//! Sparse interaction atoms use the same reachability kernel as runtime bits.
use super::*;

#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) enum InteractionAtom {
    Marker(crate::semantic::ids::TypeId),
    Parameter(FunctionId, u32),
    Unknown,
}

#[cfg(test)]
thread_local! { static ATOM_COMPARISONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
impl Ord for InteractionAtom {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        #[cfg(test)]
        ATOM_COMPARISONS.with(|n| n.set(n.get() + 1));
        use std::cmp::Ordering;
        match (self, other) {
            (Self::Marker(a), Self::Marker(b)) => a.cmp(b),
            (Self::Parameter(a, i), Self::Parameter(b, j)) => (a, i).cmp(&(b, j)),
            (Self::Unknown, Self::Unknown) => Ordering::Equal,
            (Self::Marker(_), _) | (Self::Parameter(..), Self::Unknown) => Ordering::Less,
            _ => Ordering::Greater,
        }
    }
}
impl PartialOrd for InteractionAtom {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone)]
enum Key {
    Runtime(u32, RuntimeEffects),
    Interaction(InteractionAtom),
}

impl Key {
    fn transmitted(&self, mask: RuntimeEffects) -> bool {
        match self {
            Self::Runtime(_, bit) => mask.intersects(*bit),
            Self::Interaction(_) => {
                mask.intersects(RuntimeEffects::MAY_IO.union(RuntimeEffects::IO_CATEGORIES))
            }
        }
    }
}

type Roots<W> = BTreeMap<InteractionAtom, Vec<(usize, Option<W>)>>;

pub(super) fn index_roots<W: Clone + Ord>(
    roots: &mut Roots<W>,
    index: usize,
    summary: &EffectSummary<W>,
) {
    if let Some(atoms) = &summary.interactions {
        for (atom, witness) in atoms.iter() {
            roots
                .entry(atom.clone())
                .or_default()
                .push((index, witness.clone()));
        }
    }
}

/// Root ordering gives each reached node its minimum witness once per key.
/// Generation stamps avoid clearing an F-sized vector for each sparse key.
pub(super) fn propagate<W: Clone + Ord, E>(
    summaries: &mut [EffectSummary<W>],
    callers: &[Vec<(usize, RuntimeEffects)>],
    roots: Roots<W>,
    edge_visits: &mut usize,
    count_queue: bool,
    check: impl Fn() -> Result<(), E>,
) -> Result<(), E> {
    // Collect the fixed legacy seed inventory before borrowing summaries for
    // mutation. No marker-name inventory is scanned for feature-free inputs.
    let runtime: Vec<_> = propagated_bits()
        .map(|(index, bit)| {
            let seeds = summaries
                .iter()
                .enumerate()
                .filter(|(_, s)| s.intersects(bit))
                .map(|(i, s)| (i, s.witness(bit).cloned()))
                .collect();
            (Key::Runtime(index, bit), seeds)
        })
        .collect();
    let mut stamps = vec![0usize; summaries.len()];
    let mut generation = 0;
    let mut solve = |key: Key, seeds: Vec<(usize, Option<W>)>| -> Result<(), E> {
        generation += 1;
        let mut witnesses: Vec<_> = seeds
            .iter()
            .filter_map(|(i, w)| w.as_ref().map(|w| (w.clone(), *i)))
            .collect();
        witnesses.sort();
        let mut work: Vec<_> = seeds.into_iter().map(|(i, _)| i).collect();
        for &i in &work {
            stamps[i] = generation;
        }
        while let Some(callee) = work.pop() {
            check()?;
            #[cfg(test)]
            if count_queue {
                DELTA_QUEUE_POPS.with(|v| v.set(v.get() + 1));
            }
            for &(caller, mask) in &callers[callee] {
                *edge_visits += 1;
                #[cfg(test)]
                REACHABLE_EDGE_VISITS.with(|v| v.set(v.get() + 1));
                if key.transmitted(mask) && stamps[caller] != generation {
                    stamps[caller] = generation;
                    match &key {
                        Key::Runtime(_, bit) => {
                            summaries[caller].add(*bit, None);
                        }
                        Key::Interaction(atom) => {
                            summaries[caller].add_interaction(atom.clone(), None);
                        }
                    }
                    work.push(caller);
                }
            }
        }
        generation += 1;
        for (witness, root) in witnesses {
            if stamps[root] == generation {
                continue;
            }
            stamps[root] = generation;
            work.push(root);
            while let Some(callee) = work.pop() {
                check()?;
                #[cfg(test)]
                if count_queue {
                    DELTA_QUEUE_POPS.with(|v| v.set(v.get() + 1));
                }
                match &key {
                    Key::Runtime(index, _) => {
                        summaries[callee].record_witness(*index, &witness);
                    }
                    Key::Interaction(atom) => {
                        summaries[callee].add_interaction(atom.clone(), Some(&witness));
                    }
                }
                for &(caller, mask) in &callers[callee] {
                    *edge_visits += 1;
                    #[cfg(test)]
                    REACHABLE_EDGE_VISITS.with(|v| v.set(v.get() + 1));
                    if key.transmitted(mask) && stamps[caller] != generation {
                        stamps[caller] = generation;
                        work.push(caller);
                    }
                }
            }
        }
        Ok(())
    };
    for (key, seeds) in runtime {
        solve(key, seeds)?;
    }
    for (atom, seeds) in roots {
        solve(Key::Interaction(atom), seeds)?;
    }
    let _ = count_queue;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantic::{call_graph::CallSites, ids::TypeId};

    #[test]
    fn positive_effect_sparse_cycles_delta_and_persistence() {
        for n in [16usize, 64, 256] {
            let ids: Vec<_> = (0..n)
                .map(|i| FunctionId::free(format!("interaction_cycle_{i:04}")))
                .collect();
            let atom = InteractionAtom::Marker(TypeId::local("cycle_marker"));
            let mut graph = CallGraph::default();
            let mut problem = EffectProblem::<usize>::new().with_interactions();
            for i in 0..n {
                graph.merge(
                    ids[i],
                    CallSites {
                        targets: [ids[(i + 1) % n]].into(),
                        ..Default::default()
                    },
                );
                problem = problem
                    .body(ids[i])
                    .seed_interaction(ids[i], atom.clone(), Some(n - i));
            }
            REACHABLE_EDGE_VISITS.with(|v| v.set(0));
            let cold = problem.clone().solve_reachable(&graph);
            let visits = REACHABLE_EDGE_VISITS.with(|v| v.get());
            assert_eq!(visits, 2 * n);
            assert!(
                cold.iter()
                    .all(|(_, fact)| fact.interaction_witness(&atom) == Some(&1))
            );
            let mut solution = problem.solve_incremental(&graph, None);
            assert_eq!(solution.facts.summaries, cold.summaries);
            // Removing the smallest source must replace its witness throughout
            // the SCC, and removing all sources must clear the marker entirely.
            for changed in [vec![n - 1], (0..n - 1).collect()] {
                let changes = changed
                    .into_iter()
                    .map(|i| {
                        let mut equation = (*solution.equations[&ids[i]]).clone();
                        equation.seed = EffectSummary::default();
                        (ids[i], Some(equation))
                    })
                    .collect();
                solution.apply_delta(changes);
                let expected = EffectProblem::solve_equations_reachable(
                    solution
                        .equations
                        .iter()
                        .map(|(&id, equation)| (id, (**equation).clone()))
                        .collect(),
                );
                assert_eq!(solution.facts.summaries, expected.summaries);
                let bytes = serde_json::to_vec(&solution.store()).unwrap();
                solution = serde_json::from_slice::<StoredEffectSolution<usize>>(&bytes)
                    .unwrap()
                    .restore()
                    .unwrap();
                assert_eq!(solution.facts.summaries, expected.summaries);
            }
            assert!(
                solution
                    .facts
                    .iter()
                    .all(|(_, fact)| fact.interaction_atoms().count() == 0)
            );
            println!("interaction-cycle nodes={n} roots={n} visits={visits} memberships={n}");
        }
    }

    #[test]
    fn positive_effect_sparse_scaling_and_legacy_control() {
        for shape in ["depth", "fanout", "distinct_star", "dense_chain"] {
            for n in [16usize, 64, 256] {
                let count = if shape == "dense_chain" { 64 } else { n };
                let names = if shape == "dense_chain" {
                    n / 4
                } else if shape == "distinct_star" {
                    n - 1
                } else {
                    1
                };
                let ids: Vec<_> = (0..count)
                    .map(|i| FunctionId::free(format!("scaling_{i:04}")))
                    .collect();
                let mut graph = CallGraph::default();
                let mut problem = EffectProblem::<usize>::new()
                    .with_interactions()
                    .external_callee(RuntimeEffects::NONE)
                    .missing_body(RuntimeEffects::NONE);
                for i in 0..count {
                    let targets = if shape == "fanout" || shape == "distinct_star" {
                        if i == 0 {
                            ids[1..].iter().copied().collect()
                        } else {
                            Default::default()
                        }
                    } else {
                        ids.get(i + 1).copied().into_iter().collect()
                    };
                    graph.merge(
                        ids[i],
                        CallSites {
                            targets,
                            ..Default::default()
                        },
                    );
                    problem = problem.body(ids[i]);
                }
                for k in 0..names {
                    let owner = if shape == "distinct_star" {
                        ids[k + 1]
                    } else {
                        ids[count - 1]
                    };
                    problem = problem.seed_interaction(
                        owner,
                        InteractionAtom::Marker(TypeId::local(format!("marker_{k:04}"))),
                        Some(k),
                    );
                }
                ATOM_COMPARISONS.with(|n| n.set(0));
                REACHABLE_EDGE_VISITS.with(|n| n.set(0));
                let facts = problem.solve_reachable(&graph);
                let comparisons = ATOM_COMPARISONS.with(|n| n.get());
                let visits = REACHABLE_EDGE_VISITS.with(|n| n.get());
                let memberships: usize = facts
                    .iter()
                    .map(|(_, summary)| summary.interaction_atoms().count())
                    .sum();
                let edges = count - 1;
                let reached_edges = if shape == "distinct_star" {
                    edges
                } else if shape == "fanout" {
                    1
                } else {
                    edges * names
                };
                assert!(visits <= 2 * reached_edges, "{shape} n={n} visits={visits}");
                assert!(
                    comparisons <= 64 * (memberships + names) * (names.ilog2() as usize + 1),
                    "{shape}: {comparisons}"
                );
                assert_eq!(
                    facts.get(&ids[0]).unwrap().interaction_atoms().count(),
                    names
                );
                let bytes =
                    serde_json::to_vec(&facts.iter().map(|(_, fact)| fact).collect::<Vec<_>>())
                        .unwrap()
                        .len();
                println!(
                    "interaction-scaling shape={shape} nodes={count} names={names} edges={edges} visits={visits} comparisons={comparisons} memberships={memberships} serialized_bytes={bytes}"
                );
            }
        }
        let root = FunctionId::free("legacy_root");
        let leaf = FunctionId::free("legacy_leaf");
        let mut graph = CallGraph::default();
        graph.merge(
            root,
            CallSites {
                targets: [leaf].into(),
                ..Default::default()
            },
        );
        graph.merge(leaf, CallSites::default());
        let problem = EffectProblem::<usize>::new().body(root).body(leaf).seed(
            leaf,
            RuntimeEffects::MAY_IO.union(RuntimeEffects::IO_CONSOLE),
            Some(0),
        );
        let mut baseline = None;
        for unused in [0usize, 64, 512] {
            for i in 0..unused {
                let _ = TypeId::local(format!("unused_marker_{i}"));
            }
            ATOM_COMPARISONS.with(|n| n.set(0));
            REACHABLE_EDGE_VISITS.with(|n| n.set(0));
            let facts = problem.clone().solve_reachable(&graph);
            let result = (
                facts.get(&root).unwrap().clone(),
                REACHABLE_EDGE_VISITS.with(|n| n.get()),
            );
            assert_eq!(ATOM_COMPARISONS.with(|n| n.get()), 0);
            if let Some(baseline) = &baseline {
                assert_eq!(&result, baseline);
            } else {
                baseline = Some(result.clone());
            }
            println!(
                "interaction-legacy unused_names={unused} edge_visits={} marker_comparisons=0",
                result.1
            );
        }
    }
}
