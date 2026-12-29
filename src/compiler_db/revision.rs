//! Revision reuse for the existing CompilerDb typed-body queries. Declarations
//! are rebuilt; unchanged parsed syntax preserves its identities.
use super::*;
use crate::{CompilerSession, Frontend, ai, diagnostics, module};
use std::collections::{HashMap, HashSet};

/// One accepted frontend, replaced only after analysis succeeds. Dropping this
/// value releases its query tables and temporary artifact pack.
#[derive(Default)]
pub struct AnalysisRevision {
    symbols: crate::semantic::ids::SymbolInterner,
    frontend: Option<Frontend>,
    proof_service: Option<crate::semantic::verification::service::Receipt>,
    pub(crate) snapshot_state: ai::VerificationSnapshotState,
    pub(crate) verification_capture: Option<ai::verify::semantic_diff::Capture>,
    tracked: tracked::TrackedQueryTable,
    syntax: std::rc::Rc<std::cell::RefCell<incremental::SyntaxQueries>>,
    pub incremental_stats: serde_json::Value,
    pub typechecks: usize,
    pub(crate) changed_bodies: HashSet<crate::parser::ast::BodyId>,
    pub reused_bodies: usize,
    pub retained_artifact_bytes: u64,
    pub input_visits: usize,
    pub invalidation_visits: usize,
    pub signature_edges: usize,
    pub distinct_signatures: usize,
}

impl AnalysisRevision {
    pub fn analyze(
        &mut self,
        session: CompilerSession<'_>,
        emitter: &mut dyn diagnostics::DiagnosticEmitter,
    ) -> Result<ai::Snapshot> {
        self.analyze_bounded(session, emitter, 128 * 1024 * 1024)
    }

    fn analyze_bounded(
        &mut self,
        session: CompilerSession<'_>,
        emitter: &mut dyn diagnostics::DiagnosticEmitter,
        artifact_limit: u64,
    ) -> Result<ai::Snapshot> {
        self.analyze_policy(session, emitter, artifact_limit, false)
    }

    /// Read-only verification policy with retained compiler state.
    pub fn analyze_verification(
        &mut self,
        session: CompilerSession<'_>,
        emitter: &mut dyn diagnostics::DiagnosticEmitter,
    ) -> Result<ai::Snapshot> {
        self.analyze_policy(session, emitter, 128 * 1024 * 1024, true)
    }

    fn analyze_policy(
        &mut self,
        session: CompilerSession<'_>,
        emitter: &mut dyn diagnostics::DiagnosticEmitter,
        artifact_limit: u64,
        verification: bool,
    ) -> Result<ai::Snapshot> {
        match self.analyze_policy_update(session, emitter, artifact_limit, verification, false)? {
            ai::SnapshotOutcome::Done(ai::VerificationSnapshotUpdate::Full(snapshot)) => {
                Ok(snapshot)
            }
            _ => unreachable!("full analysis policy"),
        }
    }

    pub(crate) fn analyze_verification_delta(
        &mut self,
        session: CompilerSession<'_>,
        emitter: &mut dyn diagnostics::DiagnosticEmitter,
    ) -> Result<ai::SnapshotOutcome<ai::VerificationSnapshotUpdate>> {
        self.analyze_policy_update(session, emitter, 128 * 1024 * 1024, true, true)
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one candidate revision owns capture guards, verification and size checks until the final state commit; keeping that transaction visible makes early-return rollback auditable"
    )]
    fn analyze_policy_update(
        &mut self,
        session: CompilerSession<'_>,
        emitter: &mut dyn diagnostics::DiagnosticEmitter,
        artifact_limit: u64,
        verification: bool,
        delta: bool,
    ) -> Result<ai::SnapshotOutcome<ai::VerificationSnapshotUpdate>> {
        use crate::semantic::verification::service::Scope;
        use anyhow::Context;
        let parent = Scope::current();
        let attempt = Scope::begin();
        let prepare_start = std::time::Instant::now();
        let _symbols = self.symbols.enter();
        let verify = *crate::diagnostic_settings::INCREMENTAL_VERIFY;
        let cold_session = verify.then(|| {
            CompilerSession::new(
                session.src,
                session.out,
                &session.opts,
                session.project_root.clone(),
            )
        });
        let mut observed = Vec::new();
        let mut recording = VerificationEmitter {
            downstream: Some(emitter),
            observed: verify.then_some(&mut observed),
        };
        let _query_stats = crate::query_stats::Session::enter();
        let _node_ids = crate::parser::ast::NodeIdSession::enter();
        let captured::FileInput { path, source } =
            captured::FileInput::capture(std::path::Path::new(session.src))?;
        let root = path.parent().context("source has no parent")?;
        let map = diagnostics::SourceMap::new(path.to_str().context("non UTF-8 path")?, &source);
        let inputs = inputs::CompilerInputs::native(session.opts, root.to_path_buf());
        let mut inputs = if verification {
            inputs.resolve_project_analysis(
                session.project_root.as_deref(),
                crate::package::LockPublication::Preserve,
            )?
        } else {
            inputs.resolve_project(session.project_root.as_deref())?
        };
        inputs.capture_analysis = true;
        inputs.verification = verification;
        if verification && let Some(project) = &session.project_root {
            let (project, source_root) = crate::discovery_roots(&inputs, project, root);
            inputs.check_modules = if let Some(modules) = captured::overlay_modules() {
                modules
            } else {
                crate::package::discover_sources(&project, &source_root)?
            };
        }
        let mut accepted =
            captured::configuration(&inputs, &path, session.project_root.as_deref())?;
        let previous = self
            .tracked
            .matches_inputs(&accepted)
            .then_some(self.frontend.as_ref())
            .filter(|_| {
                self.proof_service
                    .as_ref()
                    .is_some_and(|receipt| receipt.reusable() && receipt.current())
            })
            .flatten()
            // External review depends on resolved Rust dependency inputs outside
            // the Willow body query graph. Recheck this boundary as a whole.
            .filter(|frontend| {
                frontend.db.rust_bridge_symbols.is_empty()
                    && !session
                        .project_root
                        .as_ref()
                        .is_some_and(|root| root.join("rust-review.toml").exists())
            });
        let syntax = if previous.is_some() {
            self.syntax.borrow().candidate()?
        } else {
            incremental::SyntaxQueries::default().candidate()?
        };
        let syntax = std::rc::Rc::new(std::cell::RefCell::new(syntax));
        syntax
            .borrow_mut()
            .configure_sources(inputs.package_graph.as_deref());
        let prepare_us = prepare_start.elapsed().as_micros();
        let frontend_start = std::time::Instant::now();
        let mut snapshot_state = if previous.is_some() {
            self.snapshot_state.clone()
        } else {
            ai::VerificationSnapshotState::default()
        };
        let capture_scope = delta.then(|| snapshot_state.capture_scope());
        inputs.snapshot = capture_scope.clone().unwrap_or_default();
        let frontend = crate::run_frontend_revision(
            &source,
            root,
            &map,
            inputs,
            &mut recording,
            previous,
            Some(std::rc::Rc::clone(&syntax)),
        )?;
        let frontend_us = frontend_start.elapsed().as_micros();
        let retained = frontend
            .module_graph
            .artifacts
            .as_ref()
            .expect("revision artifacts")
            .store
            .written();
        anyhow::ensure!(
            retained <= artifact_limit,
            "revision artifacts exceed {artifact_limit} bytes"
        );
        let snapshot_start = std::time::Instant::now();
        let changed_bodies = syntax.borrow().changed_bodies();
        let update = if let Some(capture_scope) = &capture_scope {
            match ai::incremental_snapshot(
                &frontend,
                &path,
                &source,
                session.project_root.as_deref(),
                &mut snapshot_state,
                capture_scope,
            )? {
                ai::SnapshotOutcome::Done(update) => update,
                ai::SnapshotOutcome::Retry(retry) => return Ok(ai::SnapshotOutcome::Retry(retry)),
            }
        } else {
            ai::VerificationSnapshotUpdate::Full(ai::snapshot(
                &frontend,
                &path,
                &source,
                session.project_root.as_deref(),
            )?)
        };
        // The retained frontend needs query results, not this revision's capture
        // plan (which owns the previous snapshot and temporary selection maps).
        *frontend.db.effects.snapshot.borrow_mut() = Default::default();
        drop(capture_scope);
        let snapshot = match &update {
            ai::VerificationSnapshotUpdate::Full(snapshot) => snapshot,
            ai::VerificationSnapshotUpdate::Delta { patch, .. } => patch,
        };
        ai::check_size(snapshot)?;
        let snapshot_us = snapshot_start.elapsed().as_micros();
        if let Some(cold_session) = cold_session {
            let _isolated = Scope::begin();
            let mut cold_diagnostics = Vec::new();
            let mut cold_emitter = VerificationEmitter {
                downstream: None,
                observed: Some(&mut cold_diagnostics),
            };
            let cold = (if verification { cold_session.analysis_for_verification(&mut cold_emitter) }
                else { cold_session.analysis_with_emitter(&mut cold_emitter) })
                .with_context(|| format!(
                    "E0800: incremental verification mismatch: warm analysis succeeded but cold analysis failed; query graph={}",
                    syntax.borrow().verification_dump()
                ))?;
            let materialized;
            let warm = if delta {
                materialized = snapshot_state.materialize()?;
                &materialized
            } else {
                snapshot
            };
            let warm_value = serde_json::to_value(warm)?;
            let cold_value = serde_json::to_value(&cold)?;
            anyhow::ensure!(
                warm_value == cold_value && observed == cold_diagnostics,
                "E0800: incremental verification mismatch; warm={warm_value}; cold={cold_value}; query graph={}",
                syntax.borrow().verification_dump()
            );
        }
        accepted.push((
            tracked::InputNode::Source(path.clone()),
            captured::bytes(source.as_bytes().to_vec()),
        ));
        let artifacts = frontend
            .module_graph
            .artifacts
            .as_ref()
            .expect("revision artifacts");
        for module in &frontend.module_graph.files {
            // Use the exact source captured by resolution, never reread a file
            // that could have changed while the frontend was evaluating.
            accepted.push((
                tracked::InputNode::Source(module.path.clone()),
                captured::bytes(artifacts.source(module.id.file_id())?.into_bytes()),
            ));
        }
        let (nodes, edges) = syntax.borrow_mut().finish()?;
        let retained_query_bytes = syntax.borrow().retained_query_bytes();
        anyhow::ensure!(
            retained_query_bytes <= 512 * 1024 * 1024,
            "revision query bytes exceed 512 MiB: accounted {retained_query_bytes} bytes"
        );
        let stats = syntax.borrow().stats();
        let mut incremental_stats = serde_json::json!({
            "state_prepare_us": prepare_us,
            "typechecks": frontend.db.typed_bodies.typechecks(),
            "changed_typed_bodies": changed_bodies.len(),
            "effects_scanned": frontend.db.effects.work().0,
            "effects_recomputed": frontend.db.effects.work().1,
            "effect_equations_compared": frontend.db.effects.equation_comparisons(),
            "effect_inventory_owners": syntax.borrow().effect_inventory_owners(),
            "effect_dependency_reads": syntax.borrow().effect_dependency_reads(),
            "frontend_us": frontend_us,
            "semantic_check_entries": frontend.db.typed_bodies.semantic_check_entries(),
            "precheck_replay_us": frontend.db.prechecks.replay_us.get(), "precheck_semantic_us": frontend.db.prechecks.semantic_us.get(), "declaration_validations": frontend.db.prechecks.validations.get(), "precheck_declarations": frontend.db.prechecks.declarations.get(), "precheck_bodies": frontend.db.prechecks.bodies.get(), "precheck_signatures": frontend.db.prechecks.signatures.get(), "precheck_instances": frontend.db.prechecks.instances.get(), "precheck_templates": frontend.db.prechecks.templates.get(), "signature_checks": frontend.db.typed_bodies.signature_checks.get(),
            "concurrency_checks": frontend.db.typed_bodies.concurrency_checks.get(), "async_borrow_checks": frontend.db.typed_bodies.async_borrow_checks.get(),
            "inputs_changed": stats.inputs_changed,
            "queries_validated": stats.validated,
            "queries_recomputed": stats.recomputed,
            "queries_green_after_recompute": stats.green_after_recompute,
            "queries_changed": stats.changed,
            "dependency_edges_visited": stats.dependency_edges_visited,
            "durability_shortcuts": stats.durability_shortcuts,
            "green_validations": stats.green_validations,
            "dependency_reads": stats.dependency_reads,
            "retained_query_bytes": retained_query_bytes,
            "query_nodes": nodes,
            "dependency_edges": edges,
        });
        for (key, value) in [
            ("candidate_entries_cloned", stats.candidate_entries_cloned),
            (
                "validation_metadata_entries",
                stats.validation_metadata_entries,
            ),
            ("memo_entries_written", stats.memo_entries_written),
            (
                "auxiliary_accounting_entries",
                stats.auxiliary_accounting_entries,
            ),
            ("reclamation_nodes_visited", stats.reclamation_nodes_visited),
            ("reclamation_edges_visited", stats.reclamation_edges_visited),
            (
                "accounting_entries_visited",
                stats.accounting_entries_visited,
            ),
            ("accounting_edges_visited", stats.accounting_edges_visited),
            ("reclamation_credit_added", stats.reclamation_credit_added),
            (
                "snapshot_projection_items_cloned",
                snapshot_state.projection_items_cloned(),
            ),
            (
                "snapshot_boundary_functions",
                snapshot_state.boundary_functions(),
            ),
            ("snapshot_dispatch_visits", snapshot_state.dispatch_visits()),
            ("snapshot_dispatch_nodes", snapshot_state.dispatch_nodes()),
            ("snapshot_owner_checks", snapshot_state.owner_checks()),
            (
                "snapshot_coordinate_owners",
                snapshot_state.coordinate_owners(),
            ),
            ("snapshot_functions_rebuilt", snapshot.functions.len()),
            ("snapshot_symbols_rebuilt", snapshot.semantic.symbols.len()),
        ] {
            incremental_stats[key] = serde_json::json!(value);
        }
        incremental_stats["snapshot_us"] = serde_json::json!(snapshot_us);
        let receipt = attempt.scope.receipt();
        if let Some(scope) = parent {
            scope.inherit(&receipt);
        }
        self.tracked.replace_inputs(accepted)?;
        self.proof_service = Some(receipt);
        if delta {
            self.snapshot_state = snapshot_state;
        } else {
            self.snapshot_state = ai::VerificationSnapshotState::default();
            self.verification_capture = None;
        }
        self.incremental_stats = incremental_stats;
        self.changed_bodies = changed_bodies;
        self.syntax = syntax;
        self.retained_artifact_bytes = retained;
        (self.input_visits, self.invalidation_visits) = frontend.db.revision_work.get();
        self.typechecks = frontend.db.typed_bodies.typechecks();
        self.reused_bodies = frontend.db.typed_bodies.reused();
        self.signature_edges = frontend.db.typed_bodies.signature_edge_count();
        self.distinct_signatures = frontend.db.typed_bodies.distinct_signature_count();
        self.frontend = Some(frontend);
        Ok(ai::SnapshotOutcome::Done(update))
    }
}

struct VerificationEmitter<'a> {
    downstream: Option<&'a mut dyn diagnostics::DiagnosticEmitter>,
    observed: Option<&'a mut Vec<serde_json::Value>>,
}
impl diagnostics::DiagnosticEmitter for VerificationEmitter<'_> {
    fn emit(
        &mut self,
        diagnostic: &diagnostics::Diagnostic,
        sources: &dyn diagnostics::source_map::SourceLookup,
    ) -> std::io::Result<()> {
        if let Some(observed) = &mut self.observed {
            observed.push(serde_json::to_value(diagnostic)?);
        }
        if let Some(downstream) = &mut self.downstream {
            downstream.emit(diagnostic, sources)?;
        }
        Ok(())
    }
}

/// Candidate discovery is separate from semantic validation. A retained body
/// still has to validate every declaration read before its artifact is reused.
pub(crate) fn candidate_bodies(
    previous: &Frontend,
    modules: &[module::ResolvedModule],
    artifacts: &UnitArtifacts,
    db: &CompilerDb,
) -> HashSet<crate::parser::ast::BodyId> {
    // Source identity discovers possible artifacts; only tracked query
    // validation decides whether a discovered body is reusable. No reverse
    // dependency walk is needed for an input mutation.
    let old_artifacts = previous
        .module_graph
        .artifacts
        .as_ref()
        .expect("revision artifacts");
    let compatible = compatible_units(
        previous
            .module_graph
            .files
            .iter()
            .map(|m| (m.id, &m.path, m.symbol_module)),
        modules,
    );
    let mut candidates = candidate_body_ids(&old_artifacts.parsed, modules, artifacts, db);
    candidates.retain(|id| {
        artifacts
            .bodies
            .owner(*id)
            .is_some_and(|(unit, _)| compatible.contains(&unit))
    });
    candidates
}

/// Numeric unit IDs alone are not identity: resolver traversal can change.
/// Entry identity is bound by the enclosing revision/cache configuration.
pub(crate) fn compatible_units<'a>(
    old: impl Iterator<
        Item = (
            UnitId,
            &'a std::path::PathBuf,
            Option<crate::semantic::ids::SymbolModule>,
        ),
    >,
    modules: &[module::ResolvedModule],
) -> HashSet<UnitId> {
    let old: HashMap<_, _> = old.map(|(id, path, symbol)| (id, (path, symbol))).collect();
    modules
        .iter()
        .filter(|m| old.get(&m.id) == Some(&(&m.path, m.symbol_module)))
        .map(|m| m.id)
        .chain(std::iter::once(UnitId::ENTRY))
        .collect()
}

pub(crate) fn candidate_body_ids(
    old_parsed: &crate::module::artifacts::ParsedRecords,
    modules: &[module::ResolvedModule],
    artifacts: &UnitArtifacts,
    db: &CompilerDb,
) -> HashSet<crate::parser::ast::BodyId> {
    let unchanged_units: HashSet<_> = modules
        .iter()
        .map(|m| m.id)
        .chain(std::iter::once(UnitId::ENTRY))
        .filter(|unit| {
            matches!(
                (artifacts.parsed.get(&unit.file_id()), old_parsed.get(&unit.file_id())),
                (Some((a, _)), Some((b, _))) if a == b
            )
        })
        .collect();
    db.revision_work.set((modules.len() + 1, 0));
    let index = db.bodies();
    let mut result: HashSet<_> = index
        .entries()
        .filter_map(|(id, unit)| {
            (unchanged_units.contains(&unit)
                || artifacts
                    .correspondence
                    .unchanged
                    .contains(&index.source_body(id)))
            .then_some(id)
        })
        .collect();
    for &expr in &artifacts.correspondence.unchanged_initializers {
        if let Some(id) = index.initializer_body(expr) {
            result.insert(id);
        }
    }
    // Each lambda belongs to one parent; visit the inventory once rather than
    // rewalking its ancestry for every nested body.
    let mut pending: Vec<_> = result.iter().copied().collect();
    while let Some(parent) = pending.pop() {
        for (_, child) in index.child_lambdas(parent) {
            if result.insert(child) {
                pending.push(child);
            }
        }
    }
    result
}

pub(crate) fn tracked_body_owners(
    entry: &std::path::Path,
    modules: &[module::ResolvedModule],
    artifacts: &UnitArtifacts,
) -> HashMap<crate::parser::ast::BodyId, (std::path::PathBuf, String)> {
    let paths: HashMap<_, _> = modules
        .iter()
        .map(|module| (module.id.file_id(), module.path.clone()))
        .chain(std::iter::once((
            diagnostics::FileId::ENTRY,
            entry.to_owned(),
        )))
        .collect();
    let index = &artifacts.bodies;
    // Keyed by StaticId: generic expansion renumbers initializer expressions,
    // and both the parsed and the expanded initializer body stay indexed.
    let statics: HashMap<_, _> = artifacts
        .initializer_owners
        .iter()
        .filter_map(|(expr, (file, owner))| {
            Some((index.static_id(*expr)?, (paths.get(file)?, owner)))
        })
        .collect();
    let mut result = HashMap::new();
    for (body, _) in index.entries() {
        let owner = match index.owner(body) {
            Some((_, crate::compiler_db::ids::BodyOwner::StaticInitializer(id))) => {
                statics.get(&id).copied()
            }
            _ => artifacts
                .syntax_owners
                .get(&index.source_body(body))
                .and_then(|(file, owner)| Some((paths.get(file)?, owner))),
        };
        if let Some((path, owner)) = owner {
            result.insert(body, (path.clone(), owner.clone()));
        }
    }
    let mut pending: Vec<_> = result.keys().copied().collect();
    while let Some(parent) = pending.pop() {
        let source = result[&parent].clone();
        for (_, child) in index.child_lambdas(parent) {
            if let std::collections::hash_map::Entry::Vacant(entry) = result.entry(child) {
                entry.insert(source.clone());
                pending.push(child);
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    #[derive(Default)]
    struct Diagnostics(Vec<serde_json::Value>);
    impl diagnostics::DiagnosticEmitter for Diagnostics {
        fn emit(
            &mut self,
            diagnostic: &diagnostics::Diagnostic,
            _: &dyn diagnostics::source_map::SourceLookup,
        ) -> std::io::Result<()> {
            self.0.push(serde_json::to_value(diagnostic).unwrap());
            Ok(())
        }
    }
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            loop {
                let path = std::env::temp_dir().join(format!(
                    "willow-revision-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                ));
                match std::fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    // Separate PID namespaces can share the host temp directory.
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("create revision fixture: {error}"),
                }
            }
        }
        fn write(&self, file: &str, source: &str) {
            std::fs::write(self.0.join(file), source).unwrap();
        }
        fn compare(&self, warm: &mut AnalysisRevision) -> bool {
            self.compare_impl(warm, false)
        }
        fn compare_impl(&self, warm: &mut AnalysisRevision, require_cycle: bool) -> bool {
            self.compare_diagnostic(warm, require_cycle, None)
        }
        fn compare_diagnostic(
            &self,
            warm: &mut AnalysisRevision,
            require_cycle: bool,
            unsupported: Option<&str>,
        ) -> bool {
            let path = self.0.join(if self.0.join("project.toml").exists() {
                "src/main.wi"
            } else {
                "main.wi"
            });
            let options = crate::CompilerOptions::debug();
            let project = self.0.join("project.toml").exists().then(|| self.0.clone());
            let session =
                || CompilerSession::new(path.to_str().unwrap(), "", &options, project.clone());
            let mut a = Diagnostics::default();
            let mut b = Diagnostics::default();
            let incremental = warm.analyze(session(), &mut a);
            let cold = session().analysis_with_emitter(&mut b);
            assert_eq!(a.0, b.0);
            if let Some(reason) = unsupported {
                let text = serde_json::to_string(&a.0).unwrap();
                for part in [
                    "E0838",
                    "unsupported static initialization",
                    reason,
                    "directly resolved helper",
                    "after startup in main",
                ] {
                    assert!(text.contains(part), "missing {part}: {text}");
                }
                assert!(!text.contains("static initialization cycle:"), "{text}");
            }
            if require_cycle {
                let text = serde_json::to_string(&a.0).unwrap();
                for part in ["E0838", "static initialization cycle:", "A::x", "seed"] {
                    assert!(text.contains(part), "missing {part}: {text}");
                }
            }
            match (incremental, cold) {
                (Ok(a), Ok(b)) => {
                    let a = serde_json::to_value(a).unwrap();
                    let b = serde_json::to_value(b).unwrap();
                    for key in a
                        .as_object()
                        .unwrap()
                        .keys()
                        .filter(|key| key.as_str() != "revision")
                    {
                        if a[key] != b[key] {
                            fn difference(
                                a: &serde_json::Value,
                                b: &serde_json::Value,
                                path: String,
                            ) -> String {
                                match (a, b) {
                                    (
                                        serde_json::Value::Object(a),
                                        serde_json::Value::Object(b),
                                    ) => {
                                        for (key, value) in a {
                                            if b.get(key) != Some(value) {
                                                return difference(
                                                    value,
                                                    &b[key],
                                                    format!("{path}/{key}"),
                                                );
                                            }
                                        }
                                    }
                                    (serde_json::Value::Array(a), serde_json::Value::Array(b))
                                        if a.len() == b.len() =>
                                    {
                                        for (index, (a, b)) in a.iter().zip(b).enumerate() {
                                            if a != b {
                                                return difference(a, b, format!("{path}/{index}"));
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                                format!("{path}: incremental={a}, cold={b}")
                            }
                            panic!("{}", difference(&a[key], &b[key], key.clone()));
                        }
                    }
                    assert_eq!(a["revision"], b["revision"], "snapshot revision");
                    true
                }
                (Err(a), Err(b)) => {
                    assert_eq!(a.to_string(), b.to_string());
                    false
                }
                (a, b) => panic!("warm/cold mismatch: {a:?} / {b:?}"),
            }
        }
    }
    #[test]
    fn revision_static_dependency_reads_survive_reuse_and_invalidate_cycles() {
        let fixture = Fixture::new();
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        let source = |read: &str| {
            format!(
                "fn seed() -> i64 {{ return {read}; }} class A {{ pub static x: i64 = seed(); }} class B {{ pub static y: i64 = 42; }} fn main() {{ println(A::x); }}"
            )
        };
        fixture.write("main.wi", &source("B::y"));
        assert!(fixture.compare(&mut warm));
        assert!(fixture.compare(&mut warm));
        fixture.write("main.wi", &source("A::x"));
        assert!(!fixture.compare(&mut warm));
        fixture.write("main.wi", &source("B::y"));
        assert!(fixture.compare(&mut warm));
    }

    #[test]
    fn revision_static_build_dispatch_reuses_imported_helpers() {
        for (lib, imports, declaration) in [
            (
                "pub open class Base { pub open fn seed(self) -> i64 { return 0; } } pub fn read(v: Base) -> i64 { return v.seed(); }",
                "import lib;",
                "class C extends lib::Base { pub override fn seed(self) -> i64 { return READ; } }",
            ),
            (
                "pub open class Base { pub open fn seed(self) -> i64 { return 0; } } pub fn read(v: Base) -> i64 { return v.seed(); }",
                "import lib as l;",
                "open class Middle extends l::Base {} class C extends Middle { pub override fn seed(self) -> i64 { return READ; } }",
            ),
            (
                "pub open class Base { pub open fn seed(self) -> i64 { return 0; } } pub fn read(v: Base) -> i64 { return v.seed(); }",
                "import lib::Base as Parent;",
                "class C extends Parent { pub override fn seed(self) -> i64 { return READ; } }",
            ),
            (
                "pub interface I { fn seed(self) -> i64; } pub fn read(v: I) -> i64 { return v.seed(); }",
                "import lib::I as Contract;",
                "class C implements Contract { pub fn seed(self) -> i64 { return READ; } }",
            ),
            (
                "pub interface I { fn seed(self) -> i64; } pub interface J extends I {} pub fn read(v: J) -> i64 { return v.seed(); }",
                "import lib as l;",
                "class C implements l::J { pub fn seed(self) -> i64 { return READ; } }",
            ),
        ] {
            let fixture = Fixture::new();
            let mut warm = AnalysisRevision::default();
            let _symbols = warm.symbols.enter();
            fixture.write("lib.wi", lib);
            let reader = if imports.contains("as l;") {
                "l::read"
            } else {
                "lib::read"
            };
            for read in ["B::y", "B::y", "A::x", "A::x", "B::y"] {
                let declaration = declaration.replace("READ", read);
                fixture.write("main.wi", &format!("{imports} {declaration} class A {{ pub static x: i64 = {reader}(new C()); }} class B {{ pub static y: i64 = 42; }} fn main() {{}}"));
                assert_eq!(
                    fixture.compare_impl(&mut warm, read == "A::x"),
                    read == "B::y"
                );
            }
            // Removing the consumer must discard its dispatch edges as well.
            fixture.write(
                "main.wi",
                &format!("{imports} class A {{ pub static x: i64 = 42; }} fn main() {{}}"),
            );
            assert!(fixture.compare(&mut warm));
        }
    }

    #[test]
    fn revision_static_package_dispatch_invalidates_cycles() {
        let fixture = Fixture::new();
        std::fs::create_dir_all(fixture.0.join("dep/src")).unwrap();
        std::fs::create_dir_all(fixture.0.join("src")).unwrap();
        fixture.write("project.toml", "[project]\nname='app'\nversion='1.0.0'\n[willow]\nmanifest-version=1\n[dependencies]\ndep={path='dep'}\n");
        fixture.write(
            "dep/project.toml",
            "[project]\nname='library'\nversion='1.0.0'\n[willow]\nmanifest-version=1\n",
        );
        for (lib, declaration) in [
            (
                "pub open class Base { pub open fn seed(self) -> i64 { return 0; } } pub fn read(v: Base) -> i64 { return v.seed(); }",
                "class C extends l::Base { pub override fn seed(self) -> i64 { return READ; } }",
            ),
            (
                "pub interface I { fn seed(self) -> i64; } pub fn read(v: I) -> i64 { return v.seed(); }",
                "class C implements l::I { pub fn seed(self) -> i64 { return READ; } }",
            ),
        ] {
            let mut warm = AnalysisRevision::default();
            let _symbols = warm.symbols.enter();
            fixture.write("dep/src/util.wi", lib);
            for read in ["B::y", "B::y", "A::x", "B::y"] {
                let declaration = declaration.replace("READ", read);
                fixture.write("src/main.wi", &format!("import dep::util as l; {declaration} class A {{ pub static x: i64 = l::read(new C()); }} class B {{ pub static y: i64 = 42; }} fn main() {{}}"));
                assert_eq!(
                    fixture.compare_impl(&mut warm, read == "A::x"),
                    read == "B::y"
                );
            }
        }
    }

    #[test]
    fn revision_static_unsupported_reasons_survive_cached_helpers() {
        for (lib, reason) in [
            (
                "import std::collections::Array; import std::parallel as par; class B { pub static y: i64 = 42; } fn mapper(v: i64) -> i64 { return v + B::y; } pub fn start() -> i64 { let values: Array<i64> = [1]; let task = par::map(values.freeze(), mapper); return 42; }",
                "runtime callback API",
            ),
            (
                "interface Seed { fn seed(self) -> i64 { return 42; } } class C implements Seed {} pub fn start() -> i64 { return new C().seed(); }",
                "injected interface default method",
            ),
            (
                "fn seed() -> i64 { return 42; } pub fn call(f: fn() -> i64) -> i64 { return f(); } pub fn start() -> i64 { return call(seed); }",
                "indirect call through a function value",
            ),
        ] {
            let fixture = Fixture::new();
            let mut warm = AnalysisRevision::default();
            let _symbols = warm.symbols.enter();
            fixture.write("lib.wi", lib);
            for initializer in ["42", "l::start()", "l::start()", "42"] {
                fixture.write("main.wi", &format!("import lib as l; class A {{ pub static x: i64 = {initializer}; }} fn main() {{}}"));
                let unsupported = (initializer != "42").then_some(reason);
                assert_eq!(
                    fixture.compare_diagnostic(&mut warm, false, unsupported),
                    unsupported.is_none()
                );
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn review_symbol_ids_ignore_offsets_and_keep_shadowed_locals_distinct() {
        let f = Fixture::new();
        let source = "fn value(p: i64) -> i64 { let x = p; if true { let x = 2; println(x); } return x; } fn main() { println(value(1)); }";
        let path = f.0.join("main.wi");
        let options = crate::CompilerOptions::debug();
        let mut revision = AnalysisRevision::default();
        let mut ids = Vec::new();
        for prefix in ["", "\n// moved\n", "\n\n\n"] {
            f.write("main.wi", &format!("{prefix}{source}"));
            let snapshot = revision
                .analyze(
                    CompilerSession::new(path.to_str().unwrap(), "", &options, None),
                    &mut Diagnostics::default(),
                )
                .unwrap();
            let current: Vec<_> = snapshot
                .semantic
                .symbols
                .iter()
                .map(|s| s.id.clone())
                .collect();
            if ids.is_empty() {
                ids = current;
            } else {
                assert_eq!(ids, current);
            }
            let locals: Vec<_> = snapshot
                .semantic
                .symbols
                .iter()
                .filter(|s| s.name == "x")
                .collect();
            assert_eq!(locals.len(), 2);
            assert_ne!(locals[0].id, locals[1].id);
            assert!(f.compare(&mut revision));
        }
    }

    #[test]
    fn review_effect_recomputation_is_independent_of_unrelated_body_count() {
        let mut effectful_work = None;
        for count in [8, 32, 128] {
            let f = Fixture::new();
            let unrelated: String = (0..count)
                .map(|i| format!("fn unrelated_{i}() -> i64 {{ return {i}; }}\n"))
                .collect();
            let source = format!(
                "{unrelated} fn get() -> i64 {{ return 1; }} fn caller() -> i64 {{ return get(); }} fn main() {{ println(caller()); }}"
            );
            f.write("main.wi", &source);
            let mut revision = AnalysisRevision::default();
            assert!(f.compare(&mut revision));
            f.write(
                "main.wi",
                &source.replace("return 1; } fn caller", "return 2; } fn caller"),
            );
            assert!(f.compare(&mut revision));
            let work = revision.frontend.as_ref().unwrap().db.effects.work();
            assert_eq!(work, (1, 0), "effect-preserving body edit, count={count}");
            println!(
                "review_effects functions={count} scanned={} equations={}",
                work.0, work.1
            );
            f.write(
                "main.wi",
                &source.replace("return 1; } fn caller", "println(1); return 1; } fn caller"),
            );
            assert!(f.compare(&mut revision));
            let work = revision.frontend.as_ref().unwrap().db.effects.work();
            assert_eq!(work.0, 1);
            // `get`, `caller` and `main` are affected; the effect and I/O
            // solutions each count their recomputed equations.
            assert!(
                work.1 > 0 && work.1 <= 2 * 3 + 2,
                "unrelated effects must be reused: {work:?}"
            );
            assert_eq!(
                *effectful_work.get_or_insert(work),
                work,
                "effect-changing edit work grew with unrelated bodies, count={count}"
            );
            f.write("main.wi", &source);
            assert!(f.compare(&mut revision));
            assert_eq!(revision.frontend.as_ref().unwrap().db.effects.work().0, 1);
        }
    }

    #[test]
    fn review_effect_relocation_is_independent_of_unrelated_unit_count() {
        let mut shifted_visits = None;
        for count in [8, 32, 128] {
            let f = Fixture::new();
            for i in 0..count {
                f.write(
                    &format!("m{i}.wi"),
                    "pub fn f(n: i64) -> i64 { return 10 / n; } pub fn g(n: i64) -> i64 { return f(n) + 1; }",
                );
            }
            let imports: String = (0..count).map(|i| format!("import m{i};\n")).collect();
            let calls: String = (0..count)
                .map(|i| format!("println(m{i}::g({}));", i + 1))
                .collect();
            let source = format!(
                "{imports}fn div(n: i64) -> i64 {{ return 100 / n; }} fn main() {{ println(div(4)); {calls} }}"
            );
            f.write("main.wi", &source);
            let mut revision = AnalysisRevision::default();
            assert!(f.compare(&mut revision));
            // Inserting lines before every entry declaration moves all of its
            // coordinates, while the imported units keep theirs.
            f.write("main.wi", &format!("\n\n{source}"));
            assert!(f.compare(&mut revision));
            let visits = revision
                .frontend
                .as_ref()
                .unwrap()
                .db
                .effects
                .relocation_visits();
            println!("review_relocation units={count} visits={visits}");
            assert!(visits > 0, "entry coordinates must be relocated");
            assert_eq!(
                *shifted_visits.get_or_insert(visits),
                visits,
                "relocation work grew with unrelated units, count={count}"
            );
        }
    }

    fn native_object(
        revision: &AnalysisRevision,
        path: &std::path::Path,
    ) -> std::collections::BTreeMap<String, Vec<u8>> {
        use object::{Object, ObjectSection};
        let _symbols = revision.symbols.enter();
        let frontend = revision.frontend.as_ref().unwrap();
        // Single-file fixtures: the entry plus the bundled standard unit,
        // whose object is emitted separately.
        assert!(
            frontend
                .module_graph
                .files
                .iter()
                .all(|file| file.is_bundled())
        );
        let artifacts = frontend.module_graph.artifacts.as_ref().unwrap();
        let program = artifacts
            .hydrate(&frontend.program, diagnostics::FileId::ENTRY)
            .unwrap();
        let db = &frontend.db;
        let checked = db.checked_unit(UnitId::ENTRY, artifacts).unwrap();
        let options = crate::CompilerOptions::debug();
        let mut codegen =
            crate::backend::Codegen::new(&options, std::rc::Rc::clone(&db.layouts)).unwrap();
        codegen.configure_queries(
            std::rc::Rc::clone(&db.typed_bodies),
            std::rc::Rc::clone(&db.lir),
            db.effects.static_initializers.order(),
        );
        for info in checked.symbols.enums.values() {
            codegen.register_enum_info(info.to_semantic());
        }
        for info in checked.symbols.interfaces.values() {
            let identity = crate::semantic::ids::TypeId::from_source_name(&info.name);
            codegen
                .register_interface_info(identity, || info.to_semantic())
                .unwrap();
        }
        let scope = db
            .unit_scope(UnitId::ENTRY, &program, &[], &checked.symbols)
            .unwrap();
        let unit = codegen
            .declare_program(
                &program,
                path.to_str().unwrap(),
                crate::backend::cranelift::CheckedUnitInput {
                    checked: &checked,
                    scope,
                    effects: std::rc::Rc::clone(&db.effects),
                    unit: UnitId::ENTRY,
                },
            )
            .unwrap();
        let mut tables = checked.tables();
        tables.expr_types = unit.normalized_expr_types();
        db.lir
            .lower_unit(
                UnitId::ENTRY,
                unit.normalized_program(),
                db.bodies(),
                &tables,
            )
            .unwrap();
        let before = revision.syntax.borrow().stats();
        let plan = codegen.program_body_plan(&unit);
        codegen
            .with_program_bodies(&unit, &checked, |backend| {
                for target in &plan {
                    backend.compile_body(target)?;
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(
            revision.syntax.borrow().stats(),
            before,
            "emission adds no dependency edges"
        );
        let bytes = codegen.finish().unwrap();
        let object = object::File::parse(bytes.as_slice()).unwrap();
        object
            // Mach-O and some COFF function symbols have size zero. Compare
            // complete executable sections so those targets cannot silently
            // omit functions. Padding is intentionally checked too.
            .sections()
            .filter(|section| section.kind() == object::SectionKind::Text && section.size() != 0)
            .enumerate()
            .map(|(ordinal, section)| {
                (
                    format!("{ordinal}:{}", section.name().unwrap()),
                    section.data().unwrap().to_vec(),
                )
            })
            .collect()
    }

    #[test]
    fn revision_native_object_matches_cold_after_body_edit() {
        let f = Fixture::new();
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        for (iteration, source) in [
            "fn get() -> i64 { return 1; } fn untouched() -> i64 { return 7; } fn main() { println(get()); }",
            "fn get() -> i64 { return 2; } fn untouched() -> i64 { return 7; } fn main() { println(get()); }",
            "fn get() -> i64 { return 2; } fn untouched() -> i64 { return 7; } fn main() { println(get()); }",
            "interface I { fn get(self) -> i64; } class Counter implements I { pub value: i64; pub fn get(self) -> i64 { return self.value + 1; } } fn main() { println(new Counter(3).get()); }",
            "interface I { fn get(self) -> i64; } class Counter implements I { pub value: i64; pub fn get(self) -> i64 { return self.value + 2; } } fn main() { println(new Counter(3).get()); }",
        ].iter().enumerate() {
            f.write("main.wi", source);
            assert!(f.compare(&mut warm));
            let warm_object = native_object(&warm, &f.0.join("main.wi"));
            let mut cold = AnalysisRevision::default();
            assert!(f.compare(&mut cold));
            let cold_object = native_object(&cold, &f.0.join("main.wi"));
            assert!(!warm_object.is_empty());
            assert_eq!(warm_object.keys().collect::<Vec<_>>(), cold_object.keys().collect::<Vec<_>>());
            for (name, code) in warm_object {
                assert_eq!(code, cold_object[&name], "machine code for {name}, edit {iteration}");
            }
        }
    }

    #[test]
    fn revision_lir_wire_hits_match_cold_across_coordinates_and_shapes() {
        let f = Fixture::new();
        for (shape, source) in [
            (
                "functions",
                "fn value() -> i64 { return 42; } fn main() { println(value()); }",
            ),
            (
                "lambda",
                "fn main() { let f = |x: i64| x + 1; println(f(41)); }",
            ),
            ("defer", "fn main() { defer { println(42); } println(1); }"),
            (
                "class",
                "class Counter { pub value: i64; pub fn get(self) -> i64 { return self.value; } } fn main() { println(new Counter(42).get()); }",
            ),
            ("suspension", "fn main() { yield(); println(42); }"),
        ] {
            let mut warm = AnalysisRevision::default();
            let _symbols = warm.symbols.enter();
            for (epoch, edited) in [
                source.to_owned(),
                source.to_owned(),
                format!("\n// shifted\n{source}"),
                format!("\n\n// shifted again\n{source}"),
            ]
            .iter()
            .enumerate()
            {
                f.write("main.wi", edited);
                assert!(f.compare(&mut warm), "{shape}/{epoch}");
                if epoch != 0 {
                    assert_eq!(warm.typechecks, 0, "{shape}/{epoch}");
                }
                let actual = native_object(&warm, &f.0.join("main.wi"));
                let mut cold = AnalysisRevision::default();
                assert!(f.compare(&mut cold));
                assert_eq!(
                    actual,
                    native_object(&cold, &f.0.join("main.wi")),
                    "{shape}/{epoch}"
                );
            }
        }
    }

    #[test]
    fn revision_importer_async_dispatch_matches_cold() {
        for interface in [false, true] {
            let f = Fixture::new();
            let mut warm = AnalysisRevision::default();
            for (waiting, spawned, joined) in [
                (false, false, false),
                (true, false, false),
                (true, true, true),
                (true, true, false),
                (false, true, false),
                (false, true, true),
            ] {
                let declaration = if interface {
                    "pub interface Reading extends Sync { fn read(self, x: &mut String) -> String; }"
                } else {
                    "pub open class Reading { pub open fn read(self, x: &mut String) -> String { return x; } }"
                };
                let start = if spawned { "spawn " } else { "" };
                let join = if joined { "task.join();" } else { "" };
                f.write("api.wi", &format!("module api; {declaration} pub fn use_reader(reader: Reading) {{ let mut text = \"local\"; let task = {start}reader.read(&mut text); {join} }}"));
                let relation = if interface { "implements" } else { "extends" };
                let modifier = if interface { "" } else { "override" };
                let wait = if waiting { "yield();" } else { "" };
                f.write("main.wi", &format!("import api::Reading; import api::use_reader; class Reader {relation} Reading {{ pub {modifier} fn read(self, x: &mut String) -> String {{ {wait} return x; }} }} fn main() {{ use_reader(new Reader()); }}"));
                assert_eq!(
                    f.compare(&mut warm),
                    !spawned || joined,
                    "interface={interface} waiting={waiting} spawned={spawned} joined={joined}"
                );
            }
        }
    }

    #[test]
    fn revision_async_dispatch_capture_edits_match_cold() {
        for interface in [false, true] {
            let f = Fixture::new();
            let mut warm = AnalysisRevision::default();
            for (spawned, waiting) in [(false, false), (true, false), (false, true), (true, true)] {
                let declaration = if interface {
                    "interface Base extends Sync { fn read(self, x: &mut String) -> String; }"
                } else {
                    "open class Base { pub open fn read(self, x: &mut String) -> String { return x; } }"
                };
                let relation = if interface { "implements" } else { "extends" };
                let override_kw = if interface { "" } else { "override" };
                let start = if spawned { "spawn " } else { "" };
                let wait = if waiting { "yield();" } else { "" };
                f.write("main.wi", &format!("{declaration} class Child {relation} Base {{ pub {override_kw} fn read(self, x: &mut String) -> String {{ {wait} return x; }} }} fn use_base(c: Base) {{ let mut text = \"local\"; let task = {start}c.read(&mut text); }} fn main() {{ use_base(new Child()); }}"));
                assert_eq!(
                    f.compare(&mut warm),
                    !spawned,
                    "interface={interface} spawned={spawned} waiting={waiting}"
                );
            }
        }
    }

    #[test]
    fn revision_dispatch_override_edits_track_actual_body_consumers() {
        use super::super::{ids::BodyOwner, tracked::QueryNode};
        use crate::semantic::ids::{FunctionId, TypeId};
        for unrelated in [8, 32, 128] {
            let f = Fixture::new();
            let mut warm = AnalysisRevision::default();
            let _symbols = warm.symbols.enter();
            let others: String = (0..unrelated).map(|i| format!("class Other{i} {{ pub fn get(self) -> i64 {{ return {i}; }} }} fn other{i}(c: Other{i}) -> i64 {{ return c.get(); }}\n")).collect();
            for (step, method) in [
                "",
                "pub override fn get(self) -> i64 { return 2; }",
                "pub override fn get(self) -> i64 { return 3; }",
                "",
                "pub override fn get(self) -> i64 { return 4; }",
            ]
            .iter()
            .enumerate()
            {
                f.write("main.wi", &format!("open class Base {{ pub open fn get(self) -> i64 {{ return 1; }} }} class Child extends Base {{ {method} }} fn use_base(c: Base) -> i64 {{ return c.get(); }} fn main() {{ println(use_base(new Child())); }} {others}"));
                assert!(f.compare(&mut warm), "edit {step}");
                let db = &warm.frontend.as_ref().unwrap().db;
                let syntax = warm.syntax.borrow();
                let dispatch =
                    QueryNode::DispatchTargets(UnitId::ENTRY, TypeId::local("Base"), "get".into());
                assert_eq!(
                    syntax.recomputations(&dispatch),
                    usize::from(step != 2),
                    "dispatch edit {step}"
                );
                let body = db
                    .bodies()
                    .body(
                        UnitId::ENTRY,
                        BodyOwner::Function(FunctionId::free("use_base")),
                    )
                    .unwrap();
                assert_eq!(
                    syntax.recomputations(&QueryNode::TypedBody(body)),
                    usize::from(step != 2),
                    "consumer edit {step}"
                );
                let key = serde_json::to_string(&crate::semantic::symbols::SymbolRead::Dispatch(
                    TypeId::local("Base"),
                    "get".into(),
                ))
                .unwrap();
                let signature = QueryNode::SemanticSignature(UnitId::ENTRY, key);
                assert!(
                    syntax
                        .query_dependencies(&QueryNode::TypedBody(body))
                        .contains(&signature)
                );
                assert!(syntax.query_dependencies(&signature).contains(&dispatch));
                for i in 0..unrelated {
                    let node = QueryNode::DispatchTargets(
                        UnitId::ENTRY,
                        TypeId::local(format!("Other{i}")),
                        "get".into(),
                    );
                    assert_eq!(syntax.recomputations(&node), usize::from(step == 0));
                }
                println!(
                    "dispatch edit={step} unrelated={unrelated} target_recomputed={} consumer_recomputed={}",
                    syntax.recomputations(&dispatch),
                    syntax.recomputations(&QueryNode::TypedBody(body))
                );
            }
        }
    }

    #[test]
    fn revision_imported_enum_stack_matches_cold_after_payload_edits() {
        let f = Fixture::new();
        f.write(
            "stk.wi",
            &include_str!("../../tests/regressions/imported_enum_stack_support/stack.wi")
                .replace("module imported_enum_stack_support::stack;", "module stk;"),
        );
        f.write("main.wi", "import mid::exercise; fn main() { exercise(); }");
        let mut warm = AnalysisRevision::default();
        for value in ["1", "2", "3"] {
            f.write("mid.wi", &format!(
                "module mid; import stk::Stack; pub enum Op {{ A(i64), B }} pub fn exercise() {{ let mut s = new Stack<Op>(); s.push(Op::A({value})); println(s.len()); match s.pop().unwrap() {{ Op::A(n) => println(n), Op::B => println(0), }} }}"
            ));
            assert!(f.compare(&mut warm));
        }
    }

    #[test]
    fn revision_gc_layout_edits_match_cold_and_emission_stays_frozen() {
        use super::super::{layout::TargetLayoutKey, tracked::QueryNode};
        use crate::semantic::ids::TypeId;
        let f = Fixture::new();
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        for (step, field, value, method) in [
            (0, "i64", "1", "1"),
            (1, "i64", "1", "2"),
            (2, "String", "\"hello\"", "2"),
            (3, "i64", "1", "2"),
        ] {
            let source = format!(
                "interface I {{ fn get(self) -> i64; }} open class Base implements I {{ pub value: {field}; pub open fn get(self) -> i64 {{ return {method}; }} }} class Child extends Base {{}} class Unrelated {{ pub other: String; }} fn main() {{ let c = new Child({value}); println(c.get()); }}"
            );
            f.write("main.wi", &source);
            assert!(f.compare(&mut warm));
            let actual = native_object(&warm, &f.0.join("main.wi"));
            let mut cold = AnalysisRevision::default();
            assert!(f.compare(&mut cold));
            let expected = native_object(&cold, &f.0.join("main.wi"));
            assert_eq!(actual, expected, "native code edit {step}");
            let syntax = warm.syntax.borrow();
            for class in ["Base", "Child", "Unrelated"] {
                let id = TypeId::local(class);
                let object = warm
                    .frontend
                    .as_ref()
                    .unwrap()
                    .db
                    .layouts
                    .object_layout(TargetLayoutKey::new(id, 8))
                    .unwrap();
                let cold_object = cold
                    .frontend
                    .as_ref()
                    .unwrap()
                    .db
                    .layouts
                    .object_layout(TargetLayoutKey::new(cold.symbols.intern_type(class), 8))
                    .unwrap();
                assert_eq!(object.gc_trace(), cold_object.gc_trace());
                let gc = QueryNode::GcLayout(id);
                assert!(
                    syntax
                        .query_dependencies(&gc)
                        .contains(&QueryNode::ClassLayout(id))
                );
                let count = usize::from(step == 0 || (step >= 2 && class != "Unrelated"));
                assert_eq!(syntax.recomputations(&gc), count, "GC {class} edit {step}");
                assert_eq!(syntax.recomputations(&QueryNode::ClassLayout(id)), count);
                assert_eq!(
                    object.gc_trace().unwrap().mask,
                    if class == "Unrelated" || step == 2 {
                        2
                    } else {
                        0
                    }
                );
            }
            assert_eq!(
                syntax.recomputations(&QueryNode::InterfaceLayout(TypeId::local("I"))),
                usize::from(step == 0)
            );
        }
    }

    #[test]
    fn revision_interface_implementation_edits_refresh_effect_consumer() {
        use super::super::tracked::QueryNode;
        use crate::semantic::ids::{FunctionId, TypeId};
        let f = Fixture::new();
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        let interface = FunctionId::method(TypeId::local("I"), "get");
        for (step, implements, body) in [
            (0, "", "return 1;"),
            (1, " implements I", "return 1;"),
            (2, " implements I", "println(3); return 2;"),
            (3, "", "println(3); return 2;"),
            (4, " implements I", "return 1;"),
        ] {
            f.write("main.wi", &format!("interface I {{ fn get(self) -> i64; }} class A implements I {{ pub fn get(self) -> i64 {{ return 0; }} }} class B{implements} {{ pub fn get(self) -> i64 {{ {body} }} }} fn use_i(c: I) -> i64 {{ return c.get(); }} fn main() {{ println(use_i(new A())); }}"));
            assert!(f.compare(&mut warm), "interface edit {step}");
            let syntax = warm.syntax.borrow();
            let node = QueryNode::InterfaceDispatchTargets(UnitId::ENTRY, interface);
            assert_eq!(syntax.recomputations(&node), usize::from(step != 2));
            assert!(
                syntax
                    .query_dependencies(&QueryNode::EffectInventory(UnitId::ENTRY))
                    .contains(&node)
            );
            let targets = syntax
                .interface_dispatch_targets(UnitId::ENTRY, interface)
                .unwrap();
            assert_eq!(targets.len(), if implements.is_empty() { 1 } else { 2 });
            assert_eq!(
                targets.contains(&FunctionId::method(TypeId::local("B"), "get")),
                !implements.is_empty()
            );
            // The interface's capabilities remain conservative for unknown
            // implementations; cold snapshots above are the semantic oracle.
            assert_eq!(
                syntax.recomputations(&QueryNode::EffectInventory(UnitId::ENTRY)),
                1
            );
        }
    }

    #[test]
    fn revision_enum_representation_invalidates_only_gc_consumers() {
        use super::super::{layout::TargetLayoutKey, tracked::QueryNode};
        use crate::semantic::ids::TypeId;
        let f = Fixture::new();
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        for (step, variants) in ["A", "A, B(i64)", "A, B(i64)", "A"].iter().enumerate() {
            f.write("main.wi", &format!("enum E {{ {variants} }} class Holder {{ pub value: E; }} class Other {{ pub value: i64; }} fn main() {{ let h = new Holder(E::A); println(1); }}"));
            assert!(f.compare(&mut warm));
            let actual = native_object(&warm, &f.0.join("main.wi"));
            let mut cold = AnalysisRevision::default();
            assert!(f.compare(&mut cold));
            assert_eq!(actual, native_object(&cold, &f.0.join("main.wi")));
            let syntax = warm.syntax.borrow();
            let id = TypeId::local("Holder");
            assert_eq!(
                syntax.recomputations(&QueryNode::ClassLayout(id)),
                usize::from(step == 0)
            );
            assert_eq!(
                syntax.recomputations(&QueryNode::GcLayout(id)),
                usize::from(step != 2)
            );
            assert_eq!(
                syntax.recomputations(&QueryNode::GcLayout(TypeId::local("Other"))),
                usize::from(step == 0)
            );
            let object = warm
                .frontend
                .as_ref()
                .unwrap()
                .db
                .layouts
                .object_layout(TargetLayoutKey::new(id, 8))
                .unwrap();
            assert_eq!(
                object.gc_trace().unwrap().mask,
                if step == 1 || step == 2 { 2 } else { 0 }
            );
        }
    }

    #[test]
    fn revision_signature_edit_loop_measures_actual_consumers() {
        for count in [8, 32, 128] {
            let f = Fixture::new();
            let unrelated = (0..count)
                .map(|i| format!("fn other_{i}() -> i64 {{ return {i}; }}\n"))
                .collect::<String>();
            let mut warm = AnalysisRevision::default();
            let _symbols = warm.symbols.enter();
            for (step, target) in [
                "fn target() -> i64 { return 1; }",
                "fn target() -> i64 { return 2; }",
                "fn target() -> String { return \"changed\"; }",
                "fn target() -> String { return \"again\"; }",
            ]
            .into_iter()
            .enumerate()
            {
                f.write(
                    "main.wi",
                    &format!("{target} fn caller() {{ println(target()); }} fn main() {{ caller(); }} {unrelated}"),
                );
                assert!(f.compare(&mut warm));
                let expected = match step {
                    0 => count + 3,
                    2 => 2,
                    _ => 1,
                };
                assert_eq!(warm.typechecks, expected);
                assert_eq!(warm.reused_bodies, count + 3 - expected);
                if step != 0 {
                    println!(
                        "ai_edit_loop unrelated={count} step={step} typechecks={} reused={} signature_edges={} distinct_signatures={} edge_visits={}",
                        warm.typechecks,
                        warm.reused_bodies,
                        warm.signature_edges,
                        warm.distinct_signatures,
                        warm.syntax.borrow().stats().dependency_edges_visited,
                    );
                }
            }
        }
    }

    #[test]
    fn revision_body_edit_rechecks_only_changed_function() {
        let f = Fixture::new();
        f.write(
            "main.wi",
            "import value; fn main() { println(value::get()); }",
        );
        f.write(
            "value.wi",
            "pub fn get() -> i64 { return 1; } pub fn unrelated() -> i64 { return 7; }",
        );
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        assert!(f.compare(&mut warm));
        assert_eq!(warm.typechecks, 3);
        f.write(
            "value.wi",
            "pub fn get() -> i64 { return 2; } pub fn unrelated() -> i64 { return 7; }",
        );
        assert!(f.compare(&mut warm));
        assert_eq!(warm.typechecks, 1);
        assert_eq!(warm.reused_bodies, 2);
    }

    #[test]
    fn revision_shifted_type_declaration_keeps_function_value_keys() {
        // indirect-call keys must not depend on declaration
        // offsets, since a reused body keeps the keys it was checked with
        // while a re-checked one gets fresh keys.
        let f = Fixture::new();
        f.write("main.wi", "import sim; fn main() { println(sim::run(0)); }");
        f.write("data.wi", "pub class Patient { pub id: i64; }");
        f.write(
            "pq.wi",
            "import data::Patient; pub fn check(less: fn(Patient, Patient) -> bool) -> bool { let p = new Patient(1); return less(p, p); }",
        );
        let sim = |bias: i64| {
            format!(
                "import pq; import data::Patient; fn target(p: Patient) -> bool {{ return p.id > 0; }} fn make(b: i64) -> fn(Patient, Patient) -> bool {{ return |a: Patient, c: Patient| target(a) && b >= {bias}; }} pub fn run(b: i64) -> bool {{ return pq::check(make(b)); }}"
            )
        };
        f.write("sim.wi", &sim(0));
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        assert!(f.compare(&mut warm));
        // Shift `Patient`, then re-check only `make` (and its lambda).
        f.write(
            "data.wi",
            "\n// moved\n\npub class Patient { pub id: i64; }",
        );
        f.write("sim.wi", &sim(1));
        assert!(f.compare(&mut warm));
        assert!(warm.reused_bodies > 0);
        assert!(warm.typechecks > 0);
    }

    #[test]
    fn revision_whitespace_and_offset_edits_keep_semantic_bodies() {
        let f = Fixture::new();
        f.write(
            "main.wi",
            "import value; fn main() { println(value::get()); }",
        );
        f.write("value.wi", "pub fn get() -> i64 { let f = |x: i64| x + 1; return f(1); } pub fn untouched() -> i64 { return 7; }");
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        assert!(f.compare(&mut warm));
        let count = warm.typechecks;
        f.write("value.wi", "\n// moved\npub fn get() -> i64 {\n let f = |x: i64| x + 1;\n return f(1);\n }\n pub fn untouched() -> i64 { return 7; }\n");
        assert!(f.compare(&mut warm));
        assert_eq!(warm.typechecks, 0);
        assert_eq!(warm.reused_bodies, count);
        f.write("value.wi", "\n pub fn get( ) -> i64 { let   f = | x : i64 | x + 1; return   f( 1 ); }\n pub fn untouched( ) -> i64 { return 7; }\n");
        assert!(f.compare(&mut warm));
        assert_eq!(warm.typechecks, 0);
        assert_eq!(warm.reused_bodies, count);
        f.write(
            "value.wi",
            "pub fn get() -> i64 { return 2000; } pub fn untouched() -> i64 { return 7; }",
        );
        assert!(f.compare(&mut warm));
        assert_eq!(warm.typechecks, 1);
        assert_eq!(warm.reused_bodies, 2);
    }

    #[test]
    fn revision_reuses_typed_bodies_and_invalidates_dependents() {
        let f = Fixture::new();
        f.write("main.wi", "import caller; import independent; fn main() { println(caller::call()); independent::run(); }");
        f.write(
            "caller.wi",
            "import value; pub fn call() -> i64 { return value::get(); }",
        );
        f.write("value.wi", "pub fn get() -> i64 { return 1; }");
        f.write("independent.wi", "pub fn run() { let f = |x: i64| { let g = |y: i64| y + x; return g(1); }; println(f(1)); }");
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        assert!(f.compare(&mut warm));
        let initial = warm.typechecks;
        assert!(initial >= 6, "{initial}");
        assert!(f.compare(&mut warm));
        assert_eq!(warm.typechecks, 0);
        assert_eq!(warm.reused_bodies, initial);
        f.write("value.wi", "pub fn get() -> i64 { return 20; }");
        assert!(f.compare(&mut warm));
        assert_eq!(warm.typechecks, 1);
        assert_eq!(warm.reused_bodies, initial - 1);
        f.write("value.wi", "pub fn get() -> String { return \"changed\"; }");
        assert!(!f.compare(&mut warm));
        f.write("value.wi", "pub fn get() -> i64 { return 1; }");
        assert!(f.compare(&mut warm));
        assert_eq!(warm.typechecks, 1);
    }
    #[test]
    fn revision_signature_and_type_changes_preserve_unrelated_units() {
        let f = Fixture::new();
        f.write(
            "main.wi",
            "import caller; import independent; fn main() { caller::call(); independent::run(); }",
        );
        f.write(
            "caller.wi",
            "import value; pub fn call() { println(value::get()); }",
        );
        f.write("independent.wi", "pub fn run() {}");
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        for source in [
            "pub fn get() -> i64 { return 1; }",
            "pub fn get() -> String { return \"value\"; }",
        ] {
            f.write("value.wi", source);
            assert!(f.compare(&mut warm));
        }
        assert_eq!((warm.typechecks, warm.reused_bodies), (2, 2));
        f.write(
            "main.wi",
            "import caller; import independent; fn main() { independent::run(); }",
        );
        f.write("value.wi", "pub class Value { pub field: i64; }");
        f.write(
            "caller.wi",
            "import value; pub fn call(v: value::Value) { println(v.field); }",
        );
        assert!(f.compare(&mut warm));
        f.write("value.wi", "pub class Value { pub field: String; }");
        assert!(f.compare(&mut warm));
        assert_eq!(warm.reused_bodies, 2);
        assert_eq!(warm.typechecks, 1);
        f.write(
            "caller.wi",
            "import value; pub fn call(v: value::Value) { let x: i64 = v.field; }",
        );
        assert!(!f.compare(&mut warm));
    }

    #[test]
    fn revision_imported_value_constructors_match_cold_after_declaration_edits() {
        let f = Fixture::new();
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        for (name, body) in [
            ("A", "pub x: i64;"),
            ("B", "pub x: i64;"),
            (
                "B",
                "pub x: i64; pub init(self, n: i64) { self.x = 10 / n; }",
            ),
            ("B", "pub x: i64;"),
        ] {
            f.write(
                "model.wi",
                &format!("pub class {name} {{ {body} }} pub enum E {{ {name}(i64) }}"),
            );
            f.write("main.wi", &format!("import model; fn make(n: i64) -> model::{name} {{ return new model::{name}(n); }} fn value() -> model::E {{ return model::E::{name}(1); }} fn main() {{}}"));
            assert!(f.compare(&mut warm));
            assert!(f.compare(&mut warm));
        }
    }

    #[test]
    fn revision_preserves_defaults_constructors_statics_and_nested_lambdas() {
        let f = Fixture::new();
        f.write("main.wi", r#"
            interface I { fn value(self) -> i64 { let f = |x: i64| x + 1; return f(1); } }
            class A implements I {}
            class B implements I {}
            class C {
                pub static value: i64 = 1;
                n: i64;
                pub init(self, n: i64) { let f = |x: i64| x + n; self.n = f(1); }
                pub fn get(self) -> i64 { return self.n; }
            }
            fn main() { let c = new C(1); println(new A().value() + new B().value() + c.get() + C::value); }
        "#);
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        assert!(f.compare(&mut warm));
        let old = std::rc::Rc::downgrade(
            &warm
                .frontend
                .as_ref()
                .unwrap()
                .module_graph
                .artifacts
                .as_ref()
                .unwrap()
                .store,
        );
        for _ in 0..3 {
            assert!(f.compare(&mut warm));
            assert_eq!(warm.typechecks, 0);
        }
        assert!(old.upgrade().is_none(), "obsolete pack retained");
    }

    #[test]
    fn revision_counts_scale_with_invalidated_modules() {
        for n in [16, 64, 256] {
            let f = Fixture::new();
            let mut entry = String::new();
            for i in 0..n {
                entry.push_str(&format!("import m{i};\n"));
                f.write(
                    &format!("m{i}.wi"),
                    &format!("pub fn value() -> i64 {{ return {i}; }}"),
                );
            }
            entry.push_str("fn main() { println(m0::value()); }");
            f.write("main.wi", &entry);
            let mut warm = AnalysisRevision::default();
            let _symbols = warm.symbols.enter();
            assert!(f.compare(&mut warm));
            assert_eq!(warm.typechecks, n + 1);
            assert!(f.compare(&mut warm));
            assert_eq!((warm.typechecks, warm.reused_bodies), (0, n + 1));
            f.write("m0.wi", "pub fn value() -> i64 { return 1000; }");
            assert!(f.compare(&mut warm));
            assert_eq!((warm.typechecks, warm.reused_bodies), (1, n));
            // Inputs also include the bundled standard unit.
            assert_eq!(warm.input_visits, n + 2);
            assert_eq!(warm.invalidation_visits, 0);
            println!(
                "revision modules={n} rechecked={} reused={} retained_bytes={}",
                warm.typechecks, warm.reused_bodies, warm.retained_artifact_bytes
            );
        }
    }
    #[test]
    fn revision_imported_defaults_follow_changed_source_and_release_artifacts() {
        let f = Fixture::new();
        f.write("main.wi", "import a; import b; import independent; fn main() { println(new a::A().value() + new b::B().value()); }");
        f.write(
            "a.wi",
            "import proto::Value; pub class A implements Value {}",
        );
        f.write(
            "b.wi",
            "import proto::Value; pub class B implements Value {}",
        );
        f.write("independent.wi", "pub fn untouched() {}");
        f.write("proto.wi", "pub interface Value { fn value(self) -> i64 { let f = |x: i64| { let g = |y: i64| y + 1; return g(x); }; return f(1); } }");
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        assert!(f.compare(&mut warm));
        assert!(f.compare(&mut warm));
        assert_eq!(warm.typechecks, 0);
        f.write(
            "proto.wi",
            "pub interface Value { fn value(self) -> i64 { return 20; } }",
        );
        assert!(f.compare(&mut warm));
        assert_eq!(warm.reused_bodies, 2);
    }

    #[test]
    fn revision_preemption_obligations_follow_entry_implementations() {
        let f = Fixture::new();
        f.write("lib.wi", "pub interface I extends Sync { fn get(self)->i64; } pub fn read(i:I)->i64{return i.get();} pub fn apply(f:fn(i64)->i64)->i64{return f(41);}");
        let prefix = "import lib; class Box implements lib::I { pub fn get(self)->i64{return 42;} } fn add(x:i64)->i64{return x+1;}";
        let good = format!(
            "{prefix} fn main(){{println((spawn lib::read(new Box())).join());println((spawn lib::apply(add)).join());}}"
        );
        f.write("main.wi", &good);
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        let accepted = f.compare(&mut warm);
        if !accepted {
            let mut diagnostics = Diagnostics::default();
            let _ = CompilerSession::new(
                f.0.join("main.wi").to_str().unwrap(),
                "",
                &crate::CompilerOptions::debug(),
                None,
            )
            .analysis_with_emitter(&mut diagnostics);
            panic!("known implementation source rejected: {:?}", diagnostics.0);
        }
        assert!(f.compare(&mut warm));
        assert_eq!(warm.typechecks, 0);
        f.write(
            "main.wi",
            "import lib; fn run(i:lib::I)->i64{return (spawn lib::read(i)).join();} fn main(){}",
        );
        assert!(!f.compare(&mut warm));
        f.write("main.wi", &good);
        assert!(f.compare(&mut warm));
    }

    #[test]
    fn revision_standalone_default_import_routes_match_cold() {
        // 5 source spellings x direct/inherited interface x both consumer orders.
        // Every route must receive the same canonical default, including edits.
        for (imports, interface) in [
            ("import proto::Value;", "Value"),
            ("import proto::Value as Contract;", "Contract"),
            ("import proto;", "proto::Value"),
            ("import proto as p;", "p::Value"),
            ("import proto as p; import proto::Value;", "Value"),
        ] {
            for inherited in [false, true] {
                for reversed in [false, true] {
                    let f = Fixture::new();
                    let entry_imports = if reversed {
                        "import b; import a;"
                    } else {
                        "import a; import b;"
                    };
                    f.write("main.wi", &format!("{entry_imports} fn main() {{ println(new a::A().value() + new b::B().value()); }}"));
                    for (module, class) in [("a.wi", "A"), ("b.wi", "B")] {
                        f.write(
                            module,
                            &format!("{imports} pub class {class} implements {interface} {{}}"),
                        );
                    }
                    let mut warm = AnalysisRevision::default();
                    let _symbols = warm.symbols.enter();
                    for value in [1, 20] {
                        let source = if inherited {
                            format!(
                                "pub interface Base {{ fn value(self) -> i64 {{ return {value}; }} }} pub interface Value extends Base {{}}"
                            )
                        } else {
                            format!(
                                "pub interface Value {{ fn value(self) -> i64 {{ return {value}; }} }}"
                            )
                        };
                        f.write("proto.wi", &source);
                        assert!(
                            f.compare(&mut warm),
                            "imports={imports} inherited={inherited} reversed={reversed} value={value}"
                        );
                        // An unchanged revision must reuse all bodies.
                        assert!(f.compare(&mut warm));
                        assert_eq!(warm.typechecks, 0);
                    }
                }
            }
        }
    }

    #[test]
    fn revision_invalidation_visits_chain_and_fanout_edges_once() {
        for chain in [false, true] {
            for n in [8, 16, 32] {
                let f = Fixture::new();
                let mut entry = "import independent;\n".to_owned();
                f.write("independent.wi", "pub fn untouched() {}");
                for i in 0..n {
                    entry.push_str(&format!("import m{i};\n"));
                    let source = if i == 0 {
                        "pub fn value() -> i64 { return 1; }".into()
                    } else {
                        let dep = if chain { i - 1 } else { 0 };
                        format!(
                            "import m{dep}; pub fn value() -> i64 {{ return m{dep}::value(); }}"
                        )
                    };
                    f.write(&format!("m{i}.wi"), &source);
                }
                entry.push_str("fn main() {}");
                f.write("main.wi", &entry);
                let mut warm = AnalysisRevision::default();
                let _symbols = warm.symbols.enter();
                assert!(f.compare(&mut warm));
                f.write("m0.wi", "pub fn value() -> i64 { return 2; }");
                assert!(f.compare(&mut warm));
                assert_eq!((warm.typechecks, warm.reused_bodies), (1, n + 1));
                // Inputs also include the bundled standard unit.
                assert_eq!(warm.input_visits, n + 3);
                assert_eq!(warm.invalidation_visits, 0);
                println!(
                    "revision shape={} modules={n} invalidation_edges={} rechecked={} reused={}",
                    if chain { "chain" } else { "fanout" },
                    warm.invalidation_visits,
                    warm.typechecks,
                    warm.reused_bodies
                );
            }
        }
    }

    #[test]
    fn revision_rejects_failed_inputs_restarts_configuration_and_retains_topology() {
        let f = Fixture::new();
        f.write("main.wi", "fn main() {}");
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        assert!(f.compare(&mut warm));
        let accepted_revision = warm.tracked.revision();
        for invalid in ["fn main() { missing(); }", "fn main( {", "fn main() { ` }"] {
            f.write("main.wi", invalid);
            assert!(!f.compare(&mut warm));
            assert_eq!(warm.tracked.revision(), accepted_revision);
        }
        f.write("main.wi", "fn main() {}");
        assert!(f.compare(&mut warm));
        assert_eq!(warm.typechecks, 0);
        assert_eq!(warm.tracked.revision(), accepted_revision);
        let path = f.0.join("main.wi");
        let options = crate::CompilerOptions::release();
        warm.analyze(
            CompilerSession::new(path.to_str().unwrap(), "", &options, None),
            &mut Diagnostics::default(),
        )
        .unwrap();
        assert_eq!((warm.typechecks, warm.reused_bodies), (1, 0));
        assert_eq!(warm.tracked.revision().0, accepted_revision.0 + 1);
        f.write("dep.wi", "pub fn f() {}");
        f.write("main.wi", "import dep; fn main() {}");
        assert!(f.compare(&mut warm));
        assert_eq!((warm.typechecks, warm.reused_bodies), (2, 0));
        f.write("main.wi", "fn main() {}");
        assert!(f.compare(&mut warm));
        assert_eq!((warm.typechecks, warm.reused_bodies), (0, 1));
    }
    #[test]
    fn verification_revision_compiler_stamp_invalidates_reuse() {
        let f = Fixture::new();
        f.write("main.wi", "fn helper() {} fn main() { helper(); }");
        let path = f.0.join("main.wi");
        let options = crate::CompilerOptions::debug();
        let session = || CompilerSession::new(path.to_str().unwrap(), "", &options, None);
        let mut warm = AnalysisRevision::default();
        let first = warm
            .analyze_verification(session(), &mut Diagnostics::default())
            .unwrap();
        warm.analyze_verification(session(), &mut Diagnostics::default())
            .unwrap();
        assert_eq!(warm.typechecks, 0);
        // A live revision cannot cross an executable replacement. Inject an
        // incompatible stamp to exercise the same configuration invalidation.
        warm.tracked
            .accept(vec![(
                tracked::InputNode::CompilerStamp,
                captured::bytes(b"different compiler".to_vec()),
            )])
            .unwrap();
        let next = warm
            .analyze_verification(session(), &mut Diagnostics::default())
            .unwrap();
        assert_eq!(warm.typechecks, 2);
        assert_eq!(
            serde_json::to_value(first).unwrap(),
            serde_json::to_value(next).unwrap()
        );
    }

    #[test]
    fn revision_configuration_manifest_and_entry_boundaries_match_cold() {
        let f = Fixture::new();
        f.write("main.wi", "fn main() {}");
        f.write("project.toml", "[project]\nname='app'\nversion='1.0.0'\n");
        let path = f.0.join("main.wi");
        let options = crate::CompilerOptions::debug();
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        let mut compare = |project: Option<std::path::PathBuf>| {
            let session =
                || CompilerSession::new(path.to_str().unwrap(), "", &options, project.clone());
            let mut a = Diagnostics::default();
            let mut b = Diagnostics::default();
            let incremental = warm.analyze(session(), &mut a).unwrap();
            let cold = session().analysis_with_emitter(&mut b).unwrap();
            assert_eq!(a.0, b.0);
            assert_eq!(
                serde_json::to_value(incremental).unwrap(),
                serde_json::to_value(cold).unwrap()
            );
            warm.typechecks
        };
        assert_eq!(compare(Some(f.0.clone())), 1);
        assert_eq!(compare(Some(f.0.clone())), 0);
        f.write(
            "project.toml",
            "[project]\nname='app'\nversion='1.0.0'\n# edited manifest\n",
        );
        assert_eq!(compare(Some(f.0.clone())), 1);
        assert_eq!(compare(Some(f.0.clone())), 0);
        assert_eq!(compare(None), 1);
        assert_eq!(compare(None), 0);
        // Moving to another entry never reuses its resolver-local identities.
        let other = Fixture::new();
        other.write("main.wi", "fn main() {}");
        assert!(other.compare(&mut warm));
        assert_eq!(warm.typechecks, 1);
    }
    #[test]
    #[ignore = "10k-function productionization measurement; run explicitly"]
    fn revision_ten_thousand_functions_fit_query_budget() {
        for shape in ["fanout", "chain", "diamond"] {
            let f = Fixture::new();
            let mut main = String::new();
            for module in 0..100 {
                main.push_str(&format!("import m{module};\n"));
                let targets: Vec<usize> = match shape {
                    "fanout" if module < 99 => vec![99],
                    "chain" if module < 99 => vec![module + 1],
                    "diamond" => {
                        let mut targets: Vec<_> = [2 * module + 1, 2 * module + 2]
                            .into_iter()
                            .filter(|&t| t < 100)
                            .collect();
                        if targets.is_empty() && module < 99 {
                            targets.push(99);
                        }
                        targets
                    }
                    _ => vec![],
                };
                let mut source: String = targets
                    .iter()
                    .map(|target| format!("import m{target};\n"))
                    .collect();
                for function in 0..100 {
                    let body = if targets.is_empty() {
                        "1".into()
                    } else {
                        targets
                            .iter()
                            .map(|target| format!("m{target}::function_{function}()"))
                            .collect::<Vec<_>>()
                            .join(" + ")
                    };
                    source.push_str(&format!(
                        "pub fn function_{function}() -> i64 {{ return {body}; }}\n"
                    ));
                }
                f.write(&format!("m{module}.wi"), &source);
            }
            main.push_str("fn main() { println(m0::function_0()); }");
            f.write("main.wi", &main);
            let path = f.0.join("main.wi");
            let options = crate::CompilerOptions::debug();
            let mut revision = AnalysisRevision::default();
            for step in 0..2 {
                if step == 1 {
                    let path = f.0.join("m99.wi");
                    let source = std::fs::read_to_string(&path).unwrap().replacen(
                        "return 1;",
                        "return 2;",
                        1,
                    );
                    std::fs::write(path, source).unwrap();
                }
                revision
                    .analyze(
                        CompilerSession::new(path.to_str().unwrap(), "", &options, None),
                        &mut Diagnostics::default(),
                    )
                    .unwrap();
                println!(
                    "ten_thousand shape={shape} step={step} typechecks={} stats={}",
                    revision.typechecks, revision.incremental_stats
                );
                assert_eq!(revision.typechecks, if step == 0 { 10_001 } else { 1 });
            }
        }
    }
    /// Query nodes, edges and bytes of an empty program: the fixed share of
    /// the bundled standard unit that bounds below are measured on top of.
    fn empty_program_stats() -> (u64, u64, u64) {
        let f = Fixture::new();
        f.write("main.wi", "fn main() {}");
        let mut revision = AnalysisRevision::default();
        let _symbols = revision.symbols.enter();
        assert!(f.compare(&mut revision));
        let stat = |key: &str| revision.incremental_stats[key].as_u64().unwrap();
        (
            stat("query_nodes"),
            stat("dependency_edges"),
            stat("retained_query_bytes"),
        )
    }

    #[test]
    fn revision_long_edit_session_keeps_graph_and_artifacts_bounded() {
        let (base_nodes, base_edges, base_bytes) = empty_program_stats();
        let f = Fixture::new();
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        let mut peak_nodes = 0;
        let mut peak_edges = 0;
        let mut peak_artifacts = 0;
        let mut peak_query_bytes = 0;
        let mut first_artifacts = None;
        for step in 0..200 {
            f.write("main.wi", &format!("fn renamed_{step}() -> i64 {{ return {step}; }} fn main() {{ println(renamed_{step}()); }}"));
            assert!(f.compare(&mut warm));
            let nodes = warm.incremental_stats["query_nodes"].as_u64().unwrap() - base_nodes;
            let edges = warm.incremental_stats["dependency_edges"].as_u64().unwrap() - base_edges;
            peak_nodes = peak_nodes.max(nodes);
            peak_edges = peak_edges.max(edges);
            peak_artifacts = peak_artifacts.max(warm.retained_artifact_bytes);
            let query_bytes = warm.incremental_stats["retained_query_bytes"]
                .as_u64()
                .unwrap()
                - base_bytes;
            peak_query_bytes = peak_query_bytes.max(query_bytes);
            assert_eq!(
                warm.incremental_stats["semantic_check_entries"], 4,
                "edit {step}"
            );
            assert!(nodes < 100, "edit {step}: {nodes} nodes");
            assert!(edges < 300, "edit {step}: {edges} edges");
            // The first revision retains the std/prelude artifacts; later
            // edits must not accumulate stale artifacts on top of them.
            let first = *first_artifacts.get_or_insert(warm.retained_artifact_bytes);
            assert!(first < 400_000, "baseline artifacts: {first} bytes");
            assert!(
                warm.retained_artifact_bytes < first + 10_000,
                "edit {step}: {} artifact bytes after a {first}-byte baseline",
                warm.retained_artifact_bytes
            );
            assert!(
                query_bytes < 2_000_000,
                "edit {step}: {query_bytes} query bytes"
            );
        }
        println!(
            "edits=200 peak_nodes={peak_nodes} peak_edges={peak_edges} peak_artifact_bytes={peak_artifacts} peak_query_bytes={peak_query_bytes}"
        );
    }

    #[test]
    fn revision_artifact_limit_rejects_candidate_without_losing_previous() {
        let f = Fixture::new();
        f.write("main.wi", "fn main() {}");
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        assert!(f.compare(&mut warm));
        let old = std::rc::Rc::downgrade(
            &warm
                .frontend
                .as_ref()
                .unwrap()
                .module_graph
                .artifacts
                .as_ref()
                .unwrap()
                .store,
        );
        let before = warm.retained_artifact_bytes;
        f.write("main.wi", "fn main() { println(1); }");
        let path = f.0.join("main.wi");
        let options = crate::CompilerOptions::debug();
        let error = warm
            .analyze_bounded(
                CompilerSession::new(path.to_str().unwrap(), "", &options, None),
                &mut Diagnostics::default(),
                1,
            )
            .unwrap_err();
        assert!(error.to_string().contains("revision artifacts exceed"));
        assert!(old.upgrade().is_some());
        assert_eq!(warm.retained_artifact_bytes, before);
        f.write("main.wi", "fn main() {}");
        assert!(f.compare(&mut warm));
        assert_eq!(warm.typechecks, 0);
        assert!(old.upgrade().is_none());
    }

    fn assert_nested_revision_bytes(depth: usize) {
        let (_, _, base_bytes) = empty_program_stats();
        let f = Fixture::new();
        use std::fmt::Write;
        let mut source = "fn f(x: i64) -> i64 { ".to_owned();
        for i in 0..depth {
            write!(source, "let l{i} = |x: i64| {{ ").unwrap();
        }
        source.push_str("return x;");
        for i in (0..depth).rev() {
            write!(source, " }}; return l{i}(x);").unwrap();
        }
        source.push_str(" } fn main() { println(f(1)); }");
        f.write("main.wi", &source);
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        assert!(f.compare(&mut warm));
        assert!(f.compare(&mut warm));
        assert_eq!((warm.typechecks, warm.reused_bodies), (0, depth + 2));
        let bytes = warm.incremental_stats["retained_query_bytes"]
            .as_u64()
            .unwrap()
            - base_bytes;
        // A deterministic conservative bound, including map slack and
        // all query families, rules out per-lambda whole-tree copies.
        // Current typed effect/capture metadata retains about 65 KiB per lambda;
        // include that fixed per-body payload rather than the older 60 KiB limit.
        assert!(
            bytes < 200_000 + 70_000 * depth as u64,
            "depth={depth}: accounted {bytes} bytes"
        );
        println!(
            "revision lambda_depth={depth} source_bytes={} rechecked=0 reused={} retained_bytes={} query_bytes={bytes}",
            source.len(),
            depth + 2,
            warm.retained_artifact_bytes
        );
    }

    #[test]
    fn revision_deep_lambda_query_bytes_are_linear() {
        // Keep the separate 1 MiB regression through depth 256. The deep
        // end-to-end fixture exceeds that stack bound even without JSON pairs;
        // this test isolates its byte budget from the small-stack regression.
        std::thread::Builder::new()
            .stack_size(8 * 1024 * 1024)
            .spawn(|| {
                for depth in [512, 1024] {
                    assert_nested_revision_bytes(depth);
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn revision_reuse_scales_with_body_count_and_lambda_depth() {
        // Exercise query-backed nested lambdas below every CI target's default
        // test stack. Increasing depth must not nest synchronous query drivers
        // or dependency validation. On Linux debug the minimum stack is about
        // 236 KiB at every depth up to 256, while the former per-level
        // validation recursion overflowed this 1 MiB bound.
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(|| {
                for n in [16, 64, 256] {
                    let f = Fixture::new();
                    f.write(
                        "main.wi",
                        "import library; import value; fn main() { println(value::get()); }",
                    );
                    f.write(
                        "library.wi",
                        &(0..n)
                            .map(|i| format!("pub fn body_{i}() -> i64 {{ return {i}; }}\n"))
                            .collect::<String>(),
                    );
                    f.write("value.wi", "pub fn get() -> i64 { return 1; }");
                    let mut warm = AnalysisRevision::default();
                    let _symbols = warm.symbols.enter();
                    assert!(f.compare(&mut warm));
                    f.write("value.wi", "pub fn get() -> i64 { return 2; }");
                    assert!(f.compare(&mut warm));
                    assert_eq!((warm.typechecks, warm.reused_bodies), (1, n + 1));
                    println!(
                        "revision bodies={n} rechecked=1 reused={} retained_bytes={}",
                        warm.reused_bodies, warm.retained_artifact_bytes
                    );
                }
                for depth in [4, 16, 64, 256] {
                    assert_nested_revision_bytes(depth);
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn revision_imported_loan_retention_and_pending_labels_match_cold() {
        for retained_operation in ["sink(value);", "let saved = || value[0];"] {
            for (boundary, code) in [
                ("let owned = Mutex::new(value);", "E2408"),
                ("let task = spawn consume(value); task.join();", "E2408"),
            ] {
                let f = Fixture::new();
                let mut warm = AnalysisRevision::default();
                let _symbols = warm.symbols.enter();
                let entry = f.0.join("main.wi");
                let mut options = crate::CompilerOptions::debug();
                options.enforce_send_sync = true;
                for (retaining, prefix) in [
                    (false, ""),
                    (false, "// moved importer\n"),
                    (true, "// moved importer\n"),
                    (true, "\n// moved importer again\n"),
                    (false, "\n// moved importer again\n"),
                ] {
                    let operation = if retaining {
                        retained_operation
                    } else {
                        "println(value[0]);"
                    };
                    f.write("worker.wi", &format!("import std::collections::Array; pub fn touch(value: Array<i64>, sink: fn(Array<i64>)) {{ {operation} }}"));
                    let body =
                        format!("let value = [1]; worker::touch(value, consume); {boundary}");
                    let extra = (0..3)
                        .map(|i| format!("fn pending{i}() {{ {body} }}"))
                        .collect::<String>();
                    f.write("main.wi", &format!("{prefix}import std::collections::Array; import worker; fn consume(value: Array<i64>) {{ println(value[0]); }} {extra} fn main() {{ {body} }}"));
                    for _ in 0..2 {
                        let session =
                            || CompilerSession::new(entry.to_str().unwrap(), "", &options, None);
                        let mut incremental_diagnostics = Diagnostics::default();
                        let mut cold_diagnostics = Diagnostics::default();
                        let incremental = warm.analyze(session(), &mut incremental_diagnostics);
                        let cold = session().analysis_with_emitter(&mut cold_diagnostics);
                        assert_eq!(
                            incremental_diagnostics.0, cold_diagnostics.0,
                            "retaining={retaining}, boundary={boundary}, prefix={prefix:?}"
                        );
                        assert_eq!(
                            incremental.is_ok(),
                            !retaining,
                            "{:?}",
                            incremental_diagnostics.0
                        );
                        assert_eq!(cold.is_ok(), !retaining, "{:?}", cold_diagnostics.0);
                        if retaining {
                            assert_eq!(
                                incremental_diagnostics
                                    .0
                                    .iter()
                                    .filter(|diagnostic| diagnostic["code"] == code)
                                    .count(),
                                4,
                                "missing {code}: {:?}",
                                incremental_diagnostics.0
                            );
                        }
                    }
                    if !retaining {
                        assert_eq!(
                            warm.typechecks, 0,
                            "unchanged successful revision reuses all bodies"
                        );
                        assert!(warm.reused_bodies > 0);
                    }
                }
            }
        }
    }

    #[test]
    fn revision_task_loan_diagnostics_merge_and_recover_after_edits() {
        let f = Fixture::new();
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        let entry = f.0.join("main.wi");
        let mut options = crate::CompilerOptions::debug();
        options.enforce_send_sync = true;
        for (sending, prefix, condition) in [
            ("", "", "flag"),
            ("", "// shifted\n", "flag"),
            ("@sending", "// shifted\n", "flag"),
            ("@sending", "// shifted\n", "true"),
            ("@sending", "// shifted\n", "flag"),
            ("", "\n// shifted again\n", "flag"),
        ] {
            f.write("main.wi", &format!("{prefix}import std::collections::Array; {sending} fn make() -> Array<i64> {{ return [1]; }} fn take(a: Array<i64>) {{}} fn main() {{ let a = make(); let alias = a; let t = spawn take(a); let flag = true; if {condition} {{ t.join(); }} println(alias[0]); }}"));
            for _ in 0..2 {
                let session = || CompilerSession::new(entry.to_str().unwrap(), "", &options, None);
                let mut incremental_diagnostics = Diagnostics::default();
                let mut cold_diagnostics = Diagnostics::default();
                let incremental = warm.analyze(session(), &mut incremental_diagnostics);
                let cold = session().analysis_with_emitter(&mut cold_diagnostics);
                if condition == "true" {
                    assert!(incremental.is_ok() && cold.is_ok());
                    assert_eq!(incremental_diagnostics.0, cold_diagnostics.0);
                    continue;
                }
                assert!(incremental.is_err() && cold.is_err());
                assert_eq!(incremental_diagnostics.0, cold_diagnostics.0);
                let loans: Vec<_> = incremental_diagnostics
                    .0
                    .iter()
                    .filter(|d| d["code"] == "E2408" && d.get("task_loan_origin").is_some())
                    .collect();
                assert_eq!(loans.len(), 1, "{:?}", incremental_diagnostics.0);
                let text = serde_json::to_string(loans[0]).unwrap();
                assert_eq!(text.contains("stays lent"), !sending.is_empty(), "{text}");
                assert_eq!(
                    text.contains("cannot lend a borrowed"),
                    sending.is_empty(),
                    "{text}"
                );
                // This test emitter serializes the internal cache payload.
                assert!(loans[0].get("task_loan_origin").is_some(), "{text}");
            }
        }
    }

    #[test]
    fn revision_task_loan_transitive_witness_matches_cold_after_edits() {
        let f = Fixture::new();
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        let entry = f.0.join("main.wi");
        let mut options = crate::CompilerOptions::debug();
        options.enforce_send_sync = true;
        for (sending, prefix) in [
            ("", ""),
            ("", "// shifted\n"),
            ("@sending", "// shifted\n"),
            ("", "\n// shifted again\n"),
        ] {
            f.write("main.wi", &format!("{prefix}import std::collections::Array; class Song {{ pub notes: Array<i64>; }} class Out {{ pub data: Array<i64>; }} {sending} fn render(s: Song) -> Array<i64> {{ return [1]; }} fn helper(s: Song, ch: Channel<Out>) {{ ch.send(new Out(render(s))); }} fn play(s: Song, ch: Channel<Out>) {{ helper(s, ch); }} fn main() {{ let song = new Song([1]); let ch: Channel<Out> = Channel::new(); (spawn play(song, ch)).join(); }}"));
            for _ in 0..2 {
                let session = || CompilerSession::new(entry.to_str().unwrap(), "", &options, None);
                let mut incremental_diagnostics = Diagnostics::default();
                let mut cold_diagnostics = Diagnostics::default();
                let incremental = warm.analyze(session(), &mut incremental_diagnostics);
                let cold = session().analysis_with_emitter(&mut cold_diagnostics);
                assert_eq!(incremental.is_ok(), !sending.is_empty());
                assert_eq!(cold.is_ok(), !sending.is_empty());
                assert_eq!(incremental_diagnostics.0, cold_diagnostics.0);
                if sending.is_empty() {
                    let transfer = incremental_diagnostics
                        .0
                        .iter()
                        .find(|d| d["code"] == "E2408")
                        .unwrap();
                    let primary = &transfer["labels"][0]["span"];
                    let loan = incremental_diagnostics
                        .0
                        .iter()
                        .find(|d| d["code"] == "E2408" && d.get("task_loan_origin").is_some())
                        .unwrap();
                    assert!(
                        loan["labels"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|label| label["kind"] == "Secondary" && &label["span"] == primary),
                        "{loan}"
                    );
                }
            }
        }
    }

    #[test]
    fn revision_imported_interface_waits_match_cold_after_body_edits() {
        let f = Fixture::new();
        f.write(
            "main.wi",
            "import pairing; fn round(p: pairing::Pairing) { p.pairings(); } fn main() {}",
        );
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        for body in ["", "self.channel.recv();", ""] {
            f.write("pairing.wi", &format!("pub interface Pairing {{ fn pairings(self); }} pub class Lottery implements Pairing {{ pub channel: Channel<i64>; pub fn pairings(self) {{ {body} }} }}"));
            assert!(f.compare(&mut warm));
            assert!(f.compare(&mut warm));
            assert_eq!(warm.typechecks, 0);
        }
    }

    #[test]
    fn revision_imported_lock_default_edits_match_cold() {
        let f = Fixture::new();
        f.write("main.wi", "import impls; fn main() { let m = Mutex::new(0); let ch: Channel<i64> = Channel::new(); let runner = new impls::Runner(); lock m as value { runner.run(ch); } }");
        f.write(
            "impls.wi",
            "import proto; pub class Runner implements proto::Receiver {}",
        );
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        for (prefix, body, allowed) in [
            ("", "", true),
            ("", "ch.recv();", false),
            ("\n\n", "ch.recv();", false),
            ("", "", true),
        ] {
            f.write("proto.wi", &format!("{prefix}pub interface Receiver extends Send {{ fn run(self, ch: Channel<i64>) {{ {body} }} }}"));
            assert_eq!(f.compare(&mut warm), allowed);
            assert_eq!(f.compare(&mut warm), allowed);
        }
    }

    #[test]
    fn revision_imported_lock_wait_async_and_witness_edits_match_cold() {
        // The consumer stays fixed per call form. Imported waiting-effect and
        // witness-coordinate edits must invalidate ordinary lock-held calls.
        // Spawn publishes a child; its waiting body runs outside this lock.
        for start in ["", "spawn "] {
            let f = Fixture::new();
            let mut warm = AnalysisRevision::default();
            let _symbols = warm.symbols.enter();
            f.write("main.wi", &format!("import worker; fn main() {{ let m = Mutex::new(0); let ch: Channel<i64> = Channel::new(); lock m as value {{ {start}worker::run(ch); }} }}"));
            for (body, sync_allowed) in [
                ("pub fn run(ch: Channel<i64>) {}", true),
                ("pub fn run(ch: Channel<i64>) { ch.recv(); }", false),
                ("\n\n pub fn run(ch: Channel<i64>) { ch.recv(); }", false),
                // Move the witness without changing the declaration contract.
                ("pub       fn run(ch: Channel<i64>) { ch.recv(); }", false),
                ("pub fn run(ch: Channel<i64>) { yield(); }", false),
                ("pub       fn run(ch: Channel<i64>) { ch.recv(); }", false),
                ("pub fn run(ch: Channel<i64>) {}", true),
            ] {
                let allowed = !start.is_empty() || sync_allowed;
                f.write("worker.wi", body);
                assert_eq!(f.compare(&mut warm), allowed, "{start}{body}");
                assert_eq!(f.compare(&mut warm), allowed, "{start}{body}");
            }
        }
    }

    #[test]
    fn revision_effect_changes_recheck_lock_effects() {
        let f = Fixture::new();
        f.write("main.wi", "import value; import independent; fn main() { let mutex = Mutex::new(0); let ch: Channel<i64> = Channel::new(); lock mutex as n { let v = value::get(ch); } }");
        f.write("independent.wi", "pub fn untouched() {}");
        f.write(
            "value.wi",
            "pub fn get(ch: Channel<i64>) -> i64 { return 1; }",
        );
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        assert!(f.compare(&mut warm));
        assert!(f.compare(&mut warm));
        assert_eq!(warm.typechecks, 0);
        f.write(
            "value.wi",
            "pub fn get(ch: Channel<i64>) -> i64 { return ch.recv(); }",
        );
        assert!(!f.compare(&mut warm));
        // Rejected analyses do not publish successful-revision statistics.
        f.write(
            "value.wi",
            "pub fn get(ch: Channel<i64>) -> i64 { return 2; }",
        );
        assert!(f.compare(&mut warm));
        assert_eq!(warm.reused_bodies, 2);
    }
    #[test]
    fn revision_lambda_edit_in_generic_instantiation_keeps_effect_bindings() {
        let f = Fixture::new();
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        f.write("main.wi", "import sim; fn main() { println(sim::run(0)); }");
        f.write("data.wi", "pub class Patient { pub id: i64; }");
        f.write(
            "pq.wi",
            "pub class Heap<T> { less: fn(T, T) -> bool; pub init(self, less: fn(T, T) -> bool) { self.less = less; } pub fn check(self, x: T) -> bool { let less = self.less; return less(x, x); } }",
        );
        let sim = |bias: i64| {
            format!(
                "import pq::Heap; import data::Patient; fn target(p: Patient) -> bool {{ return p.id > 0; }} pub fn run(b: i64) -> bool {{ let h = new Heap<Patient>(|a: Patient, c: Patient| target(a) && b >= {bias}); return h.check(new Patient(1)); }}"
            )
        };
        f.write("sim.wi", &sim(0));
        assert!(f.compare(&mut warm));
        f.write("sim.wi", &sim(1));
        assert!(f.compare(&mut warm));
        f.write("sim.wi", &sim(0));
        assert!(f.compare(&mut warm));
    }
    #[test]
    fn revision_editor_effect_inventory_body_edits_match_cold() {
        let f = Fixture::new();
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        f.write(
            "main.wi",
            include_str!("../../tests/regressions/effect_inventory_editor/m2.wi"),
        );
        f.write(
            "buffer.wi",
            include_str!("../../tests/regressions/effect_inventory_editor/buffer.wi"),
        );
        let editor = include_str!("../../tests/regressions/effect_inventory_editor/edit.wi");
        for replacement in ["", "println(pos);", "", "println(s);"] {
            f.write(
                "edit.wi",
                &editor.replace(
                    "let op = Op::Insert(pos, s);",
                    &format!("{replacement} let op = Op::Insert(pos, s);"),
                ),
            );
            assert!(f.compare(&mut warm));
            assert!(f.compare(&mut warm));
        }
    }

    #[test]
    fn revision_generic_method_demand_changes_match_cold() {
        let f = Fixture::new();
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        let library = |second: &str| {
            format!(
                "pub class Cell<T> {{ pub value: T; pub fn first(self) -> T {{ return self.value; }} pub fn second(self) -> T {{ {second} }} }}"
            )
        };
        f.write("lib.wi", &library("return self.value;"));
        for method in ["first", "second", "first", "second"] {
            f.write(
                "main.wi",
                &format!("import lib::Cell; fn main() {{ println(new Cell<i64>(1).{method}()); }}"),
            );
            assert!(f.compare(&mut warm));
            assert!(f.compare(&mut warm));
        }
        f.write("lib.wi", &library("let x = self.value; return x;"));
        assert!(f.compare(&mut warm));
        f.write(
            "main.wi",
            "import lib::Cell; fn main() { let c = new Cell<i64>(1); }",
        );
        assert!(f.compare(&mut warm));
    }

    #[test]
    fn revision_generic_instances_bind_template_syntax() {
        let f = Fixture::new();
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        f.write("main.wi", "import lib; fn main() { println(lib::run()); }");
        let lib = |template: &str, user: &str| {
            format!(
                "interface Show<T> {{ fn get(self) -> T; fn show(self) -> T {{ return self.get(); }} }} class Num implements Show<i64> {{ pub fn get(self) -> i64 {{ return 1; }} }} class Counter {{ pub static base: i64 = 7; }} class Box<T> {{ pub static made: i64 = 3; pub v: T; pub fn get(self) -> T {{ {template} }} pub fn made(self) -> i64 {{ return Box::made; }} }} fn twice<T>(x: T, f: fn(T) -> T) -> T {{ return f(f(x)); }} pub fn run() -> i64 {{ let b = new Box<i64>(Counter::base); return twice(b.get(), |x: i64| x + {user}) + new Num().show() + b.made(); }}"
            )
        };
        f.write("lib.wi", &lib("return self.v;", "1"));
        assert!(f.compare(&mut warm));
        assert!(f.compare(&mut warm));
        // A user-body edit and a template-body edit both match a cold build.
        f.write("lib.wi", &lib("return self.v;", "2"));
        assert!(f.compare(&mut warm));
        f.write("lib.wi", &lib("let v = self.v; return v;", "2"));
        assert!(f.compare(&mut warm));
        f.write(
            "lib.wi",
            &lib("let v = self.v; return v;", "2").replace("= 7", "= 8"),
        );
        assert!(f.compare(&mut warm));
        f.write(
            "lib.wi",
            &lib("let v = self.v; return v;", "2").replace("= 3", "= 4"),
        );
        assert!(f.compare(&mut warm));
    }
    #[test]
    fn revision_semantic_facts_enum_generic_static_edits_match_cold() {
        let f = Fixture::new();
        let mut warm = AnalysisRevision::default();
        let _symbols = warm.symbols.enter();
        f.write("main.wi", "import values; fn main() { println(values::read(values::identity(values::Value::Number(values::Counter::answer())))); }");
        for value in [41, 42, 42, 43] {
            f.write("values.wi", &format!("pub enum Value {{ Empty, Number(i64) }} pub class Counter {{ pub static fn answer() -> i64 {{ return {value}; }} }} pub fn identity<T>(v: T) -> T {{ return v; }} pub fn read(v: Value) -> i64 {{ return match v {{ Empty => 0, Number(n) => n }}; }}"));
            assert!(f.compare(&mut warm));
        }
    }
    #[test]
    fn revision_effect_owner_removal_releases_persisted_indexes() {
        fn counts(revision: &AnalysisRevision) -> Vec<usize> {
            let stored = serde_json::to_value(
                revision
                    .frontend
                    .as_ref()
                    .unwrap()
                    .db
                    .effects
                    .disk_snapshot(),
            )
            .unwrap();
            [
                "bodies",
                "roots",
                "source_roots",
                "direct",
                "callables",
                "helpers",
                "helper_spans",
                "loops",
            ]
            .map(|field| {
                stored["units"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|unit| unit[1][field].as_array().unwrap().len())
                    .sum()
            })
            .into()
        }
        let fixture = Fixture::new();
        let mut revision = AnalysisRevision::default();
        let _symbols = revision.symbols.enter();
        fixture.write("main.wi", "fn main() {}");
        assert!(fixture.compare(&mut revision));
        let baseline = counts(&revision);
        for index in 0..16 {
            fixture.write("main.wi", &format!("fn temporary_{index}() {{ let f = |x:i64| {{ println(x); return x; }}; f(1); }} fn main() {{}}"));
            assert!(fixture.compare(&mut revision));
            fixture.write("main.wi", "fn main() {}");
            assert!(fixture.compare(&mut revision));
            assert_eq!(
                counts(&revision),
                baseline,
                "deleted owner retained at edit {index}"
            );
        }
    }
}
