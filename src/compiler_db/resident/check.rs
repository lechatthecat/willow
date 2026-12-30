//! Retained compiler checks. Filesystem freshness precedes every reuse; a
//! failed candidate never replaces the accepted revision.
use super::*;
use crate::ai::effect_cache::resident::{RegionSource, SourceSlice};
use crate::compiler_db::persistent::completed::{
    Admission, Observations, Recorded, Recording, Request, SourceChange, Trace,
};
use crate::{
    CompilerSession,
    diagnostics::{DiagnosticEmitter, SourceMap, source_map::SourceLookup},
};
use std::path::{Path, PathBuf};

#[derive(Default)]
pub struct CheckingRevision {
    symbols: crate::semantic::ids::SymbolInterner,
    accepted: Option<Accepted>,
}

pub(crate) enum PublicationPhase {
    Confirm,
    Install,
}
type ImportRequest<'a> = (
    &'a transfer::Plan,
    transfer::Body,
    &'a dyn Fn(PublicationPhase) -> Result<()>,
);
struct RefreshMode {
    read_only: bool,
    source_only: bool,
}

struct ProjectionSources<'a> {
    unit: UnitId,
    local: SourceSlice<'a>,
    sources: &'a HashMap<UnitId, source::SourceIndex>,
    observations: &'a Observations,
}

impl RegionSource for ProjectionSources<'_> {
    fn slice(&self, owner: UnitId, path: &Path) -> Option<SourceSlice<'_>> {
        if owner == self.unit {
            return Some(self.local);
        }
        Some(SourceSlice {
            text: &self.sources.get(&owner)?.source,
            text_origin: 0,
            fingerprint: self.observations.fingerprint(path)?,
        })
    }
}

struct Accepted {
    request: Request,
    observations: Observations,
    diagnostics: Recorded,
    index: DiagnosticIndex,
    paths: HashMap<PathBuf, UnitId>,
    frontend: RetainedFrontend,
    checkpoint: bool,
    modules: std::cell::OnceCell<String>,
    effects: Option<(
        crate::ai::effect_cache::resident::Domain,
        crate::ai::effect_cache::Resident,
    )>,
}

#[derive(Debug)]
pub(crate) struct LocalDriver;
impl std::fmt::Display for LocalDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("request requires invoking-process driver")
    }
}
impl std::error::Error for LocalDriver {}

#[derive(Debug)]
pub(super) struct ResumeProofs;
impl std::fmt::Display for ResumeProofs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("source check completed")
    }
}
impl std::error::Error for ResumeProofs {}

struct Discard;
impl DiagnosticEmitter for Discard {
    fn emit(&mut self, _: &Diagnostic, _: &dyn SourceLookup) -> std::io::Result<()> {
        Ok(())
    }
}

fn capture_revision(frontend: Frontend, retry: Option<Retry>) -> Option<RetainedFrontend> {
    RetainedFrontend::capture(frontend, retry)
        .map_err(|error| {
            crate::query_stats::query_cache(|| {
                serde_json::json!({"resident_unavailable": {
                    "phase": "retained initialization", "reason": format!("{error:#}"),
                    "scope": "whole project on the next request"
                }})
                .to_string()
            });
        })
        .ok()
}

impl CheckingRevision {
    pub(crate) fn prepare(
        &self,
        key: &str,
        epoch: u64,
        generation: String,
    ) -> Result<Option<transfer::Plan>> {
        let Some(accepted) = &self.accepted else {
            return Ok(None);
        };
        if !accepted.frontend.verification_owners.is_empty()
            || !accepted.frontend.pending.is_empty()
            || accepted.frontend.outputs.pending()
        {
            return Ok(None);
        }
        accepted.plan(key, epoch, generation)
    }

    #[cfg(test)]
    pub(crate) fn publish(
        &mut self,
        owner: &crate::compiler_db::owner::Owner,
        update: transfer::Update,
        epoch: u64,
    ) -> Result<Option<(usize, usize, usize)>> {
        self.publish_with(owner, update, epoch, &|_| Ok(()))
    }
    pub(crate) fn publish_with(
        &mut self,
        owner: &crate::compiler_db::owner::Owner,
        update: transfer::Update,
        epoch: u64,
        confirm: &dyn Fn(PublicationPhase) -> Result<()>,
    ) -> Result<Option<(usize, usize, usize)>> {
        let Some(accepted) = &mut self.accepted else {
            return Ok(None);
        };
        let _symbols = self.symbols.enter();
        let _ids = crate::parser::ast::NodeIdSession::enter();
        let plan = update.plan;
        if !accepted.frontend.verification_owners.is_empty()
            || !accepted.frontend.pending.is_empty()
            || accepted.frontend.outputs.pending()
            || epoch != plan.epoch
            || plan.generation != owner.generation()
            || accepted.request.compile_key()? != plan.key
            || accepted
                .effects
                .as_ref()
                .is_none_or(|(_, effects)| effects.revision() != plan.revision)
            || accepted.modules.get() != Some(&plan.modules)
            || update.record.len() > transfer::LIMIT
            || accepted.observations.service.contract() != plan.service
            || transfer::envelope(&plan, &update.record)? != update.digest
        {
            return Ok(None);
        }
        let body: transfer::Body = serde_json::from_str(&update.record)?;
        let Some(service) = accepted
            .observations
            .service
            .transferred(plan.unit.0, &body.service)
        else {
            return Ok(None);
        };
        let _attempt =
            crate::semantic::verification::service::Scope::import(service, update.config);
        let map = accepted.current_entry()?;
        if !accepted.refresh_with(
            &map,
            &mut Discard,
            Some(owner),
            &self.symbols,
            Some((&plan, body, confirm)),
            false,
        )? {
            return Ok(None);
        }
        let work = &accepted.frontend.work;
        Ok(Some((
            work.bodies,
            work.regions,
            if accepted.effects.is_some() {
                work.regions
            } else {
                0
            },
        )))
    }

    pub fn check(
        &mut self,
        session: CompilerSession<'_>,
        emitter: &mut dyn DiagnosticEmitter,
    ) -> Result<()> {
        self.check_inner(session, emitter, None)
    }
    pub(crate) fn check_owner(
        &mut self,
        owner: &crate::compiler_db::owner::Owner,
        session: CompilerSession<'_>,
        emitter: &mut dyn DiagnosticEmitter,
    ) -> Result<()> {
        self.check_inner(session, emitter, Some(owner))
    }
    fn check_inner(
        &mut self,
        session: CompilerSession<'_>,
        emitter: &mut dyn DiagnosticEmitter,
        owner: Option<&crate::compiler_db::owner::Owner>,
    ) -> Result<()> {
        let entry = session.src;
        self.check_revision(session, emitter, owner)
            .or_else(|error| {
                // A storage failure must be rendered while its typed cause is
                // still available, before serializing the terminal message.
                crate::diagnostics::storage::report(Err(error), emitter, &SourceMap::new(entry, ""))
            })
    }
    fn project_effects(
        frontend: &mut Frontend,
        map: &SourceMap,
        source: &str,
        project: Option<&Path>,
    ) -> Option<(
        crate::ai::effect_cache::resident::Domain,
        crate::ai::effect_cache::Resident,
    )> {
        // The live evaluator owns its own reverse indexes. Building a disk
        // verification revision here would split, clone and encode the entire
        // snapshot, only to discard those records after extracting summaries.
        let snapshot =
            crate::ai::resident_snapshot(frontend, Path::new(&map.path), source, project)
                .map_err(|error| {
                    crate::query_stats::query_cache(|| {
                        format!("resident snapshot skipped: {error:#}")
                    })
                })
                .ok();
        frontend.db.generic_sources = HashMap::new();
        frontend.db.effects.analysis.borrow_mut().take();
        let projection = snapshot.and_then(|(snapshot, flows)| {
            let domain = snapshot
                .retained_domain(frontend, Path::new(&map.path), flows)
                .ok()?;
            Some((domain, snapshot))
        });
        // Finish packing summaries before allocating the long-lived body
        // indexes. Interleaving those allocations pins snapshot scratch pages.
        projection.and_then(|(domain, snapshot)| {
            let records = crate::ai::effect_cache::Resident::from_snapshot(snapshot).ok()??;
            Some((domain, records))
        })
    }
    // A suppressed wait is a live obligation on repair, never an
    // accepted diagnostic. Its witness selects the responsible owner.
    fn prepare_retry_sites(
        source_failure: bool,
        emitted: &[Diagnostic],
        latent: &[Diagnostic],
        deferred: &mut Vec<Diagnostic>,
        pending_sites: &mut Vec<Span>,
    ) -> bool {
        if source_failure {
            for item in emitted {
                item.extend_retry_sites(pending_sites);
            }
        }
        let pending = emitted
            .iter()
            .chain(latent)
            .chain(deferred.iter())
            .any(|item| item.production.stage == Stage::PermanentWait);
        deferred.retain(|item| {
            item.extend_retry_sites(pending_sites);
            item.severity != crate::diagnostics::Severity::Error
        });
        pending
    }

    fn check_revision(
        &mut self,
        mut session: CompilerSession<'_>,
        emitter: &mut dyn DiagnosticEmitter,
        owner: Option<&crate::compiler_db::owner::Owner>,
    ) -> Result<()> {
        if !willow_abi::settings::query_cache() {
            return session.check_with_emitter(emitter);
        }
        if let Some(root) = &session.project_root {
            session.project_root = Some(std::fs::canonicalize(root)?);
        }
        let _stats = crate::query_stats::Session::enter();
        let _ids = crate::parser::ast::NodeIdSession::enter();
        let (source, root, map, mut inputs) = session.frontend_inputs(emitter, true)?;
        let Some(mut request) = Request::new(&inputs, &map) else {
            self.accepted = None;
            if owner.is_some() {
                return Err(LocalDriver.into());
            }
            return session.check_with_emitter(emitter);
        };
        if let Some(owner) = owner {
            request.bind_cache(owner.cache()?);
        }
        let _fallback_ids;
        if let Some(accepted) = &mut self.accepted
            && accepted.request == request
        {
            let refreshed = {
                let _symbols = self.symbols.enter();
                accepted.refresh(&map, emitter, owner, &self.symbols)
            };
            match refreshed {
                Ok(true) => return Ok(()),
                // A speculative parse may already have allocated blocks.
                // Give the replacement producer its own syntax range so
                // subsequent lambda witnesses use cold display ordinals.
                Ok(false) => _fallback_ids = crate::parser::ast::NodeIdSession::enter(),
                Err(error) if owner.is_none() && error.is::<LocalDriver>() => {
                    let _fresh = crate::compiler_db::persistent::Bypass::enter();
                    return session.check_with_emitter(emitter);
                }
                Err(error) => return Err(error),
            }
        }
        // An unavailable candidate cannot certify another reuse attempt, even
        // when the authoritative producer rejects the current source.
        self.accepted = None;
        crate::query_stats::query_cache(|| {
            serde_json::json!({"resident_producer":"authoritative"}).to_string()
        });
        // A structural producer owns a fresh interner. Only complete or
        // explicitly provisional revisions can retain its symbols.
        let symbols = crate::semantic::ids::SymbolInterner::new();
        let _symbols = symbols.enter();
        inputs.resident_check = true;
        inputs.cache_analysis = true;
        let trace = Trace::enter(&map);
        crate::semantic::verification::service::Scope::current()
            .expect("checking trace")
            .retain_outputs();
        let mut recording = Recording::buffered();
        let guard_inputs = inputs.guard_configuration();
        let candidate = crate::driver::run_frontend_attempt(
            &source,
            &root,
            &map,
            inputs,
            &mut recording,
            (None, None),
            None,
        );
        let mut diagnostics = recording.finish();
        if candidate.is_err() && !trace.stable(&request, &guard_inputs, &map, false) {
            if owner.is_some() {
                return Err(LocalDriver.into());
            }
            drop(trace);
            let _fresh = crate::compiler_db::persistent::Bypass::enter();
            return session.check_with_emitter(emitter);
        }
        let observations = trace.finish();
        let crate::driver::FrontendAttempt {
            mut frontend,
            pending_errors: failures,
            deferred: mut latent,
            pending_bodies,
            mut pending_sites,
            source_failure,
        } = match candidate {
            Ok(frontend) => frontend,
            Err(error) => {
                diagnostics.emit(&map, emitter)?;
                return Err(error);
            }
        };
        // Native bridge validation also owns external dependency freshness.
        // Keep that established driver boundary until it has a retained API.
        if !frontend.db.rust_bridge_symbols.is_empty()
            || frontend.module_graph.files.iter().any(|file| {
                file.path
                    .extension()
                    .is_some_and(|extension| extension == "rs")
            })
        {
            self.accepted = None;
            if owner.is_some() {
                return Err(LocalDriver.into());
            }
            return session.check_with_emitter(emitter);
        }
        let effects = Self::project_effects(
            &mut frontend,
            &map,
            &source,
            session.project_root.as_deref(),
        );
        let mut paths: HashMap<_, _> = frontend
            .module_graph
            .files
            .iter()
            .map(|file| (file.path.clone(), file.id))
            .collect();
        paths.insert(PathBuf::from(&map.path), UnitId::ENTRY);
        let suspended = failures != 0;
        let mut deferred = frontend.db.effects.deferred_checks.take();
        let retry_wait = suspended
            && Self::prepare_retry_sites(
                source_failure,
                &diagnostics.diagnostics,
                &latent.diagnostics,
                &mut deferred,
                &mut pending_sites,
            );
        frontend.db.checked_diagnostics += deferred.len();
        let retry = suspended.then_some(Retry {
            sites: pending_sites,
            retry_wait,
            rejected: pending_bodies,
            source_failure,
        });
        if suspended {
            // A failed revision keeps only warnings in its accepted stream.
            // Its contract violations stay observable through the source
            // contract index, which a repeat restores for unchanged owners.
            // Entries without imports never captured them in the source pass.
            let mut contracts = frontend.db.prechecks.source_contracts.borrow_mut();
            let known: std::collections::HashSet<_> = contracts.iter().cloned().collect();
            let missing: Vec<_> = diagnostics
                .diagnostics
                .iter()
                .filter(|d| {
                    d.severity == crate::diagnostics::Severity::Error
                        && d.production.stage == Stage::Contract
                        && d.production.callable.is_some()
                        && !known.contains(*d)
                })
                .cloned()
                .collect();
            contracts.extend(missing);
        }
        let retained = capture_revision(frontend, retry);
        if let Some(owner) = owner {
            owner.cache()?;
        }
        let guarded = request
            .guard(
                &guard_inputs,
                &map,
                &observations,
                &Default::default(),
                false,
                Admission::Fresh(&observations.service),
            )
            .unwrap_or(false);
        if !guarded {
            if owner.is_some() {
                return Err(LocalDriver.into());
            }
            let _fresh = crate::compiler_db::persistent::Bypass::enter();
            return session.check_with_emitter(emitter);
        }
        diagnostics.emit(&map, emitter)?;
        if suspended {
            diagnostics.sources.append(&mut latent.sources);
            diagnostics.diagnostics.append(&mut latent.diagnostics);
            diagnostics
                .diagnostics
                .retain(|d| d.severity != crate::diagnostics::Severity::Error);
            diagnostics.diagnostics.extend(deferred);
        } else if !observations.service.usable() {
            return Ok(());
        } else if observations.service.reusable() {
            request.save_owned(
                &observations,
                &diagnostics,
                effects.as_ref().map(|(_, records)| records),
            );
        }
        self.accepted = retained.map(|frontend| Accepted {
            request,
            index: DiagnosticIndex::index(&diagnostics),
            diagnostics,
            paths,
            frontend,
            effects,
            checkpoint: !suspended && observations.service.reusable(),
            observations,
            modules: Default::default(),
        });
        self.symbols = symbols;
        if owner.is_some() {
            super::super::owner::release_scratch();
        }
        if suspended {
            anyhow::bail!("aborting due to {failures} error(s)");
        }
        Ok(())
    }

    pub(crate) fn effects(
        &mut self,
        owner: Option<&crate::compiler_db::owner::Owner>,
        request: &Request,
        map: &SourceMap,
        selector: &str,
        emitter: &mut dyn DiagnosticEmitter,
    ) -> Result<Option<(String, crate::ai::Snapshot)>> {
        let _symbols = self.symbols.enter();
        let _ids = crate::parser::ast::NodeIdSession::enter();
        let _stats = crate::query_stats::Session::enter();
        let Some(accepted) = &mut self.accepted else {
            return Ok(None);
        };
        if &accepted.request != request {
            return Ok(None);
        }
        // The effects command never elects a writer or retires a disk
        // checkpoint. Validate exactly once and publish only in memory.
        // A miss is rendered by the ordinary read-only driver.
        if accepted.effects.is_none()
            || !match accepted.refresh_with(map, emitter, owner, &self.symbols, None, true) {
                Err(e) if e.is::<LocalDriver>() => false,
                other => other?,
            }
        {
            return Ok(None);
        }
        let Some((domain, records)) = &accepted.effects else {
            return Ok(None);
        };
        // A generic declaration can have many projected lexical children.
        // Resolve its demand closure once for this selection, after refresh.
        let snapshot = records.select_unsealed_with(
            selector,
            &domain.flows,
            &domain.injected,
            &domain.joins,
            &|id, name, old| {
                let unit = domain.units.get(&old.path)?;
                let source = accepted.frontend.sources.get(unit)?;
                if let Some((root, anchor)) = domain.anchor(id) {
                    let mut current = old.clone();
                    let offset = source.span(root)?.start as isize - anchor as isize;
                    current.start = current.start.checked_add_signed(offset)?;
                    current.end = current.end.checked_add_signed(offset)?;
                    return Some((current, Some(root)));
                }
                let owner = if let Some(&key) = domain.injected.get(id) {
                    let methods = accepted.frontend.frontend.db.effects.methods.borrow();
                    methods.require(key).ok()?;
                    let owner = methods.owners.get(&key)?;
                    if owner.unit != *unit || source.body_identity(owner.source)? != owner.body {
                        return None;
                    }
                    owner.source
                } else {
                    match name.rsplit_once("::") {
                        Some((receiver, name)) => {
                            if let Some(method) = name.strip_prefix("$default$") {
                                crate::semantic::type_checker::interface_default_effect_id(
                                    receiver, method,
                                )
                            } else {
                                FunctionId::method(
                                    crate::semantic::ids::TypeId::local(receiver),
                                    name,
                                )
                            }
                        }
                        None => FunctionId::free(name),
                    }
                };
                let span = source.span(owner)?;
                Some((
                    crate::ai::Location {
                        path: old.path.clone(),
                        start: span.start,
                        end: span.end,
                        display: None,
                    },
                    None,
                ))
            },
            &|moved| {
                let selected = accepted.frontend.demands.selected(
                    moved
                        .values()
                        .filter_map(|(loc, id)| Some((*domain.units.get(&loc.path)?, *id))),
                );
                for (loc, id) in moved.values_mut() {
                    if let Some(unit) = domain.units.get(&loc.path)
                        && let Some(owner) = selected.get(&(*unit, templates::source_id(*id)))
                    {
                        *id = *owner;
                    }
                }
            },
        );
        let mut snapshot = match snapshot {
            Ok(snapshot) => snapshot,
            Err(error) => {
                crate::query_stats::query_cache(|| {
                    serde_json::json!({"resident_selection_unavailable":{
                        "reason":format!("{error:#}"), "scope":"read-only frontend"
                    }})
                    .to_string()
                });
                return Ok(None);
            }
        };
        domain.refine_current_contracts(&mut snapshot, &accepted.frontend.frontend.db.effects)?;
        accepted.diagnostics.emit(map, emitter)?;
        Ok(Some((records.revision().to_owned(), snapshot)))
    }

    /// Release one workspace explicitly, for example at an idle ownership boundary.
    pub fn clear(&mut self) {
        self.accepted = None;
        self.symbols = crate::semantic::ids::SymbolInterner::new();
    }
}

impl BodyDiagnostics {
    // A successful template pass defers effect contracts to the final
    // checker. On type recovery it reports them at the end of that pass.
    pub(super) fn suppresses_imports(&self, prechecked: bool) -> bool {
        self.items
            .iter()
            .any(|d| d.production.suppresses_imports(prechecked))
    }
    pub(super) fn fails_precheck(&self) -> bool {
        self.items.iter().any(Stage::aborts_template)
    }
}

impl RetainedFrontend {
    fn replaces_argument_wait(&self, diagnostic: &Diagnostic) -> bool {
        diagnostic.code == crate::diagnostics::ErrorCode::E2604
            && diagnostic.primary_span().is_some_and(|span| {
                self.argument_waits
                    .as_ref()
                    .is_some_and(|judgments| judgments.covers(span))
            })
    }

    /// Walk the emitted diagnostics once. Bounds are per body and in the
    /// previous coordinate system, so replacements do not shift other owners.
    fn replace_diagnostics(
        &mut self,
        output: &mut Recorded,
        unit: UnitId,
        path: &Path,
        rejected: Option<&str>,
        checked_count: usize,
    ) {
        use crate::diagnostics::Span;
        use std::collections::BTreeMap;
        let relocate = |span: &mut Span| {
            if !self.shifts.is_empty() {
                self.shifts.relocate(span);
            } else if span.file_id == unit.file_id()
                && let Some(shift) = self.shift
            {
                shift.relocate(span);
            }
        };
        let rank = |span: Span| {
            self.unit_order
                .get(&crate::module::ModuleId(span.file_id.0))
                .copied()
                .unwrap_or(usize::MAX)
        };
        // Successful template checks precede final body checking. Both can
        // emit a type warning. An early error skips the final phase entirely.
        let prechecked = self.frontend.db.source_imports_checked;
        let failed: std::collections::HashSet<_> = self
            .diagnostics
            .iter()
            .filter(|batch| batch.fails_precheck())
            .map(|batch| batch.span.file_id)
            .collect();
        let early_abort = prechecked && !failed.is_empty();
        let retired: std::collections::HashSet<_> =
            self.retired_instances.iter().copied().collect();
        let mut owners = BTreeMap::new();
        let mut additions = [BTreeMap::new(), BTreeMap::new()];
        let mut additions_by_file = std::collections::HashSet::new();
        for BodyDiagnostics {
            span,
            items,
            additive,
        } in self.diagnostics.drain(..)
        {
            let unit_rank = rank(span);
            if !additive {
                owners.insert((unit_rank, span.start), span);
            }
            for mut diagnostic in items {
                let stage = diagnostic.production.stage;
                let owner = if matches!(stage, Stage::Body | Stage::ConcreteBody) {
                    let mut current = span;
                    if let Some(id) = diagnostic.production.callable
                        && let Some(location) =
                            self.sources[&crate::module::ModuleId(span.file_id.0)].span(id)
                        && !span.contains(diagnostic.primary_span().unwrap_or(span))
                    {
                        current = location;
                    }
                    let order = current.start;
                    relocate(&mut current);
                    diagnostic.production.owner = Some(current.start);
                    order
                } else if stage == Stage::Template && !additive {
                    // Declaration type diagnostics precede the joint
                    // abstract contract pass, including on rejection.
                    span.start
                } else {
                    usize::MAX
                };
                let key = (unit_rank, stage, owner, diagnostic.production.ordinal);
                for label in &diagnostic.labels {
                    additions_by_file.insert(label.span.file_id);
                }
                let diagnostic = diagnostic.with_source_names(&self.packages);
                if prechecked
                    && diagnostic
                        .production
                        .source_visible(failed.contains(&span.file_id))
                {
                    additions[0]
                        .entry(key)
                        .or_insert_with(Vec::new)
                        .push(diagnostic.clone());
                }
                if !early_abort && !diagnostic.production.early_only {
                    additions[1]
                        .entry(key)
                        .or_insert_with(Vec::new)
                        .push(diagnostic);
                }
            }
        }
        let imports = std::mem::take(&mut self.import_warnings);
        for warning in imports.add {
            let span = warning.primary_span().expect("import location");
            additions_by_file.insert(span.file_id);
            additions[usize::from(!prechecked)]
                .entry((rank(span), Stage::Imports, span.start, 0))
                .or_insert_with(Vec::new)
                .push(warning);
        }
        let mut early = std::mem::take(&mut output.diagnostics);
        let checked = early.split_off(early.len() - checked_count);
        let mut checked_len = 0;
        for (phase, (retained, changes)) in [early, checked].into_iter().zip(additions).enumerate()
        {
            if phase == 1 && early_abort {
                break;
            }
            let start = output.diagnostics.len();
            let mut additions = changes.into_iter().peekable();
            for mut diagnostic in retained {
                if let Some(span) = diagnostic.primary_span() {
                    let production = diagnostic.production;
                    if phase == 1
                        && production.callable.is_some_and(|id| {
                            retired.contains(&(crate::module::ModuleId(span.file_id.0), id))
                        })
                    {
                        continue;
                    }
                    let key = (
                        rank(span),
                        production.stage,
                        production.owner.unwrap_or(span.start),
                        production.ordinal,
                    );
                    while additions.peek().is_some_and(|(next, _)| *next <= key) {
                        output
                            .diagnostics
                            .extend(additions.next().expect("pending diagnostics").1);
                    }
                    if production.stage == Stage::Imports && imports.remove.contains(&span) {
                        continue;
                    }
                    if owners
                        .range(..=(key.0, key.2))
                        .next_back()
                        .is_some_and(|(_, owner)| owner.contains(span))
                    {
                        continue;
                    }
                }
                if let Some(mut origin) = diagnostic.primary_span()
                    && let Some(at) = &mut diagnostic.production.owner
                {
                    origin.start = *at;
                    relocate(&mut origin);
                    *at = origin.start;
                }
                for span in diagnostic_spans(&mut diagnostic) {
                    relocate(span);
                }
                if self.replaces_argument_wait(&diagnostic) {
                    continue;
                }
                output.diagnostics.push(diagnostic);
            }
            for (_, batch) in additions {
                output.diagnostics.extend(batch);
            }
            if phase == 0 && self.frontend.db.source_imports_checked && output.diagnostics.len() > 1
            {
                let mut seen = crate::diagnostics::diagnostic::SourceDiagnosticSet::default();
                output
                    .diagnostics
                    .retain(|d| seen.insert(d, &self.packages).is_some());
            }
            checked_len = output.diagnostics.len() - start;
        }
        for diagnostic in self.proof_errors.drain(..) {
            for label in &diagnostic.labels {
                additions_by_file.insert(label.span.file_id);
            }
            output
                .diagnostics
                .push(diagnostic.with_source_names(&self.packages));
        }
        if rejected.is_none() {
            self.frontend.db.checked_diagnostics = checked_len;
        }
        if output.sources.contains_key(&unit.file_id())
            || additions_by_file.contains(&unit.file_id())
        {
            output.set_source(
                unit.file_id(),
                path,
                rejected.unwrap_or(&self.sources[&unit].source),
            );
        }
        for file in additions_by_file {
            let id = crate::module::ModuleId(file.0);
            if id != UnitId::ENTRY
                && !output.sources.contains_key(&file)
                && let Some(index) = self.sources.get(&id)
                && let Some(&position) = self.unit_order.get(&id)
            {
                output.set_source(
                    file,
                    &self.frontend.module_graph.files[position].path,
                    &index.source,
                );
            }
        }
    }
}

/// Ordinary body errors suppress a unit's unused imports. Keep
/// their runs addressable even when thousands of warnings share one file.
#[derive(Default)]
struct DiagnosticIndex {
    unused: HashMap<crate::diagnostics::FileId, Vec<std::ops::Range<usize>>>,
    referenced: std::collections::HashSet<crate::diagnostics::FileId>,
}

impl DiagnosticIndex {
    fn index(output: &Recorded) -> Self {
        let mut index = Self::default();
        for (i, item) in output.diagnostics.iter().enumerate() {
            index.referenced.extend(
                item.labels
                    .iter()
                    .map(|label| label.span.file_id)
                    .chain(item.fix_suggestions.iter().map(|fix| fix.span.file_id))
                    .chain(item.cause.iter().map(|cause| cause.span.file_id))
                    .chain(item.task_loan_origin.iter().map(|span| span.file_id))
                    .chain(item.array_evidence_witness.iter().map(|span| span.file_id)),
            );
            if item.production.stage == Stage::Imports
                && let Some(span) = item.primary_span()
            {
                let ranges = index.unused.entry(span.file_id).or_default();
                match ranges.last_mut() {
                    Some(range) if range.end == i => range.end += 1,
                    _ => ranges.push(i..i + 1),
                }
            }
        }
        index
    }
}

impl Accepted {
    fn current_entry(&self) -> Result<SourceMap> {
        let path = self.request.entry();
        let source = crate::compiler_db::captured::read_source(path)?;
        Ok(SourceMap::new(
            path.to_str().context("non UTF-8 entry")?,
            source,
        ))
    }

    fn plan(&self, key: &str, epoch: u64, generation: String) -> Result<Option<transfer::Plan>> {
        let Some((_, effects)) = &self.effects else {
            return Ok(None);
        };
        if self.request.compile_key()? != key {
            return Ok(None);
        }
        let entry = self.request.entry();
        let source = crate::compiler_db::captured::read_source(entry)?;
        let Some(mut changes) = self.observations.refresh(entry, &source)? else {
            return Ok(None);
        };
        if changes.len() != 1 {
            return Ok(None);
        }
        let change = changes.pop().expect("single source");
        let Some(&unit) = self.paths.get(&change.path) else {
            return Ok(None);
        };
        let index = &self.frontend.sources[&unit];
        let Some((ordinal, name)) = index.publication_target(&change.text) else {
            return Ok(None);
        };
        let sources = self.observations.source_identity(Some(&change))?;
        let mut nonce = [0u8; 16];
        getrandom::getrandom(&mut nonce).map_err(|e| anyhow::anyhow!("plan entropy: {e}"))?;
        let modules = if let Some(hash) = self.modules.get() {
            hash.clone()
        } else {
            let (hash, _) = transfer::modules(&self.frontend.frontend, unit)?;
            let _ = self.modules.set(hash.clone());
            hash
        };
        Ok(Some(transfer::Plan {
            nonce,
            service: self.observations.service.contract(),
            epoch,
            generation,
            key: key.to_owned(),
            revision: effects.revision().to_owned(),
            unit,
            sources,
            modules,
            name: name.to_owned(),
            ordinal,
        }))
    }

    // Keep the authoritative phase boundary. Copy just the visible
    // parts of the previous stream, leaving accepted diagnostics untouched.
    fn rejected_diagnostics(&self) -> (Recorded, usize) {
        let failed = self
            .frontend
            .diagnostics
            .iter()
            .find(|batch| batch.fails_precheck());
        let all = &self.diagnostics.diagnostics;
        let split = all.len() - self.frontend.frontend.db.checked_diagnostics;
        let end = if failed.is_some() && self.frontend.frontend.db.source_imports_checked {
            split
        } else {
            all.len()
        };
        let mut items = Vec::new();
        let mut checked = end - split;
        let mut start = 0;
        // Abstract errors are merged from an isolated checker. They stop
        // expansion but do not increment the source checker's error count.
        {
            let files: std::collections::HashSet<_> = self
                .frontend
                .diagnostics
                .iter()
                .filter(|d| d.suppresses_imports(self.frontend.frontend.db.source_imports_checked))
                .map(|d| d.span.file_id)
                .collect();
            let mut ranges: Vec<_> = files
                .iter()
                .filter_map(|file| self.index.unused.get(file))
                .flatten()
                .collect();
            ranges.sort_by_key(|range| range.start);
            for range in ranges {
                if range.start >= end {
                    break;
                }
                items.extend_from_slice(&all[start..range.start]);
                start = range.end.min(end);
                checked -= start.saturating_sub(range.start.max(split));
            }
        }
        items.extend_from_slice(&all[start..end]);
        crate::query_stats::query_cache(|| {
            serde_json::json!({"rejected_revision": {
                "prior_messages_copied":items.len(),
                "prior_messages_skipped":all.len()-items.len()
            }})
            .to_string()
        });
        let mut visible = Recorded::default();
        for item in &items {
            for file in item
                .labels
                .iter()
                .map(|l| l.span.file_id)
                .chain(item.fix_suggestions.iter().map(|f| f.span.file_id))
            {
                if file != crate::diagnostics::FileId::ENTRY
                    && let Some(source) = self.diagnostics.sources.get(&file)
                {
                    visible
                        .sources
                        .entry(file)
                        .or_insert_with(|| source.clone());
                }
            }
        }
        visible.diagnostics = items;
        (visible, checked)
    }
    fn refresh(
        &mut self,
        map: &SourceMap,
        emitter: &mut dyn DiagnosticEmitter,
        owner: Option<&crate::compiler_db::owner::Owner>,
        symbols: &crate::semantic::ids::SymbolInterner,
    ) -> Result<bool> {
        self.refresh_with(map, emitter, owner, symbols, None, false)
    }
    fn publish_projections(&mut self, changed: UnitId) {
        let projections = std::mem::take(&mut self.frontend.projections);
        if let Some((domain, records)) = &mut self.effects {
            let result = (|| -> Result<()> {
                for u in self.frontend.shifts.units().chain(
                    (self.frontend.shifts.is_empty() && projections.is_empty()).then_some(changed),
                ) {
                    let path = domain.path(u);
                    records.refresh_source(
                        path,
                        self.observations
                            .fingerprint(path)
                            .context("changed template identity")?,
                    )?;
                }
                for &(unit, id) in &self.frontend.retired_instances {
                    let last = self.frontend.sources[&unit]
                        .templates
                        .as_ref()
                        .is_none_or(|scope| !scope.live(id));
                    let receiver_retired = id.owner().is_some_and(|owner| {
                        self.frontend.sources[&unit]
                            .templates
                            .as_ref()
                            .is_some_and(|scope| !scope.receivers.contains_key(owner.as_ref()))
                    });
                    domain.retire_instance(records, unit, id, last, receiver_retired)?;
                }
                for &(unit, id) in &self.frontend.contextual {
                    domain.invalidate_context(
                        records,
                        unit,
                        id,
                        self.observations
                            .fingerprint(domain.path(unit))
                            .context("changed source identity")?,
                    )?;
                }
                for (unit, program, capture) in projections.into_iter().flatten() {
                    let id = instance_key(&program.items[0]).0;
                    let span = callable_span(&program.items[0]);
                    let origin = span.start;
                    let index = &self.frontend.sources[&unit];
                    let file = domain.path(unit);
                    // Unchanged readers still carry coordinates relative to
                    // their recorded origin, in every unit: an earlier edit
                    // may have moved them. Additional newly instantiated
                    // declarations are parsed at current file coordinates.
                    let multiple = program
                        .items
                        .iter()
                        .skip(1)
                        .any(|item| callable_span(item).start != origin);
                    let current = index
                        .span(id)
                        .filter(|_| span.file_id == unit.file_id())
                        .is_none_or(|current| current.start == origin);
                    let (text, text_origin) = if current {
                        (index.source.as_str(), 0)
                    } else {
                        anyhow::ensure!(!multiple, "projection spans two source revisions");
                        (index.text(id).context("projected source")?, origin)
                    };
                    let fingerprint = self
                        .observations
                        .fingerprint(file)
                        .or_else(|| records.source_fingerprint(file))
                        .context("projected source fingerprint")?
                        .to_owned();
                    domain.publish(
                        records,
                        &self.frontend.frontend,
                        unit,
                        &program,
                        capture,
                        &ProjectionSources {
                            unit,
                            local: SourceSlice {
                                text,
                                text_origin,
                                fingerprint: &fingerprint,
                            },
                            sources: &self.frontend.sources,
                            observations: &self.observations,
                        },
                    )?;
                }
                Ok(())
            })();
            if let Err(error) = result {
                crate::query_stats::query_cache(|| {
                    format!("resident projection unavailable: {error:#}")
                });
                self.effects = None;
            }
        }
    }
    fn unchanged(
        &mut self,
        map: &SourceMap,
        emitter: &mut dyn DiagnosticEmitter,
        owner: Option<&crate::compiler_db::owner::Owner>,
        read_only: bool,
    ) -> Result<bool> {
        if let Some(owner) = owner {
            owner.cache()?;
        }
        if !self
            .request
            .guard(
                self.frontend.frontend.db.inputs(),
                map,
                &self.observations,
                &Default::default(),
                read_only,
                Admission::Reuse(&self.observations.service),
            )
            .map_err(|_| LocalDriver)?
        {
            return Ok(false);
        }
        if !read_only {
            self.diagnostics.emit(map, emitter)?;
        }
        Ok(true)
    }

    fn include_required_sources(
        &self,
        map: &SourceMap,
        changes: &mut Vec<SourceChange>,
    ) -> Result<()> {
        let required = self.frontend.required_owners();
        if !required.is_empty() {
            crate::query_stats::query_cache(|| {
                serde_json::json!({"revision_roots":{
                    "units":required.len(),"owners":required.values().map(Vec::len).sum::<usize>()
                }})
                .to_string()
            });
            let changed: std::collections::HashSet<_> = changes
                .iter()
                .filter_map(|c| self.paths.get(&c.path).copied())
                .collect();
            for &unit in required.keys() {
                if changed.contains(&unit) {
                    continue;
                }
                let path = if unit == UnitId::ENTRY {
                    self.request.entry().to_owned()
                } else {
                    self.frontend.frontend.module_graph.files[self.frontend.unit_order[&unit]]
                        .path
                        .clone()
                };
                changes.push(SourceChange {
                    fingerprint: self
                        .observations
                        .fingerprint(&path)
                        .context("pending source")?
                        .to_owned(),
                    path,
                    text: self.frontend.sources[&unit].source.clone(),
                });
            }
        }
        if changes.is_empty() {
            // Output-only repair uses the ordinary candidate writer.
            let path = self.request.entry().to_owned();
            changes.push(SourceChange {
                fingerprint: self
                    .observations
                    .fingerprint(&path)
                    .context("entry source")?
                    .to_owned(),
                path,
                text: map.source.clone(),
            });
        }
        Ok(())
    }
    fn refresh_with(
        &mut self,
        map: &SourceMap,
        emitter: &mut dyn DiagnosticEmitter,
        owner: Option<&crate::compiler_db::owner::Owner>,
        symbols: &crate::semantic::ids::SymbolInterner,
        imported: Option<ImportRequest<'_>>,
        read_only: bool,
    ) -> Result<bool> {
        // Do not issue every deferred proof on every type-error repeat.
        // A source attempt owns a disposable scope and can only reject
        // or request the concrete phase. Restore the complete root set
        // before any possible acceptance.
        if let Some(mut roots) = self.frontend.source_retry.take() {
            std::mem::swap(&mut roots, &mut self.frontend.pending);
            let result = self.refresh_attempt(
                map,
                emitter,
                owner,
                symbols,
                None,
                RefreshMode {
                    read_only,
                    source_only: true,
                },
            );
            std::mem::swap(&mut roots, &mut self.frontend.pending);
            self.frontend.source_retry = Some(roots);
            if !result.as_ref().is_err_and(|e| e.is::<ResumeProofs>()) {
                return result;
            }
        }
        self.refresh_attempt(
            map,
            emitter,
            owner,
            symbols,
            imported,
            RefreshMode {
                read_only,
                source_only: false,
            },
        )
    }

    fn refresh_attempt(
        &mut self,
        map: &SourceMap,
        emitter: &mut dyn DiagnosticEmitter,
        owner: Option<&crate::compiler_db::owner::Owner>,
        symbols: &crate::semantic::ids::SymbolInterner,
        imported: Option<ImportRequest<'_>>,
        RefreshMode {
            read_only,
            source_only,
        }: RefreshMode,
    ) -> Result<bool> {
        let Ok(Some(mut changes)) = self.observations.refresh(Path::new(&map.path), &map.source)
        else {
            return Ok(false);
        };
        use crate::semantic::verification::service::Scope;
        let importing = imported.is_some();
        if importing && changes.len() != 1 {
            return Ok(false);
        }
        // A previous verification can never answer this request. Include
        // all contract roots even on a no-op, before exposing any projection.
        if changes.is_empty()
            && self.observations.service.reusable()
            && self.frontend.verification_owners.is_empty()
            && self.frontend.pending.is_empty()
            && !self.frontend.outputs.pending()
            && self.unchanged(map, emitter, owner, read_only)?
        {
            return Ok(true);
        }
        self.include_required_sources(map, &mut changes)?;
        let _attempt = (!importing).then(|| Scope::edit(&self.observations.service));
        let attempt = Scope::current().context("missing checking request")?;
        if source_only {
            attempt.defer_verification();
        }
        let mut change = changes.remove(0);
        let mut sources = Vec::new();
        let Some(&unit) = self.paths.get(&change.path) else {
            return Ok(false);
        };
        let candidate = symbols.candidate();
        let expected: std::collections::BTreeMap<_, _> = std::iter::once(&change)
            .chain(&changes)
            .filter(|c| self.observations.fingerprint(&c.path) != Some(&c.fingerprint))
            .map(|c| (c.path.clone(), c.fingerprint.clone()))
            .collect();
        let stale = std::cell::Cell::new(false);
        let confirmation = imported.as_ref().map(|(_, _, confirm)| *confirm);
        let validate_fresh = |frontend: &Frontend| -> Result<()> {
            let service = attempt.receipt();
            if let Some(owner) = owner {
                owner.cache()?;
            }
            // The producer owns output paths on import. It confirms its
            // solver-free receipt inside the same source interval.
            let confirm = || confirmation.is_some_and(|f| f(PublicationPhase::Confirm).is_ok());
            let admission = if confirmation.is_some() {
                Admission::Producer(&confirm)
            } else {
                Admission::Candidate(&service)
            };
            let guarded = self.request.guard(
                frontend.db.inputs(),
                map,
                &self.observations,
                &expected,
                read_only,
                admission,
            );
            stale.set(guarded.is_err());
            anyhow::ensure!(guarded?, "verification output changed");
            Ok(())
        };
        let accepted = if let Some((plan, body, confirm)) = imported {
            if unit != plan.unit
                || self.observations.source_identity(Some(&change))? != plan.sources
            {
                return Ok(false);
            }

            let validate = |frontend: &Frontend| -> Result<()> {
                validate_fresh(frontend)?;
                // The source identity was checked against the staged change
                // above. The guard just re-read that exact inventory.
                confirm(PublicationPhase::Install)
            };
            self.frontend
                .apply_source(unit, change.text, Some(body), &validate)?
        } else {
            let result = if changes.is_empty() {
                self.frontend
                    .apply_source(unit, change.text, None, &validate_fresh)
            } else {
                sources.push((unit, std::mem::take(&mut change.text)));
                for other in &mut changes {
                    let Some(&u) = self.paths.get(&other.path) else {
                        return Ok(false);
                    };
                    sources.push((u, std::mem::take(&mut other.text)));
                }
                self.frontend
                    .apply_sources(&mut sources, None, &validate_fresh)
            };
            match result {
                Err(error) if error.is::<ResumeProofs>() => return Err(error),
                Err(error) => {
                    crate::query_stats::query_cache(|| {
                        format!("retained evaluation unavailable: {error:#}")
                    });
                    false
                }
                Ok(accepted) => accepted,
            }
        };
        if stale.get() {
            return Err(LocalDriver.into());
        }
        if !accepted && self.frontend.rejected.is_none() {
            // An entry probe can decline an edit before the acceptance
            // callback. A cold fallback must not inherit a stale entry map.
            if !importing
                && self
                    .request
                    .guard(
                        self.frontend.frontend.db.inputs(),
                        map,
                        &self.observations,
                        &expected,
                        read_only,
                        Admission::NoProof,
                    )
                    .is_err()
            {
                return Err(LocalDriver.into());
            }
            crate::query_stats::query_cache(|| {
                serde_json::json!({"resident_fallback":{"producer":"structural revision","attempted":self.frontend.work}}).to_string()
            });
            return Ok(false);
        }
        if accepted {
            self.frontend.source_retry = None;
            self.observations.service = attempt.receipt();
            candidate.accept();
        }
        let rejected = self.frontend.rejected.take();
        // Retain the accepted stream in place if no existing label,
        // witness or fix can move and no producer changed its messages.
        let referenced = |unit: UnitId| self.index.referenced.contains(&unit.file_id());
        if !accepted
            || !self.frontend.import_warnings.add.is_empty()
            || !self.frontend.import_warnings.remove.is_empty()
            || !self.frontend.retired_instances.is_empty()
            || referenced(unit)
            || self.frontend.shifts.units().any(referenced)
            || !self.frontend.proof_errors.is_empty()
            || self.frontend.diagnostics.iter().any(|batch| {
                !batch.items.is_empty() || self.index.referenced.contains(&batch.span.file_id)
            })
        {
            let mut temporary;
            let (output, checked) = if accepted {
                (
                    &mut self.diagnostics,
                    self.frontend.frontend.db.checked_diagnostics,
                )
            } else {
                let (visible, checked) = self.rejected_diagnostics();
                temporary = visible;
                (&mut temporary, checked)
            };
            self.frontend.replace_diagnostics(
                output,
                unit,
                &change.path,
                rejected.as_deref(),
                checked,
            );
            for ((u, text), other) in sources.iter().skip(1).zip(&changes) {
                if output.sources.contains_key(&u.file_id()) {
                    output.set_source(
                        u.file_id(),
                        &other.path,
                        if accepted {
                            &self.frontend.sources[u].source
                        } else {
                            text
                        },
                    );
                }
            }
            if !accepted {
                output.emit(map, emitter)?;
                let count = output
                    .diagnostics
                    .iter()
                    .filter(|d| d.severity == crate::diagnostics::Severity::Error)
                    .count();
                crate::query_stats::query_cache(|| {
                    serde_json::json!({"resident_check":self.frontend.work,"rejected":true})
                        .to_string()
                });
                anyhow::bail!("aborting due to {count} error(s)");
            }
            self.index = DiagnosticIndex::index(output);
        }
        self.observations
            .replace_source(change.path, change.fingerprint);
        for other in changes {
            self.observations
                .replace_source(other.path, other.fingerprint);
        }
        self.complete_refresh(unit, map, emitter, owner, read_only)
    }
    fn complete_refresh(
        &mut self,
        unit: UnitId,
        map: &SourceMap,
        emitter: &mut dyn DiagnosticEmitter,
        owner: Option<&crate::compiler_db::owner::Owner>,
        read_only: bool,
    ) -> Result<bool> {
        // A moved cache revokes disk writes. Finish the in-memory projection
        // even in that case so it can never lag the accepted source revision.
        if self.checkpoint && !read_only {
            if owner.is_none_or(|owner| owner.cache().is_ok()) {
                self.request.retire_owned_checkpoint();
            }
            self.checkpoint = false;
        }
        self.publish_projections(unit);
        if !read_only {
            self.diagnostics.emit(map, emitter)?;
        }
        crate::query_stats::query_cache(|| {
            serde_json::json!({
                "resident_check": self.frontend.work
            })
            .to_string()
        });
        Ok(true)
    }
}

#[cfg(test)]
mod tests;
