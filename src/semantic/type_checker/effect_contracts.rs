//! Declaration contracts consume the same solved effects as lock checking.
use super::*;
use crate::compiler_db::effects::EffectWitness;
use crate::parser::ast::ExprKind;
use crate::semantic::call_graph::CallGraph;
use crate::semantic::contract_projection::{
    Inputs as ProjectionInputs, Problem as ContractProblem, Reference as ProjectionReference,
    Role as ProjectionRole,
};
use crate::semantic::effects::{EffectFacts, EffectProblem, EffectSummary, RuntimeEffects};
const CONTRACT_EFFECTS: RuntimeEffects = RuntimeEffects::MAY_BLOCK
    .union(RuntimeEffects::MAY_SUSPEND)
    .union(RuntimeEffects::MAY_IO)
    .union(RuntimeEffects::IO_CATEGORIES)
    .union(RuntimeEffects::MAY_PANIC)
    .union(RuntimeEffects::MAY_CHECKED_PANIC)
    .union(RuntimeEffects::MAY_ALLOCATE);
use std::collections::VecDeque;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PanicStatus {
    Proven,
    Unproven,
}
impl PanicStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Proven => "PROVEN",
            Self::Unproven => "UNPROVEN",
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PanicBasis {
    EffectAnalysis,
    SolverProof,
    Unproven,
}
impl PanicBasis {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EffectAnalysis => "effect-analysis",
            Self::SolverProof => "solver-proof",
            Self::Unproven => "unproven",
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuntimeChecks {
    Retained,
}
/// Evidence for the entry contract; runtime guards remain in generated code.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PanicEvidence {
    pub basis: PanicBasis,
    pub contract_digest: Option<String>,
    pub dependency_digests: Option<Vec<String>>,
    pub runtime_checks: RuntimeChecks,
    pub status: PanicStatus,
}

impl PanicEvidence {
    /// A source declaration is proven only if every projected body is proven.
    pub(crate) fn merge_projection(&mut self, other: &Self) {
        if other.status != PanicStatus::Proven
            || (self.status == PanicStatus::Proven && other.basis == PanicBasis::SolverProof)
        {
            self.clone_from(other);
        }
    }
}

use crate::compiler_db::effects::LOCK_EFFECT_WAIT;
use crate::semantic::param_effects::Certainty;

/// Contract solutions at each certainty level, strongest first. Without a
/// parameterized judgment there is one open-world level whose certainty
/// comes from its witness.
struct ContractLevels {
    projection: Option<ProjectionInputs>,
    levels: Vec<(CallGraph, EffectFacts<EffectWitness>)>,
    /// Facts published to callers in other units and to evidence capture.
    exported: EffectFacts<EffectWitness>,
    /// Parameterized summaries published to callers in other units.
    params: crate::compiler_db::effects::ParamContracts,
}

impl ContractLevels {
    /// Contracts of a unit without a parameterized judgment. `proven` is the
    /// solve without imported bounds, when a summary of another unit has any.
    fn unparameterized(
        proven: Option<(CallGraph, EffectFacts<EffectWitness>)>,
        open: (CallGraph, EffectFacts<EffectWitness>),
        projection: Option<ProjectionInputs>,
    ) -> Self {
        let mut levels = Self {
            projection,
            exported: open.1.clone(),
            levels: proven.into_iter().chain([open]).collect(),
            params: Default::default(),
        };
        levels.mark_bounds();
        levels
    }

    /// `summary` as another unit reads it: the effects `id` has only as a
    /// closed-world bound are marked, because a witness alone looks proven.
    fn published(
        &self,
        id: &FunctionId,
        summary: &EffectSummary<EffectWitness>,
    ) -> EffectSummary<EffectWitness> {
        let bounded = CONTRACT_BITS
            .into_iter()
            .filter(|&bit| summary.witness(bit).is_some_and(EffectWitness::is_concrete))
            .filter(|&bit| self.judge(id, bit) == Some(Certainty::Bound))
            .fold(RuntimeEffects::NONE, RuntimeEffects::union);
        summary.clone().with_bounded(bounded)
    }

    /// Mark the bounds of every exported summary that still stands for its
    /// own function; a single level has none.
    fn mark_bounds(&mut self) {
        if self.levels.len() == 1 {
            return;
        }
        let marked: Vec<_> = self
            .exported
            .iter()
            .map(|(&id, summary)| (id, self.published(&id, summary)))
            .filter(|(_, summary)| summary.bounded() != RuntimeEffects::NONE)
            .collect();
        for (id, summary) in marked {
            self.exported.replace(id, summary);
        }
    }

    fn level(&self, level: usize) -> (&CallGraph, &EffectFacts<EffectWitness>) {
        let (graph, facts) = &self.levels[level];
        (graph, facts)
    }

    fn open(&self) -> (&CallGraph, &EffectFacts<EffectWitness>) {
        self.level(self.levels.len() - 1)
    }

    /// The forbidden bit to report for `id` and the level that explains it:
    /// a proven cause first, then a closed-world bound, then the open world.
    fn choose(
        &self,
        id: &FunctionId,
        bits: &[RuntimeEffects],
        forbidden: RuntimeEffects,
    ) -> Option<(usize, usize, Certainty)> {
        let has = |level: usize, bit: RuntimeEffects| {
            forbidden.intersects(bit) && self.levels[level].1.intersects(id, bit)
        };
        let proven = |level: usize, bit: RuntimeEffects| {
            has(level, bit)
                && self.levels[level]
                    .1
                    .get(id)
                    .and_then(|s| s.witness(bit))
                    .is_some_and(EffectWitness::is_concrete)
        };
        let last = self.levels.len() - 1;
        if let Some(index) = bits.iter().position(|&bit| proven(0, bit)) {
            return Some((0, index, Certainty::Proven));
        }
        // A closed-world bound needs a concrete operation; a bit that only
        // an unknown callee (a Rust bridge, a missing body, open dispatch)
        // contributes stays unknown. Both solution shapes agree on this, so a
        // certainty never depends on unrelated callbacks in the unit.
        if last > 0
            && let Some(index) = bits.iter().position(|&bit| proven(1, bit))
        {
            return Some((1, index, Certainty::Bound));
        }
        bits.iter()
            .position(|&bit| has(last, bit))
            .map(|index| (last, index, Certainty::Unknown))
    }

    /// Whether `id` may exhibit any of `bits`, and how certain that is.
    fn judge(&self, id: &FunctionId, bits: RuntimeEffects) -> Option<Certainty> {
        self.choose(id, &CONTRACT_BITS, bits)
            .map(|(_, _, certainty)| certainty)
    }

    /// Every judged bit of `id` with its certainty, as a contract on that
    /// single bit would report it.
    fn judged(&self, id: &FunctionId) -> crate::semantic::param_effects::Judged {
        let mut judged = crate::semantic::param_effects::Judged::default();
        for bit in CONTRACT_BITS {
            if bit.bits() & crate::semantic::param_effects::Judged::BITS != 0
                && let Some((_, _, certainty)) = self.choose(id, &[bit], bit)
            {
                judged.insert(bit.bits(), certainty);
            }
        }
        judged
    }
}

/// Contract inputs shared by every graph of one judgment.
struct ContractExtras<'a> {
    public: &'a HashMap<FunctionId, EffectSummary<EffectWitness>>,
    graph: &'a CallGraph,
    allocations: &'a HashMap<FunctionId, Span>,
    lambdas: &'a HashSet<FunctionId>,
    /// Set when the graph comes from a parameterized judgment: its edges to
    /// a callee of another unit instantiate that callee's parameters or
    /// close them, so the callee contributes its own body only. Maps each
    /// function value such a callee returns to that callee.
    params: Option<&'a HashMap<FunctionId, FunctionId>>,
}

/// Which callees and imported effects a contract solve admits.
#[derive(Clone, Copy)]
enum ContractWorld<'a> {
    /// Unresolved calls are unknown callees; calls at `covered` spans are
    /// judged by their graph edges.
    Open(Option<&'a HashSet<Span>>),
    /// Only the closed-world edges the graph states.
    Bound,
    /// Like `Bound`, without the effects a callee of another unit published
    /// as a bound.
    Proven,
}

const CONTRACT_BITS: [RuntimeEffects; 12] = [
    RuntimeEffects::MAY_BLOCK,
    RuntimeEffects::MAY_SUSPEND,
    RuntimeEffects::MAY_IO,
    RuntimeEffects::IO_FS_WRITE,
    RuntimeEffects::IO_FS_READ,
    RuntimeEffects::IO_CONSOLE,
    RuntimeEffects::IO_NET,
    RuntimeEffects::IO_PROCESS,
    RuntimeEffects::IO_OTHER,
    RuntimeEffects::MAY_PANIC,
    RuntimeEffects::MAY_CHECKED_PANIC,
    RuntimeEffects::MAY_ALLOCATE,
];

#[cfg(test)]
thread_local! {
    static OBLIGATION_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CONTRACT_GRAPH_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ENUM_REPR_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ALLOCATION_SCAN_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PATH_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Each function's next hop toward a witness, with the call span.
pub(super) type WitnessPaths = HashMap<FunctionId, (FunctionId, Option<Span>)>;

/// A shared next-hop forest per forbidden bit. Each edge is examined once;
/// rendering a diagnostic then costs only the length of its emitted chain.
fn witness_paths(
    graph: &CallGraph,
    facts: &EffectFacts<EffectWitness>,
    bit: RuntimeEffects,
) -> WitnessPaths {
    witness_paths_by(
        graph,
        facts,
        |summary| summary.witness(bit),
        |mask| mask.intersects(bit),
    )
}

pub(super) fn witness_paths_by<'a>(
    graph: &CallGraph,
    facts: &'a EffectFacts<EffectWitness>,
    witness: impl Fn(&'a EffectSummary<EffectWitness>) -> Option<&'a EffectWitness>,
    transmitted: impl Fn(RuntimeEffects) -> bool,
) -> WitnessPaths {
    let mut owners = HashMap::new();
    let mut queue = VecDeque::new();
    let mut visited = HashSet::new();
    for (&id, summary) in facts.iter() {
        #[cfg(test)]
        PATH_WORK.with(|n| n.set(n.get() + 1));
        let Some(owner) = witness(summary).and_then(EffectWitness::contract_owner) else {
            continue;
        };
        owners.insert(id, owner);
        // Imported summaries can name a root inside another module. Their
        // exported callable has no local graph body, but is still a terminal
        // witness boundary for the consumer's call chain.
        if id == owner || graph.get(&id).is_none() {
            visited.insert(id);
            queue.push_back(id);
        }
    }
    let mut reverse: HashMap<FunctionId, Vec<(FunctionId, Option<Span>)>> = HashMap::new();
    for (caller, sites) in graph.iter() {
        #[cfg(test)]
        PATH_WORK.with(|n| n.set(n.get() + 1));
        for callee in &sites.targets {
            #[cfg(test)]
            PATH_WORK.with(|n| n.set(n.get() + 1));
            if transmitted(sites.transmission_mask(callee))
                && owners.contains_key(caller)
                && (owners.get(caller) == owners.get(callee) || owners.get(caller) == Some(callee))
            {
                reverse
                    .entry(*callee)
                    .or_default()
                    .push((*caller, sites.call_spans.get(callee).copied()));
            }
        }
    }
    for &owner in owners.values() {
        if visited.insert(owner) {
            queue.push_back(owner);
        }
    }
    let mut next = HashMap::new();
    while let Some(callee) = queue.pop_front() {
        if let Some(callers) = reverse.get(&callee) {
            for &(caller, span) in callers {
                #[cfg(test)]
                PATH_WORK.with(|n| n.set(n.get() + 1));
                if visited.insert(caller) {
                    next.insert(caller, (callee, span));
                    queue.push_back(caller);
                }
            }
        }
    }
    next
}

fn contract_cause(witness: &EffectWitness) -> Option<(Span, &str)> {
    match witness {
        EffectWitness::Lock(w) if !w.cause.is_conservative => {
            Some((w.cause.span, &w.cause.operation))
        }
        EffectWitness::ExplicitPanic { source, .. }
        | EffectWitness::Panic { source, .. }
        | EffectWitness::Allocation { source, .. } => Some((
            Span::in_file(
                crate::diagnostics::FileId(source.0),
                source.1,
                source.2,
                0,
                0,
            ),
            if matches!(witness, EffectWitness::Allocation { .. }) {
                "allocation"
            } else {
                "panic"
            },
        )),
        _ => None,
    }
}

static VOID: Type = Type::Void;

/// Every source body the contract checker scans: functions with their
/// requires/ensures, constructors, methods and interface defaults.
pub(super) struct ContractBodyRoot<'a> {
    pub(super) function: FunctionId,
    pub(super) body_id: crate::parser::ast::BodyId,
    return_type: &'a Type,
    pub(super) root: crate::parser::iter::AstEvent<'a>,
}

pub(super) fn contract_body_roots(program: &Program) -> Vec<ContractBodyRoot<'_>> {
    use crate::parser::iter::AstEvent;
    let mut pending = Vec::new();
    for item in &program.items {
        match item {
            Item::Function(f) => {
                let id = FunctionId::free(&f.name);
                pending.push(ContractBodyRoot {
                    function: id,
                    body_id: f.body.id,
                    return_type: &f.return_type,
                    root: AstEvent::Block(&f.body),
                });
                pending.extend(
                    f.requires
                        .iter()
                        .chain(&f.ensures)
                        .map(|e| ContractBodyRoot {
                            function: id,
                            body_id: f.body.id,
                            return_type: &f.return_type,
                            root: AstEvent::Expr(e),
                        }),
                );
            }
            Item::Class(c) => {
                for constructor in &c.constructors {
                    pending.push(ContractBodyRoot {
                        function: FunctionId::method(TypeId::local(&c.name), "init"),
                        body_id: constructor.body.id,
                        return_type: &VOID,
                        root: AstEvent::Block(&constructor.body),
                    });
                }
                // Injected defaults reuse the interface body and its indexed
                // forwarding edge; the class copy owns no lexical bodies.
                for m in c.methods.iter().filter(|m| !m.is_default_injected) {
                    pending.push(ContractBodyRoot {
                        function: FunctionId::method(TypeId::local(&c.name), &m.name),
                        body_id: m.body.id,
                        return_type: &m.return_type,
                        root: AstEvent::Block(&m.body),
                    });
                }
            }
            Item::Interface(i) => {
                for m in &i.methods {
                    if let Some(body) = &m.default_body {
                        pending.push(ContractBodyRoot {
                            function: interface_default_effect_id(&i.name, &m.name),
                            body_id: body.id,
                            return_type: &m.return_type,
                            root: AstEvent::Block(body),
                        });
                    }
                }
            }
            _ => {}
        }
    }
    pending
}

/// Bodies and contract clauses are scanned in stack order; keep the first
/// allocation in source order so the reported site does not depend on it.
fn earliest_allocation(allocations: &mut HashMap<FunctionId, Span>, owner: FunctionId, span: Span) {
    let key = |s: &Span| (s.file_id.0, s.start, s.end);
    allocations
        .entry(owner)
        .and_modify(|old| {
            if key(&span) < key(old) {
                *old = span;
            }
        })
        .or_insert(span);
}

/// Witnesses persist only byte offsets. Map them back to the AST span with
/// its line/column, built once per check and only when a diagnostic needs it.
fn source_span_index(program: &Program) -> HashMap<(u32, usize, usize), Span> {
    use crate::parser::iter::{AstEvent, AstWalk};
    let mut index = HashMap::new();
    for ContractBodyRoot { root, .. } in contract_body_roots(program) {
        for event in AstWalk::new(root) {
            let span = match event {
                AstEvent::Expr(expr) => expr.span(),
                AstEvent::Stmt(stmt) => stmt.span(),
                _ => continue,
            };
            index
                .entry((span.file_id.0, span.start, span.end))
                .or_insert(span);
        }
    }
    index
}

fn foreign_contract_effects(program: &Program) -> HashMap<FunctionId, RuntimeEffects> {
    program
        .items
        .iter()
        .filter_map(|item| {
            let Item::Function(f) = item else {
                return None;
            };
            let bridge = f.rust_bridge.as_ref()?;
            // A reviewed `nonblocking` declaration does not wait; an
            // `@effects(no_io)` declaration performs no I/O.
            let mut effects = if bridge.assumes_no_block() {
                RuntimeEffects::NONE
            } else {
                RuntimeEffects::MAY_SUSPEND
            };
            if !bridge.assumes_no_io() {
                effects = effects
                    .union(RuntimeEffects::MAY_IO)
                    .union(RuntimeEffects::IO_CATEGORIES);
            }
            // Same identity as the effect summaries: a namespaced
            // declaration `ns::f` is `f` in namespace `ns`.
            Some((FunctionId::free_from_source_name(&f.name), effects))
        })
        .collect()
}

/// Built-in obligations keep their fixed-size, allocation-free index. Named
/// obligations allocate a sparse index only in programs that use them.
#[derive(Default)]
struct ContractSet {
    fixed: [Option<EffectContract>; 15],
    #[expect(
        clippy::box_collection,
        reason = "Named contracts add one word to the allocation-free builtin index when absent"
    )]
    named: Option<Box<std::collections::BTreeMap<String, EffectContract>>>,
}
impl ContractSet {
    fn insert(&mut self, contract: EffectContract) -> bool {
        let index = match contract.kind {
            EffectContractKind::Pure => 3,
            EffectContractKind::Verified => 4,
            EffectContractKind::Sending | EffectContractKind::VerificationHeap => return false,
            EffectContractKind::NoWait => 0,
            EffectContractKind::NoBlock => 1,
            EffectContractKind::NoSuspend => 2,
            EffectContractKind::NoIo => 5,
            EffectContractKind::NoFsWrite => 9,
            EffectContractKind::NoFsRead => 10,
            EffectContractKind::NoConsole => 11,
            EffectContractKind::NoNet => 12,
            EffectContractKind::NoProcess => 13,
            EffectContractKind::NoOtherIo => 14,
            EffectContractKind::NoIoExceptCallbacks => 8,
            EffectContractKind::NoPanic => 6,
            EffectContractKind::NoAlloc => 7,
            EffectContractKind::Uses | EffectContractKind::NoNamed => {
                let key = contract.display_name().into_owned();
                let map = self.named.get_or_insert_with(Default::default);
                if let std::collections::btree_map::Entry::Vacant(entry) = map.entry(key) {
                    entry.insert(contract);
                    return true;
                }
                return false;
            }
        };
        if self.fixed[index].is_some() {
            return false;
        }
        self.fixed[index] = Some(contract);
        true
    }
    fn values(&self) -> impl Iterator<Item = &EffectContract> {
        self.fixed
            .iter()
            .flatten()
            .chain(self.named.iter().flat_map(|map| map.values()))
    }
}

// Purity is a body constraint, not a RuntimeEffects bit. Testing containment
// of its empty forbidden mask would silently accept an explicitly weaker list.

fn preserves_contract(declared: &[EffectContract], inherited: EffectContractKind) -> bool {
    let bits = EffectContractKind::normalize_forbidden(
        declared
            .iter()
            .filter(|c| c.kind != EffectContractKind::NoIoExceptCallbacks)
            .fold(0, |bits, c| bits | c.kind.forbidden().bits()),
    );
    if inherited == EffectContractKind::Pure {
        declared.iter().any(|c| c.kind == EffectContractKind::Pure)
    } else if inherited == EffectContractKind::NoIoExceptCallbacks {
        bits & RuntimeEffects::MAY_IO.bits() != 0
            || declared
                .iter()
                .any(|c| c.kind == EffectContractKind::NoIoExceptCallbacks)
    } else {
        bits & inherited.forbidden().bits() == inherited.forbidden().bits()
    }
}

impl TypeChecker {
    fn preserves_contract(&self, declared: &[EffectContract], inherited: &EffectContract) -> bool {
        if inherited.kind == EffectContractKind::Uses {
            if !declared
                .iter()
                .any(|contract| contract.kind == EffectContractKind::Uses)
            {
                return true;
            }
            let Some(required) = &inherited.interaction else {
                return false;
            };
            return declared
                .iter()
                .filter(|c| c.kind == EffectContractKind::Uses)
                .filter_map(|c| c.interaction.as_ref())
                .any(|actual| {
                    self.interaction_row(actual)
                        .is_subset(&self.interaction_row(required))
                });
        }
        if inherited.kind == EffectContractKind::NoNamed {
            let Some(required) = &inherited.interaction else {
                return false;
            };
            return declared.iter().any(|c| {
                c.kind == EffectContractKind::Pure
                    || (c.kind == EffectContractKind::NoNamed
                        && c.interaction.as_ref().is_some_and(|actual| {
                            self.interaction_row(required)
                                .is_subset(&self.interaction_row(actual))
                        }))
            });
        }
        let inherited = inherited.kind;
        preserves_contract(declared, inherited)
    }

    /// A dependency is checked before its consumers. Open dispatch in that
    /// dependency is not a closed set: a consumer may introduce a new
    /// override. Contract checking and the analysis capture both treat such a
    /// body as reaching an unknown callee, so neither exports a proof (or a
    /// pure answer) based on today's subset of overrides.
    pub(super) fn reaches_open_dependency_dispatch(
        &self,
        sites: &crate::semantic::call_graph::CallSites,
    ) -> bool {
        self.effect_queries
            .as_ref()
            .is_some_and(|(_, unit)| *unit != crate::module::UnitId::ENTRY)
            && sites.virtual_calls.iter().any(|target| {
                let Some(owner) = target.owner_type().map(|ty| ty.to_string()) else {
                    return true;
                };
                if self.symbols.lookup_interface(&owner).is_some() {
                    return true;
                }
                self.symbols.lookup_class(&owner).is_none_or(|class| {
                    class.is_open
                        && self
                            .resolved_method_class(&owner, &target.name())
                            .and_then(|declaring| self.symbols.lookup_class(&declaring))
                            .and_then(|class| class.methods.get(target.name().as_ref()))
                            .is_none_or(|method| method.is_open)
                })
            })
    }

    /// The call graph the analysis capture reads. A body of a dependency
    /// package reaching open dispatch reaches an unknown callee (the contract
    /// checker's boundary), and keeps its known targets. Root-package modules
    /// stay closed: the analysis answers for the whole workspace, which
    /// includes every consumer of the root package.
    pub(super) fn capture_call_graph(&self, graph: &CallGraph) -> CallGraph {
        let mut capture = graph.clone();
        if !self
            .effect_queries
            .as_ref()
            .is_some_and(|(queries, unit)| queries.in_dependency_package(*unit))
        {
            return capture;
        }
        let open: Vec<_> = graph
            .iter()
            .filter(|(_, sites)| self.reaches_open_dependency_dispatch(sites))
            .map(|(&id, _)| id)
            .collect();
        // The reason marks the unknown as dispatch, not a function-value
        // call, so an inferred candidate bound for the body's other calls
        // does not absorb it.
        for id in open {
            capture.merge(
                id,
                crate::semantic::call_graph::CallSites {
                    has_unknown: true,
                    unsupported_initialization: [
                        crate::semantic::call_graph::UnsupportedInitialization::UnresolvedVirtualCall,
                    ]
                    .into(),
                    ..Default::default()
                },
            );
        }
        capture
    }

    /// Whether evaluating the lambda builds a fresh function-value object.
    pub(super) fn lambda_allocates_environment(&self, lambda: ExprId) -> bool {
        self.lambda_captures
            .get(&lambda)
            .is_some_and(|captures| !captures.is_empty())
    }

    /// Match the inline representations boxed by emit_to_storage_word. The
    /// destination type matters: a concrete object may be coerced to an interface.
    fn contract_storage_type_allocates(&self, ty: &Type) -> bool {
        crate::semantic::builtin_types::is_scalar_pair(ty)
            || matches!(ty, Type::Named(name) | Type::Generic(name, _)
                if self.symbols.lookup_interface(name).is_some())
    }

    fn contract_unary_storage_allocates(&self, receiver: &Expr) -> bool {
        self.expr_types
            .get(&receiver.id())
            .and_then(crate::semantic::builtin_types::resolve)
            .and_then(|receiver| receiver.args.first())
            .is_some_and(|ty| self.contract_storage_type_allocates(ty))
    }

    /// ABI rows describe the runtime entry point, not the typed storage-word
    /// conversions emitted before calling it. Preserve scalar/non-pair calls.
    fn contract_call_storage_allocates(&self, call: Expr<&MethodCallExpr>) -> bool {
        matches!(
            self.builtin_calls.get(&call.id),
            Some(Intrinsic::CellSet | Intrinsic::RwCellWrite | Intrinsic::ChannelSend)
        ) && self
            .expr_types
            .get(&call.object.id())
            .and_then(crate::semantic::builtin_types::resolve)
            .and_then(|storage| storage.args.first())
            .is_some_and(|ty| self.contract_storage_type_allocates(ty))
    }

    /// Match enum lowering without rescanning every variant at every use.
    fn contract_enum_heap(&self, name: &str, heaps: &mut HashMap<String, bool>) -> bool {
        if let Some(&heap) = heaps.get(name) {
            return heap;
        }
        let heap = self.symbols.lookup_enum(name).is_none_or(|info| {
            info.variants.iter().any(|variant| {
                #[cfg(test)]
                ENUM_REPR_WORK.with(|n| n.set(n.get() + 1));
                !variant.payload_types.is_empty()
            })
        });
        heaps.insert(name.to_owned(), heap);
        heap
    }

    fn contract_enum_allocates(&self, ty: &Type, heaps: &mut HashMap<String, bool>) -> bool {
        use crate::semantic::builtin_types::{self, BuiltinTypeId as B};
        if builtin_types::is_scalar_pair(ty) {
            return false;
        }
        if let Some(inner) = builtin_types::unary_arg(ty, B::Option) {
            // Interfaces are inline data/vtable pairs, not nullable heap
            // pointers. Match the backend's interface-specific Option override.
            if matches!(inner, Type::Named(name) | Type::Generic(name, _)
                if self.symbols.lookup_interface(name).is_some())
            {
                return true;
            }
            // Same non-null managed-pointer niche as option_repr. Nested Options
            // have no spare null value, and scalar pairs are not heap pointers.
            let managed = !builtin_types::is_scalar_pair(inner)
                && match inner {
                    // A type parameter's representation depends on the
                    // instantiation; only known declarations take the niche.
                    Type::Named(name)
                        if self.symbols.lookup_class(name).is_some()
                            || self.symbols.lookup_enum(name).is_some()
                            || builtin_types::resolve_name(name).is_some() =>
                    {
                        self.contract_enum_heap(name, heaps)
                    }
                    Type::Generic(name, _) => builtin_types::resolve_name(name) != Some(B::Future),
                    Type::FixedArray(..) | Type::Array(_) | Type::String | Type::Closure(..) => {
                        true
                    }
                    _ => false,
                };
            return builtin_types::unary_arg(inner, B::Option).is_some() || !managed;
        }
        match ty {
            Type::Named(name) | Type::Generic(name, _) => self.contract_enum_heap(name, heaps),
            _ => true,
        }
    }

    /// Failure lowering either constructs None, reuses a Result, or constructs
    /// a converted Err. An Into call is a separate virtual effect obligation.
    fn contract_propagation_allocates(
        &self,
        source: &Type,
        target: &Type,
        heaps: &mut HashMap<String, bool>,
    ) -> (bool, Option<FunctionId>) {
        use crate::semantic::builtin_types::{self, BuiltinTypeId as B};
        if builtin_types::unary_arg(source, B::Option).is_some() {
            return (self.contract_enum_allocates(target, heaps), None);
        }
        let (Some((_, source_error)), Some((_, target_error))) = (
            builtin_types::binary_args(source, B::Result),
            builtin_types::binary_args(target, B::Result),
        ) else {
            return (true, None);
        };
        // A generic user class (`Wrap<i64>`) lowers to the same Into call as
        // a named one once monomorphized; builtin generics never convert.
        let source_class = match source_error {
            Type::Named(name) => Some(name),
            Type::Generic(name, _) if self.symbols.lookup_class(name).is_some() => Some(name),
            _ => None,
        };
        if let Some(name) = source_class
            && !self.same_type_identity(source_error, target_error)
            && *target_error != Type::Void
        {
            let owner = self
                .symbols
                .lookup_class(name)
                .map_or(name.as_str(), |c| c.name.as_str());
            return (
                self.contract_enum_allocates(target, heaps),
                Some(FunctionId::method(TypeId::from_source_name(owner), "into")),
            );
        }
        // RebindResultError only reconstructs on a representation change;
        // reconstruction into a scalar pair remains allocation-free.
        (
            builtin_types::is_scalar_pair(source) && !builtin_types::is_scalar_pair(target),
            None,
        )
    }

    /// Literal construction has no ABI call edge. Scan each body once, keeping
    /// one allocation witness per callable; lambda bodies belong to their own nodes.
    /// Also returns the lambdas whose bodies belong to `program`. A partial
    /// (resident) solve can reach a lambda owned by a body outside it.
    fn contract_allocations(
        &self,
        program: &Program,
        graph: &mut CallGraph,
    ) -> (HashMap<FunctionId, Span>, HashSet<FunctionId>) {
        use crate::parser::iter::{AstEvent, AstWalk};
        let mut pending = contract_body_roots(program);
        let mut allocations = HashMap::new();
        let mut lambdas = HashSet::new();
        let mut inline_ranges = HashSet::new();
        let mut heaps = HashMap::new();
        let mut conversions = HashSet::new();
        let mut conversion_hubs = HashSet::new();
        // Loop invariants/variants are proof-only; lowering drops them.
        let mut ghosts = HashSet::new();
        while let Some(ContractBodyRoot {
            function: owner,
            body_id,
            return_type,
            root,
        }) = pending.pop()
        {
            if owner.is_lambda() {
                lambdas.insert(owner);
            }
            let mut walk = AstWalk::new(root);
            while let Some(event) = walk.next() {
                #[cfg(test)]
                ALLOCATION_SCAN_WORK.with(|n| n.set(n.get() + 1));
                match event {
                    AstEvent::Stmt(Stmt::While(stmt)) => {
                        ghosts.extend(stmt.invariants.iter().chain(&stmt.variant).map(Expr::id))
                    }
                    AstEvent::Stmt(Stmt::For(stmt)) => {
                        ghosts.extend(stmt.invariants.iter().chain(&stmt.variant).map(Expr::id))
                    }
                    AstEvent::Expr(expr) if ghosts.contains(&expr.id()) => {
                        walk.skip_children();
                        continue;
                    }
                    _ => {}
                }
                // lower_for consumes a syntactic range's bounds directly;
                // only that range is unmaterialized, not ranges in its body.
                if let AstEvent::Stmt(Stmt::For(stmt)) = event
                    && let Expr {
                        kind: ExprKind::Range { data: _range },

                        id: _range_id,
                        ..
                    } = &stmt.iterable
                {
                    inline_ranges.insert(_range_id.to_owned());
                }
                let stored = match event {
                    // HIR lowering snapshots Map iteration with entries();
                    // the implicit managed array/tuple allocation has no AST call.
                    AstEvent::Stmt(Stmt::For(stmt))
                        if self.expr_types.get(&stmt.iterable.id()).is_some_and(|ty| {
                            crate::semantic::builtin_types::binary_args(
                                ty,
                                crate::semantic::builtin_types::BuiltinTypeId::Map,
                            )
                            .is_some()
                        }) =>
                    {
                        Some(stmt.span)
                    }
                    AstEvent::Stmt(Stmt::IndexAssign(stmt))
                        if self.contract_unary_storage_allocates(&stmt.array) =>
                    {
                        Some(stmt.span)
                    }
                    AstEvent::Stmt(Stmt::Lock(stmt))
                        if (stmt.mode != LockMode::Read
                            && self.contract_unary_storage_allocates(&stmt.target))
                            || stmt.additional.iter().any(|member| {
                                member.mode != LockMode::Read
                                    && self.contract_unary_storage_allocates(&member.target)
                            }) =>
                    {
                        Some(stmt.span)
                    }
                    _ => None,
                };
                if let Some(span) = stored {
                    earliest_allocation(&mut allocations, owner, span);
                }
                let AstEvent::Expr(expr) = event else {
                    continue;
                };
                let enum_type = self.expr_types.get(&expr.id());
                // Starting a task allocates its stack and handle.
                let allocates = expr.spawn_keyword().is_some() || match expr {
                    Expr { kind: ExprKind::String { .. }, .. }
                    | Expr { kind: ExprKind::ArrayLiteral { .. }, .. }
                    | Expr { kind: ExprKind::ObjectLiteral { .. }, .. }
                    | Expr { kind: ExprKind::New { .. }, .. } => true,
                    Expr { kind: ExprKind::TryPropagate { expr: inner }, span, .. } => {
                        let (allocates, conversion) = self.expr_types.get(&inner.id())
                            .map(|source| self.contract_propagation_allocates(source, return_type, &mut heaps))
                            .unwrap_or((true, None));
                        if let Some(conversion) = conversion
                            && conversions.insert((owner, conversion))
                        {
                            use crate::semantic::call_graph::CallSites;
                            let hub = FunctionId::synthetic_free(format!("$contract$into${conversion}"), crate::qualified_name::SyntheticKind::ContractInto);
                            // Share the virtual target union across callers and repeated ? sites.
                            if conversion_hubs.insert(conversion) {
                                let targets = self.method_effect_ids(&Type::Named(conversion.owner_type().expect("Into conversion targets are owned methods").to_string()), "into", crate::semantic::intrinsics::MethodName::Unknown);
                                graph.merge(hub, CallSites {
                                    has_unknown: targets.is_empty(),
                                    targets: targets.into_iter().map(|id| self.effect_index.local_target(id)).collect(),
                                    virtual_calls: [conversion].into(),
                                    virtual_spans: [(conversion, *span)].into(),
                                    ..Default::default()
                                });
                            }
                            graph.merge(owner, CallSites {
                                targets: [hub].into(),
                                call_spans: [(hub, *span)].into(),
                                ..Default::default()
                            });
                        }
                        allocates
                    },
                    Expr { kind: ExprKind::Range { data: _range },  id: _range_id, .. } => !inline_ranges.remove(&_range_id.to_owned()),
                    Expr {span: _call_span,  kind: ExprKind::MethodCall { data: call },  id: _call_id, .. } => self.contract_call_storage_allocates(Expr { span: _call_span.to_owned(), id: _call_id.to_owned(), kind: call }),
                    Expr { kind: ExprKind::Select { data: select },   .. } => select.cases.iter().any(|case| matches!(&case.kind,
                        SelectCaseKind::Send { channel, .. } if self.contract_unary_storage_allocates(channel))),
                    Expr { kind: ExprKind::Binary { data: b },   .. } => {
                        b.op == BinOp::Add && self.expr_types.get(&expr.id()) == Some(&Type::String)
                    }
                    Expr { kind: ExprKind::Call { .. }, .. } => self.enum_variant_resolutions.contains_key(&expr.id())
                        && enum_type.is_none_or(|ty| self.contract_enum_allocates(ty, &mut heaps)),
                    Expr { kind: ExprKind::Var { name }, .. } => {
                        (self.enum_variant_resolutions.contains_key(&expr.id())
                                && enum_type.is_none_or(|ty| self.contract_enum_allocates(ty, &mut heaps)))
                            || (self
                                .analysis_calls
                                .get(&expr.id())
                                .is_some_and(Option::is_some)
                                && self.symbols.lookup_func(name).is_some_and(|f| {
                                    matches!(f.constant, Some(ConstValue::String(_)))
                                }))
                    }
                    Expr { kind: ExprKind::StaticCall { data: c },   .. } => {
                        (self.is_static_enum_variant(&c.class, &c.method)
                                && enum_type.is_none_or(|ty| self.contract_enum_allocates(ty, &mut heaps)))
                            || self
                                .symbols
                                .lookup_module_func(&c.class, &c.method)
                                .is_some_and(|f| matches!(f.constant, Some(ConstValue::String(_))))
                    }
                    Expr { kind: ExprKind::StaticField { data: c },   .. } => {
                        (self.is_static_enum_variant(&c.class, &c.field)
                                && enum_type.is_none_or(|ty| self.contract_enum_allocates(ty, &mut heaps)))
                            || self
                                .symbols
                                .lookup_module_func(&c.class, &c.field)
                                .is_some_and(|f| matches!(f.constant, Some(ConstValue::String(_))))
                    }
                    Expr { kind: ExprKind::Lambda { data: lambda },  id: _lambda_id, .. } => {
                        walk.skip_children();
                        let id = self
                            .body_queries
                            .as_ref()
                            .and_then(|q| q.index().lambda_in(body_id, _lambda_id.to_owned()))
                            .or(match &lambda.body {
                                LambdaBody::Block(b) => Some(b.id),
                                _ => None,
                            });
                        if let Some(id) = id {
                            pending.push(ContractBodyRoot { function: FunctionId::lambda(id), body_id: id, return_type: match self.expr_types.get(&_lambda_id.to_owned()) {
                                    Some(Type::Fn(_, ret, _) | Type::Closure(_, ret, _)) => ret.as_ref(),
                                    _ => lambda.return_type.as_ref().unwrap_or(&VOID),
                                }, root: match &lambda.body {
                                    LambdaBody::Block(b) => AstEvent::Block(b),
                                    LambdaBody::Expr(e) => AstEvent::Expr(e),
                                } });
                        }
                        // Only a captured environment allocates per evaluation;
                        // a captureless value is one shared, permanent object.
                        self.lambda_allocates_environment(_lambda_id.to_owned())
                    }
                    _ => false,
                };
                if allocates {
                    earliest_allocation(&mut allocations, owner, expr.span());
                }
            }
        }
        (allocations, lambdas)
    }

    /// Contract proofs are deliberately separate from the runtime/lock lattice:
    /// an unknown callback must fail a declaration proof even outside a lock.
    /// Reuse the bounded candidate and full-signature fallback graph.
    fn solve_contracts(
        &self,
        program: &Program,
        graph: &CallGraph,
        facts: &EffectFacts<EffectWitness>,
        roots: impl Iterator<Item = FunctionId>,
        public: &HashMap<FunctionId, EffectSummary<EffectWitness>>,
    ) -> ContractLevels {
        let mut extra = CallGraph::default();
        let (allocations, lambdas) = self.contract_allocations(program, &mut extra);
        let extras = ContractExtras {
            public,
            graph: &extra,
            allocations: &allocations,
            lambdas: &lambdas,
            params: None,
        };
        let roots: Vec<_> = roots.collect();
        let solve = |world| {
            self.solve_contract_graph(program, graph, &extras, facts, roots.iter().copied(), world)
        };
        let (open, bounded, projection) = solve(ContractWorld::Open(None));
        let proven = bounded.then(|| solve(ContractWorld::Proven).0);
        ContractLevels::unparameterized(proven, open, projection)
    }

    /// Solve the three graphs of a parameterized judgment. Each declaration
    /// that invokes its parameters is judged at its synthetic root, which
    /// closes those parameters over their closed-world buckets.
    fn solve_judgment(
        &self,
        program: &Program,
        judgment: &crate::semantic::param_effects::Judgment,
        facts: &EffectFacts<EffectWitness>,
        declarations: &[(FunctionId, EffectContract)],
        public: &HashMap<FunctionId, EffectSummary<EffectWitness>>,
    ) -> ContractLevels {
        let mut extra = CallGraph::default();
        let (allocations, lambdas) = self.contract_allocations(program, &mut extra);
        let extras = ContractExtras {
            public,
            graph: &extra,
            allocations: &allocations,
            lambdas: &lambdas,
            params: Some(&judgment.foreign_rets),
        };
        let roots: Vec<_> = declarations
            .iter()
            .map(|(id, _)| *id)
            .chain(judgment.roots.values().copied())
            .chain(judgment.locks.values().copied())
            .chain(
                self.interaction_transfers
                    .iter()
                    .map(|transfer| transfer.owner),
            )
            .collect();
        let solve = |graph, world| {
            self.solve_contract_graph(program, graph, &extras, facts, roots.iter().copied(), world)
        };
        let proven = solve(&judgment.proven, ContractWorld::Proven).0;
        let bound = solve(&judgment.bound, ContractWorld::Bound).0;
        let (open, _, projection) =
            solve(&judgment.open, ContractWorld::Open(Some(&judgment.covered)));
        let mut solved = ContractLevels {
            projection,
            exported: open.1.clone(),
            levels: vec![proven, bound, open],
            params: Default::default(),
        };
        let (_, open) = solved.open();
        // Callers in other units that pass their own arguments instantiate
        // the callable's open-parameter summary; every other caller reads it
        // with its parameters closed.
        let params: crate::compiler_db::effects::ParamContracts = judgment
            .params
            .iter()
            .filter_map(|(&callable, shape)| {
                let own = solved.published(&callable, open.get(&callable)?);
                let returned = shape
                    .symbolic_targets()
                    .filter_map(|target| {
                        Some((target, solved.published(&target, open.get(&target)?)))
                    })
                    .collect();
                let shape = std::sync::Arc::clone(shape);
                Some((
                    callable,
                    std::sync::Arc::new(crate::compiler_db::effects::ParamContract {
                        waits: None,
                        own,
                        shape,
                        returned,
                    }),
                ))
            })
            .collect();
        let closed: Vec<_> = judgment
            .roots
            .iter()
            .filter_map(|(&callable, root)| {
                Some((callable, solved.published(root, open.get(root)?)))
            })
            .collect();
        solved.mark_bounds();
        solved.params = params;
        let exported = &mut solved.exported;
        for (callable, summary) in closed {
            exported.replace(callable, summary);
        }
        let judgment_nodes: Vec<_> = exported
            .iter()
            .filter(|(id, _)| crate::semantic::param_effects::Judgment::is_judgment_node(id))
            .map(|(&id, _)| id)
            .collect();
        for id in judgment_nodes {
            exported.retire(id);
        }
        solved
    }

    /// Solve contract effects over one call graph, and whether a summary of
    /// another unit contributes effects that are only a bound.
    fn solve_contract_graph(
        &self,
        program: &Program,
        graph: &CallGraph,
        extras: &ContractExtras<'_>,
        facts: &EffectFacts<EffectWitness>,
        roots: impl Iterator<Item = FunctionId>,
        world: ContractWorld<'_>,
    ) -> (
        (CallGraph, EffectFacts<EffectWitness>),
        bool,
        Option<ProjectionInputs>,
    ) {
        use crate::semantic::{call_graph::CallSites, effects::EffectProblem};
        let mut graph = graph.clone();
        for (&id, sites) in extras.graph.iter() {
            graph.merge(id, sites.clone());
        }
        for (&id, node) in &self.interaction_flow_nodes {
            graph.merge(id, node.edges.clone());
        }
        let open = match world {
            ContractWorld::Open(covered) => Some(covered),
            ContractWorld::Bound | ContractWorld::Proven => None,
        };
        if let Some(covered) = open {
            for call in &self.indirect_lock.calls {
                if call.targets.is_none() && covered.is_none_or(|c| !c.contains(&call.span)) {
                    // A fallback is a workspace bound, never a proof about values
                    // supplied by future callers. Reuse its full-signature graph.
                    graph.merge(
                        call.caller,
                        CallSites {
                            has_unknown: true,
                            unknown_span: Some(call.span),
                            unknown_effect_mask: call
                                .interaction
                                .is_some()
                                .then_some(crate::semantic::param_effects::HAZARD_MASK),
                            ..Default::default()
                        },
                    );
                }
            }
        }
        let mut problem = EffectProblem::new()
            .external_callee(CONTRACT_EFFECTS)
            .unknown_callee(CONTRACT_EFFECTS)
            .missing_body(CONTRACT_EFFECTS)
            .default_transmit(CONTRACT_EFFECTS);
        if self.symbols.interactions_enabled {
            problem = problem.with_interactions();
        }
        let capture_projection = open.is_some()
            && self
                .effect_queries
                .as_ref()
                .is_some_and(|(queries, _)| queries.analysis.borrow().is_some());
        let problem = ContractProblem::new(problem, capture_projection, CONTRACT_EFFECTS);
        let mut nodes: HashSet<_> = graph.ids().copied().chain(roots).collect();
        for (_, sites) in graph.iter() {
            nodes.extend(&sites.targets);
        }
        // Lambdas and implicit constructors can have empty bodies without a
        // call-graph entry. Their checked summaries still establish purity.
        nodes.extend(
            facts
                .iter()
                .filter_map(|(&id, _)| (id.is_lambda()).then_some(id)),
        );
        let mut normalized = CallGraph::default();
        let mut projection_graph = capture_projection.then(CallGraph::default);
        for (&id, sites) in graph.iter() {
            let mut sites = sites.clone();
            if open.is_none()
                || (sites.has_unknown
                    && !sites.targets.is_empty()
                    && sites.unsupported_initialization.len() == 1
                    && sites.unsupported_initialization.contains(
                        &crate::semantic::call_graph::UnsupportedInitialization::InjectedDefault,
                    ))
            {
                sites.has_unknown = false;
            }
            if let Some(graph) = &mut projection_graph {
                graph.merge(id, sites.clone());
            }
            if open.is_some() && self.reaches_open_dependency_dispatch(&sites) {
                sites.has_unknown = true;
                if let Some(projection) = &mut sites.projection {
                    projection.boundary_unknown_only = false;
                }
            }
            normalized.merge(id, sites);
        }
        #[cfg(test)]
        CONTRACT_GRAPH_WORK.with(|n| {
            n.set(
                n.get()
                    + nodes.len()
                    + normalized
                        .iter()
                        .map(|(_, sites)| sites.targets.len())
                        .sum::<usize>(),
            )
        });
        let (mut problem, abi_effects, bounded) = self.seed_contract_bodies(
            program,
            &graph,
            facts,
            nodes,
            extras,
            matches!(world, ContractWorld::Proven),
            problem,
        );
        problem = self.seed_contract_calls(&normalized, &abi_effects, problem, open.is_some());
        for (&id, summary) in extras.public {
            problem = problem.publish(id, summary.clone());
        }
        if self.symbols.interactions_enabled {
            for call in &self.indirect_lock.calls {
                if let Some(clause) = &call.interaction {
                    let summary = self.interaction_summary(call.caller, clause);
                    for bit in 0..RuntimeEffects::BIT_COUNT {
                        let bit = RuntimeEffects::from_bit(bit);
                        if summary.intersects(bit) {
                            problem = problem.seed(call.caller, bit, summary.witness(bit).cloned());
                        }
                    }
                    for (atom, witness) in summary.interaction_atoms() {
                        problem =
                            problem.seed_interaction(call.caller, atom.clone(), witness.clone());
                    }
                }
            }
        }
        for (&owner, &span) in extras.allocations {
            problem = problem.seed(
                owner,
                RuntimeEffects::MAY_ALLOCATE,
                Some(EffectWitness::Allocation {
                    owner,
                    source: (span.file_id.0, span.start, span.end),
                }),
            );
        }
        let projection = projection_graph
            .as_ref()
            .and_then(|graph| problem.inputs(graph));
        let facts = problem.solve_reachable(&normalized);
        ((normalized, facts), bounded, projection)
    }

    fn is_memberwise_constructor(&self, id: FunctionId) -> bool {
        id.name().as_ref() == "init"
            && id.owner_type().is_some_and(|owner| {
                self.symbols
                    .lookup_class(&owner.to_string())
                    .is_some_and(|class| class.constructor.is_none())
            })
    }

    fn seed_interaction_flow_body(
        &self,
        mut problem: ContractProblem,
        id: FunctionId,
        node: &super::interaction_flow::Node,
    ) -> ContractProblem {
        problem = problem.body(id);
        for clause in &node.seeds {
            let summary = self.interaction_summary(node.owner, clause);
            for bit in 0..RuntimeEffects::BIT_COUNT {
                let bit = RuntimeEffects::from_bit(bit);
                if summary.intersects(bit) {
                    problem = problem.seed(id, bit, summary.witness(bit).cloned());
                }
            }
            for (atom, witness) in summary.interaction_atoms() {
                problem = problem.seed_interaction(id, atom.clone(), witness.clone());
            }
        }
        if node.edges.has_unknown {
            problem = problem.seed(
                id,
                RuntimeEffects::MAY_IO.union(RuntimeEffects::IO_CATEGORIES),
                None,
            );
            problem = problem.seed_interaction(
                id,
                crate::semantic::effects::InteractionAtom::Unknown,
                None,
            );
        }
        problem
    }

    /// Seed every body of a contract solve. With `proven`, the effects an
    /// imported summary marks as a bound are left out.
    #[expect(
        clippy::too_many_arguments,
        reason = "contract seeds combine graph facts with one solve's parameter and evidence context"
    )]
    fn seed_contract_bodies(
        &self,
        program: &Program,
        graph: &CallGraph,
        facts: &EffectFacts<EffectWitness>,
        nodes: HashSet<FunctionId>,
        &ContractExtras {
            lambdas, params, ..
        }: &ContractExtras<'_>,
        proven: bool,
        mut problem: ContractProblem,
    ) -> (ContractProblem, HashMap<FunctionId, RuntimeEffects>, bool) {
        use crate::compiler_db::effects::LOCK_EFFECT_WAIT;
        let mut abi_effects = HashMap::new();
        let mut bounded = false;
        let builtin_aliases = self
            .imported_std_modules
            .iter()
            .map(|(alias, module)| (alias.clone(), module.module.clone()))
            .collect();
        let foreign = foreign_contract_effects(program);
        for id in nodes {
            if let Some(node) = self.interaction_flow_nodes.get(&id) {
                problem = self.seed_interaction_flow_body(problem, id, node);
                continue;
            }
            if crate::semantic::param_effects::Judgment::is_judgment_node(&id) {
                // Judgment nodes only forward to the callables they name.
                problem = problem.body(id);
                continue;
            }
            if let Some(&effects) = foreign.get(&id) {
                // Rust code may panic or allocate; no declaration can rule it out.
                let effects = effects
                    .union(RuntimeEffects::MAY_PANIC)
                    .union(RuntimeEffects::MAY_CHECKED_PANIC)
                    .union(RuntimeEffects::MAY_ALLOCATE);
                problem = problem.seed(id, effects.intersection(CONTRACT_EFFECTS), None);
                if self.symbols.interactions_enabled {
                    problem = problem.seed_interaction(
                        id,
                        crate::semantic::effects::InteractionAtom::Unknown,
                        None,
                    );
                }
                continue;
            }
            // Memberwise initializers execute no user body. Their allocation
            // is recorded at the caller. Resolve the owning type canonically
            // so imported declarations receive the same proof as local ones.
            if self.is_memberwise_constructor(id) {
                problem = problem.terminal(id, RuntimeEffects::NONE);
                continue;
            }
            // A function value a callee of another unit returned: that unit
            // published its own body's summary; the judgment instantiated the
            // parameters it invokes at each edge.
            let returned = graph
                .get(&id)
                .is_none()
                .then(|| params?.get(&id))
                .flatten()
                .and_then(|callee| {
                    let (queries, unit) = self.effect_queries.as_ref()?;
                    let (owner, target) =
                        queries.external_target(*unit, callee, &self.effect_index.imports)?;
                    let contract = queries.contract_params(owner, target)?;
                    contract
                        .returned
                        .iter()
                        .find(|(r, _)| *r == id)
                        .map(|(_, summary)| summary.clone())
                });
            // A lambda owned by a body outside this program has neither its
            // call edges nor its full summary here: its local seeds alone
            // would drop everything it calls. Use its solved summary.
            let foreign_lambda =
                id.is_lambda() && graph.get(&id).is_none() && !lambdas.contains(&id);
            let retained_lambda = foreign_lambda
                .then(|| {
                    returned.clone().or_else(|| {
                        self.effect_queries
                            .as_ref()
                            .and_then(|(queries, unit)| queries.contract_summary(*unit, id))
                    })
                })
                .flatten();
            let local = graph.get(&id).is_some() || (id.is_lambda() && retained_lambda.is_none());
            if !local
                && let Some(input) = self
                    .generics
                    .contract_inputs
                    .as_ref()
                    .and_then(|m| m.summaries.get(&id))
            {
                problem = problem.reference(id, ProjectionReference::Opaque);
                problem = problem.seed(id, input.contract, None);
                if let Some(summary) = &input.interactions {
                    for (atom, witness) in summary.interaction_atoms() {
                        problem = problem.seed_interaction(id, atom.clone(), witness.clone());
                    }
                }
                // A partial solve must preserve the presence of evidence
                // through forwarding nodes. This terminal is never used
                // as a proven cause. Rendering an affected witness fetches
                // the actual local steps for its bit.
                if !input.witnessed.is_empty() {
                    problem = problem.seed(id, input.witnessed, Some(EffectWitness::External(id)));
                }
                continue;
            }
            let retained_slot = self.retained_slot(graph, id);
            let mut reference = None;
            let summary = if local {
                facts.get(&id).cloned()
            } else if retained_lambda.is_some() {
                reference = Some(ProjectionReference::Opaque);
                retained_lambda
            } else if returned.is_some() {
                reference = Some(ProjectionReference::Opaque);
                returned
            } else if retained_slot {
                reference = Some(ProjectionReference::Opaque);
                self.effect_queries
                    .as_ref()
                    .and_then(|(queries, unit)| queries.contract_summary(*unit, id))
            } else {
                self.effect_queries.as_ref().and_then(|(queries, unit)| {
                    let (owner, target) =
                        queries.external_target(*unit, &id, &self.effect_index.imports)?;
                    let parameter = params.and_then(|_| queries.contract_params(owner, target));
                    reference = Some(ProjectionReference::Callable {
                        unit: owner,
                        owner: target,
                        role: if parameter.is_some() {
                            ProjectionRole::Own
                        } else {
                            ProjectionRole::ExportedRoot
                        },
                    });
                    parameter
                        .map(|p| p.own.clone())
                        .or_else(|| queries.contract_summary(owner, target))
                })
            };
            if !local
                && let Some(effects) =
                    crate::semantic::intrinsics::builtin_contract_effects(&id, &builtin_aliases)
            {
                abi_effects.insert(id, effects);
                problem = problem.terminal(id, effects.intersection(CONTRACT_EFFECTS));
                continue;
            }
            if let Some(reference) = reference {
                problem = problem.reference(id, reference);
            }
            if let Some(summary) = summary {
                problem = problem.seed(id, RuntimeEffects::NONE, None);
                // A local seed is the callable's own evidence. The solve below
                // follows its call edges again, so what a callee contributed
                // must not be seeded here: that would bypass the parameterized
                // call edges, and hide the callable's own cause when both exist.
                let own = local.then(|| facts.own(&id)).flatten().unwrap_or(&summary);
                bounded |= own.bounded() != RuntimeEffects::NONE;
                for (atom, witness) in own.interaction_atoms() {
                    problem = problem.seed_interaction(id, atom.clone(), witness.clone());
                }
                for bit in CONTRACT_BITS {
                    if own.intersects(bit) && !(proven && own.bounded().intersects(bit)) {
                        // This includes a local Rust bridge dispatch: parking
                        // on the blocking pool is a concrete Willow operation,
                        // independent of the unknown foreign implementation.
                        let witness = own.witness(bit).cloned().filter(|w| {
                            !local || (w.is_concrete() && w.contract_owner() == Some(id))
                        });
                        // A solved runtime bound may include unavailable imported
                        // evidence. Re-resolve those edges against current proofs;
                        // only proven local effects are valid additional seeds.
                        if !local || witness.is_some() {
                            problem = problem.seed(id, bit, witness);
                        }
                    }
                }
                if summary
                    .witness(LOCK_EFFECT_WAIT)
                    .and_then(EffectWitness::lock)
                    .is_some_and(|c| c.operation == "extern rust")
                {
                    problem =
                        problem.seed(id, summary.effects().intersection(LOCK_EFFECT_WAIT), None);
                }
            } else if matches!(
                id.synthetic_kind(),
                crate::qualified_name::SyntheticKind::ContractArity
                    | crate::qualified_name::SyntheticKind::ContractInto
            ) {
                problem = problem.body(id);
            } else {
                problem = problem.seed(id, CONTRACT_EFFECTS, None);
                if self.symbols.interactions_enabled {
                    problem = problem.seed_interaction(
                        id,
                        crate::semantic::effects::InteractionAtom::Unknown,
                        None,
                    );
                }
            }
            // Interface union nodes with no implementation do not prove a
            // signature merely because an empty runtime fact was allocated.
            if let Some(owner) = id.owner_type().map(|owner| owner.to_string())
                && self.symbols.lookup_interface(&owner).is_some()
                && id.synthetic_kind() != crate::qualified_name::SyntheticKind::InterfaceDefault
                && !retained_slot
                && graph.get(&id).is_none_or(|sites| {
                    sites.targets.iter().all(|callee| {
                        callee.synthetic_kind()
                            == crate::qualified_name::SyntheticKind::InterfaceDefault
                    })
                })
            {
                problem = problem.provider_seed(id, CONTRACT_EFFECTS, None).boundary(
                    id,
                    crate::semantic::call_graph::CheckedDispatch {
                        kind: crate::semantic::call_graph::DispatchKind::Interface {
                            method: id,
                            key: None,
                        },
                        spawned: false,
                    },
                    Span::dummy(),
                );
            }
        }
        (problem, abi_effects, bounded)
    }

    // An isolated caller does not include the interface union body. Its
    // implementation set belongs to the retained declaration environment.
    fn retained_slot(&self, graph: &CallGraph, id: FunctionId) -> bool {
        graph.get(&id).is_none()
            && id.owner_type().is_some_and(|owner| {
                self.symbols
                    .lookup_interface(&owner.to_string())
                    .is_some_and(|interface| interface.methods.contains_key(id.name().as_ref()))
            })
            && self
                .effect_queries
                .as_ref()
                .is_some_and(|(queries, unit)| queries.has_retained_contract(*unit, id))
    }

    fn seed_contract_calls(
        &self,
        normalized: &CallGraph,
        abi_effects: &HashMap<FunctionId, RuntimeEffects>,
        mut problem: ContractProblem,
        open: bool,
    ) -> ContractProblem {
        // ABI effects are proved at each actual source call, not at a shared
        // synthetic leaf whose representative span might belong to another caller.
        for (&caller, sites) in normalized.iter() {
            let unknown = sites.unknown_span.filter(|_| open && sites.has_unknown).or_else(|| {
                if !open {
                    return None;
                }
                sites.virtual_spans.iter().filter_map(|(target, span)| {
                    let owner = target.owner_type()?.to_string();
                    (self.symbols.lookup_interface(&owner).is_some()
                        && !self.retained_slot(normalized, *target)
                        && normalized.get(target).is_none_or(|body| body.targets.iter().all(|callee| callee.synthetic_kind() == crate::qualified_name::SyntheticKind::InterfaceDefault)))
                        .then_some(*span)
                }).min_by_key(|span| (span.file_id.0, span.start))
            });
            if let Some(span) = unknown {
                for (bit, kind) in [
                    (RuntimeEffects::MAY_BLOCK, LockEffectKind::Block),
                    (RuntimeEffects::MAY_SUSPEND, LockEffectKind::Suspend),
                    (RuntimeEffects::MAY_IO, LockEffectKind::Io),
                    (RuntimeEffects::IO_FS_WRITE, LockEffectKind::Io),
                    (RuntimeEffects::IO_FS_READ, LockEffectKind::Io),
                    (RuntimeEffects::IO_CONSOLE, LockEffectKind::Io),
                    (RuntimeEffects::IO_NET, LockEffectKind::Io),
                    (RuntimeEffects::IO_PROCESS, LockEffectKind::Io),
                    (RuntimeEffects::IO_OTHER, LockEffectKind::Io),
                ] {
                    if !sites.unknown_mask().intersects(bit) {
                        continue;
                    }
                    let witness = Some(EffectWitness::Lock(
                        crate::compiler_db::effects::LockEffectWitness {
                            owner: caller,
                            cause: LockEffectCause {
                                is_conservative: true,
                                span,
                                operation: "unresolved call target".into(),
                                kind,
                                lock: None,
                            },
                        },
                    ));
                    let boundary = sites.unknown_span.is_none()
                        && sites
                            .projection
                            .as_ref()
                            .is_some_and(|p| !p.dispatch.is_empty());
                    problem = if boundary {
                        problem.provider_seed(caller, bit, witness)
                    } else {
                        problem.seed(caller, bit, witness)
                    };
                }
            }
            for (target, span) in &sites.call_spans {
                let Some(effects) = abi_effects
                    .get(target)
                    .filter(|e| **e != RuntimeEffects::ALL)
                else {
                    continue;
                };
                let source = (span.file_id.0, span.start, span.end);
                for bit in [
                    RuntimeEffects::MAY_BLOCK,
                    RuntimeEffects::MAY_SUSPEND,
                    RuntimeEffects::MAY_IO,
                    RuntimeEffects::IO_FS_WRITE,
                    RuntimeEffects::IO_FS_READ,
                    RuntimeEffects::IO_CONSOLE,
                    RuntimeEffects::IO_NET,
                    RuntimeEffects::IO_PROCESS,
                    RuntimeEffects::IO_OTHER,
                    RuntimeEffects::MAY_PANIC,
                    RuntimeEffects::MAY_CHECKED_PANIC,
                    RuntimeEffects::MAY_ALLOCATE,
                ] {
                    if !effects.intersects(bit) || !sites.transmission_mask(target).intersects(bit)
                    {
                        continue;
                    }
                    // Only wait/IO bits carry a lock-style cause; panic and
                    // allocation witnesses record the call-site offsets.
                    let lock_kind = if bit == RuntimeEffects::MAY_BLOCK {
                        Some(LockEffectKind::Block)
                    } else if bit == RuntimeEffects::MAY_SUSPEND {
                        Some(LockEffectKind::Suspend)
                    } else if bit
                        .intersects(RuntimeEffects::MAY_IO.union(RuntimeEffects::IO_CATEGORIES))
                    {
                        Some(LockEffectKind::Io)
                    } else {
                        None
                    };
                    let witness = match lock_kind {
                        Some(kind) => {
                            EffectWitness::Lock(crate::compiler_db::effects::LockEffectWitness {
                                owner: caller,
                                cause: LockEffectCause {
                                    is_conservative: false,
                                    span: *span,
                                    operation: target.to_string().into(),
                                    kind,
                                    lock: None,
                                },
                            })
                        }
                        None if bit == RuntimeEffects::MAY_ALLOCATE => EffectWitness::Allocation {
                            owner: caller,
                            source,
                        },
                        None if target.builtin()
                            == Some(crate::semantic::intrinsics::FreeBuiltin::Panic) =>
                        {
                            EffectWitness::ExplicitPanic {
                                owner: caller,
                                source,
                            }
                        }
                        None => EffectWitness::Panic {
                            owner: caller,
                            source,
                        },
                    };
                    problem = problem.seed(caller, bit, Some(witness));
                }
            }
        }
        problem
    }

    /// Propagate each declaration contract kind once per (type, method).
    /// In particular, a deep chain never rescans all its ancestors per method.
    fn contract_obligations(
        &mut self,
        program: &Program,
        templates: bool,
    ) -> Vec<(FunctionId, EffectContract)> {
        if templates && let Some(inputs) = &mut self.generics.contract_inputs {
            return Self::template_obligations(program, inputs);
        }
        if let Some(declarations) = self.indexed_contract_obligations(program) {
            return declarations;
        }
        let mut visited = 0usize;
        let mut children: HashMap<String, Vec<String>> = HashMap::new();
        let mut obligations: HashMap<String, HashMap<String, ContractSet>> = HashMap::new();
        let mut queue = VecDeque::new();
        let mut types = HashSet::new();
        let canonical = |name: &str| {
            self.symbols
                .lookup_class(name)
                .map(|c| c.name.clone())
                .or_else(|| self.symbols.lookup_interface(name).map(|i| i.name.clone()))
                .unwrap_or_else(|| name.to_string())
        };
        // Only local declarations and their ancestors can impose an obligation
        // in this unit. Do not rescan unrelated imported type families.
        let mut pending: Vec<_> = program
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Class(c) if c.type_params.is_empty() != templates => Some(canonical(&c.name)),
                Item::Interface(i) if i.type_params.is_empty() != templates => {
                    Some(canonical(&i.name))
                }
                _ => None,
            })
            .collect();
        while let Some(name) = pending.pop() {
            if !types.insert(name.clone()) {
                continue;
            }
            if let Some(class) = self.symbols.lookup_class(&name) {
                for parent in class.base_class.iter().map(String::as_str).chain(
                    class.implements.iter().filter_map(|ty| match ty {
                        Type::Named(name) | Type::Generic(name, _) => Some(name.as_str()),
                        _ => None,
                    }),
                ) {
                    let parent = canonical(parent);
                    children
                        .entry(parent.clone())
                        .or_default()
                        .push(name.clone());
                    pending.push(parent);
                }
                visited += class.methods.len();
                for (method, info) in &class.methods {
                    if !info.is_static {
                        for contract in &info.effect_contracts {
                            queue.push_back((name.clone(), method.clone(), contract.clone()));
                        }
                    }
                }
            } else if let Some(interface) = self.symbols.lookup_interface(&name) {
                for parent in &interface.extends {
                    let parent = canonical(parent);
                    children
                        .entry(parent.clone())
                        .or_default()
                        .push(name.clone());
                    pending.push(parent);
                }
                visited += interface.methods.len();
                for (method, info) in &interface.methods {
                    for contract in &info.effect_contracts {
                        queue.push_back((name.clone(), method.clone(), contract.clone()));
                    }
                }
            }
        }
        // Stable declaration locations make inherited diagnostic labels stable
        // even when several ancestors impose the same contract.
        queue.make_contiguous().sort_by_key(|(owner, method, c)| {
            (c.span.file_id, c.span.start, owner.clone(), method.clone())
        });
        while let Some((owner, method, contract)) = queue.pop_front() {
            #[cfg(test)]
            OBLIGATION_WORK.with(|n| n.set(n.get() + 1));
            if matches!(
                contract.kind,
                EffectContractKind::Sending | EffectContractKind::VerificationHeap
            ) {
                continue;
            }
            let entry = obligations
                .entry(owner.clone())
                .or_default()
                .entry(method.clone())
                .or_default();
            if !entry.insert(contract.clone()) {
                continue;
            }
            for child in children.get(&owner).into_iter().flatten() {
                queue.push_back((child.clone(), method.clone(), contract.clone()));
            }
        }
        let mut declarations = Vec::new();
        let mut diagnostics = Vec::new();
        for item in &program.items {
            match item {
                Item::Function(f) if f.type_params.is_empty() != templates => {
                    declarations.extend(
                        f.effect_contracts
                            .iter()
                            .cloned()
                            .map(|c| (FunctionId::free(&f.name), c)),
                    );
                }
                Item::Class(class) if class.type_params.is_empty() != templates => {
                    let owner = canonical(&class.name);
                    for method in &class.methods {
                        let id = FunctionId::method(TypeId::local(&class.name), &method.name);
                        declarations
                            .extend(method.effect_contracts.iter().cloned().map(|c| (id, c)));
                    }
                    // Include inherited implementations, even if the class adds
                    // an interface without declaring a new method body.
                    let explicit_methods: HashMap<_, _> =
                        class.methods.iter().map(|m| (m.name.as_str(), m)).collect();
                    let mut required: Vec<_> = obligations
                        .get(&owner)
                        .into_iter()
                        .flat_map(|m| m.iter())
                        .collect();
                    required.sort_by_key(|(method, _)| *method);
                    for (method, contracts) in required {
                        let Some(declaring) = self.resolved_method_class(&class.name, method)
                        else {
                            continue;
                        };
                        let id = self.effect_index.local_target(FunctionId::method(
                            TypeId::from_source_name(&declaring),
                            method,
                        ));
                        let explicit = explicit_methods.get(method.as_str()).copied();
                        for contract in contracts.values() {
                            if let Some(m) = explicit
                                && !m.effect_contracts.is_empty()
                                && {
                                    let declared = self.canonical_interaction_contracts(
                                        &m.effect_contracts,
                                        &m.params,
                                    );
                                    !self.preserves_contract(&declared, contract)
                                }
                            {
                                diagnostics.push(Diagnostic::new(Severity::Error, ErrorCode::E2611, format!("override `{id}` weakens inherited effect contract `{}`", contract.kind.name()))
                                        .with_label(Label::primary(m.span, "override must preserve all inherited prohibitions"))
                                        .with_label(Label::secondary(contract.span, "inherited contract declared here")));
                            }
                            declarations.push((id, contract.clone()));
                        }
                    }
                }
                Item::Interface(interface) if interface.type_params.is_empty() != templates => {
                    let owner = canonical(&interface.name);
                    for method in &interface.methods {
                        let inherited = obligations.get(&owner).and_then(|m| m.get(&method.name));
                        for contract in inherited
                            .into_iter()
                            .flat_map(|contracts| contracts.values())
                        {
                            if !method.effect_contracts.is_empty() && {
                                let declared = self.canonical_interaction_contracts(
                                    &method.effect_contracts,
                                    &method.params,
                                );
                                !self.preserves_contract(&declared, contract)
                            } {
                                diagnostics.push(Diagnostic::new(Severity::Error, ErrorCode::E2611, format!("interface method `{}::{}` weakens an inherited effect contract", interface.name, method.name))
                                    .with_label(Label::primary(method.span, "weakened contract"))
                                    .with_label(Label::secondary(contract.span, "inherited contract declared here")));
                            }
                            if method.default_body.is_some() {
                                declarations.push((
                                    interface_default_effect_id(&interface.name, &method.name),
                                    contract.clone(),
                                ));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        for diagnostic in diagnostics {
            self.push(diagnostic);
        }
        Self::order_contracts(&mut declarations);
        if !types.is_empty() {
            crate::query_stats::query_cache(|| {
                serde_json::json!({"method_contracts":{"type_visits":types.len(),"member_visits":visited,"declarations":declarations.len()}}).to_string()
            });
        }
        self.retain_contract_obligations(program, templates, &declarations);
        declarations
    }

    fn template_obligations(
        program: &Program,
        inputs: &mut super::generics::ContractInputs,
    ) -> Vec<(FunctionId, EffectContract)> {
        // The source pass already resolved inherited obligations and
        // their order. Member signatures can include unselected peers.
        let mut declarations = Vec::new();
        for item in &program.items {
            if let Item::Function(f) = item
                && !f.type_params.is_empty()
            {
                declarations.extend(
                    f.effect_contracts
                        .iter()
                        .cloned()
                        .map(|c| (FunctionId::free(&f.name), c)),
                );
            }
        }
        for (id, contracts) in std::mem::take(&mut inputs.obligations) {
            declarations.extend(contracts.into_iter().map(|c| (id, c)));
        }
        Self::order_contracts(&mut declarations);
        declarations
    }

    fn indexed_contract_obligations(
        &self,
        program: &Program,
    ) -> Option<Vec<(FunctionId, EffectContract)>> {
        if let Some((queries, unit)) = &self.effect_queries {
            let methods = queries.methods.borrow();
            if methods.indexed {
                let mut declarations = Vec::new();
                for item in &program.items {
                    if let Item::Function(f) = item {
                        declarations.extend(
                            f.effect_contracts
                                .iter()
                                .cloned()
                                .map(|c| (FunctionId::free(&f.name), c)),
                        );
                    }
                }
                for (&(owner, id), contracts) in &methods.contracts {
                    if owner == *unit {
                        declarations.extend(contracts.iter().cloned().map(|c| (id, c)));
                    }
                }
                Self::order_contracts(&mut declarations);
                return Some(declarations);
            }
        }
        None
    }

    pub(super) fn retain_contract_obligations(
        &mut self,
        program: &Program,
        templates: bool,
        declarations: &[(FunctionId, EffectContract)],
    ) {
        if templates {
            for item in &program.items {
                if let Item::Class(c) = item
                    && !c.type_params.is_empty()
                {
                    for m in &c.methods {
                        self.generics.template_contracts.insert(
                            FunctionId::method(TypeId::local(&c.name), &m.name),
                            Vec::new(),
                        );
                    }
                }
            }
            for (id, contract) in declarations {
                if id.owner().is_some() {
                    self.generics
                        .template_contracts
                        .entry(*id)
                        .or_default()
                        .push(contract.clone());
                }
            }
        }
        if (templates || !self.template_precheck)
            && let Some((queries, unit)) = &self.effect_queries
            && queries.retains_regions()
        {
            let mut methods = queries.methods.borrow_mut();
            for item in &program.items {
                match item {
                    Item::Class(c) => {
                        for m in &c.methods {
                            let id = FunctionId::method(TypeId::local(&c.name), &m.name);
                            methods.owners.insert(
                                (*unit, id),
                                crate::compiler_db::effects::MethodOwner {
                                    unit: crate::module::ModuleId(m.span.file_id.0),
                                    source: id,
                                    body: m.body.id,
                                },
                            );
                            methods.readers.entry((*unit, id)).or_default();
                            methods.contracts.entry((*unit, id)).or_default();
                        }
                    }
                    Item::Interface(i) => {
                        for m in &i.methods {
                            if let Some(body) = &m.default_body {
                                let id = interface_default_effect_id(&i.name, &m.name);
                                methods.owners.insert(
                                    (*unit, id),
                                    crate::compiler_db::effects::MethodOwner {
                                        unit: crate::module::ModuleId(m.span.file_id.0),
                                        source: id,
                                        body: body.id,
                                    },
                                );
                                methods.readers.entry((*unit, id)).or_default();
                                methods.defaults.entry((*unit, id)).or_default();
                                methods.contracts.entry((*unit, id)).or_default();
                            }
                        }
                    }
                    _ => {}
                }
            }
            for (id, c) in declarations {
                if id.owner().is_some() {
                    methods.issued.entry((*unit, *id)).or_default().contracts += 1;
                    methods
                        .contracts
                        .entry((*unit, *id))
                        .or_default()
                        .push(c.clone());
                }
            }
        }
    }

    fn order_contracts(declarations: &mut Vec<(FunctionId, EffectContract)>) {
        if declarations.iter().all(|(_, c)| c.interaction.is_none()) {
            declarations.sort_by_key(|(id, c)| (*id, c.kind.name(), c.span.file_id, c.span.start));
            declarations.dedup_by_key(|(id, c)| (*id, c.kind));
        } else {
            declarations.sort_by_cached_key(|(id, c)| {
                (
                    *id,
                    c.display_name().into_owned(),
                    c.span.file_id,
                    c.span.start,
                )
            });
            declarations.dedup_by(|(a, ac), (b, bc)| {
                a == b && ac.kind == bc.kind && ac.interaction == bc.interaction
            });
        }
    }

    fn report_static_verification(&mut self, program: &Program) {
        if !self.enforce_send_sync {
            for item in &program.items {
                if let Item::Function(f) = item
                    && f.effect_contracts
                        .iter()
                        .any(|a| a.kind == EffectContractKind::VerificationHeap)
                {
                    self.push(
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E2631,
                            "@verified(heap) requires completed transfer/loan checking",
                        )
                        .with_label(Label::primary(
                            f.span,
                            "enable ownership checking before verification",
                        )),
                    );
                }
            }
        }
        let diagnostics = self.proofs.check(super::verification::Inputs {
            program,
            expr_types: &self.expr_types,
            diagnostics: &self.errors,
            builtin_calls: &self.builtin_calls,
            writes: self
                .resolution
                .field_writes
                .as_deref()
                .expect("field write analysis"),
            analysis_calls: &self.analysis_calls,
            effects: &self.effect_queries,
            index: &self.effect_index,
        });
        for diagnostic in diagnostics {
            self.push(diagnostic);
        }
    }

    fn contract_callback_via(
        &self,
        caller: FunctionId,
        callee: FunctionId,
        span: Option<Span>,
    ) -> Option<String> {
        let via = self
            .param_judgment
            .as_ref()?
            .callback_paths
            .get(&(caller, callee, span?))
            .copied()
            .flatten()?;
        Some(self.contract_callee_name(via))
    }

    fn contract_callee_name(&self, callee: FunctionId) -> String {
        if callee.is_lambda()
            && let Some(slot) = self
                .body_queries
                .as_ref()
                .and_then(|q| q.index().diagnostic_ordinal(callee))
                .or_else(|| callee.lambda_ordinal())
        {
            return format!("<lambda {slot}>");
        }
        callee.to_string()
    }

    pub(crate) fn check_resolved_obligations(
        &mut self,
        imports: std::sync::Arc<HashMap<String, String>>,
    ) {
        self.effect_index.imports = imports;
        let program = Program {
            interaction_syntax: false,
            items: Vec::new(),
            imports: Vec::new(),
            module: None,
            instantiation_types: Vec::new(),
            type_uses: Vec::new(),
        };
        self.report_effect_contracts(
            &program,
            &CallGraph::default(),
            &EffectProblem::new().solve_reachable(&CallGraph::default()),
            false,
        );
        crate::diagnostics::checking::Stage::Contract.stamp(&mut self.errors, None);
    }

    fn retain_runtime_obligations(&self, declarations: &mut Vec<(FunctionId, EffectContract)>) {
        // Template recovery can report effects before the final proof phase.
        // It must not interpret a deliberately unattempted value proof as a
        // no-panic violation. Valid builds check these obligations after full
        // ownership checking and modular proof summaries are available.
        let deferred_proofs: HashSet<_> = if self.template_precheck {
            declarations
                .iter()
                .filter_map(|(id, c)| {
                    (id.owner().is_none() && c.kind == EffectContractKind::Verified).then_some(*id)
                })
                .collect()
        } else {
            HashSet::new()
        };
        declarations.retain(|(id, c)| {
            if c.kind == EffectContractKind::NoPanic && deferred_proofs.contains(id) {
                return false;
            }
            (self.symbols.interactions_enabled && c.kind == EffectContractKind::Pure)
                || !matches!(
                    c.kind,
                    EffectContractKind::Pure
                        | EffectContractKind::Verified
                        | EffectContractKind::VerificationHeap
                        | EffectContractKind::Sending
                )
        });
    }

    fn capture_source_runtime(
        &mut self,
        graph: &CallGraph,
        facts: &EffectFacts<EffectWitness>,
        templates: bool,
    ) {
        if let Some(summaries) = self.generics.captured_summaries(templates) {
            for &id in graph.ids() {
                if let Some(summary) = facts.get(&id) {
                    summaries.insert(id, super::generics::SourceSummary::new(summary.effects()));
                }
            }
        }
    }

    fn capture_source_bounds(
        &mut self,
        contract_facts: &EffectFacts<EffectWitness>,
        templates: bool,
    ) {
        if let Some(summaries) = self.generics.captured_summaries(templates) {
            for (id, summary) in summaries {
                if let Some(fact) = contract_facts.get(id) {
                    summary.contract = fact.effects();
                    if self.symbols.interactions_enabled {
                        summary.interactions = Some(std::sync::Arc::new(fact.clone()));
                    }
                    if !templates {
                        for bit in CONTRACT_BITS {
                            if fact.witness(bit).is_some() {
                                summary.witnessed = summary.witnessed.union(bit);
                            }
                        }
                    }
                }
            }
        }
    }

    /// Publish one unit's solved contract summaries: closed facts and
    /// parameterized summaries to other units, the judged per-function
    /// summaries to the AI capture, and each lock body's wait judgment.
    fn publish_solved(
        &mut self,
        solved: &mut ContractLevels,
        judgment: Option<&crate::semantic::param_effects::Judgment>,
        templates: bool,
    ) {
        if !templates && let Some(mut projection) = solved.projection.take() {
            projection
                .own
                .extend(solved.params.keys().map(|&id| (id, id)));
            projection
                .roots
                .extend(solved.exported.iter().filter_map(|(&id, _)| {
                    let root = judgment
                        .and_then(|j| j.roots.get(&id))
                        .copied()
                        .unwrap_or(id);
                    (!projection.references.contains_key(&root)).then_some((id, root))
                }));
            projection.initialize_index();
            if let Some((queries, unit)) = &self.effect_queries {
                queries
                    .contract_projection
                    .borrow_mut()
                    .insert(*unit, std::sync::Arc::new(projection));
                queries.invalidate_contract_projection();
            }
        }
        let contract_facts = std::sync::Arc::new(solved.exported.clone());
        if !templates && let Some((queries, unit)) = &self.effect_queries {
            if queries.retains_regions() || queries.is_fragment() {
                queries.contract_reads.borrow_mut().insert(
                    *unit,
                    solved
                        .levels
                        .iter()
                        .flat_map(|(graph, _)| {
                            graph
                                .iter()
                                .flat_map(|(_, sites)| sites.targets.iter().copied())
                        })
                        .collect(),
                );
            }
            queries
                .contract_facts
                .borrow_mut()
                .insert(*unit, std::sync::Arc::clone(&contract_facts));
            queries.contract_params.borrow_mut().insert(
                *unit,
                std::sync::Arc::new(std::mem::take(&mut solved.params)),
            );
        }
        if !templates
            && let Some((queries, _)) = &self.effect_queries
            && queries.analysis.borrow().is_some()
        {
            // The AI snapshot displays these closed summaries unchanged, so
            // `willow effects` and `verify-edit` read what the contracts read.
            let roots = judgment.map(|j| &j.roots);
            self.judged_effects = solved
                .exported
                .iter()
                .map(|(&id, _)| {
                    let node = roots.and_then(|r| r.get(&id)).unwrap_or(&id);
                    let mut judged = solved.judged(node);
                    if let Some(summary) = solved.exported.get(&id) {
                        for bit in CONTRACT_BITS {
                            if matches!(
                                summary.witness(bit),
                                Some(EffectWitness::Declaration { .. })
                            ) {
                                judged.insert(bit.bits(), Certainty::Proven);
                            }
                        }
                    }
                    (id, judged)
                })
                .collect();
        }
        if let Some(judgment) = judgment {
            self.judged_locks = judgment
                .locks
                .iter()
                .map(|(&span, node)| (span, solved.judge(node, LOCK_EFFECT_WAIT)))
                .collect();
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Keep the ordered own/public solve, proof capture, publication and contract diagnostics together"
    )]
    pub(super) fn report_effect_contracts(
        &mut self,
        program: &Program,
        graph: &CallGraph,
        facts: &EffectFacts<EffectWitness>,
        templates: bool,
    ) {
        self.flow_materialize_projections();
        self.capture_source_runtime(graph, facts, templates);
        let mut declarations = self.contract_obligations(program, templates);
        if self.symbols.interactions_enabled {
            let parameters: HashMap<_, _> = interaction_bounds::declarations(program)
                .into_iter()
                .map(|(id, _, params)| (id, params))
                .collect();
            for (id, contract) in &mut declarations {
                if let (Some(params), Some(clause)) = (parameters.get(id), &contract.interaction) {
                    contract.interaction = Some(self.resolve_interaction_clause_kind(
                        clause,
                        params,
                        contract.kind == EffectContractKind::NoNamed,
                    ));
                }
            }
        }
        if templates && let Some(records) = &mut self.generics.template_facts {
            records.roots.extend(declarations.iter().map(|(id, _)| *id));
        }
        self.report_purity(program, graph, &declarations, templates);
        if !templates && !self.template_precheck {
            self.report_static_verification(program);
        }

        self.retain_runtime_obligations(&mut declarations);
        let public = self.public_interactions(program, &declarations);
        let judgment = self.param_judgment.take();
        let mut solved = match &judgment {
            None => self.solve_contracts(
                program,
                graph,
                facts,
                declarations
                    .iter()
                    .map(|(id, _)| *id)
                    .chain(self.interaction_transfers.iter().map(|t| t.owner)),
                &public,
            ),
            Some(judgment) => self.solve_judgment(program, judgment, facts, &declarations, &public),
        };
        for (id, published) in &public {
            if let Some(parameter) = solved.params.get_mut(id) {
                std::sync::Arc::make_mut(parameter)
                    .own
                    .replace_interactions(published);
            }
            if let Some(summary) = solved.exported.get(id).cloned() {
                let mut summary = summary;
                summary.replace_interactions(published);
                solved.exported.replace(*id, summary);
            }
        }
        if self.symbols.interactions_enabled
            && !templates
            && let Some((queries, unit)) = &self.effect_queries
            && let Some(captured) = queries
                .analysis
                .borrow_mut()
                .as_mut()
                .and_then(|a| a.get_mut(unit))
        {
            let declared = declarations
                .iter()
                .filter_map(|(id, contract)| {
                    if contract.kind != EffectContractKind::Uses {
                        return None;
                    }
                    let clause = contract.interaction.as_ref()?;
                    Some((*id, (clause.source_text(), self.interaction_row(clause))))
                })
                .collect();
            crate::ai::capture_interactions(captured, &solved.exported, declared);
        }
        self.capture_source_bounds(&solved.exported, templates);
        let proven = self.proofs.record_panic_evidence(&solved.exported);
        let infrastructure_failures = self.proofs.infrastructure_blocked_proofs();
        self.publish_solved(&mut solved, judgment.as_ref(), templates);
        self.refine_scalar_lock_sites(program, !templates, facts);
        self.param_judgment = judgment;
        self.report_interaction_transfers(solved.open().0, &solved.exported);
        if !templates {
            self.publish_interaction_dependencies();
        }
        if declarations.is_empty() {
            return;
        }
        let forbidden = declarations
            .iter()
            .fold(RuntimeEffects::NONE, |bits, (_, c)| {
                bits.union(c.kind.forbidden())
            });
        let bits: Vec<_> = CONTRACT_BITS
            .into_iter()
            .filter(|bit| forbidden.intersects(*bit))
            .collect();
        let mut paths: HashMap<(usize, usize), WitnessPaths> = HashMap::new();
        let mut span_index = None;
        let mut interaction_paths = Default::default();
        for (id, contract) in declarations {
            if self.report_interaction_obligation(
                id,
                &contract,
                solved.open().0,
                solved.open().1,
                public.get(&id),
                None,
                &mut interaction_paths,
            ) {
                continue;
            }
            if let Some(published) = public.get(&id)
                && published.effects().intersects(contract.kind.forbidden())
            {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E2610,
                        format!(
                            "declared interaction bound contradicts `{}` on `{id}`",
                            contract.display_name()
                        ),
                    )
                    .with_label(Label::primary(
                        contract.span,
                        "contradictory interaction promises",
                    ))
                    .with_contract_owner(id)
                    .with_help("narrow the positive bound or remove the contradictory prohibition"),
                );
                continue;
            }
            let judged = if contract.kind == EffectContractKind::NoIoExceptCallbacks {
                id
            } else {
                self.param_judgment
                    .as_ref()
                    .and_then(|j| j.roots.get(&id).copied())
                    .unwrap_or(id)
            };
            let Some(summary) = solved.open().1.get(&judged) else {
                self.push(Diagnostic::new(Severity::Error, ErrorCode::E2610,
                        format!("effect contract `{}` cannot be proven for `{id}`: missing verified summary", contract.kind.name()))
                        .with_label(Label::primary(contract.span, "effect contract declared here"))
                        .with_contract_owner(id).with_undetermined(true));
                continue;
            };
            let forbidden = contract.kind.forbidden().intersection(summary.effects());
            if contract.kind == EffectContractKind::NoPanic && proven.contains(&id) {
                continue;
            }
            // Prefer a proven violation over uncertainty in another bit.
            let Some((level, index, certainty)) = solved.choose(&judged, &bits, forbidden) else {
                continue;
            };
            if templates && let Some(records) = &mut self.generics.template_facts {
                // A boundary can hide a proven cause for another forbidden
                // bit. Resolve all competing bits of this obligation only.
                records
                    .witnesses
                    .push((id, super::generics::Witness::Effect(forbidden)));
            }
            let bit = bits[index];
            let (level_graph, level_facts) = solved.level(level);
            let summary = level_facts
                .get(&judged)
                .expect("a chosen level has the judged summary");
            let cause = summary
                .witness(bit)
                .and_then(contract_cause)
                .filter(|_| certainty == Certainty::Proven);
            let proven = certainty == Certainty::Proven;
            let mut diagnostic = Diagnostic::new(
                Severity::Error,
                ErrorCode::E2610,
                format!(
                    "effect contract `{}` {} `{id}`",
                    contract.kind.name(),
                    if proven {
                        "violated by"
                    } else {
                        "cannot be proven for"
                    }
                ),
            )
            .with_undetermined(!proven)
            .with_contract_owner(id)
            .with_label(Label::secondary(
                contract.span,
                "effect contract declared here",
            ));
            // An unavailable proof service can leave guards undischargeable.
            // Semantic invalidity alone is not effect causality: another error
            // in this function or a callee may be unrelated to this hazard.
            // Explicit panic remains independently actionable even when proof
            // infrastructure is unavailable.
            if contract.kind == EffectContractKind::NoPanic
                && !matches!(
                    summary.witness(bit),
                    Some(EffectWitness::ExplicitPanic { .. })
                )
            {
                diagnostic.cause = infrastructure_failures.get(&id).copied();
            }
            let path = paths
                .entry((level, index))
                .or_insert_with(|| witness_paths(level_graph, level_facts, bit));
            let mut chain = vec![id.to_string()];
            let mut cursor = judged;
            let mut conversion_span = None;
            while let Some(&(callee, span)) = path.get(&cursor) {
                if callee.synthetic_kind() == crate::qualified_name::SyntheticKind::ContractInto {
                    conversion_span = span;
                } else if !(crate::semantic::param_effects::Judgment::is_judgment_node(&callee)
                    || (cursor == judged && callee == id))
                {
                    if let Some(via) = self.contract_callback_via(cursor, callee, span) {
                        chain.push(via);
                    }
                    let name = self.contract_callee_name(callee);
                    if let Some(span) = conversion_span.take().or(span) {
                        let message = format!(
                            "`{}` calls `{name}`",
                            chain.last().expect("effect paths begin with the caller")
                        );
                        diagnostic = diagnostic.with_label(if !proven && chain.len() == 1 {
                            Label::primary(span, message)
                        } else {
                            Label::secondary(span, message)
                        });
                    }
                    chain.push(name);
                }
                cursor = callee;
            }
            match cause {
                Some((span, operation)) => {
                    let span = if span.line == 0 {
                        span_index
                            .get_or_insert_with(|| source_span_index(program))
                            .get(&(span.file_id.0, span.start, span.end))
                            .copied()
                            .unwrap_or(span)
                    } else {
                        span
                    };
                    diagnostic = diagnostic.with_label(Label::primary(
                        span,
                        format!("root operation `{operation}`"),
                    ));
                    chain.push(operation.to_owned());
                }
                None => {
                    // A conservative wait/IO bound still locates the operation
                    // that may exhibit the effect.
                    if let Some(cause) = summary.witness(bit).and_then(EffectWitness::lock) {
                        diagnostic = diagnostic.with_label(Label::primary(
                            cause.span,
                            format!("possible operation `{}`", cause.operation),
                        ));
                        chain.push(cause.operation.to_string());
                    } else {
                        diagnostic = diagnostic.with_label(Label::primary(
                            contract.span,
                            "effect has no available source witness",
                        ));
                    }
                }
            }
            let certainty = certainty.label();
            if contract.kind == EffectContractKind::NoPanic
                && let Some(evidence) = self.proofs.panic_evidence().get(&id)
            {
                diagnostic = diagnostic.with_note(format!(
                    "no_panic evidence: {} ({})",
                    evidence.status.as_str(),
                    evidence.basis.as_str()
                ));
            }
            diagnostic = diagnostic.with_note(format!(
                "certainty: {certainty}; call chain: {}",
                chain.join(" -> ")
            ));
            if matches!(
                contract.kind,
                EffectContractKind::NoWait | EffectContractKind::NoSuspend
            ) {
                diagnostic = diagnostic.with_help(if summary.witness(bit).and_then(EffectWitness::lock)
                    .is_some_and(|cause| cause.operation == "unresolved call target") {
                    "a no-wait contract needs a proven nonwaiting target; unconstrained function values and open dispatch may suspend"
                } else {
                    "unreviewed Rust calls wait on the blocking pool; a current reviewed nonblocking declaration is required where waiting is forbidden"
                });
            }
            if contract.kind == EffectContractKind::NoPanic {
                diagnostic = diagnostic.with_help("checked arithmetic, FrozenArray indexing and contract guards can be discharged by @pure @verified with sufficient requires; explicit panic and unsupported operations remain violations");
            }
            self.push(diagnostic);
        }
    }
}

#[cfg(test)]
mod tests;
