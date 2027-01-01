//! Storage equations are collected before offloading. A site has one slot
//! per role, shared by all of its writes and reads. Substitution happens
//! before selection, so first([row]) and [row][0] select the same origin.
mod payload_graph;
mod summary_solve;

mod demand;
use super::*;
use crate::semantic::intrinsics::StorageFlow;
use crate::semantic::type_checker::recovery_loans;
use crate::stdlib_schema::array_storage_flow;
use std::collections::HashSet;
use storage::ControlStream;

type Id = usize;
const UNKNOWN: Id = 0;
const PLAIN: Id = 1;

#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub(crate) enum Role {
    Any,
    All,
    Element,
    Key,
    Value,
    Payload(String, usize),
    Field(String),
    /// A projection through an acquired lock guard; physically the cell slot.
    GuardedCell,
}
// A solve owns one flat arena. Journal only the reachable subgraph,
// preserving both sharing and the distinction between equal allocations.
#[derive(Clone, Debug, Default, serde::Deserialize)]
pub(crate) struct Summary {
    pub root: Id,
    pub nodes: Arc<Vec<Node>>,
}

fn local(nodes: &[Node], root: Id) -> (Id, Vec<Node>) {
    let mut result = Vec::new();
    let id = append_nodes(nodes, root, &mut HashMap::new(), &mut result);
    (id, result)
}

#[cfg(test)]
thread_local! {
    pub(crate) static SUMMARY_VISITS:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
}

// Node numbers are local to the originating solve. A journal has one
// output namespace, populated in deterministic dependency order.
fn append_nodes(
    nodes: &[Node],
    root: Id,
    mapped: &mut HashMap<Id, Id>,
    result: &mut Vec<Node>,
) -> Id {
    let mut work = vec![(root, false)];
    while let Some((id, exit)) = work.pop() {
        if mapped.contains_key(&id) {
            continue;
        }
        if exit {
            #[cfg(test)]
            SUMMARY_VISITS.set(SUMMARY_VISITS.get() + 1);
            mapped.insert(id, result.len());
            result.push(nodes[id].map(|v| mapped[&v]));
        } else {
            work.push((id, true));
            nodes[id].each(|v| work.push((v, false)));
        }
    }
    mapped[&root]
}

pub(crate) fn some() -> Role {
    Role::Payload("Some".into(), 0)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) enum Node {
    Unknown,
    External,
    /// Deep ownership transferred into this body, rather than static storage.
    Acquired,
    Diverge,
    Plain,
    Named(Span),
    Parameter(usize),
    Join(Vec<Id>),
    Site(bool, Vec<(Role, Id)>),
    Select(Id, Role),
    Call(usize, Vec<Id>),
}

pub(crate) fn borrowed_lambda_parameters(
    params: &[LambdaParam],
    resolved: Option<&[Type]>,
) -> std::collections::BTreeMap<usize, Span> {
    params
        .iter()
        .enumerate()
        .filter_map(|(i, p)| {
            let ty = resolved.and_then(|types| types.get(i)).or(p.ty.as_ref());
            (!matches!(ty, Some(Type::Reference(_, true))) && ty.is_none_or(|ty| !scalar(ty)))
                .then_some((i, p.span))
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Pending {
    Call(String, Id, Vec<Id>),
    Allocation(String, Id, String, Vec<Id>),
    Object(String, Id, Vec<Id>),
    Variant(String, String, Id, Vec<Id>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Write {
    label: String,
    target: Id,
    slots: Vec<(Role, Id)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Payloads {
    // Storage purity alone says nothing about time, recovery, scheduling
    // or other inputs outside the caller's versioned memory.
    unstable: bool,
    scalar_result: bool,
    pub(super) actuals: HashMap<usize, Id>,
    nodes: Vec<Node>,
    pending: Vec<Pending>,
    call_sites: HashMap<Id, Span>,
    reference_calls: HashSet<Id>,
    capability_arguments: Vec<Id>,
    capability_opaque: bool,
    pub(super) capability_candidate: bool,
    // Explicit resolution evidence: the edge itself is only a panic marker.
    // Callback and storage effects remain in their own ordered operations.
    panic_only: HashSet<Id>,
    // Resolved enum constructors have immutable payload-slot identity.
    immutable_carriers: HashSet<Id>,
    literal_arguments: HashSet<(Span, usize)>,
    subscripts: Subscripts,
    steps: Vec<Step>,
    synchronized_writes: HashSet<Span>,
    borrowed_parameters: std::collections::BTreeMap<usize, Span>,
    lambda_steps: std::collections::BTreeMap<Id, (Id, Vec<Step>)>,
    lambda_spans: HashMap<Id, Vec<Span>>,
    arities: HashMap<Id, usize>,
    lambda_parameters: HashSet<Id>,
    lambda_borrows: HashMap<Id, std::collections::BTreeMap<usize, Span>>,
    lambda_inferred: HashMap<Id, std::collections::BTreeSet<usize>>,
    mutable_arguments: HashMap<Id, Vec<usize>>,
    // Scalar formals, current binding values and callable results can be
    // elided by the containment proof. Replay needs their lexical identity.
    ordered: HashMap<Id, Node>,
    callbacks: HashMap<Span, Vec<Step>>,
    indirect: HashMap<Id, (Id, Vec<Id>)>,
    observers_at: Vec<(Id, Id, Vec<Id>)>,
    display_inputs: HashMap<(Span, usize), (Id, Id)>,
    repeated: HashSet<Id>,
    unsupported: bool,
    exits: Vec<Id>,
    pub(super) observers: Vec<usize>,
    pub(super) writes: std::collections::BTreeMap<Span, Write>,
    mutations: HashMap<Span, (Id, Vec<Id>)>,
    assignments: Vec<(String, Id)>,
    invocations: Vec<ClosureCall>,
    error_exits: HashMap<Id, (Option<Id>, Span)>,
    lambda_returns: HashMap<Id, Type>,
    replacements: Vec<(usize, Id)>,

    initial: HashMap<Id, usize>,
    updates: HashMap<Id, Vec<(Role, Id)>>,
    pub(super) opaque: bool,
}

// Projection guards are checked against the declaration snapshot, including
// shadowing. A missing receiver never establishes a builtin operation.
pub(super) fn check_path<'a>(
    resolver: &mut ReceiverResolver<'a, '_>,
    receiver: &'a Arc<Receiver>,
    invocation: &Invocation,
) {
    use super::super::builtin_types::{self, BuiltinTypeId as B};
    let ty = resolver.resolve(receiver);
    match invocation {
        Invocation::ScalarResult(node) => {
            if *node > PLAIN && ty.is_some_and(|t| immutable(resolver, &t)) {
                if let Node::Select(base, role) = &resolver.payloads.nodes[*node] {
                    resolver
                        .payloads
                        .subscripts
                        .loads
                        .insert(*node, ScalarLoad::Projection(*base, role.clone()));
                }
                resolver.payloads.nodes[*node] = Node::Plain;
            }
        }
        Invocation::PayloadLeaf(node) => {
            if let Receiver::Parameter(name) = receiver.as_ref() {
                if let Some(&(slot, t)) = resolver.params.get(name.as_str()) {
                    if matches!(t, Type::Fn(..) | Type::Closure(..)) {
                        resolver.payloads.nodes[*node] = Node::Parameter(slot);
                        return;
                    }
                    if scalar(t) {
                        resolver.payloads.subscripts.scalars.insert(*node);
                        resolver
                            .payloads
                            .ordered
                            .insert(*node, Node::Parameter(slot));
                    }
                }
                if let Some(i) = resolver.decls.function_names.lookup(resolver.file, name) {
                    resolver.payloads.nodes[*node] = Node::Named(resolver.decls.functions[i].span);
                    return;
                }
            }
            if matches!(receiver.as_ref(), Receiver::Parameter(n) if n == "None")
                && !resolver.params.contains_key("None")
                && resolver
                    .decls
                    .function_names
                    .lookup(resolver.file, "None")
                    .is_none()
                && resolver
                    .decls
                    .class_names
                    .lookup(resolver.file, "None")
                    .is_none()
                && resolver
                    .decls
                    .enum_names
                    .lookup(resolver.file, "None")
                    .is_none()
                && resolver
                    .decls
                    .interface_names
                    .lookup(resolver.file, "None")
                    .is_none()
            {
                // No successful Some projection can come from this arm.
                resolver.payloads.nodes[*node] = Node::Site(false, vec![(some(), PLAIN)]);
            } else if let Some(t) = ty {
                if immutable(resolver, &t) {
                    resolver.payloads.nodes[*node] = Node::Plain;
                } else if let Some(i) = resolver.root(receiver) {
                    resolver.payloads.nodes[*node] = Node::Parameter(i);
                }
            }
        }
        Invocation::Projection { node, source, role } => {
            let Some(t) = ty else { return };
            let kind = builtin_types::resolve(&t).map(|r| r.id);
            let child = match role {
                Role::Element if kind == Some(B::Map) => {
                    let slots = [Role::Key, Role::Value]
                        .into_iter()
                        .enumerate()
                        .map(|(i, r)| {
                            let value = resolver.payloads.add(Node::Select(*source, r));
                            (Role::Payload("$tuple".into(), i), value)
                        })
                        .collect();
                    resolver.payloads.nodes[*node] = Node::Site(false, slots);
                    return;
                }
                Role::Element
                    if matches!(kind, Some(B::Array | B::FrozenArray))
                        && resolver.builtin_reader(&t, "len")
                        || matches!(*t, Type::FixedArray(..)) =>
                {
                    t.child(0)
                }
                Role::Key if resolver.builtin_reader(&t, "keys") => t.child(0),
                Role::Value if resolver.builtin_reader(&t, "get") => t.child(1),
                Role::Payload(v, 0)
                    if v == "Some"
                        && kind == Some(B::Option)
                        && resolver.builtin_reader(&t, "unwrap") =>
                {
                    t.child(0)
                }
                Role::Payload(v, 0)
                    if kind == Some(B::Result) && matches!(v.as_str(), "Ok" | "Err") =>
                {
                    t.child(usize::from(v == "Err"))
                }
                Role::Payload(v, _)
                    if resolver
                        .decls
                        .class_names
                        .lookup(resolver.file, v)
                        .is_some()
                        && resolver
                            .owner(&t, &resolver.decls.interface_names)
                            .is_some() =>
                {
                    resolver.payloads.nodes[*node] = Node::Join(vec![*source]);
                    return;
                }
                Role::Payload(v, i) if v == "$tuple" => t.child(*i),
                Role::Payload(v, i) => {
                    let (Type::Generic(n, _) | Type::Named(n)) = &*t else {
                        return;
                    };
                    let Some(id) = resolver.decls.enum_names.lookup(t.file(), n) else {
                        return;
                    };
                    if resolver
                        .decls
                        .variants
                        .get(&(id, v.as_str()))
                        .is_none_or(|p| *i >= p.len())
                    {
                        return;
                    }
                    None
                }
                Role::Field(_) => None,
                _ => return,
            };
            resolver.payloads.nodes[*node] = if child.is_some_and(|v| immutable(resolver, &v)) {
                if *role == Role::Element && resolver.payloads.subscripts.indices.contains_key(node)
                {
                    resolver
                        .payloads
                        .subscripts
                        .loads
                        .insert(*node, ScalarLoad::Projection(*source, role.clone()));
                }
                Node::Plain
            } else {
                Node::Select(*source, role.clone())
            };
        }
        _ => unreachable!("storage invocation"),
    }
}
fn immutable<'a>(resolver: &mut ReceiverResolver<'a, '_>, ty: &View<'a>) -> bool {
    use super::super::builtin_types::{self, BuiltinTypeId as B};
    if scalar(ty) {
        return true;
    }
    if !matches!(
        builtin_types::resolve(ty).map(|r| r.id),
        Some(B::FrozenArray | B::FrozenMap | B::Option | B::Result)
    ) {
        return false;
    }
    let id = resolver.types.id(ty, resolver.decls);
    resolver.types.immutable[id]
}

// All alternatives of a forwarding closure invoke the same lexical
// producer. Reuse its template, never its allocated result. Conditions
// and calls are still visited normally for effects and diagnostics.
pub(crate) fn forwarded_closure<T: Copy + Eq>(
    lambda: &LambdaExpr,
    mut resolve: impl FnMut(&str) -> Option<T>,
) -> Option<T> {
    let mut positions: HashMap<_, _> = lambda
        .params
        .iter()
        .enumerate()
        .map(|(i, p)| (p.name.as_str(), i))
        .collect();
    let tail = match &lambda.body {
        LambdaBody::Expr(e) => e.as_ref(),
        LambdaBody::Block(b) => {
            let (last, prefix) = b.stmts.split_last()?;
            for stmt in prefix {
                let Stmt::Let(local) = stmt else { return None };
                let ExprKind::Var { name } = &local.init.kind else {
                    return None;
                };
                if local.mutable {
                    return None;
                }
                let position = *positions.get(name.as_str())?;
                positions.insert(&local.name, position);
            }
            let Stmt::Return(ret) = last else { return None };
            ret.value.as_ref()?
        }
    };
    // Side-effecting conditions or early exits require the full template.
    let pure = |condition: &Expr| {
        AstWalk::new(AstEvent::Expr(condition)).all(|event| {
            if let AstEvent::Expr(e) = &event
                && let ExprKind::StaticCall { data } = &e.kind
            {
                return data.is_bare_member(e.span());
            }
            !matches!(
                event,
                AstEvent::Expr(Expr {
                    kind: ExprKind::TryPropagate { .. }
                        | ExprKind::Call { .. }
                        | ExprKind::MethodCall { .. }
                        | ExprKind::StaticCall { .. }
                        | ExprKind::New { .. },
                    ..
                }) | AstEvent::Stmt(_)
            )
        })
    };
    let mut stack = vec![tail];
    let mut callee = None;
    while let Some(e) = stack.pop() {
        match &e.kind {
            // Only eliminate an identity substitution. Reordered arguments,
            // references and captures must keep their own binding equations.
            ExprKind::Call { data }
                if data.spawn.is_none()
                    && data.args.len() == lambda.params.len()
                    && !positions.contains_key(data.callee.as_str()) && data.args.iter().enumerate().all(|(i,a)| {
                        matches!(a.mode, CallArgMode::Value)
                            && matches!(&a.expr.kind, ExprKind::Var {name} if positions.get(name.as_str())==Some(&i))
                    }) =>
            {
                let target=resolve(&data.callee)?;
                if callee.is_some_and(|prior| prior != target) {return None;}
                callee=Some(target);
            }
            ExprKind::Ternary { data } if pure(&data.condition) => {
                stack.extend([&data.then_expr, &data.else_expr]);
            }
            ExprKind::Match {data} if pure(&data.scrutinee) => {
                for arm in &data.arms {
                    if !arm.guard.is_empty() || matches!(arm.pattern,Pattern::Binding{..}|Pattern::ClassDowncast{..}|Pattern::EnumVariantTuple{..}) {return None}
                    match &arm.body {
                        MatchBody::Expr(value)=>stack.push(value),
                        MatchBody::Block(b)=>match b.stmts.as_slice(){
                            [Stmt::Return(s)]=>stack.push(s.value.as_ref()?),
                            [Stmt::Expr(s)]=>stack.push(&s.expr),
                            _=>return None
                        }
                    }
                }
            }
            _ => return None,
        }
    }
    callee
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ClosureCall {
    call: Id,
    body: std::ops::Range<Id>,
    args: Vec<Id>,
}

// Element containment remains weak. Only the evaluator needs the
// identity of the scalar that selected an element. Keep that evidence
// independent of Plain, which represents every scalar in containment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Subscript {
    Literal(i128),
    Float(u64),
    Constructor,
    Method(usize),
    Bool(bool),
    Char(char),
    Text(usize),
    EmptyArray,
    Wildcard,
    PatternSlot(usize),
    Binding(usize, Id),
    Value(Id),
    Observation(Id),
    Operation(usize),
    Evaluation(usize, Id),
    // A deterministic scalar whose control flow has no simpler value.
    Application(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Operator {
    Unary(std::mem::Discriminant<UnaryOp>),
    Binary(std::mem::Discriminant<BinOp>),
    ArrayItem,
    Argument,
    Index,
    Choice,
    Branches,
    MatchArm,
    Guard,
    Bind,
    PatternBody,
    Variant,
    Payload,
    Downcast,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ReadOwner {
    Variant,
    Builtin(crate::semantic::builtin_types::BuiltinTypeId),
    Scalar(std::mem::Discriminant<Type>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ScalarLoad {
    Projection(Id, Role),
    // The syntax walk precedes declaration resolution. Keep the unique
    // evaluation identity unless the resolver confirms the intrinsic.
    Read {
        operation: Option<(ReadOwner, usize)>,
        scalar: bool,
        operands: Subscript,
        temporary: bool,
        index_use: bool,
    },
}

// Constructors with the same operands can initialize different slots.
// Keep the declaration or the resolved collection operation in the key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Initializer {
    Array,
    Repeat,
    Map,
    Object(Id),
    Variant(usize),
    Choice,
    Fallback,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Subscripts {
    scalars: HashSet<Id>,
    outputs: Vec<Subscript>,
    // Operand bindings before storage-only forwarding and argument pruning.
    projected: HashMap<Id, (Id, Vec<Id>)>,
    actuals: HashMap<Id, Vec<(usize, Subscript)>>,
    // Retain the source identity of local stores through numbering only.
    // They have no caller access obligation in the published plan.
    local: HashSet<Span>,
    // A scalar store has no containment node for its value or index.
    // Keep those observations for ordered memory equality.
    writes: HashMap<Span, [Option<Subscript>; 2]>,
    // Containment joins elements. Scalar observations need the original
    // order, including constants that have no storage node.
    initializers: HashMap<Id, (Initializer, Vec<Subscript>)>,
    // Keep a scalar choice's original result node for content observers.
    choices: HashMap<usize, Id>,
    // Lexical, resolved scalar bodies. Operands are bound at invocation.
    readers: HashMap<Id, Reader>,
    lambda_results: HashMap<Id, Subscript>,
    indices: HashMap<Id, Subscript>,
    // Retain the read even if the containment solver erases its scalar result.
    loads: HashMap<Id, ScalarLoad>,
    operations: Vec<(Operator, [Subscript; 2])>,
    texts: HashMap<String, usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Reader {
    loads: Vec<(Id, Id, Role)>,
    result: Subscript,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScalarUse {
    Index,
    Stored,
    Controller,
    // A nested call already has a frame and its own actuals. Bind
    // the result once instead of walking the argument tree again.
    Summary,
}

enum SubscriptTask<'a> {
    Visit(&'a Expr),
    EnterArm(&'a Pattern),
    PatternPart(&'a Pattern),
    Number(Subscript),
    Array(&'a [Expr]),
    Read(Id, bool),
    Project(Id, bool),
    Joined(Id),
    Apply(Operator),
}

// A direct literal is private until the read. A saved array is a
// lexical value and must retain its independent storage identity.
fn read_operand(expr: &Expr) -> SubscriptTask<'_> {
    match &expr.kind {
        ExprKind::ArrayLiteral { elements } => SubscriptTask::Array(elements),
        _ => SubscriptTask::Visit(expr),
    }
}

// The receiver precedes all arguments, even for nested observations.
fn read_operands<'a>(pending: &mut Vec<SubscriptTask<'a>>, e: &'a Expr) -> SubscriptTask<'a> {
    use SubscriptTask::*;
    let (first, args) = match &e.kind {
        ExprKind::MethodCall { data } => (read_operand(&data.object), &data.args),
        ExprKind::Call { data } => (Number(Subscript::Constructor), &data.args),
        ExprKind::StaticCall { data } => (Number(Subscript::Constructor), &data.args),
        _ => unreachable!("expected a call"),
    };
    for arg in args.iter().rev() {
        pending.extend([Apply(Operator::Argument), read_operand(&arg.expr)]);
    }
    first
}

fn pattern_operand<'a>(
    pattern: &'a Pattern,
    pending: &mut Vec<SubscriptTask<'a>>,
    locals: &mut super::super::scopes::Scopes<Subscript>,
    position: &mut usize,
    text: &mut impl FnMut(&String) -> Subscript,
    combine: &mut impl FnMut(Operator, Subscript, Subscript) -> Subscript,
) -> Subscript {
    use SubscriptTask::*;
    match pattern {
        Pattern::Wildcard(..) => Subscript::Wildcard,
        Pattern::LiteralBool(v, ..) => Subscript::Bool(*v),
        Pattern::LiteralChar(v, ..) => Subscript::Char(*v),
        Pattern::LiteralString(v, ..) => text(v),
        Pattern::LiteralInt(v, ..) => Subscript::Literal(*v),
        Pattern::Binding { name, .. } => {
            *position += 1;
            let slot = Subscript::PatternSlot(*position);
            locals.insert(name.clone(), slot);
            slot
        }
        Pattern::EnumVariant {
            enum_name, variant, ..
        }
        | Pattern::EnumVariantTuple {
            enum_name, variant, ..
        } => {
            for field in pattern.fields().iter().rev() {
                pending.extend([Apply(Operator::Payload), PatternPart(field)]);
            }
            combine(Operator::Variant, text(enum_name), text(variant))
        }
        Pattern::ClassDowncast {
            class_name,
            binding,
            ..
        } => {
            *position += 1;
            let slot = Subscript::PatternSlot(*position);
            if binding != "_" {
                locals.insert(binding.clone(), slot);
            }
            combine(Operator::Downcast, text(class_name), slot)
        }
    }
}

fn subscript_arms<'a>(
    pending: &mut Vec<SubscriptTask<'a>>,
    arms: &'a [MatchArm],
    result: Id,
    controller: bool,
) -> bool {
    use SubscriptTask::*;
    // Fold an ordered list of (pattern, guards, body) onto
    // the scrutinee. Never look up an arm-local binding in
    // the surrounding scope after its arm has ended.
    // Use the same outer choice as a conditional. Keep the scrutinee
    // outside the list so a nested match cannot extend its parent's arms.
    // A lone binding may be the result itself. Its slot is meaningful
    // only with the scrutinee and pattern that introduce it.
    let choice = arms.len() > 1
        || arms
            .first()
            .is_some_and(|arm| matches!(arm.pattern, Pattern::Wildcard(..)));
    if choice {
        pending.extend([Joined(result), Apply(Operator::Choice)]);
    }
    let complete = arms.iter().enumerate().rev().all(|(ordinal, arm)| {
        let body = match &arm.body {
            MatchBody::Expr(v) => v,
            MatchBody::Block(b) => match b.stmts.as_slice() {
                [Stmt::Expr(s)] => &s.expr,
                _ => return false,
            },
        };
        pending.extend([
            Apply(Operator::MatchArm),
            Apply(Operator::PatternBody),
            if controller {
                Number(Subscript::PatternSlot(ordinal))
            } else {
                Visit(body)
            },
        ]);
        for guard in arm.guard.iter().rev() {
            // Evaluate the scrutinee in the old environment. A successful
            // pattern extends this arm for subsequent guards and the body.
            pending.push(Apply(Operator::Guard));
            if let Some(pattern) = guard.pattern() {
                pending.extend([Apply(Operator::Bind), PatternPart(pattern)]);
            }
            pending.push(Visit(guard.expr()));
        }
        pending.push(EnterArm(&arm.pattern));
        true
    });
    if choice {
        pending.push(Number(Subscript::Constructor));
    }
    complete
}
fn literal_receiver(mut e: &Expr) -> bool {
    while let ExprKind::Index { array, .. } = &e.kind {
        e = array;
    }
    matches!(e.kind, ExprKind::ArrayLiteral { .. })
}

type Bindings = super::super::scopes::Scopes<(Id, Option<Subscript>)>;

#[derive(Default)]
struct Origins {
    closures: HashMap<Id, Id>,
    cells: HashMap<Id, Cell>,
    starts: Vec<Id>,
    call_marks: Vec<(usize, usize)>,
    targets: HashMap<ExprId, String>,
    values: HashMap<ExprId, Id>,
    evaluations: std::cell::RefCell<HashMap<ExprId, usize>>,
    selections: HashMap<(Id, Role, usize, Option<Subscript>), Id>,
    field_version: usize,
}

#[derive(Clone, Copy)]
enum Cell {
    Local(Id),
    Protected(Id),
}

pub(crate) mod order;
pub(super) use order::join_orders;
#[cfg(test)]
pub(crate) use order::{FORWARD_BINDINGS, JOURNAL_BODIES};
#[cfg(test)]
pub(crate) use order::{LEXICAL_WRITES, WITHOUT_PROOFS};
pub(crate) use order::{Plan, Step, located_fingerprint, method_fingerprint};

#[derive(Default)]
struct Controls {
    scope_marks: Vec<usize>,
    deferred: Vec<Vec<Step>>,
    registration: Vec<(Option<ExprId>, usize)>,
    // Per open defer: its closure depth and whether its body, including
    // nested defers but not lambdas, calls a `recover` that no local binding
    // shadows (as `defer_body_contains_recover` lowers it). Declarations,
    // imports and formals named `recover` are resolved per body later.
    recovering: Vec<(usize, bool)>,
    arms: HashMap<PatternId, (usize, usize)>,
    guards: HashSet<ExprId>,
    cases: HashMap<BodyId, (usize, usize)>,
    loops: usize,
    blocks: HashMap<BodyId, storage::Boundary>,
    branches: HashMap<ExprId, storage::Boundary>,
}

// Keep expression evaluation order in sync with select and output lowering.
fn plan_operands<'a>(
    e: &'a Expr,
    walk: &mut AstWalk<'a>,
    display_sites: &HashSet<Span>,
    display_args: &mut HashMap<ExprId, (Span, usize)>,
    joins: &mut HashMap<*const u8, (Option<ExprId>, bool)>,
) {
    if display_sites.contains(&e.span()) {
        let args: &[CallArg] = match &e.kind {
            ExprKind::Call { data } => &data.args,
            ExprKind::StaticCall { data } => &data.args,
            _ => &[],
        };
        for (i, a) in args.iter().enumerate() {
            display_args.insert(a.expr.id(), (e.span(), i));
        }
    }
    if let ExprKind::Select { data } = &e.kind {
        // All readiness expressions execute before choosing one body.
        walk.skip_children();
        walk.push(AstEvent::ExitExpr(e));
        for case in data.cases.iter().rev() {
            walk.push(AstEvent::ExitScope);
            walk.push(AstEvent::Block(&case.body));
            match &case.kind {
                SelectCaseKind::Join {
                    task,
                    binding,
                    cancel_aware,
                } => {
                    joins.insert(binding.as_ptr(), (Some(task.id()), *cancel_aware));
                    walk.push(AstEvent::Bind(binding));
                }
                SelectCaseKind::Recv {
                    binding,
                    closed_aware,
                    ..
                } => {
                    joins.insert(binding.as_ptr(), (None, *closed_aware));
                    walk.push(AstEvent::Bind(binding));
                }
                _ => {}
            }
            walk.push(AstEvent::EnterScope);
        }
        for case in data.cases.iter().rev() {
            if let SelectCaseKind::Send { value, .. } = &case.kind {
                walk.push(AstEvent::Expr(value));
            }
            if let Some(operand) = case.kind.readiness_operand() {
                walk.push(AstEvent::Expr(operand));
            }
        }
    }
}

fn bind_pattern(
    flow: &mut Origins,
    raw: &mut Raw,
    paths: &HashMap<ExprId, Arc<Receiver>>,
    p: &Pattern,
    base: &Expr,
    bindings: &mut HashMap<String, Id>,
) {
    let mut work = vec![(p, flow.value(base), paths.get(&base.id()).cloned())];
    while let Some((part, src, path)) = work.pop() {
        match part {
            Pattern::Binding { name, .. } => {
                bindings.insert(name.clone(), src);
            }
            Pattern::ClassDowncast {
                class_name,
                binding,
                ..
            } if binding != "_" => {
                let v = flow.select(
                    raw,
                    src,
                    path.as_ref(),
                    Role::Payload(class_name.clone(), 0),
                    None,
                );
                bindings.insert(binding.clone(), v);
            }
            Pattern::EnumVariantTuple {
                variant, fields, ..
            } => {
                for (i, field) in fields.iter().enumerate() {
                    let v = flow.select(
                        raw,
                        src,
                        path.as_ref(),
                        Role::Payload(variant.clone(), i),
                        None,
                    );
                    let next = path
                        .as_ref()
                        .map(|p| Arc::new(Receiver::Payload(p.clone(), variant.clone(), i)));
                    work.push((field, v, next));
                }
            }
            _ => {}
        }
    }
}
fn exits_in_arms(expr: &Expr) -> bool {
    matches!(&expr.kind, ExprKind::Match { data } if !data.arms.is_empty() &&
        data.arms.iter().all(|arm| matches!(&arm.body, MatchBody::Block(b)
            if matches!(b.stmts.last(), Some(Stmt::Return(_))))))
}

fn record_select_sends<'a>(
    event: &AstEvent<'a>,
    sends: &mut HashMap<BodyId, (&'a Expr, &'a Expr, Span)>,
    flow: &mut Origins,
    paths: &HashMap<ExprId, Arc<Receiver>>,
    raw: &mut Raw,
) {
    match *event {
        AstEvent::Expr(e) => {
            if let ExprKind::Select { data } = &e.kind {
                for case in &data.cases {
                    if let SelectCaseKind::Send { channel, value } = &case.kind {
                        sends.insert(
                            case.body.id,
                            (channel, value, channel.span().to(value.span())),
                        );
                    }
                }
            }
        }
        AstEvent::Block(block) => {
            if let Some((channel, value, span)) = sends.remove(&block.id) {
                // Readiness operands have all been evaluated. Controls has
                // entered this arm, so only its selected transfer is replayed.
                let id = raw.payloads.add(Node::Unknown);
                raw.payloads.call_sites.insert(id, span);
                raw.payloads.steps.push(Step::Eval(id));
                flow.field_version += 1;
                if let Some(path) = paths.get(&channel.id()) {
                    raw.receivers.push((
                        path.clone(),
                        Invocation::Method(
                            MethodSpelling::fixed(crate::semantic::intrinsics::MethodName::Send),
                            span,
                        ),
                    ));
                    raw.receivers.push((
                        path.clone(),
                        Invocation::Producer {
                            method: "send".into(),
                            kind: Some(crate::semantic::intrinsics::MethodName::Send),
                            node: id,
                            args: vec![flow.value(value), flow.value(channel)],
                            direct: false,
                        },
                    ));
                } else {
                    raw.payloads.opaque = true;
                }
            }
        }
        _ => {}
    }
}

pub(super) fn collect(
    body: &Block,
    assigned: &HashSet<Span>,
    indexed: bool,
    paths: &HashMap<ExprId, Arc<Receiver>>,
    targets: HashMap<ExprId, String>,
    raw: &mut Raw,
) {
    let mut binding_id = 0;
    let mut flow = Origins {
        targets,
        ..Default::default()
    };
    let mut scopes = super::super::scopes::Scopes::with_frame([]);
    let mut patterns = HashMap::new();
    let mut iterables = HashMap::new();
    let mut bindings = HashMap::new();
    raw.payloads.nodes.extend([Node::Unknown, Node::Plain]);
    let mut controls = Controls::default();
    let display_sites: HashSet<_> = raw.calls.iter().map(|c| c.2).collect();
    use storage::Boundary as B;
    let mut display_args = HashMap::new();
    let mut joins = HashMap::new();
    let mut sends = HashMap::new();
    let mut walk = AstWalk::new(AstEvent::Block(body));
    while let Some(event) = walk.next() {
        #[cfg(test)]
        FRESH_RETURN_EVENTS.set(FRESH_RETURN_EVENTS.get() + 1);
        controls.record(&event, &mut flow, raw);
        record_select_sends(&event, &mut sends, &mut flow, paths, raw);
        controls.direct_recover(&event, flow.starts.len(), || {
            scopes.get("recover").is_none()
        });
        if let AstEvent::Expr(e) = event {
            raw.payloads.capability_opaque |= e.spawn_keyword().is_some();
            plan_operands(e, &mut walk, &display_sites, &mut display_args, &mut joins);
        }
        match event {
            AstEvent::Lambda(lambda) => flow.begin_lambda(lambda, raw, &mut bindings),
            AstEvent::Stmt(Stmt::For(stmt)) => {
                iterables.insert(stmt.iterable.id(), stmt.name.as_str());
            }
            AstEvent::EnterScope => scopes.push(),
            AstEvent::ExitScope => scopes.pop(),
            AstEvent::LockBinding(b) => {
                // Bind the place, not a snapshot. An alias of x takes its
                // current value, whereas a subsequent use of x reloads it.
                let binding = raw.payloads.add(Node::Unknown);
                flow.cells
                    .insert(binding, Cell::Protected(flow.value(b.target)));
                scopes.insert(b.name.to_owned(), (binding, None));
            }
            AstEvent::Stmt(stmt @ Stmt::Let(b)) => {
                // Install the value and its identity together on exit. In
                // particular, let j=j must read the outer j before shadowing.
                walk.skip_children();
                walk.push(AstEvent::ExitStmt(stmt));
                walk.push(AstEvent::Expr(&b.init));
            }
            AstEvent::Bind(name) => {
                let value = if let Some((task, wrapped)) = joins.remove(&name.as_ptr()) {
                    let task = task.map(|id| flow.values.get(&id).copied().unwrap_or(UNKNOWN));
                    raw.payloads.readiness_result(task, wrapped)
                } else {
                    bindings.remove(name).unwrap_or(UNKNOWN)
                };
                binding_id += 1;
                scopes.insert(
                    name.to_owned(),
                    (value, Some(Subscript::Binding(binding_id, value))),
                )
            }
            AstEvent::ExitStmt(Stmt::Let(b)) => {
                let mut value = flow.value(&b.init);
                let key = if assigned.contains(&b.span) {
                    let cell = raw
                        .payloads
                        .add(Node::Site(controls.loops > 0, vec![(Role::cell(), value)]));
                    value = raw.payloads.add(Node::Join(vec![value]));
                    flow.cells.insert(value, Cell::Local(cell));
                    None
                } else {
                    (indexed || flow.summary_operand(&scopes, &b.init)).then(|| {
                        let usage = if indexed {
                            ScalarUse::Stored
                        } else {
                            ScalarUse::Summary
                        };
                        flow.subscript(&scopes, &mut raw.payloads.subscripts, &b.init, usage)
                    })
                };
                scopes.insert(b.name.clone(), (value, key));
            }
            AstEvent::ExitStmt(Stmt::Assign(a)) => {
                flow.assign(&mut raw.payloads, &scopes, a);
            }
            AstEvent::ExitStmt(
                stmt @ (Stmt::IndexAssign(_) | Stmt::FieldAssign(_) | Stmt::StaticFieldAssign(_)),
            ) => {
                flow.member_store(&scopes, &mut raw.payloads, stmt);
            }
            AstEvent::ExitStmt(Stmt::Return(ret)) => {
                if flow.starts.is_empty()
                    && let Some(expr) = &ret.value
                {
                    flow.result(&scopes, &mut raw.payloads, expr);
                }
                raw.payloads.exit(
                    flow.starts.last().copied(),
                    ret.value.as_ref().map_or(UNKNOWN, |v| flow.value(v)),
                );
            }
            AstEvent::ExitStmt(stmt @ Stmt::Expr(s))
                if body
                    .stmts
                    .last()
                    .is_some_and(|last| std::ptr::eq(last, stmt)) =>
            {
                // A match whose arms all return has no additional tail
                // value. Each return was recorded in its own lexical scope.
                if !exits_in_arms(&s.expr) {
                    flow.result(&scopes, &mut raw.payloads, &s.expr);
                    raw.payloads.tail_exit(flow.value(&s.expr));
                }
            }
            AstEvent::Expr(e) if let ExprKind::Match { data } = &e.kind => {
                for arm in &data.arms {
                    patterns.insert(arm.pattern.id(), data.scrutinee.as_ref());
                    for guard in &arm.guard {
                        if let Some(pattern) = guard.pattern() {
                            patterns.insert(pattern.id(), guard.expr());
                        }
                    }
                }
            }
            AstEvent::Pattern(p) => {
                if let Some(base) = patterns.remove(&p.id()) {
                    bind_pattern(&mut flow, raw, paths, p, base, &mut bindings);
                }
            }
            AstEvent::ExitExpr(e) => {
                let potential_call = Step::uses_callee_edges(e)
                    && matches!(raw.payloads.steps.last(), Some(Step::Control(B::Panic)));
                let edge = raw.payloads.steps.len();
                let start = raw.payloads.nodes.len();
                let value = expression(&mut flow, raw, paths, &scopes, e);
                if let ExprKind::Select { data } = &e.kind {
                    for case in &data.cases {
                        if let SelectCaseKind::Send { channel, .. }
                        | SelectCaseKind::Recv { channel, .. } = &case.kind
                        {
                            let receiver = flow.value(channel);
                            raw.payloads.require_receiver(receiver);
                        }
                    }
                }

                raw.payloads.unstable |= e.spawn_keyword().is_some()
                    || matches!(
                        e.kind,
                        ExprKind::Select { .. }
                            | ExprKind::StaticField { .. }
                            | ExprKind::Print { .. }
                    );
                if matches!(e.kind, ExprKind::TryPropagate { .. }) {
                    // Resolve the conversion with other implicit calls. Its
                    // expansion is confined to the returning arm.
                    if value > PLAIN {
                        let marker = raw.payloads.add(Node::Plain);
                        raw.payloads.call_sites.insert(marker, e.span());
                        raw.payloads.steps.push(Step::Eval(marker));
                    }
                    Step::propagation_exit(&mut raw.payloads.steps);
                    flow.field_version += 1;
                }
                let call = raw.payloads.record_call(e, value, &flow, &scopes);
                if potential_call {
                    raw.payloads.steps[edge - 1] = Step::CallEdge(value);
                }
                if controls.loops > 0 && value >= start {
                    raw.payloads.repeated.insert(value);
                }
                let joins = raw.payloads.finish_expression(e, call, value);
                if let Some(key) = display_args.remove(&e.id()) {
                    let observer = raw.payloads.add(Node::Plain);
                    raw.payloads.display_inputs.insert(key, (value, observer));
                    raw.payloads.steps.push(Step::Eval(observer));
                    flow.field_version += 1;
                }
                if controls.guards.remove(&e.id()) {
                    raw.payloads.steps.push(Step::Control(B::Guard));
                    flow.field_version += 1;
                }
                if call || joins > 0 {
                    flow.field_version += 1;
                }
                if call && value > PLAIN {
                    raw.payloads.call_sites.insert(value, e.span());
                }
                if let Some(name) = iterables.remove(&e.id()) {
                    bindings.insert(
                        name.to_owned(),
                        flow.select(raw, value, paths.get(&e.id()), Role::Element, None),
                    );
                }
                flow.values.insert(e.id(), value);
            }
            _ => {}
        }
    }
    connect_actuals(&flow, paths, raw);
}

fn connect_actuals(flow: &Origins, paths: &HashMap<ExprId, Arc<Receiver>>, raw: &mut Raw) {
    // Associate symbolic use sites with the very same value equations
    // used for returns. Arc identities are local to this collection pass.
    let by_path: HashMap<_, _> = paths
        .iter()
        .filter_map(|(id, p)| Some((Arc::as_ptr(p), *flow.values.get(id)?)))
        .collect();
    for (pos, (path, inv)) in raw.receivers.iter().enumerate() {
        if matches!(
            inv,
            Invocation::Display(_) | Invocation::MethodArgument | Invocation::Method(..)
        ) && !matches!(path.as_ref(), Receiver::Parameter(_))
            && let Some(&v) = by_path.get(&Arc::as_ptr(path))
            && v > PLAIN
        {
            raw.payloads.actuals.insert(pos, v);
        }
    }
    raw.effect.fresh_container = !raw.payloads.exits.is_empty()
        && raw
            .payloads
            .exits
            .iter()
            .all(|&i| matches!(raw.payloads.nodes[i], Node::Site(..)));
}

fn choice(flow: &Origins, raw: &mut Raw, scopes: &Bindings, e: &Expr) -> Id {
    let (controller, arms) = match &e.kind {
        ExprKind::Ternary { data } => (
            &data.condition,
            vec![flow.value(&data.then_expr), flow.value(&data.else_expr)],
        ),
        ExprKind::Match { data } => (
            e,
            data.arms
                .iter()
                .filter_map(|arm| match &arm.body {
                    MatchBody::Expr(e) => Some(flow.value(e)),
                    MatchBody::Block(b) => match b.stmts.last() {
                        Some(Stmt::Expr(s)) => Some(flow.value(&s.expr)),
                        Some(Stmt::Return(_) | Stmt::Break(_) | Stmt::Continue(_)) => None,
                        _ => Some(UNKNOWN),
                    },
                })
                .collect(),
        ),
        _ => unreachable!(),
    };
    let choice = arms.len() > 1 && arms.iter().all(|&v| v > PLAIN);
    let id = raw.payloads.join(arms);
    if choice && let Node::Join(arms) = &raw.payloads.nodes[id] {
        // Match controllers include the ordered patterns and guards.
        // Body values come from the already evaluated arm ports.
        let keys = &mut raw.payloads.subscripts;
        let control = flow.subscript(
            scopes,
            keys,
            controller,
            if controller.id() == e.id() {
                ScalarUse::Controller
            } else {
                ScalarUse::Stored
            },
        );
        let mut items = Vec::with_capacity(arms.len() + 1);
        items.push(control);
        items.extend(arms.iter().copied().map(Subscript::Value));
        keys.initializers.insert(id, (Initializer::Choice, items));
    }
    id
}

fn expression(
    flow: &mut Origins,
    raw: &mut Raw,
    paths: &HashMap<ExprId, Arc<Receiver>>,
    scopes: &Bindings,
    e: &Expr,
) -> Id {
    match &e.kind {
        ExprKind::Var { name } if let Some(&(id, _)) = scopes.get(name) => {
            flow.read(raw, id, paths.get(&e.id()))
        }
        ExprKind::StaticField { .. } => raw.payloads.add(Node::External),
        ExprKind::Integer { .. }
        | ExprKind::Bool { .. }
        | ExprKind::String { .. }
        | ExprKind::Float { .. }
        | ExprKind::Char { .. }
        | ExprKind::Unary { .. }
        | ExprKind::Binary { .. } => PLAIN,
        ExprKind::ArrayLiteral { elements } => {
            flow.array_literal(&mut raw.payloads, scopes, elements)
        }
        ExprKind::Ternary { .. } | ExprKind::Match { .. } => choice(flow, raw, scopes, e),
        ExprKind::Index { array, index } => {
            let key = flow.subscript(
                scopes,
                &mut raw.payloads.subscripts,
                index,
                ScalarUse::Index,
            );
            let id = flow.select(
                raw,
                flow.value(array),
                paths.get(&array.id()),
                Role::Element,
                Some(key),
            );
            if id > PLAIN {
                raw.payloads.subscripts.indices.insert(id, key);
                // A literal already supplied its storage selection. Resolve
                // the element type too so a scalar load can use its contents.
                if matches!(raw.payloads.nodes[id], Node::Select(..))
                    && let Some(path) = paths.get(&e.id())
                {
                    raw.receivers
                        .push((path.clone(), Invocation::ScalarResult(id)));
                }
            }
            id
        }
        ExprKind::FieldAccess { object, field, .. } => {
            let id = flow.select(
                raw,
                flow.value(object),
                paths.get(&object.id()),
                Role::Field(field.clone()),
                None,
            );
            if let Some(path) = paths.get(&e.id()) {
                raw.receivers
                    .push((path.clone(), Invocation::ScalarResult(id)));
            }
            id
        }
        ExprKind::New { data } => {
            let id = raw.payloads.add(Node::Unknown);

            raw.payloads.pending.push(Pending::Object(
                data.class_name.clone(),
                id,
                data.args.iter().map(|a| flow.value(&a.expr)).collect(),
            ));
            id
        }
        ExprKind::StaticCall { data }
            if data.spawn.is_none()
                && let Some(storage) = array_storage_flow(&data.method, data.args.len(), true) =>
        {
            let seed = if let StorageFlow::ArgumentToResult(i) = storage {
                vec![flow.value(&data.args[i].expr)]
            } else {
                Vec::new()
            };
            let id = raw.payloads.site(Role::Element, seed);
            let key = raw.payloads.add(Node::Join(Vec::new()));
            let value = raw.payloads.add(Node::Join(Vec::new()));
            if let Node::Site(_, slots) = &mut raw.payloads.nodes[id] {
                slots.extend([(Role::Key, key), (Role::Value, value)]);
            }
            raw.receivers.push((
                Arc::new(Receiver::Declared(Type::Named(data.class.clone()))),
                Invocation::Producer {
                    method: data.method.clone(),
                    kind: None,
                    node: id,
                    args: data.args.iter().map(|a| flow.value(&a.expr)).collect(),
                    direct: true,
                },
            ));
            raw.payloads.pending.push(Pending::Allocation(
                data.class.clone(),
                id,
                data.method.clone(),
                data.args.iter().map(|a| flow.value(&a.expr)).collect(),
            ));
            id
        }
        ExprKind::StaticCall { data } => {
            let id = raw.payloads.add(Node::Unknown);
            raw.receivers.push((
                Arc::new(Receiver::Declared(Type::Named(data.class.clone()))),
                Invocation::Producer {
                    method: data.method.clone(),
                    kind: None,
                    node: id,
                    args: data.args.iter().map(|a| flow.value(&a.expr)).collect(),
                    direct: true,
                },
            ));
            raw.payloads.pending.push(Pending::Variant(
                data.class.clone(),
                data.method.clone(),
                id,
                data.args.iter().map(|a| flow.value(&a.expr)).collect(),
            ));
            id
        }
        ExprKind::Call { data }
            if scopes.get(&data.callee).is_none() || flow.targets.contains_key(&e.id()) =>
        {
            let id = raw.payloads.add(Node::Unknown);

            raw.payloads.pending.push(Pending::Call(
                flow.targets
                    .remove(&e.id())
                    .unwrap_or_else(|| data.callee.clone()),
                id,
                data.args.iter().map(|a| flow.value(&a.expr)).collect(),
            ));
            id
        }
        ExprKind::TryPropagate { expr } => {
            // Resolve both the continuing projection and implicit return
            // from the same checked wrapper.
            let Some(path) = paths.get(&expr.id()) else {
                raw.payloads.opaque = true;
                return UNKNOWN;
            };
            let id = raw.payloads.add(Node::Unknown);
            raw.payloads
                .error_exits
                .insert(id, (flow.starts.last().copied(), e.span()));
            raw.receivers.push((
                path.clone(),
                Invocation::Producer {
                    method: "?".into(),
                    kind: None,
                    node: id,
                    args: vec![flow.value(expr)],
                    direct: false,
                },
            ));
            id
        }
        ExprKind::MethodCall { data } => method_value(flow, raw, paths, scopes, data, e.span()),
        ExprKind::Lambda { data } => {
            let value = closure_value(flow, raw, scopes, data);
            raw.payloads
                .lambda_spans
                .entry(value)
                .or_default()
                .push(e.span());
            value
        }
        ExprKind::Call { data }
            if let Some((id, _)) = scopes.get(&data.callee)
                && let Some(&start) = flow.closures.get(id) =>
        {
            let call = raw.payloads.add(Node::Unknown);
            raw.payloads.invocations.push(ClosureCall {
                call,
                body: start..*id,
                args: data.args.iter().map(|a| flow.value(&a.expr)).collect(),
            });
            call
        }
        ExprKind::Call { data } => {
            let binding = scopes.get(&data.callee).map(|b| b.0).unwrap_or(UNKNOWN);
            let target = flow.read(raw, binding, None);
            let id = raw.payloads.add(Node::Unknown);
            raw.payloads.indirect.insert(
                id,
                (
                    target,
                    data.args.iter().map(|a| flow.value(&a.expr)).collect(),
                ),
            );
            if let Some(Receiver::Local(_, _, path)) = paths.get(&e.id()).map(|p| p.as_ref())
                && let Receiver::Invoke(callee) = path.as_ref()
            {
                raw.receivers
                    .push((callee.clone(), Invocation::Callable(id)));
            }
            id
        }
        _ => leaf(raw, paths, e),
    }
}

fn closure_value(flow: &mut Origins, raw: &mut Raw, scopes: &Bindings, data: &LambdaExpr) -> Id {
    let start = flow.starts.pop().expect("entered closure");
    let (mark, at) = flow.call_marks.pop().expect("closure invocation mark");
    let steps = raw.payloads.steps.split_off(at);
    flow.field_version += 1;
    if let Some(id) = forwarded_closure(data, |name| scopes.get(name).map(|b| b.0))
        && flow.closures.contains_key(&id)
    {
        raw.payloads.invocations.truncate(mark);
        return id;
    }
    if let LambdaBody::Expr(body) = &data.body {
        raw.payloads.exit(Some(start), flow.value(body));
    }
    let id = raw.payloads.add(Node::Unknown);
    if let LambdaBody::Expr(body) = &data.body
        && data.params.is_empty()
    {
        let keys = &mut raw.payloads.subscripts;
        let result = flow.subscript(scopes, keys, body, ScalarUse::Stored);
        keys.lambda_results.insert(id, result);
    }
    raw.payloads.lambda_steps.insert(id, (start, steps));
    raw.payloads.arities.insert(id, data.params.len());
    raw.payloads
        .lambda_borrows
        .insert(id, borrowed_lambda_parameters(&data.params, None));
    raw.payloads.lambda_inferred.insert(
        id,
        data.params
            .iter()
            .enumerate()
            .filter_map(|(i, p)| p.ty.is_none().then_some(i))
            .collect(),
    );
    flow.closures.insert(id, start);
    id
}

fn method_value(
    flow: &mut Origins,
    raw: &mut Raw,
    paths: &HashMap<ExprId, Arc<Receiver>>,
    scopes: &Bindings,
    data: &MethodCallExpr,
    span: Span,
) -> Id {
    let base = flow.value(&data.object);
    let path = paths.get(&data.object.id());
    let method = data.method.as_str();
    if matches!(
        method,
        "insert" | "increment" | "remove" | "pop" | "push" | "swap" | "sort" | "sort_by" | "fill"
    ) {
        // The effect resolver selects the actual mutation. Preserve its
        // operator and ordered operands even for scalar-only operations.
        let keys = &mut raw.payloads.subscripts;
        let mut operands = Subscript::Method(Subscripts::text_id(&mut keys.texts, method));
        for arg in &data.args {
            let value = flow.subscript(scopes, keys, &arg.expr, ScalarUse::Stored);
            keys.operations
                .push((Operator::Argument, [operands, value]));
            operands = Subscript::Operation(keys.operations.len() - 1);
        }
        keys.writes.insert(span, [Some(operands), None]);
        raw.payloads.mutations.insert(
            span,
            (
                base,
                data.args.iter().map(|a| flow.value(&a.expr)).collect(),
            ),
        );
    }
    let id = raw.payloads.add(Node::Unknown);
    if let Some(p) = path {
        let args = data
            .args
            .iter()
            .map(|a| flow.value(&a.expr))
            .chain([base])
            .collect();
        raw.receivers.push((
            p.clone(),
            Invocation::Producer {
                method: method.into(),
                kind: Some(data.method.kind()),
                node: id,
                args,
                direct: false,
            },
        ));
    } else {
        raw.payloads.opaque = true;
    }
    id
}

pub(super) fn producer(graph: &mut Payloads, node: Id, args: Vec<Id>, callee: Id) {
    graph.nodes[node] = Node::Call(callee, args);
}

pub(super) fn builtin_result(
    graph: &mut Payloads,
    id: Id,
    method: &str,
    args: &[Id],
    ty: &View<'_>,
    reader: bool,
) {
    use super::super::builtin_types::{self, BuiltinTypeId as B};
    let Some(&base) = args.last() else {
        return;
    };
    // Resolved builtin methods borrow argument values without replacing the
    // caller's argument bindings. Their storage mutations and callbacks are
    // represented separately below and in the ordered invocation graph.
    graph.reference_calls.remove(&id);
    graph.panic_only.insert(id);
    // Resolved collection mutations are explicit ordered stores. Their
    // destination decides visibility. A comparator can have other inputs.
    graph.unstable |= matches!(method, "sort_by" | "join_result")
        || builtin_types::is(ty, B::Task)
        || builtin_types::is(ty, B::LocalTask);
    let map = builtin_types::is(ty, B::Map) || builtin_types::is(ty, B::FrozenMap);
    match (method, args) {
        ("insert", [key, value, _]) if map => {
            graph.store(base, Role::Key, *key);
            graph.store(base, Role::Value, *value);
        }
        ("insert", [_, value, _]) | ("push" | "fill", [value, _]) => {
            graph.store(base, Role::Element, *value)
        }
        _ => {}
    }
    let mut select = |role, index| {
        if ty.child(index).is_some_and(|v| scalar(&v)) {
            PLAIN
        } else {
            graph.add(Node::Select(base, role))
        }
    };
    graph.nodes[id] = match method {
        "get_or" if map => {
            // Keep the lookup key, fallback and receiver in call-slot order
            // for scalar observations; choices below retain alias provenance.
            let mut choices = vec![select(Role::Value, 1)];
            if let [_, fallback, _] = args {
                choices.push(*fallback);
                if *fallback > PLAIN {
                    graph.subscripts.initialize(id, Initializer::Fallback, args);
                }
            }
            Node::Join(choices)
        }
        "increment" if map => Node::Plain,
        "remove" | "insert" | "get" if map => {
            Node::Site(false, vec![(some(), select(Role::Value, 1))])
        }
        "pop" | "remove" => Node::Join(vec![select(Role::Element, 0)]),
        "push" | "insert" | "fill" | "sort" | "swap" | "sort_by" => Node::Plain,
        "slice" | "concat" => {
            let mut values = vec![select(Role::Element, 0)];
            if method == "concat"
                && let [other, _] = args
            {
                values.push(if ty.child(0).is_some_and(|v| scalar(&v)) {
                    PLAIN
                } else {
                    graph.add(Node::Select(*other, Role::Element))
                });
            }
            let items = graph.join(values);
            Node::Site(false, vec![(Role::Element, items)])
        }
        "?" | "unwrap" | "expect" | "unwrap_or" | "unwrap_err" => {
            let role = if builtin_types::is(ty, B::Result) {
                Role::Payload(
                    if method == "unwrap_err" { "Err" } else { "Ok" }.to_owned(),
                    0,
                )
            } else {
                some()
            };
            let mut choices = vec![select(role, usize::from(method == "unwrap_err"))];
            // Initializer operands use call-site slot order, including the
            // receiver. Containment alternatives are not argument positions.
            if method == "unwrap_or"
                && let [fallback, _] = args
            {
                choices.push(*fallback);
                if *fallback > PLAIN {
                    graph.subscripts.initialize(id, Initializer::Fallback, args);
                }
            }
            Node::Join(choices)
        }
        "join" | "join_result"
            if matches!(
                builtin_types::resolve(ty).map(|r| r.id),
                Some(B::Task | B::LocalTask)
            ) =>
        {
            if method == "join_result" {
                Node::Site(false, vec![(Role::Payload("Ok".into(), 0), base)])
            } else {
                Node::Join(vec![base])
            }
        }
        "entries" => {
            let slots = [Role::Key, Role::Value]
                .into_iter()
                .enumerate()
                .map(|(i, r)| (Role::Payload("$tuple".into(), i), select(r, i)))
                .collect();
            let entry = graph.add(Node::Site(false, slots));
            Node::Site(false, vec![(Role::Element, entry)])
        }
        "keys" => Node::Site(false, vec![(Role::Element, select(Role::Key, 0))]),
        "values" => Node::Site(false, vec![(Role::Element, select(Role::Value, 1))]),
        "freeze" if builtin_types::is(ty, B::Map) => Node::Site(
            false,
            vec![
                (Role::Key, select(Role::Key, 0)),
                (Role::Value, select(Role::Value, 1)),
            ],
        ),
        "freeze" => Node::Site(false, vec![(Role::Element, select(Role::Element, 0))]),
        "split" => Node::Site(false, vec![(Role::Element, PLAIN)]),
        "len" | "join" | "contains" | "is_empty" | "index_of" | "is_some" | "is_none"
        | "is_err" | "is_ok" | "to_string" | "content_equals" => Node::Plain,
        _ => Node::Unknown,
    };
    // Eligibility comes from resolved dispatch. The storage equation
    // distinguishes saved scalar results from newly allocated containers.
    if reader && graph.subscripts.loads.contains_key(&id) {
        let owner = builtin_types::resolve(ty).map(|r| r.id);
        if matches!(owner, Some(B::Task | B::LocalTask)) {
            return;
        }
        if matches!(method, "to_string" | "join")
            && !scalar(ty)
            && !(owner == Some(B::Array) && ty.child(0).is_some_and(|t| scalar(&t)))
        {
            return;
        }
        let stable = match &graph.nodes[id] {
            Node::Plain => true,
            Node::Join(_) => ty
                .child(usize::from(
                    method == "unwrap_err" || (map && method == "get_or"),
                ))
                .is_some_and(|t| scalar(&t)),
            Node::Site(..) => method == "get" && ty.child(1).is_some_and(|t| scalar(&t)),
            _ => return,
        };
        let owner = match owner {
            Some(builtin) => ReadOwner::Builtin(builtin),
            None if scalar(ty) => ReadOwner::Scalar(std::mem::discriminant(&**ty)),
            None => return,
        };
        graph.subscripts.resolve_read(id, owner, method, stable);
    }
}

fn leaf(raw: &mut Raw, paths: &HashMap<ExprId, Arc<Receiver>>, e: &Expr) -> Id {
    let Some(path) = paths.get(&e.id()) else {
        return UNKNOWN;
    };
    let id = raw.payloads.add(Node::Unknown);
    raw.receivers
        .push((path.clone(), Invocation::PayloadLeaf(id)));
    id
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum CallbackSlot {
    Direct(usize),
    Elements(usize, u64),
}

// Solve only grounded dependencies. A recursive call component with no
// finite result stays unknown. Sharing normalized terms avoids expanding
// repeated calls down diamonds and keeps selectors until binding time.
pub(super) struct Proofs {
    pub(super) constructors: HashMap<Id, Id>,
    bodies: Vec<Payloads>,
    closed: HashMap<Id, (Span, usize, Vec<CallbackSlot>)>,
    named: HashMap<Span, Id>,
    escaped: HashSet<Span>,
    users: Vec<Vec<Id>>,
    missing: Vec<usize>,
    families: Vec<Vec<Id>>,
    plain: HashSet<Id>,
    scalar_inputs: HashMap<Id, order::Summary>,
}

// The solver and its callers share one resident arena. Moving its many
// indexes by value would reserve duplicate fixed native frames.
pub(super) struct Solved {
    pub(super) arena: Box<Arena>,
}

#[derive(Default, Clone)]
struct Description {
    symbolic: bool,
    allocates: bool,
    fresh: bool,
    complete: bool,
    parameters: Vec<usize>,
    payloads: Vec<usize>,
}

#[derive(Default)]
pub(super) struct Arena {
    demands: HashMap<Id, demand::Mapped>,
    demand_roots: HashMap<(Id, demand::Mode), Id>,
    outputs: HashMap<(Id, Span), Id>,
    pub(super) roots: HashMap<(Id, Id), Vec<usize>>,
    pub(super) projections: HashMap<(Id, Id), (usize, Vec<Role>)>,
    caller: Id,
    nodes: Vec<Node>,
    ids: HashMap<Node, Id>,
    selections: HashMap<(Id, Role), Id>,
    environments: HashMap<Arc<[Id]>, Id>,
    arguments: Vec<(Arc<[Id]>, bool)>,
    repeated_environments: HashSet<Id>,
    calls: HashMap<(Id, usize), Id>,
    summaries: Vec<Description>,
}

#[cfg(test)]
thread_local! {
    pub(crate) static WRITER_VISITS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    pub(crate) static PROJECTED_STORES: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    pub(crate) static EXPANSIONS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    pub(crate) static SUBSTITUTION_PEAK: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    pub(crate) static CLOSURE_NODES: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static WRITE_STEPS:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
    static EXPANDED_NODES:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
    pub(crate) static INSTANCE_NODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static BOUND_NODES:std::cell::Cell<usize>=const {std::cell::Cell::new(0)};
    static BINDINGS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static ACTUALS: std::cell::Cell<usize>=const {std::cell::Cell::new(0)};
    static STORES:std::cell::Cell<usize>=const {std::cell::Cell::new(0)};
    static SELECTIONS:std::cell::Cell<usize>=const {std::cell::Cell::new(0)};
    static PAYLOAD_EDGES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static DEMAND_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[test]
fn repeated_stores_and_copy_sources_share_one_traversal() {
    use crate::{lexer::Lexer, parser::Parser};
    for n in [16, 64, 256] {
        let mut source = String::from(
            "import std::collections::Array;fn copy(a:Array<i64>)->Array<Array<i64>>{let b=[[1]];let x0=a;",
        );
        for i in 0..n {
            source.push_str(&format!(
                "let x{}=x{i}.slice(0,1); b[0]=x{}; println(1);",
                i + 1,
                i + 1
            ));
        }
        source.push_str("return b;}");
        let (program, errors) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{errors:?}");
        DEMAND_VISITS.set(0);
        FRESH_RETURN_EVENTS.set(0);
        let facts = solve(&[("", &program)], &HashMap::new());
        let Item::Function(f) = &program.items[0] else {
            panic!("function")
        };
        assert_eq!(facts[&f.span].payload_parameters, Some(Vec::new()));
        assert!(DEMAND_VISITS.get() <= 4 * n + 4);
        assert!(FRESH_RETURN_EVENTS.get() <= 48 * n + 32);
        println!(
            "repeated_stores={n} demands={} events={}",
            DEMAND_VISITS.get(),
            FRESH_RETURN_EVENTS.get()
        );
    }
}

#[test]
fn forwarded_shared_arguments_visit_linear_payload_edges() {
    use crate::{lexer::Lexer, parser::Parser};
    for n in [16, 64, 256] {
        let mut source = String::from(
            "import std::collections::Array;fn wrap(x:Array<i64>)->Array<Array<i64>>{[x]}fn copy(a:Array<i64>)->Array<Array<Array<i64>>>{let x0=a;",
        );
        for i in 0..n {
            source.push_str(&format!("let x{}=x{i}.slice(0,1);", i + 1));
        }
        source.push('[');
        source.push_str(&format!("wrap(x{n}),").repeat(n - 1));
        source.push_str(&format!("wrap(x{n})]}}"));
        let (program, errors) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{errors:?}");
        PAYLOAD_EDGES.set(0);
        let facts = solve(&[("", &program)], &HashMap::new());
        let Item::Function(f) = &program.items[1] else {
            panic!("function")
        };
        assert_eq!(facts[&f.span].payload_parameters, Some(Vec::new()));
        assert!(PAYLOAD_EDGES.get() <= 4 * n + 5);
        println!(
            "shared_forwarding={n} payload_edges={}",
            PAYLOAD_EDGES.get()
        );
    }
}

#[test]
fn repeated_projections_reuse_slots_and_substitutions() {
    use crate::{lexer::Lexer, parser::Parser};
    for n in [16, 64, 256] {
        let mut src = String::from(
            "import std::collections::Array; fn first(m:Array<Array<i64>>)->Array<i64>{m[0]} fn gather(a:Array<i64>)->Array<Array<i64>>{let m=[[0]];",
        );
        src.push_str(&"m[0]=[a[0]];".repeat(n));
        src.push_str(&"if a.len()==0{return [m[0],first(m)];}".repeat(n));
        src.push_str("return [m[0]];}");
        let (p, ds) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
        assert!(ds.is_empty(), "{ds:?}");
        for c in [
            &STORES,
            &SELECTIONS,
            &DEMAND_VISITS,
            &PAYLOAD_EDGES,
            &FRESH_RETURN_EVENTS,
            &ACTUALS,
        ] {
            c.set(0);
        }
        let facts = solve(&[("", &p)], &HashMap::new());
        let Item::Function(f) = &p.items[1] else {
            panic!()
        };
        assert_eq!(facts[&f.span].payload_parameters, Some(vec![]));
        assert_eq!(STORES.get(), n);
        assert!(SELECTIONS.get() <= n + 2);
        assert_eq!(ACTUALS.get(), n);
        assert!(DEMAND_VISITS.get() <= 12 * n + 32);
        assert!(PAYLOAD_EDGES.get() <= 4 * n + 20);
        println!(
            "stores={n} exits={} selections={} nodes={} actuals={} propagated={} events={}",
            n + 1,
            SELECTIONS.get(),
            DEMAND_VISITS.get(),
            ACTUALS.get(),
            PAYLOAD_EDGES.get(),
            FRESH_RETURN_EVENTS.get()
        );
    }
}

#[test]
fn shared_return_diamonds_and_unproved_cycles() {
    use crate::{lexer::Lexer, parser::Parser};
    for n in [16, 64, 256] {
        let mut source = String::from(
            "import std::collections::Array;fn copy0(a:Array<i64>)->Array<Array<i64>>{[[a[0]]]}",
        );
        for i in 1..=n {
            let prev = i - 1;
            source.push_str(&format!("fn copy{i}(a:Array<i64>)->Array<Array<i64>>{{if a.len()==0{{return copy{prev}(a);}}copy{prev}(a)}}"));
            let next = i % n + 1;
            source.push_str(&format!(
                "fn cycle{i}(a:Array<i64>)->Array<i64>{{cycle{next}(a)}}"
            ));
        }
        let (program, errors) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{errors:?}");
        for c in [&ACTUALS, &BINDINGS, &DEMAND_VISITS, &PAYLOAD_EDGES] {
            c.set(0);
        }
        let facts = solve(&[("", &program)], &HashMap::new());
        for item in &program.items {
            let Item::Function(f) = item else { panic!() };
            let e = &facts[&f.span];
            let grounded = f.name.starts_with("copy");
            assert_eq!(e.fresh_container, grounded);
            assert_eq!(e.payload_parameters, grounded.then(Vec::new));
        }
        assert_eq!(ACTUALS.get(), 3 * n);
        assert_eq!(BINDINGS.get(), 1);
        assert!(DEMAND_VISITS.get() <= 6 * n + 12);
        assert!(PAYLOAD_EDGES.get() <= 4 * (n + 1));
        println!(
            "diamonds={n} cycle={n} actuals={} bindings={} demands={} propagated={}",
            ACTUALS.get(),
            BINDINGS.get(),
            DEMAND_VISITS.get(),
            PAYLOAD_EDGES.get()
        );
    }
}

#[test]
fn mixed_return_chains_visit_each_shared_prefix_once() {
    use crate::{lexer::Lexer, parser::Parser};
    for n in [16, 64, 256] {
        let mut src =
            String::from("import std::collections::Array;fn mixed0(a:Array<i64>)->Array<i64>{[0]}");
        for i in 1..=n {
            src.push_str(&format!(
                "fn mixed{i}(a:Array<i64>)->Array<i64>{{if a.len()==0{{return a;}}mixed{}(a)}}",
                i - 1
            ));
        }
        let (p, ds) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
        assert!(ds.is_empty(), "{ds:?}");
        BOUND_NODES.set(0);
        PAYLOAD_EDGES.set(0);
        let facts = solve(&[("", &p)], &HashMap::new());
        let Item::Function(base) = &p.items[0] else {
            panic!()
        };
        let base = facts[&base.span].summary.as_ref().unwrap();
        let previous = base.root;
        assert!(matches!(base.nodes[previous], Node::Site(..)));
        for item in p.items.iter().skip(1) {
            let Item::Function(f) = item else { panic!() };
            let fact = &facts[&f.span];
            assert!(!fact.fresh_container);
            let summary = fact.summary.as_ref().expect("complete return graph");
            assert!(matches!(summary.nodes[summary.root], Node::Join(_)));
            assert_eq!(fact.payload_parameters, Some(Vec::new()));
            let Node::Join(parts) = &summary.nodes[summary.root] else {
                panic!()
            };
            assert_eq!(parts.len(), 2);
            assert!(matches!(summary.nodes[parts[0]], Node::Parameter(0)));
            assert_eq!(parts[1], previous);
            assert_eq!(summary.local().1.len(), base.local().1.len() + 2);
        }
        println!(
            "mixed={n} bound={} propagated={}",
            BOUND_NODES.get(),
            PAYLOAD_EDGES.get()
        );
        assert!(BOUND_NODES.get() <= 4);
        assert!(PAYLOAD_EDGES.get() <= 2 * n + 2);
    }
}

// Resolve forwarding of formal storage before attaching write effects.
// Use the same slot equations as result substitution, with an unknown
// result on recursion or a producer whose origin cannot be established.
pub(super) fn formal_sources(decls: &Declarations<'_>, raws: &[Raw]) -> Vec<Option<Vec<usize>>> {
    let n = decls.functions.len();
    let mut sources = vec![None; n];
    let mut missing = vec![0; n];
    let mut users = vec![vec![]; n];
    for (i, f) in decls.functions.iter().enumerate() {
        if scalar(&f.return_type) || matches!(f.return_type, Type::Void | Type::Never) {
            continue;
        }
        for dep in &raws[i].payloads.pending {
            if let Pending::Call(name, ..) = dep
                && let Some(callee) = decls.function_names.lookup(f.span.file_id, name)
            {
                missing[i] += 1;
                users[callee].push(i);
            }
        }
    }
    let mut ready: Vec<_> = (0..n).filter(|&i| missing[i] == 0).collect();
    while let Some(i) = ready.pop() {
        let f = decls.functions[i];
        if !scalar(&f.return_type) && !matches!(f.return_type, Type::Void | Type::Never) {
            sources[i] = forwarded(&raws[i], f, decls, &sources);
        }
        for &caller in &users[i] {
            missing[caller] -= 1;
            if missing[caller] == 0 {
                ready.push(caller);
            }
        }
    }
    sources
}
fn forwarded(
    raw: &Raw,
    f: &FunctionDecl,
    decls: &Declarations<'_>,
    sources: &[Option<Vec<usize>>],
) -> Option<Vec<usize>> {
    let g = &raw.payloads;
    if g.exits.is_empty() || g.storage_opaque() {
        return None;
    }
    let params: HashMap<_, _> = f
        .params
        .iter()
        .enumerate()
        .map(|(i, p)| (p.name.as_str(), i))
        .collect();
    let mut leaves = HashMap::new();
    for (path, inv) in &raw.receivers {
        if let Invocation::PayloadLeaf(id) = inv
            && let Receiver::Parameter(name) = path.as_ref()
            && let Some(i) = params.get(name.as_str())
        {
            leaves.insert(*id, *i);
        }
    }
    let mut calls = HashMap::new();
    for dep in &g.pending {
        if let Pending::Call(name, id, args) = dep
            && !params.contains_key(name.as_str())
            && let Some(callee) = decls.function_names.lookup(f.span.file_id, name)
            && let Some(indices) = &sources[callee]
        {
            calls.insert(*id, (indices, args));
        }
    }
    let mut work = g.exits.clone();
    let mut seen = HashSet::new();
    let mut origins = Vec::new();
    while let Some(id) = work.pop() {
        if !seen.insert(id) {
            continue;
        }
        match &g.nodes[id] {
            Node::Join(v) => work.extend(v),
            Node::Unknown if leaves.contains_key(&id) => origins.push(leaves[&id]),
            Node::Unknown if let Some((indices, args)) = calls.get(&id) => {
                for &i in *indices {
                    work.push(*args.get(i)?);
                }
            }
            _ => return None,
        }
    }
    origins.sort_unstable();
    origins.dedup();
    (!origins.is_empty()).then_some(origins)
}

#[test]
fn storage_contract_conditional_diamonds_share_construction() {
    use crate::{lexer::Lexer, parser::Parser};
    for depth in [16, 64, 256] {
        for ternary in [true, false] {
            let mut src =
                "import std::collections::Array;fn layer0(a:Array<i64>)->Array<Array<i64>>{[[a[0]]]}"
                    .to_string();
            for i in 1..=depth {
                let call = format!("layer{}(a)", i - 1);
                let expr = if ternary {
                    format!("a.len()>1 ? {call} : {call}")
                } else {
                    format!("match a.len()>1{{true=>{call},false=>{call}}}")
                };
                src.push_str(&format!(
                    "fn layer{i}(a:Array<i64>)->Array<Array<i64>>{{{expr}}}"
                ));
            }
            let (p, ds) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
            assert!(ds.is_empty(), "{ds:?}");
            for c in [&BOUND_NODES, &BINDINGS, &DEMAND_VISITS, &INSTANCE_NODES] {
                c.set(0);
            }
            let facts = solve(&[("", &p)], &HashMap::new());
            let Item::Function(f) = &p.items[depth] else {
                panic!()
            };
            let summary = facts[&f.span].summary.as_ref().unwrap();
            for item in &p.items {
                let Item::Function(f) = item else { panic!() };
                assert_eq!(facts[&f.span].summary.as_ref().unwrap().root, summary.root);
            }
            println!(
                "ternary={ternary} depth={depth} demands={} bound={} instances={} retained={}",
                DEMAND_VISITS.get(),
                BOUND_NODES.get(),
                INSTANCE_NODES.get(),
                summary.nodes.len()
            );
            assert!(DEMAND_VISITS.get() <= depth * 6 + 10);
            assert_eq!(INSTANCE_NODES.get(), 0);
            assert_eq!(BINDINGS.get(), 1);
            assert!(BOUND_NODES.get() <= 4);
            assert!(summary.nodes.len() <= 6);
        }
    }
}

#[test]
fn allocation_contract_pending_store_diamonds() {
    use crate::{lexer::Lexer, parser::Parser};
    for depth in [16, 64, 256] {
        let mut code =
            "import std::collections::Array;fn layer0(a:Array<i64>)->Array<Array<i64>>{[[a[0]]]}"
                .to_owned();
        for i in 1..=depth {
            let call = format!("layer{}(a)", i - 1);
            code.push_str(&format!("fn layer{i}(a:Array<i64>)->Array<Array<i64>>{{let mut x=[[0]];x=[[1]];x[0]=[2];a.len()>1 ? {call} : {call}}}"));
        }
        let (p, ds) = Parser::new(Lexer::new(&code).tokenize().unwrap()).parse();
        assert!(ds.is_empty(), "{ds:?}");
        for counter in [&EXPANDED_NODES, &DEMAND_VISITS, &INSTANCE_NODES] {
            counter.set(0);
        }
        let facts = solve(&[("", &p)], &HashMap::new());
        let Item::Function(f) = p.items.last().unwrap() else {
            panic!()
        };
        let summary = facts[&f.span].summary.as_ref().unwrap();
        println!(
            "pending_depth={depth} expanded={} demands={} instances={} retained={}",
            EXPANDED_NODES.get(),
            DEMAND_VISITS.get(),
            INSTANCE_NODES.get(),
            summary.nodes.len()
        );
        assert_eq!(EXPANDED_NODES.get(), 0);
        assert_eq!(INSTANCE_NODES.get(), 0);
        assert!(DEMAND_VISITS.get() <= 20 * depth + 8);
        assert!(summary.nodes.len() <= 12 * depth + 8);
        assert_eq!(summary.local().1.len(), 3);
    }
}

#[test]
fn updated_return_diamonds_share_the_old_slots() {
    use crate::{lexer::Lexer, parser::Parser};
    for depth in [8, 32, 128] {
        let mut src = String::from(
            "import std::collections::Array;fn layer0(a:Array<i64>)->Array<Array<i64>>{[[0]]}",
        );
        for i in 1..=depth {
            let call = format!("layer{}(a)", i - 1);
            src.push_str(&format!("fn layer{i}(a:Array<i64>)->Array<Array<i64>>{{let z=a.len()>1 ? {call} : {call};z[0]=[a[0]];return z;}}"));
        }
        let (p, ds) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
        assert!(ds.is_empty(), "{ds:?}");
        for count in [
            &DEMAND_VISITS,
            &EXPANDED_NODES,
            &BOUND_NODES,
            &INSTANCE_NODES,
        ] {
            count.set(0);
        }
        let facts = solve(&[("", &p)], &HashMap::new());
        let Item::Function(last) = p.items.last().unwrap() else {
            panic!()
        };
        let result = facts[&last.span].summary.as_ref().unwrap();
        let retained = result.nodes.len();
        let visits =
            DEMAND_VISITS.get() + EXPANDED_NODES.get() + BOUND_NODES.get() + INSTANCE_NODES.get();
        println!(
            "updated depth={depth} visits={visits} retained={retained} expanded={} instances={}",
            EXPANDED_NODES.get(),
            INSTANCE_NODES.get()
        );
        assert!(visits <= 32 * depth + 10 && retained <= 12 * depth + 10);
        assert_eq!(result.local().1.len(), 2 * depth + 3);
        assert_eq!(facts[&last.span].payload_parameters, Some(vec![]));
    }
}

#[test]
fn repeated_projected_writes_visit_each_selector_once() {
    use crate::{lexer::Lexer, parser::Parser};
    for depth in [8, 32, 128] {
        for count in [1, 16, 128] {
            let mut src = String::from("class W0{pub n:i64;}");
            for i in 1..=depth {
                src.push_str(&format!("class W{i}{{pub x:W{};}}", i - 1));
            }
            src.push_str(&format!(
                "fn change(w:W{depth}){{let y=w{};{}}}",
                ".x".repeat(depth),
                "y.n=1;".repeat(count)
            ));
            let (p, ds) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
            assert!(ds.is_empty(), "{ds:?}");
            WRITE_STEPS.set(0);
            let facts = solve(&[("", &p)], &HashMap::new());
            let Item::Function(last) = p.items.last().unwrap() else {
                panic!()
            };
            assert_eq!(
                facts[&last.span].write_paths[&0].first().unwrap().len(),
                depth
            );
            println!(
                "writes depth={depth} count={count} steps={}",
                WRITE_STEPS.get()
            );
            assert_eq!(WRITE_STEPS.get(), depth);
        }
    }
}
