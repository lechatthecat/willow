//! Declaration-scoped read/write evidence for calls on borrowed array elements.
use super::field_writes::DeclNames;
use super::intrinsics::{FreeBuiltin, OutputBuiltin};
use crate::diagnostics::{FileId, Span};
use crate::parser::ast::*;
use crate::parser::iter::{AstEvent, AstWalk};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

fn merge_closure_verdicts(left: &[(Span, bool)], right: &[(Span, bool)]) -> Vec<(Span, bool)> {
    let (mut a, mut b) = (0, 0);
    let mut joined = Vec::with_capacity(left.len() + right.len());
    while a < left.len() || b < right.len() {
        if b == right.len() || a < left.len() && left[a].0 < right[b].0 {
            joined.push((left[a].0, false));
            a += 1;
        } else if a == left.len() || right[b].0 < left[a].0 {
            joined.push((right[b].0, false));
            b += 1;
        } else {
            joined.push((left[a].0, left[a].1 && right[b].1));
            a += 1;
            b += 1;
        }
    }
    joined
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Effect {
    /// None retains every declaration origin; Some is unsanitized local demand.
    #[serde(default)]
    pub local_capability_demand: Option<Vec<usize>>,
    #[serde(default)]
    pub non_rebinding_closures: Vec<(Span, bool)>,
    /// Source-preserving proof of no local capability obligations.
    #[serde(default)]
    pub obligation_free_closures: Vec<(Span, bool)>,
    pub unknown: bool,
    /// An opaque return can expose static storage reachable from the body.
    #[serde(default)]
    pub may_external: bool,
    /// Every return is backed by independent outer container storage.
    pub fresh_container: bool,
    /// Possible sources of nested mutable storage, in parameter order.
    /// None means unresolved. An empty set proves deep independence.
    pub payload_parameters: Option<Vec<usize>>,
    /// Direct aliases and projections of formal arguments, distinct from
    /// parameters supplying only the contents of an independent wrapper.
    #[serde(default)]
    pub summary: Option<returns::Summary>,
    pub implementation: Option<String>,
    pub write: Option<(String, Span)>,
    #[serde(default)]
    pub synchronized_writes: std::collections::BTreeSet<Span>,
    /// May publish a payload across an ownership boundary. Unlike receiver
    /// permission witnesses, this is a union over every possible callee.
    pub payload_transfers: bool,
    /// Explicit arguments precede the receiver. None denotes an
    /// unlocalized write and therefore constrains every possible input.
    #[serde(default)]
    pub written_inputs: Option<Witnesses>,
    /// Selected destinations for each formal write.
    #[serde(default)]
    pub write_paths: std::collections::BTreeMap<usize, Paths>,
    #[serde(default)]
    pub installations: Vec<Installation>,
    pub order: Option<returns::Plan>,
    /// Complete, address-independent evidence for private callable inputs.
    #[serde(default)]
    pub callbacks: std::collections::BTreeMap<usize, Vec<CallableInput>>,
    /// Conservative dependency flag only. Executions live in Program.
    pub invokes: bool,
    /// All uncertainty is confined to invoking the caller's known callbacks.
    pub callback_only: bool,
    #[serde(default)]
    pub replacements: std::collections::BTreeMap<usize, Vec<returns::Summary>>,
    #[serde(default)]
    pub path_witnesses: std::collections::BTreeMap<usize, Vec<(Path, String, Span)>>,
    #[serde(default)]
    pub stored_paths: std::collections::BTreeMap<usize, Paths>,
    #[serde(default)]
    pub stored_inputs: std::collections::BTreeSet<usize>,
    // A store to an external or unselected destination must be checked
    // even if the same source is also assigned to a known local field.
    #[serde(default)]
    pub unbounded_store: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum CallableInput {
    Named(Span),
    Closure(returns::Plan),
    /// A closed callable together with its creating storage graph. Node IDs
    /// are local to the environment program; closure bodies use the plan arena.
    Environment {
        plan: returns::Plan,
        value: usize,
        call: usize,
    },
}
#[derive(Clone, Debug, Default)]
pub(crate) struct Raw {
    effect: Effect,
    calls: Vec<(Option<String>, String, Span)>,
    receivers: Vec<(Arc<Receiver>, Invocation)>,
    payloads: returns::Payloads,
}
#[derive(Clone, Debug, PartialEq, Eq)]
enum Invocation {
    MethodArgument,
    Send,
    IndexWrite(Span),
    Construct(String),
    Method(String, Span),
    Update(Span),
    // Resolve aliases and user shadowing against the declaration index before
    // attributing an implicit display call to the corresponding argument.
    Display(usize),
    ScalarResult(usize),
    PayloadLeaf(usize),
    Projection {
        node: usize,
        source: usize,
        role: returns::Role,
    },
    Write(String, Span),
    Producer {
        method: String,
        node: usize,
        args: Vec<usize>,
        direct: bool,
    },
}
impl PartialEq for Raw {
    fn eq(&self, other: &Self) -> bool {
        if self.effect != other.effect
            || self.payloads != other.payloads
            || self.calls != other.calls
            || self.receivers.len() != other.receivers.len()
        {
            return false;
        }
        let mut pending = Vec::new();
        for ((a, am), (b, bm)) in self.receivers.iter().zip(&other.receivers) {
            if am != bm {
                return false;
            }
            pending.push((a, b));
        }
        let mut seen = std::collections::HashSet::new();
        while let Some((a, b)) = pending.pop() {
            if !seen.insert((Arc::as_ptr(a), Arc::as_ptr(b))) {
                continue;
            }
            match (a.as_ref(), b.as_ref()) {
                (Receiver::Unknown, Receiver::Unknown) => {}
                (Receiver::Local(a, ta, pa), Receiver::Local(b, tb, pb)) if a == b && ta == tb => {
                    pending.push((pa, pb))
                }
                (Receiver::Choice(a), Receiver::Choice(b)) if a.len() == b.len() => {
                    pending.extend(a.iter().zip(b))
                }
                (Receiver::Variant(a, x, p, l), Receiver::Variant(b, y, q, r))
                    if a == b && x == y && l.len() == r.len() =>
                {
                    match (p, q) {
                        (Some(p), Some(q)) => pending.push((p, q)),
                        (None, None) => {}
                        _ => return false,
                    }
                    pending.extend(l.iter().zip(r));
                }
                (Receiver::Function(a, x), Receiver::Function(b, y))
                    if a == b && x.len() == y.len() =>
                {
                    pending.extend(x.iter().zip(y))
                }
                (Receiver::Parameter(a), Receiver::Parameter(b)) if a == b => {}
                (Receiver::Declared(a), Receiver::Declared(b)) if a == b => {}
                (Receiver::Spawn(a), Receiver::Spawn(b))
                | (Receiver::Literal(a), Receiver::Literal(b))
                | (Receiver::SomeValue(a), Receiver::SomeValue(b))
                | (Receiver::Element(a), Receiver::Element(b)) => pending.push((a, b)),
                (Receiver::Lock(m, a), Receiver::Lock(n, b)) if m == n => pending.push((a, b)),
                (Receiver::Protected(m, a), Receiver::Protected(n, b)) if m == n => {
                    pending.push((a, b))
                }
                (Receiver::Transform(a, af, x), Receiver::Transform(b, bf, y)) if af == bf => {
                    pending.push((a, b));
                    match (x.get(), y.get()) {
                        (Some(x), Some(y)) => pending.push((x, y)),
                        (None, None) => {}
                        _ => return false,
                    }
                }
                (Receiver::MethodResult(a, af, x), Receiver::MethodResult(b, bf, y))
                    if af == bf && x.len() == y.len() =>
                {
                    pending.push((a, b));
                    pending.extend(x.iter().zip(y));
                }
                (Receiver::CallbackInput(a, af), Receiver::CallbackInput(b, bf))
                | (Receiver::Field(a, af), Receiver::Field(b, bf))
                    if af == bf =>
                {
                    pending.push((a, b))
                }
                (Receiver::Payload(a, av, ai), Receiver::Payload(b, bv, bi))
                    if av == bv && ai == bi =>
                {
                    pending.push((a, b))
                }
                _ => return false,
            }
        }
        true
    }
}
impl Eq for Raw {}

#[derive(Clone, Copy, PartialEq)]
enum Alias<'a> {
    Receiver(&'a str),
    Rebound,
    Closure,
    Named(&'a str),
}

impl Raw {
    fn direct_call(
        &mut self,
        span: Span,
        name: String,
        args: &[CallArg],
        paths: &HashMap<ExprId, Arc<Receiver>>,
    ) {
        let id = self.calls.len();
        self.calls.push((None, name, span));
        // The same symbolic path describes a direct argument, local alias,
        // or projected value. Only resolved output calls consume this edge.
        for arg in args {
            let path = paths
                .get(&arg.expr.id())
                .cloned()
                .unwrap_or_else(|| Arc::new(Receiver::Unknown));
            self.receivers.push((path, Invocation::Display(id)));
        }
    }

    fn constructor(
        &mut self,
        id: ExprId,
        name: String,
        args: &[CallArg],
        paths: &HashMap<ExprId, Arc<Receiver>>,
    ) {
        for arg in args {
            let actual = paths
                .get(&arg.expr.id())
                .cloned()
                .unwrap_or_else(|| Arc::new(Receiver::Unknown));
            self.receivers.push((actual, Invocation::MethodArgument));
        }
        self.receivers
            .push((paths[&id].clone(), Invocation::Construct(name)));
    }

    fn select_sends(&mut self, data: &SelectExpr, receiver_types: &HashMap<ExprId, Arc<Receiver>>) {
        for case in &data.cases {
            if let SelectCaseKind::Send { value, .. } = &case.kind {
                if let Some(path) = receiver_types.get(&value.id()) {
                    self.receivers.push((path.clone(), Invocation::Send));
                } else {
                    self.effect.unknown = true;
                }
            }
        }
    }

    pub(crate) fn collect(body: &Block) -> Self {
        let mut raw = Self::default();
        // Reassigned bindings cannot prove a stable receiver across branches or loops.
        let (assigned, indexed) = reassigned_bindings(body);
        let mut aliases = super::scopes::Scopes::with_frame([
            ("self".to_owned(), Some(Alias::Receiver("self"))),
            ("super".to_owned(), Some(Alias::Receiver("super"))),
        ]);
        let mut initializers = Vec::new();
        let mut static_stores = Vec::new();
        let mut targets = HashMap::new();
        let receiver_types = receiver_paths(body, &assigned, &mut raw);
        for event in AstWalk::new(AstEvent::Block(body)) {
            match event {
                AstEvent::EnterScope => aliases.push(),
                AstEvent::ExitScope => aliases.pop(),
                AstEvent::Bind(name) => aliases.insert(name.to_owned(), None),
                AstEvent::Stmt(Stmt::Let(binding)) => {
                    let receiver = match &binding.init.kind {
                        ExprKind::Var { name } => {
                            let prior = aliases
                                .get(name)
                                .copied()
                                .unwrap_or(Some(Alias::Named(name.as_str())));
                            // Dispatch through an unstable alias of self or super
                            // cannot assume the original implementation family.
                            if assigned.contains(&binding.span) {
                                prior
                                    .filter(|r| matches!(*r, Alias::Receiver(_) | Alias::Rebound))
                                    .map(|_| Alias::Rebound)
                            } else {
                                prior
                            }
                        }
                        ExprKind::Lambda { .. } if !assigned.contains(&binding.span) => {
                            Some(Alias::Closure)
                        }
                        _ => None,
                    };
                    initializers.push(receiver);
                }
                AstEvent::ExitStmt(Stmt::Let(binding)) => aliases.insert(
                    binding.name.clone(),
                    initializers.pop().expect("entered initializer"),
                ),
                AstEvent::Stmt(Stmt::FieldAssign(s)) => {
                    raw.receivers.push((
                        receiver_types
                            .get(&s.object.id())
                            .cloned()
                            .unwrap_or_else(|| Arc::new(Receiver::Unknown)),
                        Invocation::Write(s.field.clone(), s.span),
                    ));
                }
                AstEvent::Stmt(Stmt::IndexAssign(s)) => {
                    raw.receivers.push((
                        receiver_types
                            .get(&s.array.id())
                            .cloned()
                            .unwrap_or_else(|| Arc::new(Receiver::Unknown)),
                        Invocation::IndexWrite(s.span),
                    ));
                }

                AstEvent::Stmt(Stmt::StaticFieldAssign(a)) => static_stores.push(a.span),
                AstEvent::Stmt(Stmt::SuperInit(_)) => raw.effect.unknown = true,
                AstEvent::Expr(expr) => match &expr.kind {
                    ExprKind::MethodCall { data } => {
                        // Resolved calls propagate their actual write/store
                        // effects below. A mutable argument alone does not make
                        // unrelated inputs opaque; spawning remains a boundary.
                        if data.spawn.is_some() {
                            raw.effect.unknown = true;
                        }
                        let alias = if let ExprKind::Var { name } = &data.object.kind {
                            aliases.get(name).copied().flatten()
                        } else {
                            None
                        };
                        if alias == Some(Alias::Rebound) {
                            raw.effect.unknown = true;
                        } else if let Some(Alias::Receiver(receiver)) = alias {
                            raw.direct_call(
                                expr.span(),
                                data.method.as_str().to_owned(),
                                &data.args,
                                &receiver_types,
                            );
                            raw.calls.last_mut().expect("recorded method call").0 =
                                Some(receiver.to_owned());
                        } else if let Some(path) = receiver_types.get(&data.object.id()) {
                            for arg in &data.args {
                                let actual = if data.method.as_str() == "sort_by"
                                    && let ExprKind::Var { name } = &arg.expr.kind
                                    && let Some(Some(Alias::Named(n))) = aliases.get(name)
                                {
                                    Arc::new(Receiver::Parameter((*n).to_owned()))
                                } else {
                                    receiver_types
                                        .get(&arg.expr.id())
                                        .cloned()
                                        .unwrap_or_else(|| Arc::new(Receiver::Unknown))
                                };
                                raw.receivers.push((actual, Invocation::MethodArgument));
                            }
                            raw.receivers.push((
                                path.clone(),
                                Invocation::Method(data.method.as_str().to_owned(), expr.span()),
                            ));
                        } else {
                            raw.effect.unknown = true;
                        }
                    }
                    ExprKind::Call { data } => {
                        if data.spawn.is_some()
                            || (aliases.get(&data.callee).copied().flatten()
                                == Some(Alias::Closure)
                                && data.args.iter().any(|a| {
                                    matches!(
                                        a.mode,
                                        CallArgMode::Reference {
                                            mut_span: Some(_),
                                            ..
                                        }
                                    )
                                }))
                        {
                            raw.effect.unknown = true;
                        }
                        match aliases.get(&data.callee) {
                            Some(Some(Alias::Closure)) => {}
                            Some(Some(Alias::Named(target))) => {
                                targets.insert(expr.id(), (*target).to_owned());
                                raw.direct_call(
                                    expr.span(),
                                    (*target).to_owned(),
                                    &data.args,
                                    &receiver_types,
                                );
                            }
                            Some(_) => {
                                raw.effect.invokes = true;
                                raw.effect.may_external = true;
                            }
                            None => raw.direct_call(
                                expr.span(),
                                data.callee.clone(),
                                &data.args,
                                &receiver_types,
                            ),
                        }
                    }
                    ExprKind::StaticCall { data } => {
                        raw.effect.unknown |= data.spawn.is_some();
                        raw.direct_call(
                            expr.span(),
                            format!("{}::{}", data.class, data.method),
                            &data.args,
                            &receiver_types,
                        );
                    }
                    ExprKind::New { data } => {
                        raw.constructor(
                            expr.id(),
                            data.class_name.clone(),
                            &data.args,
                            &receiver_types,
                        );
                    }
                    ExprKind::StaticField { .. } => raw.effect.may_external = true,
                    ExprKind::Select { data } => raw.select_sends(data, &receiver_types),
                    _ => {}
                },
                _ => {}
            }
        }
        returns::collect(body, &assigned, indexed, &receiver_types, targets, &mut raw);
        raw.effect.unknown |= static_stores
            .iter()
            .any(|span| !raw.payloads.writes.contains_key(span));
        raw
    }
}

pub(crate) mod returns;
pub(crate) mod storage;

// Symbolic receiver paths survive body offloading; declaration lookup happens
// in the shared workspace summary, never by guessing from a method spelling.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Receiver {
    Unknown,
    Callable(Arc<Receiver>),
    Invoke(Arc<Receiver>),
    Deferred(std::sync::OnceLock<Arc<Receiver>>),
    Spawn(Arc<Receiver>),
    Parameter(String),
    Local(Span, Option<Type>, Arc<Receiver>),
    Function(String, Vec<Arc<Receiver>>),
    Literal(Arc<Receiver>),
    SomeValue(Arc<Receiver>),
    Lock(&'static str, Arc<Receiver>),
    Protected(LockMode, Arc<Receiver>),
    Choice(Vec<Arc<Receiver>>),
    // A static call. The actuals type a module function reached by path.
    Variant(Type, String, Option<Arc<Receiver>>, Vec<Arc<Receiver>>),
    Declared(Type),
    Field(Arc<Receiver>, String),
    Element(Arc<Receiver>),
    MethodResult(Arc<Receiver>, String, Vec<Arc<Receiver>>),
    // Receiver paths may be requested before the visitor enters a
    // callback. Complete this edge at the method exit, after resolving
    // the lexical bindings of the closure body.
    Transform(Arc<Receiver>, String, std::sync::OnceLock<Arc<Receiver>>),
    CallbackInput(Arc<Receiver>, String),
    Payload(Arc<Receiver>, String, usize),
}
// Lexical value and callable result have distinct receiver types.
struct ReceiverBinding {
    target: Option<Arc<String>>,
    value: Option<Arc<Receiver>>,
}
fn receiver_path(
    expr: &Expr,
    scopes: &super::scopes::Scopes<ReceiverBinding>,
    values: &mut HashMap<ExprId, Option<Arc<Receiver>>>,
) -> Option<Arc<Receiver>> {
    if let Some(p) = values.get(&expr.id()) {
        return p.clone();
    }
    let result = (|| match &expr.kind {
        // An explicit result annotation is the same type witness as a local's
        // annotation. Inferring only from return expressions can lose an ADT's
        // other type arguments and make subsequent builtin reads opaque.
        ExprKind::Lambda { data } => Some(Arc::new(Receiver::Callable(Arc::new(
            data.return_type.as_ref().map_or_else(
                || Receiver::Deferred(Default::default()),
                |ty| Receiver::Declared(ty.clone()),
            ),
        )))),
        ExprKind::Var { name } => scopes
            .get(name)
            .map(|b| b.value.clone())
            .unwrap_or_else(|| Some(Arc::new(Receiver::Parameter(name.clone())))),
        ExprKind::Call { data } => {
            let callee = match scopes.get(&data.callee) {
                Some(binding) => match binding.target.as_ref() {
                    Some(name) => name.as_str(),
                    // The result type is shared, but each invocation has
                    // its own actuals in the storage equations.
                    None => {
                        return Some(Arc::new(Receiver::Local(
                            expr.span(),
                            None,
                            Arc::new(Receiver::Invoke(binding.value.clone()?)),
                        )));
                    }
                },
                None => data.callee.as_str(),
            };
            if callee == "Some" && data.args.len() == 1 {
                Some(Arc::new(Receiver::SomeValue(receiver_path(
                    &data.args[0].expr,
                    scopes,
                    values,
                )?)))
            } else {
                Some(Arc::new(Receiver::Function(
                    callee.to_owned(),
                    data.args
                        .iter()
                        .map(|a| {
                            receiver_path(&a.expr, scopes, values)
                                .unwrap_or_else(|| Arc::new(Receiver::Unknown))
                        })
                        .collect(),
                )))
            }
        }
        ExprKind::TryPropagate { expr } => Some(Arc::new(Receiver::MethodResult(
            receiver_path(expr, scopes, values)?,
            "unwrap".into(),
            Vec::new(),
        ))),
        ExprKind::Unary { data } => receiver_path(&data.expr, scopes, values),
        ExprKind::Binary { data } => match data.op {
            BinOp::Eq
            | BinOp::Ne
            | BinOp::Lt
            | BinOp::Le
            | BinOp::Gt
            | BinOp::Ge
            | BinOp::And
            | BinOp::Or => Some(Arc::new(Receiver::Declared(Type::Bool))),
            _ => receiver_path(&data.lhs, scopes, values)
                .or_else(|| receiver_path(&data.rhs, scopes, values)),
        },
        ExprKind::Ternary { data } => Some(Arc::new(Receiver::Choice(vec![
            receiver_path(&data.then_expr, scopes, values)?,
            receiver_path(&data.else_expr, scopes, values)?,
        ]))),
        ExprKind::Match { data } => {
            let mut choices = Vec::new();
            for arm in &data.arms {
                let value = match &arm.body {
                    MatchBody::Expr(e) => e,
                    MatchBody::Block(b) => match b.stmts.last() {
                        Some(Stmt::Expr(s)) => &s.expr,
                        Some(Stmt::Return(_) | Stmt::Break(_) | Stmt::Continue(_)) => continue,
                        _ => return None,
                    },
                };
                choices.push(values.get(&value.id())?.clone()?);
            }
            Some(Arc::new(Receiver::Choice(choices)))
        }
        // The checker unifies the elements of a literal. Keep its type
        // witness separate from provenance, which visits every element.
        ExprKind::ArrayLiteral { elements } => {
            let witness = elements
                .iter()
                .find_map(|e| receiver_path(e, scopes, values))
                .unwrap_or_else(|| Arc::new(Receiver::Unknown));
            Some(Arc::new(Receiver::Literal(witness)))
        }
        ExprKind::Integer { .. } => Some(Arc::new(Receiver::Declared(Type::I64))),
        ExprKind::String { .. } => Some(Arc::new(Receiver::Declared(Type::String))),
        ExprKind::Bool { .. } => Some(Arc::new(Receiver::Declared(Type::Bool))),
        ExprKind::Float { .. } => Some(Arc::new(Receiver::Declared(Type::F64))),
        ExprKind::Char { .. } => Some(Arc::new(Receiver::Declared(Type::Char))),
        ExprKind::StaticCall { data }
            if let Some(c) = super::builtin_constructors::BuiltinConstructor::resolve(
                &data.class,
                &data.method,
            ) && c.scheduler_lock()
                && let [arg] = data.args.as_slice() =>
        {
            let child = if let [ty] = data.type_args.as_slice() {
                Arc::new(Receiver::Declared(ty.clone()))
            } else {
                receiver_path(&arg.expr, scopes, values)?
            };
            Some(Arc::new(Receiver::Lock(c.class().source_name(), child)))
        }
        ExprKind::StaticCall { data }
            if data.class == "Option" && data.method == "Some" && data.args.len() == 1 =>
        {
            Some(Arc::new(Receiver::SomeValue(receiver_path(
                &data.args[0].expr,
                scopes,
                values,
            )?)))
        }
        ExprKind::StaticCall { data } => {
            let ty = if data.type_args.is_empty() {
                Type::Named(data.class.clone())
            } else {
                Type::Generic(data.class.clone(), data.type_args.clone())
            };
            // An inferred repeated element supplies the type when no type
            // arguments are written. Resolve the owner before using it.
            let seed = if data.type_args.is_empty()
                && data.method == "with_len"
                && let [_, value] = data.args.as_slice()
            {
                receiver_path(&value.expr, scopes, values)
            } else {
                None
            };
            let actuals = if data.type_args.is_empty() {
                data.args
                    .iter()
                    .map(|a| {
                        receiver_path(&a.expr, scopes, values)
                            .unwrap_or_else(|| Arc::new(Receiver::Unknown))
                    })
                    .collect()
            } else {
                Vec::new()
            };
            Some(Arc::new(Receiver::Variant(
                ty,
                data.method.clone(),
                seed,
                actuals,
            )))
        }
        ExprKind::New { data } => {
            Some(Arc::new(Receiver::Declared(if data.type_args.is_empty() {
                Type::Named(data.class_name.clone())
            } else {
                Type::Generic(data.class_name.clone(), data.type_args.clone())
            })))
        }
        ExprKind::FieldAccess { object, field, .. } => Some(Arc::new(Receiver::Field(
            receiver_path(object, scopes, values)?,
            field.clone(),
        ))),
        ExprKind::Index { array, .. } => Some(Arc::new(Receiver::Element(receiver_path(
            array, scopes, values,
        )?))),
        ExprKind::MethodCall { data }
            if data.args.len() == 1
                && super::intrinsics::AdtMethod::from_graph_name(&data.method)
                    .is_some_and(|m| m.callback()) =>
        {
            Some(Arc::new(Receiver::Transform(
                receiver_path(&data.object, scopes, values)?,
                data.method.to_string(),
                Default::default(),
            )))
        }
        ExprKind::MethodCall { data } => Some(Arc::new(Receiver::MethodResult(
            receiver_path(&data.object, scopes, values)?,
            data.method.as_str().to_owned(),
            data.args
                .iter()
                .map(|arg| {
                    receiver_path(&arg.expr, scopes, values)
                        .unwrap_or_else(|| Arc::new(Receiver::Unknown))
                })
                .collect(),
        ))),
        _ => None,
    })();
    let result = if expr.spawn_keyword().is_some() {
        result.map(|v| Arc::new(Receiver::Spawn(v)))
    } else {
        result
    };
    values.insert(expr.id(), result.clone());
    result
}
fn receiver_inputs(
    e: &Expr,
    scopes: &super::scopes::Scopes<ReceiverBinding>,
    values: &mut HashMap<ExprId, Option<Arc<Receiver>>>,
    bindings: &mut HashMap<String, Arc<Receiver>>,
    callback_inputs: &mut HashMap<Span, Arc<Receiver>>,
) {
    // Keep the lexical receiver until declaration resolution.
    // Only an intrinsic transform can select a callback input.
    if let ExprKind::MethodCall { data } = &e.kind
        && let [arg] = data.args.as_slice()
        && let ExprKind::Lambda { data: lambda } = &arg.expr.kind
        && let [param] = lambda.params.as_slice()
        && param.ty.is_none()
        && super::intrinsics::AdtMethod::from_graph_name(&data.method).is_some_and(|m| m.callback())
        && let Some(base) = receiver_path(&data.object, scopes, values)
    {
        callback_inputs.insert(
            param.span,
            Arc::new(Receiver::Local(
                param.span,
                None,
                Arc::new(Receiver::CallbackInput(base, data.method.to_string())),
            )),
        );
    }
    if let ExprKind::Select { data } = &e.kind {
        for case in &data.cases {
            if let SelectCaseKind::Join {
                binding,
                task,
                cancel_aware,
            } = &case.kind
                && let Some(v) = receiver_path(task, scopes, values)
            {
                let value = Arc::new(Receiver::MethodResult(
                    v,
                    if *cancel_aware { "join_result" } else { "join" }.into(),
                    Vec::new(),
                ));
                bindings.insert(binding.clone(), value);
            }
        }
    }
}

fn finish_receiver(
    e: &Expr,
    scopes: &super::scopes::Scopes<ReceiverBinding>,
    values: &mut HashMap<ExprId, Option<Arc<Receiver>>>,
) {
    if let Some(path) = receiver_path(e, scopes, values)
        && let Receiver::Transform(_, _, edge) = path.as_ref()
        && let ExprKind::MethodCall { data } = &e.kind
        && let [arg] = data.args.as_slice()
    {
        let result =
            receiver_path(&arg.expr, scopes, values).map(|v| Arc::new(Receiver::Invoke(v)));
        if let Some(v) = result {
            let _ = edge.set(v);
        }
    }
}

fn receiver_paths(
    body: &Block,
    assigned: &std::collections::HashSet<Span>,
    raw: &mut Raw,
) -> HashMap<ExprId, Arc<Receiver>> {
    let mut scopes = super::scopes::Scopes::with_frame([]);
    let mut values = HashMap::new();
    let mut patterns = HashMap::new();
    let mut bindings = HashMap::new();
    let mut exits: Vec<Vec<Arc<Receiver>>> = Vec::new();
    let mut callback_inputs = HashMap::new();
    for event in AstWalk::new(AstEvent::Block(body)) {
        match event {
            AstEvent::Lambda(l) => {
                exits.push(Vec::new());
                for p in &l.kind.params {
                    if let Some(input) = callback_inputs.remove(&p.span) {
                        bindings.insert(p.name.clone(), input);
                    } else if let Some(ty) = &p.ty {
                        bindings.insert(
                            p.name.clone(),
                            Arc::new(Receiver::Local(
                                p.span,
                                Some(ty.parameter_value_type().clone()),
                                Arc::new(Receiver::Unknown),
                            )),
                        );
                    }
                }
            }
            AstEvent::ExitStmt(Stmt::Return(ret)) if let Some(results) = exits.last_mut() => {
                if let Some(v) = &ret.value {
                    results.push(
                        receiver_path(v, &scopes, &mut values)
                            .unwrap_or_else(|| Arc::new(Receiver::Unknown)),
                    );
                }
            }
            AstEvent::ExitExpr(e) if let ExprKind::Lambda { data } = &e.kind => {
                let mut results = exits.pop().expect("entered lambda");
                let result = match &data.body {
                    LambdaBody::Expr(body) => receiver_path(body, &scopes, &mut values),
                    LambdaBody::Block(_) if results.len() > 1 => {
                        Some(Arc::new(Receiver::Choice(results)))
                    }
                    LambdaBody::Block(_) => results.pop(),
                };
                if let Some(path) = receiver_path(e, &scopes, &mut values)
                    && let Receiver::Callable(path) = path.as_ref()
                    && let Receiver::Deferred(edge) = path.as_ref()
                    && let Some(result) = &result
                {
                    let _ = edge.set(result.clone());
                }
            }
            AstEvent::EnterScope => scopes.push(),
            AstEvent::ExitScope => scopes.pop(),
            AstEvent::LockBinding(b) => {
                let value = values
                    .get(&b.target.id())
                    .cloned()
                    .flatten()
                    .map(|p| Arc::new(Receiver::Protected(b.mode, p)));
                scopes.insert(
                    b.name.to_owned(),
                    ReceiverBinding {
                        target: None,
                        value,
                    },
                );
            }
            AstEvent::Bind(name) => scopes.insert(
                name.to_owned(),
                ReceiverBinding {
                    target: None,
                    value: bindings.remove(name),
                },
            ),
            AstEvent::Stmt(Stmt::For(s)) => {
                if let Some(p) = receiver_path(&s.iterable, &scopes, &mut values) {
                    bindings.insert(s.name.clone(), Arc::new(Receiver::Element(p)));
                }
            }
            AstEvent::ExitStmt(Stmt::Let(s)) => {
                let init = values.get(&s.init.id()).cloned().flatten();
                let p = if assigned.contains(&s.span) || s.ty.is_some() {
                    Some(Arc::new(Receiver::Local(
                        s.span,
                        s.ty.clone(),
                        init.unwrap_or_else(|| Arc::new(Receiver::Unknown)),
                    )))
                } else {
                    init
                };
                let target = match &s.init.kind {
                    ExprKind::Var { name } if !assigned.contains(&s.span) => match scopes.get(name)
                    {
                        Some(b) => b.target.clone(),
                        None => Some(Arc::new(name.clone())),
                    },
                    _ => None,
                };
                scopes.insert(s.name.clone(), ReceiverBinding { value: p, target });
            }
            AstEvent::ExitStmt(Stmt::Assign(s)) => {
                if let Some(path) = scopes.get(&s.name).and_then(|b| b.value.as_ref())
                    && let Receiver::Local(span, ..) = path.as_ref()
                {
                    let source = values
                        .get(&s.value.id())
                        .cloned()
                        .flatten()
                        .unwrap_or_else(|| Arc::new(Receiver::Unknown));
                    raw.receivers.push((source, Invocation::Update(*span)));
                }
            }
            AstEvent::ExitExpr(e) => {
                finish_receiver(e, &scopes, &mut values);
            }
            AstEvent::Expr(e) => {
                receiver_inputs(e, &scopes, &mut values, &mut bindings, &mut callback_inputs);
                if let ExprKind::Match { data } = &e.kind
                    && let Some(p) = receiver_path(&data.scrutinee, &scopes, &mut values)
                {
                    for arm in &data.arms {
                        patterns.insert(arm.pattern.id(), p.clone());
                    }
                }
            }
            AstEvent::Pattern(p) => {
                let parent = patterns.remove(&p.id());
                match p {
                    Pattern::Binding { name, .. } => {
                        if let Some(p) = parent {
                            bindings.insert(name.clone(), p);
                        }
                    }
                    Pattern::ClassDowncast {
                        class_name,
                        binding,
                        ..
                    } if binding != "_" => {
                        if let Some(p) = parent {
                            bindings.insert(
                                binding.clone(),
                                Arc::new(Receiver::Payload(p, class_name.clone(), 0)),
                            );
                        }
                    }
                    Pattern::EnumVariantTuple {
                        enum_name,
                        variant,
                        fields,
                        ..
                    } => {
                        let parent = parent.or_else(|| {
                            (!enum_name.is_empty()).then(|| {
                                Arc::new(Receiver::Declared(Type::Named(enum_name.clone())))
                            })
                        });
                        if let Some(p) = parent {
                            for (index, child) in fields.iter().enumerate() {
                                patterns.insert(
                                    child.id(),
                                    Arc::new(Receiver::Payload(p.clone(), variant.clone(), index)),
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    values
        .into_iter()
        .filter_map(|(id, p)| p.map(|p| (id, p)))
        .collect()
}
fn scalar(ty: &Type) -> bool {
    matches!(
        ty,
        Type::I8
            | Type::I16
            | Type::I32
            | Type::I64
            | Type::U8
            | Type::U16
            | Type::U32
            | Type::U64
            | Type::F64
            | Type::Bool
            | Type::Char
            | Type::String
    )
}
pub(super) fn builtin_array_mutator(ty: &Type, method: &str) -> Option<&'static str> {
    use crate::semantic::builtin_types::{self, BuiltinTypeId};
    if !matches!(ty, Type::FixedArray(..)) && !builtin_types::is(ty, BuiltinTypeId::Array) {
        return None;
    }
    match method {
        "push" => Some("push"),
        "pop" => Some("pop"),
        "fill" => Some("fill"),
        "insert" => Some("insert"),
        "remove" => Some("remove"),
        "swap" => Some("swap"),
        "sort" => Some("sort"),
        "sort_by" => Some("sort_by"),
        _ => None,
    }
}

pub(super) fn builtin_reader(ty: &Type, method: &str) -> bool {
    use crate::semantic::builtin_types::{self, BuiltinTypeId as B};
    if *ty == Type::String
        && matches!(
            method,
            "len" | "is_empty" | "parse_int" | "parse_i64" | "parse_f64" | "split" | "contains"
        )
    {
        return true;
    }
    if method == "to_string" && scalar(ty) {
        return true;
    }
    builtin_types::resolve(ty).is_some_and(|r| match r.id {
        // Output also uses the conversion contract for implicit display.
        B::FrozenArray => matches!(method, "len" | "is_empty" | "to_string"),
        B::FrozenMap => matches!(
            method,
            "len" | "is_empty" | "get_or" | "get" | "contains" | "to_string"
        ),
        B::Array => matches!(
            method,
            "len"
                | "is_empty"
                | "index_of"
                | "contains"
                | "content_equals"
                | "to_string"
                | "slice"
                | "concat"
                | "join"
                | "freeze"
        ),
        B::Map => matches!(
            method,
            "len"
                | "is_empty"
                | "get_or"
                | "contains"
                | "get"
                | "to_string"
                | "keys"
                | "values"
                | "entries"
                | "freeze"
        ),
        // AtomicLoad has no storage write or retained result in the intrinsic
        // catalog; synchronization effects are tracked independently.
        B::AtomicI64 | B::AtomicBool => method == "load",
        B::Task | B::LocalTask => matches!(method, "join" | "join_result"),
        B::Option => matches!(
            method,
            "is_some" | "is_none" | "unwrap" | "expect" | "unwrap_or" | "?"
        ),
        B::Result => matches!(
            method,
            "is_ok" | "is_err" | "unwrap" | "unwrap_err" | "unwrap_or" | "expect" | "?"
        ),
        _ => false,
    })
}
// Projections borrow declaration subtrees. Only newly constructed heads
// (e.g. Option<V> from Map.get) need allocation, and share their children.
#[derive(Clone)]
enum View<'a> {
    Source(&'a Type, FileId),
    Built(std::rc::Rc<(Type, Vec<View<'a>>, FileId)>),
}

impl std::ops::Deref for View<'_> {
    type Target = Type;
    fn deref(&self) -> &Type {
        match self {
            Self::Source(ty, _) => ty,
            Self::Built(node) => &node.0,
        }
    }
}

impl<'a> View<'a> {
    fn file(&self) -> FileId {
        match self {
            Self::Source(_, file) => *file,
            Self::Built(node) => node.2,
        }
    }
    fn built(head: Type, args: Vec<Self>, file: FileId) -> Self {
        #[cfg(test)]
        {
            TYPE_NODES.set(TYPE_NODES.get() + 1);
            CHILD_SLOTS.set(CHILD_SLOTS.get() + args.len());
        }
        Self::Built(std::rc::Rc::new((head, args, file)))
    }

    fn generic(name: &str, args: Vec<Self>, file: FileId) -> Self {
        Self::built(Type::Generic(name.into(), Vec::new()), args, file)
    }

    fn child(&self, index: usize) -> Option<Self> {
        match self {
            Self::Built(node) => node.1.get(index).cloned(),
            Self::Source(Type::Generic(_, args), file) => {
                args.get(index).map(|t| Self::Source(t, *file))
            }
            Self::Source(Type::Fn(_, result) | Type::Closure(_, result), file) if index == 0 => {
                Some(Self::Source(result, *file))
            }
            Self::Source(Type::Array(t) | Type::FixedArray(t, _), file) if index == 0 => {
                Some(Self::Source(t, *file))
            }
            _ => None,
        }
    }

    fn substitute(
        &self,
        ty: &'a Type,
        bindings: &HashMap<&str, usize>,
        file: FileId,
    ) -> Option<Self> {
        #[cfg(test)]
        SUBSTITUTIONS.set(SUBSTITUTIONS.get() + 1);
        match ty {
            Type::Named(n) if let Some(i) = bindings.get(n.as_str()) => self.child(*i),
            Type::Generic(n, args) => Some(Self::generic(
                n,
                args.iter()
                    .map(|t| self.substitute(t, bindings, file))
                    .collect::<Option<_>>()?,
                file,
            )),
            Type::Array(t) => Some(Self::generic(
                "Array",
                vec![self.substitute(t, bindings, file)?],
                file,
            )),
            Type::FixedArray(t, len) => Some(Self::built(
                Type::FixedArray(Box::new(Type::Void), *len),
                vec![self.substitute(t, bindings, file)?],
                file,
            )),
            _ => Some(Self::Source(ty, file)),
        }
    }
}

#[derive(Hash, PartialEq, Eq)]
enum Head {
    // Receiver inference compares callable result views, not call signatures.
    Callable,
    Class(usize),
    Enum(usize),
    Interface(usize),
    Builtin(super::builtin_types::BuiltinTypeId),
    Fixed(u64),
    Leaf(Type),
    Scoped(FileId, usize, Type),
}

// One index per declaration snapshot. Addresses accelerate identity of
// live input nodes only. Keep each constructed view alive until the whole
// solve finishes. Equality uses declaration identities and ordered child IDs.
#[derive(Default)]
struct TypeIndex<'a> {
    ids: HashMap<(*const Type, FileId), (usize, View<'a>)>,
    shapes: HashMap<(Head, Vec<usize>), usize>,
    immutable: Vec<bool>,
    members: HashMap<(usize, *const Type), Option<View<'a>>>,
    scope: usize,
    member_owners: HashMap<(usize, bool), HashMap<String, Option<usize>>>,
}

impl<'a> TypeIndex<'a> {
    fn declaring_class(
        &mut self,
        decls: &Declarations<'_>,
        mut id: usize,
        field: &str,
        method: bool,
    ) -> Option<usize> {
        let mut visited = Vec::new();
        let result = loop {
            if let Some(v) = self
                .member_owners
                .get(&(id, method))
                .and_then(|m| m.get(field))
            {
                break *v;
            }
            if visited.len() >= decls.classes.len() {
                break None;
            }
            visited.push(id);
            #[cfg(test)]
            FIELD_LOOKUPS.set(FIELD_LOOKUPS.get() + 1);
            if (method && decls.method_results.contains_key(&(id, field)))
                || (!method && decls.fields.contains_key(&(id, field)))
            {
                break Some(id);
            }
            let class = decls.classes[id];
            let Some(base) = class
                .base_class
                .as_ref()
                .and_then(|b| decls.class_names.lookup(class.span.file_id, &b.spelling()))
            else {
                break None;
            };
            if !decls.class_parameters[base].is_empty() {
                break None;
            }
            id = base;
        };
        for owner in visited {
            self.member_owners
                .entry((owner, method))
                .or_default()
                .insert(field.to_owned(), result);
        }
        result
    }

    fn head(&self, ty: &View<'a>, decls: &Declarations<'_>) -> Head {
        use super::builtin_types::BuiltinTypeId as B;
        let file = ty.file();
        match &**ty {
            Type::Array(_) => Head::Builtin(B::Array),
            Type::FixedArray(_, n) => Head::Fixed(*n),
            Type::Generic(n, _) if n == "$Callable" => Head::Callable,
            Type::Named(n) | Type::Generic(n, _) => {
                if let Some(kind) = decls.collection(file, n).and_then(B::from_name) {
                    Head::Builtin(kind)
                } else if let Some(i) = decls.class_names.lookup(file, n) {
                    Head::Class(i)
                } else if let Some(i) = decls.enum_names.lookup(file, n) {
                    Head::Enum(i)
                } else if let Some(i) = decls.interface_names.lookup(file, n) {
                    Head::Interface(i)
                } else if let Some(kind) = B::from_name(n) {
                    Head::Builtin(kind)
                } else {
                    Head::Scoped(file, self.scope, Type::Named(n.clone()))
                }
            }
            Type::Fn(..) | Type::Closure(..) => Head::Callable,
            Type::Reference(..) => Head::Scoped(file, self.scope, (**ty).clone()),
            other => Head::Leaf(other.clone()),
        }
    }

    fn id(&mut self, ty: &View<'a>, decls: &Declarations<'_>) -> usize {
        let key = (std::ptr::from_ref(&**ty), ty.file());
        if let Some(&(id, _)) = self.ids.get(&key) {
            return id;
        }
        #[cfg(test)]
        CANONICAL_VISITS.set(CANONICAL_VISITS.get() + 1);
        let head = self.head(ty, decls);
        let mut children = Vec::new();
        while let Some(child) = ty.child(children.len()) {
            children.push(self.id(&child, decls));
        }
        // Freezing is shallow. A collection can discharge a mutable
        // origin only when every argument has the same structural proof.
        let id = *self
            .shapes
            .entry((head, children))
            .or_insert_with_key(|(head, args)| {
                use super::builtin_types::BuiltinTypeId as B;
                let immutable = match head {
                    Head::Leaf(t) => scalar(t),
                    Head::Builtin(B::FrozenArray | B::Option) => {
                        args.len() == 1 && self.immutable[args[0]]
                    }
                    Head::Builtin(B::FrozenMap | B::Result) => {
                        args.len() == 2 && args.iter().all(|&id| self.immutable[id])
                    }
                    _ => false,
                };
                let id = self.immutable.len();
                self.immutable.push(immutable);
                id
            });
        self.ids.insert(key, (id, ty.clone()));
        id
    }

    fn project(
        &mut self,
        owner: &View<'a>,
        member: &'a Type,
        bindings: &HashMap<&str, usize>,
        file: FileId,
        decls: &Declarations<'_>,
    ) -> Option<View<'a>> {
        if bindings.is_empty() {
            return Some(View::Source(member, file));
        }
        if !matches!(
            member,
            Type::Generic(..) | Type::Array(_) | Type::FixedArray(..)
        ) {
            return owner.substitute(member, bindings, file);
        }
        #[cfg(test)]
        MEMBER_REQUESTS.set(MEMBER_REQUESTS.get() + 1);
        // Each field and variant position owns its type in the snapshot.
        let key = (self.id(owner, decls), std::ptr::from_ref(member));
        self.members
            .entry(key)
            .or_insert_with(|| {
                #[cfg(test)]
                MEMBER_MISSES.set(MEMBER_MISSES.get() + 1);
                owner.substitute(member, bindings, file)
            })
            .clone()
    }
}

struct ReceiverResolver<'a, 'b> {
    types: &'b mut TypeIndex<'a>,
    updates: HashMap<Span, Vec<&'a Arc<Receiver>>>,
    origins: HashMap<usize, Option<Vec<usize>>>,
    locals: HashMap<usize, bool>,
    sources: &'a [Option<Vec<usize>>],
    params: HashMap<&'a str, (usize, &'a Type)>,
    cache: HashMap<usize, (Option<View<'a>>, Option<usize>)>,
    payloads: returns::Payloads,
    file: crate::diagnostics::FileId,
    decls: &'a Declarations<'a>,
}
impl<'a> ReceiverResolver<'a, '_> {
    fn local_collection(&mut self, mut receiver: &'a Arc<Receiver>) -> bool {
        let mut path = Vec::new();
        let local = loop {
            let key = Arc::as_ptr(receiver) as usize;
            if let Some(&v) = self.locals.get(&key) {
                break v;
            }
            #[cfg(test)]
            LOCAL_VISITS.set(LOCAL_VISITS.get() + 1);
            path.push(key);
            match receiver.as_ref() {
                Receiver::Local(span, _, init) if !self.updates.contains_key(span) => {
                    receiver = init
                }
                Receiver::Literal(_) => break true,
                Receiver::Variant(Type::Named(owner) | Type::Generic(owner, _), method, ..) => {
                    break self
                        .decls
                        .collection(self.file, owner)
                        .is_some_and(|owner| {
                            crate::stdlib_schema::collection_allocation(owner, method).is_some()
                        });
                }
                _ => break false,
            }
        };
        for key in path {
            self.locals.insert(key, local);
        }
        local
    }

    fn fallback_argument(&self, ty: &View<'_>, method: &str) -> Option<usize> {
        use super::builtin_types::{self, BuiltinTypeId as B};
        if self.user_declared(ty) {
            return None;
        }
        match (builtin_types::resolve(ty)?.id, method) {
            (B::Map | B::FrozenMap, "get_or") => Some(1),
            (B::Option | B::Result, "unwrap_or") => Some(0),
            _ => None,
        }
    }

    fn builtin_mutator(&self, ty: &View<'_>, method: &str) -> bool {
        use super::builtin_types::{self, BuiltinTypeId as B};
        self.builtin_reader(ty, "len")
            && match builtin_types::resolve(ty).map(|r| r.id) {
                Some(B::Map) => matches!(method, "insert" | "remove" | "increment"),
                Some(B::Array) => builtin_array_mutator(ty, method).is_some(),
                _ => false,
            }
    }

    fn transform(&self, ty: &View<'_>, method: &str) -> Option<super::intrinsics::AdtTransform> {
        let op = super::intrinsics::AdtMethod::from_graph_name(method)?;
        let owner = super::builtin_types::resolve(ty)?.id;
        let transform = op.transform(owner)?;
        (!self.user_declared(ty)).then_some(transform)
    }

    fn shared_operation(&self, ty: Option<&View<'_>>, method: &str) -> bool {
        ty.is_some_and(|ty| {
            self.builtin_reader(ty, method)
                || self.synchronized_access(ty, method)
                || self.transform(ty, method).is_some()
        })
    }

    fn synchronized_access(&self, ty: &View<'_>, method: &str) -> bool {
        use super::intrinsics::{self, MethodLookup};
        !self.user_declared(ty)
            && matches!(intrinsics::lookup(&**ty, method), MethodLookup::Intrinsic(sig)
                if sig.intrinsic.synchronized_access())
    }

    fn record_storage_intrinsic(
        &mut self,
        ty: &View<'_>,
        method: &str,
        node: usize,
        args: &[usize],
    ) -> bool {
        if let Some(transform) = self.transform(ty, method)
            && let [callback, base] = args
        {
            self.payloads.transform(node, *callback, *base, transform);
            return true;
        }
        if let Some((operand, role)) = self.synchronized_storage(ty, method) {
            self.payloads
                .synchronized_storage(node, args, operand, role);
            return true;
        }
        false
    }

    fn synchronized_storage(&self, ty: &View<'_>, method: &str) -> Option<(usize, returns::Role)> {
        use super::intrinsics::{self, MethodLookup};
        if self.user_declared(ty) {
            return None;
        }
        match intrinsics::lookup(&**ty, method) {
            MethodLookup::Intrinsic(sig) => sig.intrinsic.synchronized_storage(),
            _ => None,
        }
    }

    fn builtin_reader(&self, ty: &View<'_>, method: &str) -> bool {
        !self.user_declared(ty) && builtin_reader(ty, method)
    }

    fn user_declared(&self, ty: &View<'_>) -> bool {
        match &**ty {
            Type::Named(n) | Type::Generic(n, _) => {
                self.decls
                    .class_names
                    .lookup(ty.file(), n)
                    .is_some_and(|id| self.decls.classes[id].abi_storage.is_none())
                    || self.decls.enum_names.lookup(ty.file(), n).is_some()
            }
            _ => false,
        }
    }

    fn owner(&self, ty: &View<'a>, interfaces: &DeclNames<'_>) -> Option<String> {
        let (Type::Named(name) | Type::Generic(name, _)) = &**ty else {
            return None;
        };
        self.decls
            .class_names
            .lookup(ty.file(), name)
            .or_else(|| {
                interfaces
                    .lookup(ty.file(), name)
                    .map(|id| self.decls.classes.len() + id)
            })
            .map(|id| id.to_string())
    }

    fn resolve(&mut self, receiver: &'a Arc<Receiver>) -> Option<View<'a>> {
        let key = Arc::as_ptr(receiver) as usize;
        if let Some((ty, _)) = self.cache.get(&key) {
            return ty.clone();
        }
        // A later argument can be the first use of a long chain of
        // projections. Resolve the shared DAG in postorder without relying
        // on an earlier use to have populated the cache.
        let mut pending = vec![(receiver, false)];
        while let Some((path, exit)) = pending.pop() {
            if self.cache.contains_key(&(Arc::as_ptr(path) as usize)) {
                continue;
            }
            if !exit {
                pending.push((path, true));
                match path.as_ref() {
                    Receiver::Local(_, _, p)
                    | Receiver::Callable(p)
                    | Receiver::Invoke(p)
                    | Receiver::Spawn(p)
                    | Receiver::Literal(p)
                    | Receiver::Protected(_, p)
                    | Receiver::Lock(_, p)
                    | Receiver::SomeValue(p)
                    | Receiver::Element(p)
                    | Receiver::Field(p, _)
                    | Receiver::CallbackInput(p, _)
                    | Receiver::Payload(p, ..) => pending.push((p, false)),
                    Receiver::MethodResult(p, _, args) => {
                        pending.push((p, false));
                        pending.extend(args.iter().map(|arg| (arg, false)));
                    }
                    Receiver::Deferred(edge) => {
                        if let Some(v) = edge.get() {
                            pending.push((v, false));
                        }
                    }
                    Receiver::Transform(p, _, edge) => {
                        pending.push((p, false));
                        if let Some(v) = edge.get() {
                            pending.push((v, false));
                        }
                    }
                    Receiver::Choice(arms) | Receiver::Function(_, arms) => {
                        pending.extend(arms.iter().map(|p| (p, false)))
                    }
                    Receiver::Variant(_, _, seed, actuals) => {
                        pending.extend(seed.iter().chain(actuals).map(|p| (p, false)))
                    }
                    _ => {}
                }
            } else {
                self.resolve_node(path);
            }
        }
        self.cached(receiver)
    }

    fn cached(&self, path: &Arc<Receiver>) -> Option<View<'a>> {
        self.cache[&(Arc::as_ptr(path) as usize)].0.clone()
    }

    fn resolve_node(&mut self, receiver: &'a Arc<Receiver>) {
        let key = Arc::as_ptr(receiver) as usize;
        #[cfg(test)]
        RECEIVER_RESOLUTIONS.with(|count| count.set(count.get() + 1));
        let result = self.resolve_path(receiver).map(|ty| {
            if let Type::Generic(name, _) = &*ty
                && let Some(kind) = self.decls.collection(ty.file(), name)
                && name != kind
            {
                let children = match &ty {
                    View::Source(Type::Generic(_, a), file) => {
                        a.iter().map(|t| View::Source(t, *file)).collect()
                    }
                    View::Built(node) => node.1.clone(),
                    _ => unreachable!(),
                };
                return View::generic(kind, children, ty.file());
            }
            ty
        });
        let root = match receiver.as_ref() {
            Receiver::Parameter(n) => self.params.get(n.as_str()).map(|(i, _)| *i),
            Receiver::Protected(_, p)
            | Receiver::Element(p)
            | Receiver::Field(p, _)
            | Receiver::Payload(p, _, _) => self.root(p),
            Receiver::MethodResult(p, method, _)
                if matches!(method.as_str(), "get" | "unwrap" | "expect")
                    && self
                        .cache
                        .get(&(Arc::as_ptr(p) as usize))
                        .and_then(|v| v.0.as_ref())
                        .is_some_and(|ty| self.builtin_reader(ty, method)) =>
            {
                self.root(p)
            }
            _ => None,
        };
        self.cache.insert(key, (result, root));
    }

    // All writes to a lexical binding participate before resolving
    // uses. This includes a later assignment on a loop back-edge.
    fn formal(&mut self, path: &'a Arc<Receiver>) -> Option<Vec<usize>> {
        if let Receiver::Parameter(n) = path.as_ref() {
            return self.params.get(n.as_str()).map(|p| vec![p.0]);
        }
        let key = |p: &Arc<Receiver>| Arc::as_ptr(p) as usize;
        let root = key(path);
        if let Some(result) = self.origins.get(&root) {
            return result.clone();
        }
        // Discover the as yet unresolved part of the dependency graph.
        // Previously solved nodes are closed under all assignment edges.
        // Propagate distinct witnesses back over new edges, including cycles,
        // before publishing any of the new results.
        let mut work = vec![path];
        let mut users = HashMap::<usize, Vec<usize>>::new();
        let mut facts = Vec::new();
        while let Some(p) = work.pop() {
            let id = key(p);
            if self.origins.contains_key(&id) {
                continue;
            }
            self.origins.insert(id, Some(Vec::new()));
            #[cfg(test)]
            ORIGIN_VISITS.set(ORIGIN_VISITS.get() + 1);
            let mut depend = |q: &'a Arc<Receiver>| {
                let source = key(q);
                users.entry(source).or_default().push(id);
                work.push(q);
            };
            match p.as_ref() {
                Receiver::Parameter(n) => {
                    facts.push((id, self.params.get(n.as_str()).map(|p| p.0)))
                }
                Receiver::Local(span, _, init) => {
                    depend(init);
                    if let Some(v) = self.updates.get(span) {
                        for q in v {
                            depend(q);
                        }
                    }
                }
                Receiver::Choice(v) => v.iter().for_each(depend),
                Receiver::Function(name, args)
                    if !self.params.contains_key(name.as_str())
                        && let Some(callee) = self.decls.function_names.lookup(self.file, name)
                        && let Some(indices) = &self.sources[callee] =>
                {
                    for &i in indices {
                        if let Some(actual) = args.get(i) {
                            depend(actual)
                        } else {
                            facts.push((id, None));
                        }
                    }
                }
                Receiver::Declared(t)
                    if scalar(t)
                        || matches!(t,Type::Named(n)|Type::Generic(n,_) if self.decls.class_names.lookup(self.file,n).is_some_and(|c|self.decls.classes[c].fields.iter().all(|f|scalar(&f.ty)))) =>
                    {}

                Receiver::Protected(_, b)
                | Receiver::Field(b, _)
                | Receiver::Payload(b, ..)
                | Receiver::Element(b) => depend(b),
                Receiver::MethodResult(b, m, args)
                    if self
                        .resolve(b)
                        .is_some_and(|ty| self.fallback_argument(&ty, m).is_some()) =>
                {
                    let ty = self.resolve(b).expect("resolved fallback receiver");
                    let index = self
                        .fallback_argument(&ty, m)
                        .expect("resolved fallback method");
                    depend(b);
                    if let Some(fallback) = args.get(index) {
                        depend(fallback);
                    } else {
                        facts.push((id, None));
                    }
                }
                Receiver::MethodResult(b, m, _)
                    if matches!(m.as_str(), "unwrap" | "expect" | "get")
                        && self.resolve(b).is_some_and(|t| self.builtin_reader(&t, m)) =>
                {
                    depend(b)
                }
                _ => facts.push((id, None)),
            }
        }
        for (&id, targets) in &users {
            match &self.origins[&id] {
                Some(slots) if slots.is_empty() => {}
                Some(slots) => {
                    for &target in targets {
                        facts.extend(slots.iter().map(|&slot| (target, Some(slot))));
                    }
                }
                None => facts.extend(targets.iter().map(|&target| (target, None))),
            }
        }
        let mut seen = std::collections::HashSet::new();
        while let Some((id, origin)) = facts.pop() {
            if !seen.insert((id, origin)) {
                continue;
            }
            if let Some(v) = self.origins.get_mut(&id) {
                if let Some(slot) = origin {
                    if let Some(slots) = v {
                        slots.push(slot);
                    }
                } else {
                    *v = None;
                }
            }
            if let Some(next) = users.get(&id) {
                facts.extend(next.iter().map(|&user| (user, origin)));
            }
        }
        self.origins[&root].clone()
    }

    fn method_result(&mut self, ty: &View<'a>, method: &str) -> Option<View<'a>> {
        let (Type::Named(name) | Type::Generic(name, _)) = &**ty else {
            return None;
        };
        let owner = self.decls.class_names.lookup(ty.file(), name)?;
        let id = self
            .types
            .declaring_class(self.decls, owner, method, true)?;
        self.types.project(
            ty,
            self.decls.method_results[&(id, method)],
            &self.decls.class_parameters[id],
            self.decls.classes[id].span.file_id,
            self.decls,
        )
    }

    fn root(&self, receiver: &Arc<Receiver>) -> Option<usize> {
        self.cache.get(&(Arc::as_ptr(receiver) as usize))?.1
    }

    fn choice_type(&mut self, arms: &'a [Arc<Receiver>]) -> Option<View<'a>> {
        static NEVER: Type = Type::Never;
        // Only merge agreeing result types. A branch is never a
        // witness for which parameter owns the selected storage.
        let mut chosen: Option<View<'a>> = None;
        for arm in arms {
            let other = self.cached(arm)?;
            if *other == Type::Never {
                continue;
            }
            if let Some(ty) = &chosen {
                if !std::ptr::eq(&**ty, &*other)
                    && self.types.id(ty, self.decls) != self.types.id(&other, self.decls)
                {
                    return None;
                }
            } else {
                chosen = Some(other);
            }
        }
        chosen.or(Some(View::Source(&NEVER, self.file)))
    }

    fn reader_result(&self, ty: View<'a>, method: &str) -> Option<View<'a>> {
        use super::builtin_types::{self, BuiltinTypeId as B};
        static INTEGER: Type = Type::I64;
        static FLOAT: Type = Type::F64;
        static STRING: Type = Type::String;
        static BOOL: Type = Type::Bool;
        match method {
            "slice" | "concat" => Some(ty),
            "join"
                if matches!(
                    builtin_types::resolve(&ty).map(|r| r.id),
                    Some(B::Task | B::LocalTask)
                ) =>
            {
                ty.child(0)
            }
            "join_result" => Some(View::generic(
                "Result",
                vec![ty.child(0)?, View::generic("Cancelled", vec![], self.file)],
                self.file,
            )),
            "join" => Some(View::Source(&STRING, self.file)),
            "entries" => Some(View::generic(
                "Array",
                vec![View::generic(
                    "$Tuple2",
                    vec![ty.child(0)?, ty.child(1)?],
                    self.file,
                )],
                self.file,
            )),
            "keys" | "values" => Some(View::generic(
                "Array",
                vec![ty.child(usize::from(method == "values"))?],
                self.file,
            )),
            "freeze" if builtin_types::is(&ty, B::Map) => Some(View::generic(
                "FrozenMap",
                vec![ty.child(0)?, ty.child(1)?],
                self.file,
            )),
            "freeze" => Some(View::generic("FrozenArray", vec![ty.child(0)?], self.file)),
            "get_or" => ty.child(1),
            "get" => Some(View::generic("Option", vec![ty.child(1)?], self.file)),
            "parse_int" | "parse_i64" | "index_of" => Some(View::generic(
                "Option",
                vec![View::Source(&INTEGER, self.file)],
                self.file,
            )),
            "parse_f64" => Some(View::generic(
                "Option",
                vec![View::Source(&FLOAT, self.file)],
                self.file,
            )),
            "split" => Some(View::generic(
                "Array",
                vec![View::Source(&STRING, self.file)],
                self.file,
            )),
            "unwrap" | "expect" | "unwrap_or" => ty.child(0),
            "unwrap_err" => ty.child(1),
            "len" => Some(View::Source(&INTEGER, self.file)),
            "to_string" => Some(View::Source(&STRING, self.file)),
            "is_some" | "is_none" | "is_ok" | "is_err" | "contains" | "content_equals"
            | "is_empty" => Some(View::Source(&BOOL, self.file)),
            _ => None,
        }
    }

    fn variant_type(
        &mut self,
        ty: &'a Type,
        variant: &str,
        seed: Option<&Arc<Receiver>>,
        actuals: &'a [Arc<Receiver>],
    ) -> Option<View<'a>> {
        let (Type::Named(n) | Type::Generic(n, _)) = ty else {
            return None;
        };
        if self.decls.builtin_variant(self.file, n, variant) {
            return Some(View::Source(ty, self.file));
        }
        // Specialization replaces the generic owner with a named
        // class. Its substituted storage still carries the element.
        if matches!(ty, Type::Named(_))
            && let Some(id) = self.decls.class_names.lookup(self.file, n)
            && self.decls.classes[id].type_params.is_empty()
            && let Some(storage @ Type::Array(_)) = &self.decls.classes[id].abi_storage
        {
            return Some(View::Source(storage, self.file));
        }
        if let Some(kind) = self.decls.collection(self.file, n) {
            let args = if let Type::Generic(_, args) = ty {
                args.iter().map(|t| View::Source(t, self.file)).collect()
            } else if kind == "Array"
                && let Some(seed) = seed
            {
                self.cached(seed).into_iter().collect()
            } else {
                vec![]
            };
            return Some(View::generic(kind, args, self.file));
        }
        let Some(id) = self.decls.enum_names.lookup(self.file, n) else {
            // A path that names no type is a module: the call is the same
            // direct call the effect graph links by its qualified name.
            if matches!(ty, Type::Named(_))
                && self.decls.class_names.lookup(self.file, n).is_none()
                && self.decls.interface_names.lookup(self.file, n).is_none()
                && let Some(f) = self.decls.function_names.lookup(
                    self.file,
                    &crate::qualified_name::QualifiedName::join(n, variant),
                )
            {
                return self.function_result(self.decls.functions[f], actuals);
            }
            return self.method_result(&View::Source(ty, self.file), variant);
        };
        self.decls.variants.get(&(id, variant))?;
        Some(View::Source(ty, self.file))
    }

    fn callable_output(&self, callable: &Arc<Receiver>) -> Option<View<'a>> {
        let ty = self.cached(callable)?;
        match &*ty {
            Type::Generic(name, _) if name == "$Callable" => ty.child(0),
            Type::Fn(..) | Type::Closure(..) => ty.child(0),
            _ => None,
        }
    }

    fn function_result(
        &self,
        f: &'a FunctionDecl,
        actuals: &'a [Arc<Receiver>],
    ) -> Option<View<'a>> {
        if f.type_params.is_empty() {
            return Some(View::Source(&f.return_type, f.span.file_id));
        }
        self.instantiated_result(f, actuals)
    }

    fn instantiated_result(
        &self,
        f: &'a FunctionDecl,
        actuals: &'a [Arc<Receiver>],
    ) -> Option<View<'a>> {
        let indices: HashMap<_, _> = f
            .type_params
            .iter()
            .enumerate()
            .map(|(i, n)| (n.as_str(), i))
            .collect();
        let mut bound = vec![None; indices.len()];
        let mut pending = Vec::new();
        for (param, actual) in f.params.iter().zip(actuals) {
            if let Some(view) = self.cached(actual) {
                pending.push((&param.ty, view));
            }
        }
        while let Some((ty, view)) = pending.pop() {
            match ty {
                Type::Named(n) if indices.contains_key(n.as_str()) => {
                    bound[indices[n.as_str()]].get_or_insert(view);
                }
                Type::Generic(_, parts) => {
                    for (i, part) in parts.iter().enumerate() {
                        if let Some(child) = view.child(i) {
                            pending.push((part, child));
                        }
                    }
                }
                // A callable formal binds the parameters its result
                // mentions, as `U` in `fn(T) -> U`. Child 0 of a callable
                // view is its result, for a declared or a lambda value.
                Type::Array(part)
                | Type::FixedArray(part, _)
                | Type::Fn(_, part)
                | Type::Closure(_, part) => {
                    if let Some(child) = view.child(0) {
                        pending.push((part, child));
                    }
                }
                _ => {}
            }
        }
        let bindings = View::generic(
            "$Bindings",
            bound.into_iter().collect::<Option<Vec<_>>>()?,
            f.span.file_id,
        );
        bindings.substitute(&f.return_type, &indices, f.span.file_id)
    }

    fn resolve_path(&mut self, receiver: &'a Receiver) -> Option<View<'a>> {
        use super::builtin_types::{self, BuiltinTypeId as B};
        static NEVER: Type = Type::Never;
        static VOID: Type = Type::Void;
        match receiver {
            Receiver::Unknown => None,
            Receiver::Deferred(edge) => self.cached(edge.get()?),
            Receiver::Callable(result) => Some(View::generic(
                "$Callable",
                vec![self.cached(result)?],
                self.file,
            )),
            Receiver::Invoke(callable) => self.callable_output(callable),
            Receiver::Local(_, Some(ty), _) => Some(View::Source(ty, self.file)),
            Receiver::Local(_, None, path) => self.cached(path),
            Receiver::Spawn(inner) => {
                Some(View::generic("Task", vec![self.cached(inner)?], self.file))
            }
            Receiver::Lock(name, inner) => {
                Some(View::generic(name, vec![self.cached(inner)?], self.file))
            }
            Receiver::Protected(mode, target) => {
                let ty = self.cached(target)?;
                let class = builtin_types::lock_class(*mode)?;
                if !builtin_types::is(&ty, class) {
                    return None;
                }
                ty.child(0)
            }
            Receiver::SomeValue(inner) => {
                if self.params.contains_key("Some")
                    || self
                        .decls
                        .function_names
                        .lookup(self.file, "Some")
                        .is_some()
                {
                    return None;
                }
                Some(View::generic(
                    "Option",
                    vec![self.cached(inner)?],
                    self.file,
                ))
            }
            Receiver::Function(name, actuals) => {
                if self.params.contains_key(name.as_str()) {
                    return None;
                }
                if let Some(id) = self.decls.function_names.lookup(self.file, name) {
                    return self.function_result(self.decls.functions[id], actuals);
                }
                if name == "panic" {
                    return Some(View::Source(&NEVER, self.file));
                }
                let ty = FreeBuiltin::from_name(name)?.result();
                scalar(&ty).then(|| View::built(ty, Vec::new(), self.file))
            }
            Receiver::Choice(arms) => self.choice_type(arms),
            Receiver::Literal(witness) => {
                let element = self
                    .cached(witness)
                    .unwrap_or(View::Source(&VOID, self.file));
                Some(View::generic("Array", vec![element], self.file))
            }
            Receiver::Variant(ty, variant, seed, actuals) => {
                self.variant_type(ty, variant, seed.as_ref(), actuals)
            }
            Receiver::Parameter(n) => {
                if let Some((_, ty)) = self.params.get(n.as_str()) {
                    Some(View::Source(ty, self.file))
                } else {
                    let id = self.decls.function_names.lookup(self.file, n)?;
                    let f = self.decls.functions[id];
                    Some(View::generic(
                        "$Callable",
                        vec![View::Source(&f.return_type, f.span.file_id)],
                        self.file,
                    ))
                }
            }
            Receiver::Declared(ty) => Some(View::Source(ty, self.file)),
            Receiver::CallbackInput(p, method) => {
                let ty = self.cached(p)?;
                let variant = self.transform(&ty, method)?.input?;
                ty.child(usize::from(variant == "Err"))
            }
            Receiver::MethodResult(p, method, _) | Receiver::Transform(p, method, _) => {
                let ty = self.cached(p)?;
                if self.builtin_mutator(&ty, method) {
                    return match method.as_str() {
                        "increment" => {
                            static I64_TYPE: Type = Type::I64;
                            Some(View::Source(&I64_TYPE, self.file))
                        }
                        "remove" | "insert" if builtin_types::is(&ty, B::Map) => {
                            Some(View::generic("Option", vec![ty.child(1)?], self.file))
                        }
                        "remove" | "pop" => ty.child(0),
                        _ => Some(View::Source(&VOID, self.file)),
                    };
                }
                if let Some(contract) = self.transform(&ty, method) {
                    // Keep the ADT owner for chained projections. Never use
                    // the input's scalar type to erase a callback's result.
                    let owner = builtin_types::resolve(&ty)?.id;
                    let output = match receiver {
                        Receiver::Transform(_, _, edge) => edge.get().and_then(|v| self.cached(v)),
                        _ => None,
                    };
                    let args = (0..if owner == B::Result { 2 } else { 1 })
                        .map(|i| {
                            let role = if i == 1 {
                                "Err"
                            } else if owner == B::Option {
                                "Some"
                            } else {
                                "Ok"
                            };
                            if contract.retained == Some(role) {
                                ty.child(i)
                            } else if contract.wrap == Some(role) {
                                output.clone()
                            } else {
                                output
                                    .as_ref()
                                    .filter(|v| builtin_types::is(v, owner))
                                    .and_then(|v| v.child(i))
                            }
                            .unwrap_or(View::Source(&VOID, self.file))
                        })
                        .collect();
                    return Some(View::generic(owner.source_name(), args, self.file));
                }
                if !self.builtin_reader(&ty, method) {
                    return self.method_result(&ty, method);
                }
                self.reader_result(ty, method)
            }
            Receiver::Element(p) => {
                let ty = self.cached(p)?;
                match builtin_types::resolve(&ty).map(|r| r.id) {
                    Some(B::Array | B::FrozenArray | B::Option | B::Result) => ty.child(0),
                    Some(B::Map) => Some(View::generic(
                        "$Tuple2",
                        vec![ty.child(0)?, ty.child(1)?],
                        self.file,
                    )),
                    Some(B::FrozenMap) => ty.child(1),
                    _ if matches!(*ty, Type::FixedArray(..)) => ty.child(0),
                    _ => None,
                }
            }
            Receiver::Field(p, field) => {
                let ty = self.cached(p)?;
                let (Type::Named(name) | Type::Generic(name, _)) = &*ty else {
                    return None;
                };
                let owner = self.decls.class_names.lookup(ty.file(), name)?;
                let id = self
                    .types
                    .declaring_class(self.decls, owner, field, false)?;
                self.types.project(
                    &ty,
                    &self.decls.fields[&(id, field.as_str())].ty,
                    &self.decls.class_parameters[id],
                    self.decls.classes[id].span.file_id,
                    self.decls,
                )
            }
            Receiver::Payload(p, variant, index) => {
                let ty = self.cached(p)?;
                let (Type::Named(name) | Type::Generic(name, _)) = &*ty else {
                    return None;
                };
                if self.decls.interface_names.lookup(ty.file(), name).is_some()
                    && self.decls.class_names.lookup(self.file, variant).is_some()
                {
                    return Some(View::built(Type::Named(variant.clone()), vec![], self.file));
                }
                if self.decls.enum_names.lookup(ty.file(), name).is_none()
                    && matches!(name.as_str(), "Option" | "Result")
                {
                    return ty.child(usize::from(variant == "Err"));
                }
                if name == "$Tuple2" && variant == "$tuple" {
                    return ty.child(*index);
                }
                let enum_id = self.decls.enum_names.lookup(ty.file(), name)?;
                let payload = self
                    .decls
                    .variants
                    .get(&(enum_id, variant.as_str()))?
                    .get(*index)?;
                self.types.project(
                    &ty,
                    payload,
                    &self.decls.enum_parameters[enum_id],
                    self.decls.enum_files[enum_id],
                    self.decls,
                )
            }
        }
    }
}

fn call_arguments(expr: &Expr) -> Option<&[CallArg]> {
    Some(match &expr.kind {
        ExprKind::Call { data } => &data.args,
        ExprKind::StaticCall { data } => &data.args,
        ExprKind::MethodCall { data } => &data.args,
        ExprKind::New { data } => &data.args,
        _ => return None,
    })
}

fn mutable_argument(arg: &CallArg) -> bool {
    matches!(
        arg.mode,
        CallArgMode::Reference {
            mut_span: Some(_),
            ..
        }
    )
}

/// Identify unstable lexical slots before resolving receiver aliases. This
/// prevents loop order from turning a possibly reassigned receiver into proof,
/// without letting an assignment to a shadowing binding invalidate its parent.
fn reassigned_bindings(body: &Block) -> (std::collections::HashSet<Span>, bool) {
    let mut indexed = false;
    let mut bindings = super::scopes::Scopes::with_frame([]);
    let mut assigned = std::collections::HashSet::new();
    for event in AstWalk::new(AstEvent::Block(body)) {
        match event {
            AstEvent::EnterScope => bindings.push(),
            AstEvent::ExitScope => bindings.pop(),
            AstEvent::Bind(name) => bindings.insert(name.to_owned(), None),
            AstEvent::ExitStmt(Stmt::Let(binding)) => {
                bindings.insert(binding.name.clone(), Some(binding.span))
            }
            AstEvent::Expr(e) if matches!(e.kind, ExprKind::Index { .. }) => indexed = true,
            AstEvent::CallArguments(e) => {
                for arg in call_arguments(e).unwrap_or_default() {
                    if mutable_argument(arg)
                        && let ExprKind::Var { name } = &arg.expr.kind
                        && let Some(Some(span)) = bindings.get(name)
                    {
                        assigned.insert(*span);
                    }
                }
            }
            AstEvent::Stmt(Stmt::Assign(s)) => {
                if let Some(Some(span)) = bindings.get(&s.name) {
                    assigned.insert(*span);
                }
            }
            _ => {}
        }
    }
    (assigned, indexed)
}

/// Solve one monotone union per declaration. Each newly discovered effect
/// visits a reverse call edge at most once; recursion needs no body rewalk.
pub(crate) fn solve<'a>(
    programs: &[(&'a str, &'a Program)],
    stored: &HashMap<BodyId, Raw>,
) -> HashMap<Span, Effect> {
    solve_with_dependencies(programs, stored, None)
}
pub(crate) fn solve_with_dependencies<'a>(
    programs: &[(&'a str, &'a Program)],
    stored: &HashMap<BodyId, Raw>,
    dependencies: Option<&'a crate::compiler_db::dependencies::ModuleDependencies>,
) -> HashMap<Span, Effect> {
    {
        let (facts, measured) = solve_counted(programs, stored, dependencies);
        let _ = measured.total();
        facts
    }
}
struct Declarations<'a> {
    classes: Vec<&'a ClassDecl>,
    interfaces: Vec<&'a InterfaceDecl>,
    functions: Vec<&'a FunctionDecl>,
    class_parameters: Vec<HashMap<&'a str, usize>>,
    enum_parameters: Vec<HashMap<&'a str, usize>>,
    enum_files: Vec<FileId>,
    enum_names: DeclNames<'a>,
    fields: HashMap<(usize, &'a str), &'a FieldDecl>,
    method_results: HashMap<(usize, &'a str), &'a Type>,
    variants: HashMap<(usize, &'a str), &'a Vec<Type>>,
    class_names: DeclNames<'a>,
    interface_names: DeclNames<'a>,
    function_names: DeclNames<'a>,
}
impl Declarations<'_> {
    fn lock_constructor(&self, file: FileId, owner: &str, method: &str) -> bool {
        use super::builtin_constructors::BuiltinConstructor as C;
        self.class_names.lookup(file, owner).is_none()
            && C::lookup(
                super::builtin_types::BuiltinTypeId::from_name(owner),
                method,
            )
            .is_some_and(C::scheduler_lock)
    }
    fn channel_constructor(&self, file: FileId, owner: &str, method: &str) -> bool {
        use super::builtin_constructors::BuiltinConstructor as C;
        self.class_names.lookup(file, owner).is_none()
            && matches!(
                C::lookup(
                    super::builtin_types::BuiltinTypeId::from_name(owner),
                    method
                ),
                Some(C::Channel | C::BoundedChannel)
            )
    }
    fn builtin_variant(&self, file: FileId, owner: &str, variant: &str) -> bool {
        matches!(
            (owner, variant),
            ("Option", "Some") | ("Result", "Ok" | "Err")
        ) && self.enum_names.lookup(file, owner).is_none()
            && self.class_names.lookup(file, owner).is_none()
    }
    fn collection(&self, file: FileId, owner: &str) -> Option<&'static str> {
        if let Some(id) = self.class_names.lookup(file, owner) {
            return matches!(self.classes[id].abi_storage, Some(Type::Array(_))).then_some("Array");
        }
        let name = if let Some((module, item)) = owner.rsplit_once("::") {
            if module != "std::collections"
                && self.class_names.import_path(file, module) != Some("std::collections")
            {
                return None;
            }
            item
        } else if matches!(owner, "Array" | "Map")
            && self.class_names.import_path(file, owner).is_none()
            && self.class_names.import_path(file, "collections") == Some("std::collections")
        {
            owner
        } else {
            self.class_names
                .import_path(file, owner)?
                .strip_prefix("std::collections::")?
        };
        match name {
            "Array" => Some("Array"),
            "Map" => Some("Map"),
            "FrozenArray" => Some("FrozenArray"),
            "FrozenMap" => Some("FrozenMap"),
            _ => None,
        }
    }
}

fn declarations<'a>(
    programs: &[(&'a str, &'a Program)],
    dependencies: Option<&'a crate::compiler_db::dependencies::ModuleDependencies>,
) -> Declarations<'a> {
    let classes: Vec<_> = programs
        .iter()
        .flat_map(|(_, p)| super::field_writes::classes(p))
        .collect();
    let interfaces: Vec<_> = programs
        .iter()
        .flat_map(|(_, p)| {
            p.items.iter().filter_map(|i| match i {
                Item::Interface(i) => Some(i),
                _ => None,
            })
        })
        .collect();
    let functions: Vec<_> = programs
        .iter()
        .flat_map(|(_, p)| {
            p.items.iter().filter_map(|i| {
                if let Item::Function(f) = i {
                    Some(f)
                } else {
                    None
                }
            })
        })
        .collect();
    let mut class_names = DeclNames::new(classes.iter().map(|c| (c.span.file_id, c.name.as_str())));
    let mut interface_names =
        DeclNames::new(interfaces.iter().map(|i| (i.span.file_id, i.name.as_str())));
    interface_names.dependencies = dependencies;
    let mut function_names =
        DeclNames::new(functions.iter().map(|f| (f.span.file_id, f.name.as_str())));
    class_names.dependencies = dependencies;
    function_names.dependencies = dependencies;
    for (namespace, program) in programs {
        interface_names.add_imports(program);
        for item in &program.items {
            if let Item::Interface(i) = item {
                let id = interface_names
                    .local(i.span.file_id, &i.name)
                    .expect("interface");
                interface_names.qualify(namespace, &i.name, id);
            }
        }
        class_names.add_imports(program);
        function_names.add_imports(program);
        for class in super::field_writes::classes(program) {
            let id = class_names
                .local(class.span.file_id, &class.name)
                .expect("indexed declaration");
            class_names.qualify(namespace, &class.name, id);
        }
        for item in &program.items {
            if let Item::Function(f) = item {
                let id = function_names
                    .local(f.span.file_id, &f.name)
                    .expect("indexed declaration");
                function_names.qualify(namespace, &f.name, id);
            }
        }
    }
    let enums: Vec<_> = programs
        .iter()
        .flat_map(|(_, p)| {
            p.items
                .iter()
                .filter_map(|i| if let Item::Enum(e) = i { Some(e) } else { None })
        })
        .collect();
    let mut enum_names = DeclNames::new(enums.iter().map(|e| (e.span.file_id, e.name.as_str())));
    enum_names.dependencies = dependencies;
    for (namespace, p) in programs {
        enum_names.add_imports(p);
        for item in &p.items {
            if let Item::Enum(e) = item {
                let id = enum_names.local(e.span.file_id, &e.name).expect("enum");
                enum_names.qualify(namespace, &e.name, id);
            }
        }
    }
    let fields = classes
        .iter()
        .enumerate()
        .flat_map(|(id, c)| c.fields.iter().map(move |f| ((id, f.name.as_str()), f)))
        .collect();
    let variants = enums
        .iter()
        .enumerate()
        .flat_map(|(id, e)| {
            e.variants
                .iter()
                .map(move |v| ((id, v.name.as_str()), &v.payload))
        })
        .collect();
    // Slots belong to the declaration. Only their actual types vary
    // between instantiations and are selected from the receiver view.
    fn index(params: &[String]) -> HashMap<&str, usize> {
        params
            .iter()
            .enumerate()
            .map(|(slot, name)| {
                #[cfg(test)]
                PARAMETER_BINDINGS.with(|count| count.set(count.get() + 1));
                (name.as_str(), slot)
            })
            .collect()
    }
    Declarations {
        method_results: classes
            .iter()
            .enumerate()
            .flat_map(|(id, c)| {
                c.methods
                    .iter()
                    .map(move |m| ((id, m.name.as_str()), &m.return_type))
            })
            .collect(),
        class_parameters: classes.iter().map(|c| index(&c.type_params)).collect(),
        enum_parameters: enums.iter().map(|e| index(&e.type_params)).collect(),
        classes,
        interfaces,
        functions,
        enum_files: enums.iter().map(|e| e.span.file_id).collect(),
        enum_names,
        fields,
        variants,
        class_names,
        interface_names,
        function_names,
    }
}
/// Whether an unqualified `recover()` in `file` resolves to the builtin.
/// Effects are solved before bodies are checked, so the checker's
/// per-call `BuiltinCalls` record does not exist yet; this applies the rule
/// it records them by. A real declaration visible under the name wins: a
/// function or constant of the file itself (generic ones included), or an
/// item import that names a source function or a std function. A module
/// import or a non-function item leaves the builtin visible. Lexical
/// bindings and formals are resolved separately.
fn builtin_recover(names: &DeclNames<'_>, file: FileId) -> bool {
    const NAME: &str = "recover";
    if names.local(file, NAME).is_some() {
        return false;
    }
    let Some(path) = names.import_path(file, NAME) else {
        return true;
    };
    let Some((module, item)) = crate::qualified_name::QualifiedName::new(path).split_last() else {
        return true;
    };
    match module.strip_prefix("std::") {
        Some(module) => {
            !(crate::stdlib_schema::is_function_module(module)
                && matches!(
                    crate::stdlib_schema::item(module, item).map(|item| &item.kind),
                    Some(crate::stdlib_schema::StdItemKind::Function { .. })
                ))
        }
        // The import branch of the lookup resolves exactly `path`.
        None => names.lookup(file, NAME).is_none(),
    }
}

fn output_call(names: &DeclNames<'_>, file: FileId, name: &str) -> bool {
    let method = if let Some((owner, method)) = name.rsplit_once("::") {
        if owner != "std::io" && names.import_path(file, owner) != Some("std::io") {
            return false;
        }
        method
    } else if let Some(path) = names.import_path(file, name) {
        let Some(method) = path.strip_prefix("std::io::") else {
            return false;
        };
        method
    } else {
        name
    };
    OutputBuiltin::from_name(method).is_some()
}

fn declaration_effect(
    raw: &mut Raw,
    decls: &Declarations<'_>,
    caller: usize,
    params: &[Param],
) -> Effect {
    // Contracts are checked outside the retained body graph.
    raw.payloads.mark_contract_obligations(
        decls
            .functions
            .get(caller)
            .is_some_and(|f| !f.requires.is_empty() || !f.ensures.is_empty()),
    );
    let mut effect = std::mem::take(&mut raw.effect);

    effect.unknown |= decls
        .functions
        .get(caller)
        .is_some_and(|f| f.rust_bridge.is_some());
    effect.unknown |= params.iter().any(|p| p.sending);

    effect
}

struct CallGraph<'a> {
    constructors: &'a HashMap<usize, usize>,
    hierarchy: &'a mut Dispatch,
    methods: &'a HashMap<(String, String), usize>,
    families: &'a mut HashMap<(String, String, bool), usize>,
    facts: &'a mut Vec<Effect>,
    reverse: &'a mut Vec<Vec<usize>>,
    bindings: &'a mut CallBindings,
}

impl CallGraph<'_> {
    fn family(&mut self, owner: &str, method: &str, direct: bool) -> usize {
        family_node(
            (owner, method, direct),
            self.hierarchy,
            self.methods,
            self.families,
            self.facts,
            self.reverse,
        )
    }

    fn link(&mut self, callee: usize, caller: usize, span: Option<Span>, inputs: Actuals) {
        self.bindings
            .insert((callee, self.reverse[callee].len()), (inputs, span));
        self.reverse[callee].push(caller);
    }

    fn link_comparator<'a>(
        &mut self,
        caller: usize,
        resolver: &mut ReceiverResolver<'a, '_>,
        receiver: &'a Arc<Receiver>,
        callback: Option<&Arc<Receiver>>,
        (pos, span): (usize, Span),
        effect: &mut Effect,
    ) {
        // A comparator can observe both elements, but never the
        // array itself. Bind its two formals to possible elements.
        let cmp = callback.and_then(|v| match v.as_ref() {
            Receiver::Parameter(n) if !resolver.params.contains_key(n.as_str()) => {
                resolver.decls.function_names.lookup(resolver.file, n)
            }
            _ => None,
        });
        let node = resolver.payloads.comparator_element(pos, span);
        if let Some(c) = cmp {
            let origin = resolver.formal(receiver);
            self.link(
                c,
                caller,
                None,
                vec![(origin.clone(), None, node), (origin, None, node)],
            );
        } else if node.is_none() {
            effect.unknown = true;
        }
    }

    fn direct_calls<'a>(
        &mut self,
        caller: usize,
        class: Option<usize>,
        raw: &'a Raw,
        resolver: &mut ReceiverResolver<'a, '_>,
        effect: &mut Effect,
    ) -> Vec<bool> {
        let decls = resolver.decls;
        // The same symbolic actuals used for display also bind formal
        // write effects. Dispatch-only edges keep the identity mapping.
        let mut actuals = vec![Vec::new(); raw.calls.len()];
        for (pos, (path, inv)) in raw.receivers.iter().enumerate() {
            if let Invocation::Display(id) = inv {
                actuals[*id].push((
                    resolver.formal(path),
                    matches!(path.as_ref(), Receiver::Parameter(_)).then(Vec::new),
                    resolver.payloads.actuals.get(&pos).copied(),
                ));
            }
        }
        let mut output_calls = vec![false; raw.calls.len()];
        for (id, (receiver, name, span)) in raw.calls.iter().enumerate() {
            if let Some(receiver) = receiver {
                actuals[id].push((
                    resolver.params.get("self").map(|p| vec![p.0]),
                    Some(Vec::new()),
                    None,
                ));
                let owner = class.map(|id| id.to_string());
                let owner = owner.as_deref().and_then(|owner| {
                    if receiver == "super" {
                        self.hierarchy.base_of(owner)
                    } else {
                        Some(owner)
                    }
                });
                let owner = owner.map(str::to_owned);
                if let Some(owner) = owner {
                    let family = self.family(&owner, name, receiver == "super");
                    resolver.payloads.observers.push(family);
                    self.link(
                        family,
                        caller,
                        Some(*span),
                        std::mem::take(&mut actuals[id]),
                    );
                } else {
                    effect.unknown = true;
                }
            } else if resolver.params.contains_key(name.as_str()) {
                effect.invokes = true;
                effect.may_external = true;
            } else if let Some(callee) = decls.function_names.lookup(resolver.file, name) {
                self.link(
                    callee,
                    caller,
                    Some(*span),
                    std::mem::take(&mut actuals[id]),
                );
            } else if output_call(&decls.function_names, resolver.file, name) {
                output_calls[id] = true;
            } else if FreeBuiltin::from_name(name).is_some_and(FreeBuiltin::storage_independent)
                || matches!(
                    name.as_str(),
                    "format" | "Some" | "Ok" | "Err" | "panic" | "recover" | "join"
                )
            {
                // Formatting and wrapping an Option do not mutate arguments.
            } else if let Some((owner, method)) = name.rsplit_once("::") {
                if decls.channel_constructor(resolver.file, owner, method)
                    || decls.lock_constructor(resolver.file, owner, method)
                    || decls.collection(resolver.file, owner).is_some_and(|owner| {
                        crate::stdlib_schema::collection_allocation(owner, method).is_some()
                    })
                    || decls.enum_names.lookup(resolver.file, owner).is_some()
                    || matches!(
                        (owner, method),
                        ("Option", "Some") | ("Result", "Ok" | "Err")
                    )
                {
                    continue;
                }
                if let Some(class) = decls.class_names.lookup(resolver.file, owner) {
                    let family = self.family(&class.to_string(), method, true);
                    self.link(
                        family,
                        caller,
                        Some(*span),
                        std::mem::take(&mut actuals[id]),
                    );
                } else {
                    effect.unknown = true;
                }
            } else {
                effect.unknown = true;
            }
        }

        output_calls
    }

    fn link_constructor(
        &mut self,
        caller: usize,
        resolver: &ReceiverResolver<'_, '_>,
        name: &str,
        inputs: Actuals,
        effect: &mut Effect,
    ) {
        let decls = resolver.decls;
        if let Some(c) = decls.class_names.lookup(resolver.file, name) {
            if let Some(&callee) = self.constructors.get(&c) {
                self.link(callee, caller, None, inputs);
            } else {
                effect.unknown |= !decls.classes[c].constructors.is_empty()
                    || decls.classes[c].base_class.is_some();
            }
        } else {
            effect.unknown = true;
        }
    }

    fn propagate_error<'a>(
        &mut self,
        caller: usize,
        resolver: &mut ReceiverResolver<'a, '_>,
        receiver: &'a Arc<Receiver>,
        ty: &View<'_>,
        (node, base): (usize, usize),
        storage_result: Option<&Type>,
    ) {
        use super::builtin_types::{self, BuiltinTypeId as B};
        // A checked change of named error declaration dispatches Into.
        // Aliases of the same declaration propagate the original payload.
        let names = &resolver.decls.class_names;
        let conversion = ty.child(1).and_then(|source| {
            let Type::Named(name) = &*source else {
                return None;
            };
            let class = names.lookup(source.file(), name)?;
            let result = resolver
                .payloads
                .propagation_return(node, storage_result?)?;
            let (_, target) = builtin_types::binary_args(result, B::Result)?;
            if *target == Type::Void
                || matches!(target,Type::Named(n) if names.lookup(resolver.file,n)==Some(class))
            {
                return None;
            }
            Some(self.family(&class.to_string(), "into", false))
        });
        let input = resolver.payloads.error_exit(node, base, conversion);
        if let Some(callee) = conversion {
            self.link(
                callee,
                caller,
                None,
                vec![(resolver.formal(receiver), None, Some(input))],
            );
        }
    }

    fn resolve<'a>(
        &mut self,
        caller: usize,
        class: Option<usize>,
        raw: &'a mut Raw,
        resolver: &mut ReceiverResolver<'a, '_>,
        effect: &mut Effect,
        storage_result: Option<&Type>,
    ) {
        let carries_storage = storage_result.is_some();
        let decls = resolver.decls;
        let mut written = Some(Witnesses::new());
        for (p, inv) in &raw.receivers {
            if let Invocation::Update(span) = inv {
                resolver.updates.entry(*span).or_default().push(p);
            }
        }
        let output_calls = self.direct_calls(caller, class, raw, resolver, effect);
        let mut display_indices = vec![0usize; output_calls.len()];
        let mut callback = None;
        let mut arguments = Vec::new();
        for (pos, (receiver, invocation)) in raw.receivers.iter().enumerate() {
            let method = match invocation {
                Invocation::MethodArgument => {
                    callback = Some(receiver);
                    arguments.push((
                        resolver.formal(receiver),
                        matches!(receiver.as_ref(), Receiver::Parameter(_)).then(Vec::new),
                        resolver.payloads.actuals.get(&pos).copied(),
                    ));
                    continue;
                }
                Invocation::Construct(name) => {
                    self.link_constructor(
                        caller,
                        resolver,
                        name,
                        std::mem::take(&mut arguments),
                        effect,
                    );
                    continue;
                }
                Invocation::IndexWrite(span) | Invocation::Write(_, span) => {
                    // Lambda bodies have separate storage equations. A captured
                    // write still requires a capability on the enclosing call.
                    if !resolver.payloads.writes.contains_key(span) {
                        let name = if let Invocation::Write(name, _) = invocation {
                            name.as_str()
                        } else {
                            "[]"
                        };
                        effect.write.get_or_insert_with(|| (name.into(), *span));
                        record_write(&mut written, resolver.formal(receiver), name, *span);
                    }
                    continue;
                }
                Invocation::Update(_) => continue,
                Invocation::Send => {
                    // A scalar send cannot transfer its producer's arguments.
                    // The producer call itself still participates in replay.
                    effect.unknown |= !resolver.resolve(receiver).is_some_and(|ty| scalar(&ty));
                    continue;
                }
                Invocation::Producer {
                    method,
                    node,
                    args,
                    direct,
                } => {
                    if !carries_storage {
                        continue;
                    }
                    let ty = resolver.resolve(receiver);
                    if *direct
                        && let Some(ty) = &ty
                        && let Type::Named(n) = &**ty
                        && decls.collection(ty.file(), n).is_some()
                    {
                        continue;
                    }
                    if ty.as_ref().is_some_and(|ty| {
                        resolver.record_storage_intrinsic(ty, method, *node, args)
                    }) {
                        continue;
                    }
                    let reader = ty
                        .as_ref()
                        .is_some_and(|t| resolver.builtin_reader(t, method));
                    if let Some(ref ty) = ty
                        && (reader || resolver.builtin_mutator(ty, method))
                    {
                        use super::builtin_types::{self, BuiltinTypeId as B};
                        if method == "?"
                            && builtin_types::is(ty, B::Result)
                            && let Some(&base) = args.last()
                        {
                            self.propagate_error(
                                caller,
                                resolver,
                                receiver,
                                ty,
                                (*node, base),
                                storage_result,
                            );
                        }
                        returns::builtin_result(
                            &mut resolver.payloads,
                            *node,
                            method,
                            args,
                            ty,
                            reader,
                        );
                    } else if let Some(owner) = ty
                        .as_ref()
                        .and_then(|ty| resolver.owner(ty, &decls.interface_names))
                    {
                        let family = self.family(&owner, method, *direct);
                        returns::producer(&mut resolver.payloads, *node, args.clone(), family);
                    } else if !*direct {
                        resolver.payloads.opaque = true;
                    }
                    continue;
                }
                Invocation::Method(name, _) => name.as_str(),
                Invocation::ScalarResult(_)
                | Invocation::Projection { .. }
                | Invocation::PayloadLeaf(_) => {
                    if carries_storage || resolver.payloads.returned_leaf(invocation) {
                        returns::check_path(resolver, receiver, invocation);
                    }
                    continue;
                }
                Invocation::Display(id) if output_calls[*id] => {
                    display_indices[*id] += 1;
                    "to_string"
                }
                Invocation::Display(_) => continue,
            };
            let mut inputs = std::mem::take(&mut arguments);
            let ty = resolver.resolve(receiver);
            if let Invocation::Method(name, span) = invocation
                && let Some(t) = &ty
                && resolver.builtin_mutator(t, method)
            {
                // A local literal owns only its outer storage. Its elements
                // remain possible aliases for projected writes and display.
                if method == "sort_by" {
                    self.link_comparator(
                        caller,
                        resolver,
                        receiver,
                        callback,
                        (pos, *span),
                        effect,
                    );
                }
                let local = resolver.local_collection(receiver);
                if resolver.payloads.collection_write(
                    *span,
                    name,
                    super::builtin_types::is(t, super::builtin_types::BuiltinTypeId::Map),
                    local,
                ) || local
                {
                    continue;
                }
                // A mutation through an unmodelled receiver still requires
                // a deep capability, including a projected Array field.
                if !resolver
                    .formal(receiver)
                    .as_ref()
                    .is_some_and(Vec::is_empty)
                {
                    effect.unknown = true;
                }
                continue;
            }
            if resolver.shared_operation(ty.as_ref(), method) {
                continue;
            }
            if let Some(owner) = ty
                .as_ref()
                .and_then(|ty| resolver.owner(ty, &decls.interface_names))
            {
                let family = self.family(&owner, method, false);
                if let Invocation::Display(id) = invocation {
                    resolver
                        .payloads
                        .display(raw.calls[*id].2, display_indices[*id] - 1, family);
                }
                inputs.push((
                    resolver.formal(receiver),
                    matches!(receiver.as_ref(), Receiver::Parameter(_)).then(Vec::new),
                    resolver.payloads.actuals.get(&pos).copied(),
                ));
                let span = if let Invocation::Method(_, span) = invocation {
                    Some(*span)
                } else {
                    None
                };
                self.link(family, caller, span, inputs);
            } else {
                effect.unknown = true;
            }
        }
        if effect.write.is_some() {
            if written.as_ref().is_some_and(|w| w.is_empty()) {
                effect.write = None;
            }
            effect.written_inputs = written;
        }
    }
}

fn declared_self_type(name: &str, parameters: &[String]) -> Type {
    if parameters.is_empty() {
        Type::Named(name.into())
    } else {
        Type::Generic(
            name.into(),
            parameters.iter().cloned().map(Type::Named).collect(),
        )
    }
}

fn solve_counted<'a>(
    programs: &[(&'a str, &'a Program)],
    stored: &HashMap<BodyId, Raw>,
    dependencies: Option<&'a crate::compiler_db::dependencies::ModuleDependencies>,
) -> (HashMap<Span, Effect>, Measurements) {
    let decls = declarations(programs, dependencies);
    let mut hierarchy = Dispatch::default();
    let mut methods = HashMap::new();
    let mut entries = Vec::new();
    for f in &decls.functions {
        entries.push((f.span, None, &f.body, &f.params, &f.return_type));
    }
    add_classes(
        &decls.classes,
        &decls.class_names,
        &mut hierarchy,
        &mut methods,
        &mut entries,
    );
    // Constructors participate in the same substitution graph as producers.
    // Their result is the newly allocated receiver after initialization.
    let constructor_result = Type::Void;
    let mut constructors = HashMap::new();
    for (class, c) in decls.classes.iter().enumerate() {
        if let [init] = c.constructors.as_slice() {
            constructors.insert(class, entries.len());
            entries.push((
                init.span,
                Some(class),
                &init.body,
                &init.params,
                &constructor_result,
            ));
        }
    }
    let interface_outputs = add_interfaces(
        &decls.interfaces,
        &decls.classes,
        &decls.interface_names,
        &mut hierarchy,
        &mut methods,
        &mut entries,
    );
    let mut facts = vec![Effect::default(); entries.len()];
    let mut returns = returns::Proofs::new(entries.len(), constructors);
    let mut families = HashMap::new();
    let mut reverse = vec![Vec::new(); entries.len()];
    let mut raws: Vec<_> = entries
        .iter()
        .map(|(_, _, body, _, _)| {
            stored
                .get(&body.id)
                .cloned()
                .unwrap_or_else(|| Raw::collect(body))
        })
        .collect();
    for ((span, ..), raw) in entries.iter().zip(&mut raws) {
        raw.payloads.qualify_module_calls(&decls, span.file_id);
    }
    returns.private_inputs(&decls, &raws);
    let sources = returns::formal_sources(&decls, &raws);
    let self_types: Vec<_> = decls
        .classes
        .iter()
        .map(|c| declared_self_type(&c.name, &c.type_params))
        .chain(
            decls
                .interfaces
                .iter()
                .map(|i| declared_self_type(&i.name, &i.type_params)),
        )
        .collect();
    let borrowed_receivers: std::collections::HashSet<_> = decls
        .classes
        .iter()
        .flat_map(|c| c.methods.iter())
        .filter(|m| !m.receiver_mutable)
        .map(|m| m.span)
        .chain(
            decls
                .interfaces
                .iter()
                .flat_map(|i| i.methods.iter())
                .filter(|m| !m.receiver_mutable)
                .map(|m| m.span),
        )
        .collect();
    let mut types = TypeIndex::default();
    let mut bindings = CallBindings::default();
    for (caller, ((span, class, _, params, result_type), raw)) in
        entries.iter().zip(&mut raws).enumerate()
    {
        let mut effect = declaration_effect(raw, &decls, caller, params);
        types.scope = caller;
        if !builtin_recover(&decls.function_names, span.file_id)
            || params.iter().any(|p| p.name == "recover")
        {
            raw.payloads.shadow_recover();
        }
        let mut resolver = ReceiverResolver {
            params: params
                .iter()
                .enumerate()
                .map(|(i, p)| (p.name.as_str(), (i, &p.ty)))
                .collect(),
            cache: HashMap::new(),
            types: &mut types,
            updates: HashMap::new(),
            origins: HashMap::new(),
            locals: HashMap::new(),
            sources: &sources,
            payloads: std::mem::take(&mut raw.payloads),
            file: span.file_id,
            decls: &decls,
        };
        if let Some(id) = class {
            resolver
                .params
                .insert("self", (params.len(), &self_types[*id]));
        }
        resolver.payloads.capability_candidate = params
            .iter()
            .any(|p| p.mode == ParamMode::Value && !scalar(&p.ty))
            || class.is_some() && !returns.constructor(*class, caller);
        let carries_storage = returns.constructor(*class, caller)
            || !scalar(result_type) && !matches!(result_type, Type::Void | Type::Never)
            || resolver.payloads.has_actions()
            || resolver.payloads.has_calls();
        CallGraph {
            constructors: &returns.constructors,
            hierarchy: &mut hierarchy,
            methods: &methods,
            families: &mut families,
            facts: &mut facts,
            reverse: &mut reverse,
            bindings: &mut bindings,
        }
        .resolve(
            caller,
            *class,
            raw,
            &mut resolver,
            &mut effect,
            carries_storage.then_some(*result_type),
        );
        effect.payload_transfers = resolver.payloads.has_payload_transfers();
        if carries_storage {
            resolver.payloads.mark_checked_writes(params);
            if class.is_some() && borrowed_receivers.contains(span) {
                resolver
                    .payloads
                    .mark_borrowed_receiver(params.len(), *span);
            }
            returns.add(caller, *class, &mut resolver, &mut effect);
        } else {
            returns.retain_hazards(caller, &resolver.payloads);
            effect.fresh_container = false;
        }
        facts[caller] = effect;
    }
    #[cfg(test)]
    LIVE_MEMBERS.set(types.members.len());
    let mut open = Vec::new();
    let class_outputs = decls.classes.iter().enumerate().flat_map(|(id, class)| {
        class
            .methods
            .iter()
            .filter(|m| m.is_open())
            .map(move |m| (m.span, id.to_string(), m.name.clone()))
    });
    for (span, owner, name) in class_outputs.chain(interface_outputs) {
        let family = family_node(
            (&owner, &name, false),
            &mut hierarchy,
            &methods,
            &mut families,
            &mut facts,
            &mut reverse,
        );
        open.push((span, family));
    }
    for (index, (_, owner, _, _, _)) in entries.iter().enumerate() {
        facts[index].implementation = owner.map(|id| {
            if id < decls.classes.len() {
                decls.classes[id].name.clone()
            } else {
                decls.interfaces[id - decls.classes.len()].name.clone()
            }
        });
    }
    // Return provenance is joined independently from write effects.
    returns.dispatch(&reverse, &entries);
    solve_graph(
        entries.iter().map(|e| e.0),
        facts,
        &reverse,
        open,
        hierarchy.discovery,
        returns,
        bindings,
    )
}

type Entry<'a> = (Span, Option<usize>, &'a Block, &'a Vec<Param>, &'a Type);

fn add_classes<'a>(
    classes: &[&'a ClassDecl],
    class_names: &DeclNames<'_>,
    hierarchy: &mut Dispatch,
    methods: &mut HashMap<(String, String), usize>,
    entries: &mut Vec<Entry<'a>>,
) {
    for (id, class) in classes.iter().enumerate() {
        let base = class
            .base_class
            .as_ref()
            .and_then(|b| class_names.lookup(class.span.file_id, b.name()))
            .map(|id| id.to_string());
        hierarchy.add_class(&id.to_string(), base.as_deref());
        for m in &class.methods {
            methods.insert((id.to_string(), m.name.clone()), entries.len());
            entries.push((m.span, Some(id), &m.body, &m.params, &m.return_type));
        }
    }
}

fn add_interfaces<'a>(
    interfaces: &[&'a InterfaceDecl],
    classes: &[&'a ClassDecl],
    names: &DeclNames<'_>,
    hierarchy: &mut Dispatch,
    methods: &mut HashMap<(String, String), usize>,
    entries: &mut Vec<Entry<'a>>,
) -> Vec<(Span, String, String)> {
    // Interface families join conformance edges in the same graph as class
    // dispatch. Generic templates conservatively join all instantiations.
    let interface_owner = |id: usize| (classes.len() + id).to_string();
    let mut interface_outputs = Vec::new();
    for (id, interface) in interfaces.iter().enumerate() {
        let owner = interface_owner(id);
        hierarchy.abstract_owners.insert(owner.clone());
        for base in &interface.extends {
            if let Some(base) = names.lookup(interface.span.file_id, base) {
                hierarchy
                    .children
                    .entry(interface_owner(base))
                    .or_default()
                    .push(owner.clone());
            }
        }
        for method in &interface.methods {
            interface_outputs.push((method.span, owner.clone(), method.name.clone()));
            if let Some(body) = &method.default_body {
                methods.insert((owner.clone(), method.name.clone()), entries.len());
                entries.push((
                    method.span,
                    Some(classes.len() + id),
                    body,
                    &method.params,
                    &method.return_type,
                ));
            }
        }
    }
    for (id, class) in classes.iter().enumerate() {
        for implemented in &class.implements {
            let name = match implemented {
                Type::Named(n) | Type::Generic(n, _) => n,
                _ => continue,
            };
            if let Some(interface) = names.lookup(class.span.file_id, name) {
                let owner = interface_owner(interface);
                hierarchy
                    .children
                    .entry(owner.clone())
                    .or_default()
                    .push(id.to_string());
                hierarchy
                    .defaults
                    .entry(id.to_string())
                    .or_default()
                    .push(owner);
            }
        }
    }
    interface_outputs
}

// Indexed by callee and use edge, so two calls in one body can permute
// the same arguments differently. An absent entry is a dispatch edge.
// A forwarding edge adds its own selectors in front of an immutable
// suffix. Serialize flat paths so journal depth is independent of path length.
#[derive(Default, Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(from = "Vec<returns::Role>", into = "Vec<returns::Role>")]
pub(crate) struct Path(Option<Arc<(returns::Role, Path)>>);
// Sibling edges prepend their own selectors to the same suffix. Stop
// ordering as soon as that shared suffix is reached, just as equality does.
impl Ord for Path {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        let (mut a, mut b) = (self, other);
        while let (Some(x), Some(y)) = (&a.0, &b.0) {
            if Arc::ptr_eq(x, y) {
                return Ordering::Equal;
            }
            match x.0.cmp(&y.0) {
                Ordering::Equal => (a, b) = (&x.1, &y.1),
                order => return order,
            }
        }
        a.0.is_some().cmp(&b.0.is_some())
    }
}
impl PartialOrd for Path {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Path {
    pub fn iter(&self) -> impl Iterator<Item = &returns::Role> {
        std::iter::successors(self.0.as_deref(), |node| node.1.0.as_deref()).map(|node| &node.0)
    }
    #[cfg(test)]
    fn len(&self) -> usize {
        self.iter().count()
    }
    fn prepend(&self, prefix: &[returns::Role]) -> Self {
        prefix.iter().rev().fold(self.clone(), |tail, role| {
            #[cfg(test)]
            SELECTOR_NODES.set(SELECTOR_NODES.get() + 1);
            Self(Some(Arc::new((role.clone(), tail))))
        })
    }
    fn bind(&self, args: Option<&Actuals>, i: usize) -> Option<Self> {
        match args {
            None => Some(self.clone()),
            Some(args) => Some(self.prepend(args.get(i)?.1.as_ref()?)),
        }
    }
}
impl From<Vec<returns::Role>> for Path {
    fn from(v: Vec<returns::Role>) -> Self {
        Self::default().prepend(&v)
    }
}
impl From<Path> for Vec<returns::Role> {
    fn from(v: Path) -> Self {
        v.iter().cloned().collect()
    }
}
type Paths = std::collections::BTreeSet<Path>;

// Keep the complete stored value graph, including fresh sites shared with
// other outputs. Bind only formals actually referenced by that graph.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Installation {
    // Zero denotes this body's own allocation arena. Nested calls rebase
    // the entire group together, even if different roots use different inputs.
    pub group: usize,
    pub target: usize,
    pub path: Path,
    pub role: returns::Role,
    pub value: returns::Summary,
    pub inputs: Vec<(usize, usize, Path)>,
}

// All values in a solve use one arena, so the normalized root identifies
// the source without traversing it for every incoming edge.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct InstallationKey(
    usize,
    returns::Role,
    usize,
    usize,
    Path,
    Vec<(usize, usize, Path)>,
);

impl Installation {
    fn key(&self) -> InstallationKey {
        InstallationKey(
            self.target,
            self.role.clone(),
            self.value.root,
            self.group,
            self.path.clone(),
            self.inputs.clone(),
        )
    }
}
type Installations = std::collections::BTreeSet<InstallationKey>;

fn bind_paths(args: Option<&Actuals>, index: usize, paths: &Option<Paths>) -> Option<Paths> {
    paths
        .as_ref()?
        .iter()
        .map(|p| p.bind(args, index))
        .collect()
}
// A direct alias has an empty selector. None means the origin is
// known only at whole-value granularity.
type Actuals = Vec<(
    Option<Vec<usize>>,
    Option<Vec<returns::Role>>,
    Option<usize>,
)>;
type CallBindings = HashMap<(usize, usize), (Actuals, Option<Span>)>;
type Witnesses = std::collections::BTreeMap<usize, (String, Span)>;
fn record_write(
    writes: &mut Option<Witnesses>,
    origins: Option<Vec<usize>>,
    name: &str,
    span: Span,
) {
    if let Some(slots) = origins {
        if let Some(w) = writes {
            for i in slots {
                w.entry(i).or_insert_with(|| (name.to_owned(), span));
            }
        }
    } else {
        *writes = None;
    }
}
#[derive(Default)]
struct Delta {
    unknown: bool,
    payload_transfers: bool,
    invokes: bool,
    unbounded_store: bool,
    unlocalized: Option<(String, Span)>,
    writes: Vec<(usize, (String, Span), Option<Paths>)>,
    stores: Vec<(usize, Option<Paths>)>,
    installations: Vec<Installation>,
}
impl Delta {
    fn seed(f: &Effect) -> Self {
        Self {
            // The caller must conservatively model an indirect replacement.
            // Merely passing a mutable reference to a reader is not one.
            unknown: f.unknown || !f.replacements.is_empty(),
            invokes: f.invokes,
            payload_transfers: f.payload_transfers,
            unbounded_store: f.unbounded_store,
            unlocalized: if f.written_inputs.is_none() {
                f.write.clone()
            } else {
                None
            },
            writes: f
                .written_inputs
                .iter()
                .flatten()
                .map(|(&i, w)| (i, w.clone(), f.write_paths.get(&i).cloned()))
                .collect(),
            stores: f
                .stored_inputs
                .iter()
                .map(|&i| (i, f.stored_paths.get(&i).cloned()))
                .collect(),
            installations: f.installations.clone(),
        }
    }
    fn empty(&self) -> bool {
        !self.unknown
            && !self.payload_transfers
            && !self.invokes
            && !self.unbounded_store
            && self.unlocalized.is_none()
            && self.writes.is_empty()
            && self.stores.is_empty()
            && self.installations.is_empty()
    }
    fn unlocalized(&mut self, e: &mut Effect, w: &(String, Span)) {
        if e.write.is_none() || e.written_inputs.is_some() {
            e.write.get_or_insert_with(|| w.clone());
            e.written_inputs = None;
            self.unlocalized = Some(w.clone());
        }
    }
    // Each new formal witness crosses an edge once. Family edges have
    // identity bindings. An opaque actual cannot prove independence.
    fn receive(
        &mut self,
        e: &mut Effect,
        from: &Delta,
        args: Option<&Actuals>,
        seen: &mut Installations,
        mut rebase: impl FnMut(&mut Installation) -> bool,
    ) {
        let mut unknown = from.unknown;
        if from.payload_transfers && !e.payload_transfers {
            self.payload_transfers = true;
            e.payload_transfers = true;
        }
        if from.invokes && !e.invokes {
            self.invokes = true;
            e.invokes = true;
        }
        let mut unbounded = from.unbounded_store;
        if let Some(w) = &from.unlocalized {
            self.unlocalized(e, w);
        }
        for &(index, ref witness, ref paths) in &from.writes {
            #[cfg(test)]
            WITNESS_EDGES.set(WITNESS_EDGES.get() + 1);
            let Some(targets) = actuals(args, &index) else {
                self.unlocalized(e, witness);
                continue;
            };
            for &target in targets {
                // Dispatch and direct formal forwarding retain the same
                // selector. Widen to deep access once for an uncertain route.
                let composed = bind_paths(args, index, paths);
                let selected = composed.as_ref();
                if e.write.is_none() {
                    e.write = Some(witness.clone());
                    e.written_inputs = Some(Witnesses::new());
                }
                let Some(writes) = &mut e.written_inputs else {
                    continue;
                };
                if let std::collections::btree_map::Entry::Vacant(slot) = writes.entry(target) {
                    slot.insert(witness.clone());
                    if let Some(paths) = selected {
                        e.write_paths.insert(target, paths.clone());
                    }
                    self.writes
                        .push((target, witness.clone(), selected.cloned()));
                } else if e.write_paths.get(&target) != selected
                    && e.write_paths.remove(&target).is_some()
                {
                    self.writes.push((target, witness.clone(), None));
                }
            }
        }
        for (index, paths) in &from.stores {
            if let Some(targets) = actuals(args, index) {
                let selected = bind_paths(args, *index, paths);
                for &target in targets {
                    if e.stored_inputs.insert(target) {
                        if let Some(paths) = &selected {
                            e.stored_paths.insert(target, paths.clone());
                        }
                        self.stores.push((target, selected.clone()));
                    } else if e.stored_paths.get(&target) != selected.as_ref()
                        && e.stored_paths.remove(&target).is_some()
                    {
                        self.stores.push((target, None));
                    }
                }
            } else {
                unknown = true;
            }
        }
        for store in &from.installations {
            #[cfg(test)]
            INSTALLATION_VISITS.set(INSTALLATION_VISITS.get() + 1);
            let Some(targets) = actuals(args, &store.target) else {
                unknown = true;
                continue;
            };
            unbounded |= targets.is_empty();
            for &target in targets {
                // A cycle adding selectors widens the corresponding formal
                // access above. Never enumerate its unbounded routes.
                let Some(path) = store.path.bind(args, store.target) else {
                    unknown = true;
                    continue;
                };
                let inputs = store
                    .inputs
                    .iter()
                    .map(|(slot, i, p)| {
                        let &[actual] = actuals(args, i)? else {
                            return None;
                        };
                        Some((*slot, actual, p.bind(args, *i)?))
                    })
                    .collect::<Option<Vec<_>>>();
                let Some(inputs) = inputs else {
                    // A local source has no caller formal. The ordered body
                    // supplies the exact site at the call instead.
                    if e.order.is_some() && matches!(store.role, returns::Role::Field(_)) {
                        continue;
                    }
                    unknown = true;
                    continue;
                };
                let mut next = Installation {
                    target,
                    path,
                    inputs,
                    ..store.clone()
                };
                // Bind returned sites before deduplication. Keep a local
                // output distinct from a nested occurrence of its producer.
                // The relation key omits recursive call history.
                if !rebase(&mut next) || !seen.insert(next.key()) {
                    continue;
                }
                if !e.write_paths.contains_key(&target)
                    || next
                        .inputs
                        .iter()
                        .any(|(_, i, p)| !e.stored_paths.contains_key(i) && p.0.is_some())
                {
                    // A single static path can widen when the same argument
                    // is written at multiple depths. A complete ordered plan
                    // still binds each field store at its own program point.
                    unknown |= e.order.is_none() || !matches!(store.role, returns::Role::Field(_));
                    continue;
                }
                e.installations.push(next.clone());
                self.installations.push(next);
            }
        }
        if unbounded && !e.unbounded_store {
            self.unbounded_store = true;
            e.unbounded_store = true;
        }
        if unknown && !e.unknown {
            e.unknown = true;
            self.unknown = true;
        }
    }
}
fn actuals<'a>(args: Option<&'a Actuals>, i: &'a usize) -> Option<&'a [usize]> {
    match args {
        None => Some(std::slice::from_ref(i)),
        Some(args) => args.get(*i)?.0.as_deref(),
    }
}

// All destinations written by a call share one substitution per incoming
// group. A recursive edge must not grow an unbounded call-site history.
#[derive(Default)]
struct InstallationGroups<'a> {
    edges: HashMap<(usize, usize), usize>,
    equivalent: HashMap<(usize, usize, &'a Actuals), usize>,
    shared: HashMap<(usize, Span), Span>,
    sites: HashMap<(usize, Span), (usize, usize)>,
    components: Option<Vec<usize>>,
    // Keep the producer and immediate use. A group's parent is not a
    // context dimension, even on acyclic call diamonds.
    origins: Vec<(usize, usize)>,
    ids: HashMap<(usize, usize, (usize, usize)), usize>,
}
impl<'a> InstallationGroups<'a> {
    fn bind(
        &mut self,
        reverse: &[Vec<usize>],
        callee: usize,
        edge: usize,
        args: &'a Actuals,
        span: Option<Span>,
        group: usize,
    ) -> usize {
        let components = self
            .components
            .get_or_insert_with(|| super::effects::strongly_connected_components(reverse));
        let caller = reverse[callee][edge];
        if components[callee] == components[caller] {
            return group;
        }
        // A repeated effect with the same full substitution has the
        // same possible destinations. Intern that environment once per
        // edge so a diamond of identical forwarders stays compact.
        // A folded projection has two lexical node IDs in Actuals.
        // Reuse the proven invocation identity across both propagation
        // edges, including a forwarding wrapper on just one arm.
        let (callee, edge) = if let Some(&site) = span.and_then(|s| self.shared.get(&(caller, s))) {
            *self.sites.entry((caller, site)).or_insert((callee, edge))
        } else {
            (callee, edge)
        };
        let edge = *self.edges.entry((callee, edge)).or_insert_with(|| {
            *self
                .equivalent
                .entry((callee, caller, args))
                .or_insert(edge)
        });
        let producer = if group == 0 {
            (callee, edge)
        } else {
            self.origins[group - 1]
        };
        *self.ids.entry((callee, edge, producer)).or_insert_with(|| {
            self.origins.push(producer);
            self.origins.len()
        })
    }
}

fn bind_return_origins(
    bindings: &mut CallBindings,
    reverse: &[Vec<usize>],
    arena: &returns::Arena,
) {
    for (&(callee, edge), (args, _)) in bindings {
        let caller = reverse[callee][edge];
        for (origin, path, node) in args {
            if let Some((i, roles)) = node.and_then(|n| arena.projections.get(&(caller, n))) {
                *origin = Some(vec![*i]);
                *path = Some(roles.clone());
            } else if let Some(slots) = node.and_then(|n| arena.roots.get(&(caller, n))) {
                *origin = Some(slots.clone());
                *path = Some(Vec::new());
            }
        }
    }
}

fn solve_graph(
    spans: impl Iterator<Item = Span>,
    mut facts: Vec<Effect>,
    reverse: &[Vec<usize>],
    open: Vec<(Span, usize)>,
    discovery: usize,
    mut returns: returns::Proofs,
    mut bindings: CallBindings,
) -> (HashMap<Span, Effect>, Measurements) {
    let mut solved = returns.solve(&mut facts);
    bind_return_origins(&mut bindings, reverse, &solved.arena);

    let mut groups = InstallationGroups::default();
    returns.publish_order(&mut facts, &solved.arena, &mut groups.shared);
    let mut installed: Vec<Installations> = facts
        .iter()
        .map(|e| e.installations.iter().map(Installation::key).collect())
        .collect();
    let mut pending: Vec<_> = facts.iter().map(Delta::seed).collect();
    let mut queue: VecDeque<_> = pending
        .iter()
        .enumerate()
        .filter_map(|(i, d)| (!d.empty()).then_some(i))
        .collect();
    let mut measurements = Measurements {
        discovery,
        nodes: facts.len(),
        edges: reverse.iter().map(Vec::len).sum(),
        propagation: 0,
    };
    while let Some(callee) = queue.pop_front() {
        let delta = std::mem::take(&mut pending[callee]);
        let mut applied = HashMap::new();
        for (edge, &caller) in reverse[callee].iter().enumerate() {
            measurements.propagation += 1;
            let changes = &mut pending[caller];
            let idle = changes.empty();
            let binding = bindings.get(&(callee, edge));
            // When the installation set is wider than the argument
            // vector, comparing substitutions avoids binding every store
            // for every arm. A shared site proves allocation equivalence
            // only for this callee and delta. Result-producing sites can
            // have their own output environments and must bind separately.
            if let Some((args, Some(span))) = binding
                && delta.installations.len() > args.len()
                && let Some(&site) = groups.shared.get(&(caller, *span))
                && !solved.has_output(caller, *span)
            {
                let prior = *applied.entry((caller, site)).or_insert(args);
                if !std::ptr::eq(prior, args)
                    && prior.len() == args.len()
                    && prior
                        .iter()
                        .zip(args)
                        .all(|(x, y)| x.0 == y.0 && x.1 == y.1)
                {
                    continue;
                }
            }
            // An identity wrapper and its canonical target share the same
            // symbolic allocations. Rebasing these again here duplicates
            // the entire installation set at each forwarding diamond.
            let forwarded = facts[caller]
                .order
                .as_ref()
                .zip(facts[callee].order.as_ref())
                .is_some_and(|(a, b)| a.root == b.root);
            changes.receive(
                &mut facts[caller],
                &delta,
                binding.map(|(args, _)| args),
                &mut installed[caller],
                |store| {
                    // Family edges preserve the original environment. A
                    // returned setter result already has a caller-side site.
                    if forwarded {
                        return true;
                    }
                    let Some((args, span)) = binding else {
                        return true;
                    };
                    if store.group == 0
                        && let Some(span) = span
                        && solved.bind_output(caller, *span, store)
                    {
                        return true;
                    }
                    store.group = groups.bind(reverse, callee, edge, args, *span, store.group);
                    true
                },
            );
            if idle && !changes.empty() {
                if facts[caller].implementation.is_none() {
                    facts[caller].implementation = facts[callee].implementation.clone();
                }
                queue.push_back(caller);
            }
        }
    }
    // The declaration alone cannot prove a callback safe. Preserve the
    // distinction for callers that resolve all of the actual targets.
    for effect in &mut facts {
        if effect.invokes {
            effect.callback_only = !effect.unknown;
            effect.unknown = true;
        }
    }
    solved.finish(&mut facts);
    returns.invalidate_observers(&mut facts);
    returns.propagate_external(&mut facts, reverse);

    // Inherited declarations and injected defaults can share a source span.
    // Their dispatch contexts must be joined, never overwritten by a later one.
    let entries: Vec<_> = spans
        .enumerate()
        .map(|(i, span)| (span, i))
        .chain(open.iter().map(|&(span, family)| (span, family)))
        .collect();
    returns::join_orders(&mut facts, &entries);
    let mut result: HashMap<Span, Effect> = HashMap::new();
    let mut merged = HashMap::<Span, Installations>::new();
    for (span, index) in entries {
        let effect = &facts[index];
        let joined = match result.entry(span) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(effect.clone());
                continue;
            }
            std::collections::hash_map::Entry::Occupied(slot) => slot.into_mut(),
        };
        joined.local_capability_demand = match (
            &joined.local_capability_demand,
            &effect.local_capability_demand,
        ) {
            (Some(a), Some(b)) => {
                let mut demand = a.clone();
                demand.extend(b);
                demand.sort_unstable();
                demand.dedup();
                Some(demand)
            }
            _ => None,
        };
        if joined.callbacks != effect.callbacks {
            joined.callbacks.clear();
        }
        joined.non_rebinding_closures = merge_closure_verdicts(
            &joined.non_rebinding_closures,
            &effect.non_rebinding_closures,
        );
        joined.obligation_free_closures = merge_closure_verdicts(
            &joined.obligation_free_closures,
            &effect.obligation_free_closures,
        );

        if joined.order != effect.order {
            joined.order = None;
        }
        joined.fresh_container &= effect.fresh_container;
        if joined.written_inputs != effect.written_inputs {
            joined.written_inputs = None;
        }
        if joined.write_paths != effect.write_paths {
            joined.write_paths.clear();
        }
        if joined.replacements != effect.replacements {
            joined.unknown = true;
        }
        if joined.summary != effect.summary {
            joined.summary = None;
        }
        if joined.payload_parameters != effect.payload_parameters {
            joined.payload_parameters = None;
        }
        if !joined.unknown && joined.write.is_none() && (effect.unknown || effect.write.is_some()) {
            joined.implementation = effect.implementation.clone();
        }
        if joined.path_witnesses != effect.path_witnesses {
            joined.path_witnesses.clear();
        }
        if joined.stored_paths != effect.stored_paths {
            joined.stored_paths.clear();
        }
        if !effect.installations.is_empty() {
            let seen = merged
                .entry(span)
                .or_insert_with(|| joined.installations.iter().map(Installation::key).collect());
            joined.installations.extend(
                effect
                    .installations
                    .iter()
                    .filter(|store| seen.insert(store.key()))
                    .cloned(),
            );
        }
        joined.stored_inputs.extend(&effect.stored_inputs);
        joined.unbounded_store |= effect.unbounded_store;
        joined.callback_only &= effect.callback_only;
        joined.invokes |= effect.invokes;
        joined.payload_transfers |= effect.payload_transfers;
        joined.unknown |= effect.unknown;
        joined.may_external |= effect.may_external;
        if joined.write.is_none() {
            joined.write = effect.write.clone();
        }
    }
    // Field stores with fully resolved destinations are checked against
    // the actual receiver site. A local setter preserves identity, while a
    // setter called on an external object still requires escape permission.
    for effect in result.values_mut() {
        if !effect.unknown && !effect.unbounded_store {
            if effect.order.is_some() {
                // Replay checks the actual destination for every field installation,
                // including a source selected from more than one formal.
                effect.stored_inputs.clear();
                continue;
            }
            for store in &effect.installations {
                for (_, i, _) in &store.inputs {
                    effect.stored_inputs.remove(i);
                }
            }
        }
    }
    mark_synchronized_writes(&mut result, &returns);
    (result, measurements)
}

fn mark_synchronized_writes(result: &mut HashMap<Span, Effect>, returns: &returns::Proofs) {
    let synchronized = returns.synchronized_write_witnesses();
    for effect in result.values_mut() {
        effect.synchronized_writes = effect
            .write
            .iter()
            .chain(effect.written_inputs.iter().flat_map(|w| w.values()))
            .map(|(_, at)| *at)
            .chain(
                effect
                    .path_witnesses
                    .values()
                    .flatten()
                    .map(|(_, _, at)| *at),
            )
            .filter(|at| synchronized.contains(at))
            .collect();
    }
}

#[derive(Debug)]
struct Measurements {
    discovery: usize,
    nodes: usize,
    edges: usize,
    propagation: usize,
}
impl Measurements {
    fn total(&self) -> usize {
        self.discovery + self.nodes + self.edges + self.propagation
    }
}

/// Families form a graph over immediate inheritance edges. A direct node
/// inherits its parent's implementation only when this class has no declaration;
/// a virtual node joins its direct node and immediate child families. Overlapping
/// descendant sets therefore share nodes instead of expanding target lists.
#[derive(Default)]
struct Dispatch {
    abstract_owners: std::collections::HashSet<String>,
    defaults: HashMap<String, Vec<String>>,
    bases: HashMap<String, Option<String>>,
    children: HashMap<String, Vec<String>>,
    discovery: usize,
}
impl Dispatch {
    fn add_class(&mut self, owner: &str, base: Option<&str>) {
        self.discovery += 1;
        self.bases.insert(owner.to_owned(), base.map(str::to_owned));
        if let Some(base) = base {
            self.discovery += 1;
            self.children
                .entry(base.to_owned())
                .or_default()
                .push(owner.to_owned());
        }
    }
    fn base_of(&self, owner: &str) -> Option<&str> {
        self.bases.get(owner).and_then(|v| v.as_deref())
    }
}
fn family_node(
    method: (&str, &str, bool),
    hierarchy: &mut Dispatch,
    methods: &HashMap<(String, String), usize>,
    families: &mut HashMap<(String, String, bool), usize>,
    facts: &mut Vec<Effect>,
    reverse: &mut Vec<Vec<usize>>,
) -> usize {
    hierarchy.discovery += 1;
    let root = (method.0.to_owned(), method.1.to_owned(), method.2);
    if let Some(&id) = families.get(&root) {
        return id;
    }
    let id = facts.len();
    families.insert(root.clone(), id);
    facts.push(Effect::default());
    reverse.push(Vec::new());
    let mut pending = vec![root];
    while let Some(key) = pending.pop() {
        hierarchy.discovery += 1;
        let node = families[&key];
        let (owner, name, direct) = &key;
        let mut dependencies = Vec::new();
        if *direct {
            if let Some(&callee) = methods.get(&(owner.clone(), name.clone())) {
                reverse[callee].push(node);
            } else if let Some(base) = hierarchy.base_of(owner) {
                dependencies.push((base.to_owned(), name.clone(), true));
            } else if let Some(defaults) = hierarchy.defaults.get(owner) {
                for interface in defaults {
                    dependencies.push((interface.clone(), name.clone(), true));
                }
            } else {
                facts[node].unknown = true;
            }
        } else {
            if !hierarchy.abstract_owners.contains(owner) {
                dependencies.push((owner.clone(), name.clone(), true));
            }
            for child in hierarchy.children.get(owner).into_iter().flatten() {
                dependencies.push((child.clone(), name.clone(), false));
            }
        }
        for dependency in dependencies {
            hierarchy.discovery += 1;
            let callee = *families.entry(dependency.clone()).or_insert_with(|| {
                let next = facts.len();
                facts.push(Effect::default());
                reverse.push(Vec::new());
                pending.push(dependency);
                next
            });
            reverse[callee].push(node);
        }
    }
    id
}

#[cfg(test)]
thread_local! {
    static LIVE_MEMBERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static SUBSTITUTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CANONICAL_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static FIELD_LOOKUPS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static MEMBER_REQUESTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static MEMBER_MISSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CHILD_SLOTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PARAMETER_BINDINGS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TYPE_NODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static LOCAL_VISITS: std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
    static SELECTOR_NODES:std::cell::Cell<usize>=const {std::cell::Cell::new(0)};
    pub(crate) static INSTALLATION_VISITS:std::cell::Cell<usize>=const {std::cell::Cell::new(0)};
    static WITNESS_EDGES:std::cell::Cell<usize>=const {std::cell::Cell::new(0)};
    static ORIGIN_VISITS:std::cell::Cell<usize>=const {std::cell::Cell::new(0)};
    static RECEIVER_RESOLUTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    #[test]
    fn shared_lexical_closure_verdicts_are_conjunctive_and_serializable() {
        let span = Span::new(0, 1, 1, 1);
        for other in [vec![(span, false)], vec![]] {
            assert_eq!(
                merge_closure_verdicts(&[(span, true)], &other),
                vec![(span, false)]
            );
            assert_eq!(
                merge_closure_verdicts(&other, &[(span, true)]),
                vec![(span, false)]
            );
        }
        assert_eq!(
            merge_closure_verdicts(&[(span, true)], &[(span, true)]),
            vec![(span, true)]
        );
        let effect = Effect {
            non_rebinding_closures: vec![(span, true)],
            obligation_free_closures: vec![(span, true)],
            ..Default::default()
        };
        let json = serde_json::to_value(&effect).unwrap();
        assert_eq!(serde_json::from_value::<Effect>(json).unwrap(), effect);
    }

    #[test]
    fn generic_member_access_indexes_parameters_once_per_declaration() {
        use crate::{lexer::Lexer, parser::Parser};
        for n in [16, 64, 256] {
            let params = (0..n)
                .map(|i| format!("T{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let args = "i64,".repeat(n - 1) + "Array<i64>";
            let last = n - 1;
            for repeats in [1, n] {
                let mut source = format!(
                    "import std::collections::Array;class C<{params}>{{pub xs:T{last};}}enum E<{params}>{{Rows(T{last})}}fn read(c:C<{args}>,e:E<{args}>){{"
                );
                source.push_str(&"c.xs.len();match e {E::Rows(xs)=>{xs.len();}};".repeat(repeats));
                source.push('}');
                let (program, errors) =
                    Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
                assert!(errors.is_empty(), "{errors:?}");
                let Item::Function(f) = program.items.last().unwrap() else {
                    panic!("function")
                };
                PARAMETER_BINDINGS.set(0);
                RECEIVER_RESOLUTIONS.set(0);
                let facts = solve(&[("", &program)], &HashMap::new());
                assert!(!facts[&f.span].unknown);
                assert_eq!(PARAMETER_BINDINGS.get(), 2 * n);
                assert_eq!(RECEIVER_RESOLUTIONS.get(), 4 * repeats);
                println!(
                    "generic_arity={n} repetitions={repeats} bindings={} resolutions={}",
                    PARAMETER_BINDINGS.get(),
                    RECEIVER_RESOLUTIONS.get()
                );
            }
        }
    }

    #[test]
    fn array_aggregate_type_nodes_scale_with_projections() {
        use crate::{lexer::Lexer, parser::Parser};
        for depth in [16, 64, 256] {
            for repeats in [1, 4] {
                let mut source = String::from("import std::collections::Array;fn read(x0:i64){");
                for i in 0..depth {
                    source.push_str(&format!("let row{i}=[x{i}];let x{}=row{i}[0][0];", i + 1));
                    source.push_str(&format!("row{i}[0].len();").repeat(repeats));
                }
                source.push_str(&format!("println(x{depth});}}"));
                let (mut program, errors) =
                    Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
                assert!(errors.is_empty(), "{errors:?}");
                let Item::Function(f) = &mut program.items[0] else {
                    panic!("function")
                };
                // Build the input directly to measure the resolver independently
                // of the parser's nesting limit.
                f.params[0].ty = (0..depth).fold(Type::I64, |ty, _| Type::Array(Box::new(ty)));
                let span = f.span;
                TYPE_NODES.set(0);
                RECEIVER_RESOLUTIONS.set(0);
                let facts = solve(&[("", &program)], &HashMap::new());
                assert!(!facts[&span].unknown);
                assert_eq!(TYPE_NODES.get(), depth);
                assert!(RECEIVER_RESOLUTIONS.get() <= (repeats + 3) * depth + 1);
                println!(
                    "projection_depth={depth} repetitions={repeats} type_nodes={} resolutions={}",
                    TYPE_NODES.get(),
                    RECEIVER_RESOLUTIONS.get()
                );
            }
        }
    }

    #[test]
    fn everyday_fallback_origin_dimensions() {
        use crate::{lexer::Lexer, parser::Parser};
        for parameters in [1, 2, 4, 8] {
            for calls in [1, 4, 16, 64] {
                let params = (0..parameters)
                    .map(|i| format!("a{i}:Array<i64>"))
                    .collect::<Vec<_>>()
                    .join(",");
                let choices = (0..parameters)
                    .map(|i| format!("if flag {{ value=a{i}; }}"))
                    .collect::<String>();
                let source = format!(
                    "import std::collections::Map; import std::collections::Array; fn f(flag:bool,{params}) {{ let m:Map<i64,Array<i64>>=Map::new(); let mut value=a0; for i in 0..2 {{ {choices} let old=value; value=old; }} {} }}",
                    "m.get_or(0,value).push(1);".repeat(calls)
                );
                let (program, diagnostics) =
                    Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
                assert!(diagnostics.is_empty(), "{diagnostics:?}");
                ORIGIN_VISITS.set(0);
                RECEIVER_RESOLUTIONS.set(0);
                let _ = solve(&[("", &program)], &HashMap::new());
                assert!(ORIGIN_VISITS.get() <= 30 * (parameters + calls + 1));
                assert!(RECEIVER_RESOLUTIONS.get() <= 30 * (parameters + calls + 1));
                println!(
                    "fallback parameters={parameters} calls={calls} origins={} receivers={}",
                    ORIGIN_VISITS.get(),
                    RECEIVER_RESOLUTIONS.get()
                );
            }
        }
    }

    #[test]
    fn array_aggregate_origin_back_edges_scale() {
        use crate::{lexer::Lexer, parser::Parser};
        for assignments in [16, 64, 256] {
            for reads in [1, 64, 256] {
                let src = format!(
                    r#"class Item{{pub n:i64;pub fn to_string(self)->String{{self.n=42;"ok"}}}}fn show(x:Item,y:Item){{let mut p=y;let mut q=p;for i in 0..2{{{}q=p;{}p=q;}}}}"#,
                    "println(q);".repeat(reads),
                    "p=x;".repeat(assignments)
                );
                let (p, ds) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
                assert!(ds.is_empty(), "{ds:?}");
                let f = p
                    .items
                    .iter()
                    .find_map(|it| match it {
                        Item::Function(f) if f.name == "show" => Some(f),
                        _ => None,
                    })
                    .expect("show declaration");
                ORIGIN_VISITS.set(0);
                let effects = solve(&[("", &p)], &HashMap::new());
                let writes = effects[&f.span].written_inputs.as_ref().unwrap();
                assert_eq!(writes.keys().copied().collect::<Vec<_>>(), vec![0, 1]);
                println!(
                    "updates={assignments} reads={reads} origin_nodes={}",
                    ORIGIN_VISITS.get()
                );
                assert!((assignments..=assignments + 6).contains(&ORIGIN_VISITS.get()));
            }
        }
    }

    #[test]
    fn array_aggregate_receiver_resolution_scales() {
        for n in [16, 64, 256] {
            let mut source = String::from(
                "import std::collections::Array; enum P { Blob(Array<i64>) } fn read(p:P)->i64 {match p {P::Blob(xs)=>{",
            );
            source.push_str("let a0=xs;");
            for i in 1..n {
                source.push_str(&format!("let a{i}=a{};", i - 1));
            }
            for i in 0..n {
                source.push_str(&format!("a{i}.len();"));
            }
            source.push_str("}};0}");
            let (program, errors) =
                crate::parser::Parser::new(crate::lexer::Lexer::new(&source).tokenize().unwrap())
                    .parse();
            assert!(errors.is_empty(), "{errors:?}");
            RECEIVER_RESOLUTIONS.with(|c| c.set(0));
            let effects = solve(&[("", &program)], &HashMap::new());
            let Item::Function(f) = program.items.last().unwrap() else {
                panic!("function")
            };
            assert!(!effects[&f.span].unknown);
            let count = RECEIVER_RESOLUTIONS.with(|c| c.get());
            assert!(count <= n + 3, "{n}: {count}");
            assert_eq!(Raw::collect(&f.body), Raw::collect(&f.body));
            eprintln!("aggregate_aliases={n} receiver_resolutions={count}");
            let mut source = String::from("import std::collections::Array;");
            for i in 0..n {
                source.push_str(&format!("class C{i}{{pub next:C{};}}", i + 1));
            }
            source.push_str(&format!(
                "class C{n}{{pub xs:Array<i64>;}}fn read(p:C0)->i64{{let leaf=p{};",
                ".next".repeat(n)
            ));
            for _ in 0..n {
                source.push_str("leaf.xs.len();");
            }
            source.push_str("0}");
            let (program, errors) =
                crate::parser::Parser::new(crate::lexer::Lexer::new(&source).tokenize().unwrap())
                    .parse();
            assert!(errors.is_empty(), "{errors:?}");
            RECEIVER_RESOLUTIONS.with(|c| c.set(0));
            let effects = solve(&[("", &program)], &HashMap::new());
            let Item::Function(f) = program.items.last().unwrap() else {
                panic!("function")
            };
            assert!(!effects[&f.span].unknown);
            let count = RECEIVER_RESOLUTIONS.with(|c| c.get());
            assert!(count <= 2 * n + 2, "{n}: {count}");
            assert_eq!(Raw::collect(&f.body), Raw::collect(&f.body));
            eprintln!("aggregate_depth_and_fanout={n} receiver_resolutions={count}");
        }
    }
    use super::*;
    #[test]
    fn array_aggregate_shared_source_spans_keep_field_types_separate() {
        let source = "class A{pub value:Array<i64>;}class B{pub value:Writer;}class Writer{pub n:i64;pub fn len(self)->i64{self.n=1;self.n}}fn read_a(p:A)->i64{p.value.len()}fn read_b(p:B)->i64{p.value.len()}";
        let (mut program, errors) =
            crate::parser::Parser::new(crate::lexer::Lexer::new(source).tokenize().unwrap())
                .parse();
        assert!(errors.is_empty(), "{errors:?}");
        let Item::Class(a) = &program.items[0] else {
            panic!("class")
        };
        let shared = a.span;
        let Item::Class(b) = &mut program.items[1] else {
            panic!("class")
        };
        b.span = shared;
        let facts = solve(&[("", &program)], &HashMap::new());
        for (index, safe) in [(3, true), (4, false)] {
            let Item::Function(f) = &program.items[index] else {
                panic!("function")
            };
            let effect = &facts[&f.span];
            assert_eq!(
                !effect.unknown && effect.write.is_none(),
                safe,
                "{effect:?}"
            );
        }
    }

    #[test]
    fn array_interface_dispatch_summary_work_is_linear() {
        for n in [16, 64, 256] {
            let mut source = String::from("interface R {fn read(self)->i64;}");
            for i in 0..n {
                source.push_str(&format!(
                    "class C{i} implements R {{pub n:i64;pub fn read(self)->i64 {{self.n=1;1}}}}"
                ));
            }
            let (program, errors) = crate::parser::Parser::new(
                crate::lexer::Lexer::new(&source)
                    .tokenize()
                    .expect("tokens"),
            )
            .parse();
            assert!(errors.is_empty(), "{errors:?}");
            let (facts, work) = solve_counted(&[("", &program)], &HashMap::new(), None);
            let Item::Interface(interface) = &program.items[0] else {
                panic!("interface")
            };
            assert!(facts[&interface.methods[0].span].write.is_some());
            assert!(work.total() <= 24 * n + 24, "{work:?}");
            println!("conformances={n}: {work:?}");
        }
    }
    #[test]
    fn array_method_summary_chain_work_is_linear() {
        for n in [16, 64, 256] {
            let mut source = String::from("class G {pub c:i64;");
            for i in 0..n {
                let body = if i + 1 == n {
                    "self.c=2;".to_owned()
                } else {
                    format!("self.m{}();self.m{}();", i + 1, i + 1)
                };
                source.push_str(&format!("pub fn m{i}(self){{{body}}}"));
            }
            source.push('}');
            let (program, errors) = crate::parser::Parser::new(
                crate::lexer::Lexer::new(&source)
                    .tokenize()
                    .expect("tokens"),
            )
            .parse();
            assert!(errors.is_empty(), "{errors:?}");
            let (facts, work) = solve_counted(&[("", &program)], &HashMap::new(), None);
            assert_eq!(facts.len(), n);
            assert!(
                facts
                    .values()
                    .all(|effect| effect.write.as_ref().is_some_and(|(field, _)| field == "c"))
            );
            assert!(work.total() <= 24 * n, "{n}: {work:?}");
            println!("method_chain={n} measurements={work:?}");
        }
    }
    #[test]
    fn array_method_summary_override_fanout_shares_edges() {
        for n in [16, 64, 256] {
            let mut source = String::from(
                "open class G{pub c:i64;pub open fn cost(self)->i64{return self.c;}pub fn repeat(self){",
            );
            for _ in 0..n {
                source.push_str("self.cost();");
            }
            source.push_str("}}");
            for i in 0..n {
                let write = if i == 0 { "self.c=2;" } else { "" };
                source.push_str(&format!("class H{i} extends G{{pub override fn cost(self)->i64{{{write}return self.c;}}}}"));
            }
            let (program, errors) = crate::parser::Parser::new(
                crate::lexer::Lexer::new(&source)
                    .tokenize()
                    .expect("tokens"),
            )
            .parse();
            assert!(errors.is_empty(), "{errors:?}");
            let (facts, work) = solve_counted(&[("", &program)], &HashMap::new(), None);
            assert_eq!(facts.len(), n + 2);
            assert!(work.total() <= 24 * n + 24, "{n}: {work:?}");
            let Item::Class(base) = &program.items[0] else {
                panic!("class");
            };
            assert!(facts[&base.methods[1].span].write.is_some());
            println!("override_family={n} repeated_calls={n} measurements={work:?}");
        }
    }
    #[test]
    fn array_method_summary_deep_families_have_linear_discovery_and_storage() {
        for overrides in [false, true] {
            for n in [16, 64, 256] {
                let mut source = String::new();
                for i in 0..n {
                    let base = if i == 0 {
                        String::new()
                    } else {
                        format!("extends G{}", i - 1)
                    };
                    let field = if i == 0 { "pub c:i64;" } else { "" };
                    let cost = if i == 0 {
                        "pub open fn cost(self)->i64{self.c=2;return self.c;}"
                    } else if overrides {
                        "pub open override fn cost(self)->i64{return self.c;}"
                    } else {
                        ""
                    };
                    source.push_str(&format!("open class G{i} {base}{{{field}{cost}pub fn call{i}(self)->i64{{return self.cost();}}}}"));
                }
                let (program, errors) = crate::parser::Parser::new(
                    crate::lexer::Lexer::new(&source)
                        .tokenize()
                        .expect("tokens"),
                )
                .parse();
                assert!(errors.is_empty(), "{errors:?}");
                let (facts, measured) = solve_counted(&[("", &program)], &HashMap::new(), None);
                assert!(measured.discovery <= 10 * n, "{n}: {measured:?}");
                assert!(measured.nodes <= 4 * n + 2, "{n}: {measured:?}");
                assert!(measured.edges <= 5 * n, "{n}: {measured:?}");
                assert!(measured.propagation <= 10 * n, "{n}: {measured:?}");
                let Item::Class(last) = &program.items[n - 1] else {
                    panic!("class");
                };
                assert_eq!(
                    facts[&last.methods.last().expect("method").span]
                        .write
                        .is_some(),
                    !overrides
                );
                println!("deep_classes={n} overrides={overrides} {measured:?}");
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    static FRESH_RETURN_EVENTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[test]
fn fresh_container_return_proof_scales_with_body_events() {
    for count in [16, 64, 256] {
        let mut source = String::from("fn copy()->Array<i64>{let a0=[];");
        for i in 1..count {
            source.push_str(&format!("let a{i}=a{};", i - 1));
        }
        source.push_str(&format!("return a{};}}", count - 1));
        let (program, diagnostics) =
            crate::parser::Parser::new(crate::lexer::Lexer::new(&source).tokenize().unwrap())
                .parse();
        assert!(diagnostics.is_empty());
        FRESH_RETURN_EVENTS.set(0);
        let Item::Function(function) = &program.items[0] else {
            panic!("function");
        };
        assert!(Raw::collect(&function.body).effect.fresh_container);
        let events = FRESH_RETURN_EVENTS.get();
        assert!(events <= 12 * count + 16, "{count}: {events}");
        println!("fresh_bindings={count} events={events}");
    }
}

#[cfg(test)]
mod projection_tests {
    use super::*;
    use crate::{lexer::Lexer, parser::Parser};

    fn parse(src: &str) -> Program {
        let (p, ds) = Parser::new(Lexer::new(src).tokenize().unwrap()).parse();
        assert!(ds.is_empty(), "{src}: {ds:?}");
        p
    }

    #[test]
    fn composite_members_share_substitution_across_bodies() {
        for d in [16, 64, 256] {
            for r in [1, 4, 64, 256] {
                let mut src = String::from(
                    "import std::collections::Array;class C<T>{pub row:T;}enum E<T>{Rows(T)}",
                );
                let helpers = r.min(4);
                for i in 0..helpers {
                    src.push_str(&format!(
                        "fn f{i}(c:C<i64>,other:C<i64>,e:E<i64>){{let x=true ? c : other;let y=e;"
                    ));
                    src.push_str(
                        &"x.row.len();match y{E::Rows(a)=>{a.len();}};".repeat(r / helpers),
                    );
                    src.push('}');
                }
                let mut p = parse(&src);
                let member = (0..d).fold(Type::Named("T".into()), |t, _| Type::Array(Box::new(t)));
                let Item::Class(c) = &mut p.items[0] else {
                    panic!()
                };
                c.fields[0].ty = member.clone();
                let Item::Enum(e) = &mut p.items[1] else {
                    panic!()
                };
                e.variants[0].payload[0] = member;
                for counter in [
                    &MEMBER_REQUESTS,
                    &MEMBER_MISSES,
                    &SUBSTITUTIONS,
                    &CANONICAL_VISITS,
                    &TYPE_NODES,
                    &CHILD_SLOTS,
                    &RECEIVER_RESOLUTIONS,
                ] {
                    counter.set(0);
                }
                let facts = solve(&[("", &p)], &HashMap::new());
                assert_eq!(facts.len(), helpers);
                assert!(facts.values().all(|e| !e.unknown && e.write.is_none()));
                assert_eq!(MEMBER_REQUESTS.get(), 2 * r);
                assert_eq!(MEMBER_MISSES.get(), 2);
                assert_eq!(SUBSTITUTIONS.get(), 2 * (d + 1));
                assert_eq!(TYPE_NODES.get(), 2 * d);
                assert_eq!(CHILD_SLOTS.get(), 2 * d);
                assert_eq!(CANONICAL_VISITS.get(), 6 * helpers);
                assert!(RECEIVER_RESOLUTIONS.get() <= 6 * r + 4 * helpers);
                assert_eq!(LIVE_MEMBERS.get(), 2);
                println!(
                    "composite depth={d} repetitions={r} requests={} hits={} misses={} visited={} canonical={} nodes={} children={} live={} receivers={}",
                    MEMBER_REQUESTS.get(),
                    MEMBER_REQUESTS.get() - MEMBER_MISSES.get(),
                    MEMBER_MISSES.get(),
                    SUBSTITUTIONS.get(),
                    CANONICAL_VISITS.get(),
                    TYPE_NODES.get(),
                    CHILD_SLOTS.get(),
                    LIVE_MEMBERS.get(),
                    RECEIVER_RESOLUTIONS.get()
                );
                let decls = declarations(&[("", &p)], None);
                let mut types = TypeIndex::default();
                let owners = ["C", "E"].map(|name| Type::Generic(name.into(), vec![Type::I64]));
                for (owner, member, bindings) in [
                    (
                        &owners[0],
                        &decls.fields[&(0, "row")].ty,
                        &decls.class_parameters[0],
                    ),
                    (
                        &owners[1],
                        &decls.variants[&(0, "Rows")][0],
                        &decls.enum_parameters[0],
                    ),
                ] {
                    let mut project = || {
                        types
                            .project(
                                &View::Source(owner, FileId::ENTRY),
                                member,
                                bindings,
                                FileId::ENTRY,
                                &decls,
                            )
                            .unwrap()
                    };
                    let mut t = project();
                    for _ in 0..r {
                        assert!(std::ptr::eq(&*t, &*project()));
                    }
                    for _ in 0..d {
                        assert!(matches!(&*t,Type::Generic(name,_) if name=="Array"));
                        assert!(t.child(1).is_none());
                        t = t.child(0).unwrap();
                    }
                    assert_eq!(*t, Type::I64);
                }
            }
        }
    }

    #[test]
    fn inherited_fields_cache_declaring_class() {
        for d in [16, 64, 256] {
            let mut src = String::from("open class C0{pub row:i64;}");
            for i in 1..=d {
                src.push_str(&format!("open class C{i} extends C{}{{}}", i - 1));
            }
            let p = parse(&src);
            let decls = declarations(&[("", &p)], None);
            for r in [1, 4, 64, 256] {
                let mut types = TypeIndex::default();
                FIELD_LOOKUPS.set(0);
                for _ in 0..r {
                    assert_eq!(types.declaring_class(&decls, d, "row", false), Some(0));
                }
                assert_eq!(FIELD_LOOKUPS.get(), d + 1);
                println!(
                    "inheritance={d} requests={r} visits={}",
                    FIELD_LOOKUPS.get()
                );
            }
        }
    }

    #[test]
    fn member_identity_and_cache_isolation() {
        let mut p = parse(
            "import std::collections::Array;class C<T>{pub a:Array<T>;pub b:Array<T>;}enum E<T>{One(Array<T>,Array<T>),Two(Array<T>)}",
        );
        let other = parse("class C<T>{pub a:T;}");
        let mut other = other;
        let Item::Class(c) = &mut other.items[0] else {
            panic!()
        };
        c.span.file_id = FileId(1);
        let owners = [
            Type::I64,
            Type::String,
            Type::FixedArray(Box::new(Type::I64), 2),
            Type::FixedArray(Box::new(Type::I64), 3),
        ]
        .map(|t| Type::Generic("C".into(), vec![t]));
        let missing = Type::Generic("C".into(), vec![]);
        let en = Type::Generic("E".into(), vec![Type::I64]);
        for depth in 1..=2 {
            if depth == 2 {
                let Item::Class(c) = &mut p.items[0] else {
                    panic!()
                };
                c.fields[0].ty = Type::Array(Box::new(c.fields[0].ty.clone()));
            }
            let decls = declarations(&[("one", &p), ("two", &other)], None);
            let mut types = TypeIndex::default();
            let mut project = |ty, field| {
                types.project(
                    &View::Source(ty, FileId::ENTRY),
                    &decls.fields[&(0, field)].ty,
                    &decls.class_parameters[0],
                    FileId::ENTRY,
                    &decls,
                )
            };
            for owner in &owners {
                let mut t = project(owner, "a").unwrap();
                assert!(std::ptr::eq(&*t, &*project(owner, "a").unwrap()));
                for _ in 0..depth {
                    t = t.child(0).unwrap();
                }
                assert_eq!(*t, *View::Source(owner, FileId::ENTRY).child(0).unwrap());
            }
            assert!(project(&missing, "a").is_none());
            assert!(project(&missing, "a").is_none());
            assert!(project(&owners[0], "b").is_some());
            assert_eq!(types.members.len(), 6);
            for (v, i) in [("One", 0), ("One", 1), ("Two", 0)] {
                let t = types
                    .project(
                        &View::Source(&en, FileId::ENTRY),
                        &decls.variants[&(0, v)][i],
                        &decls.enum_parameters[0],
                        FileId::ENTRY,
                        &decls,
                    )
                    .unwrap();
                assert_eq!(*t.child(0).unwrap(), Type::I64);
            }
            assert_eq!(types.members.len(), 9);
            assert_ne!(
                types.id(&View::Source(&owners[0], FileId(0)), &decls),
                types.id(&View::Source(&owners[0], FileId(1)), &decls)
            );
        }
    }
}

#[test]
fn storage_contract_witness_edges_scale_with_distinct_facts() {
    use crate::{lexer::Lexer, parser::Parser};
    for count in [8, 32, 128] {
        for fanout in [1, 4, 16] {
            let vars = (0..count).map(|i| format!("x{i}")).collect::<Vec<_>>();
            let params = vars
                .iter()
                .map(|x| format!("{x}:Item"))
                .collect::<Vec<_>>()
                .join(",");
            let args = vars.join(",");
            let mut src = String::from("class Item{pub n:i64;}");
            for i in 0..count {
                src.push_str(&format!("fn put{i}(v:Item){{v.n={i};}}"));
            }
            src.push_str(&format!("fn group({params}){{"));
            for x in 0..count {
                src.push_str(&format!("put{x}(x{x});"));
            }
            src.push('}');
            for i in 0..fanout {
                src.push_str(&format!("fn relay{i}({params}){{group({args});}}"));
            }
            let (program, ds) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
            assert!(ds.is_empty(), "{ds:?}");
            WITNESS_EDGES.set(0);
            let (facts, work) = solve_counted(&[("", &program)], &HashMap::new(), None);
            for item in &program.items {
                if let Item::Function(f) = item
                    && f.name.starts_with("relay")
                {
                    let writes = facts[&f.span].written_inputs.as_ref().unwrap();
                    assert_eq!(writes.len(), count);
                    for (i, (_, span)) in writes {
                        assert!(
                            src[span.start..]
                                .split(';')
                                .next()
                                .unwrap()
                                .ends_with(&format!("={i}"))
                        );
                    }
                }
            }
            println!(
                "formal_count={count} fanout={fanout} edge_visits={} witness_edges={}",
                work.propagation,
                WITNESS_EDGES.get()
            );
            assert_eq!(WITNESS_EDGES.get(), count * (fanout + 1));
            assert_eq!(work.propagation, count + fanout);
        }
    }
}

#[test]
fn allocation_contract_local_classification_counts() {
    use crate::{lexer::Lexer, parser::Parser};
    for depth in [16, 64, 256] {
        for calls in [1, 16, 128] {
            let mut code = "import std::collections::Array;fn inspect(){let v0=[0];".to_owned();
            for i in 0..depth {
                code.push_str(&format!("let v{}:Array<i64>=v{i};", i + 1));
            }
            code.push_str(&format!("v{depth}.sort();").repeat(calls));
            code.push('}');
            let (p, ds) = Parser::new(Lexer::new(&code).tokenize().unwrap()).parse();
            assert!(ds.is_empty(), "{ds:?}");
            LOCAL_VISITS.set(0);
            let facts = solve(&[("", &p)], &HashMap::new());
            assert!(facts.values().all(|e| !e.unknown && e.write.is_none()));
            println!(
                "local_depth={depth} calls={calls} visited={}",
                LOCAL_VISITS.get()
            );
            assert_eq!(LOCAL_VISITS.get(), depth + 1);
        }
    }
}

#[test]
fn call_storage_forwarding_shares_selector_suffixes() {
    use crate::{lexer::Lexer, parser::Parser};
    for depth in [8, 32, 128, 512] {
        let mut source = String::from(
            "import std::collections::Map;class W0{pub n:i64;}fn write0(w:W0){w.n=42;}fn store0(m:Map<i64,W0>,w:W0){m.insert(1,w);}",
        );
        for i in 1..=depth {
            let prev = i - 1;
            source.push_str(&format!("class W{i}{{pub x:W{prev};}}fn write{i}(w:W{i}){{write{prev}(w.x);}}fn store{i}(m:Map<i64,W0>,w:W{i}){{store{prev}(m,w.x);}}"));
        }
        let (p, ds) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
        assert!(ds.is_empty(), "{ds:?}");
        SELECTOR_NODES.set(0);
        let effects = solve(&[("", &p)], &HashMap::new());
        let mut retained = std::collections::HashSet::new();
        for item in &p.items {
            let Item::Function(f) = item else { continue };
            let e = &effects[&f.span];
            let write = f.name.starts_with("write");
            let path = if write {
                e.write_paths[&0].first().unwrap()
            } else {
                e.stored_paths[&1].first().unwrap()
            };
            let mut track = |mut p: &Path| {
                while let Some(node) = &p.0 {
                    if !retained.insert(Arc::as_ptr(node)) {
                        break;
                    }
                    assert_eq!(node.0, returns::Role::Field("x".into()));
                    p = &node.1;
                }
            };
            track(path);
            if !write {
                let [store] = e.installations.as_slice() else {
                    panic!("missing store at {}", f.name)
                };
                track(&store.inputs[0].2);
            }
            if f.name[5..].parse::<usize>().unwrap() == depth {
                assert_eq!(path.len(), depth);
            }
        }
        println!(
            "selector depth={depth} constructed={} retained={}",
            SELECTOR_NODES.get(),
            retained.len()
        );
        assert_eq!(retained.len(), depth * 3);
        assert_eq!(SELECTOR_NODES.get(), depth * 3);
    }
}

#[test]
fn interface_mutable_scalar_effects_localize_inputs() {
    let source = "interface R { fn f(self, x: &mut i64); } class C implements R { pub n:i64; pub fn f(self, x:&mut i64) { x=x+self.n; } }";
    let (program, diagnostics) =
        crate::parser::Parser::new(crate::lexer::Lexer::new(source).tokenize().unwrap()).parse();
    assert!(diagnostics.is_empty());
    let facts = solve(&[("", &program)], &HashMap::new());
    for item in &program.items {
        if let Item::Interface(interface) = item {
            let effect = &facts[&interface.methods[0].span];
            assert!(!effect.unknown, "{effect:?}");
            assert!(effect.write.is_none(), "{effect:?}");
            assert!(effect.replacements.is_empty(), "{effect:?}");
        }
    }
}
