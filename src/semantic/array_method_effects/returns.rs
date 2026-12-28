//! Storage equations are collected before offloading. A site has one slot
//! per role, shared by all of its writes and reads. Substitution happens
//! before selection, so first([row]) and [row][0] select the same origin.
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

impl Summary {
    pub fn local(&self) -> (Id, Vec<Node>) {
        local(&self.nodes, self.root)
    }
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
impl PartialEq for Summary {
    fn eq(&self, other: &Self) -> bool {
        if Arc::ptr_eq(&self.nodes, &other.nodes) {
            self.root == other.root
        } else {
            self.local() == other.local()
        }
    }
}
impl Eq for Summary {}
impl serde::Serialize for Summary {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let (root, nodes) = self.local();
        let mut state = serializer.serialize_struct("Summary", 2)?;
        state.serialize_field("root", &root)?;
        state.serialize_field("nodes", &nodes)?;
        state.end()
    }
}

pub(crate) fn some() -> Role {
    Role::Payload("Some".into(), 0)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) enum Node {
    Unknown,
    External,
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

impl Role {
    pub(crate) fn storage(self) -> Self {
        if self == Self::GuardedCell {
            Self::cell()
        } else {
            self
        }
    }
    const BINDING: &'static str = "$binding";

    /// A mutable lexical cell and a lock both have one replaceable slot.
    pub(crate) fn cell() -> Self {
        Self::Field(Self::BINDING.into())
    }
}

impl Node {
    fn task_outputs(args: Vec<Id>) -> Self {
        if args.len() == 1 {
            Node::Join(args)
        } else {
            Node::Site(
                false,
                args.into_iter()
                    .enumerate()
                    .map(|(i, v)| (Role::Payload("$tuple".into(), i), v))
                    .collect(),
            )
        }
    }

    pub(crate) fn map(&self, child: impl FnMut(Id) -> Id) -> Self {
        let mut node = self.clone();
        node.remap(child);
        node
    }
    fn remap(&mut self, mut child: impl FnMut(Id) -> Id) {
        let visit = |id: &mut Id| *id = child(*id);
        match self {
            Self::Join(v) | Self::Call(_, v) => v.iter_mut().for_each(visit),
            Self::Site(_, slots) => slots.iter_mut().map(|(_, v)| v).for_each(visit),
            Self::Select(id, _) => *id = child(*id),
            _ => {}
        }
    }
    pub(crate) fn each(&self, mut visit: impl FnMut(Id)) {
        match self {
            Self::Join(v) | Self::Call(_, v) => v.iter().copied().for_each(visit),
            Self::Site(_, slots) => slots.iter().for_each(|(_, v)| visit(*v)),
            Self::Select(i, _) => visit(*i),
            _ => {}
        }
    }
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

impl Payloads {
    pub(super) fn require_receiver(&mut self, receiver: Id) {
        self.capability_arguments.push(receiver);
    }

    pub(super) fn mark_contract_obligations(&mut self, present: bool) {
        self.capability_opaque |= present;
    }

    fn storage_opaque(&self) -> bool {
        self.opaque || !self.reference_calls.is_empty()
    }

    fn variant(&mut self, id: Id, name: String, payload: Id) {
        self.subscripts.resolve_read(
            id,
            ReadOwner::Variant,
            &name,
            matches!(self.nodes[payload], Node::Plain),
        );
        let tag = Subscripts::text_id(&mut self.subscripts.texts, &name);
        if payload > PLAIN && !matches!(self.nodes[payload], Node::Plain | Node::Parameter(_)) {
            self.subscripts
                .initialize(id, Initializer::Variant(tag), &[payload]);
        }
        self.variant_site(id, vec![(Role::Payload(name, 0), payload)]);
    }

    fn variant_site(&mut self, id: Id, slots: Vec<(Role, Id)>) {
        self.nodes[id] = Node::Site(false, slots);
        self.immutable_carriers.insert(id);
        // Constructing a resolved variant only packages its evaluated payloads.
        // Keep their effects, but do not treat the constructor's call edge as
        // an unknown mutation when extracting a closure's ordered body.
        self.panic_only.insert(id);
    }

    fn resolve_allocation(
        &mut self,
        decls: &Declarations<'_>,
        file: FileId,
        owner: &str,
        id: Id,
        method: &str,
        args: &[Id],
    ) {
        // A user declaration with a matching spelling owns its effects.
        if matches!(self.nodes[id], Node::Call(..)) {
            return;
        }
        if decls.channel_constructor(file, owner, method) {
            self.nodes[id] = Node::Site(false, Vec::new());
            return;
        }
        use crate::stdlib_schema::{CollectionAllocation, collection_allocation};
        let kind = match decls
            .collection(file, owner)
            .and_then(|owner| collection_allocation(owner, method))
        {
            Some(CollectionAllocation::EmptyArray) => Initializer::Array,
            Some(CollectionAllocation::RepeatedArray) => Initializer::Repeat,
            Some(CollectionAllocation::EmptyMap) => Initializer::Map,
            _ => {
                self.nodes[id] = Node::Unknown;
                self.opaque = true;
                return;
            }
        };
        if let Node::Site(_, slots) = &mut self.nodes[id] {
            slots.retain(|(r, _)| (*r == Role::Element) == (kind != Initializer::Map));
            self.subscripts.initialize(id, kind, args);
        }
    }

    fn resolve_static(
        &mut self,
        decls: &Declarations<'_>,
        file: FileId,
        owner: String,
        name: String,
        id: Id,
        args: Vec<Id>,
    ) {
        if output_call(&decls.function_names, file, &format!("{owner}::{name}")) {
            self.nodes[id] = Node::Plain;
            return;
        }
        if matches!(self.nodes[id], Node::Call(..)) {
            return;
        }
        if decls.lock_constructor(file, &owner, &name)
            && let [initial] = args.as_slice()
        {
            self.nodes[id] = Node::Site(false, vec![(Role::cell(), *initial)]);
            return;
        }
        if args.len() == 1 && decls.builtin_variant(file, &owner, &name) {
            self.variant(id, name, args[0]);
        } else if let Some(e) = decls.enum_names.lookup(file, &owner)
            && decls
                .variants
                .get(&(e, name.as_str()))
                .is_some_and(|fields| fields.len() == args.len())
        {
            self.variant_site(
                id,
                args.into_iter()
                    .enumerate()
                    .map(|(i, v)| (Role::Payload(name.clone(), i), v))
                    .collect(),
            );
        } else {
            self.opaque = true;
        }
    }

    pub(super) fn mark_borrowed_receiver(&mut self, slot: usize, span: Span) {
        self.borrowed_parameters.insert(slot, span);
    }

    pub(super) fn mark_checked_writes(&mut self, params: &[Param]) {
        use super::super::builtin_types::{self, BuiltinTypeId as B};
        self.borrowed_parameters = params
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                (!scalar(&p.ty)
                    && !p.sending
                    && !matches!(p.mode, ParamMode::Reference { mutable: true, .. }))
                .then_some((i, p.span))
            })
            .collect();
        for step in &mut self.steps {
            if let Step::Write(base, _, _, at) = step
                && let Node::Select(root, Role::Element) = self.nodes[*base]
                && let Node::Parameter(i) = self.nodes[root]
                && let Some(p) = params.get(i)
                && p.mode == ParamMode::Value
                && !p.sending
                && builtin_types::is(&p.ty, B::Array)
            {
                *at = None;
            }
        }
    }

    pub(super) fn propagation_return<'a>(&'a self, id: Id, outer: &'a Type) -> Option<&'a Type> {
        match self.error_exits.get(&id)?.0 {
            Some(root) => self.lambda_returns.get(&root),
            None => Some(outer),
        }
    }

    pub(super) fn error_exit(&mut self, id: Id, base: Id, conversion: Option<Id>) -> Id {
        let (owner, span) = self.error_exits.remove(&id).expect("propagation site");
        let role = Role::Payload("Err".into(), 0);
        let input = self.add(Node::Select(base, role.clone()));
        let mut actions = vec![Step::Eval(input)];
        let result = if let Some(callee) = conversion {
            let call = self.add(Node::Call(callee, vec![input]));
            actions.extend([Step::CallEdge(call), Step::Eval(call)]);
            call
        } else {
            input
        };
        self.callbacks.insert(span, actions);
        let exit = self.add(Node::Site(false, vec![(role, result)]));
        self.exit(owner, exit);
        input
    }

    pub(super) fn display(&mut self, span: Span, index: usize, callee: Id) {
        let Some(&(input, id)) = self.display_inputs.get(&(span, index)) else {
            self.unsupported = true;
            return;
        };
        self.observers_at.push((id, callee, vec![input]));
    }
    // Use the same conditional invocation in an ordered helper as in
    // direct checking. The callback result is a replay output, so keep
    // its handle separate from the wrapper and its retained payload.
    pub(super) fn transform(
        &mut self,
        id: Id,
        callback: Id,
        base: Id,
        contract: crate::semantic::intrinsics::AdtTransform,
    ) {
        use storage::Boundary as B;
        let Some(&span) = self.call_sites.get(&id) else {
            self.unsupported = true;
            return;
        };
        let mut steps = vec![Step::Control(B::Fork)];
        let args = contract
            .input
            .into_iter()
            .map(|name| {
                let input = self.add(Node::Select(base, Role::Payload(name.into(), 0)));
                steps.push(Step::Eval(input));
                input
            })
            .collect();
        let result = self.add(Node::Unknown);
        self.ordered.insert(result, Node::Plain);
        steps.push(Step::Invoke(callback, args, result, Vec::new()));
        steps.push(Step::Control(B::Arm));
        let mut slots = Vec::new();
        if let Some(name) = contract.retained {
            let role = Role::Payload(name.into(), 0);
            let retained = self.add(Node::Select(base, role.clone()));
            steps.push(Step::Eval(retained));
            slots.push((role, retained));
        }
        steps.push(Step::Control(B::Join));
        self.callbacks.insert(span, steps);
        self.nodes[id] = if let Some(name) = contract.wrap {
            slots.push((Role::Payload(name.into(), 0), result));
            self.immutable_carriers.insert(id);
            Node::Site(false, slots)
        } else if slots.is_empty() {
            Node::Join(vec![result])
        } else {
            let bypass = self.add(Node::Site(false, slots));
            self.immutable_carriers.insert(bypass);
            Node::Join(vec![result, bypass])
        };
    }
    // A sorting call may execute its callback zero or more times. Its
    // two parameters range over the same element set, including captures.
    pub(super) fn comparator_element(&mut self, pos: usize, span: Span) -> Option<Id> {
        use storage::Boundary as B;
        let (base, args) = self.mutations.get(&span)?;
        let (base, callback) = (*base, *args.first()?);
        let item = self.add(Node::Select(base, Role::Element));
        let result = self.add(Node::Plain);
        let invoke = Step::Invoke(callback, vec![item, item], result, Vec::new());
        self.callbacks.insert(
            span,
            vec![
                Step::Control(B::Repeat),
                Step::Eval(item),
                invoke,
                Step::Control(B::Done),
            ],
        );
        self.actuals.insert(pos, item);
        Some(item)
    }
    pub(super) fn collection_write(
        &mut self,
        span: Span,
        name: &str,
        map: bool,
        local: bool,
    ) -> bool {
        let Some((target, args)) = self.mutations.remove(&span) else {
            self.unstable = true;
            return false;
        };
        let slots = match (map, name, args.as_slice()) {
            (true, "insert", [key, value]) => vec![(Role::Key, *key), (Role::Value, *value)],
            (false, "insert" | "push" | "fill", [.., v]) => vec![(Role::Element, *v)],
            (false, "sort" | "sort_by" | "swap", _) => {
                // Observe after comparator effects, retaining the element set
                // while the write invalidates indexed observations.
                let contents = self.add(Node::Select(target, Role::Element));
                self.callbacks
                    .entry(span)
                    .or_default()
                    .push(Step::Eval(contents));
                vec![(Role::Element, contents)]
            }
            _ => vec![(Role::Any, PLAIN)],
        };
        self.callbacks.entry(span).or_default().extend(
            slots
                .iter()
                .map(|(role, v)| Step::Write(target, role.clone(), *v, Some(span))),
        );
        // Local updates affect later projections in the ordered graph, but
        // do not require a write capability on a caller's parameter.
        if local {
            return true;
        }
        self.writes.insert(
            span,
            Write {
                label: if map {
                    name.into()
                } else {
                    format!("Array::{name}")
                },
                target,
                slots,
            },
        );
        true
    }
    pub(super) fn synchronized_storage(&mut self, id: Id, args: &[Id], operand: usize, role: Role) {
        let Some((&target, values)) = args.split_last() else {
            self.opaque = true;
            return;
        };
        let (Some(&value), Some(&span)) = (values.get(operand), self.call_sites.get(&id)) else {
            self.opaque = true;
            return;
        };
        self.synchronized_writes.insert(span);
        self.callbacks.entry(span).or_default().push(Step::Write(
            target,
            role.clone(),
            value,
            Some(span),
        ));
        self.writes.insert(
            span,
            Write {
                label: "synchronized publication".into(),
                target,
                slots: vec![(role, value)],
            },
        );
        self.nodes[id] = Node::Plain;
    }

    fn record_call(&mut self, expr: &Expr, id: Id, flow: &Origins, scopes: &Bindings) -> bool {
        let Some(args) = call_arguments(expr) else {
            return false;
        };
        for (slot, arg) in args.iter().enumerate() {
            if mutable_argument(arg) {
                self.mutable_arguments.entry(id).or_default().push(slot);
                self.reference_calls.insert(id);
                self.capability_arguments.push(flow.value(&arg.expr));
                match &arg.expr.kind {
                    ExprKind::Index { array, .. } => {
                        self.capability_arguments.push(flow.value(array))
                    }
                    ExprKind::FieldAccess { object, .. } => {
                        self.capability_arguments.push(flow.value(object))
                    }
                    _ => {}
                }
            }
            // Storage erases scalar arguments. Save their operand graph
            // before pruning, including constants and computed indices.
            if id > PLAIN && flow.summary_operand(scopes, &arg.expr) {
                let key =
                    flow.subscript(scopes, &mut self.subscripts, &arg.expr, ScalarUse::Summary);
                self.subscripts
                    .actuals
                    .entry(id)
                    .or_default()
                    .push((slot, key));
            }
            if matches!(expr.kind, ExprKind::Call { .. })
                && matches!(arg.expr.kind, ExprKind::ArrayLiteral { .. })
            {
                self.literal_arguments.insert((expr.span(), slot));
            }
        }
        true
    }
    pub(super) fn returned_leaf(&self, invocation: &Invocation) -> bool {
        !self.subscripts.outputs.is_empty()
            && matches!(
                invocation,
                Invocation::Projection { .. }
                    | Invocation::PayloadLeaf(_)
                    | Invocation::ScalarResult(_)
            )
    }

    pub(super) fn has_calls(&self) -> bool {
        !self.call_sites.is_empty()
    }
    /// A module-qualified function call (`util::f()`) parses as a static
    /// call. Resolve it to the function call an unqualified import makes, so
    /// every consumer of calls (result substitution, formal sources, closed
    /// callback inputs, storage replay) sees one form. Owners that name a
    /// class, interface or enum keep their static or variant meaning.
    /// O(pending calls) per body.
    pub(super) fn qualify_module_calls(&mut self, decls: &Declarations<'_>, file: FileId) {
        for dep in &mut self.pending {
            if let Pending::Variant(owner, name, id, args) = dep
                && decls.class_names.lookup(file, owner).is_none()
                && decls.interface_names.lookup(file, owner).is_none()
                && decls.enum_names.lookup(file, owner).is_none()
            {
                let qualified = crate::qualified_name::QualifiedName::join(owner, name);
                if decls.function_names.lookup(file, &qualified).is_some() {
                    *dep = Pending::Call(qualified, *id, std::mem::take(args));
                }
            }
        }
    }
    /// A visible declaration, import or formal named `recover` shadows the
    /// builtin in the whole body, so no deferred operation of it can recover.
    pub(super) fn shadow_recover(&mut self) {
        let lambdas = self.lambda_steps.values_mut().map(|(_, steps)| steps);
        for steps in std::iter::once(&mut self.steps)
            .chain(lambdas)
            .chain(self.callbacks.values_mut())
        {
            for step in steps {
                if let Step::Control(b @ storage::Boundary::RegisterRecovery) = step {
                    *b = storage::Boundary::Register;
                }
            }
        }
    }
    pub(super) fn has_payload_transfers(&self) -> bool {
        !self.synchronized_writes.is_empty()
    }

    pub(super) fn has_actions(&self) -> bool {
        if !self.mutations.is_empty() || !self.actuals.is_empty() {
            return true;
        }
        !self.writes.is_empty() || !self.assignments.is_empty() || !self.replacements.is_empty()
    }
    fn add(&mut self, node: Node) -> Id {
        let id = self.nodes.len();
        self.nodes.push(node);
        id
    }
    fn finish_expression(&mut self, e: &Expr, call: bool, value: Id) -> usize {
        use storage::Boundary as B;
        let joins = match &e.kind {
            ExprKind::Match { data } => data.arms.len().saturating_sub(1),
            ExprKind::Ternary { .. } => 1,
            ExprKind::Select { data } => data.cases.len().saturating_sub(1),
            ExprKind::Binary { data } if matches!(data.op, BinOp::And | BinOp::Or) => 1,
            _ => 0,
        };
        for _ in 0..joins {
            self.steps.push(Step::Control(B::Join));
        }
        // Observe a result join after the arms have supplied their own
        // versioned contents. Never schedule a single arm's call twice.
        if call
            || (joins > 0
                && matches!(e.kind, ExprKind::Ternary { .. } | ExprKind::Match { .. })
                && matches!(self.nodes[value], Node::Join(_)))
            || matches!(
                e.kind,
                ExprKind::FieldAccess { .. }
                    | ExprKind::Index { .. }
                    | ExprKind::ArrayLiteral { .. }
            )
        {
            self.steps.push(Step::Eval(value));
        }
        joins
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
        self.add(Node::Site(false, vec![(role, slot)]))
    }
    fn static_assignment(&mut self, span: Span, field: &str, value: Id, site: Option<Span>) {
        let target = self.add(Node::External);
        let role = Role::Field(field.into());
        self.writes.insert(
            span,
            Write {
                label: field.into(),
                target,
                slots: vec![(role.clone(), value)],
            },
        );
        self.steps.push(Step::Write(target, role, value, site));
    }
    fn assignment(&mut self, span: Span, target: Id, value: Id, role: Role, name: &str) {
        self.writes.insert(
            span,
            Write {
                label: name.into(),
                target,
                slots: vec![(role.clone(), value)],
            },
        );
        self.store(target, role, value);
    }
    fn store(&mut self, target: Id, role: Role, value: Id) {
        if let Node::Site(_, slots) = &self.nodes[target]
            && let Some((_, slot)) = slots.iter().find(|(r, _)| *r == role)
        {
            let slot = *slot;
            if let Node::Join(values) = &mut self.nodes[slot] {
                // The inclusion proof needs every possible child. Ordered
                // replay starts with the initializer and installs later
                // children at their actual mutation sites.
                self.initial.entry(slot).or_insert(values.len());
                values.push(value);
                #[cfg(test)]
                STORES.set(STORES.get() + 1);
                return;
            }
        }
        self.updates.entry(target).or_default().push((role, value));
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

impl Payloads {
    // Remap only reachable local terms. A term created by an inner call
    // belongs to that call's lexical position, even though resolution
    // appended it after the enclosing closure's definition.
    fn read_only_closures(&self) -> HashSet<Id> {
        let calls: HashMap<_, _> = self
            .invocations
            .iter()
            .map(|c| (c.call, c.body.end))
            .collect();
        let observers: HashSet<_> = self.observers_at.iter().map(|(id, _, _)| *id).collect();
        let mut known = HashSet::new();
        for (&body, (_, steps)) in &self.lambda_steps {
            if steps.iter().all(|step| match step {
                Step::Write(..) | Step::Writable(_) => false,
                Step::Invoke(target, _, _, _) => known.contains(target),
                Step::Eval(id) | Step::CallEdge(id) => {
                    if let Some(target) = calls.get(id) {
                        known.contains(target)
                    } else if let Some((target, _)) = self.indirect.get(id) {
                        known.contains(target)
                    } else {
                        !observers.contains(id)
                            && !matches!(self.nodes[*id], Node::Call(..) | Node::Unknown)
                    }
                }
                _ => true,
            }) {
                known.insert(body);
            }
        }
        known
    }

    fn compose_projections(&mut self, locals: &[Id]) {
        let mut ids: HashMap<_, _> = locals.iter().enumerate().map(|(i, &id)| (id, i)).collect();
        for &id in locals {
            self.nodes[id].each(|child| {
                let n = ids.len();
                ids.entry(child).or_insert(n);
            });
        }
        let unknown = ids.len();
        let mut graph = storage::Storage::new(unknown + 1);
        graph.site(unknown);
        graph.store(unknown, Role::Any, unknown);
        for (&id, &port) in &ids {
            if port >= locals.len() {
                graph.site(port);
                graph.store(port, Role::Any, unknown);
                continue;
            }
            match &self.nodes[id] {
                Node::Join(parts) => {
                    for part in parts {
                        graph.copy(ids[part], port);
                    }
                }
                Node::Select(base, role) => graph.load(ids[base], role.clone(), port),
                Node::Site(_, slots) => {
                    graph.site(port);
                    for (role, child) in slots {
                        graph.store(port, role.clone(), ids[child]);
                    }
                }
                _ => graph.copy(unknown, port),
            }
        }
        graph.solve();
        let mut names = vec![UNKNOWN; ids.len()];
        for (&id, &port) in &ids {
            names[port] = id;
        }
        for &id in locals {
            if matches!(self.nodes[id], Node::Join(_) | Node::Select(..)) {
                let sites = graph.sites(ids[&id]);
                if !sites.is_empty() && !sites.contains(&unknown) {
                    let mut parts: Vec<_> = sites.iter().map(|&port| names[port]).collect();
                    parts.sort_unstable();
                    self.nodes[id] = Node::Join(parts);
                }
            }
        }
    }

    fn expand_closures(&mut self) {
        if self.invocations.is_empty() {
            return;
        }

        let observers: HashMap<_, _> = self
            .observers_at
            .iter()
            .map(|(id, c, args)| (*id, (*c, args.clone())))
            .collect();
        let original = self.nodes.len();
        let readers = self.read_only_closures();
        let mut owners = Vec::new();
        let mut aliases = HashMap::new();
        for ClosureCall { call, body, args } in std::mem::take(&mut self.invocations) {
            #[cfg(test)]
            EXPANSIONS.set(EXPANSIONS.get() + 1);
            self.indirect.insert(call, (body.end, args.clone()));
            let key = (body.end, args.clone(), self.repeated.contains(&call));
            let mut mapped: HashMap<_, _> = args
                .into_iter()
                .enumerate()
                .map(|(i, v)| (body.start + 1 + i, v))
                .collect();
            // Effect summaries join the actuals at each formal. Ordered
            // copies below use the precise binding for this invocation.
            for (&param, &actual) in &mapped {
                if param >= body.end {
                    continue;
                }
                match &mut self.nodes[param] {
                    Node::Unknown => self.nodes[param] = Node::Join(vec![actual]),
                    Node::Join(v) => v.push(actual),
                    _ => {}
                }
            }
            if let Some(&root) = aliases.get(&key) {
                self.nodes[call] = Node::Join(vec![root]);
                continue;
            }
            let mut work = vec![body.start];
            for step in self
                .lambda_steps
                .get(&body.end)
                .into_iter()
                .flat_map(|(_, steps)| steps)
            {
                match step {
                    Step::Write(base, _, v, _) => work.extend([*base, *v]),
                    Step::Eval(id) => work.push(*id),
                    Step::Invoke(f, args, id, _) => {
                        work.extend([*f, *id]);
                        work.extend(args);
                    }
                    _ => {}
                }
            }
            let mut locals = Vec::new();
            while let Some(id) = work.pop() {
                let owner = if id < original {
                    id
                } else {
                    owners[id - original]
                };
                if !body.contains(&owner) || mapped.contains_key(&id) {
                    continue;
                }
                #[cfg(test)]
                CLOSURE_NODES.set(CLOSURE_NODES.get() + 1);
                let copy = self.add(Node::Unknown);
                owners.push(call);
                mapped.insert(id, copy);
                locals.push(id);
                self.nodes[id].each(|c| work.push(c));
                if let Some((target, args)) = self.indirect.get(&id) {
                    work.push(*target);
                    work.extend(args);
                }
                if let Some((_, args)) = observers.get(&id) {
                    work.extend(args);
                }
                if let Some(slots) = self.updates.get(&id) {
                    work.extend(slots.iter().map(|(_, v)| *v));
                }
            }
            #[cfg(test)]
            SUBSTITUTION_PEAK.set(SUBSTITUTION_PEAK.get().max(mapped.len()));
            let remap = |id| mapped.get(&id).copied().unwrap_or(id);
            for &id in &locals {
                let mut node = self.nodes[id].map(remap);
                if self.repeated.contains(&call) || self.repeated.contains(&id) {
                    self.repeated.insert(remap(id));
                    if let Node::Site(many, _) = &mut node {
                        *many = true;
                    }
                }
                self.nodes[remap(id)] = node;
                if let Some(&n) = self.initial.get(&id) {
                    self.initial.insert(remap(id), n);
                }
                if let Some((target, args)) = self.indirect.get(&id) {
                    self.indirect.insert(
                        remap(id),
                        (remap(*target), args.iter().copied().map(remap).collect()),
                    );
                }
                if let Some((c, args)) = observers.get(&id) {
                    self.observers_at.push((
                        remap(id),
                        *c,
                        args.iter().copied().map(remap).collect(),
                    ));
                }
                if let Some(slots) = self.updates.get(&id) {
                    let slots = slots.iter().map(|(k, v)| (k.clone(), remap(*v))).collect();
                    self.updates.insert(remap(id), slots);
                }
            }
            // Alias alternatives have no allocation identity. Compose their
            // subscriber-relative endpoints before another invocation reuses
            // this body; retaining the copied join ancestry duplicates the
            // same relation at every nesting level. Stop at this invocation's
            // inputs, so distinct callers and captures remain independent.
            if readers.contains(&body.end)
                && locals
                    .iter()
                    .any(|&id| matches!(self.nodes[id], Node::Select(..)))
            {
                self.compose_projections(&locals.iter().map(|&id| remap(id)).collect::<Vec<_>>());
            }
            self.compose_aliases(locals.iter().map(|&id| remap(id)));
            let root = remap(body.start);
            // Reusing an alias relation does not reuse executable calls.
            // Exported allocations and producers keep separate instances.
            // A read-only body whose result contains only its inputs can
            // share the relation even when it uses temporary holders.
            let identity_free = locals.iter().all(|&id| {
                !matches!(self.nodes[id], Node::Site(..) | Node::Call(..))
                    && !self.arities.contains_key(&id)
            });
            let returned_inputs = readers.contains(&body.end)
                && {
                    let local: HashSet<_> = locals.iter().map(|&id| remap(id)).collect();
                    matches!(&self.nodes[root], Node::Join(parts) if parts.iter().all(|v| !local.contains(v)))
                };
            if identity_free || returned_inputs {
                aliases.insert(key, root);
            }
            self.nodes[call] = Node::Join(vec![root]);
        }
    }
    fn compose_aliases(&mut self, ids: impl Iterator<Item = Id>) {
        let local: HashSet<_> = ids
            .filter(|&id| matches!(self.nodes[id], Node::Join(_)))
            .collect();
        let mut users: HashMap<Id, Vec<Id>> = HashMap::new();
        let mut leaves: HashMap<Id, HashSet<Id>> = HashMap::new();
        let mut pending = Vec::new();
        for &id in &local {
            let Node::Join(parts) = &self.nodes[id] else {
                unreachable!()
            };
            for &part in parts {
                if local.contains(&part) {
                    users.entry(part).or_default().push(id);
                } else if leaves.entry(id).or_default().insert(part) {
                    pending.push((id, part));
                }
            }
        }
        // Each endpoint crosses an alias dependency once, including cycles.
        // Storage-bearing nodes remain endpoints rather than being flattened.
        while let Some((id, leaf)) = pending.pop() {
            for &user in users.get(&id).into_iter().flatten() {
                if leaves.entry(user).or_default().insert(leaf) {
                    pending.push((user, leaf));
                }
            }
        }
        for id in local {
            let mut parts: Vec<_> = leaves.remove(&id).unwrap_or_default().into_iter().collect();
            parts.sort_unstable();
            self.nodes[id] = Node::Join(parts);
        }
    }

    fn resolve_invocations(&mut self, effect: &mut Effect, mut array_results: HashSet<Id>) {
        for &id in &self.repeated {
            if let Node::Site(repeated, _) = &mut self.nodes[id] {
                *repeated = true;
            }
        }
        self.expand_closures();
        // A closure forwarding a callback result preserves its actual
        // capability. Its caller checks uses of that result. Demanding a
        // writable root at the forwarding edge rejects even a pure read.
        if !array_results.is_empty() && !self.lambda_steps.is_empty() {
            let mut pending: Vec<_> = self.lambda_steps.values().map(|(root, _)| *root).collect();
            let mut seen = HashSet::new();
            while let Some(id) = pending.pop() {
                if seen.insert(id)
                    && !array_results.remove(&id)
                    && let Node::Join(arms) = &self.nodes[id]
                {
                    pending.extend(arms);
                }
            }
        }
        for stream in std::iter::once(&mut self.steps)
            .chain(self.lambda_steps.values_mut().map(|(_, steps)| steps))
        {
            for step in &mut *stream {
                if matches!(step, Step::Invoke(..)) {
                    effect.invokes = true;
                }
                if let Step::Eval(id) = *step
                    && let Some((target, actuals)) = self.indirect.get(&id)
                {
                    *step = Step::Invoke(
                        *target,
                        actuals.clone(),
                        id,
                        self.mutable_arguments.get(&id).cloned().unwrap_or_default(),
                    );
                    self.ordered.insert(id, Node::Plain);
                    // Lexical closures already contributed their witnesses
                    // to this declaration. Dynamic targets need replay.
                    effect.invokes |= !self.arities.contains_key(target);
                }
            }
            if !array_results.is_empty() {
                for step in std::mem::take(stream) {
                    let check = match &step {
                        Step::Invoke(_, _, out, _) if array_results.contains(out) => Some(*out),
                        _ => None,
                    };
                    stream.push(step);
                    if let Some(out) = check {
                        stream.push(Step::Writable(out));
                    }
                }
            }
        }
    }
    fn tail_exit(&mut self, value: Id) {
        if !self.exits.is_empty() {
            self.steps.push(Step::Exit(Some(self.exits.len())));
        }
        self.exits.push(value);
    }

    fn exit(&mut self, closure: Option<Id>, value: Id) {
        if let Some(root) = closure {
            let Node::Join(exits) = &mut self.nodes[root] else {
                unreachable!("closure exits")
            };
            exits.push(value);
        } else {
            self.exits.push(value);
        }
    }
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

impl Subscripts {
    // Forwarded storage projections also occur as operands in the scalar
    // observation sidecar. Keep definition IDs (map keys) at their original
    // evaluations and redirect only uses to the already evaluated value.
    fn remap_operands(&mut self, aliases: &[Id]) {
        let remap = |key: &mut Subscript| match key {
            Subscript::Value(id) | Subscript::Observation(id) | Subscript::Evaluation(_, id) => {
                *id = aliases[*id];
            }
            _ => {}
        };
        for key in &mut self.outputs {
            remap(key);
        }
        for (_, args) in self.projected.values_mut() {
            for id in args {
                *id = aliases[*id];
            }
        }
        for args in self.actuals.values_mut() {
            for (_, key) in args {
                remap(key);
            }
        }
        for inputs in self.writes.values_mut() {
            for key in inputs.iter_mut().flatten() {
                remap(key);
            }
        }
        for (_, inputs) in self.initializers.values_mut() {
            for key in inputs {
                remap(key);
            }
        }
        for id in self.choices.values_mut() {
            *id = aliases[*id];
        }
        for reader in self.readers.values_mut() {
            for (_, base, _) in &mut reader.loads {
                *base = aliases[*base];
            }
            remap(&mut reader.result);
        }
        for key in self
            .lambda_results
            .values_mut()
            .chain(self.indices.values_mut())
        {
            remap(key);
        }
        for load in self.loads.values_mut() {
            match load {
                ScalarLoad::Projection(base, _) => *base = aliases[*base],
                ScalarLoad::Read { operands, .. } => remap(operands),
            }
        }
        for (_, args) in &mut self.operations {
            for key in args {
                remap(key);
            }
        }
    }
    fn initialize(&mut self, id: Id, kind: Initializer, args: &[Id]) {
        let mut inputs: Vec<_> = args.iter().copied().map(Subscript::Value).collect();
        // Recover constants and computed arguments erased by containment.
        if let Some(actuals) = self.actuals.remove(&id) {
            for (slot, operand) in actuals {
                inputs[slot] = operand;
            }
        }
        if inputs
            .iter()
            .all(|k| !matches!(k, Subscript::Value(UNKNOWN | PLAIN)))
        {
            self.initializers.insert(id, (kind, inputs));
        }
    }

    fn text_id(texts: &mut HashMap<String, usize>, text: &str) -> usize {
        let next = texts.len();
        texts
            .get(text)
            .copied()
            .unwrap_or_else(|| *texts.entry(text.into()).or_insert(next))
    }

    // Only the declaration resolver can authorize structural comparison.
    // A private temporary can supply an observation even when it has a
    // mutable type. Once bound, its storage identity must survive.
    fn resolve_read(&mut self, id: Id, owner: ReadOwner, name: &str, scalar_result: bool) {
        if let Some(ScalarLoad::Read {
            operation,
            scalar,
            temporary,
            ..
        }) = self.loads.get_mut(&id)
            && (*temporary || scalar_result)
        {
            *scalar = scalar_result;
            *operation = Some((owner, Self::text_id(&mut self.texts, name)));
        }
    }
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

impl Origins {
    // Serialise occurrence identity by traversal order. Keep raw syntax
    // handles in the collector only, including for generated expressions
    // sharing a span.
    fn evaluation(&self, e: &Expr) -> Subscript {
        let mut seen = self.evaluations.borrow_mut();
        let next = seen.len();
        Subscript::Evaluation(*seen.entry(e.id()).or_insert(next), self.value(e))
    }
    fn local_site(&self, graph: &mut Payloads, span: Span) -> Option<Span> {
        if !self.starts.is_empty() {
            // Closure plans do not use the enclosing body's numbering.
            return None;
        }
        graph.subscripts.local.insert(span);
        Some(span)
    }

    fn assign(&mut self, graph: &mut Payloads, scopes: &Bindings, a: &AssignStmt) {
        let id = scopes.get(&a.name).map(|b| &b.0);
        self.store_inputs(scopes, &mut graph.subscripts, a.span, None, &a.value);
        let value = self.value(&a.value);
        if let Some(&Cell::Protected(target)) = id.and_then(|id| self.cells.get(id)) {
            graph.synchronized_writes.insert(a.span);
            graph.assignment(a.span, target, value, Role::cell(), &a.name);
            graph
                .steps
                .push(Step::Write(target, Role::cell(), value, Some(a.span)));
            self.field_version += 1;
        } else if let Some(&id) = id
            && let Node::Join(v) = &mut graph.nodes[id]
        {
            v.push(value);
            if let Some(&Cell::Local(cell)) = self.cells.get(&id) {
                let site = self.local_site(graph, a.span);
                graph
                    .steps
                    .push(Step::Write(cell, Role::cell(), value, site));
            }
        } else {
            graph.assignments.push((a.name.clone(), value));
        }
    }

    fn read(&self, raw: &mut Raw, id: Id, path: Option<&Arc<Receiver>>) -> Id {
        let read = match self.cells.get(&id) {
            Some(&Cell::Protected(cell)) => {
                let read = raw.payloads.add(Node::Select(cell, Role::GuardedCell));
                if let Some(path) = path {
                    raw.receivers
                        .push((path.clone(), Invocation::ScalarResult(read)));
                }
                read
            }
            Some(&Cell::Local(cell)) => {
                // A local has a weak union for containment, but ordered
                // replay needs the binding version at this use.
                let read = raw.payloads.add(Node::Join(vec![id]));
                raw.payloads
                    .ordered
                    .insert(read, Node::Select(cell, Role::cell()));
                read
            }
            None => return id,
        };
        raw.payloads.steps.push(Step::Eval(read));
        read
    }

    fn value(&self, e: &Expr) -> Id {
        self.values.get(&e.id()).copied().unwrap_or(UNKNOWN)
    }
    fn member_store(&self, scopes: &Bindings, graph: &mut Payloads, stmt: &Stmt) {
        match stmt {
            Stmt::IndexAssign(a) => {
                self.store_inputs(
                    scopes,
                    &mut graph.subscripts,
                    a.span,
                    Some(&a.index),
                    &a.value,
                );
                graph.assignment(
                    a.span,
                    self.value(&a.array),
                    self.value(&a.value),
                    Role::Element,
                    "[]",
                );
            }
            Stmt::FieldAssign(a) => {
                self.store_inputs(scopes, &mut graph.subscripts, a.span, None, &a.value);
                graph.assignment(
                    a.span,
                    self.value(&a.object),
                    self.value(&a.value),
                    Role::Field(a.field.clone()),
                    &a.field,
                );
            }
            Stmt::StaticFieldAssign(a) => {
                self.store_inputs(scopes, &mut graph.subscripts, a.span, None, &a.value);
                let site = self.local_site(graph, a.span);
                graph.static_assignment(a.span, &a.field, self.value(&a.value), site);
            }
            _ => unreachable!("member store"),
        }
    }

    fn array_literal(&self, graph: &mut Payloads, scopes: &Bindings, elements: &[Expr]) -> Id {
        let (values, items) = elements
            .iter()
            .map(|e| {
                let value = self.value(e);
                let item = if value == UNKNOWN || self.summary_operand(scopes, e) {
                    self.subscript(scopes, &mut graph.subscripts, e, ScalarUse::Summary)
                } else {
                    Subscript::Value(value)
                };
                (value, item)
            })
            .unzip();
        let id = graph.site(Role::Element, values);
        graph
            .subscripts
            .initializers
            .insert(id, (Initializer::Array, items));
        id
    }

    fn computed(&self, scopes: &Bindings, e: &Expr) -> bool {
        match &e.kind {
            ExprKind::Ternary { .. } | ExprKind::Match { .. } => true,
            ExprKind::Var { name }
                if let Some((_, Some(Subscript::Operation(_)))) = scopes.get(name) =>
            {
                true
            }
            _ => self.value(e) == PLAIN,
        }
    }

    fn summary_operand(&self, scopes: &Bindings, expr: &Expr) -> bool {
        self.computed(scopes, expr) || matches!(expr.kind, ExprKind::MethodCall { .. })
    }

    fn store_inputs(
        &self,
        scopes: &Bindings,
        keys: &mut Subscripts,
        at: Span,
        index: Option<&Expr>,
        rhs: &Expr,
    ) {
        let index = index.map(|expr| self.subscript(scopes, keys, expr, ScalarUse::Index));
        // A projected value may become Plain only after type resolution.
        // Save its load and call dependencies before that information is lost.
        let rhs_id = self.value(rhs);
        let value = if self.computed(scopes, rhs) {
            Some(self.subscript(scopes, keys, rhs, ScalarUse::Stored))
        } else {
            if rhs_id > PLAIN
                && matches!(
                    rhs.kind,
                    ExprKind::Index { .. }
                        | ExprKind::FieldAccess { .. }
                        | ExprKind::Call { .. }
                        | ExprKind::MethodCall { .. }
                        | ExprKind::StaticCall { .. }
                )
            {
                self.subscript(scopes, keys, rhs, ScalarUse::Stored);
            }
            None
        };
        if index.is_some() || value.is_some() {
            keys.writes.insert(at, [index, value]);
        }
    }

    fn result(&self, scopes: &Bindings, graph: &mut Payloads, expr: &Expr) {
        let id = self.value(expr);
        let key = if self.summary_operand(scopes, expr) {
            self.subscript(scopes, &mut graph.subscripts, expr, ScalarUse::Summary)
        } else {
            Subscript::Value(id)
        };
        graph.subscripts.outputs.push(key);
    }

    fn subscript(
        &self,
        scopes: &Bindings,
        keys: &mut Subscripts,
        root: &Expr,
        usage: ScalarUse,
    ) -> Subscript {
        let index_use = usage == ScalarUse::Index;
        // Only descend through pure operators. A call keeps its own
        // identity unless resolution proves a deterministic builtin read.
        use SubscriptTask::*;
        let mut pending = Vec::new();
        let mut operands = Vec::new();
        let mut locals = super::super::scopes::Scopes::default();
        let mut position = 0;
        let mut text = |s: &String| Subscript::Text(Subscripts::text_id(&mut keys.texts, s));
        let mut combine = |op, lhs, rhs| {
            keys.operations.push((op, [lhs, rhs]));
            Subscript::Operation(keys.operations.len() - 1)
        };
        let mut temporary = index_use;
        let mut task = Visit(root);
        loop {
            let value = match task {
                Number(key) => key,
                Array(elements) => {
                    for item in elements.iter().rev() {
                        pending.extend([Apply(Operator::ArrayItem), Visit(item)]);
                    }
                    Subscript::EmptyArray
                }
                Read(id, parent) => {
                    temporary = parent;
                    let inputs = operands.pop().expect("read operands");
                    keys.loads.insert(
                        id,
                        ScalarLoad::Read {
                            operation: None,
                            scalar: false,
                            operands: inputs,
                            temporary,
                            index_use,
                        },
                    );
                    Subscript::Observation(id)
                }
                Project(id, parent) => {
                    temporary = parent;
                    // The operand walk registered the temporary that supplies
                    // this load. The load itself includes its memory version.
                    operands.pop().expect("index receiver");
                    Subscript::Value(id)
                }
                EnterArm(pattern) => {
                    locals.push();
                    task = PatternPart(pattern);
                    continue;
                }
                PatternPart(pattern) => pattern_operand(
                    pattern,
                    &mut pending,
                    &mut locals,
                    &mut position,
                    &mut text,
                    &mut combine,
                ),
                Joined(result) => {
                    let key = operands.pop().expect("choice result");
                    if let Subscript::Operation(op) = key
                        && result > PLAIN
                    {
                        keys.choices.insert(op, result);
                    }
                    key
                }
                Apply(op) => {
                    if op == Operator::MatchArm {
                        locals.pop();
                    }
                    let rhs = operands.pop().expect("right operand");
                    let lhs = operands.pop().expect("left operand");
                    combine(op, lhs, rhs)
                }
                Visit(e) => match &e.kind {
                    ExprKind::Integer { value } => Subscript::Literal(*value),
                    ExprKind::Float { value } => Subscript::Float(value.to_bits()),
                    ExprKind::Bool { value } => Subscript::Bool(*value),
                    ExprKind::Char { value } => Subscript::Char(*value),
                    ExprKind::String { value } => text(value),
                    ExprKind::Var { name }
                        if locals.len() > 0
                            && let Some(&slot) = locals.get(name) =>
                    {
                        slot
                    }
                    ExprKind::Var { name } => match scopes.get(name) {
                        Some((_, Some(key))) => *key,
                        // Reassigned locals are loads of the current binding cell.
                        // Their value number includes the reaching write version.
                        _ if self.value(e) > PLAIN => Subscript::Value(self.value(e)),
                        _ => self.evaluation(e),
                    },
                    ExprKind::FieldAccess { object, field, .. } if self.value(e) > PLAIN => {
                        let id = self.value(e);
                        keys.loads.entry(id).or_insert_with(|| {
                            ScalarLoad::Projection(self.value(object), Role::Field(field.clone()))
                        });
                        Subscript::Value(id)
                    }
                    ExprKind::Index { .. } if index_use && literal_receiver(e) => {
                        // Only the scalar result reaches the consuming index.
                        // Include the ordered inputs and every selector, and
                        // leave the literal's storage identity untouched.
                        let mut base = e;
                        while let ExprKind::Index { array, index } = &base.kind {
                            let id = self.value(base);
                            pending.push(Apply(Operator::Index));
                            // An inner index already has a number, unless it
                            // needs the pattern bindings of this enclosing arm.
                            pending.push(match keys.indices.get(&id) {
                                Some(&key) if locals.len() == 0 => Number(key),
                                _ => Visit(index),
                            });
                            base = array;
                        }
                        task = Visit(base);
                        continue;
                    }
                    ExprKind::ArrayLiteral { elements } if index_use => {
                        task = Array(elements);
                        continue;
                    }
                    ExprKind::MethodCall { .. }
                    | ExprKind::Call { .. }
                    | ExprKind::StaticCall { .. }
                        if self.value(e) > PLAIN && e.spawn_keyword().is_none() =>
                    {
                        let id = self.value(e);
                        if usage == ScalarUse::Summary
                            && !matches!(e.kind, ExprKind::MethodCall { .. })
                            && !temporary
                        {
                            Subscript::Value(id)
                        } else if usage == ScalarUse::Summary
                            && locals.len() == 0
                            && let Some(ScalarLoad::Read {
                                temporary: nested, ..
                            }) = keys.loads.get_mut(&id)
                        {
                            *nested |= temporary;
                            Subscript::Observation(id)
                        } else {
                            pending.push(Read(id, std::mem::replace(&mut temporary, true)));
                            task = read_operands(&mut pending, e);
                            continue;
                        }
                    }
                    ExprKind::Index { array, .. } if self.value(e) > PLAIN => {
                        let id = self.value(e);
                        keys.loads.entry(id).or_insert_with(|| {
                            ScalarLoad::Projection(self.value(array), Role::Element)
                        });
                        if matches!(array.kind, ExprKind::MethodCall { .. }) {
                            pending.push(Project(id, std::mem::replace(&mut temporary, true)));
                            task = Visit(array);
                            continue;
                        }
                        Subscript::Value(id)
                    }
                    ExprKind::Binary { data } => {
                        pending.push(Apply(Operator::Binary(std::mem::discriminant(&data.op))));
                        pending.push(Visit(&data.rhs));
                        task = Visit(&data.lhs);
                        continue;
                    }
                    ExprKind::Unary { data } => {
                        pending.push(Apply(Operator::Unary(std::mem::discriminant(&data.op))));
                        operands.push(Subscript::Literal(0));
                        task = Visit(&data.expr);
                        continue;
                    }
                    ExprKind::Ternary { data } => {
                        pending.extend([
                            Joined(self.value(e)),
                            Apply(Operator::Choice),
                            Apply(Operator::Branches),
                            Visit(&data.else_expr),
                            Visit(&data.then_expr),
                        ]);
                        task = Visit(&data.condition);
                        continue;
                    }
                    ExprKind::Match { data } => {
                        let mark = pending.len();
                        if subscript_arms(
                            &mut pending,
                            &data.arms,
                            self.value(e),
                            usage == ScalarUse::Controller && e.id() == root.id(),
                        ) && !data.arms.is_empty()
                        {
                            task = Visit(&data.scrutinee);
                            continue;
                        }
                        pending.truncate(mark);
                        self.evaluation(e)
                    }
                    _ => self.evaluation(e),
                },
            };
            let Some(next) = pending.pop() else {
                return value;
            };
            operands.push(value);
            task = next;
        }
    }

    fn select(
        &mut self,
        raw: &mut Raw,
        base: Id,
        path: Option<&Arc<Receiver>>,
        role: Role,
        subscript: Option<Subscript>,
    ) -> Id {
        if matches!(role, Role::Element)
            && matches!(raw.payloads.nodes[base],Node::Site(_,ref slots) if slots.iter().any(|(r,_)| *r==Role::Element))
        {
            return raw.payloads.add(Node::Select(base, role));
        }
        let Some(path) = path else { return UNKNOWN };
        if base == UNKNOWN {
            return UNKNOWN;
        }
        // A read can only be reused within one reaching definition.
        let version = self.field_version;
        *self
            .selections
            .entry((base, role.clone(), version, subscript))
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

pub(crate) mod order;
pub(super) use order::join_orders;
#[cfg(test)]
pub(crate) use order::{FORWARD_BINDINGS, JOURNAL_BODIES};
#[cfg(test)]
pub(crate) use order::{LEXICAL_WRITES, WITHOUT_PROOFS};
pub(crate) use order::{Plan, Step, method_fingerprint};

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
impl Controls {
    // Mark every open defer of the current closure depth when its body calls
    // the builtin: a nested defer's `recover()` also makes each enclosing
    // defer a recovery point, while a lambda body runs only when called.
    // Open defers of one depth are the top of the stack, and marking stops at
    // the first marked one (everything below it is already marked), so each
    // defer is marked at most once.
    fn direct_recover(
        &mut self,
        event: &AstEvent<'_>,
        depth: usize,
        unshadowed: impl FnOnce() -> bool,
    ) {
        if let AstEvent::Expr(Expr {
            kind: ExprKind::Call { data },
            ..
        }) = event
            && data.callee == "recover"
            && self
                .recovering
                .last()
                .is_some_and(|(open, _)| *open == depth)
            && unshadowed()
        {
            for (open, recovers) in self.recovering.iter_mut().rev() {
                if *open != depth || *recovers {
                    break;
                }
                *recovers = true;
            }
        }
    }
    fn record(&mut self, event: &AstEvent<'_>, flow: &mut Origins, raw: &mut Raw) {
        use storage::Boundary as B;
        let before = raw.payloads.steps.len();
        match *event {
            AstEvent::EnterScope => self.scope_marks.push(self.deferred.len()),
            AstEvent::ExitScope => {
                let mark = self.scope_marks.pop().expect("entered storage scope");
                for body in self.deferred.drain(mark..).rev() {
                    Step::cleanup(&mut raw.payloads.steps, body);
                }
            }
            AstEvent::Stmt(Stmt::Defer(d)) => {
                self.registration
                    .push((recovery_loans::captured_call(&d.body), before));
                self.recovering.push((flow.starts.len(), false));
                flow.field_version += 1;
            }
            AstEvent::ExitStmt(Stmt::Defer(_)) => {
                let (_, mark) = self.registration.pop().expect("deferred operation");
                let (_, recovers) = self.recovering.pop().expect("deferred operation");
                self.deferred
                    .push(Step::register(&mut raw.payloads.steps, mark, recovers));
                flow.field_version += 1;
            }
            AstEvent::Stmt(Stmt::If(s)) => {
                self.blocks.insert(s.then_block.id, B::Fork);
                if let Some(b) = &s.else_block {
                    self.blocks.insert(b.id, B::Arm);
                }
            }
            AstEvent::Stmt(Stmt::For(s)) => {
                self.blocks.insert(s.body.id, B::Repeat);
            }
            AstEvent::Stmt(Stmt::While(stmt)) => {
                self.loops += 1;
                // A literal true condition supplies no zero-trip exit.
                if !matches!(stmt.cond.kind, ExprKind::Bool { value: true }) {
                    self.blocks.insert(stmt.body.id, B::Test);
                }
                raw.payloads.steps.push(Step::Control(B::While))
            }
            AstEvent::Block(b) => {
                if let Some((i, n)) = self.cases.remove(&b.id) {
                    if i > 0 {
                        raw.payloads.steps.push(Step::Control(B::Arm));
                    }
                    if i + 1 < n {
                        raw.payloads.steps.push(Step::Control(B::Fork));
                    }
                }
                if let Some(control) = self.blocks.remove(&b.id) {
                    if matches!(control, B::Repeat) {
                        self.loops += 1;
                    }
                    raw.payloads.steps.push(Step::Control(control));
                }
            }
            AstEvent::ExitStmt(Stmt::If(_)) => raw.payloads.steps.push(Step::Control(B::Join)),
            AstEvent::ExitStmt(Stmt::For(_) | Stmt::While(_)) => {
                self.loops -= 1;
                raw.payloads.steps.push(Step::Control(B::Done))
            }
            AstEvent::Expr(e) => {
                if let Some(control) = self.branches.remove(&e.id()) {
                    raw.payloads.steps.push(Step::Control(control));
                }
                if let ExprKind::Match { data } = &e.kind {
                    for (i, arm) in data.arms.iter().enumerate() {
                        self.arms.insert(arm.pattern.id(), (i, data.arms.len()));
                        if i + 1 < data.arms.len() {
                            for guard in &arm.guard {
                                self.guards.insert(guard.expr().id());
                            }
                        }
                    }
                }
                if let ExprKind::Select { data } = &e.kind {
                    for (i, case) in data.cases.iter().enumerate() {
                        self.cases.insert(case.body.id, (i, data.cases.len()));
                    }
                }
                if let ExprKind::Binary { data } = &e.kind
                    && matches!(data.op, BinOp::And | BinOp::Or)
                {
                    self.branches.insert(data.rhs.id(), B::Fork);
                }
                if let ExprKind::Ternary { data } = &e.kind {
                    self.branches.insert(data.then_expr.id(), B::Fork);
                    self.branches.insert(data.else_expr.id(), B::Arm);
                }
            }
            AstEvent::ExitExpr(e) => {
                if let Some((Some(id), mark)) = self.registration.last_mut()
                    && *id == e.id()
                {
                    *mark = before;
                }
                Step::evaluate(&mut raw.payloads.steps, e, || {
                    recovery_loans::unresolved_may_panic(e)
                });
            }
            AstEvent::Pattern(p) if self.arms.contains_key(&p.id()) => {
                let (i, len) = self.arms[&p.id()];
                if i > 0 {
                    raw.payloads.steps.push(Step::Control(B::Arm));
                }
                if i + 1 < len {
                    raw.payloads.steps.push(Step::Control(B::Fork));
                }
            }
            AstEvent::ExitStmt(Stmt::FieldAssign(a)) => {
                raw.payloads.steps.push(Step::Write(
                    flow.value(&a.object),
                    Role::Field(a.field.clone()),
                    flow.value(&a.value),
                    Some(a.span),
                ));
            }
            AstEvent::ExitStmt(Stmt::IndexAssign(a)) => Step::indexed_write(
                &mut raw.payloads.steps,
                Step::Write(
                    flow.value(&a.array),
                    Role::Element,
                    flow.value(&a.value),
                    Some(a.span),
                ),
            ),
            AstEvent::ExitStmt(Stmt::Return(_)) => {
                let exit = flow.starts.is_empty().then_some(raw.payloads.exits.len());
                raw.payloads.steps.push(Step::Exit(exit));
            }
            AstEvent::Stmt(Stmt::Break(_)) => raw.payloads.steps.push(Step::Control(B::Break)),
            AstEvent::Stmt(Stmt::Continue(_)) => {
                raw.payloads.steps.push(Step::Control(B::Continue))
            }
            _ => {}
        }
        if before != raw.payloads.steps.len() {
            flow.field_version += 1;
        }
    }
}

// Keep expression evaluation order in sync with select and output lowering.
fn plan_operands<'a>(
    e: &'a Expr,
    walk: &mut AstWalk<'a>,
    display_sites: &HashSet<Span>,
    display_args: &mut HashMap<ExprId, (Span, usize)>,
    joins: &mut HashMap<*const u8, (ExprId, bool)>,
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
                    joins.insert(binding.as_ptr(), (task.id(), *cancel_aware));
                    walk.push(AstEvent::Bind(binding));
                }
                SelectCaseKind::Recv { binding, .. } => walk.push(AstEvent::Bind(binding)),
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

impl Origins {
    fn begin_lambda(
        &mut self,
        lambda: Expr<&LambdaExpr>,
        raw: &mut Raw,
        bindings: &mut HashMap<String, Id>,
    ) {
        let root = raw.payloads.add(Node::Join(Vec::new()));
        self.starts.push(root);
        if let Some(ty) = &lambda.kind.return_type {
            raw.payloads.lambda_returns.insert(root, ty.clone());
        }
        self.call_marks
            .push((raw.payloads.invocations.len(), raw.payloads.steps.len()));
        self.field_version += 1;
        // Parameter placeholders immediately follow the exit node.
        for param in &lambda.kind.params {
            bindings.insert(param.name.clone(), raw.payloads.add(Node::Unknown));
        }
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
    let mut walk = AstWalk::new(AstEvent::Block(body));
    while let Some(event) = walk.next() {
        #[cfg(test)]
        FRESH_RETURN_EVENTS.set(FRESH_RETURN_EVENTS.get() + 1);
        controls.record(&event, &mut flow, raw);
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
                    let base = flow.values.get(&task).copied().unwrap_or(UNKNOWN);
                    if wrapped {
                        raw.payloads.add(Node::Site(
                            false,
                            vec![(Role::Payload("Ok".into(), 0), base)],
                        ))
                    } else {
                        base
                    }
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
impl Proofs {
    pub(super) fn synchronized_write_witnesses(&self) -> HashSet<Span> {
        let mut candidates = HashSet::new();
        let mut ordinary = HashSet::new();
        for body in &self.bodies {
            for at in body.writes.keys() {
                if body.synchronized_writes.contains(at) {
                    candidates.insert(*at);
                } else {
                    ordinary.insert(*at);
                }
            }
        }
        candidates.retain(|at| !ordinary.contains(at));
        candidates
    }

    // Only a private, non-escaping function can have a closed entry.
    // Count syntactic uses independently of the summary collector: if
    // any use has no matching resolved call, retain the open input.
    pub(super) fn private_inputs(&mut self, decls: &Declarations<'_>, raws: &[Raw]) {
        for (i, f) in decls.functions.iter().enumerate() {
            self.named.insert(f.span, i);
            if f.public() {
                continue;
            }
            let slots: Vec<_> = f
                .params
                .iter()
                .enumerate()
                .filter_map(|(i, p)| match &p.ty {
                    Type::Fn(..) | Type::Closure(..) => Some(CallbackSlot::Direct(i)),
                    Type::FixedArray(item, n)
                        if *n != 0
                            && p.mode == ParamMode::Value
                            && matches!(**item, Type::Fn(..) | Type::Closure(..)) =>
                    {
                        Some(CallbackSlot::Elements(i, *n))
                    }
                    _ => None,
                })
                .collect();
            if !slots.is_empty() {
                self.closed.insert(i, (f.span, 0, slots));
            }
        }
        if self.closed.is_empty() {
            return;
        }
        // Bodies may be offloaded. Use the retained lexical inputs, before
        // call resolution and before the weak graph duplicates any sites.
        for raw in raws {
            for (owner, name, span) in &raw.calls {
                if owner.is_none()
                    && let Some(i) = decls.function_names.lookup(span.file_id, name)
                    && let Some((_, n, _)) = self.closed.get_mut(&i)
                {
                    *n += 1;
                }
            }
        }
        let mut inspect = |e: &Expr| {
            for event in AstWalk::new(AstEvent::Expr(e)) {
                let AstEvent::Expr(e) = event else { continue };
                let name = match &e.kind {
                    ExprKind::Call { data } => &data.callee,
                    ExprKind::Var { name } => name,
                    _ => continue,
                };
                if let Some(i) = decls.function_names.lookup(e.span().file_id, name) {
                    self.closed.remove(&i);
                }
            }
        };
        for c in &decls.classes {
            for e in c.fields.iter().filter_map(|f| f.initializer.as_ref()) {
                inspect(e);
            }
        }
        for f in &decls.functions {
            for e in f.requires.iter().chain(&f.ensures) {
                inspect(e);
            }
        }
    }
    pub(super) fn retain_hazards(&mut self, caller: Id, g: &Payloads) {
        // A pruned body is not a complete declaration-obligation graph.
        self.bodies[caller].capability_opaque = true;
        self.bodies[caller].unstable = g.unstable || g.storage_opaque() || g.unsupported;
        // Keep only the access proof. Scalar bodies have no storage to replay.
        if !g.storage_opaque()
            && !g.unsupported
            && let Some(path) = order::Summary::scalar(g)
        {
            self.scalar_inputs.insert(caller, path);
        }
        // Even a computation without storage operands can unwind through
        // the caller's registered cleanups, for example a scalar division.
        if g.steps
            .iter()
            .any(|step| matches!(step, Step::Control(storage::Boundary::Panic)))
        {
            self.bodies[caller]
                .steps
                .push(Step::Control(storage::Boundary::Panic));
        }
    }
    pub(super) fn constructor(&self, class: Option<usize>, caller: usize) -> bool {
        class.and_then(|c| self.constructors.get(&c)) == Some(&caller)
    }
    pub(super) fn new(n: usize, constructors: HashMap<Id, Id>) -> Self {
        Self {
            constructors,
            bodies: vec![Payloads::default(); n],
            closed: HashMap::new(),
            named: HashMap::new(),
            escaped: HashSet::new(),
            users: vec![vec![]; n],
            missing: vec![0; n],
            families: vec![],
            plain: HashSet::new(),
            scalar_inputs: HashMap::new(),
        }
    }
    pub(super) fn add(
        &mut self,
        caller: usize,
        class: Option<usize>,
        resolver: &mut ReceiverResolver<'_, '_>,
        effect: &mut Effect,
    ) {
        effect.fresh_container = false;
        let mut graph = std::mem::take(&mut resolver.payloads);
        if !self.closed.is_empty() {
            for node in &graph.nodes {
                if let Node::Named(span) = node {
                    self.escaped.insert(*span);
                }
            }
        }
        for (name, value) in std::mem::take(&mut graph.assignments) {
            if let Some(&(i, _)) = resolver.params.get(name.as_str()) {
                graph.replacements.push((i, value));
            } else {
                graph.opaque = true;
            }
        }
        if let Some(c) = class.filter(|_| self.constructor(class, caller)) {
            let this = resolver.params["self"].0;
            let slots = resolver.decls.classes[c]
                .fields
                .iter()
                .filter(|f| !f.is_static())
                .map(|f| (Role::Field(f.name.clone()), PLAIN))
                .collect();
            let receiver = graph.add(Node::Site(false, slots));
            for node in &mut graph.nodes {
                if matches!(node,Node::Parameter(i) if *i==this) {
                    *node = Node::Join(vec![receiver]);
                }
            }
            graph.exits = vec![receiver];
            // Keep the established opaque-call check for a constructor
            // taking aggregate arguments without any receiver slots.
            let owner = resolver.decls.classes[c];
            effect.unknown |= this != 0 && !owner.fields.iter().any(|f| !f.is_static());
            if let Some(base) = &owner.base_class {
                graph.opaque = true;
                if let Some(init) = resolver
                    .decls
                    .class_names
                    .lookup(owner.span.file_id, &base.spelling())
                    .and_then(|id| self.constructors.get(&id))
                {
                    self.users[*init].push(caller);
                    self.missing[caller] += 1;
                }
            }
        }
        if !graph.callbacks.is_empty() {
            for stream in std::iter::once(&mut graph.steps)
                .chain(graph.lambda_steps.values_mut().map(|(_, steps)| steps))
            {
                for step in std::mem::take(stream) {
                    if let Step::Eval(id) = step
                        && let Some(actions) = graph
                            .call_sites
                            .get(&id)
                            .and_then(|s| graph.callbacks.remove(s))
                    {
                        stream.extend(actions);
                    } else {
                        stream.push(step);
                    }
                }
            }
        }
        graph.mutations.clear();
        let file = resolver.file;
        let decls = resolver.decls;
        use crate::semantic::builtin_types::{self, BuiltinTypeId as B};
        let mut array_results = HashSet::new();
        for dep in std::mem::take(&mut graph.pending) {
            match dep {
                Pending::Allocation(owner, id, method, args) => {
                    graph.resolve_allocation(decls, file, &owner, id, &method, &args);
                }
                Pending::Variant(owner, name, id, args) => {
                    graph.resolve_static(decls, file, owner, name, id, args);
                }
                Pending::Object(owner, id, args) => {
                    if let Some(c) = decls.class_names.lookup(file, &owner) {
                        let class = decls.classes[c];
                        if let Some(&callee) = self.constructors.get(&c) {
                            graph.nodes[id] = Node::Call(callee, args);
                            self.users[callee].push(caller);
                            self.missing[caller] += 1;
                        } else if class.constructors.is_empty() && class.base_class.is_none() {
                            let mut fields = class.fields.iter().filter(|f| !f.is_static());
                            let slots: Vec<_> = args
                                .iter()
                                .zip(fields.by_ref())
                                .map(|(&arg, field)| (Role::Field(field.name.clone()), arg))
                                .collect();
                            if slots.len() == args.len() && fields.next().is_none() {
                                graph
                                    .subscripts
                                    .initialize(id, Initializer::Object(c), &args);
                            }
                            graph.nodes[id] = Node::Site(false, slots);
                        } else if class.fields.iter().all(|f| scalar(&f.ty))
                            && class.base_class.is_none()
                            && args
                                .iter()
                                .all(|&id| matches!(graph.nodes[id], Node::Plain))
                        {
                            graph.nodes[id] = Node::Site(false, Vec::new());
                        } else {
                            graph.opaque = true;
                        }
                    }
                }
                Pending::Call(name, id, args) => {
                    if let Some(&(slot, ty)) = resolver.params.get(name.as_str()) {
                        // An Array result from a callback parameter promises
                        // a writable root. Check the actual result alone.
                        if matches!(ty, Type::Fn(_,out) | Type::Closure(_,out) if builtin_types::is(out,B::Array))
                        {
                            array_results.insert(id);
                        }
                        let target = graph.add(Node::Parameter(slot));
                        graph.indirect.insert(id, (target, args));
                        continue;
                    }
                    if let Some(callee) = decls.function_names.lookup(file, &name) {
                        if decls.functions[callee].return_type == Type::Never {
                            graph.nodes[id] = Node::Diverge;
                            graph.observers.push(callee);
                        } else if scalar(&decls.functions[callee].return_type)
                            || decls.functions[callee].return_type == Type::Void
                        {
                            graph.observers_at.push((id, callee, args));
                            graph.nodes[id] = Node::Plain;
                            graph.observers.push(callee);
                        } else {
                            #[cfg(test)]
                            ACTUALS.set(ACTUALS.get() + args.len());
                            graph.nodes[id] = Node::Call(callee, args);
                            self.users[callee].push(caller);
                            self.missing[caller] += 1;
                        }
                    } else if FreeBuiltin::from_name(&name) == Some(FreeBuiltin::Join) {
                        graph.unstable = true;
                        graph.nodes[id] = Node::task_outputs(args);
                    } else if name == "panic" {
                        graph.nodes[id] = Node::Diverge;
                        graph.panic_only.insert(id);
                    } else if matches!(name.as_str(), "Some" | "Ok" | "Err") && args.len() == 1 {
                        graph.variant(id, name, args[0]);
                    } else if FreeBuiltin::from_name(&name)
                        .is_some_and(FreeBuiltin::storage_independent)
                        || output_call(&decls.function_names, file, &name)
                        || matches!(
                            FreeBuiltin::from_name(&name),
                            Some(FreeBuiltin::Format | FreeBuiltin::Recover)
                        )
                    {
                        graph.unstable = true;
                        graph.nodes[id] = Node::Plain;
                        // This certificate excludes storage rebinding, not
                        // runtime effects. Ordered calls and arguments remain.
                        graph.panic_only.insert(id);
                    } else {
                        graph.opaque = true;
                    }
                }
            }
        }
        graph.resolve_invocations(effect, array_results);
        self.bodies[caller] = graph;
    }

    // Reuse the dispatch DAG, including all overrides and inherited
    // implementations. A missing or cyclic target never proves freshness.
    pub(super) fn dispatch(&mut self, reverse: &[Vec<Id>], entries: &[Entry<'_>]) {
        let n = entries.len();
        self.users.resize_with(reverse.len(), Vec::new);
        self.missing.resize(reverse.len(), 0);
        self.families.resize_with(reverse.len(), Vec::new);
        for (i, entry) in entries.iter().enumerate() {
            self.bodies[i].scalar_result = scalar(entry.4);
            if !self.constructor(entry.1, i) && (scalar(entry.4) || matches!(entry.4, Type::Void)) {
                self.plain.insert(i);
            }
            for node in &self.bodies[i].nodes {
                if let Node::Call(callee, _) = node
                    && *callee >= n
                {
                    self.users[*callee].push(i);
                    self.missing[i] += 1;
                }
            }
        }
        for (callee, users) in reverse.iter().enumerate() {
            for &caller in users {
                if caller >= n {
                    self.families[caller].push(callee);
                    self.users[callee].push(caller);
                    self.missing[caller] += 1;
                }
            }
        }
    }

    // The effect and value graphs have different edges (in particular,
    // object construction). Preserve this upper bound even through a cycle
    // or a withdrawn summary. Precise summaries still select individual slots.
    pub(super) fn propagate_external(&self, facts: &mut [Effect], reverse: &[Vec<Id>]) {
        let mut work: Vec<_> = facts
            .iter()
            .enumerate()
            .filter_map(|(i, e)| e.may_external.then_some(i))
            .collect();
        while let Some(id) = work.pop() {
            for &caller in reverse[id].iter().chain(&self.users[id]) {
                if !std::mem::replace(&mut facts[caller].may_external, true) {
                    work.push(caller);
                }
            }
        }
    }

    // Scalar observers may acquire a transitive write after the storage
    // equations have been solved. Withdraw dependent return proofs too.
    pub(super) fn invalidate_observers(&self, facts: &mut [Effect]) {
        let mut queue = Vec::new();
        for (id, g) in self.bodies.iter().enumerate() {
            if g.observers
                .iter()
                .any(|&c| facts[c].unknown || facts[c].write.is_some())
                || self.plain.contains(&id) && (facts[id].unknown || facts[id].write.is_some())
            {
                queue.push(id);
            }
        }
        let mut seen = HashSet::new();
        while let Some(id) = queue.pop() {
            if !seen.insert(id) {
                continue;
            }
            facts[id].summary = None;
            facts[id].payload_parameters = None;
            queue.extend(&self.users[id]);
        }
    }
    pub(super) fn solve(&self, facts: &mut [Effect]) -> Solved {
        let mut missing = self.missing.clone();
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
            arena.caller = i;
            if i >= self.bodies.len() {
                if !self.families[i].is_empty() {
                    let root = arena.join(self.families[i].iter().map(|&c| results[c]).collect());
                    results[i] = root;
                    arena.describe(root, &mut facts[i]);
                }
            } else if self.plain.contains(&i) {
                let g = &self.bodies[i];
                arena.reduce(g, &results, &mut facts[i]);
                if !facts[i].unknown && facts[i].write.is_none() {
                    results[i] = PLAIN;
                }
            } else if let graph = &self.bodies[i]
                && !graph.exits.is_empty()
            {
                let opaque = graph.storage_opaque()
                    || graph
                        .observers
                        .iter()
                        .any(|&c| facts[c].unknown || facts[c].write.is_some());
                let root = arena.reduce(graph, &results, &mut facts[i]);
                let effect = &mut facts[i];
                arena.describe(root, effect);
                if opaque {
                    effect.payload_parameters = None;
                    effect.summary = None;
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
        for (i, effect) in facts.iter_mut().enumerate() {
            if missing[i] != 0 && self.bodies.get(i).is_some_and(Payloads::has_actions) {
                effect.unknown = true;
            }
        }
        arena.solve_capability_demands(self, facts);
        Solved { arena }
    }
}

pub(super) struct Solved {
    pub(super) arena: Arena,
}
impl Solved {
    pub(super) fn finish(self, facts: &mut [Effect]) {
        let nodes = Arc::new(self.arena.nodes);
        for effect in facts {
            for value in effect
                .replacements
                .values_mut()
                .flatten()
                .chain(effect.installations.iter_mut().map(|s| &mut s.value))
            {
                value.nodes = nodes.clone();
            }

            if let Some(summary) = &mut effect.summary {
                summary.nodes = nodes.clone();
            }
        }
    }

    pub(super) fn has_output(&self, caller: Id, span: Span) -> bool {
        self.arena.outputs.contains_key(&(caller, span))
    }

    // A setter can return a wrapper around an installed site, or install
    // a wrapper around its result. Substitute all the roots in the same
    // environment before publishing the shared immutable arena.
    pub fn bind_output(&mut self, caller: Id, span: Span, store: &mut Installation) -> bool {
        let Some(&env) = self.arena.outputs.get(&(caller, span)) else {
            return false;
        };
        let bound = self.arena.substitute(store.value.root, env);
        if !self.arena.summaries[bound].complete {
            return false;
        }
        store.value.root = bound;
        store.inputs = self.arena.summaries[bound]
            .parameters
            .iter()
            .map(|&p| (p, p, Path::default()))
            .collect();
        true
    }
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
impl Arena {
    fn intern(&mut self, node: Node) -> Id {
        if let Some(&id) = self.ids.get(&node) {
            return id;
        }
        let id = self.nodes.len();
        // Index every declared slot once. Visiting each field of a wide
        // object must not scan the whole object for every projection.
        if let Node::Site(_, slots) = &node {
            self.selections.extend(
                slots
                    .iter()
                    .map(|(role, value)| ((id, role.clone()), *value)),
            );
        }
        // Each normalized node is interned after its children. Derive
        // only the new facts rather than walking the entire prefix again.
        let mut summary = Description {
            symbolic: matches!(node, Node::Parameter(_) | Node::Select(..) | Node::Join(_)),
            fresh: true,
            allocates: matches!(node, Node::Site(..)),
            complete: true,
            ..Description::default()
        };
        match &node {
            Node::Parameter(i) => {
                summary.fresh = false;
                summary.parameters.push(*i);
            }
            Node::Unknown => {
                summary.fresh = false;
                summary.complete = false;
            }
            Node::Named(_) | Node::External | Node::Plain | Node::Diverge => summary.fresh = false,
            Node::Join(_) | Node::Select(..) | Node::Site(..) => {
                node.each(|v| {
                    let child = &self.summaries[v];
                    summary.symbolic &= child.symbolic;
                    summary.complete &= child.complete;
                    summary.allocates |= child.allocates;
                    summary.parameters.extend(&child.parameters);
                    if matches!(node, Node::Site(..)) {
                        summary.payloads.extend(&child.parameters);
                    } else {
                        summary.fresh &= child.fresh && matches!(node, Node::Join(_));
                        summary.payloads.extend(&child.payloads);
                    }
                });
            }
            Node::Call(..) => unreachable!(),
        }
        #[cfg(test)]
        PAYLOAD_EDGES.set(PAYLOAD_EDGES.get() + summary.parameters.len());
        for list in [&mut summary.parameters, &mut summary.payloads] {
            list.sort_unstable();
            list.dedup();
        }
        self.summaries.push(summary);
        // Site identity is lexical, not structural.
        if !matches!(node, Node::Site(..)) {
            self.ids.insert(node.clone(), id);
        }
        self.nodes.push(node);
        id
    }
    fn join(&mut self, mut v: Vec<Id>) -> Id {
        v.retain(|&i| !matches!(self.nodes[i], Node::Diverge));
        v.dedup();
        if let [a, b] = v.as_slice()
            && self.summaries[*a].symbolic
            && self.summaries[*b].symbolic
            && b < a
        {
            v.swap(0, 1);
        }
        // Absorption at a forwarding join avoids growing the same
        // two-way relation once per lexical wrapper.
        if let [a, b] = v.as_slice() {
            for (leaf, join) in [(*a, *b), (*b, *a)] {
                if let Node::Join(parts) = &self.nodes[join]
                    && (parts.first() == Some(&leaf) || parts.last() == Some(&leaf))
                {
                    return join;
                }
            }
        }
        // Keep a constant alternative apart from the parameterized
        // part. Substitution can then reuse all accumulated fresh sites
        // without walking their prefix for every additional alternative.
        if let [left, right] = v.as_slice()
            && self.summaries[*right].parameters.is_empty()
            && let Node::Join(parts) = &self.nodes[*left]
            && let [variable, constant] = parts.as_slice()
            && !self.summaries[*variable].parameters.is_empty()
            && self.summaries[*constant].parameters.is_empty()
        {
            let variable = *variable;
            let constants = self.intern(Node::Join(vec![*constant, *right]));
            return self.intern(Node::Join(vec![variable, constants]));
        }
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
                // This variant contributes no value to the other variant's projection.
                Node::Site(..) if matches!(role, Role::Payload(..)) => PLAIN,
                Node::External => base,
                Node::Parameter(_) | Node::Select(..) => {
                    self.intern(Node::Select(base, role.clone()))
                }
                // A symbolic load distributes over a union of formal
                // receivers. Keep one edge until concrete slots arrive.
                Node::Join(_) if self.summaries[base].symbolic => {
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
    fn environment(&mut self, args: &[Id], distinct: bool) -> Id {
        if !distinct && let Some(&env) = self.environments.get(args) {
            return env;
        }
        let env = self.arguments.len();
        let args: Arc<[Id]> = args.into();
        if !distinct {
            self.environments.insert(args.clone(), env);
        }
        self.arguments.push((args, distinct));
        env
    }
    fn substitute(&mut self, root: Id, env: Id) -> Id {
        let distinct = self.arguments[env].1;
        if let Some(&id) = self.calls.get(&(root, env)) {
            return id;
        }
        #[cfg(test)]
        BINDINGS.set(BINDINGS.get() + 1);
        let mut work = vec![(root, false)];
        while let Some((id, exit)) = work.pop() {
            if self.calls.contains_key(&(id, env)) {
                continue;
            }
            if !distinct && self.summaries[id].parameters.is_empty() {
                self.calls.insert((id, env), id);
                continue;
            }
            if exit {
                #[cfg(test)]
                if distinct {
                    INSTANCE_NODES.set(INSTANCE_NODES.get() + 1);
                } else {
                    BOUND_NODES.set(BOUND_NODES.get() + 1);
                }
                let node = self.nodes[id].map(|i| self.calls[&(i, env)]);
                let value = match node {
                    Node::Parameter(i) => self.arguments[env].0.get(i).copied().unwrap_or(UNKNOWN),
                    Node::Site(_, slots) if self.repeated_environments.contains(&env) => {
                        self.intern(Node::Site(true, slots))
                    }
                    other if !distinct && other == self.nodes[id] => id,
                    other => self.normalize(other),
                };
                self.calls.insert((id, env), value);
            } else {
                work.push((id, true));
                self.nodes[id].each(|i| work.push((i, false)));
            }
        }
        self.calls[&(root, env)]
    }

    // Expand producer storage only in bodies that update aliases. A
    // distinct lexical site is created once per reachable callee site.
    fn destinations(&self, g: &mut Payloads, results: &[Id]) -> Vec<Id> {
        // Only expand a producer when its storage can be a destination.
        // Calls used solely to return alternatives keep their shared binding.
        let mut pending: Vec<_> = g.updates.keys().copied().collect();
        let mut needed = HashSet::new();
        let mut projected = false;
        while let Some(id) = pending.pop() {
            if !needed.insert(id) {
                continue;
            }
            if !projected && matches!(g.nodes[id], Node::Select(..) | Node::Call(..)) {
                projected = true;
                pending.extend(g.updates.values().flatten().map(|(_, v)| *v));
            }
            g.nodes[id].each(|v| pending.push(v));
        }
        // Exclusively joined calls with identical substitutions represent
        // one alternative. Coexisting calls keep distinct lexical identities.
        let mut owners = vec![None; g.nodes.len()];
        for (parent, node) in g.nodes.iter().enumerate() {
            node.each(|id| {
                let group = if matches!(node, Node::Join(_)) {
                    parent
                } else {
                    usize::MAX
                };
                if owners[id].is_some_and(|p| p != group) {
                    owners[id] = Some(usize::MAX);
                } else {
                    owners[id] = Some(group);
                }
            });
        }
        // Direct updates to fresh exit alternatives can share a single
        // outer site in the result summary. Keep separate identities if
        // any other expression can observe the call, or the allocation
        // contains a substituted payload. The executable program retains
        // each call and each ordered update independently.
        if g.exits.len() > 1
            && !needed
                .iter()
                .any(|&id| matches!(g.nodes[id], Node::Select(..)))
        {
            let mut others: HashSet<_> = g.actuals.values().copied().collect();
            others.extend(g.replacements.iter().map(|(_, v)| *v));
            others.extend(g.updates.values().flatten().map(|(_, v)| *v));
            let mut groups = HashMap::<_, Vec<_>>::new();
            for &id in &g.exits {
                if owners[id].is_none()
                    && !others.contains(&id)
                    && g.updates.contains_key(&id)
                    && !g.repeated.contains(&id)
                    && let Node::Call(f, args) = &g.nodes[id]
                    && matches!(self.nodes[results[*f]], Node::Site(..))
                    && self.summaries[results[*f]].parameters.is_empty()
                {
                    groups.entry((*f, args.len())).or_default().push(id);
                    owners[id] = Some(usize::MAX);
                }
            }
            for ((f, arity), calls) in groups {
                if calls.len() < 2 {
                    continue;
                }
                let args = Self::join_inputs(&mut g.nodes, &calls, arity);
                g.nodes[calls[0]] = Node::Call(f, args.collect());
                for &id in &calls[1..] {
                    g.nodes[id] = Node::Join(vec![calls[0]]);
                }
            }
        }
        for &id in g
            .exits
            .iter()
            .chain(g.updates.keys())
            .chain(g.replacements.iter().map(|(_, v)| v))
        {
            owners[id] = Some(usize::MAX);
        }
        let mut expanded = HashMap::new();
        // A root update needs the old slots, not private copies of
        // every descendant. Keep their shared substitution until a
        // projected destination actually needs those identities.
        let root_only = !needed
            .iter()
            .any(|&id| matches!(g.nodes[id], Node::Select(..)));
        for (id, owner) in owners.into_iter().enumerate() {
            if !needed.contains(&id) {
                continue;
            }
            let Node::Call(c, args) = &g.nodes[id] else {
                continue;
            };
            if let Some(group) = owner.filter(|&p| p != usize::MAX) {
                let canonical: Vec<_> = args
                    .iter()
                    .map(|&v| match g.nodes[v] {
                        Node::Parameter(i) => (true, i),
                        _ => (false, v),
                    })
                    .collect();
                let first = *expanded.entry((group, *c, canonical)).or_insert(id);
                if first != id {
                    g.nodes[id] = Node::Join(vec![first]);
                    continue;
                }
            }
            if root_only && let Node::Site(repeated, slots) = &self.nodes[results[*c]] {
                let call = g.add(g.nodes[id].clone());
                let fields = slots
                    .iter()
                    .map(|(role, _)| {
                        let old = g.add(Node::Select(call, role.clone()));
                        (role.clone(), old)
                    })
                    .collect();
                g.nodes[id] = Node::Site(*repeated || g.repeated.contains(&id), fields);
                #[cfg(test)]
                EXPANDED_NODES.set(EXPANDED_NODES.get() + slots.len() + 1);
                continue;
            }
            let (root, body) = local(&self.nodes, results[*c]);
            #[cfg(test)]
            EXPANDED_NODES.set(EXPANDED_NODES.get() + body.len());
            let args = args.clone();
            let mut ids = Vec::with_capacity(body.len());
            for mut node in body {
                if g.repeated.contains(&id)
                    && let Node::Site(many, _) = &mut node
                {
                    *many = true;
                }
                let v = match node {
                    Node::Parameter(i) => args.get(i).copied().unwrap_or(UNKNOWN),
                    other => g.add(other.map(|i| ids[i])),
                };
                ids.push(v);
            }
            g.nodes[id] = Node::Join(vec![ids[root]]);
        }
        let storage = Self::destination_sites(g);
        let mut escaped = Vec::new();
        let mut additions: HashMap<(Id, Role), Vec<Id>> = HashMap::new();
        for (target, updates) in std::mem::take(&mut g.updates) {
            if storage.sites(target).is_empty() {
                // Formal destinations have explicit installation equations.
                // Only unmodelled escapes invalidate unrelated result sites.
                if !matches!(g.nodes[target], Node::Parameter(_)) {
                    escaped.extend(updates.iter().map(|(_, id)| *id));
                }
            }
            for &site in storage.sites(target) {
                for (role, child) in &updates {
                    additions
                        .entry((site, role.clone()))
                        .or_default()
                        .push(*child);
                }
            }
        }
        for site in 0..g.nodes.len() {
            if !matches!(g.nodes[site], Node::Site(..)) {
                continue;
            }
            let Node::Site(repeated, mut slots) =
                std::mem::replace(&mut g.nodes[site], Node::Unknown)
            else {
                unreachable!()
            };
            for (role, child) in &mut slots {
                if let Some(mut values) = additions.remove(&(site, role.clone())) {
                    values.push(*child);
                    *child = g.join(values);
                }
            }
            g.nodes[site] = Node::Site(repeated, slots);
        }
        escaped
    }

    fn destination_sites(g: &Payloads) -> storage::Storage {
        // Only destinations are queried below. A selector can observe
        // a matching slot or a wildcard, never all the other installed
        // fields. In particular, a scalar store still needs its receiver
        // substitution, but no aliases from unselected sibling fields.
        let roles: HashSet<_> = g
            .nodes
            .iter()
            .filter_map(|v| match v {
                Node::Select(_, role) => Some(role),
                _ => None,
            })
            .collect();
        let selected =
            |role: &Role| *role == Role::Any || roles.contains(role) || roles.contains(&Role::Any);
        let mut storage = storage::Storage::new(g.nodes.len());
        for (id, node) in g.nodes.iter().enumerate() {
            match node {
                Node::Site(_, slots) => {
                    storage.site(id);
                    for (role, child) in slots {
                        if selected(role) {
                            storage.store(id, role.clone(), *child);
                        }
                    }
                }
                Node::Join(v) => {
                    for &child in v {
                        storage.copy(child, id);
                    }
                }
                Node::Select(base, role) => storage.load(*base, role.clone(), id),
                _ => {}
            }
        }
        for (&target, updates) in &g.updates {
            for (role, child) in updates {
                if selected(role) {
                    storage.store(target, role.clone(), *child);
                }
            }
        }
        storage.restrict_to_bases(g.updates.keys().copied());
        storage.solve();
        storage
    }

    fn join_inputs(nodes: &mut Vec<Node>, calls: &[Id], arity: usize) -> std::ops::Range<usize> {
        let mut columns = vec![Vec::new(); arity];
        for &call in calls {
            let Node::Call(_, args) = &nodes[call] else {
                unreachable!()
            };
            for (column, &arg) in columns.iter_mut().zip(args) {
                column.push(arg);
            }
        }

        let first = nodes.len();
        nodes.extend(columns.into_iter().map(Node::Join));
        first..first + arity
    }

    // A union of projected results with no parameters inside its
    // allocations distributes over argument columns. The same holds
    // for mutually exclusive returns forwarding formal inputs. Keep
    // independent uses and coexisting allocation environments distinct.
    fn factor_inputs<'a>(
        &self,
        g: &'a Payloads,
        results: &[Id],
        uses: &[usize],
        demand: &demand::Local,
    ) -> std::borrow::Cow<'a, [Node]> {
        let mut nodes = std::borrow::Cow::Borrowed(g.nodes.as_slice());
        let mut groups = HashMap::<(usize, usize, usize), Vec<Id>>::new();
        let joins = g
            .nodes
            .iter()
            .enumerate()
            .filter_map(|(i, node)| match node {
                Node::Join(arms) => Some((i, arms)),
                _ => None,
            });
        for (id, arms) in joins.chain(std::iter::once((usize::MAX, &g.exits))) {
            if arms.len() < 2 {
                continue;
            }
            for &v in arms {
                if let Node::Call(f, args) = &g.nodes[v]
                    && uses[v] == 1
                    && !g.repeated.contains(&v)
                {
                    let result = &self.summaries[results[*f]];
                    let projected = result.payloads.is_empty()
                        && args.iter().any(|&a| matches!(g.nodes[a], Node::Select(..)));
                    let forwarded = id == usize::MAX
                        && !result.parameters.is_empty()
                        && args
                            .iter()
                            .all(|&a| matches!(g.nodes[a], Node::Parameter(_) | Node::Plain));
                    if projected || forwarded {
                        groups.entry((id, *f, args.len())).or_default().push(v);
                    }
                }
            }
        }
        if groups.is_empty() {
            return nodes;
        }
        let mut excluded: HashSet<_> = g.actuals.values().copied().collect();
        excluded.extend(demand.roots());
        for w in g.writes.values() {
            excluded.insert(w.target);
            if !matches!(g.nodes[w.target], Node::Site(..)) {
                excluded.extend(w.slots.iter().map(|s| s.1));
            }
        }
        for ((_, _, arity), mut calls) in groups {
            calls.retain(|v| !excluded.contains(v));
            if calls.len() < 2 {
                continue;
            }
            let nodes = nodes.to_mut();
            let inputs_range = Self::join_inputs(nodes, &calls, arity);
            for call in calls {
                let Node::Call(_, inputs) = &mut nodes[call] else {
                    unreachable!()
                };
                inputs.clear();
                inputs.extend(inputs_range.clone());
            }
        }
        nodes
    }

    fn reduce(&mut self, g: &Payloads, results: &[Id], effect: &mut Effect) -> Id {
        let mut expanded;
        let mut escaped = Vec::new();
        let g = if g.updates.is_empty() {
            g
        } else {
            expanded = g.clone();
            escaped = self.destinations(&mut expanded, results);
            &expanded
        };
        // Join arms supply alternatives for one use. A child used by
        // different slots has a single identity too, but must not share
        // that identity with another lexical call. Only the first group
        // may reuse the arena's canonical instantiation.
        // Count identities needed by the output graph. A read that
        // never contributes storage to an exit or installation still
        // needs its evaluated value, but cannot create a second export.
        let demand = demand::Local::collect(g);
        let mut uses = vec![0usize; g.nodes.len()];
        let mut pending = Vec::new();
        for &id in g.exits.iter().chain(g.replacements.iter().map(|(_, v)| v)) {
            uses[id] += 1;
            pending.push(id);
        }
        pending.extend(demand.roots());
        pending.extend(&escaped);
        for write in g.writes.values() {
            pending.push(write.target);
            pending.extend(write.slots.iter().map(|s| s.1));
        }
        let mut visited = vec![false; g.nodes.len()];
        while let Some(id) = pending.pop() {
            if !std::mem::replace(&mut visited[id], true) {
                g.nodes[id].each(|v| {
                    uses[v] += 1;
                    pending.push(v);
                });
            }
        }
        let nodes = self.factor_inputs(g, results, &uses, &demand);
        uses.resize(nodes.len(), 1);
        let mut shared_group = None;
        let mut instances = HashMap::new();
        let mut mapped = vec![UNKNOWN; nodes.len()];
        let mut seen = vec![false; nodes.len()];
        // Resolve output groups before observations. An argument used by
        // a constructor is not an alternative to another argument.
        let mut work: Vec<_> = g
            .actuals
            .values()
            .chain(&escaped)
            .copied()
            .chain(demand.roots())
            .chain(
                g.writes
                    .values()
                    .flat_map(|w| std::iter::once(w.target).chain(w.slots.iter().map(|(_, v)| *v))),
            )
            .chain(g.replacements.iter().map(|(_, v)| *v))
            .map(|id| (id, false, Some(id)))
            .chain(g.exits.iter().map(|&id| (id, false, None)))
            .collect();
        while let Some((id, exit, group)) = work.pop() {
            if exit {
                mapped[id] = match nodes[id].map(|c| mapped[c]) {
                    Node::Call(c, args) => {
                        let root = results[c];
                        let env = if g.repeated.contains(&id) && self.summaries[root].allocates {
                            let env = self.environment(&args, true);
                            self.repeated_environments.insert(env);
                            env
                        } else if self.summaries[root].allocates
                            && *shared_group.get_or_insert(group) != group
                        {
                            *instances
                                .entry((group, root, args))
                                .or_insert_with_key(|(_, _, args)| self.environment(args, true))
                        } else {
                            self.environment(&args, false)
                        };
                        if self.summaries[root].allocates
                            && let Some(&span) = g.call_sites.get(&id)
                        {
                            self.outputs.insert((self.caller, span), env);
                        }
                        self.substitute(root, env)
                    }
                    other => self.normalize(other),
                };
            } else if !std::mem::replace(&mut seen[id], true) {
                #[cfg(test)]
                DEMAND_VISITS.set(DEMAND_VISITS.get() + 1);
                let group = if uses[id] > 1 { Some(id) } else { group };
                work.push((id, true, group));
                // Transport the output identity through a projection,
                // singleton holder or a call forwarding one formal. The
                // uses check above still isolates shared operands. Never
                // group two children that can coexist in one holder.
                let forwarded = match &nodes[id] {
                    Node::Call(c, args) => match self.nodes[results[*c]] {
                        Node::Parameter(i) => args.get(i).copied(),
                        _ => None,
                    },
                    Node::Site(_, parts) if parts.len() == 1 => Some(parts[0].1),
                    Node::Select(base, _) => Some(*base),
                    _ => None,
                };
                let alternatives = matches!(nodes[id], Node::Join(_));
                nodes[id].each(|i| {
                    work.push((
                        i,
                        false,
                        if alternatives || forwarded == Some(i) {
                            group
                        } else {
                            Some(i)
                        },
                    ))
                });
            }
        }
        self.demands.insert(self.caller, demand.map(&mapped));
        for &v in g.actuals.values() {
            let key = (self.caller, v);
            let desc = &self.summaries[mapped[v]];
            if desc.complete
                && (desc.parameters.is_empty() && matches!(self.nodes[mapped[v]], Node::Site(..))
                    || matches!(&self.nodes[mapped[v]], Node::Join(arms) if arms.iter().all(|&a| matches!(self.nodes[a],Node::Parameter(_)))))
            {
                self.roots.insert(key, desc.parameters.clone());
            }
            if !self.projections.contains_key(&key)
                && let Some(path) = self.parameter_path(mapped[v])
            {
                self.projections.insert(key, path);
            }
        }
        let mut visited = HashSet::new();
        for (&span, write) in &g.writes {
            for (role, v) in &write.slots {
                let (target, value) = (mapped[write.target], mapped[*v]);
                if visited.insert((target, role, value)) {
                    self.write(effect, target, value, &write.label, span, role);
                }
            }
        }
        for &(i, value) in &g.replacements {
            let root = mapped[value];
            // Replacing a scalar or an empty payload carries no reachable
            // storage into the caller. Publishing an empty replacement would
            // make dispatch propagation treat unrelated inputs as opaque.
            // Fresh allocations and unresolved roots still need their summary.
            if root == PLAIN {
                continue;
            }
            if self.summaries[root].complete {
                effect.replacements.entry(i).or_default().push(Summary {
                    root,
                    ..Default::default()
                });
            } else {
                effect.unknown = true;
            }
        }
        let root = self.join(g.exits.iter().map(|&id| mapped[id]).collect());
        // A value installed into a formal and returned by this same call
        // has an explicit identity in the installation and result graphs.
        if escaped
            .iter()
            .any(|&v| mapped[v] != PLAIN && mapped[v] != root)
        {
            UNKNOWN
        } else {
            root
        }
    }

    // A store mutates the destination, not every value reachable from
    // the destination. Keep the selector chain up to the actual write.
    fn parameter_path(&self, mut id: Id) -> Option<(usize, Vec<Role>)> {
        let mut path = Vec::new();
        while let Node::Select(base, role) = &self.nodes[id] {
            path.push(role.clone());
            id = *base;
        }
        let Node::Parameter(i) = self.nodes[id] else {
            return None;
        };
        path.reverse();
        Some((i, path))
    }
    fn write(&self, e: &mut Effect, target: Id, value: Id, field: &str, span: Span, role: &Role) {
        let mut pending = vec![target];
        let mut seen = HashSet::new();
        let mut external = false;
        while let Some(mut id) = pending.pop() {
            if !seen.insert(id) {
                continue;
            }
            if let Node::Join(arms) = &self.nodes[id] {
                pending.extend(arms);
                continue;
            }
            let mut path = Vec::new();
            while let Node::Select(base, role) = &self.nodes[id] {
                #[cfg(test)]
                WRITE_STEPS.set(WRITE_STEPS.get() + 1);
                path.push(role.clone());
                id = *base;
            }
            match self.nodes[id] {
                Node::Named(_) | Node::Site(..) | Node::Plain | Node::Diverge => continue,
                Node::Parameter(i) => {
                    if e.write.is_none() {
                        e.written_inputs = Some(Witnesses::new());
                    }
                    let witness = e.write.get_or_insert_with(|| (field.to_owned(), span));
                    if let Some(w) = &mut e.written_inputs {
                        w.entry(i).or_insert_with(|| (field.to_owned(), span));
                        path.reverse();
                        let path = Path::from(path);
                        if !matches!(self.nodes[value], Node::Plain | Node::Diverge) {
                            e.installations.push(Installation {
                                group: 0,
                                target: i,
                                path: path.clone(),
                                role: role.clone(),
                                value: Summary {
                                    root: value,
                                    ..Default::default()
                                },
                                inputs: self.summaries[value]
                                    .parameters
                                    .iter()
                                    .map(|&p| (p, p, Path::default()))
                                    .collect(),
                            });
                        }
                        if e.write_paths.entry(i).or_default().insert(path.clone()) {
                            e.path_witnesses.entry(i).or_default().push((
                                path,
                                field.to_owned(),
                                span,
                            ));
                        }
                    }
                    if span.start < witness.1.start {
                        *witness = (field.to_owned(), span);
                    }
                }
                Node::External => {
                    // A scalar static assignment is still an observable
                    // side effect of a display implementation.
                    e.unknown |= self.summaries[value].parameters.is_empty();
                    e.unbounded_store = true;
                }
                _ => {
                    e.unbounded_store = true;
                    e.write.get_or_insert_with(|| (field.to_owned(), span));
                    e.written_inputs = None;
                }
            }
            external = true;
        }
        if external {
            let desc = &self.summaries[value];
            if let Some((i, path)) = self.parameter_path(value) {
                if !e.stored_inputs.contains(&i) || e.stored_paths.contains_key(&i) {
                    e.stored_paths.entry(i).or_default().insert(path.into());
                }
            } else {
                for i in &desc.parameters {
                    e.stored_paths.remove(i);
                }
            }
            e.stored_inputs.extend(&desc.parameters);
            e.unknown |= !desc.complete;
        }
    }

    fn describe(&self, root: Id, effect: &mut Effect) {
        let summary = &self.summaries[root];
        effect.fresh_container = summary.fresh;
        if summary.complete {
            effect.payload_parameters = Some(summary.payloads.clone());
            effect.summary = Some(Summary {
                root,
                ..Default::default()
            });
        }
    }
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
