use super::*;

impl Payloads {
    pub(super) fn readiness_result(&mut self, task: Option<Id>, wrapped: bool) -> Id {
        let base = task.unwrap_or_else(|| self.add(Node::Acquired));
        if wrapped {
            let variant = if task.is_some() { "Ok" } else { "Some" };
            self.add(Node::Site(
                false,
                vec![(Role::Payload(variant.into(), 0), base)],
            ))
        } else {
            base
        }
    }

    pub(in crate::semantic::array_method_effects) fn require_receiver(&mut self, receiver: Id) {
        self.capability_arguments.push(receiver);
    }

    pub(in crate::semantic::array_method_effects) fn mark_contract_obligations(
        &mut self,
        present: bool,
    ) {
        self.capability_opaque |= present;
    }

    pub(super) fn storage_opaque(&self) -> bool {
        self.opaque || !self.reference_calls.is_empty()
    }

    pub(super) fn variant(&mut self, id: Id, name: String, payload: Id) {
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

    pub(super) fn variant_site(&mut self, id: Id, slots: Vec<(Role, Id)>) {
        self.nodes[id] = Node::Site(false, slots);
        self.immutable_carriers.insert(id);
        // Constructing a resolved variant only packages its evaluated payloads.
        // Keep their effects, but do not treat the constructor's call edge as
        // an unknown mutation when extracting a closure's ordered body.
        self.panic_only.insert(id);
    }

    fn resolve_constructor(
        &mut self,
        decls: &Declarations<'_>,
        file: FileId,
        owner: &str,
        method: &str,
        id: Id,
        args: &[Id],
    ) -> bool {
        let Some(constructor) = decls.builtin_constructor(file, owner, method) else {
            return false;
        };
        if args.len() != constructor.arity() {
            return false;
        }
        let slots = if constructor.transfers() {
            // A fresh private cell still acquires its payload's ownership.
            // Record the same transfer operation used by synchronized stores.
            self.synchronized_storage(id, &[args[0], id], 0, Role::cell());
            vec![(Role::cell(), args[0])]
        } else {
            Vec::new()
        };
        self.nodes[id] = Node::Site(false, slots);
        self.panic_only.insert(id);
        true
    }

    pub(super) fn resolve_allocation(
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
        use crate::stdlib_schema::{CollectionAllocation, collection_allocation};
        let kind = match decls
            .collection(file, owner)
            .and_then(|owner| collection_allocation(owner, method))
        {
            Some(CollectionAllocation::EmptyArray) => Initializer::Array,
            Some(CollectionAllocation::RepeatedArray) => Initializer::Repeat,
            Some(CollectionAllocation::EmptyMap) => Initializer::Map,
            _ => {
                if self.resolve_constructor(decls, file, owner, method, id, args) {
                    return;
                }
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

    pub(super) fn resolve_static(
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
        if self.resolve_constructor(decls, file, &owner, &name, id, &args) {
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

    pub(in crate::semantic::array_method_effects) fn mark_borrowed_receiver(
        &mut self,
        slot: usize,
        span: Span,
    ) {
        self.borrowed_parameters.insert(slot, span);
    }

    pub(in crate::semantic::array_method_effects) fn mark_checked_writes(
        &mut self,
        params: &[Param],
    ) {
        use super::super::super::builtin_types::{self, BuiltinTypeId as B};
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

    pub(in crate::semantic::array_method_effects) fn propagation_return<'a>(
        &'a self,
        id: Id,
        outer: &'a Type,
    ) -> Option<&'a Type> {
        match self.error_exits.get(&id)?.0 {
            Some(root) => self.lambda_returns.get(&root),
            None => Some(outer),
        }
    }

    pub(in crate::semantic::array_method_effects) fn error_exit(
        &mut self,
        id: Id,
        base: Id,
        conversion: Option<Id>,
    ) -> Id {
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

    pub(in crate::semantic::array_method_effects) fn display(
        &mut self,
        span: Span,
        index: usize,
        callee: Id,
    ) {
        let Some(&(input, id)) = self.display_inputs.get(&(span, index)) else {
            self.unsupported = true;
            return;
        };
        self.observers_at.push((id, callee, vec![input]));
    }
    // Use the same conditional invocation in an ordered helper as in
    // direct checking. The callback result is a replay output, so keep
    // its handle separate from the wrapper and its retained payload.
    pub(in crate::semantic::array_method_effects) fn transform(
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
    pub(in crate::semantic::array_method_effects) fn comparator_element(
        &mut self,
        pos: usize,
        span: Span,
    ) -> Option<Id> {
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
    pub(in crate::semantic::array_method_effects) fn collection_write(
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
    pub(in crate::semantic::array_method_effects) fn synchronized_result(
        &mut self,
        id: Id,
        plain: bool,
        projection: Option<(Role, Id)>,
    ) {
        self.nodes[id] = if plain {
            Node::Plain
        } else if let Some((role, base)) = projection {
            Node::Select(base, role)
        } else {
            Node::Acquired
        };
        self.panic_only.insert(id);
        self.reference_calls.remove(&id);
    }

    pub(in crate::semantic::array_method_effects) fn synchronized_storage(
        &mut self,
        id: Id,
        args: &[Id],
        operand: usize,
        role: Role,
    ) {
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
        self.synchronized_result(id, true, None);
    }

    pub(super) fn record_call(
        &mut self,
        expr: &Expr,
        id: Id,
        flow: &Origins,
        scopes: &Bindings,
    ) -> bool {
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
    /// An ordered plan carries no types. An argument for a scalar input
    /// holds no storage, so record that instead of its producer: a scalar
    /// returned by a function value must not stand for the function value.
    pub(in crate::semantic::array_method_effects) fn erase_scalar_arguments(
        &mut self,
        call: Id,
        callee: &Type,
    ) {
        if let Type::Fn(inputs, _, _) | Type::Closure(inputs, _, _) = callee
            && let Some((_, args)) = self.indirect.get_mut(&call)
        {
            for (arg, input) in args.iter_mut().zip(inputs) {
                // Keep a lambda's direct formal port: closure extraction
                // binds it to the actual value and uses that correspondence
                // to recognize transparent forwarding. Erasing this port
                // would turn `|x| f(x)` into a capture of the plain sentinel.
                if scalar(input) && !self.lambda_parameters.contains(arg) {
                    *arg = PLAIN;
                }
            }
        }
    }
    pub(in crate::semantic::array_method_effects) fn returned_leaf(
        &self,
        invocation: &Invocation,
    ) -> bool {
        !self.subscripts.outputs.is_empty()
            && matches!(
                invocation,
                Invocation::Projection { .. }
                    | Invocation::PayloadLeaf(_)
                    | Invocation::ScalarResult(_)
            )
    }

    pub(in crate::semantic::array_method_effects) fn has_calls(&self) -> bool {
        !self.call_sites.is_empty()
    }
    /// A module-qualified function call (`util::f()`) parses as a static
    /// call. Resolve it to the function call an unqualified import makes, so
    /// every consumer of calls (result substitution, formal sources, closed
    /// callback inputs, storage replay) sees one form. Owners that name a
    /// class, interface or enum keep their static or variant meaning.
    /// O(pending calls) per body.
    pub(in crate::semantic::array_method_effects) fn qualify_module_calls(
        &mut self,
        decls: &Declarations<'_>,
        file: FileId,
    ) {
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
    pub(in crate::semantic::array_method_effects) fn shadow_recover(&mut self) {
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
    pub(in crate::semantic::array_method_effects) fn has_payload_transfers(&self) -> bool {
        !self.synchronized_writes.is_empty()
    }

    pub(in crate::semantic::array_method_effects) fn has_actions(&self) -> bool {
        if !self.mutations.is_empty() || !self.actuals.is_empty() {
            return true;
        }
        !self.writes.is_empty() || !self.assignments.is_empty() || !self.replacements.is_empty()
    }
    pub(super) fn add(&mut self, node: Node) -> Id {
        let id = self.nodes.len();
        self.nodes.push(node);
        id
    }
    pub(super) fn finish_expression(&mut self, e: &Expr, call: bool, value: Id) -> usize {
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
    pub(super) fn join(&mut self, values: Vec<Id>) -> Id {
        if let [value] = values.as_slice() {
            *value
        } else {
            self.add(Node::Join(values))
        }
    }
    pub(super) fn site(&mut self, role: Role, values: Vec<Id>) -> Id {
        let slot = self.add(Node::Join(values));
        self.add(Node::Site(false, vec![(role, slot)]))
    }
    pub(super) fn static_assignment(&mut self, span: Span, field: &str, value: Id) {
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
        self.steps
            .push(Step::Write(target, role, value, Some(span)));
    }
    pub(super) fn assignment(&mut self, span: Span, target: Id, value: Id, role: Role, name: &str) {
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
    pub(super) fn store(&mut self, target: Id, role: Role, value: Id) {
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

impl Payloads {
    // Remap only reachable local terms. A term created by an inner call
    // belongs to that call's lexical position, even though resolution
    // appended it after the enclosing closure's definition.
    pub(super) fn read_only_closures(&self) -> HashSet<Id> {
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

    pub(super) fn compose_projections(&mut self, locals: &[Id]) {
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

    pub(super) fn expand_closures(&mut self) {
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
    pub(super) fn compose_aliases(&mut self, ids: impl Iterator<Item = Id>) {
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

    pub(super) fn resolve_invocations(&mut self, effect: &mut Effect, array_results: HashSet<Id>) {
        for &id in &self.repeated {
            if let Node::Site(repeated, _) = &mut self.nodes[id] {
                *repeated = true;
            }
        }
        self.expand_closures();
        self.record_invocations(effect, array_results);
    }

    // Expansion finishes before the ordered invocation worklists are live.
    fn record_invocations(&mut self, effect: &mut Effect, mut array_results: HashSet<Id>) {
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
    pub(super) fn tail_exit(&mut self, value: Id) {
        if !self.exits.is_empty() {
            self.steps.push(Step::Exit(Some(self.exits.len())));
        }
        self.exits.push(value);
    }

    pub(super) fn exit(&mut self, closure: Option<Id>, value: Id) {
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

impl Subscripts {
    // Forwarded storage projections also occur as operands in the scalar
    // observation sidecar. Keep definition IDs (map keys) at their original
    // evaluations and redirect only uses to the already evaluated value.
    pub(super) fn remap_operands(&mut self, aliases: &[Id]) {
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
    pub(super) fn initialize(&mut self, id: Id, kind: Initializer, args: &[Id]) {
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

    pub(super) fn text_id(texts: &mut HashMap<String, usize>, text: &str) -> usize {
        let next = texts.len();
        texts
            .get(text)
            .copied()
            .unwrap_or_else(|| *texts.entry(text.into()).or_insert(next))
    }

    // Only the declaration resolver can authorize structural comparison.
    // A private temporary can supply an observation even when it has a
    // mutable type. Once bound, its storage identity must survive.
    pub(super) fn resolve_read(
        &mut self,
        id: Id,
        owner: ReadOwner,
        name: &str,
        scalar_result: bool,
    ) {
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

impl Origins {
    // Serialise occurrence identity by traversal order. Keep raw syntax
    // handles in the collector only, including for generated expressions
    // sharing a span.
    pub(super) fn evaluation(&self, e: &Expr) -> Subscript {
        let mut seen = self.evaluations.borrow_mut();
        let next = seen.len();
        Subscript::Evaluation(*seen.entry(e.id()).or_insert(next), self.value(e))
    }
    pub(super) fn local_site(&self, graph: &mut Payloads, span: Span) -> Option<Span> {
        if !self.starts.is_empty() {
            // Closure plans do not use the enclosing body's numbering.
            return None;
        }
        graph.subscripts.local.insert(span);
        Some(span)
    }

    pub(super) fn assign(&mut self, graph: &mut Payloads, scopes: &Bindings, a: &AssignStmt) {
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

    pub(super) fn read(&self, raw: &mut Raw, id: Id, path: Option<&Arc<Receiver>>) -> Id {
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

    pub(super) fn value(&self, e: &Expr) -> Id {
        self.values.get(&e.id()).copied().unwrap_or(UNKNOWN)
    }
    pub(super) fn member_store(&self, scopes: &Bindings, graph: &mut Payloads, stmt: &Stmt) {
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
                // Static storage is observable outside this body. Unlike a
                // lexical binding, its publication witness survives folding.
                graph.static_assignment(a.span, &a.field, self.value(&a.value));
            }
            _ => unreachable!("member store"),
        }
    }

    pub(super) fn array_literal(
        &self,
        graph: &mut Payloads,
        scopes: &Bindings,
        elements: &[Expr],
    ) -> Id {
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

    pub(super) fn computed(&self, scopes: &Bindings, e: &Expr) -> bool {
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

    pub(super) fn summary_operand(&self, scopes: &Bindings, expr: &Expr) -> bool {
        self.computed(scopes, expr) || matches!(expr.kind, ExprKind::MethodCall { .. })
    }

    pub(super) fn store_inputs(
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

    pub(super) fn result(&self, scopes: &Bindings, graph: &mut Payloads, expr: &Expr) {
        let id = self.value(expr);
        let key = if self.summary_operand(scopes, expr) {
            self.subscript(scopes, &mut graph.subscripts, expr, ScalarUse::Summary)
        } else {
            Subscript::Value(id)
        };
        graph.subscripts.outputs.push(key);
    }

    pub(super) fn subscript(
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
        let mut locals = super::super::super::scopes::Scopes::default();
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

    pub(super) fn select(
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

impl Controls {
    // Mark every open defer of the current closure depth when its body calls
    // the builtin: a nested defer's `recover()` also makes each enclosing
    // defer a recovery point, while a lambda body runs only when called.
    // Open defers of one depth are the top of the stack, and marking stops at
    // the first marked one (everything below it is already marked), so each
    // defer is marked at most once.
    pub(super) fn direct_recover(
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
    pub(super) fn record(&mut self, event: &AstEvent<'_>, flow: &mut Origins, raw: &mut Raw) {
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

impl Origins {
    pub(super) fn begin_lambda(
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
            let id = raw.payloads.add(Node::Unknown);
            raw.payloads.lambda_parameters.insert(id);
            bindings.insert(param.name.clone(), id);
        }
    }
}
