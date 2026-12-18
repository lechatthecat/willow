//! Build-wide initialization planning over the shared typed call graph.
//!
//! Keep helper nodes in the graph: materializing a transitive set of statics
//! for every helper/initializer would turn a shared chain into quadratic work.
use crate::qualified_name::QualifiedName;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
};

use super::{effects::EffectQueries, ids::StaticId};
use crate::{
    diagnostics::{Diagnostic, ErrorCode, Label, Severity, Span},
    module::UnitId,
    parser::ast::{Item, Program, Type, TypePath},
    semantic::{
        call_graph::CallGraph,
        ids::{FunctionId, TypeId},
    },
};

mod preemption;
mod sharing;

pub(crate) fn initializer_id(class: &str, field: &str) -> FunctionId {
    FunctionId::method(
        TypeId::from_source_name(class),
        format!("$static_init.{field}"),
    )
}

struct Static {
    id: StaticId,
    callable: FunctionId,
    name: String,
    span: Span,
}
struct DispatchType {
    is_interface: bool,
    id: TypeId,
    parents: Vec<TypeId>,
    methods: Vec<FunctionId>,
}
struct Unit {
    dispatch_types: Vec<DispatchType>,
    graph: CallGraph,
    reads: HashMap<FunctionId, HashSet<FunctionId>>,
    statics: Vec<Static>,
    imports: HashMap<String, String>,
    preemption: Option<preemption::Inputs>,
}
/// Issued by preemption checking. A retained graph may be needed for
/// sensitivity even when there was no task or shared state to index.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum TaskDomain {
    #[default]
    Unchecked,
    Empty,
    Sensitive,
    Indexed,
}

#[derive(Default)]
pub(crate) struct StaticInitQueries {
    domain: std::cell::Cell<TaskDomain>,
    units: RefCell<HashMap<UnitId, Unit>>,
    // Units whose closed proof was completed and has no retained obligations.
    // Absence from both indexes is unavailable evidence, not an empty graph.
    empty: RefCell<HashSet<UnitId>>,
    // A changed static read can affect startup only in this forward
    // closure. The root list follows resolver and declaration order.
    initializers: RefCell<Vec<(UnitId, usize)>>,
    startup: RefCell<Sensitive>,
    sensitive: RefCell<Sensitive>,
    sharing: RefCell<Option<sharing::Index>>,

    plan: RefCell<Option<std::sync::Arc<[StaticId]>>>,
}

type Sensitive = HashSet<(UnitId, FunctionId)>;
pub(super) struct CallEdit {
    callbacks: CallbackPatch,
    tasks: Vec<(UnitId, preemption::TaskPatch)>,
    sites: Vec<(sharing::Key, Option<crate::semantic::call_graph::CallSites>)>,
    reads: Vec<(sharing::Key, Option<HashSet<FunctionId>>)>,
    proof: Option<ProofState>,
    startup: Option<Startup>,
    summaries: Vec<(UnitId, std::sync::Arc<super::effects::UnitEffects>)>,
    sharing: Option<sharing::Patch>,

    accesses: AccessUpdates,
}
struct Startup {
    active: Sensitive,
    plan: std::sync::Arc<[StaticId]>,
}
struct ProofState {
    domain: TaskDomain,
    sensitive: Sensitive,
    startup: Sensitive,
    plan: Option<std::sync::Arc<[StaticId]>>,
    sharing: Option<sharing::Index>,
}

fn proof_visits(phase: &str, nodes: usize, edges: usize) {
    crate::query_stats::query_cache(|| {
        serde_json::json!({"call_proof_visits":{"phase":phase,"nodes":nodes,"edges":edges}})
            .to_string()
    });
}

#[derive(Default)]
struct CallbackPatch {
    calls: Vec<(
        sharing::Key,
        Vec<crate::semantic::indirect_lock::IndirectCall>,
    )>,
    values: Vec<(
        sharing::Key,
        Vec<crate::semantic::indirect_lock::FunctionValue>,
    )>,
}
impl CallbackPatch {
    fn resolve(
        &self,
        units: &HashMap<UnitId, Unit>,
        index: &sharing::Index,
        sensitive: &Sensitive,
        delta: &mut sharing::Changes,
    ) -> Option<&'static str> {
        if self.values.is_empty() && self.calls.is_empty() {
            return None;
        }
        let mut edges = 0;
        let mut reason = None;
        for &(owner, ref calls) in &self.calls {
            let previous = units[&owner.0]
                .preemption
                .as_ref()
                .and_then(|p| p.indirect.calls.get(&owner.1));
            for (call, insert) in previous
                .into_iter()
                .flatten()
                .map(|c| (c, false))
                .chain(calls.iter().map(|c| (c, true)))
            {
                edges += 1;
                if let Some(node) = index.buckets.resolve(call) {
                    delta
                        .uses
                        .push((call.bit.trailing_zeros() as usize, insert));
                    delta.callbacks.push((owner, node, insert));
                } else {
                    reason = Some("new or sensitive callback signature");
                }
            }
        }

        // Updating an existing bucket with the same population preserves
        // completeness. A new signature or a lost last target must instead
        // re-establish the open-world proof, only when it has a reader.
        let mut population = HashMap::<(usize, u64), isize>::new();
        for &(owner, ref values) in &self.values {
            let previous = units[&owner.0]
                .preemption
                .as_ref()
                .and_then(|p| p.indirect.values.get(&Some(owner.1)));
            for (value, insert) in previous
                .into_iter()
                .flatten()
                .map(|v| (v, false))
                .chain(values.iter().map(|v| (v, true)))
            {
                edges += 1;
                let key = value.target.map(|id| (owner.0, id));
                if let (Some(node), Some(target)) = (index.buckets.value(value), key)
                    && !sensitive.contains(&target)
                {
                    delta.values.push((node, target, insert));
                    *population.entry((node, value.bit)).or_default() +=
                        if insert { 1 } else { -1 };
                } else {
                    delta.invalidate |= value.bit;
                }
            }
        }
        for ((_, bit), count) in population {
            if count != 0 {
                delta.invalidate |= bit;
            }
        }
        if delta.invalidate != 0
            && (index
                .buckets
                .uses
                .iter()
                .enumerate()
                .any(|(i, n)| *n > 0 && (1 << i) & delta.invalidate != 0)
                || delta
                    .uses
                    .iter()
                    .any(|(i, _)| (1 << i) & delta.invalidate != 0))
        {
            reason = Some("open callback candidate population changed");
        }
        proof_visits(
            "callback_slots",
            self.values.len() + self.calls.len(),
            edges,
        );
        reason
    }

    fn stage(&mut self, key: sharing::Key, old: &Unit, new: Option<&Unit>) {
        let Some(previous) = old.preemption.as_ref().map(|p| &p.indirect) else {
            return;
        };
        let fresh = new.and_then(|u| u.preemption.as_ref()).map(|p| &p.indirect);
        let calls = fresh.and_then(|p| p.calls.get(&key.1));
        if calls.is_some() || previous.calls.contains_key(&key.1) {
            self.calls.push((key, calls.cloned().unwrap_or_default()));
        }
        let values = fresh.and_then(|p| p.values.get(&Some(key.1)));
        if values.is_some() || previous.values.contains_key(&Some(key.1)) {
            self.values.push((key, values.cloned().unwrap_or_default()));
        }
    }
    fn swap(&mut self, units: &mut HashMap<UnitId, Unit>) {
        for ((unit, id), calls) in &mut self.calls {
            let inputs = &mut units
                .get_mut(unit)
                .and_then(|u| u.preemption.as_mut())
                .expect("staged callback owner")
                .indirect;
            *calls = if calls.is_empty() {
                inputs.calls.swap_remove(id)
            } else {
                inputs.calls.insert(*id, std::mem::take(calls))
            }
            .unwrap_or_default();
        }
        for ((unit, id), values) in &mut self.values {
            let inputs = &mut units
                .get_mut(unit)
                .and_then(|u| u.preemption.as_mut())
                .expect("staged value owner")
                .indirect;
            *values = if values.is_empty() {
                inputs.values.swap_remove(&Some(*id))
            } else {
                inputs.values.insert(Some(*id), std::mem::take(values))
            }
            .unwrap_or_default();
        }
    }
}
pub(super) type AccessUpdates = Vec<((UnitId, FunctionId), Vec<Diagnostic>)>;
fn swap_accesses(units: &mut HashMap<UnitId, Unit>, accesses: &mut AccessUpdates) {
    for ((unit, id), sites) in accesses {
        let p = units
            .get_mut(unit)
            .and_then(|u| u.preemption.as_mut())
            .expect("staged access owner");
        let old = if sites.is_empty() {
            p.unsafe_static_accesses.swap_remove(id)
        } else {
            p.unsafe_static_accesses.insert(*id, std::mem::take(sites))
        };
        *sites = old.unwrap_or_default();
    }
}
pub(super) struct BodyChange<'a> {
    pub accesses: AccessUpdates,
    pub producer_order: &'a dyn Fn(UnitId, FunctionId) -> (usize, usize),
    pub roots: &'a [FunctionId],
    pub retired: &'a [FunctionId],
    pub region: &'a StaticInitQueries,
    pub providers: Vec<(UnitId, &'a [FunctionId], &'a StaticInitQueries)>,
    pub retired_providers: &'a HashMap<UnitId, Vec<FunctionId>>,
    pub staged: &'a EffectQueries,
    pub summary: &'a std::sync::Arc<super::effects::UnitEffects>,
}
impl CallEdit {
    fn swap(&mut self, units: &mut HashMap<UnitId, Unit>) {
        for ((unit, owner), sites) in &mut self.sites {
            *sites = units
                .get_mut(unit)
                .expect("staged unit")
                .graph
                .replace_sites(*owner, sites.take());
        }
        for ((unit, owner), sites) in &mut self.reads {
            let reads = &mut units.get_mut(unit).expect("staged reads").reads;
            *sites = if let Some(next) = sites.take() {
                reads.insert(*owner, next)
            } else {
                reads.remove(owner)
            };
        }
        self.callbacks.swap(units);
        swap_accesses(units, &mut self.accesses);
        for (u, patch) in &mut self.tasks {
            patch.swap(
                units
                    .get_mut(u)
                    .and_then(|v| v.preemption.as_mut())
                    .expect("task owner checked while staging"),
            );
        }
        for (u, summary) in &mut self.summaries {
            if let Some(inputs) = units
                .get_mut(u)
                .expect("effect owner checked while staging")
                .preemption
                .as_mut()
            {
                std::mem::swap(&mut inputs.effects, summary);
            }
        }
    }
}
impl StaticInitQueries {
    #[cfg(test)]
    pub(super) fn discard_sharing(&self) {
        assert!(self.sharing.take().is_some());
    }

    pub(super) fn task_inputs_required(&self) -> bool {
        !matches!(self.domain.get(), TaskDomain::Empty)
    }

    pub(crate) fn check_build(
        &self,
        order: &[UnitId],
        effects: &EffectQueries,
        native: bool,
    ) -> Vec<Diagnostic> {
        let mut diagnostics = self.check_preemption(order, effects, native);
        diagnostics.extend(self.solve(order, effects));
        diagnostics
    }

    fn append_accesses<'a>(
        unit: UnitId,
        facts: &Unit,
        fresh: &Unit,
        owners: impl Iterator<Item = &'a FunctionId>,
        accesses: &mut AccessUpdates,
    ) -> Option<()> {
        if let Some(old) = facts.preemption.as_ref() {
            let candidate = fresh.preemption.as_ref()?;
            for &id in owners {
                let next = candidate.unsafe_static_accesses.get(&id);
                if next.is_some() || old.unsafe_static_accesses.contains_key(&id) {
                    accesses.push(((unit, id), next.cloned().unwrap_or_default()));
                }
            }
        }
        Some(())
    }
    pub(super) fn reader_accesses(
        &self,
        unit: UnitId,
        owners: &[FunctionId],
        fresh: &Self,
        accesses: &mut AccessUpdates,
    ) -> Option<()> {
        let units = self.units.borrow();
        let Some(facts) = units.get(&unit) else {
            return Some(());
        };
        Self::append_accesses(
            unit,
            facts,
            fresh.units.borrow().get(&unit)?,
            owners.iter(),
            accesses,
        )
    }
    fn resolve_changes(
        &self,
        units: &HashMap<UnitId, Unit>,
        effects: &EffectQueries,
        edit: &CallEdit,
        added: &Sensitive,
        native: bool,
        delta: &mut sharing::Changes,
    ) -> (bool, Option<&'static str>) {
        let sensitive = self.sensitive.borrow();
        let mut reason = None;
        let empty = crate::semantic::call_graph::CallSites::default();
        let mut edges = 0;
        let mut probes = 0;
        let startup = self.startup.borrow();
        let index = self.sharing.borrow();
        if let Some(index) = index.as_ref() {
            reason = edit.callbacks.resolve(units, index, &sensitive, delta);
        }
        // A previously unbound parameter is sensitive until the first
        // concrete argument arrives. Its replacement may already prove a
        // complete native boundary. Inspect those edges once per target,
        // not once for every new caller of that target.
        let mut resolved = Sensitive::new();
        if native && !sensitive.is_empty() {
            let mut inspected = 0;
            for &(key, ref sites) in &edit.sites {
                if sensitive.contains(&key)
                    && let Some(next) = sites
                    && !next.has_unknown
                    && next.unknown_span.is_none()
                    && next.indirect_spans.is_empty()
                    && next.virtual_calls.is_empty()
                    && next.unsupported_initialization.is_empty()
                    && next.targets.iter().all(|id| {
                        inspected += 1;
                        (added.contains(&(key.0, *id)) || units[&key.0].graph.get(id).is_some())
                            && !sensitive.contains(&(key.0, *id))
                    })
                {
                    resolved.insert(key);
                }
            }
            proof_visits("resolved_targets", edit.sites.len(), inspected);
        }
        let mut startup_changed = edit.reads.iter().any(|(key, _)| startup.contains(key));
        for &(owner, ref next) in &edit.sites {
            let u = owner.0;
            let facts = &units[&u];
            let previous = facts.graph.get(&owner.1).unwrap_or(&empty);
            let next = next.as_ref().unwrap_or(&empty);
            startup_changed |= startup.contains(&owner)
                && (previous.targets != next.targets
                    || previous.virtual_calls != next.virtual_calls
                    || previous.has_unknown != next.has_unknown
                    || previous.unsupported_initialization != next.unsupported_initialization);
            let unknown = |v: &crate::semantic::call_graph::CallSites| {
                v.unsupported_initialization.contains(
                    &crate::semantic::call_graph::UnsupportedInitialization::UnresolvedCall,
                ) || (v.has_unknown && v.unsupported_initialization.is_empty())
            };
            if unknown(previous) != unknown(next) {
                reason = Some("unresolved task target changed");
            }
            for (from, to, insert) in [(previous, next, false), (next, previous, true)] {
                for &target in from.targets.iter().chain(
                    from.virtual_calls
                        .iter()
                        .filter(|id| !from.targets.contains(id)),
                ) {
                    edges += 1;
                    if matches!(
                        target.synthetic_kind(),
                        crate::qualified_name::SyntheticKind::Indirect { .. }
                    ) {
                        continue;
                    }
                    let virt = from.virtual_calls.contains(&target);
                    if virt && to.virtual_calls.contains(&target)
                        || !virt
                            && to.targets.contains(&target)
                            && !to.virtual_calls.contains(&target)
                    {
                        continue;
                    }
                    probes += 1;
                    let local = (u, target);
                    let present = |key: &sharing::Key| {
                        if virt {
                            index.as_ref().is_some_and(|g| g.dispatch(*key))
                        } else {
                            added.contains(key)
                                || units
                                    .get(&key.0)
                                    .is_some_and(|unit| unit.graph.get(&key.1).is_some())
                        }
                    };
                    let key = if present(&local) {
                        local
                    } else if let Some(key) = effects
                        .external_target(u, &target, &facts.imports)
                        .filter(present)
                    {
                        key
                    } else if facts
                        .preemption
                        .as_ref()
                        .is_some_and(|p| p.is_leaf(&target))
                    {
                        continue;
                    } else {
                        reason = Some("missing call or dispatch target");
                        continue;
                    };
                    if insert
                        && ((!native && key == owner)
                            || (sensitive.contains(&key) && !resolved.contains(&key)))
                    {
                        reason = Some("preemption-sensitive target");
                    }
                    delta.edges.push((owner, key, virt, insert));
                }
            }
        }
        proof_visits(
            "sensitivity",
            edit.sites.len() + probes,
            edges
                + edit
                    .reads
                    .iter()
                    .map(|(_, r)| r.as_ref().map_or(0, HashSet::len))
                    .sum::<usize>(),
        );
        drop(index);
        drop(startup);
        (startup_changed, reason)
    }

    // Stage changed adjacency lists as one lexical edit. If its symmetric difference
    // reaches no hazard, every proof result (including the reverse closure)
    // is invariant. Otherwise replay the closed graph without typing bodies.
    pub(super) fn stage_calls(
        &self,
        unit: UnitId,
        change: BodyChange<'_>,
        effects: &EffectQueries,
        order: &[UnitId],
        native: bool,
    ) -> Option<(Option<CallEdit>, Vec<Diagnostic>)> {
        let BodyChange {
            mut accesses,
            producer_order,
            roots,
            retired,
            region,
            providers,
            retired_providers,
            staged,
            summary,
        } = change;
        match self.domain.get() {
            TaskDomain::Unchecked => return None,
            TaskDomain::Indexed if self.sharing.borrow().is_none() => return None,
            _ => {}
        }
        let mut units = self.units.borrow_mut();
        if !units.contains_key(&unit) {
            if !self.empty.borrow().contains(&unit) {
                return None;
            }
            proof_visits("no_closed_obligations", 0, 0);
            return Some(Default::default());
        }
        let mut callbacks = CallbackPatch::default();
        let mut sites = Vec::new();
        let mut reads = Vec::new();
        let mut tasks = Vec::new();
        let mut summaries = Vec::new();
        let mut updates = HashMap::<UnitId, HashMap<FunctionId, Option<Span>>>::new();
        let mut new = HashSet::new();
        let mut delta = sharing::Changes::default();
        let mut reason = None;
        let mut checked = 0;
        // Gather the entire candidate inventory before resolving a single
        // edge. Newly demanded callees and their users can be in different
        // units or in different fragments of the same generic receiver.
        for (u, ids, src) in std::iter::once((unit, roots, region)).chain(providers) {
            let facts = units.get(&u)?;
            let patch = src.units.borrow();
            let fresh = patch.get(&u)?;
            let entries = updates.entry(u).or_default();
            for &id in ids {
                checked += 1;
                let key = (u, id);
                callbacks.stage(key, facts, Some(fresh));
                let old = facts.graph.get(&id);
                let next = fresh.graph.get(&id);
                if old.is_none() {
                    new.insert(key);
                }
                if old != next || old.is_none() {
                    sites.push((key, Some(next.cloned().unwrap_or_default())));
                }
                if facts.reads.get(&id) != fresh.reads.get(&id) {
                    reads.push((key, fresh.reads.get(&id).cloned()));
                }
                entries.insert(
                    id,
                    fresh
                        .preemption
                        .as_ref()
                        .and_then(|p| p.tasks.get(&id).copied()),
                );
            }
            Self::append_accesses(u, facts, fresh, ids.iter(), &mut accesses)?;
        }
        for (u, ids) in std::iter::once((unit, retired)).chain(
            retired_providers
                .iter()
                .map(|(&u, ids)| (u, ids.as_slice())),
        ) {
            let facts = units.get(&u)?;
            let entries = updates.entry(u).or_default();
            for &id in ids {
                checked += 1;
                let key = (u, id);
                callbacks.stage(key, facts, None);
                if facts.graph.get(&id).is_some() {
                    sites.push((key, None));
                    delta.retired.push(key);
                }
                if facts.reads.contains_key(&id) {
                    reads.push((key, None));
                }
                if facts
                    .preemption
                    .as_ref()
                    .is_some_and(|p| p.unsafe_static_accesses.contains_key(&id))
                {
                    accesses.push((key, Vec::new()));
                }
                entries.insert(id, None);
            }
        }
        let sensitive = self.sensitive.borrow();
        for (u, entries) in updates {
            if let Some(old) = &units[&u].preemption {
                let next = if u == unit {
                    summary.clone()
                } else {
                    staged.proof_summary(u)?
                };
                let patch = old.task_patch(&entries);
                if !native
                    && entries.keys().any(|id| {
                        old.effects.preemption_loops.contains(id)
                            != next.preemption_loops.contains(id)
                    })
                {
                    reason = Some("cooperative loop changed");
                }
                for &(id, active) in &patch.roots {
                    if sensitive.contains(&(u, id)) {
                        reason = Some("sensitive task root");
                    }
                    delta.tasks.push(((u, id), active));
                }
                tasks.push((u, patch));
                summaries.push((u, next));
            }
        }
        proof_visits("task_roots", checked, delta.tasks.len());
        drop(sensitive);

        let mut edit = CallEdit {
            callbacks,
            tasks,
            accesses,
            sites,
            reads,
            summaries,
            proof: None,
            startup: None,
            sharing: None,
        };
        let (startup_changed, target_reason) =
            self.resolve_changes(&units, effects, &edit, &new, native, &mut delta);
        reason = reason.or(target_reason);
        delta.added.extend(new);
        if startup_changed && reason.is_none() {
            edit.swap(&mut units);
            let result = self.startup_slice(&units, effects);
            edit.swap(&mut units);
            match result {
                Some(Ok(state)) => edit.startup = Some(state),
                Some(Err(error)) => return Some((None, vec![error])),
                None => reason = Some("startup path crosses virtual dispatch"),
            }
        }
        if reason.is_none() {
            if delta.edges.is_empty()
                && delta.callbacks.is_empty()
                && delta.values.is_empty()
                && delta.invalidate == 0
                && delta.added.is_empty()
                && delta.retired.is_empty()
                && edit.accesses.is_empty()
                && delta.tasks.is_empty()
            {
                return Some((Some(edit), Vec::new()));
            }
            let mut index = self.sharing.borrow_mut();
            let Some(graph) = index.as_mut() else {
                return Some((Some(edit), Vec::new()));
            };
            if let Some((patch, diagnostics)) = graph.stage(delta, &edit.accesses, producer_order) {
                edit.sharing = Some(patch);
                return Some((Some(edit), diagnostics));
            }
        }
        let reason = reason.unwrap_or("unresolved task edge");
        crate::query_stats::query_cache(|| {
            serde_json::json!({"call_proof_replay":{"units":order.len(),"reason":reason}})
                .to_string()
        });
        edit.swap(&mut units);
        drop(units);
        let saved = (
            self.sensitive.take(),
            self.plan.take(),
            self.sharing.take(),
            self.startup.take(),
        );
        let prior_domain = self.domain.take();
        let diagnostics = self.check_build(order, effects, native);
        edit.proof = Some(ProofState {
            domain: self.domain.replace(prior_domain),
            sensitive: self.sensitive.replace(saved.0),
            plan: self.plan.replace(saved.1),
            sharing: self.sharing.replace(saved.2),
            startup: self.startup.replace(saved.3),
        });
        let mut units = self.units.borrow_mut();
        edit.swap(&mut units);
        Some((Some(edit), diagnostics))
    }

    pub(super) fn accept_calls(&self, _unit: UnitId, mut edit: CallEdit) {
        edit.swap(&mut self.units.borrow_mut());
        if let Some(start) = edit.startup {
            self.startup.replace(start.active);
            self.plan.replace(Some(start.plan));
        }
        if let Some(patch) = edit.sharing {
            self.sharing
                .borrow_mut()
                .as_mut()
                .expect("task index")
                .apply(patch);
        }
        if let Some(ProofState {
            domain,
            sensitive,
            startup,
            plan,
            sharing,
        }) = edit.proof
        {
            self.domain.set(domain);
            self.startup.replace(startup);
            self.sharing.replace(sharing);
            self.sensitive.replace(sensitive);
            self.plan.replace(plan);
        }
    }

    pub(super) fn boundary(&self, held: bool) -> bool {
        held || !self.units.borrow().is_empty()
    }
    pub(super) fn release_inputs(&self) {
        self.empty
            .borrow_mut()
            .extend(self.units.borrow().keys().copied());
        self.units.take();
        self.plan.take();
    }

    pub(crate) fn record(
        &self,
        unit: UnitId,
        program: &Program,
        calls: &CallGraph,
        reads: &HashMap<FunctionId, HashSet<FunctionId>>,
        imports: &HashMap<String, String>,
        index: Option<&super::ids::BodyIndex>,
    ) {
        let mut graph = calls.clone();
        for &caller in reads.keys() {
            graph.merge(caller, Default::default());
        }
        let mut statics = Vec::new();
        let mut dispatch_types = Vec::new();
        for item in &program.items {
            if let Item::Interface(interface) = item {
                let owner = TypeId::local(&interface.name);
                dispatch_types.push(DispatchType {
                    is_interface: true,
                    id: owner,
                    parents: interface
                        .extends
                        .iter()
                        .map(|name| TypeId::from_source_name(name))
                        .collect(),
                    methods: interface
                        .methods
                        .iter()
                        .map(|m| FunctionId::method(owner, &m.name))
                        .collect(),
                });
            }
            let Item::Class(class) = item else { continue };
            let owner = TypeId::local(&class.name);
            let base = class.base_class.as_ref().map(|base| match base {
                TypePath::Local(name) => TypeId::from_source_name(name),
                TypePath::Qualified(parts) => {
                    TypeId::from_source_name(&QualifiedName::from_segments(parts))
                }
            });
            dispatch_types.push(DispatchType {
                is_interface: false,
                id: owner,
                parents: base
                    .into_iter()
                    .chain(
                        class
                            .implements
                            .iter()
                            .take(class.source_implements_len)
                            .filter_map(|ty| match ty {
                                Type::Named(name) | Type::Generic(name, _) => {
                                    Some(TypeId::from_source_name(name))
                                }
                                _ => None,
                            }),
                    )
                    .collect(),
                methods: class
                    .methods
                    .iter()
                    .filter(|method| !method.is_static())
                    .map(|method| FunctionId::method(owner, &method.name))
                    .collect(),
            });
            for (field_index, field) in class.fields.iter().enumerate() {
                if !field.is_static() || field.initializer.is_none() {
                    continue;
                }
                let callable = initializer_id(&class.name, &field.name);
                graph.merge(callable, Default::default());
                statics.push(Static {
                    id: index
                        .and_then(|bodies| {
                            bodies.static_id(
                                field
                                    .initializer
                                    .as_ref()
                                    .expect("static fields without initializers were filtered out")
                                    .id(),
                            )
                        })
                        .unwrap_or(StaticId {
                            unit,
                            owner: TypeId::local(&class.name),
                            index: field_index as u32,
                        }),
                    callable,
                    name: QualifiedName::join(&class.name, &field.name),
                    span: field.span,
                });
            }
        }
        self.empty.borrow_mut().remove(&unit);
        self.units.borrow_mut().insert(
            unit,
            Unit {
                dispatch_types,
                graph,
                reads: reads.clone(),
                statics,
                imports: imports.clone(),
                preemption: None,
            },
        );
        *self.plan.borrow_mut() = None;
    }

    pub(super) fn has_body(&self, unit: UnitId, id: FunctionId) -> bool {
        self.units
            .borrow()
            .get(&unit)
            .is_some_and(|u| u.graph.get(&id).is_some())
    }
    pub(super) fn has_evidence(&self, unit: UnitId) -> bool {
        self.units.borrow().contains_key(&unit) || self.empty.borrow().contains(&unit)
    }

    pub(crate) fn order(&self) -> Option<std::sync::Arc<[StaticId]>> {
        self.plan.borrow().clone()
    }

    // Rebuild only the graph reachable from the statics. Replacing a
    // plan already takes linear time in the number of initializer IDs.
    // A virtual target needs the full dispatch-union construction.
    fn startup_slice(
        &self,
        units: &HashMap<UnitId, Unit>,
        effects: &EffectQueries,
    ) -> Option<Result<Startup, Diagnostic>> {
        let mut keys = Vec::new();
        let mut positions = HashMap::new();
        let mut roots = Vec::new();
        let mut statics = HashMap::new();
        for &(u, index) in self.initializers.borrow().iter() {
            let item = &units[&u].statics[index];
            let node = keys.len();
            roots.push(node);
            statics.insert(node, item);
            positions.insert((u, item.callable), node);
            keys.push((u, item.callable));
        }
        let mut edges = Vec::new();
        let mut unknown = Vec::new();
        let mut unsupported = Vec::new();
        let mut visits = 0;
        while let Some(&(u, id)) = keys.get(edges.len()) {
            let facts = &units[&u];
            let sites = facts.graph.get(&id)?;
            if !sites.virtual_calls.is_empty() {
                proof_visits("startup_dispatch", edges.len() + 1, visits);
                return None;
            }
            unknown.push(sites.has_unknown || !sites.unsupported_initialization.is_empty());
            unsupported.push(sites.unsupported_initialization.first().copied());
            let mut adjacent = Vec::new();
            for target in sites
                .targets
                .iter()
                .chain(facts.reads.get(&id).into_iter().flatten())
            {
                visits += 1;
                let key = if facts.graph.get(target).is_some() {
                    (u, *target)
                } else if let Some(other) = effects
                    .external_target(u, target, &facts.imports)
                    .filter(|(v, t)| units.get(v).is_some_and(|f| f.graph.get(t).is_some()))
                {
                    other
                } else {
                    continue;
                };
                adjacent.push(*positions.entry(key).or_insert_with(|| {
                    keys.push(key);
                    keys.len() - 1
                }));
            }
            edges.push(adjacent);
        }
        let (order, failure, walked) = dependency_order(&edges, &roots, &unknown);
        proof_visits("startup_slice", keys.len(), visits + walked);
        if let Some(path) = failure {
            return Some(Err(startup_failure(
                &path,
                &statics,
                &keys,
                positions.len(),
                &unsupported,
            )));
        }
        Some(Ok(Startup {
            active: keys.into_iter().collect(),
            plan: order
                .into_iter()
                .filter_map(|i| statics.get(&i).map(|s| s.id))
                .collect(),
        }))
    }

    /// `order` is the resolver's stable dependency-first unit order. Nodes and
    /// edges are indexed once. SCC detection, witness construction and the
    /// dependency-first walk are iterative and linear in the combined graph.
    pub(crate) fn solve(&self, order: &[UnitId], effects: &EffectQueries) -> Vec<Diagnostic> {
        if self.plan.borrow().is_some() {
            return Vec::new();
        }
        let mut units = self.units.borrow_mut();
        if units.values().all(|unit| unit.statics.is_empty()) {
            *self.plan.borrow_mut() = Some(Vec::new().into());
            if !effects.retains_regions() {
                self.empty.borrow_mut().extend(units.keys().copied());
                units.clear();
            }
            return Vec::new();
        }
        let mut keys = Vec::new();
        let mut positions = HashMap::new();
        for &unit in order {
            if let Some(facts) = units.get(&unit) {
                for &id in facts.graph.ids() {
                    positions.insert((unit, id), keys.len());
                    keys.push((unit, id));
                }
            }
        }
        let mut edges = vec![Vec::new(); keys.len()];
        let mut unknown = vec![false; keys.len()];
        let mut unsupported = vec![None; keys.len()];
        for &unit in order {
            let Some(facts) = units.get(&unit) else {
                continue;
            };
            for (&id, calls) in facts.graph.iter() {
                let i = positions[&(unit, id)];
                unknown[i] = calls.has_unknown || !calls.unsupported_initialization.is_empty();
                unsupported[i] = calls.unsupported_initialization.first().copied();
                // Static reads create startup ordering edges, not synchronous
                // task call edges. Keep them out of the shared dispatch graph.
                for target in calls
                    .targets
                    .iter()
                    .chain(facts.reads.get(&id).into_iter().flatten())
                {
                    let local = positions.get(&(unit, *target)).copied();
                    let external = || {
                        effects
                            .external_target(unit, target, &facts.imports)
                            .and_then(|key| positions.get(&key).copied())
                    };
                    if let Some(target) = local.or_else(external) {
                        edges[i].push(target);
                    }
                    // Bodyless builtins add no direct static reads. Callback
                    // APIs carry an explicit unsupported reason from checking;
                    // never infer callback safety just from the missing body.
                }
            }
        }
        connect_build_dispatch(order, &units, effects, &positions, &mut keys, &mut edges);
        unknown.resize(edges.len(), false);
        let mut statics = HashMap::new();
        let mut roots = Vec::new();
        let remember = effects.retains_regions() && self.initializers.borrow().is_empty();
        let mut init = self.initializers.borrow_mut();
        for &unit in order {
            if let Some(facts) = units.get(&unit) {
                for (index, item) in facts.statics.iter().enumerate() {
                    if remember {
                        init.push((unit, index));
                    }
                    let node = positions[&(unit, item.callable)];
                    statics.insert(node, item);
                    roots.push(node);
                }
            }
        }
        let (ordered, failure, walked) = dependency_order(&edges, &roots, &unknown);
        if effects.retains_regions() {
            self.startup
                .borrow_mut()
                .extend(ordered.iter().map(|&node| keys[node]));
        }
        proof_visits("initialization", keys.len(), walked);
        if let Some(path) = failure {
            return vec![startup_failure(
                &path,
                &statics,
                &keys,
                positions.len(),
                &unsupported,
            )];
        }
        *self.plan.borrow_mut() = Some(
            ordered
                .into_iter()
                .filter_map(|node| statics.get(&node).map(|s| s.id))
                .collect(),
        );
        // Only the compact plan survives into code generation. Typed-body
        // artifacts remain authoritative for a later revision's graph.
        if !effects.retains_regions() {
            self.empty.borrow_mut().extend(units.keys().copied());
            units.clear();
        }
        Vec::new()
    }
}

fn startup_failure(
    path: &[usize],
    statics: &HashMap<usize, &Static>,
    keys: &[sharing::Key],
    bodies: usize,
    unsupported: &[Option<crate::semantic::call_graph::UnsupportedInitialization>],
) -> Diagnostic {
    let root = path[0];
    let item = statics[&root];
    let cycle = path.len() > 1 && path.last() == Some(&root);
    let names: Vec<_> = path
        .iter()
        // Dispatch unions are analysis nodes, not executed bodies.
        .filter(|node| **node < bodies)
        .map(|node| {
            statics
                .get(node)
                .map(|s| s.name.clone())
                .unwrap_or_else(|| keys[*node].1.to_string())
        })
        .collect();
    let message = if cycle {
        format!("static initialization cycle: {}", names.join(" -> "))
    } else {
        format!(
            "unsupported static initialization through {}: {}",
            unsupported[*path.last().expect("dependency path")]
                .unwrap_or(crate::semantic::call_graph::UnsupportedInitialization::UnresolvedCall)
                .description(),
            names.join(" -> ")
        )
    };
    let code = if !cycle
        && matches!(
            unsupported[*path.last().expect("dependency path")],
            Some(crate::semantic::call_graph::UnsupportedInitialization::UnresolvedCall)
        ) {
        ErrorCode::E0350
    } else {
        ErrorCode::E0838
    };
    let mut diagnostic = Diagnostic::new(Severity::Error, code, message).with_label(
        Label::primary(item.span, "static initialization dependency"),
    );
    if !cycle {
        diagnostic = diagnostic.with_help("use a directly resolved helper or an explicit class method implementation; alternatively, perform this initialization after startup in main");
    }
    diagnostic
}

struct DispatchConnections {
    /// Source receiver/method obligations mapped to their shared union node.
    targets: HashMap<(UnitId, FunctionId), usize>,
    unresolved: Vec<usize>,
}

/// Shared union nodes represent (receiver type, method), rather than copying
/// every override into every call site. Inherited bodies have a separate memo:
/// dispatch through an interface must include a class's inherited implementation.
fn connect_build_dispatch(
    order: &[UnitId],
    units: &HashMap<UnitId, Unit>,
    effects: &EffectQueries,
    bodies: &HashMap<(UnitId, FunctionId), usize>,
    keys: &mut Vec<(UnitId, FunctionId)>,
    edges: &mut Vec<Vec<usize>>,
) -> DispatchConnections {
    let mut targets = HashMap::new();
    let mut unresolved = Vec::new();
    let mut types = Vec::new();
    let mut positions = HashMap::new();
    for &unit in order {
        if let Some(facts) = units.get(&unit) {
            for declaration in &facts.dispatch_types {
                positions.insert((unit, declaration.id), types.len());
                types.push((unit, declaration));
            }
        }
    }
    let resolve = |unit, id: FunctionId| {
        id.owner_type()
            .and_then(|owner| positions.get(&(unit, owner)).copied())
            .or_else(|| {
                effects
                    .external_target(unit, &id, &units[&unit].imports)
                    .and_then(|(unit, id)| positions.get(&(unit, id.owner_type()?)).copied())
            })
    };
    let mut children = vec![Vec::new(); types.len()];
    let mut parent_edges = HashSet::new();
    let mut bases = vec![None; types.len()];
    let mut methods = HashMap::new();
    for (index, &(unit, declaration)) in types.iter().enumerate() {
        for &parent in &declaration.parents {
            if let Some(parent) = resolve(unit, FunctionId::method(parent, "$type")) {
                if parent_edges.insert((parent, index)) {
                    children[parent].push(index);
                }
                if !types[parent].1.is_interface && !declaration.is_interface {
                    bases[index] = Some(parent);
                }
            }
        }
        for &method in &declaration.methods {
            if let Some(&body) = bodies.get(&(unit, method)) {
                methods.insert((index, method.name().to_string()), body);
            }
        }
    }
    // A generic default's opaque Self belongs to its checked specialization.
    // BodyIndex copy origins identify the exact receivers of that instance;
    // their written implements clause still names the generic template.
    for &unit in order {
        let Some(inputs) = units.get(&unit).and_then(|u| u.preemption.as_ref()) else {
            continue;
        };
        for &(receiver, declaring, source) in &inputs.effects.preemption_copies {
            let child = receiver
                .owner_type()
                .and_then(|ty| positions.get(&(unit, ty)));
            let parent = source
                .owner_type()
                .and_then(|ty| positions.get(&(declaring, ty)));
            if let (Some(&child), Some(&parent)) = (child, parent)
                && types[parent].1.is_interface
                && parent_edges.insert((parent, child))
            {
                children[parent].push(child);
            }
        }
    }
    let mut unions = HashMap::new();
    let mut pending = Vec::new();
    let mut exact = HashMap::new();
    // Allocate each pair once; pending traversal also handles shared diamonds.
    let ensure = |ty: usize,
                  method: &str,
                  unions: &mut HashMap<(usize, String), usize>,
                  pending: &mut Vec<(usize, String, usize)>,
                  keys: &mut Vec<(UnitId, FunctionId)>,
                  edges: &mut Vec<Vec<usize>>| {
        *unions.entry((ty, method.to_owned())).or_insert_with(|| {
            let node = edges.len();
            edges.push(Vec::new());
            keys.push((types[ty].0, FunctionId::method(types[ty].1.id, method)));
            pending.push((ty, method.to_owned(), node));
            node
        })
    };
    for &unit in order {
        let Some(facts) = units.get(&unit) else {
            continue;
        };
        for (&caller, calls) in facts.graph.iter() {
            for &call in &calls.virtual_calls {
                if let Some(ty) = resolve(unit, call) {
                    let node = ensure(
                        ty,
                        call.name().as_ref(),
                        &mut unions,
                        &mut pending,
                        keys,
                        edges,
                    );
                    edges[bodies[&(unit, caller)]].push(node);
                    targets.insert((unit, call), node);
                } else {
                    unresolved.push(bodies[&(unit, caller)]);
                }
            }
        }
    }
    // Keep one union per declared interface slot, including dormant
    // slots. Attaching the first user then costs one indexed edge.
    if effects.retains_regions() {
        for (ty, &(u, decl)) in types
            .iter()
            .enumerate()
            .filter(|(_, (_, decl))| decl.is_interface)
        {
            for &id in &decl.methods {
                let node = ensure(
                    ty,
                    id.name().as_ref(),
                    &mut unions,
                    &mut pending,
                    keys,
                    edges,
                );
                targets.insert((u, id), node);
            }
        }
    }
    while let Some((ty, method, node)) = pending.pop() {
        if !types[ty].1.is_interface
            && let Some(body) = inherited_body(ty, &method, &bases, &methods, &mut exact)
        {
            edges[node].push(body);
        }
        for &child in &children[ty] {
            let target = ensure(child, &method, &mut unions, &mut pending, keys, edges);
            edges[node].push(target);
        }
    }
    DispatchConnections {
        targets,
        unresolved,
    }
}

fn inherited_body(
    ty: usize,
    method: &str,
    bases: &[Option<usize>],
    methods: &HashMap<(usize, String), usize>,
    cache: &mut HashMap<(usize, String), Option<usize>>,
) -> Option<usize> {
    let mut path = Vec::new();
    let mut seen = HashSet::new();
    let mut current = Some(ty);
    let mut result = None;
    while let Some(ty) = current {
        let key = (ty, method.to_owned());
        if let Some(&body) = cache.get(&key) {
            result = body;
            break;
        }
        if !seen.insert(ty) {
            break;
        }
        path.push(key.clone());
        if let Some(&body) = methods.get(&key) {
            result = Some(body);
            break;
        }
        current = bases[ty];
    }
    for key in path {
        cache.insert(key, result);
    }
    result
}

/// Return a postorder, or a concrete cycle/indirect-call path starting at a
/// static. Helper-only recursion is legal; SCCs containing a static are not.
fn dependency_order(
    edges: &[Vec<usize>],
    roots: &[usize],
    unknown: &[bool],
) -> (Vec<usize>, Option<Vec<usize>>, usize) {
    let components = crate::semantic::effects::strongly_connected_components(edges);
    let mut sizes = vec![0; edges.len()];
    for &c in &components {
        sizes[c] += 1;
    }
    for &root in roots {
        let c = components[root];
        if sizes[c] == 1 && !edges[root].contains(&root) {
            continue;
        }
        // Find a path back to root inside its SCC, once for the reported cycle.
        let mut parent = vec![usize::MAX; edges.len()];
        let mut pending = vec![root];
        parent[root] = root;
        while let Some(node) = pending.pop() {
            for &next in &edges[node] {
                if components[next] != c {
                    continue;
                }
                if next == root {
                    let mut path = vec![node];
                    let mut cursor = node;
                    while cursor != root {
                        cursor = parent[cursor];
                        path.push(cursor);
                    }
                    path.reverse();
                    path.push(root);
                    return (Vec::new(), Some(path), 0);
                }
                if parent[next] == usize::MAX {
                    parent[next] = node;
                    pending.push(next);
                }
            }
        }
        unreachable!("cyclic SCC has a return path");
    }
    let mut walked_edges = 0;
    let mut seen = vec![false; edges.len()];
    let mut result = Vec::new();
    for &root in roots {
        if seen[root] {
            continue;
        }
        let mut stack = vec![(root, 0)];
        seen[root] = true;
        while let Some((node, offset)) = stack.last_mut() {
            if unknown[*node] {
                return (
                    Vec::new(),
                    Some(stack.iter().map(|(node, _)| *node).collect()),
                    walked_edges,
                );
            }
            if let Some(&child) = edges[*node].get(*offset) {
                *offset += 1;
                walked_edges += 1;
                if !seen[child] {
                    seen[child] = true;
                    stack.push((child, 0));
                }
            } else {
                result.push(*node);
                stack.pop();
            }
        }
    }
    (result, None, walked_edges)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_dispatch_shares_queries_and_hierarchy_edges() {
        for n in [32usize, 128, 512, 2048] {
            for shape in ["chain", "wide", "diamond"] {
                let unit = UnitId::ENTRY;
                let owner = |i| TypeId::local(format!("T{i}"));
                let mut graph = CallGraph::default();
                let body_owner = if shape == "diamond" { n - 1 } else { 0 };
                let body = FunctionId::method(owner(body_owner), "seed");
                graph.merge(body, Default::default());
                let dispatch_types = (0..n)
                    .map(|i| {
                        let parents = if shape == "diamond" {
                            (i.saturating_sub(2)..i).map(owner).collect()
                        } else if i == 0 {
                            Vec::new()
                        } else {
                            vec![owner(if shape == "wide" { 0 } else { i - 1 })]
                        };
                        DispatchType {
                            is_interface: shape == "diamond" && i != n - 1,
                            id: owner(i),
                            parents,
                            methods: if i == body_owner {
                                vec![body]
                            } else {
                                Vec::new()
                            },
                        }
                    })
                    .collect();
                for i in 0..n {
                    graph.merge(
                        FunctionId::free(format!("caller{i}")),
                        crate::semantic::call_graph::CallSites {
                            unsupported_initialization: Default::default(),
                            call_spans: Default::default(),
                            indirect_spans: Default::default(),
                            unknown_span: None,
                            virtual_calls: [FunctionId::method(owner(0), "seed")].into(),
                            ..Default::default()
                        },
                    );
                }
                let mut keys: Vec<_> = graph.ids().map(|&id| (unit, id)).collect();
                let positions = keys.iter().enumerate().map(|(i, &key)| (key, i)).collect();
                let mut edges = vec![Vec::new(); keys.len()];
                let units = [(
                    unit,
                    Unit {
                        dispatch_types,
                        graph,
                        reads: HashMap::new(),
                        statics: Vec::new(),
                        imports: HashMap::new(),
                        preemption: None,
                    },
                )]
                .into();
                let dispatch = connect_build_dispatch(
                    &[unit],
                    &units,
                    &EffectQueries::default(),
                    &positions,
                    &mut keys,
                    &mut edges,
                );
                assert_eq!(dispatch.targets.len(), 1);
                let union = dispatch.targets[&(unit, FunctionId::method(owner(0), "seed"))];
                for i in 0..n {
                    let caller = positions[&(unit, FunctionId::free(format!("caller{i}")))];
                    assert!(edges[caller].contains(&union));
                }
                println!(
                    "dispatch evidence shape={shape} callers={n} obligations={}",
                    dispatch.targets.len()
                );
                let count: usize = edges.iter().map(Vec::len).sum();
                assert_eq!(keys.len(), 2 * n + 1);
                assert_eq!(
                    count,
                    if shape == "diamond" {
                        3 * n - 2
                    } else {
                        3 * n - 1
                    }
                );
                let (_, failure, visits) = dependency_order(
                    &edges,
                    &(0..n + 1).collect::<Vec<_>>(),
                    &vec![false; edges.len()],
                );
                assert!(failure.is_none());
                assert_eq!(visits, count);
                eprintln!(
                    "build-dispatch shape={shape} types={n} calls={n} unions={n} edges={count} visits={visits}"
                );
            }
        }
    }

    #[test]
    fn inherited_body_memoizes_deep_chains() {
        for n in [32usize, 128, 512, 2048] {
            let bases: Vec<_> = (0..n).map(|i| i.checked_sub(1)).collect();
            let methods = [((0, "seed".to_owned()), 42)].into();
            let mut cache = HashMap::new();
            for i in (0..n).rev() {
                assert_eq!(
                    inherited_body(i, "seed", &bases, &methods, &mut cache),
                    Some(42)
                );
            }
            assert_eq!(cache.len(), n);
        }
    }

    #[test]
    fn shared_chains_and_fanout_visit_each_edge_once() {
        for n in [32, 128, 512, 2048] {
            for recursive in [false, true] {
                // n initializers share n helpers and one leaf static.
                let mut edges = vec![Vec::new(); 2 * n + 1];
                for successors in &mut edges[..n] {
                    successors.push(n);
                }
                for (i, successors) in edges.iter_mut().enumerate().take(2 * n).skip(n) {
                    successors.push(i + 1);
                }
                if recursive {
                    edges[2 * n - 1].push(n);
                }
                let roots: Vec<_> = (0..n).chain([2 * n]).collect();
                let (order, error, visited) =
                    dependency_order(&edges, &roots, &vec![false; edges.len()]);
                assert!(error.is_none());
                assert_eq!(order.len(), 2 * n + 1);
                assert_eq!(order[0], 2 * n);
                assert_eq!(visited, 2 * n + usize::from(recursive));
                eprintln!(
                    "static-plan n={n} recursive={recursive} nodes={} edges={visited} visits={visited}",
                    edges.len()
                );
            }
        }
    }

    #[test]
    fn deep_static_chain_and_cycle_have_linear_witnesses() {
        for n in [32, 128, 512, 2048] {
            let mut edges: Vec<_> = (0..n)
                .map(|i| if i + 1 < n { vec![i + 1] } else { vec![] })
                .collect();
            let roots: Vec<_> = (0..n).collect();
            let unknown = vec![false; n];
            let (order, error, visits) = dependency_order(&edges, &roots, &unknown);
            assert!(error.is_none());
            assert_eq!(order, roots.iter().rev().copied().collect::<Vec<_>>());
            assert_eq!(visits, n - 1);
            edges[n - 1].push(0);
            let (_, error, _) = dependency_order(&edges, &roots, &unknown);
            assert_eq!(error.unwrap(), (0..n).chain([0]).collect::<Vec<_>>());
        }
    }

    #[test]
    fn helper_recursion_does_not_hide_indirect_calls_or_static_cycles() {
        let edges = vec![vec![1], vec![2], vec![1, 3], vec![]];
        let (order, error, _) = dependency_order(&edges, &[0, 3], &[false; 4]);
        assert!(error.is_none());
        assert!(order.iter().position(|&n| n == 3) < order.iter().position(|&n| n == 0));
        let (_, error, _) = dependency_order(&edges, &[0, 3], &[false, false, true, false]);
        assert_eq!(error.unwrap(), vec![0, 1, 2]);
        let (_, error, _) = dependency_order(&[vec![1], vec![2], vec![1, 0]], &[0], &[false; 3]);
        assert_eq!(error.unwrap(), vec![0, 1, 2, 0]);
    }

    #[test]
    fn standalone_checker_reports_cycle() {
        let source = "class A { pub static x: i64 = B::y; } class B { pub static y: i64 = A::x; } fn main() {}";
        let (program, errors) =
            crate::parser::Parser::new(crate::lexer::Lexer::new(source).tokenize().unwrap())
                .parse();
        assert!(errors.is_empty());
        let mut checker = crate::semantic::TypeChecker::new();
        checker.check_program(&program);
        assert!(
            checker
                .errors
                .iter()
                .any(|d| d.code == ErrorCode::E0838 && d.message.contains("cycle"))
        );
    }
}
