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
//! # Component ordering
//!
//! Components run bottom-up, with early cutoff at unchanged summaries. Members
//! of a recursive component still have separate facts: transmission masks are
//! per-edge (a spawn drops suspension in one direction). The local component
//! solver preserves those masks instead of assigning one union to every member.

mod interactions;
mod maps;
pub(crate) use interactions::InteractionAtom;
pub(crate) use maps::{Map as FactMap, Set as FactSet};
use maps::{Map as OrdMap, Set as OrdSet};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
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
    #[expect(
        clippy::box_collection,
        reason = "Keep the absent sparse domain to one word in every legacy summary"
    )]
    interactions: Option<Box<BTreeMap<InteractionAtom, Option<W>>>>,
    /// Keyed by effect bit index, never by the bit mask, so one entry is one
    /// effect. Only bits present in `effects` appear.
    witnesses: BTreeMap<u32, W>,
    /// Effects a published contract summary establishes only as a bound over
    /// function values it could not narrow. A consumer in another solve must
    /// not read their witnesses as proof. The fixpoint itself never sets or
    /// reads this, and stored summaries do not carry it.
    bounded: RuntimeEffects,
}

impl<W: serde::Serialize> serde::Serialize for EffectSummary<W> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let Some(atoms) = &self.interactions {
            serde::Serialize::serialize(
                &(
                    self.effects.bits(),
                    &self.witnesses,
                    atoms.iter().collect::<Vec<_>>(),
                ),
                serializer,
            )
        } else {
            serde::Serialize::serialize(&(self.effects.bits(), &self.witnesses), serializer)
        }
    }
}
impl<'de, W: serde::Deserialize<'de>> serde::Deserialize<'de> for EffectSummary<W> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        type Extended<W> = (u16, BTreeMap<u32, W>, Vec<(InteractionAtom, Option<W>)>);
        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum Wire<W> {
            Extended(Extended<W>),
            Legacy((u16, BTreeMap<u32, W>)),
        }
        let (bits, witnesses, interactions) = match Wire::deserialize(deserializer)? {
            Wire::Legacy((bits, witnesses)) => (bits, witnesses, None),
            Wire::Extended((bits, witnesses, atoms)) => {
                (bits, witnesses, Some(Box::new(atoms.into_iter().collect())))
            }
        };
        let effects = stored_effect_bits(bits).map_err(serde::de::Error::custom)?;
        if !witnesses
            .keys()
            .all(|&bit| bit < RuntimeEffects::BIT_COUNT && effects.intersects(effect_bit(bit)))
        {
            return Err(serde::de::Error::custom("invalid effect witness bit"));
        }
        Ok(Self {
            effects,
            interactions,
            witnesses,
            bounded: RuntimeEffects::NONE,
        })
    }
}
pub(crate) fn stored_effect_bits(bits: u16) -> anyhow::Result<RuntimeEffects> {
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
pub(crate) mod effect_bits_wire {
    use super::*;
    pub(crate) fn serialize<S: serde::Serializer>(
        value: &RuntimeEffects,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_u16(value.bits())
    }
    pub(crate) fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<RuntimeEffects, D::Error> {
        let bits = serde::Deserialize::deserialize(deserializer)?;
        stored_effect_bits(bits).map_err(serde::de::Error::custom)
    }
}

impl<W> Default for EffectSummary<W> {
    fn default() -> Self {
        Self {
            effects: RuntimeEffects::NONE,
            interactions: None,
            witnesses: BTreeMap::new(),
            bounded: RuntimeEffects::NONE,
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

    pub(crate) fn interaction_atoms(&self) -> impl Iterator<Item = (&InteractionAtom, &Option<W>)> {
        self.interactions.iter().flat_map(|atoms| atoms.iter())
    }

    pub(crate) fn interaction_witness(&self, atom: &InteractionAtom) -> Option<&W> {
        self.interactions.as_ref()?.get(atom)?.as_ref()
    }

    pub(crate) fn add_interaction(&mut self, atom: InteractionAtom, witness: Option<&W>) -> bool {
        use std::collections::btree_map::Entry;
        let atoms = self.interactions.get_or_insert_with(Default::default);
        match atoms.entry(atom) {
            Entry::Vacant(entry) => {
                entry.insert(witness.cloned());
                true
            }
            Entry::Occupied(mut entry) => {
                if let Some(witness) = witness
                    && entry.get().as_ref().is_none_or(|old| witness < old)
                {
                    entry.insert(Some(witness.clone()));
                    true
                } else {
                    false
                }
            }
        }
    }

    pub(crate) fn replace_interactions(&mut self, public: &Self) {
        let domain = RuntimeEffects::MAY_IO.union(RuntimeEffects::IO_CATEGORIES);
        self.effects = self.effects.difference(domain);
        self.witnesses
            .retain(|&bit, _| !domain.intersects(effect_bit(bit)));
        self.interactions = None;
        self.join(public, domain);
    }

    fn has_witnesses(&self) -> bool {
        !self.witnesses.is_empty() || self.interaction_atoms().any(|(_, w)| w.is_some())
    }

    pub fn effects(&self) -> RuntimeEffects {
        self.effects
    }

    /// The published effects that are a bound rather than a proof.
    pub(crate) fn bounded(&self) -> RuntimeEffects {
        self.bounded
    }

    pub(crate) fn with_bounded(mut self, bounded: RuntimeEffects) -> Self {
        self.bounded = bounded.intersection(self.effects);
        self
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
        self.effects.is_empty() && self.interactions.is_none()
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
        self.bounded = self.bounded.difference(effect);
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
    pub(crate) fn join(&mut self, other: &Self, mask: RuntimeEffects) -> bool {
        let effects = other.effects.intersection(mask);
        let mut changed = false;
        if mask.intersects(RuntimeEffects::MAY_IO.union(RuntimeEffects::IO_CATEGORIES)) {
            for (atom, witness) in other.interaction_atoms() {
                changed |= self.add_interaction(atom.clone(), witness.as_ref());
            }
        }
        if effects.is_empty() {
            return changed;
        }
        changed |= !self.effects.contains(effects);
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
    if index == 7 {
        RuntimeEffects::MAY_CHECKED_PANIC
    } else {
        RuntimeEffects::from_bit(index)
    }
}

fn propagated_bits() -> impl Iterator<Item = (u32, RuntimeEffects)> {
    (0..RuntimeEffects::BIT_COUNT).map(|bit| (bit, effect_bit(bit)))
}

/// Every effect that owns a witness slot, including the compiler-internal
/// checked-panic bit. Witness comparisons and size accounting must use this,
/// not runtime-only enumeration, which excludes checked panic.
pub(crate) fn witnessed_effects() -> impl Iterator<Item = RuntimeEffects> {
    propagated_bits().map(|(_, effect)| effect)
}

/// One effect-propagation problem, ready to [`EffectProblem::solve`].
///
/// Construct with [`EffectProblem::new`], which starts fail-closed, then relax
/// only the knobs the consumer can actually prove.
#[derive(Debug, Clone)]
pub struct EffectProblem<W> {
    interactions_enabled: bool,
    published: BTreeMap<FunctionId, EffectSummary<W>>,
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
            interactions_enabled: false,
            published: BTreeMap::new(),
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
    pub(crate) fn publish(mut self, id: FunctionId, summary: EffectSummary<W>) -> Self {
        self.interactions_enabled = true;
        self.published.insert(id, summary);
        self
    }

    pub(crate) fn with_interactions(mut self) -> Self {
        self.interactions_enabled = true;
        self
    }

    pub(crate) fn seed_interaction(
        mut self,
        id: FunctionId,
        atom: InteractionAtom,
        witness: Option<W>,
    ) -> Self {
        self.interactions_enabled = true;
        self.seeds
            .entry(id)
            .or_default()
            .add_interaction(atom, witness.as_ref());
        self
    }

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
        Self::solve_equations_reachable(self.equations(graph))
    }

    pub(crate) fn solve_equations_reachable(
        equations: BTreeMap<FunctionId, EffectEquation<W>>,
    ) -> EffectFacts<W> {
        let nodes: Vec<_> = equations.keys().copied().collect();
        let index: HashMap<_, _> = nodes.iter().enumerate().map(|(i, id)| (*id, i)).collect();
        let mut roots = BTreeMap::new();
        let mut summaries: Vec<_> = equations
            .values()
            .enumerate()
            .map(|(i, e)| {
                interactions::index_roots(&mut roots, i, &e.seed);
                e.seed.clone()
            })
            .collect();
        let mut callers = vec![Vec::new(); nodes.len()];
        for (i, equation) in equations.values().enumerate() {
            for (target, mask) in &equation.edges {
                if let Some(&callee) = index.get(target) {
                    callers[callee].push((i, *mask));
                } else {
                    summaries[i].add(
                        RuntimeEffects::ALL
                            .union(RuntimeEffects::MAY_CHECKED_PANIC)
                            .intersection(*mask),
                        None,
                    );
                }
            }
        }
        interactions::propagate(&mut summaries, &callers, roots, &mut 0, false, || {
            Ok::<_, std::convert::Infallible>(())
        })
        .expect("infallible reachability");
        EffectFacts {
            summaries: nodes
                .into_iter()
                .zip(summaries.into_iter().map(Arc::new))
                .collect(),
            equations: OrdMap::new(),
        }
    }

    pub(crate) fn equations(&self, graph: &CallGraph) -> BTreeMap<FunctionId, EffectEquation<W>> {
        let mut universe = self.bodies.clone();
        universe.extend(graph.ids().cloned());
        universe.extend(self.seeds.keys().cloned());
        let known: HashSet<_> = universe.iter().copied().collect();
        universe
            .iter()
            .map(|&id| {
                let mut seed = self.seeds.get(&id).cloned().unwrap_or_default();
                let mut edges = Vec::new();
                if let Some(sites) = graph.get(&id) {
                    if sites.has_unknown {
                        let mask = sites.unknown_mask();
                        seed.add(self.unknown_callee.intersection(mask), None);
                        if self.interactions_enabled
                            && mask.intersects(
                                RuntimeEffects::MAY_IO.union(RuntimeEffects::IO_CATEGORIES),
                            )
                        {
                            seed.add_interaction(InteractionAtom::Unknown, None);
                        }
                    }
                    for target in &sites.targets {
                        let mut mask = self
                            .transmit
                            .get(target)
                            .copied()
                            .unwrap_or(self.default_transmit)
                            .intersection(sites.transmission_mask(target));
                        if let Some(public) = self.published.get(target) {
                            seed.join(public, mask);
                            mask = mask.difference(
                                RuntimeEffects::MAY_IO.union(RuntimeEffects::IO_CATEGORIES),
                            );
                        }
                        if known.contains(target) {
                            edges.push((*target, mask));
                        } else {
                            seed.add(self.external_callee.intersection(mask), None);
                            if self.interactions_enabled
                                && mask.intersects(
                                    RuntimeEffects::MAY_IO.union(RuntimeEffects::IO_CATEGORIES),
                                )
                            {
                                seed.add_interaction(InteractionAtom::Unknown, None);
                            }
                        }
                    }
                } else if self.bodies.contains(&id) {
                    seed.add(self.missing_body, None);
                    if self.interactions_enabled {
                        seed.add_interaction(InteractionAtom::Unknown, None);
                    }
                }
                (id, EffectEquation { seed, edges })
            })
            .collect()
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
        let equations = self.equations(graph);
        // This compatibility adapter still receives a complete problem. The
        // retained solver below accepts explicit equation deltas; producers can
        // bypass this inventory comparison when they already know dirty owners.
        let compared = equations.len();
        let mut solution = previous.cloned().unwrap_or_default();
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
    components: Arc<EffectComponents>,
    // Sparse rank permutation over the cold SCCs. Most edits retain the
    // original postorder and allocate no overlay entries.
    ranks: OrdMap<usize, usize>,
    topology_dirty: bool,
    pub(crate) recomputed: usize,
    /// Equations visited for invalidation, including unchanged equations.
    pub(crate) compared: usize,
}

/// Immutable topology, shared across seed-only revisions. Rebuilt only when
/// vertices or transmission edges change; no transitive caller sets are kept.
#[derive(Debug, Default, Clone)]
struct EffectComponents {
    cold: Arc<ColdComponents>,
    patch: Option<Box<ComponentPatch>>,
}
#[derive(Debug, Default)]
struct ColdComponents {
    by_function: HashMap<FunctionId, usize>,
    members: Vec<Vec<FunctionId>>,
}

#[derive(Debug, Default, Clone)]
struct ComponentPatch {
    changed: OrdMap<FunctionId, Option<usize>>,
    members: OrdMap<usize, Arc<Vec<FunctionId>>>,
    next: usize,
}
impl EffectComponents {
    fn new<W: Clone>(equations: &OrdMap<FunctionId, Arc<EffectEquation<W>>>) -> Self {
        let nodes: Vec<_> = equations.keys().copied().collect();
        let index: HashMap<_, _> = nodes.iter().enumerate().map(|(i, id)| (*id, i)).collect();
        let adjacency: Vec<Vec<_>> = nodes
            .iter()
            .map(|id| {
                equations[id]
                    .edges
                    .iter()
                    .map(|(callee, _)| {
                        #[cfg(test)]
                        REACHABLE_EDGE_VISITS.with(|v| v.set(v.get() + 1));
                        index[callee]
                    })
                    .collect()
            })
            .collect();
        let groups = strongly_connected_components(&adjacency);
        let mut members = vec![Vec::new(); groups.iter().max().map_or(0, |n| n + 1)];
        let mut by_function = HashMap::with_capacity(nodes.len());
        for (id, group) in nodes.into_iter().zip(groups) {
            members[group].push(id);
            by_function.insert(id, group);
        }
        Self {
            cold: Arc::new(ColdComponents {
                by_function,
                members,
            }),
            patch: None,
        }
    }
    fn group(&self, id: &FunctionId) -> Option<&usize> {
        if let Some(entry) = self.patch.as_ref().and_then(|p| p.changed.get(id)) {
            return entry.as_ref();
        }
        self.cold.by_function.get(id)
    }
    fn nodes(&self, group: usize) -> &[FunctionId] {
        if group < self.cold.members.len() {
            &self.cold.members[group]
        } else {
            &self.patch.as_ref().expect("repaired component").members[&group]
        }
    }
}

impl<W> Default for EffectSolution<W> {
    fn default() -> Self {
        Self {
            facts: EffectFacts {
                summaries: OrdMap::new(),
                equations: OrdMap::new(),
            },
            equations: OrdMap::new(),
            callers: OrdMap::new(),
            recomputed: 0,
            compared: 0,
            affected: HashSet::new(),
            witness_facts: OrdSet::new(),
            witness_equations: OrdSet::new(),
            components: Arc::default(),
            ranks: OrdMap::new(),
            topology_dirty: false,
        }
    }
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
            components: Arc::clone(&self.components),
            ranks: self.ranks.clone(),
            topology_dirty: self.topology_dirty,
            recomputed: 0,
            compared: 0,
        }
    }
}

impl<W: Clone + Ord> EffectSolution<W> {
    pub(crate) fn has_readers(&self, id: FunctionId) -> bool {
        self.callers
            .get(&id)
            .is_some_and(|readers| !readers.is_empty())
    }

    pub(crate) fn equation(&self, id: FunctionId) -> Option<&EffectEquation<W>> {
        self.equations.get(&id).map(Arc::as_ref)
    }
    /// The solved facts together with the equations they came from, so a
    /// consumer can read [`EffectFacts::own`]. Both maps are shared.
    pub(crate) fn published(&self) -> EffectFacts<W> {
        EffectFacts {
            summaries: self.facts.summaries.clone(),
            equations: self.equations.clone(),
        }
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
        self.topology_dirty = true;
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

    pub(crate) fn component_rank(&self, id: FunctionId) -> Option<usize> {
        Some(self.rank(*self.components.group(&id)?))
    }

    pub(crate) fn recursive_members(&self, id: FunctionId) -> Option<&[FunctionId]> {
        let members = self.components.nodes(*self.components.group(&id)?);
        (members.len() > 1 || self.equations[&id].edges.iter().any(|(t, _)| *t == id))
            .then_some(members)
    }

    // Only one owner's outgoing edges changed. Every peer still has a path
    // to that owner, so one restricted forward walk suffices to detect a split.
    fn splits_component(&self, id: FunctionId, group: usize, next: &EffectEquation<W>) -> bool {
        let members = self.components.nodes(group);
        if members.len() == 1 {
            return false;
        }
        let local = |target: &FunctionId| self.components.group(target) == Some(&group);
        let targets: HashSet<_> = next.edges.iter().map(|(t, _)| *t).filter(local).collect();
        if self.equations[&id]
            .edges
            .iter()
            .all(|(t, _)| !local(t) || targets.contains(t))
        {
            return false;
        }
        let mut reached = HashSet::from([id]);
        let mut pending: Vec<_> = targets.into_iter().collect();
        while let Some(member) = pending.pop() {
            if reached.insert(member) {
                pending.extend(
                    self.equations[&member]
                        .edges
                        .iter()
                        .map(|(t, _)| *t)
                        .filter(local),
                );
            }
        }
        reached.len() != members.len()
    }
    fn rank(&self, group: usize) -> usize {
        self.ranks.get(&group).copied().unwrap_or(group)
    }

    /// An imported function first referenced by an edit is a terminal
    /// equation in this unit. Install it below every ranked component without
    /// copying the cold SCC index. Its local readers still use normal edges.
    pub(crate) fn admit_leaf(&mut self, id: FunctionId, from: &Self) -> bool {
        if self.equations.contains_key(&id) {
            return true;
        }
        let Some(eq) = from.equations.get(&id).filter(|eq| eq.edges.is_empty()) else {
            return false;
        };
        self.equations.insert(id, Arc::clone(eq));
        self.facts.summaries.insert(id, Arc::new(eq.seed.clone()));
        if eq.seed.has_witnesses() {
            self.witness_equations.insert(id);
            self.witness_facts.insert(id);
        }
        true
    }

    /// Repair callee-before-caller order for a single changed owner. Search
    /// only within the violated interval. A cycle changes the helper recursion
    /// proof and needs a fresh SCC producer. Unrelated vertices keep their ranks.
    pub(crate) fn order_replacement(&mut self, id: FunctionId, next: &EffectEquation<W>) -> bool {
        let Some(&caller) = self.components.group(&id) else {
            return false;
        };
        // A singleton can acquire or lose a self-edge without changing
        // membership. Its recursion witness is part of the helper delta.
        if self.splits_component(id, caller, next) {
            return false;
        }
        // All new edges share the same caller. Visit the union of their
        // forward cones and the caller's reverse cone once, before assigning
        // any new ranks. A path back to the caller would merge components.
        let low = self.rank(caller);
        let mut high = low;
        let mut pending = Vec::new();
        let mut visits = next.edges.len();
        let record = |count| {
            crate::query_stats::add(crate::query_stats::Counter::EffectEdges, count);
            #[cfg(test)]
            REACHABLE_EDGE_VISITS.with(|v| v.set(v.get() + count));
        };
        for &(target, _) in &next.edges {
            let Some(&callee) = self.components.group(&target) else {
                if self
                    .equations
                    .get(&target)
                    .is_some_and(|e| e.edges.is_empty())
                {
                    continue;
                }
                record(visits);
                return false;
            };
            let rank = self.rank(callee);
            if rank > low {
                high = high.max(rank);
                pending.push(callee);
            }
        }
        if pending.is_empty() {
            record(visits);
            return true;
        }
        let mut before = HashSet::new();
        while let Some(group) = pending.pop() {
            if group == caller {
                record(visits);
                return false;
            }
            if self.rank(group) < low || !before.insert(group) {
                continue;
            }
            for node in self.components.nodes(group) {
                for (child, _) in &self.equations[node].edges {
                    visits += 1;
                    if let Some(&component) = self.components.group(child) {
                        pending.push(component);
                    }
                }
            }
        }
        let mut after = HashSet::new();
        pending.push(caller);
        while let Some(group) = pending.pop() {
            if self.rank(group) > high || !after.insert(group) {
                continue;
            }
            for node in self.components.nodes(group) {
                for reader in self.callers.get(node).into_iter().flatten() {
                    visits += 1;
                    pending.push(*self.components.group(reader).expect("ranked reader"));
                }
            }
        }
        record(visits);
        // Stable relative order within each cone preserves all internal
        // edges. Forward nodes move only down, reverse nodes only up.
        let mut ordered: Vec<_> = before
            .iter()
            .chain(&after)
            .map(|&group| (self.rank(group), group))
            .collect();
        ordered.sort_unstable();
        let nodes = ordered
            .iter()
            .filter(|(_, g)| before.contains(g))
            .chain(ordered.iter().filter(|(_, g)| after.contains(g)));
        for (&(_, group), &(rank, _)) in nodes.zip(&ordered) {
            if group == rank {
                self.ranks.remove(&group);
            } else {
                self.ranks.insert(group, rank);
            }
        }
        true
    }

    /// Apply final equations for changed owners only. A removed callee must also
    /// update its callers' equations (including their external-call seed), as
    /// the equation producer owns external and missing-body policy.
    pub(crate) fn apply_delta(&mut self, changes: Vec<(FunctionId, Option<EffectEquation<W>>)>) {
        let Ok(()) = self.apply_equations(changes, false, || Ok::<_, std::convert::Infallible>(()));
    }

    /// Only for a disposable overlay. Cancellation can leave a partial
    /// solution, which the caller must discard together with the candidate.
    pub(crate) fn apply_region<E>(
        &mut self,
        mut changes: Vec<(FunctionId, Option<EffectEquation<W>>)>,
        check: impl Fn() -> Result<(), E> + Copy,
    ) -> Result<(), E> {
        // Bounds and their shared wildcard nodes have no source owner. Drop
        // them only after accounting for all incoming edges in this revision.
        let mut usage = HashMap::<FunctionId, isize>::new();
        for (id, next) in &changes {
            check()?;
            for (eq, delta) in [(self.equation(*id), -1), (next.as_ref(), 1)] {
                for &(callee, _) in eq.into_iter().flat_map(|eq| &eq.edges) {
                    if matches!(
                        callee.synthetic_kind(),
                        crate::qualified_name::SyntheticKind::Indirect { .. }
                    ) {
                        *usage.entry(callee).or_insert_with(|| {
                            self.callers.get(&callee).map_or(0, |c| c.len() as isize)
                        }) += delta;
                    }
                }
            }
        }
        let mut orphaned: Vec<_> = usage
            .iter()
            .filter_map(|(&id, &count)| (count == 0).then_some(id))
            .collect();
        while let Some(id) = orphaned.pop() {
            check()?;
            let Some(eq) = self.equation(id) else {
                continue;
            };
            for &(target, _) in &eq.edges {
                if matches!(
                    target.synthetic_kind(),
                    crate::qualified_name::SyntheticKind::Indirect { .. }
                ) {
                    let n = usage.entry(target).or_insert_with(|| {
                        self.callers.get(&target).map_or(0, |v| v.len() as isize)
                    });
                    *n -= 1;
                    if *n == 0 {
                        orphaned.push(target);
                    }
                }
            }
            changes.push((id, None));
        }
        self.apply_equations(changes, true, check)
    }

    // Every path newly joining or leaving a cycle goes through a changed
    // equation. Its old peers and the new reverse closure form a closed
    // partition with no incoming edges. Give its SCCs fresh ranks above
    // their unchanged boundary. Old ranks outside the partition stay valid.
    fn repartition<E>(
        &mut self,
        roots: &HashSet<FunctionId>,
        check: impl Fn() -> Result<(), E>,
    ) -> Result<(), E> {
        let mut nodes = Vec::new();
        let mut positions = HashMap::new();
        let mut pending: Vec<_> = roots.iter().copied().collect();
        let mut edges = 0;
        while let Some(id) = pending.pop() {
            check()?;
            if positions.contains_key(&id) || !self.equations.contains_key(&id) {
                continue;
            }
            positions.insert(id, nodes.len());
            nodes.push(id);
            if let Some(callers) = self.callers.get(&id) {
                for caller in callers.iter() {
                    check()?;
                    pending.push(*caller);
                    edges += 1;
                }
            }
        }
        let graph: Vec<Vec<_>> = nodes
            .iter()
            .map(|id| {
                let equation = &self.equations[id];
                edges += equation.edges.len();
                equation
                    .edges
                    .iter()
                    .filter_map(|(to, _)| positions.get(to).copied())
                    .collect()
            })
            .collect();
        crate::query_stats::add(crate::query_stats::Counter::EffectEdges, edges);
        crate::query_stats::query_cache(|| {
            serde_json::json!({"component_repair":{"nodes":nodes.len(),"edges":edges}}).to_string()
        });
        check()?;
        let groups = strongly_connected_components(&graph);
        check()?;
        let mut members = vec![Vec::new(); groups.iter().max().map_or(0, |n| n + 1)];
        let components = Arc::make_mut(&mut self.components);
        let start = components.cold.members.len();
        let patch = components.patch.get_or_insert_with(|| {
            Box::new(ComponentPatch {
                next: start,
                ..Default::default()
            })
        });
        for id in nodes.iter().chain(roots) {
            check()?;
            if let Some(Some(old)) = patch.changed.remove(id) {
                patch.members.remove(&old);
                self.ranks.remove(&old);
            } else if let Some(old) = components.cold.by_function.get(id) {
                self.ranks.remove(old);
            }
            if !self.equations.contains_key(id) && components.cold.by_function.contains_key(id) {
                patch.changed.insert(*id, None);
            }
        }
        for (id, g) in nodes.into_iter().zip(groups) {
            members[g].push(id);
            patch.changed.insert(id, Some(patch.next + g));
        }
        for mut group in members {
            group.sort_unstable();
            patch.members.insert(patch.next, Arc::new(group));
            patch.next += 1;
        }
        Ok(())
    }

    fn apply_equations<E>(
        &mut self,
        changes: Vec<(FunctionId, Option<EffectEquation<W>>)>,
        retained: bool,
        check: impl Fn() -> Result<(), E> + Copy,
    ) -> Result<(), E> {
        self.compared = changes.len();
        self.recomputed = 0;
        self.affected.clear();
        if changes.is_empty() {
            return Ok(());
        }
        let mut edge_visits = 0;
        let mut roots = HashSet::new();
        let mut topology_changed = self.topology_dirty;
        let single = changes.len() == 1;
        for (id, equation) in changes {
            check()?;
            roots.insert(id);
            // New imported leaves have no SCC slot. Update their fact here
            // and start the ranked worklist at their immediate readers.
            if !self.components.cold.members.is_empty()
                && self.components.group(&id).is_none()
                && let Some(next) = &equation
                && next.edges.is_empty()
                && self.equations.contains_key(&id)
            {
                self.facts.summaries.insert(id, Arc::new(next.seed.clone()));
                if !next.seed.has_witnesses() {
                    self.witness_facts.remove(&id);
                } else {
                    self.witness_facts.insert(id);
                }
                self.recomputed += 1;
                self.affected.insert(id);
                roots.extend(
                    self.callers
                        .get(&id)
                        .into_iter()
                        .flatten()
                        .inspect(|_| edge_visits += 1)
                        .copied(),
                );
            }
            // Callers of deleted nodes must be reconsidered even if the old
            // component splits. The producer also replaces their equations.
            if equation.is_none() {
                roots.extend(
                    self.callers
                        .get(&id)
                        .into_iter()
                        .flatten()
                        .inspect(|_| edge_visits += 1)
                        .copied(),
                );
            }
            let old = self.equations.get(&id);
            topology_changed |= match (old, &equation) {
                (Some(old), Some(new)) => self.component_order_changes(id, old, new, single),
                (None, None) => false,
                _ => true,
            };
            if let Some(old) = self.equations.remove(&id) {
                for &(callee, _) in &old.edges {
                    edge_visits += 1;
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
                if !equation.seed.has_witnesses() {
                    self.witness_equations.remove(&id);
                } else {
                    self.witness_equations.insert(id);
                }
                for &(callee, _) in &equation.edges {
                    edge_visits += 1;
                    #[cfg(test)]
                    REACHABLE_EDGE_VISITS.with(|v| v.set(v.get() + 1));
                    self.callers.entry(callee).or_default().insert(id);
                }
                self.equations.insert(id, Arc::new(equation));
            } else {
                self.facts.summaries.remove(&id);
                self.witness_equations.remove(&id);
                self.witness_facts.remove(&id);
                self.affected.insert(id);
            }
        }
        if topology_changed {
            let previous_groups: HashSet<_> = roots
                .iter()
                .filter_map(|id| self.components.group(id).copied())
                .collect();
            for group in previous_groups {
                roots.extend(self.components.nodes(group).iter().copied());
            }
            if retained && !self.topology_dirty {
                self.repartition(&roots, check)?;
            } else {
                self.ranks = OrdMap::new();
                self.topology_dirty = false;
                self.components = Arc::new(EffectComponents::new(&self.equations));
            }
        }
        let components = Arc::clone(&self.components);
        let mut pending: BTreeSet<_> = roots
            .iter()
            .filter_map(|id| components.group(id).copied())
            .map(|group| (self.rank(group), group))
            .collect();
        // Tarjan numbers components in callee-before-caller order. A component
        // enters this queue at most once, after all changed boundary inputs.
        while let Some((rank, component)) = pending.pop_first() {
            check()?;
            let nodes = components.nodes(component);
            self.recomputed += nodes.len();
            #[cfg(test)]
            DELTA_QUEUE_POPS.with(|v| v.set(v.get() + nodes.len()));
            let summaries = self.solve_component(nodes, &mut edge_visits, check)?;
            for (&id, summary) in nodes.iter().zip(summaries) {
                check()?;
                if self
                    .facts
                    .summaries
                    .get(&id)
                    .is_some_and(|old| **old == summary)
                {
                    continue;
                }
                self.affected.insert(id);
                if !summary.has_witnesses() {
                    self.witness_facts.remove(&id);
                } else {
                    self.witness_facts.insert(id);
                }
                // A forwarding body shares its callee's immutable summary.
                // This also shares empty summaries along pure chains.
                let shared = self.equations[&id].edges.iter().find_map(|(callee, _)| {
                    self.facts
                        .summaries
                        .get(callee)
                        .filter(|fact| ***fact == summary)
                        .cloned()
                });
                self.facts
                    .summaries
                    .insert(id, shared.unwrap_or_else(|| Arc::new(summary)));
                for caller in self.callers.get(&id).into_iter().flatten() {
                    check()?;
                    edge_visits += 1;
                    #[cfg(test)]
                    REACHABLE_EDGE_VISITS.with(|v| v.set(v.get() + 1));
                    let next = *components.group(caller).expect("ranked caller");
                    if next != component {
                        debug_assert!(self.rank(next) > rank);
                        pending.insert((self.rank(next), next));
                    }
                }
            }
        }
        if retained {
            crate::query_stats::query_cache(|| {
                serde_json::json!({"equation_delta":{"edges":edge_visits,"recomputed":self.recomputed}}).to_string()
            });
        }
        Ok(())
    }

    /// Cross-component edge deletion and downward insertion preserve both SCCs
    /// and their order. Mask changes preserve topology as well. Avoid rebuilding
    /// the project's index for these ordinary local call edits.
    fn component_order_changes(
        &self,
        id: FunctionId,
        old: &EffectEquation<W>,
        new: &EffectEquation<W>,
        single: bool,
    ) -> bool {
        if old.edges == new.edges {
            return false;
        }
        let Some(&group) = self.components.group(&id) else {
            return true;
        };
        let new_targets: HashSet<_> = new.edges.iter().map(|(id, _)| *id).collect();
        if single && self.splits_component(id, group, new) {
            return true;
        }
        if !single
            && old.edges.iter().any(|(callee, _)| {
                *callee != id
                    && !new_targets.contains(callee)
                    && self.components.group(callee) == Some(&group)
            })
        {
            return true;
        }
        new_targets.iter().any(|callee| {
            self.components.group(callee).map_or_else(
                || {
                    self.equations
                        .get(callee)
                        .is_none_or(|eq| !eq.edges.is_empty())
                },
                |&target| self.rank(target) > self.rank(group),
            )
        })
    }

    fn solve_component<E>(
        &self,
        nodes: &[FunctionId],
        edge_visits: &mut usize,
        check: impl Fn() -> Result<(), E>,
    ) -> Result<Vec<EffectSummary<W>>, E> {
        // A singleton (including a self edge) needs one join per external edge.
        // A masked self edge cannot add anything to its own least solution.
        if let [id] = nodes {
            let equation = &self.equations[id];
            let mut summary = equation.seed.clone();
            for &(callee, mask) in &equation.edges {
                *edge_visits += 1;
                #[cfg(test)]
                REACHABLE_EDGE_VISITS.with(|v| v.set(v.get() + 1));
                if callee != *id {
                    summary.join(&self.facts.summaries[&callee], mask);
                }
            }
            return Ok(vec![summary]);
        }
        let index: HashMap<_, _> = nodes.iter().enumerate().map(|(i, id)| (*id, i)).collect();
        let mut summaries: Vec<_> = nodes
            .iter()
            .map(|id| self.equations[id].seed.clone())
            .collect();
        let mut callers = vec![Vec::new(); nodes.len()];
        for (caller, id) in nodes.iter().enumerate() {
            check()?;
            for &(callee, mask) in &self.equations[id].edges {
                *edge_visits += 1;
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
        let mut roots = BTreeMap::new();
        for (i, summary) in summaries.iter().enumerate() {
            interactions::index_roots(&mut roots, i, summary);
        }
        interactions::propagate(&mut summaries, &callers, roots, edge_visits, true, check)?;
        Ok(summaries)
    }
}

/// Version-bound persistence for solved equations. Structured function IDs are
/// stored as entries, not JSON object keys.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct StoredEffectSolution<W> {
    facts: Vec<(FunctionId, usize)>,
    equations: Vec<StoredEffectEquation>,
    summaries: Vec<StoredEffectSummary<W>>,
}
#[derive(serde::Serialize, serde::Deserialize)]
struct StoredEffectEquation {
    id: FunctionId,
    seed: usize,
    edges: Vec<(FunctionId, u16)>,
}
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(bound(deserialize = "W: serde::Deserialize<'de>"))]
struct StoredEffectSummary<W> {
    effects: u16,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    interactions: Vec<(InteractionAtom, Option<W>)>,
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
            for witness in summary.witnesses.values_mut().chain(
                summary
                    .interactions
                    .iter_mut()
                    .flat_map(|atoms| atoms.values_mut())
                    .filter_map(Option::as_mut),
            ) {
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
            for witness in seed.witnesses.values_mut().chain(
                seed.interactions
                    .iter_mut()
                    .flat_map(|atoms| atoms.values_mut())
                    .filter_map(Option::as_mut),
            ) {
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

    pub(crate) fn store(&self) -> StoredEffectSolution<W>
    where
        W: Ord,
    {
        let mut summaries = Vec::new();
        let mut slots = BTreeMap::new();
        let mut intern = |s: &EffectSummary<W>| {
            let key = (
                s.effects.bits(),
                s.witnesses.clone(),
                s.interactions.clone(),
            );
            let next = summaries.len();
            *slots
                .entry(key)
                .or_insert_with_key(|(effects, witnesses, interactions)| {
                    summaries.push(StoredEffectSummary {
                        effects: *effects,
                        interactions: interactions
                            .iter()
                            .flat_map(|atoms| atoms.iter())
                            .map(|(a, w)| (a.clone(), w.clone()))
                            .collect(),
                        witnesses: witnesses.clone(),
                    });
                    next
                })
        };
        let facts = self
            .facts
            .summaries
            .iter()
            .map(|(&id, s)| (id, intern(s)))
            .collect();
        let equations = self
            .equations
            .iter()
            .map(|(&id, e)| StoredEffectEquation {
                id,
                seed: intern(&e.seed),
                edges: e
                    .edges
                    .iter()
                    .map(|&(id, effects)| (id, effects.bits()))
                    .collect(),
            })
            .collect();
        StoredEffectSolution {
            facts,
            equations,
            summaries,
        }
    }
}
impl<W: Clone + Ord> StoredEffectSolution<W> {
    pub(crate) fn restore(self) -> anyhow::Result<EffectSolution<W>> {
        fn summary<W>(s: StoredEffectSummary<W>) -> anyhow::Result<EffectSummary<W>> {
            let value = stored_effect_bits(s.effects)?;
            anyhow::ensure!(
                s.witnesses.keys().all(
                    |&bit| bit < RuntimeEffects::BIT_COUNT && value.intersects(effect_bit(bit))
                ),
                "invalid effect witness bit"
            );
            Ok(EffectSummary {
                effects: value,
                interactions: (!s.interactions.is_empty())
                    .then(|| Box::new(s.interactions.into_iter().collect())),
                witnesses: s.witnesses,
                bounded: RuntimeEffects::NONE,
            })
        }
        let mut shared = BTreeMap::new();
        let summaries = self
            .summaries
            .into_iter()
            .map(|value| {
                let value = summary(value)?;
                let key = (
                    value.effects.bits(),
                    value.witnesses.clone(),
                    value.interactions.clone(),
                );
                Ok(Arc::clone(
                    shared.entry(key).or_insert_with(|| Arc::new(value)),
                ))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let get = |index: usize| {
            summaries
                .get(index)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("invalid effect summary reference"))
        };
        let mut facts = OrdMap::new();
        for (id, index) in self.facts {
            anyhow::ensure!(
                facts.insert(id, get(index)?).is_none(),
                "duplicate effect fact"
            );
        }
        let mut equations = OrdMap::new();
        for StoredEffectEquation { id, seed, edges } in self.equations {
            let edges = edges
                .into_iter()
                .map(|(id, bits)| Ok((id, stored_effect_bits(bits)?)))
                .collect::<anyhow::Result<_>>()?;
            anyhow::ensure!(
                equations
                    .insert(
                        id,
                        Arc::new(EffectEquation {
                            seed: (*get(seed)?).clone(),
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
            .filter_map(|(&id, s)| (s.has_witnesses()).then_some(id))
            .collect();
        let witness_equations = equations
            .iter()
            .filter_map(|(&id, e)| (e.seed.has_witnesses()).then_some(id))
            .collect();
        let components = Arc::new(EffectComponents::new(&equations));
        Ok(EffectSolution {
            components,
            ranks: OrdMap::new(),
            topology_dirty: false,
            witness_facts,
            witness_equations,
            affected: HashSet::new(),
            callers,
            facts: EffectFacts {
                summaries: facts,
                equations: OrdMap::new(),
            },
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
    /// Set by [`EffectSolution::published`] only.
    equations: OrdMap<FunctionId, Arc<EffectEquation<W>>>,
}

impl<W: Clone + Ord> EffectFacts<W> {
    pub fn get(&self, id: &FunctionId) -> Option<&EffectSummary<W>> {
        self.summaries.get(id).map(Arc::as_ref)
    }

    /// What `id` does by itself. A summary keeps one witness for each effect,
    /// and a callee's smaller witness replaces the body's own; a consumer that
    /// follows the call edges itself must start from this instead.
    pub(crate) fn own(&self, id: &FunctionId) -> Option<&EffectSummary<W>> {
        self.equations.get(id).map(|equation| &equation.seed)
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

    pub(crate) fn retire(&mut self, id: FunctionId) {
        self.summaries.remove(&id);
    }
    pub(crate) fn replace(&mut self, id: FunctionId, summary: EffectSummary<W>) {
        self.summaries.insert(id, Arc::new(summary));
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
/// Component IDs are contiguous and dependency-first: every edge between
/// distinct components points from a larger ID to a smaller ID.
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
    fn io_category_contract_scaling() {
        for shape in ["depth", "fanout"] {
            for n in [8, 32, 128, 512] {
                let ids: Vec<_> = (0..n)
                    .map(|i| FunctionId::free(format!("node{i}")))
                    .collect();
                let mut graph = CallGraph::default();
                let mut problem = EffectProblem::<usize>::new();
                for i in 0..n {
                    let target = if i == 0 {
                        None
                    } else {
                        Some(ids[if shape == "depth" { i - 1 } else { 0 }])
                    };
                    graph.merge(
                        ids[i],
                        CallSites {
                            targets: target.into_iter().collect(),
                            ..Default::default()
                        },
                    );
                    problem = problem.body(ids[i]);
                }
                problem = problem.seed(
                    ids[0],
                    RuntimeEffects::MAY_IO.union(RuntimeEffects::IO_FS_WRITE),
                    Some(0),
                );
                REACHABLE_EDGE_VISITS.with(|v| v.set(0));
                let facts = problem.solve_reachable(&graph);
                let visits = REACHABLE_EDGE_VISITS.with(|v| v.get());
                assert!(visits <= 4 * (n - 1), "{shape} {n}: {visits}");
                for id in &ids {
                    let summary = facts.get(id).unwrap();
                    assert!(summary.contains(RuntimeEffects::IO_FS_WRITE));
                    assert!(!summary.intersects(RuntimeEffects::IO_FS_READ));
                    assert_eq!(summary.witness(RuntimeEffects::IO_FS_WRITE), Some(&0));
                }
                let summaries = facts.iter().count();
                assert_eq!(summaries, n);
                let bytes = serde_json::to_vec(&facts.iter().map(|(_, s)| s).collect::<Vec<_>>())
                    .unwrap()
                    .len();
                assert!(bytes < 128 * n);
                println!(
                    "io-categories shape={shape} nodes={n} edges={} visits={visits} summaries={summaries} serialized_bytes={bytes}",
                    n - 1
                );
            }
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

#[cfg(test)]
mod component_order_tests {
    #[test]
    fn component_ids_are_dependency_first_for_all_three_node_graphs() {
        for mask in 0..512_u16 {
            let adjacency: Vec<Vec<usize>> = (0..3)
                .map(|source| {
                    (0..3)
                        .filter(|target| mask & (1 << (source * 3 + target)) != 0)
                        .collect()
                })
                .collect();
            let ids = super::strongly_connected_components(&adjacency);
            for (source, targets) in adjacency.iter().enumerate() {
                for &target in targets {
                    assert!(
                        ids[source] >= ids[target],
                        "mask={mask}, edge={source}->{target}"
                    );
                }
            }
        }
    }
}
