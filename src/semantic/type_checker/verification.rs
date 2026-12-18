//! Unit-level proof state. The checker supplies typed facts and receives diagnostics;
//! this service cannot resolve names, mutate body state, or re-enter the checker.
use super::{PanicBasis, PanicEvidence, PanicStatus, RuntimeChecks};
use crate::compiler_db::effects::{CallableIndex, EffectQueries, EffectWitness};
use crate::diagnostics::{Diagnostic, ErrorCode};
use crate::id_collections::IdMap;
use crate::module::UnitId;
use crate::parser::ast::{ExprId, Program};
use crate::semantic::effects::{EffectFacts, RuntimeEffects};
use crate::semantic::field_writes::FieldWrites;
use crate::semantic::ids::FunctionId;
use crate::semantic::intrinsics::BuiltinCalls;
use crate::semantic::verification::{Options, ProofCache, Verification};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

#[derive(Default)]
pub(crate) struct VerificationSession {
    options: Option<Options>,
    cache: ProofCache,
    reports: Verification,
    panic_evidence: HashMap<FunctionId, PanicEvidence>,
}

pub(super) struct Inputs<'a> {
    pub program: &'a Program,
    pub diagnostics: &'a [Diagnostic],
    pub expr_types: &'a IdMap<ExprId, crate::parser::ast::Type>,
    pub builtin_calls: &'a BuiltinCalls,
    pub writes: &'a FieldWrites,
    pub analysis_calls: &'a IdMap<ExprId, Option<FunctionId>>,
    pub effects: &'a Option<(Rc<EffectQueries>, UnitId)>,
    pub index: &'a CallableIndex,
}

impl VerificationSession {
    pub(crate) fn configure(&mut self, options: Options) {
        self.options = Some(options);
    }

    pub(crate) fn replace_cache(&mut self, cache: ProofCache) -> ProofCache {
        std::mem::replace(&mut self.cache, cache)
    }

    #[cfg(test)]
    pub(crate) fn reports(&self) -> &Verification {
        &self.reports
    }

    pub(crate) fn take_reports(&mut self) -> Verification {
        std::mem::take(&mut self.reports)
    }

    pub(crate) fn panic_evidence(&self) -> &HashMap<FunctionId, PanicEvidence> {
        &self.panic_evidence
    }

    pub(crate) fn verify_comparison(
        &mut self,
        program: &Program,
        options: &Options,
        prior_error: bool,
    ) -> Verification {
        crate::semantic::verification::verify_cached(program, options, prior_error, &mut self.cache)
    }

    pub(super) fn record_panic_evidence(
        &mut self,
        facts: &EffectFacts<EffectWitness>,
    ) -> HashSet<FunctionId> {
        // Runtime guards remain in generated code. A whole-function proof is
        // conditional on this entry's requires; callers without their own proof
        // must still account for those guards. Keep the exported lattice raw.
        let proven: HashMap<_, _> = self
            .reports
            .reports
            .iter()
            .filter(|r| r.status == crate::semantic::verification::Status::Proven)
            .map(|r| (FunctionId::free(&r.function), r))
            .collect();
        let panic = RuntimeEffects::MAY_PANIC.union(RuntimeEffects::MAY_CHECKED_PANIC);
        self.panic_evidence = facts
            .iter()
            .map(|(&id, summary)| {
                let report = proven.get(&id);
                let effect_only = !summary.intersects(panic);
                (
                    id,
                    PanicEvidence {
                        status: if effect_only || report.is_some() {
                            PanicStatus::Proven
                        } else {
                            PanicStatus::Unproven
                        },
                        basis: if effect_only {
                            PanicBasis::EffectAnalysis
                        } else if report.is_some() {
                            PanicBasis::SolverProof
                        } else {
                            PanicBasis::Unproven
                        },
                        runtime_checks: RuntimeChecks::Retained,
                        contract_digest: report.map(|r| r.contract_digest.clone()),
                        dependency_digests: report.map(|r| r.dependency_digests.clone()),
                    },
                )
            })
            .collect();
        proven.into_keys().collect()
    }

    /// Invalid input prevents proof admission, but does not establish that a
    /// particular effect was caused by that error. Only infrastructure failures
    /// establish an unavailable proof service; semantic blockers stay internal.
    pub(super) fn infrastructure_blocked_proofs(
        &self,
    ) -> HashMap<FunctionId, crate::diagnostics::diagnostic::DiagnosticCause> {
        self.reports
            .reports
            .iter()
            .filter_map(|r| {
                r.blocked_by
                    .filter(|cause| cause.code == ErrorCode::E2632)
                    .map(|cause| (FunctionId::free(&r.function), cause))
            })
            .collect()
    }

    pub(super) fn check(&mut self, input: Inputs<'_>) -> Vec<Diagnostic> {
        let options = self.options.clone().unwrap_or_default();
        let Inputs {
            program,
            diagnostics: prior,
            expr_types,
            builtin_calls,
            writes,
            analysis_calls,
            effects,
            index,
        } = input;
        let (diagnostics, verification) = if let Some((queries, unit)) = effects {
            let mut world = queries.proofs.borrow_mut();
            let targets = analysis_calls
                .iter()
                .filter_map(|(&expr, target)| {
                    let target = (*target)?;
                    let (owner, target) = queries
                        .external_target(*unit, &target, &index.imports)
                        .unwrap_or((*unit, target));
                    (target.owner().is_none()).then(|| (expr, world.name(owner, &target.name())))
                })
                .collect();
            let fields = (queries.retains_regions() || world.retained()).then_some(&queries.fields);
            world.check(
                *unit,
                program,
                prior,
                builtin_calls,
                expr_types,
                &targets,
                writes,
                fields,
                &options,
            )
        } else {
            crate::semantic::verification::check(
                program,
                prior,
                builtin_calls,
                expr_types,
                writes,
                &options,
                &mut self.cache,
            )
        };
        self.reports = verification;
        diagnostics
    }
}
