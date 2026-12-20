mod foreign_review;
mod semantic_cache;
use crate::qualified_name::QualifiedName;
use crate::{
    ai, backend, compiler_db, desugar, diagnostics, errors, ir, lexer, module, package, parser,
    prelude, project, query_stats, rust_bridge_ir, semantic, toolchain,
};
use anyhow::{Context, Result};
use compiler_db::dependencies::ModuleDependencies;
use module::artifacts::{LiveUnit, UnitArtifacts, UnitKind};
pub use semantic_cache::{SemanticCache, SemanticMode};
use std::path::{Path, PathBuf};
mod options;
pub(crate) use options::OverflowChecks;
pub use options::{BuildMode, CodegenOptions, CompilerOptions, TargetOptions};
mod codegen;
mod frontend;
pub(crate) use codegen::backend_unit_imports;
use codegen::run_backend;
pub use codegen::{emit_hir_text, emit_lir_text};
pub(crate) use frontend::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum AnalysisMode {
    Query,
    Edit,
    Overview,
    Verification,
}

/// A single compilation request. Owns the shared context (paths, options,
/// source text, source map) and drives the explicit phases: front-end
/// (lex → parse → import resolution → desugar → type/concurrency checks) and
/// back-end (codegen → link → artifacts). Splitting the phases keeps the
/// driver testable and lets future front-ends (LSP, test harness) reuse them.
pub struct CompilerSession<'a> {
    pub(crate) symbols: semantic::ids::SymbolInterner,
    pub(crate) src: &'a str,
    pub(crate) out: &'a str,
    pub(crate) opts: CompilerOptions,
    pub(crate) project_root: Option<PathBuf>,
}

impl<'a> CompilerSession<'a> {
    pub fn new(
        src: &'a str,
        out: &'a str,
        opts: &CompilerOptions,
        project_root: Option<PathBuf>,
    ) -> Self {
        Self {
            symbols: semantic::ids::SymbolInterner::new(),
            src,
            out,
            opts: opts.clone().resolve_environment(),
            project_root,
        }
    }

    pub fn run(self) -> Result<()> {
        self.run_with_emitter(&mut diagnostics::HumanEmitter)
    }

    /// Compile once, routing frontend and backend diagnostics to the caller.
    /// Tool progress remains on stderr; IO failures are returned to the caller.
    pub fn run_with_emitter(self, emitter: &mut dyn diagnostics::DiagnosticEmitter) -> Result<()> {
        self.execute(emitter, true)
    }

    /// Run the identical project-aware frontend without native artifacts.
    pub fn check_with_emitter(
        self,
        emitter: &mut dyn diagnostics::DiagnosticEmitter,
    ) -> Result<()> {
        self.execute(emitter, false)
    }

    /// Internal direct-command fast path. A miss uses the complete overview
    /// request; this method never writes a cache or publishes project locks.
    #[doc(hidden)]
    pub fn cached_effects_with_emitter(
        &self,
        selector: &str,
        options: ai::direct::DirectQueryOptions,
        human: bool,
        absolute: bool,
        emitter: &mut dyn diagnostics::DiagnosticEmitter,
    ) -> Result<Option<(String, ai::direct::DirectQueryResult)>> {
        if !willow_abi::settings::query_cache() {
            return Ok(None);
        }
        let _symbols = self.symbols.enter();
        let _query_stats = query_stats::Session::enter();
        let path = std::fs::canonicalize(self.src)?;
        let source = diagnostics::source_encoding::report_read(
            compiler_db::captured::FileInput::read(path.clone()).map(|input| input.source),
            self.src,
            emitter,
        )?;
        let root = path.parent().context("source has no parent")?;
        // Read-only analysis diagnostics use the canonical entry path, unlike
        // the check command's user-spelled path. Replay the same presentation.
        let map = diagnostics::SourceMap::new(path.to_str().context("non UTF-8 path")?, source);
        let mut inputs =
            compiler_db::inputs::CompilerInputs::native(self.opts.clone(), root.to_owned())
                .resolve_project_analysis(
                    self.project_root.as_deref(),
                    package::LockPublication::Preserve,
                )?;
        if let Some(project) = &self.project_root {
            let (project, source_root) = discovery_roots(&inputs, project, root);
            inputs.check_modules = package::discover_sources_for_overview(&project, &source_root)?;
        }
        let Some(request) = compiler_db::persistent::completed::Request::new(&inputs, &map) else {
            return Ok(None);
        };
        let cached = compiler_db::owner::effects(
            self.src,
            self.project_root.as_deref(),
            request.clone(),
            &map,
            selector,
            emitter,
        )?;
        let mut session = match cached {
            Some(session) => session,
            None if !compiler_db::persistent::completed::entry_current(self.src, &path) => {
                return Ok(None);
            }
            None => match request.effects(&inputs, &map, selector, self.src, emitter)? {
                Some(session) => session,
                None => return Ok(None),
            },
        };
        session.bind_cached_entry(map);
        let mut result = session.query_typed_with_options(
            ai::direct::DirectCommand::Effects,
            selector,
            &ai::direct::SelectorFilter::default(),
            options,
        )?;
        if human {
            session.display_function_targets(&mut result, absolute)?;
        }
        session.display_query_locations(&mut result, absolute)?;
        Ok(Some((session.session.revision().to_owned(), result)))
    }

    /// Build a read-only analysis snapshot from the same checked frontend,
    /// without codegen or publishing project locks/edit metadata.
    pub fn analysis_with_emitter(
        self,
        emitter: &mut dyn diagnostics::DiagnosticEmitter,
    ) -> Result<ai::Snapshot> {
        self.analysis_with_policy(emitter, AnalysisMode::Query)
    }

    /// Edit preflight covers all project sources and must not rewrite project inputs.
    pub fn analysis_for_edit_with_emitter(
        self,
        emitter: &mut dyn diagnostics::DiagnosticEmitter,
    ) -> Result<ai::Snapshot> {
        self.analysis_with_policy(emitter, AnalysisMode::Edit)
    }
    /// Analyze all project sources without importing additional roots into the entry scope
    /// or publishing lock/edit metadata.
    pub fn overview_with_emitter(
        self,
        emitter: &mut dyn diagnostics::DiagnosticEmitter,
    ) -> Result<ai::Snapshot> {
        self.analysis_with_policy(emitter, AnalysisMode::Overview)
    }

    /// Capture semantic evidence even when the final checker reports errors.
    /// This never authorizes code generation or edit application.
    pub fn analysis_for_verification(
        self,
        emitter: &mut dyn diagnostics::DiagnosticEmitter,
    ) -> Result<ai::Snapshot> {
        self.analysis_with_policy(emitter, AnalysisMode::Verification)
    }

    /// Capture read-only parallel facts exclusively on this query path.
    pub fn parallel_with_emitter(
        self,
        emitter: &mut dyn diagnostics::DiagnosticEmitter,
    ) -> Result<(ai::Snapshot, ai::parallel::Inputs)> {
        self.analysis_with_consumer(emitter, AnalysisMode::Edit, |frontend, snapshot| {
            let inputs = ai::parallel::Inputs::capture(frontend, &snapshot)?;
            Ok((snapshot, inputs))
        })
    }

    /// Compatibility label over the same checked graph and lexical opportunities.
    pub fn parallel_extended_with_emitter(
        self,
        emitter: &mut dyn diagnostics::DiagnosticEmitter,
    ) -> Result<(ai::Snapshot, ai::parallel::Inputs)> {
        self.analysis_with_consumer(emitter, AnalysisMode::Edit, |frontend, snapshot| {
            let inputs = ai::parallel::Inputs::capture_extended(frontend, &snapshot)?;
            Ok((snapshot, inputs))
        })
    }

    /// Query-only proof capture with the complete structured-edit input policy.
    pub fn suggest_parallel_with_emitter(
        self,
        emitter: &mut dyn diagnostics::DiagnosticEmitter,
    ) -> Result<(ai::Snapshot, ai::parallel::Inputs)> {
        self.analysis_with_consumer(emitter, AnalysisMode::Edit, |frontend, snapshot| {
            let inputs = ai::parallel::Inputs::capture_suggestions(frontend, &snapshot)?;
            Ok((snapshot, inputs))
        })
    }

    fn analysis_with_policy(
        self,
        emitter: &mut dyn diagnostics::DiagnosticEmitter,
        mode: AnalysisMode,
    ) -> Result<ai::Snapshot> {
        self.analysis_with_consumer(emitter, mode, |_, snapshot| Ok(snapshot))
    }

    fn analysis_with_consumer<T>(
        self,
        emitter: &mut dyn diagnostics::DiagnosticEmitter,
        mode: AnalysisMode,
        consume: impl FnOnce(&Frontend, ai::Snapshot) -> Result<T>,
    ) -> Result<T> {
        self.analysis_attempt(emitter, mode, consume, true, None)
    }

    fn analysis_attempt<T>(
        self,
        emitter: &mut dyn diagnostics::DiagnosticEmitter,
        mode: AnalysisMode,
        consume: impl FnOnce(&Frontend, ai::Snapshot) -> Result<T>,
        retry: bool,
        mut capture: Option<&mut Option<semantic_cache::AdmissionState>>,
    ) -> Result<T> {
        let _symbols = self.symbols.enter();
        let _query_stats = query_stats::Session::enter();
        let _node_ids = parser::ast::NodeIdSession::enter();
        let path = std::fs::canonicalize(self.src)?;
        let source = diagnostics::source_encoding::report_read(
            compiler_db::captured::FileInput::read(path.clone()).map(|input| input.source),
            self.src,
            emitter,
        )?;
        let root = path.parent().context("source has no parent")?;
        let mut context =
            ai::edit::AnalysisInputs::capture(&path, self.project_root.as_deref(), &self.opts)?;
        let map = diagnostics::SourceMap::new(path.to_str().context("non UTF-8 path")?, &source);
        let mut inputs = compiler_db::inputs::CompilerInputs::native(self.opts, root.to_path_buf())
            .resolve_project_analysis(
                self.project_root.as_deref(),
                package::LockPublication::Preserve,
            )?;
        context.verify_files()?;
        if mode != AnalysisMode::Query
            && let Some(project) = &self.project_root
        {
            let (project, source_root) = discovery_roots(&inputs, project, root);
            inputs.check_modules = if let Some(modules) = compiler_db::captured::overlay_modules() {
                modules
            } else if mode == AnalysisMode::Overview {
                package::discover_sources_for_overview(&project, &source_root)?
            } else {
                package::discover_sources(&project, &source_root)?
            };
        }
        context.check_modules.clone_from(&inputs.check_modules);
        use compiler_db::persistent::completed::{Recording, Request, Trace};
        let guard = (mode == AnalysisMode::Overview || capture.is_some())
            .then(|| Request::observe(&inputs, &map).context("cannot observe overview inputs"))
            .transpose()?
            .map(|request| (request, inputs.guard_configuration(), Trace::enter(&map)));
        inputs.capture_analysis = true;
        inputs.verification = mode == AnalysisMode::Verification;
        let mut admission = None;
        let frontend = if !inputs.verification {
            let mut buffered = Recording::buffered();
            let mut recording = ai::verify::RecordingDiagnostics {
                downstream: if guard.is_some() {
                    &mut buffered
                } else {
                    emitter
                },
                captured: ai::verify::Diagnostics::default(),
            };
            let result = run_frontend_with_inputs(&source, root, &map, inputs, &mut recording);
            context.diagnostics = recording.captured.facts;
            if let Some((request, configuration, trace)) = guard {
                if !trace.stable(
                    &request,
                    &configuration,
                    &map,
                    mode == AnalysisMode::Overview,
                ) || !compiler_db::persistent::completed::entry_current(self.src, &path)
                {
                    anyhow::ensure!(retry, "inputs changed during verification retry");
                    drop(trace);
                    drop(result);
                    let _fresh = compiler_db::persistent::Bypass::enter();
                    return Self::new(
                        self.src,
                        self.out,
                        &configuration.options,
                        self.project_root,
                    )
                    .analysis_attempt(emitter, mode, consume, false, capture);
                }
                let diagnostics = buffered.finish();
                diagnostics.emit(&map, emitter)?;
                if capture.is_some() {
                    admission = Some(semantic_cache::AdmissionState {
                        request,
                        inputs: configuration,
                        observations: trace.finish(),
                        diagnostics,
                        map: map.clone(),
                    });
                }
            }
            result?
        } else {
            run_frontend_with_inputs(&source, root, &map, inputs, emitter)?
        };
        let mut snapshot = ai::snapshot(&frontend, &path, &source, self.project_root.as_deref())?;
        context.verify_files()?;
        snapshot.edit_context = Some(context);
        let result = consume(&frontend, snapshot)?;
        if let Some(slot) = capture.as_mut() {
            **slot = admission;
        }
        Ok(result)
    }

    /// Reuse the checked frontend IR for Cargo-only adapter validation. This
    /// performs no Rust build, code generation, snapshot construction, or link.
    pub fn rust_bridge_symbols_with_emitter(
        self,
        emitter: &mut dyn diagnostics::DiagnosticEmitter,
    ) -> Result<Vec<rust_bridge_ir::RustBridgeSymbol>> {
        let _symbols = self.symbols.enter();
        let _query_stats = query_stats::Session::enter();
        let _node_ids = parser::ast::NodeIdSession::enter();
        let (frontend, _, _) = self.checked_frontend(emitter, true)?;
        Ok(frontend
            .db
            .rust_bridge_symbols
            .into_iter()
            .map(|(_, symbol)| symbol)
            .collect())
    }

    fn checked_frontend(
        &self,
        emitter: &mut dyn diagnostics::DiagnosticEmitter,
        discover: bool,
    ) -> Result<(Frontend, String, diagnostics::SourceMap)> {
        let (source, root, map, inputs) = self.frontend_inputs(emitter, discover)?;
        let frontend = run_frontend_with_inputs(&source, &root, &map, inputs, emitter)?;
        Ok((frontend, source, map))
    }

    pub(crate) fn frontend_inputs(
        &self,
        emitter: &mut dyn diagnostics::DiagnosticEmitter,
        discover: bool,
    ) -> Result<(
        String,
        PathBuf,
        diagnostics::SourceMap,
        compiler_db::inputs::CompilerInputs,
    )> {
        // Match analysis/verification identity before deriving roots and query
        // keys, so relative CLI checks populate the same persistent cache.
        let src_path =
            std::fs::canonicalize(self.src).with_context(|| format!("cannot read {}", self.src))?;
        let source = diagnostics::source_encoding::report_read(
            diagnostics::source_encoding::read(&src_path),
            self.src,
            emitter,
        )?;

        query_stats::source_inspected(source.len());

        // Import resolution root: the directory containing the source file.
        let root = src_path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));

        let mut map =
            diagnostics::SourceMap::new(src_path.to_str().context("non UTF-8 path")?, &source);
        if map.path != self.src {
            map.display = Some(self.src.to_string());
        }

        let mut inputs =
            compiler_db::inputs::CompilerInputs::native(self.opts.clone(), root.clone())
                .resolve_project(self.project_root.as_deref())?;
        if discover && let Some(project) = &self.project_root {
            let (project, source_root) = discovery_roots(&inputs, project, &root);
            inputs.check_modules = package::discover_sources(&project, &source_root)?;
        }
        Ok((source, root, map, inputs))
    }

    fn execute(self, emitter: &mut dyn diagnostics::DiagnosticEmitter, build: bool) -> Result<()> {
        self.execute_attempt(emitter, build, true)
    }
    fn execute_attempt(
        self,
        emitter: &mut dyn diagnostics::DiagnosticEmitter,
        build: bool,
        retry: bool,
    ) -> Result<()> {
        let _symbols = self.symbols.enter();
        let _query_stats = query_stats::Session::enter();
        let _node_ids = parser::ast::NodeIdSession::enter();
        let (source, root, map, mut inputs) = self.frontend_inputs(emitter, !build)?;
        let publication = (build && retry)
            .then(|| compiler_db::owner::Publication::begin(&inputs, &map))
            .flatten();
        let publishing = publication.as_ref().is_some_and(|p| p.requested());
        let memo = (!build && retry)
            .then(|| compiler_db::persistent::completed::Request::new(&inputs, &map))
            .flatten();
        if let Some(memo) = &memo {
            use compiler_db::persistent::completed::Replay;
            match memo.replay(&inputs, &map, emitter)? {
                Replay::Hit => return Ok(()),
                Replay::Miss => (),
                Replay::Changed => return self.execute_attempt(emitter, build, false),
            }
        }
        inputs.cache_analysis |= memo.is_some();
        inputs.incremental_check = memo.is_some();
        let projection = memo.as_ref().map(|memo| memo.projection());
        if let Some(projection) = &projection {
            inputs.snapshot = projection.state.capture_scope();
            inputs.snapshot_generation = projection.generation.clone();
        }
        let observation = (!build && memo.is_none())
            .then(|| {
                compiler_db::persistent::completed::Request::observe(&inputs, &map)
                    .context("cannot observe check inputs")
            })
            .transpose()?;
        let guard = memo.as_ref().or(observation.as_ref());
        let trace = (publishing || guard.is_some())
            .then(|| compiler_db::persistent::completed::Trace::enter(&map));
        let local = trace
            .is_none()
            .then(semantic::verification::service::Scope::begin);
        // The producer consumes its inputs even on rejection. Keep the
        // configuration for the final guard only on a cold check.
        let guard_inputs = guard.map(|_| inputs.guard_configuration());
        let mut recording = compiler_db::persistent::completed::Recording::buffered();
        let result = {
            let _local =
                (publication.is_some() || !retry).then(compiler_db::persistent::Bypass::enter);
            run_frontend_with_inputs(&source, &root, &map, inputs, &mut recording)
        };
        let diagnostics = recording.finish();
        // Select the attempt before releasing any frontend diagnostic or
        // passing the verified program on to code generation.
        let conflict = trace.as_ref().is_some_and(|t| {
            guard.is_some_and(|request| {
                !t.stable(
                    request,
                    guard_inputs.as_ref().expect("check configuration"),
                    &map,
                    false,
                )
            })
        });
        if conflict && retry {
            drop(trace);
            drop(local);
            drop(result);
            let clean = Self::new(self.src, self.out, &self.opts, self.project_root);
            return clean.execute_attempt(emitter, build, false);
        }
        anyhow::ensure!(!conflict, "inputs changed during verification retry");
        diagnostics.emit(&map, emitter)?;
        let frontend = result?;
        let mut trace = trace;
        if let (Some(publication), true) = (publication, publishing)
            && let Some(trace) = trace.take()
        {
            publication.finish(&frontend, &trace.finish());
        }
        if let Some(plan) = frontend
            .db
            .package_graph()
            .and_then(|graph| graph.native.as_ref())
        {
            for notice in &plan.notices {
                eprintln!("{notice}");
            }
        }
        let bound = frontend.db.rust_bridge_symbols.clone();
        let has_native_modules = bound.iter().any(|(_, symbol)| symbol.native.is_some());
        let has_native_sources = frontend
            .module_graph
            .files
            .iter()
            .any(|file| file.path.extension().is_some_and(|ext| ext == "rs"));
        // Derived interfaces are checked entirely by the frontend. Cargo is
        // reserved for an explicit native build, review.
        if !build
            && has_native_sources
            && !self.project_root.as_ref().is_some_and(|root| {
                toolchain::rust_bridge_build::review::required(root, bound.iter().map(|(_, s)| s))
            })
        {
            return Ok(());
        }
        let rust_bridge = if let Some(project_root) = &self.project_root {
            let manifest = project::ProjectManifest::load(&project_root.join("project.toml"))?;
            if !has_native_modules {
                None
            } else {
                let mut options =
                    toolchain::rust_bridge_build::BridgeOptions::new(self.opts.target.build_mode)?;
                options.locked = self.opts.locked;
                options.offline = self.opts.offline;
                options.sandbox = self.opts.sandbox_rust.clone();
                options.symbols = bound.iter().map(|(_, symbol)| symbol.clone()).collect();
                toolchain::rust_bridge_build::build_bridge(
                    &manifest,
                    project_root,
                    &options,
                    !build,
                )?
            }
        } else {
            anyhow::ensure!(
                bound.is_empty(),
                "rust_bridge_missing: Rust modules require a project"
            );
            None
        };
        if build {
            let result = run_backend(
                frontend,
                (self.src, source),
                self.out,
                &self.opts,
                &map,
                emitter,
                rust_bridge.as_ref().map(|bridge| (bridge, &bound)),
            );
            diagnostics::storage::report(result, emitter, &map)
        } else {
            if bound.is_empty()
                && !has_native_sources
                && compiler_db::persistent::can_persist(&frontend)
                && let (Some(memo), Some(trace)) = (memo, trace)
            {
                // Capture is not proof admission. Only merge the old graph
                // with the current producer after the live receipt guard.
                let projection = projection.expect("completed check projection");
                let snapshot = if projection
                    .service
                    .as_ref()
                    .is_some_and(|prior| prior.contract() != trace.receipt().contract())
                {
                    query_stats::query_cache(|| {
                        "projection discarded: verification service changed".into()
                    });
                    None
                } else {
                    memo.prepare_effects(
                        &frontend,
                        Path::new(&map.path),
                        &source,
                        self.project_root.as_deref(),
                        projection,
                    )
                };
                drop(frontend);
                memo.save(trace.finish(), diagnostics, snapshot);
            }
            Ok(())
        }
    }
}
pub fn compile(
    src: &str,
    out: &str,
    opts: &CompilerOptions,
    project_root: Option<PathBuf>,
) -> Result<()> {
    CompilerSession::new(src, out, opts, project_root).run()
}

/// Check an executable source file with a request-local diagnostic destination.
///
/// Runs the normal frontend, including imports, type/concurrency checks and
/// entry-point validation, without code generation, linking or runtime builds.
/// Source IO and emitter failures are returned directly; language diagnostics
/// are sent to `emitter` before returning an error for a failed check.
pub fn check_file(
    src: &str,
    options: &CompilerOptions,
    emitter: &mut dyn diagnostics::DiagnosticEmitter,
) -> Result<()> {
    CompilerSession::new(src, "", options, None).check_with_emitter(emitter)
}
