//! Array argument capabilities, solved once per lexical body. Edges carry one
//! read-only witness through aliases; cycles model assignments in loops without
//! repeated checking. This changes diagnostics only, never generated code.
use super::*;
use crate::id_collections::IdMap;
use crate::semantic::symbols::VarInfo;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Key {
    Value(ExprId),
    Binding(Span),
    Contents(ExprId),
    BindingContents(Span),
    CallInputs(Span),
    CallContents(Span),
}

#[derive(Default)]
struct Node {
    users: Vec<usize>,
    origin: Option<Span>,
}

#[derive(Default)]
pub(super) struct Access {
    active: bool,
    nodes: Vec<Node>,
    keys: HashMap<Key, usize>,
    required: Vec<(usize, Span)>,
    recorded: IdMap<ExprId, Type>,
    sync: super::send_sync::MarkerCache,
    pub(super) lambda_depth: usize,
}

fn array_element(ty: &Type) -> Option<&Type> {
    match ty {
        Type::FixedArray(element, _) => Some(element),
        _ => builtin_types::unary_arg(ty, builtin_types::BuiltinTypeId::Array),
    }
}

impl Access {
    pub(super) fn transferred(&mut self, binding: Span) {
        let id = self.node(Key::Binding(binding));
        self.nodes[id].origin = None;
    }

    fn node(&mut self, key: Key) -> usize {
        *self.keys.entry(key).or_insert_with(|| {
            let id = self.nodes.len();
            self.nodes.push(Node::default());
            id
        })
    }

    fn edge(&mut self, from: Key, to: Key) {
        let from = self.node(from);
        let to = self.node(to);
        self.nodes[from].users.push(to);
    }

    pub(super) fn store(&mut self, value: ExprId, target: ExprId) {
        if !self.active {
            return;
        }
        self.edge(Key::Value(value), Key::Contents(target));
        self.edge(Key::Contents(value), Key::Contents(target));
    }

    pub(super) fn bind(&mut self, value: ExprId, binding: Span) {
        if !self.active {
            return;
        }
        self.edge(Key::Value(value), Key::Binding(binding));
        self.edge(Key::Contents(value), Key::BindingContents(binding));
        self.edge(Key::BindingContents(binding), Key::Contents(value));
    }

    pub(super) fn extract(&mut self, value: ExprId, binding: Span) {
        if !self.active {
            return;
        }
        self.bind(value, binding);
        self.edge(Key::Contents(value), Key::Binding(binding));
    }

    pub(super) fn read(&mut self, value: ExprId, binding: Span) {
        if !self.active {
            return;
        }
        self.edge(Key::Binding(binding), Key::Value(value));
        self.edge(Key::BindingContents(binding), Key::Contents(value));
        self.edge(Key::Contents(value), Key::BindingContents(binding));
    }

    pub(super) fn require_write(&mut self, value: ExprId, span: Span) {
        if !self.active {
            return;
        }
        let id = self.node(Key::Value(value));
        self.required.push((id, span));
    }

    pub(super) fn require_deep_write(&mut self, value: ExprId, span: Span) {
        if !self.active {
            return;
        }
        self.require_write(value, span);
        let id = self.node(Key::Contents(value));
        self.required.push((id, span));
    }

    fn alias(&mut self, from: ExprId, to: ExprId) {
        self.edge(Key::Value(from), Key::Value(to));
        self.edge(Key::Contents(from), Key::Contents(to));
        self.edge(Key::Contents(to), Key::Contents(from));
    }

    fn project(&mut self, from: ExprId, to: ExprId) {
        self.alias(from, to);
        self.edge(Key::Contents(from), Key::Value(to));
        self.edge(Key::Value(to), Key::Contents(to));
    }

    fn solve(mut self) -> Vec<(Span, Span)> {
        let mut queue: std::collections::VecDeque<_> = self
            .nodes
            .iter()
            .enumerate()
            .filter_map(|(id, node)| node.origin.map(|_| id))
            .collect();
        while let Some(id) = queue.pop_front() {
            let origin = self.nodes[id].origin;
            for index in 0..self.nodes[id].users.len() {
                #[cfg(test)]
                EDGE_VISITS.with(|count| count.set(count.get() + 1));
                let user = self.nodes[id].users[index];
                if self.nodes[user].origin.is_none() {
                    self.nodes[user].origin = origin;
                    queue.push_back(user);
                }
            }
        }
        let mut reported = HashSet::new();
        self.required
            .into_iter()
            .filter_map(|(id, span)| {
                self.nodes[id]
                    .origin
                    .filter(|_| reported.insert(span))
                    .map(|origin| (span, origin))
            })
            .collect()
    }
}

impl TypeChecker {
    pub(super) fn record_array_parameter(&mut self, name: &str, info: &VarInfo) {
        if name != "self" && info.is_param && !info.mutable && array_element(&info.ty).is_some() {
            self.local.array_access.active = true;
            let id = self
                .local
                .array_access
                .node(Key::Binding(info.declaration_span));
            self.local.array_access.nodes[id].origin = Some(info.declaration_span);
        }
    }

    pub(super) fn record_array_access(&mut self, expr: &Expr, ty: &Type) {
        if !self.local.array_access.active {
            return;
        }
        // Contextual rechecks may refine a type; unchanged checks add no edges.
        if self.local.array_access.recorded.get(&expr.id()) == Some(ty) {
            return;
        }
        self.local
            .array_access
            .recorded
            .insert(expr.id(), ty.clone());
        let mut access = std::mem::take(&mut self.local.array_access);
        let aliases = !self.is_sync_cached(ty, &mut access.sync);
        let initializer = self.array_initializer_argument(expr);
        self.record_array_value(&mut access, expr, aliases, initializer);
        let array_method = matches!(&expr.kind, ExprKind::MethodCall { data }
            if self.expr_types.get(&data.object.id()).and_then(array_element).is_some());
        let args = match &expr.kind {
            ExprKind::Call { data } => Some(&data.args),
            ExprKind::StaticCall { data } => Some(&data.args),
            ExprKind::MethodCall { data } => Some(&data.args),
            ExprKind::New { data } => Some(&data.args),
            _ => None,
        };
        if let Some(args) = args {
            self.record_array_arguments(&mut access, args, array_method || initializer.is_some());
            self.record_array_replacements(&mut access, args, expr.span());
        }
        self.local.array_access = access;
    }

    pub(super) fn check_array_super_arguments(&mut self, args: &[CallArg], span: Span) {
        let mut access = std::mem::take(&mut self.local.array_access);
        self.record_array_arguments(&mut access, args, false);
        self.record_array_replacements(&mut access, args, span);
        self.local.array_access = access;
    }

    fn record_array_arguments(&self, access: &mut Access, args: &[CallArg], array_storage: bool) {
        if !access.active {
            return;
        }
        for arg in args {
            if self.local.sending_args.contains(&arg.expr.id()) {
                access.require_deep_write(arg.expr.id(), arg.span);
            }
            if self.expr_types.get(&arg.expr.id()).is_some_and(|ty| {
                let read_callback = matches!(ty, Type::Fn(_, result) | Type::Closure(_, result)
                    if self.is_sync_cached(result, &mut access.sync));
                let abstract_parameter = super::generics::mentions(ty, |name| {
                    self.local.declared_type_params.contains(name)
                });
                !array_storage
                    && !abstract_parameter
                    && array_element(ty).is_none()
                    && !read_callback
            }) {
                access.require_deep_write(arg.expr.id(), arg.span);
            }
        }
    }

    fn record_array_replacements(&self, access: &mut Access, args: &[CallArg], span: Span) {
        if !access.active {
            return;
        }
        let outputs: Vec<_> = args
            .iter()
            .filter(|arg| {
                self.reference_arg_modes
                    .get(&arg.expr.id())
                    .is_some_and(|mode| mode.mutable)
                    && self
                        .expr_types
                        .get(&arg.expr.id())
                        .is_some_and(|ty| !self.is_sync_cached(ty, &mut access.sync))
            })
            .collect();
        if outputs.is_empty() {
            return;
        }
        // A single shared input node avoids multiplying arguments by outputs.
        for arg in args {
            access.edge(Key::Value(arg.expr.id()), Key::CallInputs(span));
            access.edge(Key::Contents(arg.expr.id()), Key::CallContents(span));
        }
        for arg in outputs {
            access.edge(Key::CallInputs(span), Key::Value(arg.expr.id()));
            access.edge(Key::CallContents(span), Key::Contents(arg.expr.id()));
            match &arg.expr.kind {
                ExprKind::Var { name } => {
                    if let Some(info) = self.symbols.lookup_var(name) {
                        access.bind(arg.expr.id(), info.declaration_span);
                    }
                }
                ExprKind::Index { array, .. } => access.store(arg.expr.id(), array.id()),
                ExprKind::FieldAccess { object, .. } => access.store(arg.expr.id(), object.id()),
                _ => {}
            }
        }
    }

    /// The declared Array constructor creates fresh outer storage. Reuse its
    /// checked element-flow summary; expanded owners resolve through their
    /// shared ABI storage declaration, never a method-name or symbol-prefix guess.
    fn array_initializer_argument(&self, expr: &Expr) -> Option<usize> {
        use crate::semantic::intrinsics::StorageFlow;
        let ExprKind::StaticCall { data } = &expr.kind else {
            return None;
        };
        let flow = self.builtin_calls.storage_flow(&expr.id()).or_else(|| {
            let owner = self.resolve_static_call_class_quiet(&data.class)?;
            let array_owner = builtin_types::BuiltinTypeId::from_name(&owner)
                == Some(builtin_types::BuiltinTypeId::Array)
                || self
                    .expr_types
                    .get(&expr.id())
                    .and_then(|ty| self.array_class(ty))
                    .is_some_and(|class| {
                        class == &owner
                            || self
                                .symbols
                                .lookup_class(class)
                                .zip(self.symbols.lookup_class(&owner))
                                .is_some_and(|(registered, resolved)| {
                                    registered.declaration_span == resolved.declaration_span
                                })
                    });
            array_owner
                .then(|| {
                    crate::stdlib_schema::array_storage_flow(&data.method, data.args.len(), true)
                })
                .flatten()
        });
        match flow {
            Some(StorageFlow::ArgumentToResult(index)) => Some(index),
            _ => None,
        }
    }

    fn record_array_value(
        &self,
        access: &mut Access,
        expr: &Expr,
        aliases: bool,
        initializer: Option<usize>,
    ) {
        let result = Key::Value(expr.id());
        let mut inputs = Vec::new();
        match &expr.kind {
            ExprKind::Var { name } => {
                if aliases && let Some(info) = self.symbols.lookup_var(name) {
                    access.read(expr.id(), info.declaration_span);
                }
            }
            ExprKind::Index { array, .. } => {
                if aliases {
                    access.project(array.id(), expr.id());
                }
            }
            ExprKind::FieldAccess { object, .. } => {
                if aliases {
                    access.project(object.id(), expr.id());
                }
            }
            ExprKind::TryPropagate { expr } => inputs.push(expr.id()),
            ExprKind::Select { data } => {
                for case in &data.cases {
                    if let SelectCaseKind::Send { value, .. } = &case.kind {
                        access.require_deep_write(value.id(), value.span());
                    }
                }
            }
            ExprKind::Print { expr: value, .. } => {
                if self
                    .expr_types
                    .get(&value.id())
                    .and_then(array_element)
                    .is_none()
                {
                    access.require_deep_write(value.id(), value.span());
                }
            }
            ExprKind::ArrayLiteral { elements } => {
                for element in elements {
                    access.store(element.id(), expr.id());
                }
            }
            ExprKind::ObjectLiteral { data } => {
                for field in &data.fields {
                    access.store(field.value.id(), expr.id());
                }
            }
            ExprKind::Ternary { data } => inputs.extend([data.then_expr.id(), data.else_expr.id()]),
            ExprKind::Match { data } => {
                for arm in &data.arms {
                    if let MatchBody::Expr(value) = &arm.body {
                        inputs.push(value.id());
                    }
                }
            }
            ExprKind::Lambda { .. } => {
                for (name, _, _) in self
                    .local
                    .ownership_captures
                    .get(&expr.id())
                    .into_iter()
                    .flatten()
                {
                    if let Some(info) = self.symbols.lookup_var(name) {
                        access.edge(Key::Binding(info.declaration_span), result);
                        access.edge(Key::BindingContents(info.declaration_span), result);
                    }
                }
                for capture in self.lambda_captures.get(&expr.id()).into_iter().flatten() {
                    access.edge(Key::Binding(capture.declaration_span), result);
                    access.edge(Key::BindingContents(capture.declaration_span), result);
                }
            }
            ExprKind::Call { data } => {
                if aliases && let Some(info) = self.symbols.lookup_var(&data.callee) {
                    access.read(expr.id(), info.declaration_span);
                    access.edge(Key::BindingContents(info.declaration_span), result);
                }
                inputs.extend(data.args.iter().map(|a| a.expr.id()));
            }
            ExprKind::StaticCall { data } => {
                use crate::semantic::builtin_constructors::BuiltinConstructor;
                let owner = self.resolve_static_call_class_quiet(&data.class);
                let builtin = owner
                    .as_deref()
                    .and_then(builtin_types::BuiltinTypeId::from_name);
                if BuiltinConstructor::lookup(builtin, &data.method)
                    .is_some_and(BuiltinConstructor::transfers)
                {
                    for arg in &data.args {
                        access.require_deep_write(arg.expr.id(), arg.span);
                    }
                }
                if let Some(value) = initializer.and_then(|index| data.args.get(index)) {
                    access.store(value.expr.id(), expr.id());
                } else {
                    inputs.extend(data.args.iter().map(|a| a.expr.id()));
                }
            }
            ExprKind::New { data } => {
                for arg in &data.args {
                    access.store(arg.expr.id(), expr.id());
                }
            }
            ExprKind::MethodCall { data } => {
                self.record_array_method(access, expr, data, aliases, &mut inputs)
            }
            _ => {}
        }
        if aliases {
            for input in inputs {
                access.alias(input, expr.id());
            }
        }
    }

    fn record_array_method(
        &self,
        access: &mut Access,
        expr: &Expr,
        data: &MethodCallExpr,
        aliases: bool,
        inputs: &mut Vec<ExprId>,
    ) {
        let receiver = self.expr_types.get(&data.object.id());
        let array = receiver.and_then(array_element);
        let name = data.method.as_str();
        let reader_builtin = receiver
            .and_then(builtin_types::resolve)
            .is_some_and(|resolved| {
                use builtin_types::BuiltinTypeId as B;
                match resolved.id {
                    B::Option => matches!(
                        name,
                        "is_some" | "is_none" | "unwrap" | "unwrap_or" | "expect"
                    ),
                    B::Result => matches!(
                        name,
                        "is_ok" | "is_err" | "unwrap" | "unwrap_err" | "unwrap_or" | "expect"
                    ),
                    B::FrozenArray => name == "len",
                    B::Map | B::FrozenMap => matches!(name, "len" | "get" | "contains"),
                    _ => false,
                }
            });
        let read = reader_builtin
            || array.is_some()
                && matches!(
                    name,
                    "len"
                        | "index_of"
                        | "contains"
                        | "slice"
                        | "concat"
                        | "content_equals"
                        | "freeze"
                        | "join"
                        | "to_string"
                );
        if !read {
            if array.is_some() {
                access.require_write(data.object.id(), data.object.span());
            } else {
                access.require_deep_write(data.object.id(), data.object.span());
            }
        }
        // Shallow copies detach scalar elements, but reference elements
        // retain their original capability.
        let independent = read
            && matches!(name, "slice" | "concat" | "freeze")
            && array.is_some_and(|element| self.is_sync_cached(element, &mut access.sync));
        if !independent && aliases {
            if read && matches!(name, "slice" | "concat" | "freeze") {
                access.store(data.object.id(), expr.id());
                for arg in &data.args {
                    access.store(arg.expr.id(), expr.id());
                }
            } else {
                access.project(data.object.id(), expr.id());
                inputs.extend(data.args.iter().map(|a| a.expr.id()));
            }
        }
        if !read {
            for arg in &data.args {
                access.store(arg.expr.id(), data.object.id());
            }
        }
    }

    pub(super) fn check_array_access(&mut self) {
        if self.local.array_access.lambda_depth != 0 {
            return;
        }
        let access = std::mem::take(&mut self.local.array_access);
        for (span, origin) in access.solve() {
            self.push(Self::error_at(ErrorCode::E1701,
                "cannot mutate or expose a read-only array argument", span,
                "this operation requires writable array access")
                .with_label(Label::secondary(origin, "array parameter is read-only"))
                .with_help("declare the array parameter as `&mut Array<T>` and pass a mutable place with `&mut`; value and `&` array parameters allow reading only"));
        }
    }
}

#[cfg(test)]
thread_local! {
    static EDGE_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests;
