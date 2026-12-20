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
    Field(usize),
    FieldContents(usize),
}

/// Why an operation needs a capability. Keep this on requirements, not graph
/// edges: alias propagation needs only one read-only origin, regardless of how
/// many operations consume it. Known method writes retain one field witness.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum AccessReason {
    MethodWrite(String, Span),
    ElementWrite,
    FieldWrite,
    MutatingMethod(&'static str),
    MutableReference,
    UnprovenCall,
    InterfaceDispatch(String),
    Store,
    Transfer,
}

impl AccessReason {
    fn diagnostic(&self, span: Span, origin: Span) -> Diagnostic {
        if let Self::MethodWrite(field, write) = self {
            return TypeChecker::error_at(ErrorCode::E0301, "cannot mutate an element of a read-only array argument", span, format!("this call writes field `{field}`"))
                .with_label(Label::secondary(*write, format!("field `{field}` is written here")))
                .with_label(Label::secondary(origin, "array parameter is read-only"))
                .with_help("if modifying the caller's data is intended, declare the array parameter as `&mut` and pass `&mut`; for read-only use, copy the affected objects or use FrozenArray with read-only methods");
        }
        let (message, label, help) = match self {
            Self::MethodWrite(..) => unreachable!(),
            Self::ElementWrite => (
                "cannot write through a read-only array argument",
                "this assignment writes an array element".to_owned(),
                "write to an independent copy, or, if modifying the caller's array is intended, declare the parameter as `&mut` and pass a mutable place with `&mut`",
            ),
            Self::FieldWrite => (
                "cannot write through a read-only array argument",
                "this assignment writes a field reached through the array".to_owned(),
                "write to an independent copy of the affected object, or, if modifying the caller's data is intended, declare the array parameter as `&mut` and pass a mutable place with `&mut`",
            ),
            Self::MutatingMethod(name) => (
                "cannot mutate a read-only array argument",
                format!("`{name}` is a mutating array method"),
                "use an independent array copy, or, if modifying the caller's array is intended, declare the parameter as `&mut` and pass a mutable place with `&mut`",
            ),
            Self::MutableReference => (
                "cannot pass a read-only array argument through a mutable reference",
                "this argument requires a mutable reference; the callee is allowed to write"
                    .to_owned(),
                "pass an independent mutable copy; if the callee only reads, use a read-only parameter there; require `&mut` on the input only when modifying the caller's data is intended",
            ),
            Self::InterfaceDispatch(implementation) => (
                "cannot establish read-only behavior for interface dispatch on a read-only array argument",
                format!("implementation `{implementation}` may mutate or expose array data"),
                "use FrozenArray or a read-only implementation of this interface method",
            ),
            Self::UnprovenCall => (
                "cannot establish read-only behavior for a call involving a read-only array argument",
                "this call may expose array data; the checker cannot establish that it only reads"
                    .to_owned(),
                "for a copy-only operation, keep the input read-only and copy elements into fresh storage using indexed reads; otherwise pass data independent of the input, including any referenced elements",
            ),
            Self::Store => (
                "cannot expose a read-only array argument through writable storage",
                "this operation makes array data available through writable storage".to_owned(),
                "copy data at the storing call (for scalar arrays, use `slice(0, len)`); referenced mutable elements also require independent copies",
            ),
            Self::Transfer => (
                "cannot transfer a read-only array argument into writable ownership",
                "this operation transfers array data to an owner that may write".to_owned(),
                "transfer data independent of the input, including any referenced elements; a read-only alias does not grant writable ownership",
            ),
        };
        let code = match self {
            Self::Store | Self::Transfer | Self::UnprovenCall | Self::InterfaceDispatch(_) => {
                ErrorCode::E2408
            }
            _ => ErrorCode::E0301,
        };
        TypeChecker::error_at(code, message, span, label)
            .with_label(Label::secondary(origin, "array parameter is read-only"))
            .with_help(help)
            .with_undetermined(*self == Self::UnprovenCall)
    }
}

#[derive(Default)]
struct Node {
    users: Vec<usize>,
    origin: Option<Span>,
    external: bool,
    external_users: Vec<usize>,
}

#[derive(Default)]
pub(super) struct Access {
    active: bool,
    stores: Vec<(ExprId, ExprId, Span)>,
    constructor_fields: HashMap<Span, HashMap<String, usize>>,
    next_field_slot: usize,
    nodes: Vec<Node>,
    keys: HashMap<Key, usize>,
    required: Vec<(usize, Span, AccessReason)>,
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

fn map_insert(ty: &Type, method: &str) -> bool {
    method == "insert" && builtin_types::is(ty, builtin_types::BuiltinTypeId::Map)
}

impl Access {
    pub(super) fn transferred(&mut self, binding: Span) {
        let id = self.node(Key::Binding(binding));
        self.nodes[id].origin = None;
        self.nodes[id].external = false;
    }

    pub(super) fn storage_implementation_input(&mut self, binding: Span) {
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
        self.nodes[from].external_users.push(to);
    }

    // Read-only contents constraints can run backward through aliases, but
    // containment never makes a fresh outer owner externally reachable.
    fn capability_edge(&mut self, from: Key, to: Key) {
        let from = self.node(from);
        let to = self.node(to);
        self.nodes[from].users.push(to);
    }

    fn external_edge(&mut self, from: Key, to: Key) {
        let from = self.node(from);
        let to = self.node(to);
        self.nodes[from].external_users.push(to);
    }

    pub(super) fn store(&mut self, value: ExprId, target: ExprId) {
        if !self.active {
            return;
        }
        self.edge(Key::Value(value), Key::Contents(target));
        self.edge(Key::Contents(value), Key::Contents(target));
    }

    pub(super) fn write_storage(&mut self, value: ExprId, target: ExprId, span: Span) {
        if !self.active {
            return;
        }
        self.external_edge(Key::Value(value), Key::Contents(target));
        self.external_edge(Key::Contents(value), Key::Contents(target));
        self.stores.push((value, target, span));
    }

    fn field_slot(&mut self, owner: Span, field: &str) -> usize {
        let fields = self.constructor_fields.entry(owner).or_default();
        if let Some(&slot) = fields.get(field) {
            return slot;
        }
        let slot = self.next_field_slot;
        self.next_field_slot += 1;
        fields.insert(field.to_owned(), slot);
        slot
    }

    pub(super) fn initialize_field(&mut self, owner: Span, field: &str, value: ExprId) {
        if !self.active {
            return;
        }
        let slot = self.field_slot(owner, field);
        self.edge(Key::Value(value), Key::Field(slot));
        self.edge(Key::Contents(value), Key::FieldContents(slot));
        self.capability_edge(Key::FieldContents(slot), Key::Contents(value));
    }

    fn read_initialized_field(&mut self, owner: Span, field: &str, value: ExprId) -> bool {
        let Some(&slot) = self
            .constructor_fields
            .get(&owner)
            .and_then(|fields| fields.get(field))
        else {
            return false;
        };
        self.edge(Key::Field(slot), Key::Value(value));
        self.edge(Key::FieldContents(slot), Key::Contents(value));
        self.capability_edge(Key::Contents(value), Key::FieldContents(slot));
        true
    }

    pub(super) fn bind(&mut self, value: ExprId, binding: Span) {
        if !self.active {
            return;
        }
        self.edge(Key::Value(value), Key::Binding(binding));
        self.edge(Key::Contents(value), Key::BindingContents(binding));
        self.capability_edge(Key::BindingContents(binding), Key::Contents(value));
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
        self.capability_edge(Key::Contents(value), Key::BindingContents(binding));
    }

    pub(super) fn require_access(&mut self, value: ExprId, span: Span, reason: AccessReason) {
        if !self.active {
            return;
        }
        let id = self.node(Key::Value(value));
        self.required.push((id, span, reason));
    }

    pub(super) fn require_deep_access(&mut self, value: ExprId, span: Span, reason: AccessReason) {
        if !self.active {
            return;
        }
        self.require_access(value, span, reason.clone());
        let id = self.node(Key::Contents(value));
        self.required.push((id, span, reason));
    }

    fn alias(&mut self, from: ExprId, to: ExprId) {
        self.edge(Key::Value(from), Key::Value(to));
        self.edge(Key::Contents(from), Key::Contents(to));
        self.capability_edge(Key::Contents(to), Key::Contents(from));
    }

    fn project(&mut self, from: ExprId, to: ExprId) {
        self.alias(from, to);
        self.edge(Key::Contents(from), Key::Value(to));
        self.edge(Key::Value(to), Key::Contents(to));
    }

    fn solve(mut self) -> Vec<(Span, Span, AccessReason)> {
        let mut external: std::collections::VecDeque<_> = self
            .nodes
            .iter()
            .enumerate()
            .filter_map(|(id, n)| n.external.then_some(id))
            .collect();
        while let Some(id) = external.pop_front() {
            for i in 0..self.nodes[id].external_users.len() {
                #[cfg(test)]
                EXTERNAL_EDGE_VISITS.with(|count| count.set(count.get() + 1));
                let user = self.nodes[id].external_users[i];
                if !self.nodes[user].external {
                    self.nodes[user].external = true;
                    external.push_back(user);
                }
            }
        }
        for (value, target, span) in std::mem::take(&mut self.stores) {
            let target_node = self.node(Key::Value(target));
            if self.nodes[target_node].external {
                self.require_deep_access(value, span, AccessReason::Store);
            } else {
                self.store(value, target);
            }
        }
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
            .filter_map(|(id, span, reason)| {
                self.nodes[id]
                    .origin
                    .filter(|_| reported.insert(span))
                    .map(|origin| (span, origin, reason))
            })
            .collect()
    }
}

impl TypeChecker {
    pub(super) fn record_array_parameter(&mut self, name: &str, info: &VarInfo) {
        if info.is_param && !(name == "self" && self.local.in_constructor) {
            let id = self
                .local
                .array_access
                .node(Key::Binding(info.declaration_span));
            self.local.array_access.nodes[id].external = true;
        }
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
        if !self.local.array_access.active || Self::is_error_type(ty) {
            // A failed expression cannot provide evidence of an additional
            // read-only escape. Its checked children keep their own findings.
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
        // A task returning shareable data retains its inputs privately; its
        // handle cannot expose those inputs as writable aliases.
        let value_ty = if expr.spawn_keyword().is_some() {
            builtin_types::unary_arg(ty, builtin_types::BuiltinTypeId::Task).unwrap_or(ty)
        } else {
            ty
        };
        let aliases = !self.is_sync_cached(value_ty, &mut access.sync);
        let initializer = self.array_initializer_argument(expr);
        self.record_array_value(&mut access, expr, aliases, initializer, value_ty);
        let array_method = matches!(&expr.kind, ExprKind::MethodCall { data }
            if self.expr_types.get(&data.object.id()).is_some_and(|ty|
                array_element(ty).is_some() || map_insert(ty, &data.method)));
        let args = match &expr.kind {
            ExprKind::Call { data } => Some(&data.args),
            ExprKind::StaticCall { data } => Some(&data.args),
            ExprKind::MethodCall { data } => Some(&data.args),
            ExprKind::New { data } => Some(&data.args),
            _ => None,
        };
        let builtin_reader = self.output_function(expr).is_some()
            || matches!(&expr.kind, ExprKind::Call { data }
            if data.callee == "format" && !self.generics.functions.contains_key(&data.callee)
                && self.symbols.lookup_var(&data.callee).is_none()
                && self.symbols.lookup_func(&data.callee).is_none());
        if let Some(args) = args {
            let effect = if builtin_reader {
                None
            } else {
                self.array_expression_effect(expr)
            };
            let summary_reads =
                builtin_reader || effect.is_some_and(|e| !e.unknown && e.write.is_none());
            // A free helper has no separate receiver. Carry its field-write
            // witness (including implicit display calls) to the argument.
            let write = if matches!(expr.kind, ExprKind::Call { .. }) {
                effect.and_then(|e| e.write.as_ref())
            } else {
                None
            };
            self.record_array_arguments(
                &mut access,
                args,
                array_method || initializer.is_some() || summary_reads,
                write,
                expr.span(),
            );
            self.record_array_replacements(&mut access, args, expr.span());
        }
        self.local.array_access = access;
    }

    pub(super) fn check_array_super_arguments(&mut self, args: &[CallArg], span: Span) {
        let mut access = std::mem::take(&mut self.local.array_access);
        self.record_array_arguments(&mut access, args, false, None, span);
        self.record_array_replacements(&mut access, args, span);
        self.local.array_access = access;
    }

    fn array_expression_effect(
        &self,
        expr: &Expr,
    ) -> Option<&crate::semantic::array_method_effects::Effect> {
        let span = match &expr.kind {
            ExprKind::Call { data } if self.symbols.lookup_var(&data.callee).is_none() => {
                self.symbols.lookup_func(&data.callee)?.declaration_span
            }
            ExprKind::StaticCall { data } => {
                if let Some(f) = self.symbols.lookup_module_func(&data.class, &data.method) {
                    f.declaration_span
                } else {
                    let owner = self.resolve_static_call_class_quiet(&data.class)?;
                    self.lookup_method_in_hierarchy(&owner, &data.method)?
                        .1
                        .declaration_span
                }
            }
            ExprKind::MethodCall { data } => {
                let ty = self.expr_types.get(&data.object.id())?;
                let (Type::Named(owner) | Type::Generic(owner, _)) = ty else {
                    return None;
                };
                if let Some(interface) = self.symbols.lookup_interface(owner) {
                    interface
                        .methods
                        .get(data.method.as_str())?
                        .declaration_span
                } else {
                    self.lookup_method_in_hierarchy(owner, &data.method)?
                        .1
                        .declaration_span
                }
            }
            _ => return None,
        };
        self.array_call_effect(span)
    }

    fn array_call_effect(
        &self,
        span: Span,
    ) -> Option<&crate::semantic::array_method_effects::Effect> {
        let writes = self.field_writes.as_ref()?;
        writes.array_methods_used.set(true);
        let effect = writes.array_methods.get(&span);
        if self.symbols.journal.is_active() {
            self.symbols.journal.read(
                precheck_journal::Key::new(
                    "array_method",
                    Some(crate::compiler_db::syntax::artifact(span).expect("call dependency")),
                ),
                serde_json::to_value(effect).expect("call effect"),
            );
        }
        effect
    }

    fn record_array_arguments(
        &self,
        access: &mut Access,
        args: &[CallArg],
        array_storage: bool,
        write: Option<&(String, Span)>,
        span: Span,
    ) {
        if !access.active {
            return;
        }
        for arg in args {
            if self.local.sending_args.contains(&arg.expr.id()) {
                access.require_deep_access(arg.expr.id(), arg.span, AccessReason::Transfer);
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
                let reason = write.map_or(AccessReason::UnprovenCall, |(field, at)| {
                    AccessReason::MethodWrite(field.clone(), *at)
                });
                access.require_deep_access(arg.expr.id(), span, reason);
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
        output: &Type,
    ) {
        let result = Key::Value(expr.id());
        let mut inputs = Vec::new();
        match &expr.kind {
            ExprKind::Var { name } => {
                if aliases && let Some(info) = self.symbols.lookup_var(name) {
                    access.read(expr.id(), info.declaration_span);
                }
            }
            ExprKind::StaticField { .. } => {
                // Static storage outlives this call. Seed its value here so
                // aliases, fields and indexed projections share the existing
                // external-store check without tainting unrelated calls.
                let node = access.node(result);
                access.nodes[node].external = true;
            }
            ExprKind::Index { array, .. } => {
                if aliases {
                    access.project(array.id(), expr.id());
                }
            }
            ExprKind::FieldAccess { object, field, .. } => {
                if aliases {
                    if self.local.in_constructor
                        && matches!(&object.kind, ExprKind::Var {name} if name=="self")
                        && let Some(info) = self.symbols.lookup_var("self")
                    {
                        if !access.read_initialized_field(info.declaration_span, field, expr.id()) {
                            access.project(object.id(), expr.id());
                        }
                    } else {
                        access.project(object.id(), expr.id());
                    }
                }
            }
            ExprKind::TryPropagate { expr } => inputs.push(expr.id()),
            ExprKind::Select { data } => {
                for case in &data.cases {
                    if let SelectCaseKind::Send { value, .. } = &case.kind {
                        access.require_deep_access(
                            value.id(),
                            value.span(),
                            AccessReason::Transfer,
                        );
                    }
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
                        access.require_deep_access(arg.expr.id(), arg.span, AccessReason::Transfer);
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
        if aliases && !inputs.is_empty() {
            let map = builtin_types::binary_args(output, builtin_types::BuiltinTypeId::Map);
            let immutable_map = map.is_some_and(|(k, v)| {
                self.is_sync_cached(k, &mut access.sync) && self.is_sync_cached(v, &mut access.sync)
            });
            let element = array_element(output);
            if let Some(effect) = self.array_expression_effect(expr) {
                // A direct call's argument vector is in formal order. Method
                // inputs may also include a receiver or implicit arguments.
                if matches!(expr.kind, ExprKind::Call { .. })
                    && let Some(roots) = &effect.result_roots
                    && let Some(contents) = &effect.payload_parameters
                    && (effect.fresh_container || !roots.is_empty())
                    && roots.iter().all(|(i, _)| *i < inputs.len())
                    && contents.iter().all(|&i| i < inputs.len())
                {
                    for &(i, selected) in roots {
                        if selected {
                            access.project(inputs[i], expr.id());
                        } else {
                            access.alias(inputs[i], expr.id());
                        }
                    }
                    for &i in contents {
                        access.store(inputs[i], expr.id());
                    }
                    return;
                }
                if effect.fresh_container
                    && (map.is_some()
                        || element.is_some()
                        || builtin_types::is(output, builtin_types::BuiltinTypeId::Option))
                {
                    if !immutable_map
                        && !element.is_some_and(|t| self.is_sync_cached(t, &mut access.sync))
                        && !effect
                            .payload_parameters
                            .as_ref()
                            .is_some_and(Vec::is_empty)
                    {
                        for input in inputs {
                            access.store(input, expr.id());
                        }
                    }
                    return;
                }
            }
            for input in inputs {
                if !(immutable_map
                    && self
                        .expr_types
                        .get(&input)
                        .and_then(array_element)
                        .is_some_and(|element| self.is_sync_cached(element, &mut access.sync)))
                {
                    access.alias(input, expr.id());
                }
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
        // Method checking recovers a retired builtin spelling to its current
        // signature. Reuse that identity here too; a rejected spelling is not
        // an additional opaque call exposing read-only data.
        let name = if let Some((current, _)) = data.method.kind().replacement()
            && receiver.is_some_and(|ty| !self.type_declares_method(ty, data.method.as_str()))
        {
            current
        } else {
            data.method.as_str()
        };
        if receiver.is_some_and(|ty| map_insert(ty, name)) {
            access.require_access(data.object.id(), expr.span(), AccessReason::Store);
            for arg in &data.args {
                access.write_storage(arg.expr.id(), data.object.id(), expr.span());
            }
            if aliases {
                access.project(data.object.id(), expr.id());
            }
            return;
        }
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
                    B::Task | B::LocalTask => name == "join",
                    B::FrozenArray => name == "len",
                    B::Map | B::FrozenMap => matches!(name, "len" | "get" | "contains"),
                    _ => false,
                }
            });
        let method_effect = self.array_expression_effect(expr);
        let intrinsic_string =
            name == "to_string" && receiver.and_then(builtin_types::resolve).is_some();
        let read = intrinsic_string
            || method_effect.is_some_and(|effect| !effect.unknown && effect.write.is_none())
            || reader_builtin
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
            // Only known array operations justify a mutation claim. An arbitrary
            // user method (even one named `push`) remains an unproven call.
            let mutator = match name {
                "push" => Some("push"),
                "pop" => Some("pop"),
                "fill" => Some("fill"),
                "insert" => Some("insert"),
                "remove" => Some("remove"),
                "swap" => Some("swap"),
                "sort" => Some("sort"),
                "sort_by" => Some("sort_by"),
                _ => None,
            };
            if array.is_some() {
                let reason =
                    mutator.map_or(AccessReason::UnprovenCall, AccessReason::MutatingMethod);
                access.require_access(data.object.id(), expr.span(), reason);
            } else {
                access.require_deep_access(
                    data.object.id(),
                    expr.span(),
                    if receiver.is_some_and(|ty| {
                        matches!(ty, Type::Named(n) | Type::Generic(n, _)
                            if self.symbols.lookup_interface(n).is_some())
                    }) {
                        AccessReason::InterfaceDispatch(
                            method_effect
                                .and_then(|e| e.implementation.clone())
                                .unwrap_or_else(|| "unresolved implementation".to_owned()),
                        )
                    } else {
                        method_effect
                            .and_then(|effect| effect.write.as_ref())
                            .map_or(AccessReason::UnprovenCall, |(field, span)| {
                                AccessReason::MethodWrite(field.clone(), *span)
                            })
                    },
                );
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
                // Lookup keys and expectation messages are read-only
                // operands. Only a fallback can also supply the payload.
                if !reader_builtin || name == "unwrap_or" {
                    inputs.extend(data.args.iter().map(|a| a.expr.id()));
                }
            }
        }
        if !read {
            for arg in &data.args {
                // Array parameters enforce their own read-only contract. A
                // rejected body must not taint its receiver at every caller.
                if array.is_some()
                    || method_effect.is_none()
                    || self
                        .expr_types
                        .get(&arg.expr.id())
                        .and_then(array_element)
                        .is_none()
                {
                    if array.is_some() {
                        access.write_storage(arg.expr.id(), data.object.id(), expr.span());
                    } else {
                        access.require_deep_access(arg.expr.id(), expr.span(), AccessReason::Store);
                    }
                }
            }
        }
    }

    pub(super) fn check_array_access(&mut self) {
        if self.local.array_access.lambda_depth != 0 {
            return;
        }
        let access = std::mem::take(&mut self.local.array_access);
        for (span, origin, reason) in access.solve() {
            self.push(reason.diagnostic(span, origin));
        }
    }
}

#[cfg(test)]
thread_local! {
    static EDGE_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static EXTERNAL_EDGE_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests;
