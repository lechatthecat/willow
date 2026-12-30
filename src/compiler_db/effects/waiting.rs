//! Shared assembly of current typed waiting summaries across unit boundaries.

use super::{EffectQueries, FunctionId, UnitId};
use crate::diagnostics::{Diagnostic, ErrorCode, Label, Severity, Span};
use crate::semantic::param_effects::Certainty;
use crate::semantic::wait_summary::{Bundle, Evaluator, LockSite, Scalar, Summary};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
mod dispatch;

pub(crate) struct WaitProgram {
    pub(crate) summaries: HashMap<FunctionId, Summary>,
    pub(crate) names: HashMap<FunctionId, String>,
    pub(crate) sites: Vec<LockSite>,
    open_owners: HashMap<FunctionId, u64>,
    opaque_owners: HashSet<FunctionId>,
    dispatch_unions: HashSet<FunctionId>,
}

/// The waiting path the arguments of one lock-held call select.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ArgumentWait {
    /// The function that waits, with its operation when one is known.
    description: String,
    location: Option<Span>,
    pub(crate) certainty: Certainty,
    advice: Option<String>,
    blocking: bool,
}

impl ArgumentWait {
    /// Judge one lock-held control, or `None` when it cannot wait.
    pub(crate) fn judge(
        evaluator: &mut Evaluator<'_>,
        owner: FunctionId,
        node: usize,
        names: &HashMap<FunctionId, String>,
    ) -> Option<Self> {
        if !evaluator.may_wait_at(owner, Vec::new(), node) {
            return None;
        }
        let name = |owner| {
            names
                .get(&owner)
                .cloned()
                .unwrap_or_else(|| "unresolved callable".into())
        };
        Some(match evaluator.waiting_at(owner, Vec::new(), node) {
            Some(cause) => {
                let mut path: Vec<_> = cause.path.into_iter().map(name).collect();
                path.dedup();
                let path = path.join(" -> ");
                Self {
                    description: match cause.operation {
                        Some(operation) => format!("{path} ({operation})"),
                        None => path,
                    },
                    location: cause.location,
                    certainty: cause.certainty,
                    advice: None,
                    blocking: cause.blocking,
                }
            }
            None => Self {
                description: name(owner),
                location: None,
                certainty: Certainty::Unknown,
                advice: None,
                blocking: false,
            },
        })
    }

    pub(crate) fn advise(
        &mut self,
        evaluator: &mut Evaluator<'_>,
        owner: FunctionId,
        node: usize,
        domains: &[Vec<(Scalar, String)>],
    ) {
        self.advice =
            evaluator
                .nonwaiting_argument(owner, node, domains)
                .map(|(position, value)| {
                    format!(
                        "passing {value} for argument {} selects a non-waiting path",
                        position + 1
                    )
                });
    }

    /// Instances of one call site report the same witness in every revision.
    fn order(&self) -> (u8, bool, bool, &str, Option<Span>) {
        let certainty = match self.certainty {
            Certainty::Proven => 0,
            Certainty::Bound => 1,
            Certainty::Unknown => 2,
        };
        (
            certainty,
            !self.blocking,
            self.location.is_none(),
            &self.description,
            self.location,
        )
    }
}

#[derive(Default)]
pub(crate) struct WaitJudgments {
    safe: HashSet<Span>,
    waiting: HashMap<Span, ArgumentWait>,
    by_unit: HashMap<UnitId, Vec<Span>>,
}

impl WaitJudgments {
    pub(crate) fn proves_safe(&self, span: Span) -> bool {
        self.safe.contains(&span)
    }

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
            if let Some(wait) = self.waiting.get(&span) {
                describe_argument_wait(diagnostic, wait);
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
        for (span, wait) in missing {
            let mut diagnostic = argument_wait(span, wait);
            crate::diagnostics::checking::Stage::Wait
                .stamp(std::slice::from_mut(&mut diagnostic), None);
            // These are whole-program judgments. A source-phase failure can
            // stop the cold pipeline before this pass, including lock order.
            diagnostic.production.final_only = true;
            diagnostics.push(diagnostic);
        }
        diagnostics
    }
}

pub(crate) const FUNCTION_VALUE_WAIT: &str =
    "cannot call a waiting function value while holding a Willow lock";
pub(crate) const FUNCTION_VALUE_HELP: &str = "call the function value outside the critical section";

/// The report of a waiting path selected by the arguments of a lock-held
/// call. An aborted template pass never reaches the judgments of the whole
/// program, so the unit's own pass must already use the final wording.
pub(crate) fn argument_wait(span: Span, wait: &ArgumentWait) -> Diagnostic {
    let mut diagnostic = Diagnostic::new(
        Severity::Error,
        ErrorCode::E2604,
        "cannot call a waiting helper while holding a Willow lock",
    )
    .with_label(Label::primary(span, ""));
    describe_argument_wait(&mut diagnostic, wait);
    diagnostic
}

/// Replaces the coarse witness of a lock-held call, which can describe a
/// branch excluded by the actual arguments, with the selected one.
pub(crate) fn describe_argument_wait(diagnostic: &mut Diagnostic, wait: &ArgumentWait) {
    use crate::diagnostics::label::LabelKind;
    let owner = &wait.description;
    // Always render the selected witness from the same facts. A cold check
    // may still carry a coarse typed diagnostic, while a retained check
    // reconstructs this report after replacing that diagnostic.
    for label in &mut diagnostic.labels {
        if label.kind == LabelKind::Primary {
            let effect = if wait.blocking {
                "may block the scheduler worker"
            } else {
                "may suspend or block"
            };
            label.message = format!("the argument-selected path through `{owner}` {effect}");
        }
    }
    diagnostic
        .labels
        .retain(|label| label.kind == LabelKind::Primary);
    if let Some(location) = wait.location {
        diagnostic.labels.push(Label::secondary(
            location,
            "the argument-selected path may wait here",
        ));
    }
    // The labels above replace the coarse cause, and every revision selects
    // its own path, so no producer has to reconstruct this one.
    diagnostic.production.origin = crate::diagnostics::checking::Origin::default();
    // The advice names the callee kind the message reports.
    let help = if diagnostic.message == FUNCTION_VALUE_WAIT {
        FUNCTION_VALUE_HELP
    } else {
        "move the helper call outside the critical section; Rust calls here require a current reviewed nonblocking declaration"
    };
    diagnostic.helps = vec![help.into()];
    diagnostic.notes.retain(|note| {
        !(note.starts_with("certainty:")
            || note.starts_with("argument-selected waiting path reaches")
            || note.starts_with("passing ") && note.ends_with("selects a non-waiting path"))
    });
    diagnostic
        .notes
        .push(format!("certainty: {}", wait.certainty.label()));
    diagnostic
        .notes
        .push(format!("argument-selected waiting path reaches `{owner}`"));
    diagnostic.notes.extend(wait.advice.clone());
}

/// Diagnostics name the source owner rather than process-local lambda IDs.
/// Local and completed programs use the same spelling, including body reuse.
pub(crate) fn callable_name(owner: FunctionId, source_owner: Option<FunctionId>) -> String {
    if owner.is_lambda() {
        source_owner.map_or_else(|| "closure".into(), |origin| format!("closure in {origin}"))
    } else {
        source_owner.unwrap_or(owner).to_string()
    }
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
        let nonwaiting = crate::semantic::wait_summary::nonwaiting::Certificate::new(
            &program.summaries,
            &program.opaque_owners,
        );
        let mut evaluator = crate::semantic::wait_summary::Evaluator::new(&program.summaries)
            .with_dispatch_unions(&program.dispatch_unions);
        let mut judgments = WaitJudgments::default();
        let mut site_counts = HashMap::new();
        for site in &program.sites {
            *site_counts.entry(site.span).or_insert(0usize) += 1;
        }
        for site in &program.sites {
            let independent = (site.independently_safe
                && !program.open_owners.contains_key(&site.owner))
                || nonwaiting.proves_safe(site.owner, site.node);
            let wait = (!independent)
                .then(|| ArgumentWait::judge(&mut evaluator, site.owner, site.node, &program.names))
                .flatten();
            if let Some(mut wait) = wait {
                judgments.safe.remove(&site.span);
                if site_counts[&site.span] == 1 {
                    wait.advise(&mut evaluator, site.owner, site.node, &site.advice_domains);
                }
                judgments
                    .waiting
                    .entry(site.span)
                    .and_modify(|current| {
                        if wait.order() < current.order() {
                            *current = wait.clone();
                        }
                    })
                    .or_insert(wait);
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
            "nonwaiting": nonwaiting.statistics(),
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
        let mut independent = HashMap::new();
        let mut opaque_owners = HashSet::new();
        let final_program = local.is_none();
        let mut dispatch_controls = dispatch::Controls::new();
        let mut unclassified = HashSet::new();
        while let Some((owner_unit, owner, bundle)) = pending.pop() {
            if !visited.insert((owner_unit, owner)) {
                continue;
            }
            let Some(source) = bundle.summaries.get(&owner) else {
                continue;
            };
            // Only captured bodies and checked declaration dispatches supply
            // complete equations. An empty placeholder may be a provisional
            // coarse proof; it cannot justify a new recursive absence proof.
            let declaration = match source.controls.get(source.entry) {
                Some(crate::semantic::wait_summary::Control::Dispatch { targets, .. }) => {
                    !targets.is_empty() && source.is_declaration_dispatch(targets)
                }
                _ => false,
            };
            if !bundle.anchors.contains_key(&owner) && !declaration {
                opaque_owners.insert(qualified(owner_unit, owner));
            }
            for site in bundle.sites.get(&owner).into_iter().flatten() {
                let mut site = site.clone();
                // A retained call site may have been safe before a callee was
                // edited. Revalidate the proof against this revision, sharing
                // each target lookup across all of its call sites.
                site.independently_safe &= !site.independent_targets.is_empty()
                    && site.independent_targets.iter().all(|&target| {
                        *independent.entry((owner_unit, target)).or_insert_with(|| {
                            let (unit, target) = self
                                .external_target(owner_unit, &target, &bundle.imports)
                                .unwrap_or((owner_unit, target));
                            // Parameterized callback effects are absent from
                            // coarse runtime facts. Revalidate with the same
                            // contract summary that establishes no-wait safety.
                            self.contract_summary(unit, target)
                                .is_some_and(|facts| !facts.intersects(super::LOCK_EFFECT_WAIT))
                        })
                    });
                site.owner = qualified(owner_unit, owner);
                if let Some(&(origin, anchor)) = bundle.anchors.get(&owner) {
                    relocate(owner_unit, origin, anchor, &mut site.span);
                }
                sites.push(site);
            }
            let mut summary = source.clone();
            if final_program {
                for (node, control) in summary.controls.iter_mut().enumerate() {
                    if !matches!(
                        control,
                        crate::semantic::wait_summary::Control::Dispatch { .. }
                    ) {
                        continue;
                    }
                    if let Some(kind) = bundle
                        .dispatch
                        .get(&owner)
                        .and_then(|controls| controls.get(&node))
                    {
                        dispatch_controls.insert(
                            (qualified(owner_unit, owner), node),
                            (owner_unit, kind.clone(), Arc::clone(&bundle.imports)),
                        );
                    } else {
                        unclassified.insert(qualified(owner_unit, owner));
                        *control = crate::semantic::wait_summary::Control::Wait;
                    }
                }
            }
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
            let name = callable_name(owner, source_owner);
            names.insert(qualified(owner_unit, owner), name);
            summaries.insert(qualified(owner_unit, owner), summary);
        }
        let (changed, dispatch_unions) = if final_program {
            let (complete, mut changed, dispatch_unions) =
                self.complete_wait_dispatch(&mut summaries, &mut names, &dispatch_controls);
            if !complete {
                opaque_owners.extend(summaries.keys().copied());
            }
            changed.extend(unclassified);
            (changed, dispatch_unions)
        } else {
            (HashSet::new(), HashSet::new())
        };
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
        let mut open_owners = crate::semantic::indirect_lock::close_reach(seeds, edges);
        opaque_owners.extend(open_owners.keys().copied());
        // A unit-local independent flag did not see consumer overrides. Only
        // the completed controls or their certificate can discharge it now.
        let changed = crate::semantic::indirect_lock::close_reach(
            changed.into_iter().map(|owner| (owner, 1)).collect(),
            summaries.iter().flat_map(|(&owner, summary)| {
                summary
                    .callable_dependencies()
                    .into_iter()
                    .map(move |target| (owner, target))
            }),
        );
        open_owners.extend(changed);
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
            opaque_owners,
            dispatch_unions,
        }
    }
}
