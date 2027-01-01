use super::*;

impl FoldBlocks {
    pub(super) fn index_operations(
        &mut self,
        body: &Program,
        indices: Option<&Subscripts>,
        storage: Option<&[Id]>,
    ) {
        let flow = &self.flow;
        let mut end = 0;
        for (i, step) in body.steps.iter().enumerate() {
            match step {
                _ if i < end => continue,
                Step::Control(Boundary::While | Boundary::Repeat) => {
                    end = self.loops[&i].end;
                    self.ops[flow.at[i]].push(i);
                }
                Step::Control(Boundary::Panic | Boundary::Break | Boundary::Continue) => {
                    self.ops[flow.at[i]].push(i)
                }
                Step::Exit(Some(_)) if body.exits.len() > 1 => self.ops[flow.at[i]].push(i),
                Step::Control(_) | Step::Exit(_) => continue,
                Step::Eval(id)
                    if indices.is_none() && storage.is_some_and(|live| live[*id] == usize::MAX) =>
                {
                    continue;
                }
                Step::Eval(id)
                    if !matches!(body.nodes[*id], Node::Call(..) | Node::Select(..))
                        && !indices.is_some_and(|m| m.loads.contains_key(id)) =>
                {
                    continue;
                }
                _ => self.ops[flow.at[i]].push(i),
            }
        }
    }

    pub(super) fn new(body: &Program, frames: &[FrameEffects]) -> Self {
        let steps = &body.steps;
        let mut loops = HashMap::new();
        let (mut depth, mut start) = (0, 0);
        let flow = storage::Flow::build(steps.iter().enumerate().map(|(i, step)| match step {
            Step::Control(Boundary::While | Boundary::Repeat) => {
                if depth == 0 {
                    start = i;
                }
                depth += 1;
                None
            }
            Step::Control(Boundary::Done) => {
                depth -= 1;
                if depth == 0 {
                    let reads_only = steps[start..=i].iter().all(|s| loop_read(s, body, frames));
                    loops.insert(
                        start,
                        LoopRange {
                            end: i + 1,
                            reads_only,
                        },
                    );
                }
                None
            }
            _ if depth > 0 => None,
            // Outside a registered cleanup, a possible unwind has the
            // same exceptional destination throughout the region.
            Step::Control(Boundary::Panic) => None,
            // In a detached choice the enclosing targets are outside
            // the graph. End the path here and key its destination below.
            Step::Exit(_) | Step::Control(Boundary::Break | Boundary::Continue) => {
                Some(Boundary::Return)
            }
            Step::Control(b) => Some(*b),
            _ => None,
        }));
        let ops = vec![Vec::new(); flow.next.len()];
        Self { flow, ops, loops }
    }
}

impl DestinationSlot {
    pub(super) fn merge(&mut self, mut other: Self, pending: &mut Vec<(Id, Id)>) {
        if let Some(id) = other.selected
            && let Some(previous) = self.selected.replace(id)
        {
            pending.push((id, previous));
        }
        if let Some(id) = self.selected {
            pending.extend(
                self.contents
                    .drain(..)
                    .chain(other.contents)
                    .map(|child| (id, child)),
            );
        } else {
            if self.contents.len() < other.contents.len() {
                std::mem::swap(self, &mut other);
            }
            self.contents.extend(other.contents);
        }
    }
}

impl<'a> Projection<'a> {
    pub(super) fn new(body: &'a Program, callees: Callees<'a>) -> Self {
        Self {
            callees,
            body,
            environments: vec![(&body.nodes, vec![])],
            imported: Vec::new(),
            ids: HashMap::new(),
            writers: HashMap::new(),
            stores: Vec::new(),
            selections: Vec::new(),
            opaque: Vec::new(),
        }
    }

    pub(super) fn len(&self) -> usize {
        self.body.nodes.len() + self.imported.len()
    }

    pub(super) fn node(&self, id: Id) -> (usize, &'a Node) {
        if let Some(node) = self.body.nodes.get(id) {
            return (0, node);
        }
        let (env, local) = self.imported[id - self.body.nodes.len()];
        (env, &self.environments[env].0[local])
    }

    pub(super) fn bind(&mut self, env: usize, local: Id) -> Id {
        if env == 0 {
            return local;
        }
        let (nodes, args) = &self.environments[env];
        match nodes[local] {
            Node::Parameter(slot) => args.get(slot).copied().unwrap_or(UNKNOWN),
            Node::Plain | Node::Diverge => PLAIN,
            Node::Unknown | Node::Acquired | Node::External | Node::Named(_) => UNKNOWN,
            _ => *self.ids.entry((env, local)).or_insert_with(|| {
                let id = self.body.nodes.len() + self.imported.len();
                self.imported.push((env, local));
                id
            }),
        }
    }

    pub(super) fn enter(&mut self, parent: usize, args: &[Id], nodes: &'a [Node]) -> usize {
        let actuals = args.iter().map(|&v| self.bind(parent, v)).collect();
        let env = self.environments.len();
        self.environments.push((nodes, actuals));
        env
    }

    // The projection is a set of possible stores for one invocation. Only
    // live results need a distinct environment: the same allocation can be
    // both returned and installed. Never coalesce the executable steps.
    pub(super) fn project_writer(&mut self, call: Id, live: bool) {
        let mut pending = vec![(call, live, None::<&WriteSites>, None)];
        // A live export and its stores share an environment across
        // exclusive exits with equal bindings. A serial call starts a
        // new region even when it has exactly the same operands.
        let mut exports = HashMap::new();
        let mut expanded = HashSet::new();
        while let Some((id, live, caller, region)) = pending.pop() {
            #[cfg(test)]
            WRITER_VISITS.set(WRITER_VISITS.get() + 1);
            let (parent, Node::Call(f, args)) = self.node(id) else {
                unreachable!()
            };
            // A confined scalar callee contributes no installations.
            // Its executable steps stay in the program.
            if self.callees.frames[*f].deterministic {
                continue;
            }
            let producer = &self.callees.frames[*f].producer;
            let mut bind = |v| self.bind(parent, caller.map_or(v, |sites| sites.origin(v)));
            let (f, actuals): (_, Vec<_>) = if let Some((root, slots)) = producer {
                (
                    root,
                    slots
                        .iter()
                        .map(|&i| {
                            i.map_or(PLAIN, |i| args.get(i).map_or(UNKNOWN, |&arg| bind(arg)))
                        })
                        .collect(),
                )
            } else {
                (f, args.iter().copied().map(bind).collect())
            };
            let program = &self.callees.programs[*f];
            if live && !program.exits.is_empty() {
                let env = self.environments.len();
                if let Some(root) = region {
                    let entry = *exports.entry((root, *f, actuals.clone())).or_insert(env);
                    self.writers.insert(id, entry);
                    if entry != env {
                        continue;
                    }
                } else {
                    self.writers.insert(id, env);
                }
            } else if caller.is_some() && !expanded.insert((*f, actuals.clone())) {
                continue;
            }
            let env = self.environments.len();
            self.environments.push((&program.nodes, actuals));
            let sites = self.callees.frames[*f]
                .written
                .as_ref()
                .expect("write_sites verifies all nested writers before projection");
            for &(step, demand) in &sites.steps {
                match &program.steps[step] {
                    Step::Write(base, role, value, _) => {
                        let base = self.bind(env, *base);
                        let value = self.bind(env, *value);
                        #[cfg(test)]
                        PROJECTED_STORES.set(PROJECTED_STORES.get() + 1);
                        self.stores.push((call, base, role, value));
                    }
                    Step::Eval(child) => pending.push((
                        self.bind(env, *child),
                        matches!(demand, ResultUse::Store | ResultUse::Local)
                            || (live && demand == ResultUse::Exit),
                        Some(sites),
                        if demand == ResultUse::Local {
                            Some(usize::MAX)
                        } else {
                            sites
                                .exclusive
                                .contains(&step)
                                .then_some(region.unwrap_or(env))
                        },
                    )),
                    _ => unreachable!(),
                }
            }
        }
    }

    pub(super) fn result(
        &mut self,
        id: Id,
        parent: usize,
        f: Id,
        args: &[Id],
        pending: &mut Vec<(Id, Id)>,
    ) {
        let frame = &self.callees.frames[f];
        if (frame.reads_only || frame.confined && frame.complete_result(self.callees.arena))
            && let Some(root) = frame.result
        {
            let env = self.enter(parent, args, &self.callees.arena.nodes);
            pending.push((id, self.bind(env, root)));
        } else if let Some(&env) = self.writers.get(&id)
            && !self.callees.programs[f].exits.is_empty()
        {
            let producer = frame.producer.as_ref().map_or(f, |p| p.0);
            for &exit in &self.callees.programs[producer].exits {
                pending.push((id, self.bind(env, exit)));
            }
        } else {
            self.opaque.push(id);
        }
    }
}

impl<'a> Destinations<'a> {
    pub(super) fn grow(&mut self, len: usize) {
        if self.parent.len() < len {
            self.parent.extend(self.parent.len()..len);
            self.weight.resize(len, 1);
            self.seen.resize(len, false);
        }
    }

    pub(super) fn store(&mut self, owner: Id, role: &'a Role, child: Id) {
        let slot = self
            .slots
            .entry(owner)
            .or_default()
            .entry(role)
            .or_default();
        if let Some(selected) = slot.selected {
            self.pending.push((selected, child));
        } else {
            slot.contents.push(child);
        }
        self.weight[owner] += 1;
    }

    pub(super) fn root(&mut self, mut id: Id) -> Id {
        while self.parent[id] != id {
            self.parent[id] = self.parent[self.parent[id]];
            id = self.parent[id];
        }
        id
    }

    pub(super) fn alias(&mut self, a: Id, b: Id) {
        let (mut a, mut b) = (self.root(a), self.root(b));
        if a == b {
            return;
        }
        if self.weight[a] < self.weight[b] {
            std::mem::swap(&mut a, &mut b);
        }
        self.parent[b] = a;
        self.weight[a] += self.weight[b];
        if let Some(children) = self.slots.remove(&b) {
            let slots = self.slots.entry(a).or_default();
            for (role, child) in children {
                slots
                    .entry(role)
                    .or_default()
                    .merge(child, &mut self.pending);
            }
        }
    }

    pub(super) fn owners(graph: &mut Projection<'a>, indices: Option<&Subscripts>) -> Vec<Id> {
        let body = graph.body;
        let n = graph.len();
        // Direct writes already name their allocation. Build the slot
        // index only when a receiver needs alias resolution.
        let indirect = |base: Id| {
            matches!(
                graph.node(base).1,
                Node::Select(..) | Node::Call(..) | Node::Join(..)
            )
        };
        if !body
            .steps
            .iter()
            .any(|step| matches!(step, Step::Write(base, ..) if indirect(*base)))
            && !graph.stores.iter().any(|&(_, base, ..)| indirect(base))
        {
            return (n..2 * n).collect();
        }
        let storage = |id: Id| {
            !matches!(body.nodes.get(id), Some(Node::Plain | Node::Diverge))
                && !indices.is_some_and(|keys| keys.scalars.contains(&id))
        };
        let mut sets = Self {
            parent: (0..n).collect(),
            weight: vec![1; n],
            slots: HashMap::new(),
            pending: vec![],
            seen: vec![false; n],
        };
        for (id, node) in body.nodes.iter().enumerate() {
            if let Node::Site(_, slots) = node {
                for (role, child) in slots {
                    if storage(*child) {
                        sets.store(id, role, *child);
                    }
                }
            }
        }
        for step in &body.steps {
            if let Step::Write(base, role, value, _) = step {
                if storage(*value) {
                    sets.store(*base, role, *value);
                }
                sets.pending.push((*base, *base));
            }
        }
        for &(_, base, role, value) in &graph.stores {
            if storage(value) {
                sets.store(base, role, value);
            }
            sets.pending.push((base, base));
        }
        while let Some((dest, id)) = sets.pending.pop() {
            sets.grow(graph.len());
            sets.alias(dest, id);
            if std::mem::replace(&mut sets.seen[id], true) {
                continue;
            }
            let (env, node) = graph.node(id);
            match node {
                Node::Site(_, slots) if env != 0 => {
                    let owner = sets.root(id);
                    for (role, child) in slots {
                        let child = graph.bind(env, *child);
                        if storage(child) {
                            sets.store(owner, role, child);
                        }
                    }
                }
                Node::Join(values) => {
                    for &child in values {
                        let child = graph.bind(env, child);
                        if storage(child) {
                            sets.pending.push((id, child));
                        }
                    }
                }
                Node::Select(base, role) => {
                    let base = graph.bind(env, *base);
                    if env != 0 {
                        graph.selections.push((base, id));
                    }
                    sets.grow(graph.len());
                    let owner = sets.root(base);
                    let slot = sets
                        .slots
                        .entry(owner)
                        .or_default()
                        .entry(role)
                        .or_default();
                    slot.merge(
                        DestinationSlot {
                            selected: Some(id),
                            contents: vec![],
                        },
                        &mut sets.pending,
                    );
                    sets.pending.push((base, base));
                }
                Node::Call(f, args) => graph.result(id, env, *f, args, &mut sets.pending),
                _ => {}
            }
        }
        let n = graph.len();
        sets.parent.extend(sets.parent.len()..n);
        (0..n).map(|id| n + sets.root(id)).collect()
    }
}

impl FoldState {
    // The same callee may write a private allocation at one call
    // and a caller-visible argument at the next. Avoid building the
    // slot index for selectors already known to be externally rooted.
    pub(super) fn project_calls(&mut self, graph: &mut Projection<'_>) {
        // If every destination is a freshly allocated site in its own
        // frame there is no destination alias to resolve. Only a returned
        // value can expose an installation. Its demand already flows from
        // the caller's exits and stores to the call and its operands.
        let direct = graph.body.steps.iter().all(|s| match *s {
            Step::Write(base, ..) => fresh_outer(&graph.body.nodes, base, graph.callees.frames),
            Step::Eval(id) => match graph.body.nodes[id] {
                Node::Call(f, _) => {
                    let frame = &graph.callees.frames[f];
                    frame.direct_writes() || frame.confined
                }
                _ => true,
            },
            _ => true,
        });
        let mut external = vec![false; graph.body.nodes.len()];
        let mut used = None;
        let mut exits = None;
        let mut aliases = None;
        for (id, node) in graph.body.nodes.iter().enumerate() {
            match node {
                Node::Parameter(_) | Node::Acquired | Node::External | Node::Unknown => {
                    external[id] = true
                }
                Node::Select(base, _) => external[id] = external[*base],
                Node::Join(arms) => external[id] = arms.iter().any(|&v| external[v]),
                Node::Call(f, args) => {
                    let frame = &graph.callees.frames[*f];
                    let Some(mut destinations) = frame.destinations(args) else {
                        continue;
                    };
                    // A branch in a forwarding writer can otherwise launch
                    // a fresh walk of the entire chain for an external input.
                    if destinations.any(|v| {
                        external[v]
                            || (graph.body.indirect(v) && {
                                let origins = aliases.get_or_insert_with(|| {
                                    graph
                                        .body
                                        .writer_aliases(graph.callees.frames, graph.callees.arena)
                                });
                                external[origins[v]]
                            })
                    }) {
                        continue;
                    }
                    self.private_calls.insert(id);
                    // A confined writer can export installations only via
                    // its result. When that result goes straight out, no
                    // destination in this frame can observe them. The exit
                    // still demands the invocation and its actuals.
                    if direct {
                        continue;
                    }
                    let live = !graph.callees.programs[*f].exits.is_empty()
                        && used
                            .get_or_insert_with(|| {
                                graph
                                    .body
                                    .live_storage(true, |f| !graph.callees.frames[f].reads_only)
                            })
                            .contains(&id);
                    if frame.confined
                        && (!live
                            || exits
                                .get_or_insert_with(|| graph.body.exit_calls(graph.callees.frames))
                                .contains(&id))
                    {
                        continue;
                    }
                    graph.project_writer(id, live);
                }
                _ => {}
            }
        }
    }

    // Keep demand for a value separate from visibility of its destination.
    // Storing an external row does not publish its holder. Reading it to
    // compute an observable argument or write still depends on that holder.
    pub(super) fn classify_sites(
        &mut self,
        body: &Program,
        indices: Option<&Subscripts>,
        callees: Callees<'_>,
        writes: bool,
        exits: &[Id],
    ) {
        let mut graph = Projection::new(body, callees);
        self.project_calls(&mut graph);
        if self.private_calls.is_empty() && !writes {
            return;
        }
        let owners = Destinations::owners(&mut graph, indices);
        let n = graph.len() * 2;
        let mut edges = vec![Vec::new(); n + indices.map_or(0, |m| m.operations.len())];
        let mut visible = exits.to_vec();
        for &(call, base, ..) in &graph.stores {
            edges[owners[base]].push(call);
        }
        for (base, id) in graph.selections {
            edges[owners[base]].push(owners[id]);
        }
        visible.extend(graph.opaque.into_iter().map(|id| owners[id]));
        for (id, node) in body.nodes.iter().enumerate() {
            edges[id].push(owners[id]);
            node.each(|v| edges[id].push(v));
            match node {
                Node::Unknown if indices.is_some_and(|k| k.readers.contains_key(&id)) => {}
                Node::Unknown
                | Node::Acquired
                | Node::External
                | Node::Parameter(_)
                | Node::Named(_) => visible.push(id),
                Node::Call(f, _)
                    if !callees.frames[*f].reads_only && !self.private_calls.contains(&id) =>
                {
                    visible.push(id)
                }
                Node::Site(_, slots) => edges[owners[id]].extend(slots.iter().map(|s| s.1)),
                Node::Select(base, _) => {
                    edges[owners[*base]].push(owners[id]);
                }
                _ => {}
            }
        }
        for closure in &body.closures {
            if !indices.is_some_and(|keys| keys.readers.contains_key(&closure.value)) {
                visible.extend(&closure.captures);
            } else {
                edges[closure.value].extend(&closure.captures);
            }
        }
        for step in &body.steps {
            match step {
                Step::Write(base, _, value, _) => edges[owners[*base]].extend([*base, *value]),
                Step::Invoke(id, ..)
                    if indices.is_some_and(|keys| keys.readers.contains_key(id)) => {}
                Step::Invoke(..) | Step::Writable(_) => step.inputs(&mut visible),
                _ => {}
            }
        }
        // Capture the escape mask before adding observational dependencies.
        // Storing a scalar read from a private row exposes the scalar only.
        if writes && indices.is_some() {
            let mut local = vec![true; n];
            let mut work = visible.clone();
            while let Some(id) = work.pop() {
                if std::mem::replace(&mut local[id], false) {
                    work.extend(&edges[id]);
                }
            }
            self.confined = owners
                .iter()
                .take(body.nodes.len())
                .map(|&v| local[v])
                .collect();
        }
        if let Some(keys) = indices {
            let mut depend = |id: Id, key: Subscript| match key {
                // Opaque evaluations still depend on their storage. An
                // array held by a stable local can supply a later index.
                Subscript::Value(v)
                | Subscript::Observation(v)
                | Subscript::Evaluation(_, v)
                | Subscript::Binding(_, v) => edges[id].push(v),
                Subscript::Operation(op) => edges[id].push(n + op),
                _ => {}
            };
            for (op, (_, args)) in keys.operations.iter().enumerate() {
                for &arg in args {
                    depend(n + op, arg);
                }
            }
            for (&id, (_, items)) in &keys.initializers {
                for &item in items {
                    depend(id, item);
                }
            }
            for (&id, &key) in &keys.indices {
                depend(id, key);
            }
            for (&id, load) in &keys.loads {
                depend(
                    id,
                    match load {
                        ScalarLoad::Projection(base, _) => Subscript::Value(*base),
                        ScalarLoad::Read { operands, .. } => *operands,
                    },
                );
            }
            for step in &body.steps {
                if let Step::Write(base, _, _, Some(at)) = step
                    && let Some(inputs) = keys.writes.get(at)
                {
                    for &key in inputs.iter().flatten() {
                        depend(*base, key);
                    }
                }
            }
        }
        let mut private = vec![true; edges.len()];
        while let Some(id) = visible.pop() {
            if std::mem::replace(&mut private[id], false) {
                visible.extend(&edges[id]);
            }
        }
        // Every visible projected destination demands its invocation.
        // A result used in another visible operation also demands it.
        self.private_calls.retain(|&id| private[id]);
        self.private_sites = owners
            .into_iter()
            .take(body.nodes.len())
            .map(|root| private[root])
            .collect();
    }

    // Every comparison of an invocation must distinguish scalar inputs
    // erased from storage. Otherwise a later suffix or forwarding pass
    // can undo the distinction made by the ordered memory analysis.
    pub(super) fn bind_scalars(
        &mut self,
        body: &Program,
        frames: &[FrameEffects],
        keys: &Subscripts,
    ) {
        let mut bindings = HashMap::new();
        for (&id, args) in &keys.actuals {
            if let Node::Call(f, _) = body.nodes[id]
                && !frames[f].reads_only
                && frames[f].summary.is_some()
            {
                let next = bindings.len();
                self.scalar_args
                    .insert(id, *bindings.entry(args).or_insert(next));
            }
        }
    }

    pub(super) fn arguments(&self, id: Id, args: &[Id], numbers: &[Id]) -> CallInputs {
        CallInputs {
            values: args.iter().map(|&v| numbers[v]).collect(),
            scalars: self.scalar_args.get(&id).copied(),
        }
    }

    pub(super) fn prepare(&mut self, body: &Program) {
        if self.values.is_empty() {
            let mut params = HashMap::new();
            self.values
                .extend(body.nodes.iter().enumerate().map(|(id, node)| {
                    if let Node::Parameter(p) = node {
                        *params.entry(*p).or_insert(id)
                    } else {
                        id
                    }
                }));
        }
    }
}

pub(super) fn fold_joins(
    body: &mut Program,
    indices: Option<&Subscripts>,
    live: &[Id],
    frames: &[FrameEffects],
    state: &mut FoldState,
    weak: bool,
) {
    use Boundary::*;
    let numbers = &mut state.values.clone();
    let mut reads = ReadNumbers {
        local_text: indices.map(|keys| &keys.texts),
        frames,
        weak,
        ..Default::default()
    };
    let mut transfers = TransferNumbers::default();
    let mut keys = vec![0; body.steps.len()];
    let mut stack = Vec::new();
    let mut regions = Regions {
        acyclic: acyclic_entries(&body.steps),
        ..Regions::default()
    };
    let mut path = PathState::default();
    let mut output = TransferOrder::new(body.steps.len());
    let mut values = Vec::new();
    let mut redirects = Vec::new();
    reads.observe_inputs(indices);
    let used = if weak { None } else { body.reader_uses(frames) };
    for (i, step) in body.steps.iter_mut().enumerate() {
        let mut value = None;
        let mut joined_memory = None;
        let mut normal = None;
        if matches!(step, Step::Writable(_)) {
            reads.scalars.mutation += 1;
        }
        if let Step::Eval(id) = *step {
            if let Node::Call(f, ref args) = body.nodes[id] {
                if !frames[f].preserves_inputs() {
                    reads.scalars.mutation += 1;
                }
                normal = reads.invoke((id, f, args), indices, numbers, path.memory, &mut transfers);
                if frames[f].reads_only && used.as_ref().is_some_and(|uses| !uses[id]) {
                    if !frames[f].may_panic {
                        continue;
                    }
                    *step = Step::Control(Panic);
                }
            } else {
                reads.number(&body.nodes, id, indices, numbers, (path.memory, false));
                if !weak
                    && state.confined.get(id) == Some(&true)
                    && reads.scalars.observation(id).is_some()
                {
                    path.allocations += 1;
                    reads.ordinals.insert(id, path.allocations);
                }
            }
        }
        let transition = match *step {
            Step::Control(kind @ (While | Repeat)) => {
                regions.enter(i, output.steps.len(), path);
                Transition::Control(kind)
            }
            Step::Control(Done) => {
                if let Some(entry) = regions.close(i, &mut output, &mut path) {
                    path = entry;
                    continue;
                }
                Transition::Control(Done)
            }
            Step::Control(Fork) => {
                stack.push(ForkState {
                    mutation: reads.scalars.mutation,
                    entry: path,
                    other: path,
                    start: output.steps.len(),
                    values: values.len(),
                    left: None,
                });
                output.push(i);
                continue;
            }
            Step::Control(Arm) => {
                let fork = stack.last_mut().expect("fork");
                reads.invalidate_branch(fork.mutation);
                fork.left = Some((path, output.steps.len(), values.len()));
                path = fork.other;
                output.push(i);
                continue;
            }
            Step::Control(Join | Discard) => {
                let fork = stack.pop().expect("fork");
                reads.invalidate_branch(fork.mutation);
                if matches!(step, Step::Control(Join)) && regions.neutral(output.steps[fork.start])
                {
                    path = output.collapse(fork.start, fork.entry);
                    continue;
                }
                let Some((left, right)) = fork.merge(
                    matches!(step, Step::Control(Discard)),
                    &mut path,
                    &mut output,
                    &mut values,
                    &mut redirects,
                    &mut joined_memory,
                ) else {
                    continue;
                };
                if matches!(step, Step::Control(Discard)) {
                    Transition::Site(i)
                } else {
                    Transition::Choice(left, right, fork.left.is_some())
                }
            }
            Step::Control(Guard) => {
                // A failed guard reaches the next pattern after evaluating
                // its effects. Join that edge with the pattern miss, even
                // when the scrutinee already had an unwind edge.
                let fork = stack.last_mut().expect("guarded arm");
                // If both predecessors carry the same state, the fork
                // already supplies this edge. Keep the guard's evaluation.
                if fork.other.id == path.id {
                    continue;
                }
                fork.other = transfers.guard_failure(fork.other.id, path.id);
                Transition::Control(Guard)
            }
            Step::Control(Panic) => {
                if !path.panic {
                    keys[i] = usize::MAX;
                    output.unwind[output.steps.len()] = i;
                    path.panic = true;
                }
                continue;
            }
            Step::Control(b) => Transition::Control(b),
            Step::Exit(_) => Transition::Control(Return),
            _ => {
                if let Step::Eval(id) = *step {
                    if live[id] == usize::MAX {
                        continue;
                    }
                    value = Some(id);
                }
                let Some(op) =
                    reads.data_step(step, &body.nodes, indices, numbers, state, (i, path.memory))
                else {
                    continue;
                };
                op
            }
        };
        regions.observe(i, step, path.memory);
        // Intern each operation independently of its control predecessor.
        // The normal memory version ignores registration and panic edges.
        // The path retains the complete stack of unwind destinations.
        let changes = !regions.acyclic[i] && !transition.preserves_memory(step, state);
        // Keep all calls on the control path, including their results
        // and unwind edges. Arguments have their own ordered effects.
        let preserves = matches!(transition, Transition::Call(target, ..) if frames[target].reads_only)
            || value.is_some_and(|v| state.private_calls.contains(&v));
        let op = transfers.operation(transition);
        keys[i] = op;
        let (transfer, first) = transfers.advance(
            &mut path,
            op,
            value,
            normal,
            changes && !preserves,
            joined_memory.filter(|_| matches!(step, Step::Control(Join))),
        );
        if let Some(v) = value {
            values.push(v);
            if !weak
                && let Node::Call(callee, _) = body.nodes[v]
                && !frames[callee].leaf_reader
            {
                regions.record(state, v, transfer);
            }
            if weak
                && let Node::Call(target, _) = body.nodes[v]
                && !frames[target].reads_only
                && !frames[target].forwards
            {
                // A weak element identifies a common installation slot,
                // but distinct leaf observations must still be replayed.
                if let Some(first) = first
                    && first != v
                {
                    state.calls.push((v, first));
                }
                let site = transfers.operation(Transition::Site(i));
                let (unique, _) = transfers.state(path.id, site, None);
                path.id = unique;
                path.memory = unique;
            }
        }
        output.push(i);
    }
    #[cfg(test)]
    storage::measure(|m| {
        m.scratch = m.scratch.max(
            keys.capacity()
                + reads.scalars.interned.capacity()
                + transfers.operations.capacity()
                + transfers.states.capacity()
                + numbers.capacity(),
        )
    });
    drop(transfers);
    drop(reads);
    if !weak {
        regions.bind(state);
    }
    finish_joins(body, state, output.finish(), redirects, &keys, weak);
}

pub(super) fn finish_joins(
    body: &mut Program,
    state: &mut FoldState,
    mut order: Vec<usize>,
    mut redirects: Vec<(Id, Id)>,
    keys: &[Id],
    weak: bool,
) {
    use Boundary::*;
    let reordered = !weak
        && order
            .iter()
            .any(|&i| body.steps[i] == Step::Control(Register))
        && order.iter().any(|&i| body.steps[i] == Step::Control(Fork));
    let staged = if reordered {
        factor_handlers(body, keys, &mut order, &mut redirects)
    } else {
        None
    };
    // An inner representative can itself have been removed at its
    // enclosing join. Flatten in reverse elimination order.
    let final_id = &mut state.redirects;
    for (id, target) in redirects.into_iter().rev() {
        if id == target {
            continue;
        }
        let target = final_id.get(&target).copied().unwrap_or(target);
        final_id.insert(id, target);
        if matches!(body.nodes[id], Node::Call(..)) {
            state.calls.push((id, target));
        }
        body.nodes[id] = Node::Join(vec![target]);
    }
    for id in &mut body.exits {
        if let Some(target) = final_id.get(id) {
            *id = *target;
        }
    }
    final_id.clear();
    if let Some(steps) = staged {
        body.steps = steps;
        return;
    }
    if !reordered && order.is_sorted() {
        let mut keep = order.into_iter().peekable();
        let mut index = 0;
        body.steps.retain(|_| {
            let retain = keep.next_if_eq(&index).is_some();
            index += 1;
            retain
        });
        return;
    }
    let steps = &mut body.steps;
    *steps = order
        .into_iter()
        .map(|i| std::mem::replace(&mut steps[i], Step::Exit(None)))
        .collect();
}

pub(super) fn share_transfers(body: &mut Program, state: &mut FoldState) -> bool {
    use Boundary::*;
    let Some(mut transfers) = state.transfers.take() else {
        return false;
    };
    if transfers.len() < 2 || !body.steps.contains(&Step::Control(Fork)) {
        return false;
    }
    // Match both the incoming version and the remaining multiplicity
    // in the arm. A single invocation and the first of a repeated
    // sequence have the same input, but different invocation histories.
    // Handler bodies have their own sequences, even on normal completion.
    let mut remaining = HashMap::new();
    let mut suspended = Vec::new();
    let mut arm = 0;
    for (i, step) in body.steps.iter().enumerate().rev() {
        match *step {
            Step::Control(Resume) => {
                suspended.push(arm);
                arm = i + 1;
            }
            Step::Control(Cleanup | PathCleanup(_)) => arm = suspended.pop().expect("cleanup"),
            Step::Control(Fork | Arm | Join | Discard | Guard | While | Repeat | Done)
            | Step::Exit(_) => arm = i + 1,
            Step::Eval(id)
                if let Some(invocation) = transfers.get_mut(&id)
                    && let Node::Call(target, _) = body.nodes[id] =>
            {
                let n = remaining.entry((arm, target)).or_insert(0);
                *n += 1;
                invocation.remaining = *n;
            }
            _ => {}
        }
    }
    let mut scope = vec![0];
    let mut registrations = Vec::new();
    let mut last_effect = 0;
    let mut first = HashMap::new();
    let mut shared = HashSet::new();
    for (i, step) in body.steps.iter_mut().enumerate() {
        let current = *scope.last().expect("frame");
        if !matches!(step, Step::Control(b) if b.preserves_storage()) {
            last_effect = i + 1;
        }
        match *step {
            Step::Control(Register | RegisterRecovery) => registrations.push(i + 1),
            Step::Control(Cleanup | PathCleanup(_)) => {
                let count = match *step {
                    Step::Control(PathCleanup(n)) => n,
                    _ => 1,
                };
                let index = registrations.len() - count;
                if matches!(step, Step::Control(Cleanup)) && registrations[index] >= last_effect {
                    // The handler has exactly the protected input. Its
                    // normal and panic exits stay local to this use.
                    scope.push(current);
                } else {
                    scope.push(i + 1);
                }
                registrations.truncate(index);
            }
            Step::Control(Enter) => scope.push(i + 1),
            Step::Control(Resume | Leave) => {
                scope.pop();
            }
            Step::Eval(id) if let Some(&transfer) = transfers.get(&id) => {
                let key = (current, transfer);
                let target = *first.entry(key).or_insert(id);
                if target != id {
                    shared.insert(target);
                    state.calls.push((id, target));
                    body.nodes[id] = Node::Join(vec![target]);
                    *step = Step::Control(ReuseTransfer(target));
                }
            }
            _ => {}
        }
    }
    if shared.is_empty() {
        return false;
    }
    let steps = std::mem::take(&mut body.steps);
    // Transfer ids are local to this invocation, even for frames
    // that needed no exit block before sharing.
    let wrap = steps.first() != Some(&Step::Control(Enter));
    body.steps
        .reserve_exact(steps.len() + 2 * (shared.len() + usize::from(wrap)));
    if wrap {
        body.steps.push(Step::Control(Enter));
    }
    for step in steps {
        if let Step::Eval(id) = step
            && shared.contains(&id)
        {
            body.steps.push(Step::Control(StartTransfer));
            body.steps.push(step);
            body.steps.push(Step::Control(EndTransfer(id)));
        } else {
            body.steps.push(step);
        }
    }
    if wrap {
        body.steps.push(Step::Control(Leave));
    }
    true
}

pub(super) fn serial_writers(body: &Program, frames: &[FrameEffects]) -> bool {
    use Boundary::*;
    let mut previous = false;
    let mut forks = Vec::new();
    for step in &body.steps {
        match *step {
            Step::Control(Fork) => forks.push((previous, false)),
            Step::Control(Arm) => {
                let (entry, left) = forks.last_mut().expect("fork");
                *left = previous;
                previous = *entry;
            }
            Step::Control(Join | Discard) => {
                let (_, left) = forks.pop().expect("fork");
                previous |= left;
            }
            Step::Exit(_) | Step::Control(Break | Continue | Return) => previous = false,
            Step::Eval(id)
                if let Node::Call(f, _) = body.nodes[id]
                    && !frames[f].reads_only =>
            {
                if previous {
                    return true;
                }
                previous = frames[f].written.is_some();
            }
            _ => {}
        }
    }
    false
}

pub(super) fn fold_alternatives(
    body: &mut Program,
    indices: Option<&Subscripts>,
    storage: Option<&[Id]>,
    callees: Callees<'_>,
    mut shared: impl FnMut(Id, Id),
) {
    #[cfg(test)]
    {
        storage::measure(|m| {
            m.proof_steps += body.steps.len();
            m.calls += body
                .steps
                .iter()
                .filter(|s| matches!(s,Step::Eval(id) if matches!(body.nodes[*id],Node::Call(..))))
                .count();
        });
        LEXICAL_WRITES.set(
            LEXICAL_WRITES.get()
                + body
                    .steps
                    .iter()
                    .filter(|s| matches!(s, Step::Write(..)))
                    .count(),
        );
        if WITHOUT_PROOFS.get() {
            return;
        }
    }
    let frames = callees.frames;
    // Preserve scalar operands of writes and live indexed observations.
    // Other subscripts do not affect storage equality.
    let dependencies = indices;
    let indices = indices.filter(|keys| {
        !keys.writes.is_empty()
            || storage.is_none_or(|live| {
                keys.indices
                    .keys()
                    .any(|&id| live[id] != usize::MAX && matches!(body.nodes[id], Node::Select(..)))
            })
    });
    let mut state = FoldState::default();
    let mut writes = false;
    let mut calls = 0;
    let mut projects = false;
    let mut keep_control = false;
    let mut nested = false;
    let mut branched = false;
    for step in &body.steps {
        match step {
            Step::Control(Boundary::Register | Boundary::RegisterRecovery | Boundary::Discard) => {
                keep_control = true
            }
            Step::Control(Boundary::While | Boundary::Repeat) => nested = true,
            Step::Eval(id) if let Node::Call(f, _) = body.nodes[*id] => {
                calls += 1;
                projects |= frames[f].written.is_some();
            }
            Step::Write(..) => writes = true,
            Step::Control(Boundary::Fork) => branched = true,
            _ => {}
        }
    }
    if branched
        && projects
        && let Some(keys) = dependencies
    {
        state.bind_scalars(body, frames, keys);
    }
    if branched
        && storage.is_some()
        && ((writes && (keep_control || nested)) || (calls > 1 && (writes || projects)))
    {
        state.classify_sites(body, dependencies, callees, writes, &body.exits);
    }
    if branched
        && (keep_control
            || nested
            || !state.private_calls.is_empty()
            || (writes && calls > 1)
            || (projects && calls > 2 && serial_writers(body, frames)))
        && let Some(live) = storage
    {
        if keep_control {
            route_jumps(&mut body.steps);
        }
        state.prepare(body);
        state.transfers = Some(HashMap::new());
        // An RHS can need a value number without requiring storage
        // replay for unrelated selectors in the same frame.
        let operands = if writes || projects {
            dependencies
        } else {
            indices
        };
        fold_joins(body, operands, live, frames, &mut state, false);
        // Storage-only forwarding can also use the common element role.
        // A result, captured value, direct store or opaque invocation
        // needs precise observations and cannot use this projection.
        if indices.is_some()
            && body.exits.is_empty()
            && body.closures.is_empty()
            && body.steps.contains(&Step::Control(Boundary::Fork))
            && body
                .steps
                .iter()
                .all(|s| matches!(s, Step::Eval(_) | Step::Control(_) | Step::Exit(_)))
        {
            fold_joins(body, indices, live, frames, &mut state, true);
        }
        keep_control |= share_transfers(body, &mut state);
        state.compact = true;
    }
    // At function level early exits can share their frame end. With
    // handlers or shared calls the original graph owns those transfers.
    if !keep_control {
        fold_region(body, indices, storage, frames, &mut shared, &mut state);
    }
    // A precise pair can be grouped again by the storage-only pass.
    // Publish the final representative for every installation edge.
    for (a, b) in state.calls.into_iter().rev() {
        shared(a, b);
    }
    if !state.redirects.is_empty() {
        for exit in &mut body.exits {
            if let Some(v) = state.redirects.get(exit) {
                *exit = *v;
            }
        }
    }
    if let Some(keys) = dependencies.filter(|keys| !keys.local.is_empty()) {
        for step in &mut body.steps {
            if let Step::Write(_, _, _, at) = step
                && at.is_some_and(|span| keys.local.contains(&span))
            {
                *at = None;
            }
        }
    }
    #[cfg(test)]
    storage::measure(|m| {
        m.representatives += body
            .steps
            .iter()
            .filter(|s| matches!(s,Step::Eval(id) if matches!(body.nodes[*id],Node::Call(..))))
            .count()
    });
    if state.compact || !body.closures.is_empty() {
        body.compact(state.values);
    }
}

pub(super) fn fold_region(
    body: &mut Program,
    indices: Option<&Subscripts>,
    storage: Option<&[Id]>,
    frames: &[FrameEffects],
    shared: &mut impl FnMut(Id, Id),
    state: &mut FoldState,
) {
    // Number acyclic continuations from the exits. The successor ID
    // distinguishes f;f from a choice of two f's.
    let mut blocks = FoldBlocks::new(body, frames);
    blocks.index_operations(body, indices, storage);
    let flow = &blocks.flow;

    let branched = flow.next.iter().any(|v| v.len() > 1);
    let Numbers {
        mut dominating,
        at_call,
    } = if branched {
        state.prepare(body);
        value_numbers(body, &blocks, indices, &mut state.values)
    } else {
        Numbers::default()
    };
    let numbers = &state.values;
    if let Some(live) = storage {
        // A discarded read cannot supply a later live load.
        dominating.retain(|_, first| live[*first] != usize::MAX);
    }
    let mut alias = HashMap::new();
    let mut selections = HashMap::new();
    let mut remaining: Vec<_> = flow.next.iter().map(Vec::len).collect();
    let mut ready: Vec<_> = (0..remaining.len())
        .filter(|&i| remaining[i] == 0)
        .collect();
    // A non-linear prefix (for example, a guard that returns or
    // short-circuits) does not invalidate proofs for later branches.
    const BRANCHED: usize = usize::MAX;
    let mut ids = vec![BRANCHED; remaining.len()];
    let mut keys = HashMap::new();
    let mut unwind = HashMap::new();
    let mut transfers = HashMap::new();
    let mut links = vec![(0, 0)];
    while let Some(i) = ready.pop() {
        let mut tail = 0;
        if let Some(&first) = flow.next[i].first() {
            tail = ids[first];
            if flow.next[i].iter().any(|&v| ids[v] != tail) {
                tail = BRANCHED;
            }
        }
        for &index in blocks.ops[i].iter().rev() {
            if tail == BRANCHED {
                break;
            }
            // Scalar loads contribute a value number but no storage effect.
            // A scalar Option projection can be a Join in containment.
            if matches!(body.steps[index], Step::Eval(id) if !matches!(body.nodes[id],Node::Call(..) | Node::Select(..)))
            {
                continue;
            }
            let next = links.len();
            // Only paths with the same enclosing target may share a
            // terminal. Emit the original transfer so replay still runs
            // intervening cleanups and follows the real loop back edge.
            if let Some(target) = body.steps[index].transfer() {
                let exit = if let Step::Exit(index) = body.steps[index] {
                    index
                } else {
                    None
                };
                let terminal = transfers.entry((target, exit)).or_insert_with(|| {
                    links.push((index, 0));
                    next
                });
                tail = *terminal;
                continue;
            }
            if let Step::Control(Boundary::Panic) = body.steps[index] {
                // Unchanged state and handler: multiple potential failures
                // have one exceptional successor, including a test followed
                // immediately by the first operation of either arm.
                if tail != 0 && matches!(body.steps[links[tail].0], Step::Control(Boundary::Panic))
                {
                    continue;
                }
                if let Some(&existing) = unwind.get(&tail) {
                    tail = existing;
                    continue;
                }
                unwind.insert(tail, next);
            }
            // The same numbered load still needs the same normal and
            // exceptional tail. Redirect a discarded arm only after every
            // predecessor agrees, just as for the consuming invocation.
            if let Step::Eval(id) = body.steps[index]
                && branched
                && matches!(body.nodes[id], Node::Select(..))
            {
                if storage.is_some_and(|live| live[id] == usize::MAX)
                    || dominating.contains_key(&id)
                    || alias.contains_key(&id)
                {
                    continue;
                }
                let canonical = *selections.entry((numbers[id], tail)).or_insert((next, id));
                if canonical.0 != next {
                    if id != canonical.1 {
                        alias.insert(id, canonical.1);
                    }
                    tail = canonical.0;
                    continue;
                }
            }
            if let Step::Eval(id) = body.steps[index]
                && branched
                && let Node::Call(f, args) = &body.nodes[id]
            {
                let args = state.arguments(id, args, numbers);
                let canonical = *keys
                    .entry((*f, args, at_call.get(&id).copied(), tail))
                    .or_insert((next, id));
                if canonical.0 != next {
                    alias.insert(id, canonical.1);
                    tail = canonical.0;
                    continue;
                }
            }
            links.push((index, tail));
            tail = next;
        }
        ids[i] = tail;
        for &pred in &flow.prev[i] {
            remaining[pred] -= 1;
            if remaining[pred] == 0 {
                ready.push(pred);
            }
        }
    }
    if remaining[0] != 0 {
        return;
    }
    if ids[0] == BRANCHED
        && let Some(live) = storage
        && body.join_forwarded_inputs(&blocks, state, live, frames, shared)
    {
        state.compact = true;
        return;
    }
    let Some((prefix, mut pos)) = linear_suffix(&body.steps, flow, &ids, BRANCHED) else {
        return;
    };
    if prefix > 0 {
        // A proof for another arm in the retained prefix cannot
        // redirect an evaluation across a still-live branch.
        let retained: HashSet<_> = body.steps[..prefix]
            .iter()
            .filter_map(|step| {
                if let Step::Eval(id) = step {
                    Some(*id)
                } else {
                    None
                }
            })
            .collect();
        alias.retain(|id, _| !retained.contains(id));
        dominating.retain(|id, _| !retained.contains(id));
        if alias.values().any(|id| retained.contains(id)) {
            return;
        }
    }
    let folded = !alias.is_empty();
    alias.extend(dominating);
    for (a, b) in alias {
        if !body.exits.is_empty() {
            state.redirects.insert(a, b);
        }
        if matches!(body.nodes[a], Node::Call(..)) {
            shared(a, b);
        }
        body.nodes[a] = Node::Join(vec![b]);
    }
    let mut steps = body.steps[..prefix].to_vec();
    while pos != 0 {
        let (idx, tail) = links[pos];
        if let Step::Control(Boundary::While | Boundary::Repeat) = body.steps[idx] {
            steps.extend_from_slice(&body.steps[idx..blocks.loops[&idx].end]);
        } else {
            steps.push(body.steps[idx].clone());
        }
        pos = tail;
    }
    // A return inside a retained loop still needs its own call frame.
    if prefix == 0 && steps.iter().any(|s| matches!(s, Step::Exit(_))) {
        steps.insert(0, Step::Control(Boundary::Enter));
    }
    if matches!(steps.first(), Some(Step::Control(Boundary::Enter))) {
        steps.push(Step::Control(Boundary::Leave));
    }
    body.steps = steps;
    if folded {
        state.compact = true;
    }
}

pub(super) fn linear_suffix(
    steps: &[Step],
    flow: &storage::Flow,
    ids: &[usize],
    branched: usize,
) -> Option<(usize, usize)> {
    if ids[0] != branched {
        return Some((0, ids[0]));
    }
    let mut depth = 0;
    for (i, step) in steps.iter().enumerate() {
        // Internal loop joins are not cuts in the comparison graph.
        if flow.at[i] == flow.at[i + 1] {
            continue;
        }
        match step {
            Step::Control(Boundary::Fork) => depth += 1,
            Step::Control(Boundary::Join) => {
                depth -= 1;
                // at[i] is the point before step i. The suffix starts after the join.
                let block = flow.at[i + 1];
                if depth == 0 && !flow.prev[block].is_empty() && ids[block] != branched {
                    return Some((i + 1, ids[block]));
                }
            }
            _ => {}
        }
    }
    None
}
