//! One monotone effect fixpoint over the shared call graph.
//!
//! Three analyses used to own three hand-rolled propagation loops: the
//! backend's recoverable-panic pass, the type checker's lock-effect pass behind
//! E2604, and the concurrency pass behind E0810. They agreed on nothing —
//! neither the key space, nor the lattice, nor what a missing fact means — so a
//! rule fixed in one kept surviving in the others.
//!
//! This module owns the propagation. A consumer supplies:
//!
//! * the bodies it claims to have walked,
//! * seed effects for what a body does *itself*, each with a witness it can put
//!   in a diagnostic,
//! * per-callee transmission masks, and
//! * what an edge it cannot see is worth.
//!
//! The lattice is [`RuntimeEffects`], the same one the runtime ABI rows carry,
//! so an edge into a runtime symbol is seeded from
//! [`crate::backend::abi::runtime_symbol`] rather than from a hand-maintained
//! list per analysis.
//!
//! # Fail-closed
//!
//! Every "I cannot see this" knob defaults to [`RuntimeEffects::ALL`]. A missing
//! fact is never read as safe; a consumer that can prove better must say so.
//!
//! # Why no SCC condensation
//!
//! Collapsing each strongly connected component to one summary would be wrong
//! here: transmission masks are per-edge, so two mutually recursive bodies
//! joined by a masked edge must not share a summary. `spawn` is exactly that
//! case — spawning a function creates a Task without suspending the caller, so
//! the edge drops [`RuntimeEffects::MAY_SUSPEND`] in one direction only. The
//! worklist below keeps each edge's mask. [`cycle_members`] still exposes the
//! SCC pass on its own, because "is in a call cycle" is a seed for E0810.

use im::{OrdMap, OrdSet};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;

use crate::semantic::call_graph::CallGraph;
use crate::semantic::ids::FunctionId;

pub use willow_abi::RuntimeEffects;

#[cfg(test)]
thread_local! {
    pub(crate) static DELTA_QUEUE_POPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static REACHABLE_EDGE_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// What one body can do, plus the witness that proves each effect.
///
/// A witness is whatever the consumer needs to point at in a diagnostic: the
/// owning [`FunctionId`], a [`crate::diagnostics::span::Span`], a reason code.
/// Witnesses join by `min`, which makes the result independent of hash
/// iteration order — the property the lock analysis previously hand-rolled as
/// "the lexicographically smallest reachable owner".
///
/// An effect can be set with no witness: `has_unknown` and an unanalyzed callee
/// are real effects with no source location to blame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectSummary<W> {
    effects: RuntimeEffects,
    /// Keyed by effect bit index, never by the bit mask, so one entry is one
    /// effect. Only bits present in `effects` appear.
    witnesses: BTreeMap<u32, W>,
}

impl<W> Default for EffectSummary<W> {
    fn default() -> Self {
        Self {
            effects: RuntimeEffects::NONE,
            witnesses: BTreeMap::new(),
        }
    }
}

impl<W: Clone + Ord> EffectSummary<W> {
    /// A leaf fact: these effects, proven by this witness.
    pub fn new(effects: RuntimeEffects, witness: Option<W>) -> Self {
        let mut summary = Self::default();
        summary.add(effects, witness.as_ref());
        summary
    }

    pub fn effects(&self) -> RuntimeEffects {
        self.effects
    }

    /// True when every effect in `effects` is present.
    pub fn contains(&self, effects: RuntimeEffects) -> bool {
        self.effects.contains(effects)
    }

    /// True when any effect in `effects` is present. This is the predicate a
    /// diagnostic wants: E2604 fires on block *or* suspend, not on both.
    pub fn intersects(&self, effects: RuntimeEffects) -> bool {
        self.effects.intersects(effects)
    }

    pub fn is_empty(&self) -> bool {
        self.effects.is_empty()
    }

    /// The witness for the lowest-numbered effect this summary has in common
    /// with `effects`, if that effect has one.
    pub fn witness(&self, effects: RuntimeEffects) -> Option<&W> {
        let matching = self.effects.intersection(effects);
        propagated_bits()
            .filter(|(_, effect)| matching.contains(*effect))
            .find_map(|(bit, _)| self.witnesses.get(&bit))
    }

    pub(crate) fn remove_effect(&mut self, effect: RuntimeEffects) {
        self.effects = self.effects.difference(effect);
        self.witnesses
            .retain(|&bit, _| !effect.intersects(effect_bit(bit)));
    }
    pub(crate) fn add_effect(&mut self, effect: RuntimeEffects, witness: Option<&W>) {
        self.add(effect, witness);
    }
    /// Union in a leaf fact. Returns whether anything changed, which is what
    /// drives the worklist.
    fn add(&mut self, effects: RuntimeEffects, witness: Option<&W>) -> bool {
        if effects.is_empty() {
            return false;
        }
        let mut changed = !self.effects.contains(effects);
        self.effects = self.effects.union(effects);
        let Some(witness) = witness else {
            return changed;
        };
        for (bit, effect) in propagated_bits() {
            if !effects.contains(effect) {
                continue;
            }
            changed |= self.record_witness(bit, witness);
        }
        changed
    }

    /// Union in a callee's summary through an edge that transmits `mask`.
    fn join(&mut self, other: &Self, mask: RuntimeEffects) -> bool {
        let effects = other.effects.intersection(mask);
        if effects.is_empty() {
            return false;
        }
        let mut changed = !self.effects.contains(effects);
        self.effects = self.effects.union(effects);
        for (bit, witness) in &other.witnesses {
            if !effects.contains(effect_bit(*bit)) {
                continue;
            }
            changed |= self.record_witness(*bit, witness);
        }
        changed
    }

    /// Keep the smaller witness. Monotone: a witness only ever decreases, and
    /// the candidate set is finite, so the fixpoint terminates.
    fn record_witness(&mut self, bit: u32, witness: &W) -> bool {
        match self.witnesses.get(&bit) {
            Some(current) if *current <= *witness => false,
            _ => {
                self.witnesses.insert(bit, witness.clone());
                true
            }
        }
    }
}

/// Decode runtime and compiler-internal witness slots without changing the ABI.
fn effect_bit(index: u32) -> RuntimeEffects {
    if index == RuntimeEffects::BIT_COUNT {
        RuntimeEffects::MAY_CHECKED_PANIC
    } else {
        RuntimeEffects::from_bit(index)
    }
}

/// Runtime effects plus the compiler-internal checked-panic bit and its witness.
fn propagated_bits() -> impl Iterator<Item = (u32, RuntimeEffects)> {
    (0..RuntimeEffects::BIT_COUNT)
        .map(|bit| (bit, RuntimeEffects::from_bit(bit)))
        .chain(std::iter::once((
            RuntimeEffects::BIT_COUNT,
            RuntimeEffects::MAY_CHECKED_PANIC,
        )))
}

/// Every effect that owns a witness slot, including the compiler-internal
/// checked-panic bit. Witness comparisons and size accounting must use this,
/// not `0..BIT_COUNT`, or the checked-panic witness is silently ignored.
pub(crate) fn witnessed_effects() -> impl Iterator<Item = RuntimeEffects> {
    propagated_bits().map(|(_, effect)| effect)
}

/// One effect-propagation problem, ready to [`EffectProblem::solve`].
///
/// Construct with [`EffectProblem::new`], which starts fail-closed, then relax
/// only the knobs the consumer can actually prove.
#[derive(Debug, Clone)]
pub struct EffectProblem<W> {
    bodies: BTreeSet<FunctionId>,
    seeds: BTreeMap<FunctionId, EffectSummary<W>>,
    transmit: BTreeMap<FunctionId, RuntimeEffects>,
    default_transmit: RuntimeEffects,
    external_callee: RuntimeEffects,
    unknown_callee: RuntimeEffects,
    missing_body: RuntimeEffects,
}

impl<W: Clone + Ord> Default for EffectProblem<W> {
    fn default() -> Self {
        Self::new()
    }
}

impl<W: Clone + Ord> EffectProblem<W> {
    /// A problem whose every unknown is worth every effect.
    pub fn new() -> Self {
        Self {
            bodies: BTreeSet::new(),
            seeds: BTreeMap::new(),
            transmit: BTreeMap::new(),
            default_transmit: RuntimeEffects::ALL,
            external_callee: RuntimeEffects::ALL,
            unknown_callee: RuntimeEffects::ALL,
            missing_body: RuntimeEffects::ALL,
        }
    }

    /// Declare that `id` is a body this consumer walked. A declared body with
    /// no node in the call graph was not actually walked, and picks up
    /// [`EffectProblem::missing_body`].
    pub fn body(mut self, id: FunctionId) -> Self {
        self.bodies.insert(id);
        self
    }

    /// Record what `id` does on its own, independent of what it calls.
    /// Repeated seeds for one id union, so a consumer can report a panic
    /// witness and a suspend witness separately.
    pub fn seed(mut self, id: FunctionId, effects: RuntimeEffects, witness: Option<W>) -> Self {
        self.seeds
            .entry(id)
            .or_default()
            .add(effects, witness.as_ref());
        self
    }

    /// Restrict what an edge *into* `callee` carries back to its callers.
    ///
    /// The masked effects still belong to the callee's own summary; they just do
    /// not reach the caller through this call. Each call site's execution mask
    /// further restricts this policy: a spawned callee does not suspend its
    /// caller, while an ordinary call to the same callee still can.
    pub fn transmit(mut self, callee: FunctionId, mask: RuntimeEffects) -> Self {
        self.transmit.insert(callee, mask);
        self
    }

    /// The mask for a callee with no explicit entry. Defaults to
    /// [`RuntimeEffects::ALL`].
    pub fn default_transmit(mut self, mask: RuntimeEffects) -> Self {
        self.default_transmit = mask;
        self
    }

    /// What an edge to an id outside the problem is worth. A consumer with
    /// facts about separately compiled callees should instead
    /// [`EffectProblem::seed`] them as leaves, which is both precise and
    /// self-documenting.
    pub fn external_callee(mut self, effects: RuntimeEffects) -> Self {
        self.external_callee = effects;
        self
    }

    /// What [`crate::semantic::call_graph::CallSites::has_unknown`] is worth:
    /// the body calls something the graph could not name at all.
    pub fn unknown_callee(mut self, effects: RuntimeEffects) -> Self {
        self.unknown_callee = effects;
        self
    }

    /// What a declared body missing from the call graph is worth.
    pub fn missing_body(mut self, effects: RuntimeEffects) -> Self {
        self.missing_body = effects;
        self
    }

    /// Run the fixpoint over `graph`.
    ///
    /// The result covers every declared body, every graph node, and every
    /// seeded id. Iteration is a worklist over reverse edges, so each edge is
    /// revisited only when its callee's summary actually grows.
    pub fn solve(self, graph: &CallGraph) -> EffectFacts<W> {
        self.solve_incremental(graph, None).facts
    }

    /// Non-incremental reachability for consumers needing only a frozen proof.
    /// Process witness roots in ascending order: the first root to reach a node
    /// is its minimum witness, so no later root revisits that node's callers.
    /// With a fixed number of bits this costs O((V + E) log V) time and O(V + E)
    /// space, rather than repeatedly scanning callers after decreasing witnesses.
    pub(crate) fn solve_reachable(self, graph: &CallGraph) -> EffectFacts<W> {
        let mut universe = self.bodies.clone();
        universe.extend(self.seeds.keys().copied());
        universe.extend(graph.ids().copied());
        let nodes: Vec<_> = universe.into_iter().collect();
        let index: HashMap<_, _> = nodes.iter().enumerate().map(|(i, id)| (*id, i)).collect();
        let mut summaries = vec![EffectSummary::default(); nodes.len()];
        let mut callers = vec![Vec::new(); nodes.len()];
        for (i, id) in nodes.iter().enumerate() {
            if let Some(seed) = self.seeds.get(id) {
                summaries[i] = seed.clone();
            }
            let Some(sites) = graph.get(id) else {
                if self.bodies.contains(id) {
                    summaries[i].add(self.missing_body, None);
                }
                continue;
            };
            if sites.has_unknown {
                summaries[i].add(self.unknown_callee, None);
            }
            for target in &sites.targets {
                let mask = self
                    .transmit
                    .get(target)
                    .copied()
                    .unwrap_or(self.default_transmit)
                    .intersection(sites.transmission_mask(target));
                if let Some(&callee) = index.get(target) {
                    callers[callee].push((i, mask));
                } else {
                    summaries[i].add(self.external_callee.intersection(mask), None);
                }
            }
        }
        for (bit_index, bit) in propagated_bits() {
            let mut roots: Vec<_> = summaries
                .iter()
                .enumerate()
                .filter_map(|(i, s)| s.witness(bit).map(|w| (w.clone(), i)))
                .collect();
            roots.sort();
            let mut work: Vec<_> = summaries
                .iter()
                .enumerate()
                .filter_map(|(i, s)| s.intersects(bit).then_some(i))
                .collect();
            let mut seen = vec![false; nodes.len()];
            for &i in &work {
                seen[i] = true;
            }
            while let Some(callee) = work.pop() {
                for &(caller, mask) in &callers[callee] {
                    #[cfg(test)]
                    REACHABLE_EDGE_VISITS.with(|v| v.set(v.get() + 1));
                    if mask.intersects(bit) && !seen[caller] {
                        seen[caller] = true;
                        summaries[caller].add(bit, None);
                        work.push(caller);
                    }
                }
            }
            seen.fill(false);
            for (witness, root) in roots {
                if seen[root] {
                    continue;
                }
                seen[root] = true;
                work.push(root);
                while let Some(callee) = work.pop() {
                    summaries[callee].record_witness(bit_index, &witness);
                    for &(caller, mask) in &callers[callee] {
                        #[cfg(test)]
                        REACHABLE_EDGE_VISITS.with(|v| v.set(v.get() + 1));
                        if mask.intersects(bit) && !seen[caller] {
                            seen[caller] = true;
                            work.push(caller);
                        }
                    }
                }
            }
        }
        EffectFacts {
            summaries: nodes
                .into_iter()
                .zip(summaries.into_iter().map(Arc::new))
                .collect(),
        }
    }

    pub(crate) fn solve_incremental(
        self,
        graph: &CallGraph,
        previous: Option<&EffectSolution<W>>,
    ) -> EffectSolution<W> {
        self.solve_incremental_by(graph, previous, |a, b| a == b)
    }

    pub(crate) fn solve_incremental_by(
        self,
        graph: &CallGraph,
        previous: Option<&EffectSolution<W>>,
        same_seed: impl Fn(&EffectSummary<W>, &EffectSummary<W>) -> bool,
    ) -> EffectSolution<W> {
        let mut universe = self.bodies.clone();
        universe.extend(graph.ids().cloned());
        universe.extend(self.seeds.keys().cloned());
        let known: HashSet<_> = universe.iter().copied().collect();
        let equations: BTreeMap<_, _> = universe
            .iter()
            .map(|&id| {
                let mut seed = self.seeds.get(&id).cloned().unwrap_or_default();
                let mut edges = Vec::new();
                if let Some(sites) = graph.get(&id) {
                    if sites.has_unknown {
                        seed.add(self.unknown_callee, None);
                    }
                    for target in &sites.targets {
                        let mask = self
                            .transmit
                            .get(target)
                            .copied()
                            .unwrap_or(self.default_transmit)
                            .intersection(sites.transmission_mask(target));
                        if known.contains(target) {
                            edges.push((*target, mask));
                        } else {
                            seed.add(self.external_callee.intersection(mask), None);
                        }
                    }
                } else if self.bodies.contains(&id) {
                    seed.add(self.missing_body, None);
                }
                (id, EffectEquation { seed, edges })
            })
            .collect();
        // This compatibility adapter still receives a complete problem. The
        // retained solver below accepts explicit equation deltas; producers can
        // bypass this inventory comparison when they already know dirty owners.
        let compared = equations.len();
        let mut solution = previous.cloned().unwrap_or_else(|| EffectSolution {
            facts: EffectFacts {
                summaries: OrdMap::new(),
            },
            equations: OrdMap::new(),
            callers: OrdMap::new(),
            recomputed: 0,
            compared: 0,
            affected: HashSet::new(),
            witness_facts: OrdSet::new(),
            witness_equations: OrdSet::new(),
        });
        let mut changes = Vec::new();
        for &id in solution.equations.keys() {
            if !equations.contains_key(&id) {
                changes.push((id, None));
            }
        }
        for (id, equation) in equations {
            if !solution.equations.get(&id).is_some_and(|old| {
                old.edges == equation.edges && same_seed(&old.seed, &equation.seed)
            }) {
                changes.push((id, Some(equation)));
            }
        }
        solution.apply_delta(changes);
        solution.compared = compared;
        solution
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EffectEquation<W> {
    pub(crate) seed: EffectSummary<W>,
    pub(crate) edges: Vec<(FunctionId, RuntimeEffects)>,
}
#[derive(Debug)]
pub(crate) struct EffectSolution<W> {
    pub(crate) facts: EffectFacts<W>,
    equations: OrdMap<FunctionId, Arc<EffectEquation<W>>>,
    callers: OrdMap<FunctionId, OrdSet<FunctionId>>,
    pub(crate) affected: HashSet<FunctionId>,
    witness_facts: OrdSet<FunctionId>,
    witness_equations: OrdSet<FunctionId>,
    pub(crate) recomputed: usize,
    /// Equations visited for invalidation, including unchanged equations.
    pub(crate) compared: usize,
}

impl<W: Clone> Clone for EffectSolution<W> {
    fn clone(&self) -> Self {
        Self {
            facts: self.facts.clone(),
            equations: self.equations.clone(),
            callers: self.callers.clone(),
            affected: HashSet::new(),
            witness_facts: self.witness_facts.clone(),
            witness_equations: self.witness_equations.clone(),
            recomputed: 0,
            compared: 0,
        }
    }
}

impl<W: Clone + Ord> EffectSolution<W> {
    pub(crate) fn equation(&self, id: FunctionId) -> Option<&EffectEquation<W>> {
        self.equations.get(&id).map(Arc::as_ref)
    }
    pub(crate) fn prune_unreferenced_leaf(&mut self, id: FunctionId) -> bool {
        if self
            .callers
            .get(&id)
            .is_some_and(|callers| !callers.is_empty())
            || self.equations.get(&id).is_none_or(|e| !e.edges.is_empty())
        {
            return false;
        }
        self.equations.remove(&id);
        self.facts.summaries.remove(&id);
        self.witness_equations.remove(&id);
        self.witness_facts.remove(&id);
        self.affected.insert(id);
        true
    }
    pub(crate) fn reverse_closure(
        &self,
        roots: impl IntoIterator<Item = FunctionId>,
    ) -> HashSet<FunctionId> {
        let mut result: HashSet<_> = roots.into_iter().collect();
        let mut pending: Vec<_> = result.iter().copied().collect();
        while let Some(id) = pending.pop() {
            for &caller in self.callers.get(&id).into_iter().flatten() {
                #[cfg(test)]
                REACHABLE_EDGE_VISITS.with(|v| v.set(v.get() + 1));
                if result.insert(caller) {
                    pending.push(caller);
                }
            }
        }
        result
    }
    /// Apply final equations for changed owners only. A removed callee must also
    /// update its callers' equations (including their external-call seed), as
    /// the equation producer owns external and missing-body policy.
    pub(crate) fn apply_delta(&mut self, changes: Vec<(FunctionId, Option<EffectEquation<W>>)>) {
        self.compared = changes.len();
        let mut dirty = BTreeSet::new();
        let mut pending = VecDeque::new();
        for (id, _) in &changes {
            if dirty.insert(*id) {
                pending.push_back(*id);
            }
        }
        // Follow old edges before removing them: deleted edges and vertices
        // must invalidate witnesses and cycles that depended on them.
        while let Some(id) = pending.pop_front() {
            #[cfg(test)]
            DELTA_QUEUE_POPS.with(|v| v.set(v.get() + 1));
            for &caller in self.callers.get(&id).into_iter().flatten() {
                #[cfg(test)]
                REACHABLE_EDGE_VISITS.with(|v| v.set(v.get() + 1));
                if dirty.insert(caller) {
                    pending.push_back(caller);
                }
            }
        }
        for (id, equation) in changes {
            if let Some(old) = self.equations.remove(&id) {
                for &(callee, _) in &old.edges {
                    #[cfg(test)]
                    REACHABLE_EDGE_VISITS.with(|v| v.set(v.get() + 1));
                    if let Some(callers) = self.callers.get_mut(&callee) {
                        callers.remove(&id);
                        if callers.is_empty() {
                            self.callers.remove(&callee);
                        }
                    }
                }
            }
            if let Some(equation) = equation {
                if equation.seed.witnesses.is_empty() {
                    self.witness_equations.remove(&id);
                } else {
                    self.witness_equations.insert(id);
                }
                for &(callee, _) in &equation.edges {
                    #[cfg(test)]
                    REACHABLE_EDGE_VISITS.with(|v| v.set(v.get() + 1));
                    self.callers.entry(callee).or_default().insert(id);
                }
                self.equations.insert(id, Arc::new(equation));
            } else {
                self.facts.summaries.remove(&id);
                self.witness_equations.remove(&id);
                self.witness_facts.remove(&id);
            }
        }
        // New reverse edges can introduce callers outside the old closure.
        pending.extend(dirty.iter().copied());
        while let Some(id) = pending.pop_front() {
            #[cfg(test)]
            DELTA_QUEUE_POPS.with(|v| v.set(v.get() + 1));
            for &caller in self.callers.get(&id).into_iter().flatten() {
                #[cfg(test)]
                REACHABLE_EDGE_VISITS.with(|v| v.set(v.get() + 1));
                if dirty.insert(caller) {
                    pending.push_back(caller);
                }
            }
        }
        self.affected = dirty.iter().copied().collect();
        dirty.retain(|id| self.equations.contains_key(id));
        self.recomputed = dirty.len();
        // Solve only the affected graph. Unchanged callees are frozen boundary
        // seeds. For each bit, visit witness roots in increasing witness order:
        // the first root reaching a node is its final minimum, including cycles.
        // Thus competing witnesses cannot repeatedly requeue preceding callers.
        let nodes: Vec<_> = dirty.into_iter().collect();
        let index: HashMap<_, _> = nodes.iter().enumerate().map(|(i, id)| (*id, i)).collect();
        let mut summaries: Vec<_> = nodes
            .iter()
            .map(|id| self.equations[id].seed.clone())
            .collect();
        let mut callers = vec![Vec::new(); nodes.len()];
        for (caller, id) in nodes.iter().enumerate() {
            for &(callee, mask) in &self.equations[id].edges {
                #[cfg(test)]
                REACHABLE_EDGE_VISITS.with(|v| v.set(v.get() + 1));
                if let Some(&callee) = index.get(&callee) {
                    callers[callee].push((caller, mask));
                } else {
                    summaries[caller].join(
                        self.facts.summaries.get(&callee).expect("equation callee"),
                        mask,
                    );
                }
            }
        }
        for (bit_index, bit) in propagated_bits() {
            let mut roots: Vec<_> = summaries
                .iter()
                .enumerate()
                .filter_map(|(i, summary)| summary.witness(bit).map(|w| (w.clone(), i)))
                .collect();
            roots.sort();
            let mut work: Vec<_> = summaries
                .iter()
                .enumerate()
                .filter_map(|(i, summary)| summary.intersects(bit).then_some(i))
                .collect();
            let mut seen = vec![false; nodes.len()];
            for &root in &work {
                seen[root] = true;
            }
            while let Some(callee) = work.pop() {
                #[cfg(test)]
                DELTA_QUEUE_POPS.with(|v| v.set(v.get() + 1));
                for &(caller, mask) in &callers[callee] {
                    #[cfg(test)]
                    REACHABLE_EDGE_VISITS.with(|v| v.set(v.get() + 1));
                    if mask.intersects(bit) && !seen[caller] {
                        seen[caller] = true;
                        summaries[caller].add(bit, None);
                        work.push(caller);
                    }
                }
            }
            seen.fill(false);
            for (witness, root) in roots {
                if seen[root] {
                    continue;
                }
                seen[root] = true;
                work.push(root);
                while let Some(callee) = work.pop() {
                    #[cfg(test)]
                    DELTA_QUEUE_POPS.with(|v| v.set(v.get() + 1));
                    summaries[callee].record_witness(bit_index, &witness);
                    for &(caller, mask) in &callers[callee] {
                        #[cfg(test)]
                        REACHABLE_EDGE_VISITS.with(|v| v.set(v.get() + 1));
                        if mask.intersects(bit) && !seen[caller] {
                            seen[caller] = true;
                            work.push(caller);
                        }
                    }
                }
            }
        }
        for (id, summary) in nodes.into_iter().zip(summaries) {
            if summary.witnesses.is_empty() {
                self.witness_facts.remove(&id);
            } else {
                self.witness_facts.insert(id);
            }
            self.facts.summaries.insert(id, Arc::new(summary));
        }
    }
}

/// Version-bound persistence for solved equations. Structured function IDs are
/// stored as entries, not JSON object keys.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct StoredEffectSolution<W> {
    facts: Vec<(FunctionId, StoredEffectSummary<W>)>,
    equations: Vec<StoredEffectEquation<W>>,
}
#[derive(serde::Serialize, serde::Deserialize)]
struct StoredEffectEquation<W> {
    id: FunctionId,
    seed: StoredEffectSummary<W>,
    edges: Vec<(FunctionId, u8)>,
}
#[derive(serde::Serialize, serde::Deserialize)]
struct StoredEffectSummary<W> {
    effects: u8,
    witnesses: BTreeMap<u32, W>,
}
impl<W: Clone> EffectSolution<W> {
    /// Relocate evidence without solving unchanged semantic equations again.
    pub(crate) fn map_witnesses(
        &mut self,
        mut map: impl FnMut(&mut W) -> bool,
    ) -> HashSet<FunctionId> {
        let mut relocated = HashSet::new();
        for &id in &self.witness_facts {
            let mut summary = (*self.facts.summaries[&id]).clone();
            let mut changed = false;
            for witness in summary.witnesses.values_mut() {
                changed |= map(witness);
            }
            if changed {
                self.facts.summaries.insert(id, Arc::new(summary));
                relocated.insert(id);
            }
        }
        for &id in &self.witness_equations {
            let mut seed = self.equations[&id].seed.clone();
            let mut changed = false;
            for witness in seed.witnesses.values_mut() {
                changed |= map(witness);
            }
            if changed {
                let mut equation = (*self.equations[&id]).clone();
                equation.seed = seed;
                self.equations.insert(id, Arc::new(equation));
            }
        }
        relocated
    }

    pub(crate) fn store(&self) -> StoredEffectSolution<W> {
        let summary = |s: &EffectSummary<W>| StoredEffectSummary {
            effects: s.effects.bits(),
            witnesses: s.witnesses.clone(),
        };
        StoredEffectSolution {
            facts: self
                .facts
                .summaries
                .iter()
                .map(|(&id, s)| (id, summary(s)))
                .collect(),
            equations: self
                .equations
                .iter()
                .map(|(&id, e)| StoredEffectEquation {
                    id,
                    seed: summary(&e.seed),
                    edges: e
                        .edges
                        .iter()
                        .map(|&(id, effects)| (id, effects.bits()))
                        .collect(),
                })
                .collect(),
        }
    }
}
impl<W: Clone> StoredEffectSolution<W> {
    pub(crate) fn restore(self) -> anyhow::Result<EffectSolution<W>> {
        fn effects(bits: u8) -> anyhow::Result<RuntimeEffects> {
            let mut value = RuntimeEffects::NONE;
            for bit in 0..RuntimeEffects::BIT_COUNT {
                if bits & (1 << bit) != 0 {
                    value = value.union(RuntimeEffects::from_bit(bit));
                }
            }
            if bits & RuntimeEffects::MAY_CHECKED_PANIC.bits() != 0 {
                value = value.union(RuntimeEffects::MAY_CHECKED_PANIC);
            }
            anyhow::ensure!(value.bits() == bits, "invalid stored effects");
            Ok(value)
        }
        fn summary<W>(s: StoredEffectSummary<W>) -> anyhow::Result<EffectSummary<W>> {
            let value = effects(s.effects)?;
            anyhow::ensure!(
                s.witnesses
                    .keys()
                    .all(|&bit| bit <= RuntimeEffects::BIT_COUNT
                        && value.intersects(effect_bit(bit))),
                "invalid effect witness bit"
            );
            Ok(EffectSummary {
                effects: value,
                witnesses: s.witnesses,
            })
        }
        let mut facts = OrdMap::new();
        for (id, value) in self.facts {
            anyhow::ensure!(
                facts.insert(id, Arc::new(summary(value)?)).is_none(),
                "duplicate effect fact"
            );
        }
        let mut equations = OrdMap::new();
        for StoredEffectEquation { id, seed, edges } in self.equations {
            let edges = edges
                .into_iter()
                .map(|(id, bits)| Ok((id, effects(bits)?)))
                .collect::<anyhow::Result<_>>()?;
            anyhow::ensure!(
                equations
                    .insert(
                        id,
                        Arc::new(EffectEquation {
                            seed: summary(seed)?,
                            edges
                        })
                    )
                    .is_none(),
                "duplicate effect equation"
            );
        }
        anyhow::ensure!(
            facts.keys().eq(equations.keys()),
            "effect solution inventory mismatch"
        );
        let mut callers: OrdMap<_, OrdSet<_>> = OrdMap::new();
        for (&caller, equation) in &equations {
            for &(callee, _) in &equation.edges {
                anyhow::ensure!(equations.contains_key(&callee), "missing equation callee");
                callers.entry(callee).or_default().insert(caller);
            }
        }
        let witness_facts = facts
            .iter()
            .filter_map(|(&id, s)| (!s.witnesses.is_empty()).then_some(id))
            .collect();
        let witness_equations = equations
            .iter()
            .filter_map(|(&id, e)| (!e.seed.witnesses.is_empty()).then_some(id))
            .collect();
        Ok(EffectSolution {
            witness_facts,
            witness_equations,
            affected: HashSet::new(),
            callers,
            facts: EffectFacts { summaries: facts },
            equations,
            recomputed: 0,
            compared: 0,
        })
    }
}

/// The solved summaries, keyed by [`FunctionId`].
#[derive(Debug, Clone)]
pub struct EffectFacts<W> {
    summaries: OrdMap<FunctionId, Arc<EffectSummary<W>>>,
}

impl<W: Clone + Ord> EffectFacts<W> {
    pub fn get(&self, id: &FunctionId) -> Option<&EffectSummary<W>> {
        self.summaries.get(id).map(Arc::as_ref)
    }

    /// Fail-closed lookup: an id with no summary is assumed to do `effects`.
    pub fn intersects(&self, id: &FunctionId, effects: RuntimeEffects) -> bool {
        self.summaries
            .get(id)
            .is_none_or(|summary| summary.intersects(effects))
    }

    pub fn iter(&self) -> impl Iterator<Item = (&FunctionId, &EffectSummary<W>)> {
        self.summaries
            .iter()
            .map(|(id, summary)| (id, summary.as_ref()))
    }

    pub(crate) fn shared(&self, id: &FunctionId) -> Option<&Arc<EffectSummary<W>>> {
        self.summaries.get(id)
    }

    pub fn len(&self) -> usize {
        self.summaries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.summaries.is_empty()
    }
}

/// Every id in `graph` that belongs to a call cycle: a strongly connected
/// component with more than one member, or a node that calls itself.
///
/// This is a graph property rather than an effect, which is why it is a seed
/// helper and not part of the fixpoint. E0810 needs it because unbounded work
/// needs no `while`: `fib(40)` monopolizes a worker with nothing but recursion.
///
/// `extra` contributes nodes that have no call sites of their own but must
/// still be numbered, so an edge to a leaf declared elsewhere is not mistaken
/// for an edge out of the graph.
pub fn cycle_members<'a>(
    graph: &CallGraph,
    extra: impl IntoIterator<Item = &'a FunctionId>,
) -> BTreeSet<FunctionId> {
    let mut universe: BTreeSet<FunctionId> = graph.ids().cloned().collect();
    universe.extend(extra.into_iter().cloned());
    let nodes: Vec<FunctionId> = universe.into_iter().collect();
    let index: HashMap<&FunctionId, usize> = nodes
        .iter()
        .enumerate()
        .map(|(position, id)| (id, position))
        .collect();

    let adjacency: Vec<Vec<usize>> = nodes
        .iter()
        .map(|id| {
            let Some(sites) = graph.get(id) else {
                return Vec::new();
            };
            let mut edges: Vec<usize> = sites
                .targets
                .iter()
                .filter_map(|target| index.get(target).copied())
                .collect();
            edges.sort_unstable();
            edges.dedup();
            edges
        })
        .collect();

    let component = strongly_connected_components(&adjacency);
    let mut component_size = vec![0usize; nodes.len()];
    for &id in &component {
        component_size[id] += 1;
    }

    nodes
        .into_iter()
        .enumerate()
        .filter(|(position, _)| {
            component_size[component[*position]] > 1 || adjacency[*position].contains(position)
        })
        .map(|(_, id)| id)
        .collect()
}

/// Tarjan's strongly-connected components over `adjacency`, returning each
/// node's component index.
///
/// Iterative on purpose: one caller of this exists to catch unbounded
/// recursion, so it must not itself recurse once per call-graph edge and
/// overflow the compiler's own stack on a deeply chained program.
pub fn strongly_connected_components(adjacency: &[Vec<usize>]) -> Vec<usize> {
    const UNVISITED: usize = usize::MAX;
    let node_count = adjacency.len();
    let mut visit_index = vec![UNVISITED; node_count];
    let mut lowlink = vec![0usize; node_count];
    let mut on_stack = vec![false; node_count];
    let mut component = vec![UNVISITED; node_count];
    let mut component_stack: Vec<usize> = Vec::new();
    // (node, index of the next outgoing edge to explore)
    let mut work: Vec<(usize, usize)> = Vec::new();
    let mut next_index = 0usize;
    let mut next_component = 0usize;

    for root in 0..node_count {
        if visit_index[root] != UNVISITED {
            continue;
        }
        visit_index[root] = next_index;
        lowlink[root] = next_index;
        next_index += 1;
        component_stack.push(root);
        on_stack[root] = true;
        work.push((root, 0));

        while let Some((node, edge)) = work.pop() {
            if let Some(&callee) = adjacency[node].get(edge) {
                work.push((node, edge + 1));
                if visit_index[callee] == UNVISITED {
                    visit_index[callee] = next_index;
                    lowlink[callee] = next_index;
                    next_index += 1;
                    component_stack.push(callee);
                    on_stack[callee] = true;
                    work.push((callee, 0));
                } else if on_stack[callee] {
                    lowlink[node] = lowlink[node].min(visit_index[callee]);
                }
                continue;
            }
            // Every edge explored: close `node`, then fold its lowlink into the
            // caller frame that is now on top of the work stack.
            if lowlink[node] == visit_index[node] {
                while let Some(member) = component_stack.pop() {
                    on_stack[member] = false;
                    component[member] = next_component;
                    if member == node {
                        break;
                    }
                }
                next_component += 1;
            }
            if let Some(&(caller, _)) = work.last() {
                lowlink[caller] = lowlink[caller].min(lowlink[node]);
            }
        }
    }

    component
}

#[cfg(test)]
mod tests {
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
                unsupported_initialization: Default::default(),
                call_spans: Default::default(),
                indirect_spans: Default::default(),
                unknown_span: None,
                virtual_spans: Default::default(),
                virtual_calls: Default::default(),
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
                unsupported_initialization: Default::default(),
                call_spans: Default::default(),
                indirect_spans: Default::default(),
                unknown_span: None,
                virtual_spans: Default::default(),
                virtual_calls: Default::default(),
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
                let bytes = serde_json::to_vec(&initial.store()).unwrap();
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
                let make = |effect| {
                    permissive::<&'static str>().seed(id(&names[0]), effect, Some("origin"))
                };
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
}

#[cfg(test)]
mod frozen_proof_tests {
    use super::*;
    use crate::semantic::call_graph::CallSites;

    #[test]
    fn incremental_competing_witnesses_have_bounded_propagation() {
        for n in [8usize, 32, 128] {
            let mut nodes: Vec<_> = (0..n)
                .map(|i| FunctionId::free(format!("competing_caller_{i:04}")))
                .collect();
            nodes.sort();
            let leaves: Vec<_> = (0..n)
                .map(|i| FunctionId::free(format!("competing_leaf_{i:04}")))
                .collect();
            let extra = FunctionId::free("competing_pure_boundary");
            let mut graph = CallGraph::default();
            let mut problem = EffectProblem::<usize>::new()
                .external_callee(RuntimeEffects::NONE)
                .missing_body(RuntimeEffects::NONE);
            for i in 0..n {
                let targets = std::iter::once(leaves[i])
                    .chain(nodes.get(i + 1).copied())
                    .collect();
                graph.merge(
                    nodes[i],
                    CallSites {
                        targets,
                        ..Default::default()
                    },
                );
                graph.merge(leaves[i], CallSites::default());
                problem = problem.body(nodes[i]).body(leaves[i]).seed(
                    leaves[i],
                    RuntimeEffects::MAY_PANIC,
                    Some(n - i),
                );
            }
            graph.merge(extra, CallSites::default());
            problem = problem.body(extra);
            let mut warm = problem.clone().solve_incremental(&graph, None);
            let terminal = nodes[n - 1];
            let mut equation = warm.equation(terminal).unwrap().clone();
            equation.edges.push((extra, RuntimeEffects::ALL));
            DELTA_QUEUE_POPS.with(|v| v.set(0));
            REACHABLE_EDGE_VISITS.with(|v| v.set(0));
            warm.apply_delta(vec![(terminal, Some(equation))]);
            let pops = DELTA_QUEUE_POPS.with(|v| v.get());
            let edges = REACHABLE_EDGE_VISITS.with(|v| v.get());
            graph.merge(
                terminal,
                CallSites {
                    targets: [extra].into(),
                    ..Default::default()
                },
            );
            let cold = problem.solve(&graph);
            for node in &nodes {
                assert_eq!(warm.facts.get(node), cold.get(node));
                assert_eq!(
                    warm.facts
                        .get(node)
                        .unwrap()
                        .witness(RuntimeEffects::MAY_PANIC),
                    Some(&1)
                );
            }
            assert!(pops <= 4 * n, "n={n} pops={pops}");
            assert!(edges <= 8 * n + 1, "n={n} edges={edges}");
            println!("competing-solver size={n} queue_pops={pops} edges={edges}");
        }
    }

    #[test]
    fn effect_contract_reachability_matches_fixpoint_and_bounds_work() {
        let wait = RuntimeEffects::MAY_BLOCK.union(RuntimeEffects::MAY_SUSPEND);
        for shape in ["chain", "cycle", "fanout", "many-roots"] {
            for n in [8, 32, 128, 512] {
                let ids: Vec<_> = (0..n)
                    .map(|i| FunctionId::free(format!("f{i:04}")))
                    .collect();
                let mut graph = CallGraph::default();
                let mut problem = EffectProblem::<usize>::new()
                    .unknown_callee(wait)
                    .external_callee(wait)
                    .missing_body(wait)
                    .default_transmit(wait);
                for i in 0..n {
                    let target = match shape {
                        "fanout" => (i > 0).then_some(ids[0]),
                        "cycle" => Some(ids[(i + 1) % n]),
                        _ => (i > 0).then(|| ids[i - 1]),
                    };
                    graph.merge(
                        ids[i],
                        CallSites {
                            targets: target.into_iter().collect(),
                            has_unknown: i == n / 2,
                            ..Default::default()
                        },
                    );
                    problem = problem.body(ids[i]);
                    if i == 0 || shape == "many-roots" {
                        problem = problem.seed(ids[i], wait, Some(n - i));
                    }
                    if i % 7 == 6 {
                        problem = problem.transmit(ids[i], RuntimeEffects::MAY_BLOCK);
                    }
                }
                let missing = FunctionId::free("missing-body");
                problem = problem.body(missing);
                graph.merge(
                    ids[0],
                    CallSites {
                        targets: [FunctionId::free("external"), missing].into(),
                        ..Default::default()
                    },
                );
                let expected = problem.clone().solve(&graph);
                REACHABLE_EDGE_VISITS.with(|v| v.set(0));
                let actual = problem.solve_reachable(&graph);
                assert_eq!(expected.summaries, actual.summaries, "{shape} {n}");
                let visits = REACHABLE_EDGE_VISITS.with(|v| v.get());
                let edges = graph
                    .iter()
                    .map(|(_, sites)| sites.targets.len())
                    .sum::<usize>();
                assert!(visits <= 4 * edges, "{shape} {n}: {visits} > {}", 4 * edges);
                println!("contract-solver shape={shape} nodes={n} edges={edges} visits={visits}");
            }
        }
    }
}
