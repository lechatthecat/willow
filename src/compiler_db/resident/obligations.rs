//! Declaration producers can impose obligations on another unit's implementation.
//! Index the resolved edge once; retain the producer identity for diagnostics.
use super::*;
use crate::parser::ast::{EffectContract, EffectContractKind};
use crate::semantic::type_checker::generics::SourceSummaries;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

pub(super) type Patches = HashMap<UnitId, Patch>;
pub(super) type Edges = HashMap<(UnitId, FunctionId), Vec<(UnitId, FunctionId)>>;

// Local source checking lacks the concrete provider summaries. Index only
// paths read by contracts, so a shared provider's other callers never enter
// the recovery queue. Extend the index only along newly reached local edges.
#[derive(Default)]
struct ContractPaths {
    roots: HashSet<FunctionId>,
    summaries: SourceSummaries,
    // Only vertices reachable from a contract have reader slots.
    readers: HashMap<FunctionId, HashSet<FunctionId>>,
    // Only nonempty contributions are stored. Replaying them costs
    // diagnostic output work even when no equations need reevaluation.
    contributions: BTreeMap<FunctionId, Vec<Contribution>>,
    // Index emitted labels by the body containing them. Position changes
    // need neither a reverse graph walk nor reconstruction of a proof path.
    labels: HashMap<FunctionId, HashSet<LabelKey>>,
}

// Producer, diagnostic ordinal within that producer and label ordinal.
type LabelKey = (FunctionId, usize, usize);
type Positions = HashMap<LabelKey, (Span, Span)>;
pub(super) type SiteChanges = HashMap<(UnitId, FunctionId), Option<SiteDelta>>;

pub(super) struct SiteDelta {
    positions: Positions,
    bindings: Vec<FunctionId>,
}

// Bind labels to the callable containing the step, independently of the
// declaration that produced the diagnostic.
struct Contribution {
    item: Diagnostic,
    anchors: Vec<Option<(FunctionId, Span)>>,
}

#[derive(Default)]
pub(super) struct Patch {
    roots: HashSet<FunctionId>,
    items: Vec<Contribution>,
    summaries: SourceSummaries,
    positions: Positions,
}

impl Contribution {
    fn labels(&self) -> impl Iterator<Item = (usize, FunctionId)> + '_ {
        self.anchors
            .iter()
            .zip(&self.item.labels)
            .enumerate()
            .filter_map(|(i, (anchor, label))| {
                let (owner, origin) = (*anchor)?;
                origin.contains(label.span).then_some((i, owner))
            })
    }
}

impl ContractPaths {
    fn insert(&mut self, contribution: Contribution) {
        let root = contribution
            .item
            .production
            .callable
            .expect("source contract owner");
        let items = self.contributions.entry(root).or_default();
        for (i, owner) in contribution.labels() {
            self.labels
                .entry(owner)
                .or_default()
                .insert((root, items.len(), i));
        }
        items.push(contribution);
    }

    fn remove(&mut self, root: FunctionId) {
        if let Some(items) = self.contributions.remove(&root) {
            for (ordinal, item) in items.iter().enumerate() {
                for (i, owner) in item.labels() {
                    let labels = self.labels.get_mut(&owner).expect("indexed source label");
                    labels.remove(&(root, ordinal, i));
                    if labels.is_empty() {
                        self.labels.remove(&owner);
                    }
                }
            }
        }
    }

    fn relocate_calls(
        &self,
        id: FunctionId,
        previous: RetainedBody,
        fresh: TypedBody,
        anchor: Span,
    ) -> Option<SiteDelta> {
        let prior = callable_span(&previous.program.items[0]);
        let (sites, bindings) = previous.typed.moved_contract_calls(fresh, id)?;
        let mut positions = Positions::new();
        // A conservative bound may point only at the declaration. In
        // that case there are no call labels to move after validation.
        for &(root, ordinal, i) in self.labels.get(&id).into_iter().flatten() {
            let item = &self.contributions[&root][ordinal];
            let mut span = item.item.labels[i].span;
            source::rebase(item.anchors[i]?.1, prior, &mut span);
            positions.insert((root, ordinal, i), (anchor, *sites.get(&span)?));
        }
        Some(SiteDelta {
            positions,
            bindings,
        })
    }

    fn uncertified_paths(
        &self,
        pending: Vec<FunctionId>,
        edges: &mut usize,
    ) -> (HashSet<FunctionId>, HashSet<FunctionId>) {
        let mut pending = pending;
        let mut seen = HashSet::new();
        let mut result = HashSet::new();
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                continue;
            }
            if self.roots.contains(&id) {
                result.insert(id);
            }
            if let Some(callers) = self.readers.get(&id) {
                *edges += callers.len();
                pending.extend(callers);
            }
        }
        (result, seen)
    }

    // Process only lost inputs. The remaining incoming set is already
    // indexed for singletons. A cycle keeps itself alive internally, so
    // count its outside inputs once, after all replacements are installed.
    fn prune(
        &mut self,
        unit: UnitId,
        mut pending: Vec<FunctionId>,
        targets: &Edges,
        edges: &mut usize,
        mut cycle: impl FnMut(FunctionId) -> Option<Vec<FunctionId>>,
    ) {
        let mut slots = HashMap::<FunctionId, usize>::new();
        let mut groups = Vec::new();
        let mut counts = Vec::new();
        while let Some(id) = pending.pop() {
            let Some(incoming) = self.readers.get(&id) else {
                continue;
            };
            if self.roots.contains(&id) {
                continue;
            }
            // A self call alone cannot provide external support. Abstract
            // ranks store peers only for multi-member components.
            let self_only = incoming.len() == 1 && incoming.contains(&id);
            if !incoming.is_empty() && !self_only && !slots.contains_key(&id) {
                let Some(members) = cycle(id) else {
                    continue;
                };
                let slot = groups.len();
                for &member in &members {
                    slots.insert(member, slot);
                }
                let mut supports = 0;
                for member in &members {
                    supports += usize::from(self.roots.contains(member));
                    for reader in &self.readers[member] {
                        *edges += 1;
                        supports += usize::from(slots.get(reader) != Some(&slot));
                    }
                }
                counts.push(supports);
                groups.push(members);
            }
            let mut members = std::slice::from_ref(&id);
            if let Some(&slot) = slots.get(&id) {
                if counts[slot] != 0 {
                    continue;
                }
                members = &groups[slot];
            }
            for member in members {
                self.readers.remove(member);
                self.summaries.remove(member);
            }
            for member in members {
                for &(owner, next) in targets.get(&(unit, *member)).into_iter().flatten() {
                    *edges += 1;
                    if owner == unit
                        && let Some(readers) = self.readers.get_mut(&next)
                        && readers.remove(member)
                        && !self.roots.contains(&next)
                    {
                        if let Some(&slot) = slots.get(&next) {
                            counts[slot] -= 1;
                        }
                        pending.push(next);
                    }
                }
            }
        }
    }

    fn extend(&mut self, unit: UnitId, id: FunctionId, targets: &Edges, edges: &mut usize) {
        let mut pending = vec![id];
        while let Some(reader) = pending.pop() {
            for &(owner, next) in targets.get(&(unit, reader)).into_iter().flatten() {
                *edges += 1;
                if owner == unit {
                    self.readers
                        .entry(next)
                        .or_insert_with(|| {
                            pending.push(next);
                            HashSet::new()
                        })
                        .insert(reader);
                }
            }
        }
    }
}

struct Reader {
    unit: UnitId,
    target: FunctionId,
    contracts: Vec<EffectContract>,
    imports: Arc<HashMap<String, String>>,
}
#[derive(Default)]
pub(super) struct Index {
    readers: HashMap<(UnitId, FunctionId), Vec<Reader>>,
    required: HashMap<(UnitId, FunctionId), usize>,
    complete: bool,
    contracts: HashMap<UnitId, ContractPaths>,
    detached: HashMap<UnitId, Vec<FunctionId>>,
}
impl Index {
    pub(super) fn capture(effects: &EffectQueries) -> Result<Self> {
        let mut result = Self::default();
        let locks = effects.lock_orders.borrow();
        let methods = effects.methods.borrow();
        for &key in methods.issued.keys() {
            methods.require(key)?;
        }
        for (&(unit, id), contracts) in &methods.contracts {
            // The declaration index, not the displayed namespace, tells us
            // whether this is a local implementation. Item-import aliases
            // have unqualified names but still resolve to a provider.
            if contracts.is_empty() || methods.owners.contains_key(&(unit, id)) {
                continue;
            }
            let imports = &locks.get(&unit).context("contract producer imports")?.1;
            let target = effects
                .external_target(unit, &id, imports)
                .context("resolved contract implementation")?;
            *result.required.entry(target).or_default() += 1;
            result.readers.entry(target).or_default().push(Reader {
                unit,
                target: id,
                contracts: contracts.clone(),
                imports: Arc::clone(imports),
            });
        }
        result.complete = true;
        Ok(result)
    }
    pub(super) fn retain_summaries(&mut self, captured: HashMap<UnitId, SourceSummaries>) {
        for (unit, mut summaries) in captured {
            if let Some(paths) = self.contracts.get_mut(&unit) {
                summaries.retain(|id, _| paths.readers.contains_key(id));
                summaries.shrink_to_fit();
                paths.summaries = summaries;
            }
        }
    }

    pub(super) fn retain_contracts(
        &mut self,
        items: Vec<Diagnostic>,
        sources: &HashMap<UnitId, source::SourceIndex>,
    ) {
        for item in items {
            if let (Some(span), Some(_)) = (item.primary_span(), item.production.callable) {
                let unit = crate::module::ModuleId(span.file_id.0);
                let source = &sources[&unit];
                let anchors = item
                    .labels
                    .iter()
                    .map(|label| {
                        if label.span.file_id != span.file_id {
                            return None;
                        }
                        let owner = source.site_owner(label.span)?;
                        let anchor = source.span(owner)?;
                        anchor.contains(label.span).then_some((owner, anchor))
                    })
                    .collect();
                self.contracts
                    .entry(unit)
                    .or_default()
                    .insert(Contribution { item, anchors });
            }
        }
    }

    pub(super) fn subscribers(&self, unit: UnitId, id: FunctionId) -> Option<&HashSet<FunctionId>> {
        self.contracts.get(&unit)?.readers.get(&id)
    }

    pub(super) fn register_root(&mut self, (unit, id): (UnitId, FunctionId)) {
        let entry = self.contracts.entry(unit).or_default();
        entry.roots.insert(id);
        entry.readers.entry(id).or_default();
    }

    pub(super) fn index_contract_paths(&mut self, targets: &Edges) {
        let mut edges = 0;
        for (&unit, entry) in &mut self.contracts {
            for id in entry.roots.iter().copied().collect::<Vec<_>>() {
                entry.extend(unit, id, targets, &mut edges);
            }
        }
        Self::record_edges(edges);
    }

    fn record_edges(edges: usize) {
        if edges != 0 {
            crate::query_stats::query_cache(|| {
                serde_json::json!({"source_contract_index":{"edges":edges}}).to_string()
            });
        }
    }

    pub(super) fn install(&mut self, patches: HashMap<UnitId, Patch>) {
        for (unit, patch) in patches {
            let paths = self.contracts.entry(unit).or_default();
            paths.summaries.extend(patch.summaries);
            for ((root, ordinal, i), (anchor, position)) in patch.positions {
                let item =
                    &mut paths.contributions.get_mut(&root).expect("label producer")[ordinal];
                item.item.labels[i].span = position;
                item.anchors[i].as_mut().expect("label owner").1 = anchor;
            }
            for root in patch.roots {
                paths.remove(root);
            }
            for contribution in patch.items {
                paths.insert(contribution);
            }
        }
    }

    pub(super) fn replace_edges(
        &mut self,
        key: (UnitId, FunctionId),
        contract: bool,
        previous: &[(UnitId, FunctionId)],
        targets: &Edges,
    ) {
        if contract {
            self.register_root(key);
        }
        let (unit, id) = key;
        let Some(entry) = self.contracts.get_mut(&unit) else {
            return;
        };
        if !entry.readers.contains_key(&id) {
            return;
        }
        for &(owner, next) in previous {
            if owner == unit
                && let Some(readers) = entry.readers.get_mut(&next)
            {
                readers.remove(&id);
            }
        }
        let mut edges = previous.len();
        entry.extend(unit, id, targets, &mut edges);
        edges += previous.len();
        for &(owner, next) in previous {
            if owner == unit
                && !entry.roots.contains(&next)
                && entry.readers.get(&next).is_some_and(|r| !r.contains(&id))
            {
                self.detached.entry(unit).or_default().push(next);
            }
        }
        Self::record_edges(edges);
    }

    pub(super) fn finish_edges(
        &mut self,
        targets: &Edges,
        cycle: impl Fn(UnitId, FunctionId) -> Option<Vec<FunctionId>>,
    ) {
        let mut edges = 0;
        for (unit, pending) in std::mem::take(&mut self.detached) {
            self.contracts.get_mut(&unit).expect("indexed unit").prune(
                unit,
                pending,
                targets,
                &mut edges,
                |id| cycle(unit, id),
            );
        }
        Self::record_edges(edges);
    }

    #[cfg(test)]
    pub(super) fn discard_readers(&mut self) {
        self.readers.clear();
    }
}
pub(super) enum Revision<'a> {
    Declarations(&'a batch::Batch),
    Concrete(&'a EditProof<'a>, &'a source::Edit),
}

impl RetainedFrontend {
    pub(super) fn validate_foreign_obligations(
        &mut self,
        completed: &std::collections::HashSet<(UnitId, FunctionId)>,
        candidate: &Rc<EffectQueries>,
    ) -> Result<()> {
        anyhow::ensure!(
            self.obligations.complete,
            "unavailable obligation dependency index"
        );
        let mut selected = Vec::new();
        for key in completed {
            if let Some(&count) = self.obligations.required.get(key) {
                let readers = self
                    .obligations
                    .readers
                    .get(key)
                    .context("missing inherited obligation readers")?;
                anyhow::ensure!(
                    readers.len() == count && candidate.contract_summary(key.0, key.1).is_some(),
                    "missing inherited implementation evidence"
                );
                selected.extend(readers);
            }
        }
        selected.sort_by_key(|reader| (self.unit_order[&reader.unit], reader.target));
        for reader in selected {
            PublicationReads::check()?;
            let effects = Rc::new(EffectQueries::region(candidate));
            let mut contracts = reader.contracts.clone();
            for contract in &mut contracts {
                let unit = crate::module::ModuleId(contract.span.file_id.0);
                self.sources
                    .get(&unit)
                    .context("contract source identity")?
                    .relocate_proof(&mut contract.span);
                if !self.shifts.is_empty() {
                    self.shifts.relocate(&mut contract.span);
                } else if let Some(shift) = self.shift
                    && shift.file == contract.span.file_id
                {
                    shift.relocate(&mut contract.span);
                }
            }
            let span = contracts[0].span;
            {
                let mut methods = effects.methods.borrow_mut();
                methods.indexed = true;
                methods
                    .contracts
                    .insert((reader.unit, reader.target), contracts);
            }
            let mut checker = self
                .environments
                .get(&reader.unit)
                .context("contract declaration environment")?
                .body_region(effects, reader.unit);
            checker.check_resolved_obligations(Arc::clone(&reader.imports));
            checker.finish_body_queries()?;
            self.eligibility.borrow_mut().declaration();
            self.diagnostics.push(BodyDiagnostics {
                additive: true,
                span,
                items: checker.errors,
            });
            crate::query_stats::query_cache(|| {
                r#"{"inherited_obligations":{"readers":1}}"#.to_owned()
            });
        }
        Ok(())
    }

    // A concrete equation does not contain the call locations used in
    // source diagnostics. Compare only edited owners on witness paths.
    pub(super) fn collect_contract_sites(
        &self,
        unit: UnitId,
        id: FunctionId,
        region: &BodyRegion,
        changes: &mut SiteChanges,
    ) -> Result<()> {
        let Some(paths) = self.obligations.contracts.get(&unit) else {
            return Ok(());
        };
        if paths.contributions.is_empty() || !paths.readers.contains_key(&id) {
            return Ok(());
        }
        let Some(previous) = self.retained_body(unit, id)? else {
            changes.insert((unit, id), None);
            return Ok(());
        };
        let fresh = region.bodies.read(callable_block(&region.program).id)?;
        if !previous.typed.same_contract_sites(&fresh) {
            let anchor = callable_span(&region.program.items[0]);
            changes.insert(
                (unit, id),
                paths.relocate_calls(id, previous, fresh, anchor),
            );
        }
        Ok(())
    }

    pub(super) fn contract_patches(
        &mut self,
        completed: &HashSet<(UnitId, FunctionId)>,
        candidate: &EffectQueries,
        revision: Revision<'_>,
        failed: Option<&HashMap<UnitId, usize>>,
    ) -> Result<HashMap<UnitId, Patch>> {
        let (change, batch, sites) = match revision {
            Revision::Concrete(proof, edit) => (
                Some((proof.unit, edit)),
                proof.batch.as_deref(),
                Some(&proof.changed_sites),
            ),
            Revision::Declarations(batch) => (None, Some(batch), None),
        };
        let mut changed = HashMap::<_, Vec<_>>::new();
        if let Some(slots) = failed {
            for &unit in slots.keys() {
                changed.entry(unit).or_default();
            }
            // A rejected expansion has no candidate equation. Its active
            // instances still invalidate readers of the source declaration.
            if let Some(batch) = batch {
                for &(unit, id) in batch.declarations.keys() {
                    if let Some(edited) = changed.get_mut(&unit) {
                        edited.push(id);
                    }
                }
            }
        }
        let mut patches = Patches::new();
        for &(unit, id) in completed {
            PublicationReads::check()?;
            if failed.is_some_and(|slots| !slots.contains_key(&unit)) {
                continue;
            }
            let source = &self.sources[&unit];
            let paths = self.obligations.contracts.get(&unit);
            if !source.has_contract(id) && !paths.is_some_and(|p| p.readers.contains_key(&id)) {
                continue;
            }
            if failed.is_none()
                && !source.has_imports()
                && paths.is_none_or(|p| p.contributions.is_empty())
            {
                continue;
            }
            let moved = sites.and_then(|s| s.get(&(unit, id)));
            if let Some(Some(delta)) = moved {
                patches
                    .entry(unit)
                    .or_default()
                    .positions
                    .extend(&delta.positions);
                changed.entry(unit).or_default();
            }
            if moved.is_none_or(|delta| delta.as_ref().is_some_and(|d| d.bindings.is_empty()))
                && candidate.same_contract_input(&self.frontend.db.effects, unit, id)
            {
                continue;
            }
            changed.entry(unit).or_default().push(id);
        }
        let late_failure = failed.is_none()
            && self.diagnostics.iter().any(|b| has_errors(&b.items))
            && !self.diagnostics.iter().any(BodyDiagnostics::fails_precheck);
        for (unit, edited) in changed {
            PublicationReads::check()?;
            if let Some(patch) = patches.get(&unit) {
                crate::query_stats::query_cache(|| {
                    serde_json::json!({"source_contract_positions":{"labels":patch.positions.len()}}).to_string()
                });
            }
            if late_failure {
                continue;
            }
            let mut refresh = Refresh {
                db: self,
                unit,
                candidate,
                change,
                batch,
                sites,
                failed: failed.is_some(),
                work: SourceWork::default(),
            };
            let patch = patches.entry(unit).or_default();
            let result = refresh.update(&edited, patch);
            let work = refresh.work;
            self.work.bodies += work.bodies;
            self.work.regions += work.regions;
            result?;
        }
        Ok(patches)
    }

    pub(super) fn failed_sources(&self) -> HashMap<UnitId, usize> {
        let mut slots = HashMap::new();
        for (i, batch) in self.diagnostics.iter().enumerate() {
            if batch.fails_precheck() {
                slots
                    .entry(crate::module::ModuleId(batch.span.file_id.0))
                    .or_insert(i);
            }
        }
        slots
    }

    // A declaration-only failure and a rejected concrete edit expose the
    // same source stream. Overlay speculative producers without installing
    // any of them, including an empty replacement of a former diagnostic.
    pub(super) fn assemble_source_contracts(
        &mut self,
        failed: HashMap<UnitId, usize>,
        mut patches: HashMap<UnitId, Patch>,
    ) -> Result<()> {
        for batch in &mut self.diagnostics {
            if failed.contains_key(&crate::module::ModuleId(batch.span.file_id.0)) {
                batch
                    .items
                    .retain(|d| d.production.stage != Stage::Contract);
            }
        }
        for (unit, slot) in failed {
            let patch = patches.remove(&unit).unwrap_or_default();
            let batch = &mut self.diagnostics[slot];
            let start = batch.items.len();
            if let Some(entry) = self.obligations.contracts.get(&unit) {
                for (id, items) in &entry.contributions {
                    if patch.roots.contains(id) {
                        continue;
                    }
                    for (ordinal, contribution) in items.iter().enumerate() {
                        let mut item = contribution.item.clone();
                        for (i, span) in diagnostic_spans(&mut item).enumerate() {
                            if let Some(&(_, moved)) = patch.positions.get(&(*id, ordinal, i)) {
                                *span = moved;
                                continue;
                            }
                            if let Some(source) =
                                self.sources.get(&crate::module::ModuleId(span.file_id.0))
                            {
                                if let Some(&(id, origin)) =
                                    contribution.anchors.get(i).and_then(Option::as_ref)
                                {
                                    source::rebase(
                                        origin,
                                        source.span(id).context("source witness owner")?,
                                        span,
                                    );
                                } else {
                                    source.relocate_proof(span);
                                }
                            }
                            if !self.shifts.is_empty() {
                                self.shifts.relocate(span);
                            } else if let Some(shift) = self.shift
                                && shift.file == span.file_id
                            {
                                shift.relocate(span);
                            }
                        }
                        batch.items.push(item);
                    }
                }
            }
            let restored = batch.items.len() - start;
            crate::query_stats::query_cache(|| {
                serde_json::json!({"source_contract_output":{"diagnostics":restored}}).to_string()
            });
            batch.items.extend(patch.items.into_iter().map(|c| c.item));
            let merged = &mut batch.items[start..];
            merged.sort_by_key(|d| {
                (
                    !d.purity_obligation,
                    d.production.callable,
                    d.production.ordinal,
                )
            });
            Stage::Contract.stamp(merged, None);
            for item in merged {
                item.production.early_only = true;
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct SourceWork {
    edges: usize,
    bodies: usize,
    regions: usize,
}

struct Refresh<'a> {
    db: &'a RetainedFrontend,
    unit: UnitId,
    candidate: &'a EffectQueries,
    change: Option<(UnitId, &'a source::Edit)>,
    batch: Option<&'a batch::Batch>,
    sites: Option<&'a SiteChanges>,
    failed: bool,
    work: SourceWork,
}

impl Refresh<'_> {
    fn solve(
        &mut self,
        functions: &[FunctionId],
        mut boundary: SourceSummaries,
    ) -> Result<(Program, Vec<Diagnostic>, SourceSummaries)> {
        let unit = self.unit;
        let mut group = self
            .db
            .group_program(unit, functions, self.change, self.batch, None)
            .context("missing source contract dependencies")?;
        if let Some(templates) = &self.db.sources[&unit].templates {
            for item in &mut group.items {
                if let Item::Function(f) = item
                    && specialized(FunctionId::free(&f.name))
                    && let Some(template) =
                        templates.source_template(&crate::semantic::ids::source_name(&f.name))
                {
                    f.type_params.clone_from(&template.type_params);
                }
            }
        }
        let mut checker = self.db.environments[&unit]
            .body_region(Rc::new(self.candidate.source_precheck()), unit);
        self.db.arrays.precheck(&mut checker);
        checker.template_precheck = true;
        for id in functions {
            boundary.remove(id);
        }
        checker.generics.source_boundary(boundary);
        checker.source_contract_region = true;
        self.work.bodies += group.items.len();
        self.work.regions += 1;
        self.db.arrays.anchor(&self.db.sources, &group);
        checker.check_function_region(&group)?;

        let summaries = checker.generics.take_source_summaries();
        Ok((group, checker.errors, summaries))
    }

    fn contributions(&self, patch: &mut Patch, group: &Program, errors: Vec<Diagnostic>) {
        let mut owners = Vec::new();
        if !self.failed {
            owners.extend(
                group
                    .items
                    .iter()
                    .map(|i| (instance_key(i).0, callable_span(i))),
            );
            owners.sort_unstable_by_key(|(_, span)| span.start);
        }
        let mut items = Vec::new();
        for mut item in errors {
            if item.production.stage != Stage::Contract
                || !item
                    .production
                    .callable
                    .is_some_and(|id| patch.roots.contains(&id))
            {
                continue;
            }
            let mut anchors = Vec::new();
            if !self.failed {
                for span in diagnostic_spans(&mut item) {
                    // An annotation can precede the function keyword.
                    // Bind that prefix to the following declaration.
                    let index = owners.partition_point(|(_, owner)| owner.end <= span.start);
                    anchors.push(owners.get(index).copied().filter(|(_, owner)| {
                        owner.file_id == span.file_id && span.end <= owner.end
                    }));
                }
            }
            items.push(Contribution { item, anchors });
        }

        patch.items = items;
    }

    fn update(&mut self, edited: &[FunctionId], patch: &mut Patch) -> Result<()> {
        let result = self.refresh(edited, patch);
        crate::query_stats::query_cache(|| {
            serde_json::json!({"source_contracts":{"edges":self.work.edges,"bodies":self.work.bodies}}).to_string()
        });
        result
    }

    fn refresh(&mut self, edited: &[FunctionId], patch: &mut Patch) -> Result<()> {
        if edited.is_empty() {
            return Ok(());
        }
        let unit = self.unit;
        let paths = self.db.obligations.contracts.get(&unit);
        let source = &self.db.sources[&unit];
        self.candidate.inherit_retained_unit(unit)?;

        // Unexpanded declarations can have no source equation. A changed
        // binding at an existing witness step also invalidates its path.
        // In either case solve those paths jointly, with the candidate syntax.
        let mut dirty = HashSet::new();
        // Closed aggregate effects cannot prove an unchanged relative obligation.
        let relative = paths.is_some_and(|p| {
            p.roots.iter().any(|&id| {
                source
                    .contracts(id)
                    .iter()
                    .any(|c| c.kind == EffectContractKind::NoIoExceptCallbacks)
            })
        });
        if let Some(paths) = paths
            && !relative
            && self.sites.is_some()
            && edited.iter().all(|id| {
                paths.summaries.contains_key(id)
                    && !(paths.labels.contains_key(id) && self.binding_changed(*id))
            })
            && self.propagate(paths, edited, patch, &mut dirty)?
        {
            if patch.roots.is_empty() {
                return Ok(());
            }
        } else {
            let (mut roots, selected) = paths
                .map(|index| index.uncertified_paths(edited.to_vec(), &mut self.work.edges))
                .unwrap_or_default();
            roots.extend(edited.iter().copied().filter(|&id| source.has_contract(id)));
            patch.roots = roots;
            dirty = selected;
            patch.summaries.clear();
        }
        dirty.extend(&patch.roots);
        let demands = patch
            .roots
            .iter()
            .flat_map(|&id| {
                source
                    .contracts(id)
                    .iter()
                    .map(move |contract| (id, contract.kind))
            })
            .collect();
        let mut boundary = SourceSummaries::new();
        let functions = self.candidate.source_contract_inputs(
            unit,
            demands,
            &mut self.work.edges,
            |id, kind| {
                if matches!(
                    kind,
                    EffectContractKind::NoIoExceptCallbacks
                        | EffectContractKind::Uses
                        | EffectContractKind::NoNamed
                ) || dirty.contains(&id)
                {
                    return false;
                }
                let Some(summary) = paths.and_then(|p| p.summaries.get(&id)) else {
                    return false;
                };
                // An opaque bound with no witness cannot add a step to a
                // runtime diagnostic. A changed purity path needs its cause.
                if (kind == EffectContractKind::Pure
                    && (summary.purity != Default::default() || summary.interactions.is_some()))
                    || summary.witnessed.intersects(kind.forbidden())
                {
                    return false;
                }
                boundary.insert(id, summary.clone());
                true
            },
        )?;
        if !functions.is_empty() {
            let (group, errors, summaries) = self.solve(&functions, boundary)?;
            self.contributions(patch, &group, errors);
            patch.summaries.extend(summaries);
        }
        Ok(())
    }

    fn binding_changed(&self, id: FunctionId) -> bool {
        matches!(
            self.sites.and_then(|sites| sites.get(&(self.unit, id))),
            Some(None)
        )
    }

    // A different input can displace the chosen cause even when the
    // aggregate purity bits do not change. Only a proven clean input
    // can be ignored. A removed target uses its prior source evidence.
    fn affects_purity(
        &self,
        id: FunctionId,
        paths: &ContractPaths,
        patch: &Patch,
        fresh: &SourceSummaries,
    ) -> bool {
        match self.sites.and_then(|sites| sites.get(&(self.unit, id))) {
            None => false,
            Some(None) => true,
            Some(Some(delta)) => delta.bindings.iter().any(|target| {
                fresh
                    .get(target)
                    .or_else(|| patch.summaries.get(target))
                    .or_else(|| paths.summaries.get(target))
                    .is_none_or(|s| s.purity != Default::default())
            }),
        }
    }

    // A terminal purity reader with no local seed needs the new
    // path and has no outgoing result to compare. Solve it once
    // with the other affected roots when rendering the diagnostics.
    fn terminal_purity_reader(&self, paths: &ContractPaths, id: FunctionId) -> bool {
        paths.readers.get(&id).is_some_and(HashSet::is_empty)
            && paths
                .summaries
                .get(&id)
                .is_some_and(|s| s.local_purity == Default::default())
            && self.db.sources[&self.unit]
                .contracts(id)
                .iter()
                .any(|c| c.kind == EffectContractKind::Pure)
    }

    // Use the solved candidate's callee-first order. Validate all direct
    // inputs of a recursive component together, never its own old outputs.
    // The general recovery path remains available for missing declarations.
    fn propagate(
        &mut self,
        paths: &ContractPaths,
        edited: &[FunctionId],
        patch: &mut Patch,
        dirty: &mut HashSet<FunctionId>,
    ) -> Result<bool> {
        let unit = self.unit;
        let mut queue = BTreeMap::<usize, HashSet<FunctionId>>::new();
        for &id in edited {
            let Some(rank) = self.candidate.component_rank(unit, id) else {
                return Ok(false);
            };
            queue.entry(rank).or_default().insert(id);
        }
        let mut purity_changed = HashSet::new();
        while let Some((rank, mut group)) = queue.pop_first() {
            PublicationReads::check()?;
            let mut expanded = HashSet::new();
            for &id in &group {
                if expanded.contains(&id) {
                    continue;
                }
                if let Some(members) = self.candidate.recursive_members(unit, id) {
                    expanded.extend(members);
                }
            }
            group.extend(expanded);
            let mut boundary = SourceSummaries::new();
            let functions = self.candidate.source_contract_inputs(
                unit,
                group.iter().map(|&id| (id, ())).collect(),
                &mut self.work.edges,
                |id, ()| {
                    if group.contains(&id) {
                        return false;
                    }
                    let Some(summary) = patch
                        .summaries
                        .get(&id)
                        .or_else(|| paths.summaries.get(&id))
                    else {
                        return false;
                    };
                    boundary.insert(id, summary.clone());
                    true
                },
            )?;
            if functions.is_empty() {
                return Ok(false);
            }
            let (_, _, fresh) = self.solve(&functions, boundary)?;
            let mut changed = Vec::new();
            let mut purity = false;
            for &id in &group {
                let Some((old, next)) = paths.summaries.get(&id).zip(fresh.get(&id)) else {
                    return Ok(false);
                };
                // A body-local seed precedes every inherited cause for
                // its bit. An unchanged local proof masks that input.
                purity |= (purity_changed.contains(&id) && next.local_purity != next.purity)
                    || old.purity != next.purity
                    || old.local_purity != next.local_purity
                    || (next.purity != Default::default()
                        && self.affects_purity(id, paths, patch, &fresh));
                if old != next {
                    changed.push(id);
                }
            }
            dirty.extend(&functions);
            patch.summaries.extend(fresh);
            for &id in &group {
                let next = &patch.summaries[&id];
                let old = &paths.summaries[&id];
                if self.db.sources[&unit].contracts(id).iter().any(|contract| {
                    if contract.kind == EffectContractKind::Pure {
                        return purity || old.interactions != next.interactions;
                    }
                    if matches!(
                        contract.kind,
                        EffectContractKind::Uses | EffectContractKind::NoNamed
                    ) {
                        return old.interactions != next.interactions;
                    }
                    let bits = contract.kind.forbidden();
                    old.contract.intersection(bits) != next.contract.intersection(bits)
                        || old.witnessed.intersects(bits)
                        || next.witnessed.intersects(bits)
                }) {
                    patch.roots.insert(id);
                }
            }
            if purity {
                changed = group.iter().copied().collect();
            }
            for id in changed {
                if let Some(readers) = paths.readers.get(&id) {
                    self.work.edges += readers.len();
                    for &reader in readers {
                        PublicationReads::check()?;
                        if group.contains(&reader) {
                            continue;
                        }
                        let Some(next) = self.candidate.component_rank(unit, reader) else {
                            return Ok(false);
                        };
                        if next <= rank {
                            return Ok(false);
                        }
                        if purity {
                            if self.terminal_purity_reader(paths, reader) {
                                patch.roots.insert(reader);
                                continue;
                            }
                            purity_changed.insert(reader);
                        }
                        queue.entry(next).or_default().insert(reader);
                    }
                }
            }
        }
        Ok(true)
    }
}
