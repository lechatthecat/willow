//! Array argument capabilities, solved once per lexical body. Edges carry one
//! read-only witness through aliases; cycles model assignments in loops without
//! repeated checking. This changes diagnostics only, never generated code.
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
    CallInputs(Span),
}

/// Why an operation needs a capability. Keep this on requirements, not graph
/// edges: alias propagation needs only one read-only origin, regardless of how
/// many operations consume it. Known method writes retain one field witness.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum AccessReason {
    MethodWrite(String, Span),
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
    Store,
    Transfer,
}

impl AccessReason {
    fn evidence_rank(&self) -> u8 {
        match self {
            Self::MethodWrite(..)
            | Self::ElementWrite
            | Self::CellWrite
            | Self::FieldWrite
            | Self::MutatingMethod(..)
            | Self::AggregateWrite(..)
            | Self::MutatingInterface(_) => 3,
            Self::MutableReference => 2,
            Self::Store | Self::Transfer => 1,
            Self::UnprovenCall | Self::InterfaceDispatch(_) => 0,
        }
    }

    fn diagnostic(&self, span: Span, origin: Span) -> Diagnostic {
        if let Self::MethodWrite(field, write) = self
            && let Some(method) = field.strip_prefix("Array::")
        {
            // A callee's builtin mutating method is the same certain write
            // as a direct call; keep the callee's operation as the witness.
            return TypeChecker::error_at(ErrorCode::E0301, "cannot mutate a read-only array argument", span, format!("this call mutates the array with `{method}`"))
                .with_label(Label::secondary(*write, format!("`{method}` is a mutating array method")))
                .with_label(Label::secondary(origin, "array parameter is read-only"))
                .with_help("use an independent array copy, or, if modifying the caller's array is intended, declare the parameter as `&mut` and pass a mutable place with `&mut`");
        }
        if let Self::AggregateWrite(write) = self {
            return TypeChecker::error_at(ErrorCode::E0301, "cannot mutate a read-only array argument", span, "this call mutates the array")
                .with_label(Label::secondary(*write, "the array is mutated here"))
                .with_label(Label::secondary(origin, "array parameter is read-only"))
                .with_help("use an independent array copy, or, if modifying the caller's array is intended, declare the parameter as `&mut` and pass a mutable place with `&mut`");
        }
        if let Self::MethodWrite(field, write) = self {
            return TypeChecker::error_at(ErrorCode::E0301, "cannot mutate an element of a read-only array argument", span, format!("this call writes field `{field}`"))
                .with_label(Label::secondary(*write, format!("field `{field}` is written here")))
                .with_label(Label::secondary(origin, "array parameter is read-only"))
                .with_help("if modifying the caller's data is intended, declare the array parameter as `&mut` and pass `&mut`; for read-only use, copy the affected objects or use FrozenArray with read-only methods");
        }
        let (message, label, help) = match self {
            Self::MethodWrite(..) | Self::AggregateWrite(_) => unreachable!(),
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
    // Callable inputs of the checked declaration, bound only once the
    // check activates. An inactive body never reads array method evidence,
    // so editing it cannot invalidate retained array effect inputs.
    pending_inputs: Option<(Span, Vec<ParameterInput>)>,
    repeats: usize,
    lambda_starts: Vec<LambdaStart>,
    events: Vec<Action>,
    deferred: Vec<Cleanup>,
    defer_mark: Option<(ExprId, [usize; 3])>,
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
    start: [usize; 3],
    end: [usize; 3],
    events: Vec<Action>,
}
impl Access {
    pub(super) fn cleanup_scope(&self) -> usize {
        self.deferred.len()
    }
    fn point(&self) -> [usize; 3] {
        [self.events.len(), self.stores.len(), self.required.len()]
    }
    pub(super) fn start_defer(&mut self, body: &DeferBody) -> [usize; 3] {
        let mark = self.point();
        if let Some(id) = super::recovery_loans::captured_call(body) {
            self.defer_mark = Some((id, mark));
        }
        mark
    }
    pub(super) fn finish_defer(&mut self, start: [usize; 3], recovers: bool) {
        let start = self.defer_mark.take().map_or(start, |(_, mark)| mark);
        let end = self.point();
        let events = Action::register(&mut self.events, start[0], recovers);
        self.deferred.push(Cleanup { start, end, events });
    }
    // Registration evaluates arguments once. Relocate only the operation
    // and its checks to the lexical exit, in reverse registration order.
    pub(super) fn leave_scope(&mut self, mark: usize) {
        while self.deferred.len() > mark {
            let body = self.deferred.pop().expect("registered cleanup");
            let offset = self.events.len() + 1 - body.start[0];

            for (_, _, _, p) in &mut self.required[body.start[2]..body.end[2]] {
                if let Some(point) = p {
                    *point += offset;
                }
            }
            Action::cleanup(&mut self.events, body.events);
        }
    }
    fn boundary(&mut self, b: Boundary) {
        // A nested closure may activate checking inside an open branch.
        match b {
            Boundary::While | Boundary::Repeat => self.repeats += 1,
            Boundary::Done => self.repeats -= 1,
            _ => {}
        }
        self.events.push(Action::Control(b));
    }
    pub(super) fn loop_jump(&mut self, exiting: bool) {
        self.boundary(if exiting {
            Boundary::Break
        } else {
            Boundary::Continue
        });
    }
    pub(super) fn fork(&mut self) {
        self.boundary(Boundary::Fork);
    }
    pub(super) fn arm(&mut self) {
        self.boundary(Boundary::Arm);
    }
    pub(super) fn join(&mut self) {
        self.boundary(Boundary::Join);
    }
    pub(super) fn while_head(&mut self) {
        self.boundary(Boundary::While);
    }
    pub(super) fn while_condition(&mut self) {
        self.boundary(Boundary::Test);
    }
    pub(super) fn repeat(&mut self) {
        self.boundary(Boundary::Repeat);
    }
    pub(super) fn done(&mut self) {
        self.boundary(Boundary::Done);
    }
    pub(super) fn guard(&mut self) {
        self.boundary(Boundary::Guard);
    }
    pub(super) fn lambda_exit(&mut self) {
        self.boundary(Boundary::Return);
    }
    pub(super) fn bind_join(&mut self, task: ExprId, span: Span, cancel_aware: bool) {
        if !self.active {
            return;
        }
        if cancel_aware {
            let wrapper = ExprId::fresh();
            self.store_role(task, wrapper, Role::Payload("Ok".into(), 0));
            self.bind(wrapper, span);
        } else {
            self.bind(task, span);
        }
    }
    pub(super) fn begin_lambda(&mut self, forward: Option<ExprId>, parameters: bool) -> [usize; 8] {
        self.fork();
        self.boundary(Boundary::Enter);
        self.lambda_starts.push(LambdaStart {
            first: self.nodes.len(),
            parameters,
        });
        self.lambda_outputs.push(ExprId::fresh());
        self.forwarding.push(forward);
        [
            self.nodes.len(),
            self.slots.len(),
            self.loads.len(),
            self.captures.len(),
            self.stores.len(),
            self.deep.len(),
            self.required.len(),
            self.events.len(),
        ]
    }

    pub(super) fn return_value(&mut self, value: ExprId) {
        if self.active
            && let Some(&root) = self.lambda_outputs.last()
        {
            self.alias(value, root);
        }
    }

    pub(super) fn finish_lambda(
        &mut self,
        lambda: Expr<&LambdaExpr>,
        parameter_types: &[Type],
        [n, s, l, c, w, d, r, e]: [usize; 8],
    ) {
        let end = self.events.len();
        self.boundary(Boundary::Leave);
        self.boundary(Boundary::Discard);
        self.lambda_starts.pop();
        let forward = self.forwarding.pop().flatten();
        let output = self.lambda_outputs.pop().expect("entered lambda");
        if !self.active {
            return;
        }
        // Contextually typed arguments can finish directly through the
        // callable checker without an ordinary expression visit.
        self.target(lambda.id, Callback::Lambda(lambda.id, None));
        self.lambda_spans.insert(lambda.id, lambda.span);
        let closure = self.node(Key::Value(lambda.id));
        let mut captured = HashSet::new();
        for &(_, from, to) in &self.captures[c..] {
            for child in [from, to] {
                if child < n && captured.insert(child) {
                    self.nodes[closure].site = true;
                    self.slots.push((closure, Role::Any, child));
                }
            }
        }
        for &(base, _, _) in &self.loads[l..] {
            if base < n && captured.insert(base) {
                self.nodes[closure].site = true;
                self.slots.push((closure, Role::Any, base));
            }
        }
        if let Some(id) = forward {
            self.forwarded.insert(lambda.id, id);
            return;
        }
        let body = match &lambda.kind.body {
            // Only create the join when an early return or a propagated
            // error already contributes a value to this lambda's output.
            LambdaBody::Expr(body) if self.keys.contains_key(&Key::Value(output)) => {
                self.alias(body.id(), output);
                output
            }
            LambdaBody::Expr(body) => body.id(),
            LambdaBody::Block(_) => output,
        };
        let root = self.node(Key::Value(body));
        let params = lambda
            .kind
            .params
            .iter()
            .map(|p| self.keys.get(&Key::Binding(p.span)).copied())
            .collect();
        #[cfg(test)]
        TEMPLATE_COUNT.set(TEMPLATE_COUNT.get() + 1);
        let mut capture_nodes: Vec<_> = captured.into_iter().collect();
        capture_nodes.sort_unstable();
        let mut template = Template {
            forwarded: None,
            may_panic: false,
            depth: self.lambda_starts.len() + 1,
            root,
            params,
            borrowed_params: if self.events[e..end]
                .iter()
                .any(|a| matches!(a, Action::Invoke(_)))
            {
                crate::semantic::array_method_effects::returns::borrowed_lambda_parameters(
                    &lambda.kind.params,
                    Some(parameter_types),
                )
            } else {
                Default::default()
            },
            capture_nodes,
            nodes: n..self.nodes.len(),
            events: e..end,
            slots: s..self.slots.len(),
            loads: l..self.loads.len(),
            captures: c..self.captures.len(),
            stores: w..self.stores.len(),
            deep: d..self.deep.len(),
            required: r..self.required.len(),
        };
        template.forwarded = self.template_inputs(&template);
        if template.forwarded.is_some() {
            let events = &self.events[template.events.clone()];
            if events
                .iter()
                .any(|a| matches!(a, Action::Control(Boundary::Panic)))
            {
                let flow = crate::semantic::array_method_effects::storage::Flow::build(
                    events.iter().map(|a| match a {
                        Action::Control(b) => Some(*b),
                        _ => None,
                    }),
                );
                let live = flow.reachable();
                template.may_panic = events.iter().enumerate().any(|(i, a)| {
                    matches!(a, Action::Control(Boundary::Panic))
                        && flow.points(i).any(|p| live[flow.at[p]])
                });
            }
        }
        self.templates.insert(lambda.id, template);
    }

    fn template_aliases(&self, template: &Template) -> TemplateResult {
        let mut incoming = HashMap::<usize, Vec<usize>>::new();
        for from in template.nodes.clone() {
            for &to in &self.nodes[from].users {
                if template.nodes.contains(&to) {
                    incoming.entry(to).or_default().push(from);
                }
            }
        }
        for &(depth, from, to) in &self.captures[template.captures.clone()] {
            if depth == template.depth {
                if !template.nodes.contains(&to) {
                    return TemplateResult::Unknown;
                }
                incoming.entry(to).or_default().push(from);
            }
        }
        let projected: HashSet<_> = self.loads[template.loads.clone()]
            .iter()
            .map(|(_, _, to)| *to)
            .collect();
        let params: HashSet<_> = template.params.iter().flatten().copied().collect();
        let mut seen = HashSet::new();
        let mut pending = vec![template.root];
        let mut result = Vec::new();
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                continue;
            }
            if params.contains(&id) || !template.nodes.contains(&id) {
                result.push(id);
            } else if projected.contains(&id) {
                return TemplateResult::Projection;
            } else {
                let node = &self.nodes[id];
                if node.site || node.origin.is_some() || node.external {
                    return TemplateResult::Unknown;
                }
                let Some(inputs) = incoming.get(&id) else {
                    return TemplateResult::Unknown;
                };
                pending.extend(inputs);
            }
        }
        result.sort_unstable();
        if result.is_empty() {
            TemplateResult::Unknown
        } else {
            TemplateResult::Inputs(result)
        }
    }

    fn template_inputs(&self, template: &Template) -> Option<Vec<usize>> {
        if !template.stores.is_empty()
            || !template.required.is_empty()
            || !template.deep.is_empty()
            || self.events[template.events.clone()].iter().any(|a| {
                matches!(a, Action::Control(Boundary::RegisterRecovery))
                    || !matches!(
                        a,
                        Action::Control(_) | Action::Load(_) | Action::Returned(..)
                    )
            })
        {
            return None;
        }
        match self.template_aliases(template) {
            TemplateResult::Inputs(inputs) => return Some(inputs),
            TemplateResult::Unknown => return None,
            TemplateResult::Projection => {}
        }
        let mut ids: HashMap<_, _> = template
            .nodes
            .clone()
            .enumerate()
            .map(|(i, n)| (n, i))
            .collect();
        for &(depth, from, to) in &self.captures[template.captures.clone()] {
            if depth == template.depth {
                if !template.nodes.contains(&to) {
                    return None;
                }
                let n = ids.len();
                ids.entry(from).or_insert(n);
            }
        }
        for &(from, _, _) in &self.loads[template.loads.clone()] {
            let n = ids.len();
            ids.entry(from).or_insert(n);
        }
        let unknown = ids.len();
        let mut graph = Storage::new(unknown + 1);
        graph.site(unknown);
        graph.store(unknown, Role::Any, unknown);
        let params: HashSet<_> = template.params.iter().flatten().copied().collect();
        let mut inputs = HashSet::new();
        let mut defined = HashSet::new();
        for (&id, &port) in &ids {
            if params.contains(&id) || !template.nodes.contains(&id) {
                inputs.insert(port);
                defined.insert(port);
                graph.site(port);
                graph.store(port, Role::Any, unknown);
            } else if self.nodes[id].site {
                defined.insert(port);
                graph.site(port);
            } else if self.nodes[id].external || self.nodes[id].origin.is_some() {
                graph.copy(unknown, port);
            }
            if template.nodes.contains(&id) {
                for to in &self.nodes[id].users {
                    if let Some(&out) = ids.get(to) {
                        defined.insert(out);
                        graph.copy(port, out);
                    }
                }
            }
        }
        for &(depth, from, to) in &self.captures[template.captures.clone()] {
            if depth == template.depth {
                defined.insert(ids[&to]);
                graph.copy(ids[&from], ids[&to]);
            }
        }
        for (base, role, child) in &self.slots[template.slots.clone()] {
            let value = ids.get(child).copied().unwrap_or(unknown);
            if let Some(&base) = ids.get(base) {
                graph.store(base, role.clone(), value);
            }
        }
        for (base, role, output) in &self.loads[template.loads.clone()] {
            defined.insert(ids[output]);
            graph.load(ids[base], role.clone(), ids[output]);
        }
        for port in 0..ids.len() {
            if !defined.contains(&port) {
                graph.copy(unknown, port);
            }
        }
        graph.solve();
        let result = graph.sites(ids[&template.root]);
        if result.is_empty() || !result.iter().all(|id| inputs.contains(id)) {
            return None;
        }
        let mut result: Vec<_> = ids
            .into_iter()
            .filter_map(|(id, port)| result.contains(&port).then_some(id))
            .collect();
        result.sort_unstable();
        Some(result)
    }

    fn invoke_forwarded(
        &mut self,
        template: &Template,
        parent: Option<usize>,
        args: &[ExprId],
        result: ExprId,
    ) -> bool {
        if let Some(inputs) = &template.forwarded {
            let parameters: HashMap<_, _> = template
                .params
                .iter()
                .enumerate()
                .filter_map(|(i, p)| p.map(|p| (p, i)))
                .collect();
            let output = self.node(Key::Value(result));
            for &input in inputs {
                let source = if let Some(i) = parameters.get(&input).copied() {
                    let Some(arg) = args.get(i) else {
                        continue;
                    };
                    self.node(Key::Value(*arg))
                } else {
                    let mut id = input;
                    let mut env = parent.map(|p| self.environments[p].as_ref());
                    while let Some(frame) = env {
                        if frame.locals.contains(&input) {
                            id = input + frame.offset;
                            break;
                        }
                        env = frame.parent.as_deref();
                    }
                    id
                };
                self.capture_read(source, output);
            }
            // Reads can unwind through the caller's registered cleanup.
            if template.may_panic {
                self.boundary(Boundary::Panic);
            }
            return true;
        }
        false
    }

    // Clone local equations per invocation. Preserve the lexical endpoint
    // of every incoming capture, even inside another closure's template.
    fn invoke(
        &mut self,
        body: ExprId,
        parent: Option<usize>,
        args: impl IntoIterator<Item = ExprId>,
        result: ExprId,
        call_span: Span,
    ) {
        #[cfg(test)]
        TEMPLATE_REQUESTS.set(TEMPLATE_REQUESTS.get() + 1);
        // A pure forwarder keeps a reference to the canonical template.
        // Its checked arms need no private copy of that template.
        if self.forwarding.last() == Some(&Some(body)) {
            return;
        }
        let Some(template) = self.templates.get(&body).cloned() else {
            self.alias(body, result);
            return;
        };
        let args: Vec<_> = args.into_iter().collect();
        if self.active_callable_loan.is_none()
            && self.invoke_forwarded(&template, parent, &args, result)
        {
            return;
        }
        #[cfg(test)]
        CLOSURE_COPIES.set(CLOSURE_COPIES.get() + template.nodes.len());
        let root = template.root;
        let output = self.node(Key::Value(result));
        let mut borrowed = HashMap::new();
        if let Some(origin) = self.active_callable_loan {
            for &capture in &template.capture_nodes {
                let mut actual = capture;
                let mut next = parent.map(|p| self.environments[p].as_ref());
                while let Some(env) = next {
                    if let Some(&id) = env.borrowed.get(&capture) {
                        actual = id;
                        break;
                    }
                    if env.locals.contains(&capture) {
                        actual = capture + env.offset;
                        break;
                    }
                    next = env.parent.as_deref();
                }
                let value = self.handle(actual);
                let view = self.borrow_callable_value(value, origin, true);
                borrowed.insert(capture, self.keys[&Key::Value(view)]);
            }
        }
        let offset = self.nodes.len() - template.nodes.start;
        let environment = self.environments.len();
        let frame = std::sync::Arc::new(Environment {
            parent: parent.map(|p| self.environments[p].clone()),
            locals: template.nodes.clone(),
            offset,
            borrowed,
        });
        self.environments.push(frame.clone());
        let map = |i| {
            let mut next = Some(frame.as_ref());
            while let Some(env) = next {
                if let Some(&value) = env.borrowed.get(&i) {
                    return value;
                }
                if env.locals.contains(&i) {
                    return i + env.offset;
                }
                next = env.parent.as_deref();
            }
            i
        };
        for i in template.nodes.clone() {
            self.inputs.remap(i, &map);
            let target = self.nodes[i].target.map(|cb| match cb {
                Callback::Lambda(id, _) => Callback::Lambda(id, Some(environment)),
                Callback::Bound(id) => {
                    let (plan, mut captures) = self.bound[id].clone();
                    for capture in &mut captures {
                        let mapped = map(self.keys[&Key::Value(*capture)]);
                        *capture = self.handle(mapped);
                    }
                    let id = self.bound.len();
                    self.bound.push((plan, captures));
                    Callback::Bound(id)
                }
                other => other,
            });
            let node = &self.nodes[i];
            let id = self.nodes.len();
            self.nodes.push(Node {
                target,
                produced: node.produced,
                symbolic: node.symbolic,
                callable_loan: node.callable_loan,
                site: node.site,
                closed_targets: node.closed_targets,
                repeated: node.repeated || self.repeats > 0,
                external: node.external,
                origin: node.origin,
                publication_origin: node.publication_origin,
                users: node
                    .users
                    .iter()
                    .copied()
                    .filter(|j| template.nodes.contains(j))
                    .map(map)
                    .collect(),
            });
            if let Some(log) = &mut self.links {
                log.extend(self.nodes[id].users.iter().map(|&to| (id, to)));
            }
        }
        for i in template.captures {
            let (depth, from, to) = self.captures[i];
            if depth != template.depth {
                continue;
            }
            if !template.nodes.contains(&to) {
                // Rebinding a captured scalar is a write just like a captured
                // field or collection update. Check the invocation's view.
                let target = self.handle(map(to));
                self.require_access(target, call_span, AccessReason::CellWrite);
                self.binding_edge(map(from), map(to));
            } else if !template.nodes.contains(&from) {
                self.capture_read(map(from), map(to));
            }
        }
        self.boundary(Boundary::Enter);
        let start = self.events.len();
        for i in template.events.clone() {
            let action = match self.events[i] {
                Action::Invoke(k) => {
                    let mut op = self.calls[k].clone();
                    op.remap(map, self.repeats > 0, template.depth);
                    self.calls.push(op);
                    Action::Invoke(self.calls.len() - 1)
                }
                Action::Returned(target, source) => Action::Returned(map(target), map(source)),
                Action::Control(Boundary::OpenRow(i)) => Action::Control(Boundary::OpenRow(map(i))),
                Action::Control(Boundary::CloseRow(i)) => {
                    Action::Control(Boundary::CloseRow(map(i)))
                }
                Action::Control(Boundary::Subscribe(i)) => {
                    Action::Control(Boundary::Subscribe(map(i)))
                }
                Action::Load(k) => Action::Load(self.loads.len() + k - template.loads.start),
                Action::Write(k) => Action::Write(self.stores.len() + k - template.stores.start),
                Action::Publish(k) => {
                    Action::Publish(self.stores.len() + k - template.stores.start)
                }
                action => action,
            };
            self.events.push(action);
        }
        self.boundary(Boundary::Leave);
        for i in template.slots {
            let (base, role, child) = self.slots[i].clone();
            self.slots.push((map(base), role, map(child)));
        }
        for i in template.loads {
            let (base, role, child) = self.loads[i].clone();
            self.note_producer(map(child));
            self.loads.push((map(base), role, map(child)));
            if self.synchronized_loads.contains(&(base, child)) {
                self.synchronized_loads.insert((map(base), map(child)));
            }
        }
        for i in template.deep {
            let (from, to) = self.deep[i];
            self.note_producer(map(to));
            self.deep.push((map(from), map(to)));
        }
        for i in template.stores {
            if self.synchronized_stores.contains(&i) {
                self.synchronized_stores.insert(self.stores.len());
            }
            let (v, t, span, role) = self.stores[i].clone();

            self.stores.push((map(v), map(t), span, role));
        }
        for i in template.required {
            let (v, _, reason, point) = self.required[i].clone();
            self.required.push((
                map(v),
                call_span,
                reason,
                point.map(|p| start + p.saturating_sub(template.events.start)),
            ));
        }
        for (slot, (param, arg)) in template.params.iter().zip(args).enumerate() {
            if let Some(id) = param {
                let target = map(*id);
                // The original body enforces parameter restrictions. The
                // invocation's output inherits the actual's capability.
                self.nodes[target].external = false;
                self.nodes[target].origin = None;
                self.nodes[target].publication_origin = None;
                if let Some(&origin) = template.borrowed_params.get(&slot) {
                    self.nodes[target].callable_loan = Some(origin);
                    self.callable_loans_dirty = true;
                }
                let src = self.node(Key::Value(arg));
                self.link(src, target);
            }
        }
        self.link(map(root), output);
    }

    fn selected(&mut self, mut id: ExprId, path: &Path) -> ExprId {
        for role in path.iter() {
            let next = ExprId::fresh();
            self.select(id, next, role.clone());
            id = next;
        }
        id
    }
    // Direct calls, constructors and resolved callable values must
    // instantiate the return and every installation in one namespace.
    fn apply_result(
        &mut self,
        e: &crate::semantic::array_method_effects::Effect,
        inputs: &[ExprId],
        result: ExprId,
        span: Span,
    ) -> bool {
        if let Some(plan) = &e.order {
            if self.applications.insert(result) {
                self.replay(plan, inputs, result, span);
            }
            true
        } else {
            e.summary
                .as_ref()
                .is_some_and(|summary| self.instantiate(summary, inputs, result))
        }
    }

    fn apply_stores(
        &mut self,
        e: &crate::semantic::array_method_effects::Effect,
        inputs: &[ExprId],
        call: ExprId,
        span: Span,
    ) {
        if let Some(plan) = &e.order {
            if self.applications.insert(call) {
                self.replay(plan, inputs, call, span);
            }
        } else {
            self.repeat();
            for store in &e.installations {
                self.install(store, inputs, call, span, e.payload_transfers);
            }
            self.done();
        }
    }

    fn install(
        &mut self,
        store: &crate::semantic::array_method_effects::Installation,
        inputs: &[ExprId],
        call: ExprId,
        span: Span,
        transfer: bool,
    ) {
        let Some(&base) = inputs.get(store.target) else {
            return;
        };
        let target = self.selected(base, &store.path);
        let source = ExprId::fresh();
        let same = store
            .inputs
            .iter()
            .all(|(slot, i, p)| slot == i && p.iter().next().is_none());
        let ok = if same {
            self.instantiate_bound(
                &store.value,
                |i| inputs.get(i).copied(),
                call,
                source,
                store.group,
            )
        } else {
            let mut actuals = HashMap::with_capacity(store.inputs.len());
            for (slot, i, path) in &store.inputs {
                let Some(&arg) = inputs.get(*i) else { return };
                actuals.insert(*slot, self.selected(arg, path));
            }
            self.instantiate_bound(
                &store.value,
                |i| actuals.get(&i).copied(),
                call,
                source,
                store.group,
            )
        };
        if !ok {
            let id = self.node(Key::Value(source));
            self.note_producer(id);
            self.nodes[id].external = true;
        }
        if transfer {
            self.require_deep_access(source, span, AccessReason::Transfer);
            self.synchronized_stores.insert(self.stores.len());
        }
        self.checked_store(source, target, span, store.role.clone());
    }

    pub(super) fn transferred(&mut self, binding: Span) {
        let id = self.node(Key::Binding(binding));
        self.nodes[id].origin = None;
        self.nodes[id].publication_origin = None;
        self.nodes[id].external = false;
    }

    pub(super) fn storage_implementation_input(&mut self, binding: Span) {
        let id = self.node(Key::Binding(binding));
        self.nodes[id].origin = None;
    }

    fn node(&mut self, key: Key) -> usize {
        *self.keys.entry(key).or_insert_with(|| {
            let id = self.nodes.len();
            self.nodes.push(Node {
                repeated: self.repeats > 0,
                ..Default::default()
            });
            id
        })
    }

    fn edge(&mut self, from: Key, to: Key) {
        let to = self.node(to);
        if let Key::BindingContents(span) = from {
            let id = self.node(Key::Binding(span));
            self.note_producer(to);
            self.deep.push((id, to));
        } else {
            let from = self.node(from);
            self.link(from, to);
        }
    }
    fn link(&mut self, from: usize, to: usize) {
        self.note_producer(to);
        self.nodes[from].users.push(to);
        if let Some(log) = &mut self.links {
            log.push((from, to));
        }
    }

    fn note_producer(&mut self, id: usize) {
        self.nodes[id].produced = true;
        if let Some(changes) = &mut self.producer_changes {
            changes.insert(id);
        }
    }

    fn route(&mut self, mut from: ExprId, to: ExprId, input: Vec<Role>, output: Vec<Role>) {
        for role in input {
            let next = ExprId::fresh();
            self.select(from, next, role);
            from = next;
        }
        let mut parent = to;
        for role in output {
            let next = ExprId::fresh();
            self.store_role(next, parent, role);
            parent = next;
        }
        self.alias(from, parent);
    }
    fn store_role(&mut self, value: ExprId, target: ExprId, role: Role) {
        let parent = self.node(Key::Value(target));
        self.nodes[parent].site = true;
        let child = self.node(Key::Value(value));
        self.slots.push((parent, role, child));
    }
    fn checked_store(&mut self, value: ExprId, target: ExprId, span: Span, role: Role) {
        let value = self.node(Key::Value(value));
        let target = self.node(Key::Value(target));
        if matches!(role, Role::Field(_)) {
            self.events.push(Action::Write(self.stores.len()));
        } else {
            self.events.push(Action::Publish(self.stores.len()));
        }
        self.stores.push((value, target, span, role));
    }
    pub(super) fn write_field(&mut self, value: ExprId, target: ExprId, span: Span, field: &str) {
        if self.active {
            self.checked_store(value, target, span, Role::Field(field.to_owned()));
        }
    }

    // A fresh outer object may contain arbitrarily nested opaque storage.
    // Its descendants share a wildcard allocation distinct from the root.
    fn opaque_result(&mut self, result: ExprId, inputs: &[ExprId]) {
        let unknown = ExprId::fresh();
        self.store_role(unknown, unknown, Role::Any);
        self.alias(unknown, result);
        if !inputs.is_empty() {
            let projected = ExprId::fresh();
            for &input in inputs {
                self.project(input, projected);
            }
            self.project(projected, projected);
            self.alias(projected, result);
        }
    }

    fn opaque_child(&mut self, parent: ExprId, external: bool) {
        let child = ExprId::fresh();
        let id = self.node(Key::Value(child));
        self.note_producer(id);
        self.nodes[id].external = external;
        self.store_role(child, child, Role::Any);
        self.store_role(child, parent, Role::Any);
    }

    // Unknown contents may be any descendant of any input, including
    // storage also reachable through a different caller-side alias.
    fn unknown_contents(&mut self, parent: ExprId, inputs: impl Iterator<Item = ExprId>) {
        let possible = ExprId::fresh();
        for input in inputs {
            self.alias(input, possible);
        }
        self.project(possible, possible);
        self.store_role(possible, parent, Role::Any);
    }

    pub(super) fn publish(&mut self, value: ExprId, span: Span) {
        if !self.active {
            return;
        }
        let target = ExprId::fresh();
        let node = self.node(Key::Value(target));
        self.note_producer(node);
        self.nodes[node].external = true;
        self.checked_store(value, target, span, Role::Any);
    }

    fn check_argument(
        &mut self,
        value: ExprId,
        span: Span,
        effect: Option<&crate::semantic::array_method_effects::Effect>,
        slot: usize,
    ) {
        if let Some(e) = effect
            && (e.order.is_some()
                || !e.unknown
                    && (e.write.is_none()
                        || e.written_inputs
                            .as_ref()
                            .is_some_and(|w| !w.contains_key(&slot))))
        {
            return;
        }
        let reason = effect
            .and_then(|e| {
                e.written_inputs
                    .as_ref()
                    .and_then(|w| w.get(&slot))
                    .or(e.write.as_ref())
            })
            .map_or(AccessReason::UnprovenCall, |(name, at)| {
                AccessReason::MethodWrite(name.clone(), *at)
            });
        self.require_write(value, span, reason, effect, slot);
    }

    fn require_store(
        &mut self,
        value: ExprId,
        span: Span,
        e: &crate::semantic::array_method_effects::Effect,
        i: usize,
    ) {
        if e.order.is_some() || !e.stored_inputs.contains(&i) {
            return;
        }
        if let Some(paths) = e.stored_paths.get(&i) {
            for path in paths {
                let selected = self.selected(value, path);
                self.publish(selected, span);
            }
        } else {
            self.publish(value, span);
        }
    }
    fn require_write(
        &mut self,
        value: ExprId,
        span: Span,
        reason: AccessReason,
        effect: Option<&crate::semantic::array_method_effects::Effect>,
        index: usize,
    ) {
        if let AccessReason::MethodWrite(_, at) = &reason
            && effect.is_some_and(|e| {
                !e.unknown
                    && e.written_inputs.is_some()
                    && e.synchronized_writes.contains(at)
                    && !e.path_witnesses.contains_key(&index)
            })
        {
            return;
        }
        // A complete ordered plan checks each field at its own operation.
        // Static paths evaluated here would see only entry or exit storage.
        if effect.is_some_and(|e| e.order.is_some()) {
            return;
        }
        if let Some(e) = effect
            && !e.unknown
            && e.written_inputs.is_some()
            && let Some(paths) = e.write_paths.get(&index)
        {
            let witnesses = e.path_witnesses.get(&index);
            let mut apply = |path: &Path, reason: AccessReason| {
                let target = self.selected(value, path);
                self.require_access(target, span, reason);
            };
            if let Some(ws) = witnesses.filter(|ws| ws.len() == paths.len())
                && matches!(reason, AccessReason::MethodWrite(..))
            {
                for (path, field, at) in ws {
                    if !e.synchronized_writes.contains(at) {
                        apply(path, AccessReason::MethodWrite(field.clone(), *at));
                    }
                }
            } else {
                for path in paths {
                    apply(path, reason.clone());
                }
            }
        } else {
            self.require_deep_access(value, span, reason);
        }
    }
    fn instantiate(&mut self, summary: &Summary, inputs: &[ExprId], result: ExprId) -> bool {
        self.instantiate_output(summary, inputs, result, result)
    }
    fn instantiate_output(
        &mut self,
        summary: &Summary,
        inputs: &[ExprId],
        call: ExprId,
        result: ExprId,
    ) -> bool {
        self.instantiate_bound(summary, |i| inputs.get(i).copied(), call, result, 0)
    }
    fn instantiate_bound(
        &mut self,
        summary: &Summary,
        input: impl Fn(usize) -> Option<ExprId>,
        call: ExprId,
        result: ExprId,
        group: usize,
    ) -> bool {
        let arena = std::sync::Arc::as_ptr(&summary.nodes) as usize;
        let mut actuals = self
            .instance
            .take()
            .filter(|(id, owner, _)| *id == call && *owner == arena)
            .map(|(_, _, m)| m)
            .unwrap_or_default();
        let mut work = vec![(summary.root, false)];
        let mut complete = true;
        while let Some((index, exit)) = work.pop() {
            if actuals.contains_key(&(group, index)) {
                continue;
            }
            let term = &summary.nodes[index];
            if !exit {
                work.push((index, true));
                term.each(|child| work.push((child, false)));
                continue;
            }
            #[cfg(test)]
            INSTANTIATED_NODES.set(INSTANTIATED_NODES.get() + 1);
            let id = ExprId::fresh();
            match term {
                Term::Parameter(i) => {
                    let Some(v) = input(*i) else {
                        complete = false;
                        break;
                    };
                    actuals.insert((group, index), v);
                    continue;
                }
                Term::Site(repeated, slots) => {
                    let i = self.node(Key::Value(id));
                    self.nodes[i].site = true;
                    self.nodes[i].repeated |= *repeated;
                    for (role, child) in slots {
                        self.store_role(actuals[&(group, *child)], id, role.clone());
                    }
                }
                Term::Join(arms) => {
                    for arm in arms {
                        self.alias(actuals[&(group, *arm)], id);
                    }
                }
                Term::Select(base, role) => self.select(actuals[&(group, *base)], id, role.clone()),
                Term::External => {
                    let v = self.node(Key::Value(id));
                    self.note_producer(v);
                    self.nodes[v].external = true;
                }
                Term::Named(span) => self.target(id, Callback::Named(*span)),
                Term::Plain | Term::Diverge => {}
                Term::Unknown | Term::Call(..) => {
                    complete = false;
                    break;
                }
            }
            actuals.insert((group, index), id);
        }
        if complete {
            self.alias(actuals[&(group, summary.root)], result);
        }
        // Keep the call's namespace even after a failed term: later
        // installations and the return value must still share every node
        // already instantiated for this call.
        self.instance = Some((call, arena, actuals));
        complete
    }
    pub(super) fn store(&mut self, value: ExprId, target: ExprId) {
        if self.active {
            self.store_role(value, target, Role::Any);
        }
    }
    pub(super) fn write_storage(&mut self, value: ExprId, target: ExprId, span: Span) {
        if self.active {
            let value = self.node(Key::Value(value));
            let target = self.node(Key::Value(target));
            Action::indexed_write(&mut self.events, Action::Publish(self.stores.len()));
            self.stores.push((value, target, span, Role::Element));
        }
    }
    // The protected value is a cell on the evaluated handle. Reads must
    // select its current version, including through another lock alias.
    pub(super) fn protected_binding(&mut self, binding: LockBinding<'_>) {
        if self.active {
            self.protected_cells.insert(binding.span);
            self.cells.insert(binding.span, binding.target.id());
        }
    }
    pub(super) fn bind(&mut self, value: ExprId, binding: Span) {
        self.assign(value, binding, binding);
    }
    pub(super) fn assign(&mut self, value: ExprId, binding: Span, at: Span) {
        if !self.active {
            return;
        }
        let from = self.node(Key::Value(value));
        if let Some(&cell) = self.cells.get(&binding) {
            if self.protected_cells.contains(&binding) {
                self.require_deep_access(value, at, AccessReason::Transfer);
                self.synchronized_stores.insert(self.stores.len());
            }
            self.checked_store(value, cell, at, Role::cell());
            return;
        }
        let to = self.node(Key::Binding(binding));
        self.binding_edge(from, to);
    }
    fn binding_edge(&mut self, from: usize, to: usize) {
        if self.lambda_starts.last().is_some_and(|n| to < n.first) {
            // Capture assignments escape the template only when it runs.
            self.captures.push((self.lambda_starts.len(), from, to));
        } else {
            self.link(from, to);
        }
    }

    pub(super) fn extract(&mut self, value: ExprId, binding: Span, map: bool) {
        if !self.active {
            return;
        }
        let item = ExprId::fresh();
        if map {
            for (i, role) in [Role::Key, Role::Value].into_iter().enumerate() {
                self.route(
                    value,
                    item,
                    vec![role],
                    vec![Role::Payload("$tuple".into(), i)],
                );
            }
        } else {
            self.project(value, item);
        }
        self.bind(item, binding);
    }

    pub(super) fn pattern(&mut self, value: ExprId, pattern: &Pattern) {
        if !self.active {
            return;
        }
        let mut work = vec![(value, pattern)];
        while let Some((source, p)) = work.pop() {
            match p {
                Pattern::Binding { span, .. } => self.bind(source, *span),
                Pattern::EnumVariantTuple {
                    variant, fields, ..
                } => {
                    for (i, child) in fields.iter().enumerate() {
                        let id = ExprId::fresh();
                        self.select(source, id, Role::Payload(variant.clone(), i));
                        work.push((id, child));
                    }
                }
                // Variant spellings have already been normalized by check_pattern.
                Pattern::ClassDowncast { span, .. } => self.bind(source, *span),
                _ => {}
            }
        }
    }

    pub(super) fn read(&mut self, value: ExprId, binding: Span) {
        if !self.active {
            return;
        }
        if let Some(&cell) = self.cells.get(&binding) {
            self.select(cell, value, Role::cell());
            if self.protected_cells.contains(&binding) {
                let parent = self.node(Key::Value(cell));
                let child = self.node(Key::Value(value));
                self.synchronized_loads.insert((parent, child));
            }
            return;
        }
        let from = self.node(Key::Binding(binding));
        let to = self.node(Key::Value(value));
        self.capture_read(from, to);
    }

    // Only a call connects the enclosing binding to the template.
    // Parameter checks within the original body keep their local edges.
    fn capture_slot(&mut self, binding: Span, closure: ExprId) {
        let id = self.node(Key::Value(closure));
        let value = self
            .cells
            .get(&binding)
            .copied()
            .map_or(Key::Binding(binding), Key::Value);
        let child = self.node(value);
        self.nodes[id].site = true;
        self.slots.push((id, Role::Any, child));
    }

    fn capture_read(&mut self, from: usize, to: usize) {
        if self
            .lambda_starts
            .last()
            .is_some_and(|start| from < start.first)
        {
            // Declaration checks on lambda parameters also need the closed
            // target set. Keep the normal capture for invocation remapping.
            if self.nodes[from].closed_targets && !self.nodes[from].site {
                self.link(from, to);
            }
            self.captures.push((self.lambda_starts.len(), from, to));
        } else {
            self.link(from, to);
        }
    }
    pub(super) fn require_access(&mut self, value: ExprId, span: Span, reason: AccessReason) {
        if !self.active {
            return;
        }
        let id = self.node(Key::Value(value));
        self.required.push((id, span, reason, None));
    }

    pub(super) fn require_deep_access(&mut self, value: ExprId, span: Span, reason: AccessReason) {
        if !self.active {
            return;
        }
        let id = self.node(Key::Value(value));
        self.required
            .push((id, span, reason, Some(self.events.len())));
    }

    fn alias(&mut self, from: ExprId, to: ExprId) {
        self.edge(Key::Value(from), Key::Value(to));
    }

    fn select(&mut self, from: ExprId, to: ExprId, role: Role) {
        let parent = self.node(Key::Value(from));
        let child = self.node(Key::Value(to));
        self.note_producer(child);
        self.events.push(Action::Load(self.loads.len()));
        if role == Role::GuardedCell {
            self.synchronized_loads.insert((parent, child));
        }
        self.loads.push((parent, role.storage(), child));
    }
    fn project(&mut self, from: ExprId, to: ExprId) {
        self.select(from, to, Role::Any);
    }

    // Publish at the executing store, then send only newly exported
    // identities over outgoing edges. A join alone never re-publishes a
    // value. Back-edges therefore wake earlier stores only on a new trip.
    fn check_exports(&mut self, graph: &mut Storage, stores: &[(usize, usize, Span, Role)]) {
        if stores.is_empty() {
            return;
        }
        graph.index_contents();
        graph.control(&self.events);
        let flow = &graph.flow;
        let reachable = flow.reachable();
        let mut watching: HashMap<(usize, usize), Vec<(usize, usize)>> = HashMap::new();
        let mut pending = Vec::new();
        let mut speculative = Vec::new();
        let mut sent = HashSet::new();
        let mut fired = HashSet::new();
        let mut cyclic_sources = HashSet::new();
        let mut transfers = vec![];
        for (at, a) in flow.actions(&self.events) {
            let (Action::Write(i) | Action::Publish(i)) = *a else {
                continue;
            };
            let block = flow.at[at];
            let (_, target, _, _) = stores[i];
            let dest = &self.nodes[target];
            if !reachable[block] || dest.origin.is_some() && !self.synchronized_stores.contains(&i)
            {
                continue;
            }
            if dest.external {
                if self.retained.contains(&i) {
                    speculative.push((i, at));
                } else {
                    pending.push((i, at));
                }
            } else {
                for &site in graph.sites(target) {
                    watching.entry((block, site)).or_default().push((i, at));
                }
            }
        }
        // A proven external path takes precedence over a possible
        // retention. Diagnose an actual write through a retained alias at
        // its witness, avoiding a second hypothetical escape there.
        let mut hypothetical = false;
        let mut writes = HashSet::new();
        loop {
            if pending.is_empty() {
                if hypothetical || speculative.is_empty() {
                    break;
                }
                hypothetical = true;
                pending.append(&mut speculative);
                for (v, _, reason, _) in &self.required {
                    if matches!(
                        reason,
                        AccessReason::ElementWrite
                            | AccessReason::FieldWrite
                            | AccessReason::MethodWrite(..)
                            | AccessReason::MutatingMethod(_)
                            | AccessReason::AggregateWrite(_)
                    ) && let Some(origin) = self.nodes[*v].origin
                    {
                        writes.insert(origin);
                    }
                }
            }
            let (i, at) = pending
                .pop()
                .expect("a real or hypothetical export is pending");
            if !fired.insert(at) {
                continue;
            }
            let (value, _, span, _) = stores[i];
            // An export and a later installation can witness the same
            // cyclic escape from opposite iterations. Prefer the direct
            // installation of the borrow when both witnesses exist.
            let target = stores[i].1;
            if flow.cyclic[at]
                && let Some(origin) = self.nodes[value].origin
            {
                for &site in graph.sites(target) {
                    cyclic_sources.insert((site, origin));
                }
            }
            if !hypothetical
                || !self.nodes[value]
                    .origin
                    .is_some_and(|o| writes.contains(&o))
            {
                // A synchronized destination grants access to another owner,
                // independently of the caller's ordinary storage contract.
                let reason = if self.synchronized_stores.contains(&i) {
                    AccessReason::Transfer
                } else {
                    AccessReason::Store
                };
                transfers.push((value, span, at, reason));
            }
            let block = flow.at[at];
            let mut children = vec![];
            graph.export(value, at, &mut HashSet::new(), &mut children);
            for site in children {
                if let Some(sites) = watching.get_mut(&(block, site)) {
                    let k = sites.partition_point(|&(_, p)| p <= at);
                    pending.extend(sites.drain(k..));
                }
                let mut todo = vec![block];
                while let Some(b) = todo.pop() {
                    if !sent.insert((b, site)) {
                        continue;
                    }
                    for &next in &flow.next[b] {
                        if let Some(mut uses) = watching.remove(&(next, site)) {
                            pending.append(&mut uses);
                        }
                        todo.push(next);
                    }
                }
            }
        }
        for (value, span, at, reason) in transfers {
            if flow.cyclic[at]
                && self.nodes[value].origin.is_none()
                && let Some(origin) = self.nodes[value + graph.len()].origin
                && graph
                    .sites(value)
                    .iter()
                    .any(|&site| cyclic_sources.contains(&(site, origin)))
            {
                continue;
            }
            self.required.push((value, span, reason, Some(at)));
        }
    }
    fn storage(
        &self,
        targets: bool,
        events: &[Action],
        stores: &[(usize, usize, Span, Role)],
    ) -> Storage {
        let abstract_root = self.nodes.len();
        let abstract_heap = !targets
            && !stores.is_empty()
            && self.publication_contract
            && self.nodes.iter().any(|n| n.external);
        let build = |ordered: bool| {
            let mut graph = Storage::new(self.nodes.len() + usize::from(abstract_heap));
            if abstract_heap {
                graph.abstract_root(abstract_root);
                // Distinct external field slots can hold the same reference.
                // Share only their unknown initial producer, never evaluated
                // load values or concrete allocations installed later.
                for (_, _, value) in &self.loads {
                    graph.abstract_load(*value, abstract_root);
                }
            }
            for (i, node) in self.nodes.iter().enumerate() {
                if abstract_heap && node.external {
                    graph.copy(abstract_root, i);
                }
                if node.site || targets && node.target.is_some() {
                    graph.site(i);
                }
                for &to in &node.users {
                    graph.copy(i, to);
                }
            }
            for (from, role, to) in &self.loads {
                if !ordered {
                    graph.load(*from, role.clone(), *to);
                }
            }
            for (base, role, v) in &self.slots {
                graph.store(*base, role.clone(), *v);
            }
            for (v, t, _, role) in stores {
                if !ordered {
                    graph.store(*t, role.clone(), *v);
                }
            }
            graph
        };
        let mut graph = build(false);
        if events
            .iter()
            .any(|a| matches!(a, Action::Write(_) | Action::Publish(_)))
        {
            graph.restrict_to_bases(events.iter().filter_map(|event| match event {
                Action::Load(i) => Some(self.loads[*i].0),
                Action::Write(i) | Action::Publish(i) => Some(stores[*i].1),
                Action::Control(_) | Action::Invoke(_) | Action::Returned(..) => None,
            }));
            if self.inputs.has_results() {
                graph.resolve(self.nodes.iter().enumerate().filter_map(|(i, n)| {
                    (n.external || n.origin.is_some() && !(targets && n.callable_loan.is_some()))
                        .then_some(i)
                }));
            } else {
                graph.solve();
            }
            let mut precise = build(true);
            precise.inherit_abstract_initial(&graph);
            precise.ordered(
                &graph,
                events,
                &self.loads,
                stores,
                &self.inputs,
                |_, site| self.nodes.get(site).is_none_or(|node| node.repeated),
            );
            graph = precise;
        }
        graph.resolve(self.nodes.iter().enumerate().filter_map(|(i, node)| {
            ((node.external || node.origin.is_some() && !(targets && node.callable_loan.is_some()))
                && !(targets && node.closed_targets))
                .then_some(i)
        }));
        graph
    }
    fn solve(mut self) -> Vec<(Span, Span, AccessReason)> {
        #[cfg(test)]
        ACCESS_PEAK.set(ACCESS_PEAK.get().max(
            self.nodes.len()
                + self.events.len()
                + self.loads.len()
                + self.slots.len()
                + self.nodes.iter().map(|n| n.users.len()).sum::<usize>(),
        ));
        let stores = std::mem::take(&mut self.stores);
        let mut graph = self.storage(false, &self.events, &stores);
        let n = graph.len();
        self.nodes.resize_with(n * 2, Node::default);
        for node in &mut self.nodes {
            node.users.clear();
        }
        for &(from, to) in &graph.copies {
            self.nodes[from].users.push(to);
            self.nodes[from + n].users.push(to + n);
        }
        for &(from, to) in &graph.loads {
            self.nodes[from].users.push(to);
        }
        for &(slot, owner) in &graph.contents {
            self.nodes[slot + n].users.push(owner + n);
            self.nodes[slot].users.push(owner + n);
        }
        let mut pending = Vec::new();
        for i in 0..n {
            if self.nodes[i].external {
                pending.push(i);
            }
        }
        while let Some(i) = pending.pop() {
            #[cfg(test)]
            EXTERNAL_EDGE_VISITS.set(EXTERNAL_EDGE_VISITS.get() + self.nodes[i].users.len());
            for j in 0..self.nodes[i].users.len() {
                let next = self.nodes[i].users[j];
                if !std::mem::replace(&mut self.nodes[next].external, true) {
                    pending.push(next);
                }
            }
        }
        // External identity still crosses acquisition. Only the inherited
        // handle's read-only capability stops here; slot producer copies remain.
        if !self.synchronized_loads.is_empty() {
            for (from, node) in self.nodes.iter_mut().enumerate() {
                node.users
                    .retain(|to| !self.synchronized_loads.contains(&(from, *to)));
            }
        }
        for &(id, to) in &self.deep {
            self.nodes[id + n].users.push(to);
            self.nodes[id].users.push(to);
        }
        for i in 0..n {
            if self.nodes[i].origin.is_some() {
                pending.push(i);
            }
        }
        while let Some(i) = pending.pop() {
            #[cfg(test)]
            EDGE_VISITS.set(EDGE_VISITS.get() + self.nodes[i].users.len());
            for j in 0..self.nodes[i].users.len() {
                let next = self.nodes[i].users[j];
                if self.nodes[next].origin.is_none() {
                    self.note_producer(next);
                    self.nodes[next].origin = self.nodes[i].origin;
                    pending.push(next);
                }
            }
        }
        #[cfg(test)]
        PUBLICATION_EDGES.set(
            PUBLICATION_EDGES.get()
                + self
                    .nodes
                    .iter()
                    .map(|node| node.users.len())
                    .sum::<usize>(),
        );
        for i in 0..n {
            if self.nodes[i].publication_origin.is_some() {
                pending.push(i);
            }
        }
        while let Some(i) = pending.pop() {
            #[cfg(test)]
            PUBLICATION_EDGE_VISITS.set(PUBLICATION_EDGE_VISITS.get() + self.nodes[i].users.len());
            for j in 0..self.nodes[i].users.len() {
                let next = self.nodes[i].users[j];
                if self.nodes[next].publication_origin.is_none() {
                    self.nodes[next].publication_origin = self.nodes[i].publication_origin;
                    pending.push(next);
                }
            }
        }
        self.check_exports(&mut graph, &stores);
        if self
            .required
            .iter()
            .any(|(v, _, _, p)| p.is_some() && self.nodes[*v + n].origin.is_some())
        {
            graph.index_contents();
        }
        let mut reported = HashMap::<Span, usize>::new();
        let mut diagnostics: Vec<(Span, Span, AccessReason)> = Vec::new();
        for (id, span, reason, point) in self.required {
            let publication = reason == AccessReason::Store && self.publication_contract;
            let witness = |v: usize| {
                if publication {
                    self.nodes[v].publication_origin
                } else {
                    self.nodes[v].origin
                }
            };
            let origin = witness(id).or_else(|| {
                graph
                    .flow
                    .points(point?)
                    .find_map(|at| graph.current_origin(id, at, witness, |v| witness(v + n)))
            });
            let Some(origin) = origin else { continue };
            // Coalesce evidence for one call without moving the diagnostic
            // away from the argument that requires mutable access.
            let operation = self.argument_operations.get(&span).copied().unwrap_or(span);
            if let Some(&index) = reported.get(&operation) {
                let reason = match (&diagnostics[index].2, reason) {
                    (AccessReason::MutableReference, AccessReason::InterfaceDispatch(name)) => {
                        AccessReason::MutatingInterface(name)
                    }
                    (AccessReason::InterfaceDispatch(name), AccessReason::MutableReference) => {
                        AccessReason::MutatingInterface(name.clone())
                    }
                    (_, reason) => reason,
                };
                if reason.evidence_rank() > diagnostics[index].2.evidence_rank() {
                    diagnostics[index] = (span, origin, reason);
                }
            } else {
                reported.insert(operation, diagnostics.len());
                diagnostics.push((span, origin, reason));
            }
        }
        diagnostics
    }
}

impl TypeChecker {
    pub(super) fn prepare_array_parameters(
        &mut self,
        span: Span,
        params: &[Param],
        receiver: Option<Span>,
    ) {
        let (demand, invokes, publication_contract) = self
            .array_call_effect(span)
            .map(|e| {
                (
                    e.local_capability_demand.clone(),
                    e.invokes,
                    e.order.is_some() || !e.unknown && !e.unbounded_store && !e.payload_transfers,
                )
            })
            .unwrap_or((None, false, false));
        let access = &mut self.local.array_access;
        // Calling a by-value callable can constrain locally created captures,
        // even when this body's own formals are all scalars.
        access.active |= invokes;
        access.publication_contract = publication_contract;
        access.shared_parameters = params
            .iter()
            .filter_map(|p| {
                matches!(p.mode, ParamMode::Reference { mutable: false, .. }).then_some(p.span)
            })
            .collect();
        access.irrelevant_parameters.clear();
        if let Some(demand) = demand {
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
        self.local.array_access.pending_inputs = Some((f.span, params));
        if self.local.array_access.active {
            self.bind_pending_inputs();
        }
    }
    fn bind_pending_inputs(&mut self) {
        use crate::semantic::array_method_effects::CallableInput;
        let Some((span, params)) = self.local.array_access.pending_inputs.take() else {
            return;
        };
        let Some(inputs) = self.array_call_effect(span).map(|e| e.callbacks.clone()) else {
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
            // A stable local closure has already replayed its body checks
            // with the actuals, even when the result is a scalar.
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

    pub(super) fn check_array_super_arguments(&mut self, args: &[CallArg], span: Span) {
        let mut access = std::mem::take(&mut self.local.array_access);
        self.record_array_arguments(&mut access, args, false, None, span);
        self.record_array_replacements(&mut access, args, span, None, None, ExprId::fresh());
        self.local.array_access = access;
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
        let writes = self.field_writes.as_ref()?;
        writes.array_methods_used.set(true);
        let effect = writes.array_methods.get(&span);
        if self.symbols.journal.is_active() {
            self.symbols.journal.read_method(span, effect);
        }
        effect
    }

    fn lambda_non_rebinding(&self, access: &Access, id: ExprId) -> bool {
        let Some(span) = access.lambda_spans.get(&id) else {
            return false;
        };
        let Some(writes) = &self.field_writes else {
            return false;
        };
        writes.array_methods_used.set(true);
        let Some((verdict, owners)) = writes.non_rebinding_closures.get(span) else {
            return false;
        };
        for &owner in owners {
            self.array_call_effect(owner);
        }
        *verdict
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
                access.require_deep_access(arg.expr.id(), arg.span, AccessReason::Transfer);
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
            ExprKind::StaticField { .. } => {
                // Static storage outlives this call. Seed its value here so
                // aliases, fields and indexed projections share the existing
                // external-store check without tainting unrelated calls.
                let node = access.node(result);
                access.note_producer(node);
                access.nodes[node].external = true;
            }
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
                        self.invoke_target(
                            access,
                            Callback::Lambda(body, None),
                            (&args, &[]),
                            expr.id(),
                            expr.span(),
                        );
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
                        access.require_deep_access(arg.expr.id(), arg.span, AccessReason::Transfer);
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
            ExprKind::New { data } => {
                if let Some(effect) = self.array_expression_effect(expr, access) {
                    let actuals: Vec<_> = data.args.iter().map(|a| a.expr.id()).collect();
                    if access.apply_result(effect, &actuals, expr.id(), expr.span()) {
                        return;
                    }
                }
                let site = access.node(result);
                access.nodes[site].site = true;
                let fields = self
                    .array_constructor_class(expr)
                    .filter(|c| c.constructor.is_none() && c.base_class.is_none());
                if fields.is_none() {
                    access.opaque_child(
                        expr.id(),
                        self.array_expression_effect(expr, access)
                            .is_some_and(|e| e.may_external),
                    );
                    access.unknown_contents(expr.id(), data.args.iter().map(|a| a.expr.id()));
                }
                for (i, arg) in data.args.iter().enumerate() {
                    let role = fields
                        .and_then(|c| c.instance_field_order.get(i))
                        .map_or(Role::Any, |(n, _)| Role::Field(n.clone()));
                    access.store_role(arg.expr.id(), expr.id(), role);
                }
            }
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
        let certificate = self
            .field_writes
            .as_ref()
            .and_then(|writes| {
                writes.array_methods_used.set(true);
                writes.obligation_free_closures.get(&expression.span)
            })
            .cloned();
        if let Some((verdict, owners)) = certificate {
            // Every contributing context is a retained semantic dependency,
            // including a negative verdict that prevents pruning.
            for owner in owners {
                self.array_call_effect(owner);
            }
            #[cfg(test)]
            let verdict = verdict && !WITHOUT_LAMBDA_DEMAND.get();
            if verdict {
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
        self.local
            .array_access
            .begin_lambda(forward, !lambda.params.is_empty())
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
        use crate::semantic::intrinsics::Intrinsic;
        match self.builtin_calls.candidate(&expr.id()) {
            Some(Intrinsic::CellGet | Intrinsic::RwCellRead) => {
                if aliases {
                    access.select(data.object.id(), expr.id(), Role::cell());
                }
                true
            }
            _ => false,
        }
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
            if aliases {
                inputs.extend(data.args.iter().map(|a| a.expr.id()));
                inputs.push(data.object.id());
            }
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
                access.require_deep_access(arg.expr.id(), expr.span(), AccessReason::Transfer);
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
                            .and_then(|e| {
                                e.written_inputs
                                    .as_ref()
                                    .and_then(|w| w.get(&data.args.len()))
                                    .or(e.write.as_ref())
                            })
                            .map_or(AccessReason::UnprovenCall, |(field, span)| {
                                AccessReason::MethodWrite(field.clone(), *span)
                            })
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
            if !matches!(reason, AccessReason::Transfer) || !transferred.contains(&span) {
                let mut diagnostic = reason.diagnostic(span, origin);
                if non_array_origins.contains(&origin) {
                    diagnostic.message = diagnostic.message.replace("array argument", "parameter");
                    for label in &mut diagnostic.labels {
                        label.message = label
                            .message
                            .replace("array parameter", "parameter")
                            .replace("through the array", "through the parameter");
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

mod replay;
#[cfg(test)]
mod tests;
