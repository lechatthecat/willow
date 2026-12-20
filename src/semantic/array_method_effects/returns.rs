//! Storage equations are collected before offloading. A site has one slot
//! per role, shared by all of its writes and reads. Substitution happens
//! before selection, so first([row]) and [row][0] select the same origin.
use super::*;
use crate::semantic::intrinsics::StorageFlow;
use crate::stdlib_schema::array_storage_flow;
use std::collections::HashSet;

type Id = usize;
const UNKNOWN: Id = 0;
const PLAIN: Id = 1;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum Role {
    Element,
    Key,
    Value,
    Payload(String, usize),
    Field(String),
}
fn some() -> Role {
    Role::Payload("Some".into(), 0)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Node {
    Unknown,
    Plain,
    Parameter(usize),
    Join(Vec<Id>),
    Site(Vec<(Role, Id)>),
    Select(Id, Role),
    Call(usize, Vec<Id>),
}

impl Node {
    fn map(&self, mut child: impl FnMut(Id) -> Id) -> Self {
        match self {
            Self::Join(v) => Self::Join(v.iter().copied().map(child).collect()),
            Self::Site(slots) => {
                Self::Site(slots.iter().map(|(k, v)| (k.clone(), child(*v))).collect())
            }
            Self::Select(id, k) => Self::Select(child(*id), k.clone()),
            Self::Call(id, args) => Self::Call(*id, args.iter().copied().map(child).collect()),
            other => other.clone(),
        }
    }
    fn each(&self, mut visit: impl FnMut(Id)) {
        match self {
            Self::Join(v) | Self::Call(_, v) => v.iter().copied().for_each(visit),
            Self::Site(slots) => slots.iter().for_each(|(_, v)| visit(*v)),
            Self::Select(i, _) => visit(*i),
            _ => {}
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Pending {
    Call(String, Id, Vec<Id>),
    Allocation(String, Id, bool),
    Object(String, Id, Vec<Id>),
    Variant(String, String, Id, Vec<Id>),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Payloads {
    nodes: Vec<Node>,
    pending: Vec<Pending>,
    exits: Vec<Id>,
    observers: Vec<usize>,
    escaped: Vec<Id>,
    producers: HashSet<Id>,
    updates: HashMap<Id, Vec<(Role, Id)>>,
    opaque: bool,
}

impl Payloads {
    fn add(&mut self, node: Node) -> Id {
        let id = self.nodes.len();
        self.nodes.push(node);
        id
    }
    fn join(&mut self, values: Vec<Id>) -> Id {
        if let [value] = values.as_slice() {
            *value
        } else {
            self.add(Node::Join(values))
        }
    }
    fn site(&mut self, role: Role, values: Vec<Id>) -> Id {
        let slot = self.add(Node::Join(values));
        self.add(Node::Site(vec![(role, slot)]))
    }
    fn store(&mut self, target: Id, role: Role, value: Id) {
        if let Node::Site(slots) = &self.nodes[target]
            && let Some((_, slot)) = slots.iter().find(|(r, _)| *r == role)
        {
            let slot = *slot;
            if let Node::Join(values) = &mut self.nodes[slot] {
                values.push(value);
                #[cfg(test)]
                STORES.set(STORES.get() + 1);
                return;
            }
        }
        if self.producers.contains(&target) {
            self.updates.entry(target).or_default().push((role, value));
            return;
        }
        // Stores through an unstable destination could also reach an
        // allocation via another alias. Retain the value as a possible
        // payload of the result, even if that path isn't returned directly.
        self.escaped.push(value);
    }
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
        Invocation::Reader(method) => {
            if !ty
                .as_ref()
                .is_some_and(|ty| resolver.builtin_reader(ty, method))
            {
                resolver.payloads.opaque = true;
            }
        }
        Invocation::Lookup(node) => {
            if !ty.is_some_and(|t| resolver.builtin_reader(&t, "get")) {
                resolver.payloads.nodes[*node] = Node::Unknown;
                resolver.payloads.opaque = true;
            }
        }
        Invocation::ScalarResult(node) => {
            if *node > PLAIN && ty.is_some_and(|t| immutable(resolver, &t)) {
                resolver.payloads.nodes[*node] = Node::Plain;
            }
        }
        Invocation::CopyReceiver(node) => {
            if !ty.is_some_and(|t| {
                builtin_types::is(&t, B::Array) && resolver.builtin_reader(&t, "slice")
            }) {
                resolver.payloads.nodes[*node] = Node::Unknown;
            }
        }
        Invocation::PayloadLeaf(node) => {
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
                resolver.payloads.nodes[*node] = Node::Site(vec![(some(), PLAIN)]);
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
                Role::Element
                    if matches!(kind, Some(B::Array | B::FrozenArray))
                        && resolver.builtin_reader(&t, "len")
                        || matches!(*t, Type::FixedArray(..)) =>
                {
                    t.child(0)
                }
                Role::Value if resolver.builtin_reader(&t, "get") => t.child(1),
                Role::Payload(v, 0)
                    if v == "Some"
                        && kind == Some(B::Option)
                        && resolver.builtin_reader(&t, "unwrap") =>
                {
                    t.child(0)
                }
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

#[derive(Default)]
struct Origins {
    values: HashMap<ExprId, Id>,
    selections: HashMap<(Id, Role), Id>,
}

impl Origins {
    fn value(&self, e: &Expr) -> Id {
        self.values.get(&e.id()).copied().unwrap_or(UNKNOWN)
    }
    fn select(&mut self, raw: &mut Raw, base: Id, path: Option<&Arc<Receiver>>, role: Role) -> Id {
        let Some(path) = path else { return UNKNOWN };
        if base == UNKNOWN {
            return UNKNOWN;
        }
        *self
            .selections
            .entry((base, role.clone()))
            .or_insert_with(|| {
                let node = raw.payloads.add(Node::Unknown);
                raw.receivers.push((
                    path.clone(),
                    Invocation::Projection {
                        node,
                        source: base,
                        role,
                    },
                ));
                #[cfg(test)]
                SELECTIONS.set(SELECTIONS.get() + 1);
                node
            })
    }
}

pub(super) fn collect(
    body: &Block,
    assigned: &HashSet<Span>,
    paths: &HashMap<ExprId, Arc<Receiver>>,
    raw: &mut Raw,
) {
    let mut flow = Origins::default();
    let mut scopes = super::super::scopes::Scopes::with_frame([]);
    let mut patterns = HashMap::new();
    let mut bindings = HashMap::new();
    let mut walk = AstWalk::new(AstEvent::Block(body));
    raw.payloads.nodes.extend([Node::Unknown, Node::Plain]);
    while let Some(event) = walk.next() {
        #[cfg(test)]
        FRESH_RETURN_EVENTS.set(FRESH_RETURN_EVENTS.get() + 1);
        match event {
            AstEvent::Lambda(_) => walk.skip_children(),
            AstEvent::EnterScope => scopes.push(),
            AstEvent::ExitScope => scopes.pop(),
            AstEvent::Bind(name) => {
                scopes.insert(name.to_owned(), bindings.remove(name).unwrap_or(UNKNOWN))
            }
            AstEvent::ExitStmt(Stmt::Let(b)) => {
                let mut value = flow.value(&b.init);
                if assigned.contains(&b.span) {
                    value = raw.payloads.add(Node::Join(vec![value]));
                }
                scopes.insert(b.name.clone(), value);
            }
            AstEvent::ExitStmt(Stmt::Assign(a)) => {
                if let Some(&id) = scopes.get(&a.name)
                    && let Node::Join(v) = &mut raw.payloads.nodes[id]
                {
                    v.push(flow.value(&a.value));
                } else {
                    raw.payloads.opaque = true;
                }
            }
            AstEvent::ExitStmt(Stmt::IndexAssign(a)) => {
                raw.payloads
                    .store(flow.value(&a.array), Role::Element, flow.value(&a.value))
            }
            AstEvent::ExitStmt(Stmt::FieldAssign(a)) => raw.payloads.store(
                flow.value(&a.object),
                Role::Field(a.field.clone()),
                flow.value(&a.value),
            ),
            AstEvent::ExitStmt(Stmt::StaticFieldAssign(_)) => raw.payloads.opaque = true,
            AstEvent::ExitStmt(Stmt::Return(ret)) => {
                raw.payloads
                    .exits
                    .push(ret.value.as_ref().map_or(UNKNOWN, |v| flow.value(v)));
            }
            AstEvent::ExitStmt(stmt @ Stmt::Expr(s))
                if body
                    .stmts
                    .last()
                    .is_some_and(|last| std::ptr::eq(last, stmt)) =>
            {
                raw.payloads.exits.push(flow.value(&s.expr))
            }
            AstEvent::Expr(e) if let ExprKind::Match { data } = &e.kind => {
                for arm in &data.arms {
                    patterns.insert(arm.pattern.id(), &data.scrutinee);
                }
            }
            AstEvent::Pattern(p) => {
                if let Some(base) = patterns.remove(&p.id()) {
                    let source = flow.value(base);
                    match p {
                        Pattern::Binding { name, .. } => {
                            bindings.insert(name.clone(), source);
                        }
                        Pattern::ClassDowncast {
                            class_name,
                            binding,
                            ..
                        } if binding != "_" => {
                            let id = flow.select(
                                raw,
                                source,
                                paths.get(&base.id()),
                                Role::Payload(class_name.clone(), 0),
                            );
                            bindings.insert(binding.clone(), id);
                        }
                        Pattern::EnumVariantTuple {
                            variant, fields, ..
                        } => {
                            for (i, field) in fields.iter().enumerate() {
                                if let Pattern::Binding { name, .. } = field {
                                    let id = flow.select(
                                        raw,
                                        source,
                                        paths.get(&base.id()),
                                        Role::Payload(variant.clone(), i),
                                    );
                                    bindings.insert(name.clone(), id);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            AstEvent::ExitExpr(e) => {
                let args = match &e.kind {
                    ExprKind::Call { data } => Some(&data.args),
                    ExprKind::StaticCall { data } => Some(&data.args),
                    ExprKind::MethodCall { data } => Some(&data.args),
                    ExprKind::New { data } => Some(&data.args),
                    _ => None,
                };
                if args.is_some_and(|a| {
                    a.iter().any(|a| {
                        matches!(
                            a.mode,
                            CallArgMode::Reference {
                                mut_span: Some(_),
                                ..
                            }
                        )
                    })
                }) {
                    raw.payloads.opaque = true;
                }
                let value = expression(&mut flow, raw, paths, &scopes, e);
                flow.values.insert(e.id(), value);
            }
            _ => {}
        }
    }
    raw.effect.fresh_container = !raw.payloads.exits.is_empty()
        && raw
            .payloads
            .exits
            .iter()
            .all(|&i| matches!(raw.payloads.nodes[i], Node::Site(_)));
}

fn expression(
    flow: &mut Origins,
    raw: &mut Raw,
    paths: &HashMap<ExprId, Arc<Receiver>>,
    scopes: &super::super::scopes::Scopes<Id>,
    e: &Expr,
) -> Id {
    match &e.kind {
        ExprKind::Var { name } if let Some(&id) = scopes.get(name) => id,
        ExprKind::Integer { .. }
        | ExprKind::Bool { .. }
        | ExprKind::String { .. }
        | ExprKind::Float { .. }
        | ExprKind::Char { .. }
        | ExprKind::Unary { .. }
        | ExprKind::Binary { .. } => PLAIN,
        ExprKind::ArrayLiteral { elements } => raw.payloads.site(
            Role::Element,
            elements.iter().map(|e| flow.value(e)).collect(),
        ),
        ExprKind::Ternary { data } => raw.payloads.join(vec![
            flow.value(&data.then_expr),
            flow.value(&data.else_expr),
        ]),
        ExprKind::Match { data } => raw.payloads.join(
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
        ExprKind::Index { array, .. } => flow.select(
            raw,
            flow.value(array),
            paths.get(&array.id()),
            Role::Element,
        ),
        ExprKind::FieldAccess { object, field, .. } => {
            let id = flow.select(
                raw,
                flow.value(object),
                paths.get(&object.id()),
                Role::Field(field.clone()),
            );
            if let Some(path) = paths.get(&e.id()) {
                raw.receivers
                    .push((path.clone(), Invocation::ScalarResult(id)));
            }
            id
        }
        ExprKind::New { data } => {
            let id = raw.payloads.add(Node::Unknown);
            raw.payloads.producers.insert(id);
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
            if let Node::Site(slots) = &mut raw.payloads.nodes[id] {
                slots.extend([(Role::Key, key), (Role::Value, value)]);
            }
            raw.payloads.pending.push(Pending::Allocation(
                data.class.clone(),
                id,
                data.method != "new",
            ));
            id
        }
        ExprKind::StaticCall { data } if data.spawn.is_none() => {
            let id = raw.payloads.add(Node::Unknown);
            raw.payloads.pending.push(Pending::Variant(
                data.class.clone(),
                data.method.clone(),
                id,
                data.args.iter().map(|a| flow.value(&a.expr)).collect(),
            ));
            id
        }
        ExprKind::Call { data } if data.spawn.is_none() && scopes.get(&data.callee).is_none() => {
            let id = raw.payloads.add(Node::Unknown);
            raw.payloads.producers.insert(id);
            raw.payloads.pending.push(Pending::Call(
                data.callee.clone(),
                id,
                data.args.iter().map(|a| flow.value(&a.expr)).collect(),
            ));
            id
        }
        ExprKind::MethodCall { data } if data.spawn.is_none() => {
            method_value(flow, raw, paths, e, data)
        }
        ExprKind::StaticCall { .. } | ExprKind::MethodCall { .. } | ExprKind::Call { .. } => {
            raw.payloads.opaque = true;
            UNKNOWN
        }
        _ => leaf(raw, paths, e),
    }
}

fn method_value(
    flow: &mut Origins,
    raw: &mut Raw,
    paths: &HashMap<ExprId, Arc<Receiver>>,
    e: &Expr,
    data: &MethodCallExpr,
) -> Id {
    let base = flow.value(&data.object);
    let path = paths.get(&data.object.id());
    let method = data.method.as_str();
    let arity = data.args.len();
    match (method, arity) {
        ("push" | "fill", 1) | ("insert", 2) => {
            let map = matches!(&raw.payloads.nodes[base], Node::Unknown)
                || matches!(&raw.payloads.nodes[base],Node::Site(slots) if slots.iter().any(|(k,_)| *k==Role::Value));
            let last = flow.value(&data.args[arity - 1].expr);
            if map && method == "insert" {
                raw.payloads
                    .store(base, Role::Key, flow.value(&data.args[0].expr));
                raw.payloads.store(base, Role::Value, last);
            }
            raw.payloads.store(base, Role::Element, last);
            UNKNOWN
        }
        ("get", 1) => {
            let v = flow.select(raw, base, path, Role::Value);
            let id = raw.payloads.site(some(), vec![v]);
            if let Some(path) = path {
                raw.receivers.push((path.clone(), Invocation::Lookup(id)));
            } else {
                raw.payloads.nodes[id] = Node::Unknown;
            }
            id
        }
        ("unwrap", 0) | ("expect" | "unwrap_or", 1) => {
            let v = flow.select(raw, base, path, some());
            if method == "unwrap_or" {
                raw.payloads.join(vec![v, flow.value(&data.args[0].expr)])
            } else {
                v
            }
        }
        ("slice", 2) | ("concat", 1) => {
            let mut values = vec![flow.select(raw, base, path, Role::Element)];
            if method == "concat" {
                let other = &data.args[0].expr;
                values.push(flow.select(
                    raw,
                    flow.value(other),
                    paths.get(&other.id()),
                    Role::Element,
                ));
            }
            let id = raw.payloads.site(Role::Element, values);
            if let Some(path) = path {
                raw.receivers
                    .push((path.clone(), Invocation::CopyReceiver(id)));
            } else {
                raw.payloads.nodes[id] = Node::Unknown;
            }
            id
        }
        _ => {
            if let Some(p) = path {
                raw.receivers
                    .push((p.clone(), Invocation::Reader(method.to_owned())))
            } else {
                raw.payloads.opaque = true;
            }
            leaf(raw, paths, e)
        }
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

// Solve only grounded dependencies. A recursive call component with no
// finite result stays unknown. Sharing normalized terms avoids expanding
// repeated calls down diamonds and keeps selectors until binding time.
pub(super) struct Proofs {
    bodies: Vec<Payloads>,
    users: Vec<Vec<Id>>,
    missing: Vec<usize>,
}
impl Proofs {
    pub(super) fn new(n: usize) -> Self {
        Self {
            bodies: vec![Payloads::default(); n],
            users: vec![vec![]; n],
            missing: vec![0; n],
        }
    }
    pub(super) fn add(
        &mut self,
        caller: usize,
        resolver: &mut ReceiverResolver<'_, '_>,
        effect: &mut Effect,
    ) {
        effect.fresh_container = false;
        let mut graph = std::mem::take(&mut resolver.payloads);
        if graph.exits.is_empty() {
            return;
        }
        let file = resolver.file;
        let decls = resolver.decls;
        for dep in std::mem::take(&mut graph.pending) {
            match dep {
                Pending::Allocation(owner, id, array_only) => {
                    let kind = decls.collection(file, &owner);
                    if kind != Some("Array") && (array_only || kind != Some("Map")) {
                        graph.nodes[id] = Node::Unknown;
                        graph.opaque = true;
                    } else if let Node::Site(slots) = &mut graph.nodes[id] {
                        slots.retain(|(r, _)| (*r == Role::Element) == (kind == Some("Array")));
                    }
                }
                Pending::Variant(owner, name, id, args) => {
                    if let Some(e) = decls.enum_names.lookup(file, &owner)
                        && decls
                            .variants
                            .get(&(e, name.as_str()))
                            .is_some_and(|fields| fields.len() == args.len())
                    {
                        graph.nodes[id] = Node::Site(
                            args.into_iter()
                                .enumerate()
                                .map(|(i, v)| (Role::Payload(name.clone(), i), v))
                                .collect(),
                        );
                    } else {
                        graph.opaque = true;
                    }
                }
                Pending::Object(owner, id, args) => {
                    if let Some(c) = decls.class_names.lookup(file, &owner) {
                        let class = decls.classes[c];
                        if class.constructors.is_empty() && class.base_class.is_none() {
                            let mut slots = Vec::new();
                            for (field, arg) in
                                class.fields.iter().filter(|f| !f.is_static()).zip(args)
                            {
                                slots.push((Role::Field(field.name.clone()), arg));
                            }
                            graph.nodes[id] = Node::Site(slots);
                        } else if class.fields.iter().all(|f| scalar(&f.ty))
                            && class.base_class.is_none()
                            && args
                                .iter()
                                .all(|&id| matches!(graph.nodes[id], Node::Plain))
                        {
                            graph.nodes[id] = Node::Site(Vec::new());
                        } else {
                            graph.opaque = true;
                        }
                    }
                }
                Pending::Call(name, id, args) => {
                    if resolver.params.contains_key(name.as_str()) {
                        graph.opaque = true;
                        continue;
                    }
                    if let Some(callee) = decls.function_names.lookup(file, &name) {
                        if scalar(&decls.functions[callee].return_type)
                            || decls.functions[callee].return_type == Type::Void
                        {
                            graph.nodes[id] = Node::Plain;
                            graph.observers.push(callee);
                        } else {
                            #[cfg(test)]
                            ACTUALS.set(ACTUALS.get() + args.len());
                            graph.nodes[id] = Node::Call(callee, args);
                            self.users[callee].push(caller);
                            self.missing[caller] += 1;
                        }
                    } else if name == "Some" && args.len() == 1 {
                        graph.nodes[id] = Node::Site(vec![(some(), args[0])]);
                    } else if output_call(&decls.function_names, file, &name)
                        || FreeBuiltin::from_name(&name) == Some(FreeBuiltin::Format)
                    {
                        graph.nodes[id] = Node::Plain;
                    } else {
                        graph.opaque = true;
                    }
                }
            }
        }
        self.bodies[caller] = graph;
    }

    pub(super) fn solve(self, facts: &mut [Effect]) {
        let mut missing = self.missing;
        let mut ready: Vec<_> = missing
            .iter()
            .enumerate()
            .filter_map(|(i, &n)| (n == 0).then_some(i))
            .collect();
        let mut arena = Arena::default();
        arena.intern(Node::Unknown);
        arena.intern(Node::Plain);
        let mut results = vec![UNKNOWN; missing.len()];
        while let Some(i) = ready.pop() {
            let graph = &self.bodies[i];
            if !graph.exits.is_empty() {
                let opaque = graph.opaque
                    || graph
                        .observers
                        .iter()
                        .any(|&c| facts[c].unknown || facts[c].write.is_some());
                let root = arena.reduce(graph, &results, facts);
                let effect = &mut facts[i];
                arena.describe(root, effect);
                if opaque {
                    effect.payload_parameters = None;
                    effect.result_roots = None;
                } else {
                    results[i] = root;
                }
            }
            for &user in &self.users[i] {
                missing[user] -= 1;
                if missing[user] == 0 {
                    ready.push(user);
                }
            }
        }
    }
}

#[derive(Default)]
struct Arena {
    nodes: Vec<Node>,
    ids: HashMap<Node, Id>,
    selections: HashMap<(Id, Role), Id>,
    calls: HashMap<(Id, Vec<Id>), Id>,
}
impl Arena {
    fn intern(&mut self, node: Node) -> Id {
        if let Some(&id) = self.ids.get(&node) {
            return id;
        }
        let id = self.nodes.len();
        // Index every declared slot once. Visiting each field of a wide
        // object must not scan the whole object for every projection.
        if let Node::Site(slots) = &node {
            self.selections.extend(
                slots
                    .iter()
                    .map(|(role, value)| ((id, role.clone()), *value)),
            );
        }
        self.ids.insert(node.clone(), id);
        self.nodes.push(node);
        id
    }
    fn join(&mut self, mut v: Vec<Id>) -> Id {
        v.dedup();
        match v.as_slice() {
            [] => PLAIN,
            [id] => *id,
            _ => self.intern(Node::Join(v)),
        }
    }
    fn select(&mut self, id: Id, role: Role) -> Id {
        // Normalized terms are acyclic. Use a work stack for arbitrarily
        // long chains of choices, with one result per (base, role).
        let mut work = vec![(id, false)];
        while let Some((base, exit)) = work.pop() {
            let key = (base, role.clone());
            if self.selections.contains_key(&key) {
                continue;
            }
            let value = match &self.nodes[base] {
                Node::Parameter(_) | Node::Select(..) => {
                    self.intern(Node::Select(base, role.clone()))
                }
                Node::Join(options) if !exit => {
                    work.push((base, true));
                    work.extend(options.iter().map(|&child| (child, false)));
                    continue;
                }
                Node::Join(options) => {
                    let values = options
                        .iter()
                        .map(|&child| self.selections[&(child, role.clone())])
                        .collect();
                    self.join(values)
                }
                _ => UNKNOWN,
            };
            self.selections.insert(key, value);
        }
        self.selections[&(id, role)]
    }
    fn normalize(&mut self, node: Node) -> Id {
        match node {
            Node::Join(v) => self.join(v),
            Node::Select(id, k) => self.select(id, k),
            other => self.intern(other),
        }
    }

    // Iterative postorder, with unknown as the initial value for a back
    // edge. Only reachable nodes of the callee are instantiated.
    fn bind(&mut self, root: Id, args: Vec<Id>) -> Id {
        let key = (root, args);
        if let Some(&id) = self.calls.get(&key) {
            return id;
        }
        #[cfg(test)]
        BINDINGS.set(BINDINGS.get() + 1);
        let mut bound = HashMap::new();
        let mut work = vec![(root, false)];
        while let Some((id, exit)) = work.pop() {
            if exit {
                let node = self.nodes[id].map(|i| bound[&i]);
                let result = match node {
                    Node::Parameter(i) => key.1.get(i).copied().unwrap_or(UNKNOWN),
                    other => self.normalize(other),
                };
                bound.insert(id, result);
            } else if let std::collections::hash_map::Entry::Vacant(slot) = bound.entry(id) {
                slot.insert(UNKNOWN);
                work.push((id, true));
                self.nodes[id].each(|i| work.push((i, false)));
            }
        }
        let value = bound[&root];
        self.calls.insert(key, value);
        value
    }

    fn reduce(&mut self, g: &Payloads, results: &[Id], facts: &[Effect]) -> Id {
        // A call's stores decorate this call site only. The shared callee
        // summary and the other calls to it must remain immutable.
        for &target in g.updates.keys() {
            match g.nodes[target] {
                Node::Call(c, _) if facts[c].fresh_container => {}
                Node::Site(_) => {}
                _ => return UNKNOWN,
            }
        }
        let mut mapped = vec![UNKNOWN; g.nodes.len()];
        let mut seen = vec![false; g.nodes.len()];
        let mut work: Vec<_> = g
            .exits
            .iter()
            .chain(&g.escaped)
            .map(|&id| (id, false))
            .collect();
        while let Some((id, exit)) = work.pop() {
            if exit {
                mapped[id] = match g.nodes[id].map(|c| mapped[c]) {
                    Node::Call(c, args) => self.bind(results[c], args),
                    other => self.normalize(other),
                };
                if let Some(writes) = g.updates.get(&id) {
                    let Node::Site(mut slots) = self.nodes[mapped[id]].clone() else {
                        return UNKNOWN;
                    };
                    let mut by_role: HashMap<_, _> =
                        slots.iter_mut().map(|(k, v)| (&*k, v)).collect();
                    for (role, value) in writes {
                        if let Some(old) = by_role.get_mut(role) {
                            **old = self.join(vec![**old, mapped[*value]]);
                        }
                    }
                    mapped[id] = self.intern(Node::Site(slots));
                }
            } else if !std::mem::replace(&mut seen[id], true) {
                #[cfg(test)]
                DEMAND_VISITS.set(DEMAND_VISITS.get() + 1);
                work.push((id, true));
                g.nodes[id].each(|i| work.push((i, false)));
                if let Some(writes) = g.updates.get(&id) {
                    work.extend(writes.iter().map(|(_, v)| (*v, false)));
                }
            }
        }
        let root = self.join(g.exits.iter().map(|&id| mapped[id]).collect());
        if g.escaped.iter().any(|&v| mapped[v] != PLAIN) {
            UNKNOWN
        } else {
            root
        }
    }

    fn describe(&self, root: Id, effect: &mut Effect) {
        let mut roots = Vec::new();
        let mut payloads = Vec::new();
        let mut seen = HashSet::new();
        let mut work = vec![(root, false, false)];
        let mut fresh = true;
        let mut complete = true;
        while let Some((id, inside, selected)) = work.pop() {
            if !seen.insert((id, inside, selected)) {
                continue;
            }
            #[cfg(test)]
            PAYLOAD_EDGES.set(PAYLOAD_EDGES.get() + 1);
            match &self.nodes[id] {
                Node::Parameter(i) if inside => payloads.push(*i),
                Node::Parameter(i) => {
                    fresh = false;
                    roots.push((*i, selected));
                }
                Node::Unknown => {
                    complete = false;
                    fresh &= inside;
                }
                Node::Plain => fresh &= inside,
                Node::Site(slots) => work.extend(slots.iter().map(|(_, v)| (*v, true, false))),
                Node::Join(values) => work.extend(values.iter().map(|&v| (v, inside, selected))),
                Node::Select(base, _) => work.push((*base, inside, true)),
                Node::Call(..) => unreachable!("resolved calls"),
            }
        }
        effect.fresh_container = fresh;
        if complete {
            roots.sort_unstable();
            roots.dedup();
            payloads.sort_unstable();
            payloads.dedup();
            effect.result_roots = Some(roots);
            effect.payload_parameters = Some(payloads);
        }
    }
}
#[cfg(test)]
thread_local! {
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
