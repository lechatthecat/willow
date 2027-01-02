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
mod array_evidence;
mod batch;
pub(crate) mod check;
mod dispatch;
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
            interaction_syntax: false,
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
    dispatch_pending: HashMap<UnitId, HashMap<FunctionId, ReaderRank>>,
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
                    .or_else(|| {
                        db.dispatch_readers
                            .contains(&(consumer, function))
                            .then_some(usize::MAX)
                    })
                    .context("missing reader component")?;
                let rank = (order, component, consumer, function);
                self.pending.insert(rank);
                if db.dispatch_readers.contains(&(consumer, function)) {
                    self.dispatch_pending
                        .entry(consumer)
                        .or_default()
                        .insert(function, rank);
                }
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
    arrays: array_evidence::Index,
    obligations: obligations::Index,
    demands: templates::DemandOrder,
    projections: Vec<Option<(UnitId, Program, crate::ai::CapturedUnit)>>,
    caller_counts: HashMap<(UnitId, FunctionId), usize>,
    callers: HashMap<(UnitId, FunctionId), std::collections::HashSet<(UnitId, FunctionId)>>,
    diagnostics: Vec<BodyDiagnostics>,
    argument_waits: Option<super::effects::waiting::WaitJudgments>,
    proof_errors: Vec<Diagnostic>,
    import_warnings: imports::ImportWarnings,
    rejected: Option<String>,
    shift: Option<source::Shift>,
    shifts: source::Shifts,
    packages: HashMap<String, String>,
    callees: HashMap<(UnitId, FunctionId), Vec<(UnitId, FunctionId)>>,
    dispatch_readers: std::collections::HashSet<(UnitId, FunctionId)>,
    dispatch_imports: super::effects::resident::DispatchImports,
    dispatch_by_unit: HashMap<UnitId, std::collections::HashSet<FunctionId>>,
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
        .chain(diagnostic.array_evidence_witness.iter_mut())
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
    // Regions move through candidates, queues and fallible return values.
    // Keep the checker in one allocation instead of reserving its full size
    // for every intermediate region on the native stack.
    pub(crate) checker: Box<TypeChecker>,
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
        proof: Option<crate::ai::ComponentEvidence>,
    ) -> Option<crate::ai::CapturedUnit> {
        let mut capture = self.effects.analysis.borrow_mut().take()?.remove(&unit)?;
        if let Some(proof) = proof {
            capture.replace_component_evidence(id, proof);
        }
        Some(capture)
    }

    fn component_proofs(
        &self,
        unit: UnitId,
    ) -> impl Iterator<Item = ((UnitId, FunctionId), crate::ai::ComponentEvidence)> + use<> {
        self.effects
            .analysis
            .borrow_mut()
            .as_mut()
            .and_then(|c| c.get_mut(&unit))
            .map(|capture| capture.take_component_evidence())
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

    /// One shared name set of methods with their own type parameters for
    /// every unit: O(declared methods) once per capture, then O(identifiers)
    /// per reparsed body (see `SourceIndex::method_type_params`).
    fn share_method_type_params(sources: &mut HashMap<UnitId, source::SourceIndex>) {
        let names: std::collections::HashSet<String> = sources
            .values()
            .filter_map(|s| s.templates.as_ref())
            .flat_map(|t| t.generic_methods.iter().cloned())
            .collect();
        if names.is_empty() {
            return;
        }
        let shared = Rc::new(names);
        for source in sources.values_mut() {
            source.method_type_params = Some(Rc::clone(&shared));
        }
    }

    fn retain_source_contracts(
        effects: &EffectQueries,
        sources: &mut HashMap<UnitId, source::SourceIndex>,
    ) {
        {
            let mut methods = effects.methods.borrow_mut();
            for (&unit, source) in sources {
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
        Self::share_method_type_params(&mut sources);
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
        Self::retain_source_contracts(effects, &mut sources);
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
        let mut callees = effects.retained_targets()?;
        let (dispatch_edges, dispatch_imports) = effects.retained_dispatch_readers()?;
        let dispatch_readers = dispatch_edges.keys().copied().collect();
        let mut dispatch_by_unit: HashMap<_, std::collections::HashSet<_>> = HashMap::new();
        for &(unit, id) in dispatch_edges.keys() {
            dispatch_by_unit.entry(unit).or_default().insert(id);
        }
        callees.extend(dispatch_edges);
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
        if !dispatch_imports.is_empty() {
            for (&(unit, _), targets) in &callees {
                Self::require_provider_order(&unit_order, unit, targets)?;
            }
        }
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
        let arrays = array_evidence::Index::capture(&mut frontend)?;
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
            arrays,
            obligations,
            demands,
            caller_counts,
            callers,
            diagnostics: Vec::new(),
            argument_waits: None,
            proof_errors: Vec::new(),
            import_warnings: Default::default(),
            rejected: None,
            eligibility: Default::default(),
            revision: 0,
            shift: None,
            shifts: Default::default(),
            packages,
            callees,
            dispatch_readers,
            dispatch_imports,
            dispatch_by_unit,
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
        waits: &super::effects::waiting::WaitJudgments,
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
                early.extend(candidate.diagnostics(
                    Some(u),
                    |_, _| None,
                    &locate,
                    |span| waits.proves_safe(span),
                ));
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
                    |span| waits.proves_safe(span),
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
        batch: Option<&batch::Batch>,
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
                let gained = batch.map_or(&[][..], |b| b.gained_readers((unit, function)));
                for &reader in self.registered_readers((unit, function))?.chain(gained) {
                    PublicationReads::check()?;
                    validations += 1;
                    // Local dispatch equations and contracts were already
                    // refreshed with this unit's body delta.
                    if reader.0 == unit && self.dispatch_readers.contains(&reader) {
                        continue;
                    }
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
        self.arrays_settled()?;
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
        self.argument_waits = None;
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
            self.arrays.precheck(&mut checker);
            self.arrays.anchor(&self.sources, &edit.program);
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
                    self.arrays.precheck(&mut checker);
                    self.arrays.anchor(&self.sources, &declaration.program);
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
        retype: &std::collections::HashSet<(UnitId, FunctionId)>,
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
                // Callable-flow consumers may also have read revised array or
                // field facts. Replaying their old typed record would hide the
                // new capability checks and bypass the later reader queue.
                let body = if current == old && !retype.contains(&(unit, reader)) {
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
}

#[cfg(test)]
mod tests;

mod evaluation;
