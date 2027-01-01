use super::*;

impl Payloads {
    // Check lexical targets once before splitting off closure bodies.
    // The enclosing declaration, complete actual vector and entry memory
    // determine the capture expressions too. Named calls are checked on
    // their original edges as each callee publishes its frame effects.
    pub(super) fn lexical_reader(&self) -> bool {
        self.scalar_result
            && !self.lambda_steps.is_empty()
            && self
                .steps
                .iter()
                .chain(self.lambda_steps.values().flat_map(|(_, steps)| steps))
                .all(|step| match step {
                    Step::Invoke(target, ..) => self.arities.contains_key(target),
                    Step::Write(..)
                    | Step::Writable(_)
                    | Step::Control(Boundary::RegisterRecovery) => false,
                    Step::Eval(_) | Step::CallEdge(_) | Step::Control(_) | Step::Exit(_) => true,
                })
    }
}

impl CallProof {
    pub(super) fn dependency_users(
        edges: &[Vec<Id>],
        good: &mut [bool],
        extracted: std::ops::Range<usize>,
    ) -> Vec<Vec<Id>> {
        let components = super::super::super::super::effects::strongly_connected_components(edges);
        for id in extracted {
            if edges[id]
                .iter()
                .any(|&dep| components[id] == components[dep])
            {
                good[id] = false;
            }
        }
        // CallableFlow marks ungrounded value cycles unknown separately.
        let mut users = vec![Vec::new(); edges.len()];
        for (id, deps) in edges.iter().enumerate() {
            for &dep in deps {
                users[dep].push(id);
            }
        }
        users
    }
    pub(super) fn independent_entries(
        mut values: Vec<bool>,
        users: &[Vec<Id>],
        proofs: &[ClosureProof],
        sources: &[Payloads],
        originals: usize,
    ) -> Vec<bool> {
        for (id, proof) in proofs.iter().enumerate() {
            values[originals + id] &= proof.source_safe
                && sources
                    .get(proof.owner)
                    .is_some_and(|source| source.replacements.is_empty());
        }
        let failed = (0..values.len()).filter(|&id| !values[id]).collect();
        Self::invalidate(&mut values, users, failed);
        values
    }
    pub(super) fn invalidate(values: &mut [bool], users: &[Vec<Id>], mut queue: VecDeque<Id>) {
        while let Some(id) = queue.pop_front() {
            values[id] = false;
            for &user in &users[id] {
                if std::mem::replace(&mut values[user], false) {
                    queue.push_back(user);
                }
            }
        }
    }
    pub(super) fn propagate(&mut self, queue: VecDeque<Id>) {
        Self::invalidate(&mut self.obligation_free, &self.users, queue.clone());
        Self::invalidate(&mut self.independent, &self.users, queue.clone());
        Self::invalidate(&mut self.good, &self.users, queue);
    }
}

impl CallableFlow {
    pub(super) fn insert(&mut self, port: Id, target: Id) {
        if self.facts[port].insert(target) {
            #[cfg(test)]
            CALLABLE_FLOW_FACTS.set(CALLABLE_FLOW_FACTS.get() + 1);
            self.queue.push_back((port, target));
        }
    }

    pub(super) fn edge(&mut self, from: Id, to: Id) {
        if self.users[from].insert(to) {
            #[cfg(test)]
            CALLABLE_FLOW_EDGES.set(CALLABLE_FLOW_EDGES.get() + 1);
            let targets: Vec<_> = self.facts[from].iter().copied().collect();
            for target in targets {
                self.insert(to, target);
            }
        }
    }

    pub(super) fn drain(&mut self) {
        while let Some((port, target)) = self.queue.pop_front() {
            let users: Vec<_> = self.users[port].iter().copied().collect();
            for user in users {
                self.insert(user, target);
            }
            let projections = self.projections[port].clone();
            for (role, result) in projections {
                if let Some(children) = self
                    .carriers
                    .get(&target)
                    .and_then(|slots| slots.get(&role))
                    .cloned()
                {
                    for child in children {
                        self.edge(child, result);
                    }
                } else {
                    self.insert(result, self.returns.len());
                }
            }
            let results = self.invokes[port].clone();
            for result in results {
                if let Some(&returned) = self.returns.get(target) {
                    self.edge(returned, result);
                } else {
                    self.insert(result, self.returns.len());
                }
            }
        }
    }

    pub(super) fn build(
        bodies: &[&Program],
        offsets: &[Id],
        size: usize,
        named: &HashMap<Span, Id>,
        actuals: &HashMap<(Id, usize), Vec<Id>>,
        immutable_carriers: &HashSet<Id>,
    ) -> Vec<HashSet<Id>> {
        let unknown = bodies.len();
        let mut flow = Self {
            facts: vec![HashSet::new(); size + bodies.len()],
            users: vec![HashSet::new(); size + bodies.len()],
            invokes: vec![Vec::new(); size + bodies.len()],
            returns: (size..size + bodies.len()).collect(),
            carriers: HashMap::new(),
            projections: vec![Vec::new(); size + bodies.len()],
            queue: VecDeque::new(),
        };
        let mut formal_ports = HashMap::new();
        for (i, body) in bodies.iter().enumerate() {
            let offset = offsets[i];
            let returned = flow.returns[i];
            for &exit in &body.exits {
                flow.edge(offset + exit, returned);
            }
            for &alternative in &body.alternatives {
                if let Some(&source) = flow.returns.get(alternative) {
                    flow.edge(source, returned);
                } else {
                    flow.insert(returned, unknown);
                }
            }
            if body.exits.is_empty() && body.alternatives.is_empty() {
                flow.insert(returned, unknown);
            }
            let mut results = HashSet::new();
            for step in &body.steps {
                if let Step::Invoke(target, _, result, _) = step {
                    flow.invokes[offset + target].push(offset + result);
                    results.insert(*result);
                }
            }
            let closures: HashMap<_, _> = body.closures.iter().map(|c| (c.value, c.body)).collect();
            let slots = body.private_slots(true);
            let mut stores = vec![Vec::new(); body.nodes.len()];
            for step in &body.steps {
                if let Step::Write(base, _, value, _) = step {
                    stores[*base].push(*value);
                }
            }
            for (id, node) in body.nodes.iter().enumerate() {
                let out = offset + id;
                match node {
                    Node::Named(span) => {
                        flow.insert(out, named.get(span).copied().unwrap_or(unknown))
                    }
                    Node::Join(parts) if !parts.is_empty() => {
                        for &part in parts {
                            flow.edge(offset + part, out);
                        }
                    }
                    Node::Select(base, role) => {
                        if let Some((slot, value)) = &slots[*base]
                            && slot == role
                        {
                            flow.edge(offset + value, out);
                            for &value in &stores[*base] {
                                flow.edge(offset + value, out);
                            }
                        } else {
                            flow.projections[offset + base].push((role.clone(), out));
                        }
                    }
                    Node::Site(false, fields)
                        if immutable_carriers.contains(&out)
                            && fields
                                .iter()
                                .all(|(role, _)| matches!(role, Role::Payload(..))) =>
                    {
                        let token = unknown + 1 + out;
                        let mut slots = HashMap::<Role, Vec<Id>>::new();
                        for (role, child) in fields {
                            slots.entry(role.clone()).or_default().push(offset + child);
                        }
                        flow.carriers.insert(token, slots);
                        flow.insert(out, token);
                    }
                    Node::Parameter(p) => {
                        #[cfg(test)]
                        if WITHOUT_FORMAL_PORTS.get() {
                            if let Some(values) = actuals.get(&(i, *p)) {
                                for &value in values {
                                    flow.edge(value, out);
                                }
                            } else {
                                flow.insert(out, unknown);
                            }
                            continue;
                        }
                        // Every occurrence of this formal receives the same
                        // actual union. Share its fan-in, rather than building
                        // the Cartesian product of callers and occurrences.
                        let port = *formal_ports.entry((i, *p)).or_insert_with(|| {
                            let port = flow.facts.len();
                            flow.facts.push(HashSet::new());
                            flow.users.push(HashSet::new());
                            flow.invokes.push(Vec::new());
                            flow.projections.push(Vec::new());
                            if let Some(values) = actuals.get(&(i, *p)) {
                                for &value in values {
                                    flow.edge(value, port);
                                }
                            } else {
                                flow.insert(port, unknown);
                            }
                            port
                        });
                        flow.edge(port, out);
                    }
                    Node::Call(callee, _) => {
                        if let Some(&source) = flow.returns.get(*callee) {
                            flow.edge(source, out);
                        } else {
                            flow.insert(out, unknown);
                        }
                    }
                    Node::Plain if results.contains(&id) => (),
                    _ => flow.insert(
                        out,
                        closures
                            .get(&id)
                            .copied()
                            .filter(|&id| id < unknown)
                            .unwrap_or(unknown),
                    ),
                }
            }
        }
        flow.drain();
        // An ungrounded return cycle or missing producer is not evidence of
        // an empty callable set. Preserve that uncertainty through joins.
        for port in bodies.len()..flow.facts.len() {
            if flow.facts[port].is_empty() {
                flow.insert(port, unknown);
            }
        }
        flow.drain();
        #[cfg(test)]
        CALLABLE_FLOW_STATE.set(
            flow.facts.len()
                + flow.facts.iter().map(HashSet::len).sum::<usize>()
                + flow.users.iter().map(HashSet::len).sum::<usize>()
                + flow.projections.iter().map(Vec::len).sum::<usize>()
                + flow
                    .carriers
                    .values()
                    .map(|slots| {
                        slots
                            .values()
                            .map(|children| 1 + children.len())
                            .sum::<usize>()
                    })
                    .sum::<usize>(),
        );
        flow.facts.truncate(size);
        for facts in &mut flow.facts {
            if facts.iter().any(|&fact| fact > unknown) {
                facts.retain(|&fact| fact <= unknown);
                facts.insert(unknown);
            }
        }
        flow.facts
    }
}

pub(super) fn bind_closures(
    g: &mut Payloads,
    effects: &[Effect],
    start: usize,
    extra: &mut Vec<Program>,
    owner: usize,
    proofs: &mut Vec<ClosureProof>,
) -> Vec<Closure> {
    let mut bindings: Vec<(Id, Closure)> = vec![];
    let capability_arguments: HashSet<_> = g.capability_arguments.iter().copied().collect();
    for (value, (root, steps)) in std::mem::take(&mut g.lambda_steps) {
        let arity = g.arities[&value];
        if let Some(result) = g.subscripts.lambda_results.remove(&value) {
            let mut loads = Vec::new();
            let known = steps.iter().all(|step| match step {
                Step::Control(Boundary::Panic) => true,
                Step::Eval(id) => {
                    let (base, role) = match (&g.nodes[*id], g.subscripts.loads.get(id)) {
                        (Node::Select(base, role), _)
                        | (Node::Plain, Some(ScalarLoad::Projection(base, role))) => (*base, role),
                        _ => return false,
                    };
                    if *role == Role::Element && !g.subscripts.indices.contains_key(id) {
                        return false;
                    }
                    loads.push((*id, base, role.clone()));
                    true
                }
                _ => false,
            });
            if known
                && !matches!(
                    result,
                    Subscript::Evaluation(..)
                        | Subscript::Observation(..)
                        | Subscript::Value(PLAIN | UNKNOWN)
                )
                && matches!(&g.nodes[root],Node::Join(v) if matches!(v.as_slice(),[id] if matches!(g.nodes[*id],Node::Plain)))
            {
                g.subscripts.readers.insert(value, Reader { loads, result });
            }
        }
        let mut body = Program::default();
        let mut local = HashMap::new();
        let mut nested = Vec::new();
        while bindings.last().is_some_and(|(at, _)| *at > root) {
            nested.push(bindings.pop().expect("nested closure"));
        }
        let mut sources = Vec::new();
        let mut regions = nested.iter().rev().peekable();
        let mut id = root;
        while id < value {
            if let Some((_, child)) = regions.next_if(|(at, _)| *at == id) {
                id = child.value;
            }
            sources.push(id);
            local.insert(id, body.nodes.len());
            body.nodes.push(if (root + 1..=root + arity).contains(&id) {
                Node::Parameter(id - root - 1)
            } else if matches!(g.nodes[id], Node::Parameter(_)) {
                g.nodes[id].clone()
            } else {
                std::mem::replace(&mut g.nodes[id], Node::Plain)
            });
            id += 1;
        }
        // Resolution can append operations after the lexical region,
        // e.g. a comparator's element load or a synthetic payload
        // projection. These terms are evaluated in this invocation.
        // Only values defined *before* the region are lexical captures.
        let mut pending = Vec::new();
        for step in &steps {
            step.inputs(&mut pending);
            if let Step::Invoke(_, _, out, _) = step {
                pending.push(*out);
            }
        }
        for node in &body.nodes {
            node.each(|v| pending.push(v));
        }
        while let Some(id) = pending.pop() {
            if id <= value || local.contains_key(&id) || matches!(g.nodes[id], Node::Parameter(_)) {
                continue;
            }
            local.insert(id, body.nodes.len());
            sources.push(id);
            let node = std::mem::replace(&mut g.nodes[id], Node::Plain);
            node.each(|v| pending.push(v));
            body.nodes.push(node);
        }
        let mut captures = Vec::new();
        let mut parameters = Vec::new();
        for (index, node) in body.nodes.iter_mut().enumerate().skip(arity + 1) {
            if matches!(node, Node::Parameter(_)) {
                parameters.push((index, sources[index]));
            }
        }
        let mut map = |id| {
            let next = local.len();
            *local.entry(id).or_insert_with(|| {
                captures.push(id);
                next
            })
        };
        for node in &mut body.nodes {
            node.remap(&mut map);
        }
        body.steps = steps;
        if body.steps.iter().any(|s| matches!(s,Step::Invoke(..)))
            || body.nodes.iter().any(|n| matches!(n,Node::Call(callee,_) if effects.get(*callee).is_some_and(|e|e.invokes))) {
            body.borrowed_parameters = g.lambda_borrows.remove(&value).unwrap_or_default();
            body.inferred_parameters = g.lambda_inferred.remove(&value).unwrap_or_default();
        }
        for step in &mut body.steps {
            step.remap(&mut map);
        }
        for (_, mut child) in nested {
            child.value = map(child.value);
            for id in &mut child.captures {
                *id = map(*id);
            }
            body.closures.push(child);
        }
        for (index, source) in parameters {
            body.nodes[index] = Node::Parameter(arity + captures.len());
            captures.push(source);
        }
        body.exits.push(0);
        body.nodes
            .extend((0..captures.len()).map(|i| Node::Parameter(arity + i)));
        let references = sources
            .iter()
            .enumerate()
            .filter_map(|(local, source)| g.reference_calls.remove(source).then_some(local))
            .collect();
        let panic_only: HashSet<_> = sources
            .iter()
            .enumerate()
            .filter_map(|(local, source)| g.panic_only.remove(source).then_some(local))
            .collect();
        let source_safe = !g.capability_opaque
            && !g.unsupported
            && !g.opaque
            && sources
                .iter()
                .chain(&captures)
                .all(|id| !capability_arguments.contains(id));
        let obligation_free = source_safe
            && body.obligation_free(&panic_only, |child| {
                child
                    .checked_sub(start)
                    .and_then(|id| proofs.get(id))
                    .is_some_and(|proof| proof.obligation_free)
            });
        let immutable_carriers = sources
            .iter()
            .enumerate()
            .filter_map(|(local, source)| g.immutable_carriers.remove(source).then_some(local))
            .collect();
        proofs.push(ClosureProof {
            immutable_carriers,
            source_safe,
            children: body.closures.iter().map(|child| child.body).collect(),
            obligation_free,
            owner,
            spans: g.lambda_spans.remove(&value).unwrap_or_default(),
            arity,
            references,
            panic_only,
        });
        let index = start + extra.len();
        extra.push(body);
        g.nodes[value] = Node::Plain;
        bindings.push((
            root,
            Closure {
                value,
                body: index,
                captures,
            },
        ));
    }
    bindings.into_iter().map(|(_, binding)| binding).collect()
}

impl CallbackSlot {
    pub(super) fn index(&self) -> usize {
        match *self {
            Self::Direct(i) | Self::Elements(i, _) => i,
        }
    }

    pub(super) fn actuals<'a>(&self, g: &Payloads, body: &'a Program, at: Id) -> Option<&'a [Id]> {
        let Node::Call(_, args) = &body.nodes[at] else {
            return None;
        };
        let arg = args.get(self.index())?;
        let Self::Elements(slot, length) = *self else {
            return Some(std::slice::from_ref(arg));
        };
        // Only a literal evaluated at this call is guaranteed to contain
        // exactly its initial elements. A saved array may have been
        // updated through another alias.
        if !g
            .literal_arguments
            .contains(&(*g.call_sites.get(&at)?, slot))
        {
            return None;
        }
        let Node::Site(_, fields) = &body.nodes[*arg] else {
            return None;
        };
        let [(Role::Element, contents)] = fields.as_slice() else {
            return None;
        };
        let Node::Join(elements) = &body.nodes[*contents] else {
            return None;
        };
        (elements.len() as u64 == length).then_some(elements)
    }
}

impl Proofs {
    #[cfg(test)]
    pub(super) fn closure_non_rebinding(extra: &[Program], start: usize) -> Vec<bool> {
        (0..extra.len())
            .map(|target| {
                let mut proof = Self::new(start, HashMap::new());
                proof.bodies[0].reference_calls.insert(1);
                let mut programs = vec![Program::default(); start];
                programs[0] = Program {
                    nodes: vec![Node::Plain, Node::Plain],
                    steps: vec![Step::Invoke(0, vec![], 1, Vec::new())],
                    closures: vec![Closure {
                        value: 0,
                        body: start + target,
                        captures: vec![],
                    }],
                    ..Default::default()
                };
                let metadata: Vec<_> = extra
                    .iter()
                    .map(|_| ClosureProof {
                        obligation_free: false,
                        source_safe: false,
                        immutable_carriers: HashSet::new(),
                        children: vec![],
                        owner: 0,
                        spans: Vec::new(),
                        arity: 0,
                        references: HashSet::new(),
                        panic_only: HashSet::new(),
                    })
                    .collect();
                let mut complete = vec![true; start];
                proof.non_rebinding_calls(
                    &programs,
                    extra,
                    &metadata,
                    &HashMap::new(),
                    &mut complete,
                );
                complete[0]
            })
            .collect()
    }

    fn named_callback_actuals(
        &self,
        bodies: &[&Program],
        offsets: &[Id],
        references: &HashMap<Id, Vec<(Id, Id)>>,
    ) -> HashMap<(Id, usize), Vec<Id>> {
        // Extraction moves calls and their operands into lexical programs.
        // Inventory the current locations once; pre-extraction references only
        // certify that every source call was present before this move.
        let mut relocated = HashMap::<Id, Vec<(Id, Id)>>::new();
        for (owner, body) in bodies.iter().enumerate() {
            for (at, node) in body.nodes.iter().enumerate() {
                if let Node::Call(callee, _) = node
                    && self.closed.contains_key(callee)
                {
                    relocated.entry(*callee).or_default().push((owner, at));
                }
            }
        }
        let mut actuals = HashMap::<(Id, usize), Vec<Id>>::new();
        for (&callee, original_sites) in references {
            let (span, count, slots) = &self.closed[&callee];
            let Some(sites) = relocated.get(&callee) else {
                continue;
            };
            if original_sites.len() != *count
                || sites.len() != *count
                || self.escaped.contains(span)
            {
                continue;
            }
            for slot in slots {
                let CallbackSlot::Direct(slot) = *slot else {
                    continue;
                };
                let mut values = Vec::new();
                let valid = sites.iter().all(|&(caller, at)| {
                    let Node::Call(_, args) = &bodies[caller].nodes[at] else {
                        return false;
                    };
                    let Some(&arg) = args.get(slot) else {
                        return false;
                    };
                    values.push(offsets[caller] + arg);
                    true
                });
                if valid && !values.is_empty() {
                    actuals.insert((callee, slot), values);
                }
            }
        }
        actuals
    }

    // Prove only the absence of formal rebinding. Value dependencies are
    // conjunctive, so no per-value set of callable targets is materialized.
    pub(super) fn non_rebinding_calls(
        &self,
        programs: &[Program],
        extra: &[Program],
        closure_proofs: &[ClosureProof],
        references: &HashMap<Id, Vec<(Id, Id)>>,
        complete: &mut [bool],
    ) -> CallProof {
        let originals = programs.len();
        let bodies: Vec<_> = programs.iter().chain(extra).collect();
        let n = bodies.len();
        let mut offsets = Vec::with_capacity(n);
        let mut size = n;
        for body in &bodies {
            offsets.push(size);
            size += body.nodes.len();
        }
        let mut edges = vec![Vec::new(); size];
        let mut good = vec![true; size];
        good[..originals].copy_from_slice(complete);
        let mut actuals = self.named_callback_actuals(&bodies, &offsets, references);
        Self::capture_actuals(
            &bodies,
            &offsets,
            originals,
            closure_proofs,
            &mut good,
            &mut actuals,
        );
        inputs::lexical_actuals(&bodies, &offsets, originals, closure_proofs, &mut actuals);
        let mut immutable_carriers = HashSet::new();
        for (owner, source) in self.bodies.iter().enumerate() {
            immutable_carriers.extend(
                source
                    .immutable_carriers
                    .iter()
                    .map(|id| offsets[owner] + id),
            );
        }
        for (id, proof) in closure_proofs.iter().enumerate() {
            immutable_carriers.extend(
                proof
                    .immutable_carriers
                    .iter()
                    .map(|local| offsets[originals + id] + local),
            );
        }
        let callable_targets = CallableFlow::build(
            &bodies,
            &offsets,
            size,
            &self.named,
            &actuals,
            &immutable_carriers,
        );
        for (i, body) in bodies.iter().enumerate() {
            let offset = offsets[i];
            if i >= originals {
                for closure in &body.closures {
                    if closure.body < n {
                        edges[i].push(closure.body);
                    } else {
                        good[i] = false;
                    }
                }
            }
            if i >= originals {
                good[i] &= body.extracted_bindings_safe();
            }
            for (id, node) in body.nodes.iter().enumerate() {
                let out = offset + id;
                for &target in &callable_targets[out] {
                    if target < n {
                        edges[out].push(target);
                    } else {
                        good[out] = false;
                    }
                }
                if let Node::Call(callee, _) = node {
                    edges[i].push(*callee);
                }
            }
            edges[i].extend(&body.alternatives);
            {
                let reference_calls = if i < originals {
                    self.bodies.get(i).map(|g| &g.reference_calls)
                } else {
                    closure_proofs.get(i - originals).map(|p| &p.references)
                };
                let invokes: HashMap<_, _> = body
                    .steps
                    .iter()
                    .filter_map(|step| {
                        if let Step::Invoke(target, _, out, _) = step {
                            Some((*out, *target))
                        } else {
                            None
                        }
                    })
                    .collect();
                if i >= originals {
                    for &target in invokes.values() {
                        edges[i].push(offset + target);
                    }
                    for step in &body.steps {
                        if let Step::CallEdge(id) = step
                            && !matches!(body.nodes.get(*id), Some(Node::Call(..)))
                            && !invokes.contains_key(id)
                            && !closure_proofs[i - originals].panic_only.contains(id)
                        {
                            good[i] = false;
                        }
                    }
                }
                for &id in reference_calls.into_iter().flatten() {
                    if matches!(body.nodes.get(id), Some(Node::Call(..))) {
                        continue;
                    }
                    if let Some(&target) = invokes.get(&id) {
                        edges[i].push(offset + target);
                    } else {
                        good[i] = false;
                    }
                }
            }
        }
        // Extracted bodies have no separate declaration-completeness pass.
        // A recursive extracted dependency cannot certify itself.
        let users = CallProof::dependency_users(&edges, &mut good, originals..n);
        // An independent callable needs its own complete executable body,
        // not completeness of unrelated operations in its creator. Preserve
        // the creator gate for the existing rebinding/context certificates.
        let independent = CallProof::independent_entries(
            good.clone(),
            &users,
            closure_proofs,
            &self.bodies,
            originals,
        );
        for (id, proof) in closure_proofs.iter().enumerate() {
            good[originals + id] &= complete[proof.owner];
        }
        let queue: VecDeque<_> = (0..size).filter(|&id| !good[id]).collect();
        let mut obligation_free = good.clone();
        for (i, body) in bodies.iter().enumerate() {
            let (source_safe, panic_only) = if i < originals {
                let Some(source) = self.bodies.get(i) else {
                    obligation_free[i] = false;
                    continue;
                };
                (
                    !source.capability_opaque
                        && source.capability_arguments.is_empty()
                        && source.writes.is_empty(),
                    &source.panic_only,
                )
            } else {
                let proof = &closure_proofs[i - originals];
                (proof.source_safe, &proof.panic_only)
            };
            obligation_free[i] &= source_safe && body.obligation_seed(panic_only, i >= originals);
        }
        let callable_obligations = self.callable_demand(
            &bodies,
            &offsets,
            closure_proofs,
            &callable_targets,
            &good,
            &users,
        );
        let mut proof = CallProof {
            callable_obligations,
            independent,
            good,
            obligation_free,
            users,
        };
        let failed = (0..size).filter(|&id| !proof.obligation_free[id]).collect();
        CallProof::invalidate(&mut proof.obligation_free, &proof.users, failed);
        CallProof::invalidate(&mut proof.obligation_free, &proof.users, queue.clone());
        CallProof::invalidate(&mut proof.good, &proof.users, queue);
        complete.copy_from_slice(&proof.good[..originals]);
        proof
    }

    fn capture_actuals(
        bodies: &[&Program],
        offsets: &[Id],
        originals: usize,
        closure_proofs: &[ClosureProof],
        good: &mut [bool],
        actuals: &mut HashMap<(Id, usize), Vec<Id>>,
    ) {
        for (parent, body) in bodies.iter().enumerate() {
            for closure in &body.closures {
                let Some(proof) = closure
                    .body
                    .checked_sub(originals)
                    .and_then(|id| closure_proofs.get(id))
                else {
                    good[parent] = false;
                    continue;
                };
                for (port, capture) in closure.captures.iter().enumerate() {
                    actuals
                        .entry((closure.body, proof.arity + port))
                        .or_default()
                        .push(offsets[parent] + capture);
                }
            }
        }
    }

    fn callable_demand(
        &self,
        bodies: &[&Program],
        offsets: &[Id],
        closure_proofs: &[ClosureProof],
        callable_targets: &[HashSet<Id>],
        good: &[bool],
        users: &[Vec<Id>],
    ) -> Vec<bool> {
        let n = bodies.len();
        let originals = n - closure_proofs.len();
        let size = good.len();
        // Reuse resolved callable descriptors before normalization removes their
        // environments. A read-only invocation cannot add a capability demand;
        // unknown targets and mutating targets must still be checked.
        let mut demand_users = users.to_vec();
        let mut changes = vec![false; size];
        for port in n..size {
            changes[port] = callable_targets[port].iter().any(|&target| target >= n);
        }
        for (owner, body) in bodies.iter().enumerate() {
            let source_safe = if owner < originals {
                self.bodies.get(owner).is_some_and(|source| {
                    !source.capability_opaque
                        && !source.unsupported
                        && !source.opaque
                        && source.capability_arguments.is_empty()
                })
            } else {
                closure_proofs[owner - originals].source_safe
            };
            changes[owner] = !source_safe
                || !good[owner]
                || body
                    .steps
                    .iter()
                    .any(|step| matches!(step, Step::Write(..) | Step::Writable(_)));
            for step in &body.steps {
                if let Step::Invoke(target, ..) = step {
                    demand_users[offsets[owner] + target].push(owner);
                }
            }
            for closure in &body.closures {
                if let Some(users) = demand_users.get_mut(closure.body) {
                    users.push(owner);
                } else {
                    changes[owner] = true;
                }
            }
        }
        fn spread(flags: &mut [bool], users: &[Vec<Id>]) {
            let mut pending: Vec<_> = flags
                .iter()
                .enumerate()
                .filter_map(|(id, &set)| set.then_some(id))
                .collect();
            while let Some(id) = pending.pop() {
                for &owner in &users[id] {
                    if !std::mem::replace(&mut flags[owner], true) {
                        pending.push(owner);
                    }
                }
            }
        }
        spread(&mut changes, &demand_users);
        // A capture can carry a permission introduced in its creator, even
        // when the closure is returned and invoked through a mutable formal.
        // Keep this reverse edge out of the mutation fixed point: it carries
        // capability boundaries, not effects of unrelated creator operations.
        for (owner, body) in bodies.iter().enumerate() {
            for closure in &body.closures {
                if closure.body < n {
                    demand_users[owner].push(closure.body);
                }
            }
        }
        // Several lexical invokes can use one descriptor port. Classify its
        // target union once, rather than scanning it for every invocation.
        let unproved_invocations: Vec<_> = callable_targets
            .iter()
            .map(|targets| targets.is_empty() || targets.iter().any(|&id| id >= n || !good[id]))
            .collect();
        let mut callable_obligations = vec![false; size];
        for (owner, body) in bodies.iter().enumerate() {
            callable_obligations[owner] = !good[owner]
                || !body.borrowed_parameters.is_empty() && changes[owner]
                || body.steps.iter().any(|step| match step {
                    Step::Invoke(target, ..) => {
                        #[cfg(test)]
                        if CONSERVATIVE_CALLABLE_DEMAND.get() {
                            return changes[offsets[owner] + target];
                        }
                        // Mutation alone adds no read-only origin. The
                        // borrowed defaults of resolved bodies supply their
                        // boundary seeds, including inferred permissions.
                        unproved_invocations[offsets[owner] + target]
                    }
                    _ => false,
                });
        }
        spread(&mut callable_obligations, &demand_users);
        callable_obligations.truncate(originals);
        callable_obligations
    }

    pub(super) fn closed_inputs(
        &self,
        programs: &[Program],
        extra: &[Program],
        start: usize,
        references: HashMap<Id, Vec<(Id, Id)>>,
    ) -> Vec<ClosedInput> {
        inputs::collect(self, programs, extra, start, references)
    }

    pub(super) fn summary(
        &mut self,
        i: Id,
        body: &Program,
        frames: &[FrameEffects],
    ) -> Option<Summary> {
        if let Some(s) = self.scalar_inputs.remove(&i) {
            return Some(s);
        }
        let g = self.bodies.get(i)?;
        let exits = if self.plain.contains(&i) {
            &g.exits
        } else {
            &body.exits
        };
        Summary::build(&body.nodes, &body.steps, None, &g.subscripts, frames, exits)
    }

    pub(super) fn publish_cycles(
        &self,
        programs: &mut [Program],
        users: &[Vec<Id>],
        missing: &mut [usize],
        complete: &mut [bool],
        needs_order: &mut [bool],
        entry: &[bool],
    ) {
        let n = programs.len();
        // Cyclic dependencies cannot provide a ground scalar certificate.
        // Propagate only positive effects and incompleteness to a fixed
        // point. Keep the lexical call edges for ordered row subscription.
        if missing.iter().any(|&m| m > 0) {
            let components =
                super::super::super::super::effects::strongly_connected_components(users);
            let mut queue = VecDeque::new();
            for i in 0..n {
                if missing[i] != 0 {
                    if users[i].iter().any(|&j| components[i] == components[j]) {
                        needs_order[i] |= programs[i].exits.iter().any(|&exit| !matches!(programs[i].nodes[exit],Node::Call(f,_) if components[f]==components[i]))
                            || programs[i]
                                .steps
                                .iter()
                                .any(|s| matches!(s, Step::Write(..)));
                        for node in &mut programs[i].nodes {
                            if let Node::Site(repeated, _) = node {
                                *repeated = true;
                            }
                        }
                    }
                    queue.push_back(i);
                }
            }
            while let Some(i) = queue.pop_front() {
                for &caller in &users[i] {
                    let next = (
                        complete[caller] && complete[i],
                        needs_order[caller] || needs_order[i],
                    );
                    if next != (complete[caller], needs_order[caller]) {
                        (complete[caller], needs_order[caller]) = next;
                        queue.push_back(caller);
                    }
                }
            }
            for i in 0..n {
                if missing[i] != 0 && complete[i] {
                    programs[i].resolve_edges(entry, complete);
                    for step in &mut programs[i].steps {
                        if let Step::Write(_, _, _, at) = step
                            && at.is_some_and(|span| {
                                self.bodies
                                    .get(i)
                                    .is_some_and(|g| g.subscripts.local.contains(&span))
                            })
                        {
                            *at = None;
                        }
                    }
                    missing[i] = 0;
                }
            }
        }
    }
    pub(super) fn named_result_proofs(
        &self,
        programs: &[Program],
        frames: &[FrameEffects],
        arena: &Arena,
    ) -> HashMap<Span, (Id, Arc<NormalProof>)> {
        let used: HashSet<_> = programs
            .iter()
            .flat_map(|p| &p.nodes)
            .filter_map(|n| {
                if let Node::Named(span) = n {
                    Some(*span)
                } else {
                    None
                }
            })
            .collect();
        used.into_iter()
            .filter_map(|span| {
                let &id = self.named.get(&span)?;
                programs
                    .get(id)?
                    .normal_results(frames, arena)
                    .map(|proof| (span, (id, Arc::new(proof))))
            })
            .collect()
    }
    pub(super) fn prepare_order(&mut self, effects: &[Effect]) -> PreparedOrder {
        let mut write_labels = HashMap::new();
        for body in &self.bodies {
            for (at, write) in &body.writes {
                let label = if body.synchronized_writes.contains(at) {
                    WriteWitness::Synchronized
                } else {
                    WriteWitness::Ordinary(Some(write.label.clone()))
                };
                write_labels
                    .entry(*at)
                    .and_modify(|old: &mut WriteWitness| old.merge(&label))
                    .or_insert(label);
            }
        }
        let write_labels = Arc::new(write_labels);
        let n = effects.len();
        let mut programs = Vec::with_capacity(n);
        let mut extra = Vec::new();
        let mut closure_proofs = Vec::new();
        let mut closure_occurrences = vec![HashMap::<Span, usize>::new(); n];
        let mut complete = vec![true; n];
        let mut references = HashMap::<Id, Vec<(Id, Id)>>::new();
        let mut lexical_readers = vec![false; n];
        let mut needs_order = vec![false; n];
        let mut users = vec![Vec::new(); n];
        let mut missing = vec![0; n];
        for (i, g) in self.bodies.iter_mut().enumerate() {
            for &span in g.lambda_spans.values().flatten() {
                *closure_occurrences[i].entry(span).or_default() += 1;
            }
            for (id, node) in g.ordered.drain() {
                g.nodes[id] = node;
            }
            complete[i] = !g.unsupported && !g.opaque && g.replacements.is_empty();
            for (id, callee, args) in g.observers_at.drain(..) {
                g.nodes[id] = Node::Call(callee, args);
            }
            // Mutable arguments alone do not make an ordered call opaque.
            // Every such edge must resolve to a complete callee; the reverse
            // graph below also rejects transitive formal replacements.
            // Coarse result summaries retain their separate opaque flag.

            for (id, node) in g.nodes.iter().enumerate() {
                g.unstable |= matches!(node, Node::Acquired | Node::External);
                if let Node::Call(callee, _) = node {
                    if self.closed.contains_key(callee) {
                        references.entry(*callee).or_default().push((i, id));
                    }
                    users[*callee].push(i);
                    missing[i] += 1;
                }
            }
            // Collection installations, like field assignments, need
            // the actual receiver to distinguish local and external stores.
            // Reference calls deliberately have no coarse return summary.
            // Demand the same ordered proof even when they only return aliases;
            // capture this before closure extraction moves reference-call IDs.
            needs_order[i] = !g.reference_calls.is_empty() || !g.lambda_steps.is_empty()
                || g.steps.iter().any(|s| {
                    matches!(
                        s,
                        Step::Write(_,Role::Field(_),..) | Step::Invoke(..)
                    ) || matches!(s,Step::Write(_, Role::Key | Role::Value | Role::Element, v, _) if !matches!(g.nodes[*v],Node::Plain | Node::Diverge))
                });
            if g.exits.len() <= 1 && matches!(g.steps.last(), Some(Step::Exit(_))) {
                g.steps.pop();
            }
            if g.steps.iter().any(|s| {
                matches!(
                    s,
                    Step::Exit(_) | Step::Control(Boundary::Register | Boundary::RegisterRecovery)
                )
            }) {
                g.steps.insert(0, Step::Control(Boundary::Enter));
                g.steps.push(Step::Control(Boundary::Leave));
            }
            for (slot, n) in g.initial.drain() {
                if let Node::Join(values) = &mut g.nodes[slot] {
                    values.truncate(n);
                }
            }
            lexical_readers[i] = !effects[i].unknown && g.lexical_reader();
            let closures = bind_closures(g, effects, n, &mut extra, i, &mut closure_proofs);
            programs.push(Program {
                borrowed_parameters: if effects[i].invokes {
                    g.borrowed_parameters.clone()
                } else {
                    Default::default()
                },
                inferred_parameters: Default::default(),
                binding_stable: false,
                closures,
                nodes: std::mem::take(&mut g.nodes),
                steps: std::mem::take(&mut g.steps),
                exits: if self.plain.contains(&i) {
                    Vec::new()
                } else {
                    std::mem::take(&mut g.exits)
                },
                alternatives: vec![],
            });
        }
        for (i, children) in std::mem::take(&mut self.families)
            .into_iter()
            .enumerate()
            .skip(programs.len())
        {
            missing[i] = children.len();
            complete[i] = !children.is_empty();
            for &c in &children {
                users[c].push(i);
            }
            programs.push(Program {
                alternatives: children,
                ..Default::default()
            });
        }
        #[cfg(test)]
        {
            ORDER_INPUT_NODES.set(
                ORDER_INPUT_NODES.get() + programs.iter().map(|p| p.nodes.len()).sum::<usize>(),
            );
            ORDER_INPUT_STEPS.set(
                ORDER_INPUT_STEPS.get() + programs.iter().map(|p| p.steps.len()).sum::<usize>(),
            );
            ORDER_INPUT_EDGES
                .set(ORDER_INPUT_EDGES.get() + users.iter().map(Vec::len).sum::<usize>());
        }
        PreparedOrder {
            write_labels,
            programs,
            extra,
            closure_proofs,
            closure_occurrences,
            complete,
            references,
            lexical_readers,
            needs_order,
            users,
            missing,
        }
    }

    pub(in crate::semantic::array_method_effects) fn publish_order(
        &mut self,
        effects: &mut [Effect],
        arena: &Arena,
        shared: &mut HashMap<(Id, Span), Span>,
    ) {
        // Closed callers are published even when nothing invokes them, so an
        // unrelated body cannot change what a private function receives.
        if self.closed.is_empty()
            && !self.bodies.iter().any(|g| {
                !g.reference_calls.is_empty()
                    || !g.lambda_steps.is_empty()
                    || g.steps
                        .iter()
                        .any(|s| matches!(s, Step::Write(..) | Step::Invoke(..)))
            })
        {
            return;
        }
        let prepared = self.prepare_order(effects);
        self.publish_prepared_order(effects, arena, shared, prepared);
    }

    // Building source programs and publishing their proofs have independent
    // scratch state. Do not reserve both native frames during preparation.
    fn publish_prepared_order(
        &mut self,
        effects: &mut [Effect],
        arena: &Arena,
        shared: &mut HashMap<(Id, Span), Span>,
        prepared: PreparedOrder,
    ) {
        let n = effects.len();
        let PreparedOrder {
            write_labels,
            mut programs,
            mut extra,
            closure_proofs,
            closure_occurrences,
            mut complete,
            references,
            mut lexical_readers,
            mut needs_order,
            users,
            mut missing,
        } = prepared;
        let mut forwarded_slots = HashSet::new();
        let mut call_proof = self.non_rebinding_calls(
            &programs,
            &extra,
            &closure_proofs,
            &references,
            &mut complete,
        );
        let inputs = self.closed_inputs(&programs, &extra, n, references);
        // Preserve observation identities before normalization renumbers values
        // and folds call edges. All observations share this immutable arena.
        let input_bodies = environment_arena(&inputs, &programs, &extra);
        let mut ready: Vec<_> = (0..n).filter(|&i| missing[i] == 0).collect();
        let mut canonical: Vec<_> = (0..n).collect();
        let mut entry = vec![false; n];
        let mut demand = vec![None; n];
        let edges = users.iter().map(Vec::len).sum();
        let mut frames = vec![FrameEffects::default(); n];
        let mut live = Vec::new();
        let named = self.named_result_proofs(&programs, &frames, arena);
        while let Some(i) = ready.pop() {
            programs[i].resolve_edges(&entry, &complete);
            if complete[i]
                && let Some(g) = self.bodies.get_mut(i)
            {
                if programs[i].forward_stable_slots(&mut g.subscripts) {
                    forwarded_slots.insert(i);
                }
                programs[i].forward_elements(&g.subscripts);
            }
            let summary = self.summary(i, &programs[i], &frames);
            let keys = self.bodies.get_mut(i).map(|g| &mut g.subscripts);
            programs[i].bind_targets(&canonical, &demand, &frames, keys.filter(|_| complete[i]));
            let indices = self.bodies.get(i).map(|g| &g.subscripts);
            let storage = indices.filter(|_| complete[i]).map(|keys| {
                demand[i] = programs[i].replay_inputs(keys, &mut live);
                live.as_slice()
            });
            let mut body = std::mem::take(&mut programs[i]);
            body.resolve_closure_results(&mut extra, n, &frames, arena, &named);
            let callees = Callees {
                frames: &frames,
                programs: &programs,
                arena,
            };
            if complete[i] && needs_order[i] && body.exits.iter().any(|&v| body.indirect(v)) {
                body.forward_results(&frames, arena);
            }
            fold_alternatives(&mut body, indices, storage, callees, |a, b| {
                let sites = &self.bodies[i].call_sites;
                if let (Some(&source), Some(&target)) = (sites.get(&a), sites.get(&b)) {
                    let root = *shared.entry((i, target)).or_insert(target);
                    shared.insert((i, source), root);
                }
            });
            if complete[i] {
                let mut frame = body.frame_effects(&frames, &effects[i], arena);
                if lexical_readers[i] && !self.bodies[i].unstable {
                    // An empty footprint permits scalar composition without
                    // classifying the invocation itself as removable.
                    frame.written = Some(WriteSites::default());
                }
                frame.set_summary(summary, edges, self.bodies.get(i), &body, callees);
                frames[i] = frame;
            }
            programs[i] = body;
            // Storage forwarding is independent of the scalar result.
            // The original target is retained for the value proof.
            if let [only] = programs[i].alternatives.as_slice() {
                // A resolved singleton family adds no application or
                // allocation boundary of its own.
                canonical[i] = canonical[*only];
                entry[i] = entry[*only];
            } else if programs[i].borrowed_parameters.is_empty()
                && let Some(callee) = programs[i].forward(&demand)
            {
                entry[i] = programs[i].steps.contains(&Step::Control(Boundary::Panic));
                canonical[i] = canonical[callee];
            }
            for &caller in &users[i] {
                // Use original call edges, before storage forwarding
                // erases arguments and redirects the executable callee.
                if let Some(g) = self.bodies.get_mut(caller) {
                    g.unstable |= !frames[i].stable;
                    lexical_readers[caller] &= frames[i].preserves_inputs();
                }
                complete[caller] &= complete[i];
                needs_order[caller] |= needs_order[i];
                missing[caller] -= 1;
                if missing[caller] == 0 {
                    ready.push(caller);
                }
            }
        }
        self.publish_cycles(
            &mut programs,
            &users,
            &mut missing,
            &mut complete,
            &mut needs_order,
            &entry,
        );
        call_proof.propagate(
            (0..n)
                .filter(|&i| !complete[i] || missing[i] != 0)
                .collect(),
        );
        for (i, (effect, &required)) in effects
            .iter_mut()
            .zip(&call_proof.callable_obligations)
            .enumerate()
        {
            effect.callable_obligations = Some(required || !complete[i] || missing[i] != 0);
        }
        publish_closure_verdicts(
            effects,
            &closure_proofs,
            closure_occurrences,
            &call_proof,
            &complete,
            &missing,
            n,
        );
        // The source proof includes replacement hazards that normalization
        // may no longer represent as executable steps. Canonical bodies meet
        // every source context; newly synthesized bodies default to unproved.
        let mut stable = vec![true; programs.len()];
        let mut represented = vec![false; programs.len()];
        for i in 0..n {
            let target = canonical[i];
            represented[target] = true;
            stable[target] &= call_proof.good[i] && complete[i] && missing[i] == 0;
        }
        for (i, program) in programs.iter_mut().enumerate() {
            program.binding_stable = represented[i] && stable[i];
        }
        for (i, program) in extra.iter_mut().enumerate() {
            let owner = closure_proofs[i].owner;
            program.binding_stable =
                call_proof.good[n + i] && complete[owner] && missing[owner] == 0;
        }
        let mut independent_exports = std::mem::take(&mut call_proof.independent);
        independent_exports.truncate(n + closure_proofs.len());
        drop(call_proof);
        for p in &mut extra {
            p.resolve_edges(&entry, &complete);
            for node in &mut p.nodes {
                if let Node::Call(callee, _) = node {
                    *callee = canonical[*callee];
                }
            }
            fold_alternatives(
                p,
                None,
                None,
                Callees {
                    frames: &frames,
                    programs: &programs,
                    arena,
                },
                |_, _| {},
            );
        }
        programs.extend(extra);
        Self::bind_callbacks(&mut programs);
        // Scalar observation indexes are no longer consumed. Remove dead
        // storage wrappers before replay, including plans with no foldable
        // branches; their initializer edges must not look like escapes.
        for i in forwarded_slots {
            programs[i].compact(Vec::new());
        }
        pure_returns::normalize(&mut programs);
        let bodies: Arc<BodyArena> = Arc::new(programs.into());
        Self::publish_callbacks(
            effects,
            inputs,
            (&complete, &missing, &independent_exports),
            &bodies,
            &input_bodies,
            &write_labels,
        );
        for i in 0..n {
            if missing[i] == 0 && complete[i] && needs_order[i] {
                effects[i].order = Some(Plan {
                    root: canonical[i],
                    entry_panic: entry[i],
                    bodies: bodies.clone(),
                    write_labels: write_labels.clone(),
                });
            }
        }
    }
    pub(super) fn bind_callbacks(programs: &mut Vec<Program>) {
        if programs.iter().any(|body| !body.closures.is_empty()) {
            let invokers: Vec<_> = programs.iter().map(Program::invoker).collect();
            for body in programs.iter_mut() {
                body.bind_invocations(&invokers);
            }
            Program::close_callbacks(programs, &invokers);
        }
    }
    pub(super) fn publish_callbacks(
        effects: &mut [Effect],
        inputs: Vec<ClosedInput>,
        validity: (&[bool], &[usize], &[bool]),
        bodies: &Arc<BodyArena>,
        input_bodies: &Arc<BodyArena>,
        write_labels: &Arc<HashMap<Span, WriteWitness>>,
    ) {
        let (complete, missing, independent) = validity;
        for (callee, slot, actuals) in inputs {
            if actuals.iter().any(|(caller, target)| match target {
                Ok(_) => false,
                Err((root, None)) => !independent.get(*root).copied().unwrap_or(false),
                Err((_, Some(_))) => !complete[*caller] || missing[*caller] != 0,
            }) {
                continue;
            }
            let targets = actuals
                .into_iter()
                .map(|(_, target)| match target {
                    Ok(span) => Some(CallableInput::Named(span)),
                    Err((root, value)) => {
                        let plan = Plan {
                            root,
                            entry_panic: false,
                            bodies: bodies.clone(),
                            write_labels: write_labels.clone(),
                        };
                        match value {
                            Some((value, call)) => Some(CallableInput::Environment {
                                plan: Plan {
                                    bodies: input_bodies.clone(),
                                    ..plan
                                },
                                value,
                                call,
                            }),
                            None => Some(CallableInput::Closure(plan)),
                        }
                    }
                })
                .collect::<Option<Vec<_>>>();
            if let Some(mut targets) = targets {
                // Several callers can supply the same named function. Its
                // declaration is its complete identity; creator environments
                // and captured closures still retain every distinct context.
                let mut named = HashSet::new();
                targets.retain(|target| match target {
                    CallableInput::Named(span) => named.insert(*span),
                    _ => true,
                });
                effects[callee].callbacks.insert(slot, targets);
            }
        }
    }
}

pub(super) fn publish_closure_verdicts(
    effects: &mut [Effect],
    closure_proofs: &[ClosureProof],
    closure_occurrences: Vec<HashMap<Span, usize>>,
    call_proof: &CallProof,
    complete: &[bool],
    missing: &[usize],
    n: usize,
) {
    let mut verdicts = HashMap::<(usize, Span), (bool, bool, usize)>::new();
    let mut demand_verdicts = vec![false; closure_proofs.len()];
    for (id, proof) in closure_proofs.iter().enumerate() {
        let verdict = call_proof.good[n + id] && complete[proof.owner] && missing[proof.owner] == 0;
        demand_verdicts[id] = verdict
            && (proof.obligation_free || call_proof.obligation_free[n + id])
            && proof.children.iter().all(|child| {
                child
                    .checked_sub(n)
                    .is_some_and(|child| child < id && demand_verdicts[child])
            });
        for &span in &proof.spans {
            let entry = verdicts
                .entry((proof.owner, span))
                .or_insert((true, true, 0));
            entry.0 &= verdict;
            entry.1 &= demand_verdicts[id];
            entry.2 += 1;
        }
    }
    for (owner, occurrences) in closure_occurrences.into_iter().enumerate() {
        for (span, count) in occurrences {
            let verdict = verdicts
                .get(&(owner, span))
                .is_some_and(|&(good, _, found)| good && found == count);
            effects[owner].non_rebinding_closures.push((span, verdict));
            let empty = verdicts
                .get(&(owner, span))
                .is_some_and(|&(_, empty, found)| empty && found == count);
            effects[owner].obligation_free_closures.push((span, empty));
        }
    }
    for effect in effects.iter_mut() {
        effect.non_rebinding_closures.sort_by_key(|&(span, _)| span);
        effect
            .obligation_free_closures
            .sort_by_key(|&(span, _)| span);
    }
}
