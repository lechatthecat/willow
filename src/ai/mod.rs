//! Opt-in, compiler-owned impact facts. No backend or runtime dependency.
use crate::parser::ast::ExprKind;
pub(crate) mod assumptions;
mod diff;
pub mod direct;
mod dispatch;
mod display;
pub mod edit;
pub(crate) mod effect_cache;
mod effect_states;
pub mod evidence;
pub(crate) mod generics;
mod graph;
mod higher_order;
mod indirect;
mod interfaces;
pub mod interop;
pub mod operation;
pub mod overview;
mod packages;
pub mod parallel;
pub mod query_result;
mod rename;
mod unresolved;
pub mod verify;
use crate::id_collections::IdMap;
pub use packages::{ModuleEvidence, ModuleIdentity, SymbolIdentity, UpdateDelta};
mod incremental_dispatch;
mod incremental_indirect;
pub(crate) mod incremental_snapshot;
mod json_size;
mod semantic;
mod storage;
pub(crate) use incremental_snapshot::{
    SnapshotOutcome, SnapshotRetry, VerificationRelocation, VerificationSnapshotState,
    VerificationSnapshotUpdate, capture_incremental, incremental_snapshot,
};
#[cfg(not(target_os = "linux"))]
pub(crate) use storage::live_compiler_stamp;
pub(crate) mod symbols;
pub use graph::{Direction, Impact, ImpactKind, ImpactNode, ImpactRelation, Limits};
pub use semantic::{QueryRequest, QuerySession, SemanticFacts};
pub(crate) use storage::check_size;
pub use storage::{Difference, FunctionChange, compact_output_paths, expand_output_paths};
pub use symbols::SymbolKind;

use crate::qualified_name::QualifiedName;
use crate::{
    diagnostics::Span,
    module::UnitId,
    parser::{
        ast::*,
        iter::{AstEvent, AstWalk},
    },
    semantic::{
        call_graph::CallGraph,
        effects::RuntimeEffects,
        ids::{FunctionId, TypeId},
        intrinsics::Intrinsic,
    },
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::Path,
};

/// Compiler-owned source is queryable, but never a filesystem edit target.
pub(crate) fn bundled_source(path: &str) -> Option<&'static str> {
    if Path::new(path) == Path::new("<std>/collections.wi") {
        Some(include_str!("../../std/collections.wi"))
    } else {
        crate::module::std_registry::source_std_file(path).map(|module| module.source)
    }
}
pub(crate) fn source_path(path: &Path) -> Result<std::path::PathBuf> {
    if path
        .to_str()
        .is_some_and(|path| bundled_source(path).is_some())
    {
        Ok(path.to_owned())
    } else {
        Ok(std::fs::canonicalize(path)?)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(deny_unknown_fields)]
pub struct Location {
    pub path: String,
    pub start: usize,
    pub end: usize,
    #[serde(flatten)]
    pub display: Option<Box<DisplayPosition>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct DisplayPosition {
    pub line: usize,
    pub column: usize,
}

/// The key is meaningful only with this snapshot's revision. Matching keys across
/// compatible revisions is a comparison operation, never reference resolution.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Function {
    #[serde(default)]
    pub synthetic_kind: crate::qualified_name::SyntheticKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_name: Option<String>,
    #[serde(default)]
    pub identity: Option<SymbolIdentity>,
    #[serde(skip)]
    pub(crate) body_id: Option<BodyId>,
    #[serde(skip)]
    pub(crate) body_location: Option<Location>,
    #[serde(skip)]
    pub(crate) rename_calls: Vec<Location>,
    /// Import declarations naming this function as an item (`import m::{f}`).
    #[serde(skip)]
    pub(crate) rename_imports: Vec<Location>,
    pub id: String,
    pub module: String,
    pub name: String,
    pub locations: Vec<Location>,
    pub synthetic: bool,
    pub fingerprint: String,
    pub body_fingerprint: String,
    pub callees: Vec<String>,
    pub runtime_effects: u8,
    pub unknown: bool,
    pub unresolved: Vec<unresolved::UnresolvedReason>,
}

impl Function {
    /// Explanation uses existing graph facts, without copying transitive cause
    /// sets into every caller (which would grow quadratically on long chains).
    pub(crate) fn unknown_reason(&self) -> Option<&'static str> {
        self.unknown.then_some(if !self.unresolved.is_empty() {
            "Indirect or unresolved call targets have no complete effect summary; applicable runtime capabilities are conservatively retained."
        } else if self.synthetic {
            "Dynamic dispatch has no complete implementation summary; all runtime capabilities are conservatively retained."
        } else {
            "A reachable callee or dynamic dispatch candidate has an incomplete effect summary; its conservative runtime capabilities are retained."
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    #[serde(skip)]
    pub(crate) edit_context: Option<edit::AnalysisInputs>,
    pub version: u32,
    pub compiler: String,
    pub compatibility: String,
    pub workspace: String,
    pub revision: String,
    pub sources: BTreeMap<String, String>,
    pub functions: Vec<Function>,
    pub semantic: SemanticFacts,
}

pub(crate) fn compiler_identity() -> String {
    storage::compiler_stamp()
}

pub(crate) fn hash(bytes: impl AsRef<[u8]>) -> String {
    format!("{:x}", crate::hex::Hex(&Sha256::digest(bytes.as_ref())))
}

pub(crate) fn hash_serialized(value: &impl Serialize) -> Result<String> {
    struct HashWriter(Sha256);
    impl std::io::Write for HashWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.update(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = HashWriter(Sha256::new());
    serde_json::to_writer(&mut writer, value)?;
    Ok(format!("{:x}", crate::hex::Hex(&writer.0.finalize())))
}

impl CapturedUnit {
    pub(crate) fn take_panic_evidence(
        &mut self,
    ) -> HashMap<FunctionId, crate::semantic::type_checker::PanicEvidence> {
        std::mem::take(&mut self.semantic.panic_evidence)
    }
    pub(crate) fn replace_panic_evidence(
        &mut self,
        id: FunctionId,
        proof: crate::semantic::type_checker::PanicEvidence,
    ) {
        self.semantic.panic_evidence.insert(id, proof);
    }
}

pub(crate) fn capture_panic_evidence(
    unit: &mut CapturedUnit,
    evidence: HashMap<FunctionId, crate::semantic::type_checker::PanicEvidence>,
) {
    unit.semantic.panic_evidence = evidence;
}

pub(crate) struct CapturedUnit {
    graph: CallGraph,
    indirect: indirect::Inputs,
    semantic: semantic::Captured,
    symbols: crate::semantic::analysis_symbols::Facts,
    symbol_owners: Vec<(Span, String)>,
    symbol_details: HashMap<Span, symbols::DeclarationDetails>,
    declarations: HashMap<FunctionId, Vec<(Span, Span)>>,
    identities: HashMap<FunctionId, BodyId>,
    lambda_names: HashMap<FunctionId, String>,
    lambda_owners: HashMap<FunctionId, FunctionId>,
    rename_calls: Vec<(Span, FunctionId)>,
    direct: HashMap<FunctionId, u8>,
    own_effects: HashMap<FunctionId, u8>,
    dispatches: HashMap<FunctionId, BTreeSet<FunctionId>>,
    dispatch_sites: HashMap<Span, FunctionId>,
    interfaces: interfaces::Captured,
    /// Never-instantiated generic templates, which no execution can enter.
    templates: std::collections::HashSet<FunctionId>,
}

pub(crate) struct CaptureInputs<'a> {
    pub defaults: Option<(
        crate::module::UnitId,
        &'a crate::compiler_db::effects::MethodDeclarations,
    )>,
    pub indirect: &'a crate::semantic::indirect_lock::IndirectInputs,
    pub types: &'a IdMap<ExprId, Type>,
    pub calls: &'a IdMap<ExprId, Option<FunctionId>>,
    pub patterns: &'a IdMap<PatternId, Pattern>,
    pub symbols: &'a crate::semantic::analysis_symbols::Facts,
}

pub(crate) fn capture(
    program: &Program,
    graph: &CallGraph,
    inputs: CaptureInputs<'_>,
    facts: &crate::semantic::effects::EffectFacts<crate::compiler_db::effects::EffectWitness>,
    symbols: &crate::semantic::symbols::SymbolTable,
    index: Option<&crate::compiler_db::ids::BodyIndex>,
    local_effects: &impl Fn(
        FunctionId,
    ) -> Option<
        crate::semantic::effects::EffectSummary<crate::compiler_db::effects::EffectWitness>,
    >,
) -> CapturedUnit {
    let CaptureInputs {
        defaults,
        indirect,
        types,
        calls,
        patterns,
        symbols: symbol_facts,
    } = inputs;
    let mut result = capture_unit_declarations(program, graph, indirect, symbol_facts, symbols);
    result.semantic.higher_order = higher_order::capture::capture(program, calls, indirect, types);
    let mut pending = capture_body_roots(program, index);
    // The complete program contains injected method copies. A body fragment
    // has only their source, so project those same receiver identities from
    // its typed syntax without manufacturing class declarations.
    if let Some((unit, methods)) = defaults {
        for n in 0..pending.len() {
            let root = pending[n];
            if let Some(receivers) = methods.defaults.get(&(unit, root.id)) {
                pending.extend(receivers.iter().map(|&id| CapturedBodyRoot { id, ..root }));
            }
        }
    }
    let builtin_aliases = crate::compiler_db::normalize::builtin_module_aliases(program);
    let super_calls: std::collections::HashSet<_> =
        symbol_facts.super_calls.iter().copied().collect();

    while let Some(CapturedBodyRoot {
        id,
        span,
        body_id,
        body,
    }) = pending.pop()
    {
        crate::query_stats::analysis_body();
        result.identities.insert(id, body_id);
        let body_span = match body {
            AstEvent::Block(b) => b.span,
            AstEvent::Expr(_) => span,
            _ => unreachable!(),
        };
        result
            .declarations
            .entry(id)
            .or_default()
            .push((span, body_span));
        // Existing compiler facts own panic/lock semantics. Extra potential
        // allocation/preemption facts are conservative and never prove absence
        // for operations whose runtime lowering is not represented here.
        result.semantic.body(
            id,
            body,
            &semantic::CaptureContext {
                types,
                calls,
                patterns,
            },
        );
        let local = local_effects(id);
        capture_compiler_effects(&mut result, facts.get(&id), id, local.as_ref());
        let compiler_bits = local.as_ref().or_else(|| facts.get(&id)).map_or_else(
            || {
                if matches!(body, AstEvent::Expr(_)) {
                    RuntimeEffects::ALL.bits()
                } else {
                    0
                }
            },
            |f| f.effects().intersection(RuntimeEffects::ALL).bits(),
        );
        let mut bits = 0;
        if let Some(sites) = graph.get(&id) {
            for &span in sites.indirect_spans.values() {
                result.semantic.capability(
                    id,
                    RuntimeEffects::MAY_PANIC.bits(),
                    span,
                    "indirect-call",
                );
            }
        }
        let mut initializer_calls = crate::semantic::call_graph::CallSites::default();
        let initializer =
            id.synthetic_kind() == crate::qualified_name::SyntheticKind::StaticInitializer;
        let mut walk = AstWalk::new(body);
        while let Some(event) = walk.next() {
            let capability = match event {
                AstEvent::Lambda(l) => Some((
                    RuntimeEffects::MAY_ALLOCATE.bits(),
                    l.span,
                    "lambda-environment",
                )),
                AstEvent::Stmt(s @ (Stmt::While(_) | Stmt::For(_))) => Some((
                    RuntimeEffects::MAY_PREEMPT.bits(),
                    s.span(),
                    "loop-safepoint",
                )),
                AstEvent::Expr(e) => Some(
                    CaptureExpressionContext {
                        id,
                        types,
                        calls,
                        symbols,
                        builtin_aliases: &builtin_aliases,
                    }
                    .capture(e, &mut result, &mut bits),
                ),
                _ => None,
            };
            if let Some((effects, span, reason)) = capability {
                bits |= effects;
                if effects != 0 && !matches!(event, AstEvent::Expr(_)) {
                    result.semantic.capability(id, effects, span, reason);
                }
            }
            match event {
                AstEvent::Lambda(l) => {
                    let child = index
                        .and_then(|index| index.lambda_in(body_id, l.id))
                        .or(match &l.body {
                            LambdaBody::Block(b) => Some(b.id),
                            LambdaBody::Expr(_) => None,
                        });
                    if let Some(child) = child {
                        let event = match &l.body {
                            LambdaBody::Block(b) => AstEvent::Block(b),
                            LambdaBody::Expr(e) => AstEvent::Expr(e),
                        };
                        let child_id = FunctionId::lambda(child);
                        let root = result.lambda_owners.get(&id).copied().unwrap_or(id);
                        result.lambda_owners.insert(child_id, root);
                        result
                            .lambda_names
                            .insert(child_id, lambda_name(root, l.span.start, l.span.end));
                        pending.push(CapturedBodyRoot {
                            id: child_id,
                            span: l.span,
                            body_id: child,
                            body: event,
                        });
                    } else {
                        bits |= RuntimeEffects::ALL.bits();
                    }
                    walk.skip_children();
                }
                AstEvent::Expr(e) => {
                    if initializer && let Some(target) = calls.get(&e.id()) {
                        if let Some(target) = target {
                            initializer_calls.targets.insert(*target);
                        } else {
                            initializer_calls.has_unknown = true;
                        }
                    }
                    if let Some(Some(target)) = calls.get(&e.id()) {
                        let receiver = match e {
                            Expr {
                                kind: ExprKind::MethodCall { data: call },
                                ..
                            } => types.get(&call.object.id()),
                            _ => None,
                        };
                        result
                            .interfaces
                            .site(symbols, id, *target, receiver, e.span());
                    }
                    if let Expr {
                        kind: ExprKind::MethodCall { data: _call },
                        span: _call_span,
                        id: _call_id,
                        ..
                    } = e
                        && super_calls.contains(&_call_span.to_owned())
                    {
                        // The graph already has the selected ancestor body. Adding a
                        // receiver dispatch query here would also reach its overrides.
                        if let Some(Some(target)) = calls.get(&_call_id.to_owned()) {
                            result.rename_calls.push((_call_span.to_owned(), *target));
                        }
                    } else if let Expr {
                        kind: ExprKind::MethodCall { data: call },
                        span: _call_span,
                        ..
                    } = e
                        && let Some(Type::Named(name) | Type::Generic(name, _)) =
                            types.get(&call.object.id())
                        && let Some(class) = symbols.lookup_class(name)
                    {
                        let target =
                            FunctionId::method(TypeId::from_source_name(&class.name), &call.method);
                        result.rename_calls.push((_call_span.to_owned(), target));
                        result.dispatch_sites.insert(_call_span.to_owned(), target);
                        result.dispatches.entry(id).or_default().insert(target);
                    }
                }
                _ => {}
            }
        }
        if initializer {
            result.graph.merge(id, initializer_calls);
        }
        *result.own_effects.entry(id).or_default() |= bits;
        *result.direct.entry(id).or_default() |= bits | compiler_bits;
    }
    result
}

fn capture_unit_declarations(
    program: &Program,
    graph: &CallGraph,
    indirect: &crate::semantic::indirect_lock::IndirectInputs,
    symbol_facts: &crate::semantic::analysis_symbols::Facts,
    symbols: &crate::semantic::symbols::SymbolTable,
) -> CapturedUnit {
    // Bodiless interface contracts (e.g. prelude `Into::into`) are callable
    // signatures, not functions. Calls through them stay unresolved/unknown.
    let mut unit_graph = CallGraph::default();
    for (id, sites) in graph.iter() {
        let contract = id.namespace().is_none()
            && id.synthetic_kind() != crate::qualified_name::SyntheticKind::InterfaceDefault
            && id
                .owner()
                .is_some_and(|owner| symbols.lookup_interface(owner.as_ref()).is_some())
            && sites.targets.is_empty()
            && !sites.has_unknown;
        if !contract {
            unit_graph.merge(*id, sites.clone());
        }
    }
    let mut result = CapturedUnit {
        graph: unit_graph,
        indirect: indirect::Inputs {
            values: indirect
                .values
                .iter()
                .map(|value| (value.target, value.bit, value.key.clone()))
                .collect(),
            calls: indirect.calls.clone(),
        },
        semantic: semantic::Captured::default(),
        symbols: symbol_facts.clone(),
        symbol_owners: symbols::owners(program),
        symbol_details: symbols::details(program, symbols),
        declarations: HashMap::new(),
        identities: HashMap::new(),
        lambda_names: HashMap::new(),
        lambda_owners: HashMap::new(),
        rename_calls: Vec::new(),
        direct: HashMap::new(),
        own_effects: HashMap::new(),
        dispatches: HashMap::new(),
        dispatch_sites: HashMap::new(),
        interfaces: Default::default(),
        templates: Default::default(),
    };
    result.interfaces.targets(symbols, &result.graph);
    symbols::declarations(program, &mut result.symbols, symbols);
    result.semantic.rename_relations = rename::relations(program, symbols);
    result
}

fn capture_compiler_effects(
    result: &mut CapturedUnit,
    fact: Option<
        &crate::semantic::effects::EffectSummary<crate::compiler_db::effects::EffectWitness>,
    >,
    id: FunctionId,
    local: Option<
        &crate::semantic::effects::EffectSummary<crate::compiler_db::effects::EffectWitness>,
    >,
) {
    if let Some(summary) = fact {
        result.semantic.compiler_effects.insert(
            id,
            summary.effects().intersection(RuntimeEffects::ALL).bits(),
        );
        let summary = local.unwrap_or(summary);
        use crate::compiler_db::effects::EffectWitness;
        use evidence::{
            CapabilityOperation as Op, Cause, CauseSource, EffectFact, LockRecord, SourcePoint,
            Witness, WitnessKind as Kind,
        };
        let witnesses = (0..RuntimeEffects::BIT_COUNT).filter_map(|bit| {
            let effect = RuntimeEffects::from_bit(bit);
            if !summary.contains(effect) { return None; }
            let witness = match summary.witness(effect) {
                Some(EffectWitness::Lock(w)) => {
                    let mut witness = Witness::new(Kind::Wait);
                    witness.owner_key = Some(w.owner);
                    witness.cause = Some(Cause {
                        source: CauseSource::Captured { span: w.cause.span },
                        operation: Op::from(w.cause.operation.as_ref()),
                        kind: Some(w.cause.kind),
                        is_conservative: w.cause.is_conservative,
                        lock: w.cause.lock.as_ref().map(|lock| Box::new(LockRecord {
                            mode: lock.mode.as_ref().into(), target: Some(SourcePoint::Captured(lock.target)),
                            ty: lock.r#type.clone(), type_display: None, expression: None,
                        })),
                    });
                    witness
                }
                Some(EffectWitness::ExplicitPanic {owner, source}) | Some(EffectWitness::Panic {owner, source}) | Some(EffectWitness::Allocation {owner, source}) => {
                    let panic = !matches!(summary.witness(effect), Some(EffectWitness::Allocation { .. }));
                    let mut witness = Witness::new(if panic { Kind::Panic } else { Kind::Allocation });
                    witness.owner_key = Some(*owner);
                    witness.cause = Some(Cause::captured(Span::in_file(crate::diagnostics::FileId(source.0), source.1, source.2, 0, 0), if panic { Op::PanicGuard } else { Op::Allocation }));
                    witness
                }
                Some(EffectWitness::External(target)) => {
                    let mut witness = Witness::new(Kind::ExternalBoundary);
                    witness.target = Some(target.to_string());
                    witness.target_key = Some(*target);
                    witness
                }
                Some(EffectWitness::Helper { reason, owner, source }) => {
                    let mut witness = Witness::new(Kind::Nonpreemptible);
                    witness.owner_key = Some(*owner);
                    witness.reason = Some(format!("{reason:?}: synchronous helper may run in a nonpreemptible region; loop safepoints are separate potential preemption points, subject to runtime/platform gating"));
                    witness.cause = Some(Cause::captured(Span::in_file(crate::diagnostics::FileId(source.0), source.1, source.2, 0, 0), match reason {
                        crate::semantic::concurrency::NonpreemptibleReason::Loop => Op::SynchronousLoop,
                        crate::semantic::concurrency::NonpreemptibleReason::Recursion => Op::SynchronousRecursion,
                    }));
                    witness
                }
                None => Witness::new(Kind::Unavailable),
            };
            if witness.owner_key.is_some_and(|owner| owner != id) { return None; }
            // Keep compiler identities typed until snapshot source resolution.
            Some(EffectFact { effect: effect.bits(), witness, paths: None })
        }).collect();
        result.semantic.witnesses.insert(id, witnesses);
    }
}

#[derive(Clone, Copy)]
struct CapturedBodyRoot<'a> {
    id: FunctionId,
    span: Span,
    body_id: BodyId,
    body: AstEvent<'a>,
}

fn capture_body_roots<'a>(
    program: &'a Program,
    index: Option<&crate::compiler_db::ids::BodyIndex>,
) -> Vec<CapturedBodyRoot<'a>> {
    let mut pending = Vec::new();
    for item in &program.items {
        match item {
            Item::Function(f) => pending.push(CapturedBodyRoot {
                id: FunctionId::free(&f.name),
                span: f.span,
                body_id: f.body.id,
                body: AstEvent::Block(&f.body),
            }),
            Item::Class(c) => {
                for field in &c.fields {
                    if let Some(expr) = &field.initializer
                        && let Some(body) = index.and_then(|i| i.initializer_body(expr.id()))
                    {
                        pending.push(CapturedBodyRoot {
                            id: FunctionId::synthetic_method(
                                TypeId::local(&c.name),
                                format!("$static${}", field.name),
                                crate::qualified_name::SyntheticKind::StaticInitializer,
                            ),
                            span: field.span,
                            body_id: body,
                            body: AstEvent::Expr(expr),
                        });
                    }
                }
                for m in &c.methods {
                    // Injected copies retain the original file's source span.
                    pending.push(CapturedBodyRoot {
                        id: FunctionId::method(TypeId::local(&c.name), &m.name),
                        span: m.span,
                        body_id: m.body.id,
                        body: AstEvent::Block(&m.body),
                    });
                }
                for init in &c.constructors {
                    pending.push(CapturedBodyRoot {
                        id: FunctionId::method(TypeId::local(&c.name), "init"),
                        span: init.span,
                        body_id: init.body.id,
                        body: AstEvent::Block(&init.body),
                    });
                }
            }
            Item::Interface(i) => {
                for m in &i.methods {
                    if let Some(body) = &m.default_body {
                        pending.push(CapturedBodyRoot {
                            id: FunctionId::synthetic_method(
                                TypeId::local(&i.name),
                                format!("$default${}", m.name),
                                crate::qualified_name::SyntheticKind::InterfaceDefault,
                            ),
                            span: m.span,
                            body_id: body.id,
                            body: AstEvent::Block(body),
                        });
                    }
                }
            }
            _ => {}
        }
    }
    pending
}

/// Whether `id` is a call resolved to the builtin `print`/`println`.
fn is_output_call(calls: &IdMap<ExprId, Option<FunctionId>>, id: ExprId) -> bool {
    calls
        .get(&id)
        .and_then(Option::as_ref)
        .is_some_and(|target| target.output().is_some())
}

struct CaptureExpressionContext<'a> {
    id: FunctionId,
    types: &'a IdMap<ExprId, Type>,
    calls: &'a IdMap<ExprId, Option<FunctionId>>,
    symbols: &'a crate::semantic::symbols::SymbolTable,
    builtin_aliases: &'a HashMap<String, String>,
}

impl CaptureExpressionContext<'_> {
    fn effects(&self, e: &Expr) -> u8 {
        let Self {
            id: _,
            types,
            calls,
            symbols,
            builtin_aliases,
        } = *self;
        match e {
            Expr {
                kind: ExprKind::String { .. },
                ..
            }
            | Expr {
                kind: ExprKind::New { .. },
                ..
            }
            | Expr {
                kind: ExprKind::ArrayLiteral { .. },
                ..
            }
            | Expr {
                kind: ExprKind::ObjectLiteral { .. },
                ..
            } => RuntimeEffects::MAY_ALLOCATE.bits(),
            // Select parks the task. Its case expressions/bodies are
            // visited independently below.
            Expr {
                kind: ExprKind::Select { .. },
                ..
            } => RuntimeEffects::MAY_ALLOCATE
                .union(RuntimeEffects::MAY_SUSPEND)
                .union(RuntimeEffects::MAY_PREEMPT)
                .union(RuntimeEffects::MAY_PANIC)
                .bits(),
            Expr {
                kind: ExprKind::Binary { data: b },

                id: _b_id,
                ..
            } if b.op == BinOp::Add
                && matches!(types.get(&_b_id.to_owned()), Some(Type::String)) =>
            {
                willow_abi::runtime_symbol("willow_string_concat")
                    .expect("string concat ABI")
                    .effects()
                    .bits()
            }
            Expr {
                kind: ExprKind::Print { .. },
                ..
            } => RuntimeEffects::ALL.bits(),
            Expr {
                kind: ExprKind::Binary { data: b },

                id: _b_id,
                ..
            } if b.op == BinOp::Add
                && !matches!(
                    types.get(&_b_id.to_owned()),
                    Some(
                        Type::I8
                            | Type::I16
                            | Type::I32
                            | Type::U16
                            | Type::U32
                            | Type::U64
                            | Type::Char
                            | Type::U8
                            | Type::I64
                            | Type::F64
                    )
                ) =>
            {
                RuntimeEffects::ALL.bits()
            }
            Expr {
                kind: ExprKind::MethodCall { .. },
                ..
            } => calls
                .get(&e.id())
                .and_then(|target| target.as_ref())
                .and_then(crate::semantic::intrinsics::builtin_target_effects)
                .map_or(0, |effects| effects.bits()),
            // Both bare/imported calls and qualified static-call syntax resolve
            // to the same output identity. Capture before namespace handling,
            // which cannot classify the synthetic output owner.
            Expr {
                kind: ExprKind::Call { .. },
                ..
            }
            | Expr {
                kind: ExprKind::StaticCall { .. },
                ..
            } if is_output_call(calls, e.id()) => calls
                .get(&e.id())
                .and_then(Option::as_ref)
                .and_then(crate::semantic::intrinsics::builtin_target_effects)
                .map_or(0, |effects| {
                    effects.intersection(RuntimeEffects::ALL).bits()
                }),
            Expr {
                kind: ExprKind::StaticCall { .. },
                ..
            } => calls
                .get(&e.id())
                .and_then(|target| target.as_ref())
                .filter(|target| {
                    target
                        .owner()
                        .is_some_and(|owner| symbols.lookup_class(&owner).is_none())
                })
                .and_then(|target| {
                    crate::semantic::intrinsics::builtin_static_effects(target, builtin_aliases)
                })
                .map_or(0, |effects| effects.bits()),
            Expr {
                kind: ExprKind::Call { data: c },

                id: _c_id,
                ..
            } if symbols
                .lookup_func(&c.callee)
                .is_none_or(|f| f.declaration_span.end == 0) =>
            {
                // Source panic lowers to the recoverable raising helper, not
                // the fatal legacy entry point. Include its payload allocation.
                // The language wait operations lower to poll states, not the
                // foreign/native adapters whose ABI also permits blocking.
                let builtin = calls
                    .get(&_c_id.to_owned())
                    .and_then(Option::as_ref)
                    .and_then(|id| id.builtin());
                if builtin.is_some_and(crate::semantic::intrinsics::FreeBuiltin::suspends) {
                    return RuntimeEffects::MAY_SUSPEND.bits();
                }
                let runtime = if builtin == Some(crate::semantic::intrinsics::FreeBuiltin::Panic) {
                    Some("willow_panic_raise")
                } else {
                    builtin.and_then(crate::semantic::intrinsics::FreeBuiltin::runtime)
                };
                runtime
                    .and_then(willow_abi::runtime_symbol)
                    .map_or(0, |s| s.effects().intersection(RuntimeEffects::ALL).bits())
            }
            _ => 0,
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Keep the exhaustive expression dispatch and its source-order behavior together; named AST fields expand the patterns"
    )]
    fn capture(
        &self,
        e: &Expr,
        result: &mut CapturedUnit,
        bits: &mut u8,
    ) -> (u8, Span, &'static str) {
        let Self {
            id,
            types,
            calls,
            symbols,
            builtin_aliases,
        } = *self;
        if let Expr {
            kind: ExprKind::Match { data: m },
            ..
        } = e
            && let Expr {
                kind: ExprKind::FieldAccess { field: name, .. },
                ..
            } = m.scrutinee.as_ref()
        {
            let label = crate::semantic::type_checker::expr_text::simple_expr_text(&m.scrutinee)
                .unwrap_or_else(|| format!("(...).{name}"));
            result
                .semantic
                .field_call_names
                .insert(m.scrutinee.span(), label);
        }
        if let Some(target) = calls.get(&e.id()) {
            let operation = match e {
                Expr { kind: ExprKind::Call { data: c }, span: _c_span,  .. } => Some(if c.callee == "$field_callable" {
                    result
                        .semantic
                        .field_call_names
                        .get(&_c_span.to_owned())
                        .cloned()
                        .unwrap_or_else(|| c.callee.clone())
                } else {
                    c.callee.clone()
                }),
                Expr { kind: ExprKind::MethodCall { data: c },   .. } => Some(c.method.as_str().to_owned()),
                Expr { kind: ExprKind::StaticCall { data: c },   .. } => Some(QualifiedName::join(&c.class, &c.method)),
                Expr { kind: ExprKind::New { data: c },  id: _c_id, .. } if types.get(&_c_id.to_owned()).is_some_and(|ty| {
                    matches!(ty, Type::Named(name) if symbols.lookup_class(name).is_some_and(|class| class.constructor.is_some()))
                }) => Some(QualifiedName::join(&c.class_name, "init")),
                _ => None,
            };
            let source_function = matches!(e, Expr { kind: ExprKind::Call { data: call },   .. }
                if symbols.lookup_func(&call.callee).is_some_and(|f| f.declaration_span.end != 0));
            let builtin = !source_function
                && target.as_ref().is_some_and(|target| {
                    crate::semantic::intrinsics::builtin_target_effects(target)
                        .or_else(|| {
                            crate::semantic::intrinsics::builtin_static_effects(
                                target,
                                builtin_aliases,
                            )
                        })
                        .is_some()
                });
            if builtin && let Some(target) = target {
                result.semantic.builtin_calls.push((id, e.span(), *target));
                if let Some(operation) = &operation {
                    let operation = match &e.kind {
                        ExprKind::MethodCall { data: call }
                            if matches!(types.get(&call.object.id()), Some(Type::String)) =>
                        {
                            format!("String.{}", call.method)
                        }
                        _ => operation.clone(),
                    };
                    let runtime = crate::semantic::intrinsics::builtin_target_effects(target)
                        .or_else(|| {
                            crate::semantic::intrinsics::builtin_static_effects(
                                target,
                                builtin_aliases,
                            )
                        })
                        .expect("resolved builtin effects");
                    let normal = crate::semantic::intrinsics::builtin_contract_effects(
                        target,
                        builtin_aliases,
                    )
                    .expect("resolved builtin contract");
                    let panic =
                        target.builtin() == Some(crate::semantic::intrinsics::FreeBuiltin::Panic);
                    result.semantic.builtin_effect_paths(
                        id,
                        e.span(),
                        &operation,
                        normal.contains(RuntimeEffects::MAY_ALLOCATE),
                        panic
                            || (runtime.contains(RuntimeEffects::MAY_ALLOCATE)
                                && runtime.contains(RuntimeEffects::MAY_PANIC)),
                    );
                }
            }
            if !builtin && let Some(operation) = operation {
                if let Some(keyword) = e.spawn_keyword() {
                    result.semantic.spawn_sites.insert(e.span(), keyword);
                }
                result.semantic.call_sites.push(semantic::CapturedCallSite {
                    caller: id,
                    span: e.span(),
                    target: *target,
                    operation,
                });
            }
        }
        if let Expr {
            kind: ExprKind::Binary { data: binary },
            ..
        } = e
            && binary.op == BinOp::Add
            && matches!(types.get(&e.id()), Some(Type::String))
        {
            let effects = self.effects(e);
            result.semantic.builtin_effect_paths(
                id,
                e.span(),
                "String.concat",
                true,
                effects & RuntimeEffects::MAY_PANIC.bits() != 0,
            );
        }
        // A resolved enum variant has no callable body. Keep its
        // allocation bound tied to the construction site rather
        // than exposing a propagated bit without any witness.
        if matches!(
            e,
            Expr {
                kind: ExprKind::StaticCall { .. },
                ..
            }
        ) && calls
            .get(&e.id())
            .and_then(|target| *target)
            .and_then(|target| target.owner_type())
            .is_some_and(|owner| symbols.lookup_enum(&owner.to_string()).is_some())
        {
            *bits |= RuntimeEffects::MAY_ALLOCATE.bits();
            result.semantic.capability(
                id,
                RuntimeEffects::MAY_ALLOCATE.bits(),
                e.span(),
                "enum-allocation",
            );
        }
        let spawned = e.spawn_keyword().is_some();
        let effects = if spawned {
            (self.effects(e) & !RuntimeEffects::MAY_SUSPEND.bits())
                | RuntimeEffects::MAY_ALLOCATE.bits()
        } else {
            self.effects(e)
        };
        if let Some(intrinsic) = calls
            .get(&e.id())
            .and_then(|target| target.as_ref())
            .and_then(Intrinsic::from_function_id)
        {
            let operation = match intrinsic {
                Intrinsic::ChannelSend => Some("channel-send"),
                Intrinsic::ChannelRecv => Some("channel-recv"),
                Intrinsic::ChannelRecvOpt => Some("channel-recv-opt"),
                _ => None,
            };
            if let Some(operation) = operation {
                result
                    .semantic
                    .channel_site(id, e.span(), operation, spawned);
            }
        }
        let operation = match e {
            Expr {
                kind: ExprKind::String { .. },
                ..
            } => "string-literal-allocation",
            Expr {
                kind: ExprKind::New { .. },
                ..
            } => "object-allocation",
            Expr {
                kind: ExprKind::ArrayLiteral { .. },
                ..
            } => "array-allocation",
            Expr {
                kind: ExprKind::ObjectLiteral { .. },
                ..
            } => "object-literal-allocation",
            Expr {
                kind: ExprKind::Select { .. },
                ..
            } => "select",
            Expr {
                kind: ExprKind::Print { .. },
                ..
            } => "print",
            Expr {
                kind: ExprKind::Call { .. },
                ..
            }
            | Expr {
                kind: ExprKind::StaticCall { .. },
                ..
            } if is_output_call(calls, e.id()) => "print",
            Expr {
                kind: ExprKind::Binary { data: b },

                id: _b_id,
                ..
            } if matches!(types.get(&_b_id.to_owned()), Some(Type::String)) => {
                "string-concatenation"
            }
            Expr {
                kind: ExprKind::Binary { .. },
                ..
            } => "non-scalar-addition",
            Expr {
                kind: ExprKind::MethodCall { .. },
                ..
            } => "builtin-method-call",
            Expr {
                kind: ExprKind::Call { .. },
                ..
            }
            | Expr {
                kind: ExprKind::StaticCall { .. },
                ..
            } => "builtin-call",
            _ => "expression",
        };
        if effects != 0 {
            result.semantic.capability(id, effects, e.span(), operation);
        }
        // Retain each resolved wait site, even when another operation already
        // owns the summary's suspension bit. The wire field `awaited_type`
        // describes the join receiver; it does not enable removed syntax.
        if let Some(target) = calls.get(&e.id()).and_then(Option::as_ref) {
            match (e, Intrinsic::from_function_id(target)) {
                (
                    Expr {
                        kind: ExprKind::MethodCall { data: call },
                        ..
                    },
                    Some(Intrinsic::TaskJoin | Intrinsic::TaskJoinResult),
                ) => {
                    result.semantic.await_type(
                        id,
                        e.span(),
                        types.get(&call.object.id()),
                        true,
                        spawned,
                    );
                }
                (
                    Expr {
                        kind: ExprKind::Call { .. },
                        ..
                    },
                    _,
                ) if matches!(
                    target.builtin(),
                    Some(
                        crate::semantic::intrinsics::FreeBuiltin::Sleep
                            | crate::semantic::intrinsics::FreeBuiltin::Yield
                    )
                ) =>
                {
                    result
                        .semantic
                        .await_type(id, e.span(), Some(&Type::Void), true, spawned);
                }
                _ => {}
            }
        }
        (effects, e.span(), operation)
    }
}

pub(crate) fn snapshot(
    frontend: &crate::Frontend,
    entry: &Path,
    source: &str,
    project: Option<&Path>,
) -> Result<Snapshot> {
    snapshot_with_boundary(
        frontend,
        entry,
        source,
        project,
        SnapshotBoundary::default(),
    )
}

type DispatchDependents<'a> = &'a dyn Fn(&[Function], &[String], usize) -> Vec<Function>;
// The public graph merges template instances. Precise flow unions are
// addressed before that merge, so retain just their concrete lexical inputs.
#[derive(Default)]
pub(crate) struct FlowOrigins {
    lexical: HashMap<String, Vec<(String, Option<FunctionId>, String)>>,
    // A value is resolved under the imports of its creator. Preserve even
    // negative resolutions, which are opaque candidates in the full graph.
    values: HashMap<CallKey, Option<CallKey>>,
}
pub(crate) fn resident_snapshot(
    frontend: &crate::Frontend,
    entry: &Path,
    source: &str,
    project: Option<&Path>,
) -> Result<(Snapshot, FlowOrigins)> {
    let origins = std::cell::RefCell::default();
    let snapshot = snapshot_with_boundary(
        frontend,
        entry,
        source,
        project,
        SnapshotBoundary {
            flow_origins: Some(&origins),
            ..Default::default()
        },
    )?;
    Ok((snapshot, origins.into_inner()))
}
type InstanceCapture = Vec<(String, String, Vec<String>)>;
type RetainedFunction<'a> = &'a dyn Fn(&str) -> Option<Function>;
#[derive(Default)]
struct SnapshotBoundary<'a> {
    scoped: Option<&'a effect_cache::resident::RegionSources<'a>>,
    effect_reuse: Option<&'a effect_cache::GraphReuse>,
    instances: Option<&'a std::cell::RefCell<InstanceCapture>>,
    flow_origins: Option<&'a std::cell::RefCell<FlowOrigins>>,
    functions: HashMap<(UnitId, FunctionId), Function>,
    synthetic: Vec<Function>,
    dispatch: Option<&'a std::cell::RefCell<Option<incremental_dispatch::State>>>,
    dispatch_retired: Option<&'a std::collections::HashSet<String>>,
    dispatch_dependents: Option<DispatchDependents<'a>>,
    retained_id: Option<RetainedFunction<'a>>,
    fixed_ids: Option<&'a std::cell::RefCell<std::collections::HashSet<String>>>,
    retained: Option<&'a dyn Fn(UnitId, FunctionId) -> Option<Function>>,
    bodyless: Option<&'a dyn Fn(UnitId, FunctionId) -> Option<RuntimeEffects>>,
    indirect: Option<&'a HashMap<UnitId, indirect::Inputs>>,
    generics: Option<&'a HashMap<UnitId, generics::Source>>,
}
#[allow(
    clippy::too_many_lines,
    reason = "full and delta snapshots share one ordered assembly pipeline; retained boundary identities must be reconciled before dispatch, generic aggregation, effect propagation and the final digest"
)]
fn snapshot_with_boundary(
    frontend: &crate::Frontend,
    entry: &Path,
    source: &str,
    project: Option<&Path>,
    context: SnapshotBoundary<'_>,
) -> Result<Snapshot> {
    let SnapshotBoundary {
        scoped,
        effect_reuse,
        instances: retained_instances,
        flow_origins,
        functions: boundary,
        synthetic: retained_synthetic,
        dispatch: retained_dispatch,
        dispatch_retired,
        dispatch_dependents,
        retained_id,
        fixed_ids,
        retained,
        bodyless: retained_bodyless,
        indirect: retained_indirect,
        generics: selected_generic_sources,
    } = context;
    // A full snapshot, or a patch whose generic sources were reselected,
    // rebuilds generic restoration, aggregation, source edges and spellings.
    let regenerates_generics = retained.is_none() || selected_generic_sources.is_some();
    let generic_sources = selected_generic_sources.unwrap_or(&frontend.db.generic_sources);
    let workspace = match scoped {
        Some(scope) => scope.domain.workspace.clone(),
        None => std::fs::canonicalize(project.unwrap_or(entry.parent().context("entry parent")?))?
            .to_str()
            .context("non UTF-8 workspace")?
            .to_string(),
    };
    let mut captured = frontend
        .db
        .effects
        .analysis
        .borrow_mut()
        .take()
        .context("analysis capture disabled")?;
    if regenerates_generics {
        generics::restore(generic_sources, &mut captured);
    }
    let SourceIndex {
        paths,
        namespaces,
        programs,
        sources,
        fingerprints,
        symbol_names,
        bridge_declarations,
    } = match scoped {
        Some(scope) => SourceIndex::region(scope, &captured)?,
        None => SourceIndex::new(frontend, entry, source, &captured, retained.is_none())?,
    };
    let (aliases, item_imports) =
        import_aliases(frontend, &programs, &mut captured, retained.is_none());
    if let Some(inputs) = retained_indirect {
        for (&unit, capture) in &mut captured {
            capture.indirect = inputs.get(&unit).cloned().unwrap_or_default();
        }
    }
    let resolver = CallResolver {
        source_boundary: scoped.is_some(),
        frontend,
        captured: &captured,
        namespaces: &namespaces,
        aliases: &aliases,
        resolutions: Default::default(),
    };
    let resolve = |unit: UnitId, id: FunctionId| resolver.resolve(unit, id);
    let mut nodes = function_nodes(&captured, &paths, &resolve, boundary, retained)?;
    if let Some(retained) = retained {
        retain_direct_targets(&captured, &resolve, &mut nodes, retained);
    }
    attach_rename_calls(&captured, &paths, &resolve, &mut nodes);
    // Declared types whose calls have no Willow body: an implicit memberwise
    // `init` only stores fields (the `new` site already carries the
    // allocation), and a variant constructor boxes its payload. Indexed once
    // so each call target is classified in O(1).
    let (bodyless, module_aliases) = bodyless_types(&programs, retained.is_none());
    let bodyless_effects = |(unit, target): &(UnitId, FunctionId)| {
        if let Some(retained) = retained_bodyless {
            return retained(*unit, *target);
        }
        let is_enum = *bodyless.get(&(*unit, target.owner()?.as_ref()))?;
        constructor_effects(is_enum, *target)
    };
    // Effects of call targets with no Willow body: intrinsics, implicit
    // initializers, variant constructors and builtin statics.
    let bodyless_target_effects = |unit: UnitId, target: &FunctionId| {
        crate::semantic::intrinsics::builtin_target_effects(target)
            .or_else(|| bodyless_effects(&resolve(unit, *target)))
            .or_else(|| {
                crate::semantic::intrinsics::builtin_static_effects(target, &module_aliases[&unit])
            })
    };
    if let Some(retained) = retained {
        retain_indirect_targets(&captured, &resolve, &mut nodes, retained);
    }
    if let Some(origins) = flow_origins {
        let mut out = origins.borrow_mut();
        for (&unit, capture) in &captured {
            for target in capture.indirect.values.iter().filter_map(|v| v.0) {
                let key = resolve(unit, target);
                out.values
                    .insert((unit, target), nodes.contains_key(&key).then_some(key));
            }
        }
    }
    // The compiler solves each unit in its own scope. A snapshot closes
    // unresolved calls across all units, including importing consumers.
    let mut supplied = Vec::new();
    if let Some(scope) = scoped {
        for (&unit, capture) in &captured {
            if !capture
                .indirect
                .calls
                .iter()
                .any(|call| call.targets.is_none())
            {
                continue;
            }
            for ((creator, target), bit, key) in frontend
                .db
                .effects
                .workspace_candidates(&capture.indirect.calls)
            {
                if creator == unit {
                    continue;
                }
                let resolved = match target {
                    Some(id) => *scope
                        .domain
                        .flows
                        .values
                        .get(&(creator, id))
                        .context("missing workspace value origin")?,
                    None => None,
                };
                if let Some(k) = resolved
                    && !nodes.contains_key(&k)
                {
                    let function = retained
                        .and_then(|lookup| lookup(k.0, k.1))
                        .context("missing workspace candidate projection")?;
                    nodes.insert(k, function);
                }
                supplied.push((resolved, bit, key));
            }
        }
        if !supplied.is_empty() {
            crate::query_stats::query_cache(|| {
                serde_json::json!({"workspace_values":{"targets":supplied.len()}}).to_string()
            });
        }
    }
    let indirect::Inferred {
        functions: indirect_functions,
        calls: indirect_calls,
        sites: indirect_sites,
    } = indirect::infer(&captured, &nodes, &resolve, &supplied);
    let incomplete_indirect: std::collections::HashSet<_> = indirect_functions
        .iter()
        .filter(|f| f.unknown)
        .map(|f| f.id.as_str())
        .collect();
    let mut edges = HashMap::<(UnitId, FunctionId), BTreeSet<String>>::new();
    for (&unit, capture) in &captured {
        for (&id, locations) in &capture.declarations {
            let node = nodes
                .get_mut(&resolve(unit, id))
                .expect("captured declarations were inserted into the function node map");
            attach_declaration(node, capture, id, locations, &paths, &fingerprints)?;
        }
        let calls = CallSites {
            unit,
            capture,
            paths: &paths,
            resolve: &resolve,
            indirect_calls: &indirect_calls,
            incomplete_indirect: &incomplete_indirect,
            bodyless_target_effects: &bodyless_target_effects,
        };
        calls.attach(&mut nodes, &mut edges);
    }
    let interface_routing = interfaces::route(
        captured
            .iter()
            .map(|(&unit, capture)| (unit, &capture.interfaces)),
        &nodes,
        &resolve,
        &mut edges,
    );
    // A dependency checker cannot see subclasses declared by its consumers.
    // Complete virtual dispatch from all checked declarations. Group identical
    // receiver/method queries and share each union, avoiding Q * D new edges.
    let classes = if retained.is_some() && scoped.is_none() {
        Vec::new()
    } else {
        dispatch_classes(&programs, &nodes, &resolve, &paths)
    };
    let dispatches = dispatch_queries(&captured, &resolve);
    let mut dispatch_changed_ids = std::collections::HashSet::new();
    let mut retained_synthetic = retained_synthetic;
    let mut dispatch = if let Some(retained_dispatch) = retained_dispatch {
        let owners = dispatch_owners(dispatch_retired, &captured, &nodes, &resolve, &dispatches);
        let retained = RetainedDispatch {
            state: retained_dispatch,
            dependents: dispatch_dependents,
            retained_id,
        };
        retained.complete(
            owners,
            &classes,
            &dispatches,
            &mut dispatch_changed_ids,
            &mut retained_synthetic,
        )
    } else if let (Some(_), Some(lookup)) = (scoped, retained_id) {
        // Declarations and the class forest are invariant in a body region.
        // Link the changed caller to the existing shared dispatch node. Its
        // outgoing edges stay in the original record, even for wide unions.
        let mut result = dispatch::Dispatch {
            functions: Vec::new(),
            queries: HashMap::new(),
            #[cfg(test)]
            visits: 0,
        };
        let mut local: HashMap<_, _> =
            dispatch::complete(&classes, &dispatches.keys().cloned().collect())
                .functions
                .into_iter()
                .map(|f| (f.id.clone(), f))
                .collect();
        for (&unit, capture) in &captured {
            for target in capture.dispatches.values().flatten() {
                let (owner, method) = resolve(unit, *target);
                let receiver = method.owner().context("missing dispatch receiver")?;
                let key = (class_key(owner, &receiver), method.name().to_string());
                if result.queries.contains_key(&key) {
                    continue;
                }
                let name = QualifiedName::join(format_args!("$dispatch${receiver}"), &key.1);
                let id = node_id(&paths[&owner], &name);
                let source_id = node_id(
                    &paths[&owner],
                    &QualifiedName::join(
                        format_args!("$dispatch${}", generics::source_spelling(&receiver)),
                        &key.1,
                    ),
                );
                let mut union = if let Some(union) = lookup(&id).or_else(|| lookup(&source_id)) {
                    union
                } else {
                    // The first use of an imported concrete receiver creates
                    // its method in the provider before publishing the caller.
                    // Reuse that method as the implementation of the new
                    // dispatch slot, without hydrating the provider program.
                    let union = local
                        .remove(&id)
                        .or_else(|| {
                            let scope = scoped?;
                            let class = scope.domain.instance_dispatch(owner, method, &key.0)?;
                            dispatch::complete(
                                &[class],
                                &std::collections::HashSet::from([key.clone()]),
                            )
                            .functions
                            .into_iter()
                            .next()
                        })
                        .context("missing retained dispatch union")?;
                    dispatch_changed_ids.insert(union.id.clone());
                    union
                };
                let id = union.id.clone();
                // The selected closure supplies the current implementation
                // bounds. Do not seed this patch with old transitive bits.
                union.runtime_effects = 0;
                union.unknown = false;
                result.queries.insert(key, id);
                result.functions.push(union);
            }
        }
        result
    } else {
        dispatch::complete(&classes, &dispatches.keys().cloned().collect())
    };
    complete_unknown_dispatch(
        &mut dispatch,
        &dispatches,
        &nodes,
        &mut dispatch_changed_ids,
    );
    apply_dispatch_queries(dispatches, &dispatch.queries, &mut edges);
    let dispatch_sites = dispatch_sites(&captured, &resolve, &dispatch.queries, &paths);
    let mut semantic = semantic::finish(
        &captured,
        &paths,
        &nodes,
        &resolve,
        &|unit, target| bodyless_target_effects(unit, target).is_some(),
        &fingerprints,
        &semantic::CallSiteBounds {
            dispatch: &dispatch_sites,
            indirect: &indirect_sites,
        },
    )?;
    attach_dispatch_targets(&mut semantic, &dispatch_sites);
    let spawn_sites: HashMap<_, _> = captured
        .values()
        .flat_map(|capture| {
            capture
                .semantic
                .spawn_sites
                .iter()
                .map(|(&site, &keyword)| (site, keyword))
        })
        .collect();
    attach_interface_calls(&mut semantic, interface_routing.calls, &paths, &spawn_sites);
    for (key, targets) in edges {
        nodes
            .get_mut(&key)
            .expect("call edges are recorded only for existing caller nodes")
            .callees = targets.into_iter().collect();
    }
    let captured_ids = captured_function_ids(&captured, &nodes, &resolve);
    let indirect_ids: std::collections::HashSet<_> = indirect_functions
        .iter()
        .map(|function| function.id.clone())
        .collect();
    let functions: Vec<_> = nodes
        .into_values()
        .chain(dispatch.functions)
        .chain(indirect_functions)
        .chain(interface_routing.functions)
        .collect();
    let produced = ProducedIds {
        captured: &captured_ids,
        dispatch: &dispatch_changed_ids,
        indirect: &indirect_ids,
    };
    let mut functions = produced.merge_synthetic(functions, retained_synthetic, fixed_ids);
    if retained.is_some() {
        attach_retained_panic_evidence(&captured, &paths, &resolve, &functions, &mut semantic);
    }
    // Instance graph node numbers follow this order; the node map has none.
    functions.sort_by(|a, b| a.id.cmp(&b.id));
    if scoped.is_some() {
        // Several concrete call keys can resolve to one retained source
        // shard. Keep those keys through call resolution, then emit the
        // boundary once, with all use sites and any recursive peer bounds.
        functions.dedup_by(|next, first| {
            if next.id != first.id || produced.contains(&first.id) {
                return false;
            }
            first.rename_calls.append(&mut next.rename_calls);
            first.runtime_effects |= next.runtime_effects;
            true
        });
    }
    let instance_ids: Vec<String> = functions.iter().map(|f| f.id.clone()).collect();
    let instance_callees: Vec<Vec<String>> = functions.iter().map(|f| f.callees.clone()).collect();
    let merged = if regenerates_generics {
        generics::aggregate(generic_sources, &paths, &mut functions, &mut semantic)
    } else {
        HashMap::new()
    };
    if let Some(origins) = flow_origins
        && !merged.is_empty()
    {
        let mut roots = HashMap::new();
        for (unit, capture) in &captured {
            for (&id, name) in &capture.lambda_names {
                let raw = node_id(&paths[unit], name);
                if merged.get(&raw).is_some_and(|key| key != &raw) {
                    roots.insert(raw, capture.lambda_owners[&id]);
                }
            }
        }
        if !roots.is_empty() {
            let mut out = origins.borrow_mut();
            for (id, targets) in instance_ids.iter().zip(&instance_callees) {
                if id.starts_with("$indirect-arity:")
                    && id.contains(":flow:")
                    && targets.iter().any(|t| roots.contains_key(t))
                {
                    out.lexical.insert(
                        id.clone(),
                        targets
                            .iter()
                            .map(|t| {
                                (
                                    merged.get(t).unwrap_or(t).clone(),
                                    roots.get(t).copied(),
                                    t.clone(),
                                )
                            })
                            .collect(),
                    );
                }
            }
        }
    }
    if let Some(output) = retained_instances {
        output.borrow_mut().extend(
            instance_ids
                .iter()
                .zip(&instance_callees)
                .filter(|(id, _)| retained.is_none() || produced.contains(id))
                .map(|(id, callees)| {
                    (
                        id.clone(),
                        merged.get(id).unwrap_or(id).clone(),
                        callees.clone(),
                    )
                }),
        );
    }
    attach_item_imports(&mut functions, item_imports, &paths);
    normalize_functions(&mut functions);
    // Compiler format revision plus build source stamp: snapshots never silently
    // cross a compiler change, even when Cargo's package version stays fixed.
    let compiler = scoped.map_or_else(storage::compiler_stamp, |scope| {
        scope.domain.compiler.clone()
    });
    let compatibility = if let Some(scope) = scoped {
        scope.domain.compatibility.clone()
    } else {
        hash(compatibility_config(frontend, entry, project)?)
    };
    // The bundled standard library is not workspace source. Its bodies give
    // workspace calls their effects above, but it has no editable symbols or
    // references.
    if let Some(scope) = scoped {
        captured.retain(|unit, _| !scope.domain.bundled.contains(unit));
    } else {
        for file in &frontend.module_graph.files {
            if file.is_bundled() {
                captured.remove(&file.id);
            }
        }
    }
    let symbol_sources = SymbolSources {
        frontend,
        captured: &captured,
        paths: &paths,
        names: &symbol_names,
    };
    symbol_sources.finish(&functions, &mut semantic, retained.is_some())?;
    if regenerates_generics {
        generics::source_edges(
            generic_sources,
            &paths,
            &mut functions,
            &semantic.references,
        );
    }
    semantic.instances =
        graph::Instances::new(&instance_ids, &instance_callees, &merged, &functions);
    if let Some(scope) = scoped {
        scope.attach_packages(&captured, &mut functions, &mut semantic);
    } else {
        packages::attach(frontend, &paths, &captured, &mut functions, &mut semantic)?;
    }
    if retained.is_none() {
        attach_rust_bridges(
            frontend,
            &paths,
            &functions,
            bridge_declarations,
            &mut semantic,
            project,
        )?;
    }
    captured.clear();
    let mut snapshot = Snapshot {
        edit_context: None,
        version: 1,
        compiler,
        compatibility,
        workspace,
        revision: String::new(),
        sources,
        functions,
        semantic,
    };
    higher_order::save_bases(&mut snapshot);
    let spawn_only_edges = semantic::spawn_only_edges(&snapshot);
    if let Some(reuse) = effect_reuse {
        reuse.propagate_boundary(
            &mut snapshot.functions,
            &spawn_only_edges,
            fixed_ids.map(|ids| ids.borrow()).as_deref(),
        );
    } else {
        graph::propagate(&mut snapshot.functions, &spawn_only_edges);
    }
    let present_generics =
        regenerates_generics && has_workspace_generics(frontend, generic_sources);
    let present_awaits = snapshot
        .semantic
        .witnesses
        .values()
        .flatten()
        .any(|fact| fact.witness.awaited.is_some());
    if present_generics || present_awaits {
        let names = display::TypeNames::new(&snapshot);
        if present_generics {
            generics::present_types(&mut snapshot, &names);
        }
        if present_awaits {
            display::present_witness_types(&mut snapshot, &names);
        }
    }
    snapshot.revision = snapshot.digest()?;
    Ok(snapshot)
}

type CallKey = (UnitId, FunctionId);
/// Per consumer unit: local import spelling to target unit, plus the imported
/// item for an item import.
type ImportAliases = HashMap<UnitId, HashMap<String, (UnitId, Option<String>)>>;
/// Item imports to attach as rename sites: consumer, target, item and span.
struct ItemImport<'a> {
    unit: UnitId,
    target: UnitId,
    item: &'a str,
    span: Span,
}
type ItemImports<'a> = Vec<ItemImport<'a>>;

/// Source paths, hashes and token fingerprints of every checked unit.
struct SourceIndex<'a> {
    paths: std::sync::Arc<HashMap<UnitId, String>>,
    namespaces: std::sync::Arc<HashMap<String, UnitId>>,
    programs: HashMap<UnitId, &'a Program>,
    sources: BTreeMap<String, String>,
    fingerprints: HashMap<Span, String>,
    symbol_names: HashMap<UnitId, symbols::Names>,
    bridge_declarations: HashMap<(u32, String), String>,
}
impl<'a> SourceIndex<'a> {
    fn region(
        scope: &'a effect_cache::resident::RegionSources<'a>,
        captured: &HashMap<UnitId, CapturedUnit>,
    ) -> Result<Self> {
        let mut ranges = requested_ranges(captured);
        let mut index = Self {
            paths: std::sync::Arc::clone(&scope.domain.paths),
            namespaces: std::sync::Arc::clone(&scope.domain.namespaces),
            programs: scope.programs.clone(),
            sources: BTreeMap::new(),
            fingerprints: HashMap::new(),
            symbol_names: HashMap::new(),
            bridge_declarations: HashMap::new(),
        };
        // An injected implementation belongs to the consumer but its
        // source ranges belong to the declaring unit. Use the same range
        // producer as a full snapshot and load only the requested slices.
        for &unit in scope.programs.keys() {
            ranges.entry(unit).or_default();
        }
        for (unit, spans) in ranges {
            let path = index.paths.get(&unit).context("missing projected unit")?;
            let source = scope
                .source
                .slice(unit, Path::new(path))
                .context("missing source for a projected body")?;
            // A region may introduce concrete instances at other source
            // intervals. Tokenize only their requested spans in the shared file.
            let tokens = TokenHashes::selected(source.text, source.text_origin, &spans)?;
            for span in spans {
                index.fingerprints.insert(span, tokens.range(span));
            }
            index
                .sources
                .insert(index.paths[&unit].clone(), source.fingerprint.to_owned());
            index.symbol_names.insert(unit, tokens.names);
        }
        Ok(index)
    }
    /// Indexes requested ranges first, then reads/tokenizes one unit at a time.
    /// No workspace-wide token/AST cache is retained by the snapshot adapter.
    fn new(
        frontend: &'a crate::Frontend,
        entry: &Path,
        source: &str,
        captured: &HashMap<UnitId, CapturedUnit>,
        index_bridges: bool,
    ) -> Result<Self> {
        let artifacts = frontend
            .module_graph
            .artifacts
            .as_ref()
            .context("source artifacts")?;
        let mut ranges = requested_ranges(captured);
        let mut bridge_spans: HashMap<UnitId, Vec<(&str, Span)>> = HashMap::new();
        for (unit, program) in std::iter::once((UnitId::ENTRY, &frontend.program)).chain(
            frontend
                .module_graph
                .files
                .iter()
                .map(|m| (m.id, &m.program)),
        ) {
            if !index_bridges {
                continue;
            }
            for item in &program.items {
                if let Item::Function(f) = item
                    && f.rust_bridge.is_some()
                {
                    bridge_spans
                        .entry(unit)
                        .or_default()
                        .push((&f.name, f.span));
                }
            }
        }
        let mut index = Self {
            paths: std::sync::Arc::new(HashMap::from([(
                UnitId::ENTRY,
                entry.to_string_lossy().into_owned(),
            )])),
            namespaces: std::sync::Arc::default(),
            programs: HashMap::from([(UnitId::ENTRY, &frontend.program)]),
            sources: BTreeMap::new(),
            fingerprints: HashMap::new(),
            symbol_names: HashMap::new(),
            bridge_declarations: HashMap::new(),
        };
        let entry_path = index.paths[&UnitId::ENTRY].clone();
        index.index_unit(
            UnitId::ENTRY,
            entry_path,
            source,
            &mut ranges,
            &mut bridge_spans,
        )?;
        for m in &frontend.module_graph.files {
            let path = source_path(&m.path)?.to_string_lossy().into_owned();
            std::sync::Arc::make_mut(&mut index.paths).insert(m.id, path.clone());
            std::sync::Arc::make_mut(&mut index.namespaces)
                .insert(m.identity_path().to_string(), m.id);
            index.programs.insert(m.id, &m.program);
            let source = artifacts.source(m.id.file_id())?;
            index.index_unit(m.id, path, &source, &mut ranges, &mut bridge_spans)?;
        }
        Ok(index)
    }

    fn index_unit(
        &mut self,
        unit: UnitId,
        path: String,
        source: &str,
        ranges: &mut HashMap<UnitId, std::collections::HashSet<Span>>,
        bridge_spans: &mut HashMap<UnitId, Vec<(&str, Span)>>,
    ) -> Result<()> {
        if let Some(spans) = bridge_spans.remove(&unit) {
            for (name, span) in spans {
                self.bridge_declarations.insert(
                    (unit.0, name.to_owned()),
                    source
                        .get(span.start..span.end)
                        .context("invalid bridge declaration span")?
                        .to_owned(),
                );
            }
        }
        let rust = Path::new(&path).extension().is_some_and(|ext| ext == "rs");
        self.sources.insert(path, hash(source));
        let tokens = if rust {
            TokenHashes::rust(source)?
        } else {
            TokenHashes::new(source)?
        };
        if let Some(spans) = ranges.remove(&unit) {
            for span in spans {
                self.fingerprints.insert(span, tokens.range(span));
            }
        }
        self.symbol_names.insert(unit, tokens.names);
        Ok(())
    }
}

/// Every semantic, declaration and body span the snapshot fingerprints.
fn requested_ranges(
    captured: &HashMap<UnitId, CapturedUnit>,
) -> HashMap<UnitId, std::collections::HashSet<Span>> {
    let mut ranges: HashMap<UnitId, std::collections::HashSet<Span>> = HashMap::new();
    for capture in captured.values() {
        for span in capture.semantic.spans() {
            ranges
                .entry(crate::module::ModuleId(span.file_id.0))
                .or_default()
                .insert(span);
        }
        for locations in capture.declarations.values() {
            for &(span, body) in locations {
                ranges
                    .entry(crate::module::ModuleId(span.file_id.0))
                    .or_default()
                    .insert(span);
                ranges
                    .entry(crate::module::ModuleId(body.file_id.0))
                    .or_default()
                    .insert(body);
            }
        }
    }
    ranges
}

/// Resolves aliases per consumer once, using the compiler's package index.
/// A full snapshot also records import-target references and item imports.
fn import_aliases<'a>(
    frontend: &'a crate::Frontend,
    programs: &HashMap<UnitId, &'a Program>,
    captured: &mut HashMap<UnitId, CapturedUnit>,
    full: bool,
) -> (ImportAliases, ItemImports<'a>) {
    let mut aliases = HashMap::new();
    let mut item_imports = Vec::new();
    for (&unit, program) in programs {
        let mut map = HashMap::new();
        // Generated imports still resolve checked call targets. Source imports
        // below supply public selectors and edit provenance, not replacement
        // compiler namespaces.
        for import in &program.imports {
            if let Some(target) = frontend.db.dependencies().unit_for_path(unit, &import.path) {
                let local = import
                    .alias
                    .as_deref()
                    .unwrap_or_else(|| QualifiedName::new(&import.path).last_segment());
                map.insert(local.to_owned(), (target, None));
                map.insert(import.path.clone(), (target, None));
            }
        }
        for import in frontend
            .db
            .generic_sources
            .get(&unit)
            .map_or(&program.imports, |s| &s.imports)
        {
            let local = import
                .alias
                .as_deref()
                .unwrap_or_else(|| QualifiedName::new(&import.path).last_segment());
            if let Some(target) = frontend.db.dependencies().unit_for_path(unit, &import.path) {
                map.insert(local.to_string(), (target, None));
                map.insert(import.path.clone(), (target, None));
                if full
                    && let Some(module) = programs.get(&target).and_then(|p| p.module.as_ref())
                    && let Some(capture) = captured.get_mut(&unit)
                {
                    capture.symbols.reference(
                        import.span,
                        &import.path,
                        crate::semantic::analysis_symbols::Declaration::new(
                            &module.path,
                            "module",
                            module.span,
                            None,
                        ),
                        "import-target",
                        false,
                    );
                }
            } else if let Some((module, item)) = QualifiedName::new(&import.path).split_last()
                && let Some(target) = frontend.db.dependencies().unit_for_path(unit, module)
            {
                map.insert(local.to_string(), (target, Some(item.to_string())));
                if full {
                    item_imports.push(ItemImport {
                        unit,
                        target,
                        item,
                        span: import.span,
                    });
                }
                if full
                    && let Some(declaration) = frontend
                        .db
                        .generic_sources
                        .get(&target)
                        .and_then(|s| s.items.get(item))
                    && let Some(capture) = captured.get_mut(&unit)
                {
                    capture.symbols.reference(
                        import.span,
                        &import.path,
                        declaration.clone(),
                        "import-target",
                        true,
                    );
                }
            }
        }
        aliases.insert(unit, map);
    }
    (aliases, item_imports)
}

fn local_id(id: FunctionId) -> FunctionId {
    match id.owner() {
        Some(owner) => {
            FunctionId::synthetic_method(TypeId::local(owner), id.name(), id.synthetic_kind())
        }
        None => FunctionId::synthetic_free(id.name(), id.synthetic_kind()),
    }
}

/// Resolves a call target spelled in one unit to its declaring unit and local
/// identity. Each distinct (unit, target) pair is resolved once.
struct CallResolver<'a> {
    source_boundary: bool,
    frontend: &'a crate::Frontend,
    captured: &'a HashMap<UnitId, CapturedUnit>,
    namespaces: &'a HashMap<String, UnitId>,
    aliases: &'a ImportAliases,
    resolutions: std::cell::RefCell<HashMap<CallKey, CallKey>>,
}
impl CallResolver<'_> {
    fn resolve(&self, unit: UnitId, id: FunctionId) -> CallKey {
        let key = (unit, id);
        if let Some(target) = self.resolutions.borrow().get(&key).copied() {
            return target;
        }
        let mut target = self.resolve_uncached(unit, id);
        // The resident boundary already stores the merged source declaration.
        // Collapse specialized edges before loading the boundary node so two
        // instantiations share one record while retaining both call sites.
        if self.source_boundary && target.1.owner().is_none() {
            let name = target.1.name();
            let source = crate::semantic::ids::source_name(&name);
            if source != name.as_ref() {
                target.1 = FunctionId::free(source);
            }
        }
        self.resolutions.borrow_mut().insert(key, target);
        target
    }

    fn resolve_uncached(&self, unit: UnitId, id: FunctionId) -> CallKey {
        let aliases = &self.aliases[&unit];
        if let (Some(ns), Some(owner)) = (id.namespace(), id.owner()) {
            // A qualified module function is represented as a static call:
            // the module's final path segment occupies the owner slot.
            let module = QualifiedName::join(&ns, &owner);
            if let Some(target) = self.namespaces.get(&module).copied().or_else(|| {
                aliases
                    .get(&module)
                    .filter(|(_, item)| item.is_none())
                    .map(|(target, _)| *target)
            }) {
                return (
                    target,
                    FunctionId::synthetic_free(id.name(), id.synthetic_kind()),
                );
            }
        }
        if let Some(ns) = id.namespace() {
            if let Some(target) = self.namespaces.get(ns.as_ref()) {
                return (*target, local_id(id));
            }
            if let Some((target, _)) = aliases.get(ns.as_ref()) {
                return (*target, local_id(id));
            }
        } else if let Some(owner) = id.owner() {
            if let Some((target, item)) = aliases.get(owner.as_ref()) {
                return (
                    *target,
                    item.as_ref().map_or_else(
                        || FunctionId::synthetic_free(id.name(), id.synthetic_kind()),
                        |item| {
                            FunctionId::synthetic_method(
                                TypeId::local(item),
                                id.name(),
                                id.synthetic_kind(),
                            )
                        },
                    ),
                );
            }
            // `import m::Item` alone still lets the checker call `m::f`: the
            // module path resolves without a module import.
            if !self.captured[&unit].declarations.contains_key(&id)
                && let Some(target) = self
                    .frontend
                    .db
                    .dependencies()
                    .unit_for_path(unit, owner.as_ref())
            {
                return (
                    target,
                    FunctionId::synthetic_free(id.name(), id.synthetic_kind()),
                );
            }
        } else if !self.captured[&unit].declarations.contains_key(&id)
            && let Some((target, Some(item))) = aliases.get(id.name().as_ref())
        {
            return (*target, FunctionId::free(item));
        }
        (unit, id)
    }
}

/// One node per resolved graph or declared callable; boundary nodes win.
fn function_nodes(
    captured: &HashMap<UnitId, CapturedUnit>,
    paths: &HashMap<UnitId, String>,
    resolve: &impl Fn(UnitId, FunctionId) -> CallKey,
    boundary: HashMap<CallKey, Function>,
    retained: Option<&dyn Fn(UnitId, FunctionId) -> Option<Function>>,
) -> Result<HashMap<CallKey, Function>> {
    let mut nodes = boundary;
    for (&unit, capture) in captured {
        for id in capture.graph.ids().chain(capture.declarations.keys()) {
            let (owner, local) = resolve(unit, *id);
            let key = (owner, local);
            let std::collections::hash_map::Entry::Vacant(entry) = nodes.entry(key) else {
                continue;
            };
            // A forwarder can contribute a graph node owned by a different
            // unit even when that unit is outside this capture. It must use
            // the same checked boundary as any other external call target.
            let Some(source) = captured.get(&owner) else {
                entry.insert(
                    retained
                        .and_then(|lookup| lookup(owner, local))
                        .with_context(|| format!("missing projected provider for {local}"))?,
                );
                continue;
            };
            let module = paths
                .get(&owner)
                .context("missing function owner path")?
                .clone();
            let name = node_name(source, local);
            entry.insert(Function {
                synthetic_kind: local.synthetic_kind(),
                identity: None,
                source_name: None,
                body_id: None,
                body_location: None,
                rename_calls: vec![],
                rename_imports: vec![],
                id: node_id(&module, &name),
                module,
                name,
                locations: vec![],
                synthetic: true,
                fingerprint: String::new(),
                body_fingerprint: String::new(),
                callees: vec![],
                runtime_effects: 0,
                unknown: false,
                unresolved: vec![],
            });
        }
    }
    Ok(nodes)
}

/// Module and display name of a node built from a capture, not a body.
fn lambda_name(root: impl std::fmt::Display, start: usize, end: usize) -> String {
    format!("<lambda {root}@{start}:{end}>")
}

fn node_name(capture: &CapturedUnit, local: FunctionId) -> String {
    capture
        .lambda_names
        .get(&local)
        .cloned()
        .unwrap_or_else(|| local.to_string())
}

fn node_id(module: &str, name: &str) -> String {
    hash(
        serde_json::to_vec(&(module, name))
            .expect("string-based semantic identities always serialize to JSON"),
    )
}

/// A patch keeps synthetic nodes it does not rebuild (an interface method's
/// union node) from the retained snapshot, so `semantic::finish` finds no
/// node for their evidence. Key that evidence the way `function_nodes` keys
/// those nodes. O(evidence) per patch.
fn attach_retained_panic_evidence(
    captured: &HashMap<UnitId, CapturedUnit>,
    paths: &HashMap<UnitId, String>,
    resolve: &impl Fn(UnitId, FunctionId) -> CallKey,
    functions: &[Function],
    semantic: &mut semantic::SemanticFacts,
) {
    let ids: std::collections::HashSet<&str> = functions.iter().map(|f| f.id.as_str()).collect();
    for (&unit, capture) in captured {
        for (&id, evidence) in &capture.semantic.panic_evidence {
            let (owner, local) = resolve(unit, id);
            // Only the owning unit's evidence is a proof; an importing
            // unit's view must not win by map iteration order.
            if owner != unit || !paths.contains_key(&owner) {
                continue;
            }
            let key = node_id(&paths[&owner], &node_name(capture, local));
            if ids.contains(key.as_str()) {
                semantic
                    .panic_evidence
                    .entry(key)
                    .or_insert_with(|| evidence.clone());
            }
        }
    }
}

/// A patch keeps retained nodes for direct call targets outside its closure.
fn retain_direct_targets(
    captured: &HashMap<UnitId, CapturedUnit>,
    resolve: &impl Fn(UnitId, FunctionId) -> CallKey,
    nodes: &mut HashMap<CallKey, Function>,
    retained: &dyn Fn(UnitId, FunctionId) -> Option<Function>,
) {
    for (&unit, capture) in captured {
        for (_, sites) in capture.graph.iter() {
            for target in &sites.targets {
                let key = resolve(unit, *target);
                if let std::collections::hash_map::Entry::Vacant(entry) = nodes.entry(key)
                    && let Some(node) = retained(key.0, key.1)
                {
                    entry.insert(node);
                }
            }
        }
    }
}

/// A patch keeps retained nodes for function values reaching indirect calls.
fn retain_indirect_targets(
    captured: &HashMap<UnitId, CapturedUnit>,
    resolve: &impl Fn(UnitId, FunctionId) -> CallKey,
    nodes: &mut HashMap<CallKey, Function>,
    retained: &dyn Fn(UnitId, FunctionId) -> Option<Function>,
) {
    for (&unit, capture) in captured {
        // Parameter flow can bring a precise target from a different
        // body even when this fragment creates no function values itself.
        let values = capture.indirect.values.iter().filter_map(|v| v.0);
        let precise = capture
            .indirect
            .calls
            .iter()
            .filter_map(|call| call.targets.as_deref())
            .flatten()
            .copied();
        for target in values.chain(precise) {
            let key = resolve(unit, target);
            if !nodes.contains_key(&key)
                && let Some(function) = retained(key.0, key.1)
            {
                nodes.insert(key, function);
            }
        }
    }
}

fn attach_rename_calls(
    captured: &HashMap<UnitId, CapturedUnit>,
    paths: &HashMap<UnitId, String>,
    resolve: &impl Fn(UnitId, FunctionId) -> CallKey,
    nodes: &mut HashMap<CallKey, Function>,
) {
    for (&unit, capture) in captured {
        for &(span, target) in &capture.rename_calls {
            if let Some(node) = nodes.get_mut(&resolve(unit, target))
                && let Some(path) = paths.get(&crate::module::ModuleId(span.file_id.0))
            {
                node.rename_calls.push(Location {
                    display: None,
                    path: path.clone(),
                    start: span.start,
                    end: span.end,
                });
            }
        }
    }
}

/// Declared types without a constructor body, by unit and name: `true` for
/// enums.
fn constructor_effects(is_enum: bool, target: FunctionId) -> Option<RuntimeEffects> {
    match (is_enum, target.name().as_ref()) {
        (false, "init") => Some(RuntimeEffects::NONE),
        (true, _) => Some(RuntimeEffects::MAY_ALLOCATE),
        _ => None,
    }
}

type BodylessTypes<'a> = HashMap<(UnitId, &'a str), bool>;
/// Builtin module aliases of every unit and, for a full snapshot, its declared
/// types without a constructor body (`true` for enums).
fn bodyless_types<'a>(
    programs: &HashMap<UnitId, &'a Program>,
    full: bool,
) -> (BodylessTypes<'a>, HashMap<UnitId, HashMap<String, String>>) {
    let mut bodyless = HashMap::<(UnitId, &str), bool>::new();
    let mut module_aliases = HashMap::new();
    for (&unit, program) in programs {
        module_aliases.insert(
            unit,
            crate::compiler_db::normalize::builtin_module_aliases(program),
        );
        if !full {
            continue;
        }
        for item in &program.items {
            match item {
                Item::Class(class) if class.constructors.is_empty() => {
                    bodyless.insert((unit, class.name.as_str()), false);
                }
                Item::Enum(e) => {
                    bodyless.insert((unit, e.name.as_str()), true);
                }
                _ => {}
            }
        }
    }
    (bodyless, module_aliases)
}

/// Marks a declared callable as analyzed and attaches its source locations,
/// fingerprints and direct effects.
fn attach_declaration(
    node: &mut Function,
    capture: &CapturedUnit,
    id: FunctionId,
    locations: &[(Span, Span)],
    paths: &HashMap<UnitId, String>,
    fingerprints: &HashMap<Span, String>,
) -> Result<()> {
    node.synthetic = false;
    node.body_id = capture.identities.get(&id).copied();
    let mut function_fingerprints = Vec::new();
    let mut bodies = Vec::new();
    for &(span, body) in locations {
        let file = crate::module::ModuleId(span.file_id.0);
        if let Some(path) = paths.get(&file) {
            node.body_location = paths
                .get(&crate::module::ModuleId(body.file_id.0))
                .map(|path| Location {
                    display: None,
                    path: path.clone(),
                    start: body.start,
                    end: body.end,
                });
            node.locations.push(Location {
                display: None,
                path: path.clone(),
                start: span.start,
                end: span.end,
            });
            function_fingerprints.push(
                fingerprints
                    .get(&span)
                    .context("missing declaration source")?
                    .clone(),
            );
            bodies.push(
                fingerprints
                    .get(&body)
                    .context("missing body source")?
                    .clone(),
            );
        }
    }
    function_fingerprints.sort();
    bodies.sort();
    node.fingerprint = hash(serde_json::to_vec(&function_fingerprints)?);
    node.body_fingerprint = hash(serde_json::to_vec(&bodies)?);
    node.runtime_effects |= capture.direct.get(&id).copied().unwrap_or(0);
    Ok(())
}

/// One unit's call sites with the inputs that classify their targets.
struct CallSites<'a, R, B> {
    unit: UnitId,
    capture: &'a CapturedUnit,
    paths: &'a HashMap<UnitId, String>,
    resolve: &'a R,
    indirect_calls: &'a HashMap<CallKey, BTreeSet<String>>,
    incomplete_indirect: &'a std::collections::HashSet<&'a str>,
    bodyless_target_effects: &'a B,
}
impl<R, B> CallSites<'_, R, B>
where
    R: Fn(UnitId, FunctionId) -> CallKey,
    B: Fn(UnitId, &FunctionId) -> Option<RuntimeEffects>,
{
    /// Adds call edges and folds unresolved or bodyless targets into effects.
    fn attach(
        &self,
        nodes: &mut HashMap<CallKey, Function>,
        edges: &mut HashMap<CallKey, BTreeSet<String>>,
    ) {
        let (unit, capture) = (self.unit, self.capture);
        let mut flow_reasons: HashMap<FunctionId, BTreeSet<unresolved::UnresolvedReason>> =
            HashMap::new();
        let mut unknown_masks = HashMap::<FunctionId, u8>::new();
        let mut located_unknown = std::collections::HashSet::new();
        for semantic::CapturedCallSite {
            caller,
            span,
            target,
            ..
        } in &capture.semantic.call_sites
        {
            let recorded_unknown = capture
                .graph
                .get(caller)
                .is_some_and(|sites| sites.unknown_span == Some(*span));
            if recorded_unknown {
                located_unknown.insert(*caller);
            }
            if recorded_unknown
                || target.is_none()
                || target.is_some_and(|target| {
                    matches!(
                        target.synthetic_kind(),
                        crate::qualified_name::SyntheticKind::Indirect { .. }
                    )
                })
            {
                let mask = if capture.semantic.spawn_sites.contains_key(span) {
                    RuntimeEffects::ALL.difference(RuntimeEffects::MAY_SUSPEND)
                } else {
                    RuntimeEffects::ALL
                };
                *unknown_masks.entry(*caller).or_default() |= mask.bits();
            }
        }
        for call in &capture.indirect.calls {
            flow_reasons.entry(call.caller).or_default().extend(
                call.unknown_reasons
                    .iter()
                    .copied()
                    .map(unresolved::UnresolvedReason::FunctionFlow),
            );
        }
        for (&id, sites) in capture.graph.iter() {
            let key = (self.resolve)(unit, id);
            let indirect_targets = self.indirect_calls.get(&key);
            // Only replace genuinely indirect obligations, never unresolved
            // methods, virtual dispatch, or unchecked generic templates.
            let bounded = indirect_targets.is_some_and(|targets| {
                targets
                    .iter()
                    .all(|target| !self.incomplete_indirect.contains(target.as_str()))
            });
            // An incomplete candidate bucket still owns its uncertainty. Do
            // not duplicate that uncertainty as an unmasked local boundary.
            let inferred = indirect_targets.is_some()
                && sites.unknown_span.is_none()
                && sites.unsupported_initialization.iter().all(|reason| {
                    matches!(
                        reason,
                        crate::semantic::call_graph::UnsupportedInitialization::IndirectCall
                    )
                });
            if let Some(targets) = indirect_targets {
                edges
                    .entry(key)
                    .or_default()
                    .extend(targets.iter().cloned());
            }
            let mut unknown = sites.has_unknown && !inferred;
            let mut unresolved = BTreeSet::new();
            if !bounded {
                unresolved.extend(flow_reasons.remove(&id).unwrap_or_default());
            }
            if unknown {
                unresolved.insert(if capture.templates.contains(&id) {
                    generics::UNINSTANTIATED.into()
                } else {
                    "indirect-or-unresolved".into()
                });
            }
            let mut bits = if unknown {
                use crate::semantic::call_graph::UnsupportedInitialization;
                if sites
                    .unknown_span
                    .is_none_or(|_| located_unknown.contains(&id))
                    && sites.unsupported_initialization.iter().all(|reason| {
                        matches!(
                            reason,
                            UnsupportedInitialization::IndirectCall
                                | UnsupportedInitialization::UnresolvedCall
                        )
                    })
                {
                    unknown_masks
                        .get(&id)
                        .copied()
                        .unwrap_or(RuntimeEffects::ALL.bits())
                } else {
                    RuntimeEffects::ALL.bits()
                }
            } else {
                0
            };
            for target in &sites.targets {
                if matches!(
                    target.synthetic_kind(),
                    crate::qualified_name::SyntheticKind::Indirect { .. }
                ) {
                    continue;
                }
                let key_target = (self.resolve)(unit, *target);
                if let Some(node) = nodes.get(&key_target) {
                    edges.entry(key).or_default().insert(node.id.clone());
                } else if let Some(effects) = (self.bodyless_target_effects)(unit, target) {
                    bits |= effects.bits() & sites.transmission_mask(target).bits();
                } else {
                    unknown = true;
                    bits |= RuntimeEffects::ALL.bits() & sites.transmission_mask(target).bits();
                    unresolved
                        .insert(format!("{}#{}", self.paths[&key_target.0], key_target.1).into());
                }
            }
            let node = nodes
                .get_mut(&key)
                .expect("call-site projection operates on an existing caller node");
            node.unresolved.extend(unresolved);
            node.unknown |= unknown;
            node.runtime_effects |= bits;
        }
    }
}

fn class_key(unit: UnitId, owner: &str) -> String {
    QualifiedName::join(format_args!("$unit{}", unit.0), owner)
}

/// Every checked class with its resolved base and dispatchable methods.
fn dispatch_classes(
    programs: &HashMap<UnitId, &Program>,
    nodes: &HashMap<CallKey, Function>,
    resolve: &impl Fn(UnitId, FunctionId) -> CallKey,
    paths: &HashMap<UnitId, String>,
) -> Vec<dispatch::Class> {
    let mut classes = Vec::new();
    for (&unit, program) in programs {
        for item in &program.items {
            if let Item::Class(class) = item {
                let key = class_key(unit, &class.name);
                let base = class.base_class.as_ref().map(|base| {
                    let spelling = base.spelling();
                    let (unit, id) = resolve(
                        unit,
                        FunctionId::method(TypeId::from_source_name(&spelling), "$dispatch"),
                    );
                    class_key(
                        unit,
                        id.owner()
                            .expect("resolving a synthesized class method preserves its owner")
                            .as_ref(),
                    )
                });
                let methods = class
                    .methods
                    .iter()
                    .filter(|m| !m.is_static())
                    .filter_map(|m| {
                        nodes
                            .get(&(
                                unit,
                                FunctionId::method(TypeId::local(&class.name), &m.name),
                            ))
                            .map(|f| (m.name.clone(), f.id.clone()))
                    })
                    .collect();
                classes.push(dispatch::Class {
                    key,
                    base,
                    module: paths[&unit].clone(),
                    name: class.name.clone(),
                    methods,
                });
            }
        }
    }
    classes
}

/// Virtual dispatch queries, (receiver class, method), with their callers.
fn dispatch_queries(
    captured: &HashMap<UnitId, CapturedUnit>,
    resolve: &impl Fn(UnitId, FunctionId) -> CallKey,
) -> HashMap<(String, String), BTreeSet<CallKey>> {
    let mut dispatches: HashMap<(String, String), BTreeSet<CallKey>> = HashMap::new();
    for (&unit, capture) in captured {
        for (&caller, targets) in &capture.dispatches {
            for &target in targets {
                let (owner, target) = resolve(unit, target);
                dispatches
                    .entry((
                        class_key(
                            owner,
                            target
                                .owner()
                                .expect(
                                    "virtual dispatch targets are method identities with owners",
                                )
                                .as_ref(),
                        ),
                        target.name().to_string(),
                    ))
                    .or_default()
                    .insert(resolve(unit, caller));
            }
        }
    }
    dispatches
}

/// The retained dispatch state of an incremental snapshot.
struct RetainedDispatch<'a> {
    state: &'a std::cell::RefCell<Option<incremental_dispatch::State>>,
    dependents: Option<DispatchDependents<'a>>,
    retained_id: Option<RetainedFunction<'a>>,
}
impl RetainedDispatch<'_> {
    /// Updates (or seeds) the retained dispatch state from the current owners
    /// and answers every query. Changed dispatch functions are recorded, and
    /// their retained dependents join `synthetic`.
    fn complete(
        &self,
        owners: HashMap<String, std::collections::HashSet<(String, String)>>,
        classes: &[dispatch::Class],
        dispatches: &HashMap<(String, String), BTreeSet<CallKey>>,
        changed_ids: &mut std::collections::HashSet<String>,
        synthetic: &mut Vec<Function>,
    ) -> dispatch::Dispatch {
        let mut state = self.state.borrow_mut();
        let mut functions;
        if let Some(state) = state.as_mut() {
            let delta = state.update(owners.into_iter().collect());
            changed_ids.extend(delta.functions.iter().map(|function| function.id.clone()));
            if let Some(dependents) = self.dependents {
                synthetic.extend(dependents(&delta.functions, &delta.removed, delta.visits));
            }
            functions = delta.functions;
        } else {
            let fresh = incremental_dispatch::State::new(classes, owners);
            functions = if fresh.supported() {
                fresh.functions().cloned().collect()
            } else {
                dispatch::complete(classes, &dispatches.keys().cloned().collect()).functions
            };
            *state = Some(fresh);
        }
        let state = state
            .as_ref()
            .expect("dispatch state is initialized before querying the updated graph");
        let queries: HashMap<_, _> = dispatches
            .keys()
            .filter_map(|query| Some((query.clone(), state.query(&query.0, &query.1)?.to_owned())))
            .collect();
        let produced: std::collections::HashSet<_> = functions
            .iter()
            .map(|function| function.id.clone())
            .collect();
        for id in queries.values() {
            if !produced.contains(id)
                && let Some(function) = self
                    .retained_id
                    .and_then(|lookup| lookup(id))
                    .or_else(|| state.function(id).cloned())
            {
                functions.push(function);
            }
        }
        dispatch::Dispatch {
            functions,
            queries,
            #[cfg(test)]
            visits: 0,
        }
    }
}

fn attach_dispatch_targets(
    semantic: &mut SemanticFacts,
    dispatch_sites: &HashMap<(&str, usize, usize), String>,
) {
    for expression in &mut semantic.expressions {
        let l = &expression.location;
        if let Some(target) = dispatch_sites.get(&(l.path.as_str(), l.start, l.end)) {
            expression.target = Some(target.clone());
        }
    }
}

fn attach_interface_calls(
    semantic: &mut SemanticFacts,
    calls: Vec<(String, String, Span)>,
    paths: &HashMap<UnitId, String>,
    spawn_sites: &HashMap<Span, Span>,
) {
    for (caller, target, span) in calls {
        if let Some(path) = paths.get(&crate::module::ModuleId(span.file_id.0)) {
            semantic
                .effect_calls
                .entry(caller)
                .or_default()
                .push(semantic::EffectCall {
                    indirect: None,
                    fallback: Vec::new(),
                    target,
                    location: Location {
                        display: None,
                        path: path.clone(),
                        start: span.start,
                        end: span.end,
                    },
                    task_site: spawn_sites.get(&span).map(|keyword| Location {
                        display: None,
                        path: path.clone(),
                        start: keyword.start,
                        end: span.end,
                    }),
                });
        }
    }
}

/// Functions this projection produced: captured declarations, changed
/// dispatch functions and inferred indirect functions.
struct ProducedIds<'a> {
    captured: &'a std::collections::HashSet<String>,
    dispatch: &'a std::collections::HashSet<String>,
    indirect: &'a std::collections::HashSet<String>,
}
impl ProducedIds<'_> {
    fn contains(&self, id: &str) -> bool {
        self.captured.contains(id) || self.dispatch.contains(id) || self.indirect.contains(id)
    }

    /// Retained synthetic functions override projected ones unless this
    /// projection produced or fixed them. A synthetic node with no callees and
    /// no fixed value is unknown.
    fn merge_synthetic(
        &self,
        mut functions: Vec<Function>,
        retained_synthetic: Vec<Function>,
        fixed_ids: Option<&std::cell::RefCell<std::collections::HashSet<String>>>,
    ) -> Vec<Function> {
        let overrides: std::collections::HashSet<_> = retained_synthetic
            .iter()
            .filter(|function| {
                !self.contains(&function.id)
                    && fixed_ids.is_none_or(|fixed| !fixed.borrow().contains(&function.id))
            })
            .map(|function| function.id.clone())
            .collect();
        functions.retain(|function| !overrides.contains(&function.id));
        let produced: std::collections::HashSet<_> = functions
            .iter()
            .map(|function| function.id.clone())
            .collect();
        functions.extend(
            retained_synthetic
                .into_iter()
                .filter(|function| !produced.contains(&function.id)),
        );
        for node in &mut functions {
            if node.synthetic
                && node.callees.is_empty()
                && fixed_ids.is_none_or(|fixed| !fixed.borrow().contains(&node.id))
            {
                node.unknown = true;
                node.runtime_effects = RuntimeEffects::ALL.bits();
            }
        }
        functions
    }
}

fn attach_item_imports(
    functions: &mut [Function],
    item_imports: ItemImports<'_>,
    paths: &HashMap<UnitId, String>,
) {
    let by_source: HashMap<_, _> = functions
        .iter()
        .enumerate()
        .map(|(i, f)| ((f.module.clone(), f.name.clone()), i))
        .collect();
    for ItemImport {
        unit,
        target,
        item,
        span,
    } in item_imports
    {
        if let Some(&i) = by_source.get(&(paths[&target].clone(), item.to_owned())) {
            functions[i].rename_imports.push(Location {
                display: None,
                path: paths[&unit].clone(),
                start: span.start,
                end: span.end,
            });
        }
    }
}

/// Entry, compiler options, target and project manifests that a snapshot is
/// only compatible with.
fn compatibility_config(
    frontend: &crate::Frontend,
    entry: &Path,
    project: Option<&Path>,
) -> Result<String> {
    let inputs = frontend.db.inputs();
    let mut config = format!(
        "{}|{:?}|{:?}|{}",
        entry.display(),
        inputs.options,
        inputs.target,
        target_lexicon::HOST
    );
    if let Some(root) = project {
        for name in ["project.toml", "project.lock"] {
            match crate::regular_file::read_input(&root.join(name)) {
                Ok(bytes) => config.push_str(&hash(bytes)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(config)
}

/// Every dispatch owner of a retained dispatch update: retired functions,
/// captured declarations and the callers of each query.
fn dispatch_owners(
    retired: Option<&std::collections::HashSet<String>>,
    captured: &HashMap<UnitId, CapturedUnit>,
    nodes: &HashMap<CallKey, Function>,
    resolve: &impl Fn(UnitId, FunctionId) -> CallKey,
    dispatches: &HashMap<(String, String), BTreeSet<CallKey>>,
) -> HashMap<String, std::collections::HashSet<(String, String)>> {
    let mut owners = HashMap::<String, std::collections::HashSet<(String, String)>>::new();
    if let Some(retired) = retired {
        for id in retired {
            owners.entry(id.clone()).or_default();
        }
    }
    for (&unit, capture) in captured {
        for id in capture.declarations.keys() {
            if let Some(function) = nodes.get(&resolve(unit, *id)) {
                owners.entry(function.id.clone()).or_default();
            }
        }
    }
    for (query, callers) in dispatches {
        for caller in callers {
            if let Some(function) = nodes.get(caller) {
                owners
                    .entry(function.id.clone())
                    .or_default()
                    .insert(query.clone());
            }
        }
    }
    owners
}

/// Keep unresolved dispatch behind an explicit graph boundary, too. A caller
/// that spawns it must not receive an unmasked local all-effects seed.
fn complete_unknown_dispatch(
    dispatch: &mut dispatch::Dispatch,
    dispatches: &HashMap<(String, String), BTreeSet<CallKey>>,
    nodes: &HashMap<CallKey, Function>,
    changed: &mut std::collections::HashSet<String>,
) {
    for (key, callers) in dispatches {
        if dispatch.queries.contains_key(key) {
            continue;
        }
        let caller = &nodes[callers.first().expect("dispatch query has a caller")];
        let id = hash(
            serde_json::to_vec(&("unresolved-dispatch", key))
                .expect("string-based semantic identities always serialize to JSON"),
        );
        dispatch.queries.insert(key.clone(), id.clone());
        changed.insert(id.clone());
        dispatch.functions.push(Function {
            synthetic_kind: crate::qualified_name::SyntheticKind::Dispatch,
            identity: None,
            source_name: None,
            body_id: None,
            body_location: None,
            rename_calls: vec![],
            rename_imports: vec![],
            id,
            module: caller.module.clone(),
            name: QualifiedName::join(format_args!("$dispatch${}", key.0), &key.1),
            locations: vec![],
            synthetic: true,
            fingerprint: String::new(),
            body_fingerprint: String::new(),
            callees: vec![],
            runtime_effects: RuntimeEffects::ALL.bits(),
            unknown: true,
            unresolved: vec!["unresolved-dispatch".into()],
        });
    }
}

/// Route each caller through its completed, possibly unknown dispatch node.
fn apply_dispatch_queries(
    dispatches: HashMap<(String, String), BTreeSet<CallKey>>,
    queries: &HashMap<(String, String), String>,
    edges: &mut HashMap<CallKey, BTreeSet<String>>,
) {
    for (key, callers) in dispatches {
        let id = queries.get(&key).expect("completed dispatch query");
        for caller in callers {
            edges.entry(caller).or_default().insert(id.clone());
        }
    }
}

/// The dispatch function answering each source dispatch site.
fn dispatch_sites<'p>(
    captured: &HashMap<UnitId, CapturedUnit>,
    resolve: &impl Fn(UnitId, FunctionId) -> CallKey,
    queries: &HashMap<(String, String), String>,
    paths: &'p HashMap<UnitId, String>,
) -> HashMap<(&'p str, usize, usize), String> {
    let mut dispatch_sites = HashMap::new();
    for (&unit, capture) in captured {
        for (&span, &target) in &capture.dispatch_sites {
            let (owner, target) = resolve(unit, target);
            if let Some(id) = queries.get(&(
                class_key(
                    owner,
                    target
                        .owner()
                        .expect("virtual dispatch targets are method identities with owners")
                        .as_ref(),
                ),
                target.name().to_string(),
            )) && let Some(path) = paths.get(&crate::module::ModuleId(span.file_id.0))
            {
                dispatch_sites.insert((path.as_str(), span.start, span.end), id.clone());
            }
        }
    }
    dispatch_sites
}

fn captured_function_ids(
    captured: &HashMap<UnitId, CapturedUnit>,
    nodes: &HashMap<CallKey, Function>,
    resolve: &impl Fn(UnitId, FunctionId) -> CallKey,
) -> std::collections::HashSet<String> {
    let mut captured_ids = std::collections::HashSet::new();
    for (&unit, capture) in captured {
        for id in capture.declarations.keys() {
            if let Some(function) = nodes.get(&resolve(unit, *id)) {
                captured_ids.insert(function.id.clone());
            }
        }
    }
    captured_ids
}

/// Sorts functions by id and their locations and unresolved targets.
fn normalize_functions(functions: &mut [Function]) {
    functions.sort_by(|a, b| a.id.cmp(&b.id));
    for node in functions {
        node.locations
            .sort_by(|a, b| (&a.path, a.start, a.end).cmp(&(&b.path, b.start, b.end)));
        node.locations.dedup();
        node.unresolved.sort();
        node.unresolved.dedup();
    }
}

/// Workspace units with their token names: the inputs of symbol, rename and
/// reference facts.
struct SymbolSources<'a> {
    frontend: &'a crate::Frontend,
    captured: &'a HashMap<UnitId, CapturedUnit>,
    paths: &'a HashMap<UnitId, String>,
    names: &'a HashMap<UnitId, symbols::Names>,
}
impl SymbolSources<'_> {
    /// Sets symbols, rename scopes and links, and references: a patch
    /// updates the retained reference index, a full snapshot captures it.
    fn finish(
        &self,
        functions: &[Function],
        semantic: &mut SemanticFacts,
        patch: bool,
    ) -> Result<()> {
        let (captured, paths, names) = (self.captured, self.paths, self.names);
        let (symbol_definitions, symbol_references) =
            symbols::finish(captured, paths, names, functions);
        semantic.symbols = symbol_definitions;
        semantic.rename_scopes = rename::scopes(
            captured,
            paths,
            names,
            &semantic.symbols,
            &mut semantic.selector_owners,
        );
        semantic.rename_links = rename::links(captured, paths, names, functions, &semantic.symbols);
        // Completed checks publish an immutable effects cache, not an editable
        // reference database. Sorting the already checked facts preserves the
        // exact snapshot while avoiding a second project-wide query inventory.
        semantic.references = if patch || self.frontend.db.inputs().incremental_check {
            crate::compiler_db::references::ReferenceQueries::patch(symbol_references)
        } else {
            let ranges: Vec<_> = captured
                .values()
                .flat_map(|unit| &unit.symbol_owners)
                .filter_map(|(span, owner)| {
                    Some((
                        Location {
                            display: None,
                            path: paths.get(&crate::module::ModuleId(span.file_id.0))?.clone(),
                            start: span.start,
                            end: span.end,
                        },
                        owner.clone(),
                    ))
                })
                .collect();
            self.frontend
                .db
                .references
                .capture(symbol_references, &ranges)?
        };
        Ok(())
    }
}

fn attach_rust_bridges(
    frontend: &crate::Frontend,
    paths: &HashMap<UnitId, String>,
    functions: &[Function],
    bridge_declarations: HashMap<(u32, String), String>,
    semantic: &mut SemanticFacts,
    project: Option<&Path>,
) -> Result<()> {
    semantic.rust_bridges = frontend
        .db
        .rust_bridge_symbols
        .iter()
        .map(|(_, symbol)| symbol.clone())
        .collect();
    interop::attach(frontend, paths, functions, bridge_declarations, semantic)?;
    if let Some(root) = project {
        semantic.interop.load_project(root)?;
    }
    Ok(())
}

/// Every unit records its generic sources, but only workspace templates and
/// instances introduce spellings that need presenting; the bundled standard
/// templates alone do not.
fn has_workspace_generics(
    frontend: &crate::Frontend,
    generic_sources: &HashMap<UnitId, generics::Source>,
) -> bool {
    let bundled: std::collections::HashSet<_> = frontend
        .module_graph
        .files
        .iter()
        .filter(|file| file.is_bundled())
        .map(|file| file.id)
        .collect();
    generic_sources
        .iter()
        .any(|(unit, source)| !bundled.contains(unit) && source.has_workspace_generics())
}

/// Two independent wrapping polynomial prefixes of SHA-256 token digests.
/// Range queries ignore comments/whitespace/absolute token positions in O(log T)
/// search + O(1) arithmetic, including deeply nested callable source ranges.
struct TokenHashes {
    names: symbols::Names,
    spans: Vec<(usize, usize)>,
    prefix: Vec<[u64; 2]>,
    powers: Vec<[u64; 2]>,
}
impl TokenHashes {
    fn new(source: &str) -> Result<Self> {
        Self::with_identifier_shape(source, false)
    }
    fn with_identifier_shape(source: &str, normalize: bool) -> Result<Self> {
        let tokens = crate::lexer::Lexer::new(source)
            .tokenize()
            .map_err(|_| anyhow::anyhow!("snapshot source lexing failed"))?;
        Self::from_tokens(source, 0, tokens, normalize)
    }
    /// Fingerprint the selected lexical regions, merging overlaps before
    /// lexing. Unchanged declarations elsewhere in a large file are not read
    /// by the semantic projection (source freshness is a separate operation).
    fn selected(
        source: &str,
        origin: usize,
        spans: &std::collections::HashSet<Span>,
    ) -> Result<Self> {
        let mut ranges: Vec<_> = spans.iter().map(|span| (span.start, span.end)).collect();
        ranges.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (start, end) in ranges {
            if let Some(previous) = merged.last_mut()
                && start <= previous.1
            {
                previous.1 = previous.1.max(end);
            } else {
                merged.push((start, end));
            }
        }
        let mut tokens = Vec::new();
        let mut bytes = 0;
        for (start, end) in merged {
            let text = source
                .get(
                    start
                        .checked_sub(origin)
                        .context("selected span precedes owner")?
                        ..end
                            .checked_sub(origin)
                            .context("selected span precedes owner")?,
                )
                .context("invalid selected source range")?;
            bytes += text.len();
            let mut part = crate::lexer::Lexer::new(text)
                .tokenize()
                .map_err(|_| anyhow::anyhow!("selected source lexing failed"))?;
            for token in &mut part {
                token.span.start += start;
                token.span.end += start;
            }
            tokens.extend(part);
        }
        crate::query_stats::query_cache(|| {
            serde_json::json!({"projection_source":{"semantic_bytes":bytes,"tokens":tokens.len()}})
                .to_string()
        });
        Self::from_tokens(source, origin, tokens, false)
    }
    fn from_tokens(
        source: &str,
        origin: usize,
        tokens: Vec<crate::lexer::token::Token>,
        normalize: bool,
    ) -> Result<Self> {
        let mut result = Self {
            names: HashMap::new(),
            spans: vec![],
            prefix: vec![[0, 0]],
            powers: vec![[1, 1]],
        };
        for token in tokens {
            if matches!(token.kind, crate::lexer::token::TokenKind::Eof) {
                continue;
            }
            if !normalize {
                result
                    .names
                    .entry(source[token.span.start - origin..token.span.end - origin].to_owned())
                    .or_default()
                    .push((token.span.start, token.span.end));
            }
            let spelling =
                if normalize && matches!(token.kind, crate::lexer::token::TokenKind::Ident(_)) {
                    "identifier".to_owned()
                } else {
                    format!("{:?}", token.kind)
                };
            let hash = Sha256::digest(spelling.as_bytes());
            let mut next = [0; 2];
            let mut power = [0; 2];
            for (i, base) in [0x9e3779b185ebca87u64, 0xc2b2ae3d27d4eb4fu64]
                .into_iter()
                .enumerate()
            {
                let value = u64::from_le_bytes(
                    hash[i * 8..i * 8 + 8]
                        .try_into()
                        .expect("the selected SHA-256 digest slice contains exactly eight bytes"),
                );
                next[i] = result
                    .prefix
                    .last()
                    .expect("rolling hash prefixes retain their initial zero entry")[i]
                    .wrapping_mul(base)
                    .wrapping_add(value);
                power[i] = result
                    .powers
                    .last()
                    .expect("rolling hash powers retain their initial unit entry")[i]
                    .wrapping_mul(base);
            }
            result.spans.push((token.span.start, token.span.end));
            result.prefix.push(next);
            result.powers.push(power);
        }
        Ok(result)
    }
    /// Rust units have their own lexical grammar (lifetimes, raw strings and
    /// attributes). Fingerprint their tokens without sending them to Willow's lexer.
    fn rust(source: &str) -> Result<Self> {
        use proc_macro2::{Delimiter, TokenStream, TokenTree};
        let stream: TokenStream = source
            .parse()
            .map_err(|e| anyhow::anyhow!("Rust snapshot lexing failed: {e}"))?;
        let mut result = Self {
            names: HashMap::new(),
            spans: vec![],
            prefix: vec![[0, 0]],
            powers: vec![[1, 1]],
        };
        let mut pending = stream
            .into_iter()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(Ok)
            .collect::<Vec<Result<TokenTree, proc_macro2::Span>>>();
        while let Some(token) = pending.pop() {
            let span = match token {
                Ok(TokenTree::Group(group)) => {
                    if group.delimiter() != Delimiter::None {
                        pending.push(Err(group.span_close()));
                    }
                    pending.extend(
                        group
                            .stream()
                            .into_iter()
                            .collect::<Vec<_>>()
                            .into_iter()
                            .rev()
                            .map(Ok),
                    );
                    if group.delimiter() == Delimiter::None {
                        continue;
                    }
                    group.span_open()
                }
                Ok(token) => token.span(),
                Err(span) => span,
            };
            let range = span.byte_range();
            let text = &source[range.clone()];
            result
                .names
                .entry(text.to_owned())
                .or_default()
                .push((range.start, range.end));
            let hash = Sha256::digest(text.as_bytes());
            let mut next = [0; 2];
            let mut power = [0; 2];
            for (i, base) in [0x9e3779b185ebca87u64, 0xc2b2ae3d27d4eb4fu64]
                .into_iter()
                .enumerate()
            {
                let value = u64::from_le_bytes(
                    hash[i * 8..i * 8 + 8]
                        .try_into()
                        .expect("the selected SHA-256 digest slice contains exactly eight bytes"),
                );
                next[i] = result
                    .prefix
                    .last()
                    .expect("rolling hash prefixes retain their initial zero entry")[i]
                    .wrapping_mul(base)
                    .wrapping_add(value);
                power[i] = result
                    .powers
                    .last()
                    .expect("rolling hash powers retain their initial unit entry")[i]
                    .wrapping_mul(base);
            }
            result.spans.push((range.start, range.end));
            result.prefix.push(next);
            result.powers.push(power);
        }
        Ok(result)
    }
    fn range(&self, span: Span) -> String {
        let start = self.spans.partition_point(|s| s.0 < span.start);
        let end = self.spans.partition_point(|s| s.1 <= span.end).max(start);
        let value: Vec<_> = (0..2)
            .map(|i| {
                self.prefix[end][i]
                    .wrapping_sub(self.prefix[start][i].wrapping_mul(self.powers[end - start][i]))
            })
            .collect();
        format!("{}:{:016x}{:016x}", end - start, value[0], value[1])
    }
}

#[cfg(test)]
mod tests;
