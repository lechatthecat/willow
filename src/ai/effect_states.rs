//! Witness-backed effects, independent of conservative safety capability bits.
use super::evidence::{CapabilityOperation, WitnessKind};
use super::*;
use crate::semantic::param_effects::{Certainty, Judged};
#[cfg(test)]
use serde_json::Value;
#[cfg(test)]
use serde_json::json;
use std::collections::VecDeque;

pub const SCHEMA: &str = "willow.effects.v4";
const COUNT: usize = RuntimeEffects::BIT_COUNT as usize;
const INDIRECT_CALL: usize = 0;
const MISSING_WITNESS: usize = 5;
const EXTERNAL_ESCAPE: usize = 7;
const REASONS: [UnknownReasonCode; 12] = [
    UnknownReasonCode::IndirectCall,
    UnknownReasonCode::UnresolvedCallee,
    UnknownReasonCode::IncompleteFlow,
    UnknownReasonCode::MissingBody,
    UnknownReasonCode::ExternalInterop,
    UnknownReasonCode::MissingWitness,
    UnknownReasonCode::MissingSource,
    UnknownReasonCode::FunctionFlowExternalEscape,
    UnknownReasonCode::FunctionFlowUnknownStorage,
    UnknownReasonCode::FunctionFlowCandidateLimit,
    UnknownReasonCode::FunctionFlowDepthLimit,
    UnknownReasonCode::FunctionFlowUnresolvedSource,
];

/// Per-body boundary indexes avoid rescanning all sites for each unresolved
/// target or fallback reason. Ordinary occurrences win each union.
struct BoundaryMasks<'a> {
    targets: HashMap<&'a str, u16>,
    target_locations: HashMap<&'a str, &'a Location>,
    fallbacks: HashMap<&'a str, u16>,
    locations: HashMap<(&'a str, usize, usize), u16>,
    unknown: Option<u16>,
}
impl<'a> BoundaryMasks<'a> {
    fn new(snapshot: &'a Snapshot, index: &graph::Index<'_>, i: usize) -> Self {
        let mut result = Self {
            targets: HashMap::new(),
            target_locations: HashMap::new(),
            fallbacks: HashMap::new(),
            locations: HashMap::new(),
            unknown: None,
        };
        let function = &snapshot.functions[i];
        for site in snapshot
            .semantic
            .effect_calls
            .get(&function.id)
            .into_iter()
            .flatten()
        {
            let mask = if site.task_site.is_some() {
                RuntimeEffects::ALL
                    .difference(RuntimeEffects::MAY_SUSPEND)
                    .bits()
            } else {
                RuntimeEffects::ALL.bits()
            };
            *result.targets.entry(&site.target).or_default() |= mask;
            result
                .target_locations
                .entry(&site.target)
                .or_insert(&site.location);
            *result
                .locations
                .entry((&site.location.path, site.location.start, site.location.end))
                .or_default() |= mask;
            for reason in &site.fallback {
                *result.fallbacks.entry(reason).or_default() |= mask;
            }
            if index
                .by_id
                .get(site.target.as_str())
                .is_none_or(|&target| snapshot.functions[target].unknown)
            {
                *result.unknown.get_or_insert(0) |= mask;
            }
        }
        for site in snapshot
            .semantic
            .unresolved_calls
            .get(&function.id)
            .into_iter()
            .flatten()
        {
            let mask = if site.task_site.is_some() {
                RuntimeEffects::ALL
                    .difference(RuntimeEffects::MAY_SUSPEND)
                    .bits()
            } else {
                RuntimeEffects::ALL.bits()
            };
            *result
                .locations
                .entry((&site.location.path, site.location.start, site.location.end))
                .or_default() |= mask;
            if let Some(target) = &site.target {
                *result.targets.entry(target).or_default() |= mask;
                result
                    .target_locations
                    .entry(target)
                    .or_insert(&site.location);
            }
            *result.unknown.get_or_insert(0) |= mask;
        }
        result
    }

    fn location(&self, location: &Location) -> u16 {
        self.locations
            .get(&(location.path.as_str(), location.start, location.end))
            .copied()
            .unwrap_or(RuntimeEffects::ALL.bits())
    }

    fn reason(&self, reason: &str) -> u16 {
        let mask = if reason == "indirect-or-unresolved" {
            self.unknown
        } else {
            self.targets
                .get(reason)
                .or_else(|| self.fallbacks.get(reason))
                .copied()
        };
        mask.unwrap_or(RuntimeEffects::ALL.bits())
    }
}

/// A rightmost enclosing call lookup. The range maximum avoids a backwards
/// scan per witness on nested calls or many preceding non-enclosing sites.
struct CallSiteIndex<'a> {
    sites: Vec<&'a super::semantic::EffectCall>,
    max_end: Vec<usize>,
    #[cfg(test)]
    visits: std::cell::Cell<usize>,
}
impl<'a> CallSiteIndex<'a> {
    fn new(mut sites: Vec<&'a super::semantic::EffectCall>) -> Self {
        sites.sort_unstable_by_key(|site| {
            (
                &site.location.path,
                site.location.start,
                std::cmp::Reverse(site.location.end),
            )
        });
        let leaves = sites.len().next_power_of_two();
        let mut max_end = vec![0; 2 * leaves];
        for (i, site) in sites.iter().enumerate() {
            max_end[leaves + i] = site.location.end;
        }
        for i in (1..leaves).rev() {
            max_end[i] = max_end[2 * i].max(max_end[2 * i + 1]);
        }
        Self {
            sites,
            max_end,
            #[cfg(test)]
            visits: std::cell::Cell::new(0),
        }
    }

    fn containing(&self, location: &Location) -> Option<&'a super::semantic::EffectCall> {
        #[cfg(test)]
        self.visits.set(0);
        let first = self
            .sites
            .partition_point(|site| site.location.path < location.path);
        let after = self.sites.partition_point(|site| {
            (&site.location.path, site.location.start) <= (&location.path, location.start)
        });
        self.search(1, 0..self.max_end.len() / 2, first..after, location.end)
            .map(|i| self.sites[i])
    }

    fn search(
        &self,
        node: usize,
        span: std::ops::Range<usize>,
        query: std::ops::Range<usize>,
        end: usize,
    ) -> Option<usize> {
        #[cfg(test)]
        self.visits.set(self.visits.get() + 1);
        if query.end <= span.start || span.end <= query.start || self.max_end[node] < end {
            return None;
        }
        if span.end - span.start == 1 {
            return Some(span.start);
        }
        let middle = span.start + (span.end - span.start) / 2;
        self.search(2 * node + 1, middle..span.end, query.clone(), end)
            .or_else(|| self.search(2 * node, span.start..middle, query, end))
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum UnknownReasonCode {
    IndirectCall,
    UnresolvedCallee,
    IncompleteFlow,
    MissingBody,
    ExternalInterop,
    MissingWitness,
    MissingSource,
    FunctionFlowExternalEscape,
    FunctionFlowUnknownStorage,
    FunctionFlowCandidateLimit,
    FunctionFlowDepthLimit,
    FunctionFlowUnresolvedSource,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    May,
    Unknown,
    None,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum EvidenceKind {
    CompilerProven,
    Declared,
    /// The judged summary keeps the bit only as a sound bound: no concrete
    /// witness reaches it, but no unresolved world is involved either.
    ConservativeBound,
    Unknown,
    Assumption,
}
#[derive(Debug, Clone, Serialize)]
pub struct UnknownReason {
    pub code: UnknownReasonCode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callee: Option<String>,
    /// For an indirect call bounded by its candidate bucket: why precise
    /// function flow could not narrow the call to its reaching values.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fallback: Vec<String>,
    pub location: Option<Location>,
}
#[derive(Debug, Clone, Serialize)]
pub struct WitnessEvidence {
    pub function: String,
    pub location: Location,
    pub operation: Option<CapabilityOperation>,
}
#[derive(Debug, Clone, Serialize)]
pub struct EffectState<W = WitnessEvidence, R = UnknownReason, A = assumptions::Assumption> {
    pub assumption: Option<A>,
    pub effect: u16,
    pub evidence_kind: EvidenceKind,
    pub state: State,
    pub unknown_reasons: Vec<R>,
    pub witness: Option<W>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct InteractionFacts {
    // Keep canonical key order for both ordinary and streamed JSON.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declaration: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declared: Option<crate::parser::ast::InteractionRow>,
    pub names: std::collections::BTreeSet<String>,
    pub unknown: bool,
}

impl InteractionFacts {
    pub(crate) fn merge(&mut self, other: &Self) {
        self.names.extend(other.names.iter().cloned());
        self.unknown |= other.unknown;
        match (&mut self.declared, &other.declared) {
            (Some(left), Some(right)) => *left = left.union(right),
            (left @ None, Some(right)) => *left = Some(right.clone()),
            _ => {}
        }
        if self.declaration.is_none() {
            self.declaration.clone_from(&other.declaration);
        }
    }
}
#[derive(Clone, Default)]
struct Fact {
    witness: Option<usize>,
    reasons: [Option<usize>; REASONS.len()],
}
impl Fact {
    fn get(&self, slot: usize) -> Option<usize> {
        if slot == 0 {
            self.witness
        } else {
            self.reasons[slot - 1]
        }
    }
    fn get_mut(&mut self, slot: usize) -> &mut Option<usize> {
        if slot == 0 {
            &mut self.witness
        } else {
            &mut self.reasons[slot - 1]
        }
    }
}
/// Fixed-size summaries reference shared evidence instead of copying transitive
/// cause sets. At most COUNT * (1 + REASONS.len()) facts arrive at each node.
pub(super) struct Analysis {
    facts: Vec<[Fact; COUNT]>,
    assumptions: super::assumptions::Analysis,
    witnesses: Vec<WitnessEvidence>,
    reasons: Vec<UnknownReason>,
    spawn_only_edges: std::collections::HashSet<(usize, usize)>,
    /// The compiler's closed parameterized summary per function, when the
    /// contract judgment produced one. It decides `Judged::BITS` for output.
    judged: Vec<Option<Judged>>,
    /// The bits outside `Judged::BITS` that a closed summary can still reach.
    closed_bounds: Vec<u16>,
    /// The reason an open-world judged bit cites when no local reason does.
    judged_unknown: UnknownReason,
    pub edge_visits: usize,
}
impl Analysis {
    pub fn new(snapshot: &Snapshot) -> Self {
        let index = graph::Index::new(&snapshot.functions);
        let mut result = Self {
            assumptions: super::assumptions::Analysis::new(snapshot),
            facts: (0..snapshot.functions.len())
                .map(|_| std::array::from_fn(|_| Fact::default()))
                .collect(),
            witnesses: Vec::new(),
            reasons: Vec::new(),
            spawn_only_edges: super::semantic::spawn_only_edges(snapshot),
            judged: snapshot
                .functions
                .iter()
                .map(|f| snapshot.semantic.descriptive_judged(&f.id).copied())
                .collect(),
            closed_bounds: Vec::new(),
            judged_unknown: UnknownReason {
                code: UnknownReasonCode::UnresolvedCallee,
                callee: None,
                fallback: Vec::new(),
                location: None,
            },
            edge_visits: 0,
        };
        let declared_absent = result.interop_reasons(snapshot, &index);
        let mut bodies = vec![false; snapshot.functions.len()];
        for flow in &snapshot.semantic.flows {
            if let Some(&i) = index.by_id.get(flow.function.as_str()) {
                bodies[i] = true;
                if !flow.complete {
                    result.reason(i, RuntimeEffects::ALL.bits(), 2, None);
                }
            }
        }
        for (i, f) in snapshot.functions.iter().enumerate() {
            let boundary_masks = BoundaryMasks::new(snapshot, &index, i);
            for unresolved in &f.unresolved {
                use super::unresolved::UnresolvedReason;
                use crate::semantic::function_flow::FunctionFlowReason;
                let slot = match unresolved {
                    UnresolvedReason::FunctionFlow(reason) => Some(match reason {
                        FunctionFlowReason::ExternalEscape => 7,
                        FunctionFlowReason::UnknownStorage => 8,
                        FunctionFlowReason::CandidateLimit => 9,
                        FunctionFlowReason::DepthLimit => 10,
                        FunctionFlowReason::UnresolvedSource => 11,
                    }),
                    UnresolvedReason::Target(_) => None,
                };
                if let Some(slot) = slot {
                    result.reason(
                        i,
                        boundary_masks.reason(unresolved),
                        slot,
                        f.locations.first(),
                    );
                }
            }
            if !bodies[i] && !f.synthetic {
                let unknown = RuntimeEffects::ALL.difference(declared_absent[i]);
                result.reason(i, unknown.bits(), 3, f.locations.first());
            }
            if matches!(
                f.synthetic_kind,
                crate::qualified_name::SyntheticKind::Indirect { .. }
            ) {
                result.reason(i, f.runtime_effects, 0, None);
            }
            result.call_reasons(snapshot, &index, &boundary_masks, i);
            let ranges = super::semantic::local_ranges(&f.locations);
            // Index function-value call sites for both boundary masks and
            // fallback provenance, with one lookup per indirect witness.
            let indirect_sites = CallSiteIndex::new(
                snapshot
                    .semantic
                    .effect_calls
                    .get(&f.id)
                    .into_iter()
                    .flatten()
                    // A projection-resolved site keeps its fallback, so its
                    // remaining indirect witness still explains its source.
                    .filter(|site| site.indirect.is_some() || !site.fallback.is_empty())
                    .collect(),
            );
            if let Some(facts) = snapshot.semantic.witnesses.get(&f.id) {
                for fact in facts {
                    let w = &fact.witness;
                    // A resolved pure value has no panic obligation. Keep the
                    // source-bearing indirect witness for foreign provenance,
                    // but do not turn an absent capability into uncertainty.
                    let indirect_site = (w.operation() == Some(&CapabilityOperation::IndirectCall))
                        .then(|| {
                            w.location()
                                .and_then(|location| indirect_sites.containing(location))
                        })
                        .flatten();
                    let mut bits = if w.operation() == Some(&CapabilityOperation::IndirectCall) {
                        let mask = if indirect_site.is_some_and(|site| site.task_site.is_some()) {
                            !RuntimeEffects::MAY_SUSPEND.bits()
                        } else {
                            RuntimeEffects::ALL.bits()
                        };
                        fact.effect & f.runtime_effects & mask
                    } else {
                        fact.effect
                    };
                    // A spawned builtin has a local source witness but runs
                    // in the child. Argument waits have independent witnesses
                    // and still contribute suspension to the calling task.
                    if w.spawned == Some(true) {
                        bits &= !RuntimeEffects::MAY_SUSPEND.bits();
                    }
                    let location = w.location().cloned();
                    // A bridge's declared bounds do not prove what foreign
                    // code does. Its local blocking-pool dispatch, however,
                    // is a compiler-generated wait at the Willow call site.
                    let foreign_wait = w.kind == WitnessKind::Wait
                        && bits == RuntimeEffects::MAY_SUSPEND.bits()
                        && w.cause.as_ref().is_some_and(|cause| !cause.is_conservative);
                    let reason = if w.kind == WitnessKind::ExternalBoundary
                        || (w.operation() == Some(&CapabilityOperation::ExternRust)
                            && !foreign_wait)
                    {
                        Some(4)
                    } else if w.operation() == Some(&CapabilityOperation::IndirectCall) {
                        Some(0)
                    } else if w.kind == WitnessKind::Unavailable {
                        Some(5)
                    } else if location.is_none() {
                        Some(6)
                    } else {
                        None
                    };
                    if let Some(reason) = reason {
                        let id = result.named_reason(i, bits, reason, location.as_ref(), None);
                        if reason == 0
                            && let Some(id) = id
                            && let Some(site) = indirect_site
                        {
                            result.reasons[id].fallback.clone_from(&site.fallback);
                        }
                        continue;
                    }
                    // Compiler summaries may cite another body's operation.
                    // Only local facts seed evidence; graph edges propagate it.
                    if w.owner.as_deref().is_some_and(|owner| owner != f.id) {
                        continue;
                    }
                    let location = location
                        .expect("witnesses without a location were handled as unavailable above");
                    let range = ranges.partition_point(|&(path, start, _)| {
                        (path, start) <= (location.path.as_str(), location.start)
                    });
                    if !range.checked_sub(1).is_some_and(|j| {
                        ranges[j].0 == location.path
                            && location.start <= location.end
                            && location.end <= ranges[j].2
                    }) {
                        continue;
                    }
                    if !(0..COUNT)
                        .any(|bit| bits & (1 << bit) != 0 && result.facts[i][bit].witness.is_none())
                    {
                        continue;
                    }
                    let id = result.witnesses.len();
                    result.witnesses.push(WitnessEvidence {
                        function: f.id.clone(),
                        location,
                        operation: w.operation().cloned(),
                    });
                    for bit in 0..COUNT {
                        if bits & (1 << bit) != 0 && result.facts[i][bit].witness.is_none() {
                            result.facts[i][bit].witness = Some(id);
                        }
                    }
                }
            }
            let child_bits = index.callees[i].iter().fold(0, |bits, &j| {
                bits | (snapshot.functions[j].runtime_effects & result.edge_mask(i, j))
            });
            for bit in 0..COUNT {
                let mask = 1 << bit;
                if f.runtime_effects & mask != 0
                    && child_bits & mask == 0
                    && result.facts[i][bit].witness.is_none()
                    && result.facts[i][bit].reasons.iter().all(Option::is_none)
                {
                    result.reason(i, mask, MISSING_WITNESS, f.locations.first());
                }
            }
        }
        result.seed_terminal_unknowns(snapshot, &index);
        let mut closed_bounds = result.closed_seeds(snapshot, &index);
        let queue = result.seed_queue();
        result.propagate(snapshot, &index, queue);
        let mut missing = VecDeque::new();
        // A capability-only cycle can have no local source at all. Retain its
        // bound as uncertainty; never infer absence from missing evidence.
        for (i, f) in snapshot.functions.iter().enumerate() {
            for bit in 0..COUNT {
                if f.runtime_effects & (1 << bit) != 0
                    && result.facts[i][bit].witness.is_none()
                    && result.facts[i][bit].reasons.iter().all(Option::is_none)
                {
                    result.reason(i, 1 << bit, MISSING_WITNESS, None);
                    missing.push_back((i, bit, MISSING_WITNESS + 1));
                    closed_bounds[i] |= (1 << bit) & !Judged::BITS;
                }
            }
        }
        // Resume the same monotone propagation for previously unexplained
        // bounds, including a cycle beside an independently witnessed path.
        result.propagate(snapshot, &index, missing);
        result.closed_bounds = Self::close_bounds(closed_bounds, &index);
        result
    }

    fn seed_queue(&self) -> VecDeque<(usize, usize, usize)> {
        let mut queue = VecDeque::new();
        for (i, facts) in self.facts.iter().enumerate() {
            for (bit, fact) in facts.iter().enumerate() {
                for slot in 0..=REASONS.len() {
                    if fact.get(slot).is_some() {
                        queue.push_back((i, bit, slot));
                    }
                }
            }
        }
        queue
    }
    /// The judged summary covers `Judged::BITS` only. For the other bits, a
    /// function with a closed summary passes known workspace values, so the
    /// candidates of each indirect call bound it. The call's external escape
    /// describes callers outside the workspace, not this one.
    fn closed_seeds(&self, snapshot: &Snapshot, index: &graph::Index<'_>) -> Vec<u16> {
        let unnamed_indirect = |f: &Function| {
            let semantic = &snapshot.semantic;
            semantic.unresolved_calls.get(&f.id).is_some_and(|sites| {
                sites
                    .iter()
                    .any(|site| matches!(site.operation, super::operation::Operation::IndirectCall))
            }) || semantic.effect_calls.get(&f.id).is_some_and(|sites| {
                sites.iter().any(|site| {
                    site.indirect.is_some() && !index.by_id.contains_key(site.target.as_str())
                })
            })
        };
        snapshot
            .functions
            .iter()
            .zip(&self.facts)
            .map(|(f, facts)| {
                let indirect = unnamed_indirect(f);
                (0..COUNT)
                    .filter(|bit| Judged::BITS & (1 << bit) == 0)
                    .filter(|&bit| {
                        let fact = &facts[bit];
                        fact.witness.is_some()
                            || fact.reasons.iter().enumerate().any(|(reason, id)| {
                                id.is_some()
                                    && match reason {
                                        INDIRECT_CALL => indirect,
                                        EXTERNAL_ESCAPE => false,
                                        _ => true,
                                    }
                            })
                    })
                    .fold(0, |bits, bit| bits | (1 << bit))
            })
            .collect()
    }
    /// Union every callee's seed into its callers. Each function is queued
    /// again only when it gains a bit, at most twice.
    fn close_bounds(mut bounds: Vec<u16>, index: &graph::Index<'_>) -> Vec<u16> {
        let mut queue: VecDeque<_> = (0..bounds.len()).filter(|&i| bounds[i] != 0).collect();
        while let Some(i) = queue.pop_front() {
            for &caller in &index.callers[i] {
                if bounds[i] & !bounds[caller] != 0 {
                    bounds[caller] |= bounds[i];
                    queue.push_back(caller);
                }
            }
        }
        bounds
    }
    /// Seed external-interop reasons for Rust bridges and return the effects
    /// each bridged function declares absent.
    fn interop_reasons(
        &mut self,
        snapshot: &Snapshot,
        index: &graph::Index<'_>,
    ) -> Vec<RuntimeEffects> {
        let mut declared_absent = vec![RuntimeEffects::NONE; snapshot.functions.len()];
        for bridge in &snapshot.semantic.interop.bridges {
            if let Some(&i) = index.by_id.get(bridge.function.as_str()) {
                // Unreviewed task calls park on the pool. Reviewed direct calls
                // exclude worker blocking through their explicit assumption.
                declared_absent[i] = declared_absent[i].union(RuntimeEffects::MAY_BLOCK);
                if bridge.symbol.assumes_no_io() {
                    declared_absent[i] = declared_absent[i]
                        .union(RuntimeEffects::MAY_IO.union(RuntimeEffects::IO_CATEGORIES));
                }
                if bridge.symbol.assumes_no_block() {
                    declared_absent[i] = declared_absent[i].union(RuntimeEffects::MAY_SUSPEND);
                }
                let unknown = RuntimeEffects::ALL.difference(declared_absent[i]);
                self.reason(i, unknown.bits(), 4, None);
            }
        }
        declared_absent
    }
    fn seed_terminal_unknowns(&mut self, snapshot: &Snapshot, index: &graph::Index<'_>) {
        // The aggregate unknown flag records reachability, not a new local
        // all-effects boundary at every caller. Seed unexplained uncertainty
        // at terminal unknown components, then use the same masked edges.
        // A source-less cycle stays fail-closed without tainting its spawner.
        if snapshot.functions.iter().any(|function| function.unknown) {
            let unknown_edges: Vec<Vec<_>> = snapshot
                .functions
                .iter()
                .enumerate()
                .map(|(i, function)| {
                    if function.unknown {
                        index.callees[i]
                            .iter()
                            .copied()
                            .filter(|&callee| snapshot.functions[callee].unknown)
                            .collect()
                    } else {
                        Vec::new()
                    }
                })
                .collect();
            let components =
                crate::semantic::effects::strongly_connected_components(&unknown_edges);
            let mut terminal = vec![true; snapshot.functions.len()];
            let mut explicit_source = vec![false; snapshot.functions.len()];
            for (i, function) in snapshot.functions.iter().enumerate() {
                explicit_source[components[i]] |= !function.unresolved.is_empty();
                if unknown_edges[i]
                    .iter()
                    .any(|&callee| components[i] != components[callee])
                {
                    terminal[components[i]] = false;
                }
            }
            for (i, function) in snapshot.functions.iter().enumerate() {
                if function.unknown && terminal[components[i]] && !explicit_source[components[i]] {
                    self.named_reason(
                        i,
                        RuntimeEffects::ALL.bits(),
                        1,
                        function.locations.first(),
                        Some(&function.name),
                    );
                }
            }
        }
    }

    /// Seed source-bearing call reasons before graph propagation. Candidate
    /// buckets supply bounds; only unresolved direct targets use callee errors.
    fn call_reasons(
        &mut self,
        snapshot: &Snapshot,
        index: &graph::Index<'_>,
        masks: &BoundaryMasks<'_>,
        i: usize,
    ) {
        let f = &snapshot.functions[i];
        if let Some(sites) = snapshot.semantic.effect_calls.get(&f.id) {
            // Prefer the genuinely incomplete call when a body also has a
            // checked bound for the same effect. Two linear passes retain
            // bounded evidence without hiding the unknown's source.
            for unknown in [true, false] {
                for site in sites {
                    if let Some(callee) = &site.indirect {
                        let target = index
                            .by_id
                            .get(site.target.as_str())
                            .map(|&target| &snapshot.functions[target]);
                        if target.is_none_or(|target| target.unknown) != unknown {
                            continue;
                        }
                        let mut bits = target
                            .map_or(RuntimeEffects::ALL.bits(), |target| target.runtime_effects);
                        if site.task_site.is_some() {
                            bits &= !RuntimeEffects::MAY_SUSPEND.bits();
                        }
                        if let Some(id) =
                            self.named_reason(i, bits, 0, Some(&site.location), Some(callee))
                        {
                            self.reasons[id].fallback.clone_from(&site.fallback);
                        }
                    }
                }
            }
        }
        if let Some(sites) = snapshot.semantic.unresolved_calls.get(&f.id) {
            for site in sites {
                self.named_reason(
                    i,
                    masks.location(&site.location),
                    if matches!(site.operation, super::operation::Operation::IndirectCall) {
                        0
                    } else {
                        1
                    },
                    Some(&site.location),
                    Some(&site.operation),
                );
            }
        }
        // Flow widening is explained by its own reason and the named
        // indirect site, not by inventing an unresolved direct callee.
        let indirect = matches!(
            f.synthetic_kind,
            crate::qualified_name::SyntheticKind::Indirect { .. }
        );
        let named_indirect = snapshot
            .semantic
            .effect_calls
            .get(&f.id)
            .is_some_and(|sites| sites.iter().any(|site| site.indirect.is_some()));
        let mut unresolved = f
            .unresolved
            .iter()
            .filter(|reason| {
                !(matches!(reason, super::unresolved::UnresolvedReason::FunctionFlow(_))
                    || named_indirect && reason.as_str() == "indirect-or-unresolved")
            })
            .peekable();
        if !indirect {
            if unresolved.peek().is_none()
                && f.synthetic
                && f.unknown
                && index.callees[i].is_empty()
            {
                self.named_reason(
                    i,
                    RuntimeEffects::ALL.bits(),
                    1,
                    f.locations.first(),
                    Some(&f.name),
                );
            }
            for reason in unresolved {
                self.named_reason(
                    i,
                    masks.reason(reason),
                    1,
                    f.locations.first(),
                    Some(&reason.as_str()),
                );
            }
        }
        for callee in f
            .callees
            .iter()
            .filter(|id| !index.by_id.contains_key(id.as_str()))
        {
            let location = masks
                .target_locations
                .get(callee.as_str())
                .copied()
                .or_else(|| f.locations.first());
            self.named_reason(i, masks.reason(callee), 1, location, Some(callee));
        }
    }
    fn propagate(
        &mut self,
        snapshot: &Snapshot,
        index: &graph::Index<'_>,
        mut queue: VecDeque<(usize, usize, usize)>,
    ) {
        // Each (node, effect, evidence/reason category) is inserted once.
        // Every corresponding edge is visited once, including resumed seeds.
        while let Some((i, bit, slot)) = queue.pop_front() {
            let source = self.facts[i][bit].get(slot);
            for &caller in &index.callers[i] {
                self.edge_visits += 1;
                if self.edge_mask(caller, i) & (1 << bit) == 0 {
                    continue;
                }
                if slot == 0
                    && matches!(
                        snapshot.functions[caller].synthetic_kind,
                        crate::qualified_name::SyntheticKind::Indirect { .. }
                    )
                {
                    continue;
                }
                let target = self.facts[caller][bit].get_mut(slot);
                if target.is_none() {
                    *target = source;
                    queue.push_back((caller, bit, slot));
                }
            }
        }
    }
    fn edge_mask(&self, caller: usize, callee: usize) -> u16 {
        if self.spawn_only_edges.contains(&(caller, callee)) {
            RuntimeEffects::ALL
                .difference(RuntimeEffects::MAY_SUSPEND)
                .bits()
        } else {
            RuntimeEffects::ALL.bits()
        }
    }
    fn reason(&mut self, function: usize, bits: u16, reason: usize, location: Option<&Location>) {
        self.named_reason(function, bits, reason, location, None);
    }
    fn named_reason(
        &mut self,
        function: usize,
        bits: u16,
        reason: usize,
        location: Option<&Location>,
        callee: Option<&dyn std::fmt::Display>,
    ) -> Option<usize> {
        if !(0..COUNT).any(|bit| {
            bits & (1 << bit) != 0 && self.facts[function][bit].reasons[reason].is_none()
        }) {
            return None;
        }
        let id = self.reasons.len();
        self.reasons.push(UnknownReason {
            code: REASONS[reason],
            callee: callee.map(ToString::to_string),
            fallback: Vec::new(),
            location: location.cloned(),
        });
        for bit in 0..COUNT {
            if bits & (1 << bit) != 0 && self.facts[function][bit].reasons[reason].is_none() {
                self.facts[function][bit].reasons[reason] = Some(id);
            }
        }
        Some(id)
    }
    pub fn typed_assumptions(
        &self,
        function: usize,
    ) -> assumptions::Assumptions<&assumptions::Assumption> {
        self.assumptions.typed_output(function)
    }
    // Project directly into the caller's ownership form. In particular, impact
    // needs owned locations for display conversion, without first allocating a
    // second complete borrowed row and borrowed reason list for every function.
    fn output_with<'a, W, R, A>(
        &'a self,
        function: usize,
        witness: impl Fn(&'a WitnessEvidence) -> W,
        reason: impl Fn(&'a UnknownReason) -> R,
        assumption: impl Fn(&'a assumptions::Assumption) -> A,
    ) -> Vec<EffectState<W, R, A>> {
        let assumptions = self.typed_assumptions(function);
        self.facts[function]
            .iter()
            .enumerate()
            .filter(|(bit, _)| *bit != 7)
            .map(|(bit, fact)| {
                let assumed = if (1 << bit)
                    & RuntimeEffects::MAY_IO
                        .union(RuntimeEffects::IO_CATEGORIES)
                        .bits()
                    != 0
                {
                    assumptions.no_io
                } else if (1 << bit) == RuntimeEffects::MAY_BLOCK.bits() {
                    assumptions.no_block
                } else if (1 << bit) == RuntimeEffects::MAY_SUSPEND.bits() {
                    assumptions.no_suspend
                } else {
                    None
                };
                let mut reasons: Vec<_> = fact
                    .reasons
                    .iter()
                    .flatten()
                    .map(|&i| reason(&self.reasons[i]))
                    .collect();
                let mask = 1u16 << bit;
                if let Some(judged) = self.judged[function].filter(|_| Judged::BITS & mask != 0) {
                    // The judged summary is the one every consumer reads: it
                    // replaces the monomorphic bound for the bits it decides.
                    let (state, mut evidence_kind) = match judged.certainty(mask) {
                        Some(Certainty::Proven) => {
                            // Reasons describe the monomorphic body. They do
                            // not apply once the summary resolved every value
                            // this function's callees receive.
                            if judged.is_closed() {
                                reasons.clear();
                            }
                            (State::May, EvidenceKind::CompilerProven)
                        }
                        Some(Certainty::Bound) => (State::May, EvidenceKind::ConservativeBound),
                        // A unit cannot see the implementations later modules
                        // add. The program can, and evidence wins.
                        Some(Certainty::Unknown) if fact.witness.is_some() => {
                            (State::May, EvidenceKind::CompilerProven)
                        }
                        Some(Certainty::Unknown) => (State::Unknown, EvidenceKind::Unknown),
                        None => {
                            reasons.clear();
                            let kind = if assumed.is_some() {
                                EvidenceKind::Assumption
                            } else {
                                EvidenceKind::CompilerProven
                            };
                            (State::None, kind)
                        }
                    };
                    if state == State::May
                        && fact.witness.is_some_and(|i| {
                            self.witnesses[i].operation
                                == Some(CapabilityOperation::DeclaredInteraction)
                        })
                    {
                        evidence_kind = EvidenceKind::Declared;
                    }
                    if judged.certainty(mask) == Some(Certainty::Unknown) && reasons.is_empty() {
                        reasons.push(reason(&self.judged_unknown));
                    }
                    return EffectState {
                        effect: mask,
                        state,
                        evidence_kind,
                        assumption: assumed.map(&assumption),
                        witness: fact
                            .witness
                            .filter(|_| state == State::May)
                            .map(|i| witness(&self.witnesses[i])),
                        unknown_reasons: reasons,
                    };
                }
                // An unjudged bit no resolved callee can reach is absent too.
                if self.judged[function].is_some_and(Judged::is_closed)
                    && self.closed_bounds[function] & mask == 0
                {
                    return EffectState {
                        effect: mask,
                        state: State::None,
                        evidence_kind: EvidenceKind::CompilerProven,
                        assumption: None,
                        witness: None,
                        unknown_reasons: Vec::new(),
                    };
                }
                EffectState {
                    effect: 1u16 << bit,
                    state: if fact.witness.is_some() {
                        State::May
                    } else if !reasons.is_empty() {
                        State::Unknown
                    } else {
                        State::None
                    },
                    evidence_kind: if fact.witness.is_some() {
                        EvidenceKind::CompilerProven
                    } else if !reasons.is_empty() {
                        EvidenceKind::Unknown
                    } else if assumed.is_some() {
                        EvidenceKind::Assumption
                    } else {
                        EvidenceKind::CompilerProven
                    },
                    assumption: assumed.map(&assumption),
                    witness: fact.witness.map(|i| witness(&self.witnesses[i])),
                    unknown_reasons: reasons,
                }
            })
            .collect()
    }
    pub fn typed_output(&self, function: usize) -> Vec<EffectState> {
        self.output_with(function, Clone::clone, Clone::clone, Clone::clone)
    }
    #[cfg(test)]
    pub fn output(&self, function: usize) -> Value {
        serde_json::to_value(self.output_with(
            function,
            |value| value,
            |value| value,
            |value| value,
        ))
        .expect("effect states serialize")
    }
    pub fn typed_unavailable() -> Vec<EffectState> {
        (0..COUNT)
            .filter(|&bit| bit != 7)
            .map(|bit| EffectState {
                effect: 1u16 << bit,
                state: State::Unknown,
                evidence_kind: EvidenceKind::Unknown,
                assumption: None,
                witness: None,
                unknown_reasons: vec![UnknownReason {
                    code: UnknownReasonCode::MissingBody,
                    callee: None,
                    fallback: Vec::new(),
                    location: None,
                }],
            })
            .collect()
    }
    #[cfg(test)]
    pub fn unavailable() -> Value {
        serde_json::to_value(Self::typed_unavailable()).expect("effect states serialize")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn indirect_witness_lookup_scales_for_nested_and_fragmented_sites() {
        for n in [16usize, 64, 256, 1024] {
            for nested in [false, true] {
                let sites: Vec<_> = (0..n)
                    .map(|i| semantic::EffectCall {
                        target: format!("f{i}"),
                        indirect: Some("callback".into()),
                        fallback: vec![],
                        location: Location {
                            display: None,
                            path: "calls.wi".into(),
                            start: i,
                            end: if nested { 2 * n - i } else { i + 1 },
                        },
                        task_site: None,
                    })
                    .collect();
                let index = CallSiteIndex::new(sites.iter().collect());
                assert!(index.max_end.len() <= 4 * n);
                for start in 0..n {
                    let location = Location {
                        display: None,
                        path: "calls.wi".into(),
                        start,
                        end: if nested { 2 * n } else { n + 1 },
                    };
                    let found = index.containing(&location);
                    assert_eq!(
                        found.map(|site| site.target.as_str()),
                        nested.then_some("f0")
                    );
                    assert!(
                        index.visits.get() <= 8 * (n.ilog2() as usize + 1),
                        "n={n} nested={nested} visits={}",
                        index.visits.get()
                    );
                }
                let foreign = Location {
                    display: None,
                    path: "foreign.wi".into(),
                    start: 0,
                    end: 1,
                };
                assert!(index.containing(&foreign).is_none());
            }
        }
    }

    fn fixture(n: usize) -> Snapshot {
        let mut semantic = SemanticFacts::default();
        let functions = (0..n)
            .map(|i| {
                let id = format!("f{i}");
                let location = Location {
                    display: None,
                    path: "test.wi".into(),
                    start: i * 10,
                    end: i * 10 + 10,
                };
                semantic.flows.push(semantic::Flow {
                    function: id.clone(),
                    nodes: vec![],
                    entry: 0,
                    complete: true,
                });
                Function {
                    synthetic_kind: crate::qualified_name::SyntheticKind::Source,
                    identity: None,
                    source_name: None,
                    body_id: None,
                    body_location: None,
                    rename_calls: vec![],
                    rename_imports: vec![],
                    id,
                    module: "test".into(),
                    name: format!("f{i}"),
                    locations: vec![location],
                    synthetic: false,
                    fingerprint: String::new(),
                    body_fingerprint: String::new(),
                    callees: vec![],
                    runtime_effects: 0,
                    unknown: false,
                    unresolved: vec![],
                }
            })
            .collect();
        Snapshot {
            edit_context: None,
            version: 1,
            compiler: String::new(),
            compatibility: String::new(),
            workspace: String::new(),
            revision: String::new(),
            sources: BTreeMap::new(),
            functions,
            semantic,
        }
    }
    fn witness(s: &mut Snapshot, i: usize, bit: u16, kind: &str, operation: &str) {
        s.functions[i].runtime_effects |= bit;
        s.semantic.witnesses.entry(format!("f{i}")).or_default().push(serde_json::from_value(json!({"effect":bit,"witness":{
            "kind":kind,"cause":{"operation":operation,"location":{"path":"test.wi","start":i*10+1,"end":i*10+2}}
        }})).unwrap());
    }
    fn link(s: &mut Snapshot, caller: usize, callee: usize) {
        let id = s.functions[callee].id.clone();
        s.functions[caller].callees.push(id);
    }
    fn call_site(s: &mut Snapshot, caller: usize, callee: usize, spawned: bool) {
        let location = s.functions[caller].locations[0].clone();
        s.semantic
            .effect_calls
            .entry(format!("f{caller}"))
            .or_default()
            .push(semantic::EffectCall {
                target: format!("f{callee}"),
                indirect: None,
                fallback: vec![],
                task_site: spawned.then(|| location.clone()),
                location,
            });
    }
    #[test]
    fn spawn_edges_mask_suspension_evidence_and_preserve_other_effects() {
        let mut s = fixture(3);
        link(&mut s, 0, 1);
        link(&mut s, 1, 2);
        call_site(&mut s, 0, 1, true);
        call_site(&mut s, 1, 2, false);
        witness(
            &mut s,
            2,
            RuntimeEffects::MAY_SUSPEND.bits(),
            "runtime-capability",
            "yield",
        );
        witness(
            &mut s,
            2,
            RuntimeEffects::MAY_ALLOCATE.bits(),
            "runtime-capability",
            "array-allocation",
        );
        let states = Analysis::new(&s);
        let state = |function, effect| {
            states
                .typed_output(function)
                .into_iter()
                .find(|s| s.effect == effect)
                .unwrap()
                .state
        };
        assert_eq!(state(0, RuntimeEffects::MAY_SUSPEND.bits()), State::None);
        assert_eq!(state(1, RuntimeEffects::MAY_SUSPEND.bits()), State::May);
        assert_eq!(state(0, RuntimeEffects::MAY_ALLOCATE.bits()), State::May);
    }
    #[test]
    fn ordinary_mixed_edge_preserves_suspension_in_both_source_orders() {
        for modes in [[true, false], [false, true]] {
            let mut s = fixture(2);
            link(&mut s, 0, 1);
            for spawned in modes {
                call_site(&mut s, 0, 1, spawned);
            }
            witness(
                &mut s,
                1,
                RuntimeEffects::MAY_SUSPEND.bits(),
                "runtime-capability",
                "yield",
            );
            let state = Analysis::new(&s)
                .typed_output(0)
                .into_iter()
                .find(|s| s.effect == RuntimeEffects::MAY_SUSPEND.bits())
                .unwrap();
            assert_eq!(state.state, State::May);
            assert!(state.witness.is_some());
        }
    }
    #[test]
    fn spawned_builtin_witness_masks_only_child_suspension() {
        for operation in ["await", "channel-recv"] {
            let mut s = fixture(1);
            witness(
                &mut s,
                0,
                RuntimeEffects::MAY_SUSPEND
                    .union(RuntimeEffects::MAY_ALLOCATE)
                    .bits(),
                "runtime-capability",
                operation,
            );
            s.semantic.witnesses.get_mut("f0").unwrap()[0]
                .witness
                .spawned = Some(true);
            s.functions[0].runtime_effects &= !RuntimeEffects::MAY_SUSPEND.bits();
            for ordinary in [false, true] {
                if ordinary {
                    witness(
                        &mut s,
                        0,
                        RuntimeEffects::MAY_SUSPEND.bits(),
                        "runtime-capability",
                        "await",
                    );
                }
                let states = Analysis::new(&s).typed_output(0);
                let suspended = states
                    .iter()
                    .find(|s| s.effect == RuntimeEffects::MAY_SUSPEND.bits())
                    .unwrap();
                assert_eq!(
                    suspended.state,
                    if ordinary { State::May } else { State::None }
                );
                assert_eq!(suspended.witness.is_some(), ordinary);
                assert!(suspended.unknown_reasons.is_empty());
                let allocated = states
                    .iter()
                    .find(|s| s.effect == RuntimeEffects::MAY_ALLOCATE.bits())
                    .unwrap();
                assert_eq!(allocated.state, State::May);
            }
        }
    }
    #[test]
    fn spawned_indirect_unknown_does_not_seed_parent_suspension() {
        let mut s = fixture(2);
        link(&mut s, 0, 1);
        call_site(&mut s, 0, 1, true);
        s.semantic.effect_calls.get_mut("f0").unwrap()[0].indirect = Some("callback".into());
        s.functions[1].runtime_effects = RuntimeEffects::ALL.bits();
        s.functions[1].unknown = true;
        let states = Analysis::new(&s).typed_output(0);
        let suspended = states
            .iter()
            .find(|s| s.effect == RuntimeEffects::MAY_SUSPEND.bits())
            .unwrap();
        assert_eq!(suspended.state, State::None);
        let allocated = states
            .iter()
            .find(|s| s.effect == RuntimeEffects::MAY_ALLOCATE.bits())
            .unwrap();
        assert_eq!(allocated.state, State::Unknown);
    }
    #[test]
    fn spawned_indirect_witness_does_not_taint_an_ordinary_wait() {
        let mut s = fixture(2);
        link(&mut s, 0, 1);
        call_site(&mut s, 0, 1, true);
        s.semantic.effect_calls.get_mut("f0").unwrap()[0].indirect = Some("callback".into());
        s.functions[1].runtime_effects = RuntimeEffects::ALL.bits();
        witness(
            &mut s,
            0,
            RuntimeEffects::MAY_SUSPEND.bits(),
            "runtime-capability",
            "indirect-call",
        );
        witness(
            &mut s,
            0,
            RuntimeEffects::MAY_SUSPEND.bits(),
            "runtime-capability",
            "yield",
        );
        let suspended = Analysis::new(&s)
            .typed_output(0)
            .into_iter()
            .find(|s| s.effect == RuntimeEffects::MAY_SUSPEND.bits())
            .unwrap();
        assert_eq!(suspended.state, State::May);
        assert!(suspended.unknown_reasons.is_empty());
    }
    #[test]
    fn inherited_unknown_flag_keeps_spawn_boundary_mask() {
        let mut s = fixture(3);
        link(&mut s, 0, 1);
        link(&mut s, 1, 2);
        call_site(&mut s, 0, 1, true);
        call_site(&mut s, 1, 2, false);
        for function in &mut s.functions {
            function.unknown = true;
            function.runtime_effects = RuntimeEffects::ALL.bits();
        }
        s.functions[0].runtime_effects &= !RuntimeEffects::MAY_SUSPEND.bits();
        let analysis = Analysis::new(&s);
        let root = analysis.typed_output(0);
        assert_eq!(
            root.iter()
                .find(|state| state.effect == RuntimeEffects::MAY_SUSPEND.bits())
                .unwrap()
                .state,
            State::None
        );
        assert!(
            root.iter()
                .filter(|state| state.effect != RuntimeEffects::MAY_SUSPEND.bits())
                .all(|state| state.state == State::Unknown)
        );
        assert!(
            analysis
                .typed_output(1)
                .iter()
                .all(|state| state.state == State::Unknown)
        );
    }
    #[test]
    fn unknown_cycle_without_source_provenance_stays_fail_closed() {
        let mut s = fixture(3);
        link(&mut s, 0, 1);
        link(&mut s, 1, 2);
        link(&mut s, 2, 1);
        call_site(&mut s, 0, 1, true);
        for function in &mut s.functions {
            function.unknown = true;
        }
        let analysis = Analysis::new(&s);
        for function in 1..3 {
            assert!(
                analysis
                    .typed_output(function)
                    .iter()
                    .all(|state| state.state == State::Unknown)
            );
        }
        assert_eq!(
            analysis
                .typed_output(0)
                .into_iter()
                .find(|state| state.effect == RuntimeEffects::MAY_SUSPEND.bits())
                .unwrap()
                .state,
            State::None
        );
    }
    #[test]
    fn unresolved_spawn_sites_mask_only_their_own_unknown_effects() {
        for ordinary in [false, true] {
            let mut s = fixture(1);
            s.functions[0].unknown = true;
            s.functions[0].runtime_effects = RuntimeEffects::ALL
                .difference(RuntimeEffects::MAY_SUSPEND)
                .bits();
            for (target, spawned) in [("missing_spawned", true), ("missing_other", !ordinary)] {
                let location = s.functions[0].locations[0].clone();
                s.functions[0].unresolved.push(target.into());
                s.semantic
                    .unresolved_calls
                    .entry("f0".into())
                    .or_default()
                    .push(semantic::UnresolvedCall {
                        operation: target.into(),
                        target: Some(target.into()),
                        task_site: spawned.then(|| location.clone()),
                        location,
                    });
            }
            let states = Analysis::new(&s).typed_output(0);
            assert_eq!(
                states
                    .iter()
                    .find(|state| state.effect == RuntimeEffects::MAY_SUSPEND.bits())
                    .unwrap()
                    .state,
                if ordinary {
                    State::Unknown
                } else {
                    State::None
                }
            );
            assert!(
                states
                    .iter()
                    .filter(|state| state.effect != RuntimeEffects::MAY_SUSPEND.bits())
                    .all(|state| state.state == State::Unknown)
            );
        }
    }
    #[test]
    fn spawned_function_flow_fallback_does_not_reseed_suspension() {
        let mut s = fixture(2);
        link(&mut s, 0, 1);
        call_site(&mut s, 0, 1, true);
        let reason = "function-flow-unknown-storage";
        let site = &mut s.semantic.effect_calls.get_mut("f0").unwrap()[0];
        site.indirect = Some("callback".into());
        site.fallback.push(reason.into());
        s.functions[0]
            .unresolved
            .push(super::unresolved::UnresolvedReason::FunctionFlow(
                crate::semantic::function_flow::FunctionFlowReason::UnknownStorage,
            ));
        for function in &mut s.functions {
            function.unknown = true;
            function.runtime_effects = RuntimeEffects::ALL.bits();
        }
        s.functions[0].runtime_effects &= !RuntimeEffects::MAY_SUSPEND.bits();
        let states = Analysis::new(&s).typed_output(0);
        assert_eq!(
            states
                .iter()
                .find(|state| state.effect == RuntimeEffects::MAY_SUSPEND.bits())
                .unwrap()
                .state,
            State::None
        );
        assert!(
            states
                .iter()
                .find(|state| state.effect == RuntimeEffects::MAY_ALLOCATE.bits())
                .unwrap()
                .unknown_reasons
                .iter()
                .any(|reason| reason.code == UnknownReasonCode::FunctionFlowUnknownStorage)
        );
    }
    #[test]
    fn unresolved_target_with_flow_like_name_is_not_silently_filtered() {
        for name in ["function-flow-rephrased-target", "rephrased-target"] {
            let mut s = fixture(1);
            s.functions[0].unknown = true;
            s.functions[0].runtime_effects = RuntimeEffects::ALL.bits();
            s.functions[0].unresolved.push(name.into());
            let states = Analysis::new(&s).typed_output(0);
            assert!(
                states
                    .iter()
                    .any(|state| state.unknown_reasons.iter().any(|reason| {
                        reason.code == UnknownReasonCode::UnresolvedCallee
                            && reason.callee.as_deref() == Some(name)
                    }))
            );
        }
    }

    fn output(s: &Snapshot, i: usize) -> Value {
        Analysis::new(s).output(i)
    }
    fn reason(value: &Value, code: &str) -> bool {
        value[0]["unknown_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["code"] == code)
    }
    #[test]
    fn owned_effect_rows_match_borrowed_projection_for_shared_witnesses_and_reasons() {
        for n in [8, 32, 128] {
            let mut snapshot = fixture(n);
            witness(&mut snapshot, 0, 1, "panic", "panic");
            snapshot.functions[0]
                .unresolved
                .push("external::callee".into());
            for i in 1..n {
                link(&mut snapshot, i, i - 1);
            }
            let analysis = Analysis::new(&snapshot);
            for i in 0..n {
                let owned = analysis.typed_output(i);
                let borrowed = analysis.output_with(i, |value| value, |value| value, |value| value);
                assert_eq!(
                    serde_json::to_vec(&owned).unwrap(),
                    serde_json::to_vec(&borrowed).unwrap()
                );
                assert_eq!(
                    owned.len(),
                    RuntimeEffects::ALL.bits().count_ones() as usize
                );
                assert_eq!(owned.len(), Analysis::typed_unavailable().len());
                assert!(
                    owned
                        .iter()
                        .all(|state| state.effect != RuntimeEffects::MAY_CHECKED_PANIC.bits())
                );
                assert!(owned.iter().any(|state| state.witness.is_some()));
                assert!(owned.iter().any(|state| !state.unknown_reasons.is_empty()));
            }
        }
    }

    #[test]
    fn pure_is_none() {
        assert_eq!(output(&fixture(1), 0)[0]["state"], "none");
    }
    #[test]
    fn local_witness_is_may() {
        let mut s = fixture(1);
        witness(&mut s, 0, 1, "runtime-capability", "array-allocation");
        assert_eq!(output(&s, 0)[0]["state"], "may");
    }
    #[test]
    fn witness_has_location() {
        let mut s = fixture(1);
        witness(&mut s, 0, 1, "panic", "panic");
        assert_eq!(output(&s, 0)[0]["witness"]["location"]["start"], 1);
    }
    #[test]
    fn each_bit_is_independent() {
        let mut s = fixture(1);
        witness(&mut s, 0, 2, "runtime-capability", "sleep");
        let v = output(&s, 0);
        assert_eq!(v[0]["state"], "none");
        assert_eq!(v[1]["state"], "may");
    }
    #[test]
    fn missing_body_is_unknown() {
        let mut s = fixture(1);
        s.semantic.flows.clear();
        assert!(reason(&output(&s, 0), "missing-body"));
    }
    #[test]
    fn incomplete_flow_is_unknown() {
        let mut s = fixture(1);
        s.semantic.flows[0].complete = false;
        assert!(reason(&output(&s, 0), "incomplete-flow"));
    }
    #[test]
    fn unresolved_callee_is_unknown() {
        let mut s = fixture(1);
        s.functions[0].callees.push("absent".into());
        assert!(reason(&output(&s, 0), "unresolved-callee"));
    }
    #[test]
    fn explicit_unresolved_is_unknown() {
        let mut s = fixture(1);
        s.functions[0].unresolved.push("callee".into());
        assert!(reason(&output(&s, 0), "unresolved-callee"));
    }
    #[test]
    fn unresolved_reason_prefers_call_site_over_declaration() {
        let mut s = fixture(2);
        link(&mut s, 1, 0);
        s.functions[0].unresolved.push("callee".into());
        s.semantic.unresolved_calls.insert(
            "f0".into(),
            vec![semantic::UnresolvedCall {
                operation: "callee".into(),
                target: None,
                task_site: None,
                location: Location {
                    display: None,
                    path: "test.wi".into(),
                    start: 3,
                    end: 7,
                },
            }],
        );
        for i in [0, 1] {
            let value = output(&s, i);
            for effect in value.as_array().unwrap() {
                assert_eq!(effect["state"], "unknown");
                assert_eq!(effect["unknown_reasons"][0]["location"]["start"], 3);
                assert_eq!(effect["unknown_reasons"][0]["location"]["end"], 7);
                assert_eq!(effect["unknown_reasons"][0]["callee"], "callee");
            }
        }
    }
    #[test]
    fn indirect_witness_is_unknown() {
        let mut s = fixture(1);
        witness(&mut s, 0, 1, "runtime-capability", "indirect-call");
        assert_eq!(output(&s, 0)[0]["state"], "unknown");
        assert!(reason(&output(&s, 0), "indirect-call"));
    }

    #[test]
    fn unresolved_edge_names_target_and_uses_its_call_site() {
        let mut s = fixture(2);
        link(&mut s, 1, 0);
        s.functions[0].callees.push("absent::method".into());
        s.semantic.effect_calls.insert(
            "f0".into(),
            vec![semantic::EffectCall {
                indirect: None,
                fallback: Vec::new(),
                target: "absent::method".into(),
                location: Location {
                    display: None,
                    path: "test.wi".into(),
                    start: 3,
                    end: 7,
                },
                task_site: None,
            }],
        );
        for i in [0, 1] {
            let value = output(&s, i);
            for effect in value.as_array().unwrap() {
                assert_eq!(effect["unknown_reasons"][0]["callee"], "absent::method");
                assert_eq!(effect["unknown_reasons"][0]["location"]["start"], 3);
            }
        }
    }
    #[test]
    fn external_boundary_is_unknown() {
        let mut s = fixture(1);
        witness(&mut s, 0, 1, "external-boundary", "ffi");
        assert!(reason(&output(&s, 0), "external-interop"));
    }
    #[test]
    fn foreign_dispatch_wait_is_distinct_from_external_bounds() {
        for effect in [
            RuntimeEffects::MAY_SUSPEND,
            RuntimeEffects::MAY_IO,
            RuntimeEffects::MAY_ALLOCATE,
        ] {
            for conservative in [false, true] {
                for external in [false, true] {
                    for transitive in [false, true] {
                        let mut s = fixture(2);
                        witness(
                            &mut s,
                            1,
                            effect.bits(),
                            if external {
                                "external-boundary"
                            } else {
                                "wait"
                            },
                            "extern rust",
                        );
                        s.semantic.witnesses.get_mut("f1").unwrap()[0]
                            .witness
                            .cause
                            .as_mut()
                            .unwrap()
                            .is_conservative = conservative;
                        link(&mut s, 0, 1);
                        s.functions[0].runtime_effects = effect.bits();
                        let state = Analysis::new(&s)
                            .typed_output(usize::from(!transitive))
                            .into_iter()
                            .find(|state| state.effect == effect.bits())
                            .unwrap();
                        assert_eq!(
                            state.state,
                            if effect == RuntimeEffects::MAY_SUSPEND && !conservative && !external {
                                State::May
                            } else {
                                State::Unknown
                            },
                            "{effect:?} conservative={conservative} external={external} transitive={transitive}"
                        );
                    }
                }
            }
        }
    }
    #[test]
    fn unavailable_witness_is_unknown() {
        let mut s = fixture(1);
        witness(&mut s, 0, 1, "unavailable", "opaque");
        assert!(reason(&output(&s, 0), "missing-witness"));
    }
    #[test]
    fn missing_source_is_unknown() {
        let mut s = fixture(1);
        witness(&mut s, 0, 1, "panic", "panic");
        s.semantic.witnesses.get_mut("f0").unwrap()[0]
            .witness
            .cause
            .as_mut()
            .unwrap()
            .source = super::super::evidence::CauseSource::Located { location: None };
        assert!(reason(&output(&s, 0), "missing-source"));
    }
    #[test]
    fn transitive_may_keeps_origin() {
        let mut s = fixture(2);
        link(&mut s, 0, 1);
        witness(&mut s, 1, 1, "panic", "panic");
        assert_eq!(output(&s, 0)[0]["witness"]["function"], "f1");
    }
    #[test]
    fn transitive_unknown_never_becomes_may() {
        let mut s = fixture(2);
        link(&mut s, 0, 1);
        s.semantic.flows[1].complete = false;
        assert_eq!(output(&s, 0)[0]["state"], "unknown");
    }
    #[test]
    fn mixed_paths_keep_reasons() {
        let mut s = fixture(3);
        link(&mut s, 0, 1);
        link(&mut s, 0, 2);
        witness(&mut s, 1, 1, "panic", "panic");
        s.semantic.flows[2].complete = false;
        let v = output(&s, 0);
        assert_eq!(v[0]["state"], "may");
        assert!(reason(&v, "incomplete-flow"));
    }
    #[test]
    fn local_mixed_keeps_reasons() {
        let mut s = fixture(1);
        witness(&mut s, 0, 1, "panic", "panic");
        s.semantic.flows[0].complete = false;
        let v = output(&s, 0);
        assert_eq!(v[0]["state"], "may");
        assert!(reason(&v, "incomplete-flow"));
    }
    #[test]
    fn distinct_reason_categories_survive() {
        let mut s = fixture(2);
        link(&mut s, 0, 1);
        s.semantic.flows[1].complete = false;
        s.functions[1].unresolved.push("callee".into());
        let v = output(&s, 0);
        assert!(reason(&v, "incomplete-flow"));
        assert!(reason(&v, "unresolved-callee"));
    }
    #[test]
    fn unknown_cycle_terminates() {
        let mut s = fixture(2);
        link(&mut s, 0, 1);
        link(&mut s, 1, 0);
        s.semantic.flows[1].complete = false;
        assert_eq!(output(&s, 0)[0]["state"], "unknown");
    }
    #[test]
    fn pure_cycle_is_none() {
        let mut s = fixture(2);
        link(&mut s, 0, 1);
        link(&mut s, 1, 0);
        assert_eq!(output(&s, 0)[0]["state"], "none");
    }
    #[test]
    fn bound_only_cycle_is_unknown() {
        let mut s = fixture(2);
        link(&mut s, 0, 1);
        link(&mut s, 1, 0);
        for f in &mut s.functions {
            f.runtime_effects = 1;
        }
        assert_eq!(output(&s, 0)[0]["state"], "unknown");
    }
    #[test]
    fn duplicate_edges_do_not_duplicate_reasons() {
        let mut s = fixture(2);
        link(&mut s, 0, 1);
        link(&mut s, 0, 1);
        s.semantic.flows[1].complete = false;
        assert_eq!(
            output(&s, 0)[0]["unknown_reasons"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }
    #[test]
    fn disconnected_unknown_does_not_taint_pure() {
        let mut s = fixture(2);
        s.semantic.flows[1].complete = false;
        assert_eq!(output(&s, 0)[0]["state"], "none");
    }
    #[test]
    fn foreign_owner_is_not_local_evidence() {
        let mut s = fixture(1);
        witness(&mut s, 0, 1, "panic", "panic");
        s.semantic.witnesses.get_mut("f0").unwrap()[0].witness.owner = Some("foreign".into());
        assert_eq!(output(&s, 0)[0]["state"], "unknown");
    }
    #[test]
    fn out_of_range_is_not_local_evidence() {
        let mut s = fixture(1);
        witness(&mut s, 0, 1, "panic", "panic");
        s.functions[0].locations.clear();
        assert_eq!(output(&s, 0)[0]["state"], "unknown");
    }
    #[test]
    fn safety_bits_are_unchanged() {
        let mut s = fixture(1);
        s.functions[0].runtime_effects = 63;
        s.functions[0].unknown = true;
        let before = s.functions.clone();
        let _ = output(&s, 0);
        assert_eq!(s.functions, before);
    }
    #[test]
    fn indirect_bucket_does_not_promote_candidate_witness() {
        let mut s = fixture(2);
        s.functions[0].id = "$indirect-arity:1".into();
        s.functions[0].synthetic_kind = crate::qualified_name::SyntheticKind::Indirect {
            slot: 1,
            wildcard: false,
        };
        s.functions[0].synthetic = true;
        s.functions[0].runtime_effects = 1;
        link(&mut s, 0, 1);
        witness(&mut s, 1, 1, "panic", "panic");
        assert_eq!(output(&s, 0)[0]["state"], "unknown");
    }
    #[test]
    fn unavailable_symbol_has_all_unknown() {
        assert!(
            Analysis::unavailable()
                .as_array()
                .unwrap()
                .iter()
                .all(|v| v["state"] == "unknown")
        );
    }
    #[test]
    fn bound_cycle_beside_witness_retains_uncertainty() {
        let mut s = fixture(3);
        link(&mut s, 0, 1);
        link(&mut s, 1, 2);
        link(&mut s, 2, 1);
        for f in &mut s.functions {
            f.runtime_effects = 1;
        }
        witness(&mut s, 0, 1, "panic", "panic");
        let v = output(&s, 0);
        assert_eq!(v[0]["state"], "may");
        assert!(reason(&v, "missing-witness"));
    }
    #[test]
    fn unexplained_unknown_flag_remains_fail_closed() {
        let mut s = fixture(1);
        s.functions[0].unknown = true;
        witness(&mut s, 0, 1, "panic", "panic");
        let v = output(&s, 0);
        assert_eq!(v[0]["state"], "may");
        assert!(reason(&v, "unresolved-callee"));
        assert_eq!(v[1]["state"], "unknown");
    }
    #[test]
    fn deterministic_graph_counts() {
        for shape in ["chain", "fanout", "cycle"] {
            for n in [16, 64, 256, 1024] {
                let mut s = fixture(n);
                for i in 1..n {
                    link(&mut s, if shape == "fanout" { 0 } else { i - 1 }, i);
                }
                if shape == "cycle" {
                    link(&mut s, n - 1, 0);
                }
                for i in if shape == "fanout" { 1..n } else { n - 1..n } {
                    witness(&mut s, i, 1, "panic", "panic");
                    s.semantic.flows[i].complete = false;
                }
                let a = Analysis::new(&s);
                let e = if shape == "cycle" { n } else { n - 1 };
                assert!(
                    a.edge_visits <= (COUNT + 1) * e,
                    "{shape} {n}: {}",
                    a.edge_visits
                );
                assert_eq!(a.output(0)[0]["state"], "may");
                assert!(reason(&a.output(0), "incomplete-flow"));
                println!(
                    "three-state shape={shape} vertices={n} edges={e} visits={} summary_slots={}",
                    a.edge_visits,
                    n * COUNT * (REASONS.len() + 1)
                );
            }
        }
    }

    #[test]
    fn named_unresolved_evidence_is_shared_across_deep_callers() {
        for n in [16, 64, 256, 1024] {
            let mut s = fixture(n);
            for i in 1..n {
                link(&mut s, i - 1, i);
            }
            s.semantic.unresolved_calls.insert(
                format!("f{}", n - 1),
                (0..n)
                    .map(|i| semantic::UnresolvedCall {
                        operation: "receiver.work".into(),
                        target: None,
                        task_site: None,
                        location: Location {
                            display: None,
                            path: "test.wi".into(),
                            start: i,
                            end: i + 1,
                        },
                    })
                    .collect(),
            );
            let analysis = Analysis::new(&s);
            assert_eq!(analysis.reasons.len(), 1);
            assert_eq!(
                analysis.edge_visits,
                RuntimeEffects::ALL.bits().count_ones() as usize * (n - 1)
            );
            assert_eq!(
                analysis.output(0)[0]["unknown_reasons"][0]["callee"],
                "receiver.work"
            );
            println!(
                "named reasons n={n} stored=1 visits={}",
                analysis.edge_visits
            );
        }
    }
}
