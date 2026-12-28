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
//! - `proven`: only edges that definitely occur when the caller runs;
//! - `bound`: `proven` plus closed-world bucket closures and dispatch unions;
//! - `open`: `bound` plus every unresolved call as an unknown callee.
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
    span: Span,
    callee: Callee,
    args: Vec<Operand>,
    arg_spans: Vec<Span>,
    spawned: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct Body {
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
            && self.returns == other.returns
            && self.sites.len() == other.sites.len()
            && self.sites.iter().zip(&other.sites).all(|(a, b)| {
                a.callee == b.callee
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
    /// Spans of recorded indirect calls, including callback arguments handed
    /// to callees without a Willow body.
    pub indirect: HashSet<Span>,
    pub local_target: &'a dyn Fn(FunctionId) -> FunctionId,
    /// The checker's dispatch inventory, shared with the effect analysis.
    pub hierarchy: &'a ClassHierarchy,
    /// The parameterized summary a callable of another unit published.
    pub foreign: &'a dyn Fn(FunctionId) -> Option<Arc<ForeignSummary>>,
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
    /// Callable graph identities reachable from the symbolic owner record.
    /// Consumers resolve these in the exporting unit, including nested stages.
    pub(crate) fn symbolic_targets(&self) -> impl Iterator<Item = FunctionId> + '_ {
        self.symbolic.keys().copied()
    }
}

/// Unit-wide declarations the capture resolves sites against.
struct Tables<'a> {
    /// Classes built by the implicit memberwise constructor: `new C(a, b)`
    /// stores each argument in the instance field of the same position.
    classes: HashMap<&'a str, Vec<&'a str>>,
    /// Interface-method dispatch nodes of this unit.
    interfaces: HashSet<FunctionId>,
    /// Callables with a captured body.
    bodies: HashSet<FunctionId>,
    declared: &'a CallGraph,
}

impl Tables<'_> {
    /// The bodies a virtual call can select, when every one of them is a
    /// captured body of this unit. `None` keeps the checked edges: an open
    /// dependency's dispatch or a candidate without a body stays on the
    /// conservative path.
    fn dispatch(
        &self,
        inputs: &Inputs<'_>,
        target: Option<FunctionId>,
        receiver: &Expr,
        method: &str,
        exact: Option<&str>,
    ) -> Option<Callee> {
        let (candidates, superseded) = match target {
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
        if candidates.is_empty() || !candidates.iter().all(|t| self.bodies.contains(t)) {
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
    match inputs.types.get(&e.id()) {
        Some(Type::Fn(..) | Type::Closure(..) | Type::Reference(..)) | None => {
            values.get(&e.id()).cloned().unwrap_or(Operand::Unknown)
        }
        Some(_) => Operand::Data,
    }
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
                &c.object,
                &c.method,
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
        ExprKind::New { data: n } => match tables.classes.get(n.class_name.as_str()) {
            Some(fields) if fields.len() == args.len() => {
                let site = &frame.body.sites[index];
                Operand::Fields(Arc::new(
                    fields
                        .iter()
                        .zip(&site.args)
                        .map(|(f, op)| ((*f).to_owned(), op.clone()))
                        .collect(),
                ))
            }
            _ => Operand::Ret(frame.body.id, index),
        },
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

/// Capture every body of the unit; also returns its interface dispatch nodes.
fn capture(inputs: &Inputs<'_>, declared: &CallGraph) -> (Vec<Body>, HashSet<FunctionId>) {
    let mut out = Vec::new();
    let mut tables = Tables {
        classes: HashMap::new(),
        interfaces: HashSet::new(),
        bodies: HashSet::new(),
        declared,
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
    tables.classes = inputs
        .program
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Class(c) if c.base_class.is_none() && c.constructors.is_empty() => Some((
                c.name.as_str(),
                c.fields
                    .iter()
                    .filter(|f| !f.is_static())
                    .map(|f| f.name.as_str())
                    .collect(),
            )),
            _ => None,
        })
        .collect();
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
    (out, tables.interfaces)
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
    rets: Values,
    /// Parameters of enclosing callables this body invokes or returns
    /// inside a value: what a closure of it must capture.
    free: BTreeSet<Hole>,
}

impl Summary {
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
    cert: Cert,
    span: Span,
    /// Every occurrence starts the callee as a separate task.
    spawned: bool,
}

#[derive(Default)]
struct Effects {
    unknown: Option<Span>,
    edges: BTreeMap<FunctionId, Edge>,
    closes: BTreeSet<Hole>,
    holes: BTreeMap<Hole, Cert>,
}

impl Effects {
    fn edge(&mut self, target: FunctionId, cert: Cert, span: Span, spawned: bool) {
        self.edges
            .entry(target)
            .and_modify(|e| {
                e.cert = e.cert.max(cert);
                e.spawned &= spawned;
            })
            .or_insert(Edge {
                cert,
                span,
                spawned,
            });
    }
    fn hole(&mut self, hole: Hole, cert: Cert) {
        let old = self.holes.entry(hole).or_insert(cert);
        *old = (*old).max(cert);
    }
    fn merge(&mut self, other: Effects) {
        self.unknown = self.unknown.or(other.unknown);
        for (target, e) in other.edges {
            self.edge(target, e.cert, e.span, e.spawned);
        }
        self.closes.extend(other.closes);
        for (hole, cert) in other.holes {
            self.hole(hole, cert);
        }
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

impl<'a> Evaluator<'a> {
    fn for_revision(
        bodies: &'a [Body],
        mut foreign: HashMap<FunctionId, Arc<ForeignSummary>>,
        indirect: &'a HashSet<Span>,
        previous: Option<&EvaluationCache>,
    ) -> (Self, bool) {
        let index: HashMap<_, _> = bodies.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
        // A body of this unit is evaluated, never its previous revision's summary.
        foreign.retain(|t, _| !index.contains_key(t));
        let previous_index: HashMap<_, _> = previous
            .into_iter()
            .flat_map(|p| p.bodies.iter().enumerate().map(|(i, body)| (body.id, i)))
            .collect();
        let changed: BTreeSet<_> = previous
            .into_iter()
            .flat_map(|p| {
                bodies
                    .iter()
                    .filter(|body| {
                        previous_index.get(&body.id).is_none_or(|&i| {
                            !p.bodies[i].same_evaluation(body, &p.indirect, indirect)
                        })
                    })
                    .map(|body| body.id)
            })
            .collect();
        let retired: BTreeMap<_, _> = previous
            .into_iter()
            .flat_map(|p| {
                p.bodies
                    .iter()
                    .enumerate()
                    .filter(|(_, body)| !index.contains_key(&body.id))
                    .map(|(i, body)| (body.id, Some(p.summaries[i].clone())))
            })
            .collect();
        let reused = previous.is_some();
        let edited = !changed.is_empty()
            || !retired.is_empty()
            || previous.is_some_and(|p| p.foreign != foreign);
        let stages = if let Some(previous) = previous {
            let mut stages = previous.stages.clone();
            stages.update_body_inventory(bodies.iter().map(|body| body.id));
            if previous.foreign != foreign {
                let old = previous
                    .foreign
                    .values()
                    .flat_map(|summary| summary.symbolic.keys().copied())
                    .collect();
                let records = foreign
                    .values()
                    .flat_map(|summary| {
                        summary
                            .symbolic
                            .iter()
                            .map(|(&id, summary)| (id, summary.clone()))
                    })
                    .collect();
                stages.replace_import(&old, records);
                for owner in previous.foreign.keys().chain(foreign.keys()) {
                    if previous.foreign.get(owner) != foreign.get(owner) {
                        stages.invalidate_owner(*owner);
                    }
                }
            }
            stages
        } else {
            let mut stages = owner_stages::summaries::Store::default();
            stages.import_shared(foreign.values().map(|summary| summary.symbolic.as_ref()));
            stages
        };
        let mut eval = Evaluator {
            summaries: previous.map_or_else(
                || {
                    (0..bodies.len())
                        .map(|_| Arc::new(Summary::default()))
                        .collect()
                },
                |p| {
                    bodies
                        .iter()
                        .map(|body| {
                            previous_index
                                .get(&body.id)
                                .map_or_else(Arc::default, |&i| p.summaries[i].clone())
                        })
                        .collect()
                },
            ),
            bodies,
            index,
            foreign,
            indirect,
            work: 0,
            reads: std::cell::RefCell::new(
                previous.map_or_else(BodyReads::default, |p| p.reads.clone()),
            ),
            stages: std::cell::RefCell::new(stages),
            capture_indexes: std::cell::RefCell::new(
                previous.map_or_else(im::OrdMap::new, |p| p.captures.clone()),
            ),
        };
        if !reused {
            eval.solve();
        } else if edited {
            eval.solve_edits(changed, retired);
        }
        (eval, !reused || edited)
    }
}

/// Evaluation state of one body pass.
struct Pass<'b> {
    body: &'b Body,
    deps: HashSet<usize>,
}

impl Evaluator<'_> {
    fn prune_capture_indexes(&mut self) {
        let mut indexes = self.capture_indexes.borrow_mut();
        let owners: Vec<_> = indexes.keys().copied().collect();
        for owner in owners {
            let live = &self.summaries[self.index[&owner]].free;
            let index = indexes.get_mut(&owner).expect("capture owner");
            self.work += index.slots.len();
            if index.slots.keys().any(|hole| !live.contains(hole)) {
                Arc::make_mut(index).retain(live);
            }
            if index.slots.is_empty() {
                indexes.remove(&owner);
            }
        }
    }

    fn capture_slot(&self, owner: FunctionId, hole: Hole) -> u32 {
        let mut indexes = self.capture_indexes.borrow_mut();
        if let Some(slot) = indexes.get(&owner).and_then(|index| index.slots.get(&hole)) {
            return *slot;
        }
        Arc::make_mut(indexes.entry(owner).or_default()).slot(hole)
    }

    fn lexical(pass: &Pass<'_>, owner: FunctionId) -> bool {
        pass.body.scope.contains(&owner)
    }

    fn value(&self, pass: &mut Pass<'_>, op: &Operand, rets: &[Values]) -> Values {
        let mut out = Values::default();
        visit_operand_leaves(op, |leaf, cap| {
            out.join(&self.value_leaf(pass, leaf, rets), cap);
        });
        out
    }

    fn value_leaf(&self, pass: &mut Pass<'_>, op: &Operand, rets: &[Values]) -> Values {
        match op {
            Operand::Known(f) => {
                // A closure made here captures the enclosing parameters it
                // needs, so later calls bind them to this body's values.
                let mut env = im::OrdMap::new();
                if let Some(&i) = self.index.get(f) {
                    pass.deps.insert(i);
                    for &h in &self.summaries[i].free {
                        let atom = if Self::lexical(pass, h.0) {
                            Atom::Hole(h)
                        } else {
                            Atom::Close(h)
                        };
                        env.insert(h, Values::single(atom, Cert::Proven));
                    }
                }
                Values::single(Atom::Fn(*f, Arc::new(env)), Cert::Proven)
            }
            Operand::Hole(h) if Self::lexical(pass, h.0) => {
                Values::single(Atom::Hole(*h), Cert::Proven)
            }
            Operand::Hole(h) => Values::single(Atom::Close(*h), Cert::Proven),
            Operand::Ret(owner, i) if *owner == pass.body.id && *i < rets.len() => rets[*i].clone(),
            Operand::Ret(owner, site) => {
                if let Some(&i) = self.index.get(owner) {
                    pass.deps.insert(i);
                    self.summaries[i]
                        .site_rets
                        .get(*site)
                        .cloned()
                        .unwrap_or_default()
                } else {
                    Values::unknown()
                }
            }
            Operand::Data => Values::default(),
            Operand::Unknown | Operand::Fields(_) | Operand::Elements(_) => Values::unknown(),
            Operand::Union(_) => unreachable!("union traversal yields leaves"),
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one invocation carries its site, certainty and argument context"
    )]
    fn invoke(
        &self,
        pass: &mut Pass<'_>,
        fx: &mut Effects,
        values: &Values,
        args: Option<&[Values]>,
        cert: Cert,
        span: Span,
        spawned: bool,
    ) {
        for (atom, c) in values.atoms.values() {
            let c = *c;
            let c = c.min(cert);
            match atom {
                Atom::Fn(target, env) => {
                    self.call(pass, fx, *target, env, args, c, span, spawned);
                }
                Atom::Stage(_) | Atom::Closed(_) => {
                    let arguments: Vec<_> = args
                        .unwrap_or_default()
                        .iter()
                        .map(|arg| self.stage_values(pass, arg))
                        .collect();
                    let callee = self.stage_values(pass, &Values::single(atom.clone(), c));
                    let answer =
                        self.stages
                            .borrow_mut()
                            .invoke_by(pass.body.id, &callee, &arguments);
                    if answer.bits.may() != 0 {
                        fx.unknown.get_or_insert(span);
                    }
                    for (target, mask) in answer.calls {
                        if mask.unknown != 0 {
                            fx.unknown.get_or_insert(span);
                        }
                        if mask.proven | mask.bound != 0 {
                            fx.edge(target, c.min(Self::stage_cert(mask)), span, spawned);
                        }
                    }
                    for (hole, mask) in answer.holes {
                        if mask.unknown != 0 {
                            fx.unknown.get_or_insert(span);
                        }
                        if mask.proven | mask.bound == 0 {
                            continue;
                        }
                        if let owner_stages::Hole::External(owner, argument) = hole {
                            let hole = (owner, argument);
                            if Self::lexical(pass, owner) {
                                fx.hole(hole, c.min(Self::stage_cert(mask)));
                            } else {
                                fx.closes.insert(hole);
                            }
                        } else {
                            fx.unknown.get_or_insert(span);
                        }
                    }
                }
                Atom::Hole(h) => {
                    fx.hole(*h, c);
                    self.forward(pass, fx, args, span, spawned);
                }
                Atom::Close(h) => {
                    fx.closes.insert(*h);
                    self.forward(pass, fx, args, span, spawned);
                }
            }
        }
    }

    /// Arguments handed to an unknown callee may be invoked by it.
    fn forward(
        &self,
        pass: &mut Pass<'_>,
        fx: &mut Effects,
        args: Option<&[Values]>,
        span: Span,
        spawned: bool,
    ) {
        for arg in args.unwrap_or_default() {
            self.invoke(pass, fx, arg, None, Cert::Bound, span, spawned);
            for atom in arg.atoms.values().map(|(atom, _)| atom) {
                if let Atom::Fn(target, _) = atom
                    && let Some(&i) = self.index.get(target)
                {
                    for &h in self.summaries[i].calls.keys() {
                        if h.0 == *target {
                            fx.closes.insert(h);
                        }
                    }
                }
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one invocation carries its site, certainty and argument context"
    )]
    fn call(
        &self,
        pass: &mut Pass<'_>,
        fx: &mut Effects,
        target: FunctionId,
        env: &Env,
        args: Option<&[Values]>,
        cert: Cert,
        span: Span,
        spawned: bool,
    ) {
        fx.edge(target, cert, span, spawned);
        // A callee of another unit invokes its own parameters; a closure it
        // returned invokes parameters of that returning call.
        let local = self.index.get(&target).copied();
        if let Some(i) = local {
            pass.deps.insert(i);
        } else {
            self.stages.borrow_mut().observe_owner(pass.body.id, target);
            if !self.foreign.contains_key(&target) {
                return;
            }
        }
        let holes = self.stage_call_holes(pass, target);
        for (h, hc) in holes {
            let c = cert.min(hc);
            let bound = if h.0 == target {
                args.and_then(|a| a.get(h.1 as usize))
            } else {
                env.get(&h)
            };
            match bound {
                Some(v) => {
                    self.invoke(pass, fx, v, None, c, span, spawned);
                    if v.unknown {
                        fx.closes.insert(h);
                    }
                }
                None if h.0 != target && Self::lexical(pass, h.0) => fx.hole(h, c),
                None => {
                    fx.closes.insert(h);
                }
            }
        }
    }

    /// Read the callable's shared owner table. The argument/environment
    /// substitution below remains common to local and imported invocations.
    fn stage_call_holes(&self, pass: &mut Pass<'_>, owner: FunctionId) -> Vec<(Hole, Cert)> {
        use owner_stages::{Hole as StageHole, Key, Read, Renaming};
        let table_owner = self
            .foreign
            .get(&owner)
            .and_then(|summary| summary.symbolic_owner)
            .unwrap_or(owner);
        let read = Read {
            table: Key {
                owner: table_owner,
                level: 0,
                residual: false,
            },
            assignment: BTreeMap::new(),
            frame: None,
            rename: Renaming::default(),
            cap: Certainty::Proven,
        };
        let answer = self.stages.borrow_mut().read_by(pass.body.id, &read);
        answer
            .holes
            .into_iter()
            .map(|(hole, mask)| {
                let hole = match hole {
                    StageHole::Param(argument) => (owner, argument),
                    StageHole::Capture(index) => {
                        let indexes = self.capture_indexes.borrow();
                        indexes.get(&owner).expect("local capture owner").holes[&index]
                    }
                    StageHole::Slot { .. } | StageHole::External(..) => {
                        unreachable!("call stage has only owner coordinates")
                    }
                };
                (
                    hole,
                    if mask.proven != 0 {
                        Cert::Proven
                    } else {
                        Cert::Bound
                    },
                )
            })
            .collect()
    }

    fn install_call_stage(&self, index: usize) {
        use owner_stages::{Expr, Hole as StageHole};
        let owner = self.bodies[index].id;
        let summary = &self.summaries[index];
        let mut call = Expr::default();
        call.calls.insert(
            owner,
            Judged {
                proven: Judged::BITS,
                ..Judged::default()
            },
        );
        for (&hole, &cert) in &summary.calls {
            let coordinate = if hole.0 == owner {
                StageHole::Param(hole.1)
            } else {
                StageHole::Capture(self.capture_slot(owner, hole))
            };
            let mut mask = Judged::default();
            mask.insert(
                Judged::BITS,
                if cert == Cert::Proven {
                    Certainty::Proven
                } else {
                    Certainty::Bound
                },
            );
            call.holes.insert(coordinate, mask);
        }
        self.stages.borrow_mut().update_call(owner, call);
    }

    fn stage_cert(mask: Judged) -> Cert {
        if mask.proven != 0 {
            Cert::Proven
        } else {
            Cert::Bound
        }
    }

    /// Convert a callable to a shared root. Captures are closed once; no
    /// returned closure or future invocation is expanded here.
    fn stage_values(
        &self,
        pass: &mut Pass<'_>,
        values: &Values,
    ) -> owner_stages::summaries::Returns {
        use owner_stages::summaries::Returns;
        use owner_stages::values::Value;
        use owner_stages::{Expr, Hole as StageHole};
        let mut result = Returns {
            unknown: values.unknown,
            ..Returns::default()
        };
        for (atom, cert) in values.atoms.values() {
            result.bound |= *cert == Cert::Bound;
            match atom {
                Atom::Stage(value) => {
                    result.insert(value.clone());
                }
                Atom::Closed(expr) => {
                    result.closed.get_or_insert_with(Expr::default).join(expr);
                }
                Atom::Hole((owner, argument)) => {
                    result
                        .parameters
                        .insert(StageHole::External(*owner, *argument));
                }
                Atom::Close(_) => result.unknown = true,
                Atom::Fn(target, env) => {
                    let owner = self
                        .foreign
                        .get(target)
                        .and_then(|s| s.symbolic_owner)
                        .unwrap_or(*target);
                    let mut captures = im::OrdMap::new();
                    if !self.index.contains_key(target) {
                        self.stages
                            .borrow_mut()
                            .observe_owner(pass.body.id, *target);
                    }
                    if let Some(&index) = self.index.get(target) {
                        pass.deps.insert(index);
                        for hole in &self.summaries[index].free {
                            let expr = if let Some(value) = env.get(hole) {
                                let value = self.stage_values(pass, value);
                                self.stages.borrow_mut().close_by(pass.body.id, &value)
                            } else {
                                Expr::parameter(StageHole::External(hole.0, hole.1))
                            };
                            captures.insert(
                                StageHole::Capture(self.capture_slot(*target, *hole)),
                                expr,
                            );
                        }
                    }
                    result.insert(Value::Head {
                        owner,
                        captures,
                        bound: *cert == Cert::Bound,
                    });
                }
            }
        }
        result
    }

    fn stage_result(&self, pass: &mut Pass<'_>, callee: &Values, args: &[Values]) -> Values {
        let callee = self.stage_values(pass, callee);
        let args: Vec<_> = args
            .iter()
            .map(|value| self.stage_values(pass, value))
            .collect();
        let returned = self
            .stages
            .borrow_mut()
            .result_union_by(pass.body.id, &callee, &args);
        let cert = if returned.bound {
            Cert::Bound
        } else {
            Cert::Proven
        };
        let mut result = Values {
            unknown: returned.unknown,
            ..Values::default()
        };
        for value in returned.values.into_values() {
            result.add(Atom::Stage(value), cert);
        }
        for hole in returned.parameters {
            if let owner_stages::Hole::External(owner, argument) = hole {
                result.add(Atom::Hole((owner, argument)), cert);
            } else {
                result.unknown = true;
            }
        }
        if let Some(closed) = returned.closed {
            result.add(Atom::Closed(closed), cert);
        }
        result
    }

    /// The function values a call can return, with the callee's parameters
    /// replaced by this call's arguments.
    fn result(&self, pass: &mut Pass<'_>, callee: &Values, args: &[Values]) -> Values {
        self.stage_result(pass, callee, args)
    }

    /// Evaluate one site, returning its result and whether every function
    /// value it invokes is known.
    fn site(
        &self,
        pass: &mut Pass<'_>,
        fx: &mut Effects,
        site: &Site,
        rets: &[Values],
        covered: &mut Vec<Span>,
    ) -> Values {
        let args: Vec<Values> = site
            .args
            .iter()
            .map(|op| self.value(pass, op, rets))
            .collect();
        let mut callbacks = true;
        let result = match &site.callee {
            Callee::Value(op) => {
                let v = self.value(pass, op, rets);
                // Arguments of a call through a function value are handed to
                // that value: `invoke` substitutes them into a known callee
                // and forwards them as a bound to a hole. Only an unknown
                // value leaves them to the value-flow fallback.
                callbacks = false;
                if !v.unknown {
                    for span in &site.arg_spans {
                        if self.indirect.contains(span) {
                            covered.push(*span);
                        }
                    }
                }
                self.invoke(
                    pass,
                    fx,
                    &v,
                    Some(&args),
                    Cert::Proven,
                    site.span,
                    site.spawned,
                );
                if !v.unknown {
                    covered.push(site.span);
                }
                self.result(pass, &v, &args)
            }
            Callee::Target(t) => {
                // A callee of another unit with a parameterized summary
                // receives its arguments here, as a local callee does.
                if self.foreign.contains_key(t) {
                    callbacks = false;
                    for span in &site.arg_spans {
                        if self.indirect.contains(span) {
                            covered.push(*span);
                        }
                    }
                }
                let v = Values::single(Atom::Fn(*t, Env::default()), Cert::Proven);
                self.invoke(
                    pass,
                    fx,
                    &v,
                    Some(&args),
                    Cert::Proven,
                    site.span,
                    site.spawned,
                );
                self.result(pass, &v, &args)
            }
            Callee::Dispatch { targets, .. } => {
                // One selectable body is exact; a union of several is a bound.
                let cert = if targets.len() >= 2 {
                    Cert::Bound
                } else {
                    Cert::Proven
                };
                let mut v = Values::default();
                for &t in targets {
                    v.add(Atom::Fn(t, Env::default()), cert);
                }
                self.invoke(
                    pass,
                    fx,
                    &v,
                    Some(&args),
                    Cert::Proven,
                    site.span,
                    site.spawned,
                );
                self.result(pass, &v, &args)
            }
            Callee::Opaque { .. } => Values::unknown(),
        };
        // Callbacks handed to a callee without a Willow body run at its call.
        for (arg, span) in args.iter().zip(&site.arg_spans) {
            if callbacks && self.indirect.contains(span) {
                self.invoke(pass, fx, arg, None, Cert::Proven, *span, site.spawned);
                if !arg.unknown {
                    covered.push(*span);
                }
            }
        }
        result
    }

    fn body(
        &self,
        i: usize,
        mut detail: Option<&mut BodyResult>,
        locks: &HashSet<Span>,
    ) -> (Summary, HashSet<usize>) {
        let body = &self.bodies[i];
        let previous_reads = self.stages.borrow_mut().begin_reader(body.id);
        let mut pass = Pass {
            body,
            deps: HashSet::new(),
        };
        let mut fx = Effects::default();
        let mut rets = Vec::with_capacity(body.sites.len());
        let mut covered = Vec::new();
        for site in &body.sites {
            let result = if detail.is_some() && locks.contains(&site.span) {
                let mut local = Effects::default();
                let mut local_covered = Vec::new();
                let result = self.site(&mut pass, &mut local, site, &rets, &mut local_covered);
                if let Some(detail) = detail.as_deref_mut()
                    && local_covered.contains(&site.span)
                        | matches!(site.callee, Callee::Target(_) | Callee::Dispatch { .. })
                {
                    detail.locks.insert(
                        site.span,
                        (
                            local.edges.clone(),
                            local.closes.clone(),
                            local.holes.clone(),
                            local.unknown,
                        ),
                    );
                }
                covered.extend(local_covered);
                fx.merge(local);
                result
            } else {
                self.site(&mut pass, &mut fx, site, &rets, &mut covered)
            };
            rets.push(result);
        }
        let mut summary = Summary {
            site_rets: Vec::new(),
            calls: std::mem::take(&mut fx.holes),
            rets: Values::default(),
            free: BTreeSet::new(),
        };
        let cap = if body.returns.len() >= 2 {
            Cert::Bound
        } else {
            Cert::Proven
        };
        for op in &body.returns {
            let v = self.value(&mut pass, op, &rets);
            summary.rets.join(&v, cap);
        }
        // Missing site slots already read as bottom. Canonicalize trailing
        // bottom slots so adding an unused scalar call does not change the
        // summary observed by every caller.
        while rets.last().is_some_and(|value| value == &Values::default()) {
            rets.pop();
        }
        summary.site_rets = rets;
        summary.rets.cap(cap);
        let own = body.id;
        summary.free = summary
            .calls
            .keys()
            .copied()
            .filter(|h| h.0 != own)
            .collect();
        summary.rets.free_holes(own, &mut summary.free);
        if let Some(detail) = detail {
            detail.unknown = fx.unknown;
            detail.edges = fx.edges;
            detail.closes = fx.closes;
            detail.covered = covered;
            for site in &body.sites {
                match &site.callee {
                    Callee::Target(t) => {
                        detail.targets.insert(*t);
                    }
                    Callee::Dispatch { superseded, .. } => {
                        detail.resolved.extend(superseded.iter().copied());
                    }
                    Callee::Opaque {
                        method: Some(method),
                    } => {
                        detail.poly.insert(method.clone());
                    }
                    _ => {}
                }
            }
        }
        self.stages
            .borrow_mut()
            .finish_reader(body.id, previous_reads);
        self.stages
            .borrow_mut()
            .replace_body_dependencies(body.id, pass.deps.iter().map(|&i| self.bodies[i].id));
        self.reads.borrow_mut().replace(
            body.id,
            pass.deps.iter().map(|&i| self.bodies[i].id).collect(),
        );
        (summary, pass.deps)
    }

    fn solve(&mut self) {
        let n = self.bodies.len();
        for i in 0..n {
            self.install_call_stage(i);
        }
        let mut queued = vec![true; n];
        let none = HashSet::new();
        // Discover reads at bottom, then visit dependencies before readers.
        // Source declaration order must not turn a forwarding chain into
        // repeated whole-chain propagation. Later reads still register below.
        let mut dependencies = Vec::with_capacity(n);
        for i in 0..n {
            self.work += self.bodies[i].sites.len() + 1;
            let (_, deps) = self.body(i, None, &none);
            let mut deps: Vec<_> = deps.into_iter().collect();
            deps.sort_unstable();
            dependencies.push(deps);
        }
        let body_ids: Vec<_> = self.bodies.iter().map(|body| body.id).collect();
        let order = self
            .stages
            .borrow_mut()
            .body_order(&body_ids, &dependencies);
        let mut queue: VecDeque<_> = order.into();
        while let Some(i) = queue.pop_front() {
            queued[i] = false;
            self.work += self.bodies[i].sites.len() + 1;
            let (summary, _) = self.body(i, None, &none);
            if Arc::make_mut(&mut self.summaries[i]).join(&summary) {
                publish_symbolic_stage(self, i);
                let reads = self.reads.borrow();
                for reader in reads.readers.get(&self.bodies[i].id).into_iter().flatten() {
                    let r = self.index[reader];
                    if !queued[r] {
                        queued[r] = true;
                        queue.push_back(r);
                    }
                }
            }
            // Table readers are independent of direct body-summary readers:
            // a nested stage can change while its owner's return shape does not.
            let invalidated = self.stages.borrow_mut().take_invalidated();
            for reader in invalidated {
                if let Some(&r) = self.index.get(&reader)
                    && !queued[r]
                {
                    queued[r] = true;
                    queue.push_back(r);
                }
            }
        }
    }
}

#[derive(Default)]
struct BodyResult {
    unknown: Option<Span>,
    edges: BTreeMap<FunctionId, Edge>,
    closes: BTreeSet<Hole>,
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
type LockBody = (
    BTreeMap<FunctionId, Edge>,
    BTreeSet<Hole>,
    BTreeMap<Hole, Cert>,
    Option<Span>,
);

/// The shared judgment graphs of one unit.
#[derive(Debug, Default)]
pub(crate) struct Judgment {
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
                    indirect: HashSet::new(),
                    local_target: &|id| id,
                    hierarchy: &hierarchy,
                    foreign: &|_| None,
                };
                let (bodies, _) = capture(&inputs, &CallGraph::default());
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
            id: owner,
            scope: vec![owner],
            returns: vec![],
            sites: vec![Site {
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
    proven: CallGraph,
    bound: CallGraph,
    open: CallGraph,
    closes: BTreeSet<Hole>,
}

impl Graphs {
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
        if cert == Cert::Proven {
            self.proven.merge(from, sites.clone());
        }
        self.bound.merge(from, sites.clone());
        self.open.merge(from, sites);
    }
    fn close(&mut self, from: FunctionId, h: Hole) {
        self.closes.insert(h);
        self.edge(from, close_node(h), Cert::Bound, None, false);
    }
}

impl Evaluator<'_> {
    /// Parameters a callee invokes; an edge that does not instantiate them
    /// closes them over their buckets (another unit's are unknown here).
    fn holes(&self, id: &FunctionId) -> Vec<Hole> {
        match self.index.get(id) {
            Some(&i) => self.summaries[i].calls.keys().copied().collect(),
            None => self
                .foreign
                .get(id)
                .map(|f| f.holes.iter().map(|&(j, _)| (*id, j)).collect())
                .unwrap_or_default(),
        }
    }
}

/// Callees of other units with a parameterized summary: one lookup per
/// distinct checked call target.
fn foreign_summaries(inputs: &Inputs<'_>) -> HashMap<FunctionId, Arc<ForeignSummary>> {
    let mut foreign = HashMap::new();
    let mut seen = HashSet::new();
    for &t in inputs.calls.values().flatten() {
        let t = (inputs.local_target)(t);
        if seen.insert(t)
            && let Some(summary) = (inputs.foreign)(t)
        {
            foreign.insert(t, summary);
        }
    }
    foreign
}

/// Build the shared judgment for one unit. Returns `None` when the unit has
/// no indirect calls or imported parameterized summaries (every graph equals
/// the checked call graph).
pub(crate) fn judge(
    inputs: &Inputs<'_>,
    declared: &CallGraph,
    refined: &CallGraph,
    indirect_calls: &[IndirectCall],
    buckets: &ParamBuckets,
    locks: &HashSet<Span>,
    cache: &mut Option<Arc<EvaluationCache>>,
) -> Option<Judgment> {
    let foreign = foreign_summaries(inputs);
    // A provider can return a callable without invoking one locally. Its
    // symbolic return must still be exported for callers in other units.
    let returns_callable = inputs.program.items.iter().any(|item| {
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
    });
    if inputs.indirect.is_empty() && foreign.is_empty() && !returns_callable {
        *cache = None;
        return None;
    }
    let (bodies, interfaces) = capture(inputs, declared);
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
    let mut g = Graphs::default();
    base_edges(&mut g, &eval, declared, &results, &interfaces);
    // Instantiated edges of every captured body.
    for (&id, r) in &results {
        g.touch(id);
        if let Some(span) = r.unknown {
            g.open.merge(
                id,
                CallSites {
                    has_unknown: true,
                    unknown_span: Some(span),
                    ..CallSites::default()
                },
            );
        }
        for (&t, e) in &r.edges {
            g.edge(id, t, e.cert, Some(e.span), e.spawned);
        }
        for &h in &r.closes {
            g.close(id, h);
        }
    }
    for (node, expr) in eval.stages.borrow().graph_expressions() {
        g.touch(node);
        if expr.bits.may() != 0 {
            g.open.merge(
                node,
                CallSites {
                    has_unknown: true,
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
                        ..CallSites::default()
                    },
                );
            }
            if mask.proven | mask.bound != 0 {
                g.edge(node, target, Evaluator::stage_cert(mask), None, false);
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
            g.close(node, h);
        }
    }
    // Lock-held sites judged with their own arguments in their body.
    let mut lock_nodes = HashMap::new();
    for r in results.values() {
        for (&span, (edges, closes, site_holes, unknown)) in &r.locks {
            let node = lock_node(span);
            lock_nodes.insert(span, node);
            g.touch(node);
            if let Some(span) = unknown {
                g.open.merge(
                    node,
                    CallSites {
                        has_unknown: true,
                        unknown_span: Some(*span),
                        ..CallSites::default()
                    },
                );
            }
            for (&t, e) in edges {
                g.edge(node, t, e.cert, Some(e.span), e.spawned);
            }
            for &h in closes.iter().chain(site_holes.keys()) {
                g.close(node, h);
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
    interfaces: &HashSet<FunctionId>,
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
                base.call_spans.remove(t);
            }
        }
        // Unresolved dispatch: a union of several bodies is a bound.
        let union = interfaces.contains(&id) && sites.targets.len() >= 2;
        let dispatch = |t: &FunctionId| {
            union
                || result.is_some_and(|r| {
                    !r.targets.contains(t)
                        && t.owner_type().is_some()
                        && r.poly.contains(&*t.name())
                })
        };
        let mut proven = base.clone();
        for t in &base.targets {
            if dispatch(t) {
                proven.targets.remove(t);
                proven.spawned_only.remove(t);
                proven.call_spans.remove(t);
            }
        }
        g.proven.merge(id, proven);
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
        g.open.merge(id, open);
        for t in &sites.targets {
            if superseded(t) {
                continue;
            }
            let instantiated = result.is_some_and(|r| r.edges.contains_key(t)) && !dispatch(t);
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
            ..Default::default()
        };
        sites
            .unsupported_initialization
            .insert(UnsupportedInitialization::IndirectCall);
        for call in &calls {
            sites.indirect_spans.entry(call.bit).or_insert(call.span);
            let bound = call.bound();
            sites.record_target(bound, call.spawned);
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
    let unknown_sites = || CallSites {
        has_unknown: true,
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
                if *unknown {
                    g.open.merge(node, unknown_sites());
                }
            }
            None => g.open.merge(node, unknown_sites()),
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
        if !holes.is_empty() || !summary.rets.atoms.is_empty() || summary.rets.unknown {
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
        let mut call = Expr::default();
        call.calls.insert(body.id, mask(Cert::Proven));
        for (&hole, &cert) in &summary.calls {
            call.holes.insert(coordinate(hole), mask(cert));
        }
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
