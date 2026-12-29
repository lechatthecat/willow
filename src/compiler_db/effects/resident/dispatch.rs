//! Bodyless dispatch readers use the same equations and provider evidence as
//! executable readers. A unit batches foreign contributors before any of its
//! dependent bodies are checked.
use super::*;

pub(crate) type DispatchImports = HashMap<UnitId, Arc<HashMap<FunctionId, Target>>>;

#[cfg(test)]
thread_local! {
    static DISPATCH_WORK: std::cell::Cell<(usize, usize, usize)> = const { std::cell::Cell::new((0,0,0)) };
}
#[cfg(test)]
pub(crate) fn take_work() -> (usize, usize, usize) {
    DISPATCH_WORK.with(|work| work.replace((0, 0, 0)))
}

pub(crate) struct DispatchDelta {
    pub(crate) changed: HashSet<FunctionId>,
    pub(crate) compared: usize,
    pub(crate) recomputed: usize,
}

impl EffectQueries {
    pub(crate) fn retained_dispatch_readers(&self) -> Result<(Edges, DispatchImports)> {
        let completed = self.completed.borrow();
        let solutions = self.solutions.borrow();
        let methods = self.methods.borrow();
        let mut edges = HashMap::new();
        let mut imported = HashMap::new();
        let mut relevant = HashSet::new();
        let mut pending = Vec::new();
        for (&(unit, id), targets) in &methods.joins {
            let state = completed.get(&unit).context("dispatch unit evidence")?;
            let origins = imported
                .entry(unit)
                .or_insert_with(|| Arc::new(state.plan.imported_targets()));
            if targets
                .iter()
                .any(|target| origins.get(target).is_some_and(|origin| origin.0 != unit))
            {
                relevant.insert((unit, id));
                pending.push((unit, id));
            }
        }
        while let Some(key) = pending.pop() {
            for &reader in methods.readers.get(&key).into_iter().flatten() {
                if relevant.insert((key.0, reader)) {
                    pending.push((key.0, reader));
                }
            }
        }
        for (&(unit, id), targets) in &methods.joins {
            if !relevant.contains(&(unit, id)) {
                continue;
            }
            let state = completed.get(&unit).context("dispatch unit evidence")?;
            if state.plan.bodies.contains_key(&id) {
                continue;
            }
            methods.require((unit, id))?;
            self.require_dispatch_domains(unit, id)?;
            let origins = imported
                .entry(unit)
                .or_insert_with(|| Arc::new(state.plan.imported_targets()));
            let solution = solutions
                .get(&unit)
                .with_context(|| format!("dispatch runtime solution for {unit:?}/{id}"))?;
            if let Some(equation) = solution.equation(id) {
                let expected: HashSet<_> = targets.iter().copied().collect();
                anyhow::ensure!(
                    equation.edges.iter().map(|e| e.0).collect::<HashSet<_>>() == expected,
                    "dispatch dependency mismatch"
                );
            } else {
                // A contract-only declaration may be delayed only when no
                // normalized contract level reads it either.
                anyhow::ensure!(
                    solution.facts.get(&id).is_none() && !solution.has_readers(id),
                    "missing live dispatch equation"
                );
                let reads = self.contract_reads.borrow();
                anyhow::ensure!(
                    !reads
                        .get(&unit)
                        .context("unavailable dispatch contract reads")?
                        .contains(&id),
                    "contract-only dispatch requires its declaration producer"
                );
            }
            let mut contribution: Vec<_> = targets
                .iter()
                .map(|target| origins.get(target).copied().unwrap_or((unit, *target)))
                .collect();
            contribution.sort_unstable();
            contribution.dedup();
            edges.insert((unit, id), contribution);
        }
        let units: HashSet<_> = edges.keys().map(|key| key.0).collect();
        imported.retain(|unit, _| units.contains(unit));
        Ok((edges, imported))
    }

    pub(crate) fn require_dispatch_capture_reads(
        &self,
        unit: UnitId,
        capture: &Self,
        dispatches: &HashSet<FunctionId>,
    ) -> Result<()> {
        let reads = capture.contract_reads.borrow();
        let reads = reads
            .get(&unit)
            .context("unavailable changed contract reads")?;
        for id in reads.intersection(dispatches) {
            anyhow::ensure!(
                self.component_rank(unit, *id).is_some(),
                "new contract-only dispatch reader requires its declaration producer"
            );
        }
        Ok(())
    }

    fn require_dispatch_domains(&self, unit: UnitId, id: FunctionId) -> Result<()> {
        // Declaration unions have no executable purity/retention body.
        anyhow::ensure!(
            self.purity(unit, id).is_none() && self.loan_retention(unit, id) == Some(None),
            "unexpected body-derived dispatch evidence for {unit:?}/{id}: purity={:?}, loan={:?}",
            self.purity(unit, id),
            self.loan_retention(unit, id)
        );
        if let Some(params) = self.contract_params(unit, id) {
            anyhow::ensure!(
                params.shape.as_ref() == &Default::default() && params.returned.is_empty(),
                "body-derived dispatch parameter shape"
            );
            let targets = self
                .dispatch_targets(unit, id)
                .context("dispatch parameter dependencies")?;
            anyhow::ensure!(
                params
                    .waits
                    .as_ref()
                    .and_then(|waits| waits.bundle.summaries.get(&id))
                    .is_some_and(|summary| summary.is_declaration_dispatch(&targets)),
                "incomplete declaration waiting evidence"
            );
        }
        // A body/dispatch SCC needs the ordinary joint body producer. Do not
        // seed its body with facts retained from the previous revision.
        anyhow::ensure!(
            self.recursive_members(unit, id)
                .is_none_or(|members| members
                    .iter()
                    .all(|&member| !self.has_retained_body(unit, member))),
            "dispatch cycle requires a joint body producer"
        );
        self.contract_summary(unit, id)
            .context("missing dispatch contract")?;
        Ok(())
    }

    pub(crate) fn refresh_dispatch_readers(
        &self,
        unit: UnitId,
        readers: &HashSet<FunctionId>,
        origins: &HashMap<FunctionId, Target>,
    ) -> Result<DispatchDelta> {
        self.inherit_retained_unit(unit)?;
        let mut base = self;
        while let Some(previous) = &base.fallback {
            base = previous;
        }
        let methods = base.methods.borrow();
        let previous = self.completed.borrow()[&unit].clone();
        let imports = base
            .lock_imports(unit)
            .context("dispatch import identities")?;
        let mut aliases = HashSet::new();
        let mut joins = readers.clone();
        let mut pending: Vec<_> = readers.iter().copied().collect();
        while let Some(id) = pending.pop() {
            PublicationReads::check()?;
            methods.require((unit, id))?;
            self.require_dispatch_domains(unit, id)?;
            for &target in methods
                .joins
                .get(&(unit, id))
                .context("dispatch producer")?
            {
                if origins.get(&target).is_some_and(|origin| origin.0 != unit) {
                    aliases.insert(target);
                }
            }
            for &reader in methods.readers.get(&(unit, id)).into_iter().flatten() {
                if joins.insert(reader) {
                    pending.push(reader);
                }
            }
        }
        #[cfg(test)]
        DISPATCH_WORK.with(|work| {
            let (nodes, edges, leaves) = work.get();
            work.set((
                nodes + joins.len(),
                edges
                    + joins
                        .iter()
                        .map(|id| methods.joins[&(unit, *id)].len())
                        .sum::<usize>(),
                leaves + aliases.len(),
            ));
        });
        drop(methods);
        let mut solution = (**self
            .solutions
            .borrow()
            .get(&unit)
            .context("dispatch runtime equations")?)
        .clone();
        let mut io = (**self
            .io_solutions
            .borrow()
            .get(&unit)
            .context("dispatch IO equations")?)
        .clone();
        let mut runtime_changes = Vec::new();
        let mut io_changes = Vec::new();
        let mut contracts = Vec::new();
        for &alias in &aliases {
            PublicationReads::check()?;
            let (provider, target) = origins[&alias];
            anyhow::ensure!(
                self.external_target(unit, &alias, &imports) == Some((provider, target)),
                "dispatch provider identity changed"
            );
            let contract = self
                .contract_summary(provider, target)
                .context("dispatch provider contract")?;
            contracts.push((alias, contract));
            let runtime = self.external_capabilities(unit, &alias, &imports).runtime;
            let (seed, may_io) = self.external_equation_seed(unit, alias, &imports, runtime);
            if let Some(previous) = solution.equation(alias) {
                let mut equation = previous.clone();
                if equation.seed != seed {
                    equation.seed = seed;
                    runtime_changes.push((alias, Some(equation)));
                }
            } else {
                anyhow::ensure!(
                    solution.facts.get(&alias).is_none() && !solution.has_readers(alias),
                    "missing live dispatch runtime leaf"
                );
            }
            if let Some(previous) = io.equation(alias) {
                let mut equation = previous.clone();
                let seed = EffectSummary::new(
                    if may_io {
                        RuntimeEffects::MAY_ALLOCATE
                    } else {
                        RuntimeEffects::NONE
                    },
                    None,
                );
                if equation.seed != seed {
                    equation.seed = seed;
                    io_changes.push((alias, Some(equation)));
                }
            } else {
                anyhow::ensure!(
                    io.facts.get(&alias).is_none() && !io.has_readers(alias),
                    "missing live dispatch IO leaf"
                );
            }
        }
        solution.apply_region(runtime_changes, PublicationReads::check)?;
        let helpers = self
            .resident_helpers
            .borrow()
            .as_ref()
            .and_then(|units| units.get(&unit))
            .cloned()
            .unwrap_or_default();
        restore_helper_stratum(
            &mut solution,
            &helpers,
            &aliases.iter().copied().collect::<Vec<_>>(),
        )?;
        io.apply_region(io_changes, PublicationReads::check)?;
        let mut changed = solution.affected.clone();
        changed.extend(io.affected.iter().copied());
        let result = previous.replace_facts(&previous, &[], &[], &solution, &io, &changed)?;
        {
            let mut facts = self.contract_facts.borrow_mut();
            let facts = Arc::make_mut(facts.get_mut(&unit).context("dispatch contracts")?);
            for (alias, summary) in contracts {
                facts.replace(alias, summary);
            }
        }
        // Always notify consumers of an invalidated dispatch. Parameter shape,
        // certainty and witnesses may change even when the union bits agree.
        changed.extend(joins.iter().copied());
        self.solve_contract_joins(unit, &joins, &mut changed)?;
        let compared = aliases.len() * 2 + solution.compared + io.compared;
        let recomputed = solution.recomputed + io.recomputed;
        self.completed.borrow_mut().insert(unit, Arc::new(result));
        self.solutions.borrow_mut().insert(unit, Arc::new(solution));
        self.io_solutions.borrow_mut().insert(unit, Arc::new(io));
        crate::query_stats::query_cache(|| {
            serde_json::json!({"dispatch_readers": {
            "nodes": joins.len(), "foreign_leaves": aliases.len(), "equations_compared": compared,
            "summaries_recomputed": recomputed
        }}).to_string()
        });
        Ok(DispatchDelta {
            changed,
            compared,
            recomputed,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameter_updates_preserve_prior_snapshot_and_share_unrelated_entries() {
        for count in [16, 128, 1024] {
            let make = || {
                Arc::new(ParamContract {
                    waits: None,
                    own: EffectSummary::default(),
                    shape: Arc::default(),
                    returned: Box::new([]),
                })
            };
            let mut current = Arc::new(
                (0..count)
                    .map(|i| (FunctionId::free(format!("owner{i}")), make()))
                    .collect::<ParamContracts>(),
            );
            let previous = Arc::clone(&current);
            let key = FunctionId::free("owner0");
            Arc::make_mut(Arc::make_mut(&mut current).get_mut(&key).unwrap()).own =
                EffectSummary::new(RuntimeEffects::MAY_IO, None);
            assert!(previous[&key].own.is_empty());
            assert!(current[&key].own.intersects(RuntimeEffects::MAY_IO));
            for (id, old) in previous.iter().filter(|(id, _)| **id != key) {
                assert!(Arc::ptr_eq(old, &current[id]));
            }
            // The persistent map shares untouched internal nodes. A whole
            // HashMap clone would hold a second Arc for every unrelated entry.
            let copied = previous
                .values()
                .filter(|value| Arc::strong_count(value) > 1)
                .count();
            assert!(copied <= 128, "count={count}: copied values={copied}");
        }
    }
}
