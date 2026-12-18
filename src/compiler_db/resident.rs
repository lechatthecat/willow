//! In-process body checking over accepted declaration environments. The owner
//! keeps identities alive; an edit evaluates a candidate before publishing it.
use super::{body::BodyQueries, effects::EffectQueries, ids::BodyIndex, incremental::bytes::Bytes};
use crate::compiler_db::captured::PublicationReads;
use crate::diagnostics::checking::Stage;
use crate::semantic::symbols::InstanceSignatures;
use crate::semantic::type_checker::body::TypedBody;
use crate::{
    Frontend,
    diagnostics::{Diagnostic, Span},
    module::{UnitId, artifacts::UnitArtifacts},
    parser::ast::{BodyId, Item, Program},
    semantic::{TypeChecker, ids::FunctionId},
};
use anyhow::{Context, Result};
use std::{collections::HashMap, rc::Rc};

mod abstract_contracts;
mod batch;
pub(crate) mod check;
mod eligibility;
pub(crate) mod fields;
mod forwarders;
mod imports;
mod obligations;
mod templates;
pub(crate) use templates::InstanceSites;
pub(crate) use templates::Templates;
mod source;
pub(crate) use imports::ImportUses;
pub(crate) use source::rebase as rebase_owner_span;
pub(crate) use source::rebase;
pub(crate) mod transfer;

impl Program {
    fn single_function(function: crate::parser::ast::FunctionDecl) -> Self {
        Self::single_item(Item::Function(function))
    }
    fn single_item(item: Item) -> Self {
        Self {
            items: vec![item],
            imports: Vec::new(),
            module: None,
            instantiation_types: Vec::new(),
            type_uses: Vec::new(),
        }
    }
}

// A receiver fragment owns one executable body. Keep the declaring
// environment separate, including for explicit constructors.
impl crate::parser::ast::ClassDecl {
    fn member(&self) -> (&str, Span, &crate::parser::ast::Block) {
        if let Some(ctor) = self.constructors.first() {
            ("init", ctor.span, &ctor.body)
        } else {
            let m = &self.methods[0];
            (&m.name, m.span, &m.body)
        }
    }
    fn member_mut(&mut self) -> (&mut Span, &mut crate::parser::ast::Block) {
        if let Some(ctor) = self.constructors.first_mut() {
            (&mut ctor.span, &mut ctor.body)
        } else {
            let m = &mut self.methods[0];
            (&mut m.span, &mut m.body)
        }
    }
}
fn callable_span(item: &Item) -> Span {
    match item {
        Item::Function(f) => f.span,
        Item::Class(c) => c.member().1,
        Item::Interface(i) => i.methods[0].span,
        _ => unreachable!("callable fragment"),
    }
}
pub(crate) fn instance_key(item: &Item) -> (FunctionId, BodyId) {
    match item {
        Item::Function(f) => (FunctionId::free(&f.name), f.body.id),
        Item::Interface(i) => (
            crate::semantic::type_checker::interface_default_effect_id(&i.name, &i.methods[0].name),
            i.methods[0].default_body.as_ref().expect("default body").id,
        ),
        Item::Class(c) => (
            FunctionId::method(crate::semantic::ids::TypeId::local(&c.name), c.member().0),
            c.member().2.id,
        ),
        _ => unreachable!("callable instance"),
    }
}

// Proof staging waits for the same changed readers as the effect solver.
// No accepted index is published until both have succeeded.
type ReaderRank = (usize, usize, UnitId, FunctionId);
struct Replay {
    edited: Option<Box<(Program, Rc<BodyQueries>)>>,
    rank: Option<ReaderRank>,
    slot: usize,
    projection: Option<usize>,
}
#[derive(Default)]
struct ReaderQueue {
    pending: std::collections::BTreeSet<ReaderRank>,
    replay: std::collections::BTreeSet<ReaderRank>,
    staged: HashMap<(UnitId, FunctionId), Replay>,
    completed: std::collections::HashSet<(UnitId, FunctionId)>,
    retype: std::collections::HashSet<(UnitId, FunctionId)>,
    typechecks: usize,
    serialized: u64,
}
impl ReaderQueue {
    // Unchanged readers can recover their syntax from the accepted pack.
    // Hold provisional records only for the edited members of a batch.
    fn remember(
        &mut self,
        key: (UnitId, FunctionId),
        region: BodyRegion,
        dirty: bool,
        projection: Option<usize>,
    ) -> Result<()> {
        let slot = region
            .diagnostic_slot
            .context("missing candidate diagnostics")?;
        self.staged.insert(
            key,
            Replay {
                edited: dirty.then(|| Box::new((region.program, region.bodies))),
                slot,
                projection,
                rank: None,
            },
        );
        Ok(())
    }

    fn schedule(
        &mut self,
        db: &RetainedFrontend,
        candidate: &EffectQueries,
        (unit, id): (UnitId, FunctionId),
        roots: &[FunctionId],
        readers: std::collections::HashSet<(UnitId, FunctionId)>,
    ) -> Result<()> {
        let local: std::collections::HashSet<_> = roots.iter().copied().collect();
        for (consumer, function) in readers {
            PublicationReads::check()?;
            let function = candidate.reader_owner(consumer, function, &db.frontend.db.bodies);
            if consumer == unit && local.contains(&function) {
                continue;
            }
            let order = db.unit_order[&consumer];
            if self.completed.contains(&(consumer, function)) {
                let component = candidate
                    .component_rank(consumer, function)
                    .context("missing revised reader rank")?;
                if let Some(slot) = self.staged.get_mut(&(consumer, function)) {
                    let rank = (order, component, consumer, function);
                    if let Some(previous) = slot.rank.replace(rank) {
                        self.replay.remove(&previous);
                    }
                    self.replay.insert(rank);
                } else {
                    anyhow::ensure!(
                        consumer == unit && Some(component) == candidate.component_rank(unit, id),
                        "nonconvergent reader schedule"
                    );
                }
            } else {
                let component = db
                    .frontend
                    .db
                    .effects
                    .component_rank(consumer, function)
                    .or_else(|| candidate.component_rank(consumer, function))
                    .context("missing reader component")?;
                self.pending.insert((order, component, consumer, function));
            }
        }
        Ok(())
    }

    // The two queues use different rank spaces. Finish inherited ranks in
    // this unit before replaying edited readers at new ranks.
    fn next(&mut self) -> Option<ReaderRank> {
        if self
            .replay
            .first()
            .is_some_and(|k| self.pending.first().is_none_or(|p| k.0 < p.0))
        {
            self.replay.pop_first()
        } else {
            self.pending.pop_first()
        }
    }
}
struct FlowReaders {
    feedback: bool,
    sources: HashMap<FunctionId, RetainedBody>,
    initializers: Vec<FunctionId>,
    overlay: Rc<EffectQueries>,
}

struct EditedRegion {
    region: BodyRegion,
    roots: Vec<FunctionId>,
    targets: Vec<super::effects::resident::RegionEdges>,
    consumers: Vec<FunctionId>,
    initializers: Vec<FunctionId>,
}

struct EditProof<'a> {
    unit: UnitId,
    roots: &'a [FunctionId],
    targets: &'a [super::effects::resident::RegionEdges],
    retired: &'a [FunctionId],
    providers: &'a ProviderPatch,
    summary: std::sync::Arc<super::effects::UnitEffects>,
    effects: Rc<EffectQueries>,
    anchor: Span,
    shift: source::Shift,
    sites: Vec<Span>,
    accesses: super::static_init::AccessUpdates,
    fields: fields::Patch,
    waits: Option<crate::semantic::permanent_wait::RetainedWaits>,
    changed_waits: bool,
    changed_sites: obligations::SiteChanges,
    batch: Option<Box<batch::Batch>>,
    demands: templates::DemandPatch,
}
struct ProofPatch {
    call_edit: Option<super::static_init::CallEdit>,
    lock_edit: HashMap<UnitId, Vec<crate::semantic::type_checker::lock_order::CallPatch>>,
    errors: Vec<Diagnostic>,
}
impl ProofPatch {
    fn accept(self, base: &EffectQueries, unit: UnitId) {
        let Self {
            call_edit,
            lock_edit,
            ..
        } = self;

        if let Some(calls) = call_edit {
            base.static_initializers.accept_calls(unit, calls);
        }
        for (unit, locks) in lock_edit {
            base.lock_orders
                .borrow_mut()
                .get_mut(&unit)
                .expect("staged lock proof")
                .0
                .apply_calls(unit, &mut base.lock_aliases.borrow_mut(), &locks);
        }
    }
}

type PendingOwners = HashMap<UnitId, Vec<FunctionId>>;
struct Retry {
    retry_wait: bool,
    sites: Vec<Span>,
    rejected: Vec<(UnitId, FunctionId)>,
    source_failure: bool,
}

pub(crate) struct RetainedFrontend {
    // A provisional seed can enter the candidate evaluator, but can never
    // answer a query or receive a publication until every root is reissued.
    pending: PendingOwners,
    retry_wait: bool,
    verification_owners: PendingOwners,
    source_retry: Option<PendingOwners>,
    outputs: crate::semantic::verification::service::Outputs,
    frontend: Frontend,
    eligibility: std::cell::RefCell<eligibility::Candidate>,
    revision: u64,
    environments: HashMap<UnitId, crate::semantic::type_checker::BodyEnvironment>,
    sources: HashMap<UnitId, source::SourceIndex>,
    boundaries: HashMap<(UnitId, FunctionId), RegionBoundary>,
    // A replaced access is relative to the source revision that produced it.
    sharing_sites: HashMap<Span, (FunctionId, Span, Span)>,
    // One replacement record per edited owner. Keep neither live ASTs nor
    // an open temporary pack and its I/O buffers for each changed function.
    changed_bodies: HashMap<(UnitId, FunctionId), Bytes>,
    contextual: Vec<(UnitId, FunctionId)>,
    retired_instances: Vec<(UnitId, FunctionId)>,
    // One sparse overlay per accepted revision. Readers borrow all
    // providers by module id, without duplicating another module table.
    imported: InstanceSignatures,
    fields: fields::Index,
    obligations: obligations::Index,
    demands: templates::DemandOrder,
    projections: Vec<Option<(UnitId, Program, crate::ai::CapturedUnit)>>,
    caller_counts: HashMap<(UnitId, FunctionId), usize>,
    callers: HashMap<(UnitId, FunctionId), std::collections::HashSet<(UnitId, FunctionId)>>,
    diagnostics: Vec<BodyDiagnostics>,
    proof_errors: Vec<Diagnostic>,
    import_warnings: imports::ImportWarnings,
    rejected: Option<String>,
    shift: Option<source::Shift>,
    shifts: source::Shifts,
    packages: HashMap<String, String>,
    callees: HashMap<(UnitId, FunctionId), Vec<(UnitId, FunctionId)>>,
    unit_order: HashMap<UnitId, usize>,
    proof_order: Vec<UnitId>,
    work: RegionWork,
    attempted: std::cell::Cell<(usize, usize)>,
    waits: Option<crate::semantic::permanent_wait::RetainedWaits>,
}

#[derive(Default, serde::Serialize)]
struct RegionWork {
    #[serde(rename = "typed_bodies_evaluated")]
    bodies: usize,
    #[serde(rename = "regions_checked")]
    regions: usize,
    #[serde(rename = "effect_equations_compared")]
    compared: usize,
    #[serde(rename = "effect_summaries_recomputed")]
    recomputed: usize,
}

fn diagnostic_spans(
    diagnostic: &mut Diagnostic,
) -> impl Iterator<Item = &mut crate::diagnostics::Span> {
    diagnostic
        .labels
        .iter_mut()
        .map(|l| &mut l.span)
        .chain(diagnostic.fix_suggestions.iter_mut().map(|f| &mut f.span))
        .chain(diagnostic.cause.iter_mut().map(|cause| &mut cause.span))
        .chain(diagnostic.task_loan_origin.iter_mut())
}

struct ProviderPatch {
    effects: Rc<EffectQueries>,
    signatures: InstanceSignatures,
    definitions: Vec<Imported>,
    diagnostics: Vec<BodyDiagnostics>,
    additions: Vec<ProviderInstance>,
    retired: HashMap<UnitId, Vec<FunctionId>>,
}

struct ProviderInstance {
    proofs: Rc<EffectQueries>,
    roots: Vec<FunctionId>,
    demands: InstanceSites,
    declaration: templates::Foreign,
    records: Vec<((UnitId, FunctionId), Bytes)>,
    capture: Option<crate::ai::CapturedUnit>,
    targets: Vec<super::effects::resident::RegionEdges>,
}

struct BodyDiagnostics {
    additive: bool,
    span: crate::diagnostics::Span,
    items: Vec<Diagnostic>,
}

pub(crate) struct BodyRegion {
    diagnostic_slot: Option<usize>,
    pub(crate) diagnostics: Vec<Diagnostic>,
    pub(crate) effects: Rc<EffectQueries>,
    pub(crate) body_checks: usize,
    pub(crate) serialized_bytes: u64,
    pub(crate) program: Program,
    pub(crate) checker: TypeChecker,
    pub(crate) bodies: Rc<BodyQueries>,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RegionBoundary {
    lexical: Vec<BodyId>,
    access_keys: Vec<Span>,
    fields: fields::Writes,
}

impl RegionBoundary {
    fn retired(&self, previous: &Self) -> Vec<FunctionId> {
        if previous.lexical.is_empty() {
            return Vec::new();
        }
        let live: std::collections::HashSet<_> = self.lexical.iter().copied().collect();
        previous
            .lexical
            .iter()
            .filter(|id| !live.contains(id))
            .copied()
            .map(FunctionId::lambda)
            .collect()
    }
    fn writes(program: &Program) -> fields::Writes {
        let mut writes = fields::Writes::new();
        crate::semantic::field_writes::for_each_body(program, |slot, context, params, types| {
            if let crate::semantic::field_writes::BodyRef::Block(body) = slot
                && body.id == callable_block(program).id
            {
                writes = slot.collect_with_bindings(context, params, types);
            }
        });
        writes
    }
    fn new(
        body: &TypedBody,
        children: &[(BodyId, TypedBody)],
        program: &Program,
        writes: Option<fields::Writes>,
    ) -> Self {
        let fields = writes.unwrap_or_else(|| Self::writes(program));
        let mut access_keys = body.sharing_sites();
        for (_, child) in children {
            access_keys.extend(child.sharing_sites());
        }
        Self {
            lexical: children.iter().map(|(id, _)| *id).collect(),
            fields,
            access_keys,
        }
    }
}

// A fragment can certify a closed slice of the existing flow graph. It
// cannot certify a new global storage policy or combine different sets of
// concrete producers. Leave both the accepted revision and disk checkpoint
// unchanged. The caller runs the authoritative frontend for this source.
fn topology_change(reason: &'static str) -> anyhow::Error {
    crate::query_stats::query_cache(|| {
        serde_json::json!({"resident_recompute":{"reason":reason,"scope":"whole project"}})
            .to_string()
    });
    anyhow::anyhow!("{reason}")
}

fn specialized(id: FunctionId) -> bool {
    !id.is_lambda() && templates::source_id(id) != id
}

fn has_errors(diagnostics: &[Diagnostic]) -> bool {
    diagnostics
        .iter()
        .any(|d| d.severity == crate::diagnostics::Severity::Error)
}
fn callable_block(program: &Program) -> &crate::parser::ast::Block {
    match &program.items[0] {
        Item::Function(f) => &f.body,
        Item::Interface(i) => i.methods[0].default_body.as_ref().expect("default body"),
        Item::Class(c) => c.member().2,
        _ => unreachable!("checked callable"),
    }
}
// A callable is the semantic owner of its lexical lambda tree. Store the
// nested typed records alongside changed syntax only. Cold declarations load
// the same records lazily from the original pack.
#[derive(serde::Deserialize)]
struct RetainedBody {
    program: Program,
    typed: TypedBody,
    children: Vec<(BodyId, TypedBody)>,
}
enum BodySeed<'a> {
    Fresh,
    Witness,
    LoanWitness,
    Typed {
        root: &'a TypedBody,
        children: &'a [(BodyId, TypedBody)],
        staged: Option<&'a BodyIndex>,
    },
}
impl<'a> BodySeed<'a> {
    fn inherited(root: Option<&'a TypedBody>, children: &'a [(BodyId, TypedBody)]) -> Self {
        root.map_or(Self::Fresh, |root| Self::Typed {
            root,
            children,
            staged: None,
        })
    }
}

fn nested_bodies(queries: &BodyQueries, root: &TypedBody) -> Result<Vec<(BodyId, TypedBody)>> {
    let mut pending: Vec<_> = root.lambda_bodies().collect();
    let mut children = Vec::new();
    while let Some(id) = pending.pop() {
        let body = queries.read(id)?;
        pending.extend(body.lambda_bodies());
        children.push((id, body));
    }
    Ok(children)
}

type Imported = (UnitId, String, Rc<crate::semantic::symbols::FuncInfo>);
#[derive(Default)]
struct Definitions {
    functions: Vec<(String, crate::semantic::symbols::FuncInfo)>,
    classes: Vec<crate::semantic::symbols::ClassInfo>,
}
impl BodyRegion {
    // A recursive component supersedes provisional evidence that used
    // summaries from the previous revision. A lexical reader without a
    // capture needs contextual invalidation instead of selector retirement.
    fn projection(
        &self,
        unit: UnitId,
        id: FunctionId,
        proof: Option<crate::semantic::type_checker::PanicEvidence>,
    ) -> Option<crate::ai::CapturedUnit> {
        let mut capture = self.effects.analysis.borrow_mut().take()?.remove(&unit)?;
        if let Some(proof) = proof {
            capture.replace_panic_evidence(id, proof);
        }
        Some(capture)
    }

    fn component_proofs(
        &self,
        unit: UnitId,
    ) -> impl Iterator<
        Item = (
            (UnitId, FunctionId),
            crate::semantic::type_checker::PanicEvidence,
        ),
    > + use<> {
        self.effects
            .analysis
            .borrow_mut()
            .as_mut()
            .and_then(|c| c.get_mut(&unit))
            .map(|capture| capture.take_panic_evidence())
            .unwrap_or_default()
            .into_iter()
            .map(move |(id, proof)| ((unit, id), proof))
    }
    fn stage_effects(
        &self,
        base: &EffectQueries,
        unit: UnitId,
        roots: &[FunctionId],
        retired: &[FunctionId],
        initializers: Vec<FunctionId>,
    ) -> Result<super::effects::resident::RegionDelta> {
        let mut delta = base
            .replace_region(unit, roots, &self.effects, retired)
            .context("effect component changed")?;
        for initializer in initializers {
            delta
                .flow
                .replace((unit, initializer), Some(&self.effects.flow.borrow()));
        }
        Ok(delta)
    }
    fn update_waits(
        &self,
        unit: UnitId,
        waits: &mut Option<crate::semantic::permanent_wait::RetainedWaits>,
        retired: &[FunctionId],
    ) -> Result<bool> {
        if unit != UnitId::ENTRY {
            return Ok(false);
        }
        let Some(waits) = waits else {
            anyhow::bail!("missing retained wait summaries");
        };
        // Reserve the entire inventory before resolving any edge. Validate
        // only after all targets have their candidate summaries.
        for id in retired
            .iter()
            .filter(|id| !id.is_lambda() && id.owner().is_none())
        {
            waits.retire(&id.name());
        }
        let functions = self.program.items.iter().filter_map(|item| match item {
            Item::Function(f) => Some(f),
            _ => None,
        });
        for f in functions.clone() {
            waits.reserve(&f.name);
        }
        let mut changed = false;
        for f in functions {
            changed |= self.bodies.read(f.body.id)?.update_waits(f, waits);
        }
        Ok(changed)
    }

    fn origin(&self) -> Span {
        callable_span(&self.program.items[0])
    }

    fn rebase_diagnostics(
        &mut self,
        span: crate::diagnostics::Span,
        edited_unit: UnitId,
        shift: source::Shift,
    ) {
        // Hydrated syntax is anchored at its last typed revision.
        // Map every generated label to the candidate, keeping the
        // old owner key for removal from the accepted diagnostics.
        let original = self.origin();
        let mut new = span;
        if span.file_id == edited_unit.file_id() {
            shift.relocate(&mut new);
        }
        for location in self.diagnostics.iter_mut().flat_map(diagnostic_spans) {
            if original.contains(*location) {
                location.start = new.start + (location.start - original.start);
                location.end = new.start + (location.end - original.start);
                if location.line == original.line {
                    location.col = new.col + location.col.saturating_sub(original.col);
                }
                location.line = new.line + location.line.saturating_sub(original.line);
            } else if location.file_id == edited_unit.file_id() {
                shift.relocate(location);
            }
        }
    }

    fn take_diagnostics(&mut self, span: crate::diagnostics::Span) -> BodyDiagnostics {
        BodyDiagnostics {
            additive: false,
            span,
            items: std::mem::take(&mut self.diagnostics),
        }
    }

    fn definitions(&self, edit: &source::Edit) -> Result<Definitions> {
        let functions = edit
            .added
            .keys()
            .map(|name| {
                let info = self
                    .checker
                    .symbols
                    .lookup_func(name)
                    .context("missing inferred declaration")?;
                Ok((name.clone(), info.clone()))
            })
            .collect::<Result<_>>()?;
        Ok(Definitions {
            functions,
            classes: edit
                .receivers
                .keys()
                .filter_map(|name| self.checker.symbols.lookup_class(name).cloned())
                .collect(),
        })
    }
    fn replacement(&self) -> Result<Bytes> {
        let typed = self.bodies.read(callable_block(&self.program).id)?;
        let children = nested_bodies(&self.bodies, &typed)?;
        let mut program;
        let root = if self.program.items.len() > 1 {
            program = self.program.clone();
            program.items.truncate(1);
            &program
        } else {
            &self.program
        };
        let bytes = serde_json::to_vec(&(root, typed, children))?;
        crate::query_stats::query_cache(|| {
            serde_json::json!({"resident_body":{"encoded_bytes":bytes.len()}}).to_string()
        });
        Ok(bytes.into())
    }

    fn boundary(&self, writes: Option<fields::Writes>) -> Result<RegionBoundary> {
        let typed = self.bodies.read(callable_block(&self.program).id)?;
        let children = nested_bodies(&self.bodies, &typed)?;
        Ok(RegionBoundary::new(
            &typed,
            &children,
            &self.program,
            writes,
        ))
    }

    fn roots(&self, id: FunctionId) -> Vec<FunctionId> {
        let index = self.bodies.index();
        let mut pending = vec![callable_block(&self.program).id];
        let mut roots = vec![id];
        for item in self.program.items.iter().skip(1) {
            let (id, body) = instance_key(item);
            roots.push(id);
            pending.push(body);
        }
        while let Some(parent) = pending.pop() {
            for (_, child) in index.child_lambdas(parent) {
                roots.push(FunctionId::lambda(child));
                pending.push(child);
            }
        }
        roots
    }
}

impl RetainedFrontend {
    #[cfg(test)]
    pub(crate) fn new(frontend: Frontend) -> Result<Self> {
        Self::capture(frontend, None)
    }
    fn retry_roots(
        sources: &HashMap<UnitId, source::SourceIndex>,
        proofs: &PendingOwners,
        retry: Retry,
        output_pending: bool,
    ) -> Result<(PendingOwners, Option<PendingOwners>)> {
        let mut pending = PendingOwners::new();
        for site in retry.sites {
            let unit = crate::module::ModuleId(site.file_id.0);
            let id = sources
                .get(&unit)
                .and_then(|s| s.site_owner(site))
                .context("missing source owner for rejected obligation")?;
            pending.entry(unit).or_default().push(id);
        }
        for (unit, id) in retry.rejected {
            sources[&unit]
                .body_identity(id)
                .context("unindexed rejected body")?;
            pending.entry(unit).or_default().push(id);
        }
        let source_retry = (retry.source_failure && !proofs.is_empty()).then(|| pending.clone());
        for (&unit, group) in proofs {
            pending.entry(unit).or_default().extend(group);
        }
        anyhow::ensure!(
            !pending.is_empty() || output_pending,
            "no independent retry roots"
        );
        for group in pending.values_mut() {
            group.sort_unstable();
            group.dedup();
        }
        Ok((pending, source_retry))
    }

    fn index_positions(
        effects: &EffectQueries,
        sources: &mut HashMap<UnitId, source::SourceIndex>,
        global_calls: bool,
        contracts: &[Diagnostic],
    ) {
        let labels: std::collections::HashSet<_> = effects
            .methods
            .borrow()
            .contracts
            .values()
            .flatten()
            .map(|c| c.span.file_id)
            .chain(
                contracts
                    .iter()
                    .flat_map(|d| d.labels.iter().map(|l| l.span.file_id)),
            )
            .collect();
        for (unit, source) in sources {
            source.index_proof_positions(global_calls || labels.contains(&unit.file_id()));
        }
    }

    fn capture(mut frontend: Frontend, retry: Option<Retry>) -> Result<Self> {
        let mut environments = frontend.db.declarations.take_environments();
        let mut templates = frontend
            .module_graph
            .artifacts
            .as_mut()
            .and_then(|a| a.templates.take())
            .unwrap_or_default();
        for (file, scope) in &mut templates {
            if let Some(env) = environments.get_mut(&crate::module::ModuleId(file.0)) {
                env.source_imports(&scope.source_imports);
            }

            if let Some(uses) = scope.source_uses.take() {
                frontend
                    .db
                    .effects
                    .import_uses
                    .borrow_mut()
                    .insert(crate::module::ModuleId(file.0), *uses);
            }
        }
        let packages = crate::driver::DiagnosticModuleIndex::package_names(&frontend.module_graph);
        let artifacts = frontend
            .module_graph
            .artifacts
            .as_ref()
            .context("retained source artifacts")?;
        let mut sources = HashMap::new();
        sources.insert(
            UnitId::ENTRY,
            source::SourceIndex::capture(
                artifacts.source(UnitId::ENTRY.file_id())?,
                &frontend.program,
                templates.remove(&UnitId::ENTRY.file_id()),
            ),
        );
        for module in &frontend.module_graph.files {
            sources.insert(
                module.id,
                source::SourceIndex::capture(
                    artifacts.source(module.id.file_id())?,
                    &module.program,
                    templates.remove(&module.id.file_id()),
                ),
            );
        }
        let effects = &frontend.db.effects;
        let outputs = effects
            .proofs
            .borrow()
            .request
            .as_ref()
            .map(|s| s.outputs())
            .unwrap_or_default();
        let verification_owners = {
            let proofs = effects.proofs.borrow();
            proofs.require_program(UnitId::ENTRY, &frontend.program)?;
            for file in &frontend.module_graph.files {
                proofs.require_program(file.id, &file.program)?;
            }
            if retry.is_some() {
                proofs.validate_pending(&effects.fields)?;
            } else {
                proofs.validate(&effects.fields)?;
            }
            proofs.contract_owners()
        };
        let retry_wait = retry.as_ref().is_some_and(|r| r.retry_wait);
        let (pending, source_retry) = match retry {
            Some(retry) => {
                Self::retry_roots(&sources, &verification_owners, retry, outputs.pending())?
            }
            None => (HashMap::new(), None),
        };
        {
            let mut methods = effects.methods.borrow_mut();
            for (&unit, source) in &mut sources {
                let contracts = source
                    .templates
                    .as_mut()
                    .map(|scope| std::mem::take(&mut scope.contracts))
                    .unwrap_or_default();
                for (id, contracts) in contracts {
                    if let Some(body) = source.body_identity(id) {
                        methods.owners.insert(
                            (unit, id),
                            super::effects::MethodOwner {
                                unit,
                                source: id,
                                body,
                            },
                        );
                        methods.issued.entry((unit, id)).or_default().contracts = contracts.len();
                        methods.contracts.insert((unit, id), contracts);
                        methods.readers.entry((unit, id)).or_default();
                    }
                }
            }
        }
        Self::bind_method_sources(effects, &sources);
        let held = effects
            .lock_orders
            .borrow()
            .values()
            .any(|(inputs, _)| inputs.has_held_calls());
        let global_calls = effects.static_initializers.boundary(held);
        let contracts = frontend.db.prechecks.source_contracts.take();
        Self::index_positions(effects, &mut sources, global_calls, &contracts);
        let mut obligations = obligations::Index::capture(effects)?;
        let callees = effects.retained_targets()?;
        let mut callers = HashMap::new();
        let mut caller_counts = HashMap::new();
        for (&reader, targets) in &callees {
            if sources[&reader.0].has_contract(reader.1) {
                obligations.register_root(reader);
            }
            Self::register_targets(&mut callers, &mut caller_counts, reader, targets);
        }
        obligations.retain_contracts(contracts, &sources);
        obligations.index_contract_paths(&callees);
        obligations.retain_summaries(frontend.db.prechecks.source_summaries.take());
        let mut unit_order: HashMap<_, _> = frontend
            .module_graph
            .files
            .iter()
            .enumerate()
            .map(|(index, module)| (module.id, index))
            .collect();
        unit_order.insert(UnitId::ENTRY, unit_order.len());
        let proof_order = if global_calls {
            frontend
                .module_graph
                .files
                .iter()
                .map(|m| m.id)
                .chain([UnitId::ENTRY])
                .collect()
        } else {
            Vec::new()
        };
        let mut fields = fields::Index::capture(effects, &frontend.db.field_writes);
        fields.index_initializers(UnitId::ENTRY, &frontend.program, &effects.flow.borrow());
        for file in &frontend.module_graph.files {
            fields.index_initializers(file.id, &file.program, &effects.flow.borrow());
        }
        let mut demands = templates::DemandOrder::default();
        for (caller, sites) in effects.take_demands(unit_order.keys().copied())? {
            demands.replace(caller, sites, &sources, &unit_order);
        }
        let waits = frontend.db.effects.retained_waits.borrow_mut().take();
        let store = Rc::clone(&artifacts.store);
        frontend.db.retain_body_evaluators(store);
        // Resolution and declarations are frozen in the body environments and
        // the position and dependency indexes. No provider syntax is needed.
        frontend.module_graph.freeze_body_inputs();
        frontend.program.items = Vec::new();
        frontend.program.imports = Vec::new();
        frontend.program.instantiation_types = Vec::new();
        frontend.program.type_uses = Vec::new();
        Ok(Self {
            pending,
            retry_wait,
            verification_owners,
            source_retry,
            outputs,
            frontend,
            environments,
            sources,
            boundaries: HashMap::new(),
            sharing_sites: HashMap::new(),
            changed_bodies: HashMap::new(),
            projections: Vec::new(),
            contextual: Vec::new(),
            retired_instances: Vec::new(),
            imported: None,
            fields,
            obligations,
            demands,
            caller_counts,
            callers,
            diagnostics: Vec::new(),
            proof_errors: Vec::new(),
            import_warnings: Default::default(),
            rejected: None,
            eligibility: Default::default(),
            revision: 0,
            shift: None,
            shifts: Default::default(),
            packages,
            callees,
            proof_order,
            unit_order,
            work: RegionWork::default(),
            attempted: Default::default(),
            waits,
        })
    }

    fn lock_location(
        &self,
        edited: UnitId,
        function: FunctionId,
        shift: source::Shift,
        batch: Option<&batch::Batch>,
    ) -> impl Fn(Option<(FunctionId, Span)>, Span) -> Span {
        move |anchor, mut span| {
            let unit = crate::module::ModuleId(span.file_id.0);
            if let Some(index) = self.sources.get(&unit) {
                if let Some((id, old)) = anchor {
                    if (unit, id) == (edited, function)
                        || batch.is_some_and(|b| b.contains(unit, id))
                    {
                        return span;
                    }
                    index.rebase(id, old, &mut span);
                } else {
                    index.relocate_proof(&mut span);
                }
            }
            if batch.is_some() {
                self.shifts.relocate(&mut span);
            } else if unit == edited {
                shift.relocate(&mut span);
            }
            span
        }
    }

    // Resolve the exact witness recorded by the checker. A propagated
    // summary may compare equal even after the seed moved. No traversal
    // of other callees, matching by old offsets or diagnostic text.
    fn locate_causes(&mut self, candidate: &EffectQueries, proof: &EditProof<'_>) -> Result<()> {
        use super::effects::{EffectWitness, LOCK_EFFECT_WAIT};
        use crate::diagnostics::checking::Origin;
        let roots = std::cell::OnceCell::new();
        for d in self
            .diagnostics
            .iter_mut()
            .flat_map(|batch| &mut batch.items)
        {
            let Origin::WaitCause { owner, label } = d.production.origin else {
                continue;
            };
            let location = &mut d
                .labels
                .get_mut(label)
                .context("missing wait location")?
                .span;
            let unit = crate::module::ModuleId(location.file_id.0);
            let index = self.sources.get(&unit).context("missing wait producer")?;
            let seed = candidate.current_seed(unit, owner);
            let Some(EffectWitness::Lock(w)) =
                seed.as_ref().and_then(|s| s.witness(LOCK_EFFECT_WAIT))
            else {
                anyhow::bail!("missing wait seed for {owner}");
            };
            anyhow::ensure!(w.owner == owner, "mismatched wait producer");
            *location = w.cause.span;
            if unit == proof.unit
                && roots
                    .get_or_init(|| {
                        proof
                            .roots
                            .iter()
                            .copied()
                            .collect::<std::collections::HashSet<_>>()
                    })
                    .contains(&owner)
                || proof
                    .batch
                    .as_ref()
                    .is_some_and(|b| b.contains(unit, owner))
            {
                continue;
            }
            if let Some(anchor) = index.anchor(owner) {
                index.rebase(owner, anchor, location);
            } else {
                index.relocate_proof(location);
            }
            if !self.shifts.is_empty() {
                self.shifts.relocate(location);
            } else if unit == proof.unit {
                proof.shift.relocate(location);
            }
        }
        Ok(())
    }

    // The local and cross-unit proofs share a single staged graph, including
    // the first acquisition in an initially edgeless source unit.
    fn stage_proof(
        &mut self,
        edit: &mut EditProof<'_>,
        staged: &EffectQueries,
    ) -> Option<ProofPatch> {
        let unit = edit.unit;
        let shift = edit.shift;
        let roots = edit.roots;
        let base = &self.frontend.db.effects;
        if let Some(batch) = &edit.batch {
            edit.sites.extend(batch.extra_sites());
        }
        let (call_edit, mut proof_errors) = base.static_initializers.stage_calls(
            unit,
            super::static_init::BodyChange {
                accesses: std::mem::take(&mut edit.accesses),
                producer_order: &|u, owner| {
                    (
                        self.unit_order[&u],
                        self.sources
                            .get(&u)
                            .map_or(usize::MAX, |s| s.producer_order(owner)),
                    )
                },
                roots,
                retired: edit.retired,
                region: &edit.effects.static_initializers,
                providers: edit
                    .providers
                    .additions
                    .iter()
                    .map(|p| {
                        (
                            p.declaration.unit,
                            p.roots.as_slice(),
                            &p.proofs.static_initializers,
                        )
                    })
                    .chain(
                        edit.batch
                            .iter()
                            .flat_map(|batch| batch.ready.iter())
                            .map(|r| (r.unit, r.roots.as_slice(), &r.effects.static_initializers)),
                    )
                    .collect(),
                retired_providers: &edit.providers.retired,
                staged,
                summary: &edit.summary,
            },
            base,
            &self.proof_order,
            self.frontend.db.inputs().target.sync_stack_preemption,
        )?;
        let current_sites: std::collections::HashSet<_> = if proof_errors.is_empty() {
            Default::default()
        } else {
            edit.sites.iter().copied().collect()
        };
        for diagnostic in &mut proof_errors {
            if diagnostic.production.origin == crate::diagnostics::checking::Origin::SharedStatic {
                for label in diagnostic_spans(diagnostic) {
                    if current_sites.contains(label) {
                        continue;
                    }
                    if let Some(source) =
                        self.sources.get(&crate::module::ModuleId(label.file_id.0))
                    {
                        if let Some(&(owner, anchor, location)) = self.sharing_sites.get(label) {
                            *label = location;
                            source.rebase(owner, anchor, label);
                        } else {
                            source.relocate_proof(label);
                        }
                    }
                    if edit.batch.is_some() {
                        self.shifts.relocate(label);
                    } else if label.file_id == unit.file_id() {
                        shift.relocate(label);
                    }
                }
            }
        }
        let id = roots[0];
        let mut lock_edit = HashMap::new();
        {
            let mut fragments = HashMap::<_, Vec<_>>::new();
            fragments.entry(unit).or_default().push((
                roots,
                edit.anchor,
                edit.effects.lock_orders.borrow(),
            ));
            for p in &edit.providers.additions {
                let span = callable_span(&p.declaration.program.items[0]);
                fragments.entry(p.declaration.unit).or_default().push((
                    p.roots.as_slice(),
                    span,
                    p.proofs.lock_orders.borrow(),
                ));
            }
            for r in edit.batch.iter().flat_map(|b| b.ready.iter()) {
                fragments.entry(r.unit).or_default().push((
                    r.roots.as_slice(),
                    r.anchor,
                    r.effects.lock_orders.borrow(),
                ));
            }
            for &u in edit.providers.retired.keys() {
                fragments.entry(u).or_default();
            }
            for &u in fragments.keys() {
                base.prepare_lock_unit(u);
            }
            let locks = base.lock_orders.borrow();
            let mut local_errors = Vec::new();
            for (u, pieces) in fragments {
                let inputs: Vec<_> = pieces
                    .iter()
                    .map(|(ids, span, records)| (*ids, *span, &records[&u].0))
                    .collect();
                let retired = if u == unit {
                    edit.retired
                } else {
                    edit.providers
                        .retired
                        .get(&u)
                        .map_or(&[][..], Vec::as_slice)
                };
                for (_, _, fragment) in &inputs {
                    local_errors.extend_from_slice(fragment.local_errors());
                }
                let changes = locks.get(&u)?.0.stage_calls(&inputs, retired)?;
                if !changes.is_empty() {
                    lock_edit.insert(u, changes);
                }
            }
            let locate = self.lock_location(unit, id, shift, edit.batch.as_deref());
            let aliases = base.lock_aliases.borrow();
            let candidate = crate::semantic::type_checker::lock_order::Candidate::new(
                &locks,
                &aliases,
                &lock_edit,
                !self.pending.is_empty(),
            );
            // Each source pass proves its own locks, even if another unit
            // has type errors. Provider instances only exist in the final pass.
            let mut source_units = std::collections::HashSet::new();
            if self.frontend.db.source_imports_checked {
                source_units.insert(unit);
                source_units.extend(
                    edit.batch
                        .iter()
                        .flat_map(|b| b.ready.iter().map(|r| r.unit)),
                );
            }
            let (mut early, mut build): (Vec<_>, Vec<_>) =
                local_errors.into_iter().partition(|d| {
                    d.primary_span().is_some_and(|s| {
                        source_units.contains(&crate::module::ModuleId(s.file_id.0))
                    })
                });
            for &u in &source_units {
                early.extend(candidate.diagnostics(Some(u), |_, _| None, &locate));
            }
            let order = |d: &Diagnostic| {
                let span = d.primary_span().unwrap_or_else(Span::dummy);
                (
                    self.unit_order
                        .get(&crate::module::ModuleId(span.file_id.0))
                        .copied(),
                    span,
                )
            };
            if early.is_empty() {
                build.sort_by_key(order);
                build.extend(candidate.diagnostics(
                    None,
                    |u, target| base.external_target(u, &target, &locks.get(&u)?.1),
                    &locate,
                ));
                Stage::Build.append(&mut proof_errors, build);
            } else {
                early.sort_by_key(order);
                Stage::LockOrder.append(&mut proof_errors, early);
            }
        }
        let mut patch = ProofPatch {
            call_edit,
            lock_edit,
            errors: proof_errors,
        };
        self.merge_proof(&mut patch);
        Some(patch)
    }

    /// Returns false without publishing anything when a changed declaration or
    /// another analysis boundary requires its structural producer.
    #[cfg(test)]
    pub(crate) fn update_source(&mut self, unit: UnitId, source: String) -> Result<bool> {
        self.apply_source(unit, source, None, &|_| Ok(()))
    }
    fn register_targets(
        callers: &mut HashMap<
            (UnitId, FunctionId),
            std::collections::HashSet<(UnitId, FunctionId)>,
        >,
        counts: &mut HashMap<(UnitId, FunctionId), usize>,
        owner: (UnitId, FunctionId),
        targets: &[(UnitId, FunctionId)],
    ) {
        for &target in targets {
            *counts.entry(target).or_default() += 1;
            callers.entry(target).or_default().insert(owner);
        }
    }

    fn registered_readers(
        &self,
        key: (UnitId, FunctionId),
    ) -> Result<impl Iterator<Item = &(UnitId, FunctionId)>> {
        let readers = self.callers.get(&key);
        anyhow::ensure!(
            readers.map_or(0, std::collections::HashSet::len)
                == self.caller_counts.get(&key).copied().unwrap_or_default(),
            "incomplete effect readers for {}",
            key.1
        );
        Ok(readers.into_iter().flatten())
    }

    fn affected_readers(
        &self,
        unit: UnitId,
        candidate: &EffectQueries,
        changed: std::collections::HashSet<FunctionId>,
        additional: std::collections::HashSet<FunctionId>,
    ) -> Result<std::collections::HashSet<(UnitId, FunctionId)>> {
        let mut readers = std::collections::HashSet::new();
        let mut validations = 0;
        // Ordinary summary changes already include local readers. Additional
        // proof facts can invalidate both local and foreign consumers.
        for (functions, local) in [(changed, false), (additional, true)] {
            for function in functions {
                PublicationReads::check()?;
                if !local && candidate.has_retained_body(unit, function) {
                    readers.insert((unit, function));
                }
                for &reader in self.registered_readers((unit, function))? {
                    PublicationReads::check()?;
                    validations += 1;
                    if local || reader.0 != unit {
                        readers.insert(reader);
                    }
                }
            }
        }
        crate::query_stats::query_cache(|| {
            serde_json::json!({"reader_validation":{"edges":validations,"owners":readers.len()}})
                .to_string()
        });
        Ok(readers)
    }

    fn acceptance(
        &self,
        concrete: Option<(&EffectQueries, &ProofPatch)>,
        validate: &dyn Fn(&Frontend) -> Result<()>,
    ) -> Result<()> {
        PublicationReads::check()?;
        self.eligibility.borrow().require_rechecked(&self.pending)?;
        if !self.verification_owners.is_empty() {
            concrete
                .context("pending verification")?
                .0
                .proofs
                .borrow()
                .require_reissued(&self.verification_owners)?;
        }
        self.eligibility
            .borrow_mut()
            .eligible(self.revision, concrete)?;
        validate(&self.frontend)?;
        Ok(())
    }

    fn publish_outputs(&mut self) -> Result<()> {
        if let Some(scope) = crate::semantic::verification::service::Scope::current() {
            if scope.deferred() {
                // Expansion can now advance to concrete proof producers.
                // Leave the source attempt entirely speculative.
                return Err(check::ResumeProofs.into());
            }
            let single = self.shift.filter(|_| self.shifts.is_empty());
            let moved = self
                .shifts
                .moved()
                .chain(single.and_then(source::Shift::moved));
            let relocate = |span: &mut Span| {
                if let Some(s) = single
                    && s.file == span.file_id
                {
                    s.relocate(span)
                } else {
                    self.shifts.relocate(span)
                }
            };
            let errors = scope.publish_outputs(
                moved,
                |u, name| {
                    let mut span = self
                        .sources
                        .get(&crate::module::ModuleId(u))?
                        .span(FunctionId::free(name))?;
                    relocate(&mut span);
                    Some(span)
                },
                relocate,
            )?;
            for mut error in errors {
                Stage::Contract.stamp(std::slice::from_mut(&mut error), None);
                self.diagnostics.push(BodyDiagnostics {
                    span: error
                        .primary_span()
                        .context("verification artifact owner")?,
                    additive: true,
                    items: vec![error],
                });
            }
        }
        Ok(())
    }

    // Source-only rejection attempts cannot be accepted. Every concrete
    // revision checks all solver contracts, including those in other units.
    fn required_owners(&self) -> &PendingOwners {
        if self.pending.is_empty() {
            &self.verification_owners
        } else {
            &self.pending
        }
    }

    fn begin_edit(&mut self) {
        self.eligibility.borrow_mut().begin(self.revision);
        self.shift = None;
        self.shifts = Default::default();
        self.work = RegionWork::default();
        self.attempted.set((0, 0));
        self.projections.clear();
        self.contextual.clear();
        self.retired_instances.clear();
        self.diagnostics.clear();
        self.proof_errors.clear();
        self.import_warnings = Default::default();
        self.rejected = None;
    }

    // A declaration outside the edited class can impose an obligation on
    // its inherited implementation. Use the resolved cold relation, moving
    // labels through both the accepted prefix index and this candidate.
    fn bind_method_sources(
        effects: &crate::compiler_db::effects::EffectQueries,
        sources: &HashMap<UnitId, source::SourceIndex>,
    ) {
        let mut methods = effects.methods.borrow_mut();
        let injected = &methods.injected.clone();
        for (key, owner) in &mut methods.owners {
            let id = injected.get(key).copied().unwrap_or(owner.source);
            let source = if let Some(receiver) = id.owner() {
                FunctionId::synthetic_method(
                    crate::semantic::ids::TypeId::local(crate::semantic::ids::source_name(
                        &receiver,
                    )),
                    id.name(),
                    id.synthetic_kind(),
                )
            } else {
                templates::source_id(id)
            };
            owner.source = source;
            if let Some(body) = sources
                .get(&owner.unit)
                .and_then(|s| s.body_identity(source))
            {
                owner.body = body;
            }
        }
    }

    fn fragment_queries(
        &self,
        previous: &Rc<EffectQueries>,
        unit: UnitId,
        program: &Program,
    ) -> Result<Rc<EffectQueries>> {
        let result = Rc::new(EffectQueries::region(previous));
        let base = &self.frontend.db.effects;
        let declarations = base.methods.borrow();
        let mut fragment = result.methods.borrow_mut();
        let mut ids = Vec::new();
        let mut origins = HashMap::new();
        for item in &program.items {
            match item {
                Item::Class(c) => {
                    for m in &c.methods {
                        let id = FunctionId::method(
                            crate::semantic::ids::TypeId::local(&c.name),
                            &m.name,
                        );
                        if c.type_params.is_empty()
                            && !base.has_retained_body(unit, id)
                            && (c.base_class.is_some() || !c.implements.is_empty())
                        {
                            return Err(eligibility::unavailable(
                                "unindexed receiver dispatch membership",
                            ));
                        }
                        origins.insert(id, crate::module::ModuleId(m.span.file_id.0));
                        ids.push(id);
                    }
                }
                Item::Interface(_) => {
                    let id = instance_key(item).0;
                    ids.push(id);
                    let receivers = declarations.defaults.get(&(unit, id)).ok_or_else(|| {
                        eligibility::unavailable("missing default implementation ownership")
                    })?;
                    ids.extend(receivers);
                    fragment.defaults.insert((unit, id), receivers.clone());
                }
                _ => {}
            }
        }
        let key_for = |id| {
            if declarations.owners.contains_key(&(unit, id)) {
                return (unit, id);
            }
            let source = templates::source_id(id);
            let origin = origins.get(&id).copied().unwrap_or(unit);
            if self
                .sources
                .get(&origin)
                .and_then(|s| s.body_identity(source))
                .is_some()
            {
                (origin, source)
            } else {
                (unit, id)
            }
        };
        let mut pending = ids.clone();
        while let Some(id) = pending.pop() {
            declarations.require(key_for(id))?;
            let readers = declarations
                .readers
                .get(&key_for(id))
                .ok_or_else(|| anyhow::anyhow!("semantic evidence unavailable: missing dispatch dependency evidence for {id} (declaration {})", key_for(id).1))?;
            for &join in readers {
                if let std::collections::hash_map::Entry::Vacant(entry) =
                    fragment.joins.entry((unit, join))
                {
                    let targets = declarations
                        .joins
                        .get(&(unit, join))
                        .ok_or_else(|| eligibility::unavailable("missing dispatch membership"))?;
                    entry.insert(targets.clone());
                    pending.push(join);
                }
            }
        }
        fragment.indexed = true;
        for &id in &ids {
            if let Some(&target) = declarations.injected.get(&(unit, id)) {
                fragment.joins.insert((unit, id), vec![target]);
            }
            {
                let key = key_for(id);
                let owner = declarations.owners.get(&key).ok_or_else(|| {
                    eligibility::unavailable("missing method declaration identity")
                })?;
                let actual = self
                    .sources
                    .get(&owner.unit)
                    .and_then(|source| source.body_identity(owner.source))
                    .ok_or_else(|| eligibility::unavailable("missing method declaration owner"))?;
                anyhow::ensure!(owner.body == actual, "stale method declaration identity");
                let contracts = declarations.contracts.get(&key).ok_or_else(|| {
                    eligibility::unavailable("missing resolved method obligations")
                })?;
                let mut selected = contracts.clone();
                for c in &mut selected {
                    let source = self
                        .sources
                        .get(&crate::module::ModuleId(c.span.file_id.0))
                        .ok_or_else(|| {
                            eligibility::unavailable("missing contract source mapping")
                        })?;
                    source.relocate_proof(&mut c.span);
                    if !self.shifts.is_empty() {
                        self.shifts.relocate(&mut c.span);
                    } else if let Some(shift) = self.shift
                        && c.span.file_id == shift.file
                    {
                        shift.relocate(&mut c.span);
                    }
                }
                fragment.contracts.insert((unit, id), selected);
            }
        }
        if !ids.is_empty() {
            crate::query_stats::query_cache(|| {
                serde_json::json!({"method_contracts":{"lookups":ids.len(),"obligations":fragment.contracts.values().map(Vec::len).sum::<usize>()}}).to_string()
            });
        }
        drop(fragment);
        Ok(result)
    }

    fn expand_instances(
        &self,
        unit: UnitId,
        edit: &mut source::Edit,
        failed_waits: &mut Option<crate::semantic::permanent_wait::RetainedWaits>,
    ) -> Result<Option<BodyDiagnostics>> {
        if !edit.generics.is_empty()
            || self.sources[&unit]
                .templates
                .as_ref()
                .is_some_and(|t| t.has_receiver(&edit.program))
        {
            crate::query_stats::query_cache(|| {
                serde_json::json!({"template_region":{
                    "bodies":edit.program.items.len(),"names":edit.generics.len()
                }})
                .to_string()
            });
            let mut checker = self.environments[&unit].body_region(
                self.fragment_queries(&self.frontend.db.effects, unit, &edit.program)?,
                unit,
            );
            self.sources[&unit]
                .templates
                .as_ref()
                .context("generic declaration scope")?
                .expand(&mut checker, edit, &self.sources)?;
            checker.finish_body_queries()?;
            let failed = has_errors(&checker.errors);
            self.eligibility.borrow_mut().declaration();
            if !failed && self.pending.contains_key(&unit) {
                self.eligibility
                    .borrow_mut()
                    .template(unit, self.sources[&unit].source_id(edit));
            }
            // An ownership failure can abort expansion with usable call
            // and type facts. Preserve them for the final wait proof even
            // though this body will not enter the concrete reader queue.
            if failed && unit == UnitId::ENTRY && Stage::permits_wait(&checker.errors) {
                for item in &edit.program.items {
                    if let Item::Function(f) = item
                        && f.type_params.is_empty()
                    {
                        if failed_waits.is_none() {
                            *failed_waits = self.waits.clone();
                        }
                        let waits = failed_waits.as_mut().context("missing loan wait proof")?;
                        waits.reserve(&f.name);
                        waits.update(
                            f,
                            &checker.expr_types,
                            &checker.static_call_classes,
                            &checker.builtin_calls,
                            &checker.analysis_calls,
                        );
                    }
                }
            }
            let mut seen = crate::diagnostics::diagnostic::SourceDiagnosticSet::default();
            let items = checker
                .errors
                .iter()
                .filter_map(|d| seen.insert(d, &self.packages))
                .map(|mut d| {
                    d.production.early_only = true;
                    d.production.final_only = false;
                    d
                })
                .collect();
            if failed
                || edit.abstract_rejected
                || matches!(&edit.program.items[0],Item::Function(f) if !f.type_params.is_empty())
                || matches!(&edit.program.items[0],Item::Class(c) if !c.type_params.is_empty())
                || matches!(&edit.program.items[0],Item::Interface(i) if !i.type_params.is_empty())
            {
                let index = &self.sources[&unit];
                let span = index
                    .span(index.id(edit))
                    .context("template source owner")?;
                return Ok(Some(BodyDiagnostics {
                    additive: false,
                    span,
                    items,
                }));
            }
            // Expansion supplies signatures for all imports. An already
            // active provider contributes a use, not an activation.
            edit.foreign.retain(|d| {
                !self
                    .frontend
                    .db
                    .effects
                    .has_retained_body(d.unit, instance_key(&d.program.items[0]).0)
            });
            edit.early = Some(items);
        }
        Ok(None)
    }

    fn prior_boundary(
        &self,
        unit: UnitId,
        id: FunctionId,
    ) -> Result<std::borrow::Cow<'_, RegionBoundary>> {
        if let Some(value) = self.boundaries.get(&(unit, id)) {
            return Ok(std::borrow::Cow::Borrowed(value));
        }
        let record = self
            .retained_body(unit, id)?
            .context("missing declaration body")?;
        Ok(std::borrow::Cow::Owned(RegionBoundary::new(
            &record.typed,
            &record.children,
            &record.program,
            None,
        )))
    }

    fn instance_records(
        &self,
        unit: UnitId,
        region: &BodyRegion,
    ) -> Result<Vec<((UnitId, FunctionId), Bytes)>> {
        // A shared template has one source range but one immutable record
        // per instance. Stage every member in the same proof delta.
        let mut peers = Vec::new();
        for item in region.program.items.iter().skip(1) {
            let (peer, body) = instance_key(item);
            let program = Program::single_item(item.clone());
            let typed = region.bodies.read(body)?;
            let children = nested_bodies(&region.bodies, &typed)?;
            peers.push((
                (unit, peer),
                Bytes::from(serde_json::to_vec(&(&program, typed, children))?),
            ));
        }
        Ok(peers)
    }

    fn abandoned_instances(
        &self,
        replaced: &HashMap<(UnitId, FunctionId), &[(UnitId, FunctionId)]>,
        live: &std::collections::HashSet<(UnitId, FunctionId)>,
    ) -> Result<std::collections::HashSet<(UnitId, FunctionId)>> {
        // Traverse only abandoned instantiations. A cycle loses its last
        // reference as a group, so an incoming count alone is insufficient.
        let edges = |key| self.callees.get(&key).into_iter().flatten().copied();
        let mut pending: Vec<_> = replaced.keys().flat_map(|key| edges(*key)).collect();
        let mut affected = std::collections::HashSet::new();
        let mut visits = 0;
        while let Some(key @ (u, id)) = pending.pop() {
            visits += 1;
            if live.contains(&key)
                || !self
                    .sources
                    .get(&u)
                    .and_then(|s| s.templates.as_ref())
                    .is_some_and(|scope| scope.shell(id).is_some() || scope.method(id).is_some())
                || !affected.insert(key)
            {
                continue;
            }
            // Old edges of edited members were already seeded above.
            if !replaced.contains_key(&key) {
                pending.extend(edges(key));
            }
        }
        // Editing a generic does not itself keep it alive. Only new edges
        // from surviving callers can rescue an otherwise abandoned cycle.
        for (key, targets) in replaced {
            if !affected.contains(key) && specialized(key.1) {
                pending.extend(targets.iter().copied().filter(|k| affected.contains(k)));
            }
        }
        for &key in &affected {
            if self.registered_readers(key)?.any(|caller| {
                visits += 1;
                !(replaced.contains_key(caller) || affected.contains(caller))
            }) {
                pending.push(key);
            }
        }
        while let Some(key) = pending.pop() {
            visits += 1;
            if affected.remove(&key) {
                if let Some(targets) = replaced.get(&key) {
                    pending.extend(targets.iter().copied());
                } else {
                    pending.extend(edges(key));
                }
            }
        }
        crate::query_stats::query_cache(|| {
            serde_json::json!({"specialization_edges":visits,"retired_instances":affected.len()})
                .to_string()
        });
        Ok(affected)
    }

    fn retire_instances(
        &self,
        unit: UnitId,
        edit: &mut source::Edit,
        targets: &[super::effects::resident::RegionEdges],
        retired: &mut Vec<FunctionId>,
        providers: &mut ProviderPatch,
        work: &mut RegionWork,
    ) -> Result<()> {
        if self.sources[&unit].templates.is_none() {
            return Ok(());
        }
        let replaced: HashMap<_, _> = targets
            .iter()
            .filter(|(owner, edges)| {
                self.callees
                    .get(&(unit, *owner))
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                    != edges
            })
            .map(|(owner, edges)| ((unit, *owner), edges.as_slice()))
            .chain(retired.iter().map(|&id| ((unit, id), &[][..])))
            .collect();
        if replaced.is_empty() {
            return Ok(());
        }
        let live: std::collections::HashSet<_> = targets
            .iter()
            .filter(|(owner, _)| !specialized(*owner))
            .chain(providers.additions.iter().flat_map(|a| &a.targets))
            .flat_map(|(_, edges)| edges.iter().copied())
            .collect();
        let affected = self.abandoned_instances(&replaced, &live)?;
        for (u, id) in affected {
            // Removing an input after discovery would leave the other
            // consumers solved against the retiring instance.
            if self.frontend.db.effects.flow.borrow().has_owner((u, id)) {
                return Err(topology_change("retired callable supplier"));
            }
            if u == unit {
                edit.retired.push(id);
                retired.push(id);
            } else {
                providers.retired.entry(u).or_default().push(id);
            }
        }
        if !providers.retired.is_empty()
            && Rc::ptr_eq(&providers.effects, &self.frontend.db.effects)
        {
            providers.effects = Rc::new(EffectQueries::region(&self.frontend.db.effects));
        }
        for (&u, ids) in &providers.retired {
            providers.effects.inherit_retained_unit(u)?;
            let mut equations = ids.clone();
            if let Some(scope) = self.sources[&u].templates.as_ref() {
                for ctor in scope.retired_constructors(ids) {
                    let key = (u, ctor);
                    if !live.contains(&key)
                        && self
                            .registered_readers(key)?
                            .all(|caller| replaced.contains_key(caller))
                    {
                        equations.push(ctor);
                    }
                }
            }
            let delta = providers
                .effects
                .replace_region(u, &[], &providers.effects, &equations)?;
            work.compared += delta.compared;
            work.recomputed += delta.recomputed;
            providers.effects.accept_region(delta);
        }
        Ok(())
    }
    fn commit_inventory(
        &mut self,
        unit: UnitId,
        definitions: Definitions,
        retired: Vec<FunctionId>,
    ) {
        for info in definitions.classes {
            self.environments
                .get_mut(&unit)
                .expect("checked declaration environment")
                .symbols
                .define_class(info.name.clone(), info);
        }
        for (name, info) in definitions.functions {
            self.environments
                .get_mut(&unit)
                .expect("checked declaration environment")
                .symbols
                .define_func(name, info);
        }
        for gone in retired {
            self.replace_targets((unit, gone), Vec::new());
            self.demands
                .replace((unit, gone), Vec::new(), &self.sources, &self.unit_order);
            self.fields.retire(unit, gone);
            self.frontend.db.effects.retire_callable(unit, gone);
            if gone.owner().is_none()
                && !gone.is_lambda()
                && let Some(all) = self.imported.as_mut()
                && let Some(names) = all.get_mut(&unit)
            {
                names.remove(gone.name().as_ref());
                if names.is_empty() {
                    all.remove(&unit);
                }
            }
            if !gone.is_lambda() {
                let symbols = &mut self
                    .environments
                    .get_mut(&unit)
                    .expect("checked declaration environment")
                    .symbols;
                if let Some(owner) = gone.owner() {
                    if self.sources[&unit]
                        .templates
                        .as_ref()
                        .is_some_and(|t| !t.receivers.contains_key(owner.as_ref()))
                    {
                        symbols
                            .classes
                            .remove(&crate::semantic::ids::TypeId::local(owner));
                    }
                } else {
                    symbols.functions.remove(&gone);
                }
                self.changed_bodies.remove(&(unit, gone));
                self.boundaries.remove(&(unit, gone));
                self.retired_instances.push((unit, gone));
            }
        }
    }
    fn stage_providers(
        &self,
        mut foreign: Vec<templates::Foreign>,
        fields: &mut fields::Patch,
        provider_work: &mut RegionWork,
    ) -> Result<ProviderPatch> {
        let mut additions = Vec::new();
        let mut diagnostics = Vec::new();
        let mut signatures = self.imported.clone();
        let mut definitions = Vec::new();
        let mut previous = Rc::clone(&self.frontend.db.effects);
        if !foreign.is_empty() {
            let overlay = Rc::new(EffectQueries::region(&previous));
            while let Some(mut declaration) = foreign.pop() {
                let provider = declaration.unit;
                let key = instance_key(&declaration.program.items[0]).0;
                if overlay.has_retained_body(provider, key) {
                    continue;
                }
                if (!declaration.names.is_empty() || declaration.signature.is_some())
                    && let Some(scope) = self.sources[&provider].templates.as_ref()
                {
                    let mut checker = self.environments[&provider]
                        .body_region(Rc::new(EffectQueries::region(&overlay)), provider);
                    let children =
                        scope.expand_provider(&mut checker, &self.sources, &mut declaration)?;
                    checker.finish_body_queries()?;
                    if !children.is_empty() {
                        foreign.push(declaration);
                        foreign.extend(children);
                        continue;
                    }
                }
                let mut result = self.evaluate_tree(
                    provider,
                    declaration.program,
                    &overlay,
                    BodySeed::Fresh,
                    &signatures,
                )?;
                provider_work.bodies += result.body_checks;
                provider_work.regions += 1;
                let roots = result.roots(key);
                if roots
                    .iter()
                    .any(|&id| result.effects.flow.borrow().has_owner((provider, id)))
                {
                    return Err(topology_change(
                        "provider specialization with callable flow",
                    ));
                }
                let targets = result.effects.region_callees(provider, &roots)?;
                if !result.diagnostics.is_empty() {
                    // The declaration already contributed its abstract stream.
                    // A new instance adds final producers without replacing it.
                    let mut batch = result.take_diagnostics(result.origin());
                    for d in &mut batch.items {
                        d.production.final_only = true;
                    }
                    batch.additive = true;
                    diagnostics.push(batch);
                }
                for item in &result.program.items {
                    let Item::Function(f) = item else { continue };
                    let info = result
                        .checker
                        .symbols
                        .lookup_func(&f.name)
                        .context("imported instance signature")?;
                    let info = Rc::new(info.clone());
                    signatures
                        .get_or_insert_default()
                        .entry(provider)
                        .or_default()
                        .insert(f.name.clone(), info.clone());
                    definitions.push((provider, f.name.clone(), info));
                }
                fields.observe(provider, &roots, &result.effects)?;

                if overlay.inherit_retained_unit(provider).is_ok() {
                    // As in the cold declaration inventory, an implicit
                    // constructor owns an empty effect equation. It has no
                    // body, purity proof or loan record of its own.
                    let mut equations = roots.clone();
                    for (name, (class, _)) in &declaration.receivers {
                        if class.constructors.is_empty() {
                            let ctor = FunctionId::method(
                                crate::semantic::ids::TypeId::local(name),
                                "init",
                            );
                            if overlay.effect_capabilities(provider, ctor).is_none() {
                                equations.push(ctor);
                            }
                        }
                    }
                    let delta = overlay.region_delta(provider, &equations, &result.effects)?;
                    provider_work.compared += delta.compared;
                    provider_work.recomputed += delta.recomputed;
                    overlay.accept_region(delta);
                    if result.effects.proofs.borrow().issued() {
                        return Err(topology_change("provider verification ownership"));
                    }
                    overlay.accept_region_facts(provider, &roots, &result.effects)?;
                } else {
                    anyhow::ensure!(
                        previous.empty_provider(provider),
                        "missing retained provider facts"
                    );
                    overlay.publish_candidate(&result.effects);
                }
                let capture = result
                    .effects
                    .analysis
                    .borrow_mut()
                    .take()
                    .and_then(|mut a| a.remove(&provider));

                let mut records = self.instance_records(provider, &result)?;
                records.push(((provider, key), result.replacement()?));
                declaration.program = result.program;
                additions.push(ProviderInstance {
                    proofs: Rc::clone(&result.effects),
                    roots,
                    demands: result.effects.take_demands([provider])?,
                    declaration,
                    records,
                    capture,
                    targets,
                });
            }
            previous = overlay;
        }
        Ok(ProviderPatch {
            effects: previous,
            signatures,
            definitions,
            additions,
            diagnostics,
            retired: Default::default(),
        })
    }

    fn commit_providers(&mut self, patch: ProviderPatch) {
        // Provider equations were published under the final candidate's
        // shared flow and value roots at the acceptance gate.
        self.imported = patch.signatures;
        for (provider, ids) in patch.retired {
            let source = self.sources.get_mut(&provider).expect("provider source");
            source.update_instances(&[], Default::default(), Default::default(), &ids);
            self.commit_inventory(provider, Definitions::default(), ids);
        }
        let mut projections = Vec::new();
        for ProviderInstance {
            demands,
            declaration,
            records,
            capture,
            targets,
            ..
        } in patch.additions
        {
            let templates::Foreign {
                unit,
                program,
                added,
                receivers,
                ..
            } = declaration;
            self.sources
                .get_mut(&unit)
                .expect("provider source")
                .update_instances(&program.items, added, receivers, &[]);
            self.changed_bodies.extend(records);
            for (caller, sites) in demands {
                self.demands
                    .replace(caller, sites, &self.sources, &self.unit_order);
            }
            for (owner, edges) in targets {
                self.replace_targets((unit, owner), edges);
            }
            if let Some(capture) = capture {
                projections.push(Some((unit, program, capture)));
            }
        }
        for (unit, name, info) in patch.definitions {
            self.environments
                .get_mut(&unit)
                .expect("provider environment")
                .symbols
                .define_func(name, info.as_ref().clone());
        }
        self.projections.splice(..0, projections);
    }

    // Only forwarding bodies need a discovery pass. Evaluate them against
    // the candidate counts, with their immutable typed records. The final
    // joint solve below checks the complete affected slice (including cycles)
    // before any contract, startup, sharing or lock decision is published.
    fn forward_values(
        &self,
        unit: UnitId,
        first: Vec<FunctionId>,
        roots: &[FunctionId],
        region: &BodyRegion,
        providers: &ProviderPatch,
        lexical: &std::collections::HashSet<FunctionId>,
    ) -> Result<FlowReaders> {
        let overlay = Rc::new(EffectQueries::region(&providers.effects));
        overlay.flow.replace(region.effects.flow.borrow().clone());
        let mut feedback = false;
        let mut pending = std::collections::VecDeque::from(first);
        let mut queued: std::collections::HashSet<_> = pending.iter().copied().collect();
        let mut sources = HashMap::new();
        let mut initializers = std::collections::BTreeSet::new();
        let mut processed: std::collections::HashSet<_> = roots.iter().copied().collect();
        let changed_ports = roots.iter().any(|&id| {
            self.frontend
                .db
                .effects
                .flow
                .borrow()
                .changed_owner(&region.effects.flow.borrow(), (unit, id))
        });
        while let Some(reader) = pending.pop_front() {
            PublicationReads::check()?;
            queued.remove(&reader);
            if changed_ports
                && (specialized(reader) || self.frontend.db.effects.is_recursive(unit, reader))
            {
                return Err(topology_change(
                    "specialized or recursive callback consumer",
                ));
            }
            processed.insert(reader);
            let key = (unit, reader);
            let probe = if let Some(shell) = self.fields.initializer(key) {
                initializers.insert(reader);
                let store = self
                    .frontend
                    .module_graph
                    .artifacts
                    .as_ref()
                    .context("flow initializer")?;
                let program = store.hydrate(&shell, unit.file_id())?.into_inner();
                crate::query_stats::query_cache(|| {
                    r#"{"resident_restore":{"records":1,"source":"flow_initializer"}}"#.to_string()
                });
                self.evaluate_with(unit, program, &overlay, None)?.effects
            } else {
                if let std::collections::hash_map::Entry::Vacant(entry) = sources.entry(reader) {
                    entry.insert(
                        self.retained_body(unit, reader)?
                            .context("callback reader")?,
                    );
                }
                if !overlay.flow.borrow().forwards(key) {
                    continue;
                }
                let source = &sources[&reader];
                let probe = Rc::new(EffectQueries::region(&overlay));
                crate::semantic::function_flow::resident::replay(
                    unit,
                    &source.program,
                    &source.typed,
                    &source.children,
                    &probe,
                );
                probe
            };
            let next = probe.flow.borrow();
            let mut prior = overlay.flow.borrow_mut();
            if prior.storage_exposed(unit) != next.storage_exposed(unit) {
                return Err(topology_change("forwarded storage visibility"));
            }
            let readers = prior.consumers(unit, &next, &[reader], lexical)?;
            prior.replace(key, Some(&next));
            for downstream in readers {
                if processed.contains(&downstream) && !initializers.contains(&downstream) {
                    // A result or storage edge returns to an earlier reader.
                    // Solve this group together from its external inputs instead
                    // of circulating withdrawn facts around a recursive path.
                    feedback = true;
                } else if queued.insert(downstream) {
                    pending.push_back(downstream);
                }
            }
        }
        Ok(FlowReaders {
            feedback,
            sources,
            initializers: initializers.into_iter().collect(),
            overlay,
        })
    }

    fn evaluate_edit(
        &self,
        unit: UnitId,
        edit: &mut source::Edit,
        providers: &ProviderPatch,
        typed: Option<&TypedBody>,
    ) -> Result<EditedRegion> {
        let id = self.sources[&unit].id(edit);
        let mut region = self.evaluate_tree(
            unit,
            edit.program.clone(),
            &providers.effects,
            BodySeed::inherited(typed, &[]),
            &providers.signatures,
        )?;
        let mut roots = region.roots(id);
        {
            let old = self.frontend.db.effects.flow.borrow();
            let next = region.effects.flow.borrow();
            if next.missing_flow_inventory(unit, &roots) {
                return Err(topology_change("first use of unobserved callable ports"));
            }
            if old.storage_exposed(unit) != next.storage_exposed(unit) {
                return Err(topology_change("callback storage visibility"));
            }
            if !self.shifts.is_empty()
                && roots.iter().any(|&id| old.changed_owner(&next, (unit, id)))
            {
                return Err(topology_change("combined callable contributions"));
            }
            let demands = region.effects.instance_sites.borrow();
            for &root in &roots {
                let key = (unit, root);
                if specialized(root) && old.changed_owner(&next, key)
                    || demands.get(&key).into_iter().flatten().any(|&(target, _)| {
                        !self.demands.active(target)
                            && (old.has_owner(target) || next.has_owner(target))
                    })
                {
                    return Err(topology_change("specialization callable flow"));
                }
            }
        }
        let changed = region
            .effects
            .changed_lexical_targets(unit, &roots, edit.first_change);
        let mut first = self.frontend.db.effects.flow.borrow().consumers(
            unit,
            &region.effects.flow.borrow(),
            &roots,
            &changed,
        )?;
        let mut consumers = Vec::new();
        let mut initializers = std::collections::BTreeSet::new();
        while !first.is_empty() {
            let FlowReaders {
                feedback,
                mut sources,
                initializers: updated,
                overlay: previous,
            } = self.forward_values(unit, first, &roots, &region, providers, &changed)?;
            initializers.extend(updated);
            if sources.is_empty() && !feedback {
                region.effects.flow.replace(previous.flow.borrow().clone());
                break;
            }
            edit.source_imports
                .get_or_insert_with(|| region.checker.take_region_imports());
            let mut program = region.program.clone();
            let owner = region.bodies.read(callable_block(&region.program).id)?;
            let mut children = nested_bodies(&region.bodies, &owner)?;
            for item in region.program.items.iter().skip(1) {
                let (_, body) = instance_key(item);
                let typed = region.bodies.read(body)?;
                children.extend(nested_bodies(&region.bodies, &typed)?);
                children.push((body, typed));
            }
            // A stable lexical argument can move or change its summary. The
            // source projection also needs the surviving specialization that
            // supplied its indirect-call evidence in the cold producer.
            let selected = self.demands.selected(
                sources
                    .keys()
                    .filter(|&&id| specialized(id))
                    .map(|&id| (unit, id)),
            );
            let local: std::collections::HashSet<_> = roots.iter().copied().collect();
            for &owner in selected.values() {
                if !local.contains(&owner)
                    && let std::collections::hash_map::Entry::Vacant(entry) = sources.entry(owner)
                {
                    entry.insert(
                        self.retained_body(unit, owner)?
                            .context("specialization evidence owner")?,
                    );
                }
            }
            let mut readers = Vec::with_capacity(sources.len());
            for (reader, source) in sources {
                let old = callable_span(&source.program.items[0]);
                let mut current = self.sources[&unit].span(reader).context("callback span")?;
                if self.shifts.is_empty() {
                    edit.shift.relocate(&mut current);
                } else {
                    self.shifts.relocate(&mut current);
                }
                let body = if current == old {
                    children.push((callable_block(&source.program).id, source.typed));
                    children.extend(source.children);
                    source.program
                } else {
                    source::move_owner(&source.program, old, current)
                        .context("callback relocation")?
                };
                let last = !selected.is_empty()
                    && selected.get(&(unit, templates::source_id(reader))) == Some(&reader);
                readers.push((current.start, last, reader, body));
            }
            readers.sort_by_key(|(start, last, id, _)| (*start, *last, *id));
            for (_, _, reader, body) in readers {
                consumers.push(reader);
                program.items.extend(body.items);
                program.imports.extend(body.imports);
                program.instantiation_types.extend(body.instantiation_types);
                program.type_uses.extend(body.type_uses);
            }
            program.imports.sort_by_key(|i| i.span.start);
            program.imports.dedup_by_key(|i| i.span.start);
            let mut joint = self.evaluate_tree(
                unit,
                program,
                &previous,
                BodySeed::Typed {
                    root: &owner,
                    staged: Some(region.bodies.index()),
                    children: &children,
                },
                &providers.signatures,
            )?;
            if joint.effects.flow.borrow().storage_exposed(unit)
                != self.frontend.db.effects.flow.borrow().storage_exposed(unit)
            {
                return Err(topology_change("joint storage visibility"));
            }
            joint.body_checks += region.body_checks;
            joint.serialized_bytes += region.serialized_bytes;
            region = joint;

            roots = region.roots(id);
            if !feedback {
                break;
            }
            // Compare the converged component with the provisional writes.
            // Only newly changed ports outside this group can grow the slice.
            first = previous.flow.borrow().consumers(
                unit,
                &region.effects.flow.borrow(),
                &roots,
                &Default::default(),
            )?;
        }
        let targets = region.effects.region_callees(unit, &roots)?;
        if let Some(mut early) = edit.early.take() {
            let concrete: std::collections::HashSet<_> = edit
                .program
                .items
                .iter()
                .map(|i| instance_key(i).0)
                .collect();
            for d in &mut region.diagnostics {
                if d.production
                    .callable
                    .is_none_or(|id| concrete.contains(&id))
                {
                    d.production.final_only = d.severity != crate::diagnostics::Severity::Error;
                }
            }
            early.append(&mut region.diagnostics);
            region.diagnostics = early;
        }
        Ok(EditedRegion {
            region,
            roots,
            targets,
            consumers,
            initializers: initializers.into_iter().collect(),
        })
    }

    fn merge_proof(&mut self, proof: &mut ProofPatch) {
        let (local, build) = std::mem::take(&mut proof.errors)
            .into_iter()
            .partition::<Vec<_>, _>(|d| d.production.stage == Stage::LockOrder);
        // A batch can fail in several source units. Use the proof's
        // producer for phase suppression and import visibility in each.
        for diagnostic in local {
            let span = diagnostic.primary_span().expect("lock witness");
            self.diagnostics.push(BodyDiagnostics {
                additive: true,
                span,
                items: vec![diagnostic],
            });
        }
        // Build-wide proofs are visible only after every unit has passed
        // checking. A changed reader can still fail its local contract.
        self.proof_errors = build;
    }

    fn validate_marker_contracts(
        &mut self,
        unit: UnitId,
        shift: source::Shift,
        field_patch: &fields::Patch,
    ) -> Result<()> {
        // An interface Sync contract reads the same fields even when
        // the class is never used by a task in this build.
        let mut headers = Vec::new();
        for &(provider, receiver) in &field_patch.contracts {
            let name = receiver.name();
            let env = &self.environments[&provider];
            let span = env
                .symbols
                .lookup_class(&name)
                .context("marker contract owner")?
                .declaration_span;
            headers.push((self.unit_order[&provider], span.start, provider, name, span));
        }
        headers.sort_unstable_by_key(|h| (h.0, h.1));
        for (_, _, provider, name, span) in headers {
            let mut checker = self.environments[&provider].body_region(
                Rc::new(EffectQueries::region(&self.frontend.db.effects)),
                provider,
            );
            checker.check_marker_declaration(&name, span);
            checker.finish_body_queries()?;
            if !checker.errors.is_empty() {
                for diagnostic in &mut checker.errors {
                    for label in diagnostic_spans(diagnostic) {
                        if let Some(index) =
                            self.sources.get(&crate::module::ModuleId(label.file_id.0))
                        {
                            index.relocate_proof(label);
                        }
                        if !self.shifts.is_empty() {
                            self.shifts.relocate(label);
                        } else if label.file_id == unit.file_id() {
                            shift.relocate(label);
                        }
                    }
                }
                self.diagnostics.push(BodyDiagnostics {
                    additive: false,
                    span,
                    items: checker.errors,
                });
            }
        }
        Ok(())
    }
    fn install_producer_evidence(
        unit: UnitId,
        id: FunctionId,
        region: &BodyRegion,
        delta: &super::effects::resident::RegionDelta,
        seed: &crate::semantic::effects::EffectSummary<super::effects::EffectWitness>,
        summary: &crate::semantic::effects::EffectSummary<super::effects::EffectWitness>,
    ) -> Result<()> {
        // The producer saw the entire unit. Use its local witnesses and
        // closed effect bits only after validating the candidate effect solution.
        anyhow::ensure!(
            delta.matches(id, seed, summary),
            "incompatible effect solution"
        );
        let mut analysis = region.effects.analysis.borrow_mut();
        let capture = analysis
            .as_mut()
            .and_then(|units| units.get_mut(&unit))
            .context("missing projected body")?;
        crate::ai::effect_cache::resident::install_evidence(capture, id, seed, summary);
        Ok(())
    }
    fn collect_diagnostics(
        &mut self,
        unit: UnitId,
        span: Span,
        region: &mut BodyRegion,
        consumers: &[FunctionId],
    ) {
        // The joint solve emits one ordered stream. Invalidate the old
        // contributions even for consumers that have become silent.
        let indexed = &self.sources[&unit];
        region.diagnostic_slot = Some(self.diagnostics.len());
        self.diagnostics.push(region.take_diagnostics(span));
        for &consumer in consumers {
            if let Some(span) = indexed.span(consumer) {
                self.diagnostics.push(BodyDiagnostics {
                    span,
                    additive: false,
                    items: Vec::new(),
                });
            }
        }
    }

    fn apply_source(
        &mut self,
        unit: UnitId,
        source: String,
        import: Option<transfer::Body>,
        validate: &dyn Fn(&Frontend) -> Result<()>,
    ) -> Result<bool> {
        self.apply_sources(&mut [(unit, source)], import, validate)
    }
    fn apply_sources(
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
            && let Err(error) = validate(&self.frontend)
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
            return result;
        }
        let outcome = self
            .eligibility
            .borrow()
            .outcome(result, self.rejected.is_some());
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
    fn apply_sources_inner(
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

    fn diagnose_waits(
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

    fn record_writes(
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

    fn apply_candidate(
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
        } = self.evaluate_edit(unit, &mut edit, &providers, imported.as_ref().map(|t| &t.0))?;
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

    fn accept_edit(&mut self, unit: UnitId, edit: source::Edit) {
        self.sources
            .get_mut(&unit)
            .expect("indexed source")
            .accept(edit);
    }

    fn replace_targets(&mut self, key: (UnitId, FunctionId), targets: Vec<(UnitId, FunctionId)>) {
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

    fn retained_body(&self, unit: UnitId, id: FunctionId) -> Result<Option<RetainedBody>> {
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

    fn group_program(
        &self,
        unit: UnitId,
        functions: &[FunctionId],
        change: Option<(UnitId, &source::Edit)>,
        batch: Option<&batch::Batch>,
        witnesses: Option<&crate::semantic::verification::modular::World>,
    ) -> Option<Program> {
        let mut group = Program {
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
    fn witness_diagnostics(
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

    fn field_readers(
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
    fn evaluate_reader(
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
    fn revisit_candidate(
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

    fn cycle_region(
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
    fn update_dependents(
        &mut self,
        id: FunctionId,
        mut edit: source::Edit,
        root: BodyRegion,
        initial: (
            Option<RegionBoundary>,
            super::effects::resident::RegionDelta,
        ),
        proof: &mut EditProof<'_>,
        validate: &dyn Fn(&Frontend) -> Result<()>,
    ) -> Result<bool> {
        let unit = proof.unit;
        let edited_unit = unit;
        let edited_id = id;
        let (boundary, delta) = initial;
        let mut initial_delta = Some(delta);
        let mut solved = std::collections::HashSet::new();
        let mut component_proofs = HashMap::new();
        let candidate = Rc::new(EffectQueries::region(&proof.providers.effects));
        candidate.inherit_retained_unit(unit)?;
        let Some(mut queue) = self.field_readers(proof, &candidate)? else {
            return Ok(false);
        };
        if let Some(batch) = &proof.batch {
            queue.pending.extend(batch.pending.keys().copied());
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
            let mut readers = self.affected_readers(unit, &candidate, changed, additional)?;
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
            if let Some(key @ (_, _, unit, id)) = queue.next() {
                // Stop before hydrating, replaying or evaluating another body.
                // Every change is still in the disposable candidate here.
                #[cfg(test)]
                crate::compiler_db::captured::expire_on_visit(
                    &crate::compiler_db::captured::READER_VISITS,
                );
                PublicationReads::check()?;
                if let Some(other) = proof
                    .batch
                    .as_mut()
                    .and_then(|batch| batch.pending.remove(&key))
                {
                    candidate.inherit_retained_unit(unit)?;
                    let (region, boundary) =
                        self.batch_region(unit, id, other, &candidate, proof)?;
                    current = Some((unit, id, region, Some(boundary)));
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
        crate::query_stats::query_cache(|| {
            serde_json::json!({"resident_dependents":{
            "functions":queue.completed.len(), "body_checks":queue.typechecks, "effect_equations_compared":compared,
            "effect_summaries_recomputed":recomputed, "temporary_body_bytes_written":queue.serialized
        }}).to_string()
        });
        self.work = RegionWork {
            bodies: queue.typechecks,
            regions: queue.completed.len(),
            compared,
            recomputed,
        };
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

    // Stage all dependent results before the final acceptance guard. No
    // fallible operation may separate installation of the different indexes.
    fn finish_readers(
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
    fn publish_reader_facts(&self, candidate: &EffectQueries, providers: &Rc<EffectQueries>) {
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

    fn validate_readers(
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
        let safety = self
            .stage_proof(proof, candidate)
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

    fn evaluate_with(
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

    fn region_identities(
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

    fn evaluate_tree(
        &self,
        unit: UnitId,
        mut program: Program,
        previous: &Rc<EffectQueries>,
        seed: BodySeed<'_>,
        imported: &InstanceSignatures,
    ) -> Result<BodyRegion> {
        anyhow::ensure!(
            program
                .items
                .iter()
                .all(|item| matches!(item, Item::Function(f)
                if f.type_params.is_empty() && f.rust_bridge.is_none() && f.constant.is_none())
                || matches!(item, Item::Interface(i) if i.type_params.is_empty() && i.methods.len()==1 && i.methods[0].default_body.is_some())
                || matches!(item, Item::Class(c) if c.type_params.is_empty() && (c.constructors.len()+c.methods.len()==1 || (c.fields.len()==1 && c.fields[0].is_static())))) ,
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
        let mut checker = environment.body_region(Rc::clone(&effects), unit);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CompilerOptions, compiler_db::inputs::CompilerInputs, diagnostics::SourceMap};

    pub(super) fn parse(source: &str) -> Program {
        let (program, errors) =
            crate::parser::Parser::new(crate::lexer::Lexer::new(source).tokenize().unwrap())
                .parse();
        assert!(errors.is_empty(), "{errors:?}");
        program
    }

    pub(super) struct Project(pub(super) std::path::PathBuf);
    impl Project {
        pub(super) fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let root = std::env::temp_dir().join(format!(
                "willow-body-region-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir(&root).unwrap();
            Self(root)
        }
        pub(super) fn frontend(&self, source: &str) -> Frontend {
            let path = self.0.join("main.wi");
            std::fs::write(&path, source).unwrap();
            let map = SourceMap::new(path.to_str().unwrap(), source);
            let mut inputs = CompilerInputs::native(CompilerOptions::debug(), self.0.clone());
            inputs.resident_check = true;
            crate::run_frontend_revision(
                source,
                &self.0,
                &map,
                inputs,
                &mut crate::diagnostics::HumanEmitter,
                None,
                None,
            )
            .unwrap()
        }
    }
    impl Drop for Project {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn retained_regions_match_cold_effects_and_cut_off_equal_summaries() {
        let symbols = crate::semantic::ids::SymbolInterner::new();
        let _symbols = symbols.enter();
        let project = Project::new();
        for (body, edited) in [
            ("return 1;", "return 2;"),
            ("return x + 1;", "return x;"),
            ("return x;", "return x + 1;"),
            ("let a = x; return a;", "let a = x; let b = a; return b;"),
            (
                "if x > 1 { return 1; } return 2;",
                "if x > 2 { return 1; } return 2;",
            ),
            (
                "let m = Mutex::new(1); lock m as v { v; } return 1;",
                "let m = Mutex::new(2); lock m as v { v; } return 1;",
            ),
            (
                "let ch = Channel<i64>::new(); ch.close(); return 1;",
                "let ch = Channel<i64>::new(); ch.close(); return 2;",
            ),
            (
                "while x > 1 { return x; } return 1;",
                "while x > 2 { return x; } return 1;",
            ),
            ("println(x); return 1;", "println(x); return 2;"),
        ] {
            let before = format!(
                "fn leaf(x: i64) -> i64 {{ {body} }}\nfn caller() -> i64 {{ return leaf(1); }}\nfn main() {{ caller(); }}\n"
            );
            let after = before.replacen(body, edited, 1);
            let old = project.frontend(&before);
            let source = source::SourceIndex::new(before, &old.program);
            let retained = RetainedFrontend::new(old).unwrap();
            let old_region = retained
                .evaluate(
                    UnitId::ENTRY,
                    parse(&format!("fn leaf(x: i64) -> i64 {{ {body} }}")),
                )
                .unwrap();
            let edit = source.edit(after.clone()).unwrap();
            let region = retained.evaluate(UnitId::ENTRY, edit.program).unwrap();
            assert!(
                region.diagnostics.is_empty(),
                "{body} -> {edited}: {:?}",
                region.diagnostics
            );
            assert_eq!(region.body_checks, 1);
            assert!(retained.environments[&UnitId::ENTRY].shares_body_environment(&region.checker));
            if body.replace('1', "2") == edited {
                assert!(
                    old_region.boundary(None).unwrap() == region.boundary(None).unwrap(),
                    "boundary: {body} -> {edited}"
                );
            }
            let expected = project.frontend(&after);
            let id = FunctionId::free("leaf");
            assert_eq!(
                region.effects.effect_capabilities(UnitId::ENTRY, id),
                expected.db.effects.effect_capabilities(UnitId::ENTRY, id),
                "{body} -> {edited}"
            );
            let delta = retained
                .frontend
                .db
                .effects
                .region_delta(UnitId::ENTRY, &[id], &region.effects)
                .unwrap_or_else(|error| panic!("{body} -> {edited}: {error}"));
            retained.frontend.db.effects.accept_region(delta);
            for name in ["leaf", "caller", "main"] {
                let id = FunctionId::free(name);
                assert_eq!(
                    retained
                        .frontend
                        .db
                        .effects
                        .effect_capabilities(UnitId::ENTRY, id),
                    expected.db.effects.effect_capabilities(UnitId::ENTRY, id),
                    "{name}: {body} -> {edited}"
                );
            }
        }
    }

    #[test]
    fn retained_check_accepts_repeated_body_edits_without_declaration_replay() {
        let symbols = crate::semantic::ids::SymbolInterner::new();
        let _symbols = symbols.enter();
        let project = Project::new();
        for size in [16, 64, 256] {
            let mut source = "fn leaf() -> i64 { return 1; }\n".to_owned();
            for i in 0..size {
                source.push_str(&format!("fn neighbor{i}() -> i64 {{ return leaf(); }}\n"));
            }
            source.push_str("fn main() { leaf(); }\n");
            let mut retained = RetainedFrontend::new(project.frontend(&source)).unwrap();
            let _stats = crate::query_stats::Session::start(true, false);
            for value in ["2", "100000", "3", "1"] {
                let changed = source.replacen("return 1;", &format!("return {value};"), 1);
                assert!(
                    retained.update_source(UnitId::ENTRY, changed).unwrap(),
                    "{size}: {value}"
                );
                assert_eq!(crate::query_stats::frontend_work().0, 0);
            }
            let invalid = source.replacen("return 1;", "return true;", 1);
            assert!(!retained.update_source(UnitId::ENTRY, invalid).unwrap());
            assert_eq!(retained.sources[&UnitId::ENTRY].source, source);
            let changed = source.replacen("return leaf();", "let x = 1; return leaf();", 1);
            assert!(retained.update_source(UnitId::ENTRY, changed).unwrap());
        }
    }

    #[test]
    fn retained_task_and_lock_rewires_have_bounded_work() {
        let symbols = crate::semantic::ids::SymbolInterner::new();
        let _symbols = symbols.enter();
        let project = Project::new();
        for (prefix, extra) in [
            ("", "spawn task();"),
            (
                "let m = Mutex::new(1); let ch = Channel<i64>::new(); ch.close(); lock m as v { v; }",
                "",
            ),
            (
                "let m = Mutex::new(1); lock m as v { a(); }",
                "spawn task();",
            ),
        ] {
            for count in [8, 32, 128] {
                let mut original = format!(
                    "fn task() {{}} fn a() -> i64 {{ return 1; }} fn b() -> i64 {{ return 2; }} fn reader() -> i64 {{ {prefix} return a(); }} fn main() {{ reader(); {extra} }}"
                );
                for index in 0..count {
                    original.push_str(&format!("fn other{index}() {{}}\n"));
                }
                let mut retained = RetainedFrontend::new(project.frontend(&original)).unwrap();
                for source in [original.replace("a();", "b();"), original.clone()] {
                    let _stats = crate::query_stats::Session::start(true, false);
                    assert!(
                        retained
                            .update_source(UnitId::ENTRY, source.clone())
                            .unwrap(),
                        "{count} {prefix}"
                    );
                    assert_eq!(crate::query_stats::frontend_work().0, 0);
                    assert_eq!(retained.work.bodies, 1);
                    assert!(retained.work.regions <= 2);
                    let expected = project.frontend(&source);
                    for name in ["reader", "main"] {
                        let id = FunctionId::free(name);
                        assert_eq!(
                            retained
                                .frontend
                                .db
                                .effects
                                .effect_capabilities(UnitId::ENTRY, id),
                            expected.db.effects.effect_capabilities(UnitId::ENTRY, id)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn retained_recursive_component_changes_and_readers_match_cold() {
        let symbols = crate::semantic::ids::SymbolInterner::new();
        let _symbols = symbols.enter();
        let project = Project::new();
        for count in [16, 64, 256] {
            let mut original = "fn base(x:i64) -> i64 { return x; } fn left(x:i64) -> i64 { if x == 0 { return x; } return right(x); } fn right(x:i64) -> i64 { if x == 1 { return base(x); } return left(x); } fn reader() -> i64 { return left(1); } fn main() { reader(); }".to_owned();
            for index in 0..count {
                original.push_str(&format!("fn other{index}() {{}}\n"));
            }
            let mut retained = RetainedFrontend::new(project.frontend(&original)).unwrap();
            for source in [
                original.replace("0 { return x;", "0 { return x + 1;"),
                original.clone(),
                original.replacen("return x;", "return x + 2;", 1),
                original.clone(),
            ] {
                let _stats = crate::query_stats::Session::start(true, false);
                assert!(
                    retained
                        .update_source(UnitId::ENTRY, source.clone())
                        .unwrap(),
                    "{count}: {source}"
                );
                assert_eq!(crate::query_stats::frontend_work().0, 0);
                assert!(
                    retained.work.bodies <= 7
                        && (4..=5).contains(&retained.work.regions)
                        && retained.work.recomputed <= 32
                );
                let expected = project.frontend(&source);
                for name in ["base", "left", "right", "reader", "main"] {
                    let id = FunctionId::free(name);
                    let got = &retained.frontend.db.effects;
                    let cold = &expected.db.effects;
                    let unit = UnitId::ENTRY;
                    assert_eq!(
                        got.effect_capabilities(unit, id),
                        cold.effect_capabilities(unit, id),
                        "{name}"
                    );
                    assert_eq!(got.purity(unit, id), cold.purity(unit, id), "{name}");
                    assert_eq!(
                        got.loan_retention(unit, id),
                        cold.loan_retention(unit, id),
                        "{name}"
                    );
                    assert_eq!(
                        got.contract_summary(unit, id),
                        cold.contract_summary(unit, id),
                        "{name}"
                    );
                }
            }
        }
    }

    #[test]
    fn retained_summary_change_updates_only_summary_readers() {
        let symbols = crate::semantic::ids::SymbolInterner::new();
        let _symbols = symbols.enter();
        let project = Project::new();
        for count in [16, 64, 256] {
            let mut original = "fn leaf(x: i64) -> i64 { return x + 1; }\nfn caller() -> i64 { return leaf(1); }\nfn main() { caller(); }\n".to_owned();
            for index in 0..count {
                original.push_str(&format!("fn unrelated{index}() -> i64 {{ return 1; }}\n"));
            }
            let mut retained = RetainedFrontend::new(project.frontend(&original)).unwrap();
            for expression in ["x / 1", "x", "x * 1", "x + 1"] {
                let edited = original.replace("x + 1", expression);
                let _stats = crate::query_stats::Session::start(true, false);
                assert!(
                    retained
                        .update_source(UnitId::ENTRY, edited.clone())
                        .unwrap(),
                    "{count}: {expression}"
                );
                assert_eq!(crate::query_stats::frontend_work().0, 0);
                assert_eq!(retained.work.bodies, 1);
                assert!(retained.work.regions <= 3);
                let expected = project.frontend(&edited);
                for name in ["leaf", "caller", "main", "unrelated0"] {
                    let id = FunctionId::free(name);
                    assert_eq!(
                        retained
                            .frontend
                            .db
                            .effects
                            .effect_capabilities(UnitId::ENTRY, id),
                        expected.db.effects.effect_capabilities(UnitId::ENTRY, id),
                        "{count} {expression} {name}"
                    );
                    assert_eq!(
                        retained.frontend.db.effects.purity(UnitId::ENTRY, id),
                        expected.db.effects.purity(UnitId::ENTRY, id)
                    );
                    assert_eq!(
                        retained
                            .frontend
                            .db
                            .effects
                            .loan_retention(UnitId::ENTRY, id),
                        expected.db.effects.loan_retention(UnitId::ENTRY, id)
                    );
                    assert_eq!(
                        retained
                            .frontend
                            .db
                            .effects
                            .contract_summary(UnitId::ENTRY, id),
                        expected.db.effects.contract_summary(UnitId::ENTRY, id)
                    );
                }
            }
        }
    }

    #[test]
    fn retained_summary_propagation_stops_at_unchanged_reader() {
        let symbols = crate::semantic::ids::SymbolInterner::new();
        let _symbols = symbols.enter();
        let project = Project::new();
        let mut measured = None;
        for count in [16, 64, 256] {
            let mut source = "fn cutoff(x: i64) -> i64 { let a = x / 1; let b = x + 1; return leaf(x); }\nfn leaf(x: i64) -> i64 { return x + 1; }\nfn main() { cutoff(1); }\n".to_owned();
            for index in 0..count {
                source.push_str(&format!(
                    "fn dependent{index}(x:i64) -> i64 {{ return cutoff(x); }}\n"
                ));
            }
            let mut retained = RetainedFrontend::new(project.frontend(&source)).unwrap();
            let edited = source.replace(
                "fn leaf(x: i64) -> i64 { return x + 1; }",
                "fn leaf(x: i64) -> i64 { return x / 1; }",
            );
            let _stats = crate::query_stats::Session::start(true, false);
            assert!(
                retained
                    .update_source(UnitId::ENTRY, edited.clone())
                    .unwrap()
            );
            let work = (
                retained.work.bodies,
                retained.work.regions,
                retained.work.compared,
                retained.work.recomputed,
            );
            assert_eq!(work.0, 1);
            assert_eq!(work.1, 2);
            assert_eq!(crate::query_stats::frontend_work().0, 0);
            if let Some(previous) = measured {
                assert_eq!(work, previous);
            }
            measured = Some(work);
            let expected = project.frontend(&edited);
            for name in ["leaf", "cutoff", "main", "dependent0"] {
                let id = FunctionId::free(name);
                assert_eq!(
                    retained
                        .frontend
                        .db
                        .effects
                        .effect_evidence(UnitId::ENTRY, id),
                    expected.db.effects.effect_evidence(UnitId::ENTRY, id)
                );
                assert_eq!(
                    retained
                        .frontend
                        .db
                        .effects
                        .contract_summary(UnitId::ENTRY, id),
                    expected.db.effects.contract_summary(UnitId::ENTRY, id)
                );
            }
        }
    }

    #[test]
    fn retained_body_environment_checks_only_changed_function() {
        let symbols = crate::semantic::ids::SymbolInterner::new();
        let _symbols = symbols.enter();
        let root =
            std::env::temp_dir().join(format!("willow-resident-body-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        for size in [16, 64, 256] {
            let mut source = String::from("fn leaf() -> i64 { return 1; }\n");
            for index in 0..size {
                source.push_str(&format!("fn other{index}() -> i64 {{ return leaf(); }}\n"));
            }
            source.push_str("fn main() {}\n");
            let path = root.join("main.wi");
            std::fs::write(&path, &source).unwrap();
            let map = SourceMap::new(path.to_str().unwrap(), &source);
            let mut inputs = CompilerInputs::native(CompilerOptions::debug(), root.clone());
            inputs.resident_check = true;
            let frontend = crate::run_frontend_revision(
                &source,
                &root,
                &map,
                inputs,
                &mut crate::diagnostics::HumanEmitter,
                None,
                None,
            )
            .unwrap();
            let retained = RetainedFrontend::new(frontend).unwrap();
            let _counts = crate::query_stats::Session::start(true, false);
            let region = retained
                .evaluate(UnitId::ENTRY, parse("fn leaf() -> i64 { return 2; }"))
                .unwrap();
            assert!(region.diagnostics.is_empty(), "{:?}", region.diagnostics);
            assert_eq!(region.body_checks, 1);
            assert_eq!(crate::query_stats::frontend_work().0, 0);
            assert!(
                retained.same_effects(UnitId::ENTRY, FunctionId::free("leaf"), &region),
                "old={:?}/{:?}; new={:?}/{:?}",
                retained
                    .frontend
                    .db
                    .effects
                    .effect_capabilities(UnitId::ENTRY, FunctionId::free("leaf")),
                retained
                    .frontend
                    .db
                    .effects
                    .effect_evidence(UnitId::ENTRY, FunctionId::free("leaf")),
                region
                    .effects
                    .effect_capabilities(UnitId::ENTRY, FunctionId::free("leaf")),
                region
                    .effects
                    .effect_evidence(UnitId::ENTRY, FunctionId::free("leaf"))
            );
            let delta = retained
                .frontend
                .db
                .effects
                .region_delta(UnitId::ENTRY, &[FunctionId::free("leaf")], &region.effects)
                .unwrap();
            assert!(delta.affected.is_empty());
            assert_eq!(delta.recomputed, 0);
            assert_eq!(delta.compared, 2);
            retained.frontend.db.effects.accept_region(delta);
            let region = retained
                .evaluate(
                    UnitId::ENTRY,
                    parse("fn other0() -> i64 { let a = 2; return leaf(); }"),
                )
                .unwrap();
            assert!(region.diagnostics.is_empty(), "{:?}", region.diagnostics);
            assert!(retained.same_effects(UnitId::ENTRY, FunctionId::free("other0"), &region));
            let delta = retained
                .frontend
                .db
                .effects
                .region_delta(
                    UnitId::ENTRY,
                    &[FunctionId::free("other0")],
                    &region.effects,
                )
                .unwrap();
            assert!(delta.affected.is_empty());
            assert_eq!(delta.recomputed, 0);
            retained.frontend.db.effects.accept_region(delta);
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
