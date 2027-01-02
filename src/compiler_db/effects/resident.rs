use super::*;
mod dispatch;
use crate::compiler_db::captured::PublicationReads;
use anyhow::{Context, Result};
pub(crate) use dispatch::DispatchImports;
#[cfg(test)]
pub(crate) use dispatch::take_work as take_dispatch_work;

use crate::semantic::indirect_lock::{FunctionValue, IndirectInputs};

type ValueOwner = (UnitId, Option<FunctionId>);
type ValueBucket = (UnitId, u64, Option<String>);
type Signature = (u64, Option<String>);
type Reader = (UnitId, FunctionId);
type Created = std::rc::Rc<Vec<FunctionValue>>;
// Both maps share per-owner value lists. An open call reads one signature
// and its wildcard, or the matching arity when no signature is available.
#[derive(Default, Clone)]
pub(super) struct Values {
    owners: im::HashMap<ValueOwner, Created>,
    candidates: crate::semantic::indirect_lock::CandidateIndex,
    open: im::HashMap<Reader, std::rc::Rc<Vec<Signature>>>,
    reads: im::HashMap<Signature, usize>,
    arities: im::HashMap<u64, usize>,
    touched: im::HashSet<ValueOwner>,
    by_signature: im::HashMap<ValueBucket, im::HashSet<ValueOwner>>,
    by_arity: im::HashMap<(UnitId, u64), im::HashSet<ValueOwner>>,
}
fn remove_owner<K: Clone + Eq + std::hash::Hash>(
    map: &mut im::HashMap<K, im::HashSet<ValueOwner>>,
    key: K,
    owner: ValueOwner,
) {
    if let Some(list) = map.get_mut(&key) {
        list.remove(&owner);
        if list.is_empty() {
            map.remove(&key);
        }
    }
}
impl Values {
    fn replace_calls(&mut self, owner: Reader, next: Option<std::rc::Rc<Vec<Signature>>>) {
        if let Some(old) = self.open.remove(&owner) {
            for key in old.iter() {
                let count = self
                    .reads
                    .get_mut(key)
                    .expect("registered candidate reader");
                *count -= 1;
                if *count == 0 {
                    self.reads.remove(key);
                }
                let count = self.arities.get_mut(&key.0).expect("registered arity");
                *count -= 1;
                if *count == 0 {
                    self.arities.remove(&key.0);
                }
            }
        }
        if let Some(calls) = next {
            for key in calls.iter() {
                *self.reads.entry(key.clone()).or_default() += 1;
                *self.arities.entry(key.0).or_default() += 1;
            }
            self.open.insert(owner, calls);
        }
    }
    fn reads(&self, key: &Signature) -> bool {
        if key.1.is_none() {
            self.arities.contains_key(&key.0)
        } else {
            self.reads.contains_key(key) || self.reads.contains_key(&(key.0, None))
        }
    }
    fn replace(&mut self, owner: ValueOwner, new: Option<Created>) {
        if let Some(old) = self.owners.remove(&owner) {
            for v in old.iter() {
                self.candidates
                    .value(owner.0, v.target, v.bit, v.key.clone(), false);
                remove_owner(
                    &mut self.by_signature,
                    (owner.0, v.bit, v.key.clone()),
                    owner,
                );
                remove_owner(&mut self.by_arity, (owner.0, v.bit), owner);
            }
        }
        if let Some(values) = new {
            for v in values.iter() {
                self.candidates
                    .value(owner.0, v.target, v.bit, v.key.clone(), true);
                self.by_signature
                    .entry((owner.0, v.bit, v.key.clone()))
                    .or_default()
                    .insert(owner);
                self.by_arity
                    .entry((owner.0, v.bit))
                    .or_default()
                    .insert(owner);
            }
            self.owners.insert(owner, values);
        }
    }
}
#[derive(Clone, Copy, Debug)]
pub(crate) enum EvidenceKind {
    Runtime,
    Purity,
    Loan,
    Contract,
}
impl EvidenceKind {
    fn required(self, id: FunctionId) -> bool {
        match self {
            Self::Purity => !(id.owner_type().is_some() && id.name().as_ref() == "init"),
            Self::Loan => !id.is_lambda(),
            Self::Runtime | Self::Contract => true,
        }
    }
}

impl EffectQueries {
    pub(crate) fn wait_candidates(
        &self,
        bit: u64,
        key: Option<String>,
    ) -> crate::semantic::indirect_lock::Candidates {
        self.values
            .borrow()
            .candidates
            .matching(HashSet::from([(bit, key)]))
    }
    pub(super) fn observed<T>(
        &self,
        unit: UnitId,
        id: FunctionId,
        kind: EvidenceKind,
        value: Option<T>,
    ) -> Option<T> {
        if value.is_none()
            && kind.required(id)
            && self
                .fallback
                .as_ref()
                .is_some_and(|base| base.has_retained_body(unit, id))
        {
            self.unavailable
                .borrow_mut()
                .get_or_insert_with(|| format!("missing {kind:?} dependency evidence for {id}"));
        }
        value
    }
    pub(crate) fn require_phase(&self, unit: UnitId, facts: &Arc<UnitEffects>) -> Result<()> {
        anyhow::ensure!(
            self.completed
                .borrow()
                .get(&unit)
                .is_some_and(|result| Arc::ptr_eq(result, facts)),
            "mismatched analysis generation"
        );
        self.require_retained_proofs(unit)?;
        if let Some(captures) = self.analysis.borrow().as_ref() {
            anyhow::ensure!(captures.contains_key(&unit), "missing effects projection");
        }
        Ok(())
    }
    pub(crate) fn require_available(&self) -> Result<()> {
        if let Some(reason) = self.unavailable.borrow().as_ref() {
            anyhow::bail!("semantic evidence unavailable: {reason}");
        }
        Ok(())
    }
    // An unchanged lexical slot can still require fresh witness locations
    // and panic evidence. Inspect only values created by the edited roots.
    pub(crate) fn changed_lexical_targets(
        &self,
        unit: UnitId,
        roots: &[FunctionId],
        first: usize,
    ) -> HashSet<FunctionId> {
        let mut changed = HashSet::new();
        if roots.iter().any(|id| id.is_lambda()) {
            let values = self.values.borrow();
            for &id in roots {
                if let Some(created) = values.owners.get(&(unit, Some(id))) {
                    changed.extend(
                        created
                            .iter()
                            .filter(|v| v.span.end >= first)
                            .filter_map(|v| v.target.filter(|id| id.is_lambda())),
                    );
                }
            }
        }
        changed
    }
    pub(crate) fn workspace_candidates(
        &self,
        calls: &[crate::semantic::indirect_lock::IndirectCall],
    ) -> crate::semantic::indirect_lock::Candidates {
        let keys = calls
            .iter()
            .filter(|c| c.targets.is_none())
            .map(|c| (c.bit, c.key.clone()))
            .collect();
        self.values.borrow().candidates.matching(keys)
    }
    // Open calls consume a workspace candidate set. A joint flow solve can
    // already cover the affected readers (e.g. withdrawing a lambda argument).
    // Never inherit another reader's proof across a membership change.
    pub(crate) fn validate_open_targets(
        &self,
        base: &Self,
        unit: UnitId,
        roots: &[FunctionId],
        joint: &Self,
    ) -> Result<()> {
        let next = self.values.borrow();
        let old = base.values.borrow();
        if next.open.is_empty() {
            return Ok(());
        }
        let mut changed = HashSet::new();
        for key in &next.touched {
            for v in old
                .owners
                .get(key)
                .into_iter()
                .chain(next.owners.get(key))
                .flat_map(|vs| vs.iter())
            {
                let signature = (v.bit, v.key.clone());
                let target = (key.0, v.target);
                if next.reads(&signature)
                    && old.candidates.contains(&signature, target)
                        != next.candidates.contains(&signature, target)
                {
                    changed.insert(signature);
                }
            }
        }
        if changed.is_empty() {
            return Ok(());
        }

        // Subtract the jointly checked calls from the persistent counts.
        // This also covers wildcard signatures without scanning other units.
        let solved = joint.values.borrow();
        let mut remaining = next.clone();
        let mut keys = HashSet::new();
        for &id in roots {
            let reader = (unit, id);
            if let Some(calls) = next.open.get(&reader) {
                anyhow::ensure!(
                    solved.open.get(&reader) == Some(calls),
                    "changed joint callback inputs"
                );
                keys.extend(calls.iter().cloned());
                remaining.replace_calls(reader, None);
            }
        }
        anyhow::ensure!(
            !changed.iter().any(|s| remaining.reads(s)),
            "changed open callback target membership"
        );
        anyhow::ensure!(
            solved.candidates.same_members(&next.candidates, &keys),
            "changed joint callback candidates"
        );
        Ok(())
    }
    pub(crate) fn bind_values(
        &self,
        unit: UnitId,
        graph: &crate::semantic::call_graph::CallGraph,
        inputs: &mut IndirectInputs,
    ) {
        let region = self.fallback.is_some();
        // Argument-sensitive lock obligations also consume these typed bounds
        // in one-shot checks, before later units finish supplying values.
        let mut index = self.values.borrow_mut();
        if region && !index.open.is_empty() {
            for &id in graph.ids() {
                index.replace_calls((unit, id), None);
            }
        }
        let mut open = HashMap::<Reader, Vec<Signature>>::new();
        for c in inputs.calls.iter().filter(|c| c.targets.is_none()) {
            open.entry((unit, c.caller))
                .or_default()
                .push((c.bit, c.key.clone()));
        }
        for (key, calls) in open {
            index.replace_calls(key, Some(std::rc::Rc::new(calls)));
        }
        if region && !index.owners.is_empty() {
            for &id in graph.ids() {
                index.replace((unit, Some(id)), None);
            }
        }
        if region
            && !index.owners.is_empty()
            && inputs.calls.iter().any(|call| call.targets.is_none())
        {
            let mut readers = HashSet::new();
            let mut keys = HashSet::new();
            for call in &inputs.calls {
                if call.targets.is_some() {
                    continue;
                }
                if call.key.is_some() {
                    keys.insert((unit, call.bit, call.key.clone()));
                }
                keys.insert((unit, call.bit, None));
            }
            let untyped = inputs
                .calls
                .iter()
                .filter(|c| c.targets.is_none() && c.key.is_none())
                .fold(0, |mask, c| mask | c.bit);
            for key in &keys {
                let owners = if untyped & key.1 != 0 {
                    index.by_arity.get(&(unit, key.1))
                } else {
                    index.by_signature.get(key)
                };
                readers.extend(owners.into_iter().flatten().copied());
            }
            let mut visits = 0;
            for creator in readers {
                let values = &index.owners[&creator];
                visits += values.len();
                inputs.values.extend(
                    values
                        .iter()
                        .filter(|v| {
                            untyped & v.bit != 0 || keys.contains(&(unit, v.bit, v.key.clone()))
                        })
                        .cloned(),
                );
            }
            crate::query_stats::query_cache(|| {
                serde_json::json!({"callback_candidates":{"keys":keys.len(),"values":visits}})
                    .to_string()
            });
        }
        if inputs.values.is_empty() {
            return;
        }
        let mut grouped = HashMap::<_, Vec<_>>::new();
        for value in &inputs.values {
            let key = (unit, value.creator);
            if !region || !index.owners.contains_key(&key) {
                grouped.entry(key).or_default().push(value.clone());
            }
        }
        for (key, values) in grouped {
            index.replace(key, Some(std::rc::Rc::new(values)));
        }
    }
}
pub(crate) type RegionEdges = (FunctionId, Vec<(UnitId, FunctionId)>);

// A function-value bound can itself depend on one or more synthetic
// nodes. Materialize its closure up to the retained declaration frontier.
fn demand_equations<W: Clone + Ord>(
    roots: &[FunctionId],
    old: &UnitEffects,
    solution: &mut crate::semantic::effects::EffectSolution<W>,
    fresh: &crate::semantic::effects::EffectSolution<W>,
) -> Result<HashSet<FunctionId>> {
    let mut pending = roots.to_vec();
    let mut seen: HashSet<_> = roots.iter().copied().collect();
    let mut edges = 0;
    while let Some(id) = pending.pop() {
        let eq = fresh.equation(id).context("changed effect equation")?;
        edges += eq.edges.len();
        for &(target, _) in &eq.edges {
            if !old.callables.contains(&target)
                && !old.preemption_bodies.contains(&target)
                && seen.insert(target)
                && !solution.admit_leaf(target, fresh)
            {
                pending.push(target);
            }
        }
    }
    crate::query_stats::query_cache(|| {
        serde_json::json!({"equation_validation":{"edges":edges,"equations":seen.len()}})
            .to_string()
    });
    Ok(seen)
}

type Target = (UnitId, FunctionId);
type Edges = HashMap<Target, Vec<Target>>;
pub(crate) type InteractionReads = im::HashMap<Target, Arc<Vec<Target>>>;

/// Equations and non-call transfer reads share one forward contribution for
/// validation, reader registration and replacement (including empty edge lists).
struct Dependencies<'a> {
    unit: UnitId,
    imported: HashMap<FunctionId, Target>,
    solution: Option<&'a crate::semantic::effects::EffectSolution<EffectWitness>>,
    interactions: &'a InteractionReads,
}
impl Dependencies<'_> {
    fn read(&self, owner: FunctionId) -> Result<impl Iterator<Item = Target> + '_> {
        let equation = self
            .solution
            .and_then(|solution| solution.equation(owner))
            .with_context(|| format!("missing dependency equation for {owner}"))?;
        Ok(equation
            .edges
            .iter()
            .map(|&(id, _)| self.imported.get(&id).copied().unwrap_or((self.unit, id)))
            .chain(
                self.interactions
                    .get(&(self.unit, owner))
                    .into_iter()
                    .flat_map(|targets| targets.iter().copied()),
            ))
    }
    fn contribution(&self, owner: FunctionId) -> Result<Vec<Target>> {
        let mut edges: Vec<_> = self.read(owner)?.collect();
        edges.sort_unstable();
        edges.dedup();
        Ok(edges)
    }
}

impl EffectPlan {
    fn imported_targets(&self) -> HashMap<FunctionId, (UnitId, FunctionId)> {
        self.external
            .iter()
            .flat_map(|(&origin, targets)| targets.iter().map(move |&target| (target, origin)))
            .collect()
    }
}

#[derive(Default, Clone)]
pub(super) struct HelperBases {
    pub(super) seeds: im::HashMap<FunctionId, EffectWitness>,
    pub(super) cycles: im::HashSet<FunctionId>,
}

impl HelperBases {
    fn update_seed(
        &mut self,
        id: FunctionId,
        solution: &crate::semantic::effects::EffectSolution<EffectWitness>,
        fresh: &crate::semantic::effects::EffectSolution<EffectWitness>,
        replacement: &UnitEffects,
    ) {
        if solution
            .recursive_members(id)
            .is_none_or(|group| group.len() == 1)
        {
            if fresh
                .equation(id)
                .is_some_and(|eq| eq.edges.iter().any(|(target, _)| *target == id))
            {
                self.cycles.insert(id);
            } else {
                self.cycles.remove(&id);
            }
        }
        if let Some(&span) = replacement.plan.helpers.get(&id) {
            let witness = if let Some(&loop_span) = replacement.plan.loops.get(&id) {
                Some((NonpreemptibleReason::Loop, loop_span))
            } else if self.cycles.contains(&id) {
                Some((NonpreemptibleReason::Recursion, span))
            } else {
                None
            };
            if let Some((reason, source)) = witness {
                self.seeds.insert(
                    id,
                    EffectWitness::Helper {
                        reason,
                        owner: id,
                        source: (source.file_id.0, source.start, source.end),
                    },
                );
            } else {
                self.seeds.remove(&id);
            }
        }
    }
}

pub(crate) struct RegionDelta {
    pub(in crate::compiler_db) flow: crate::semantic::function_flow::resident::Index,
    values: Vec<(ValueOwner, Option<Created>)>,
    open: Vec<(Reader, Option<std::rc::Rc<Vec<Signature>>>)>,
    unit: UnitId,
    pub(in crate::compiler_db) result: Arc<UnitEffects>,
    solution: Arc<crate::semantic::effects::EffectSolution<EffectWitness>>,
    io: Arc<crate::semantic::effects::EffectSolution<u8>>,
    helpers: HelperBases,
    pub(crate) affected: HashSet<FunctionId>,
    pub(crate) compared: usize,
    pub(crate) recomputed: usize,
}

impl RegionDelta {
    pub(crate) fn matches(
        &self,
        id: FunctionId,
        seed: &EffectSummary<EffectWitness>,
        summary: &EffectSummary<EffectWitness>,
    ) -> bool {
        self.solution
            .equation(id)
            .is_some_and(|eq| same_seed(&eq.seed, seed))
            && self
                .result
                .facts
                .get(&id)
                .is_some_and(|fact| fact.effects() == summary.effects())
    }
}

struct UnitState {
    result: Arc<UnitEffects>,
    solution: Arc<crate::semantic::effects::EffectSolution<EffectWitness>>,
    io: Arc<crate::semantic::effects::EffectSolution<u8>>,
    helpers: HelperBases,
    purity: crate::semantic::effects::FactMap<
        FunctionId,
        crate::semantic::type_checker::purity::PuritySummary,
    >,
    defaults: crate::semantic::effects::FactMap<
        FunctionId,
        crate::semantic::type_checker::purity::DefaultSeed,
    >,
    loans: crate::semantic::effects::FactMap<FunctionId, Option<Span>>,
    contracts: Arc<EffectFacts<EffectWitness>>,
    params: Arc<super::ParamContracts>,
}

impl EffectQueries {
    pub(crate) fn evidence_body(&self, unit: UnitId, id: FunctionId) -> Option<BodyId> {
        if let Some(state) = self.completed.borrow().get(&unit) {
            return state.plan.bodies.get(&id).copied();
        }
        self.fallback.as_ref()?.evidence_body(unit, id)
    }
    pub(crate) fn require_retained_proofs(&self, unit: UnitId) -> Result<()> {
        anyhow::ensure!(
            self.lock_globals.borrow().contains_key(&unit)
                || self.empty_locks.borrow().contains_key(&unit)
                || self.lock_orders.borrow().contains_key(&unit),
            "missing retained lock identities"
        );
        anyhow::ensure!(
            self.lock_orders.borrow().contains_key(&unit)
                || self.empty_locks.borrow().contains_key(&unit),
            "missing retained lock proof"
        );
        anyhow::ensure!(
            self.static_initializers.has_evidence(unit),
            "missing closed safety proof"
        );
        Ok(())
    }
    pub(crate) fn require_evidence(
        &self,
        unit: UnitId,
        id: FunctionId,
        body: BodyId,
    ) -> Result<()> {
        anyhow::ensure!(
            self.evidence_body(unit, id) == Some(body),
            "missing or stale effect body identity for {id}"
        );
        anyhow::ensure!(
            self.purity(unit, id).is_some() || !EvidenceKind::Purity.required(id),
            "missing purity evidence for {id}"
        );
        anyhow::ensure!(
            self.loan_retention(unit, id).is_some() || !EvidenceKind::Loan.required(id),
            "missing loan evidence for {id}"
        );
        anyhow::ensure!(
            self.contract_summary(unit, id).is_some(),
            "missing contract evidence for {id}"
        );
        anyhow::ensure!(
            self.effect_capabilities(unit, id).is_some()
                && self.effect_evidence(unit, id).is_some(),
            "missing runtime evidence for {id}"
        );
        anyhow::ensure!(
            self.component_rank(unit, id).is_some(),
            "missing effect equation for {id}"
        );
        Ok(())
    }
    /// Validate only the dependencies the fragment actually reads. Existing
    /// source owners require complete evidence; external/builtin declarations
    /// without an executable owner retain their authoritative unknown semantics.
    pub(crate) fn require_dependencies(
        &self,
        unit: UnitId,
        previous: &Self,
        proofs: &Self,
        required: impl Fn(UnitId, FunctionId) -> bool,
    ) -> Result<()> {
        let units = self.completed.borrow();
        let state = units
            .get(&unit)
            .context("missing candidate dependency inventory")?;
        let imported = state.plan.imported_targets();
        let solutions = self.solutions.borrow();
        let dependencies = Dependencies {
            unit,
            imported,
            solution: solutions.get(&unit).map(Arc::as_ref),
            interactions: &self.interaction_reads.borrow(),
        };
        let mut checked = HashSet::new();
        let mut edges = 0;
        let result = (|| -> Result<()> {
            for &owner in state.plan.bodies.keys() {
                for (provider, target) in dependencies.read(owner)? {
                    edges += 1;
                    if provider == unit && state.plan.bodies.contains_key(&target) {
                        continue;
                    }
                    if (required(provider, target) || previous.has_retained_body(provider, target))
                        && checked.insert((provider, target))
                    {
                        proofs.require_retained_proofs(provider)?;
                        previous.require_evidence(
                            provider,
                            target,
                            previous
                                .evidence_body(provider, target)
                                .with_context(|| format!("missing dependency body for {target}"))?,
                        )?;
                    }
                }
            }
            Ok(())
        })();
        crate::query_stats::query_cache(|| {
            serde_json::json!({"candidate_dependencies":{"edges":edges,"owners":checked.len()}})
                .to_string()
        });
        result
    }

    pub(crate) fn retains_regions(&self) -> bool {
        self.resident_helpers.borrow().is_some()
    }
    pub(crate) fn empty_provider(&self, unit: UnitId) -> bool {
        self.completed
            .borrow()
            .get(&unit)
            .is_none_or(|u| u.plan.bodies.is_empty())
    }
    pub(crate) fn has_retained_body(&self, unit: UnitId, id: FunctionId) -> bool {
        self.completed
            .borrow()
            .get(&unit)
            .map(|state| state.plan.bodies.contains_key(&id))
            .unwrap_or_else(|| {
                self.fallback
                    .as_ref()
                    .is_some_and(|base| base.has_retained_body(unit, id))
            })
    }
    pub(crate) fn reader_owner(
        &self,
        unit: UnitId,
        id: FunctionId,
        index: &crate::compiler_db::ids::BodyIndex,
    ) -> FunctionId {
        if !id.is_lambda() {
            if id.owner_type().is_none() {
                return id;
            }
            let mut base = self;
            while let Some(previous) = &base.fallback {
                base = previous;
            }
            let methods = base.methods.borrow();
            if methods
                .owners
                .get(&(unit, id))
                .is_some_and(|owner| owner.unit != unit)
            {
                return id;
            }
            return methods.injected.get(&(unit, id)).copied().unwrap_or(id);
        }
        let units = self.completed.borrow();
        if let Some(state) = units.get(&unit) {
            return state
                .plan
                .bodies
                .get(&id)
                .map_or(id, |body| source_callable(index, index.root_body(*body)));
        }
        self.fallback
            .as_ref()
            .map_or(id, |base| base.reader_owner(unit, id, index))
    }
    pub(crate) fn component_rank(&self, unit: UnitId, id: FunctionId) -> Option<usize> {
        if let Some(solution) = self.solutions.borrow().get(&unit) {
            return solution.component_rank(id);
        }
        self.fallback.as_ref()?.component_rank(unit, id)
    }
    pub(crate) fn is_recursive(&self, unit: UnitId, id: FunctionId) -> bool {
        self.solutions
            .borrow()
            .get(&unit)
            .is_some_and(|solution| solution.recursive_members(id).is_some())
    }
    pub(crate) fn recursive_members(
        &self,
        unit: UnitId,
        id: FunctionId,
    ) -> Option<Vec<FunctionId>> {
        if let Some(solution) = self.solutions.borrow().get(&unit) {
            return solution.recursive_members(id).map(<[_]>::to_vec);
        }
        self.fallback.as_ref()?.recursive_members(unit, id)
    }

    fn retained_unit(&self, unit: UnitId) -> Option<UnitState> {
        let result = self.completed.borrow().get(&unit).cloned();
        let Some(result) = result else {
            return self.fallback.as_ref()?.retained_unit(unit);
        };
        Some(UnitState {
            result,
            solution: self.solutions.borrow().get(&unit)?.clone(),
            io: self.io_solutions.borrow().get(&unit)?.clone(),
            helpers: self
                .resident_helpers
                .borrow()
                .as_ref()
                .and_then(|units| units.get(&unit))
                .cloned()
                .unwrap_or_default(),
            purity: self.purity_facts.borrow().get(&unit)?.clone(),
            defaults: self
                .purity_defaults
                .borrow()
                .get(&unit)
                .cloned()
                .unwrap_or_default(),
            loans: self.loan_retention_facts.borrow().get(&unit)?.clone(),
            contracts: self.contract_facts.borrow().get(&unit)?.clone(),
            params: self
                .contract_params
                .borrow()
                .get(&unit)
                .cloned()
                .unwrap_or_default(),
        })
    }

    /// Snapshot only the requested unit's persistent-map roots. No declaration
    /// producer, record restoration or whole-unit map copy runs here.
    pub(crate) fn inherit_retained_unit(&self, unit: UnitId) -> Result<()> {
        if self.completed.borrow().contains_key(&unit) {
            return Ok(());
        }
        let previous = self
            .fallback
            .as_ref()
            .and_then(|base| base.retained_unit(unit))
            .context("retained candidate unit")?;
        self.completed.borrow_mut().insert(unit, previous.result);
        self.solutions.borrow_mut().insert(unit, previous.solution);
        self.io_solutions.borrow_mut().insert(unit, previous.io);
        self.purity_facts.borrow_mut().insert(unit, previous.purity);
        self.purity_defaults
            .borrow_mut()
            .insert(unit, previous.defaults);
        self.loan_retention_facts
            .borrow_mut()
            .insert(unit, previous.loans);
        self.contract_facts
            .borrow_mut()
            .insert(unit, previous.contracts);
        self.contract_params
            .borrow_mut()
            .insert(unit, previous.params);
        if let Some(projection) = self
            .fallback
            .as_ref()
            .and_then(|base| base.projection_unit(unit))
        {
            self.contract_projection
                .borrow_mut()
                .insert(unit, projection);
        }
        self.resident_helpers
            .borrow_mut()
            .get_or_insert_with(HashMap::new)
            .insert(unit, previous.helpers);
        Ok(())
    }

    /// Body-derived summaries remain separate from runtime effects. A change
    /// in any of these facts schedules readers even when runtime bits agree.
    pub(crate) fn accept_region_facts(
        &self,
        unit: UnitId,
        roots: &[FunctionId],
        region: &Self,
    ) -> Result<HashSet<FunctionId>> {
        self.inherit_retained_unit(unit)?;
        let mut changed = HashSet::new();
        let mut reshaped = HashSet::new();
        let methods = region.methods.borrow();
        let copies = roots.iter().flat_map(|&source| {
            methods
                .defaults
                .get(&(unit, source))
                .into_iter()
                .flatten()
                .map(move |&id| (id, source))
        });
        let owners: Vec<_> = roots.iter().map(|&id| (id, id)).chain(copies).collect();
        self.replace_projection_owners(unit, &owners, region);
        for (id, source) in owners {
            match region.interaction_reads.borrow().get(&(unit, id)).cloned() {
                Some(reads) => {
                    self.interaction_reads
                        .borrow_mut()
                        .insert((unit, id), reads);
                }
                None => {
                    self.interaction_reads.borrow_mut().remove(&(unit, id));
                }
            }
            // Purity deliberately excludes allocation. Explicit initializers
            // still have effects, contracts and reference-loan contributions.
            let purity = region.purity(unit, source);
            anyhow::ensure!(
                purity.is_some() || !EvidenceKind::Purity.required(id),
                "changed purity summary"
            );
            // Only named callables own a loan summary. A lambda contributes
            // to its owner while retaining its own purity and contract facts.
            let loan = region.loan_retention(unit, id);
            anyhow::ensure!(
                loan.is_some() || !EvidenceKind::Loan.required(id),
                "changed loan summary"
            );
            let contract = region
                .contract_summary(unit, id)
                .context("changed contract summary")?;
            let params = region.contract_params(unit, id);
            if match (self.contract_params(unit, id), params.as_ref()) {
                (Some(before), Some(after)) => !before.same_for_callers(after),
                (None, None) => false,
                _ => true,
            } {
                reshaped.insert(id);
                changed.insert(id);
            }
            if self.purity(unit, id) != purity
                || self.loan_retention(unit, id) != loan
                || self.contract_summary(unit, id).as_ref() != Some(&contract)
            {
                changed.insert(id);
            }
            {
                let mut all = self.contract_params.borrow_mut();
                let all = Arc::make_mut(all.entry(unit).or_default());
                match params {
                    Some(params) => all.insert(id, params),
                    None => all.remove(&id),
                };
            }
            if id == source
                && let Some(seed) = region.default_purity(unit, source)
            {
                if self.default_purity(unit, id).as_ref() != Some(&seed) {
                    changed.insert(id);
                }
                self.purity_defaults
                    .borrow_mut()
                    .get_mut(&unit)
                    .expect("candidate default purity")
                    .insert(id, seed);
            }
            if let Some(purity) = purity {
                self.purity_facts
                    .borrow_mut()
                    .get_mut(&unit)
                    .expect("candidate purity")
                    .insert(id, purity);
            }
            if let Some(loan) = loan {
                self.loan_retention_facts
                    .borrow_mut()
                    .get_mut(&unit)
                    .expect("candidate loans")
                    .insert(id, loan);
            }
            Arc::make_mut(
                self.contract_facts
                    .borrow_mut()
                    .get_mut(&unit)
                    .expect("candidate contracts"),
            )
            .replace(id, contract);
        }
        drop(methods);
        self.refresh_contract_joins(unit, &reshaped, &mut changed)?;
        Ok(changed)
    }

    /// Re-solve the dispatch nodes above `changed` implementations. A caller
    /// can observe one implementation without a change of the whole union: it
    /// narrows a generic interface to an instantiation, and it substitutes its
    /// arguments into each implementation. Those nodes always reach callers.
    fn refresh_contract_joins(
        &self,
        unit: UnitId,
        reshaped: &HashSet<FunctionId>,
        changed: &mut HashSet<FunctionId>,
    ) -> Result<()> {
        let mut base = self;
        while let Some(previous) = &base.fallback {
            base = previous;
        }
        let methods = base.methods.borrow();
        let mut pending: Vec<_> = changed.iter().copied().collect();
        let mut joins = HashSet::new();
        while let Some(id) = pending.pop() {
            for &reader in methods.readers.get(&(unit, id)).into_iter().flatten() {
                if reshaped.contains(&id) || methods.instantiated.contains(&(unit, reader)) {
                    changed.insert(reader);
                }
                if joins.insert(reader) {
                    pending.push(reader);
                }
            }
        }
        if joins.is_empty() {
            return Ok(());
        }
        self.solve_contract_joins(unit, &joins, changed)
    }

    fn solve_contract_joins(
        &self,
        unit: UnitId,
        joins: &HashSet<FunctionId>,
        changed: &mut HashSet<FunctionId>,
    ) -> Result<()> {
        let mut base = self;
        while let Some(previous) = &base.fallback {
            base = previous;
        }
        let methods = base.methods.borrow();
        use crate::semantic::effects::{
            EffectProblem, EffectSummary, RuntimeEffects, witnessed_effects,
        };
        let mut graph = crate::semantic::call_graph::CallGraph::default();
        let mut leaves = Vec::new();
        let mut edges = 0;
        for &id in joins {
            let targets = &methods.joins[&(unit, id)];
            graph.merge(
                id,
                crate::semantic::call_graph::CallSites {
                    targets: targets.iter().copied().collect(),
                    ..Default::default()
                },
            );
            for &target in targets {
                edges += 1;
                if !joins.contains(&target) {
                    let summary = self
                        .contract_summary(unit, target)
                        .context("missing dispatch contract evidence")?;
                    leaves.push((target, summary));
                }
            }
        }
        let solve = |proven: bool| {
            let mut problem = EffectProblem::new();
            for &id in joins {
                problem = problem.body(id);
            }
            for (target, summary) in &leaves {
                problem = problem.seed(*target, RuntimeEffects::NONE, None);
                for bit in witnessed_effects() {
                    if summary.intersects(bit) && !(proven && summary.bounded().intersects(bit)) {
                        problem = problem.seed(*target, bit, summary.witness(bit).cloned());
                    }
                }
            }
            problem.solve_reachable(&graph)
        };
        let solved = solve(false);
        // An implementation that proves an effect outranks one that only
        // bounds it, as in the solve of the whole unit.
        let proven = leaves
            .iter()
            .any(|(_, summary)| summary.bounded() != RuntimeEffects::NONE)
            .then(|| solve(true));
        let mut facts = self.contract_facts.borrow_mut();
        let facts = Arc::make_mut(
            facts
                .get_mut(&unit)
                .context("missing candidate contracts")?,
        );
        let mut parameters = self.contract_params.borrow_mut();
        let parameters = Arc::make_mut(
            parameters
                .get_mut(&unit)
                .context("missing candidate parameters")?,
        );
        for &id in joins {
            let summary = solved.get(&id).context("unsolved dispatch contract")?;
            let bounded = proven.as_ref().map_or(RuntimeEffects::NONE, |proven| {
                let concrete = |summary: Option<&EffectSummary<EffectWitness>>, bit| {
                    summary
                        .and_then(|summary| summary.witness(bit))
                        .is_some_and(EffectWitness::is_concrete)
                };
                witnessed_effects()
                    .filter(|&bit| concrete(Some(summary), bit) && !concrete(proven.get(&id), bit))
                    .fold(RuntimeEffects::NONE, RuntimeEffects::union)
            });
            let summary = summary.clone().with_bounded(bounded);
            if let Some(contract) = parameters.get(&id) {
                // Waiting-only declaration unions also expose their own
                // contract. Keep its certainty and witnesses in this revision.
                anyhow::ensure!(
                    contract.shape.as_ref() == &Default::default() && contract.returned.is_empty(),
                    "unexpected parameterized dispatch body"
                );
                if contract.own != summary {
                    let contract = parameters.get_mut(&id).expect("checked dispatch parameter");
                    Arc::make_mut(contract).own = summary.clone();
                }
            }

            if facts.get(&id) != Some(&summary) {
                changed.insert(id);
                facts.replace(id, summary);
            }
        }
        crate::query_stats::query_cache(|| {
            serde_json::json!({"dispatch_validation":{"edges":edges}}).to_string()
        });
        Ok(())
    }

    pub(crate) fn publish_candidate(&self, candidate: &Self) {
        *self.interaction_reads.borrow_mut() = candidate.interaction_reads.borrow().clone();
        self.flow.replace(candidate.flow.borrow().clone());
        let mut values = candidate.values.borrow().clone();
        if self.fallback.is_none() {
            values.touched.clear();
        }
        self.values.replace(values);
        self.completed
            .borrow_mut()
            .extend(candidate.completed.borrow_mut().drain());
        self.solutions
            .borrow_mut()
            .extend(candidate.solutions.borrow_mut().drain());
        self.io_solutions
            .borrow_mut()
            .extend(candidate.io_solutions.borrow_mut().drain());
        self.purity_facts
            .borrow_mut()
            .extend(candidate.purity_facts.borrow_mut().drain());
        self.purity_defaults
            .borrow_mut()
            .extend(candidate.purity_defaults.borrow_mut().drain());
        self.loan_retention_facts
            .borrow_mut()
            .extend(candidate.loan_retention_facts.borrow_mut().drain());
        self.contract_facts
            .borrow_mut()
            .extend(candidate.contract_facts.borrow_mut().drain());
        self.contract_params
            .borrow_mut()
            .extend(candidate.contract_params.borrow_mut().drain());
        self.contract_projection.borrow_mut().extend(
            candidate
                .contract_projection
                .borrow_mut()
                .drain()
                .map(|(unit, inputs)| {
                    self.touch_contract_projection(unit);
                    (unit, inputs)
                }),
        );
        self.affected
            .borrow_mut()
            .extend(candidate.affected.borrow_mut().drain());
        if let Some(units) = candidate.resident_helpers.borrow_mut().take() {
            self.resident_helpers
                .borrow_mut()
                .get_or_insert_with(HashMap::new)
                .extend(units);
        }
    }

    // A failed owner may have many *callers* in the propagation queue.
    // Only its dependencies contribute to its diagnostic. Preserve the
    // joint group when a synthetic edge has no local equation.
    pub(crate) fn restrict_witness_group(
        &self,
        unit: UnitId,
        ids: &mut Vec<FunctionId>,
        mut pending: Vec<FunctionId>,
    ) {
        let solutions = self.solutions.borrow();
        let Some(solution) = solutions.get(&unit) else {
            return;
        };
        let completed: HashSet<_> = ids.iter().copied().collect();
        if pending.is_empty() || !pending.iter().all(|id| completed.contains(id)) {
            return;
        }
        let mut seen = HashSet::new();
        let mut edges = 0;
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                continue;
            }
            let Some(eq) = solution.equation(id) else {
                return;
            };
            edges += eq.edges.len();
            pending.extend(
                eq.edges
                    .iter()
                    .filter_map(|&(target, _)| completed.contains(&target).then_some(target)),
            );
        }
        ids.retain(|id| seen.contains(id));
        crate::query_stats::query_cache(|| {
            serde_json::json!({"witness_inputs":{"edges":edges,"bodies":seen.len()}}).to_string()
        });
    }

    // A retained external leaf has only the originating operation. Local
    // task loans also report the first retaining call in the callee. Solve
    // those paths jointly, in candidate coordinates, once per failing unit.
    pub(crate) fn extend_loan_paths<'a>(
        &self,
        unit: UnitId,
        ids: &mut Vec<FunctionId>,
        diagnostics: impl Iterator<Item = &'a crate::diagnostics::Diagnostic>,
    ) {
        let mut pending: Vec<_> = diagnostics
            .filter_map(|d| {
                if let crate::diagnostics::checking::Origin::TaskLoan(target) = d.production.origin
                {
                    Some(target)
                } else {
                    None
                }
            })
            .collect();
        if pending.is_empty() {
            return;
        }
        let mut seen = HashSet::new();
        let solutions = self.solutions.borrow();
        let mut edges = 0;
        while let Some(id) = pending.pop() {
            if !seen.insert(id) || !self.has_retained_body(unit, id) {
                continue;
            }
            ids.push(id);
            if let Some(eq) = solutions[&unit].equation(id) {
                edges += eq.edges.len();
                pending.extend(eq.edges.iter().filter_map(|&(target, _)| {
                    self.loan_retention(unit, target).flatten().map(|_| target)
                }));
            }
        }
        crate::query_stats::query_cache(|| {
            serde_json::json!({"loan_witness":{"edges":edges,"nodes":seen.len()}}).to_string()
        });
    }

    // An edit can reach an existing hazard via unchanged downstream
    // functions, which are absent from the reverse invalidation worklist.
    // Reconstruct only local paths that forward a selected witness.
    pub(crate) fn extend_witness_paths(&self, unit: UnitId, ids: &mut Vec<FunctionId>) {
        let solutions = self.solutions.borrow();
        let solution = &solutions[&unit];
        let contracts = self.contract_facts.borrow();
        let mut seen: HashSet<_> = ids.iter().copied().collect();
        // Generated value bounds carry witnesses but have no source body.
        // Walk through them and hydrate only the concrete path.
        let mut base = self;
        while let Some(previous) = &base.fallback {
            base = previous;
        }
        let methods = base.methods.borrow();
        let mut pending = ids.clone();
        while let Some(id) = pending.pop() {
            let edges: Vec<_> = if let Some(targets) = methods.joins.get(&(unit, id)) {
                targets.clone()
            } else if let Some(&target) = methods.injected.get(&(unit, id)) {
                vec![target]
            } else {
                solution
                    .equation(id)
                    .into_iter()
                    .flat_map(|eq| eq.edges.iter().map(|&(callee, _)| callee))
                    .collect()
            };
            for callee in edges {
                let bound = matches!(
                    callee.synthetic_kind(),
                    crate::qualified_name::SyntheticKind::Indirect { .. }
                ) || methods.joins.contains_key(&(unit, callee));
                if seen.contains(&callee) || (!bound && !self.has_retained_body(unit, callee)) {
                    continue;
                }
                let forwards = [&*contracts[&unit], &solution.facts]
                    .into_iter()
                    .any(|facts| {
                        let owner = |f, bit| facts.get(&f)?.witness(bit)?.contract_owner();
                        crate::semantic::effects::witnessed_effects().any(|bit| {
                            owner(id, bit)
                                .is_some_and(|root| root != id && Some(root) == owner(callee, bit))
                        })
                    });
                if forwards {
                    seen.insert(callee);
                    pending.push(callee);
                    if !bound {
                        ids.push(callee);
                    }
                }
            }
        }
    }

    // Resolve imported targets once across the enclosing declaration, all
    // specializations and their lexical bodies, including wait witnesses.
    pub(crate) fn region_callees(
        &self,
        unit: UnitId,
        roots: &[FunctionId],
    ) -> Result<Vec<RegionEdges>> {
        let units = self.completed.borrow();
        let imported = units
            .get(&unit)
            .context("unissued unit")?
            .plan
            .imported_targets();
        let solutions = self.solutions.borrow();
        let dependencies = Dependencies {
            unit,
            imported,
            solution: solutions.get(&unit).map(Arc::as_ref),
            interactions: &self.interaction_reads.borrow(),
        };
        let mut edges = 0;
        let targets = roots
            .iter()
            .map(|&id| {
                let result = dependencies.contribution(id)?;
                edges += result.len();
                Ok((id, result))
            })
            .collect();
        crate::query_stats::query_cache(|| {
            serde_json::json!({"region_edges":{"owners":roots.len(),"external_bindings":dependencies.imported.len(),"direct_edges":edges}}).to_string()
        });
        targets
    }

    // Precheck has the current field writes but no solved providers.
    // Source contracts see imported declarations without their concrete
    // provider summaries. A retarget can therefore matter even when the
    // solved concrete effects agree. Compare the local equations as well.
    pub(crate) fn same_contract_input(&self, base: &Self, unit: UnitId, id: FunctionId) -> bool {
        let current = self.solutions.borrow();
        let old = base.solutions.borrow();
        let Some((a, b)) = current
            .get(&unit)
            .and_then(|s| s.equation(id))
            .zip(old.get(&unit).and_then(|s| s.equation(id)))
        else {
            return false;
        };
        a.edges == b.edges
            && same_seed(&a.seed, &b.seed)
            && self.purity(unit, id) == base.purity(unit, id)
    }

    pub(crate) fn source_precheck(&self) -> Self {
        let queries = Self {
            fields: self.fields.region(),
            overflow_checks: self.overflow_checks,
            ..Self::default()
        };
        queries.retain_regions();
        queries
    }

    // A clean boundary supplies a summary unless the caller needs a
    // witness through it. Coalesce shared paths by obligation kind.
    pub(crate) fn source_contract_inputs<K: Copy + Eq + std::hash::Hash>(
        &self,
        unit: UnitId,
        mut pending: Vec<(FunctionId, K)>,
        edges: &mut usize,
        mut reuse: impl FnMut(FunctionId, K) -> bool,
    ) -> Result<Vec<FunctionId>> {
        if pending.is_empty() {
            return Ok(Vec::new());
        }
        let states = self.completed.borrow();
        let plan = &states.get(&unit).context("source contract plan")?.plan;
        let solutions = self.solutions.borrow();
        let solution = solutions
            .get(&unit)
            .context("source contract dependencies")?;
        let mut seen = HashSet::new();
        let mut functions = Vec::new();
        let mut included = HashSet::new();
        while let Some((id, kind)) = pending.pop() {
            PublicationReads::check()?;
            if !seen.insert((id, kind)) || reuse(id, kind) {
                continue;
            }
            if plan.bodies.contains_key(&id) && !id.is_lambda() && included.insert(id) {
                functions.push(id);
            }
            if let Some(eq) = solution.equation(id) {
                *edges += eq.edges.len();
                pending.extend(eq.edges.iter().map(|&(callee, _)| (callee, kind)));
            }
        }
        Ok(functions)
    }

    pub(crate) fn retained_targets(&self) -> Result<Edges> {
        let mut forward = HashMap::new();
        let solutions = self.solutions.borrow();
        for (&unit, state) in self.completed.borrow().iter() {
            let dependencies = Dependencies {
                unit,
                imported: state.plan.imported_targets(),
                solution: solutions.get(&unit).map(Arc::as_ref),
                interactions: &self.interaction_reads.borrow(),
            };
            for &caller in state.plan.bodies.keys() {
                let edges = dependencies.contribution(caller)?;
                if !edges.is_empty() {
                    forward.insert((unit, caller), edges);
                }
            }
        }
        Ok(forward)
    }

    pub(crate) fn lock_imports(&self, unit: UnitId) -> Option<Arc<HashMap<String, String>>> {
        self.lock_orders
            .borrow()
            .get(&unit)
            .map(|(_, imports)| Arc::clone(imports))
            .or_else(|| {
                self.empty_locks
                    .borrow()
                    .get(&unit)
                    .map(|(_, imports)| Arc::clone(imports))
            })
            .or_else(|| self.fallback.as_ref()?.lock_imports(unit))
    }
    pub(crate) fn lock_globals(
        &self,
        unit: UnitId,
    ) -> crate::semantic::type_checker::lock_order::Globals {
        self.lock_globals
            .borrow()
            .get(&unit)
            .cloned()
            .or_else(|| {
                self.lock_orders
                    .borrow()
                    .get(&unit)
                    .map(|(graph, _)| graph.globals.clone())
            })
            .unwrap_or_else(|| {
                self.fallback
                    .as_ref()
                    .map(|base| base.lock_globals(unit))
                    .unwrap_or_default()
            })
    }
    pub(in crate::compiler_db) fn freeze_regions(&self) {
        // The completed map now owns all immutable unit roots. Keeping a
        // second owner in the query table would pin superseded solutions.
        self.units.release_completed();
        // The resident owner uses the resolved reverse graph and typed
        // equations. Release the producer's incremental discovery indexes
        // and share empty persistent roots, especially across small modules.
        let empty = EffectPlan::default();
        for state in self.completed.borrow_mut().values_mut() {
            if let Some(state) = Arc::get_mut(state) {
                let plan = &mut state.plan;
                *plan = EffectPlan {
                    helpers: std::mem::take(&mut plan.helpers),
                    loops: std::mem::take(&mut plan.loops),
                    bodies: std::mem::take(&mut plan.bodies),
                    ..empty.clone()
                };
            }
        }
        if !self.static_initializers.task_inputs_required()
            && self
                .static_initializers
                .order()
                .is_none_or(|plan| plan.is_empty())
        {
            self.static_initializers.release_inputs();
        }
        self.root_locations.take();
        self.unseen_roots.take();
        self.imported_reads.take();
        self.source_reads.take();
        self.previous.take();
        self.affected.take();
        self.relocated.take();
        self.full_units.take();
        self.roots.take();
        self.proofs.borrow_mut().freeze();
        self.indirect_lock.take();
        // Keep the graph for a later first nested use of a known lock.
        self.lock_globals.borrow_mut().extend(
            self.lock_orders
                .borrow()
                .iter()
                .filter(|(_, (facts, _))| !facts.globals.is_empty())
                .map(|(&unit, (facts, _))| (unit, facts.globals.clone())),
        );
        // A first acquisition may close a path through helpers that did
        // not previously acquire anything. Keep their edges, and compress
        // only genuinely edgeless units. Missing facts remain a proof miss.
        let mut aliases = self.lock_aliases.borrow_mut();
        let mut empty = self.empty_locks.borrow_mut();
        let mut orders = self.lock_orders.borrow_mut();
        orders.retain(|&unit, (graph, imports)| {
            if let Some(names) = graph.empty_declarations() {
                empty.insert(unit, (names, Arc::clone(imports)));
                false
            } else {
                graph.index_acquisitions(unit, &mut aliases);
                true
            }
        });
        orders.shrink_to_fit();
    }

    // This changes only the representation of the accepted empty graph.
    // Candidate identities and edges are installed by ProofPatch::accept.
    pub(crate) fn prepare_lock_unit(&self, unit: UnitId) {
        if let Some((names, imports)) = self.empty_locks.borrow_mut().remove(&unit) {
            let graph = crate::semantic::type_checker::lock_order::Inputs::edgeless(names);
            self.lock_orders.borrow_mut().insert(unit, (graph, imports));
        }
    }

    pub(crate) fn retain_regions(&self) {
        *self.resident_helpers.borrow_mut() = Some(HashMap::new());
    }

    /// A candidate changes the supplied roots, never the accepted unit's
    /// declaration inventory. Persistent solution maps share untouched records.
    pub(crate) fn region_delta(
        &self,
        unit: UnitId,
        roots: &[FunctionId],
        region: &Self,
    ) -> Result<RegionDelta> {
        self.replace_region(unit, roots, region, &[])
    }
    pub(crate) fn replace_region(
        &self,
        unit: UnitId,
        roots: &[FunctionId],
        region: &Self,
        retired: &[FunctionId],
    ) -> Result<RegionDelta> {
        let old = self.completed.borrow();
        let old = old.get(&unit).context("accepted unit effects")?;
        let replacement = region.completed.borrow();
        let replacement = replacement.get(&unit).context("changed body effects")?;
        let solutions = self.solutions.borrow();
        let mut solution = (**solutions.get(&unit).context("accepted effect equations")?).clone();
        let fresh = region.solutions.borrow();
        let fresh = fresh.get(&unit).context("changed body equations")?;
        let demanded = demand_equations(roots, old, &mut solution, fresh)?;
        let mut helpers = self
            .resident_helpers
            .borrow()
            .as_ref()
            .and_then(|units| units.get(&unit))
            .cloned()
            .unwrap_or_default();
        for &id in roots {
            helpers.update_seed(id, &solution, fresh, replacement);
        }
        let mut changes: Vec<_> = retired.iter().map(|&id| (id, None)).collect();
        let owned: HashSet<_> = roots.iter().copied().collect();
        for &id in &demanded {
            let equation = fresh.equation(id).context("changed root equation")?;
            // A single-body capture sees a recursive peer as an external
            // declaration. Restore its local helper seed before comparing,
            // avoiding a spurious removal and reinsertion through every reader.
            let mut recursive;
            let equation = if helpers.cycles.contains(&id)
                && let Some(witness) = helpers.seeds.get(&id)
            {
                recursive = equation.clone();
                if solution.facts.intersects(&id, RuntimeEffects::MAY_SUSPEND) {
                    recursive.seed.remove_effect(NO_PREEMPT);
                } else {
                    recursive.seed.add_effect(NO_PREEMPT, Some(witness));
                }
                &recursive
            } else {
                equation
            };
            let previous = solution.equation(id);
            let rewired = previous.is_none_or(|old| equation.edges != old.edges);
            if rewired && previous.is_some() {
                // A violated rank is repaired cheaply unless membership
                // changes. The equation commit handles merges and splits.
                solution.order_replacement(id, equation);
            }
            if rewired
                || solution
                    .equation(id)
                    .is_none_or(|prior| !same_seed(&equation.seed, &prior.seed))
            {
                changes.push((id, Some(equation.clone())));
            }
        }
        let mut topology = owned.clone();
        for &id in roots {
            if let Some(group) = solution.recursive_members(id) {
                topology.extend(group);
            }
        }
        solution.apply_region(changes, PublicationReads::check)?;
        for &id in roots {
            if let Some(group) = solution.recursive_members(id) {
                topology.extend(group);
            }
        }
        let mut helper_edits = Vec::new();
        for &id in &topology {
            PublicationReads::check()?;
            let Some(eq) = solution.equation(id) else {
                continue;
            };
            let was = helpers.cycles.contains(&id);
            let now = solution.recursive_members(id).is_some();
            if was == now {
                continue;
            }
            if now {
                helpers.cycles.insert(id);
            } else {
                helpers.cycles.remove(&id);
            }
            let plan = if owned.contains(&id) {
                &replacement.plan
            } else {
                &old.plan
            };
            let Some(&span) = plan.helpers.get(&id) else {
                continue;
            };
            if plan.loops.contains_key(&id) {
                continue;
            }
            let mut next = eq.clone();
            next.seed.remove_effect(NO_PREEMPT);
            helpers.seeds.remove(&id);
            if now {
                let witness = EffectWitness::Helper {
                    reason: NonpreemptibleReason::Recursion,
                    owner: id,
                    source: (span.file_id.0, span.start, span.end),
                };
                helpers.seeds.insert(id, witness);
            }
            if next != *eq {
                helper_edits.push((id, Some(next)));
            }
        }
        if !helper_edits.is_empty() {
            let affected = solution.affected.clone();
            let (c, r) = (solution.compared, solution.recomputed);
            solution.apply_region(helper_edits, PublicationReads::check)?;
            solution.affected.extend(affected);
            solution.compared += c;
            solution.recomputed += r;
        }
        restore_helper_stratum(
            &mut solution,
            &helpers,
            &topology.into_iter().collect::<Vec<_>>(),
        )?;
        let old_io = self.io_solutions.borrow();
        let mut io = (**old_io.get(&unit).context("accepted IO equations")?).clone();
        let fresh_io = region.io_solutions.borrow();
        let fresh_io = fresh_io.get(&unit).context("changed IO equations")?;
        let mut changes: Vec<_> = retired.iter().map(|&id| (id, None)).collect();
        let demanded_io = demand_equations(roots, old, &mut io, fresh_io)?;
        for &id in &demanded_io {
            let equation = fresh_io.equation(id).context("changed root IO equation")?;
            if io.equation(id) != Some(equation) {
                if io
                    .equation(id)
                    .is_some_and(|prev| prev.edges != equation.edges)
                {
                    io.order_replacement(id, equation);
                }
                changes.push((id, Some(equation.clone())));
            }
        }
        io.apply_region(changes, PublicationReads::check)?;
        // A suspension change may have required a second helper stratum.
        // Schedule dependents only for final, observable summary changes.
        let mut affected = solution.affected.clone();
        affected.retain(|id| solution.facts.get(id) != old.facts.get(id));
        affected.extend(io.affected.iter().copied());
        for id in retired {
            helpers.seeds.remove(id);
            helpers.cycles.remove(id);
        }
        let result = old.replace_facts(replacement, roots, retired, &solution, &io, &affected)?;
        let mut values = Vec::new();
        let before = self.values.borrow();
        let after = region.values.borrow();
        if !before.owners.is_empty() || !after.owners.is_empty() {
            for (&id, removed) in roots
                .iter()
                .map(|id| (id, false))
                .chain(retired.iter().map(|id| (id, true)))
            {
                let key = (unit, Some(id));
                let next = if removed {
                    None
                } else {
                    after.owners.get(&key).cloned()
                };
                if next.is_some() || before.owners.contains_key(&key) {
                    values.push((key, next));
                }
            }
        }
        let mut open = Vec::new();
        if !before.open.is_empty() || !after.open.is_empty() {
            for &id in roots.iter().chain(retired) {
                let key = (unit, id);
                let calls = if owned.contains(&id) {
                    after.open.get(&key).cloned()
                } else {
                    None
                };
                if calls.is_some() || before.open.contains_key(&key) {
                    open.push((key, calls));
                }
            }
        }
        let mut flow = self.flow.borrow().clone();
        let incoming = region.flow.borrow();
        for &id in roots {
            flow.replace((unit, id), Some(&incoming));
        }
        for &id in retired {
            flow.replace((unit, id), None);
        }
        Ok(RegionDelta {
            open,
            flow,
            values,
            unit,
            result: Arc::new(result),
            compared: demanded.len() + demanded_io.len() + solution.compared + io.compared,
            recomputed: solution.recomputed + io.recomputed,
            solution: Arc::new(solution),
            io: Arc::new(io),
            helpers,
            affected,
        })
    }

    pub(crate) fn retire_callable(&self, unit: UnitId, id: FunctionId) {
        self.interaction_reads.borrow_mut().remove(&(unit, id));
        self.touch_contract_projection(unit);
        if let Some(previous) = self.projection_unit(unit) {
            let mut next = previous.as_ref().clone();
            next.retire(id);
            self.contract_projection
                .borrow_mut()
                .insert(unit, Arc::new(next));
        }
        if let Some(facts) = self.purity_defaults.borrow_mut().get_mut(&unit) {
            facts.remove(&id);
        }
        if let Some(facts) = self.purity_facts.borrow_mut().get_mut(&unit) {
            facts.remove(&id);
        }
        if let Some(facts) = self.loan_retention_facts.borrow_mut().get_mut(&unit) {
            facts.remove(&id);
        }
        if let Some(facts) = self.contract_facts.borrow_mut().get_mut(&unit) {
            Arc::make_mut(facts).retire(id);
        }
    }
    pub(crate) fn accept_region(&self, delta: RegionDelta) {
        self.flow.replace(delta.flow);
        let mut index = self.values.borrow_mut();
        for (owner, values) in delta.values {
            index.touched.insert(owner);
            index.replace(owner, values);
        }
        for (owner, calls) in delta.open {
            index.replace_calls(owner, calls);
        }
        drop(index);
        self.completed.borrow_mut().insert(delta.unit, delta.result);
        self.solutions
            .borrow_mut()
            .insert(delta.unit, delta.solution);
        self.io_solutions.borrow_mut().insert(delta.unit, delta.io);
        self.affected
            .borrow_mut()
            .insert(delta.unit, delta.affected);
        if let Some(units) = self.resident_helpers.borrow_mut().as_mut() {
            units.insert(delta.unit, delta.helpers);
        }
    }
}

impl UnitEffects {
    fn replace_facts(
        &self,
        replacement: &UnitEffects,
        roots: &[FunctionId],
        retired: &[FunctionId],
        solution: &crate::semantic::effects::EffectSolution<EffectWitness>,
        io: &crate::semantic::effects::EffectSolution<u8>,
        affected: &HashSet<FunctionId>,
    ) -> Result<Self> {
        let mut result = self.clone();
        result.facts = solution.published();
        for &id in retired {
            if let Some(body) = result.plan.bodies.remove(&id) {
                result.loop_bodies.remove(&body);
            }
            result.plan.helpers.remove(&id);
            result.plan.loops.remove(&id);
            result.callables.remove(&id);
            result.preemption_bodies.remove(&id);
            result.preemption_loops.remove(&id);
        }
        for &id in roots {
            if replacement.callables.contains(&id) {
                result.callables.insert(id);
            }
            if replacement.preemption_bodies.contains(&id) {
                result.preemption_bodies.insert(id);
            }
            if let Some(&body) = replacement.plan.bodies.get(&id) {
                result.plan.bodies.insert(id, body);
                if let Some(&span) = replacement.plan.loops.get(&id) {
                    result.plan.loops.insert(id, span);
                    result.loop_bodies.insert(body);
                } else {
                    result.loop_bodies.remove(&body);
                }
            }
            if replacement.preemption_loops.contains(&id) {
                result.preemption_loops.insert(id);
            } else {
                result.preemption_loops.remove(&id);
            }
            if !replacement.plan.loops.contains_key(&id) {
                result.plan.loops.remove(&id);
            }
            if let Some(span) = replacement.plan.helpers.get(&id) {
                result.plan.helpers.insert(id, *span);
            }
        }
        for &id in affected.iter().chain(roots) {
            PublicationReads::check()?;
            match solution
                .facts
                .get(&id)
                .and_then(|fact| fact.witness(NO_PREEMPT))
            {
                Some(EffectWitness::Helper { reason, .. }) => {
                    if let Some(&span) = result.plan.helpers.get(&id) {
                        Arc::make_mut(&mut result.helpers).insert(
                            id,
                            NonpreemptibleHelper {
                                span,
                                reason: *reason,
                            },
                        );
                    }
                }
                _ => {
                    Arc::make_mut(&mut result.helpers).remove(&id);
                }
            }
            if io
                .facts
                .get(&id)
                .is_some_and(|fact| fact.effects() != RuntimeEffects::NONE)
            {
                result.may_io.insert(id);
            } else {
                result.may_io.remove(&id);
            }
        }
        Ok(result)
    }
}
fn restore_helper_stratum(
    solution: &mut crate::semantic::effects::EffectSolution<EffectWitness>,
    bases: &HelperBases,
    roots: &[FunctionId],
) -> Result<()> {
    let mut pending = solution.affected.clone();
    pending.extend(roots.iter().copied());
    let mut affected = solution.affected.clone();
    let mut recomputed = solution.recomputed;
    let mut compared = solution.compared;
    loop {
        let mut changes = Vec::new();
        for id in pending.drain() {
            PublicationReads::check()?;
            let Some(witness) = bases.seeds.get(&id) else {
                continue;
            };
            let Some(original) = solution.equation(id) else {
                continue;
            };
            compared += 1;
            let mut equation = original.clone();
            if solution.facts.intersects(&id, RuntimeEffects::MAY_SUSPEND) {
                equation.seed.remove_effect(NO_PREEMPT);
            } else {
                equation.seed.add_effect(NO_PREEMPT, Some(witness));
            }
            if equation != *original {
                changes.push((id, Some(equation)));
            }
        }
        if changes.is_empty() {
            break;
        }
        solution.apply_region(changes, PublicationReads::check)?;
        affected.extend(solution.affected.iter().copied());
        pending.extend(solution.affected.iter().copied());
        recomputed += solution.recomputed;
        compared += solution.compared;
    }
    solution.affected = affected;
    solution.recomputed = recomputed;
    solution.compared = compared;
    Ok(())
}
