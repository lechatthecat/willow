//! Array argument capabilities, solved once per lexical body. Edges carry one
//! read-only witness through aliases; cycles model assignments in loops without
//! repeated checking. This changes diagnostics only, never generated code.
mod access_graph;

use super::*;
use crate::id_collections::IdMap;
use crate::semantic::array_method_effects::returns::{Role, some};
use crate::semantic::array_method_effects::{
    Path,
    returns::{Node as Term, Summary},
    storage::{Action, Boundary, ControlStream, Storage},
};
use crate::semantic::symbols::VarInfo;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Key {
    Value(ExprId),
    Binding(Span),
    BindingContents(Span),
    StaticSlot(Span),
    CallInputs(Span),
}

/// Why an operation needs a capability. Keep this on requirements, not graph
/// edges: alias propagation needs only one read-only origin, regardless of how
/// many operations consume it. Known method writes retain one field witness.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum AccessReason {
    MethodWrite(String, Span),
    StaticWrite(Span),
    ElementWrite,
    CellWrite,
    FieldWrite,
    MutatingMethod(&'static str),
    /// A callee's aggregate operation (such as sort or swap) at this span
    /// mutates the array without naming one written element.
    AggregateWrite(Span),
    MutableReference,
    UnprovenCall,
    InterfaceDispatch(String),
    MutatingInterface(String),
    Store(Option<Span>),
    CollectionStore(Option<Span>),
    Transfer(Option<Span>),
}

impl AccessReason {
    fn prioritize_mutations(diagnostics: &mut Vec<(Span, Span, Self)>, shared: &HashSet<Span>) {
        let mutated: HashSet<_> = diagnostics
            .iter()
            .filter_map(|(_, origin, reason)| {
                matches!(
                    reason,
                    Self::MethodWrite(..)
                        | Self::ElementWrite
                        | Self::CellWrite
                        | Self::FieldWrite
                        | Self::MutatingMethod(_)
                        | Self::AggregateWrite(_)
                )
                .then_some(*origin)
            })
            .collect();
        diagnostics.retain(|(_, origin, reason)| {
            !matches!(reason, Self::CollectionStore(_))
                || shared.contains(origin)
                || !mutated.contains(origin)
        });
    }

    fn evidence_rank(&self) -> u8 {
        match self {
            Self::MethodWrite(..)
            | Self::ElementWrite
            | Self::CellWrite
            | Self::FieldWrite
            | Self::MutatingMethod(..)
            | Self::AggregateWrite(..)
            | Self::MutatingInterface(_) => 4,
            Self::MutableReference => 3,
            Self::Store(Some(_)) | Self::CollectionStore(Some(_)) | Self::Transfer(Some(_)) => 2,
            Self::Store(None) | Self::CollectionStore(None) | Self::Transfer(None) => 1,
            Self::UnprovenCall | Self::InterfaceDispatch(_) | Self::StaticWrite(_) => 0,
        }
    }

    fn diagnostic(&self, span: Span, origin: Span) -> Diagnostic {
        if let Self::StaticWrite(write) = self {
            return TypeChecker::error_at(
                ErrorCode::E2408,
                "cannot establish independence of static storage from a read-only parameter",
                span,
                "this call may write static storage that aliases the parameter",
            )
            .with_label(Label::secondary(
                *write,
                "the implementation writes static storage here",
            ))
            .with_array_evidence_witness(*write)
            .with_label(Label::secondary(origin, "parameter is read-only"))
            .with_help(
                "use storage whose independence from the read-only parameter can be established",
            );
        }
        if let Self::MethodWrite(field, write) = self
            && let Some(method) = field.strip_prefix("Array::")
        {
            // A callee's builtin mutating method is the same certain write
            // as a direct call; keep the callee's operation as the witness.
            return TypeChecker::error_at(ErrorCode::E0301, "cannot mutate a read-only array argument", span, format!("this call mutates the array with `{method}`"))
                .with_label(Label::secondary(*write, format!("`{method}` is a mutating array method")))
                .with_array_evidence_witness(*write)
                .with_label(Label::secondary(origin, "array parameter is read-only"))
                .with_help("use an independent array copy, or, if modifying the caller's array is intended, declare the parameter as `&mut` and pass a mutable place with `&mut`");
        }
        if let Self::AggregateWrite(write) = self {
            return TypeChecker::error_at(ErrorCode::E0301, "cannot mutate a read-only array argument", span, "this call mutates the array")
                .with_label(Label::secondary(*write, "the array is mutated here"))
                .with_array_evidence_witness(*write)
                .with_label(Label::secondary(origin, "array parameter is read-only"))
                .with_help("use an independent array copy, or, if modifying the caller's array is intended, declare the parameter as `&mut` and pass a mutable place with `&mut`");
        }
        if let Self::MethodWrite(field, write) = self {
            return TypeChecker::error_at(ErrorCode::E0301, "cannot mutate an element of a read-only array argument", span, format!("this call writes field `{field}`"))
                .with_label(Label::secondary(*write, format!("field `{field}` is written here")))
                .with_array_evidence_witness(*write)
                .with_label(Label::secondary(origin, "array parameter is read-only"))
                .with_help("if modifying the caller's data is intended, declare the array parameter as `&mut` and pass `&mut`; for read-only use, copy the affected objects or use FrozenArray with read-only methods");
        }
        let (message, label, help) = match self {
            Self::MethodWrite(..) | Self::AggregateWrite(_) | Self::StaticWrite(_) => {
                unreachable!()
            }
            Self::CellWrite => (
                "cannot modify binding state reached through a read-only parameter",
                "this call writes a captured binding or protected slot".to_owned(),
                "if modifying the caller's state is intended, declare the callback or parameter as `&mut` and pass a mutable place with `&mut` at its call site",
            ),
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
                "pass an independent mutable copy; if the callee only reads, use a read-only parameter there; if modifying the caller's data is intended, declare the input parameter as `&mut` and pass a mutable place with `&mut` at its call site",
            ),
            Self::MutatingInterface(implementation) => (
                "cannot mutate a read-only array argument through interface dispatch",
                format!("implementation `{implementation}` requires a mutable receiver"),
                "use a read-only implementation or FrozenArray; if caller-visible mutation is intended, declare the parameter as `&mut` and pass `&mut`",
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
            Self::Store(_) | Self::CollectionStore(_) => (
                "cannot expose a read-only array argument through writable storage",
                "this operation makes array data available through writable storage".to_owned(),
                "copy data at the storing call (for scalar arrays, use `slice(0, len)`); referenced mutable elements also require independent copies",
            ),
            Self::Transfer(_) => (
                "cannot transfer a read-only array argument into writable ownership",
                "this operation transfers array data to an owner that may write".to_owned(),
                "transfer data independent of the input, including any referenced elements; a read-only alias does not grant writable ownership",
            ),
        };
        let code = match self {
            Self::Store(_)
            | Self::CollectionStore(_)
            | Self::Transfer(_)
            | Self::UnprovenCall
            | Self::InterfaceDispatch(_) => ErrorCode::E2408,
            _ => ErrorCode::E0301,
        };
        let mut diagnostic = TypeChecker::error_at(code, message, span, label)
            .with_label(Label::secondary(origin, "array parameter is read-only"))
            .with_help(help)
            .with_undetermined(*self == Self::UnprovenCall);
        if let Self::Store(Some(at)) | Self::CollectionStore(Some(at)) | Self::Transfer(Some(at)) =
            self
        {
            diagnostic = diagnostic
                .with_label(Label::secondary(
                    *at,
                    "the implementation exposes the borrowed data here",
                ))
                .with_array_evidence_witness(*at);
        }
        diagnostic
    }
}

#[derive(Default)]
struct Node {
    // Once a value has an incoming producer it is not an isolated allocation.
    produced: bool,
    symbolic: bool,
    callable_loan: Option<Span>,
    target: Option<Callback>,
    closed_targets: bool,
    users: Vec<usize>,
    site: bool,
    repeated: bool,
    origin: Option<Span>,
    external: bool,
    static_storage: bool,
    // Concrete shared loans cannot discharge a conditional publication contract.
    publication_origin: Option<Span>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Callback {
    Named(Span),
    Bound(usize),
    Lambda(ExprId, Option<usize>),
}

// A nested function value closes over this particular invocation's
// bindings. Share the mapping across all closures created in one frame.
#[derive(Clone)]
struct Environment {
    parent: Option<std::sync::Arc<Environment>>,
    locals: std::ops::Range<usize>,
    offset: usize,
    borrowed: HashMap<usize, usize>,
}

type CallInstance = (ExprId, usize, HashMap<(usize, usize), ExprId>);

struct LambdaStart {
    first: usize,
    parameters: bool,
}
#[derive(Default)]
pub(super) struct Environments {
    contexts: HashMap<(usize, usize), std::rc::Rc<replay::Creator>>,
}

type ParameterInput = (Span, bool, bool);

#[derive(Default)]
pub(super) struct Access {
    active: bool,
    irrelevant_parameters: HashSet<Span>,
    shared_parameters: HashSet<Span>,
    publication_contract: bool,
    observations: Vec<Option<(usize, usize)>>,
    observed_body: Option<usize>,
    observed_values: Vec<ExprId>,
    non_array_origins: HashSet<Span>,
    // Parameters typed by a declared type parameter. Whether their values hold
    // writable storage is known only in a concrete instance, which checks its
    // own body, so a template does not report an unproven call for them.
    abstract_origins: HashSet<Span>,
    // By-value callables whose result shares no storage. Handing one on only
    // lets the receiver invoke it, and the caller that supplies the function
    // checks what an invocation does to the storage it captured.
    callable_origins: HashSet<Span>,
    // Callable inputs of the checked declaration, bound only once the
    // check activates. An inactive body never reads array method evidence,
    // so editing it cannot invalidate retained array effect inputs.
    pending_inputs: Option<(Span, Vec<ParameterInput>)>,
    repeats: usize,
    lambda_starts: Vec<LambdaStart>,
    events: Vec<Action>,
    deferred: Vec<Cleanup>,
    defer_mark: Option<(ExprId, [usize; 4])>,
    applications: HashSet<ExprId>,
    inputs: crate::semantic::array_method_effects::storage::Bindings,
    environments: Vec<std::sync::Arc<Environment>>,
    retained: HashSet<usize>,
    loads: Vec<(usize, Role, usize)>,
    synchronized_loads: HashSet<(usize, usize)>,
    protected_cells: HashSet<Span>,
    symbolic_invocations: HashSet<usize>,
    callable_loans: HashMap<usize, Span>,
    active_callable_loan: Option<Span>,
    callable_loans_dirty: bool,
    synchronized_stores: HashSet<usize>,
    // Original callee operations for replayed/fallback publication evidence.
    store_witnesses: HashMap<usize, Span>,
    slots: Vec<(usize, Role, usize)>,
    deep: Vec<(usize, usize)>,
    callbacks: HashMap<Span, Callback>,
    calls: Vec<replay::Indirect>,
    bound: Vec<(
        crate::semantic::array_method_effects::returns::Plan,
        Vec<ExprId>,
    )>,
    cells: HashMap<Span, ExprId>,
    lambda_results: HashMap<Span, ExprId>,
    lambda_spans: HashMap<ExprId, Span>,
    non_rebinding_calls: HashSet<ExprId>,
    templates: HashMap<ExprId, Template>,
    template_order: Vec<ExprId>,
    captures: Vec<(usize, usize, usize)>,
    // Return and reference outputs of one call share the same allocation map.
    instance: Option<CallInstance>,
    stores: Vec<(usize, usize, Span, Role)>,
    nodes: Vec<Node>,
    producer_changes: Option<HashSet<usize>>,
    keys: HashMap<Key, usize>,
    required: Vec<(usize, Span, AccessReason, Option<usize>)>,
    argument_operations: HashMap<Span, Span>,

    recorded: IdMap<ExprId, Type>,
    independent: super::send_sync::StorageCache,
    pub(super) reported_transfers: HashSet<Span>,
    lambda_outputs: Vec<ExprId>,
    forwarding: Vec<Option<ExprId>>,
    forwarded: HashMap<ExprId, ExprId>,
    // Value edges added while callbacks are being dispatched. A later
    // invocation can then be resolved against the previous solution by
    // walking only the edges that solution has not seen.
    links: Option<Vec<(usize, usize)>>,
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

enum TemplateResult {
    Inputs(Vec<usize>),
    Projection,
    Unknown,
}

#[derive(Clone)]
struct Template {
    forwarded: Option<Vec<usize>>,
    independent_result: bool,
    may_panic: bool,
    depth: usize,
    root: usize,
    params: Vec<Option<usize>>,
    borrowed_params: std::collections::BTreeMap<usize, Span>,
    capture_nodes: Vec<usize>,
    nodes: std::ops::Range<usize>,
    slots: std::ops::Range<usize>,
    events: std::ops::Range<usize>,
    loads: std::ops::Range<usize>,
    captures: std::ops::Range<usize>,
    stores: std::ops::Range<usize>,
    deep: std::ops::Range<usize>,
    required: std::ops::Range<usize>,
}

struct Cleanup {
    start: [usize; 4],
    end: [usize; 4],
    events: Vec<Action>,
}

impl TypeChecker {
    pub(super) fn prepare_array_parameters(
        &mut self,
        body: BodyId,
        span: Span,
        params: &[Param],
        receiver: Option<Span>,
    ) {
        let reader = self.array_evidence.reader(body, span);
        self.local.array_reader = Some(reader);
        self.journal_array_effect(reader.anchor.key);
        let contract = self
            .array_evidence
            .contract(&reader, receiver.is_some() || !params.is_empty());
        let access = &mut self.local.array_access;
        // Calling a by-value callable can constrain locally created captures,
        // even when this body's own formals are all scalars.
        access.active |= contract.invokes;
        access.publication_contract = contract.publication;
        access.shared_parameters = params
            .iter()
            .filter_map(|p| {
                matches!(p.mode, ParamMode::Reference { mutable: false, .. }).then_some(p.span)
            })
            .collect();
        access.irrelevant_parameters.clear();
        if let Some(demand) = contract.demand {
            let demand: HashSet<_> = demand.into_iter().collect();
            for (slot, param) in params.iter().enumerate() {
                if !demand.contains(&slot) {
                    access.irrelevant_parameters.insert(param.span);
                }
            }
            if let Some(receiver) = receiver
                && !demand.contains(&params.len())
            {
                access.irrelevant_parameters.insert(receiver);
            }
        }
    }

    pub(super) fn bind_array_inputs(&mut self, f: &FunctionDecl) {
        // An Array parameter of a nested lambda can activate the check
        // after this declaration. Record its callable inputs now and bind
        // them when the check activates.
        if !f.params.iter().any(|p| {
            matches!(
                p.ty,
                Type::Fn(..) | Type::Closure(..) | Type::FixedArray(..)
            )
        }) {
            return;
        }
        let params = f
            .params
            .iter()
            .map(|p| {
                (
                    p.span,
                    matches!(p.ty, Type::FixedArray(..)),
                    matches!(p.mode, ParamMode::Reference { mutable: true, .. }),
                )
            })
            .collect();
        let declaration = self
            .local
            .array_reader
            .map_or(f.span, |reader| reader.anchor.key);
        self.local.array_access.pending_inputs = Some((declaration, params));
        if self.local.array_access.active {
            self.bind_pending_inputs();
        }
    }
    fn bind_pending_inputs(&mut self) {
        use crate::semantic::array_method_effects::CallableInput;
        let Some((span, params)) = self.local.array_access.pending_inputs.take() else {
            return;
        };
        self.journal_array_effect(span);
        let reader = self.local.array_reader.map(|reader| reader.anchor.key);
        let Some(inputs) = self.array_evidence.inputs(span, reader).cloned() else {
            return;
        };
        self.bind_environment_inputs(&inputs, &params);
        let access = &mut self.local.array_access;
        for (slot, targets) in inputs {
            let (param, elements, _) = params[slot];
            let id = access.node(Key::Binding(param));
            // Closed elements constrain dispatch only. The array retains
            // its read-only origin and external storage for access checks.
            access.nodes[id].closed_targets = true;
            if elements {
                access.nodes[id].site = true;
            } else {
                access.nodes[id].external = false;
            }
            for target in targets {
                let value = ExprId::fresh();
                let cb = match target {
                    CallableInput::Named(span) => Callback::Named(span),
                    CallableInput::Closure(plan) => {
                        let i = access.bound.len();
                        access.bound.push((plan, vec![]));
                        Callback::Bound(i)
                    }
                    CallableInput::Environment { .. } => continue,
                };
                access.target(value, cb);
                if elements {
                    let child = access.node(Key::Value(value));
                    access.slots.push((id, Role::Element, child));
                } else {
                    access.edge(Key::Value(value), Key::Binding(param));
                }
            }
        }
    }
    pub(super) fn record_shared_array_parameter(&mut self, span: Span) {
        self.local.array_access.shared_parameters.insert(span);
    }

    pub(super) fn record_array_parameter(&mut self, name: &str, info: &VarInfo) {
        if info.is_param && !(name == "self" && self.local.in_constructor) {
            let id = self
                .local
                .array_access
                .node(Key::Binding(info.declaration_span));
            self.local.array_access.note_producer(id);
            self.local.array_access.nodes[id].external = true;
            self.local.array_access.nodes[id].symbolic = true;
        }
        let read_only = info.is_param && !info.mutable;
        let fresh_receiver = name == "self" && self.local.in_constructor;
        if read_only
            && !fresh_receiver
            && !super::send_sync::is_value_type(&info.ty)
            && !self
                .local
                .array_access
                .irrelevant_parameters
                .contains(&info.declaration_span)
        {
            self.local.array_access.active = true;
            self.bind_pending_inputs();
            let id = self
                .local
                .array_access
                .node(Key::Binding(info.declaration_span));
            self.local.array_access.note_producer(id);
            self.local.array_access.nodes[id].origin = Some(info.declaration_span);
            if self
                .local
                .array_access
                .shared_parameters
                .contains(&info.declaration_span)
            {
                self.local.array_access.nodes[id].publication_origin = Some(info.declaration_span);
            }
            if array_element(&info.ty).is_none() {
                self.local
                    .array_access
                    .non_array_origins
                    .insert(info.declaration_span);
            }
            if matches!(&info.ty, Type::Named(name) if self.local.declared_type_params.contains(name))
            {
                self.local
                    .array_access
                    .abstract_origins
                    .insert(info.declaration_span);
            }
            if let Type::Fn(_, result, _) | Type::Closure(_, result, _) = &info.ty {
                let mut access = std::mem::take(&mut self.local.array_access);
                if self.storage_independent(result, &mut access.independent) {
                    access.callable_origins.insert(info.declaration_span);
                }
                self.local.array_access = access;
            }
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
        if access.defer_mark.is_some_and(|(id, _)| id == expr.id()) {
            access.defer_mark = Some((expr.id(), access.point()));
        }
        let needs_edges = !access.deferred.is_empty() || !access.lambda_starts.is_empty();
        let hazard = || {
            if !needs_edges
                || !super::recovery_loans::may_panic(expr, &self.expr_types, &self.builtin_calls)
            {
                return false;
            }
            if let ExprKind::Call { data } = &expr.kind
                && let Some(var) = self.symbols.lookup_var(&data.callee)
                && let Some(Callback::Lambda(id, _)) = access.callbacks.get(&var.declaration_span)
                && let Some(template) = access.templates.get(access.forwarded.get(id).unwrap_or(id))
                && template.forwarded.is_some()
            {
                // The bound template supplies its reachable exceptional
                // exits at invocation, just like an ordered named plan.
                return false;
            }
            if Action::uses_callee_edges(expr)
                && let Some(plan) = self
                    .array_expression_effect(expr, &access)
                    .and_then(|e| e.order.as_ref())
            {
                return plan.entry_panic;
            }
            true
        };
        let possible = hazard();
        Action::evaluate(&mut access.events, expr, || possible);
        // A task returning shareable data retains its inputs privately; its
        // handle cannot expose those inputs as writable aliases.
        let value_ty = if expr.spawn_keyword().is_some() {
            builtin_types::task_output(ty).unwrap_or(ty)
        } else {
            ty
        };
        let aliases = !self.storage_independent(value_ty, &mut access.independent);
        if matches!(expr.kind, ExprKind::Var { .. } | ExprKind::Lambda { .. })
            && let Some(cb) = self.callback(&access, expr)
        {
            access.target(expr.id(), cb);
        }
        if let ExprKind::Call { data } = &expr.kind
            && self.dispatch_indirect(&mut access, expr, data, aliases)
        {
            self.local.array_access = access;
            return;
        }
        if let ExprKind::MethodCall { data } = &expr.kind
            && let [callback] = data.args.as_slice()
            && let Some(method) = self.builtin_calls.adt(&expr.id())
            && let Some(owner) = self
                .expr_types
                .get(&data.object.id())
                .and_then(builtin_types::resolve)
            && let Some(transform) = method.transform(owner.id)
        {
            // Invoke only on the matching arm. A captured assignment
            // cannot definitely replace a field on the bypass path.
            let from = data.object.id();
            let to = expr.id();
            access.fork();
            let input = transform.input.map(|variant| {
                let item = ExprId::fresh();
                access.select(from, item, Role::Payload(variant.into(), 0));
                item
            });
            let result = ExprId::fresh();
            access.schedule(callback.expr.id(), input.into_iter(), result, callback.span);
            if let Some(variant) = transform.wrap {
                access.store_role(result, to, Role::Payload(variant.into(), 0));
            } else {
                access.alias(result, to);
            }
            access.arm();
            if let Some(variant) = transform.retained {
                let role = Role::Payload(variant.into(), 0);
                access.route(from, to, vec![role.clone()], vec![role]);
            }
            access.join();
            self.local.array_access = access;
            return;
        }
        // Free join has one result per producer, with the same
        // capability as method join. Spawn checks the transfer itself.
        if let ExprKind::Call { data } = &expr.kind
            && matches!(
                self.builtin_calls.get(&expr.id()),
                Some(crate::semantic::intrinsics::Intrinsic::TaskJoin)
            )
        {
            if let [arg] = data.args.as_slice() {
                access.alias(arg.expr.id(), expr.id());
            } else {
                for (i, arg) in data.args.iter().enumerate() {
                    access.store_role(arg.expr.id(), expr.id(), Role::Payload("$tuple".into(), i));
                }
            }
            self.local.array_access = access;
            return;
        }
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
        let local_storage = match &expr.kind {
            ExprKind::StaticCall { data } => {
                use crate::semantic::builtin_constructors::BuiltinConstructor;
                BuiltinConstructor::resolve(&data.class, &data.method)
                    .is_some_and(BuiltinConstructor::scheduler_lock)
            }
            ExprKind::New { .. } => self
                .array_constructor_class(expr)
                .is_some_and(|c| c.constructor.is_none() && c.base_class.is_none()),
            ExprKind::MethodCall { data } => self
                .expr_types
                .get(&data.object.id())
                .and_then(builtin_types::resolve)
                .is_some_and(|r| {
                    use builtin_types::BuiltinTypeId as B;
                    match r.id {
                        B::Map | B::FrozenMap => {
                            matches!(
                                data.method.as_str(),
                                "remove" | "contains" | "get" | "get_or"
                            )
                        }
                        B::Option | B::Result => {
                            matches!(data.method.as_str(), "unwrap_or" | "expect")
                        }
                        _ => false,
                    }
                }),
            _ => false,
        };
        let builtin_reader = local_storage
            || matches!(&expr.kind, ExprKind::Call {data} if matches!(data.callee.as_str(),"Some"|"Ok"|"Err") && self.prelude_variant_name_is_unshadowed(&data.callee))
            || matches!(&expr.kind,ExprKind::StaticCall{data} if self.symbols.lookup_enum(&data.class).is_some())
            || self.output_function(expr).is_some()
            || matches!(&expr.kind, ExprKind::Call { data }
            if data.callee == "format" && !self.generics.functions.contains_key(&data.callee)
                && self.symbols.lookup_var(&data.callee).is_none()
                && self.symbols.lookup_func(&data.callee).is_none());
        if let Some(args) = args {
            let modeled_array = self.modeled_array_mutator(expr).is_some();
            let effect = if builtin_reader || modeled_array {
                None
            } else {
                self.array_expression_effect(expr, &access)
            };
            let ordered_effects = effect.is_some_and(|e| e.order.is_some());
            // A stable local closure supplies its own body checks, either
            // immediately or through the shared ordered call dispatcher.
            let local_closure = matches!(&expr.kind,ExprKind::Call{data} if self.symbols.lookup_var(&data.callee).is_some_and(|var|access.lambda_results.contains_key(&var.declaration_span)));
            let summary_reads = ordered_effects
                || builtin_reader
                || local_closure
                || effect.is_some_and(|e| !e.unknown && e.write.is_none());
            // A free helper has no separate receiver. Carry its field-write
            // witness (including implicit display calls) to the argument.
            self.record_array_arguments(
                &mut access,
                args,
                array_method || initializer.is_some() || summary_reads,
                effect,
                expr.span(),
            );
            let receiver = if let ExprKind::MethodCall { data } = &expr.kind {
                Some(data.object.id())
            } else {
                None
            };
            // Explicit builtin models neither replace borrowed argument
            // bindings nor retain them. Their callback and element effects
            // were recorded at the operation itself.
            if !modeled_array {
                self.record_array_replacements(
                    &mut access,
                    args,
                    expr.span(),
                    effect,
                    receiver,
                    expr.id(),
                );
            }
        }
        self.local.array_access = access;
    }

    /// `super.init(...)` runs the base constructor on `self`, so its arguments
    /// follow the same summary as `new Base(...)`, and what the base retains
    /// becomes reachable through the inherited fields of `self`.
    pub(super) fn check_array_super_arguments(
        &mut self,
        base: &crate::semantic::symbols::ClassInfo,
        args: &[CallArg],
        span: Span,
    ) {
        let mut access = std::mem::take(&mut self.local.array_access);
        let effect = base
            .constructor
            .as_ref()
            .and_then(|init| self.array_call_effect(init.declaration_span));
        // A memberwise base only stores its arguments into the new fields.
        let reads = match effect {
            Some(e) => e.order.is_some() || !e.unknown && e.write.is_none(),
            None => base.constructor.is_none(),
        };
        self.record_array_arguments(&mut access, args, reads, effect, span);
        let result = ExprId::fresh();
        self.record_array_replacements(&mut access, args, span, effect, None, result);
        if access.active
            && let Some(this) = self.symbols.lookup_var("self")
        {
            Self::construct(&mut access, Some(base), effect, args, result, span);
            let receiver = ExprId::fresh();
            access.read(receiver, this.declaration_span);
            for (name, ty) in &base.instance_field_order {
                if !self.storage_independent(ty, &mut access.independent) {
                    let role = Role::Field(name.clone());
                    let value = ExprId::fresh();
                    access.select(result, value, role.clone());
                    access.store_role(value, receiver, role);
                }
            }
        }
        self.local.array_access = access;
    }

    /// Bind the object a constructor call yields: its summary when that is
    /// exact, else its memberwise fields, else unknown contents.
    fn construct(
        access: &mut Access,
        class: Option<&crate::semantic::symbols::ClassInfo>,
        effect: Option<&crate::semantic::array_method_effects::Effect>,
        args: &[CallArg],
        result: ExprId,
        span: Span,
    ) {
        if let Some(effect) = effect {
            let actuals: Vec<_> = args.iter().map(|a| a.expr.id()).collect();
            if access.apply_result(effect, &actuals, result, span) {
                return;
            }
        }
        let site = access.node(Key::Value(result));
        access.nodes[site].site = true;
        let fields = class.filter(|c| c.constructor.is_none() && c.base_class.is_none());
        if fields.is_none() {
            access.opaque_child(result, effect.is_some_and(|e| e.may_external));
            access.unknown_contents(result, args.iter().map(|a| a.expr.id()));
        }
        for (i, arg) in args.iter().enumerate() {
            let role = fields
                .and_then(|c| c.instance_field_order.get(i))
                .map_or(Role::Any, |(n, _)| Role::Field(n.clone()));
            access.store_role(arg.expr.id(), result, role);
        }
    }

    fn array_receiver_type(&self, expression: ExprId) -> Option<&Type> {
        let ty = self.expr_types.get(&expression)?;
        if matches!(ty, Type::Named(name) if is_self_type_name(name)) {
            self.local.self_interface.as_ref().or(Some(ty))
        } else {
            Some(ty)
        }
    }

    fn array_expression_effect(
        &self,
        expr: &Expr,
        access: &Access,
    ) -> Option<&crate::semantic::array_method_effects::Effect> {
        let span = match &expr.kind {
            ExprKind::New { .. } => {
                self.array_constructor_class(expr)?
                    .constructor
                    .as_ref()?
                    .declaration_span
            }
            ExprKind::Call { data } => {
                if let Some(var) = self.symbols.lookup_var(&data.callee) {
                    let Callback::Named(span) = access.callbacks.get(&var.declaration_span)? else {
                        return None;
                    };
                    *span
                } else {
                    self.symbols
                        .lookup_func(&data.callee)
                        .map(|f| f.declaration_span)
                        .or_else(|| self.generics.functions.get(&data.callee).map(|f| f.span))?
                }
            }
            ExprKind::StaticCall { data } => {
                if let Some(f) = self
                    .generics
                    .functions
                    .get(&QualifiedName::join(&data.class, &data.method))
                {
                    f.span
                } else if let Some(f) = self.symbols.lookup_module_func(&data.class, &data.method) {
                    f.declaration_span
                } else {
                    let owner = self.resolve_static_call_class_quiet(&data.class)?;
                    self.lookup_method_in_hierarchy(&owner, &data.method)?
                        .1
                        .declaration_span
                }
            }
            ExprKind::MethodCall { data } => {
                let ty = self.array_receiver_type(data.object.id())?;
                let (Type::Named(owner) | Type::Generic(owner, _)) = ty else {
                    return None;
                };
                let method = data
                    .method
                    .kind()
                    .replacement()
                    .filter(|_| !self.type_declares_method(ty, data.method.as_str()))
                    .map_or(data.method.as_str(), |(name, _)| name);
                if let Some(interface) = self.symbols.lookup_interface(owner) {
                    interface.methods.get(method)?.declaration_span
                } else {
                    self.lookup_method_in_hierarchy(owner, method)?
                        .1
                        .declaration_span
                }
            }
            _ => return None,
        };
        self.array_call_effect(span)
    }

    fn array_constructor_class(&self, expr: &Expr) -> Option<&crate::semantic::symbols::ClassInfo> {
        let ExprKind::New { data } = &expr.kind else {
            return None;
        };
        let owner = self
            .generics
            .objects
            .get(&expr.id())
            .map(String::as_str)
            .unwrap_or(&data.class_name);
        self.symbols.lookup_class(owner)
    }

    fn array_call_effect(
        &self,
        span: Span,
    ) -> Option<&crate::semantic::array_method_effects::Effect> {
        self.journal_array_effect(span);
        self.array_evidence.read(
            span,
            self.local.array_reader.map(|reader| reader.anchor.key),
        )
    }

    /// A recorded precheck depends on every effect that shaped it.
    fn journal_array_effect(&self, span: Span) {
        if self.symbols.journal.is_active() {
            let effect = self.array_evidence.get(span);
            self.symbols.journal.read_method(span, effect);
        }
    }

    /// Whether the solver knows the declaration, whatever its effect is. The
    /// declaration set changes only when the whole program is checked again.
    fn declares_array_effect(&self, span: Span) -> bool {
        self.array_evidence.declares(span)
    }

    fn lambda_non_rebinding(&self, access: &Access, id: ExprId) -> bool {
        let Some(span) = access.lambda_spans.get(&id) else {
            return false;
        };
        let Some((verdict, owners)) = self
            .array_evidence
            .non_rebinding(*span, self.local.array_reader.as_ref())
        else {
            return false;
        };
        for &owner in owners {
            self.journal_array_effect(owner);
        }
        verdict
    }

    fn record_array_arguments(
        &self,
        access: &mut Access,
        args: &[CallArg],
        array_storage: bool,
        effect: Option<&crate::semantic::array_method_effects::Effect>,
        span: Span,
    ) {
        if !access.active {
            return;
        }
        for (i, arg) in args.iter().enumerate() {
            if matches!(
                arg.mode,
                CallArgMode::Reference {
                    mut_span: Some(_),
                    ..
                }
            ) {
                access.argument_operations.insert(arg.span, span);
            }
            if let Some(e) = effect {
                access.require_store(arg.expr.id(), span, e, i);
            }
            if self.local.sending_args.contains(&arg.expr.id()) {
                access.require_deep_access(arg.expr.id(), arg.span, AccessReason::Transfer(None));
            }
            if self.expr_types.get(&arg.expr.id()).is_some_and(|ty| {
                let abstract_parameter = super::generics::mentions(ty, |name| {
                    self.local.declared_type_params.contains(name)
                });
                !array_storage && !abstract_parameter && array_element(ty).is_none()
            }) {
                access.check_argument(arg.expr.id(), span, effect, i);
            }
        }
    }

    fn record_array_replacements(
        &self,
        access: &mut Access,
        args: &[CallArg],
        span: Span,
        effect: Option<&crate::semantic::array_method_effects::Effect>,
        receiver: Option<ExprId>,
        result: ExprId,
    ) {
        if !access.active {
            return;
        }
        let outputs: Vec<_> =
            args.iter()
                .enumerate()
                .filter(|(_, arg)| {
                    self.reference_arg_modes
                        .get(&arg.expr.id())
                        .is_some_and(|mode| mode.mutable)
                        && self.expr_types.get(&arg.expr.id()).is_some_and(|ty| {
                            !self.storage_independent(ty, &mut access.independent)
                        })
                })
                .collect();
        if outputs.is_empty()
            && effect.is_none_or(|e| e.installations.is_empty() && e.order.is_none())
        {
            return;
        }
        let actuals: Vec<_> = args.iter().map(|a| a.expr.id()).chain(receiver).collect();
        if let Some(e) = effect
            && !access.applications.contains(&result)
        {
            access.apply_stores(e, &actuals, result, span);
        }
        if outputs.is_empty() {
            return;
        }
        // A single shared input node avoids multiplying arguments by outputs.
        // A complete callback plan replays indirect stores with the actual
        // callable. Its conservative invocation flag is not evidence that
        // every mutable argument is replaced by every other input.
        let known = effect.filter(|e| !e.unknown || e.order.is_some());
        if known.is_none() && access.non_rebinding_calls.contains(&result) {
            return;
        }
        if known.is_none() {
            if let Some(id) = receiver {
                access.edge(Key::Value(id), Key::CallInputs(span));
            }
            for arg in args {
                access.edge(Key::Value(arg.expr.id()), Key::CallInputs(span));
            }
        }
        for (i, arg) in outputs {
            if let Some(e) = known {
                let Some(values) = e.replacements.get(&i) else {
                    continue;
                };
                // The place now holds the summarized value. A later store
                // into it is checked like any other store into that value:
                // the place itself belongs to the caller, so its contents
                // carry no separate writable obligation (which would report
                // the same write witness a second time).
                let replacement = ExprId::fresh();
                access.alias(replacement, arg.expr.id());
                for summary in values {
                    if !access.instantiate_output(summary, &actuals, result, replacement) {
                        for &input in &actuals {
                            access.alias(input, arg.expr.id());
                        }
                    }
                }
            } else {
                // An unsummarized callee may also retain the new value, for
                // example in static storage, so it outlives this call.
                let replacement = ExprId::fresh();
                let id = access.node(Key::Value(replacement));
                access.note_producer(id);
                access.nodes[id].external = true;
                access.alias(replacement, arg.expr.id());
                access.edge(Key::CallInputs(span), Key::Value(arg.expr.id()));
            }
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

    // The caller has already evaluated the operand. Only the Err edge
    // invokes Into, with the selected error as its single receiver.
    fn propagate_error(&self, access: &mut Access, source: ExprId, span: Span, error: &Type) {
        use builtin_types::BuiltinTypeId as B;
        let role = Role::Payload("Err".into(), 0);
        let conversion = builtin_types::binary_args(&self.local.current_return_type, B::Result)
            .is_some_and(|(_, target)| {
                *target != Type::Void
                    && !self.same_type_identity(error, target)
                    && self.err_converts_via_into(error, target)
            });
        let output = access.lambda_outputs.last().copied();
        if !conversion {
            if let Some(output) = output {
                access.route(source, output, vec![role.clone()], vec![role]);
            }
            return;
        }
        let input = ExprId::fresh();
        let result = ExprId::fresh();
        access.select(source, input, role.clone());
        let effect = match error {
            Type::Named(owner) => self
                .lookup_method_in_hierarchy(owner, "into")
                .and_then(|(_, method)| self.array_call_effect(method.declaration_span)),
            _ => None,
        };
        if effect
            .and_then(|e| e.order.as_ref())
            .is_none_or(|plan| plan.entry_panic)
        {
            access.boundary(Boundary::Panic);
        }
        if let Some(e) = effect {
            access.require_store(input, span, e, 0);
            access.apply_stores(e, &[input], result, span);
        }
        if effect.is_none_or(|e| e.unknown || e.write.is_some()) {
            let reason = effect
                .and_then(|e| e.write.as_ref())
                .map_or(AccessReason::UnprovenCall, |(name, at)| {
                    AccessReason::MethodWrite(name.clone(), *at)
                });
            access.require_write(input, span, reason, effect, 0);
        }
        if let Some(output) = output {
            if !effect.is_some_and(|e| access.apply_result(e, &[input], result, span)) {
                access.opaque_result(result, &[input]);
            }
            access.store_role(result, output, role);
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
        if matches!(
            expr.kind,
            ExprKind::ArrayLiteral { .. }
                | ExprKind::StaticCall { .. }
                | ExprKind::ObjectLiteral { .. }
        ) {
            let site = access.node(result);
            access.nodes[site].site = true;
        }
        let mut inputs = Vec::new();
        match &expr.kind {
            ExprKind::Var { name } => {
                if aliases && let Some(info) = self.symbols.lookup_var(name) {
                    if self.local.in_constructor && name == "self" {
                        let id = access.node(Key::Binding(info.declaration_span));
                        access.nodes[id].site = true;
                    }
                    access.read(expr.id(), info.declaration_span);
                }
            }
            // Static reads are recorded with the resolved declaration identity.
            ExprKind::StaticField { .. } => {}
            ExprKind::Index { array, .. } => {
                if aliases {
                    access.select(array.id(), expr.id(), Role::Element);
                }
            }
            ExprKind::FieldAccess { object, field, .. } => {
                if aliases {
                    access.select(object.id(), expr.id(), Role::Field(field.clone()));
                }
            }
            ExprKind::TryPropagate { expr: source } => {
                let role = if let Some((_, error)) =
                    self.expr_types.get(&source.id()).and_then(|t| {
                        builtin_types::binary_args(t, builtin_types::BuiltinTypeId::Result)
                    }) {
                    self.propagate_error(access, source.id(), expr.span(), error);
                    Role::Payload("Ok".into(), 0)
                } else {
                    some()
                };
                Action::propagation_exit(&mut access.events);
                if aliases {
                    access.select(source.id(), expr.id(), role);
                }
            }
            ExprKind::ArrayLiteral { elements } => {
                for element in elements {
                    access.store_role(element.id(), expr.id(), Role::Element);
                }
            }
            ExprKind::ObjectLiteral { data } => {
                for field in &data.fields {
                    access.store_role(field.value.id(), expr.id(), Role::Field(field.name.clone()));
                }
            }
            ExprKind::Ternary { data } => inputs.extend([data.then_expr.id(), data.else_expr.id()]),
            ExprKind::Match { data } => {
                for arm in &data.arms {
                    match &arm.body {
                        MatchBody::Expr(value) => inputs.push(value.id()),
                        MatchBody::Block(b) => {
                            if let Some(Stmt::Expr(tail)) = b.stmts.last() {
                                inputs.push(tail.expr.id());
                            }
                        }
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
                        access.capture_slot(info.declaration_span, expr.id());
                    }
                }
                for capture in self.lambda_captures.get(&expr.id()).into_iter().flatten() {
                    access.capture_slot(capture.declaration_span, expr.id());
                }
            }
            ExprKind::Call { data } => {
                if matches!(data.callee.as_str(), "Some" | "Ok" | "Err")
                    && self.prelude_variant_name_is_unshadowed(&data.callee)
                {
                    for (i, arg) in data.args.iter().enumerate() {
                        access.store_role(
                            arg.expr.id(),
                            expr.id(),
                            Role::Payload(data.callee.clone(), i),
                        );
                    }
                    return;
                }
                if let Some(info) = self.symbols.lookup_var(&data.callee) {
                    if let Some(&body) = access.lambda_results.get(&info.declaration_span) {
                        let args: Vec<_> = data.args.iter().map(|a| a.expr.id()).collect();
                        let canonical = access.forwarded.get(&body).copied().unwrap_or(body);
                        if access
                            .templates
                            .get(&canonical)
                            .is_some_and(|t| t.forwarded.is_some())
                        {
                            self.invoke_target(
                                access,
                                Callback::Lambda(body, None),
                                (&args, &[]),
                                expr.id(),
                                expr.span(),
                            );
                        } else {
                            // Keep a call edge until the shared ordered dispatcher
                            // instantiates this body. Eager expansion duplicates a
                            // nested writer's whole body at every lexical call.
                            if self.lambda_non_rebinding(access, body) {
                                access.non_rebinding_calls.insert(expr.id());
                            }
                            let target = ExprId::fresh();
                            access.read(target, info.declaration_span);
                            access.schedule(target, args.into_iter(), expr.id(), expr.span());
                            if access.lambda_starts.is_empty() {
                                // This immutable lexical binding already has
                                // an exact callable identity. Keep dispatch
                                // deferred, but do not rediscover that identity
                                // by solving the entire storage graph.
                                access
                                    .calls
                                    .last_mut()
                                    .expect("scheduled call")
                                    .lexical_target =
                                    access.callbacks.get(&info.declaration_span).copied();
                            }
                        }
                        return;
                    }
                    if aliases {
                        access.read(expr.id(), info.declaration_span);
                        access.edge(Key::BindingContents(info.declaration_span), result);
                    }
                }
                inputs.extend(data.args.iter().map(|a| a.expr.id()));
            }
            ExprKind::StaticCall { data } => {
                use crate::semantic::builtin_constructors::BuiltinConstructor;
                if self.symbols.lookup_enum(&data.class).is_some() {
                    for (i, arg) in data.args.iter().enumerate() {
                        access.store_role(
                            arg.expr.id(),
                            expr.id(),
                            Role::Payload(data.method.clone(), i),
                        );
                    }
                    return;
                }
                let owner = self.resolve_static_call_class_quiet(&data.class);
                let builtin = owner
                    .as_deref()
                    .and_then(builtin_types::BuiltinTypeId::from_name);
                let constructor = BuiltinConstructor::lookup(builtin, &data.method);
                if constructor.is_some_and(BuiltinConstructor::transfers) {
                    for arg in &data.args {
                        access.require_deep_access(
                            arg.expr.id(),
                            arg.span,
                            AccessReason::Transfer(None),
                        );
                    }
                }
                if constructor.is_some_and(BuiltinConstructor::scheduler_lock)
                    && let [arg] = data.args.as_slice()
                {
                    access.store_role(arg.expr.id(), expr.id(), Role::cell());
                    return;
                }
                if let Some(value) = initializer.and_then(|index| data.args.get(index)) {
                    access.store_role(value.expr.id(), expr.id(), Role::Element);
                } else {
                    inputs.extend(data.args.iter().map(|a| a.expr.id()));
                }
            }
            ExprKind::New { data } => Self::construct(
                access,
                self.array_constructor_class(expr),
                self.array_expression_effect(expr, access),
                &data.args,
                expr.id(),
                expr.span(),
            ),
            ExprKind::MethodCall { data } => {
                self.record_array_method(access, expr, data, aliases, &mut inputs)
            }
            _ => {}
        }
        if aliases {
            self.record_result_aliases(access, expr, inputs, output);
        }
    }

    fn record_result_aliases(
        &self,
        access: &mut Access,
        expr: &Expr,
        inputs: Vec<ExprId>,
        output: &Type,
    ) {
        if let ExprKind::MethodCall { data } = &expr.kind
            && self.array_receiver_type(data.object.id()).is_some_and(
                |ty| matches!(ty, Type::Named(n) if self.local.declared_type_params.contains(n)),
            )
        {
            return;
        }
        let result = Key::Value(expr.id());
        let map = builtin_types::binary_args(output, builtin_types::BuiltinTypeId::Map);
        let immutable_map = map.is_some_and(|(k, v)| {
            self.storage_independent(k, &mut access.independent)
                && self.storage_independent(v, &mut access.independent)
        });
        let element = array_element(output);
        let effect = self.array_expression_effect(expr, access);
        if let Some(effect) = effect {
            if access.apply_result(effect, &inputs, expr.id(), expr.span()) {
                return;
            }
            if effect.fresh_container
                && (map.is_some()
                    || element.is_some()
                    || builtin_types::is(output, builtin_types::BuiltinTypeId::Option))
            {
                if !immutable_map
                    && !element
                        .is_some_and(|t| self.storage_independent(t, &mut access.independent))
                    && !effect
                        .payload_parameters
                        .as_ref()
                        .is_some_and(Vec::is_empty)
                {
                    access.unknown_contents(expr.id(), inputs.into_iter());
                }
                access.opaque_child(expr.id(), effect.may_external);
                let site = access.node(result);
                access.nodes[site].site = true;
                return;
            }
        }
        // An opaque producer may return new storage, an actual, or a
        // descendant of an actual. One wildcard site models its unknown
        // shape at every depth. Close selections over the input sites too,
        // so a later store through a returned child reaches its original.
        let opaque = matches!(expr.kind, ExprKind::Call { .. })
            || matches!(&expr.kind,ExprKind::MethodCall{data} if inputs.last()==Some(&data.object.id()))
            || matches!(&expr.kind,ExprKind::StaticCall{..} if effect.is_some());
        if opaque {
            if effect.is_some_and(|e| e.may_external)
                || matches!(&expr.kind, ExprKind::Call {data} if effect.is_none() && self.symbols.lookup_var(&data.callee).is_some())
            {
                let site = access.node(result);
                access.note_producer(site);
                access.nodes[site].external = true;
            }
            access.opaque_result(expr.id(), &inputs);
        }
        for input in inputs {
            if !(immutable_map
                && self
                    .expr_types
                    .get(&input)
                    .and_then(array_element)
                    .is_some_and(|element| {
                        self.storage_independent(element, &mut access.independent)
                    }))
            {
                access.alias(input, expr.id());
                if matches!(
                    expr.kind,
                    ExprKind::Call { .. }
                        | ExprKind::StaticCall { .. }
                        | ExprKind::MethodCall { .. }
                ) {
                    let from = access.node(Key::Value(input));
                    let to = access.node(result);
                    access.note_producer(to);
                    access.deep.push((from, to));
                }
            }
        }
    }

    fn callback(&self, access: &Access, expr: &Expr) -> Option<Callback> {
        match &expr.kind {
            ExprKind::Var { name } => {
                if let Some(var) = self.symbols.lookup_var(name) {
                    access.callbacks.get(&var.declaration_span).cloned()
                } else {
                    self.symbols
                        .lookup_func(name)
                        .map(|f| Callback::Named(f.declaration_span))
                }
            }
            ExprKind::Lambda { .. } => Some(Callback::Lambda(expr.id(), None)),
            _ => None,
        }
    }
    pub(super) fn begin_array_lambda(&mut self, expression: Expr<&LambdaExpr>) -> [usize; 8] {
        let lambda = expression.kind;
        let mut parameters = !lambda.params.is_empty();
        if let Some((verdict, owners)) = self
            .array_evidence
            .obligation_free(expression.span, self.local.array_reader.as_ref())
        {
            // Every contributing context is a retained semantic dependency,
            // including a negative verdict that prevents pruning.
            for &owner in owners {
                self.journal_array_effect(owner);
            }
            #[cfg(test)]
            let verdict = verdict && !WITHOUT_LAMBDA_DEMAND.get();
            if verdict {
                // The same proof that removes formal origins also removes
                // their standalone declaration checks. Actual invocations
                // still instantiate and check the body at their call sites.
                parameters = false;
                self.local
                    .array_access
                    .irrelevant_parameters
                    .extend(lambda.params.iter().map(|param| param.span));
            }
        }
        let forward =
            crate::semantic::array_method_effects::returns::forwarded_closure(lambda, |n| {
                self.symbols
                    .lookup_var(n)
                    .and_then(|v| {
                        self.local
                            .array_access
                            .lambda_results
                            .get(&v.declaration_span)
                    })
                    .copied()
            });
        self.local.array_access.begin_lambda(forward, parameters)
    }
    pub(super) fn finish_array_lambda(
        &mut self,
        lambda: Expr<&LambdaExpr>,
        ty: &Type,
        start: [usize; 8],
    ) {
        let mut access = std::mem::take(&mut self.local.array_access);
        let (parameter_types, independent_result) = match ty {
            Type::Fn(params, result, _) | Type::Closure(params, result, _) => (
                params.as_slice(),
                self.storage_independent(result, &mut access.independent),
            ),
            _ => (&[][..], false),
        };
        access.finish_lambda(lambda, parameter_types, independent_result, start);
        self.local.array_access = access;
    }
    pub(super) fn bind_array_local(&mut self, s: &LetStmt) {
        // An immutable alias of a closed callable denotes its original
        // binding even before a nested parameter enables access checks.
        // Reuse the node so declaration checks and invocation remapping
        // see the same targets, without copying a set for every alias.
        // Aliasing a declared callable input needs its targets now.
        if let ExprKind::Var { name } = &s.init.kind
            && let Some(var) = self.symbols.lookup_var(name)
            && var.is_param
            && let Some((_, params)) = &self.local.array_access.pending_inputs
            && params
                .iter()
                .any(|&(span, _, _)| span == var.declaration_span)
        {
            self.bind_pending_inputs();
        }
        let access = &mut self.local.array_access;
        if !s.mutable
            && let ExprKind::Var { name } = &s.init.kind
            && let Some(var) = self.symbols.lookup_var(name)
            && !var.mutable
            && let Some(&id) = access.keys.get(&Key::Binding(var.declaration_span))
            && access.nodes[id].closed_targets
            && !access.nodes[id].site
        {
            access.keys.insert(Key::Binding(s.span), id);
            return;
        }
        if s.mutable
            && self.local.array_access.active
            && matches!(
                self.expr_types.get(&s.init.id()),
                Some(Type::Fn(..) | Type::Closure(..))
            )
        {
            let cell = ExprId::fresh();
            let access = &mut self.local.array_access;
            let id = access.node(Key::Value(cell));
            access.nodes[id].site = true;
            access.cells.insert(s.span, cell);
        }
        if !s.mutable
            && (self.local.array_access.active || matches!(s.init.kind, ExprKind::Var { .. }))
            && let Some(callback) = self.callback(&self.local.array_access, &s.init)
        {
            if let ExprKind::Lambda { .. } = &s.init.kind {
                let template = self
                    .local
                    .array_access
                    .forwarded
                    .get(&s.init.id())
                    .copied()
                    .unwrap_or(s.init.id());
                self.local
                    .array_access
                    .lambda_results
                    .insert(s.span, template);
            }
            if let ExprKind::Var { name } = &s.init.kind
                && let Some(var) = self.symbols.lookup_var(name)
                && let Some(&id) = self
                    .local
                    .array_access
                    .lambda_results
                    .get(&var.declaration_span)
            {
                self.local.array_access.lambda_results.insert(s.span, id);
            }
            self.local.array_access.callbacks.insert(s.span, callback);
        }
        self.local.array_access.bind(s.init.id(), s.span);
    }
    fn check_comparator(&self, access: &mut Access, source: ExprId, arg: &CallArg) {
        // Both formals see the same element set. The callable itself
        // carries its environment and is read at this execution point.
        let item = ExprId::fresh();
        access.repeat();
        access.select(source, item, Role::Element);
        access.schedule(
            arg.expr.id(),
            [item, item].into_iter(),
            ExprId::fresh(),
            arg.span,
        );
        access.done();
    }
    fn record_map_mutation(
        access: &mut Access,
        expr: &Expr,
        data: &MethodCallExpr,
        aliases: bool,
        receiver: Option<&Type>,
        name: &str,
    ) -> bool {
        if matches!(name, "remove" | "increment")
            && receiver.is_some_and(|ty| builtin_types::is(ty, builtin_types::BuiltinTypeId::Map))
        {
            access.require_access(
                data.object.id(),
                expr.span(),
                AccessReason::MutatingMethod(if name == "remove" {
                    "remove"
                } else {
                    "increment"
                }),
            );
            if aliases && name == "remove" {
                access.route(data.object.id(), expr.id(), vec![Role::Value], vec![some()]);
            }
            return true;
        }
        if receiver.is_some_and(|ty| map_insert(ty, name)) {
            access.require_access(
                data.object.id(),
                expr.span(),
                AccessReason::MutatingMethod("insert"),
            );
            for (arg, role) in data.args.iter().zip([Role::Key, Role::Value]) {
                access.checked_store(arg.expr.id(), data.object.id(), expr.span(), role);
            }
            if aliases {
                access.route(data.object.id(), expr.id(), vec![Role::Value], vec![some()]);
            }
            return true;
        }
        false
    }

    // A blocking cell is a replaceable slot, like a lock's protected value:
    // reading hands out the current value and replacing it publishes the
    // argument into the cell. Neither is an opaque call.
    fn record_cell_access(
        &self,
        access: &mut Access,
        expr: &Expr,
        data: &MethodCallExpr,
        aliases: bool,
    ) -> bool {
        let Some(role) = self
            .builtin_calls
            .candidate(&expr.id())
            .and_then(|id| id.synchronized_projection())
        else {
            return false;
        };
        if aliases {
            access.select(data.object.id(), expr.id(), role);
        }
        true
    }

    fn record_fallback_access(
        access: &mut Access,
        receiver: Option<&Type>,
        data: &MethodCallExpr,
        to: ExprId,
    ) {
        let from = data.object.id();
        let map = receiver.is_some_and(|ty| {
            builtin_types::resolve(ty).is_some_and(|r| {
                matches!(
                    r.id,
                    builtin_types::BuiltinTypeId::Map | builtin_types::BuiltinTypeId::FrozenMap
                )
            })
        });
        let role = if map {
            Role::Value
        } else if receiver
            .is_some_and(|ty| builtin_types::is(ty, builtin_types::BuiltinTypeId::Result))
        {
            Role::Payload("Ok".into(), 0)
        } else {
            some()
        };
        access.select(from, to, role);
        if let Some(fallback) = data.args.get(usize::from(map)) {
            access.alias(fallback.expr.id(), to);
        }
    }

    fn intrinsic_storage_reader(&self, expr: &Expr) -> bool {
        self.builtin_calls
            .candidate(&expr.id())
            .is_some_and(|intrinsic| {
                intrinsic.storage_effect().0 == crate::semantic::intrinsics::IntrinsicWrite::None
            })
    }

    fn modeled_array_mutator(&self, expr: &Expr) -> Option<&'static str> {
        let ExprKind::MethodCall { data } = &expr.kind else {
            return None;
        };
        let ty = self.expr_types.get(&data.object.id())?;
        crate::semantic::array_method_effects::builtin_array_mutator(
            &self.declaration_type_key(ty),
            data.method.as_str(),
        )
    }

    fn record_reader_result(
        access: &mut Access,
        receiver: Option<&Type>,
        data: &MethodCallExpr,
        name: &str,
        to: ExprId,
    ) {
        let from = data.object.id();
        match name {
            "keys" | "values" => access.route(
                from,
                to,
                vec![if name == "keys" {
                    Role::Key
                } else {
                    Role::Value
                }],
                vec![Role::Element],
            ),
            "entries" => {
                let pair = ExprId::fresh();
                access.store_role(pair, to, Role::Element);
                for (i, role) in [Role::Key, Role::Value].into_iter().enumerate() {
                    access.route(
                        from,
                        pair,
                        vec![role],
                        vec![Role::Payload("$tuple".into(), i)],
                    );
                }
            }
            "get" => access.route(from, to, vec![Role::Value], vec![some()]),
            "get_or" | "unwrap_or" => Self::record_fallback_access(access, receiver, data, to),
            "freeze" => {
                for role in [Role::Key, Role::Value] {
                    access.route(from, to, vec![role.clone()], vec![role]);
                }
            }
            "join" => access.alias(from, to),
            "join_result" => access.store_role(from, to, Role::Payload("Ok".into(), 0)),
            _ => {
                let role = if receiver
                    .is_some_and(|ty| builtin_types::is(ty, builtin_types::BuiltinTypeId::Result))
                {
                    Role::Payload(
                        if name == "unwrap_err" { "Err" } else { "Ok" }.to_owned(),
                        0,
                    )
                } else {
                    some()
                };
                access.select(from, to, role);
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
        let receiver = self.array_receiver_type(data.object.id());
        if self
            .builtin_calls
            .candidate(&expr.id())
            .is_some_and(|intrinsic| {
                !intrinsic.synchronized_access()
                    && intrinsic.storage_effect().0
                        != crate::semantic::intrinsics::IntrinsicWrite::None
            })
        {
            access.require_access(
                data.object.id(),
                expr.span(),
                AccessReason::MutableReference,
            );
        }
        // A bound method on a type parameter has no implementation at
        // declaration time. Like a callback call taking abstract arguments,
        // every instantiation checks the concrete method in its own body.
        if receiver.is_some_and(
            |ty| matches!(ty, Type::Named(n) if self.local.declared_type_params.contains(n)),
        ) {
            // Return provenance also depends on the selected implementation.
            // The concrete instantiation is checked with its actual body summary;
            // inventing an alias here rejects fresh results from generic factories.
            return;
        }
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
        if Self::record_map_mutation(access, expr, data, aliases, receiver, name) {
            return;
        }
        if self.record_cell_access(access, expr, data, aliases) {
            return;
        }
        if self
            .builtin_calls
            .candidate(&expr.id())
            .is_some_and(|i| i.synchronized_access())
        {
            if let Some((operand, role)) = self
                .builtin_calls
                .candidate(&expr.id())
                .and_then(|i| i.synchronized_storage())
                && let Some(arg) = data.args.get(operand)
            {
                access.require_deep_access(
                    arg.expr.id(),
                    expr.span(),
                    AccessReason::Transfer(None),
                );
                access.synchronized_stores.insert(access.stores.len());
                access.checked_store(arg.expr.id(), data.object.id(), expr.span(), role);
            }
            // Shared receiver operations keep their argument ownership checks.
            // Received values have external producers, not aliases of the handle.
            if aliases {
                let result = access.node(Key::Value(expr.id()));
                access.note_producer(result);
                access.nodes[result].external = true;
            }
            return;
        }
        if array.is_some()
            && name == "sort_by"
            && let [arg] = data.args.as_slice()
        {
            self.check_comparator(access, data.object.id(), arg);
        }
        let array_mutator = self.modeled_array_mutator(expr);
        let reader_builtin = receiver
            .is_some_and(|ty| crate::semantic::array_method_effects::builtin_reader(ty, name));
        let method_effect = self.array_expression_effect(expr, access);
        let intrinsic_string =
            name == "to_string" && receiver.and_then(builtin_types::resolve).is_some();
        // These resolved builtins have explicit receiver, element-store and
        // callback models below. A coarse source-body retention summary must
        // not turn rearrangement of a local container into publication.
        if array_mutator.is_none()
            && let Some(e) = method_effect
        {
            access.require_store(data.object.id(), expr.span(), e, data.args.len());
        }
        let receiver_unwritten = method_effect.is_some_and(|e| {
            !e.unknown
                && e.written_inputs
                    .as_ref()
                    .is_some_and(|indices| !indices.contains_key(&data.args.len()))
        });
        let intrinsic_read = self.intrinsic_storage_reader(expr);
        let read = receiver_unwritten
            || intrinsic_read
            || intrinsic_string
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
            if array.is_some() {
                let reason =
                    array_mutator.map_or(AccessReason::UnprovenCall, AccessReason::MutatingMethod);
                access.require_access(data.object.id(), expr.span(), reason);
            } else {
                access.require_write(
                    data.object.id(),
                    expr.span(),
                    if let Some((field, at)) = method_effect.and_then(|e| {
                        e.written_inputs
                            .as_ref()
                            .and_then(|w| w.get(&data.args.len()))
                            .or(e.write.as_ref())
                    }) {
                        AccessReason::MethodWrite(field.clone(), *at)
                    } else if receiver.is_some_and(|ty| {
                        matches!(ty, Type::Named(n) | Type::Generic(n, _)
                            if self.symbols.lookup_interface(n).is_some())
                    }) {
                        AccessReason::InterfaceDispatch(
                            method_effect
                                .and_then(|e| e.implementation.clone())
                                .unwrap_or_else(|| "unresolved implementation".to_owned()),
                        )
                    } else {
                        AccessReason::UnprovenCall
                    },
                    method_effect,
                    data.args.len(),
                );
            }
        }
        if aliases {
            let from = data.object.id();
            let to = expr.id();
            if array.is_some() && matches!(name, "slice" | "concat" | "freeze") {
                if array.is_some_and(|t| self.storage_independent(t, &mut access.independent)) {
                    return;
                }
                access.route(from, to, vec![Role::Element], vec![Role::Element]);
                if name == "concat"
                    && let Some(arg) = data.args.first()
                {
                    access.route(arg.expr.id(), to, vec![Role::Element], vec![Role::Element]);
                }
            } else if reader_builtin {
                Self::record_reader_result(access, receiver, data, name, to);
            } else if array.is_none() {
                inputs.extend(data.args.iter().map(|a| a.expr.id()));
                inputs.push(from);
            } else {
                access.project(from, to);
                inputs.extend(data.args.iter().map(|a| a.expr.id()));
            }
        }
        if !read
            && !method_effect
                .is_some_and(|e| e.order.is_some() || !e.unknown && e.written_inputs.is_some())
        {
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
                        if matches!(name, "push" | "fill" | "insert") {
                            access.write_storage(arg.expr.id(), data.object.id(), expr.span());
                        }
                    } else {
                        // No relational destination certificate exists for
                        // this fallback; never defer it as a known store.
                        access.require_deep_access(
                            arg.expr.id(),
                            expr.span(),
                            AccessReason::UnprovenCall,
                        );
                    }
                }
            }
        }
    }

    pub(super) fn check_array_access(&mut self) {
        if !self.local.array_access.lambda_outputs.is_empty() {
            return;
        }
        let mut access = std::mem::take(&mut self.local.array_access);
        self.expand_calls(&mut access);
        let transferred = std::mem::take(&mut access.reported_transfers);
        let non_array_origins = std::mem::take(&mut access.non_array_origins);
        for (span, origin, reason) in access.solve() {
            if !matches!(reason, AccessReason::Transfer(_)) || !transferred.contains(&span) {
                let mut diagnostic = reason.diagnostic(span, origin);
                if non_array_origins.contains(&origin)
                    && !matches!(reason, AccessReason::StaticWrite(_))
                {
                    diagnostic.message = diagnostic.message.replace("array argument", "parameter");
                    for label in &mut diagnostic.labels {
                        label.message = label
                            .message
                            .replace("array parameter", "parameter")
                            .replace("through the array", "through the parameter")
                            .replace("array data", "data");
                    }
                    diagnostic.helps = vec!["if modifying the caller's data is intended, declare the parameter as `&mut` (or the receiver as `&mut self`) and pass a mutable place with `&mut`; otherwise make an independent copy of the affected data".into()];
                }
                self.push(diagnostic);
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    static WITHOUT_LAMBDA_DEMAND: std::cell::Cell<bool> = const {std::cell::Cell::new(false)};
    static TEMPLATE_REQUESTS:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
    static TEMPLATE_COUNT:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
    static ACCESS_PEAK:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
    static CLOSURE_COPIES:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
    static INSTANTIATED_NODES:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
    static SYMBOLIC_STATES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static SYMBOLIC_EDGES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static SYMBOLIC_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PUBLICATION_EDGES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PUBLICATION_EDGE_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static EDGE_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static EXTERNAL_EDGE_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod identity_tests;
mod replay;
#[cfg(test)]
mod tests;
