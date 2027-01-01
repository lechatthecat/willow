use super::*;

impl ControlStream for Step {
    fn control(b: Boundary) -> Self {
        if b == Boundary::Return {
            Self::Exit(None)
        } else {
            Self::Control(b)
        }
    }
}

impl Summary {
    pub(in crate::semantic::array_method_effects::returns) fn scalar(g: &Payloads) -> Option<Self> {
        Self::build(
            &g.nodes,
            &g.steps,
            Some(&g.ordered),
            &g.subscripts,
            &[],
            &g.exits,
        )
    }

    pub(super) fn build(
        nodes: &[Node],
        steps: &[Step],
        ordered: Option<&HashMap<Id, Node>>,
        keys: &Subscripts,
        frames: &[FrameEffects],
        exits: &[Id],
    ) -> Option<Self> {
        let mut builder = Builder {
            nodes,
            ordered,
            keys,
            frames,
            values: HashMap::new(),
            observations: HashMap::new(),
            expressions: HashMap::new(),
            literals: Vec::new(),
            summary: Self::default(),
        };
        for step in steps {
            builder.step(step)?;
        }
        if keys.outputs.len() == exits.len() {
            for &key in &keys.outputs {
                let v = builder.expression(key);
                builder.summary.results.push(v);
            }
        } else if let [id] = exits {
            let v = builder.value(*id);
            builder.summary.results.push(v);
        }
        let s = builder.summary;
        if s.writes && steps.iter().any(|s| matches!(s, Step::Exit(_))) {
            return None;
        }
        (s.writes || !s.results.is_empty() && !s.results.contains(&Operand::Unknown)).then_some(s)
    }
}

impl<'a> Builder<'a> {
    pub(super) fn node(&self, id: Id) -> &'a Node {
        self.ordered
            .and_then(|m| m.get(&id))
            .unwrap_or(&self.nodes[id])
    }

    pub(super) fn value(&self, id: Id) -> Operand {
        match self.node(id) {
            Node::Parameter(i) => Operand::Input(*i),
            _ => self.values.get(&id).copied().unwrap_or(Operand::Unknown),
        }
    }

    pub(super) fn emit(&mut self, op: Operation) -> Operand {
        let id = self.summary.ops.len();
        self.summary.ops.push(op);
        Operand::Saved(id)
    }

    pub(super) fn operand(&mut self, k: Subscript) -> Operand {
        match k {
            Subscript::Text(id) => {
                if self.literals.is_empty() {
                    self.literals
                        .resize(self.keys.texts.len(), ("", Operand::Unknown));
                    for (text, &i) in &self.keys.texts {
                        self.literals[i].0 = text;
                    }
                }
                let (text, operand) = self.literals[id];
                if operand == Operand::Unknown {
                    self.literals[id].1 = self.emit(Operation::Text(text.to_owned()));
                }
                self.literals[id].1
            }
            Subscript::Observation(id) => self
                .observations
                .get(&id)
                .copied()
                .unwrap_or_else(|| self.value(id)),
            Subscript::Value(id) => self.value(id),
            Subscript::Operation(i) => self.expressions[&i],
            Subscript::Literal(_)
            | Subscript::Float(_)
            | Subscript::Char(_)
            | Subscript::Constructor
            | Subscript::PatternSlot(_)
            | Subscript::Wildcard
            | Subscript::EmptyArray
            | Subscript::Bool(_) => Operand::Constant(k),
            _ => Operand::Unknown,
        }
    }

    // Resolve the operand DAG once, in dependency order. Saved reads
    // keep their original version even when used after another write.
    pub(super) fn expression(&mut self, k: Subscript) -> Operand {
        let Subscript::Operation(root) = k else {
            return self.operand(k);
        };
        let mut pending = vec![root];
        while let Some(&i) = pending.last() {
            if !self.expressions.contains_key(&i) {
                let (op, args) = self.keys.operations[i];
                if let Some(j) = args.iter().find_map(|a| match a {
                    Subscript::Operation(j) if !self.expressions.contains_key(j) => Some(*j),
                    _ => None,
                }) {
                    pending.push(j);
                    continue;
                }
                let args = args.map(|k| self.operand(k));
                let v = self.emit(Operation::Apply(op, args));
                self.expressions.insert(i, v);
            }
            pending.pop();
        }
        self.expressions[&root]
    }

    pub(super) fn step(&mut self, step: &Step) -> Option<()> {
        match *step {
            Step::Eval(id) => {
                if let Some(&ScalarLoad::Read {
                    operation: Some((owner, name)),
                    scalar,
                    operands,
                    ..
                }) = self.keys.loads.get(&id)
                {
                    let inputs = self.expression(operands);
                    let name = self.operand(Subscript::Text(name));
                    let read = self.emit(Operation::Read(owner, name, inputs));
                    // A temporary collection can feed another observation
                    // without becoming an interchangeable allocation.
                    if scalar && matches!(self.node(id), Node::Plain | Node::Join(_)) {
                        self.values.insert(id, read);
                    } else {
                        self.observations.insert(id, read);
                    }
                    return Some(());
                }
                let (base, role) = match self.node(id) {
                    Node::Select(b, r) => (*b, r),
                    Node::Plain
                        if let Some(ScalarLoad::Projection(b, r)) = self.keys.loads.get(&id) =>
                    {
                        (*b, r)
                    }
                    Node::Call(f, actuals) => {
                        let callee = self.frames.get(*f)?;
                        if callee.summary.is_none() {
                            return callee.reads_only.then_some(());
                        }
                        self.summary.writes |= !callee.preserves_inputs();
                        let mut args: Vec<_> = actuals.iter().map(|&v| self.value(v)).collect();
                        if let Some(scalars) = self.keys.actuals.get(&id) {
                            for &(i, k) in scalars {
                                if let Some(slot) = args.get_mut(i) {
                                    *slot = self.expression(k);
                                }
                            }
                        }
                        let v = self.emit(Operation::Call(*f, args));
                        self.values.insert(id, v);
                        return Some(());
                    }
                    _ => return Some(()),
                };
                let index = match role {
                    Role::Field(_) => None,
                    Role::Element if let Some(&k) = self.keys.indices.get(&id) => {
                        Some(self.expression(k))
                    }
                    _ => return Some(()),
                };
                let v = self.emit(Operation::Load(self.value(base), role.clone(), index));
                self.values.insert(id, v);
            }
            Step::Write(base, ref role, value, Some(at)) if !self.keys.local.contains(&at) => {
                let [idx, rhs] = self.keys.writes.get(&at).copied().unwrap_or_default();
                let index = match (role, idx) {
                    (Role::Field(_), None) => None,
                    (Role::Element, Some(k)) => Some(self.expression(k)),
                    _ => return None,
                };
                let value = match rhs {
                    None => self.value(value),
                    Some(k) => self.expression(k),
                };
                let base = self.value(base);
                if [base, value].contains(&Operand::Unknown) || index == Some(Operand::Unknown) {
                    return None;
                }
                self.summary.writes = true;
                self.emit(Operation::Write(base, role.clone(), index, value));
            }
            Step::Control(Boundary::Panic) => {}
            Step::Control(Boundary::Guard) => {
                self.emit(Operation::Guard);
            }
            Step::Control(Boundary::Fork) => {
                self.emit(Operation::Fork);
            }
            Step::Control(Boundary::Arm) => {
                self.emit(Operation::Arm);
            }
            Step::Control(Boundary::Join) => {
                self.emit(Operation::Join);
            }
            Step::Exit(_) | Step::Control(Boundary::Enter | Boundary::Leave) => {}
            _ => return None,
        }
        Some(())
    }
}

impl Program {
    pub(super) fn bind_targets(
        &mut self,
        canonical: &[Id],
        demand: &[Option<Vec<bool>>],
        frames: &[FrameEffects],
        mut keys: Option<&mut Subscripts>,
    ) {
        // Project storage arguments only after binding the scalar operands
        // of the normal transfer. Use declaration slot order for methods too.
        for (call, node) in self.nodes.iter_mut().enumerate() {
            if let Node::Call(callee, args) = node {
                let target = canonical[*callee];
                if let Some(keys) = keys.as_mut() {
                    // Keep erased operands out of the control key. Two
                    // calls can execute the same storage transfer while
                    // returning different scalar values.
                    if (frames[*callee].summary.is_some() || frames[target].summary.is_some())
                        && (*callee != target
                            || args
                                .iter()
                                .enumerate()
                                .any(|(slot, &arg)| arg > PLAIN && !demanded(demand, target, slot)))
                    {
                        keys.projected.insert(call, (*callee, args.clone()));
                    }
                    for (slot, id) in args.iter_mut().enumerate() {
                        if !demanded(demand, target, slot) {
                            *id = PLAIN;
                        }
                    }
                }
                *callee = target;
            }
        }
    }
}

impl WriteSites {
    pub(super) fn confined(&self, body: &Program, callees: Callees<'_>) -> bool {
        if !self.roots.is_empty() {
            return false;
        }
        // An allocation owns its outer slots only. Resolve selected
        // destinations and nested writers against the same alias and
        // installation graph used to compare alternative continuations.
        let mut visibility = None;
        self.steps.iter().all(|&(index, _)| {
            let step = &body.steps[index];
            match *step {
                Step::Write(base, ..) if fresh_outer(&body.nodes, base, callees.frames) => return true,
                Step::Eval(id) if matches!(body.nodes[id], Node::Call(f, _) if callees.frames[f].confined) => return true,
                _ => {}
            }
            let state = visibility.get_or_insert_with(|| {
                let mut state = FoldState::default();
                // Initializing a new result changes no incoming storage.
                // Replay still needs all its installations at the exit.
                state.classify_sites(body, None, callees, true, &[]);
                state
            });
            match *step {
                Step::Write(base, ..) => state.private_sites[base],
                Step::Eval(id) => state.private_calls.contains(&id),
                _ => false,
            }
        })
    }

    pub(super) fn origin(&self, id: Id) -> Id {
        self.aliases.get(id).copied().unwrap_or(id)
    }
}

impl FrameEffects {
    pub(super) fn complete_result(&self, arena: &Arena) -> bool {
        self.result
            .is_some_and(|root| arena.summaries[root].complete)
    }
    pub(super) fn direct_writes(&self) -> bool {
        self.reads_only || self.written.as_ref().is_some_and(|w| w.direct)
    }

    pub(super) fn preserves_inputs(&self) -> bool {
        self.reads_only || self.deterministic || self.contents
    }

    pub(super) fn set_summary(
        &mut self,
        summary: Option<Summary>,
        edges: usize,
        body: Option<&Payloads>,
        program: &Program,
        callees: Callees<'_>,
    ) {
        if !self.reads_only && self.written.is_none() {
            self.contents = false;
            return;
        }
        self.edges = edges;
        self.stable = body.is_some_and(|g| !g.unstable);
        let scalar = body.is_some_and(|g| g.scalar_result);
        // Confinement is a storage property. A fresh aggregate can be
        // unstable for scalar numbering while preserving all inputs.
        let number_result = self.stable && (scalar || self.contents);
        self.confined = self.reads_only
            || (number_result || !program.exits.is_empty())
                && self
                    .written
                    .as_ref()
                    .is_some_and(|sites| sites.confined(program, callees));
        if self.confined
            && self.outer_fresh
            && let [v] = program.exits.as_slice()
            && let Node::Call(f, args) = &program.nodes[*v]
            && callees.frames[*f].confined
            && callees.frames[*f].outer_fresh
            && callees.frames[*f].written.is_some()
            && !program
                .storage_operands(true, None, |f| !callees.frames[f].reads_only)
                .contains(v)
        {
            // Other confined calls may have arbitrary private effects.
            // They cannot install anything into this unobserved export or
            // modify its borrowed children through incoming storage. Only
            // the outer allocation needs to be fresh for producer identity.
            let child = &callees.frames[*f].producer;
            let parameter = |v: Id| match program.nodes[v] {
                Node::Parameter(i) => Some(Some(i)),
                Node::Plain => Some(None),
                _ => None,
            };
            self.producer = if let Some((root, slots)) = child {
                slots
                    .iter()
                    .map(|&i| match i {
                        Some(i) => parameter(*args.get(i)?),
                        None => Some(None),
                    })
                    .collect::<Option<Vec<_>>>()
                    .map(|p| (*root, p))
            } else {
                args.iter()
                    .copied()
                    .map(parameter)
                    .collect::<Option<Vec<_>>>()
                    .map(|p| (*f, p))
            };
        }
        let confined = number_result && self.confined;
        self.deterministic = confined && scalar;
        self.contents &= confined && !scalar;
        // Private stores still execute, including on failure paths. Their
        // local memory versions cannot be exported to the caller. Number
        // the whole scalar application against its entry state instead.
        self.summary = summary
            .filter(|s| !self.contents && (!self.deterministic || !s.writes))
            .or_else(|| confined.then(Summary::default));
    }

    pub(super) fn destinations<'a>(
        &'a self,
        args: &'a [Id],
    ) -> Option<impl Iterator<Item = Id> + 'a> {
        let slots = &self.written.as_ref()?.roots;
        if slots.last().is_some_and(|&slot| slot >= args.len()) {
            return None;
        }
        Some(slots.iter().map(|&slot| args[slot]))
    }
}

impl<'a> WriterOrigins<'a> {
    // Distinct holders can contain the same destination. Keep alternatives
    // as shared nodes until all requested slots have been selected.
    pub(super) fn merge(&mut self, n: usize) -> Option<WriterOrigin> {
        let start = self.results.len() - n;
        let first = *self.results.get(start)?;
        if self.results[start..].iter().all(|&v| v == first) {
            self.results.truncate(start);
            return Some(first);
        }
        self.choices.push(self.results.split_off(start));
        Some(WriterOrigin::Choice(self.choices.len() - 1))
    }

    pub(super) fn resolve(&mut self, task: ProjectionTask<'a>) -> Option<WriterOrigin> {
        self.results.clear();
        self.pending.push(task);
        let result = self.evaluate();
        // One unknown alternative invalidates each enclosing proof.
        for task in self.pending.drain(..) {
            if let ProjectionTask::Cache(key) = task {
                self.cache.insert(key, None);
            }
        }
        result
    }

    pub(super) fn evaluate(&mut self) -> Option<WriterOrigin> {
        use ProjectionTask::*;
        use WriterOrigin::*;
        while let Some(task) = self.pending.pop() {
            let value = match task {
                Result(call, root) => {
                    let Node::Call(_, args) = &self.nodes[call] else {
                        return None;
                    };
                    let actual = |slot: usize| {
                        args.get(slot)
                            .filter(|&&v| v < call)
                            .map(|&v| self.values[v])
                    };
                    match &self.arena.nodes[root] {
                        Node::Site(..) => Returned(call, root),
                        Node::Parameter(slot) => actual(*slot)?,
                        Node::Join(arms) => {
                            let key = ProjectionKey::Reader(call, root);
                            if let Some(&hit) = self.cache.get(&key) {
                                hit?
                            } else {
                                self.pending.push(Cache(key));
                                self.pending.push(Merge(arms.len()));
                                self.pending.extend(arms.iter().map(|&v| Result(call, v)));
                                continue;
                            }
                        }
                        Node::Select(base, role) => {
                            // The arena distributes selections across joins.
                            // A remaining path has one formal root.
                            let holder = actual(*self.arena.summaries[root].parameters.first()?)?;
                            let key = ProjectionKey::Path(holder, root);
                            if let Some(&hit) = self.cache.get(&key) {
                                hit?
                            } else {
                                #[cfg(test)]
                                WRITER_PATHS.set(WRITER_PATHS.get() + 1);
                                self.pending.push(Cache(key));
                                self.pending.push(Select(role));
                                self.pending.push(Result(call, *base));
                                continue;
                            }
                        }
                        _ => return None,
                    }
                }
                Select(role) => {
                    self.pending.push(Project(self.results.pop()?, role));
                    continue;
                }
                Project(holder, role) => {
                    let key = ProjectionKey::Slot(holder, role);
                    if let Some(&hit) = self.cache.get(&key) {
                        hit?
                    } else {
                        match holder {
                            Local(id) if !self.mutable[id] => {
                                self.values[self.slots.get(&(id, role)).copied().flatten()?]
                            }
                            Returned(call, site) if !self.mutable[call] => {
                                let &child = self.arena.selections.get(&(site, role.clone()))?;
                                self.pending.push(Cache(key));
                                self.pending.push(Result(call, child));
                                continue;
                            }
                            Choice(id) => {
                                let arms = &self.choices[id];
                                self.pending.push(Cache(key));
                                self.pending.push(Merge(arms.len()));
                                self.pending
                                    .extend(arms.iter().map(|&arm| Project(arm, role)));
                                continue;
                            }
                            _ => return None,
                        }
                    }
                }
                Merge(n) => self.merge(n)?,
                Cache(key) => {
                    self.cache.insert(key, self.results.last().copied());
                    continue;
                }
            };
            self.results.push(value);
        }
        self.results.pop()
    }
}

impl Program {
    pub(super) fn indirect(&self, v: Id) -> bool {
        matches!(
            self.nodes[v],
            Node::Call(..) | Node::Join(..) | Node::Select(..)
        )
    }

    // Start from initial contents, then exclude every holder that can be
    // changed. A selected child is a different destination from its holder.
    // Any later replacement comes from a store operand or a writer input,
    // so seed both, including values installed through aliases. An unresolved
    // projection conservatively reaches all its inputs.
    pub(super) fn writer_aliases(&self, frames: &[FrameEffects], arena: &Arena) -> Vec<Id> {
        self.writer_bindings(frames, arena).0
    }

    pub(super) fn writer_bindings(
        &self,
        frames: &[FrameEffects],
        arena: &Arena,
    ) -> (Vec<Id>, Vec<bool>) {
        let mut mutable = vec![false; self.nodes.len()];
        let mut aliases = self.writer_origins(frames, arena, &mutable);
        let mut pending = Vec::new();
        for step in &self.steps {
            match *step {
                Step::Write(..) => step.inputs(&mut pending),
                Step::Eval(id)
                    if let Node::Call(f, args) = &self.nodes[id]
                        && !frames[*f].reads_only =>
                {
                    pending.extend(args)
                }
                _ => {}
            }
        }
        let mut changed = false;
        while let Some(v) = pending.pop() {
            let id = aliases[v];
            if !std::mem::replace(&mut mutable[id], true) {
                changed |= matches!(self.nodes[id], Node::Site(..) | Node::Call(..));
                self.nodes[id].each(|child| pending.push(child));
            }
        }
        if changed {
            aliases = self.writer_origins(frames, arena, &mutable);
        }
        (aliases, mutable)
    }

    pub(super) fn writer_origins(
        &self,
        frames: &[FrameEffects],
        arena: &Arena,
        mutable: &[bool],
    ) -> Vec<Id> {
        use WriterOrigin::*;
        let mut parameters = HashMap::new();
        let mut aliases: Vec<_> = (0..self.nodes.len()).collect();
        let mut origins = WriterOrigins {
            pending: Vec::new(),
            results: Vec::new(),
            nodes: &self.nodes,
            arena,
            mutable,
            values: (0..self.nodes.len()).map(Local).collect(),
            choices: Vec::new(),
            slots: HashMap::new(),
            cache: HashMap::new(),
        };
        // Resolution can append a projection after its consumer. Walk
        // dependencies once in postorder, leaving cyclic aliases opaque.
        let mut order = Vec::new();
        let mut seen = vec![false; self.nodes.len()];
        let mut stack = Vec::new();
        for i in 0..self.nodes.len() {
            stack.push((i, false));
            while let Some((v, exit)) = stack.pop() {
                if exit {
                    order.push(v);
                } else if !std::mem::replace(&mut seen[v], true) {
                    stack.push((v, true));
                    self.nodes[v].each(|child| stack.push((child, false)));
                }
            }
        }
        let mut done = vec![false; self.nodes.len()];
        for id in order {
            let node = &self.nodes[id];
            done[id] = true;
            let binding = match node {
                Node::Parameter(slot) => Some(Local(*parameters.entry(*slot).or_insert(id))),
                Node::Join(values) if values.iter().all(|&v| done[v] && v != id) => {
                    origins.results.clear();
                    origins
                        .results
                        .extend(values.iter().map(|&v| origins.values[v]));
                    origins.merge(values.len())
                }
                Node::Site(_, fields) if !mutable[id] => {
                    for (role, child) in fields {
                        origins
                            .slots
                            .entry((id, role))
                            .and_modify(|v| *v = None)
                            .or_insert(Some(*child));
                    }
                    continue;
                }
                Node::Call(f, _) if frames[*f].reads_only => frames[*f]
                    .result
                    .and_then(|root| origins.resolve(ProjectionTask::Result(id, root))),
                Node::Call(f, args) => frames[*f]
                    .written
                    .as_ref()
                    .and_then(|w| w.forwarded)
                    .and_then(|slot| args.get(slot))
                    .map(|&v| origins.values[v]),
                Node::Select(base, role) => {
                    origins.resolve(ProjectionTask::Project(origins.values[*base], role))
                }
                _ => continue,
            };
            if let Some(value) = binding {
                origins.values[id] = value;
                // Parameters are terminal identities even when extraction
                // placed a capture port after the expression using it.
                if let Local(v) = value
                    && (v < id || matches!(self.nodes[v], Node::Parameter(_)))
                {
                    aliases[id] = v;
                }
            }
        }
        aliases
    }

    pub(super) fn resolve_closure_results(
        &mut self,
        bodies: &mut [Program],
        start: usize,
        frames: &[FrameEffects],
        arena: &Arena,
        named: &HashMap<Span, (Id, Arc<NormalProof>)>,
    ) {
        let mut pending: Vec<_> = self
            .closures
            .iter()
            .map(|c| (c.body - start, false))
            .collect();
        let mut seen = HashSet::new();
        while let Some((id, exit)) = pending.pop() {
            if exit {
                // Extraction numbers nested bodies before their enclosing
                // body, but a named proof can return a lambda declared in any
                // later function. Resolve against the whole table; the body
                // being resolved is withheld and treated as unknown.
                let mut body = std::mem::take(&mut bodies[id]);
                body.closure_results(bodies, Some(id), start, frames, arena, named);
                bodies[id] = body;
            } else if seen.insert(id) {
                pending.push((id, true));
                pending.extend(bodies[id].closures.iter().map(|c| (c.body - start, false)));
            }
        }
        self.closure_results(bodies, None, start, frames, arena, named);
    }

    // Selectors and invocation results share one fact worklist. Unknown leaves
    // carry wildcard contents, so projecting them cannot manufacture certainty.
    pub(super) fn callable_selections(&self, outputs: &HashSet<Id>) -> storage::Storage {
        let mut graph = storage::Storage::new(self.nodes.len());
        let closures: HashSet<_> = self.closures.iter().map(|c| c.value).collect();
        for (id, node) in self.nodes.iter().enumerate() {
            match node {
                Node::Join(arms) => {
                    for &arm in arms {
                        graph.copy(arm, id);
                    }
                }
                Node::Select(base, role) => graph.load(*base, role.clone(), id),
                Node::Site(_, fields) => {
                    graph.site(id);
                    for (role, child) in fields {
                        graph.store(id, role.clone(), *child);
                    }
                }
                _ if !outputs.contains(&id) => {
                    graph.site(id);
                    if !closures.contains(&id) && !matches!(node, Node::Named(_)) {
                        graph.store(id, Role::Any, id);
                    }
                }
                _ => {}
            }
        }
        for step in &self.steps {
            if let Step::Write(base, role, value, _) = step {
                graph.store(*base, role.clone(), *value);
            }
        }
        // Result dependencies are installed lazily, so their actuals must be
        // available alongside selectors without traversing unrelated storage.
        graph.restrict_to_bases(
            self.steps
                .iter()
                .filter_map(|step| match step {
                    Step::Invoke(target, args, _, _) => Some((target, args)),
                    _ => None,
                })
                .flat_map(|(target, args)| std::iter::once(*target).chain(args.iter().copied()))
                .chain(
                    self.closures
                        .iter()
                        .flat_map(|c| c.captures.iter().copied()),
                ),
        );
        graph
    }

    pub(super) fn normal_results(
        &self,
        frames: &[FrameEffects],
        arena: &Arena,
    ) -> Option<NormalProof> {
        let (mut aliases, mut mutable) = self.writer_bindings(frames, arena);
        let mut pending = Vec::new();
        for step in &self.steps {
            if let Step::Invoke(_, args, _, _) = step {
                pending.extend(args.iter().copied());
            }
        }
        if self.steps.iter().any(|s| matches!(s, Step::Invoke(..))) {
            pending.extend(
                self.closures
                    .iter()
                    .flat_map(|c| c.captures.iter().copied()),
            );
        }
        let mut changed = false;
        while let Some(id) = pending.pop() {
            let id = aliases[id];
            if !std::mem::replace(&mut mutable[id], true) {
                changed = true;
                // Callable arguments can expose mutable descendants.
                self.nodes[id].each(|v| pending.push(v));
            }
        }
        if changed {
            // Invocation may change a holder used by a result projection.
            // Recompute origins after invalidating its initializer evidence.
            aliases = self.writer_origins(frames, arena, &mutable);
        }
        let closures: HashMap<_, _> = self.closures.iter().map(|c| (c.value, c)).collect();
        let invokes: HashMap<_, _> = self
            .steps
            .iter()
            .filter_map(|s| match s {
                Step::Invoke(f, args, out, _) => Some((*out, (*f, args))),
                _ => None,
            })
            .collect();
        let mut nodes = Vec::new();
        let mut mapped = HashMap::new();
        let mut active = HashSet::new();
        let mut pending: Vec<_> = self.exits.iter().map(|&v| (aliases[v], false)).collect();
        while let Some((id, exit)) = pending.pop() {
            if mapped.contains_key(&id) {
                continue;
            }
            let mut node = if let Some(c) = closures.get(&id) {
                NormalResult::Closure(c.body, c.captures.clone())
            } else if let Some((f, args)) = invokes.get(&id) {
                NormalResult::Invoke(*f, (*args).clone())
            } else {
                match &self.nodes[id] {
                    Node::Parameter(p) => NormalResult::Parameter(*p),
                    Node::Join(_) | Node::Select(..) | Node::Named(_) => {
                        NormalResult::Value(self.nodes[id].clone())
                    }
                    Node::Site(..) if !mutable[id] => NormalResult::Value(self.nodes[id].clone()),
                    _ => return None,
                }
            };
            let mut children = Vec::new();
            match &node {
                NormalResult::Closure(_, a) => children.extend(a),
                NormalResult::Invoke(f, a) => {
                    children.push(*f);
                    children.extend(a);
                }
                NormalResult::Value(n) => n.each(|v| children.push(v)),
                NormalResult::Parameter(_) => {}
            }
            if !exit {
                if !active.insert(id) {
                    return None;
                }
                pending.push((id, true));
                pending.extend(children.into_iter().map(|v| (aliases[v], false)));
                continue;
            }
            let mut map = |v| mapped[&aliases[v]];
            match &mut node {
                NormalResult::Closure(_, a) => a.iter_mut().for_each(|v| *v = map(*v)),
                NormalResult::Invoke(f, a) => {
                    *f = map(*f);
                    a.iter_mut().for_each(|v| *v = map(*v));
                }
                NormalResult::Value(n) => n.remap(&mut map),
                NormalResult::Parameter(_) => {}
            }
            mapped.insert(id, nodes.len());
            nodes.push(node);
        }
        let root = nodes.len();
        nodes.push(NormalResult::Value(Node::Join(
            self.exits.iter().map(|v| mapped[&aliases[*v]]).collect(),
        )));
        Some(NormalProof { nodes, root })
    }

    // Result equations are instantiated once per invocation/candidate. Nested
    // calls subscribe to the same delta queue; executable steps remain intact.
    pub(super) fn closure_results(
        &mut self,
        bodies: &[Program],
        withheld: Option<usize>,
        start: usize,
        frames: &[FrameEffects],
        arena: &Arena,
        named: &HashMap<Span, (Id, Arc<NormalProof>)>,
    ) {
        if self.closures.is_empty() {
            return;
        }
        type Port = (Id, Id);
        type Call = (Vec<Port>, Port, Vec<Id>);
        let mut calls: HashMap<Id, Vec<Call>> = HashMap::new();
        let mut outputs = HashSet::new();
        for step in &self.steps {
            if let Step::Invoke(f, args, out, _) = step {
                calls.entry(*f).or_default().push((
                    args.iter().map(|&v| (v, v)).collect(),
                    (*out, *out),
                    Vec::new(),
                ));
                outputs.insert(*out);
            }
        }
        if calls.is_empty() {
            return;
        }
        let mut graph = self.callable_selections(&outputs);
        let unknown = graph.fresh_site();
        graph.store(unknown, Role::Any, unknown);
        let mut bindings: HashMap<Id, (Id, Vec<Port>)> = self
            .closures
            .iter()
            .map(|c| {
                (
                    c.value,
                    (c.body, c.captures.iter().map(|&v| (v, v)).collect()),
                )
            })
            .collect();
        let mut proofs = HashMap::new();
        for (value, node) in self.nodes.iter().enumerate() {
            if let Node::Named(span) = node
                && let Some((body, proof)) = named.get(span)
            {
                bindings.insert(value, (*body, Vec::new()));
                proofs.insert(*body, Some(proof.clone()));
            }
        }
        // Bodies below `start` are named functions with precomputed proofs.
        let program = |body: Id| {
            body.checked_sub(start)
                .filter(|&i| Some(i) != withheld)
                .and_then(|i| bodies.get(i))
        };
        for (body, _) in bindings.values() {
            if *body >= start {
                proofs
                    .entry(*body)
                    .or_insert_with(|| program(*body)?.normal_results(frames, arena).map(Arc::new));
            }
        }
        // Resolve lexical/capture facts before subscribing invocation results.
        graph.solve();
        let original = std::mem::take(&mut calls);
        for (target, users) in original {
            let proxy = graph.fresh();
            calls.insert(proxy, users);
            graph.copy(target, proxy);
        }
        let mut forwarded = HashMap::new();
        let mut results: HashMap<Port, Vec<Id>> = HashMap::new();
        let mut reached = |graph: &mut storage::Storage, target, site| {
            let Some(users) = calls.get(&target).cloned() else {
                return;
            };
            for (args, out, mut ancestry) in users {
                let binding = bindings.get(&site).cloned();
                if let Some((body, _)) = &binding {
                    proofs.entry(*body).or_insert_with(|| {
                        program(*body)?.normal_results(frames, arena).map(Arc::new)
                    });
                }
                let proof = binding.as_ref().and_then(|(body, _)| {
                    if ancestry.contains(body) {
                        return None;
                    }
                    proofs.get(body).and_then(Option::as_ref).cloned()
                });
                let Some(((body, captures), proof)) = binding.as_ref().zip(proof) else {
                    graph.copy(unknown, out.0);
                    continue;
                };
                ancestry.push(*body);
                let actuals: Vec<_> = args.iter().chain(captures).copied().collect();
                if let Some(values) = forwarding(
                    (*body, actuals.clone()),
                    graph,
                    &bindings,
                    &proofs,
                    &mut forwarded,
                    &mut HashSet::new(),
                ) {
                    for value in values {
                        graph.copy(value.0, out.0);
                        results.entry(out).or_default().push(value.1);
                    }
                    continue;
                }
                let mut ports: Vec<Port> = Vec::with_capacity(proof.nodes.len());
                for node in &proof.nodes {
                    if let NormalResult::Parameter(p) = node {
                        ports.push(actuals.get(*p).copied().unwrap_or((unknown, out.1)));
                        continue;
                    }
                    let pid = self.nodes.len();
                    self.nodes.push(Node::Plain);
                    let gid = graph.fresh();
                    let port = (gid, pid);
                    match node {
                        NormalResult::Closure(body, captures) => {
                            let captures: Vec<_> = captures.iter().map(|&v| ports[v]).collect();
                            self.closures.push(Closure {
                                value: pid,
                                body: *body,
                                captures: captures.iter().map(|v| v.1).collect(),
                            });
                            bindings.insert(gid, (*body, captures));
                            graph.site(gid);
                        }
                        NormalResult::Invoke(f, args) => {
                            // A fresh subscription also receives already-known targets.
                            let proxy = graph.fresh();
                            calls.insert(
                                proxy,
                                vec![(
                                    args.iter().map(|&v| ports[v]).collect(),
                                    port,
                                    ancestry.clone(),
                                )],
                            );
                            graph.copy(ports[*f].0, proxy);
                        }
                        NormalResult::Value(n) => {
                            match n {
                                Node::Join(a) => {
                                    for &v in a {
                                        graph.copy(ports[v].0, gid);
                                    }
                                }
                                Node::Select(v, r) => graph.load(ports[*v].0, r.clone(), gid),
                                Node::Site(_, fields) => {
                                    graph.site(gid);
                                    for (r, v) in fields {
                                        graph.store(gid, r.clone(), ports[*v].0);
                                    }
                                }
                                Node::Named(span) => {
                                    if let Some((body, proof)) = named.get(span) {
                                        bindings.insert(gid, (*body, Vec::new()));
                                        proofs.entry(*body).or_insert_with(|| Some(proof.clone()));
                                        graph.site(gid);
                                    } else {
                                        graph.copy(unknown, gid);
                                    }
                                }
                                _ => unreachable!(),
                            }
                            let mut n = n.clone();
                            n.remap(&mut |v: Id| ports[v].1);
                            self.nodes[pid] = n;
                        }
                        NormalResult::Parameter(_) => unreachable!(),
                    }
                    ports.push(port);
                }
                let root = ports[proof.root];
                graph.copy(root.0, out.0);
                results.entry(out).or_default().push(root.1);
            }
        };
        graph.solve_with(&mut reached);
        // Close unresolved cycles conservatively without repeated body scans.
        // Every synthetic output is a dependency of an original invocation.
        for &out in &outputs {
            if graph.sites(out).is_empty() {
                graph.copy(unknown, out);
            }
        }
        graph.solve_with(&mut reached);
        for ((gid, pid), values) in results {
            if !graph.sites(gid).is_empty() && !graph.sites(gid).contains(&unknown) {
                self.nodes[pid] = Node::Join(values);
            }
        }
    }

    pub(super) fn forward_results(&mut self, frames: &[FrameEffects], arena: &Arena) {
        let aliases = self.writer_aliases(frames, arena);
        // Export the evaluated origin, independently of the operations
        // used to observe or transport it. Leave every evaluation in
        // place for effects and exceptional continuations. The origin
        // proof excludes holders changed by any store or writer.
        for exit in &mut self.exits {
            let origin = aliases[*exit];
            if matches!(self.nodes[origin], Node::Call(..)) {
                *exit = origin;
            }
        }
        // A pure forwarding edge no longer supplies a result. Its
        // operands have already executed and its unwind remains here.
        if let Some(used) = self.reader_uses(frames) {
            self.steps.retain_mut(|step| {
                if let Step::Eval(id) = *step
                    && !used[id]
                    && aliases[id] != id
                    && let Node::Call(f, _) = self.nodes[id]
                    && frames[f].leaf_reader
                {
                    if !frames[f].may_panic {
                        return false;
                    }
                    *step = Step::Control(Boundary::Panic);
                }
                true
            });
        }
    }

    pub(super) fn write_sites(&self, frames: &[FrameEffects], arena: &Arena) -> Option<WriteSites> {
        let mut pending = Vec::new();
        let mut steps = Vec::new();
        let mut resolve = self.exits.iter().any(|&v| self.indirect(v));
        let mut returns = false;
        let mut direct = true;
        let mut direct_formals = true;
        for (index, step) in self.steps.iter().enumerate() {
            match *step {
                Step::Write(base, ..) => {
                    direct &= matches!(self.nodes[base], Node::Site(..));
                    direct_formals &=
                        matches!(self.nodes[base], Node::Site(..) | Node::Parameter(_));
                    pending.push(base);
                    steps.push((index, ResultUse::Discarded));
                }
                Step::Eval(id) => {
                    if let Node::Call(f, args) = &self.nodes[id]
                        && !frames[*f].reads_only
                    {
                        direct_formals &= frames[*f].written.as_ref()?.direct_formals;
                        direct &= direct_formals;
                        for v in frames[*f].destinations(args)? {
                            direct &= matches!(self.nodes[v], Node::Site(..));
                            direct_formals &=
                                matches!(self.nodes[v], Node::Site(..) | Node::Parameter(_));
                            pending.push(v);
                        }
                        resolve |= args.iter().any(|&v| self.indirect(v));
                        returns |= frames[*f].written.as_ref()?.returns;
                        steps.push((index, ResultUse::Discarded));
                    }
                }
                Step::Control(Boundary::RegisterRecovery)
                | Step::Writable(_)
                | Step::Invoke(..)
                | Step::CallEdge(_) => return None,
                _ => {}
            }
        }
        let aliases = if resolve {
            self.writer_aliases(frames, arena)
        } else {
            Vec::new()
        };
        let mut seen = HashSet::new();
        let mut slots = Vec::new();
        while let Some(id) = pending.pop() {
            let id = aliases.get(id).copied().unwrap_or(id);
            if !seen.insert(id) {
                continue;
            }
            match &self.nodes[id] {
                Node::Parameter(i) => slots.push(*i),
                Node::Join(ids) if !ids.is_empty() => pending.extend(ids),
                Node::Select(base, _) => pending.push(*base),
                Node::Site(..) | Node::Call(..) => {}
                _ => return None,
            }
        }
        slots.sort_unstable();
        slots.dedup();
        if returns {
            // Trace store operands first. A use solely through an exit is
            // live only when this invocation's own result is required.
            let mut demand = vec![ResultUse::Discarded; self.nodes.len()];
            for &(index, _) in &steps {
                match self.steps[index] {
                    Step::Eval(id) => {
                        self.nodes[id].each(|v| pending.push(aliases.get(v).copied().unwrap_or(v)))
                    }
                    ref step => step.inputs(&mut pending),
                }
            }
            for usage in [ResultUse::Store, ResultUse::Exit] {
                if usage == ResultUse::Exit {
                    pending.extend(&self.exits);
                }
                while let Some(id) = pending.pop() {
                    if demand[id] == ResultUse::Discarded {
                        demand[id] = usage;
                        self.nodes[id].each(|v| pending.push(v));
                    }
                }
            }
            let mut escaping = None;
            for (index, usage) in &mut steps {
                if let Step::Eval(id) = self.steps[*index] {
                    *usage = if demand[id] == ResultUse::Store
                        && !escaping
                            .get_or_insert_with(|| {
                                self.live_storage(false, |f| !frames[f].reads_only)
                            })
                            .contains(&id)
                    {
                        ResultUse::Local
                    } else {
                        demand[id]
                    };
                }
            }
        }
        let exit_origin = |&id: &Id| match self.nodes[aliases.get(id).copied().unwrap_or(id)] {
            Node::Parameter(slot) => Some(slot),
            _ => None,
        };
        let forwarded = self.exits.first().and_then(exit_origin).filter(|&slot| {
            self.exits
                .iter()
                .all(|exit| exit_origin(exit) == Some(slot))
        });
        Some(WriteSites {
            direct,
            direct_formals,
            roots: slots,
            steps,
            aliases,
            exclusive: if returns {
                self.exclusive_returns().into_iter().collect()
            } else {
                HashSet::new()
            },
            returns: !self.exits.is_empty(),
            forwarded,
        })
    }

    // This certificate concerns allocation identity only, never its contents.
    // The caller constructs frames only for completed non-rebinding programs.
    pub(super) fn fresh_outer_result(&self, frames: &[FrameEffects]) -> bool {
        if self.exits.is_empty() {
            return false;
        }
        let mut states = HashMap::new();
        let mut pending: Vec<_> = self.exits.iter().map(|&id| (id, false)).collect();
        while let Some((id, finished)) = pending.pop() {
            #[cfg(test)]
            OUTER_PROOF_STEPS.set(OUTER_PROOF_STEPS.get() + 1);
            if finished {
                states.insert(id, true);
                continue;
            }
            match states.get(&id) {
                Some(true) => continue,
                Some(false) => return false,
                None => {}
            }
            states.insert(id, false);
            pending.push((id, true));
            match &self.nodes[id] {
                Node::Site(..) => {}
                Node::Call(f, _) if frames[*f].outer_fresh => {}
                Node::Join(arms) if !arms.is_empty() => {
                    pending.extend(arms.iter().map(|&id| (id, false)))
                }
                _ => return false,
            }
        }
        true
    }

    pub(super) fn frame_effects(
        &self,
        frames: &[FrameEffects],
        effect: &Effect,
        arena: &Arena,
    ) -> FrameEffects {
        let mut forwards = false;
        let mut leaf = true;
        let mut may_panic = false;
        let mut reads_only = self.alternatives.is_empty() && self.closures.is_empty();
        for step in &self.steps {
            match step {
                Step::Eval(id) => {
                    if let Node::Call(target, _) = self.nodes[*id] {
                        leaf = false;
                        may_panic |= frames[target].may_panic;
                        reads_only &= frames[target].reads_only;
                        forwards |= !frames[target].reads_only;
                    }
                }
                Step::Control(Boundary::Panic) => may_panic = true,
                Step::Control(Boundary::RegisterRecovery) => reads_only = false,
                Step::Control(_) | Step::Exit(_) => {}
                // Local assignment sites have been cleared by folding.
                // Require the private binding allocation too: a protected
                // place can use the same role but is externally visible.
                Step::Write(base, Role::Field(name), _, None)
                    if name == Role::BINDING
                        && matches!(&self.nodes[*base],
                        Node::Site(_, slots) if matches!(slots.as_slice(),
                            [(Role::Field(field), _)] if field == Role::BINDING)) => {}
                Step::Write(..) | Step::Writable(_) => reads_only = false,
                _ => return FrameEffects::default(),
            }
        }
        let known = !effect.unknown && self.alternatives.is_empty() && self.closures.is_empty();
        FrameEffects {
            stable: false,
            confined: false,
            fresh: effect.fresh_container && effect.summary.is_some(),
            outer_fresh: self.fresh_outer_result(frames),
            producer: None,
            contents: effect.fresh_container && effect.summary.is_some(),
            deterministic: false,
            summary: None,
            edges: 0,
            result: effect.summary.as_ref().map(|s| s.root),
            written: if known && !reads_only {
                self.write_sites(frames, arena)
            } else {
                None
            },
            leaf_reader: known && leaf && reads_only,
            may_panic,
            reads_only: known && reads_only,
            forwards: forwards && self.exits.is_empty() && self.closures.is_empty(),
        }
    }

    // Number each path once within the read-only portion of the arms.
    // Saved values from before the fork retain their exact version. A
    // weak path number never replaces a scalar or an allocation identity.
    pub(super) fn storage_paths(
        &self,
        numbers: &[Id],
        fork: usize,
        continuation: &[bool],
    ) -> HashMap<Id, (Id, bool)> {
        let mut paths = HashMap::new();
        let mut interned = HashMap::new();
        for (i, step) in self.steps.iter().enumerate().skip(fork) {
            if !continuation[i]
                && let Step::Eval(id) = *step
                && let Node::Select(base, role) = &self.nodes[id]
            {
                let (root, element) = paths.get(base).copied().unwrap_or((numbers[*base], false));
                let next = numbers.len() + interned.len();
                paths.insert(
                    id,
                    (
                        *interned.entry((root, role)).or_insert(next),
                        element || *role == Role::Element,
                    ),
                );
            }
        }
        paths
    }

    // Even when selectors cannot be equated, their alternatives may feed
    // the same downstream storage analysis. Keep each load in its branch.
    // Only factor a further forwarding frame, never distinct leaf writes.
    pub(super) fn join_forwarded_inputs(
        &mut self,
        blocks: &FoldBlocks,
        fold: &FoldState,
        live: &[Id],
        frames: &[FrameEffects],
        shared: &mut impl FnMut(Id, Id),
    ) -> bool {
        if !self.exits.is_empty() || !self.closures.is_empty() {
            return false;
        }
        // Cut every normal path at its first state-changing call.
        // Before the cut, loads and exceptional exits retain their original
        // order. Beyond it each path owns an arbitrary continuation. A
        // mixed join would let an uncalled path bypass the invocation.
        let FoldBlocks { flow, ops, loops } = blocks;
        let Some(fork) = self.steps.iter().enumerate().position(|(i, s)| {
            matches!(s, Step::Control(Boundary::Fork)) && flow.at[i] != flow.at[i + 1]
        }) else {
            return false;
        };
        let mut continuation = vec![false; self.steps.len()];
        let mut outgoing = vec![false; ops.len()];
        let mut split = vec![false; self.steps.len()];
        let mut entered = vec![None; ops.len()];
        entered[0] = Some(false);
        let mut pending = vec![0];
        let mut calls = Vec::new();
        while let Some(block) = pending.pop() {
            let mut called = entered[block] == Some(true);
            for &index in &ops[block] {
                // Common work before the first choice already dominates
                // all alternatives, including any shared mutations.
                if index < fork {
                    continue;
                }
                if called {
                    continuation[index] = true;
                    continue;
                }
                match self.steps[index] {
                    Step::Eval(id) => {
                        if let Node::Call(target, args) = &self.nodes[id] {
                            // A resolved read can supply an index. Execute it
                            // in place, including its exceptional successors.
                            if frames[*target].reads_only {
                                continue;
                            }
                            split[index] = true;
                            calls.push((id, *target, args));
                            called = true;
                        }
                    }
                    Step::Control(Boundary::Panic) => {}
                    // Only a read-only region may precede the shared call
                    // in an individual arm. Leave its panic edges in place.
                    Step::Control(Boundary::While | Boundary::Repeat)
                        if loops[&index].reads_only => {}
                    _ => return false,
                }
            }
            outgoing[block] = called;
            if flow.next[block].is_empty() && !called {
                return false;
            }
            for &next in &flow.next[block] {
                match entered[next] {
                    Some(previous) if previous != called => return false,
                    Some(_) => {}
                    None => {
                        entered[next] = Some(called);
                        pending.push(next);
                    }
                }
            }
        }
        let Some(&(first, target, args)) = calls.first() else {
            return false;
        };
        if calls.len() < 2 {
            return false;
        }
        let numbers = &fold.values;
        let mut paths = None;
        // Compare whole argument vectors under the same reaching state.
        // Each position must select the identical storage relation. Different
        // indices can do so only via the weak element slot of the same base.
        for &(id, other, values) in &calls[1..] {
            if other != target
                || values.len() != args.len()
                || fold.scalar_args.get(&first) != fold.scalar_args.get(&id)
            {
                return false;
            }
            for (&a, &b) in args.iter().zip(values) {
                if numbers[a] != numbers[b] {
                    let paths = paths
                        .get_or_insert_with(|| self.storage_paths(numbers, fork, &continuation));
                    if !matches!(paths.get(&a), Some((_, true))) || paths.get(&a) != paths.get(&b) {
                        return false;
                    }
                }
            }
        }
        // Installation paths use the weak element role even at the leaf.
        // The ordered writes themselves still distinguish different selectors.
        for &(id, _, _) in &calls[1..] {
            shared(id, first);
        }
        if paths.is_some() && !frames[target].forwards {
            // Keep the leaf calls and their distinct selectors, discarding
            // only bookkeeping that cannot reach a storage observation.
            self.steps
                .retain(|step| !matches!(step, Step::Eval(id) if live[*id] == usize::MAX));
            return true;
        }
        // The alternatives have no stores before the cut, so they
        // meet at one unchanged storage state. Keep an intact
        // argument vector there, never a Cartesian product of slot joins.
        // A continuation still uses its own saved pre-call values.
        let mut before = Vec::new();
        let mut after = Vec::new();
        let mut steps = self.steps.drain(..).enumerate();
        while let Some((i, step)) = steps.next() {
            if let Step::Control(Boundary::While | Boundary::Repeat) = step {
                let dst = if continuation[i] {
                    &mut after
                } else {
                    &mut before
                };
                dst.push(step);
                dst.extend(steps.by_ref().take(loops[&i].end - i - 1).map(|(_, s)| s));
                continue;
            }
            match step {
                Step::Control(Boundary::Fork | Boundary::Arm | Boundary::Join) => {
                    // Retain the nesting of both the argument choices and
                    // the post-call choices, even for asymmetric suffixes.
                    before.push(step.clone());
                    after.push(step);
                }
                Step::Control(Boundary::Guard) => {
                    if outgoing[flow.at[i]] {
                        after.push(step);
                    } else {
                        before.push(step);
                    }
                }
                Step::Control(Boundary::Enter) => before.push(step),
                Step::Control(Boundary::Leave) | Step::Exit(_) => after.push(step),
                _ if entered[flow.at[i]].is_none() => {}
                Step::Eval(id) if live[id] == usize::MAX => {}
                _ if continuation[i] => after.push(step),
                Step::Eval(id) if split[i] => {
                    if id != first {
                        self.nodes[id] = Node::Join(vec![first]);
                    }
                }
                _ => before.push(step),
            }
        }
        drop(steps);
        before.push(Step::Eval(first));
        self.steps = before;
        let used = self.result_uses(&after);
        self.append_continuations(after, fold, shared, &used);
        true
    }

    // A resolved reader with no live result contributes only its failure
    // edge to storage replay. Operand evaluation stays at the original
    // site, including any writes, regardless of how the reader was spelled.
    pub(super) fn reader_uses(&self, frames: &[FrameEffects]) -> Option<Vec<bool>> {
        if !self.steps.iter().any(|step| matches!(step, Step::Eval(id) if matches!(self.nodes[*id], Node::Call(f, _) if frames[f].reads_only))) {
            return None;
        }
        let mut used = self.result_uses(&self.steps);
        for &id in &self.exits {
            used[id] = true;
        }
        for closure in &self.closures {
            for &id in &closure.captures {
                used[id] = true;
            }
        }
        Some(used)
    }

    pub(crate) fn normal_flow(&self) -> storage::Flow {
        storage::Flow::build(
            std::iter::once(Some(Boundary::Enter))
                .chain(self.steps.iter().map(|s| match s {
                    Step::Exit(_) => Some(Boundary::Return),
                    Step::Control(b) => Some(*b),
                    _ => None,
                }))
                .chain([Some(Boundary::Leave)]),
        )
    }

    // Return just the edges carrying an exported allocation out of the
    // frame. Prefix effects and other calls execute in their original rows.
    // Only a set of mutually exclusive transfers can inherit a namespace.
    pub(crate) fn exclusive_returns(&self) -> Vec<usize> {
        if self.exits.is_empty() || !self.alternatives.is_empty() {
            return Vec::new();
        }
        let mut exits = HashSet::new();
        let mut pending = self.exits.clone();
        while let Some(id) = pending.pop() {
            if exits.insert(id)
                && let Node::Join(arms) = &self.nodes[id]
            {
                pending.extend(arms);
            }
        }
        let mut calls = Vec::new();
        for (k, step) in self.steps.iter().enumerate() {
            if let Step::Eval(v) = step
                && exits.contains(v)
                && matches!(self.nodes[*v], Node::Call(..))
            {
                calls.push(k);
            }
        }
        if self.exclusive_steps(&calls) {
            calls
        } else {
            Vec::new()
        }
    }

    // Certify occurrences, not node IDs: repeated evaluations of the same
    // term must not collapse into a single allocation subscription.
    pub(crate) fn exclusive_steps(&self, calls: &[usize]) -> bool {
        if !self.alternatives.is_empty() {
            return false;
        }
        if calls.is_empty() {
            return true;
        }
        let flow = self.normal_flow();
        let mut blocks = HashSet::new();
        for &k in calls {
            for at in flow.points(k + 1) {
                if !blocks.insert(flow.at[at]) {
                    return false;
                }
            }
        }
        let mut next: Vec<_> = blocks
            .iter()
            .flat_map(|&b| flow.next[b].iter().copied())
            .collect();
        let mut seen = HashSet::new();
        while let Some(b) = next.pop() {
            if blocks.contains(&b) {
                return false;
            }
            if seen.insert(b) {
                next.extend(&flow.next[b]);
            }
        }
        true
    }

    // Observing a field may panic but does not make the receiver escape.
    // Trace back from consumers which actually need storage identity.
    // A projection becomes live transitively when its result is one of
    // those operands. Keep all evaluations on their original control edges.
    pub(super) fn storage_operands(
        &self,
        destinations: bool,
        frames: Option<&[FrameEffects]>,
        writer: impl Fn(Id) -> bool,
    ) -> HashSet<Id> {
        let mut todo = Vec::new();
        for node in &self.nodes {
            // A reader cannot install an operand. If its result itself
            // escapes, tracing that root will still reach every actual.
            if let Node::Call(f, args) = node
                && writer(*f)
            {
                todo.extend(args);
            }
        }
        for closure in &self.closures {
            todo.extend(&closure.captures);
        }
        for step in &self.steps {
            if let Step::Write(base, role, value, _) = step
                // Replacing an outer field consumes the receiver locally.
                // Escape flows from the installed value, or through another
                // use of the receiver, never from the destination alone.
                && ((!destinations && (matches!(self.nodes[*value], Node::Plain | Node::Diverge)
                    || matches!(role,Role::Field(_)) && matches!(self.nodes[*base],Node::Call(..))))
                    || matches!(self.nodes[*base],Node::Call(f,_) if frames.is_some_and(|fs|fs[f].fresh)))
            {
                todo.push(*value);
            } else if !matches!(step, Step::Eval(_)) {
                step.inputs(&mut todo);
            }
        }
        let mut used = HashSet::new();
        while let Some(id) = todo.pop() {
            if used.insert(id) {
                self.nodes[id].each(|v| todo.push(v));
            }
        }
        used
    }

    // Separate forwarded identities from locally installed ones. A
    // returned selection or container also needs its underlying storage.
    pub(super) fn exit_calls(&self, frames: &[FrameEffects]) -> HashSet<Id> {
        let mut exits = HashSet::new();
        let mut todo = self.exits.clone();
        let mut used = self.storage_operands(true, Some(frames), |f| !frames[f].reads_only);
        let mut indirect = Vec::new();
        while let Some(id) = todo.pop() {
            if exits.insert(id) {
                match &self.nodes[id] {
                    Node::Join(arms) => todo.extend(arms),
                    Node::Call(..) => (),
                    node => node.each(|v| indirect.push(v)),
                }
            }
        }
        while let Some(id) = indirect.pop() {
            if used.insert(id) {
                self.nodes[id].each(|v| indirect.push(v));
            }
        }
        exits.retain(|&id| matches!(self.nodes[id], Node::Call(..)) && !used.contains(&id));
        exits
    }

    pub(crate) fn live_storage(
        &self,
        destinations: bool,
        writer: impl Fn(Id) -> bool,
    ) -> HashSet<Id> {
        let mut used = self.storage_operands(destinations, None, writer);
        let mut todo = self.exits.clone();
        while let Some(id) = todo.pop() {
            if used.insert(id) {
                self.nodes[id].each(|v| todo.push(v));
            }
        }
        used
    }

    pub(crate) fn result_uses(&self, steps: &[Step]) -> Vec<bool> {
        let mut used = vec![false; self.nodes.len()];
        for node in &self.nodes {
            node.each(|id| used[id] = true);
        }
        let mut inputs = Vec::new();
        for step in steps {
            if !matches!(step, Step::Eval(_)) {
                step.inputs(&mut inputs);
            }
        }
        for id in inputs {
            used[id] = true;
        }
        used
    }

    // Each arm starts in the same post-call state. Intern sequences by
    // incoming state and operation, and choices by their two end states.
    // This preserves repeated calls and nested choices without enumerating
    // paths. A live result or store keeps its own lexical identity.
    pub(super) fn append_continuations(
        &mut self,
        steps: Vec<Step>,
        fold: &FoldState,
        shared: &mut impl FnMut(Id, Id),
        used: &[bool],
    ) {
        #[derive(PartialEq, Eq, Hash)]
        enum Key {
            Call(Id, Id, CallInputs),
            Choice(Id, Id),
            Panic(Id),
            Exit(Id, Boundary),
            Site(usize),
        }
        let mut states = HashMap::new();
        let mut state = 0;
        let mut stack = Vec::new();
        let mut output = Vec::new();
        let mut depth = 0;
        for (i, step) in steps.into_iter().enumerate() {
            // A loop has a unique state transition. Keep its internal
            // choices, exits and back edges together during emission.
            match step {
                Step::Control(Boundary::While | Boundary::Repeat) => depth += 1,
                Step::Control(Boundary::Done) => depth -= 1,
                _ => {}
            }
            if depth > 0 {
                output.push(Some(step));
                continue;
            }
            let key = match step {
                Step::Control(Boundary::Fork) => {
                    stack.push((output.len(), state, None));
                    output.push(Some(step));
                    continue;
                }
                Step::Control(Boundary::Arm) => {
                    let (_, entry, left) = stack.last_mut().expect("fork");
                    *left = Some((output.len(), state));
                    state = *entry;
                    output.push(Some(step));
                    continue;
                }
                Step::Control(Boundary::Join) => {
                    let (start, entry, left) = stack.pop().expect("fork");
                    let (end, first, second) = match left {
                        Some((end, l)) => (end, l, state),
                        None => (output.len(), state, entry),
                    };
                    if first == second {
                        output.truncate(end);
                        output[start] = None;
                        continue;
                    }
                    Key::Choice(first, second)
                }
                Step::Control(Boundary::Panic) => Key::Panic(state),
                ref s if let Some(target) = s.transfer() => Key::Exit(state, target),
                Step::Eval(id)
                    if !used[id]
                        && let Node::Call(target, args) = &self.nodes[id] =>
                {
                    Key::Call(state, *target, fold.arguments(id, args, &fold.values))
                }
                _ => Key::Site(i),
            };
            let next = states.len() + 1;
            let call = if let Step::Eval(id) = step {
                Some(id)
            } else {
                None
            };
            let (number, prior) = *states.entry(key).or_insert((next, call));
            if let (Some(id), Some(first)) = (call, prior)
                && first != id
            {
                shared(id, first);
            }
            state = number;
            output.push(Some(step));
        }
        self.steps.extend(output.into_iter().flatten());
    }

    // A straight-line reader without an exported value can contribute
    // only its entry-state unwind. A nested transfer or a cleanup must
    // retain its own ordered program, even if this frame has no stores.
    pub(crate) fn leaf_observation(&self) -> Option<bool> {
        if !self.alternatives.is_empty() || !self.closures.is_empty() || !self.exits.is_empty() {
            return None;
        }
        let mut panic = false;
        for step in &self.steps {
            match step {
                Step::Control(Boundary::Panic) => panic = true,
                Step::Eval(id) if !matches!(self.nodes[*id], Node::Call(..)) => (),
                _ => return None,
            }
        }
        Some(panic)
    }

    // Project only the replay environment. Argument expressions have their
    // own ordered steps, including calls, writes, and exceptional edges.
    // Each callee has already been projected, so this single walk computes
    // transitive demand without expanding a single child frame.
    pub(super) fn replay_inputs(
        &self,
        indices: &Subscripts,
        live: &mut Vec<Id>,
    ) -> Option<Vec<bool>> {
        live.clear();
        live.resize(self.nodes.len(), usize::MAX);
        // Keep actuals that supply an executed observation even when
        // the reader itself has no result storage. Its caller must still
        // distinguish a consumed result from a discarded invocation.
        self.mark_live(live, self.leaf_observation().is_some());
        let mut used = Vec::new();
        let mut parameter = |slot: usize| {
            if used.len() <= slot {
                used.resize(slot + 1, false);
            }
            used[slot] = true;
        };
        let mut pending = Vec::new();
        for step in &self.steps {
            if let Step::Write(_, _, value, Some(at)) = step {
                if let Some(operands) = indices.writes.get(at) {
                    pending.extend(operands.iter().flatten().copied());
                }
                if indices.loads.contains_key(value) {
                    pending.push(Subscript::Value(*value));
                }
            }
        }
        for (id, node) in self.nodes.iter().enumerate() {
            if live[id] != usize::MAX {
                match node {
                    Node::Parameter(slot) => parameter(*slot),
                    Node::Select(_, Role::Element) => {
                        pending.extend(indices.indices.get(&id).copied())
                    }
                    _ => {}
                }
            }
        }
        // A live selector also depends on the scalar that chose its
        // destination. Trace the numbered operand DAG once without turning
        // these dependencies into storage aliases or executable loads.
        let mut seen = HashSet::new();
        while let Some(key) = pending.pop() {
            if !seen.insert(key) {
                continue;
            }
            match key {
                Subscript::Operation(op) => pending.extend(indices.operations[op].1),
                Subscript::Value(id) | Subscript::Observation(id) => {
                    if let Node::Parameter(slot) = self.nodes[id] {
                        parameter(slot);
                    } else {
                        self.nodes[id].each(|v| pending.push(Subscript::Value(v)));
                    }
                    if let Some((_, items)) = indices.initializers.get(&id) {
                        pending.extend(items);
                    }
                    pending.extend(indices.indices.get(&id).copied());
                    match indices.loads.get(&id) {
                        Some(ScalarLoad::Read { operands, .. }) => pending.push(*operands),
                        Some(ScalarLoad::Projection(base, _)) => {
                            pending.push(Subscript::Value(*base))
                        }
                        None => {}
                    }
                }
                Subscript::Evaluation(..) | Subscript::Binding(..) => return None,
                _ => {}
            }
        }
        Some(used)
    }

    pub(super) fn mark_live(&self, ids: &mut [Id], keep_loads: bool) {
        let mut pending = self.exits.clone();
        for step in &self.steps {
            if !keep_loads
                && let Step::Eval(id) = step
                && !matches!(self.nodes[*id], Node::Call(..))
            {
                continue;
            }
            step.inputs(&mut pending);
            if let Step::Invoke(_, _, result, _) = step {
                pending.push(*result);
            }
        }
        let captures: HashMap<_, _> = self
            .closures
            .iter()
            .map(|c| (c.value, &c.captures))
            .collect();
        while let Some(id) = pending.pop() {
            if ids[id] == usize::MAX {
                ids[id] = 0;
                self.nodes[id].each(|child| pending.push(child));
                if let Some(values) = captures.get(&id) {
                    pending.extend(*values);
                }
            }
        }
    }

    // Replay instantiates every node in a frame. Once equivalent arms
    // share a continuation, discard dead operands as well as dead steps.
    // Reuse the numbering buffer and preserve the order of surviving sites.
    pub(super) fn compact(&mut self, mut ids: Vec<Id>) {
        ids.resize(self.nodes.len(), usize::MAX);
        ids.fill(usize::MAX);
        self.mark_live(&mut ids, true);
        let mut count = 0;
        for id in &mut ids {
            if *id != usize::MAX {
                *id = count;
                count += 1;
            }
        }
        if count == ids.len() {
            return;
        }
        let map = |i: Id| ids[i];
        let old = std::mem::take(&mut self.nodes);
        self.nodes.reserve_exact(count);
        for (mut node, new) in old.into_iter().zip(&ids) {
            if *new != usize::MAX {
                node.remap(map);
                self.nodes.push(node);
            }
        }
        for step in &mut self.steps {
            step.remap(map);
        }
        for exit in &mut self.exits {
            *exit = map(*exit);
        }
        self.closures.retain(|c| ids[c.value] != usize::MAX);
        for closure in &mut self.closures {
            closure.value = map(closure.value);
            for capture in &mut closure.captures {
                *capture = map(*capture);
            }
        }
    }

    // A nonescaping, unwritten local slot has its initializer's identity.
    // Classify all uses before rewriting: a projection must not conceal a
    // second use that exposes the wrapper to a callee or captured closure.
    pub(super) fn private_sites(
        &self,
        allow_writes: bool,
        initializer: impl Fn(Id) -> bool,
    ) -> Vec<bool> {
        let mut sites = vec![false; self.nodes.len()];
        let mut roles = HashSet::new();
        for (id, node) in self.nodes.iter().enumerate() {
            if let Node::Site(false, fields) = node {
                sites[id] = true;
                roles.extend(fields.iter().map(|(role, _)| (id, role.clone())));
            }
        }
        for node in &self.nodes {
            if let Node::Select(base, role) = node {
                if !roles.contains(&(*base, role.clone())) {
                    sites[*base] = false;
                }
            } else {
                node.each(|id| sites[id] = false);
            }
        }
        for &exit in &self.exits {
            sites[exit] = false;
        }
        for closure in &self.closures {
            sites[closure.value] = false;
            for &capture in &closure.captures {
                sites[capture] = false;
            }
        }
        for step in &self.steps {
            match step {
                Step::Eval(_) | Step::Control(_) | Step::Exit(_) => {}
                Step::CallEdge(id) => {
                    if !initializer(*id) || !matches!(self.nodes[*id], Node::Site(false, _)) {
                        sites[*id] = false;
                    }
                }
                Step::Writable(id) => sites[*id] = false,
                Step::Write(base, role, value, _) => {
                    if !allow_writes || !roles.contains(&(*base, role.clone())) {
                        sites[*base] = false;
                    }
                    sites[*value] = false;
                }
                Step::Invoke(target, args, result, _) => {
                    sites[*target] = false;
                    sites[*result] = false;
                    for &arg in args {
                        sites[arg] = false;
                    }
                }
            }
        }
        sites
    }

    pub(super) fn extracted_bindings_safe(&self) -> bool {
        let private = self.private_sites(true, |_| false);
        self.nodes
            .iter()
            .all(|node| !matches!(node, Node::Unknown | Node::Acquired | Node::External))
            && self.steps.iter().all(|step| {
                !matches!(step, Step::Writable(_))
                    && !matches!(step, Step::Write(base, role, _, _)
                        if matches!(role, Role::Any | Role::All)
                            || (*role == Role::cell() && !private[*base]))
            })
    }

    pub(super) fn private_slots(&self, allow_writes: bool) -> Vec<Option<(Role, Id)>> {
        self.private_sites(allow_writes, |_| false)
            .into_iter()
            .zip(&self.nodes)
            .map(|(private, node)| match node {
                Node::Site(false, fields) if private => match fields.as_slice() {
                    [(role, value)]
                        if allow_writes || matches!(role, Role::Field(_) | Role::Payload(..)) =>
                    {
                        Some((role.clone(), *value))
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    pub(super) fn stable_slot_aliases(&self) -> Vec<Id> {
        let slots = self.private_slots(false);
        let mut aliases: Vec<_> = (0..self.nodes.len()).collect();
        for (id, node) in self.nodes.iter().enumerate() {
            let value = match node {
                Node::Select(base, _) => slots[*base].as_ref().map(|(_, value)| *value),
                Node::Join(values) if values.len() == 1 => Some(values[0]),
                _ => None,
            };
            if let Some(value) = value.filter(|&value| value < id) {
                aliases[id] = aliases[value];
            }
        }
        aliases
    }

    pub(super) fn forward_stable_slots(&mut self, keys: &mut Subscripts) -> bool {
        let slots = self.private_slots(false);
        let mut changed = false;
        let mut aliases: Vec<_> = (0..self.nodes.len()).collect();
        for (id, node) in self.nodes.iter_mut().enumerate() {
            if let Node::Select(base, _) = node
                && let Some((_, value)) = slots[*base]
                && value < id
            {
                changed = true;
                aliases[id] = aliases[value];
                *node = Node::Join(vec![aliases[id]]);
            }
        }
        if changed {
            keys.remap_operands(&aliases);
        }
        // Use the initializer at every consumer, including writes, rather
        // than leaving a projection alias that hides the private site.
        for node in &mut self.nodes {
            node.remap(|id| aliases[id]);
        }
        // The forwarded read is now a pure identity. Its initializer was
        // already evaluated; retain all separate panic/control events.
        self.steps
            .retain(|step| !matches!(step, Step::Eval(id) if aliases[*id] != *id));
        for step in &mut self.steps {
            // Evaluating the projection must not reevaluate its initializer
            // (which may itself be a time-sensitive storage load).
            if !matches!(step, Step::Eval(_) | Step::CallEdge(_)) {
                step.remap(|id| aliases[id]);
            }
        }
        for exit in &mut self.exits {
            *exit = aliases[*exit];
        }
        for closure in &mut self.closures {
            closure.value = aliases[closure.value];
            for capture in &mut closure.captures {
                *capture = aliases[*capture];
            }
        }
        changed
    }

    // Keep an exact store-to-load edge for a private array while literal
    // subscripts are still available. A later binding may alias the field
    // that supplied the element. Retain evaluation, access and panic steps.
    pub(super) fn forward_elements(&mut self, keys: &Subscripts) {
        if keys.indices.is_empty() || !keys.writes.values().any(|v| v[0].is_some()) {
            return;
        }
        // A direct local name reuses its site ID. Any other route to the
        // array, including a join, argument or captured value, rules out
        // this proof. A selection itself only aliases the element.
        let mut private = vec![false; self.nodes.len()];
        for (&id, (kind, _)) in &keys.initializers {
            if matches!(kind, Initializer::Array | Initializer::Repeat)
                && matches!(self.nodes[id], Node::Site(false, _))
            {
                private[id] = true;
            }
        }
        for n in &self.nodes {
            if !matches!(n, Node::Select(..)) {
                n.each(|v| private[v] = false);
            }
        }
        for closure in &self.closures {
            for &id in &closure.captures {
                private[id] = false;
            }
        }
        for step in &self.steps {
            match step {
                Step::Write(_, _, v, _) => private[*v] = false,
                Step::Invoke(..) | Step::Writable(_) => return,
                _ => {}
            }
        }
        let mut stores = HashMap::new();
        let mut region = 0;
        for step in &self.steps {
            match *step {
                Step::Write(base, ref role, value, at) => {
                    // Only the first store starts from the initializer.
                    // Any earlier weak update (including one in a loop)
                    // must still contribute to subsequent selections.
                    if std::mem::take(&mut private[base])
                        && *role == Role::Element
                        && let Some([Some(Subscript::Literal(index)), _]) =
                            at.and_then(|span| keys.writes.get(&span))
                    {
                        stores.insert(base, (*index, region, value));
                    } else {
                        stores.remove(&base);
                    }
                }
                Step::Eval(out)
                    if let Node::Select(base, Role::Element) = self.nodes[out]
                        && let Some(&(index, at, value)) = stores.get(&base)
                        && at == region
                        && value > PLAIN
                        && value < out
                        && keys.indices.get(&out) == Some(&Subscript::Literal(index)) =>
                {
                    self.nodes[out] = Node::Join(vec![value]);
                }
                Step::Control(Boundary::Panic) => (),
                Step::Control(_) | Step::Exit(_) => region += 1,
                _ => (),
            }
        }
    }

    pub(super) fn schedule_loads(&mut self) {
        // Synthetic payload selections (get, unwrap, iteration) are
        // dependencies of an evaluated node. Schedule each once at
        // the expression that consumes it, after preceding stores.
        let mut scheduled = HashSet::new();
        let mut steps = Vec::new();
        let mut pending = Vec::new();
        for step in self.steps.drain(..) {
            step.inputs(&mut pending);
            while let Some(id) = pending.pop() {
                if !scheduled.insert(id) {
                    continue;
                }
                if matches!(self.nodes[id], Node::Select(..)) && step != Step::Eval(id) {
                    steps.push(Step::Eval(id));
                }
                self.nodes[id].each(|v| pending.push(v));
            }
            steps.push(step);
        }
        for (id, node) in self.nodes.iter().enumerate() {
            if matches!(node, Node::Select(..)) && !scheduled.contains(&id) {
                steps.push(Step::Eval(id));
            }
        }
        self.steps = steps;
    }

    pub(super) fn resolve_edges(&mut self, entry: &[bool], complete: &[bool]) {
        self.schedule_loads();
        let invoked: HashSet<_> = self
            .steps
            .iter()
            .filter_map(|step| {
                if let Step::Invoke(_, _, output, _) = step {
                    Some(*output)
                } else {
                    None
                }
            })
            .collect();
        // Retain the edge for unknown or forwarded potentially failing
        // operations. A fully replayed body supplies its own panic points.
        self.steps.retain_mut(|s| {
            if let Step::CallEdge(id) = s {
                // Ordered callback dispatch supplies the selected body's
                // exceptional exits; an unresolved target supplies Panic too.
                // A second unconditional edge would make even a known reader
                // unwind before it executes.
                if invoked.contains(id) {
                    return false;
                }
                if let Node::Call(callee, _) = self.nodes[*id]
                    && complete[callee]
                    && !entry[callee]
                {
                    return false;
                }
                *s = Step::Control(Boundary::Panic);
            }
            true
        });
    }
    pub(super) fn forward(&self, inputs: &[Option<Vec<bool>>]) -> Option<Id> {
        // Move an unchanged entry unwind to the forwarding call. It
        // stays distinct from an unwind after a write or a cleanup.
        let [prefix @ .., Step::Eval(id)] = self.steps.as_slice() else {
            return None;
        };
        // Several alternatives can leave a chain of entry failure
        // checks. They all precede the same unconditional transfer and
        // unwind from the same state. No handler or effect may intervene.
        if !prefix.iter().all(|s| {
            matches!(
                s,
                Step::Control(Boundary::Panic | Boundary::Fork | Boundary::Join | Boundary::Arm)
            )
        }) {
            return None;
        }
        let Node::Call(callee, args) = &self.nodes[*id] else {
            return None;
        };
        if self.exits.iter().all(|v| v == id)
            && args.iter().enumerate().all(|(i, &v)| {
                !demanded(inputs, *callee, i) || matches!(self.nodes[v],Node::Parameter(p) if p==i)
            })
        {
            return Some(*callee);
        }
        None
    }
}

impl Program {
    pub(super) fn invoker(&self) -> Option<Invoker> {
        if !self.borrowed_parameters.is_empty() {
            return None;
        }
        let [prefix @ .., Step::Invoke(f, args, out, modes)] = self.steps.as_slice() else {
            return None;
        };
        if !modes.is_empty()
            || !self.alternatives.is_empty()
            || !self.closures.is_empty()
            || !prefix.iter().all(|s| {
                matches!(s, Step::Control(Boundary::Panic))
                    || matches!(s,Step::Eval(v) if matches!(self.nodes[*v], Node::Plain))
            })
        {
            return None;
        }
        for &v in &self.exits {
            if v != *out
                && !matches!(&self.nodes[v], Node::Join(arms) if arms.is_empty() || arms.as_slice()==[*out])
            {
                return None;
            }
        }
        let parameter = |v: &Id| match self.nodes[*v] {
            Node::Parameter(p) => Some(p),
            _ => None,
        };
        Some(Invoker {
            target: parameter(f)?,
            inputs: args.iter().map(parameter).collect::<Option<_>>()?,
            panic: prefix.contains(&Step::Control(Boundary::Panic)),
        })
    }

    // Keep a branching or repeated invoker as an executable row. Close its
    // formal callbacks over extra parameter ports, never over caller node
    // IDs. Equal environments share the same program even when the actual
    // objects differ. No invocation or exceptional edge is folded away.
    pub(super) fn close_callbacks(programs: &mut Vec<Self>, invokers: &[Option<Invoker>]) {
        let mut targets = HashMap::new();
        for (i, body) in programs.iter().enumerate() {
            if !body.closures.is_empty()
                || !body.alternatives.is_empty()
                || body
                    .steps
                    .iter()
                    .any(|s| matches!(s, Step::Invoke(_,_,_,modes) if !modes.is_empty()))
            {
                continue;
            }
            let mut params = Vec::new();
            let mut seen = HashSet::new();
            for step in &body.steps {
                if let Step::Invoke(f, ..) = step
                    && let Node::Parameter(p) = body.nodes[*f]
                    && seen.insert(*f)
                {
                    params.push((*f, p));
                }
            }
            if !params.is_empty() {
                targets.insert(i, params);
            }
        }
        if targets.is_empty() {
            return;
        }
        let mut cache = HashMap::new();
        let mut extra = Vec::new();
        for i in 0..programs.len() {
            if programs[i].closures.is_empty() {
                continue;
            }
            let mut caller = std::mem::take(&mut programs[i]);
            let bindings: HashMap<_, _> = caller.closures.iter().map(|c| (c.value, c)).collect();
            for node in &mut caller.nodes {
                let Node::Call(f, args) = node else { continue };
                let Some(params) = targets.get(f) else {
                    continue;
                };
                let mut pending = Vec::new();
                for &(v, p) in params {
                    if let Some(c) = args.get(p).and_then(|arg| bindings.get(arg)) {
                        pending.push((v, *c));
                    }
                }
                if pending.is_empty() {
                    continue;
                }
                let template = &programs[*f];
                let mut captures = HashMap::new();
                let mut env = Vec::new();
                let arity = args.len();
                while let Some((value, c)) = pending.pop() {
                    let mut ports = Vec::new();
                    for &actual in &c.captures {
                        let port = *captures.entry(actual).or_insert_with(|| {
                            let port = template.nodes.len() + args.len() - arity;
                            args.push(actual);
                            if let Some(inner) = bindings.get(&actual) {
                                pending.push((port, *inner));
                            }
                            port
                        });
                        ports.push(port);
                    }
                    env.push(Closure {
                        value,
                        body: c.body,
                        captures: ports,
                    });
                }
                *f = *cache
                    .entry((*f, arity, env))
                    .or_insert_with_key(|(_, _, env)| {
                        let mut row = template.clone();
                        row.nodes.extend((arity..args.len()).map(Node::Parameter));
                        row.closures.clone_from(env);
                        row.bind_invocations(invokers);
                        // These are aliases of actual closures. Their environments
                        // already exist in the caller, including dynamic targets.
                        row.closures.clear();
                        extra.push(row);
                        programs.len() + extra.len() - 1
                    });
            }
            programs[i] = caller;
        }
        programs.extend(extra);
    }

    // Close a known lexical target with the same trailing capture ports
    // as dynamic dispatch. Leave unresolved invocations in the stream.
    pub(super) fn bind_invocations(&mut self, invokers: &[Option<Invoker>]) {
        if self.closures.is_empty() {
            return;
        }
        let bindings: HashMap<_, _> = self.closures.iter().map(|c| (c.value, c)).collect();
        for step in std::mem::take(&mut self.steps) {
            let (out, mut target, mut inputs, mut panic) = match &step {
                Step::Invoke(f, args, out, modes)
                    if modes.is_empty() && bindings.contains_key(f) =>
                {
                    let c = bindings[f];
                    (
                        *out,
                        c.body,
                        args.iter().chain(&c.captures).copied().collect::<Vec<_>>(),
                        false,
                    )
                }
                Step::Eval(v)
                    if let Node::Call(f, args) = &self.nodes[*v]
                        && let Some(invoker) = &invokers[*f]
                        && args
                            .get(invoker.target)
                            .is_some_and(|id| bindings.contains_key(id)) =>
                {
                    (*v, *f, args.clone(), false)
                }
                _ => {
                    self.steps.push(step);
                    continue;
                }
            };
            // Captured closures can themselves be transparent invokers.
            // Only statically bound lexical identities can be bypassed.
            let mut visited = HashSet::new();
            while let Some(invoker) = &invokers[target]
                && let Some(c) = inputs.get(invoker.target).and_then(|v| bindings.get(v))
                && visited.insert((target, c.value))
            {
                let Some(mut args) = invoker
                    .inputs
                    .iter()
                    .map(|&p| inputs.get(p).copied())
                    .collect::<Option<Vec<_>>>()
                else {
                    break;
                };
                args.extend(&c.captures);
                target = c.body;
                inputs = args;
                panic |= invoker.panic;
            }
            if panic {
                self.steps.push(Step::Control(Boundary::Panic));
            }
            self.nodes[out] = Node::Call(target, inputs);
            self.steps.extend([
                Step::Control(Boundary::Enter),
                Step::Eval(out),
                Step::Control(Boundary::Leave),
            ]);
        }
    }
}

impl Step {
    pub(super) fn transfer(&self) -> Option<Boundary> {
        match self {
            Step::Exit(_) => Some(Boundary::Return),
            Step::Control(b @ (Boundary::Break | Boundary::Continue)) => Some(*b),
            _ => None,
        }
    }

    pub(super) fn inputs(&self, pending: &mut Vec<Id>) {
        match self {
            Step::Eval(id) | Step::Writable(id) => pending.push(*id),
            Step::Invoke(f, args, _, _) => {
                pending.push(*f);
                pending.extend(args);
            }
            Step::Write(base, _, value, _) => pending.extend([*base, *value]),
            _ => {}
        }
    }
    pub(super) fn remap(&mut self, mut value: impl FnMut(Id) -> Id) {
        match self {
            Step::Eval(v) | Step::CallEdge(v) | Step::Writable(v) => *v = value(*v),
            Step::Write(base, _, v, _) => {
                *base = value(*base);
                *v = value(*v);
            }
            Step::Invoke(f, args, out, _) => {
                *f = value(*f);
                for id in args {
                    *id = value(*id);
                }
                *out = value(*out);
            }
            Step::Control(_) | Step::Exit(_) => {}
        }
    }
}

impl Program {
    /// The capture a closure body only forwards to: one invocation of that
    /// capture with all lambda parameters in order, whose result is the
    /// closure's result, and no other effect. Such a body has at most the
    /// callee load or panic point, its call edge and the invocation, so larger bodies are
    /// rejected before any node is scanned. The unchanged argument vector and
    /// value modes delegate the same formal contract to the captured target;
    /// a mutable argument mode retains the wrapper instead.
    pub(crate) fn forwarded_capture(&self, captures: usize) -> Option<usize> {
        if captures == 0 || self.steps.len() > 3 {
            return None;
        }
        let parameters = self
            .nodes
            .iter()
            .filter_map(|n| match n {
                Node::Parameter(p) => Some(*p + 1),
                _ => None,
            })
            .max()?;
        let arity = parameters.checked_sub(captures)?;
        let mut invoke = None;
        for step in &self.steps {
            match step {
                Step::Invoke(target, args, out, modes) if modes.is_empty() && invoke.is_none() => {
                    invoke = Some((*target, args, *out));
                }
                // The invocation's own panic point, as at the forwarding call.
                Step::Control(Boundary::Panic) => {}
                Step::Eval(id) | Step::CallEdge(id) if matches!(self.nodes[*id], Node::Plain) => {}
                _ => return None,
            }
        }
        let (target, args, out) = invoke?;
        let Node::Parameter(p) = self.nodes[target] else {
            return None;
        };
        let k = p.checked_sub(arity).filter(|&k| k < captures)?;
        let in_order = args.len() == arity
            && args
                .iter()
                .enumerate()
                .all(|(i, &a)| matches!(self.nodes[a], Node::Parameter(p) if p == i));
        let returns = matches!(self.exits.as_slice(), [e] if *e == out
            || matches!(&self.nodes[*e], Node::Join(v) if v.as_slice() == [out]));
        (in_order && returns).then_some(k)
    }
}

impl Program {
    pub(super) fn obligation_free(
        &self,
        panic_only: &HashSet<Id>,
        child: impl Fn(Id) -> bool,
    ) -> bool {
        let mut targets = HashSet::new();
        for closure in &self.closures {
            #[cfg(test)]
            LAMBDA_DEMAND_WORK.set(LAMBDA_DEMAND_WORK.get() + 1);
            if !child(closure.body) {
                return false;
            }
            targets.insert(closure.value);
        }
        let mut outputs = HashSet::new();
        for step in &self.steps {
            #[cfg(test)]
            LAMBDA_DEMAND_WORK.set(LAMBDA_DEMAND_WORK.get() + 1);
            if let Step::Invoke(target, _, output, _) = step {
                if !targets.contains(target) {
                    return false;
                }
                outputs.insert(*output);
            }
        }
        self.alternatives.is_empty()
            && self.nodes.iter().all(|node| {
                #[cfg(test)]
                LAMBDA_DEMAND_WORK.set(LAMBDA_DEMAND_WORK.get() + 1);
                matches!(
                    node,
                    Node::Plain
                        | Node::Diverge
                        | Node::Parameter(_)
                        | Node::Site(..)
                        | Node::Select(..)
                        | Node::Join(_)
                )
            })
            && self.steps.iter().all(|step| {
                #[cfg(test)]
                LAMBDA_DEMAND_WORK.set(LAMBDA_DEMAND_WORK.get() + 1);
                match step {
                    Step::Eval(_) | Step::Exit(_) | Step::Invoke(..) => true,
                    Step::CallEdge(id) => panic_only.contains(id) || outputs.contains(id),
                    Step::Control(
                        Boundary::Enter
                        | Boundary::Leave
                        | Boundary::Fork
                        | Boundary::Arm
                        | Boundary::Join
                        | Boundary::Panic,
                    ) => true,
                    _ => false,
                }
            })
    }
}

impl Program {
    // Calls and exact invocation outputs are covered by the shared proof
    // dependency graph; mutation and unknown source operations seed failure.
    // Named bodies may retain unused arena sentinels. Only values in the
    // executable operand closure can make this proof incomplete.
    pub(super) fn known_obligation_inputs(&self) -> bool {
        let mut pending = self.exits.clone();
        for step in &self.steps {
            step.inputs(&mut pending);
            match step {
                Step::CallEdge(id) | Step::Invoke(_, _, id, _) => pending.push(*id),
                _ => {}
            }
        }
        for closure in &self.closures {
            pending.push(closure.value);
            pending.extend(&closure.captures);
        }
        let mut visited = vec![false; self.nodes.len()];
        while let Some(id) = pending.pop() {
            let Some(seen) = visited.get_mut(id) else {
                return false;
            };
            if std::mem::replace(seen, true) {
                continue;
            }
            let node = &self.nodes[id];
            if matches!(node, Node::Unknown | Node::Acquired | Node::External) {
                return false;
            }
            node.each(|child| pending.push(child));
        }
        true
    }

    pub(super) fn obligation_seed(&self, panic_only: &HashSet<Id>, lexical: bool) -> bool {
        let invokes: HashSet<_> = self
            .steps
            .iter()
            .filter_map(|step| {
                if let Step::Invoke(_, _, output, _) = step {
                    Some(*output)
                } else {
                    None
                }
            })
            .collect();
        self.known_obligation_inputs()
            && self.steps.iter().all(|step| match step {
                Step::Eval(_) | Step::Exit(_) => true,
                Step::Invoke(..) => lexical,
                Step::CallEdge(id) => {
                    panic_only.contains(id)
                        || invokes.contains(id)
                        || matches!(self.nodes.get(*id), Some(Node::Call(..)))
                }
                Step::Control(
                    Boundary::Enter
                    | Boundary::Leave
                    | Boundary::Fork
                    | Boundary::Arm
                    | Boundary::Join
                    | Boundary::Panic,
                ) => true,
                _ => false,
            })
    }
}
