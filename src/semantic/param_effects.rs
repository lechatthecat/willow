//! Parameterized effect summaries for callables that invoke function values
//! received as parameters or captured from an enclosing callable.
//!
//! A body's summary is its own call edges plus symbolic *holes*: the
//! parameters it may invoke. A caller instantiates the holes with the values
//! it actually passes, so `apply(|v| v + 1, x)` does not inherit the effects of
//! a different caller's callback. Holes that no caller instantiates close over
//! the closed-world value bucket of that parameter as a conservative bound.
//!
//! Every effect consumer (contract proofs, lock-held waits, exported contract
//! summaries) reads the same three graphs built here:
//! - `proven`: calls the source names, a dispatched call contributing every
//!   implementation it can select;
//! - `bound`: `proven` plus the closed-world buckets of function values the
//!   evaluation could not narrow;
//! - `open`: `bound` plus every unresolved call as an unknown callee.
mod evaluation;

mod owner_stages;

use crate::diagnostics::Span;
use crate::id_collections::IdMap;
use crate::parser::ast::*;
use crate::parser::iter::{AstEvent, AstWalk};
use crate::qualified_name::SyntheticKind;
use crate::semantic::call_graph::{
    CallGraph, CallSites, ClassHierarchy, UnsupportedInitialization,
};
use crate::semantic::ids::{FunctionId, TypeId};
use crate::semantic::indirect_lock::IndirectCall;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;

/// Parameter `index` of callable `owner`.
pub(crate) type Hole = (FunctionId, u32);
pub(crate) const INTERACTION_MASK: u16 = crate::semantic::effects::RuntimeEffects::MAY_IO
    .union(crate::semantic::effects::RuntimeEffects::IO_CATEGORIES)
    .bits();
pub(crate) const HAZARD_MASK: u16 = Judged::BITS & !INTERACTION_MASK;

fn union_mask(a: Option<u16>, b: Option<u16>) -> Option<u16> {
    a.zip(b).map(|(a, b)| a | b)
}
fn intersect_mask(a: Option<u16>, b: u16) -> Option<u16> {
    if b == Judged::BITS {
        return a;
    }
    Some(a.map_or(b, |a| a & b))
}
fn join_mask<K: Ord + Copy>(
    masks: &mut BTreeMap<K, u16>,
    key: K,
    exists: bool,
    incoming: Option<u16>,
) -> bool {
    let prior = masks.get(&key).copied();
    let next = if exists {
        union_mask(prior, incoming)
    } else {
        incoming
    };
    if prior == next {
        return false;
    }
    if let Some(mask) = next {
        masks.insert(key, mask);
    } else {
        masks.remove(&key);
    }
    true
}
/// Closed-world values of each callable parameter, and whether values from
/// outside this unit (or unmodelled storage) can also reach it.
pub(crate) type ParamBuckets = HashMap<Hole, (Vec<FunctionId>, bool)>;

/// How certain an edge is. Joins take the maximum: one definite path is a proof.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Cert {
    Bound,
    Proven,
}

/// The certainty of a judgment, including the open-world level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Certainty {
    Proven,
    Bound,
    Unknown,
}

impl Certainty {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Proven => "compiler-proven",
            Self::Bound => "conservative-bound",
            Self::Unknown => "unknown",
        }
    }
}

/// One callable's closed summary as every consumer reads it: each runtime
/// effect bit the summary contains, split by how certain that bit is. The
/// contract judgment produces it; `willow effects` and `verify-edit` display
/// it unchanged, so all of them agree on the same bits and certainties.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct Judged {
    pub proven: u16,
    pub bound: u16,
    pub unknown: u16,
}

impl Judged {
    /// The runtime effect bits the judgment decides. Preemption and
    /// non-preemptible regions are scheduling facts of the single compiled
    /// body (the ABI), which every caller shares, so they stay outside it.
    pub const BITS: u16 = crate::semantic::effects::RuntimeEffects::MAY_ALLOCATE
        .union(crate::semantic::effects::RuntimeEffects::MAY_BLOCK)
        .union(crate::semantic::effects::RuntimeEffects::MAY_SUSPEND)
        .union(crate::semantic::effects::RuntimeEffects::MAY_PANIC)
        .union(crate::semantic::effects::RuntimeEffects::MAY_IO)
        .union(crate::semantic::effects::RuntimeEffects::IO_CATEGORIES)
        .bits();

    pub(crate) fn insert(&mut self, bit: u16, certainty: Certainty) {
        match certainty {
            Certainty::Proven => self.proven |= bit,
            Certainty::Bound => self.bound |= bit,
            Certainty::Unknown => self.unknown |= bit,
        }
    }

    /// Every bit the summary may exhibit, whatever its certainty.
    pub fn may(self) -> u16 {
        self.proven | self.bound | self.unknown
    }

    pub(crate) fn certainty(self, bit: u16) -> Option<Certainty> {
        if self.proven & bit != 0 {
            Some(Certainty::Proven)
        } else if self.bound & bit != 0 {
            Some(Certainty::Bound)
        } else if self.unknown & bit != 0 {
            Some(Certainty::Unknown)
        } else {
            None
        }
    }

    /// Whether no unresolved callee contributes to the summary. Such a callee
    /// may exhibit every effect, so it always leaves an unknown bit.
    pub(crate) fn is_closed(self) -> bool {
        self.unknown == 0
    }

    /// Members sharing one name: a bit is present when any member has it, at
    /// the strongest certainty any member gives it.
    pub fn join(self, other: Self) -> Self {
        let proven = self.proven | other.proven;
        let bound = (self.bound | other.bound) & !proven;
        Self {
            proven,
            bound,
            unknown: (self.unknown | other.unknown) & !(proven | bound),
        }
    }
}

#[derive(Clone, Debug)]
enum Operand {
    Known(FunctionId),
    Hole(Hole),
    /// Result of call site `index` of body `owner`.
    Ret(FunctionId, usize),
    Union(Arc<Vec<Operand>>),
    /// A fresh object of a memberwise class held by a local whose only uses
    /// read its fields: the constructor argument of each instance field.
    Fields(Arc<Vec<(String, Operand)>>),
    /// A fresh array literal held by a local whose only uses read elements.
    Elements(Arc<Vec<Operand>>),
    /// A value of a non-function type: nothing to invoke.
    Data,
    Unknown,
}

impl PartialEq for Operand {
    fn eq(&self, other: &Self) -> bool {
        let mut pending = vec![(self, other)];
        let mut seen = HashSet::new();
        while let Some((left, right)) = pending.pop() {
            if std::ptr::eq(left, right)
                || !seen.insert((std::ptr::from_ref(left), std::ptr::from_ref(right)))
            {
                continue;
            }
            match (left, right) {
                (Self::Known(a), Self::Known(b)) if a == b => {}
                (Self::Hole(a), Self::Hole(b)) if a == b => {}
                (Self::Ret(a, x), Self::Ret(b, y)) if a == b && x == y => {}
                (Self::Data, Self::Data) | (Self::Unknown, Self::Unknown) => {}
                (Self::Union(a), Self::Union(b)) | (Self::Elements(a), Self::Elements(b))
                    if a.len() == b.len() =>
                {
                    pending.extend(a.iter().zip(b.iter()))
                }
                (Self::Fields(a), Self::Fields(b)) if a.len() == b.len() => {
                    for ((name, value), (other_name, other_value)) in a.iter().zip(b.iter()) {
                        if name != other_name {
                            return false;
                        }
                        pending.push((value, other_value));
                    }
                }
                _ => return false,
            }
        }
        true
    }
}

/// Visit a shared operand DAG once per certainty context. The visited inventory
/// is local to this value read: return-site values and dependency observations
/// cannot leak between body passes or call sites.
fn visit_operand_leaves(op: &Operand, mut visit: impl FnMut(&Operand, Cert)) -> (usize, usize) {
    let mut pending = vec![(op, false)];
    let mut seen = HashSet::new();
    let mut steps = 0;
    while let Some((op, bound)) = pending.pop() {
        steps += 1;
        if let Operand::Union(children) = op {
            let bound = bound || children.len() >= 2;
            if seen.insert((Arc::as_ptr(children), bound)) {
                pending.extend(children.iter().map(|child| (child, bound)));
            }
        } else {
            visit(op, if bound { Cert::Bound } else { Cert::Proven });
        }
    }
    (steps, seen.len())
}

#[derive(Clone, Debug, PartialEq)]
enum Callee {
    Value(Operand),
    Target(FunctionId),
    /// No single static target: a builtin without a body, an unresolved call,
    /// or (`poly`) a method call with several dispatch candidates.
    Opaque {
        method: Option<String>,
    },
    /// A virtual call resolved to the bodies it can select: one exact
    /// implementation, or the closed-world union of implementations.
    /// `superseded` are the checked call-graph targets the site stands for.
    Dispatch {
        targets: Vec<FunctionId>,
        superseded: Vec<FunctionId>,
    },
}

#[derive(Clone, Debug, PartialEq)]
struct Site {
    interaction_bound: bool,
    projection_virtual: bool,
    span: Span,
    callee: Callee,
    args: Vec<Operand>,
    arg_spans: Vec<Span>,
    spawned: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct Body {
    declared_interactions: Option<BTreeSet<u32>>,
    id: FunctionId,
    /// This body and its lexically enclosing callables, innermost first.
    scope: Vec<FunctionId>,
    sites: Vec<Site>,
    returns: Vec<Operand>,
}

impl Body {
    /// Spans belong to freshly rebuilt diagnostics, not solved value state.
    /// Indirect-callback classification is semantic and must still agree at
    /// each argument position when those spans move.
    fn same_evaluation(
        &self,
        other: &Self,
        indirect: &HashSet<Span>,
        other_indirect: &HashSet<Span>,
    ) -> bool {
        self.id == other.id
            && self.scope == other.scope
            && self.declared_interactions == other.declared_interactions
            && self.returns == other.returns
            && self.sites.len() == other.sites.len()
            && self.sites.iter().zip(&other.sites).all(|(a, b)| {
                a.interaction_bound == b.interaction_bound
                    && a.callee == b.callee
                    && a.projection_virtual == b.projection_virtual
                    && a.args == b.args
                    && a.spawned == b.spawned
                    && a.arg_spans.len() == b.arg_spans.len()
                    && a.arg_spans
                        .iter()
                        .zip(&b.arg_spans)
                        .all(|(a, b)| indirect.contains(a) == other_indirect.contains(b))
            })
    }
}

/// Checked facts the capture reads. All of them are already computed by the
/// checker; the capture never resolves names or types again.
pub(crate) struct Inputs<'a> {
    pub program: &'a Program,
    pub calls: &'a IdMap<ExprId, Option<FunctionId>>,
    /// Checked expression types: arguments of a non-function type carry no
    /// callable value.
    pub types: &'a IdMap<ExprId, Type>,
    /// Source spans are shared by monomorphized copies; the creator selects
    /// the checked callable identity belonging to this concrete body.
    pub origins: HashMap<(Option<FunctionId>, Span), Option<FunctionId>>,
    pub super_calls: HashMap<Span, FunctionId>,
    /// Checked constructor layouts survive scoped body replay, including
    /// inherited and imported fields absent from this program fragment.
    pub memberwise: HashMap<Span, &'a [String]>,
    /// Spans of recorded indirect calls, including callback arguments handed
    /// to callees without a Willow body.
    pub indirect: HashSet<Span>,
    pub local_target: &'a dyn Fn(FunctionId) -> FunctionId,
    /// The checker's dispatch inventory, shared with the effect analysis.
    pub hierarchy: &'a ClassHierarchy,
    /// The parameterized summary a callable of another unit published.
    pub foreign: &'a dyn Fn(FunctionId) -> Option<Arc<ForeignSummary>>,
    /// Dispatch nodes of generic interface methods with several
    /// implementations.
    pub generic_unions: HashSet<FunctionId>,
    /// The implementations a generic union reaches from a receiver of the
    /// given type. `None` when the type does not name one instantiation.
    pub instance: &'a dyn Fn(FunctionId, &Type) -> Option<Vec<FunctionId>>,
    /// Set while judging single bodies of an accepted unit, whose other
    /// bodies are not captured. Raised when a function value enters a
    /// dispatch: only the whole unit shows what its candidates do with it.
    pub partial: Option<&'a std::cell::Cell<bool>>,
}

/// What a callable of another unit does with its function parameters:
/// the positions it invokes and the function values it returns.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ForeignSummary {
    pub(crate) holes: Box<[(u32, Cert)]>,
    symbolic_owner: Option<FunctionId>,
    symbolic: Arc<BTreeMap<FunctionId, owner_stages::summaries::Summary>>,
}

impl ForeignSummary {
    /// A callable that neither invokes a parameter nor returns a function
    /// value has a contract, for example its waiting summary, but nothing for
    /// a caller to instantiate here.
    pub(crate) fn publishes(&self) -> bool {
        self.symbolic_owner.is_some()
    }

    /// Callable graph identities reachable from the symbolic owner record.
    /// Consumers resolve these in the exporting unit, including nested stages.
    pub(crate) fn symbolic_targets(&self) -> impl Iterator<Item = FunctionId> + '_ {
        self.symbolic.keys().copied()
    }
}

/// Unit-wide declarations the capture resolves sites against.
struct Tables<'a> {
    /// Interface-method dispatch nodes of this unit.
    interfaces: HashSet<FunctionId>,
    /// Callables with a captured body.
    bodies: HashSet<FunctionId>,
    declared: &'a CallGraph,
    interaction_bounds: HashSet<Span>,
    declared_interactions: HashMap<FunctionId, BTreeSet<u32>>,
}

impl Tables<'_> {
    /// The bodies a virtual call can select, when every one of them is a
    /// captured body of this unit. `None` keeps the checked edges: an open
    /// dependency's dispatch or a candidate without a body stays on the
    /// conservative path. A call narrowed to one interface instantiation
    /// that passes no function value needs no candidate body: its edges
    /// carry every effect.
    fn dispatch(
        &self,
        inputs: &Inputs<'_>,
        target: Option<FunctionId>,
        call: &MethodCallExpr,
        exact: Option<&str>,
    ) -> Option<Callee> {
        let (receiver, method) = (&call.object, call.method.as_str());
        if let Some(unanswered) = inputs.partial
            && !call.args.iter().all(|a| data(inputs, &a.expr))
            && self.leaves_region(inputs, target, receiver, method)
        {
            unanswered.set(true);
        }
        let mut edges_suffice = false;
        let (candidates, superseded) = match target {
            Some(t) if inputs.generic_unions.contains(&t) => {
                self.declared.get(&t).filter(|s| !s.has_unknown)?;
                let receiver = inputs.types.get(&receiver.id())?;
                edges_suffice = call.args.iter().all(|a| data(inputs, &a.expr));
                ((inputs.instance)(t, receiver)?, vec![t])
            }
            Some(t) if self.interfaces.contains(&t) => {
                let sites = self.declared.get(&t).filter(|s| !s.has_unknown)?;
                (sites.targets.iter().copied().collect::<Vec<_>>(), vec![t])
            }
            Some(_) => return None,
            None => {
                let class = match inputs.types.get(&receiver.id())? {
                    Type::Named(class) | Type::Generic(class, _) => class,
                    _ => return None,
                };
                let candidates = inputs.hierarchy.dispatch_targets(class, method);
                (candidates.clone(), candidates)
            }
        };
        if candidates.is_empty()
            || !edges_suffice && !candidates.iter().all(|t| self.bodies.contains(t))
        {
            return None;
        }
        // An immutable local initialized by `new C` selects C's body.
        let exact = exact
            .and_then(|class| inputs.hierarchy.declaring_class(class, method))
            .map(|class| FunctionId::method(TypeId::from_source_name(class), method))
            .filter(|f| candidates.contains(f));
        Some(Callee::Dispatch {
            targets: exact.map_or(candidates, |f| vec![f]),
            superseded,
        })
    }

    /// A virtual call that can select a body outside the captured ones.
    fn leaves_region(
        &self,
        inputs: &Inputs<'_>,
        target: Option<FunctionId>,
        receiver: &Expr,
        method: &str,
    ) -> bool {
        let captured = |t: &FunctionId| self.bodies.contains(t);
        match (target, inputs.types.get(&receiver.id())) {
            // Only a dispatch node has declared targets without a body.
            (Some(t), _) => {
                !captured(&t)
                    && self
                        .declared
                        .get(&t)
                        .is_some_and(|sites| !sites.targets.iter().all(captured))
            }
            (None, Some(Type::Named(class) | Type::Generic(class, _))) => !inputs
                .hierarchy
                .dispatch_targets(class, method)
                .iter()
                .all(captured),
            (None, _) => false,
        }
    }
}

fn arguments(e: &Expr) -> Option<&[CallArg]> {
    match &e.kind {
        ExprKind::Call { data: c } => Some(&c.args),
        ExprKind::MethodCall { data: c } => Some(&c.args),
        ExprKind::StaticCall { data: c } => Some(&c.args),
        ExprKind::New { data: c } => Some(&c.args),
        _ => None,
    }
}

/// The operand an argument passes: its tracked value, or nothing callable
/// when its checked type is not a function type.
fn argument(inputs: &Inputs<'_>, values: &HashMap<ExprId, Operand>, e: &Expr) -> Operand {
    if data(inputs, e) {
        return Operand::Data;
    }
    values.get(&e.id()).cloned().unwrap_or(Operand::Unknown)
}

/// The checked type of `e` holds nothing a callee can invoke.
fn data(inputs: &Inputs<'_>, e: &Expr) -> bool {
    !matches!(
        inputs.types.get(&e.id()),
        Some(Type::Fn(..) | Type::Closure(..) | Type::Reference(..)) | None
    )
}

fn quantifier(e: &Expr) -> bool {
    matches!(&e.kind, ExprKind::Call { data: c }
        if matches!(c.callee.as_str(), "forall" | "exists")
            && c.args.len() == 3
            && matches!(c.args[2].expr.kind, ExprKind::Lambda { .. }))
}

struct Frame<'p> {
    body: Body,
    values: HashMap<ExprId, Operand>,
    /// Copy-chain length of variable reads.
    /// Exact class of `new C` expressions and of reads of immutable locals
    /// they initialize.
    classes: HashMap<ExprId, &'p str>,
}

/// Writes and uses of local names anywhere in one root.
struct Writes<'p> {
    /// A write anywhere in the root invalidates that spelling, including
    /// loop backedges and writes nested in closures.
    written: HashSet<&'p str>,
    /// A local holding a fresh aggregate stays exact only while every use
    /// reads a field or element and nothing writes into it.
    uses: HashMap<&'p str, usize>,
    reads: HashMap<&'p str, usize>,
    stored: HashSet<&'p str>,
}

impl Writes<'_> {
    fn sealed(&self, name: &str) -> bool {
        !self.written.contains(name)
            && !self.stored.contains(name)
            && self.uses.get(name) == self.reads.get(name)
    }
}

fn root_writes(root: AstEvent<'_>) -> Writes<'_> {
    let mut written: HashSet<&str> = HashSet::new();
    let mut uses: HashMap<&str, usize> = HashMap::new();
    let mut reads: HashMap<&str, usize> = HashMap::new();
    let mut stored: HashSet<&str> = HashSet::new();
    for event in AstWalk::new(root) {
        match event {
            AstEvent::Stmt(Stmt::Assign(s)) => {
                written.insert(s.name.as_str());
            }
            AstEvent::Stmt(Stmt::FieldAssign(FieldAssignStmt { object: target, .. }))
            | AstEvent::Stmt(Stmt::IndexAssign(IndexAssignStmt { array: target, .. })) => {
                if let Some((name, _)) = reference_root(target) {
                    stored.insert(name);
                }
            }
            AstEvent::ExitExpr(e) => match &e.kind {
                ExprKind::Var { name } => *uses.entry(name).or_default() += 1,
                ExprKind::FieldAccess { object: target, .. }
                | ExprKind::Index { array: target, .. } => {
                    if let ExprKind::Var { name } = &target.kind {
                        *reads.entry(name).or_default() += 1;
                    }
                }
                _ => {}
            },
            AstEvent::CallArguments(e) => {
                for arg in arguments(e).unwrap_or_default() {
                    reference_write(arg, &mut written, &mut stored);
                }
            }
            AstEvent::SuperArguments(s) => {
                for arg in &s.args {
                    reference_write(arg, &mut written, &mut stored);
                }
            }
            _ => {}
        }
    }
    Writes {
        written,
        uses,
        reads,
        stored,
    }
}

/// A `&mut` argument writes its place: a local itself, or an element or
/// field reached from a local, which writes into that local's aggregate.
fn reference_write<'p>(
    arg: &'p CallArg,
    written: &mut HashSet<&'p str>,
    stored: &mut HashSet<&'p str>,
) {
    if let Some((name, projected)) = reference_place(arg) {
        if projected {
            stored.insert(name);
        } else {
            written.insert(name);
        }
    }
}

fn reference_place(arg: &CallArg) -> Option<(&str, bool)> {
    if !matches!(arg.mode, CallArgMode::Reference { .. }) {
        return None;
    }
    reference_root(&arg.expr)
}

fn reference_root(mut place: &Expr) -> Option<(&str, bool)> {
    let mut projected = false;
    loop {
        match &place.kind {
            ExprKind::Var { name } => return Some((name, projected)),
            ExprKind::FieldAccess { object: inner, .. } | ExprKind::Index { array: inner, .. } => {
                place = inner;
                projected = true;
            }
            _ => return None,
        }
    }
}

/// One source-order mutation inventory for a named body and all its lambdas.
/// Event ordinals keep each lambda subtree contiguous without sorting source
/// spans. Each query uses a binary search rather than walking that subtree.
pub(super) struct ScalarWrites<'a> {
    locations: HashMap<&'a str, Vec<usize>>,
    ranges: HashMap<Span, (usize, usize)>,
    uses: HashMap<&'a str, Vec<usize>>,
    reads: HashMap<&'a str, Vec<usize>>,
}

impl<'a> ScalarWrites<'a> {
    pub(super) fn new(body: &'a Block) -> Self {
        let mut locations: HashMap<&str, Vec<usize>> = HashMap::new();
        let mut ranges = HashMap::new();
        let mut starts = HashMap::new();
        let mut uses: HashMap<&str, Vec<usize>> = HashMap::new();
        let mut reads: HashMap<&str, Vec<usize>> = HashMap::new();
        let mut count = 0;
        for (position, event) in AstWalk::new(AstEvent::Block(body)).enumerate() {
            count = position + 1;
            let mut record = |name| locations.entry(name).or_default().push(position);
            match event {
                AstEvent::Expr(expression)
                    if matches!(expression.kind, ExprKind::Lambda { .. }) =>
                {
                    starts.insert(expression.span(), position);
                }
                AstEvent::ExitExpr(expression)
                    if matches!(expression.kind, ExprKind::Lambda { .. }) =>
                {
                    if let Some(start) = starts.remove(&expression.span()) {
                        ranges.insert(expression.span(), (start, position + 1));
                    }
                }
                AstEvent::Stmt(Stmt::Assign(statement)) => record(statement.name.as_str()),
                AstEvent::Stmt(Stmt::FieldAssign(FieldAssignStmt { object: target, .. }))
                | AstEvent::Stmt(Stmt::IndexAssign(IndexAssignStmt { array: target, .. })) => {
                    if let Some((name, _)) = reference_root(target) {
                        record(name);
                    }
                }
                AstEvent::ExitExpr(expression) => match &expression.kind {
                    ExprKind::Var { name } => uses.entry(name).or_default().push(position),
                    ExprKind::FieldAccess { object: target, .. }
                    | ExprKind::Index { array: target, .. } => {
                        if let ExprKind::Var { name } = &target.kind {
                            reads.entry(name).or_default().push(position);
                        }
                    }
                    _ => {}
                },
                AstEvent::CallArguments(expression) => {
                    for argument in arguments(expression).unwrap_or_default() {
                        if let Some((name, _)) = reference_place(argument) {
                            record(name);
                        }
                    }
                }
                AstEvent::SuperArguments(statement) => {
                    for argument in &statement.args {
                        if let Some((name, _)) = reference_place(argument) {
                            record(name);
                        }
                    }
                }
                _ => {}
            }
        }
        ranges.insert(body.span, (0, count));
        Self {
            locations,
            ranges,
            uses,
            reads,
        }
    }

    pub(super) fn invalidates(&self, root: Span, name: &str) -> bool {
        let Some(&(start, end)) = self.ranges.get(&root) else {
            return true;
        };
        let Some(positions) = self.locations.get(name) else {
            return false;
        };
        let first = positions.partition_point(|&position| position < start);
        positions.get(first).is_some_and(|&position| position < end)
    }

    pub(super) fn sealed(&self, root: Span, name: &str) -> bool {
        let Some(&(start, end)) = self.ranges.get(&root) else {
            return false;
        };
        let count = |positions: Option<&Vec<usize>>| {
            positions.map_or(0, |positions| {
                positions.partition_point(|&position| position < end)
                    - positions.partition_point(|&position| position < start)
            })
        };
        !self.invalidates(root, name) && count(self.uses.get(name)) == count(self.reads.get(name))
    }
}

/// The value an expression other than a lambda produces, from the values
/// of its already visited children.
fn expr_value<'p>(
    inputs: &Inputs<'_>,
    tables: &Tables<'_>,
    names: &HashMap<&'p str, Vec<Binding<'p>>>,
    frame: &mut Frame<'p>,
    e: &'p Expr,
) -> Operand {
    match &e.kind {
        ExprKind::Var { name } => names
            .get(name.as_str())
            .and_then(|stack| stack.last())
            .map(|(op, class)| {
                if let Some(class) = class {
                    frame.classes.insert(e.id(), class);
                }
                op.clone()
            })
            .or_else(|| {
                inputs
                    .origins
                    .get(&(Some(frame.body.id), e.span()))
                    .copied()
                    .flatten()
                    .map(Operand::Known)
            })
            .unwrap_or(Operand::Unknown),
        ExprKind::Ternary { data: t } => {
            let frame = &*frame;
            let get = |x: &Expr| {
                frame
                    .values
                    .get(&x.id())
                    .cloned()
                    .unwrap_or(Operand::Unknown)
            };
            Operand::Union(Arc::new(vec![get(&t.then_expr), get(&t.else_expr)]))
        }
        ExprKind::Match { data: m } => {
            let frame = &*frame;
            let mut arms = Vec::new();
            let mut unknown = false;
            for arm in &m.arms {
                match &arm.body {
                    MatchBody::Expr(value) => arms.push(
                        frame
                            .values
                            .get(&value.id())
                            .cloned()
                            .unwrap_or(Operand::Unknown),
                    ),
                    MatchBody::Block(_) => unknown = true,
                }
            }
            if unknown {
                Operand::Unknown
            } else {
                Operand::Union(Arc::new(arms))
            }
        }
        ExprKind::ArrayLiteral { elements } => {
            let frame = &*frame;
            Operand::Elements(Arc::new(
                elements
                    .iter()
                    .map(|x| {
                        frame
                            .values
                            .get(&x.id())
                            .cloned()
                            .unwrap_or(Operand::Unknown)
                    })
                    .collect(),
            ))
        }
        ExprKind::FieldAccess { object, field } => match frame.values.get(&object.id()) {
            Some(Operand::Fields(fields)) => fields
                .iter()
                .find(|(name, _)| name == field)
                .map_or(Operand::Unknown, |(_, op)| op.clone()),
            _ => Operand::Unknown,
        },
        ExprKind::Index { array, index } => match frame.values.get(&array.id()) {
            Some(Operand::Elements(elements)) => match &index.kind {
                ExprKind::Integer { value } => usize::try_from(*value)
                    .ok()
                    .and_then(|i| elements.get(i))
                    .cloned()
                    .unwrap_or(Operand::Unknown),
                _ => Operand::Union(Arc::clone(elements)),
            },
            _ => Operand::Unknown,
        },
        _ if quantifier(e) => Operand::Unknown,
        _ => match arguments(e) {
            Some(args) => call_value(inputs, tables, names, frame, e, args),
            None => inputs
                .origins
                .get(&(Some(frame.body.id), e.span()))
                .copied()
                .flatten()
                .map_or(Operand::Unknown, Operand::Known),
        },
    }
}

/// One call site: its callee, its arguments and the value it produces.
fn call_value<'p>(
    inputs: &Inputs<'_>,
    tables: &Tables<'_>,
    names: &HashMap<&'p str, Vec<Binding<'p>>>,
    frame: &mut Frame<'p>,
    e: &'p Expr,
    args: &'p [CallArg],
) -> Operand {
    let callee = if let ExprKind::Call { data: c } = &e.kind
        && let Some(op) = names
            .get(c.callee.as_str())
            .and_then(|stack| stack.last())
            .map(|(op, ..)| op)
    {
        Callee::Value(op.clone())
    } else {
        let target = inputs
            .calls
            .get(&e.id())
            .copied()
            .flatten()
            .map(inputs.local_target);
        let dispatch = match &e.kind {
            ExprKind::MethodCall { data: c } => tables.dispatch(
                inputs,
                target,
                c,
                frame.classes.get(&c.object.id()).copied(),
            ),
            _ => None,
        };
        match (dispatch, target) {
            (Some(dispatch), _) => dispatch,
            (None, Some(target)) => Callee::Target(target),
            (None, None) => Callee::Opaque {
                method: match &e.kind {
                    ExprKind::MethodCall { data: c } => Some(c.method.to_string()),
                    _ => None,
                },
            },
        }
    };
    let index = frame.body.sites.len();
    frame.body.sites.push(Site {
        interaction_bound: tables.interaction_bounds.contains(&e.span()),
        projection_virtual: tables
            .declared
            .get(&frame.body.id)
            .and_then(|sites| sites.projection.as_ref())
            .is_some_and(|p| p.virtual_expressions.contains(&e.id())),
        span: e.span(),
        callee,
        args: args
            .iter()
            .map(|a| argument(inputs, &frame.values, &a.expr))
            .collect(),
        arg_spans: args.iter().map(|a| a.span).collect(),
        spawned: e.spawn_keyword().is_some(),
    });
    if let ExprKind::New { data: n } = &e.kind {
        frame.classes.insert(e.id(), n.class_name.as_str());
    }
    match &e.kind {
        ExprKind::New { .. } => {
            match inputs.memberwise.get(&e.span()) {
                Some(fields) if fields.len() == args.len() => {
                    Operand::Fields(Arc::new(
                        fields
                            .iter()
                            .zip(args)
                            // Memberwise initialization stores the value itself.
                            // Ordinary call arguments erase non-callable data, but
                            // doing so here loses nested aggregate field values.
                            .map(|(field, arg)| {
                                (
                                    field.clone(),
                                    frame.values.get(&arg.expr.id()).cloned().unwrap_or_else(
                                        || argument(inputs, &frame.values, &arg.expr),
                                    ),
                                )
                            })
                            .collect(),
                    ))
                }
                _ => Operand::Ret(frame.body.id, index),
            }
        }
        _ => Operand::Ret(frame.body.id, index),
    }
}

/// Source-linear capture of one root and its nested lambdas.
fn capture_root<'p>(
    inputs: &Inputs<'_>,
    tables: &Tables<'_>,
    id: FunctionId,
    params: &'p [Param],
    root: AstEvent<'p>,
    out: &mut Vec<Body>,
) {
    let writes = root_writes(root);
    // Bind directly to the already resolved operand. Immutable aliases do not
    // form recursive links; composite operands share their immutable payload.
    let mut names: HashMap<&str, Vec<Binding<'p>>> = HashMap::new();
    let mut scopes: Vec<Vec<&str>> = vec![Vec::new()];
    let mut frames = vec![Frame {
        body: Body {
            declared_interactions: tables.declared_interactions.get(&id).cloned(),
            id,
            scope: vec![id],
            sites: Vec::new(),
            returns: Vec::new(),
        },
        values: HashMap::new(),
        classes: HashMap::new(),
    }];
    for (j, p) in (0u32..).zip(params) {
        let op = if writes.written.contains(p.name.as_str())
            || matches!(p.mode, ParamMode::Reference { .. })
        {
            Operand::Unknown
        } else {
            Operand::Hole((id, j))
        };
        names.entry(p.name.as_str()).or_default().push((op, None));
        scopes.last_mut().expect("root scope").push(p.name.as_str());
    }
    let mut pending: HashMap<usize, ExprId> = HashMap::new();
    let mut walk = AstWalk::new(root);
    while let Some(event) = walk.next() {
        match event {
            AstEvent::EnterScope => scopes.push(Vec::new()),
            AstEvent::ExitScope => {
                for name in scopes.pop().expect("balanced scope") {
                    names.get_mut(name).expect("bound name").pop();
                }
            }
            AstEvent::Stmt(Stmt::Let(s)) => {
                pending.insert(s.name.as_ptr() as usize, s.init.id());
            }
            AstEvent::Bind(name) => {
                let frame = frames.last().expect("frame");
                let init = pending.remove(&(name.as_ptr() as usize));
                let op = init
                    .and_then(|init| frame.values.get(&init).cloned())
                    .filter(|op| match op {
                        Operand::Fields(_) | Operand::Elements(_) => writes.sealed(name),
                        _ => !writes.written.contains(name),
                    })
                    .unwrap_or(Operand::Unknown);
                let class = init
                    .and_then(|init| frame.classes.get(&init).copied())
                    .filter(|_| !writes.written.contains(name));
                names.entry(name).or_default().push((op, class));
                scopes.last_mut().expect("entered scope").push(name);
            }
            AstEvent::Lambda(l) => {
                walk.skip_children();
                // A lambda without a callable identity has no graph node; its
                // calls belong to the enclosing body in the call graph and stay
                // uncovered here, which keeps them on the conservative path.
                let Some(Some(lambda)) = inputs
                    .origins
                    .get(&(Some(frames.last().expect("frame").body.id), l.span))
                    .copied()
                else {
                    continue;
                };
                let mut scope = vec![lambda];
                scope.extend(frames.last().expect("frame").body.scope.iter().copied());
                frames.push(Frame {
                    body: Body {
                        declared_interactions: None,
                        id: lambda,
                        scope,
                        sites: Vec::new(),
                        returns: Vec::new(),
                    },
                    values: HashMap::new(),
                    classes: HashMap::new(),
                });
                scopes.push(Vec::new());
                for (j, p) in (0u32..).zip(&l.kind.params) {
                    let op = if writes.written.contains(p.name.as_str()) {
                        Operand::Unknown
                    } else {
                        Operand::Hole((lambda, j))
                    };
                    names.entry(p.name.as_str()).or_default().push((op, None));
                    scopes
                        .last_mut()
                        .expect("lambda scope")
                        .push(p.name.as_str());
                }
                match &l.kind.body {
                    LambdaBody::Block(b) => walk.push(AstEvent::Block(b)),
                    LambdaBody::Expr(e) => walk.push(AstEvent::Expr(e)),
                }
            }
            AstEvent::ExitExpr(e) => {
                let value = match &e.kind {
                    ExprKind::Lambda { data: l } => {
                        match frames.len().checked_sub(2).and_then(|parent| {
                            inputs
                                .origins
                                .get(&(Some(frames[parent].body.id), e.span()))
                                .copied()
                                .flatten()
                        }) {
                            Some(lambda)
                                if frames.len() > 1
                                    && frames.last().expect("frame").body.id == lambda =>
                            {
                                let mut frame = frames.pop().expect("lambda frame");
                                if let LambdaBody::Expr(body) = &l.body {
                                    let ret = frame
                                        .values
                                        .get(&body.id())
                                        .cloned()
                                        .unwrap_or(Operand::Unknown);
                                    frame.body.returns.push(ret);
                                }
                                for name in scopes.pop().expect("lambda scope") {
                                    names.get_mut(name).expect("bound name").pop();
                                }
                                // Values of the finished frame are not visible
                                // to the enclosing body; only its identity is.
                                out.push(frame.body);
                                Operand::Known(lambda)
                            }
                            _ => Operand::Unknown,
                        }
                    }
                    _ => expr_value(inputs, tables, &names, frames.last_mut().expect("frame"), e),
                };
                frames
                    .last_mut()
                    .expect("frame")
                    .values
                    .insert(e.id(), value);
            }
            AstEvent::ExitStmt(Stmt::Return(s)) => {
                let frame = frames.last_mut().expect("frame");
                if let Some(value) = &s.value {
                    let ret = frame
                        .values
                        .get(&value.id())
                        .cloned()
                        .unwrap_or(Operand::Unknown);
                    frame.body.returns.push(ret);
                }
            }
            AstEvent::ExitStmt(Stmt::SuperInit(s)) => {
                if let Some(&target) = inputs.super_calls.get(&s.span) {
                    let frame = frames.last_mut().expect("frame");
                    let args = s
                        .args
                        .iter()
                        .map(|a| argument(inputs, &frame.values, &a.expr))
                        .collect();
                    frame.body.sites.push(Site {
                        interaction_bound: false,
                        projection_virtual: false,
                        span: s.span,
                        callee: Callee::Target((inputs.local_target)(target)),
                        args,
                        arg_spans: s.args.iter().map(|a| a.span).collect(),
                        spawned: false,
                    });
                }
            }
            _ => {}
        }
    }
    debug_assert_eq!(frames.len(), 1, "lambda frames close at their exit");
    out.extend(frames.pop().map(|f| f.body));
}

/// Capture every body of the unit.
fn declared_interactions(program: &Program) -> HashMap<FunctionId, BTreeSet<u32>> {
    if !program.interaction_syntax {
        return HashMap::new();
    }
    let mut declarations = HashMap::new();
    let mut add = |id, contracts: &[crate::parser::ast::EffectContract], params: &[Param]| {
        if let Some(clause) = contracts
            .iter()
            .find(|c| c.kind == crate::parser::ast::EffectContractKind::Uses)
            .and_then(|c| c.interaction.as_ref())
        {
            let parameters = clause
                .resolved
                .as_ref()
                .map(|r| r.parameters.clone())
                .unwrap_or_else(|| {
                    let names: HashSet<_> =
                        clause.callbacks.iter().map(|n| n.name.as_str()).collect();
                    params
                        .iter()
                        .enumerate()
                        .filter_map(|(i, p)| names.contains(p.name.as_str()).then_some(i as u32))
                        .collect()
                });
            declarations.insert(id, parameters);
        }
    };
    for item in &program.items {
        match item {
            Item::Function(f) => add(
                FunctionId::free_from_source_name(&f.name),
                &f.effect_contracts,
                &f.params,
            ),
            Item::Class(c) => {
                for m in &c.methods {
                    add(
                        FunctionId::method(TypeId::local(&c.name), &m.name),
                        &m.effect_contracts,
                        &m.params,
                    );
                }
            }
            Item::Interface(i) => {
                for m in &i.methods {
                    add(
                        FunctionId::method(TypeId::local(&i.name), &m.name),
                        &m.effect_contracts,
                        &m.params,
                    );
                    if m.default_body.is_some() {
                        add(
                            super::type_checker::interface_default_effect_id(&i.name, &m.name),
                            &m.effect_contracts,
                            &m.params,
                        );
                    }
                }
            }
            _ => {}
        }
    }
    declarations
}

fn capture(
    inputs: &Inputs<'_>,
    declared: &CallGraph,
    indirect_calls: &[IndirectCall],
) -> Vec<Body> {
    let mut out = Vec::new();
    let mut tables = Tables {
        interfaces: HashSet::new(),
        bodies: HashSet::new(),
        declared,
        interaction_bounds: indirect_calls
            .iter()
            .filter(|c| c.interaction.is_some())
            .map(|c| c.span)
            .collect(),
        declared_interactions: declared_interactions(inputs.program),
    };
    for item in &inputs.program.items {
        match item {
            Item::Function(f) if f.rust_bridge.is_none() => {
                tables
                    .bodies
                    .insert(FunctionId::free_from_source_name(&f.name));
            }
            Item::Interface(i) if i.type_params.is_empty() => {
                for m in &i.methods {
                    tables
                        .interfaces
                        .insert(FunctionId::method(TypeId::local(&i.name), &m.name));
                    if m.default_body.is_some() {
                        tables
                            .bodies
                            .insert(super::type_checker::interface_default_effect_id(
                                &i.name, &m.name,
                            ));
                    }
                }
            }
            Item::Class(c) => {
                let owner = TypeId::local(&c.name);
                tables
                    .bodies
                    .extend(c.methods.iter().map(|m| FunctionId::method(owner, &m.name)));
                if !c.constructors.is_empty() {
                    tables.bodies.insert(FunctionId::method(owner, "init"));
                }
            }
            _ => {}
        }
    }
    for item in &inputs.program.items {
        match item {
            Item::Function(f) if f.rust_bridge.is_none() => capture_root(
                inputs,
                &tables,
                FunctionId::free_from_source_name(&f.name),
                &f.params,
                AstEvent::Block(&f.body),
                &mut out,
            ),
            Item::Interface(i) if i.type_params.is_empty() => {
                for m in &i.methods {
                    if let Some(body) = &m.default_body {
                        capture_root(
                            inputs,
                            &tables,
                            super::type_checker::interface_default_effect_id(&i.name, &m.name),
                            &m.params,
                            AstEvent::Block(body),
                            &mut out,
                        );
                    }
                }
            }
            Item::Class(c) => {
                for m in &c.methods {
                    capture_root(
                        inputs,
                        &tables,
                        FunctionId::method(TypeId::local(&c.name), &m.name),
                        &m.params,
                        AstEvent::Block(&m.body),
                        &mut out,
                    );
                }
                for m in &c.constructors {
                    capture_root(
                        inputs,
                        &tables,
                        FunctionId::method(TypeId::local(&c.name), "init"),
                        &m.params,
                        AstEvent::Block(&m.body),
                        &mut out,
                    );
                }
            }
            _ => {}
        }
    }
    out
}

type Env = Arc<im::OrdMap<Hole, Values>>;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Atom {
    /// A callable value with bindings for the captured parameters it needs.
    Fn(FunctionId, Env),
    Stage(owner_stages::values::Value),
    Closed(owner_stages::Expr),
    /// A parameter of the evaluating body or of a lexically enclosing one.
    Hole(Hole),
    /// A parameter no caller instantiates here: its closed-world bucket.
    Close(Hole),
}

/// Identity used for lookup never includes a captured environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum AtomKey {
    Fn(FunctionId),
    Stage(owner_stages::values::Root),
    Closed,
    Hole(Hole),
    Close(Hole),
}

impl Atom {
    fn key(&self) -> AtomKey {
        match self {
            Self::Fn(id, _) => AtomKey::Fn(*id),
            Self::Stage(value) => AtomKey::Stage(value.root()),
            Self::Closed(_) => AtomKey::Closed,
            Self::Hole(h) => AtomKey::Hole(*h),
            Self::Close(h) => AtomKey::Close(*h),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Values {
    atoms: im::OrdMap<AtomKey, (Atom, Cert)>,
    unknown: bool,
}

impl Values {
    fn unknown() -> Self {
        Self {
            atoms: im::OrdMap::new(),
            unknown: true,
        }
    }
    fn single(atom: Atom, cert: Cert) -> Self {
        Self {
            atoms: std::iter::once((atom.key(), (atom, cert))).collect(),
            unknown: false,
        }
    }
    fn add(&mut self, atom: Atom, cert: Cert) -> bool {
        #[cfg(test)]
        VALUE_JOINS.with(|count| count.set(count.get() + 1));
        let key = atom.key();
        if let Some((old, old_cert)) = self.atoms.get_mut(&key) {
            let mut changed = cert > *old_cert;
            *old_cert = (*old_cert).max(cert);
            if let (Atom::Closed(value), Atom::Closed(incoming)) = (&mut *old, &atom) {
                changed |= value.join(incoming);
            }
            if let (Atom::Stage(value), Atom::Stage(incoming)) = (&mut *old, &atom) {
                changed |= value.join(incoming);
            }
            if let (Atom::Fn(_, env), Atom::Fn(_, incoming)) = (old, atom) {
                if Arc::ptr_eq(env, &incoming) {
                    return changed;
                }
                let joined = Arc::make_mut(env);
                for (&hole, value) in incoming.iter() {
                    changed |= joined.entry(hole).or_default().join(value, Cert::Proven);
                }
            }
            return changed;
        }
        self.atoms.insert(key, (atom, cert));
        true
    }
    fn join(&mut self, other: &Self, cap: Cert) -> bool {
        let mut changed = other.unknown && !self.unknown;
        self.unknown |= other.unknown;
        for (atom, cert) in other.atoms.values() {
            let cert = *cert;
            changed |= self.add(atom.clone(), cert.min(cap));
        }
        changed
    }
    fn cap(&mut self, cap: Cert) {
        if cap == Cert::Bound {
            self.atoms = self
                .atoms
                .iter()
                .map(|(key, (atom, _))| (*key, (atom.clone(), cap)))
                .collect();
        }
    }
    /// Shared immutable environments form a DAG. Visit each node once in
    /// child-before-parent order, independently of the number of paths to it.
    fn postorder(&self) -> Vec<&Self> {
        let mut seen = HashSet::new();
        let mut order = Vec::new();
        let mut stack = vec![(self, false)];
        while let Some((value, exiting)) = stack.pop() {
            if exiting {
                order.push(value);
            } else if seen.insert(std::ptr::from_ref(value)) {
                #[cfg(test)]
                VALUE_VISITS.with(|count| count.set(count.get() + 1));
                stack.push((value, true));
                for (atom, _) in value.atoms.values() {
                    if let Atom::Fn(_, env) = atom {
                        stack.extend(env.values().map(|child| (child, false)));
                    }
                }
            }
        }
        order
    }

    /// Parameters of callables other than `own` this value refers to.
    fn free_holes(&self, own: FunctionId, out: &mut BTreeSet<Hole>) {
        for value in self.postorder() {
            for (atom, _) in value.atoms.values() {
                if let Atom::Stage(stage) = atom {
                    stage.visit_expressions(|expr| {
                        for &hole in expr.holes.keys() {
                            if let owner_stages::Hole::External(owner, argument) = hole
                                && owner != own
                            {
                                out.insert((owner, argument));
                            }
                        }
                    });
                }
                if let Atom::Closed(expr) = atom {
                    for &hole in expr.holes.keys() {
                        if let owner_stages::Hole::External(owner, argument) = hole
                            && owner != own
                        {
                            out.insert((owner, argument));
                        }
                    }
                }
                if let Atom::Hole(h) = atom
                    && h.0 != own
                {
                    out.insert(*h);
                }
            }
        }
    }
    #[cfg(test)]
    fn depth(&self) -> usize {
        let mut depths = HashMap::new();
        for value in self.postorder() {
            let depth = value
                .atoms
                .values()
                .map(|(atom, _)| match atom {
                    Atom::Fn(_, env) => {
                        1 + env
                            .values()
                            .map(|child| depths[&std::ptr::from_ref(child)])
                            .max()
                            .unwrap_or(0)
                    }
                    _ => 1,
                })
                .max()
                .unwrap_or(0);
            depths.insert(std::ptr::from_ref(value), depth);
        }
        depths[&std::ptr::from_ref(self)]
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static EDIT_BODY_VISITS: std::cell::RefCell<BTreeMap<String, usize>> = const { std::cell::RefCell::new(BTreeMap::new()) };
    pub(crate) static EDIT_NODE_RESETS: std::cell::RefCell<BTreeMap<String, usize>> = const { std::cell::RefCell::new(BTreeMap::new()) };
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Summary {
    /// Shared results read by closures capturing a local call result.
    site_rets: Vec<Values>,
    calls: BTreeMap<Hole, Cert>,
    call_masks: BTreeMap<Hole, u16>,
    rets: Values,
    /// Parameters of enclosing callables this body invokes or returns
    /// inside a value: what a closure of it must capture.
    free: BTreeSet<Hole>,
}

impl Summary {
    fn public_call(
        &self,
        body: &Body,
        coordinate: impl Fn(Hole) -> owner_stages::Hole,
    ) -> owner_stages::Expr {
        let mut call = owner_stages::Expr::default();
        call.calls.insert(
            body.id,
            Judged {
                proven: Judged::BITS,
                ..Default::default()
            },
        );
        for (&hole, &cert) in &self.calls {
            let mut bits = self.call_masks.get(&hole).copied().unwrap_or(Judged::BITS);
            if body.declared_interactions.is_some() {
                bits &= HAZARD_MASK;
            }
            if bits != 0 {
                let mut mask = Judged::default();
                mask.insert(
                    bits,
                    if cert == Cert::Proven {
                        Certainty::Proven
                    } else {
                        Certainty::Bound
                    },
                );
                call.holes.insert(coordinate(hole), mask);
            }
        }
        if let Some(parameters) = &body.declared_interactions {
            for &index in parameters {
                call.holes
                    .entry(coordinate((body.id, index)))
                    .or_default()
                    .insert(INTERACTION_MASK, Certainty::Proven);
            }
        }
        call
    }

    fn join(&mut self, other: &Self) -> bool {
        let mut changed = false;
        self.site_rets.resize_with(
            self.site_rets.len().max(other.site_rets.len()),
            Values::default,
        );
        for (value, incoming) in self.site_rets.iter_mut().zip(&other.site_rets) {
            changed |= value.join(incoming, Cert::Proven);
        }
        for (&hole, &cert) in &other.calls {
            if !self.call_masks.is_empty() || !other.call_masks.is_empty() {
                changed |= join_mask(
                    &mut self.call_masks,
                    hole,
                    self.calls.contains_key(&hole),
                    other.call_masks.get(&hole).copied(),
                );
            }
            match self.calls.get_mut(&hole) {
                Some(old) if *old >= cert => {}
                Some(old) => {
                    *old = cert;
                    changed = true;
                }
                None => {
                    self.calls.insert(hole, cert);
                    changed = true;
                }
            }
        }
        for &h in &other.free {
            changed |= self.free.insert(h);
        }
        self.rets.join(&other.rets, Cert::Proven) | changed
    }
}

#[derive(Clone, Copy, Debug)]
struct Edge {
    mask: Option<u16>,
    /// Direct occurrences retain their own spawn mask independently of virtual calls.
    direct: Option<bool>,
    /// The actual helper whose callback parameter produced this edge.
    via: Option<FunctionId>,
    cert: Cert,
    span: Span,
    /// Every occurrence starts the callee as a separate task.
    spawned: bool,
}

#[derive(Clone, Default)]
struct Effects {
    active_mask: Option<u16>,
    hole_masks: BTreeMap<Hole, u16>,
    projection_virtual: bool,
    callback_via: Option<FunctionId>,
    locations: BTreeMap<Hole, Span>,
    unknown: Option<Span>,
    unknown_mask: Option<u16>,
    edges: BTreeMap<FunctionId, Edge>,
    closes: BTreeSet<Hole>,
    close_masks: BTreeMap<Hole, u16>,
    holes: BTreeMap<Hole, Cert>,
}

impl Effects {
    fn edge(
        &mut self,
        target: FunctionId,
        cert: Cert,
        span: Span,
        spawned: bool,
        virtual_call: bool,
    ) {
        self.insert_edge(
            target,
            Edge {
                mask: self.active_mask,
                direct: (!virtual_call).then_some(spawned),
                cert,
                span,
                spawned,
                via: self.callback_via,
            },
        );
    }
    fn insert_edge(&mut self, target: FunctionId, incoming: Edge) {
        self.edges
            .entry(target)
            .and_modify(|edge| {
                let mask = union_mask(edge.mask, incoming.mask);
                let spawned = edge.spawned && incoming.spawned;
                let direct = match (edge.direct, incoming.direct) {
                    (Some(a), Some(b)) => Some(a && b),
                    (a, b) => a.or(b),
                };
                if incoming.cert > edge.cert
                    || (incoming.cert == edge.cert && incoming.span < edge.span)
                {
                    *edge = incoming;
                } else if incoming.cert == edge.cert
                    && incoming.span == edge.span
                    && incoming.via != edge.via
                {
                    // The selected source occurrence has no unique helper.
                    edge.via = None;
                }
                edge.mask = mask;
                edge.spawned = spawned;
                edge.direct = direct;
            })
            .or_insert(incoming);
    }

    fn locate(&mut self, hole: Hole, span: Span) {
        self.locations
            .entry(hole)
            .and_modify(|old| *old = (*old).min(span))
            .or_insert(span);
    }
    fn hole(&mut self, hole: Hole, cert: Cert, span: Span) {
        self.locate(hole, span);
        join_mask(
            &mut self.hole_masks,
            hole,
            self.holes.contains_key(&hole),
            self.active_mask,
        );
        let old = self.holes.entry(hole).or_insert(cert);
        *old = (*old).max(cert);
    }
    fn close(&mut self, hole: Hole, span: Span) {
        self.locate(hole, span);
        join_mask(
            &mut self.close_masks,
            hole,
            self.closes.contains(&hole),
            self.active_mask,
        );
        self.closes.insert(hole);
    }
    fn unknown(&mut self, span: Span, mask: u16) {
        let incoming = intersect_mask(self.active_mask, mask);
        self.unknown_mask = if self.unknown.is_some() {
            union_mask(self.unknown_mask, incoming)
        } else {
            incoming
        };
        self.unknown.get_or_insert(span);
    }
    fn merge(&mut self, other: Effects) {
        if other.unknown.is_some() {
            self.unknown_mask = if self.unknown.is_some() {
                union_mask(self.unknown_mask, other.unknown_mask)
            } else {
                other.unknown_mask
            };
            self.unknown = self.unknown.or(other.unknown);
        }
        for (target, e) in other.edges {
            self.insert_edge(target, e);
        }
        for &hole in &other.closes {
            join_mask(
                &mut self.close_masks,
                hole,
                self.closes.contains(&hole),
                other.close_masks.get(&hole).copied(),
            );
        }
        self.closes.extend(other.closes);
        for (hole, span) in &other.locations {
            self.locate(*hole, *span);
        }
        let active = self.active_mask;
        for (hole, cert) in other.holes {
            self.active_mask = other.hole_masks.get(&hole).copied();
            self.hole(hole, cert, other.locations[&hole]);
        }
        self.active_mask = active;
    }
}

#[derive(Clone, Default)]
struct CaptureIndex {
    slots: BTreeMap<Hole, u32>,
    holes: BTreeMap<u32, Hole>,
    next_slot: u32,
}

impl CaptureIndex {
    fn slot(&mut self, hole: Hole) -> u32 {
        if let Some(&slot) = self.slots.get(&hole) {
            return slot;
        }
        let slot = self.next_slot;
        self.slots.insert(hole, slot);
        self.holes.insert(slot, hole);
        while self.holes.contains_key(&self.next_slot) {
            self.next_slot = self
                .next_slot
                .checked_add(1)
                .expect("capture coordinate space exhausted");
        }
        slot
    }

    fn retain(&mut self, live: &BTreeSet<Hole>) {
        self.slots.retain(|hole, _| live.contains(hole));
        self.holes.retain(|_, hole| live.contains(hole));
        self.next_slot = 0;
        while self.holes.contains_key(&self.next_slot) {
            self.next_slot += 1;
        }
    }
}

/// Exact body reads and their reverse index, shared across candidate snapshots.
#[derive(Clone, Default)]
struct BodyReads {
    dependencies: im::OrdMap<FunctionId, im::OrdSet<FunctionId>>,
    readers: im::OrdMap<FunctionId, im::OrdSet<FunctionId>>,
}
impl BodyReads {
    fn replace(&mut self, reader: FunctionId, next: im::OrdSet<FunctionId>) {
        let old = self.dependencies.get(&reader).cloned().unwrap_or_default();
        if old == next {
            return;
        }
        for dependency in old.iter().filter(|id| !next.contains(id)) {
            if let Some(readers) = self.readers.get_mut(dependency) {
                readers.remove(&reader);
                if readers.is_empty() {
                    self.readers.remove(dependency);
                }
            }
        }
        for dependency in next.iter().filter(|id| !old.contains(id)) {
            self.readers.entry(*dependency).or_default().insert(reader);
        }
        if next.is_empty() {
            self.dependencies.remove(&reader);
        } else {
            self.dependencies.insert(reader, next);
        }
    }
}

/// Evaluation inputs and solved state, never contract proofs. Semantic input
/// equality permits reuse across relocated spans. Semantic edits reset and
/// solve affected components in the shared body/stage dependency graph.
pub(crate) struct EvaluationCache {
    bodies: Vec<Body>,
    foreign: HashMap<FunctionId, Arc<ForeignSummary>>,
    indirect: HashSet<Span>,
    summaries: im::Vector<Arc<Summary>>,
    stages: owner_stages::summaries::Store,
    captures: im::OrdMap<FunctionId, Arc<CaptureIndex>>,
    reads: BodyReads,
}

#[cfg(test)]
impl EvaluationCache {
    /// Count retained payloads, including containers reachable through shared
    /// captured values. Shared operand arrays and export maps are visited
    /// once. Persistent map/vector internals are not allocator-byte counts;
    /// snapshots can share entries counted through multiple references.
    fn retained_entries(&self) -> usize {
        let expression_entries =
            |value: &owner_stages::Expr| 1 + value.holes.len() + value.calls.len();
        let mut entries = self.bodies.len()
            + self.foreign.len()
            + self.indirect.len()
            + self.summaries.len()
            + self.captures.len()
            + self.reads.dependencies.len()
            + self.reads.readers.len()
            + self
                .reads
                .dependencies
                .values()
                .map(im::OrdSet::len)
                .sum::<usize>()
            + self
                .reads
                .readers
                .values()
                .map(im::OrdSet::len)
                .sum::<usize>();
        let mut operands = Vec::new();
        for body in &self.bodies {
            entries += body.scope.len() + body.sites.len();
            operands.extend(&body.returns);
            for site in &body.sites {
                entries += site.arg_spans.len();
                operands.extend(&site.args);
                match &site.callee {
                    Callee::Value(value) => operands.push(value),
                    Callee::Dispatch {
                        targets,
                        superseded,
                    } => {
                        entries += targets.len() + superseded.len();
                    }
                    _ => {}
                }
            }
        }
        let mut unions = HashSet::new();
        let mut fields = HashSet::new();
        let mut elements = HashSet::new();
        while let Some(operand) = operands.pop() {
            entries += 1;
            match operand {
                Operand::Union(values) if unions.insert(Arc::as_ptr(values)) => {
                    operands.extend(values.iter())
                }
                Operand::Fields(values) if fields.insert(Arc::as_ptr(values)) => {
                    entries += values.len();
                    operands.extend(values.iter().map(|(_, value)| value));
                }
                Operand::Elements(values) if elements.insert(Arc::as_ptr(values)) => {
                    operands.extend(values.iter());
                }
                _ => {}
            }
        }
        let mut seen = HashSet::new();
        let mut values = Vec::new();
        for summary in &self.summaries {
            entries += summary.calls.len() + summary.free.len();
            values.push(&summary.rets);
            values.extend(&summary.site_rets);
        }
        while let Some(value) = values.pop() {
            if !seen.insert(std::ptr::from_ref(value)) {
                continue;
            }
            entries += 1 + value.atoms.len();
            for (atom, _) in value.atoms.values() {
                match atom {
                    Atom::Fn(_, environment) => {
                        entries += environment.len();
                        values.extend(environment.values());
                    }
                    Atom::Stage(value) => value.visit_expressions(|expression| {
                        entries += expression_entries(expression);
                    }),
                    Atom::Closed(value) => entries += expression_entries(value),
                    _ => {}
                }
            }
        }
        for capture in self.captures.values() {
            entries += capture.slots.len() + capture.holes.len();
        }
        let mut exports = HashSet::new();
        for foreign in self.foreign.values() {
            entries += foreign.holes.len();
            if !exports.insert(Arc::as_ptr(&foreign.symbolic)) {
                continue;
            }
            entries += foreign.symbolic.len();
            for summary in foreign.symbolic.values() {
                entries += expression_entries(&summary.call)
                    + summary.returns.parameters.len()
                    + summary.returns.values.len();
                if let Some(value) = &summary.returns.closed {
                    entries += expression_entries(value);
                }
                for value in summary.returns.values.values() {
                    value.visit_expressions(|expression| {
                        entries += expression_entries(expression);
                    });
                }
            }
        }
        entries
    }
}

struct Evaluator<'a> {
    bodies: &'a [Body],
    index: HashMap<FunctionId, usize>,
    /// Parameterized summaries of callees in other units.
    foreign: HashMap<FunctionId, Arc<ForeignSummary>>,
    /// Closures returned by those callees: closure to the returning callee
    /// and the parameter positions of that call the closure invokes.
    summaries: im::Vector<Arc<Summary>>,
    indirect: &'a HashSet<Span>,
    work: usize,
    reads: std::cell::RefCell<BodyReads>,
    stages: std::cell::RefCell<owner_stages::summaries::Store>,
    capture_indexes: std::cell::RefCell<im::OrdMap<FunctionId, Arc<CaptureIndex>>>,
}

/// Evaluation state of one body pass.
struct Pass<'b> {
    body: &'b Body,
    deps: HashSet<usize>,
}

#[derive(Default)]
struct BodyResult {
    locations: BTreeMap<Hole, Span>,
    unknown: Option<Span>,
    unknown_mask: Option<u16>,
    edges: BTreeMap<FunctionId, Edge>,
    closes: BTreeSet<Hole>,
    close_masks: BTreeMap<Hole, u16>,
    covered: Vec<Span>,
    /// Targets of single-target call sites, all instantiated with arguments.
    targets: HashSet<FunctionId>,
    /// Method names of multi-candidate dispatch sites.
    poly: HashSet<String>,
    /// Checked targets of virtual calls the evaluation resolved itself.
    resolved: HashSet<FunctionId>,
    locks: HashMap<Span, LockBody>,
}

/// A bound name's resolved value and the local function name it aliases.
type Binding<'p> = (Operand, Option<&'p str>);
/// The calls, holes and hole certainties of one lock body.
type LockBody = Effects;

/// The shared judgment graphs of one unit.
#[derive(Debug, Default)]
pub(crate) struct Judgment {
    pub(crate) parameter_interactions: HashMap<FunctionId, BTreeSet<Hole>>,
    /// Explicit callback expansion evidence; never inferred from source spans.
    pub(crate) callback_paths: HashMap<(FunctionId, FunctionId, Span), Option<FunctionId>>,
    pub(crate) proven: CallGraph,
    pub(crate) bound: CallGraph,
    pub(crate) open: CallGraph,
    /// Callables whose judgment closes their own parameters: callable to
    /// its synthetic judgment node.
    pub(crate) roots: HashMap<FunctionId, FunctionId>,
    /// Lock-held call sites judged with their actual arguments.
    pub(crate) locks: HashMap<Span, FunctionId>,
    /// Indirect call sites whose function values are all known.
    pub(crate) covered: HashSet<Span>,
    /// Callables that invoke their own parameters, with those positions.
    pub(crate) params: HashMap<FunctionId, Arc<ForeignSummary>>,
    /// Function values returned by callees of other units: value to the
    /// callee that published it, whose unit holds the value's summary.
    pub(crate) foreign_rets: HashMap<FunctionId, FunctionId>,
}

#[cfg(test)]
mod capture_index_tests {
    use super::*;

    #[test]
    fn evaluated_edges_keep_direct_masks_after_virtual_aggregation() {
        let target = FunctionId::free("target");
        for reverse in [false, true] {
            for direct_spawned in [false, true] {
                for virtual_spawned in [false, true] {
                    for cert in [Cert::Bound, Cert::Proven] {
                        let mut edges = [
                            Edge {
                                mask: None,
                                direct: Some(direct_spawned),
                                cert,
                                span: Span::new(2, 3, 1, 2),
                                spawned: direct_spawned,
                                via: None,
                            },
                            Edge {
                                mask: None,
                                direct: None,
                                cert: Cert::Proven,
                                span: Span::new(0, 1, 1, 0),
                                spawned: virtual_spawned,
                                via: None,
                            },
                        ];
                        if reverse {
                            edges.reverse();
                        }
                        let mut effects = Effects::default();
                        for edge in edges {
                            effects.insert_edge(target, edge);
                        }
                        assert_eq!(effects.edges[&target].direct, Some(direct_spawned));
                        assert_eq!(
                            effects.edges[&target].spawned,
                            direct_spawned && virtual_spawned
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn callback_path_evidence_tracks_selected_occurrences_without_guessing() {
        let caller = FunctionId::free("caller");
        let target = FunctionId::free("callback");
        let helper = FunctionId::free("apply");
        let other = FunctionId::free("other");
        for count in [1, 8, 32, 128] {
            for reverse in [false, true] {
                for alternative in [None, Some(helper), Some(other)] {
                    let mut graphs = Graphs::default();
                    let mut spans: Vec<_> =
                        (0..count).map(|i| Span::new(i, i + 1, 1, i + 1)).collect();
                    if reverse {
                        spans.reverse();
                    }
                    for span in spans {
                        graphs.callback_path(caller, target, span, Some(helper));
                        graphs.callback_path(caller, target, span, alternative);
                        assert_eq!(
                            graphs.callback_paths[&(caller, target, span)],
                            if alternative == Some(helper) {
                                Some(helper)
                            } else {
                                None
                            }
                        );
                        // A later observation cannot make ambiguous evidence unique again.
                        graphs.callback_path(caller, target, span, Some(helper));
                        assert_eq!(
                            graphs.callback_paths[&(caller, target, span)],
                            if alternative == Some(helper) {
                                Some(helper)
                            } else {
                                None
                            }
                        );
                        let mut effects = Effects::default();
                        effects.insert_edge(
                            target,
                            Edge {
                                mask: None,
                                direct: Some(false),
                                cert: Cert::Bound,
                                span,
                                spawned: false,
                                via: Some(other),
                            },
                        );
                        effects.insert_edge(
                            target,
                            Edge {
                                mask: None,
                                direct: Some(false),
                                cert: Cert::Proven,
                                span,
                                spawned: true,
                                via: Some(helper),
                            },
                        );
                        let selected = effects.edges[&target];
                        assert_eq!(selected.cert, Cert::Proven);
                        assert_eq!(selected.via, Some(helper));
                        assert!(!selected.spawned);
                    }
                    assert_eq!(graphs.callback_paths.len(), count);
                }
            }
        }
    }

    #[test]
    fn cloned_lambda_origins_preserve_owner_identity_and_linear_capture() {
        let tokens = crate::lexer::Lexer::new(
            "fn template() { let f = |x: i64| { let g = |y: i64| x + y; return g(x); }; }",
        )
        .tokenize()
        .unwrap();
        let (template, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let Item::Function(function) = &template.items[0] else {
            panic!()
        };
        let spans: Vec<_> = AstWalk::new(AstEvent::Block(&function.body))
            .filter_map(|event| match event {
                AstEvent::Lambda(lambda) => Some(lambda.span),
                _ => None,
            })
            .collect();
        assert_eq!(spans.len(), 2);
        for count in [1, 8, 32] {
            for reverse in [false, true] {
                let mut program = template.clone();
                program.items.clear();
                let mut origins = HashMap::new();
                let mut expected = HashSet::new();
                for i in 0..count {
                    let mut copy = function.clone();
                    copy.name = format!("instance_{i}");
                    let owner = FunctionId::free_from_source_name(&copy.name);
                    let outer = FunctionId::lambda(BodyId::fresh());
                    let inner = FunctionId::lambda(BodyId::fresh());
                    origins.insert((Some(owner), spans[0]), Some(outer));
                    origins.insert((Some(outer), spans[1]), Some(inner));
                    expected.extend([owner, outer, inner]);
                    program.items.push(Item::Function(copy));
                }
                if reverse {
                    program.items.reverse();
                }
                let calls = IdMap::default();
                let types = IdMap::default();
                let hierarchy = ClassHierarchy::default();
                let inputs = Inputs {
                    program: &program,
                    calls: &calls,
                    types: &types,
                    origins,
                    super_calls: HashMap::new(),
                    memberwise: HashMap::new(),
                    indirect: HashSet::new(),
                    local_target: &|id| id,
                    hierarchy: &hierarchy,
                    foreign: &|_| None,
                    generic_unions: HashSet::new(),
                    partial: None,
                    instance: &|_, _| None,
                };
                let bodies = capture(&inputs, &CallGraph::default(), &[]);
                assert_eq!(bodies.len(), count * 3);
                assert_eq!(
                    bodies.iter().map(|body| body.id).collect::<HashSet<_>>(),
                    expected
                );
                assert_eq!(
                    bodies.iter().map(|body| body.scope.len()).sum::<usize>(),
                    count * 6
                );
            }
        }
    }

    #[test]
    fn relocated_body_comparison_preserves_callback_classification() {
        let owner = FunctionId::free("owner");
        let before = Span::new(0, 1, 2, 0);
        let after = Span::new(0, 11, 12, 0);
        let body = Body {
            declared_interactions: None,
            id: owner,
            scope: vec![owner],
            returns: vec![],
            sites: vec![Site {
                interaction_bound: false,
                projection_virtual: false,
                span: before,
                callee: Callee::Opaque { method: None },
                args: vec![Operand::Hole((owner, 0))],
                arg_spans: vec![before],
                spawned: false,
            }],
        };
        let mut moved = body.clone();
        moved.sites[0].span = after;
        moved.sites[0].arg_spans[0] = after;
        assert!(body.same_evaluation(&moved, &HashSet::from([before]), &HashSet::from([after])));
        assert!(!body.same_evaluation(&moved, &HashSet::from([before]), &HashSet::new()));
        moved.sites[0].projection_virtual = true;
        assert!(!body.same_evaluation(&moved, &HashSet::from([before]), &HashSet::from([after])));
        moved.sites[0].projection_virtual = false;
        moved.sites[0].spawned = true;
        assert!(!body.same_evaluation(&moved, &HashSet::from([before]), &HashSet::from([after])));
    }

    #[test]
    fn evaluation_cache_accounting_tracks_inputs_and_dependency_indexes() {
        let a = FunctionId::free("reader");
        let b = FunctionId::free("dependency");
        let mut cache = EvaluationCache {
            bodies: Vec::new(),
            foreign: HashMap::new(),
            indirect: HashSet::new(),
            summaries: im::Vector::new(),
            stages: owner_stages::summaries::Store::default(),
            captures: im::OrdMap::new(),
            reads: BodyReads::default(),
        };
        assert_eq!(cache.retained_entries(), 0);
        cache.reads.replace(a, [b].into_iter().collect());
        assert_eq!(cache.retained_entries(), 4, "two rows and two edges");
        cache.reads.replace(a, im::OrdSet::new());
        assert_eq!(cache.retained_entries(), 0);
        let fields = Arc::new(vec![("callback".into(), Operand::Known(b))]);
        cache.bodies.push(Body {
            declared_interactions: None,
            id: a,
            scope: vec![a],
            sites: Vec::new(),
            returns: vec![Operand::Fields(Arc::clone(&fields))],
        });
        assert_eq!(cache.retained_entries(), 5);
        cache.bodies[0].returns.push(Operand::Fields(fields));
        assert_eq!(
            cache.retained_entries(),
            6,
            "shared fields are visited once"
        );
        let mut capture = CaptureIndex::default();
        capture.slot((b, 0));
        cache.captures.insert(a, Arc::new(capture));
        assert_eq!(cache.retained_entries(), 9, "capture row, slot and hole");
    }

    #[test]
    fn body_read_replacement_removes_stale_edges_and_preserves_snapshot() {
        let a = FunctionId::free("reader");
        let b = FunctionId::free("old_dependency");
        let c = FunctionId::free("new_dependency");
        let mut accepted = BodyReads::default();
        accepted.replace(a, [b].into_iter().collect());
        let mut candidate = accepted.clone();
        candidate.replace(a, [c].into_iter().collect());
        assert!(accepted.readers[&b].contains(&a));
        assert!(!accepted.readers.contains_key(&c));
        assert!(!candidate.readers.contains_key(&b));
        assert!(candidate.readers[&c].contains(&a));
        candidate.replace(a, im::OrdSet::new());
        assert!(candidate.dependencies.is_empty());
        assert!(candidate.readers.is_empty());
    }

    #[test]
    fn capture_slots_release_history_without_renumbering_live_bindings() {
        let owner = FunctionId::free("capture_owner");
        let mut index = CaptureIndex::default();
        for i in 0..512 {
            assert_eq!(index.slot((owner, i)), i);
        }
        let accepted = index.clone();
        let live = BTreeSet::from([(owner, 511)]);
        index.retain(&live);
        assert_eq!(index.holes.len(), 1);
        assert_eq!(index.slot((owner, 511)), 511);
        for i in 512..1024 {
            assert_eq!(index.slot((owner, i)), 0);
            assert_eq!(index.holes.len(), 2);
            index.retain(&live);
        }
        assert_eq!(index.holes.len(), 1);
        assert_eq!(accepted.holes.len(), 512);
        assert_eq!(index.slot((owner, 511)), 511);
    }

    #[test]
    fn capture_slots_keep_identity_when_earlier_holes_arrive() {
        let owner = FunctionId::free("capture_owner");
        let mut index = CaptureIndex::default();
        assert_eq!(index.slot((owner, 2)), 0);
        assert_eq!(index.slot((owner, 0)), 1);
        assert_eq!(index.slot((owner, 1)), 2);
        assert_eq!(index.slot((owner, 2)), 0);
        assert_eq!(
            index.holes,
            BTreeMap::from([(0, (owner, 2)), (1, (owner, 0)), (2, (owner, 1))])
        );
    }
}

#[cfg(test)]
thread_local! {
    /// Deterministic evaluation work of the judgments built on this thread:
    /// body passes weighted by their sites, plus closed parameter buckets.
    pub(crate) static JUDGE_STAGE_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static JUDGE_STAGE_STATE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static JUDGE_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Retained summary entries, excluding shared environment allocations.
    pub(crate) static JUDGE_STATE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Cached inputs, body summaries, captures and indexes. Add stage state
    /// separately; this counts logical payload entries, not allocator bytes.
    pub(crate) static JUDGE_CACHE_STATE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Judgment {
    pub(crate) fn is_judgment_node(id: &FunctionId) -> bool {
        id.synthetic_kind() == SyntheticKind::Judgment
    }
}

fn close_node(h: Hole) -> FunctionId {
    FunctionId::synthetic_free(format!("$hole {} {}", h.0, h.1), SyntheticKind::Judgment)
}
fn root_node(f: FunctionId) -> FunctionId {
    FunctionId::synthetic_free(format!("$judge {f}"), SyntheticKind::Judgment)
}
fn lock_node(span: Span) -> FunctionId {
    FunctionId::synthetic_free(
        format!("$lock {}:{}:{}", span.file_id.0, span.start, span.end),
        SyntheticKind::Judgment,
    )
}

/// Graph under construction with the three certainty levels.
#[derive(Default)]
struct Graphs {
    capture_projection: bool,
    callback_paths: HashMap<(FunctionId, FunctionId, Span), Option<FunctionId>>,
    locations: BTreeMap<Hole, Span>,
    proven: CallGraph,
    bound: CallGraph,
    open: CallGraph,
    closes: BTreeSet<Hole>,
}

impl Graphs {
    fn callback_path(
        &mut self,
        from: FunctionId,
        to: FunctionId,
        span: Span,
        via: Option<FunctionId>,
    ) {
        self.callback_paths
            .entry((from, to, span))
            .and_modify(|old| {
                if *old != via {
                    *old = None;
                }
            })
            .or_insert(via);
    }
    fn touch(&mut self, id: FunctionId) {
        for graph in [&mut self.proven, &mut self.bound, &mut self.open] {
            graph.merge(id, CallSites::default());
        }
    }
    fn edge(
        &mut self,
        from: FunctionId,
        to: FunctionId,
        cert: Cert,
        span: Option<Span>,
        spawned: bool,
    ) {
        let mut sites = CallSites::default();
        sites.record_target(to, spawned);
        if let Some(span) = span {
            sites.call_spans.insert(to, span);
        }
        self.emit(from, sites, cert);
    }
    fn emit(&mut self, from: FunctionId, sites: CallSites, cert: Cert) {
        if cert == Cert::Proven {
            self.proven.merge(from, sites.clone());
        }
        self.bound.merge(from, sites.clone());
        self.open.merge(from, sites);
    }
    fn evaluated_edge(&mut self, from: FunctionId, to: FunctionId, edge: Edge) {
        let mut sites = CallSites::default();
        sites.record_target(to, edge.spawned);
        if let Some(mask) = edge.mask {
            sites.effect_masks.insert(to, mask);
        }
        sites.call_spans.insert(to, edge.span);
        if self.capture_projection {
            let mut projection = crate::semantic::call_graph::CallProjection::default();
            if let Some(spawned) = edge.direct {
                projection.direct_targets.insert(to);
                if spawned {
                    projection.direct_spawned_only.insert(to);
                }
            } else {
                projection.virtual_targets.insert(to);
            }
            sites.projection = Some(Box::new(projection));
        }
        self.emit(from, sites, edge.cert);
    }
    fn close(&mut self, from: FunctionId, h: Hole) {
        self.close_masked(from, h, None);
    }
    fn close_masked(&mut self, from: FunctionId, h: Hole, mask: Option<u16>) {
        self.closes.insert(h);
        let target = close_node(h);
        let mut sites = CallSites::default();
        sites.record_target(target, false);
        if let Some(mask) = mask {
            sites.effect_masks.insert(target, mask);
        }
        self.emit(from, sites, Cert::Bound);
    }
}

/// Callables of other units with a parameterized summary: one lookup per
/// distinct call target and per distinct function used as a value. A value is
/// invoked where it flows to, so its summary is needed even when no call in
/// this unit names it.
fn foreign_summaries(
    inputs: &Inputs<'_>,
    declared: &CallGraph,
) -> HashMap<FunctionId, Arc<ForeignSummary>> {
    let called = inputs.calls.values().flatten();
    let constructed = inputs.super_calls.values();
    let values = inputs.origins.values().flatten();
    // A single body reads what the uncaptured candidates of its dispatches do
    // with their parameters.
    let candidates = declared
        .iter()
        .filter(|_| inputs.partial.is_some())
        .flat_map(|(_, sites)| sites.targets.iter().copied());
    let mut foreign = HashMap::new();
    let mut seen = HashSet::new();
    for t in called
        .chain(constructed)
        .map(|&t| (inputs.local_target)(t))
        .chain(values.copied())
        .chain(candidates)
    {
        if !t.is_lambda()
            && seen.insert(t)
            && let Some(summary) = (inputs.foreign)(t)
        {
            foreign.insert(t, summary);
        }
    }
    foreign
}

fn parameter_interactions(
    bodies: &[Body],
    eval: &Evaluator<'_>,
) -> HashMap<FunctionId, BTreeSet<Hole>> {
    bodies
        .iter()
        .zip(&eval.summaries)
        .filter_map(|(body, summary)| {
            let holes: BTreeSet<_> = summary
                .calls
                .keys()
                .filter(|hole| {
                    summary
                        .call_masks
                        .get(hole)
                        .is_none_or(|mask| mask & INTERACTION_MASK != 0)
                })
                .copied()
                .collect();
            (!holes.is_empty()).then_some((body.id, holes))
        })
        .collect()
}

fn returns_callable(program: &Program) -> bool {
    program.items.iter().any(|item| {
        let callable =
            |ty: &Type| matches!(ty, Type::Fn(..) | Type::Closure(..) | Type::Reference(..));
        match item {
            Item::Function(function) => callable(&function.return_type),
            Item::Class(class) => class
                .methods
                .iter()
                .any(|method| callable(&method.return_type)),
            Item::Interface(interface) => interface
                .methods
                .iter()
                .any(|method| callable(&method.return_type)),
            _ => false,
        }
    })
}

/// Build the shared judgment for one unit. Returns `None` when the unit has
/// no indirect calls, imported parameterized summaries or calls narrowed to
/// one interface instantiation (every graph equals the checked call graph).
pub(crate) fn judge(
    inputs: &Inputs<'_>,
    declared: &CallGraph,
    refined: &CallGraph,
    indirect_calls: &[IndirectCall],
    buckets: &ParamBuckets,
    locks: &HashSet<Span>,
    cache: &mut Option<Arc<EvaluationCache>>,
) -> Option<Judgment> {
    let foreign = foreign_summaries(inputs, declared);
    // A provider can return a callable without invoking one locally. Its
    // symbolic return must still be exported for callers in other units.
    let instantiated = !inputs.generic_unions.is_empty()
        && inputs
            .calls
            .values()
            .flatten()
            .any(|&t| inputs.generic_unions.contains(&(inputs.local_target)(t)));
    if inputs.indirect.is_empty()
        && foreign.is_empty()
        && !returns_callable(inputs.program)
        && !instantiated
        && !inputs.program.interaction_syntax
    {
        *cache = None;
        return None;
    }
    let bodies = capture(inputs, declared, indirect_calls);
    #[cfg(test)]
    let stage_work_before = cache.as_ref().map_or(0, |p| p.stages.work());
    let (mut eval, cache_changed) =
        Evaluator::for_revision(&bodies, foreign, &inputs.indirect, cache.as_deref());
    let mut results: HashMap<FunctionId, BodyResult> = HashMap::new();
    for (i, body) in bodies.iter().enumerate() {
        let mut detail = BodyResult::default();
        let (summary, _) = eval.body(i, Some(&mut detail), locks);
        debug_assert!(
            !eval.summaries[i].as_ref().clone().join(&summary),
            "unsolved body {:?}",
            body.id
        );
        eval.work += body.sites.len() + 1;
        results.insert(body.id, detail);
    }
    eval.stages.borrow_mut().collect_unused_tables();
    let covered: HashSet<Span> = results
        .values()
        .flat_map(|r| r.covered.iter().copied())
        .collect();
    let mut g = Graphs {
        capture_projection: declared.iter().any(|(_, sites)| sites.projection.is_some()),
        ..Default::default()
    };
    // Prefer the invocation in the parameter's declaring body. Otherwise
    // retain a real forwarding call site, with deterministic tie-breaking.
    for result in results.values() {
        for (&hole, &span) in &result.locations {
            let own = results
                .get(&hole.0)
                .and_then(|r| r.locations.get(&hole))
                .copied();
            let span = own.unwrap_or(span);
            g.locations
                .entry(hole)
                .and_modify(|old| *old = (*old).min(span))
                .or_insert(span);
        }
    }
    base_edges(&mut g, &eval, declared, &results);
    // Instantiated edges of every captured body.
    for (&id, r) in &results {
        g.touch(id);
        if let Some(span) = r.unknown {
            g.open.merge(
                id,
                CallSites {
                    has_unknown: true,
                    unknown_span: Some(span),
                    unknown_effect_mask: r.unknown_mask,
                    ..CallSites::default()
                },
            );
        }
        for (&t, e) in &r.edges {
            g.evaluated_edge(id, t, *e);
            g.callback_path(id, t, e.span, e.via);
        }
        for &h in &r.closes {
            g.close_masked(id, h, r.close_masks.get(&h).copied());
        }
    }
    for (node, expr) in eval.stages.borrow().graph_expressions() {
        g.touch(node);
        if expr.bits.may() != 0 {
            g.open.merge(
                node,
                CallSites {
                    has_unknown: true,
                    unknown_effect_mask: Some(expr.bits.may()),
                    ..CallSites::default()
                },
            );
        }
        for (target, mask) in expr.calls {
            if mask.unknown != 0 {
                g.open.merge(
                    node,
                    CallSites {
                        has_unknown: true,
                        unknown_effect_mask: Some(mask.unknown),
                        ..CallSites::default()
                    },
                );
            }
            if mask.proven | mask.bound != 0 {
                let mut sites = CallSites::default();
                sites.record_target(target, false);
                if mask.proven | mask.bound != Judged::BITS {
                    sites.effect_masks.insert(target, mask.proven | mask.bound);
                }
                g.emit(node, sites, Evaluator::stage_cert(mask));
            }
        }
    }
    indirect_edges(&mut g, &eval, indirect_calls, &covered, refined);
    // Declarations and lambdas with holes: judgment closes their parameters.
    let mut roots = HashMap::new();
    for (i, body) in bodies.iter().enumerate() {
        if eval.summaries[i].calls.is_empty() {
            continue;
        }
        let node = root_node(body.id);
        roots.insert(body.id, node);
        g.touch(node);
        g.edge(node, body.id, Cert::Proven, None, false);
        for &h in eval.summaries[i].calls.keys() {
            g.close_masked(node, h, eval.summaries[i].call_masks.get(&h).copied());
        }
    }
    // Lock-held sites judged with their own arguments in their body.
    let mut lock_nodes = HashMap::new();
    for r in results.values() {
        for (&span, local) in &r.locks {
            let node = lock_node(span);
            lock_nodes.insert(span, node);
            g.touch(node);
            if let Some(span) = local.unknown {
                g.open.merge(
                    node,
                    CallSites {
                        has_unknown: true,
                        unknown_span: Some(span),
                        unknown_effect_mask: local.unknown_mask,
                        ..CallSites::default()
                    },
                );
            }
            for (&t, e) in &local.edges {
                g.evaluated_edge(node, t, *e);
                g.callback_path(node, t, e.span, e.via);
            }
            for &h in &local.closes {
                g.close_masked(node, h, local.close_masks.get(&h).copied());
            }
            for &h in local.holes.keys() {
                g.close_masked(node, h, local.hole_masks.get(&h).copied());
            }
        }
    }
    eval.work += close_buckets(&mut g, &eval, buckets);
    let params = published_params(&bodies, &eval);
    let foreign_rets = eval
        .foreign
        .iter()
        .flat_map(|(&callee, f)| f.symbolic_targets().map(move |target| (target, callee)))
        .collect();
    if cache_changed {
        eval.prune_capture_indexes();
        *cache = Some(Arc::new(EvaluationCache {
            bodies: bodies.clone(),
            foreign: eval.foreign.clone(),
            indirect: inputs.indirect.clone(),
            summaries: eval.summaries.clone(),
            stages: eval.stages.borrow().clone(),
            captures: eval.capture_indexes.borrow().clone(),
            reads: eval.reads.borrow().clone(),
        }));
    }
    #[cfg(test)]
    record_measurements(
        &eval,
        stage_work_before,
        cache.as_ref().expect("published evaluation"),
    );
    Some(Judgment {
        parameter_interactions: parameter_interactions(&bodies, &eval),
        callback_paths: g.callback_paths,
        proven: g.proven,
        bound: g.bound,
        open: g.open,
        roots,
        locks: lock_nodes,
        covered,
        params,
        foreign_rets,
    })
}

#[cfg(test)]
fn record_measurements(eval: &Evaluator<'_>, stage_work_before: usize, cache: &EvaluationCache) {
    {
        let (work, entries) = eval.stages.borrow().measurements();
        JUDGE_STAGE_WORK.with(|counter| counter.set(counter.get() + work - stage_work_before));
        JUDGE_STAGE_STATE.with(|counter| counter.set(counter.get() + entries));
    }
    JUDGE_WORK.with(|w| w.set(w.get() + eval.work));
    JUDGE_STATE.with(|w| {
        w.set(
            w.get()
                + eval
                    .summaries
                    .iter()
                    .map(|s| {
                        s.calls.len()
                            + s.free.len()
                            + s.rets.atoms.len()
                            + s.site_rets.iter().map(|v| v.atoms.len()).sum::<usize>()
                    })
                    .sum::<usize>(),
        );
    });
    JUDGE_CACHE_STATE.with(|counter| {
        counter.set(counter.get() + cache.retained_entries());
    });
}

/// Base edges: the checked call graph without indirect-call fallbacks.
fn base_edges(
    g: &mut Graphs,
    eval: &Evaluator<'_>,
    declared: &CallGraph,
    results: &HashMap<FunctionId, BodyResult>,
) {
    for (&id, sites) in declared.iter() {
        let result = results.get(&id);
        let mut base = sites.clone();
        base.has_unknown = false;
        base.unknown_span = None;
        base.indirect_spans.clear();
        base.unsupported_initialization.clear();
        // Virtual calls the evaluation resolved: their instantiated edges
        // replace the checked dispatch edges.
        let superseded = |t: &FunctionId| {
            result.is_some_and(|r| r.resolved.contains(t) && !r.targets.contains(t))
        };
        for t in &sites.targets {
            if superseded(t) {
                base.targets.remove(t);
                base.spawned_only.remove(t);
                if let Some(projection) = &mut base.projection {
                    projection.direct_targets.remove(t);
                    projection.virtual_targets.remove(t);
                    projection.direct_spawned_only.remove(t);
                }
                base.call_spans.remove(t);
            }
        }
        for (&target, &span) in &base.call_spans {
            g.callback_path(id, target, span, None);
        }
        g.proven.merge(id, base.clone());
        g.bound.merge(id, base.clone());
        // Unresolved indirect calls are added later unless the judgment
        // covers them; every other unknown stays.
        let mut open = base;
        open.unknown_span = sites.unknown_span;
        open.unsupported_initialization = sites.unsupported_initialization.clone();
        open.unsupported_initialization
            .remove(&UnsupportedInitialization::IndirectCall);
        open.has_unknown =
            open.unknown_span.is_some() || !open.unsupported_initialization.is_empty();
        if let Some(projection) = &mut open.projection {
            projection.boundary_unknown_only &= open.unknown_span.is_none()
                && open
                    .unsupported_initialization
                    .iter()
                    .all(|reason| *reason == UnsupportedInitialization::UnresolvedVirtualCall);
        }
        g.open.merge(id, open);
        for t in &sites.targets {
            if superseded(t) {
                continue;
            }
            // An unresolved dispatch passes no arguments to its targets, even
            // when another call of this body instantiates the same callee.
            let instantiated = result.is_some_and(|r| {
                r.edges.contains_key(t)
                    && (r.targets.contains(t)
                        || t.owner_type().is_none()
                        || !r.poly.contains(&*t.name()))
            });
            if !instantiated {
                for h in eval.holes(t) {
                    g.close(id, h);
                }
            }
        }
    }
}

/// Indirect calls whose value is not fully known keep the value-flow
/// result: resolved targets as a bound, unresolved ones as unknown. The
/// fallback value buckets reached from unknown calls follow.
fn indirect_edges(
    g: &mut Graphs,
    eval: &Evaluator<'_>,
    indirect_calls: &[IndirectCall],
    covered: &HashSet<Span>,
    refined: &CallGraph,
) {
    let mut unresolved: HashMap<FunctionId, Vec<&IndirectCall>> = HashMap::new();
    for call in indirect_calls {
        if covered.contains(&call.span) {
            continue;
        }
        match &call.targets {
            Some(targets) => {
                for &t in targets {
                    let mut sites = CallSites::default();
                    sites.record_target(t, call.spawned);
                    if call.interaction.is_some() {
                        sites.effect_masks.insert(t, HAZARD_MASK);
                    }
                    sites.call_spans.insert(t, call.span);
                    g.bound.merge(call.caller, sites.clone());
                    g.open.merge(call.caller, sites);
                    for h in eval.holes(&t) {
                        g.close(call.caller, h);
                    }
                }
            }
            None => unresolved.entry(call.caller).or_default().push(call),
        }
    }
    for (caller, calls) in unresolved {
        let mut sites = CallSites {
            has_unknown: true,
            unknown_span: calls.first().map(|c| c.span),
            unknown_effect_mask: calls
                .iter()
                .all(|c| c.interaction.is_some())
                .then_some(HAZARD_MASK),
            ..Default::default()
        };
        sites
            .unsupported_initialization
            .insert(UnsupportedInitialization::IndirectCall);
        for call in &calls {
            sites.indirect_spans.entry(call.bit).or_insert(call.span);
            let bound = call.bound();
            sites.record_target(bound, call.spawned);
            if call.interaction.is_some() {
                sites.effect_masks.insert(bound, HAZARD_MASK);
            }
            sites.call_spans.entry(bound).or_insert(call.span);
        }
        g.open.merge(caller, sites);
    }
    for (&id, sites) in refined.iter() {
        if matches!(id.synthetic_kind(), SyntheticKind::Indirect { .. }) {
            g.open.merge(id, sites.clone());
            for t in &sites.targets {
                for h in eval.holes(t) {
                    g.closes.insert(h);
                    let mut s = CallSites::default();
                    s.record_target(close_node(h), false);
                    g.open.merge(id, s);
                }
            }
        }
    }
}

/// Closed holes: the parameter's closed-world bucket, transitively. Returns
/// the number of buckets closed.
fn close_buckets(g: &mut Graphs, eval: &Evaluator<'_>, buckets: &ParamBuckets) -> usize {
    let unknown_sites = |span| CallSites {
        has_unknown: true,
        unknown_span: span,
        ..Default::default()
    };
    let mut work: Vec<Hole> = g.closes.iter().copied().collect();
    let mut done = HashSet::new();
    while let Some(h) = work.pop() {
        if !done.insert(h) {
            continue;
        }
        let node = close_node(h);
        g.touch(node);
        match buckets.get(&h) {
            Some((targets, unknown)) => {
                for &t in targets {
                    g.edge(node, t, Cert::Bound, None, false);
                    for nested in eval.holes(&t) {
                        g.close(node, nested);
                        work.push(nested);
                    }
                }
                if *unknown || targets.is_empty() {
                    g.open
                        .merge(node, unknown_sites(g.locations.get(&h).copied()));
                }
            }
            None => g
                .open
                .merge(node, unknown_sites(g.locations.get(&h).copied())),
        }
    }
    done.len()
}

/// Named callables that invoke their own parameters or return function
/// values: the summary other units instantiate with their arguments.
fn published_params(
    bodies: &[Body],
    eval: &Evaluator<'_>,
) -> HashMap<FunctionId, Arc<ForeignSummary>> {
    publish_symbolic_stages(eval);
    let mut params = HashMap::new();
    for (i, body) in bodies.iter().enumerate() {
        if body.id.is_lambda() {
            continue;
        }
        let summary = &eval.summaries[i];
        let holes: Box<[(u32, Cert)]> = summary
            .calls
            .iter()
            .filter(|(h, _)| h.0 == body.id)
            .map(|(h, &c)| (h.1, c))
            .collect();
        if !holes.is_empty()
            || body
                .declared_interactions
                .as_ref()
                .is_some_and(|p| !p.is_empty())
            || !summary.rets.atoms.is_empty()
            || summary.rets.unknown
        {
            params.insert(
                body.id,
                Arc::new(ForeignSummary {
                    holes,
                    symbolic_owner: Some(body.id),
                    symbolic: Arc::new(eval.stages.borrow().export(body.id)),
                }),
            );
        }
    }
    params
}

#[cfg(test)]
thread_local! {
    static VALUE_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static VALUE_JOINS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod normalized_value_tests {
    use super::*;

    #[test]
    fn shared_capture_diamonds_are_visited_once() {
        let owner = FunctionId::free("owner");
        let other = FunctionId::free("other");
        for depth in [8, 32, 128, 512] {
            let mut value = Values::single(Atom::Hole((other, 0)), Cert::Proven);
            for i in 0..depth {
                let env = Arc::new(im::OrdMap::from(vec![
                    ((owner, 0), value.clone()),
                    ((owner, 1), value),
                ]));
                value = Values::single(
                    Atom::Fn(FunctionId::free(format!("w{i}")), env),
                    Cert::Proven,
                );
            }
            VALUE_VISITS.with(|count| count.set(0));
            let mut holes = BTreeSet::new();
            value.free_holes(owner, &mut holes);
            assert_eq!(holes, BTreeSet::from([(other, 0)]));
            assert_eq!(value.depth(), depth + 1);
            let visits = VALUE_VISITS.with(|count| count.get());
            assert!(visits <= 4 * depth + 2, "depth={depth} visits={visits}");
            println!("capture-diamond depth={depth} visits={visits}");
        }
    }

    #[test]
    fn captured_alternatives_share_one_root_and_join_certainty() {
        let root = FunctionId::free("root");
        let owner = FunctionId::free("owner");
        for n in [8, 32, 128, 512] {
            VALUE_JOINS.with(|count| count.set(0));
            let mut values = Values::default();
            for i in 0..n {
                let leaf = FunctionId::free(format!("leaf{i}"));
                let env = Arc::new(im::OrdMap::from(vec![(
                    (owner, 0),
                    Values::single(Atom::Fn(leaf, Arc::default()), Cert::Bound),
                )]));
                assert!(values.add(Atom::Fn(root, env), Cert::Bound));
            }
            assert_eq!(values.atoms.len(), 1);
            let (Atom::Fn(_, env), _) = values.atoms.values().next().expect("root") else {
                panic!("expected a callable root");
            };
            assert_eq!(env[&(owner, 0)].atoms.len(), n);
            let env = env.clone();
            assert!(values.add(Atom::Fn(root, env.clone()), Cert::Proven));
            assert!(!values.add(Atom::Fn(root, env), Cert::Bound));
            let joins = VALUE_JOINS.with(|count| count.get());
            assert!(joins <= 3 * n + 4, "n={n} joins={joins}");
            println!("captured-environment n={n} joins={joins} roots=1 leaves={n}");
        }
    }
}

/// Publish shared owner-coordinate records. Local and imported invocations
/// read these records without expanding returned environments.
fn publish_symbolic_stages(eval: &Evaluator<'_>) {
    for i in 0..eval.bodies.len() {
        publish_symbolic_stage(eval, i);
    }
}

fn publish_symbolic_stage(eval: &Evaluator<'_>, i: usize) {
    use owner_stages::summaries::{Returns, Summary as StageSummary};
    use owner_stages::values::Value;
    use owner_stages::{Expr, Hole as StageHole};
    let mask = |cert: Cert| {
        let mut result = Judged::default();
        result.insert(
            Judged::BITS,
            if cert == Cert::Proven {
                Certainty::Proven
            } else {
                Certainty::Bound
            },
        );
        result
    };
    {
        let body = &eval.bodies[i];
        let summary = &eval.summaries[i];
        let coordinates: BTreeMap<_, _> = summary
            .free
            .iter()
            .map(|&hole| (hole, StageHole::Capture(eval.capture_slot(body.id, hole))))
            .collect();
        let coordinate = |hole: Hole| {
            if hole.0 == body.id {
                StageHole::Param(hole.1)
            } else {
                coordinates[&hole]
            }
        };
        let call = summary.public_call(body, coordinate);
        let mut returns = Returns {
            unknown: summary.rets.unknown,
            ..Returns::default()
        };
        let to_owner = |expr: &Expr| {
            let assignment = expr
                .holes
                .keys()
                .filter_map(|&hole| {
                    if let StageHole::External(owner, argument) = hole {
                        Some((hole, Expr::parameter(coordinate((owner, argument)))))
                    } else {
                        None
                    }
                })
                .collect();
            expr.substitute(&assignment, Certainty::Proven)
        };
        for (atom, cert) in summary.rets.atoms.values() {
            returns.bound |= *cert == Cert::Bound;
            match atom {
                Atom::Closed(expr) => {
                    returns
                        .closed
                        .get_or_insert_with(Expr::default)
                        .join(&to_owner(expr));
                }
                Atom::Stage(value) => {
                    returns.insert(value.map_expressions(to_owner));
                }
                Atom::Hole(hole) => {
                    returns.parameters.insert(coordinate(*hole));
                }
                Atom::Close(_) => {
                    returns.unknown = true;
                }
                Atom::Fn(target, env) => {
                    let mut captures = im::OrdMap::new();
                    if let Some(&target_index) = eval.index.get(target) {
                        for hole in &eval.summaries[target_index].free {
                            let mut expr = Expr::default();
                            if let Some(value) = env.get(hole) {
                                let mut pass = Pass {
                                    body,
                                    deps: HashSet::new(),
                                };
                                let mut effects = Effects::default();
                                let span = body
                                    .sites
                                    .first()
                                    .map_or(Span::new(0, 0, 0, 0), |site| site.span);
                                eval.invoke(
                                    &mut pass,
                                    &mut effects,
                                    value,
                                    None,
                                    Cert::Proven,
                                    span,
                                    false,
                                );
                                for (target, edge) in effects.edges {
                                    expr.calls.insert(target, mask(edge.cert));
                                }
                                for (hole, certainty) in effects.holes {
                                    if hole.0 == body.id || coordinates.contains_key(&hole) {
                                        expr.holes.insert(coordinate(hole), mask(certainty));
                                    } else {
                                        expr.bits.unknown = Judged::BITS;
                                    }
                                }
                                if value.unknown
                                    || effects.unknown.is_some()
                                    || !effects.closes.is_empty()
                                {
                                    expr.bits.unknown = Judged::BITS;
                                }
                            } else {
                                expr.bits.unknown = Judged::BITS;
                            }
                            captures.insert(
                                StageHole::Capture(eval.capture_slot(*target, *hole)),
                                expr,
                            );
                        }
                    }
                    returns.insert(Value::Head {
                        owner: *target,
                        captures,
                        bound: *cert == Cert::Bound,
                    });
                }
            }
        }
        eval.stages
            .borrow_mut()
            .install(body.id, StageSummary { call, returns });
    }
}

#[cfg(test)]
mod alias_sharing_tests {
    use super::*;
    #[test]
    fn immutable_aliases_share_composite_payloads() {
        for width in [8, 32, 128, 512] {
            let payload = Arc::new(vec![Operand::Data; width]);
            let mut aliases = vec![Operand::Union(Arc::clone(&payload))];
            for _ in 0..512 {
                aliases.push(aliases.last().unwrap().clone());
            }
            for alias in &aliases {
                let Operand::Union(value) = alias else {
                    panic!("alias lost identity")
                };
                assert!(Arc::ptr_eq(value, &payload));
            }
            assert_eq!(Arc::strong_count(&payload), 514);
        }
    }
}

#[cfg(test)]
mod branching_alias_tests {
    use super::*;
    #[test]
    fn branching_alias_dag_work_and_memory_are_linear() {
        for depth in [8, 32, 128, 512] {
            for width in [2, 4, 8] {
                let mut value = Operand::Data;
                for _ in 0..depth {
                    value = Operand::Union(Arc::new(vec![value; width]));
                }
                let mut equivalent = Operand::Data;
                for _ in 0..depth {
                    equivalent = Operand::Union(Arc::new(vec![equivalent; width]));
                }
                assert!(value == equivalent);
                assert!(value != Operand::Unknown);
                let mut leaves = 0;
                let (steps, retained) = visit_operand_leaves(&value, |_, cap| {
                    assert_eq!(cap, Cert::Bound);
                    leaves += 1;
                });
                assert_eq!(steps, 1 + depth * width);
                assert_eq!(retained, depth);
                assert_eq!(leaves, width);
                println!("branch depth={depth} width={width} steps={steps} retained={retained}");
            }
        }
    }
}
