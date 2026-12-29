//! Several ordinary replacements share the same candidate and ranked reader
//! queue. Keep syntax and proof inputs sparse until the entire revision passes.
use super::*;
use std::collections::HashSet;

type Key = (UnitId, FunctionId);
type Rank = (usize, usize, UnitId, FunctionId);

#[derive(Default)]
pub(super) struct Batch {
    pub(super) pending: std::collections::BTreeMap<Rank, source::Edit>,
    pub(super) ready: Vec<Replacement>,
    templates: Vec<(UnitId, source::Edit)>,
    pub(super) declarations: HashMap<Key, usize>,
    imports: HashMap<UnitId, Vec<(FunctionId, HashSet<String>)>>,
    programs: HashMap<Key, Rank>,
    pub(super) changes: fields::Changes,
    pub(super) failed_waits: Option<crate::semantic::permanent_wait::RetainedWaits>,
    joined: HashMap<Key, source::Edit>,
    extra: HashMap<Key, RegionBoundary>,
    prior_sites: Vec<Span>,
    pub(super) boundaries: HashMap<Key, (RegionBoundary, fields::Writes)>,
    // Callers gained by this revision, keyed by callee. The accepted reader
    // index does not contain them until the whole transaction is published.
    gained: HashMap<Key, Vec<Key>>,
    /// Unedited bodies that read array evidence this revision changed.
    pub(super) array_readers: Vec<Key>,
}
pub(super) struct Replacement {
    pub(super) unit: UnitId,
    pub(super) edit: source::Edit,
    pub(super) roots: Vec<FunctionId>,
    pub(super) effects: Rc<EffectQueries>,
    pub(super) anchor: Span,
    previous: Vec<Span>,
    targets: Vec<crate::compiler_db::effects::resident::RegionEdges>,
    bodies: Rc<BodyQueries>,
}
impl Batch {
    pub(super) fn declarations(
        failed_waits: Option<crate::semantic::permanent_wait::RetainedWaits>,
    ) -> Self {
        Self {
            failed_waits,
            ..Self::default()
        }
    }
    pub(super) fn template(
        &mut self,
        db: &mut RetainedFrontend,
        unit: UnitId,
        mut edit: source::Edit,
        checked: BodyDiagnostics,
    ) {
        db.diagnostics.push(checked);
        self.imports(
            unit,
            db.sources[&unit].source_id(&edit),
            edit.source_imports.take().unwrap_or_default(),
        );
        for item in &edit.program.items {
            self.declarations
                .insert((unit, instance_key(item).0), self.templates.len());
        }
        self.templates.push((unit, edit));
    }
    pub(super) fn finish_declarations(
        mut self,
        db: &mut RetainedFrontend,
        validate: &dyn Fn(&Frontend) -> Result<()>,
    ) -> Result<bool> {
        if db.frontend.db.source_imports_checked
            && db.diagnostics.iter().any(BodyDiagnostics::fails_precheck)
        {
            let failed = db.failed_sources();
            let effects = Rc::clone(&db.frontend.db.effects);
            let patches = db.contract_patches(
                &HashSet::new(),
                &effects,
                obligations::Revision::Declarations(&self),
                Some(&failed),
            )?;
            db.assemble_source_contracts(failed, patches)?;
        } else {
            db.publish_outputs()?;
        }
        if self.failed_waits.is_some() {
            db.diagnose_waits(self.failed_waits.as_ref())?;
        }
        let accepted = !db.diagnostics.iter().any(|d| has_errors(&d.items));
        if accepted {
            db.acceptance(None, validate)?;
        } else {
            db.rejected = Some(std::mem::take(&mut self.templates[0].1.source));
        }
        self.finish_imports(db, accepted);
        if accepted {
            self.accept(db);
        }
        Ok(accepted)
    }

    // Resolve all dirty suppliers and readers of a lexical value against
    // the same syntax. In particular a reader must never restore another
    // edited supplier's old lambda or overwrite a dirty reader's new body.
    fn join_inputs(&mut self, db: &RetainedFrontend) {
        let flow = db.frontend.db.effects.flow.borrow();
        // Solver contracts share the authoritative unit context, declaration
        // order and byte budget. Group their syntax using the same member
        // staging as lexical callbacks. Pure definitions remain independent.
        let proofs = db.frontend.db.effects.proofs.borrow();
        let mut groups = HashMap::<(UnitId, bool), Vec<Rank>>::new();
        for (&rank, edit) in &self.pending {
            let (_, _, unit, id) = rank;
            let verified = proofs.is_contract(unit, id);
            if verified
                || edit
                    .program
                    .items
                    .iter()
                    .any(|item| flow.has_owner((unit, instance_key(item).0)))
            {
                groups.entry((unit, verified)).or_default().push(rank);
            }
            debug_assert!(self.boundaries.contains_key(&(unit, id)));
        }
        for ((unit, verified), mut ranks) in groups {
            if ranks.len() < 2
                || !verified
                    && !ranks
                        .iter()
                        .any(|rank| !self.boundaries[&(unit, rank.3)].0.lexical.is_empty())
            {
                continue;
            }
            if verified {
                ranks
                    .sort_by_cached_key(|r| callable_span(&self.pending[r].program.items[0]).start);
            }
            let first = ranks[0];
            let mut group = self.pending.remove(&first).expect("first group member");
            for rank in ranks.into_iter().skip(1) {
                let mut edit = self.pending.remove(&rank).expect("group member");
                group.first_change = group.first_change.min(edit.first_change);
                for item in &edit.program.items {
                    self.programs.insert((unit, instance_key(item).0), first);
                }
                group
                    .program
                    .items
                    .extend(edit.program.items.iter().cloned());
                group
                    .program
                    .imports
                    .extend(edit.program.imports.iter().cloned());
                group
                    .program
                    .type_uses
                    .extend(edit.program.type_uses.iter().cloned());
                group
                    .program
                    .instantiation_types
                    .extend(edit.program.instantiation_types.iter().cloned());
                if let Some(early) = edit.early.take() {
                    group.early.get_or_insert_default().extend(early);
                }
                self.joined.insert((unit, rank.3), edit);
            }
            group.program.imports.sort_by_key(|i| i.span.start);
            group.program.imports.dedup_by_key(|i| i.span.start);
            self.pending.insert(first, group);
        }
    }

    pub(super) fn stage_members(
        &mut self,
        db: &mut RetainedFrontend,
        unit: UnitId,
        edit: &mut source::Edit,
        region: &mut BodyRegion,
    ) -> Result<()> {
        if self.joined.is_empty() {
            return Ok(());
        }
        let mut uses = region
            .checker
            .generics
            .source_uses
            .take()
            .unwrap_or_default();
        let index = &db.sources[&unit];
        let mut grouped = false;
        for item in edit.program.items.iter().skip(1) {
            let (id, body) = instance_key(item);
            let key = (unit, id);
            let Some(member) = self.joined.get_mut(&key) else {
                continue;
            };
            grouped = true;
            let source = index.source_id(member);
            let names = member
                .source_imports
                .take()
                .unwrap_or_else(|| uses.take_body(id));
            let (prior, writes) = self.boundaries.remove(&key).context("member boundary")?;
            let typed = region.bodies.read(body)?;
            let children = nested_bodies(&region.bodies, &typed)?;
            let next = RegionBoundary::new(&typed, &children, &member.program, Some(writes));
            if !next.retired(&prior).is_empty() {
                return Err(topology_change("combined lexical retirement"));
            }
            self.prior_sites.extend(prior.access_keys);
            self.extra.insert(key, next);
            self.imports(unit, source, names);
            db.diagnostics.push(BodyDiagnostics {
                span: index.span(id).context("member owner")?,
                additive: false,
                items: vec![],
            });
        }
        if grouped && !specialized(index.id(edit)) {
            edit.source_imports = Some(uses.take_body(index.id(edit)));
        }
        Ok(())
    }

    pub(super) fn extra_sites(&self) -> impl Iterator<Item = Span> + '_ {
        self.extra
            .values()
            .flat_map(|b| b.access_keys.iter().copied())
    }

    pub(super) fn contains(&self, u: UnitId, id: FunctionId) -> bool {
        self.programs.contains_key(&(u, id))
    }

    pub(super) fn program(&self, unit: UnitId, id: FunctionId) -> Option<&Program> {
        if let Some(&i) = self.declarations.get(&(unit, id)) {
            return Some(&self.templates[i].1.program);
        }
        let rank = self.programs.get(&(unit, id))?;
        self.pending
            .get(rank)
            .map(|edit| &edit.program)
            .or_else(|| {
                self.ready
                    .binary_search_by_key(rank, |r| self.programs[&(r.unit, r.roots[0])])
                    .ok()
                    .map(|i| &self.ready[i].edit.program)
            })
    }
    pub(super) fn imports(&mut self, unit: UnitId, id: FunctionId, names: HashSet<String>) {
        self.imports.entry(unit).or_default().push((id, names));
    }
    pub(super) fn finish_imports(&mut self, db: &mut RetainedFrontend, accepted: bool) {
        db.finish_imports(self.imports.drain(), accepted);
    }
    pub(super) fn gain_readers(
        &mut self,
        db: &RetainedFrontend,
        unit: UnitId,
        targets: &[crate::compiler_db::effects::resident::RegionEdges],
    ) {
        for (owner, edges) in targets {
            let reader = (unit, *owner);
            let old = db
                .callees
                .get(&reader)
                .map(Vec::as_slice)
                .unwrap_or_default();
            for &callee in edges {
                if self.programs.contains_key(&callee) && old.binary_search(&callee).is_err() {
                    self.gained.entry(callee).or_default().push(reader);
                }
            }
        }
    }

    pub(super) fn gained_readers(&self, callee: Key) -> &[Key] {
        self.gained
            .get(&callee)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    // The queue ranks come from the accepted graph. A new edge to another
    // dirty owner can therefore have been checked before its new callee.
    // Reconstruct joint obligations against the solved candidate in that unit.
    pub(super) fn joint_obligations(
        &self,
        db: &RetainedFrontend,
        proof: &EditProof<'_>,
        completed: &HashSet<Key>,
    ) -> HashSet<UnitId> {
        let mut units = HashSet::new();
        for (u, targets) in std::iter::once((proof.unit, proof.targets))
            .chain(self.ready.iter().map(|r| (r.unit, r.targets.as_slice())))
        {
            for (owner, edges) in targets {
                let old = db
                    .callees
                    .get(&(u, *owner))
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                if old != edges
                    && edges.iter().any(|key| {
                        key.0 == u
                            && (self.programs.contains_key(key) || completed.contains(key))
                            && old.binary_search(key).is_err()
                    })
                {
                    units.insert(u);
                    break;
                }
            }
        }
        units
    }

    // One caller can surrender the last use of an instance while another
    // acquires it. Test reachability only after all replacements are known.
    // Expansion already rejected new declarations before the reader solve.
    pub(super) fn validate_membership(
        &self,
        db: &RetainedFrontend,
        unit: UnitId,
        first: &[crate::compiler_db::effects::resident::RegionEdges],
    ) -> Result<()> {
        let mut replaced = HashMap::new();
        let mut live = HashSet::new();
        for (u, targets) in std::iter::once((unit, first))
            .chain(self.ready.iter().map(|r| (r.unit, r.targets.as_slice())))
        {
            if db.sources[&u].templates.is_none() {
                continue;
            }
            for (owner, edges) in targets {
                let key = (u, *owner);
                if db.callees.get(&key).map(Vec::as_slice).unwrap_or_default() != edges {
                    replaced.insert(key, edges.as_slice());
                    if !specialized(*owner) {
                        live.extend(edges.iter().copied());
                    }
                }
            }
        }
        if !replaced.is_empty() && !db.abandoned_instances(&replaced, &live)?.is_empty() {
            return Err(topology_change("combined specialization retirement"));
        }
        Ok(())
    }

    pub(super) fn accept(self, db: &mut RetainedFrontend) {
        for site in self.prior_sites {
            db.sharing_sites.remove(&site);
        }
        for (key, boundary) in self.extra {
            let member = &self.joined[&key];
            let anchor = callable_span(&member.program.items[0]);
            for &site in &boundary.access_keys {
                db.sharing_sites.insert(site, (key.1, anchor, site));
            }
            db.boundaries.insert(key, boundary);
        }
        for ((unit, _), edit) in self.joined {
            db.accept_edit(unit, edit);
        }
        for (unit, edit) in self.templates {
            db.accept_edit(unit, edit);
        }
        for r in self.ready {
            let unit = r.unit;
            for item in &r.edit.program.items {
                db.frontend
                    .db
                    .bodies
                    .publish_tree(instance_key(item).1, r.bodies.index());
            }
            for site in r.previous {
                db.sharing_sites.remove(&site);
            }
            let id = r.roots[0];
            for &site in &db.boundaries[&(unit, id)].access_keys {
                db.sharing_sites.insert(site, (id, r.anchor, site));
            }
            for (owner, edges) in r.targets {
                db.replace_targets((unit, owner), edges);
            }
            db.accept_edit(unit, r.edit);
        }
    }
}

impl RetainedFrontend {
    // The caller owns each new source string exactly once, including on
    // rejection. No body or projection is exposed during queue processing.
    pub(super) fn prepare_batch(
        &mut self,
        edits: Vec<(UnitId, source::Edit)>,
        validate: &dyn Fn(&Frontend) -> Result<()>,
        work: &mut RegionWork,
    ) -> Result<bool> {
        let mut batch = Box::<Batch>::default();
        for (u, mut edit) in edits {
            let index = &self.sources[&u];
            let id = index.id(&edit);
            if let Some(checked) = self.expand_instances(u, &mut edit, &mut batch.failed_waits)? {
                work.regions += 1;
                work.bodies += edit.program.items.len();
                batch.template(self, u, edit, checked);
                continue;
            }
            if !edit.added.is_empty() || !edit.receivers.is_empty() || !edit.foreign.is_empty() {
                return Err(topology_change("combined specialization activation"));
            }
            let records = self.record_writes(u, id, &edit.program, &mut batch.changes)?;
            batch.boundaries.insert((u, id), records);
            let rank = (
                self.unit_order[&u],
                self.frontend
                    .db
                    .effects
                    .component_rank(u, id)
                    .context("missing edited component")?,
                u,
                id,
            );
            for item in &edit.program.items {
                batch.programs.insert((u, instance_key(item).0), rank);
            }
            batch.pending.insert(rank, edit);
        }
        batch.array_readers = self.stage_arrays(
            batch
                .pending
                .iter()
                .map(|(&(_, _, unit, _), edit)| (unit, edit)),
        )?;
        batch.join_inputs(self);
        if let Some(((_, _, unit, _), edit)) = batch.pending.pop_first() {
            return self.apply_candidate(unit, edit, None, validate, work, Some(batch));
        }
        if !batch.array_readers.is_empty() {
            return Err(topology_change(
                "array method readers have no concrete edited body",
            ));
        }
        batch.finish_declarations(self, validate)
    }

    pub(super) fn batch_region(
        &mut self,
        unit: UnitId,
        id: FunctionId,
        mut edit: source::Edit,
        candidate: &Rc<EffectQueries>,
        proof: &mut EditProof<'_>,
    ) -> Result<(BodyRegion, RegionBoundary)> {
        let providers = ProviderPatch {
            effects: Rc::clone(candidate),
            signatures: self.imported.clone(),
            definitions: Vec::new(),
            diagnostics: Vec::new(),
            additions: Vec::new(),
            retired: HashMap::new(),
        };
        let EditedRegion {
            mut region,
            roots,
            targets,
            consumers,
            initializers,
        } = self.evaluate_edit(unit, &mut edit, &providers, None, &proof.fields.readers)?;
        proof
            .demands
            .stage(self, unit, &roots, region.effects.take_demands([unit])?);
        if !initializers.is_empty() {
            return Err(topology_change("combined callable flow"));
        }
        let batch = proof.batch.as_mut().context("missing combined revision")?;
        let (previous, writes) = batch
            .boundaries
            .remove(&(unit, id))
            .context("missing combined boundary")?;
        let boundary = region.boundary(Some(writes))?;
        if !boundary.retired(&previous).is_empty() {
            return Err(topology_change("combined lexical retirement"));
        }
        batch.stage_members(self, unit, &mut edit, &mut region)?;
        let index = &self.sources[&unit];
        let span = index.span(id).context("missing owner")?;
        batch.imports(
            unit,
            index.source_id(&edit),
            edit.source_imports
                .take()
                .unwrap_or_else(|| region.checker.take_region_imports()),
        );
        proof.changed_waits |= region.update_waits(unit, &mut proof.waits, &[])?;
        proof.fields.observe(unit, &roots, &region.effects)?;
        proof.sites.extend_from_slice(&boundary.access_keys);
        batch.gain_readers(self, unit, &targets);
        batch.ready.push(Replacement {
            unit,
            edit,
            roots,
            effects: region.effects.clone(),
            anchor: region.origin(),
            targets,
            previous: previous.access_keys,
            bodies: region.bodies.clone(),
        });
        self.collect_diagnostics(unit, span, &mut region, &consumers);
        Ok((region, boundary))
    }
}
