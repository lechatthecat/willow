//! Source application, candidate evaluation and dependent updates for the retained frontend.

use super::*;

type ReaderRegion = (UnitId, FunctionId, BodyRegion, Option<RegionBoundary>);

impl RetainedFrontend {
    pub(super) fn apply_source(
        &mut self,
        unit: UnitId,
        source: String,
        import: Option<transfer::Body>,
        validate: &dyn Fn(&Frontend) -> Result<()>,
    ) -> Result<bool> {
        self.apply_sources(&mut [(unit, source)], import, validate)
    }
    pub(super) fn apply_sources(
        &mut self,
        sources: &mut [(UnitId, String)],
        import: Option<transfer::Body>,
        validate: &dyn Fn(&Frontend) -> Result<()>,
    ) -> Result<bool> {
        let scope = crate::semantic::verification::service::Scope::current();
        if let Some(scope) = &scope {
            scope.stage_outputs(&self.outputs);
        }
        let mut result = self.apply_sources_inner(sources, import, validate);
        if self.rejected.is_some()
            && let Err(error) = self
                .arrays_settled()
                .and_then(|()| validate(&self.frontend))
        {
            result = Err(error);
        }
        let (bodies, regions) = self.attempted.get();
        self.work.bodies = self.work.bodies.max(bodies);
        crate::query_stats::query_cache(|| {
            serde_json::json!({"candidate_attempts":{"regions":regions,"typed_bodies":bodies}})
                .to_string()
        });
        if result
            .as_ref()
            .is_err_and(|e| e.is::<check::ResumeProofs>())
        {
            self.restore_arrays();
            return result;
        }
        let outcome = self
            .eligibility
            .borrow()
            .outcome(result, self.rejected.is_some());
        if matches!(outcome, eligibility::Outcome::Accepted(_)) {
            self.accept_arrays();
        } else {
            self.restore_arrays();
        }
        match outcome {
            eligibility::Outcome::Accepted(evidence) => {
                self.obligations.finish_edges(&self.callees, |unit, id| {
                    self.frontend.db.effects.recursive_members(unit, id)
                });
                evidence.published();
                if let Some(s) = scope {
                    self.outputs = s.outputs();
                }
                self.pending.clear();
                self.retry_wait = false;
                self.revision += 1;
                Ok(true)
            }
            eligibility::Outcome::Rejected => Ok(false),
            eligibility::Outcome::Recompute { reason, scope } => {
                self.rejected = None;
                self.diagnostics.clear();
                self.proof_errors.clear();
                self.projections.clear();
                crate::query_stats::query_cache(|| {
                    serde_json::json!({"resident_recompute":{"reason":reason,"scope":scope,"attempted":self.work}}).to_string()
                });
                Ok(false)
            }
        }
    }
    pub(super) fn apply_sources_inner(
        &mut self,
        sources: &mut [(UnitId, String)],
        import: Option<transfer::Body>,
        validate: &dyn Fn(&Frontend) -> Result<()>,
    ) -> Result<bool> {
        self.begin_edit();
        let sources_len = sources.len();
        let mut owners = Vec::new();
        for (u, text) in sources.iter_mut() {
            let indexed = self.sources.get(u).context("retained source")?;
            let required = self.required_owners().get(u).map_or(&[][..], Vec::as_slice);
            if required.is_empty() && *text == indexed.source {
                continue;
            }
            let Some(mut edits) = indexed.edits_including(std::mem::take(text), required) else {
                return Err(eligibility::unavailable(
                    "source declaration structure changed",
                ));
            };
            if import.is_some() {
                crate::compiler_db::captured::PublicationReads::check()?;
                // Preparation selects an interval without parsing it. Only
                // the normal parser can establish generic expansion here.
                anyhow::ensure!(
                    matches!(edits.as_slice(), [edit] if !edit.lowered),
                    "producer transfer requires one unexpanded function"
                );
            }
            if sources_len == 1 && edits.len() == 1 {
                owners.push((*u, edits.pop().expect("one edit")));
            } else {
                self.shifts.insert(*u, &edits);
                *text = std::mem::take(&mut edits[0].source);
                owners.extend(edits.into_iter().map(|edit| (*u, edit)));
            }
        }
        if owners.is_empty() {
            self.eligibility.borrow_mut().unchanged();
            self.publish_outputs()?;
            if self
                .diagnostics
                .iter()
                .any(|batch| has_errors(&batch.items))
            {
                self.rejected = Some(std::mem::take(&mut sources[0].1));
                return Ok(false);
            }
            self.acceptance(None, validate)?;
            return Ok(true);
        }
        // A source span has one indirect-call resolution. Keep the
        // accepted last producer last when retyping its concrete peers.
        // A simultaneous demand change is validated against this order
        // after all callers have contributed to the candidate.
        let selected = self
            .demands
            .selected(owners.iter().filter_map(|(unit, edit)| {
                let items = &edit.program.items;
                (items.len() > 1
                    && items.iter().any(|item| {
                        self.frontend
                            .db
                            .effects
                            .flow
                            .borrow()
                            .has_owner((*unit, instance_key(item).0))
                    }))
                .then(|| (*unit, instance_key(&items[0]).0))
            }));
        if !selected.is_empty() {
            for (unit, edit) in &mut owners {
                let items = &mut edit.program.items;
                if items.len() > 1
                    && let Some(last) =
                        selected.get(&(*unit, templates::source_id(instance_key(&items[0]).0)))
                    && let Some(i) = items.iter().position(|item| instance_key(item).0 == *last)
                {
                    items[i..].rotate_left(1);
                }
            }
        }
        // Include attempted provider work on every exit, including a
        // rejected certificate or a failure before the reader queue runs.
        self.stage_source_arrays(&owners)?;
        let abstract_patches = self.stage_abstract_contracts(&mut owners)?;
        let mut providers = RegionWork::default();
        let result = if owners.len() == 1 && sources_len == 1 {
            let (u, edit) = owners.pop().expect("one owner");
            self.apply_candidate(u, edit, import, validate, &mut providers, None)
        } else {
            if import.is_some() {
                return Err(eligibility::unavailable(
                    "producer transfer covers multiple owners",
                ));
            }
            let outcome = self.prepare_batch(owners, validate, &mut providers);
            if matches!(outcome, Ok(true)) {
                for (unit, text) in sources.iter_mut() {
                    if !text.is_empty() {
                        self.sources.get_mut(unit).expect("indexed source").source =
                            std::mem::take(text);
                    }
                }
            } else if matches!(outcome, Ok(false)) && self.rejected.is_some() {
                self.rejected = Some(std::mem::take(&mut sources[0].1));
            }
            outcome
        };
        for (unit, patch) in abstract_patches {
            self.work.bodies += patch.bodies;
            self.work.regions += patch.regions;
            if matches!(result, Ok(true)) {
                self.sources
                    .get_mut(&unit)
                    .expect("source unit")
                    .templates
                    .as_mut()
                    .and_then(|scope| scope.evidence.as_mut())
                    .expect("template records")
                    .install(patch);
            }
        }
        self.work.bodies += providers.bodies;
        self.work.regions += providers.regions;
        let (bodies, regions) = self.attempted.get();
        self.work.bodies = self.work.bodies.max(bodies);
        if !matches!(result, Ok(true)) {
            self.work.regions = self.work.regions.max(regions);
        }
        self.work.compared += providers.compared;
        self.work.recomputed += providers.recomputed;
        result
    }

    pub(super) fn diagnose_waits(
        &mut self,
        waits: Option<&crate::semantic::permanent_wait::RetainedWaits>,
    ) -> Result<()> {
        // A source precheck defers task/effect reports until expansion.
        // If the wait itself aborts expansion, those later diagnostics are
        // never emitted. Otherwise the complete entry checker decides.
        let entry = || {
            self.diagnostics
                .iter()
                .filter(|batch| batch.span.file_id == UnitId::ENTRY.file_id())
                .flat_map(|batch| &batch.items)
        };
        let precheck = Stage::defer_effects(
            self.frontend.db.source_imports_checked,
            entry().any(Stage::aborts_template),
        );
        if !Stage::permits_wait(entry().filter(|d| !precheck || !d.production.stage.deferred())) {
            return Ok(());
        }
        if let Some(witness) =
            waits
                .context("missing permanent wait input")?
                .diagnostic(|owner| {
                    let mut span = self.sources[&UnitId::ENTRY].span(owner)?;
                    if self.shifts.is_empty() {
                        self.shift?.relocate(&mut span);
                    } else {
                        self.shifts.relocate(&mut span);
                    }
                    Some(span)
                })?
        {
            if precheck {
                for producer in &mut self.diagnostics {
                    if producer.span.file_id == UnitId::ENTRY.file_id() {
                        producer.items.retain(|d| !d.production.stage.deferred());
                    }
                }
            }
            let batch = self
                .diagnostics
                .iter_mut()
                .find(|d| d.span.file_id == UnitId::ENTRY.file_id())
                .expect("changed entry waits");
            Stage::PermanentWait.append(&mut batch.items, vec![witness]);
        }
        Ok(())
    }

    pub(super) fn record_writes(
        &self,
        unit: UnitId,
        id: FunctionId,
        program: &Program,
        changes: &mut fields::Changes,
    ) -> Result<(RegionBoundary, fields::Writes)> {
        let previous = self.prior_boundary(unit, id)?;
        let next = RegionBoundary::writes(program);
        changes.record(
            &self.fields.resolution,
            self.frontend.db.dependencies(),
            &previous.fields,
            &next,
        );
        Ok((previous.into_owned(), next))
    }

    pub(super) fn apply_candidate(
        &mut self,
        unit: UnitId,
        mut edit: source::Edit,
        import: Option<transfer::Body>,
        validate: &dyn Fn(&Frontend) -> Result<()>,
        provider_work: &mut RegionWork,
        mut batch: Option<Box<batch::Batch>>,
    ) -> Result<bool> {
        let indexed = self.sources.get(&unit).context("retained source")?;
        self.shift = Some(edit.shift);
        let id = indexed.id(&edit);
        let source_id = indexed.source_id(&edit);
        let mut failed_waits = batch.as_mut().and_then(|b| b.failed_waits.take());
        if batch.is_none()
            && let Some(checked) = self.expand_instances(unit, &mut edit, &mut failed_waits)?
        {
            self.work.regions = 1;
            self.work.bodies = edit.program.items.len();
            let mut declarations = batch::Batch::declarations(failed_waits);
            declarations.template(self, unit, edit, checked);
            return declarations.finish_declarations(self, validate);
        }
        let array_readers = match &mut batch {
            Some(batch) => std::mem::take(&mut batch.array_readers),
            None => self.stage_arrays([(unit, &edit)].into_iter())?,
        };
        let (previous, writes, changes) = if let Some(batch) = &mut batch {
            let (previous, writes) = batch
                .boundaries
                .remove(&(unit, id))
                .context("first combined boundary")?;
            (previous, writes, std::mem::take(&mut batch.changes))
        } else {
            let mut changes = fields::Changes::default();
            let (previous, writes) = self.record_writes(unit, id, &edit.program, &mut changes)?;
            (previous, writes, changes)
        };
        let Some(mut field_patch) = self.fields.stage(&self.frontend.db.effects, changes) else {
            return Ok(false);
        };
        field_patch.readers.extend(array_readers);
        let mut providers = self.stage_providers(
            std::mem::take(&mut edit.foreign),
            &mut field_patch,
            provider_work,
        )?;
        let imported = import
            .map(|body| body.bind(&mut edit.program))
            .transpose()?;
        let EditedRegion {
            mut region,
            roots,
            targets,
            consumers,
            initializers,
        } = self.evaluate_edit(
            unit,
            &mut edit,
            &providers,
            imported.as_ref().map(|t| &t.0),
            &field_patch.readers,
        )?;
        self.work.bodies = region.body_checks;
        self.work.regions = 1;
        let span = indexed.span(id).context("diagnostic owner")?;
        let peers = self.instance_records(unit, &region)?;
        let tree = Rc::clone(&region.bodies);
        let trees: Vec<_> = region
            .program
            .items
            .iter()
            .map(|item| instance_key(item).1)
            .collect();
        let mut demands = templates::DemandPatch::default();
        demands.stage(self, unit, &roots, region.effects.take_demands([unit])?);
        if batch.is_none() {
            demands.validate(self)?;
        }
        if let Some(batch) = &mut batch {
            batch.stage_members(self, unit, &mut edit, &mut region)?;
        }
        self.collect_diagnostics(unit, span, &mut region, &consumers);
        self.diagnostics.append(&mut providers.diagnostics);
        self.validate_marker_contracts(unit, edit.shift, &field_patch)?;
        let boundary = region.boundary(Some(writes))?;

        let mut retired = boundary.retired(&previous);
        if batch.is_none() {
            self.retire_instances(
                unit,
                &mut edit,
                &targets,
                &mut retired,
                &mut providers,
                provider_work,
            )?;
        }
        if batch.is_some()
            && (!initializers.is_empty() || !retired.is_empty() || !providers.retired.is_empty())
        {
            return Err(topology_change(
                "combined flow or specialization retirement",
            ));
        }
        let definitions = region.definitions(&edit)?;
        let prior_sites = previous.access_keys.clone();
        let anchor = region.origin();
        let sites: Vec<_> = boundary
            .access_keys
            .iter()
            .map(|&location| (location, (id, anchor, location)))
            .collect();
        providers.effects.inherit_retained_unit(unit)?;
        let delta =
            region.stage_effects(&providers.effects, unit, &roots, &retired, initializers)?;
        field_patch.observe(unit, &roots, &region.effects)?;
        let mut proof = EditProof {
            unit,
            roots: &roots,
            targets: &targets,
            retired: &retired,
            providers: &providers,
            summary: delta.result.clone(),
            effects: region.effects.clone(),
            anchor,
            shift: edit.shift,
            sites: boundary.access_keys.clone(),
            accesses: Vec::new(),
            fields: field_patch,
            changed_sites: Default::default(),
            changed_waits: self.retry_wait || failed_waits.is_some(),
            waits: failed_waits.or_else(|| self.waits.clone()),
            batch: batch.take(),
            demands,
        };
        let mut imports = edit
            .source_imports
            .take()
            .unwrap_or_else(|| region.checker.take_region_imports());
        proof.changed_waits |= region.update_waits(unit, &mut proof.waits, &retired)?;
        if let Some((_, seed, summary)) = imported {
            Self::install_producer_evidence(unit, id, &region, &delta, &seed, &summary)?;
        }
        if let Some(batch) = proof.batch.as_mut() {
            batch.imports(unit, source_id, std::mem::take(&mut imports));
        }
        // Every concrete edit enters the same dependency solver. An empty
        // outgoing delta stops at its root, including for transferred bodies.
        let accepted = self.update_dependents(
            id,
            edit,
            region,
            (Some(boundary), delta),
            &mut proof,
            validate,
        )?;
        if let Some(mut batch) = proof.batch.take() {
            if accepted || self.rejected.is_some() {
                batch.finish_imports(self, accepted);
            }
            if accepted {
                batch.accept(self);
            }
        } else if accepted || self.rejected.is_some() {
            self.finish_imports([(unit, [(source_id, imports)])], accepted);
        }
        if !accepted {
            return Ok(false);
        }
        self.waits = proof.waits;
        proof.fields.accept(&mut self.fields);
        proof.demands.accept(self);
        self.commit_providers(providers);

        for root in trees {
            self.frontend.db.bodies.publish_tree(root, tree.index());
        }
        self.changed_bodies.extend(peers);
        self.commit_inventory(unit, definitions, retired);
        self.fields.collect(&self.frontend.db.effects.fields);
        for site in prior_sites {
            self.sharing_sites.remove(&site);
        }
        self.sharing_sites.extend(sites);

        for (owner, edges) in targets {
            self.replace_targets((unit, owner), edges);
        }
        Ok(true)
    }

    pub(super) fn accept_edit(&mut self, unit: UnitId, edit: source::Edit) {
        self.sources
            .get_mut(&unit)
            .expect("indexed source")
            .accept(edit);
    }

    pub(super) fn replace_targets(
        &mut self,
        key: (UnitId, FunctionId),
        targets: Vec<(UnitId, FunctionId)>,
    ) {
        if self
            .callees
            .get(&key)
            .map(Vec::as_slice)
            .unwrap_or_default()
            == targets
        {
            return;
        }
        let previous = self.callees.remove(&key).unwrap_or_default();
        for &old in &previous {
            if let Some(n) = self.caller_counts.get_mut(&old) {
                *n -= 1;
                if *n == 0 {
                    self.caller_counts.remove(&old);
                }
            }
            if let Some(readers) = self.callers.get_mut(&old) {
                readers.remove(&key);
                if readers.is_empty() {
                    self.callers.remove(&old);
                }
            }
        }
        Self::register_targets(&mut self.callers, &mut self.caller_counts, key, &targets);
        if !targets.is_empty() {
            self.callees.insert(key, targets);
        }
        self.obligations.replace_edges(
            key,
            self.sources[&key.0].has_contract(key.1),
            &previous,
            &self.callees,
        );
    }

    #[cfg(test)]
    pub(crate) fn evaluate(&self, unit: UnitId, program: Program) -> Result<BodyRegion> {
        self.evaluate_with(unit, program, &self.frontend.db.effects, None)
    }

    pub(super) fn retained_body(
        &self,
        unit: UnitId,
        id: FunctionId,
    ) -> Result<Option<RetainedBody>> {
        if let Some(record) = self.changed_bodies.get(&(unit, id)) {
            let raw = record.decode()?;
            crate::query_stats::query_cache(|| {
                serde_json::json!({"resident_restore":{"records":1,"decoded_bytes":raw.len()}})
                    .to_string()
            });
            return Ok(Some(serde_json::from_slice(&raw)?));
        }
        let Some(index) = self.sources.get(&unit) else {
            return Ok(None);
        };
        let Some(program) = index.retained_shell(id) else {
            return Ok(None);
        };
        let artifacts = self
            .frontend
            .module_graph
            .artifacts
            .as_ref()
            .context("retained source artifacts")?;
        let program = artifacts.hydrate(&program, unit.file_id())?;
        let queries = &self.frontend.db.typed_bodies;
        let typed = queries.read(callable_block(&program).id)?;
        let children = nested_bodies(queries, &typed)?;
        crate::query_stats::query_cache(|| {
            serde_json::json!({"resident_restore":{"records":2+children.len(),"source":"pack"}})
                .to_string()
        });
        Ok(Some(RetainedBody {
            program: program.into_inner(),
            typed,
            children,
        }))
    }

    pub(super) fn group_program(
        &self,
        unit: UnitId,
        functions: &[FunctionId],
        change: Option<(UnitId, &source::Edit)>,
        batch: Option<&batch::Batch>,
        witnesses: Option<&crate::semantic::verification::modular::World>,
    ) -> Option<Program> {
        let mut group = Program {
            interaction_syntax: false,
            items: vec![],
            imports: vec![],
            module: None,
            type_uses: vec![],
            instantiation_types: vec![],
        };
        // Newly specialized peers exist only in the edited program.
        // Include their bindings and bodies exactly once, even if more
        // than one member lies on a contract witness path.
        let staged: std::collections::HashSet<_> = change
            .into_iter()
            .flat_map(|(_, edit)| &edit.program.items)
            .map(|i| instance_key(i).0)
            .collect();
        let mut included = false;
        let mut append = |id, group: &mut Program| -> Option<()> {
            let program = if let Some((edited, edit)) = change
                && unit == edited
                && staged.contains(&id)
            {
                if std::mem::replace(&mut included, true) {
                    return Some(());
                }
                edit.program.clone()
            } else if let Some(other) = batch.and_then(|b| b.program(unit, id)) {
                Program::single_item(
                    other
                        .items
                        .iter()
                        .find(|i| instance_key(i).0 == id)?
                        .clone(),
                )
            } else if let Some(program) = self.sources[&unit].forwarder(id) {
                let current = self
                    .forwarder_source(unit, id, &self.frontend.db.effects)
                    .ok()?;
                source::move_owner(&program, callable_span(&program.items[0]), current)?
            } else {
                let source = &self.sources[&unit];
                let program = self.retained_body(unit, id).ok()??.program;
                let old = callable_span(&program.items[0]);
                let mut current = source.span(id)?;
                if !self.shifts.is_empty() {
                    self.shifts.relocate(&mut current);
                } else if let Some(shift) = self.shift
                    && shift.file == current.file_id
                {
                    shift.relocate(&mut current);
                }
                source::move_owner(&program, old, current)?
            };
            group.items.extend(program.items);
            group.imports.extend(program.imports);
            group.type_uses.extend(program.type_uses);
            group
                .instantiation_types
                .extend(program.instantiation_types);
            Some(())
        };
        for &id in functions {
            append(id, &mut group)?;
        }
        if let Some(world) = witnesses {
            let mut pending = Vec::new();
            for item in &group.items {
                if let Item::Function(f) = item
                    && world.has_obligation((unit, FunctionId::free(&f.name)))
                {
                    world.witness_inputs(unit, f, |dependency| pending.push(dependency));
                }
            }
            // A diagnostic helper may already be loaded as an effect reader.
            // Visit its proof inputs once even then. Build this index only on
            // demand, never on a successful component solve.
            if !pending.is_empty() {
                let mut loaded: HashMap<_, _> = group
                    .items
                    .iter()
                    .enumerate()
                    .map(|(i, item)| (instance_key(item).0, i))
                    .collect();
                let mut seen = std::collections::HashSet::new();
                while let Some(id) = pending.pop() {
                    if !seen.insert(id) {
                        continue;
                    }
                    if !loaded.contains_key(&id) {
                        if self.sources[&unit].body_identity(id).is_none()
                            && self.frontend.db.effects.evidence_body(unit, id).is_none()
                        {
                            continue;
                        }
                        let start = group.items.len();
                        append(id, &mut group)?;
                        loaded.extend(
                            group
                                .items
                                .iter()
                                .enumerate()
                                .skip(start)
                                .map(|(i, item)| (instance_key(item).0, i)),
                        );
                    }
                    let Item::Function(f) = &group.items[*loaded.get(&id)?] else {
                        return None;
                    };
                    world.witness_inputs(unit, f, |dependency| pending.push(dependency));
                }
            }
        }
        group.items.sort_by_key(|item| callable_span(item).start);
        group.imports.sort_by_key(|i| i.span.start);
        group.imports.dedup_by_key(|i| i.span.start);
        Some(group)
    }

    // A one-body solver sees its callees as external leaves. On rejection,
    // reconstruct the affected slice once per failing unit so contract paths
    // include intermediate calls, root tokens and authoritative ordering.
    pub(super) fn witness_diagnostics(
        &mut self,
        failed: &HashMap<UnitId, usize>,
        budgets: HashMap<UnitId, Vec<FunctionId>>,
        completed: &std::collections::HashSet<(UnitId, FunctionId)>,
        candidate: &Rc<EffectQueries>,
        proof: &EditProof<'_>,
        edit: &source::Edit,
    ) -> Result<()> {
        let edited = proof.unit;
        let mut units = HashMap::new();
        for (index, batch) in self.diagnostics.iter().enumerate() {
            let unit = crate::module::ModuleId(batch.span.file_id.0);
            let entry = units
                .entry(unit)
                .or_insert_with(|| (Vec::new(), Vec::new(), false));
            // Only concrete contracts of failed units are superseded by
            // source reports. Joint waits and loans still need their paths.
            entry.2 |= !batch.additive
                && batch.items.iter().any(|d| {
                    d.needs_path(false)
                        && (d.production.stage != Stage::Contract || !failed.contains_key(&unit))
                });
            entry.1.push(index);
        }
        let joint = proof
            .batch
            .as_ref()
            .map(|b| b.joint_obligations(self, proof, completed))
            .unwrap_or_default();
        let has_budgets = !budgets.is_empty();
        for (unit, owners) in budgets {
            let entry = units
                .get_mut(&unit)
                .context("missing proof budget producer")?;
            entry.0 = owners;
            entry.2 = true;
        }
        units.retain(|u, (_, _, needed)| *needed || joint.contains(u));
        if units.is_empty() {
            return Ok(());
        }
        for &(unit, id) in completed {
            PublicationReads::check()?;
            if let Some((functions, _, _)) = units.get_mut(&unit) {
                functions.push(id);
            }
        }
        let mut units: Vec<_> = units.into_iter().collect();
        units.sort_by_key(|(u, _)| self.unit_order[u]);
        for (unit, (mut functions, batches, _)) in units {
            PublicationReads::check()?;
            let narrow = !has_budgets && !joint.contains(&unit);
            let mut loans_only = narrow;
            if narrow {
                let mut needed = Vec::new();
                let mut complete = true;
                for &i in &batches {
                    let batch = &self.diagnostics[i];
                    for item in &batch.items {
                        if item.needs_path(false) {
                            loans_only &= matches!(
                                item.production.origin,
                                crate::diagnostics::checking::Origin::TaskLoan(_)
                            );
                            let owner = item
                                .production
                                .callable
                                .or_else(|| self.sources[&unit].declaration_at(batch.span));
                            complete &= owner.is_some() && item.production.verification.is_none();
                            needed.extend(owner);
                        }
                    }
                }
                if complete && functions.len() > 1 {
                    candidate.restrict_witness_group(unit, &mut functions, needed);
                }
            }
            // The queue tracks a grouped region by its first owner. A
            // replacement diagnostic stream must cover the entire group,
            // including failures of callers of a rejected proof.
            if !loans_only && let Some(owners) = self.verification_owners.get(&unit) {
                functions.extend(owners);
            }
            candidate.extend_loan_paths(
                unit,
                &mut functions,
                batches.iter().flat_map(|&i| &self.diagnostics[i].items),
            );
            functions.sort_unstable();
            functions.dedup();
            if !loans_only {
                candidate.extend_witness_paths(unit, &mut functions);
            }
            // Lexical bodies are reconstructed with the enclosing callable.
            // A path can enter a lambda owned by a callable outside the
            // group, such as one returned from another body: load that owner.
            for id in &mut functions {
                if id.is_lambda() {
                    *id = candidate.reader_owner(unit, *id, &self.frontend.db.bodies);
                }
            }
            functions.sort_unstable();
            functions.dedup();
            functions.retain(|id| {
                !id.is_lambda()
                    && candidate.reader_owner(unit, *id, &self.frontend.db.bodies) == *id
            });
            let group = self
                .group_program(
                    unit,
                    &functions,
                    Some((edited, edit)),
                    proof.batch.as_deref(),
                    Some(&candidate.proofs.borrow()),
                )
                .context("unavailable contract or wait witness input")?;
            let result = self.evaluate_tree(
                unit,
                group,
                candidate,
                if loans_only {
                    BodySeed::LoanWitness
                } else {
                    BodySeed::Witness
                },
                &proof.providers.signatures,
            )?;
            self.work.bodies += result.body_checks;
            let changed_path = joint.contains(&unit);
            let witnessed = |d: &Diagnostic| d.needs_path(changed_path);
            let mut messages = result.diagnostics.into_iter().filter(witnessed).peekable();
            anyhow::ensure!(
                messages.peek().is_some() || changed_path,
                "dependent contract or wait diagnostic could not be reproduced from candidate witnesses"
            );
            // Unit-level producer output has its own phase and order.
            for &index in &batches {
                self.diagnostics[index].items.retain(|d| !witnessed(d));
            }
            self.diagnostics[batches[0]].items.extend(messages);
        }
        Ok(())
    }

    pub(super) fn field_readers(
        &mut self,
        proof: &mut EditProof<'_>,
        candidate: &Rc<EffectQueries>,
    ) -> Result<Option<ReaderQueue>> {
        let base = &self.frontend.db.effects;
        let unit = proof.unit;
        use std::collections::BTreeSet;
        let mut pending = BTreeSet::new();
        let mut retype = std::collections::HashSet::new();
        let mut initializers = Vec::new();
        for &(u, owner) in &proof.fields.readers {
            PublicationReads::check()?;
            let reader = base.reader_owner(u, owner, &self.frontend.db.bodies);
            if let Some(shell) = self.fields.initializer((u, reader)) {
                initializers.push((u, reader, shell));
                continue;
            }

            if u == unit && proof.roots.contains(&reader) {
                continue;
            }
            let Some(rank) = base.component_rank(u, reader) else {
                return Ok(None);
            };
            pending.insert((self.unit_order[&u], rank, u, reader));
            retype.insert((u, reader));
        }
        let mut typechecks = 0;
        let mut serialized = 0;
        for (u, reader, shell) in initializers {
            PublicationReads::check()?;
            let artifacts = self
                .frontend
                .module_graph
                .artifacts
                .as_ref()
                .context("initializer artifact")?;
            let program = artifacts.hydrate(&shell, u.file_id())?.into_inner();
            crate::query_stats::query_cache(|| {
                r#"{"resident_restore":{"records":1,"source":"initializer"}}"#.to_string()
            });
            let region = self.evaluate_with(u, program, candidate, None)?;
            typechecks += region.body_checks;
            serialized += region.serialized_bytes;
            self.work.bodies = typechecks;
            if has_errors(&region.diagnostics) {
                crate::query_stats::query_cache(|| {
                    "resident_fallback: initializer proof failed".to_string()
                });
                return Ok(None);
            }
            proof.fields.observe(u, &[reader], &region.effects)?;
            if base
                .static_initializers
                .reader_accesses(
                    u,
                    &[reader],
                    &region.effects.static_initializers,
                    &mut proof.accesses,
                )
                .is_none()
            {
                return Ok(None);
            }
        }
        Ok(Some(ReaderQueue {
            pending,
            retype,
            typechecks,
            serialized,
            ..ReaderQueue::default()
        }))
    }
    pub(super) fn evaluate_reader(
        &mut self,
        unit: UnitId,
        id: FunctionId,
        fresh: bool,
        candidate: &Rc<EffectQueries>,
        proof: &mut EditProof<'_>,
    ) -> Result<Option<BodyRegion>> {
        if let Some(program) = self.sources[&unit].forwarder(id) {
            return self
                .evaluate_forwarder(unit, id, program, candidate)
                .map(Some);
        }
        let base = &self.frontend.db.effects;
        let Some(reader) = self.retained_body(unit, id)? else {
            crate::query_stats::query_cache(|| {
                format!("resident_fallback: missing typed reader {id}")
            });

            return Ok(None);
        };

        // A changed marker obligation invalidates the typed body. Otherwise
        // resolve effect, purity and loan obligations against
        // the candidate without regenerating immutable local facts.
        let mut region = self.evaluate_tree(
            unit,
            reader.program,
            candidate,
            BodySeed::inherited((!fresh).then_some(&reader.typed), &reader.children),
            &self.imported,
        )?;
        if fresh {
            let owners = region.roots(id);
            proof.fields.observe(unit, &owners, &region.effects)?;
            if base
                .static_initializers
                .reader_accesses(
                    unit,
                    &owners,
                    &region.effects.static_initializers,
                    &mut proof.accesses,
                )
                .is_none()
            {
                return Ok(None);
            }
        }
        let span = self.sources[&unit]
            .span(id)
            .context("dependent diagnostic owner")?;
        if proof.batch.is_some() {
            let mut location = span;
            self.shifts.relocate(&mut location);
            let origin = region.origin();
            for label in region.diagnostics.iter_mut().flat_map(diagnostic_spans) {
                if origin.contains(*label) {
                    source::rebase(origin, location, label);
                } else {
                    self.shifts.relocate(label);
                }
            }
        } else {
            region.rebase_diagnostics(span, proof.unit, proof.shift);
        }
        region.diagnostic_slot = Some(self.diagnostics.len());
        self.diagnostics.push(region.take_diagnostics(span));
        Ok(Some(region))
    }
    pub(super) fn revisit_candidate(
        &mut self,
        (unit, id): (UnitId, FunctionId),
        replay: Replay,
        fresh: bool,
        candidate: &Rc<EffectQueries>,
        proof: &mut EditProof<'_>,
    ) -> Result<Option<BodyRegion>> {
        let slot = replay.slot;
        let Some(edited) = replay.edited else {
            let Some(region) = self.evaluate_reader(unit, id, fresh, candidate, proof)? else {
                return Ok(None);
            };
            let replacement = self.diagnostics.pop().context("missing reader output")?;
            self.diagnostics[slot] = replacement;
            return Ok(Some(region));
        };
        let (program, records) = *edited;
        let records = records.as_ref();
        let owner = records.read(callable_block(&program).id)?;
        let mut children = nested_bodies(records, &owner)?;
        for item in program.items.iter().skip(1) {
            let body = instance_key(item).1;
            let typed = records.read(body)?;
            children.extend(nested_bodies(records, &typed)?);
            children.push((body, typed));
        }
        let mut updated = self.evaluate_tree(
            unit,
            program,
            candidate,
            BodySeed::Typed {
                root: &owner,
                staged: Some(records.index()),
                children: &children,
            },
            &proof.providers.signatures,
        )?;
        let items = &mut self.diagnostics[slot].items;
        items.retain(|d| d.production.early_only);
        items.append(&mut updated.diagnostics);
        Ok(Some(updated))
    }

    pub(super) fn cycle_region(
        &self,
        candidate: &Rc<EffectQueries>,
        unit: UnitId,
        members: Vec<FunctionId>,
        proof: &EditProof<'_>,
        edit: &source::Edit,
    ) -> Result<(Vec<FunctionId>, BodyRegion)> {
        let program = self
            .group_program(
                unit,
                &members,
                Some((proof.unit, edit)),
                proof.batch.as_deref(),
                None,
            )
            .context("recursive group sources")?;
        let group = self.evaluate_with(unit, program, candidate, None)?;
        Ok((members, group))
    }
    fn next_batch_region(
        &mut self,
        key: ReaderRank,
        candidate: &Rc<EffectQueries>,
        proof: &mut EditProof<'_>,
    ) -> Result<Option<ReaderRegion>> {
        let (_, _, unit, id) = key;
        let Some(other) = proof
            .batch
            .as_mut()
            .and_then(|batch| batch.pending.remove(&key))
        else {
            return Ok(None);
        };
        candidate.inherit_retained_unit(unit)?;
        let (region, boundary) = self.batch_region(unit, id, other, candidate, proof)?;
        Ok(Some((unit, id, region, Some(boundary))))
    }

    pub(super) fn update_dependents(
        &mut self,
        id: FunctionId,
        mut edit: source::Edit,
        root: BodyRegion,
        initial: (
            Option<RegionBoundary>,
            super::super::effects::resident::RegionDelta,
        ),
        proof: &mut EditProof<'_>,
        validate: &dyn Fn(&Frontend) -> Result<()>,
    ) -> Result<bool> {
        let unit = proof.unit;
        let (edited_unit, edited_id) = (unit, id);
        let (boundary, delta) = initial;
        let mut initial_delta = Some(delta);
        let mut solved = std::collections::HashSet::new();
        let mut array_completed = std::collections::HashSet::new();
        let mut component_proofs = HashMap::new();
        let candidate = Rc::new(EffectQueries::region(&proof.providers.effects));
        candidate.inherit_retained_unit(unit)?;
        let Some(mut queue) = self.field_readers(proof, &candidate)? else {
            return Ok(false);
        };
        if let Some(batch) = &mut proof.batch {
            queue.pending.extend(batch.pending.keys().copied());
            batch.gain_readers(self, unit, proof.targets);
        }
        let mut bodies = HashMap::new();
        let mut projections = Vec::new();
        let mut boundaries = HashMap::new();
        let mut compared = 0;
        let mut recomputed = 0;
        // New reads can invalidate an already solved edit. Replay from
        // its own candidate records at the repaired rank, never from the
        // accepted pack. Each replay consumes its slot. A further cycle
        // requires authoritative analysis.
        let replay_root = root.program.items.len() > edit.program.items.len();
        let mut replace_projection = None;
        let mut replaying = false;
        let mut current = Some((unit, id, root, boundary));
        while let Some((unit, id, region, boundary)) = current.take() {
            PublicationReads::check()?;
            if !queue.completed.insert((unit, id)) {
                return Ok(false);
            }
            candidate.inherit_retained_unit(unit)?;
            queue.typechecks += region.body_checks;
            queue.serialized += region.serialized_bytes;
            self.work.bodies = queue.typechecks;
            self.work.regions = queue.completed.len();
            let mut changed = std::collections::HashSet::new();
            let mut additional = std::collections::HashSet::new();
            // Runtime and IO equations already solve the entire SCC. Purity,
            // loan and contract analyses must also see peers as local nodes:
            // seeding a cycle with its old facts would keep removed effects.
            let owners = region.roots(id);
            let roots = owners.as_slice();
            self.require_dispatch_order(
                unit,
                &region.effects.region_callees(unit, roots)?,
                &region.effects,
            )?;
            array_completed.extend(roots.iter().map(|&id| (unit, id)));
            let mut proof_readers = Vec::new();
            let dirty = boundary.is_some();
            if dirty {
                self.collect_contract_sites(unit, id, &region, &mut proof.changed_sites)?;
            }
            // Edge replacement can move a component into a rank used
            // earlier in this same transaction. Only solved members are
            // stable identities across the candidate's order repairs.
            if solved.insert((unit, id)) {
                let initial = initial_delta.take();
                let combined = if proof.batch.is_some() {
                    candidate.recursive_members(unit, id)
                } else {
                    None
                };
                let group = if let Some(members) = combined {
                    Some(self.cycle_region(&candidate, unit, members, proof, &edit)?)
                } else {
                    None
                };
                let delta = if let Some((members, cycle)) = &group {
                    if let Some(earlier) = initial {
                        compared += earlier.compared;
                        recomputed += earlier.recomputed;
                    }
                    candidate.region_delta(unit, members, &cycle.effects)?
                } else if let Some(delta) = initial {
                    delta
                } else {
                    candidate.region_delta(unit, roots, &region.effects)?
                };
                compared += delta.compared;
                recomputed += delta.recomputed;
                self.work.compared = compared;
                self.work.recomputed = recomputed;
                changed = delta.affected.clone();
                candidate.accept_region(delta);
                let group = match group {
                    Some(group) => Some(group),
                    None => candidate
                        .recursive_members(unit, id)
                        .map(|members| self.cycle_region(&candidate, unit, members, proof, &edit))
                        .transpose()?,
                };
                if let Some((members, group)) = group {
                    solved.extend(members.iter().map(|&member| (unit, member)));
                    queue.typechecks += group.body_checks;
                    queue.serialized += group.serialized_bytes;
                    additional = candidate.accept_region_facts(unit, &members, &group.effects)?;
                    component_proofs.extend(group.component_proofs(unit));
                    changed.extend(additional.iter().copied());
                    // A fragment sees its recursive peer as an import. Only
                    // the group has the actual back edge and can issue the
                    // component's proof outcomes and read versions together.
                    proof_readers = candidate
                        .proofs
                        .borrow_mut()
                        .stage(&group.effects.proofs.borrow())?;
                } else {
                    additional = candidate.accept_region_facts(unit, roots, &region.effects)?;
                    proof_readers = candidate
                        .proofs
                        .borrow_mut()
                        .stage(&region.effects.proofs.borrow())?;
                }
            }
            let mut readers = self.affected_readers(
                unit,
                &candidate,
                changed,
                additional,
                proof.batch.as_deref(),
            )?;
            readers.extend(proof_readers);
            queue.schedule(self, &candidate, (unit, id), roots, readers)?;
            let position = replace_projection.take();
            let mut projection = None;
            if let Some(capture) = region.projection(unit, id, component_proofs.remove(&(unit, id)))
            {
                // Publication reads already projected provider boundaries.
                // A replay has a later dependency position. Retire its old
                // slot without shifting the other saved positions.
                if let Some(i) = position {
                    projections[i] = None;
                }
                projection = Some(projections.len());
                projections.push(Some((unit, region.program.clone(), capture)));
            } else {
                anyhow::ensure!(position.is_none(), "lost candidate projection");
                if roots.iter().any(|id| id.is_lambda()) {
                    self.contextual.push((unit, id));
                }
            }
            if dirty && proof.batch.is_some() && (unit, id) != (edited_unit, edited_id) {
                bodies.extend(self.instance_records(unit, &region)?);
            }
            if region.body_checks != 0 || (unit == edited_unit && id == edited_id) {
                bodies.insert((unit, id), region.replacement()?);
            }
            if let Some(boundary) = boundary {
                boundaries.insert((unit, id), boundary);
            }
            if !replaying && (proof.batch.is_some() || replay_root) {
                queue.remember((unit, id), region, dirty, projection)?;
            }
            replaying = false;
            if let Some(key @ (_, _, unit, id)) = self.next_effect_reader(
                &mut queue,
                &candidate,
                proof.batch.as_deref(),
                &mut compared,
                &mut recomputed,
            )? {
                // Stop before hydrating, replaying or evaluating another body.
                // Every change is still in the disposable candidate here.
                #[cfg(test)]
                crate::compiler_db::captured::expire_on_visit(
                    &crate::compiler_db::captured::READER_VISITS,
                );
                PublicationReads::check()?;
                if let Some(next) = self.next_batch_region(key, &candidate, proof)? {
                    current = Some(next);
                    continue;
                }
                if let Some(replay) = queue.staged.remove(&(unit, id)) {
                    replace_projection = replay.projection;
                    replaying = true;
                    let Some(updated) = self.revisit_candidate(
                        (unit, id),
                        replay,
                        queue.retype.contains(&(unit, id)),
                        &candidate,
                        proof,
                    )?
                    else {
                        return Ok(false);
                    };
                    queue.completed.remove(&(unit, id));
                    solved.remove(&(unit, id));
                    current = Some((unit, id, updated, None));
                    continue;
                }
                let Some(region) = self.evaluate_reader(
                    unit,
                    id,
                    queue.retype.contains(&(unit, id)),
                    &candidate,
                    proof,
                )?
                else {
                    return Ok(false);
                };
                current = Some((unit, id, region, None));
            }
        }
        self.record_region_work(&queue, compared, recomputed);
        self.acknowledge_concrete_arrays(&array_completed)?;
        PublicationReads::check()?;
        if !self.finish_readers(&queue.completed, &candidate, proof, &mut edit, validate)? {
            return Ok(false);
        }
        self.projections = projections;
        self.changed_bodies.extend(bodies);
        self.boundaries.extend(boundaries);
        self.accept_edit(unit, edit);
        Ok(true)
    }

    fn record_region_work(&mut self, queue: &ReaderQueue, compared: usize, recomputed: usize) {
        let work = RegionWork {
            bodies: queue.typechecks,
            regions: queue.completed.len(),
            compared,
            recomputed,
        };
        crate::query_stats::query_cache(|| {
            serde_json::json!({"resident_dependents":{
                "functions": work.regions, "body_checks": work.bodies,
                "effect_equations_compared": work.compared,
                "effect_summaries_recomputed": work.recomputed,
                "temporary_body_bytes_written": queue.serialized
            }})
            .to_string()
        });
        self.work = work;
    }

    // Stage all dependent results before the final acceptance guard. No
    // fallible operation may separate installation of the different indexes.
    pub(super) fn finish_readers(
        &mut self,
        completed: &std::collections::HashSet<(UnitId, FunctionId)>,
        candidate: &Rc<EffectQueries>,
        proof: &mut EditProof<'_>,
        edit: &mut source::Edit,
        validate: &dyn Fn(&Frontend) -> Result<()>,
    ) -> Result<bool> {
        PublicationReads::check()?;
        candidate.validate_open_targets(
            &self.frontend.db.effects,
            proof.unit,
            proof.roots,
            &proof.effects,
        )?;
        let Some((safety, patches)) = self.validate_readers(completed, candidate, proof, edit)?
        else {
            return Ok(false);
        };
        self.acceptance(Some((candidate, &safety)), validate)?;
        self.obligations.install(patches);
        self.publish_reader_facts(candidate, &proof.providers.effects);
        safety.accept(&self.frontend.db.effects, proof.unit);
        Ok(true)
    }

    // The provider overlay is the parent of the solved candidate. Install
    // units in that order so the final persistent flow roots include both.
    pub(super) fn publish_reader_facts(
        &self,
        candidate: &EffectQueries,
        providers: &Rc<EffectQueries>,
    ) {
        let retained = &self.frontend.db.effects;
        if candidate.proofs.borrow().issued() {
            let mut world = candidate.proofs.take();
            world.freeze();
            retained.proofs.replace(world);
        }
        if !Rc::ptr_eq(retained, providers) {
            retained.publish_candidate(providers);
        }
        retained.publish_candidate(candidate);
    }

    pub(super) fn validate_readers(
        &mut self,
        completed: &std::collections::HashSet<(UnitId, FunctionId)>,
        candidate: &Rc<EffectQueries>,
        proof: &mut EditProof<'_>,
        edit: &mut source::Edit,
    ) -> Result<Option<(ProofPatch, obligations::Patches)>> {
        if let Some(batch) = &proof.batch {
            batch.validate_membership(self, proof.unit, proof.targets)?;
            proof.demands.validate(self)?;
            anyhow::ensure!(batch.pending.is_empty(), "pending candidate producers");
        }
        proof.summary = candidate
            .proof_summary(proof.unit)
            .context("final proof summary")?;
        // All suppliers are final. Later witness checks use isolated query regions;
        // source obligations only memoize identical fallback inputs. Rebuild
        // judgments with one fresh evaluator, including sites that were safe
        // before this edit and therefore had no retained diagnostic.
        candidate.require_wait_declarations()?;
        let judgments = candidate.finish_wait_judgments_relocated(|unit, owner, anchor, span| {
            if let Some(mut current) = self
                .sources
                .get(&unit)
                .and_then(|source| source.span(owner))
            {
                if self.shifts.is_empty() {
                    if let Some(shift) = self.shift.filter(|shift| shift.file == current.file_id) {
                        shift.relocate(&mut current);
                    }
                } else {
                    self.shifts.relocate(&mut current);
                }
                source::rebase(anchor, current, span);
            }
        });
        let safety = self
            .stage_proof(proof, candidate, &judgments)
            .context("unavailable reader safety evidence")?;
        let mut patches = HashMap::new();
        if self.frontend.db.source_imports_checked {
            let failed = self.failed_sources();
            patches = self.contract_patches(
                completed,
                candidate,
                obligations::Revision::Concrete(proof, edit),
                (!failed.is_empty()).then_some(&failed),
            )?;
        }
        let failed = if self.frontend.db.source_imports_checked {
            self.failed_sources()
        } else {
            HashMap::new()
        };
        let budgets = if !failed.is_empty() {
            // Expansion has stopped before the concrete proof phase.
            HashMap::new()
        } else {
            candidate.proofs.borrow().budget_witnesses()?
        };
        if !budgets.is_empty()
            || proof.batch.is_some()
            || self
                .diagnostics
                .iter()
                .any(|batch| has_errors(&batch.items))
        {
            self.witness_diagnostics(&failed, budgets, completed, candidate, proof, edit)?;
        }
        PublicationReads::check()?;
        self.validate_foreign_obligations(completed, candidate)?;
        self.locate_causes(candidate, proof)?;
        if !failed.is_empty() {
            self.assemble_source_contracts(failed, std::mem::take(&mut patches))?;
        }
        let mut reported = std::collections::HashSet::new();
        for batch in &mut self.diagnostics {
            judgments.refresh(&mut batch.items);
            reported.extend(
                batch
                    .items
                    .iter()
                    .filter(|d| d.code == crate::diagnostics::ErrorCode::E2604)
                    .filter_map(Diagnostic::primary_span),
            );
        }
        for diagnostic in judgments.missing(None, &reported) {
            let span = diagnostic.primary_span().expect("waiting site");
            self.diagnostics.push(BodyDiagnostics {
                additive: true,
                span,
                items: vec![diagnostic],
            });
        }
        self.argument_waits = Some(judgments);
        // Permanent waits are a post-effect phase. A dependent contract
        // can fail even when the edited helper checked successfully.
        if proof.changed_waits {
            self.diagnose_waits(proof.waits.as_ref())?;
        }
        // A wait can itself stop expansion after source effects were
        // deferred. Only a surviving source pass can resume verification.
        if !self.frontend.db.source_imports_checked
            || !self.diagnostics.iter().any(BodyDiagnostics::fails_precheck)
        {
            self.publish_outputs()?;
        }
        if !self.proof_errors.is_empty()
            || self
                .diagnostics
                .iter()
                .any(|batch| has_errors(&batch.items))
        {
            if !Stage::check_build(
                self.diagnostics
                    .iter()
                    .filter(|d| has_errors(&d.items))
                    .count(),
            ) {
                self.proof_errors.clear();
            }
            self.rejected = Some(std::mem::take(&mut edit.source));
            return Ok(None);
        }
        Ok(Some((safety, patches)))
    }

    pub(super) fn evaluate_with(
        &self,
        unit: UnitId,
        program: Program,
        previous: &Rc<EffectQueries>,
        typed: Option<&TypedBody>,
    ) -> Result<BodyRegion> {
        self.evaluate_tree(
            unit,
            program,
            previous,
            BodySeed::inherited(typed, &[]),
            &self.imported,
        )
    }

    pub(super) fn region_identities(
        program: &Program,
        index: &BodyIndex,
    ) -> Result<Vec<(FunctionId, BodyId)>> {
        program
            .items
            .iter()
            .map(|item| {
                if let Item::Class(c) = item
                    && c.methods.is_empty()
                    && c.constructors.is_empty()
                {
                    let field = &c.fields[0];
                    let expr = field
                        .initializer
                        .as_ref()
                        .context("initializer expression")?;
                    Ok((
                        crate::compiler_db::static_init::initializer_id(&c.name, &field.name),
                        index
                            .initializer_body(expr.id())
                            .context("initializer body identity")?,
                    ))
                } else {
                    Ok(instance_key(item))
                }
            })
            .collect()
    }

    fn concrete_region_item(item: &Item) -> bool {
        match item {
            Item::Function(f) => {
                f.type_params.is_empty() && f.rust_bridge.is_none() && f.constant.is_none()
            }
            Item::Interface(i) => {
                i.type_params.is_empty()
                    && i.methods.len() == 1
                    && i.methods[0].default_body.is_some()
            }
            Item::Class(c) => {
                c.type_params.is_empty()
                    && (c.constructors.len() + c.methods.len() == 1
                        || (c.fields.len() == 1 && c.fields[0].is_static()))
            }
            _ => false,
        }
    }

    pub(super) fn evaluate_tree(
        &self,
        unit: UnitId,
        mut program: Program,
        previous: &Rc<EffectQueries>,
        seed: BodySeed<'_>,
        imported: &InstanceSignatures,
    ) -> Result<BodyRegion> {
        anyhow::ensure!(
            program.items.iter().all(Self::concrete_region_item),
            "body region requires concrete function declarations"
        );
        let environment = self
            .environments
            .get(&unit)
            .context("missing body environment")?;
        let mut index = BodyIndex::default();
        index.replace_tree(Rc::clone(&self.frontend.db.bodies));
        if let BodySeed::Typed {
            staged: Some(staged),
            ..
        } = seed
        {
            index.seed_children(staged, callable_block(&program).id);
        }
        for item in &program.items {
            if let Item::Class(c) = item
                && let Some(m) = c.methods.first().filter(|m| m.is_default_injected)
            {
                let id = instance_key(item).0;
                let source = index
                    .inherit_default(m.body.id, unit, id)
                    .context("missing injected copy origin")?;
                let methods = self.frontend.db.effects.methods.borrow();
                anyhow::ensure!(
                    methods
                        .owners
                        .get(&(unit, id))
                        .is_some_and(|owner| owner.body == source),
                    "mismatched injected copy origin"
                );
            }
        }
        index.register_program(&program);
        index.register_unit(&mut program, unit);
        let identities = Self::region_identities(&program, &index)?;
        let initializers: std::collections::HashSet<_> = identities
            .iter()
            .filter_map(|&(id, body)| {
                matches!(
                    index.owner(body),
                    Some((_, crate::compiler_db::ids::BodyOwner::StaticInitializer(_)))
                )
                .then_some(id)
            })
            .collect();
        let forwarders: std::collections::HashSet<_> = program.items.iter()
            .filter(|item| matches!(item, Item::Class(c) if c.methods.first().is_some_and(|m| m.is_default_injected)))
            .map(|item| instance_key(item).0).collect();
        self.require_region_owners(unit, &identities, &forwarders, previous)?;
        if matches!(seed, BodySeed::Witness | BodySeed::LoanWitness) {
            index.witness_labels(
                &self.frontend.db.bodies,
                unit,
                self.frontend.db.source_imports_checked,
            );
        }
        index.finish_revision();
        let artifacts = UnitArtifacts::new()?;
        let bodies = Rc::new(BodyQueries::region(
            Rc::clone(&artifacts.store),
            Rc::new(index),
        ));
        if let BodySeed::Typed {
            root: typed,
            children,
            ..
        } = seed
        {
            for (id, child) in children {
                bodies.inherit_typed_body(child, *id)?;
            }
            bodies.inherit_typed_body(typed, callable_block(&program).id)?;
        }
        let effects = self.fragment_queries(previous, unit, &program)?;
        if self.frontend.db.inputs().cache_analysis {
            *effects.analysis.borrow_mut() = Some(HashMap::new());
        }
        self.arrays.anchor(&self.sources, &program);
        let mut checker = Box::new(environment.body_region(Rc::clone(&effects), unit));
        // Frozen declaration environments can originate in the source pass.
        // Concrete readers must use this revision's expanded evidence.
        checker.use_array_evidence(self.frontend.db.field_writes.arrays());
        checker.generics.inferred_storage = self.sources[&unit]
            .templates
            .as_ref()
            .and_then(|scope| scope.storage.clone());
        checker.symbols.instances = imported.clone();
        checker.register_instantiation_types(&program.instantiation_types);
        // Module-local calls carry the local method ID but virtual
        // obligations carry the canonical declaring module. Register both
        // spellings, as the final whole-unit declaration pass does.
        for (alias, ty) in &program.instantiation_types {
            if let crate::semantic::symbols::InstantiationType::Class(class) = ty
                && *alias != class.name
                && checker.symbols.lookup_class(&class.name).is_none()
            {
                checker
                    .symbols
                    .define_class(class.name.clone(), class.clone());
            }
        }
        for item in &program.items {
            if let Item::Class(c) = item
                && c.abi_storage.is_some()
            {
                if checker.symbols.lookup_class(&c.name).is_none() {
                    checker.register_receiver_signature(c);
                } else {
                    checker.register_receiver_storage(c, &c.name, None);
                }
            }
            if let Item::Function(f) = item
                && !crate::semantic::ids::specialization_name(&f.name).is_empty()
                && checker.symbols.lookup_func(&f.name).is_none()
            {
                checker.register_instance_signature(f);
            }
        }
        for &(id, _) in &identities {
            effects.fields.require(unit, id);
        }
        checker.set_body_queries(Rc::clone(&bodies));
        let loan_witness = matches!(seed, BodySeed::LoanWitness);
        let issued = if loan_witness {
            checker.check_loan_witnesses(&program)
        } else {
            checker.check_function_region(&program)
        };
        // Charge the attempt before any fallible finishing or downstream
        // reconstruction, including probes whose candidate gets discarded.
        let (count, regions) = self.attempted.get();
        self.attempted
            .set((count + bodies.typechecks(), regions + 1));
        issued?;
        if checker.has_unanswered_dispatch() {
            return Err(eligibility::unavailable(
                "function value entered a dispatch outside the region",
            ));
        }
        let finish = |checker, program, diagnostics| BodyRegion {
            diagnostic_slot: None,
            diagnostics,
            effects: Rc::clone(&effects),
            body_checks: bodies.typechecks(),
            serialized_bytes: artifacts.store.written(),
            program,
            checker,
            bodies: Rc::clone(&bodies),
        };
        if loan_witness {
            let diagnostics = std::mem::take(&mut checker.errors);
            return Ok(finish(checker, program, diagnostics));
        }
        checker.require_closed_instances(&bodies)?;
        for (id, body) in identities {
            if forwarders.contains(&id) {
                effects.require_evidence(unit, id, body)?;
                continue;
            }
            let typed = bodies.read(body)?;
            let mut children = vec![body];
            while let Some(parent) = children.pop() {
                for (_, child) in bodies.index().child_lambdas(parent) {
                    effects.fields.require(unit, FunctionId::lambda(child));
                    children.push(child);
                }
            }
            anyhow::ensure!(
                typed.identity() == body,
                "mismatched candidate typed identity"
            );
            if !has_errors(&checker.errors) {
                if initializers.contains(&id) {
                    anyhow::ensure!(
                        effects.static_initializers.has_body(unit, id),
                        "missing initializer dependency evidence"
                    );
                } else {
                    effects.require_evidence(unit, id, body)?;
                }
            }
            self.eligibility.borrow_mut().checked(unit, id, body)?;
        }
        let mut diagnostics = std::mem::take(&mut checker.errors);
        // An ordinary source error can suppress authoritative effect solving.
        // Actual failed dependency reads were checked by finish_body_queries;
        // successful candidates must also certify the complete equation slice.
        if !has_errors(&diagnostics) {
            effects.require_dependencies(
                unit,
                previous,
                &self.frontend.db.effects,
                |provider, target| self.boundaries.contains_key(&(provider, target)),
            )?;
        }

        diagnostics.extend(self.frontend.db.unit_safety(
            unit,
            &program,
            &checker,
            &self.frontend.module_graph.files,
            &effects,
            &bodies,
        )?);
        Ok(finish(checker, program, diagnostics))
    }

    #[cfg(test)]
    pub(crate) fn same_effects(
        &self,
        unit: UnitId,
        function: FunctionId,
        region: &BodyRegion,
    ) -> bool {
        self.frontend.db.effects.effect_capabilities(unit, function)
            == region.effects.effect_capabilities(unit, function)
            && self.frontend.db.effects.effect_evidence(unit, function)
                == region.effects.effect_evidence(unit, function)
    }
}
