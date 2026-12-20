//! Declaration-scoped read/write evidence for calls on borrowed array elements.
use super::field_writes::DeclNames;
use super::intrinsics::{FreeBuiltin, OutputBuiltin};
use crate::diagnostics::{FileId, Span};
use crate::parser::ast::*;
use crate::parser::iter::{AstEvent, AstWalk};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Effect {
    pub unknown: bool,
    /// Every return is backed by independent outer container storage.
    pub fresh_container: bool,
    /// Possible sources of nested mutable storage, in parameter order.
    /// None means unresolved. An empty set proves deep independence.
    pub payload_parameters: Option<Vec<usize>>,
    /// Direct aliases and projections of formal arguments, distinct from
    /// parameters supplying only the contents of an independent wrapper.
    #[serde(default)]
    pub result_roots: Option<Vec<(usize, bool)>>,
    pub implementation: Option<String>,
    pub write: Option<(String, Span)>,
}
#[derive(Clone, Debug, Default)]
pub(crate) struct Raw {
    effect: Effect,
    calls: Vec<(Option<String>, String)>,
    assignments: std::collections::HashSet<String>,
    receivers: Vec<(Arc<Receiver>, Invocation)>,
    payloads: returns::Payloads,
}
#[derive(Clone, Debug, PartialEq, Eq)]
enum Invocation {
    Method(String),
    // Resolve aliases and user shadowing against the declaration index before
    // attributing an implicit display call to the corresponding argument.
    Display(usize),
    CopyReceiver(usize),
    Lookup(usize),
    ScalarResult(usize),
    PayloadLeaf(usize),
    Projection {
        node: usize,
        source: usize,
        role: returns::Role,
    },
    Reader(String),
}
impl PartialEq for Raw {
    fn eq(&self, other: &Self) -> bool {
        if self.effect != other.effect
            || self.payloads != other.payloads
            || self.calls != other.calls
            || self.assignments != other.assignments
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
                (Receiver::Choice(a), Receiver::Choice(b)) if a.len() == b.len() => {
                    pending.extend(a.iter().zip(b))
                }
                (Receiver::Collection(a, ta), Receiver::Collection(b, tb))
                    if a == b && ta == tb => {}
                (Receiver::Variant(a, x), Receiver::Variant(b, y)) if a == b && x == y => {}
                (Receiver::Function(a), Receiver::Function(b)) if a == b => {}
                (Receiver::Parameter(a), Receiver::Parameter(b)) if a == b => {}
                (Receiver::Declared(a), Receiver::Declared(b)) if a == b => {}
                (Receiver::Literal(a), Receiver::Literal(b))
                | (Receiver::SomeValue(a), Receiver::SomeValue(b))
                | (Receiver::Element(a), Receiver::Element(b)) => pending.push((a, b)),
                (Receiver::BuiltinResult(a, af), Receiver::BuiltinResult(b, bf))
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

impl Raw {
    fn direct_call(
        &mut self,
        name: String,
        args: &[CallArg],
        paths: &HashMap<ExprId, Arc<Receiver>>,
    ) {
        let id = self.calls.len();
        self.calls.push((None, name));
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

    pub(crate) fn collect(body: &Block) -> Self {
        let mut raw = Self::default();
        // Reassigned bindings cannot prove a stable receiver across branches or loops.
        let assigned = reassigned_bindings(body);
        let mut aliases = super::scopes::Scopes::with_frame([
            ("self".to_owned(), Some("self")),
            ("super".to_owned(), Some("super")),
        ]);
        let mut initializers = Vec::new();
        let receiver_types = receiver_paths(body, &assigned);
        for event in AstWalk::new(AstEvent::Block(body)) {
            match event {
                AstEvent::EnterScope => aliases.push(),
                AstEvent::ExitScope => aliases.pop(),
                AstEvent::Bind(name) => aliases.insert(name.to_owned(), None),
                AstEvent::Stmt(Stmt::Let(binding)) => {
                    let receiver = match &binding.init.kind {
                        ExprKind::Var { name } if !assigned.contains(&binding.span) => {
                            aliases.get(name).copied().flatten()
                        }
                        ExprKind::Lambda { .. } if !assigned.contains(&binding.span) => {
                            Some("closure")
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
                    raw.effect
                        .write
                        .get_or_insert_with(|| (s.field.clone(), s.span));
                }
                AstEvent::Stmt(Stmt::Assign(s)) => {
                    raw.assignments.insert(s.name.clone());
                }
                AstEvent::Stmt(
                    Stmt::IndexAssign(_) | Stmt::StaticFieldAssign(_) | Stmt::SuperInit(_),
                ) => raw.effect.unknown = true,
                AstEvent::Expr(expr) => match &expr.kind {
                    ExprKind::MethodCall { data } => {
                        if data.spawn.is_some()
                            || data.args.iter().any(|a| {
                                matches!(
                                    a.mode,
                                    CallArgMode::Reference {
                                        mut_span: Some(_),
                                        ..
                                    }
                                )
                            })
                        {
                            raw.effect.unknown = true;
                        }
                        if let ExprKind::Var { name } = &data.object.kind {
                            if let Some(receiver @ ("self" | "super")) =
                                aliases.get(name).copied().flatten()
                            {
                                raw.calls.push((
                                    Some(receiver.to_owned()),
                                    data.method.as_str().to_owned(),
                                ));
                            } else if let Some(path) = receiver_types.get(&data.object.id()) {
                                raw.receivers.push((
                                    path.clone(),
                                    Invocation::Method(data.method.as_str().to_owned()),
                                ));
                            } else {
                                raw.effect.unknown = true;
                            }
                        } else if let Some(path) = receiver_types.get(&data.object.id()) {
                            raw.receivers.push((
                                path.clone(),
                                Invocation::Method(data.method.as_str().to_owned()),
                            ));
                        } else {
                            raw.effect.unknown = true;
                        }
                    }
                    ExprKind::Call { data } => {
                        if data.spawn.is_some()
                            || data.args.iter().any(|a| {
                                matches!(
                                    a.mode,
                                    CallArgMode::Reference {
                                        mut_span: Some(_),
                                        ..
                                    }
                                )
                            })
                        {
                            raw.effect.unknown = true;
                        }
                        if aliases.get(&data.callee).copied().flatten() != Some("closure") {
                            raw.direct_call(data.callee.clone(), &data.args, &receiver_types);
                        }
                    }
                    ExprKind::StaticCall { data } => {
                        raw.effect.unknown |= data.spawn.is_some()
                            || data.args.iter().any(|a| {
                                matches!(
                                    a.mode,
                                    CallArgMode::Reference {
                                        mut_span: Some(_),
                                        ..
                                    }
                                )
                            });
                        raw.direct_call(
                            format!("{}::{}", data.class, data.method),
                            &data.args,
                            &receiver_types,
                        );
                    }
                    ExprKind::New { .. }
                    | ExprKind::Select { .. }
                    | ExprKind::TryPropagate { .. } => raw.effect.unknown = true,
                    _ => {}
                },
                _ => {}
            }
        }
        let bindings: std::collections::HashSet<_> = AstWalk::new(AstEvent::Block(body))
            .filter_map(|event| {
                if let AstEvent::Bind(name) = event {
                    Some(name)
                } else {
                    None
                }
            })
            .collect();
        raw.effect.unknown |= raw
            .calls
            .iter()
            .any(|(receiver, name)| receiver.is_none() && bindings.contains(name.as_str()));
        returns::collect(body, &assigned, &receiver_types, &mut raw);
        raw
    }
}

mod returns;

// Symbolic receiver paths survive body offloading; declaration lookup happens
// in the shared workspace summary, never by guessing from a method spelling.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Receiver {
    Unknown,
    Parameter(String),
    Function(String),
    Literal(Arc<Receiver>),
    SomeValue(Arc<Receiver>),
    Choice(Vec<Arc<Receiver>>),
    Collection(String, Vec<Type>),
    Variant(Type, String),
    Declared(Type),
    Field(Arc<Receiver>, String),
    Element(Arc<Receiver>),
    BuiltinResult(Arc<Receiver>, String),
    Payload(Arc<Receiver>, String, usize),
}
fn receiver_path(
    expr: &Expr,
    scopes: &super::scopes::Scopes<Option<Arc<Receiver>>>,
    values: &mut HashMap<ExprId, Option<Arc<Receiver>>>,
) -> Option<Arc<Receiver>> {
    if let Some(p) = values.get(&expr.id()) {
        return p.clone();
    }
    let result = (|| match &expr.kind {
        ExprKind::Var { name } => scopes
            .get(name)
            .cloned()
            .unwrap_or_else(|| Some(Arc::new(Receiver::Parameter(name.clone())))),
        ExprKind::Call { data } if data.spawn.is_none() && scopes.get(&data.callee).is_none() => {
            if data.callee == "Some" && data.args.len() == 1 {
                Some(Arc::new(Receiver::SomeValue(receiver_path(
                    &data.args[0].expr,
                    scopes,
                    values,
                )?)))
            } else {
                Some(Arc::new(Receiver::Function(data.callee.clone())))
            }
        }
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
            if data.spawn.is_none()
                && crate::stdlib_schema::array_storage_flow(
                    &data.method,
                    data.args.len(),
                    true,
                )
                .is_some() =>
        {
            Some(Arc::new(Receiver::Collection(
                data.class.clone(),
                data.type_args.clone(),
            )))
        }
        ExprKind::StaticCall { data } if data.spawn.is_none() => {
            let ty = if data.type_args.is_empty() {
                Type::Named(data.class.clone())
            } else {
                Type::Generic(data.class.clone(), data.type_args.clone())
            };
            Some(Arc::new(Receiver::Variant(ty, data.method.clone())))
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
            if matches!(
                data.method.as_str(),
                "len"
                    | "to_string"
                    | "contains"
                    | "content_equals"
                    | "is_empty"
                    | "get"
                    | "slice"
                    | "concat"
                    | "is_some"
                    | "is_none"
                    | "unwrap_or"
                    | "index_of"
                    | "split"
            ) =>
        {
            Some(Arc::new(Receiver::BuiltinResult(
                receiver_path(&data.object, scopes, values)?,
                data.method.as_str().to_owned(),
            )))
        }
        ExprKind::MethodCall { data } if matches!(data.method.as_str(), "unwrap" | "expect") => {
            Some(Arc::new(Receiver::Element(receiver_path(
                &data.object,
                scopes,
                values,
            )?)))
        }
        _ => None,
    })();
    values.insert(expr.id(), result.clone());
    result
}
fn receiver_paths(
    body: &Block,
    assigned: &std::collections::HashSet<Span>,
) -> HashMap<ExprId, Arc<Receiver>> {
    let mut scopes = super::scopes::Scopes::with_frame([]);
    let mut values = HashMap::new();
    let mut patterns = HashMap::new();
    let mut bindings = HashMap::new();
    for event in AstWalk::new(AstEvent::Block(body)) {
        match event {
            AstEvent::EnterScope => scopes.push(),
            AstEvent::ExitScope => scopes.pop(),
            AstEvent::Bind(name) => scopes.insert(name.to_owned(), bindings.remove(name)),
            AstEvent::Stmt(Stmt::For(s)) => {
                if let Some(p) = receiver_path(&s.iterable, &scopes, &mut values) {
                    bindings.insert(s.name.clone(), Arc::new(Receiver::Element(p)));
                }
            }
            AstEvent::ExitStmt(Stmt::Let(s)) => {
                let p = if assigned.contains(&s.span) {
                    None
                } else if let Some(ty) = &s.ty {
                    Some(Arc::new(Receiver::Declared(ty.clone())))
                } else {
                    values.get(&s.init.id()).cloned().flatten()
                };
                scopes.insert(s.name.clone(), p);
            }
            AstEvent::ExitExpr(e) => {
                receiver_path(e, &scopes, &mut values);
            }
            AstEvent::Expr(e) => {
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
fn builtin_reader(ty: &Type, method: &str) -> bool {
    use crate::semantic::builtin_types::{self, BuiltinTypeId as B};
    if *ty == Type::String && matches!(method, "len" | "split" | "contains") {
        return true;
    }
    if method == "to_string" && scalar(ty) {
        return true;
    }
    builtin_types::resolve(ty).is_some_and(|r| match r.id {
        B::Array | B::FrozenArray => matches!(
            method,
            "len"
                | "is_empty"
                | "index_of"
                | "contains"
                | "content_equals"
                | "to_string"
                | "slice"
                | "concat"
        ),
        B::Map | B::FrozenMap => matches!(method, "len" | "contains" | "get" | "to_string"),
        B::Option => matches!(
            method,
            "is_some" | "is_none" | "unwrap" | "expect" | "unwrap_or"
        ),
        B::Result => matches!(
            method,
            "is_ok" | "is_err" | "unwrap" | "unwrap_err" | "expect"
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
}

impl<'a> TypeIndex<'a> {
    fn head(&self, ty: &View<'a>, decls: &Declarations<'_>) -> Head {
        use super::builtin_types::BuiltinTypeId as B;
        let file = ty.file();
        match &**ty {
            Type::Array(_) => Head::Builtin(B::Array),
            Type::FixedArray(_, n) => Head::Fixed(*n),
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
            Type::Fn(..) | Type::Reference(..) | Type::Closure(..) => {
                Head::Scoped(file, self.scope, (**ty).clone())
            }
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
    params: HashMap<&'a str, (usize, &'a Type)>,
    cache: HashMap<usize, (Option<View<'a>>, Option<usize>)>,
    payloads: returns::Payloads,
    file: crate::diagnostics::FileId,
    decls: &'a Declarations<'a>,
}
impl<'a> ReceiverResolver<'a, '_> {
    fn builtin_reader(&self, ty: &View<'_>, method: &str) -> bool {
        let declared = match &**ty {
            Type::Named(n) | Type::Generic(n, _) => {
                self.decls
                    .class_names
                    .lookup(ty.file(), n)
                    .is_some_and(|id| self.decls.classes[id].abi_storage.is_none())
                    || self.decls.enum_names.lookup(ty.file(), n).is_some()
            }
            _ => false,
        };
        !declared && builtin_reader(ty, method)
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
            Receiver::Element(p) | Receiver::Field(p, _) | Receiver::Payload(p, _, _) => {
                self.root(p)
            }
            Receiver::BuiltinResult(p, method) if method == "get" => self.root(p),
            _ => None,
        };
        self.cache.insert(key, (result.clone(), root));
        result
    }

    fn root(&self, receiver: &Arc<Receiver>) -> Option<usize> {
        self.cache.get(&(Arc::as_ptr(receiver) as usize))?.1
    }

    fn resolve_path(&mut self, receiver: &'a Receiver) -> Option<View<'a>> {
        use super::builtin_types::{self, BuiltinTypeId as B};
        static VOID: Type = Type::Void;
        static INTEGER: Type = Type::I64;
        static STRING: Type = Type::String;
        static BOOL: Type = Type::Bool;
        match receiver {
            Receiver::Unknown => None,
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
                    vec![self.resolve(inner)?],
                    self.file,
                ))
            }
            Receiver::Function(name) => {
                if self.params.contains_key(name.as_str()) {
                    return None;
                }
                if let Some(id) = self.decls.function_names.lookup(self.file, name) {
                    let f = self.decls.functions[id];
                    return f
                        .type_params
                        .is_empty()
                        .then_some(View::Source(&f.return_type, f.span.file_id));
                }
                let ty = FreeBuiltin::from_name(name)?.result();
                scalar(&ty).then(|| View::built(ty, Vec::new(), self.file))
            }
            Receiver::Choice(arms) => {
                // Only merge agreeing result types. A branch is never a
                // witness for which parameter owns the selected storage.
                let (first, rest) = arms.split_first()?;
                let ty = self.resolve(first)?;

                for arm in rest {
                    let other = self.resolve(arm)?;
                    if !std::ptr::eq(&*ty, &*other)
                        && self.types.id(&ty, self.decls) != self.types.id(&other, self.decls)
                    {
                        return None;
                    }
                }
                Some(ty)
            }
            Receiver::Literal(witness) => {
                let element = self
                    .resolve(witness)
                    .unwrap_or(View::Source(&VOID, self.file));
                Some(View::generic("Array", vec![element], self.file))
            }
            Receiver::Variant(ty, variant) => {
                let (Type::Named(n) | Type::Generic(n, _)) = ty else {
                    return None;
                };
                let id = self.decls.enum_names.lookup(self.file, n)?;
                self.decls.variants.get(&(id, variant.as_str()))?;
                Some(View::Source(ty, self.file))
            }
            Receiver::Collection(owner, args) => {
                let kind = self.decls.collection(self.file, owner)?;
                Some(View::generic(
                    kind,
                    args.iter().map(|t| View::Source(t, self.file)).collect(),
                    self.file,
                ))
            }
            Receiver::Parameter(n) => self
                .params
                .get(n.as_str())
                .map(|(_, ty)| View::Source(ty, self.file)),
            Receiver::Declared(ty) => Some(View::Source(ty, self.file)),
            Receiver::BuiltinResult(p, method) => {
                let ty = self.resolve(p)?;
                if !self.builtin_reader(&ty, method) {
                    return None;
                }
                match method.as_str() {
                    "slice" | "concat" => Some(ty),
                    "get" => Some(View::generic("Option", vec![ty.child(1)?], self.file)),
                    "index_of" => Some(View::generic(
                        "Option",
                        vec![View::Source(&INTEGER, self.file)],
                        self.file,
                    )),
                    "split" => Some(View::generic(
                        "Array",
                        vec![View::Source(&STRING, self.file)],
                        self.file,
                    )),
                    "unwrap_or" => ty.child(0),
                    "len" => Some(View::Source(&INTEGER, self.file)),
                    "to_string" => Some(View::Source(&STRING, self.file)),
                    "is_some" | "is_none" | "contains" | "content_equals" | "is_empty" => {
                        Some(View::Source(&BOOL, self.file))
                    }
                    _ => None,
                }
            }
            Receiver::Element(p) => {
                let ty = self.resolve(p)?;
                match builtin_types::resolve(&ty).map(|r| r.id) {
                    Some(B::Array | B::FrozenArray | B::Option | B::Result) => ty.child(0),
                    Some(B::Map | B::FrozenMap) => ty.child(1),
                    _ if matches!(*ty, Type::FixedArray(..)) => ty.child(0),
                    _ => None,
                }
            }
            Receiver::Field(p, field) => {
                let ty = self.resolve(p)?;
                let (Type::Named(name) | Type::Generic(name, _)) = &*ty else {
                    return None;
                };
                let mut class_id = self.decls.class_names.lookup(ty.file(), name)?;
                for _ in 0..self.decls.classes.len() {
                    let class = self.decls.classes[class_id];
                    if let Some(field) = self.decls.fields.get(&(class_id, field.as_str())) {
                        return self.types.project(
                            &ty,
                            &field.ty,
                            &self.decls.class_parameters[class_id],
                            class.span.file_id,
                            self.decls,
                        );
                    }
                    let base = class.base_class.as_ref()?;
                    class_id = self
                        .decls
                        .class_names
                        .lookup(class.span.file_id, &base.spelling())?;
                    // TypePath carries no generic arguments. Do not substitute
                    // an unrelated derived class's parameters for a base.
                    if !self.decls.class_parameters[class_id].is_empty() {
                        return None;
                    }
                }
                None
            }
            Receiver::Payload(p, variant, index) => {
                let ty = self.resolve(p)?;
                let (Type::Named(name) | Type::Generic(name, _)) = &*ty else {
                    return None;
                };
                if self.decls.enum_names.lookup(ty.file(), name).is_none()
                    && matches!(name.as_str(), "Option" | "Result")
                {
                    return ty.child(usize::from(variant == "Err"));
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

/// Identify unstable lexical slots before resolving receiver aliases. This
/// prevents loop order from turning a possibly reassigned receiver into proof,
/// without letting an assignment to a shadowing binding invalidate its parent.
fn reassigned_bindings(body: &Block) -> std::collections::HashSet<Span> {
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
            AstEvent::Stmt(Stmt::Assign(s)) => {
                if let Some(Some(span)) = bindings.get(&s.name) {
                    assigned.insert(*span);
                }
            }
            _ => {}
        }
    }
    assigned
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
    variants: HashMap<(usize, &'a str), &'a Vec<Type>>,
    class_names: DeclNames<'a>,
    interface_names: DeclNames<'a>,
    function_names: DeclNames<'a>,
}
impl Declarations<'_> {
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
    span: &Span,
    params: &[Param],
    result_type: &Type,
) -> Effect {
    let mut effect = std::mem::take(&mut raw.effect);
    effect.unknown |= exposes_storage(
        result_type,
        span.file_id,
        &decls.class_names,
        &decls.interface_names,
    );
    effect.unknown |= decls
        .functions
        .get(caller)
        .is_some_and(|f| f.rust_bridge.is_some());
    effect.unknown |= params.iter().any(|p| {
        p.sending
            || matches!(p.mode, ParamMode::Reference { mutable: true, .. })
                && raw.assignments.contains(&p.name)
    });

    effect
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
    let interface_outputs = add_interfaces(
        &decls.interfaces,
        &decls.classes,
        &decls.interface_names,
        &mut hierarchy,
        &mut methods,
        &mut entries,
    );
    let mut facts = vec![Effect::default(); entries.len()];
    let mut returns = returns::Proofs::new(entries.len());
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
    let mut types = TypeIndex::default();
    for (caller, ((span, class, _, params, result_type), raw)) in
        entries.iter().zip(&mut raws).enumerate()
    {
        let mut effect = declaration_effect(raw, &decls, caller, span, params, result_type);
        types.scope = caller;
        let mut resolver = ReceiverResolver {
            params: params
                .iter()
                .enumerate()
                .map(|(i, p)| (p.name.as_str(), (i, &p.ty)))
                .collect(),
            cache: HashMap::new(),
            types: &mut types,
            payloads: std::mem::take(&mut raw.payloads),
            file: span.file_id,
            decls: &decls,
        };
        let mut output_calls = vec![false; raw.calls.len()];
        for (id, (receiver, name)) in raw.calls.drain(..).enumerate() {
            if let Some(receiver) = receiver {
                let owner = class.map(|id| id.to_string());
                let owner = owner.as_deref().and_then(|owner| {
                    if receiver == "super" {
                        hierarchy.base_of(owner)
                    } else {
                        Some(owner)
                    }
                });
                let owner = owner.map(str::to_owned);
                if let Some(owner) = owner {
                    let family = family_node(
                        (&owner, &name, receiver == "super"),
                        &mut hierarchy,
                        &methods,
                        &mut families,
                        &mut facts,
                        &mut reverse,
                    );
                    reverse[family].push(caller);
                } else {
                    effect.unknown = true;
                }
            } else if resolver.params.contains_key(name.as_str()) {
                effect.unknown = true;
            } else if let Some(callee) = decls.function_names.lookup(span.file_id, &name) {
                reverse[callee].push(caller);
            } else if output_call(&decls.function_names, span.file_id, &name) {
                output_calls[id] = true;
            } else if matches!(name.as_str(), "format" | "Some") {
                // Formatting and wrapping an Option do not mutate arguments.
            } else if let Some((owner, method)) = name.rsplit_once("::") {
                if let Some(class) = decls.class_names.lookup(span.file_id, owner) {
                    let family = family_node(
                        (&class.to_string(), method, true),
                        &mut hierarchy,
                        &methods,
                        &mut families,
                        &mut facts,
                        &mut reverse,
                    );
                    reverse[family].push(caller);
                } else {
                    effect.unknown = true;
                }
            } else {
                effect.unknown = true;
            }
        }
        let carries_storage =
            !scalar(result_type) && !matches!(result_type, Type::Void | Type::Never);
        for (receiver, invocation) in &raw.receivers {
            let method = match invocation {
                Invocation::Method(name) => name.as_str(),
                Invocation::Lookup(_)
                | Invocation::CopyReceiver(_)
                | Invocation::ScalarResult(_)
                | Invocation::Projection { .. }
                | Invocation::PayloadLeaf(_)
                | Invocation::Reader(_) => {
                    if carries_storage {
                        returns::check_path(&mut resolver, receiver, invocation);
                    }
                    continue;
                }
                Invocation::Display(id) if output_calls[*id] => "to_string",
                Invocation::Display(_) => continue,
            };
            let ty = resolver.resolve(receiver);
            if ty
                .as_ref()
                .is_some_and(|ty| resolver.builtin_reader(ty, method))
            {
                continue;
            }
            if let Some(owner) = ty
                .as_ref()
                .and_then(|ty| resolver.owner(ty, &decls.interface_names))
            {
                let family = family_node(
                    (&owner, method, false),
                    &mut hierarchy,
                    &methods,
                    &mut families,
                    &mut facts,
                    &mut reverse,
                );
                reverse[family].push(caller);
            } else {
                effect.unknown = true;
            }
        }
        if carries_storage {
            returns.add(caller, &mut resolver, &mut effect);
        } else {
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
    solve_graph(
        entries.iter().map(|e| e.0),
        facts,
        &reverse,
        open,
        hierarchy.discovery,
        returns,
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

fn exposes_storage(
    result_type: &Type,
    file: crate::diagnostics::FileId,
    class_names: &DeclNames<'_>,
    interface_names: &DeclNames<'_>,
) -> bool {
    let mut unknown = false;
    let mut result_types = vec![result_type];
    while let Some(ty) = result_types.pop() {
        match ty {
            Type::Generic(name, args) => {
                unknown |= matches!(name.rsplit("::").next(), Some("Array" | "Map"));
                result_types.extend(args);
            }
            Type::Named(name) => {
                unknown |= class_names.lookup(file, name).is_some()
                    || interface_names.lookup(file, name).is_some()
            }
            Type::Array(_) | Type::FixedArray(_, _) | Type::Fn(_, _) | Type::Closure(_, _) => {
                unknown = true
            }
            _ => {}
        }
    }
    unknown
}

fn solve_graph(
    spans: impl Iterator<Item = Span>,
    mut facts: Vec<Effect>,
    reverse: &[Vec<usize>],
    open: Vec<(Span, usize)>,
    discovery: usize,
    returns: returns::Proofs,
) -> (HashMap<Span, Effect>, Measurements) {
    let mut queue: VecDeque<_> = facts
        .iter()
        .enumerate()
        .filter_map(|(id, e)| (e.unknown || e.write.is_some()).then_some(id))
        .collect();
    let mut measurements = Measurements {
        discovery,
        nodes: facts.len(),
        edges: reverse.iter().map(Vec::len).sum(),
        propagation: 0,
    };
    while let Some(callee) = queue.pop_front() {
        for &caller in &reverse[callee] {
            measurements.propagation += 1;
            let unknown = facts[callee].unknown && !facts[caller].unknown;
            let write = facts[caller].write.is_none() && facts[callee].write.is_some();
            if unknown || write {
                if facts[caller].implementation.is_none() {
                    facts[caller].implementation = facts[callee].implementation.clone();
                }
                facts[caller].unknown |= unknown;
                if write {
                    facts[caller].write = facts[callee].write.clone();
                }
                queue.push_back(caller);
            }
        }
    }
    returns.solve(&mut facts);
    // Inherited declarations and injected defaults can share a source span.
    // Their dispatch contexts must be joined, never overwritten by a later one.
    let mut result: HashMap<Span, Effect> = HashMap::new();
    for (span, effect) in spans
        .zip(facts.iter())
        .chain(open.iter().map(|(span, family)| (*span, &facts[*family])))
    {
        let joined = result.entry(span).or_insert_with(|| Effect {
            fresh_container: effect.fresh_container,
            payload_parameters: effect.payload_parameters.clone(),
            result_roots: effect.result_roots.clone(),
            ..Effect::default()
        });
        joined.fresh_container &= effect.fresh_container;
        if joined.result_roots != effect.result_roots {
            joined.result_roots = None;
        }
        if joined.payload_parameters != effect.payload_parameters {
            joined.payload_parameters = None;
        }
        if !joined.unknown && joined.write.is_none() && (effect.unknown || effect.write.is_some()) {
            joined.implementation = effect.implementation.clone();
        }
        joined.unknown |= effect.unknown;
        if joined.write.is_none() {
            joined.write = effect.write.clone();
        }
    }
    (result, measurements)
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
    static MEMBER_REQUESTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static MEMBER_MISSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CHILD_SLOTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PARAMETER_BINDINGS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TYPE_NODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static RECEIVER_RESOLUTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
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
