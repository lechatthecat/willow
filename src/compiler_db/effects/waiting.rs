//! Shared assembly of current typed waiting summaries across unit boundaries.

use super::{EffectQueries, FunctionId, UnitId};
use crate::diagnostics::{Diagnostic, ErrorCode, Label, Severity, Span};
use crate::semantic::wait_summary::{Bundle, LockSite, Scalar, Summary};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

pub(crate) struct WaitProgram {
    pub(crate) summaries: HashMap<FunctionId, Summary>,
    pub(crate) names: HashMap<FunctionId, String>,
    pub(crate) sites: Vec<LockSite>,
    open_owners: HashMap<FunctionId, u64>,
}

#[derive(Default)]
pub(crate) struct WaitJudgments {
    safe: HashSet<Span>,
    waiting: HashMap<Span, (Option<Span>, String)>,
    advice: HashMap<Span, String>,
    by_unit: HashMap<UnitId, Vec<Span>>,
}

impl WaitJudgments {
    pub(crate) fn apply(&self, unit: UnitId, diagnostics: &mut Vec<Diagnostic>) {
        self.refresh(diagnostics);
        let reported = diagnostics
            .iter()
            .filter(|d| d.code == ErrorCode::E2604)
            .filter_map(Diagnostic::primary_span)
            .collect();
        diagnostics.extend(self.missing(Some(unit), &reported));
    }

    pub(crate) fn covers(&self, span: Span) -> bool {
        self.safe.contains(&span) || self.waiting.contains_key(&span)
    }

    pub(crate) fn refresh(&self, diagnostics: &mut Vec<Diagnostic>) {
        diagnostics.retain_mut(|diagnostic| {
            if diagnostic.code != ErrorCode::E2604 {
                return true;
            }
            let Some(span) = diagnostic.primary_span() else {
                return true;
            };
            if self.safe.contains(&span) {
                return false;
            }
            if let Some((location, owner)) = self.waiting.get(&span) {
                describe_argument_wait(
                    diagnostic,
                    owner,
                    *location,
                    self.advice.get(&span).map(String::as_str),
                );
            }
            true
        });
    }

    pub(crate) fn missing(
        &self,
        unit: Option<UnitId>,
        reported: &HashSet<Span>,
    ) -> Vec<Diagnostic> {
        let mut diagnostics = Vec::new();
        let spans: Vec<_> = if let Some(unit) = unit {
            self.by_unit
                .get(&unit)
                .into_iter()
                .flatten()
                .copied()
                .collect()
        } else {
            self.waiting.keys().copied().collect()
        };
        let mut missing: Vec<_> = spans
            .into_iter()
            .filter(|span| !reported.contains(span))
            .map(|span| (span, &self.waiting[&span]))
            .collect();
        missing.sort_by_key(|(span, _)| (span.file_id, span.start, span.end));
        for (span, (location, owner)) in missing {
            let mut diagnostic = argument_wait(
                span,
                owner,
                *location,
                self.advice.get(&span).map(String::as_str),
            );
            crate::diagnostics::checking::Stage::Wait
                .stamp(std::slice::from_mut(&mut diagnostic), None);
            diagnostics.push(diagnostic);
        }
        diagnostics
    }
}

/// The report of a waiting path selected by the arguments of a lock-held
/// call. An aborted template pass never reaches the judgments of the whole
/// program, so the unit's own pass must already use the final wording.
pub(crate) fn argument_wait(
    span: Span,
    owner: &str,
    location: Option<Span>,
    advice: Option<&str>,
) -> Diagnostic {
    let mut diagnostic = Diagnostic::new(
        Severity::Error,
        ErrorCode::E2604,
        "cannot call a waiting helper while holding a Willow lock",
    )
    .with_label(Label::primary(span, ""));
    describe_argument_wait(&mut diagnostic, owner, location, advice);
    diagnostic
}

/// Replaces the coarse witness of a lock-held call, which can describe a
/// branch excluded by the actual arguments, with the selected one.
pub(crate) fn describe_argument_wait(
    diagnostic: &mut Diagnostic,
    owner: &str,
    location: Option<Span>,
    advice: Option<&str>,
) {
    use crate::diagnostics::label::LabelKind;
    let confirms_typed_witness = location.is_some_and(|location| {
        diagnostic
            .labels
            .iter()
            .any(|label| label.kind != LabelKind::Primary && label.span == location)
    });
    for label in &mut diagnostic.labels {
        if label.kind == LabelKind::Primary && (!confirms_typed_witness || label.message.is_empty())
        {
            label.message =
                format!("the argument-selected path through `{owner}` may suspend or block");
        }
    }
    if let Some(location) = location {
        // A selected path can confirm the original typed operation. Preserve
        // its description only at that exact witness; a different branch's
        // coarse cause must not survive argument-sensitive selection.
        let selected = diagnostic
            .labels
            .iter()
            .find(|label| label.kind != LabelKind::Primary && label.span == location)
            .cloned();
        diagnostic
            .labels
            .retain(|label| label.kind == LabelKind::Primary);
        diagnostic.labels.push(selected.unwrap_or_else(|| {
            Label::secondary(location, "the argument-selected path may wait here")
        }));
    }
    // The labels above replace the coarse cause, and every revision selects
    // its own path, so no producer has to reconstruct this one.
    diagnostic.production.origin = crate::diagnostics::checking::Origin::default();
    diagnostic.notes.retain(|note| {
        !(note.starts_with("certainty:")
            || note.starts_with("argument-selected waiting path reaches")
            || note.starts_with("passing ") && note.ends_with("selects a non-waiting path"))
    });
    diagnostic.notes.push("certainty: unknown".into());
    diagnostic
        .notes
        .push(format!("argument-selected waiting path reaches `{owner}`"));
    diagnostic.notes.extend(advice.map(str::to_string));
}

pub(crate) fn qualified(unit: UnitId, owner: FunctionId) -> FunctionId {
    FunctionId::free_from_source_name(&format!("$wait_unit{}::{}", unit.0, owner))
}

impl EffectQueries {
    /// Finalize after all units have supplied their function values. Earlier
    /// open-call diagnostics are provisional until this shared application pass.
    pub(crate) fn finish_wait_judgments(&self) -> WaitJudgments {
        self.finish_wait_judgments_relocated(|_, _, _, _| {})
    }

    pub(crate) fn finish_wait_judgments_relocated(
        &self,
        relocate: impl FnMut(UnitId, FunctionId, Span, &mut Span),
    ) -> WaitJudgments {
        let program = self.completed_wait_program(relocate);
        let mut evaluator = crate::semantic::wait_summary::Evaluator::new(&program.summaries);
        let mut judgments = WaitJudgments::default();
        let mut site_counts = HashMap::new();
        for site in &program.sites {
            *site_counts.entry(site.span).or_insert(0usize) += 1;
        }
        for site in &program.sites {
            let independent =
                site.independently_safe && !program.open_owners.contains_key(&site.owner);
            if !independent && evaluator.may_wait_at(site.owner, Vec::new(), site.node) {
                let owner = evaluator
                    .waiting_owner_at(site.owner, Vec::new(), site.node)
                    .unwrap_or(site.owner);
                let location = evaluator.waiting_location_at(site.owner, Vec::new(), site.node);
                judgments.safe.remove(&site.span);
                if site_counts[&site.span] == 1
                    && let Some((position, value)) =
                        evaluator.nonwaiting_argument(site.owner, site.node, &site.advice_domains)
                {
                    judgments.advice.insert(
                        site.span,
                        format!(
                            "passing {value} for argument {} selects a non-waiting path",
                            position + 1
                        ),
                    );
                }
                let mut description = program
                    .names
                    .get(&owner)
                    .cloned()
                    .unwrap_or_else(|| "unresolved callable".into());
                if let Some(operation) =
                    evaluator.waiting_operation_at(site.owner, Vec::new(), site.node)
                {
                    description.push_str(&format!(" ({operation})"));
                }
                let witness = (location, description);
                judgments
                    .waiting
                    .entry(site.span)
                    .and_modify(|current| {
                        if (witness.0.is_none(), &witness.1, witness.0)
                            < (current.0.is_none(), &current.1, current.0)
                        {
                            *current = witness.clone();
                        }
                    })
                    .or_insert(witness);
            } else if !judgments.waiting.contains_key(&site.span) {
                judgments.safe.insert(site.span);
            }
        }
        for (&value, sites) in &self.indirect_lock.borrow().value_sites {
            if !sites.is_empty()
                && !judgments.waiting.contains_key(&value)
                && sites.iter().all(|site| {
                    judgments.safe.contains(site) || judgments.waiting.contains_key(site)
                })
            {
                judgments.safe.insert(value);
            }
        }
        for &span in judgments.waiting.keys() {
            judgments
                .by_unit
                .entry(crate::module::ModuleId(span.file_id.0))
                .or_default()
                .push(span);
        }
        crate::query_stats::query_cache(|| {
            serde_json::json!({"argument_wait_final": {
            "functions": program.summaries.len(),
            "nodes": program.summaries.values().map(Summary::node_count).sum::<usize>(),
            "sites": program.sites.len(),
            "matching_pairs": self.indirect_lock.borrow().value_sites.values().map(HashSet::len).sum::<usize>(),
            "evaluation": evaluator.statistics(),
        }}).to_string()
        });
        judgments
    }
    pub(crate) fn wait_program(&self, unit: UnitId, local: Arc<Bundle>) -> WaitProgram {
        let pending: Vec<_> = local
            .summaries
            .keys()
            .map(|&owner| (unit, owner, Arc::clone(&local)))
            .collect();
        self.assemble_wait_program(pending, Some((unit, local)), |_, _, _, _| {})
    }

    fn completed_wait_program(
        &self,
        relocate: impl FnMut(UnitId, FunctionId, Span, &mut Span),
    ) -> WaitProgram {
        let mut roots = Vec::new();
        let mut units = HashSet::new();
        let mut revision = Some(self);
        while let Some(current) = revision {
            for (&unit, owners) in current.contract_params.borrow().iter() {
                if !units.insert(unit) {
                    continue;
                }
                roots.extend(owners.iter().filter_map(|(&owner, contract)| {
                    Some((unit, owner, Arc::clone(&contract.waits.as_ref()?.bundle)))
                }));
            }
            revision = current.fallback.as_deref();
        }
        self.assemble_wait_program(roots, None, relocate)
    }

    fn assemble_wait_program(
        &self,
        mut pending: Vec<(UnitId, FunctionId, Arc<Bundle>)>,
        local: Option<(UnitId, Arc<Bundle>)>,
        mut relocate: impl FnMut(UnitId, FunctionId, Span, &mut Span),
    ) -> WaitProgram {
        let mut visited = HashSet::new();
        let mut sites = Vec::new();
        let mut summaries = HashMap::new();
        let mut names = HashMap::new();
        let mut bounds = HashMap::new();
        while let Some((owner_unit, owner, bundle)) = pending.pop() {
            if !visited.insert((owner_unit, owner)) {
                continue;
            }
            let Some(source) = bundle.summaries.get(&owner) else {
                continue;
            };
            for site in bundle.sites.get(&owner).into_iter().flatten() {
                let mut site = site.clone();
                site.owner = qualified(owner_unit, owner);
                if let Some(&(origin, anchor)) = bundle.anchors.get(&owner) {
                    relocate(owner_unit, origin, anchor, &mut site.span);
                }
                sites.push(site);
            }
            let mut summary = source.clone();
            if let Some(&(origin, anchor)) = bundle.anchors.get(&owner) {
                for span in summary.locations.iter_mut().flatten() {
                    relocate(owner_unit, origin, anchor, span);
                }
            }
            summary.map_callables(|target| {
                if let Some((unit, bundle)) = &local
                    && owner_unit == *unit
                    && bundle.summaries.contains_key(&target)
                {
                    pending.push((owner_unit, target, Arc::clone(bundle)));
                    return qualified(owner_unit, target);
                }
                // A unit-wide bundle may belong to an older owner fragment.
                // Resolve every referenced owner through its current contract.
                if let Some(contract) = self.contract_params(owner_unit, target)
                    && let Some(current) = &contract.waits
                    && current.bundle.summaries.contains_key(&target)
                {
                    pending.push((owner_unit, target, Arc::clone(&current.bundle)));
                    return qualified(owner_unit, target);
                }
                if let Some((provider, target)) =
                    self.external_target(owner_unit, &target, &bundle.imports)
                {
                    if let Some(contract) = self.contract_params(provider, target)
                        && let Some(current) = &contract.waits
                    {
                        pending.push((provider, target, Arc::clone(&current.bundle)));
                    }
                    return qualified(provider, target);
                }
                qualified(owner_unit, target)
            });
            summary.terms.resolve_open_targets(|bit, key| {
                bounds
                    .entry((bit, key.clone()))
                    .or_insert_with(|| {
                        let candidates = self.wait_candidates(bit, key.clone());
                        if candidates.is_empty()
                            || candidates
                                .iter()
                                .any(|((_, target), _, _)| target.is_none())
                        {
                            return Scalar::Unknown;
                        }
                        let mut targets = Vec::new();
                        for ((provider, target), _, _) in candidates {
                            let target = target.expect("checked target identity");
                            targets.push(qualified(provider, target));
                            if let Some((unit, bundle)) = &local
                                && provider == *unit
                                && bundle.summaries.contains_key(&target)
                            {
                                pending.push((provider, target, Arc::clone(bundle)));
                            } else if let Some(contract) = self.contract_params(provider, target)
                                && let Some(export) = &contract.waits
                            {
                                pending.push((provider, target, Arc::clone(&export.bundle)));
                            }
                        }
                        Scalar::callable_set(&targets)
                    })
                    .clone()
            });
            let source_owner = bundle.anchors.get(&owner).map(|(origin, _)| *origin);
            let name = if owner.is_lambda() {
                source_owner
                    .map_or_else(|| "closure".into(), |origin| format!("closure in {origin}"))
            } else {
                source_owner.unwrap_or(owner).to_string()
            };
            names.insert(qualified(owner_unit, owner), name);
            summaries.insert(qualified(owner_unit, owner), summary);
        }
        // An empty or still-open candidate bucket cannot establish an
        // independent no-wait proof. Propagate that dependency once across the
        // assembled graph, including transitive imported helpers.
        let seeds = summaries
            .iter()
            .filter(|(_, summary)| summary.has_open_targets())
            .map(|(&owner, _)| (owner, 1))
            .collect();
        let edges = summaries.iter().flat_map(|(&owner, summary)| {
            summary
                .callable_dependencies()
                .into_iter()
                .map(move |target| (owner, target))
        });
        let open_owners = crate::semantic::indirect_lock::close_reach(seeds, edges);
        // Stable admission order keeps bounded specialization independent of
        // hash-map traversal and module inventory insertion order.
        sites.sort_by_key(|site| {
            (
                site.span.file_id,
                site.span.start,
                site.span.end,
                site.owner,
                site.node,
            )
        });
        WaitProgram {
            summaries,
            names,
            sites,
            open_owners,
        }
    }
}
