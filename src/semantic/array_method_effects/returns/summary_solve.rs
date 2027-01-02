use super::*;

impl Summary {
    pub fn local(&self) -> (Id, Vec<Node>) {
        local(&self.nodes, self.root)
    }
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

impl Role {
    pub(crate) fn storage(self) -> Self {
        if self == Self::GuardedCell {
            Self::cell()
        } else {
            self
        }
    }
    pub(super) const BINDING: &'static str = "$binding";

    /// A mutable lexical cell and a lock both have one replaceable slot.
    pub(crate) fn cell() -> Self {
        Self::Field(Self::BINDING.into())
    }
}

impl Node {
    pub(super) fn task_outputs(args: Vec<Id>) -> Self {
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
    pub(super) fn remap(&mut self, mut child: impl FnMut(Id) -> Id) {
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

impl Proofs {
    pub(in crate::semantic::array_method_effects) fn synchronized_write_witnesses(
        &self,
    ) -> HashSet<Span> {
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
    pub(in crate::semantic::array_method_effects) fn private_inputs(
        &mut self,
        decls: &Declarations<'_>,
        raws: &[Raw],
    ) {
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
    pub(in crate::semantic::array_method_effects) fn retain_hazards(
        &mut self,
        caller: Id,
        g: &Payloads,
    ) {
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
    pub(in crate::semantic::array_method_effects) fn constructor(
        &self,
        class: Option<usize>,
        caller: usize,
    ) -> bool {
        class.and_then(|c| self.constructors.get(&c)) == Some(&caller)
    }
    pub(in crate::semantic::array_method_effects) fn new(
        n: usize,
        constructors: HashMap<Id, Id>,
    ) -> Self {
        // Payloads is large even when empty. Initialize each slot directly;
        // Vec's repeated-element clone path keeps extra copies on the stack.
        let mut bodies = Vec::with_capacity(n);
        for _ in 0..n {
            bodies.push(Payloads::default());
        }
        Self {
            constructors,
            bodies,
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
    pub(in crate::semantic::array_method_effects) fn add(
        &mut self,
        caller: usize,
        class: Option<usize>,
        resolver: &mut ReceiverResolver<'_, '_>,
        effect: &mut Effect,
    ) {
        let array_results = self.prepare_body(caller, class, resolver, effect);
        effect.payload_transfers |= resolver.payloads.has_payload_transfers();
        resolver.payloads.resolve_invocations(effect, array_results);
        std::mem::swap(&mut self.bodies[caller], &mut resolver.payloads);
    }

    // Finish declaration binding before closure expansion reserves traversal
    // state. Both phases mutate the same resident payload.
    fn prepare_body(
        &mut self,
        caller: usize,
        class: Option<usize>,
        resolver: &mut ReceiverResolver<'_, '_>,
        effect: &mut Effect,
    ) -> HashSet<Id> {
        effect.fresh_container = false;
        // Resolve the resident payload in place; moving this large value
        // through the caller would keep another copy on the native stack.
        let graph = &mut resolver.payloads;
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
            // taking aggregate arguments without any receiver slots. An
            // inherited slot is initialized by the linked base constructor.
            let owner = resolver.decls.classes[c];
            effect.unknown |= this != 0
                && owner.base_class.is_none()
                && !owner.fields.iter().any(|f| !f.is_static());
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
                        if matches!(ty, Type::Fn(_,out, _) | Type::Closure(_,out, _) if builtin_types::is(out,B::Array))
                        {
                            array_results.insert(id);
                        }
                        let target = graph.add(Node::Parameter(slot));
                        graph.indirect.insert(id, (target, args));
                        graph.erase_scalar_arguments(id, ty);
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
        array_results
    }

    // Reuse the dispatch DAG, including all overrides and inherited
    // implementations. A missing or cyclic target never proves freshness.
    pub(in crate::semantic::array_method_effects) fn dispatch(
        &mut self,
        reverse: &[Vec<Id>],
        entries: &[Entry<'_>],
    ) {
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
    pub(in crate::semantic::array_method_effects) fn propagate_external(
        &self,
        facts: &mut [Effect],
        reverse: &[Vec<Id>],
    ) {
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
    pub(in crate::semantic::array_method_effects) fn invalidate_observers(
        &self,
        facts: &mut [Effect],
    ) {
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
    pub(in crate::semantic::array_method_effects) fn solve(&self, facts: &mut [Effect]) -> Solved {
        let mut missing = self.missing.clone();
        let mut ready: Vec<_> = missing
            .iter()
            .enumerate()
            .filter_map(|(i, &n)| (n == 0).then_some(i))
            .collect();
        let mut arena = Box::new(Arena::default());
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
            if missing[i] != 0
                && self.bodies.get(i).is_some_and(|body| {
                    body.has_actions()
                        && !(self.plain.contains(&i)
                            && body.mutations.is_empty()
                            && body.writes.is_empty()
                            && body.assignments.is_empty()
                            && body.replacements.is_empty())
                })
            {
                effect.unknown = true;
            }
        }
        arena.solve_capability_demands(self, facts);
        Solved { arena }
    }
}

impl Solved {
    pub(in crate::semantic::array_method_effects) fn finish(self, facts: &mut [Effect]) {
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

    pub(in crate::semantic::array_method_effects) fn has_output(
        &self,
        caller: Id,
        span: Span,
    ) -> bool {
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

impl Arena {
    pub(super) fn intern(&mut self, node: Node) -> Id {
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
            Node::Named(_) | Node::Acquired | Node::External | Node::Plain | Node::Diverge => {
                summary.fresh = false
            }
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
    pub(super) fn join(&mut self, mut v: Vec<Id>) -> Id {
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
    pub(super) fn select(&mut self, id: Id, role: Role) -> Id {
        // Normalized terms are acyclic. Use a work stack for arbitrarily
        // long chains of choices, with one result per (base, role).
        let mut work = vec![(id, false)];
        while let Some((base, exit)) = work.pop() {
            let key = (base, role.clone());
            if self.selections.contains_key(&key) {
                continue;
            }
            let value = match &self.nodes[base] {
                // Concrete guarded reads use the cell's physical slot. Keep
                // GuardedCell on symbolic parameters for capability checking.
                Node::Site(..) => self
                    .selections
                    .get(&(base, role.clone().storage()))
                    .copied()
                    .unwrap_or({
                        // Other variants contribute no value to this projection.
                        if matches!(role, Role::Payload(..)) {
                            PLAIN
                        } else {
                            UNKNOWN
                        }
                    }),
                Node::Acquired | Node::External => base,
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
    pub(super) fn normalize(&mut self, node: Node) -> Id {
        match node {
            Node::Join(v) => self.join(v),
            Node::Select(id, k) => self.select(id, k),
            other => self.intern(other),
        }
    }

    // Iterative postorder, with unknown as the initial value for a back
    // edge. Only reachable nodes of the callee are instantiated.
    pub(super) fn environment(&mut self, args: &[Id], distinct: bool) -> Id {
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
    pub(super) fn substitute(&mut self, root: Id, env: Id) -> Id {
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
    // Expansion and destination propagation have disjoint scratch state.
    // Complete expansion before reserving the storage solver's native frame.
    fn expand_destinations(&self, g: &mut Payloads, results: &[Id]) {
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
    }

    pub(super) fn destinations(&self, g: &mut Payloads, results: &[Id]) -> Vec<Id> {
        self.expand_destinations(g, results);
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

    pub(super) fn destination_sites(g: &Payloads) -> storage::Storage {
        // Only destinations are queried below. A selector can observe
        // a matching slot or a wildcard, never all the other installed
        // fields. In particular, a scalar store still needs its receiver
        // substitution, but no aliases from unselected sibling fields.
        let cell = Role::cell();
        let roles: HashSet<_> = g
            .nodes
            .iter()
            .filter_map(|v| match v {
                Node::Select(_, role) => Some(if *role == Role::GuardedCell {
                    &cell
                } else {
                    role
                }),
                _ => None,
            })
            .collect();
        let selected = |role: &Role| {
            let role = if *role == Role::GuardedCell {
                &cell
            } else {
                role
            };
            *role == Role::Any || roles.contains(role) || roles.contains(&Role::Any)
        };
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

    pub(super) fn join_inputs(
        nodes: &mut Vec<Node>,
        calls: &[Id],
        arity: usize,
    ) -> std::ops::Range<usize> {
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
    pub(super) fn factor_inputs<'a>(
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

    pub(super) fn reduce(&mut self, g: &Payloads, results: &[Id], effect: &mut Effect) -> Id {
        let mut expanded;
        let mut escaped = Vec::new();
        let g = if g.updates.is_empty() {
            g
        } else {
            expanded = clone_payloads(g);
            escaped = self.destinations(&mut expanded, results);
            &expanded
        };
        self.reduce_expanded(g, results, effect, escaped)
    }

    // Destination expansion completes before the reduction worklists become
    // live. Keep their fixed native frames independent as well.
    fn reduce_expanded(
        &mut self,
        g: &Payloads,
        results: &[Id],
        effect: &mut Effect,
        escaped: Vec<Id>,
    ) -> Id {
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
        // The canonical scalar has no storage or dependencies. Its arena
        // identity is already known, so do not schedule and intern it again
        // for every body in a forwarding chain.
        if matches!(nodes.get(PLAIN), Some(Node::Plain)) {
            mapped[PLAIN] = PLAIN;
            seen[PLAIN] = true;
        }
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
    pub(super) fn parameter_path(&self, mut id: Id) -> Option<(usize, Vec<Role>)> {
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
    pub(super) fn write(
        &self,
        e: &mut Effect,
        target: Id,
        value: Id,
        field: &str,
        span: Span,
        role: &Role,
    ) {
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
                                witness: Some(span),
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
                Node::Acquired => {
                    e.unbounded_store = true;
                }
                Node::External => {
                    // Formal publication keeps its conditional storage
                    // contract below. An independent write instead needs an
                    // unconditional external-operation witness.
                    if self.summaries[value].parameters.is_empty()
                        && !matches!(role, Role::Field(_))
                    {
                        if !e.external_write {
                            e.write = Some((field.to_owned(), span));
                        }
                        e.external_write = true;
                        e.written_inputs = None;
                    }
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
            for &input in &desc.parameters {
                e.stored_witnesses.entry(input).or_insert(span);
            }
            e.unknown |= !desc.complete;
        }
    }

    pub(super) fn describe(&self, root: Id, effect: &mut Effect) {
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

// Finish cloning before entering destination or return propagation. Keep
// the optional expanded body off their fixed native frames.
fn clone_payloads(g: &Payloads) -> Box<Payloads> {
    Box::new(g.clone())
}
