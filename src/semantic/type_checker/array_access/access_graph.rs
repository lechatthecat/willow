use super::*;

impl Access {
    pub(in crate::semantic::type_checker) fn cleanup_scope(&self) -> usize {
        self.deferred.len()
    }
    pub(super) fn point(&self) -> [usize; 4] {
        [
            self.events.len(),
            self.stores.len(),
            self.required.len(),
            self.template_order.len(),
        ]
    }
    pub(in crate::semantic::type_checker) fn start_defer(
        &mut self,
        body: &DeferBody,
    ) -> [usize; 4] {
        let mark = self.point();
        if let Some(id) = super::super::recovery_loans::captured_call(body) {
            self.defer_mark = Some((id, mark));
        }
        mark
    }
    pub(in crate::semantic::type_checker) fn finish_defer(
        &mut self,
        start: [usize; 4],
        recovers: bool,
    ) {
        let start = self.defer_mark.take().map_or(start, |(_, mark)| mark);
        let end = self.point();
        let events = Action::register(&mut self.events, start[0], recovers);
        self.deferred.push(Cleanup { start, end, events });
    }
    // Registration evaluates arguments once. Relocate only the operation
    // and its checks to the lexical exit, in reverse registration order.
    pub(in crate::semantic::type_checker) fn leave_scope(&mut self, mark: usize) {
        while self.deferred.len() > mark {
            let body = self.deferred.pop().expect("registered cleanup");
            let offset = self.events.len() + 1 - body.start[0];

            for (_, _, _, p) in &mut self.required[body.start[2]..body.end[2]] {
                if let Some(point) = p {
                    *point += offset;
                }
            }
            // Lambda bodies are slices of this same event stream. A deferred
            // body's relocation must move its templates with the access checks;
            // otherwise invocation can replay an unrelated cleanup boundary.
            for id in &self.template_order[body.start[3]..body.end[3]] {
                let template = self.templates.get_mut(id).expect("recorded lambda");
                template.events.start += offset;
                template.events.end += offset;
            }
            Action::cleanup(&mut self.events, body.events);
        }
    }
    pub(super) fn boundary(&mut self, b: Boundary) {
        // A nested closure may activate checking inside an open branch.
        match b {
            Boundary::While | Boundary::Repeat => self.repeats += 1,
            Boundary::Done => self.repeats -= 1,
            _ => {}
        }
        self.events.push(Action::Control(b));
    }
    pub(in crate::semantic::type_checker) fn loop_jump(&mut self, exiting: bool) {
        self.boundary(if exiting {
            Boundary::Break
        } else {
            Boundary::Continue
        });
    }
    pub(in crate::semantic::type_checker) fn fork(&mut self) {
        self.boundary(Boundary::Fork);
    }
    pub(in crate::semantic::type_checker) fn arm(&mut self) {
        self.boundary(Boundary::Arm);
    }
    pub(in crate::semantic::type_checker) fn join(&mut self) {
        self.boundary(Boundary::Join);
    }
    pub(in crate::semantic::type_checker) fn while_head(&mut self) {
        self.boundary(Boundary::While);
    }
    pub(in crate::semantic::type_checker) fn while_condition(&mut self) {
        self.boundary(Boundary::Test);
    }
    pub(in crate::semantic::type_checker) fn repeat(&mut self) {
        self.boundary(Boundary::Repeat);
    }
    pub(in crate::semantic::type_checker) fn done(&mut self) {
        self.boundary(Boundary::Done);
    }
    pub(in crate::semantic::type_checker) fn guard(&mut self) {
        self.boundary(Boundary::Guard);
    }
    pub(in crate::semantic::type_checker) fn lambda_exit(&mut self) {
        self.boundary(Boundary::Return);
    }
    pub(in crate::semantic::type_checker) fn bind_join(
        &mut self,
        task: ExprId,
        span: Span,
        cancel_aware: bool,
    ) {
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
    pub(in crate::semantic::type_checker) fn begin_lambda(
        &mut self,
        forward: Option<ExprId>,
        parameters: bool,
    ) -> [usize; 8] {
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

    pub(in crate::semantic::type_checker) fn return_value(&mut self, value: ExprId) {
        if self.active
            && let Some(&root) = self.lambda_outputs.last()
        {
            self.alias(value, root);
        }
    }

    pub(in crate::semantic::type_checker) fn finish_lambda(
        &mut self,
        lambda: Expr<&LambdaExpr>,
        parameter_types: &[Type],
        independent_result: bool,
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
            independent_result,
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
        if !self.templates.contains_key(&lambda.id) {
            self.template_order.push(lambda.id);
        }
        self.templates.insert(lambda.id, template);
    }

    pub(super) fn template_aliases(&self, template: &Template) -> TemplateResult {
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

    pub(super) fn template_inputs(&self, template: &Template) -> Option<Vec<usize>> {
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
        // Rebinding a captured local still requires a callable capability,
        // even when the returned value carries no mutable storage.
        if self.captures[template.captures.clone()]
            .iter()
            .any(|&(depth, _, to)| depth == template.depth && !template.nodes.contains(&to))
        {
            return None;
        }
        if template.independent_result {
            return Some(Vec::new());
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

    pub(super) fn invoke_forwarded(
        &mut self,
        template: &Template,
        parent: Option<usize>,
        args: &[ExprId],
        result: ExprId,
    ) -> bool {
        // An empty certified result has no captured storage capability to
        // transfer through the invocation's read-only callable loan.
        if self.active_callable_loan.is_some()
            && !template.forwarded.as_ref().is_some_and(Vec::is_empty)
        {
            return false;
        }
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
    pub(super) fn invoke(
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
        if self.invoke_forwarded(&template, parent, &args, result) {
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
                static_storage: node.static_storage,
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
                let destination = map(to);
                // Permission to rebind a captured local belongs to the callable
                // loan, not to the value subsequently stored in that local.
                // Propagating a readonly array into a writable local must not
                // retroactively make this binding assignment a forbidden write.
                if self.nodes[destination].callable_loan.is_some() {
                    let target = self.handle(destination);
                    self.require_access(target, call_span, AccessReason::CellWrite);
                }
                self.binding_edge(map(from), destination);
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
                    op.remap(
                        map,
                        self.repeats > 0,
                        template.depth,
                        self.lambda_starts.len(),
                    );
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
            self.copy_store_evidence(i, self.stores.len());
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

    pub(super) fn selected(&mut self, mut id: ExprId, path: &Path) -> ExprId {
        for role in path.iter() {
            let next = ExprId::fresh();
            self.select(id, next, role.clone());
            id = next;
        }
        id
    }
    fn copy_store_evidence(&mut self, source: usize, target: usize) {
        if let Some(&at) = self.store_witnesses.get(&source) {
            self.store_witnesses.insert(target, at);
        }
        if self.synchronized_stores.contains(&source) {
            self.synchronized_stores.insert(target);
        }
    }

    // Direct calls, constructors and resolved callable values must
    // instantiate the return and every installation in one namespace.
    pub(super) fn apply_result(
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

    pub(super) fn apply_stores(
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

    pub(super) fn install(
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
        if let Some(at) = store.witness {
            self.store_witnesses.insert(self.stores.len(), at);
        }
        if transfer {
            self.require_deep_access(source, span, AccessReason::Transfer(store.witness));
            self.synchronized_stores.insert(self.stores.len());
        }
        self.checked_store(source, target, span, store.role.clone());
    }

    pub(in crate::semantic::type_checker) fn transferred(&mut self, binding: Span) {
        let id = self.node(Key::Binding(binding));
        self.nodes[id].origin = None;
        self.nodes[id].publication_origin = None;
        self.nodes[id].external = false;
    }

    pub(in crate::semantic::type_checker) fn storage_implementation_input(
        &mut self,
        binding: Span,
    ) {
        let id = self.node(Key::Binding(binding));
        self.nodes[id].origin = None;
    }

    pub(super) fn node(&mut self, key: Key) -> usize {
        *self.keys.entry(key).or_insert_with(|| {
            let id = self.nodes.len();
            self.nodes.push(Node {
                repeated: self.repeats > 0,
                ..Default::default()
            });
            id
        })
    }

    pub(super) fn edge(&mut self, from: Key, to: Key) {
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
    pub(super) fn link(&mut self, from: usize, to: usize) {
        self.note_producer(to);
        self.nodes[from].users.push(to);
        if let Some(log) = &mut self.links {
            log.push((from, to));
        }
    }

    pub(super) fn note_producer(&mut self, id: usize) {
        self.nodes[id].produced = true;
        if let Some(changes) = &mut self.producer_changes {
            changes.insert(id);
        }
    }

    pub(super) fn route(
        &mut self,
        mut from: ExprId,
        to: ExprId,
        input: Vec<Role>,
        output: Vec<Role>,
    ) {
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
    pub(super) fn store_role(&mut self, value: ExprId, target: ExprId, role: Role) {
        let parent = self.node(Key::Value(target));
        self.nodes[parent].site = true;
        let child = self.node(Key::Value(value));
        self.slots.push((parent, role, child));
    }
    pub(super) fn checked_store(&mut self, value: ExprId, target: ExprId, span: Span, role: Role) {
        let value = self.node(Key::Value(value));
        let target = self.node(Key::Value(target));
        if matches!(role, Role::Field(_)) {
            self.events.push(Action::Write(self.stores.len()));
        } else {
            self.events.push(Action::Publish(self.stores.len()));
        }
        self.stores.push((value, target, span, role));
    }
    pub(in crate::semantic::type_checker) fn write_field(
        &mut self,
        value: ExprId,
        target: ExprId,
        span: Span,
        field: &str,
    ) {
        if self.active {
            self.checked_store(value, target, span, Role::Field(field.to_owned()));
        }
    }

    // A fresh outer object may contain arbitrarily nested opaque storage.
    // Its descendants share a wildcard allocation distinct from the root.
    pub(super) fn opaque_result(&mut self, result: ExprId, inputs: &[ExprId]) {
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

    pub(super) fn opaque_child(&mut self, parent: ExprId, external: bool) {
        let child = ExprId::fresh();
        let id = self.node(Key::Value(child));
        self.note_producer(id);
        self.nodes[id].external = external;
        self.store_role(child, child, Role::Any);
        self.store_role(child, parent, Role::Any);
    }

    // Unknown contents may be any descendant of any input, including
    // storage also reachable through a different caller-side alias.
    pub(super) fn unknown_contents(
        &mut self,
        parent: ExprId,
        inputs: impl Iterator<Item = ExprId>,
    ) {
        let possible = ExprId::fresh();
        for input in inputs {
            self.alias(input, possible);
        }
        self.project(possible, possible);
        self.store_role(possible, parent, Role::Any);
    }

    pub(in crate::semantic::type_checker) fn publish(&mut self, value: ExprId, span: Span) {
        if !self.active {
            return;
        }
        let target = ExprId::fresh();
        let node = self.node(Key::Value(target));
        self.note_producer(node);
        self.nodes[node].external = true;
        self.checked_store(value, target, span, Role::Any);
    }

    pub(super) fn check_argument(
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

    pub(super) fn require_store(
        &mut self,
        value: ExprId,
        span: Span,
        e: &crate::semantic::array_method_effects::Effect,
        i: usize,
    ) {
        if e.order.is_some() || !e.stored_inputs.contains(&i) {
            return;
        }
        let publish = |this: &mut Self, value| {
            if let Some(&at) = e.stored_witnesses.get(&i) {
                this.store_witnesses.insert(this.stores.len(), at);
            }
            this.publish(value, span);
        };
        if let Some(paths) = e.stored_paths.get(&i) {
            for path in paths {
                let selected = self.selected(value, path);
                publish(self, selected);
            }
        } else {
            publish(self, value);
        }
    }
    pub(super) fn require_write(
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
                    && !e.external_write
                    && e.written_inputs.is_some()
                    && e.synchronized_writes.contains(at)
                    && e.path_witnesses.get(&index).is_none_or(|witnesses| {
                        witnesses
                            .iter()
                            .all(|(_, _, at)| e.synchronized_writes.contains(at))
                    })
            })
        {
            return;
        }
        // A complete ordered plan checks each field at its own operation.
        // Static paths evaluated here would see only entry or exit storage.
        if effect.is_some_and(|e| e.order.is_some()) {
            return;
        }
        let reason = effect
            .filter(|e| e.external_write)
            .and_then(|e| e.write.as_ref())
            .map_or(reason, |(_, at)| AccessReason::StaticWrite(*at));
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
    pub(super) fn instantiate(
        &mut self,
        summary: &Summary,
        inputs: &[ExprId],
        result: ExprId,
    ) -> bool {
        self.instantiate_output(summary, inputs, result, result)
    }
    pub(super) fn instantiate_output(
        &mut self,
        summary: &Summary,
        inputs: &[ExprId],
        call: ExprId,
        result: ExprId,
    ) -> bool {
        self.instantiate_bound(summary, |i| inputs.get(i).copied(), call, result, 0)
    }
    pub(super) fn instantiate_bound(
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
                Term::Acquired | Term::External => {
                    let v = self.node(Key::Value(id));
                    self.note_producer(v);
                    self.nodes[v].external = true;
                    self.nodes[v].static_storage = matches!(term, Term::External);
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
    pub(in crate::semantic::type_checker) fn store(&mut self, value: ExprId, target: ExprId) {
        if self.active {
            self.store_role(value, target, Role::Any);
        }
    }
    pub(in crate::semantic::type_checker) fn write_storage(
        &mut self,
        value: ExprId,
        target: ExprId,
        span: Span,
    ) {
        if self.active {
            let value = self.node(Key::Value(value));
            let target = self.node(Key::Value(target));
            Action::indexed_write(&mut self.events, Action::Publish(self.stores.len()));
            self.stores.push((value, target, span, Role::Element));
        }
    }
    // The protected value is a cell on the evaluated handle. Reads must
    // select its current version, including through another lock alias.
    pub(in crate::semantic::type_checker) fn protected_binding(
        &mut self,
        binding: LockBinding<'_>,
    ) {
        if self.active {
            self.protected_cells.insert(binding.span);
            self.cells.insert(binding.span, binding.target.id());
        }
    }
    // Static fields are storage slots too. Reuse ordered loads and stores so
    // replacing a static value preserves earlier snapshots and later aliases.
    fn static_slot(&mut self, declaration: Span) -> ExprId {
        let key = Key::StaticSlot(declaration);
        let initialized = self.keys.contains_key(&key);
        let node = self.node(key);
        let slot = self.handle(node);
        if !initialized {
            self.nodes[node].site = true;
            let initial = ExprId::fresh();
            let value = self.node(Key::Value(initial));
            self.note_producer(value);
            self.nodes[value].external = true;
            self.nodes[value].static_storage = true;
            self.store_role(initial, slot, Role::cell());
        }
        slot
    }

    pub(in crate::semantic::type_checker) fn read_static(
        &mut self,
        value: ExprId,
        declaration: Span,
    ) {
        if self.active {
            let slot = self.static_slot(declaration);
            self.select(slot, value, Role::cell());
        }
    }

    pub(in crate::semantic::type_checker) fn write_static(
        &mut self,
        value: ExprId,
        declaration: Span,
        at: Span,
    ) {
        if self.active {
            let slot = self.static_slot(declaration);
            self.publish(value, at);
            self.store_role(value, slot, Role::cell());
        }
    }

    pub(in crate::semantic::type_checker) fn bind(&mut self, value: ExprId, binding: Span) {
        self.assign(value, binding, binding);
    }
    pub(in crate::semantic::type_checker) fn assign(
        &mut self,
        value: ExprId,
        binding: Span,
        at: Span,
    ) {
        if !self.active {
            return;
        }
        let from = self.node(Key::Value(value));
        if let Some(&cell) = self.cells.get(&binding) {
            if self.protected_cells.contains(&binding) {
                self.require_deep_access(value, at, AccessReason::Transfer(None));
                self.synchronized_stores.insert(self.stores.len());
            }
            self.checked_store(value, cell, at, Role::cell());
            return;
        }
        let to = self.node(Key::Binding(binding));
        self.binding_edge(from, to);
    }
    pub(super) fn binding_edge(&mut self, from: usize, to: usize) {
        if self.lambda_starts.last().is_some_and(|n| to < n.first) {
            // Capture assignments escape the template only when it runs.
            self.captures.push((self.lambda_starts.len(), from, to));
        } else {
            self.link(from, to);
        }
    }

    pub(in crate::semantic::type_checker) fn extract(
        &mut self,
        value: ExprId,
        binding: Span,
        map: bool,
    ) {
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

    pub(in crate::semantic::type_checker) fn pattern(&mut self, value: ExprId, pattern: &Pattern) {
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

    pub(in crate::semantic::type_checker) fn read(&mut self, value: ExprId, binding: Span) {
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
    pub(super) fn capture_slot(&mut self, binding: Span, closure: ExprId) {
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

    pub(super) fn capture_read(&mut self, from: usize, to: usize) {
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
    pub(in crate::semantic::type_checker) fn require_access(
        &mut self,
        value: ExprId,
        span: Span,
        reason: AccessReason,
    ) {
        if !self.active {
            return;
        }
        let id = self.node(Key::Value(value));
        self.required.push((id, span, reason, None));
    }

    pub(in crate::semantic::type_checker) fn require_deep_access(
        &mut self,
        value: ExprId,
        span: Span,
        reason: AccessReason,
    ) {
        if !self.active {
            return;
        }
        let id = self.node(Key::Value(value));
        self.required
            .push((id, span, reason, Some(self.events.len())));
    }

    pub(super) fn alias(&mut self, from: ExprId, to: ExprId) {
        self.edge(Key::Value(from), Key::Value(to));
    }

    pub(super) fn select(&mut self, from: ExprId, to: ExprId, role: Role) {
        let parent = self.node(Key::Value(from));
        let child = self.node(Key::Value(to));
        self.note_producer(child);
        self.events.push(Action::Load(self.loads.len()));
        if role == Role::GuardedCell {
            self.synchronized_loads.insert((parent, child));
        }
        self.loads.push((parent, role.storage(), child));
    }
    pub(super) fn project(&mut self, from: ExprId, to: ExprId) {
        self.select(from, to, Role::Any);
    }

    // Publish at the executing store, then send only newly exported
    // identities over outgoing edges. A join alone never re-publishes a
    // value. Back-edges therefore wake earlier stores only on a new trip.
    pub(super) fn check_exports(
        &mut self,
        graph: &mut Storage,
        stores: &[(usize, usize, Span, Role)],
    ) {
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
                    AccessReason::Transfer(self.store_witnesses.get(&i).copied())
                } else if !hypothetical
                    && self.nodes[target].static_storage
                    && matches!(stores[i].3, Role::Element | Role::Key | Role::Value)
                {
                    AccessReason::CollectionStore(self.store_witnesses.get(&i).copied())
                } else {
                    AccessReason::Store(self.store_witnesses.get(&i).copied())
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
    pub(super) fn storage(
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
            let mut named_sites = HashMap::new();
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
                    // Only pristine named leaves share an identity. Captured
                    // environments, allocations and values with provenance or
                    // incoming producers retain their own site and metadata.
                    let site = if targets
                        && let Some(Callback::Named(name)) = node.target
                        && !node.site
                        && !node.produced
                        && !node.external
                        && !node.static_storage
                        && !node.symbolic
                        && node.origin.is_none()
                        && node.publication_origin.is_none()
                        && node.callable_loan.is_none()
                        && !self.symbolic_invocations.contains(&i)
                    {
                        *named_sites
                            .entry((name, node.repeated, node.closed_targets))
                            .or_insert(i)
                    } else {
                        i
                    };
                    graph.seed(i, site);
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
    pub(super) fn solve(mut self) -> Vec<(Span, Span, AccessReason)> {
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
                let newly_static = self.nodes[i].static_storage && !self.nodes[next].static_storage;
                self.nodes[next].static_storage |= self.nodes[i].static_storage;
                if !std::mem::replace(&mut self.nodes[next].external, true) || newly_static {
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
        // A value reached from both kinds of origin keeps the one checked here.
        for caller_checked in [false, true] {
            for i in 0..n {
                if self.nodes[i].origin.is_some_and(|at| {
                    (self.abstract_origins.contains(&at) || self.callable_origins.contains(&at))
                        == caller_checked
                }) {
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
            if self.abstract_origins.is_empty() && self.callable_origins.is_empty() {
                break;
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
            let publication = matches!(reason, AccessReason::Store(_)) && self.publication_contract;
            // Abstract implementations have no executable storage summary, and
            // a callable's captures belong to the caller that supplied it. Both
            // are checked there; an explicit shared reference still cannot be
            // published here. Skipping only the origin keeps other evidence
            // for the same value.
            let caller_checked = |at: &Span| match reason {
                AccessReason::UnprovenCall => {
                    self.abstract_origins.contains(at) || self.callable_origins.contains(at)
                }
                AccessReason::Store(_) => {
                    self.abstract_origins.contains(at) && !self.shared_parameters.contains(at)
                }
                _ => false,
            };
            let witness = |v: usize| {
                if publication {
                    self.nodes[v].publication_origin
                } else {
                    self.nodes[v].origin
                }
                .filter(|at| !caller_checked(at))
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
        AccessReason::prioritize_mutations(&mut diagnostics, &self.shared_parameters);
        diagnostics
    }
}
