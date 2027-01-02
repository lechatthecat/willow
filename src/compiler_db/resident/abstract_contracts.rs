//! Abstract contracts observe declarations, including dormant ones. Neither a
//! concrete specialization nor a provider proof can replace this source pass.
use super::*;
use crate::semantic::type_checker::generics::TemplateFacts;
use std::collections::{BTreeMap, HashSet};

type Id = FunctionId;

pub(super) struct Index {
    unit: UnitId,
    facts: TemplateFacts,
    paths: obligations::Index,
    links: obligations::Edges,
    order: HashMap<Id, Component>,
}

impl std::fmt::Debug for Index {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AbstractContracts")
            .field("summaries", &self.facts.summaries.len())
            .finish_non_exhaustive()
    }
}

struct Component {
    rank: i64,
    cycle: Option<Rc<[Id]>>,
}

#[derive(Default)]
pub(super) struct Patch {
    pub bodies: usize,
    pub regions: usize,
    edges: usize,
    facts: TemplateFacts,
    reorder: HashSet<Id>,
}

impl Index {
    pub(super) fn new(unit: UnitId, mut facts: TemplateFacts) -> Box<Self> {
        let mut paths = obligations::Index::default();
        for &id in &facts.roots {
            paths.register_root((unit, id));
        }
        let mut links = obligations::Edges::default();
        for (id, calls) in std::mem::take(&mut facts.calls) {
            let targets = Self::local_edges(unit, &facts, calls);
            if !targets.is_empty() {
                links.insert((unit, id), targets);
            }
        }
        paths.index_contract_paths(&links);
        let mut index = Box::new(Self {
            unit,
            facts,
            paths,
            links,
            order: HashMap::new(),
        });
        index.rank(index.facts.summaries.keys().copied().collect());
        index
    }

    fn local_edges(unit: UnitId, facts: &TemplateFacts, calls: Vec<Id>) -> Vec<(UnitId, Id)> {
        let mut links: Vec<_> = calls
            .into_iter()
            .filter(|id| facts.summaries.contains_key(id))
            .map(|id| (unit, id))
            .collect();
        links.sort_unstable();
        links
    }

    fn readers(&self, id: Id) -> Option<&HashSet<Id>> {
        self.paths.subscribers(self.unit, id)
    }

    fn targets(&self, id: Id) -> impl Iterator<Item = Id> + '_ {
        self.links
            .get(&(self.unit, id))
            .into_iter()
            .flatten()
            .map(|&(_, id)| id)
    }

    // Tarjan emits callees first. Rank only the affected subgraph on
    // reconnection, using already certified ranks at its outgoing boundary.
    fn rank(&mut self, group: HashSet<Id>) {
        let ids: Vec<_> = group
            .into_iter()
            .filter(|&id| self.readers(id).is_some())
            .collect();
        let slots: HashMap<_, _> = ids.iter().enumerate().map(|(i, &id)| (id, i)).collect();
        let mut visits = 0;
        let graph: Vec<Vec<_>> = ids
            .iter()
            .map(|&id| {
                self.targets(id)
                    .filter_map(|target| {
                        visits += 1;
                        slots.get(&target).copied()
                    })
                    .collect()
            })
            .collect();
        let components = crate::semantic::effects::strongly_connected_components(&graph);
        let mut groups = vec![Vec::new(); components.iter().max().map_or(0, |n| n + 1)];
        for (&id, &component) in ids.iter().zip(&components) {
            groups[component].push(id);
        }
        // Assign ranks from callers toward callees. A new dependency can
        // always move down without disturbing any of its other readers.
        // Existing ranks are upper bounds, including across SCC splits.
        let mut limits = vec![0_i64; groups.len()];
        let mut pending = BTreeMap::<i64, HashMap<Id, i64>>::new();
        let mut nodes = ids.len();
        for (component, members) in groups.into_iter().enumerate().rev() {
            let rank = members
                .iter()
                .filter_map(|id| self.order.get(id))
                .fold(limits[component], |rank, old| rank.min(old.rank));
            let cycle = (members.len() > 1).then(|| Rc::<[Id]>::from(members.as_slice()));
            for id in members {
                for target in self.targets(id) {
                    visits += 1;
                    if let Some(&slot) = slots.get(&target) {
                        let other = components[slot];
                        if other != component {
                            limits[other] = limits[other].min(rank - 1);
                        }
                    } else {
                        self.constrain(target, rank, &mut pending);
                    }
                }
                self.order.insert(
                    id,
                    Component {
                        rank,
                        cycle: cycle.clone(),
                    },
                );
            }
        }
        // Outside the repaired interval the old order is still valid.
        // Coalesce new ceilings before visiting a component's children.
        while let Some((_, constraints)) = pending.pop_last() {
            for (id, limit) in constraints {
                let cycle = self.order[&id].cycle.clone();
                let members = cycle.as_deref().unwrap_or(std::slice::from_ref(&id));
                nodes += members.len();
                for member in members {
                    self.order.get_mut(member).expect("ranked member").rank = limit;
                }
                for &member in members {
                    for target in self.targets(member) {
                        visits += 1;
                        if target != member
                            && !cycle
                                .as_ref()
                                .zip(self.order[&target].cycle.as_ref())
                                .is_some_and(|(a, b)| Rc::ptr_eq(a, b))
                        {
                            self.constrain(target, limit, &mut pending);
                        }
                    }
                }
            }
        }
        crate::query_stats::query_cache(|| {
            serde_json::json!({"abstract_order":{"nodes":nodes,"edges":visits}}).to_string()
        });
    }

    fn constrain(&self, target: Id, caller: i64, pending: &mut BTreeMap<i64, HashMap<Id, i64>>) {
        let component = &self.order[&target];
        if component.rank >= caller {
            let leader = component
                .cycle
                .as_ref()
                .map_or(target, |members| members[0]);
            let limit = pending
                .entry(component.rank)
                .or_default()
                .entry(leader)
                .or_insert(caller - 1);
            *limit = (*limit).min(caller - 1);
        }
    }

    pub(super) fn install(&mut self, mut patch: Patch) {
        let mut changed = Vec::new();
        for (id, summary) in patch.facts.summaries {
            self.facts.summaries.insert(id, summary);
            let key = (self.unit, id);
            let calls = patch.facts.calls.remove(&id).unwrap_or_default();
            let targets = Self::local_edges(self.unit, &self.facts, calls);
            if self.links.get(&key).map(Vec::as_slice).unwrap_or_default() == targets {
                continue;
            }
            let old = self.links.remove(&key).unwrap_or_default();
            if !targets.is_empty() {
                self.links.insert(key, targets);
            }
            changed.push((key, old));
        }
        for (key, old) in changed {
            self.paths.replace_edges(key, false, &old, &self.links);
        }
        if !patch.reorder.is_empty() {
            self.rank(patch.reorder);
        }
        self.paths.finish_edges(&self.links, |_, id| {
            self.order
                .get(&id)?
                .cycle
                .as_ref()
                .map(|members| members.to_vec())
        });
    }
}

struct Request<'a> {
    db: &'a RetainedFrontend,
    unit: UnitId,
    index: &'a Index,
    scope: &'a Templates,
    edits: HashMap<FunctionId, &'a source::Edit>,
    forced: HashSet<FunctionId>,
    shift: Option<source::Shift>,
}

impl Request<'_> {
    fn input(&self, id: FunctionId, checker: &mut TypeChecker) -> Result<Item> {
        let source = &self.db.sources[&self.unit];
        let item = if let Some(edit) = self.edits.get(&id) {
            self.scope.bind(checker, &edit.generics);
            source.declaration(id, &edit.program.items[0])
        } else {
            let (syntax, names) = source
                .demand(id, None)
                .context("abstract dependency body")?;
            self.scope.bind(checker, &names);
            let anchor = source.span(id).context("abstract source anchor")?;
            let mut current = anchor;
            if self.db.shifts.is_empty() {
                if let Some(shift) = self.shift.filter(|shift| shift.file == current.file_id) {
                    shift.relocate(&mut current);
                }
            } else {
                self.db.shifts.relocate(&mut current);
            }
            let moved =
                source::move_owner(&syntax, anchor, current).context("abstract relocation")?;
            source.declaration(id, &moved.items[0])
        }
        .context("abstract declaration binding")?;
        Ok(item)
    }

    fn evaluate(&self, group: &HashSet<FunctionId>, patch: &mut Patch) -> Result<Vec<Diagnostic>> {
        let mut checker = self.db.environments[&self.unit].body_region(
            Rc::new(self.db.frontend.db.effects.source_precheck()),
            self.unit,
        );
        self.db.arrays.precheck(&mut checker);
        let mut items = group
            .iter()
            .map(|&id| self.input(id, &mut checker))
            .collect::<Result<Vec<_>>>()?;
        items.sort_by_key(|item| callable_span(item).start);
        // Install candidate binders after all lexical lookups. A peer can
        // name another changed template and would otherwise restore its
        // empty signature over the replacement body.
        let mut program = Program {
            interaction_syntax: false,
            items: Vec::new(),
            imports: Vec::new(),
            module: None,
            type_uses: Vec::new(),
            instantiation_types: Vec::new(),
        };
        let mut classes = HashMap::<String, usize>::new();
        let mut interfaces = HashMap::<String, usize>::new();
        let methods = self.db.frontend.db.effects.methods.borrow();
        for item in items {
            let id = instance_key(&item).0;
            if self.index.facts.roots.contains(&id) && id.owner().is_some() {
                let mut obligations = methods
                    .contracts
                    .get(&(self.unit, id))
                    .context("abstract method obligations")?
                    .clone();
                for contract in &mut obligations {
                    let owner = crate::module::ModuleId(contract.span.file_id.0);
                    self.db.sources[&owner].relocate_proof(&mut contract.span);
                    if !self.db.shifts.is_empty() {
                        self.db.shifts.relocate(&mut contract.span);
                    } else if self.unit == owner
                        && let Some(shift) = self
                            .shift
                            .filter(|shift| shift.file == contract.span.file_id)
                    {
                        shift.relocate(&mut contract.span);
                    }
                }
                checker.generics.template_contracts.insert(id, obligations);
            }
            match &item {
                Item::Function(f) if !f.type_params.is_empty() => {
                    checker
                        .generics
                        .functions
                        .insert(f.name.clone(), Rc::new(f.clone()));
                }
                Item::Class(c) => {
                    if let Some(&slot) = classes.get(&c.name) {
                        let Item::Class(owner) = &mut program.items[slot] else {
                            unreachable!()
                        };
                        owner.methods.extend_from_slice(&c.methods);
                        owner.constructors.extend_from_slice(&c.constructors);
                        continue;
                    }
                    classes.insert(c.name.clone(), program.items.len());
                    if !c.type_params.is_empty() {
                        let signature = self
                            .scope
                            .local_classes
                            .get(&c.name)
                            .context("abstract receiver signature")?;
                        checker
                            .generics
                            .classes
                            .insert(c.name.clone(), Rc::clone(signature));
                    }
                }
                Item::Interface(i) => {
                    if let Some(&slot) = interfaces.get(&i.name) {
                        let Item::Interface(owner) = &mut program.items[slot] else {
                            unreachable!()
                        };
                        owner.methods.extend_from_slice(&i.methods);
                        continue;
                    }
                    interfaces.insert(i.name.clone(), program.items.len());
                }
                _ => {}
            }
            program.items.push(item);
        }
        drop(methods);
        self.db.arrays.anchor(&self.db.sources, &program);
        let result = checker.check_template_contract_region(self.unit.file_id(), &program, &|id| {
            patch
                .facts
                .summaries
                .get(&id)
                .or_else(|| self.index.facts.summaries.get(&id))
                .cloned()
        });
        patch.bodies += group.len();
        patch.regions += 1;
        patch.edges += result.calls.values().map(Vec::len).sum::<usize>();
        for &id in group {
            anyhow::ensure!(
                result.summaries.contains_key(&id),
                "missing abstract summary for {id}"
            );
        }
        let mut result = *result;
        patch.facts.witnesses.append(&mut result.witnesses);
        for &id in group {
            patch
                .facts
                .summaries
                .insert(id, result.summaries[&id].clone());
            let calls = result.calls.remove(&id).unwrap_or_default();
            for &target in &calls {
                anyhow::ensure!(
                    self.index.facts.summaries.contains_key(&target)
                        || self.db.sources[&self.unit].body_identity(target).is_none()
                        || result.summaries.contains_key(&target),
                    "missing local template dependency {target}"
                );
            }
            patch.facts.calls.insert(id, calls);
        }
        Ok(checker.errors)
    }

    fn enqueue(&self, id: Id, queue: &mut BTreeMap<i64, HashSet<Id>>) {
        let component = &self.index.order[&id];
        let slot = queue.entry(component.rank).or_default();
        if slot.insert(id)
            && let Some(cycle) = &component.cycle
        {
            slot.extend(cycle.iter().copied());
        }
    }

    fn targets<'b>(&'b self, patch: &'b Patch, id: Id) -> impl Iterator<Item = Id> + 'b {
        let next = patch.facts.calls.get(&id);
        next.into_iter()
            .flatten()
            .copied()
            .filter(|id| self.index.facts.summaries.contains_key(id))
            .chain(self.index.targets(id).filter(move |_| next.is_none()))
    }

    // On a new edge, only a detached non-leaf can have stale inputs.
    // Active dependencies below this rank are already final. Follow the
    // remaining forward interval to include possible new cycle members.
    // Never pull in reverse readers until the new result is known.
    fn reconnect(&self, rank: i64, group: &mut HashSet<Id>, patch: &mut Patch) -> Result<bool> {
        let mut pending: Vec<_> = group
            .iter()
            .copied()
            .filter(|&id| self.index.readers(id).is_some())
            .collect();
        let mut expanded = false;
        let mut reorder = false;
        let mut leaves = Vec::new();
        let mut edges = 0;
        while let Some(id) = pending.pop() {
            PublicationReads::check()?;
            // A later edited owner may enter this solve through a new
            // dependency. Discover its candidate edges before continuing.
            if self.edits.contains_key(&id) && !patch.facts.calls.contains_key(&id) {
                self.evaluate(&HashSet::from([id]), patch)?;
            }
            if self.index.order.get(&id).is_some_and(|c| c.cycle.is_some())
                && patch.facts.calls.contains_key(&id)
            {
                reorder = true;
            }
            for target in self.targets(patch, id) {
                if group.contains(&target) {
                    if target != id {
                        reorder = true;
                    }
                    continue;
                }
                let detached = self.index.readers(target).is_none();
                if !detached && self.index.order[&target].rank < rank {
                    continue;
                }
                edges += 1;
                reorder = true;
                if detached
                    && (!self.edits.contains_key(&target)
                        || patch.facts.calls.contains_key(&target))
                    && self.targets(patch, target).next().is_none()
                {
                    // Even while detached this leaf's own edits refreshed
                    // its summary. Install its rank without typing it again.
                    leaves.push(target);
                } else {
                    expanded = true;
                    group.insert(target);
                    pending.push(target);
                }
            }
        }
        patch.edges += edges;
        if reorder {
            patch.reorder.extend(leaves);
            patch.reorder.extend(group.iter().copied());
        }
        Ok(expanded)
    }

    fn stage(&self) -> Result<(Patch, Vec<Diagnostic>)> {
        let mut patch = Patch::default();
        let mut queue = BTreeMap::new();
        let mut detached = HashSet::new();
        for &id in self.edits.keys().chain(&self.forced) {
            if self.index.readers(id).is_some() {
                self.enqueue(id, &mut queue);
            } else if self.index.facts.summaries.contains_key(&id) {
                detached.insert(id);
            }
        }
        // Discover edited detached adjacency before a reconnection.
        let mut errors = Vec::new();
        if !detached.is_empty() {
            errors.extend(self.evaluate(&detached, &mut patch)?);
        }
        let mut solved = HashSet::new();
        while let Some((rank, mut group)) = queue.pop_first() {
            PublicationReads::check()?;
            group.retain(|id| !solved.contains(id));
            if group.is_empty() {
                continue;
            }
            let start = patch.facts.witnesses.len();
            let mut items = self.evaluate(&group, &mut patch)?;
            if self.reconnect(rank, &mut group, &mut patch)? {
                patch.facts.witnesses.truncate(start);
                items = self.evaluate(&group, &mut patch)?;
            }
            errors.extend(items);
            for &id in &group {
                if self.index.facts.summaries.get(&id) == patch.facts.summaries.get(&id) {
                    continue;
                }
                if let Some(readers) = self.index.readers(id) {
                    patch.edges += readers.len();
                    for &reader in readers {
                        PublicationReads::check()?;
                        if !group.contains(&reader) && !solved.contains(&reader) {
                            self.enqueue(reader, &mut queue);
                        }
                    }
                }
            }
            solved.extend(group);
        }
        if has_errors(&errors) {
            // Only a violation needs the local witness steps. Reissue all
            // failing declarations together for deterministic paths and order.
            let mut group: HashSet<_> = patch.facts.summaries.keys().copied().collect();
            let mut pending = std::mem::take(&mut patch.facts.witnesses);
            let mut seen = HashSet::new();
            let mut edges = 0;
            while let Some((id, witness)) = pending.pop() {
                PublicationReads::check()?;
                if !seen.insert((id, witness)) {
                    continue;
                }
                for target in self.targets(&patch, id) {
                    edges += 1;
                    let summary = patch
                        .facts
                        .summaries
                        .get(&target)
                        .unwrap_or(&self.index.facts.summaries[&target]);
                    if witness.needs(summary) {
                        group.insert(target);
                        pending.push((target, witness));
                    }
                }
            }
            patch.edges += edges;
            if group.len() > patch.facts.summaries.len() || patch.regions > 1 {
                errors = self.evaluate(&group, &mut patch)?;
            }
        }
        Ok((patch, errors))
    }
}

impl RetainedFrontend {
    pub(super) fn stage_abstract_contracts(
        &mut self,
        owners: &mut [(UnitId, source::Edit)],
    ) -> Result<Vec<(UnitId, Patch)>> {
        let shift = self
            .shifts
            .is_empty()
            .then(|| owners.first().map(|(_, edit)| edit.shift))
            .flatten();
        let mut requests = HashMap::new();
        for (unit, edit) in owners.iter() {
            let source = &self.sources[unit];
            if let Some(scope) = source.templates.as_deref()
                && let Some(index) = scope.evidence.as_deref()
                && !index.facts.roots.is_empty()
            {
                requests
                    .entry(*unit)
                    .or_insert_with(|| Request {
                        db: self,
                        unit: *unit,
                        index,
                        scope,
                        edits: HashMap::new(),
                        forced: HashSet::new(),
                        shift,
                    })
                    .edits
                    .insert(source.source_id(edit), edit);
            }
        }
        for (unit, forced) in self.pending_source_arrays()? {
            let scope = self.sources[&unit]
                .templates
                .as_deref()
                .context("array reader template scope")?;
            let index = scope
                .evidence
                .as_deref()
                .context("array reader template evidence")?;
            anyhow::ensure!(
                forced
                    .iter()
                    .all(|id| index.facts.summaries.contains_key(id)),
                "array source reader has no abstract summary"
            );
            requests
                .entry(unit)
                .or_insert_with(|| Request {
                    db: self,
                    unit,
                    index,
                    scope,
                    edits: HashMap::new(),
                    forced: HashSet::new(),
                    shift,
                })
                .forced
                .extend(forced);
        }
        let mut completed = HashSet::new();
        let mut updates = Vec::new();
        let mut diagnostics = Vec::new();
        let mut rejected = HashSet::new();
        for (unit, request) in requests {
            let (patch, mut items) = request.stage()?;
            anyhow::ensure!(
                request
                    .forced
                    .iter()
                    .all(|id| patch.facts.summaries.contains_key(id)),
                "array source reader was not rechecked"
            );
            completed.extend(patch.facts.summaries.keys().map(|&id| (unit, id)));
            crate::query_stats::query_cache(|| {
                serde_json::json!({"template_dependencies":{
                    "edges":patch.edges,"bodies":patch.bodies,"regions":patch.regions
                }})
                .to_string()
            });
            if has_errors(&items) {
                rejected.extend(
                    items
                        .iter()
                        .filter_map(|d| d.production.callable.map(|id| (unit, id))),
                );
                Stage::Template.stamp(&mut items, None);
                diagnostics.push(BodyDiagnostics {
                    additive: true,
                    span: items[0].primary_span().context("abstract contract span")?,
                    items,
                });
            }
            updates.push((unit, patch));
        }
        if !rejected.is_empty() {
            for (unit, edit) in owners {
                edit.abstract_rejected =
                    rejected.contains(&(*unit, self.sources[unit].source_id(edit)));
            }
        }
        self.acknowledge_source_arrays(&completed)?;
        self.diagnostics.extend(diagnostics);
        Ok(updates)
    }
}
