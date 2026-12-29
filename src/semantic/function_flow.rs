//! Bounded, flow-insensitive inclusion constraints for checked function values.
//! Bindings retain lexical identity; assignments, branches and loop backedges
//! union rather than kill. Heap fields merge by member name (sound under aliases
//! and inheritance). Unmodelled stores and module boundaries remain explicit.
use crate::parser::ast::ExprKind;
mod bounds;
#[cfg(test)]
mod construction_tests;
mod reason;
mod signature;
pub use reason::FunctionFlowReason;
pub(crate) mod resident;
mod solver;
use crate::diagnostics::Span;
use crate::id_collections::IdMap;
use crate::parser::{
    ast::*,
    iter::{AstEvent, AstWalk},
};
use crate::semantic::intrinsics::{BuiltinCalls, StorageFlow};
use crate::semantic::{
    builtin_types::BuiltinTypeId,
    ids::{FunctionId, TypeId},
    indirect_lock::IndirectInputs,
};
use crate::{compiler_db::effects::EffectQueries, module::UnitId};
pub(crate) use bounds::attach;
pub(crate) use signature::type_key;
use solver::*;
use std::collections::{HashMap, HashSet};

#[derive(Default)]
struct Env {
    names: HashMap<String, Vec<usize>>,
    scopes: Vec<Vec<String>>,
}
impl Env {
    fn enter(&mut self) {
        self.scopes.push(Vec::new());
    }
    fn exit(&mut self) {
        for name in self
            .scopes
            .pop()
            .expect("scope exit matches an entered environment scope")
        {
            self.names
                .get_mut(&name)
                .expect("exiting scope names retain their binding stacks")
                .pop();
        }
    }
    fn bind(&mut self, name: &str, node: usize) {
        self.names.entry(name.into()).or_default().push(node);
        self.scopes
            .last_mut()
            .expect("binding occurs inside an entered environment scope")
            .push(name.into());
    }
    fn get(&self, name: &str) -> Option<usize> {
        self.names.get(name)?.last().copied()
    }
}
struct Builder<'a> {
    roots: Vec<FunctionId>,
    solver: Solver,
    exprs: IdMap<ExprId, usize>,
    origins: HashMap<(Option<FunctionId>, Span), Option<FunctionId>>,
    calls: HashMap<(FunctionId, Span), usize>,
    fields: HashMap<String, usize>,
    memberwise: HashMap<Span, std::sync::Arc<[usize]>>,
    classes: HashSet<String>,
    open_methods: HashSet<FunctionId>,
    storage_escape: bool,
    forwarded: HashMap<(FunctionId, Span), usize>,
    types: &'a IdMap<ExprId, Type>,
    resolved: &'a IdMap<ExprId, Option<FunctionId>>,
    builtin_calls: &'a BuiltinCalls,
    super_calls: HashMap<Span, FunctionId>,
    escape: usize,
    /// The entry unit is a closed world: no caller outside it can pass
    /// values to a `pub` callable or receive one it returns. A `pub` class's
    /// storage still escapes, since its fields stay reachable to readers the
    /// flow does not model.
    closed_world: bool,
}
impl Builder<'_> {
    fn collect_constraints(
        &mut self,
        program: &Program,
        inputs: &IndirectInputs,
        retained: Option<(&EffectQueries, UnitId)>,
    ) {
        let b = self;
        b.origins = inputs
            .values
            .iter()
            .map(|v| ((v.creator, v.span), v.target))
            .collect();
        b.super_calls = inputs.super_calls.iter().copied().collect();
        for (span, names) in &inputs.memberwise {
            let fields: std::sync::Arc<[usize]> = names.iter().map(|name| b.field(name)).collect();
            b.memberwise.insert(*span, fields);
        }
        struct FlowRoot<'a> {
            id: FunctionId,
            params: &'a [Param],
            event: AstEvent<'a>,
            public: bool,
        }
        let mut roots = Vec::new();
        for item in &program.items {
            match item {
                Item::Function(f) if f.rust_bridge.is_none() => roots.push(FlowRoot {
                    id: FunctionId::free_from_source_name(&f.name),
                    params: f.params.as_slice(),
                    event: AstEvent::Block(&f.body),
                    public: f.public() && !b.closed_world,
                }),
                Item::Interface(i) if i.type_params.is_empty() => {
                    for m in &i.methods {
                        if let Some(body) = &m.default_body {
                            roots.push(FlowRoot {
                                id: super::type_checker::interface_default_effect_id(
                                    &i.name, &m.name,
                                ),
                                params: &m.params,
                                event: AstEvent::Block(body),
                                public: true,
                            });
                        }
                    }
                }
                Item::Class(c) => {
                    b.classes.insert(c.name.clone());
                    b.storage_escape |= c.public();
                    for m in &c.methods {
                        if c.is_open() || m.is_open() {
                            b.open_methods
                                .insert(FunctionId::method(TypeId::local(&c.name), &m.name));
                        }
                        roots.push(FlowRoot {
                            id: FunctionId::method(TypeId::local(&c.name), &m.name),
                            params: m.params.as_slice(),
                            event: AstEvent::Block(&m.body),
                            public: (m.public() && !b.closed_world) || c.is_open() || m.is_open(),
                        });
                    }
                    for m in &c.constructors {
                        roots.push(FlowRoot {
                            id: FunctionId::method(TypeId::local(&c.name), "init"),
                            params: m.params.as_slice(),
                            event: AstEvent::Block(&m.body),
                            public: false,
                        });
                    }
                }
                _ => {}
            }
        }
        for (owner, &FlowRoot { id, params, .. }) in (0u32..).zip(&roots) {
            b.solver.owner = owner;
            let sig = b.signature(id, params.len());
            if retained.is_some() {
                for (p, node) in params.iter().zip(sig.params) {
                    b.solver.nodes[node].callable |=
                        matches!(p.ty, Type::Fn(..) | Type::Closure(..));
                }
            }
            for (p, reference) in params.iter().zip(
                &mut b
                    .solver
                    .signatures
                    .get_mut(&id)
                    .expect("the callable signature was registered immediately before updating it")
                    .references,
            ) {
                *reference |= matches!(p.mode, ParamMode::Reference { .. });
            }
        }
        for item in &program.items {
            if let Item::Function(f) = item
                && f.public()
                && b.storage_type(&f.return_type)
            {
                b.storage_escape = true;
            }
        }
        if let Some((queries, unit)) = retained {
            if queries.is_fragment() {
                queries.flow.borrow().prepare(unit, b, inputs, queries);
            } else {
                // Visibility and public parameter types are declaration
                // facts, shared even by fragments containing no class.
                let exposed = b.storage_escape
                    || roots
                        .iter()
                        .any(|r| r.public && r.params.iter().any(|p| b.storage_type(&p.ty)));
                queries.flow.borrow_mut().observe(unit, exposed);
            }
        }
        let mut owner = 0;
        for FlowRoot {
            id,
            params,
            event: root,
            public,
        } in roots
        {
            b.solver.owner = owner;
            owner += 1;
            if retained.is_some() {
                b.roots.push(id);
            }
            b.root(id, params, root, public);
        }
        for item in &program.items {
            if let Item::Class(c) = item {
                for field in &c.fields {
                    if let Some(init) = &field.initializer {
                        b.solver.owner = owner;
                        owner += 1;
                        let id =
                            crate::compiler_db::static_init::initializer_id(&c.name, &field.name);
                        if retained.is_some() {
                            b.roots.push(id);
                        }
                        b.root(id, &[], AstEvent::Expr(init), false);
                        let source = b.expr(init);
                        let target = b.field(&field.name);
                        b.solver.edge(source, target);
                    }
                }
            }
        }
    }
    fn expr(&mut self, e: &Expr) -> usize {
        let node = *self
            .exprs
            .entry(e.id())
            .or_insert_with(|| self.solver.node());
        self.solver.nodes[node].callable |= matches!(
            self.types.get(&e.id()),
            Some(Type::Fn(..) | Type::Closure(..))
        );
        self.solver.nodes[node].storage |= self
            .types
            .get(&e.id())
            .is_some_and(|ty| self.storage_type(ty));
        if let Some(ty @ (Type::Array(_) | Type::FixedArray(..))) = self.types.get(&e.id()) {
            let slot = self.field(&format!("$elements:{ty:?}"));
            self.solver.edge(node, slot);
            self.solver.edge(slot, node);
        }
        node
    }
    /// The checked type of `e` is a scalar: its values carry no function
    /// value or storage that could reach one.
    fn scalar(&self, e: &Expr) -> bool {
        matches!(
            self.types.get(&e.id()),
            Some(
                Type::I64
                    | Type::I8
                    | Type::I16
                    | Type::I32
                    | Type::U16
                    | Type::U32
                    | Type::U64
                    | Type::Char
                    | Type::U8
                    | Type::F64
                    | Type::Bool
                    | Type::String
                    | Type::Void
            )
        )
    }
    fn storage_type(&self, ty: &Type) -> bool {
        let mut work = vec![ty];
        while let Some(ty) = work.pop() {
            match ty {
                Type::Named(name)
                    if self.classes.contains(name) || BuiltinTypeId::from_name(name).is_none() =>
                {
                    return true;
                }
                Type::Generic(name, args) => {
                    if self.classes.contains(name) || BuiltinTypeId::from_name(name).is_none() {
                        return true;
                    }
                    work.extend(args);
                }
                Type::Array(_) | Type::FixedArray(..) => return true,
                _ => {}
            }
        }
        false
    }
    fn field(&mut self, name: &str) -> usize {
        if let Some(&node) = self.fields.get(name) {
            return node;
        }
        let owner = std::mem::replace(&mut self.solver.owner, SHARED);
        let node = self.solver.node();
        self.solver.owner = owner;
        self.solver.storage_slot(node);
        self.fields.insert(name.into(), node);
        node
    }
    fn signature(&mut self, id: FunctionId, n: usize) -> Signature {
        if let Some(mut sig) = self.solver.signatures.get(&id).cloned() {
            while sig.params.len() < n {
                sig.params.push(self.solver.node());
                sig.references.push(false);
            }
            self.solver.register_signature(id, sig.clone());
            return sig;
        }
        let sig = Signature {
            params: (0..n).map(|_| self.solver.node()).collect(),
            references: vec![false; n],
            result: self.solver.node(),
        };
        self.solver.register_signature(id, sig.clone());
        sig
    }
    #[expect(
        clippy::too_many_lines,
        reason = "Keep the exhaustive expression dispatch and its source-order behavior together; named AST fields expand the patterns"
    )]
    fn root(&mut self, id: FunctionId, params: &[Param], root: AstEvent<'_>, public: bool) {
        // Record each contributor even if a preceding root already exposed storage.
        let prior_escape = std::mem::take(&mut self.storage_escape);
        let sig = self.signature(id, params.len());
        if public {
            self.solver.edge(sig.result, self.escape);
        }
        let mut env = Env::default();
        env.enter();
        for (p, &node) in params.iter().zip(&sig.params) {
            env.bind(&p.name, node);
            if public {
                self.solver.unknown(node, EXTERNAL);
            }
            if public && self.storage_type(&p.ty) {
                self.storage_escape = true;
            }
        }
        let mut owners = vec![id];
        let mut bindings = HashMap::new();
        let mut walk = AstWalk::new(root);
        while let Some(event) = walk.next() {
            match event {
                AstEvent::EnterScope => env.enter(),
                AstEvent::ExitScope => env.exit(),
                AstEvent::Bind(name) => {
                    let node = self.solver.node();
                    if let Some(source) = bindings.remove(&(name.as_ptr() as usize)) {
                        self.solver.edge(source, node);
                    } else {
                        self.solver.unknown(node, STORAGE);
                    }
                    env.bind(name, node);
                }
                AstEvent::Stmt(Stmt::Let(s)) => {
                    let source = self.expr(&s.init);
                    bindings.insert(s.name.as_ptr() as usize, source);
                }
                AstEvent::Stmt(Stmt::For(s)) => {
                    let source = self.expr(&s.iterable);
                    bindings.insert(s.name.as_ptr() as usize, source);
                }
                AstEvent::Expr(e) => {
                    let node = self.expr(e);
                    if let Some(target) = self
                        .origins
                        .get(&(owners.last().copied(), e.span()))
                        .copied()
                    {
                        if let Some(target) = target {
                            self.solver.target(node, target, 0);
                        } else {
                            self.solver.unknown(node, UNRESOLVED);
                        }
                    }
                    // A direct `(receiver.field)(args)` is a match binding in
                    // the parser. Preserve the scrutinee's value identity, just
                    // as for a source-written `match value { binding => ... }`.
                    if let Expr {
                        kind: ExprKind::Match { data: m },
                        ..
                    } = e
                    {
                        let source = self.expr(&m.scrutinee);
                        for arm in &m.arms {
                            if let Pattern::Binding { name, .. } = &arm.pattern {
                                bindings.insert(name.as_ptr() as usize, source);
                            }
                            for guard in &arm.guard {
                                if let Some(Pattern::Binding { name, .. }) = guard.pattern() {
                                    let source = self.expr(guard.expr());
                                    bindings.insert(name.as_ptr() as usize, source);
                                }
                            }
                        }
                    }
                    if let Expr {
                        kind: ExprKind::Var { name },
                        ..
                    } = e
                    {
                        if let Some(source) = env.get(name) {
                            self.solver.edge(source, node);
                        } else if !self
                            .origins
                            .contains_key(&(owners.last().copied(), e.span()))
                        {
                            self.solver.unknown(node, UNRESOLVED);
                        }
                    }
                }
                AstEvent::Lambda(l) => {
                    walk.skip_children();
                    let id = self
                        .origins
                        .get(&(owners.last().copied(), l.span))
                        .copied()
                        .flatten()
                        .unwrap_or_else(|| {
                            FunctionId::lambda(match &l.body {
                                LambdaBody::Block(b) => b.id,
                                LambdaBody::Expr(_) => BodyId::fresh(),
                            })
                        });
                    let sig = self.signature(id, l.params.len());
                    owners.push(id);
                    env.enter();
                    for (param, &node) in l.params.iter().zip(&sig.params) {
                        env.bind(&param.name, node);
                    }
                    match &l.body {
                        LambdaBody::Block(b) => walk.push(AstEvent::Block(b)),
                        LambdaBody::Expr(e) => walk.push(AstEvent::Expr(e)),
                    }
                }
                AstEvent::ExitExpr(e) => {
                    let out = self.expr(e);
                    let arguments = match e {
                        Expr {
                            kind: ExprKind::Call { data: c },
                            ..
                        } => Some(&c.args),
                        Expr {
                            kind: ExprKind::MethodCall { data: c },
                            ..
                        } => Some(&c.args),
                        Expr {
                            kind: ExprKind::StaticCall { data: c },
                            ..
                        } => Some(&c.args),
                        Expr {
                            kind: ExprKind::New { data: c },
                            ..
                        } => Some(&c.args),
                        _ => None,
                    };
                    if let Some(args) = arguments {
                        self.reference_writes(args, &env);
                    }
                    match e {
                        Expr {
                            kind: ExprKind::Lambda { data: l },
                            ..
                        } => {
                            let id = owners
                                .pop()
                                .expect("lambda exit matches an entered function owner");
                            if let LambdaBody::Expr(value) = &l.body {
                                let source = self.expr(value);
                                self.solver.edge(source, self.solver.signatures[&id].result);
                            }
                            env.exit();
                        }
                        Expr {
                            kind: ExprKind::Match { data: m },
                            ..
                        } => {
                            for arm in &m.arms {
                                match &arm.body {
                                    MatchBody::Expr(value) => {
                                        let source = self.expr(value);
                                        self.solver.edge(source, out);
                                    }
                                    MatchBody::Block(_) if self.scalar(e) => {}
                                    MatchBody::Block(_) => self.solver.unknown(out, STORAGE),
                                }
                            }
                        }
                        Expr {
                            kind: ExprKind::Ternary { data: t },
                            ..
                        } => {
                            for e in [&t.then_expr, &t.else_expr] {
                                let source = self.expr(e);
                                self.solver.edge(source, out);
                            }
                        }
                        Expr {
                            kind: ExprKind::ArrayLiteral { elements },
                            ..
                        } => {
                            for e in elements {
                                let source = self.expr(e);
                                self.solver.edge(source, out);
                            }
                        }
                        Expr {
                            kind: ExprKind::Index { array, .. },
                            ..
                        } => {
                            let source = self.expr(array);
                            self.solver.edge(source, out);
                        }
                        Expr {
                            kind: ExprKind::FieldAccess { field: name, .. },
                            ..
                        } => {
                            let source = self.field(name);
                            self.solver.edge(source, out);
                        }
                        Expr {
                            kind: ExprKind::StaticField { data: s },
                            ..
                        } => {
                            let source = self.field(&s.field);
                            self.solver.edge(source, out);
                        }
                        Expr {
                            kind: ExprKind::ObjectLiteral { data: o },
                            ..
                        } => {
                            for field in &o.fields {
                                let source = self.expr(&field.value);
                                let dest = self.field(&field.name);
                                self.solver.edge(source, dest);
                            }
                        }
                        Expr {
                            kind: ExprKind::Call { data: c },
                            ..
                        } => {
                            if let Some(callee) = env.get(&c.callee) {
                                self.calls.insert(
                                    (*owners.last().expect("call owner"), e.span()),
                                    callee,
                                );
                                for arg in &c.args {
                                    let node = self.expr(&arg.expr);
                                    self.calls.insert(
                                        (*owners.last().expect("call owner"), arg.span),
                                        node,
                                    );
                                    self.forwarded.insert(
                                        (*owners.last().expect("call owner"), arg.span),
                                        callee,
                                    );
                                }
                                let args = c.args.iter().map(|a| self.expr(&a.expr)).collect();
                                self.solver.call(callee, args, out);
                            } else {
                                self.invoke(e, &c.args, out, *owners.last().expect("call owner"));
                            }
                        }
                        Expr {
                            kind: ExprKind::MethodCall { data: c },
                            ..
                        } => self.invoke(e, &c.args, out, *owners.last().expect("call owner")),
                        Expr {
                            kind: ExprKind::StaticCall { data: c },
                            ..
                        } => self.invoke(e, &c.args, out, *owners.last().expect("call owner")),
                        Expr {
                            kind: ExprKind::New { data: c },
                            ..
                        } => self.invoke(e, &c.args, out, *owners.last().expect("call owner")),
                        Expr {
                            kind: ExprKind::Var { .. },
                            ..
                        }
                        | Expr {
                            kind: ExprKind::Integer { .. },
                            ..
                        }
                        | Expr {
                            kind: ExprKind::Char { .. },
                            ..
                        }
                        | Expr {
                            kind: ExprKind::Float { .. },
                            ..
                        }
                        | Expr {
                            kind: ExprKind::Bool { .. },
                            ..
                        }
                        | Expr {
                            kind: ExprKind::String { .. },
                            ..
                        } => {}
                        // An operator or other expression of a scalar type
                        // never holds a function value.
                        _ if self.scalar(e) => {}
                        _ => self.solver.unknown(out, STORAGE),
                    }
                }
                AstEvent::ExitStmt(s) => self.statement(
                    s,
                    &env,
                    *owners
                        .last()
                        .expect("statement traversal retains its enclosing function owner"),
                ),
                _ => {}
            }
        }
        if self.storage_escape {
            self.solver.note_storage(self.solver.owner);
        }
        self.storage_escape |= prior_escape;
    }
    fn statement(&mut self, statement: &Stmt, env: &Env, owner: FunctionId) {
        match statement {
            Stmt::SuperInit(s) => {
                self.reference_writes(&s.args, env);
                let out = self.solver.node();
                let target = self.super_calls.get(&s.span).copied();
                if !self.invoke_target(target, &s.args, out, s.span) {
                    // An external constructor can populate inherited storage.
                    self.storage_escape = true;
                    self.external_arguments(&s.args, out, owner);
                }
            }
            Stmt::Assign(s) => {
                if let Some(dest) = env.get(&s.name) {
                    let from = self.expr(&s.value);
                    self.solver.edge(from, dest);
                }
            }
            Stmt::FieldAssign(s) => {
                let from = self.expr(&s.value);
                let to = self.field(&s.field);
                self.solver.edge(from, to);
            }
            Stmt::StaticFieldAssign(s) => {
                let from = self.expr(&s.value);
                let to = self.field(&s.field);
                self.solver.edge(from, to);
            }
            Stmt::IndexAssign(s) => {
                let from = self.expr(&s.value);
                let to = self.expr(&s.array);
                self.solver.edge(from, to); /* aliases */
                self.solver.edge(to, from);
            }
            Stmt::Return(s) => {
                if let Some(value) = &s.value {
                    let from = self.expr(value);
                    let to = self.solver.signatures[&owner].result;
                    self.solver.edge(from, to);
                }
            }
            _ => {}
        }
    }

    fn reference_writes(&mut self, args: &[CallArg], env: &Env) {
        for arg in args {
            if !matches!(arg.mode, CallArgMode::Reference { .. }) {
                continue;
            }
            let destination = match &arg.expr {
                Expr {
                    kind: ExprKind::Var { name },
                    ..
                } => env.get(name),
                Expr {
                    kind: ExprKind::Index { array, .. },
                    ..
                } => Some(self.expr(array)),
                Expr {
                    kind: ExprKind::FieldAccess { field: name, .. },
                    ..
                } => Some(self.field(name)),
                Expr {
                    kind: ExprKind::StaticField { data: s },
                    ..
                } => Some(self.field(&s.field)),
                _ => None,
            };
            let value = self.expr(&arg.expr);
            self.solver.nodes[value].reference = true;
            if let Some(destination) = destination {
                self.solver.edge(value, destination);
            } else {
                self.solver.unknown(value, STORAGE);
                self.storage_escape = true;
            }
        }
    }

    /// Consume checked storage identities, including source-backed Array
    /// summaries recorded by the checker from the standard-library catalog.
    fn collection(
        &mut self,
        id: ExprId,
        object: Option<&Expr>,
        args: &[CallArg],
        out: usize,
    ) -> bool {
        let Some(flow) = self.builtin_calls.storage_flow(&id) else {
            return false;
        };
        match flow {
            StorageFlow::StoreArgument(index) => {
                if let (Some(value), Some(object)) = (args.get(index), object) {
                    let source = self.expr(&value.expr);
                    let receiver = self.expr(object);
                    self.solver.edge(source, receiver);
                }
            }
            StorageFlow::ReceiverToResult | StorageFlow::ReceiverAndArgumentToResult(_) => {
                if let Some(object) = object {
                    let receiver = self.expr(object);
                    self.solver.edge(receiver, out);
                }
            }
            StorageFlow::ArgumentToResult(_) | StorageFlow::Empty | StorageFlow::NoElements => {}
        }
        if let StorageFlow::ArgumentToResult(index)
        | StorageFlow::ReceiverAndArgumentToResult(index) = flow
            && let Some(value) = args.get(index)
        {
            let source = self.expr(&value.expr);
            self.solver.edge(source, out);
        }
        true
    }

    fn invoke_target(
        &mut self,
        target: Option<FunctionId>,
        args: &[CallArg],
        out: usize,
        span: Span,
    ) -> bool {
        if let Some(fields) = self.memberwise.get(&span).cloned() {
            for (&to, arg) in fields.iter().zip(args) {
                let source = self.expr(&arg.expr);
                self.solver.edge(source, to);
            }
        } else if let Some(target) = target.filter(|t| self.solver.signatures.contains_key(t)) {
            let nodes: Vec<_> = args.iter().map(|a| self.expr(&a.expr)).collect();
            self.solver.invoke(target, &nodes, out);
        } else {
            return false;
        }
        true
    }

    fn external_arguments(&mut self, args: &[CallArg], out: usize, owner: FunctionId) {
        let nodes: Vec<_> = args.iter().map(|arg| self.expr(&arg.expr)).collect();
        self.solver.external_call(&nodes, out);
        // Builtins may invoke callbacks synchronously at these recorded sites.
        for (arg, node) in args.iter().zip(nodes) {
            self.calls.insert((owner, arg.span), node);
        }
    }

    fn invoke(&mut self, e: &Expr, args: &[CallArg], out: usize, owner: FunctionId) {
        let summarized = match e {
            Expr {
                kind: ExprKind::MethodCall { data: call },

                id: _call_id,
                ..
            } => self.collection(_call_id.to_owned(), Some(&call.object), args, out),
            Expr {
                kind: ExprKind::StaticCall { data: _call },

                id: _call_id,
                ..
            } => self.collection(_call_id.to_owned(), None, args, out),
            _ => false,
        };
        if summarized {
            return;
        }
        let target = self.resolved.get(&e.id()).copied().flatten();
        if self.invoke_target(target, args, out, e.span()) {
            if matches!(
                e,
                Expr {
                    kind: ExprKind::MethodCall { .. },
                    ..
                }
            ) && target.is_some_and(|t| self.open_methods.contains(&t))
            {
                self.solver.unknown(out, EXTERNAL);
                self.storage_escape = true;
            }
        } else {
            self.solver.unknown(out, EXTERNAL);
            self.storage_escape |= self
                .types
                .get(&e.id())
                .is_some_and(|ty| self.storage_type(ty));
            if let Expr {
                kind: ExprKind::MethodCall { data: call },
                ..
            } = e
            {
                self.storage_escape |= self
                    .types
                    .get(&call.object.id())
                    .is_some_and(|ty| self.storage_type(ty));
            }
            self.external_arguments(args, out, owner);
        }
    }
}

/// Resolves indirect-call targets. Returns whether any call's resolution can
/// depend on syntax outside the root body containing it; only then can an edit
/// elsewhere change an unchanged caller's targets.
#[allow(
    clippy::too_many_arguments,
    reason = "Flow resolution borrows checked inputs and optional resident and summary outputs"
)]
pub(crate) fn resolve(
    program: &Program,
    types: &IdMap<ExprId, Type>,
    calls: &IdMap<ExprId, Option<FunctionId>>,
    builtin_calls: &BuiltinCalls,
    inputs: &mut IndirectInputs,
    retained: Option<(&EffectQueries, UnitId)>,
    buckets: Option<&mut super::param_effects::ParamBuckets>,
    closed_world: bool,
) -> bool {
    if inputs.calls.is_empty()
        && (retained.is_none()
            || (inputs.values.is_empty()
                && !retained.is_some_and(|(q, u)| q.is_fragment() && q.flow.borrow().active(u))))
    {
        return false;
    }
    let mut b = Builder {
        roots: Vec::new(),
        solver: Solver::default(),
        exprs: Default::default(),
        origins: Default::default(),
        calls: HashMap::new(),
        fields: HashMap::new(),
        memberwise: HashMap::new(),
        classes: HashSet::new(),
        open_methods: HashSet::new(),
        storage_escape: false,
        forwarded: HashMap::new(),
        types,
        resolved: calls,
        builtin_calls,
        super_calls: Default::default(),
        escape: 0,
        closed_world,
    };
    b.solver.storage_sources = retained.map(|_| HashSet::new());
    b.solver.owner = SHARED;
    b.escape = b.solver.node();
    b.collect_constraints(program, inputs, retained);
    let ports = retained.map(|(queries, unit)| {
        let ports = b.ports();
        if queries.is_fragment() {
            queries.flow.borrow_mut().seed(unit, &mut b, &ports);
        }
        (queries, unit, ports)
    });
    if b.storage_escape {
        b.solver.invalidate_storage();
    }
    b.solver.escape(b.escape);
    if let Some((queries, unit, mut ports)) = ports {
        if queries.is_fragment() {
            queries
                .flow
                .borrow()
                .solve(unit, &mut b.solver, &mut ports, queries);
        } else {
            b.solver.solve();
        }
        queries.flow.borrow_mut().capture(unit, &b, &ports);
    } else {
        b.solver.solve();
    }
    if let Some(buckets) = buckets {
        // Closed-world values of every parameter, for parameterized effect
        // summaries whose parameter no caller instantiates.
        for (&id, sig) in &b.solver.signatures {
            for (j, &param) in (0u32..).zip(&sig.params) {
                let node = &b.solver.nodes[param];
                let mut targets: Vec<_> = node.targets.keys().copied().collect();
                targets.sort();
                buckets.insert((id, j), (targets, node.unknown != 0));
            }
        }
    }
    let foreign = b.solver.foreign_nodes();
    let signatures = signature::TargetSignatures::new(&inputs.values);
    let mut cross_owner = false;
    for call in &mut inputs.calls {
        cross_owner |= [
            b.forwarded.get(&(call.caller, call.span)),
            b.calls.get(&(call.caller, call.span)),
        ]
        .into_iter()
        .flatten()
        .any(|&node| foreign[node]);
        if let Some(&callee) = b.forwarded.get(&(call.caller, call.span)) {
            let node = &b.solver.nodes[callee];
            if node.unknown == 0
                && !node.targets.is_empty()
                && node
                    .targets
                    .keys()
                    .all(|t| b.solver.signatures.contains_key(t))
            {
                call.targets = Some(Vec::new());
                call.unknown_reasons.clear();
                continue;
            }
        }
        let node = b
            .calls
            .get(&(call.caller, call.span))
            .and_then(|&n| b.solver.nodes.get(n));
        let reasons = node.map_or(UNRESOLVED, |n| {
            n.unknown | if n.targets.is_empty() { UNRESOLVED } else { 0 }
        });
        call.unknown_reasons = solver::reasons(reasons);
        call.targets = if reasons == 0 {
            let mut targets: Vec<_> = node
                .expect("zero unknown reasons requires an existing resolved call node")
                .targets
                .keys()
                .copied()
                .filter(|target| signatures.compatible(*target, call.bit, call.key.as_deref()))
                .collect();
            targets.sort();
            if targets.is_empty() {
                // The inclusion graph did not identify a compatible value.
                // Preserve uncertainty, unlike the forwarding proof above
                // whose empty target set means its calls are already modeled.
                call.unknown_reasons = solver::reasons(UNRESOLVED);
                None
            } else {
                Some(targets)
            }
        } else {
            None
        };
    }
    cross_owner
}
