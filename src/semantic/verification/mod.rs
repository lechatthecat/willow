//! Fail-closed static verification over checked scalars and immutable data.
//! Mathematical integers model values; every finite-width operation has a
//! separate safety obligation. Summaries share helper bodies across call sites.
use crate::parser::ast::ExprKind;
mod cache;
mod context;
use context::ProofInputs;
use std::sync::Arc;
pub(crate) mod modular;
#[cfg(test)]
mod panic_effect_tests;
mod prior_errors;
#[cfg(test)]
mod recovery_tests;
#[cfg(test)]
mod task_tests;
#[cfg(test)]
thread_local! {
    static PROOF_RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static SOLVER_STARTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
pub mod comparison;
mod data;
pub(crate) use data::Models;
mod encode;
mod error;
#[cfg(test)]
mod heap_tests;
pub use cache::ProofCache;
use data::*;
use willow_abi::environment::Setting;
mod presentation;
pub(crate) mod service;
mod solver;
pub use presentation::{DisplayInput, Presentation};
#[cfg(test)]
mod tests;
use crate::diagnostics::{
    Diagnostic, ErrorCode, Label, Severity, Span, diagnostic::DiagnosticCause,
};
use crate::parser::ast::*;
use encode::*;
pub(crate) use error::FailureKind;
use error::{FunctionFailure, VerificationError, VerificationResult};
use serde::Serialize;
use sha2::{Digest, Sha256};
use solver::Answer;
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;

const PRELUDE: &str = "(define-fun wabs ((x Int)) Int (ite (< x 0) (- x) x))\n(define-fun wdiv ((x Int) (y Int)) Int (ite (= (< x 0) (< y 0)) (div (wabs x) (wabs y)) (- (div (wabs x) (wabs y)))))\n(define-fun wrem ((x Int) (y Int)) Int (- x (* y (wdiv x y))))\n";
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Status {
    Proven,
    Counterexample,
    VacuousPrecondition,
    Unknown,
    RuntimeChecked,
}
impl Status {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Proven => "PROVEN",
            Self::Counterexample => "COUNTEREXAMPLE",
            Self::VacuousPrecondition => "VACUOUS_PRECONDITION",
            Self::Unknown => "UNKNOWN",
            Self::RuntimeChecked => "RUNTIME_CHECKED",
        }
    }
}
#[derive(Debug, Clone, Serialize)]
pub struct Obligation {
    pub kind: String,
    pub solver_result: String,
    pub expected_solver_result: String,
    pub counterexample_candidate: Option<String>,
    pub presentation: Option<Presentation>,
}
#[derive(Debug, Clone, Serialize)]
pub struct InferredLoopAnnotations {
    pub location: Span,
    pub kind: &'static str,
    pub counter: String,
    pub captured_start: String,
    pub captured_end: String,
    /// `captured_start/end` are the once-evaluated range bounds, or 0 and
    /// the once-evaluated FrozenArray length. `counter` names the field above.
    pub invariant: &'static str,
    /// None means the user's variant is used instead. Arithmetic is checked i64.
    pub variant: Option<&'static str>,
}
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    #[serde(skip)]
    failure_kind: Option<FailureKind>,
    #[serde(skip)]
    proof_bytes: usize,
    #[serde(skip)]
    commands: std::ops::Range<usize>,
    /// Proof-admission provenance, not evidence that each reported effect is
    /// caused by this error. Effect diagnostics must establish their own cause.
    #[serde(skip)]
    pub(crate) blocked_by: Option<crate::diagnostics::diagnostic::DiagnosticCause>,
    pub purity: serde_json::Value,
    pub contract: serde_json::Value,
    pub specification_provenance: serde_json::Value,
    pub compiler_version: &'static str,
    pub solver_resource_limit: u64,
    pub dependency_digests: Vec<String>,
    pub schema: &'static str,
    pub function: String,
    /// Signature identity within the analyzed source; pair with its source path.
    pub declaration_id: String,
    pub location: Span,
    pub status: Status,
    pub model: &'static str,
    pub verified_scope: &'static str,
    pub analyzer_version: &'static str,
    pub solver_version: &'static str,
    pub solver_timeout_ms: u64,
    pub approval_status: &'static str,
    pub contract_digest: String,
    pub dependencies: Vec<String>,
    pub input_names: Vec<String>,
    pub input_symbols: std::collections::BTreeMap<String, String>,
    pub unknown_reasons: Vec<String>,
    pub obligations: Vec<Obligation>,
    pub vc_nodes: usize,
    pub inferred_loop_annotations: Vec<InferredLoopAnnotations>,
    pub inferred_frames: Vec<String>,
}
#[derive(Clone)]
pub struct Options {
    pub solver: PathBuf,
    pub timeout_ms: u64,
    pub resource_limit: u64,
    pub artifacts: Option<PathBuf>,
}
impl Default for Options {
    fn default() -> Self {
        if let Some(o) = service::options() {
            return o;
        }
        Self {
            solver: Setting::Z3
                .os()
                .map(PathBuf::from)
                .unwrap_or_else(|| "z3".into()),
            timeout_ms: willow_abi::settings::verification_timeout_ms(),
            resource_limit: willow_abi::settings::verification_resource_limit(),
            artifacts: Some(
                Setting::VerificationDir
                    .os()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| "target/willow-verification".into()),
            ),
        }
    }
}
fn valid_budget(options: &Options) -> bool {
    (1..=60_000).contains(&options.timeout_ms)
        && (1..=1_000_000_000).contains(&options.resource_limit)
}
#[derive(Default)]
pub struct Verification {
    pub reports: Vec<Report>,
    pub smt: String,
    pub artifact_error: Option<String>,
}
impl Verification {
    fn with_artifacts(
        mut self,
        options: &Options,
        origin: service::Origin,
        on_error: impl FnOnce(&VerificationError),
    ) -> Self {
        if let Err(cause) = service::write(&self, options, origin) {
            let error = FailureKind::Infrastructure.error(cause.to_string());
            on_error(&error);
            self.artifact_error = Some(error.message.into_owned());
        }
        self
    }
}

fn digest(text: &str) -> String {
    format!(
        "sha256:{}",
        Sha256::digest(text.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    )
}
fn report(f: &FunctionDecl, options: &Options) -> Report {
    Report {
        failure_kind: None,
        proof_bytes: 0,
        commands: 0..0,
        blocked_by: None,
        purity: serde_json::Value::Null,
        contract: serde_json::Value::Null,
        specification_provenance: serde_json::Value::Null,
        compiler_version: env!("CARGO_PKG_VERSION"),
        solver_resource_limit: options.resource_limit,
        dependency_digests: Vec::new(),
        schema: "willow.verification.v1",
        function: f.name.clone(),
        declaration_id: digest(&comparison::signature(f).to_string()),
        location: f.span,
        status: Status::Unknown,
        model: "checked-i64",
        verified_scope: if has(f, EffectContractKind::VerificationHeap) {
            "owned record frames, scalar local lock invariants, checked values and annotated loops"
        } else {
            "checked scalars, byte strings, immutable data, bounded quantifiers and annotated loops"
        },
        analyzer_version: "6",
        solver_version: solver::VERSION,
        solver_timeout_ms: options.timeout_ms,
        approval_status: "UNVERIFIED",
        contract_digest: comparison::contract_digest(f),
        dependencies: Vec::new(),
        input_symbols: std::collections::BTreeMap::new(),
        input_names: f.params.iter().map(|p| p.name.clone()).collect(),
        unknown_reasons: Vec::new(),
        obligations: Vec::new(),
        vc_nodes: 0,
        inferred_loop_annotations: Vec::new(),
        inferred_frames: Vec::new(),
    }
}

pub(crate) fn check(
    program: &Program,
    previous: &[Diagnostic],
    calls: &crate::semantic::intrinsics::BuiltinCalls,
    expr_types: &crate::id_collections::IdMap<ExprId, Type>,
    writes: &crate::semantic::field_writes::FieldWrites,
    options: &Options,
    cache: &mut ProofCache,
) -> (Vec<Diagnostic>, Verification) {
    check_with_data(
        program,
        previous,
        options,
        cache,
        &DataTypes {
            calls: Some(calls),
            ..if program
                .items
                .iter()
                .any(|i| matches!(i,Item::Function(f) if has(f,EffectContractKind::Verified)))
            {
                DataTypes::for_proofs(
                    program,
                    &data::Catalog::capture(program, writes),
                    Some(expr_types),
                    None,
                    Vec::new(),
                )
            } else {
                DataTypes::default()
            }
        },
        None,
    )
}
fn check_with_data(
    program: &Program,
    previous: &[Diagnostic],
    options: &Options,
    cache: &mut ProofCache,
    data: &DataTypes,
    world: Option<&mut modular::World>,
) -> (Vec<Diagnostic>, Verification) {
    let mut diagnostics = Vec::new();
    let prior = prior_errors::PriorErrors::new(program, previous);
    // Methods are outside V1, including interface declarations without bodies.
    for item in &program.items {
        let attrs: Vec<_> = match item {
            Item::Class(c) => c.methods.iter().flat_map(|m| &m.effect_contracts).collect(),
            Item::Interface(i) => i.methods.iter().flat_map(|m| &m.effect_contracts).collect(),
            _ => Vec::new(),
        };
        for a in attrs
            .into_iter()
            .filter(|a| !prior.any() && a.kind == EffectContractKind::Verified)
        {
            diagnostics.push(diagnostic(
                FailureKind::Unsupported,
                a.span,
                "UNKNOWN: @verified V1 requires a top-level scalar function",
            ));
        }
    }
    if world.is_none()
        && !program
            .items
            .iter()
            .any(|i| matches!(i, Item::Function(f) if has(f,EffectContractKind::Verified)))
    {
        return (diagnostics, Verification::default());
    }
    let anchor = program
        .items
        .iter()
        .find_map(|i| match i {
            Item::Function(f) => Some(f.span),
            _ => None,
        })
        .unwrap_or_else(Span::dummy);
    let origin = world
        .as_ref()
        .map_or_else(Default::default, |world| service::Origin {
            unit: world.unit.unwrap_or(crate::module::UnitId::ENTRY).0,
            fragment: world.retained(),
            anchor: Some(anchor),
        });
    let verification = verify_with_data(program, options, &prior, cache, data, world);
    for r in &verification.reports {
        if let Some(failure) = r.failure_kind
            && r.blocked_by
                .is_none_or(|cause| cause == failure_cause(r, failure))
            && !prior.blocks(&r.function)
        {
            let detail = r.unknown_reasons.first().cloned().unwrap_or_else(|| {
                r.obligations
                    .last()
                    .map(|o| {
                        format!(
                            "{}: {}{}",
                            o.kind,
                            o.solver_result,
                            o.presentation
                                .as_ref()
                                .filter(|m| m.evidence == "CANDIDATE")
                                .map(|m| format!("; candidate inputs {}", m.text()))
                                .unwrap_or_default()
                        )
                    })
                    .unwrap_or_default()
            });
            let mut error = diagnostic(
                failure,
                failure_cause(r, failure).span,
                &format!(
                    "@verified `{}`: {}: {detail}",
                    r.function,
                    r.status.as_str()
                ),
            );
            if let Some(kind) = r
                .obligations
                .last()
                .and_then(|o| o.presentation.as_ref())
                .and_then(|p| p.obligation.as_ref())
            {
                error.labels[0].message = format!("failed {kind}");
            }
            let local = r.function.rsplit("::").next().expect("verification owner");
            diagnostics
                .push(error.with_contract_owner(crate::semantic::ids::FunctionId::free(local)));
        }
    }
    let verification = verification.with_artifacts(options, origin, |error| {
        diagnostics.push(artifact_diagnostic(anchor, &error.message));
    });
    (diagnostics, verification)
}
fn artifact_diagnostic(span: Span, message: &str) -> Diagnostic {
    diagnostic(
        FailureKind::Infrastructure,
        span,
        &format!("UNKNOWN: cannot save verification artifacts: {message}"),
    )
}
/// Use the same location for provenance and the diagnostic it identifies.
fn failure_cause(report: &Report, failure: FailureKind) -> DiagnosticCause {
    DiagnosticCause {
        code: failure.code(),
        span: report
            .obligations
            .last()
            .and_then(|o| o.presentation.as_ref())
            .and_then(|p| p.location)
            .unwrap_or(report.location),
    }
}

fn diagnostic(kind: FailureKind, span: Span, message: &str) -> Diagnostic {
    let mut diagnostic = Diagnostic::new(Severity::Error, kind.code(), message).with_label(Label::primary(span,"static verification failed")).with_help("check the failed obligation and candidate inputs; UNKNOWN is not a proof; replay saved SMT with the pinned Z3 version");
    diagnostic.production.verification = Some(kind);
    // Template recovery can report effect diagnostics, but never runs
    // static verification. Preserve this distinction on staged results.
    diagnostic.production.final_only = true;
    diagnostic
}

/// Caller must complete type, purity and transfer/loan checking first.
/// `prior_error` prevents unchecked or invalid declarations from acquiring proof.
pub fn verify(program: &Program, options: &Options, prior_error: bool) -> Verification {
    verify_cached(program, options, prior_error, &mut ProofCache::default())
}

pub fn verify_cached(
    program: &Program,
    options: &Options,
    prior_error: bool,
    cache: &mut ProofCache,
) -> Verification {
    let _standalone = service::Scope::current()
        .is_none()
        .then(service::Scope::begin);
    let writes = crate::semantic::field_writes::FieldWrites::from_program(program);
    verify_with_data(
        program,
        options,
        &prior_errors::PriorErrors::all(prior_error),
        cache,
        &DataTypes::new(program, &writes),
        None,
    )
    .with_artifacts(options, Default::default(), |_| {})
}
#[expect(
    clippy::too_many_lines,
    reason = "topological proof scheduling keeps failure provenance, imported declarations and cache admission in one state transition"
)]
fn verify_with_data(
    program: &Program,
    options: &Options,
    prior: &prior_errors::PriorErrors,
    cache: &mut ProofCache,
    data: &DataTypes,
    mut world: Option<&mut modular::World>,
) -> Verification {
    let imported = &data.imports;
    let imported_len = imported.len();
    let functions: Vec<_> = imported
        .iter()
        .map(|e| &e.function)
        .chain(program.items.iter().filter_map(|i| {
            if let Item::Function(f) = i {
                Some(f)
            } else {
                None
            }
        }))
        .collect();
    let mut names: HashMap<_, _> = functions
        .iter()
        .enumerate()
        .map(|(i, f)| (f.name.as_str(), i))
        .collect();
    // Source-local constants and direct calls retain their lexical spelling;
    // imported stubs never contribute unqualified aliases.
    if world.is_some() {
        for (i, f) in functions.iter().enumerate().skip(imported_len) {
            if let Some((_, local)) = f.name.rsplit_once("::") {
                names.insert(local, i);
            }
        }
    }
    let edges: Vec<_> = functions
        .iter()
        .enumerate()
        .map(|(i, f)| {
            if i < imported_len {
                BTreeSet::new()
            } else {
                encode::resolved_edges(f, &names, data.targets)
            }
        })
        .collect();
    let roots: Vec<_> = functions
        .iter()
        .enumerate()
        .filter_map(|(i, f)| {
            (i >= imported_len
                && (has(f, EffectContractKind::Verified)
                    || (world.is_some() && has(f, EffectContractKind::Pure))))
            .then_some(i)
        })
        .collect();
    let mut schedule = service::Scope::current().map(|s| s.schedule(functions.len(), &roots));
    // Iterative DFS gives one shared topological ordering and rejects cycles.
    let mut colors = vec![0; functions.len()];
    colors[..imported_len].fill(2);
    let mut order = Vec::new();
    let mut cyclic = BTreeSet::new();
    for &root in &roots {
        if colors[root] != 0 {
            continue;
        }
        let mut stack = vec![(root, false)];
        while let Some((id, exit)) = stack.pop() {
            if exit {
                colors[id] = 2;
                order.push(id);
                continue;
            }
            if colors[id] == 2 {
                continue;
            }
            if colors[id] == 1 {
                cyclic.insert(id);
                continue;
            }
            colors[id] = 1;
            stack.push((id, true));
            for &dep in edges[id].iter().rev() {
                if colors[dep] == 1 {
                    cyclic.insert(dep);
                    cyclic.insert(id);
                } else if colors[dep] == 0 {
                    stack.push((dep, false));
                }
            }
        }
    }
    let mut reports = Vec::new();
    let mut inputs = ProofInputs::default();
    #[derive(Clone, Copy)]
    enum FunctionState {
        Pending,
        Valid,
        Failed(usize),
    }
    let mut states = vec![FunctionState::Pending; functions.len()];
    let mut blocked: Vec<_> = functions.iter().map(|f| prior.cause(&f.name)).collect();
    let mut failures = Vec::new();
    let mut issued_failures = 0;
    let mut retained_bytes = 0;
    let mut rendered_bytes = 0;
    let mut engine = Engine {
        session: None,
        reserved: world.as_deref().map_or(0, |w| w.reserved_bytes(program)),
        pending: ProofCache::default(),
    };
    for (id, export) in imported.iter().enumerate() {
        blocked[id] = export.blocked_by;
        match &export.error {
            Some(error) => {
                states[id] = FunctionState::Failed(failures.len());
                failures.push(Arc::clone(error));
            }
            None => {
                inputs.add(Arc::clone(export));
                states[id] = FunctionState::Valid;
            }
        }
    }
    let proof = ProofContext {
        functions: &functions,
        names: &names,
        data,
        options,
        edges: &edges,
    };
    let mut recursive_receipts = Vec::new();
    for id in order {
        let f = functions[id];
        let verified = has(f, EffectContractKind::Verified);
        // The DFS visits ordinary helpers for diagnostic causes. They have
        // no proof export and must not become reusable assumptions.
        let mut publisher = world
            .as_deref_mut()
            .filter(|_| verified || has(f, EffectContractKind::Pure));
        let mut r = report(f, options);
        if let Some(version) = data.identities.get(&f.name) {
            r.contract_digest = digest(&(r.contract_digest + version));
        }
        r.dependencies = edges[id]
            .iter()
            .map(|i| functions[*i].name.clone())
            .collect();
        // Reuse this canonical ordering for reports, cache keys and exports.
        r.dependencies.sort_unstable();
        // Reuse the existing dependency schedule: no per-caller graph walk.
        blocked[id] = blocked[id].or_else(|| {
            edges[id].iter().find_map(|&dep| {
                #[cfg(test)]
                prior_errors::EDGES.with(|n| n.set(n.get() + 1));
                blocked[dep]
            })
        });
        r.blocked_by = blocked[id];
        let before = engine.position();
        let start = engine.transcript_len();
        let result = if prior.blocks(&f.name) || blocked[id].is_some() {
            let reason = if blocked[id].is_some_and(|cause| cause.code == ErrorCode::E2632) {
                "verification infrastructure failed in a dependency"
            } else {
                "type or purity checking failed"
            };
            Err(FailureKind::Unsupported.error(reason).into())
        } else if verified
            && !has(f, EffectContractKind::Pure)
            && !has(f, EffectContractKind::VerificationHeap)
        {
            Err(FailureKind::Unsupported
                .error("@verified requires @pure")
                .into())
        } else if cyclic.contains(&id) {
            Err(FailureKind::Unsupported
                .error("recursive call graph outside V1")
                .into())
        } else if let Some(failure) = edges[id].iter().find_map(|&dep| {
            let name = functions[dep].name.as_str();
            match states[dep] {
                FunctionState::Valid => None,
                FunctionState::Failed(cause) => {
                    Some(FunctionFailure::dependency(name, &failures[cause]))
                }
                FunctionState::Pending => Some(
                    FailureKind::Unsupported
                        .error(format!(
                            "dependency `{name}` is unverified: recursive dependency"
                        ))
                        .into(),
                ),
            }
        }) {
            Err(failure)
        } else {
            proof
                .verify_function(
                    id,
                    &mut r,
                    &mut engine,
                    cache,
                    &mut inputs,
                    publisher.as_deref_mut(),
                )
                .map_err(FunctionFailure::from)
        };
        r.commands = start..engine.transcript_len();
        if r.proof_bytes == 0 {
            r.proof_bytes = engine.position() - before;
        }
        match result {
            Ok(()) => states[id] = FunctionState::Valid,
            Err(error) => {
                // Infrastructure failures are proof blockers too. Establish the
                // emitted root before exporting or processing dependent proofs.
                // The root report still emits E2632; its dependents reuse it.
                let infrastructure = matches!(error.kind(), FailureKind::Infrastructure);
                if infrastructure {
                    blocked[id] = Some(failure_cause(&r, error.kind()));
                    r.blocked_by = blocked[id];
                }
                let error = Arc::new(error);
                if let Some(world) = publisher.as_deref_mut() {
                    issued_failures += 1;
                    retained_bytes += error.retained_bytes();
                    world.fail(f, Arc::clone(&error), blocked[id]);
                }
                if verified || infrastructure {
                    let kind = error.kind();
                    r.failure_kind = Some(kind);
                    r.status = kind.status();
                    if r.status == Status::Unknown {
                        let message = error.message();
                        rendered_bytes += message.len();
                        r.unknown_reasons.push(message);
                    }
                }
                states[id] = FunctionState::Failed(failures.len());
                failures.push(error);
            }
        }
        if let Some(world) = publisher {
            // A back edge must read the output of this solve, even for
            // unsupported recursion. Other inputs are already final in
            // postorder and need no staging or additional report storage.
            if cyclic.contains(&id) {
                recursive_receipts.push((id, r.clone()));
            } else {
                world.discharge(f, &r, data);
            }
        }
        if let Some(phase) = &mut schedule {
            phase.discharge(id);
        }
        if verified || matches!(r.failure_kind, Some(FailureKind::Infrastructure)) {
            reports.push(r);
        }
    }
    if let Some(world) = world {
        for (id, r) in recursive_receipts {
            world.discharge(functions[id], &r, data);
        }
    }
    for f in &functions[imported_len..] {
        if !has(f, EffectContractKind::Verified)
            && (!f.requires.is_empty() || !f.ensures.is_empty())
        {
            let mut r = report(f, options);
            r.status = Status::RuntimeChecked;
            reports.push(r);
        }
    }
    for r in &mut reports {
        let f = functions[names[r.function.as_str()]];
        let requires: Vec<_> = f.requires.iter().map(contract_text).collect();
        let ensures: Vec<_> = f.ensures.iter().map(contract_text).collect();
        r.purity = serde_json::json!({"status": if has(f,EffectContractKind::Pure) && !prior.blocks(&f.name) && r.blocked_by.is_none_or(|cause| cause.code == ErrorCode::E2632) {"PROVEN"} else {"UNKNOWN"}, "assumptions": [], "witnesses": []});
        r.contract = serde_json::json!({"status":r.status,"requires":requires,"ensures":ensures,"verified_scope":r.verified_scope,"model":r.model,"unknown_reasons":r.unknown_reasons,"assumptions":r.dependencies});
        r.specification_provenance = serde_json::json!({"declared_origin":"developer","approval_status":"UNVERIFIED","approval_evidence":null,"contract_digest":r.contract_digest});
    }
    crate::query_stats::query_cache(|| {
        serde_json::json!({"verification_data":{
            "types":data.visits,"root_subscriptions":data.roots.values().map(Vec::len).sum::<usize>(), "type_edges":data.type_edges, "field_edges":data.field_edges,
            "definition_bytes":data.definitions.len()+inputs.definition_bytes, "datatype_bytes":inputs.datatype_bytes,
            "context_bytes":inputs.context_bytes,
            "contexts":inputs.contexts, "context_edges":inputs.edges,
            "failure_nodes":issued_failures, "failure_bytes":retained_bytes, "rendered_bytes":rendered_bytes
        }})
        .to_string()
    });
    reports.sort_by_key(|r| (r.location.file_id.0, r.location.start));
    if let Some(phase) = schedule {
        phase.finish();
    }
    let mut smt = String::new();
    if let Some(Ok(s)) = &mut engine.session {
        smt = s.take_transcript();
        // Only fully proven owners were staged. An unrelated blocked
        // declaration does not invalidate independent successful proofs.
        if s.healthy() && service::Scope::current().is_none_or(|s| s.receipt().usable()) {
            cache.commit(engine.pending);
        }
    }
    Verification {
        reports,
        smt,
        artifact_error: None,
    }
}

struct Engine {
    session: Option<VerificationResult<solver::Solver>>,
    reserved: usize,
    pending: ProofCache,
}
impl Engine {
    fn open(&mut self, options: &Options) -> VerificationResult<&mut solver::Solver> {
        self.session
            .get_or_insert_with(|| {
                #[cfg(test)]
                SOLVER_STARTS.with(|n| n.set(n.get() + 1));
                let mut solver = solver::Solver::start(options)?;
                solver.reserve(self.reserved);
                Ok(solver)
            })
            .as_mut()
            .map_err(|e| e.clone())
    }

    fn transcript_len(&self) -> usize {
        self.session
            .as_ref()
            .and_then(|v| v.as_ref().ok())
            .map_or(0, solver::Solver::transcript_len)
    }
    fn position(&self) -> usize {
        self.session
            .as_ref()
            .and_then(|v| v.as_ref().ok())
            .map_or_else(
                || solver::session_bytes(self.reserved),
                solver::Solver::position,
            )
    }
}

/// Shared immutable inputs for each proof in the topological schedule.
struct ProofContext<'a> {
    functions: &'a [&'a FunctionDecl],
    names: &'a HashMap<&'a str, usize>,
    data: &'a DataTypes<'a>,
    options: &'a Options,
    edges: &'a [BTreeSet<usize>],
}

fn verification_conditions(
    domain: &str,
    call: impl Fn(&str) -> String,
) -> [(&'static str, String, Answer); 5] {
    [
        (
            "requires safety",
            format!(
                "(and {domain} {} (not {}))",
                call("pre_assume"),
                call("pre_safe")
            ),
            Answer::Unsat,
        ),
        (
            "requires satisfiability",
            format!("(and {domain} {} {})", call("pre_assume"), call("pre")),
            Answer::Sat,
        ),
        (
            "body safety and termination",
            format!(
                "(and {domain} {} {} (not {}))",
                call("pre"),
                call("assume"),
                call("safe")
            ),
            Answer::Unsat,
        ),
        (
            "ensures safety",
            format!(
                "(and {domain} {} {} (not {}))",
                call("pre"),
                call("assume"),
                call("post_safe")
            ),
            Answer::Unsat,
        ),
        (
            "ensures truth",
            format!(
                "(and {domain} {} {} (not {}))",
                call("pre"),
                call("assume"),
                call("post")
            ),
            Answer::Unsat,
        ),
    ]
}

impl ProofContext<'_> {
    fn export(
        &self,
        f: &FunctionDecl,
        summary: &Summary,
        r: &Report,
        verified: bool,
    ) -> Arc<modular::Export> {
        let exported_edges = if verified {
            &summary.contract_dependencies
        } else {
            &summary.dependencies
        };
        let exported_dependencies: Vec<_> = r
            .dependencies
            .iter()
            .zip(&r.dependency_digests)
            .filter(|(name, _)| exported_edges.contains(&self.names[name.as_str()]))
            .map(|(name, version)| (name.as_str(), version.as_str()))
            .collect();
        let exported_digest = digest(&serde_json::json!({
            "models": if verified {self.data.public.get(&f.name)} else {self.data.identities.get(&f.name)},
            "definitions": if verified { &summary.contract_definitions } else { &summary.definitions },
            "dependencies": exported_dependencies,
        }).to_string());
        Arc::new(modular::Export::new(
            f,
            summary,
            exported_digest,
            exported_dependencies
                .iter()
                .map(|(name, _)| (*name).to_owned())
                .collect(),
            self.data,
        ))
    }

    fn verify_function(
        &self,
        id: usize,
        r: &mut Report,
        engine: &mut Engine,
        cache: &mut ProofCache,
        inputs: &mut ProofInputs,
        world: Option<&mut modular::World>,
    ) -> VerificationResult<()> {
        let Self {
            functions,
            names,
            data,
            options,
            edges,
        } = *self;
        let f = functions[id];
        let verified = has(f, EffectContractKind::Verified);
        let summary = encode(id, functions, names, data)?;
        r.vc_nodes = summary.nodes;
        r.dependency_digests = r
            .dependencies
            .iter()
            .map(|name| Ok(inputs.get(name)?.digest.clone()))
            .collect::<VerificationResult<_>>()?;
        let export = self.export(f, &summary, r, verified);
        if summary.dependencies != edges[id] {
            return Err(FailureKind::Infrastructure.error("unresolved call dependency"));
        }
        if !verified {
            inputs.add(Arc::clone(&export));
            if let Some(world) = world {
                world.insert(export);
            }
            return Ok(());
        }
        let scope = service::Scope::current();
        if scope.as_ref().is_some_and(service::Scope::deferred) {
            return Err(FailureKind::Infrastructure
                .error("verification deferred until source checking completes"));
        }
        let s = engine.open(options)?;
        let symbol = symbol(f);
        // A comparison can share exact obligations within one invocation.
        // A later compiler request must execute its own obligations.
        let cache_key = scope.as_ref().map(|request| {
            cache::identity(
                &summary,
                &r.dependencies,
                &r.dependency_digests,
                f,
                options,
                request.invocation(),
            )
        });
        r.inferred_loop_annotations = summary.inferred_loop_annotations;
        r.inferred_frames = summary.inferred_frames;
        let cached = cache_key.as_ref().and_then(|key| cache.get(&f.name, key));
        let cache_hit = cached.is_some();
        let fresh = inputs.begin(s, options, data, r, &summary.definitions, cache_hit)?;
        let mut args = Vec::new();
        let mut domain = vec!["true".to_string()];
        for (i, p) in f.params.iter().enumerate() {
            let name = format!("a{symbol}_{i}");
            let ty = sort(&p.ty)?;
            let declaration = format!("(declare-const {name} {ty})\n");
            if fresh {
                s.exchange(&declaration)?;
            } else {
                s.charge(declaration.len())?;
            }
            domain.push(data::domain(&p.ty, &name));
            r.input_symbols.insert(name.clone(), p.name.clone());
            args.push(name);
        }
        let mut model_symbols = args.clone();
        model_symbols.extend(summary.loop_symbols.keys().cloned());
        r.input_symbols.extend(summary.loop_symbols.clone());
        let domain = format!("(and {})", domain.join(" "));
        let call = |suffix: &str| application(&format!("f{symbol}_{suffix}"), &args);
        let start = s.position();
        if let Some((obligations, cost)) = cached {
            s.cached_obligations(start, cost)?;
            r.obligations = obligations;
        } else {
            #[cfg(test)]
            PROOF_RUNS.with(|n| n.set(n.get() + 1));
            for (kind, formula, want) in verification_conditions(&domain, call) {
                let phase = match kind {
                    "requires safety" => "pre_safe",
                    "body safety and termination" => "safe",
                    "ensures safety" => "post_safe",
                    _ => "post",
                };
                let (answer, model, presentation) = s.query_detailed(
                    &formula,
                    if want == Answer::Unsat {
                        &model_symbols
                    } else {
                        &[]
                    },
                    |solver| {
                        Ok((want == Answer::Unsat).then(|| {
                            presentation::capture(
                                solver,
                                data,
                                f,
                                &args,
                                &summary.sites,
                                phase,
                                &summary.observations,
                            )
                        }))
                    },
                )?;
                r.obligations.push(Obligation {
                    kind: kind.into(),
                    solver_result: answer.as_str().into(),
                    expected_solver_result: want.as_str().into(),
                    counterexample_candidate: if answer != want { model } else { None },
                    presentation: if answer == Answer::Unsat && want == Answer::Sat {
                        Some(Presentation::vacuous(summary.precondition_location))
                    } else {
                        presentation
                    },
                });
                if answer != want {
                    return Err(match answer {
                        Answer::Unknown => FailureKind::Infrastructure
                            .error("solver returned UNKNOWN (timeout or incomplete theory)"),
                        Answer::Unsat => {
                            FailureKind::VacuousPrecondition.error(format!("failed {kind}"))
                        }
                        Answer::Sat => FailureKind::Counterexample.error(format!("failed {kind}")),
                    });
                }
            }
        }
        // Publish the abstract contract only after all obligations pass.
        inputs.add(Arc::clone(&export));
        if let Some(world) = world {
            world.insert(export);
        }
        r.status = Status::Proven;
        if !cache_hit && let Some(cache_key) = cache_key {
            let cost = s.position() - start;
            engine
                .pending
                .insert(f.name.clone(), cache_key, r.obligations.clone(), cost);
        }
        Ok(())
    }
}

fn contract_text(expr: &Expr) -> String {
    enum Part<'a> {
        Expr(&'a Expr),
        Text(String),
    }
    let mut stack = vec![Part::Expr(expr)];
    let mut output = String::new();
    while let Some(part) = stack.pop() {
        match part {
            Part::Text(text) => output.push_str(&text),
            Part::Expr(expr) => match expr {
                Expr {
                    kind: ExprKind::Integer { value: n },
                    ..
                } => output.push_str(&n.to_string()),
                Expr {
                    kind: ExprKind::Bool { value: b },
                    ..
                } => output.push_str(&b.to_string()),
                Expr {
                    kind: ExprKind::Var { name: n },
                    ..
                } => output.push_str(n),
                Expr {
                    kind: ExprKind::Binary { data: b },
                    ..
                } => {
                    stack.push(Part::Text(")".into()));
                    stack.push(Part::Expr(&b.rhs));
                    stack.push(Part::Text(format!(" {} ", b.op.symbol())));
                    stack.push(Part::Expr(&b.lhs));
                    stack.push(Part::Text("(".into()));
                }
                Expr {
                    kind: ExprKind::Unary { data: u },
                    ..
                } => {
                    stack.push(Part::Text(")".into()));
                    stack.push(Part::Expr(&u.expr));
                    stack.push(Part::Text(
                        if u.op == UnaryOp::Neg { "(-" } else { "(!" }.into(),
                    ));
                }
                Expr {
                    kind: ExprKind::Ternary { data: t },
                    ..
                } => {
                    stack.push(Part::Text(")".into()));
                    stack.push(Part::Expr(&t.else_expr));
                    stack.push(Part::Text(" : ".into()));
                    stack.push(Part::Expr(&t.then_expr));
                    stack.push(Part::Text(" ? ".into()));
                    stack.push(Part::Expr(&t.condition));
                    stack.push(Part::Text("(".into()));
                }
                Expr {
                    kind: ExprKind::FieldAccess { object, field },
                    ..
                } => {
                    stack.push(Part::Text(format!(").{field}")));
                    stack.push(Part::Expr(object));
                    stack.push(Part::Text("(".into()));
                }
                Expr {
                    kind: ExprKind::Index { array, index },
                    ..
                } => {
                    stack.push(Part::Text("]".into()));
                    stack.push(Part::Expr(index));
                    stack.push(Part::Text("[".into()));
                    stack.push(Part::Expr(array));
                }
                Expr {
                    kind: ExprKind::MethodCall { data: call },
                    ..
                } => {
                    stack.push(Part::Text(")".into()));
                    for (i, arg) in call.args.iter().enumerate().rev() {
                        stack.push(Part::Expr(&arg.expr));
                        if i > 0 {
                            stack.push(Part::Text(", ".into()));
                        }
                    }
                    stack.push(Part::Text(format!(").{}(", call.method)));
                    stack.push(Part::Expr(&call.object));
                    stack.push(Part::Text("(".into()));
                }
                Expr {
                    kind: ExprKind::Call { data: call },
                    ..
                } => {
                    stack.push(Part::Text(")".into()));
                    for (i, arg) in call.args.iter().enumerate().rev() {
                        stack.push(Part::Expr(&arg.expr));
                        if i > 0 {
                            stack.push(Part::Text(", ".into()));
                        }
                    }
                    stack.push(Part::Text(format!("{}(", call.callee)));
                }
                Expr {
                    kind: ExprKind::Lambda { data: lambda },
                    ..
                } if matches!(lambda.body, LambdaBody::Expr(_)) => {
                    let LambdaBody::Expr(body) = &lambda.body else {
                        unreachable!()
                    };
                    stack.push(Part::Expr(body));
                    stack.push(Part::Text(format!(
                        "|{}| ",
                        lambda
                            .params
                            .iter()
                            .map(|p| p.name.clone())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )));
                }
                Expr {
                    kind: ExprKind::Match { data: m },
                    ..
                } if m.arms.iter().all(|a| matches!(a.body, MatchBody::Expr(_))) => {
                    stack.push(Part::Text(" }".into()));
                    for arm in m.arms.iter().rev() {
                        stack.push(Part::Text(", ".into()));
                        let MatchBody::Expr(body) = &arm.body else {
                            unreachable!()
                        };
                        stack.push(Part::Expr(body));
                        stack.push(Part::Text(" => ".into()));
                        for (i, guard) in arm.guard.iter().enumerate().rev() {
                            stack.push(Part::Expr(guard.expr()));
                            if let Guard::Let(step) = guard {
                                stack.push(Part::Text(format!("let {} = ", step.pattern)));
                            }
                            stack.push(Part::Text(if i == 0 { " if " } else { " && " }.into()));
                        }
                        stack.push(Part::Text(arm.pattern.to_string()));
                    }
                    stack.push(Part::Text(" { ".into()));
                    stack.push(Part::Expr(&m.scrutinee));
                    stack.push(Part::Text("match ".into()));
                }
                _ => output.push_str(&comparison::canonical(expr).to_string()),
            },
        }
    }
    output
}

#[cfg(test)]
mod loop_tests;

#[cfg(test)]
mod data_tests;

#[cfg(test)]
mod inferred_loop_tests;

#[cfg(test)]
mod string_tests;

#[cfg(test)]
mod diagnostic_tests;
