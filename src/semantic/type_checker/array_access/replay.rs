//! Instantiate ordered field operations once per lexical invocation.
//! Parameters and captured values come from the caller. Only a local
//! allocation receives a new site, shared by all of this frame's outputs.
use super::*;
use crate::semantic::array_method_effects::returns::{Plan, Step};
use crate::semantic::array_method_effects::storage::{Commit, Flow};

#[cfg(test)]
thread_local! {
    pub(super) static REPLAY_REGISTRATIONS:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
    pub(super) static REPLAY_NODES:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
    pub(super) static REPLAY_WRITES:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
}

// A key names the incoming instruction in the defining program. In
// particular it contains neither the sender row nor the actual arguments.
type Site = (usize, usize, usize);
// Pure result components use a binder at the receiving edge. Keep just
// the reachable definition IDs. A component used by a write or opaque
// operation must stay in the common result/installation namespace.
struct Output(Vec<usize>);
impl Output {
    fn for_body(plan: &Plan, i: usize) -> Self {
        let body = &plan.bodies[i];
        if !body.closures.is_empty()
            || !body.alternatives.is_empty()
            || body.steps.iter().any(|s| match s {
                Step::Write(..) | Step::Invoke(..) => true,
                Step::Eval(v) => matches!(body.nodes[*v], Term::Call(..)),
                _ => false,
            })
        {
            return Self(Vec::new());
        }
        Self::collect(&body.nodes, &body.exits)
    }
    // A straight-line result with no executable transfer needs only its
    // subscriber binder and possible unwind. It owns no shared execution row.
    fn leaf(plan: &Plan, i: usize) -> Option<(Self, bool)> {
        let output = Self::for_body(plan, i);
        if output.0.is_empty() {
            return None;
        }
        let mut panic = false;
        for step in &plan.bodies[i].steps {
            match step {
                Step::Control(Boundary::Panic) => panic = true,
                Step::Eval(_) => (),
                Step::Exit(_) => break,
                _ => return None,
            }
        }
        Some((output, panic))
    }
    fn collect(nodes: &[Term], exits: &[usize]) -> Self {
        let mut todo: Vec<_> = exits.iter().map(|&v| (v, false)).collect();
        let mut order = Vec::new();
        let mut seen = HashSet::new();
        while let Some((i, ready)) = todo.pop() {
            if ready {
                order.push(i);
                continue;
            }
            if !seen.insert(i) {
                continue;
            }
            todo.push((i, true));
            match &nodes[i] {
                Term::Parameter(_) | Term::Plain | Term::Named(_) => {}
                Term::Select(base, _) => todo.push((*base, false)),
                Term::Site(_, slots) => todo.extend(slots.iter().map(|s| (s.1, false))),
                Term::Join(v) => todo.extend(v.iter().map(|&v| (v, false))),
                _ => return Self(Vec::new()),
            }
        }
        Self(order)
    }
    // A callable is only a plain value in the storage term table.
    // Reconstructing it without its environment would drop captures.
    fn contains_closure(&self, plan: &Plan, id: usize) -> bool {
        let body = &plan.bodies[id];
        if body.closures.is_empty() {
            return false;
        }
        let bindings: HashSet<_> = body.closures.iter().map(|c| c.value).collect();
        self.0.iter().any(|v| bindings.contains(v))
    }
    fn bind(
        &self,
        access: &mut Access,
        nodes: &[Term],
        exits: &[usize],
        args: &[ExprId],
        result: ExprId,
    ) {
        let ids = self.instantiate(access, nodes, args);
        for exit in exits {
            access.alias(ids[exit], result);
        }
    }
    fn instantiate(
        &self,
        access: &mut Access,
        nodes: &[Term],
        args: &[ExprId],
    ) -> HashMap<usize, ExprId> {
        let mut ids = HashMap::with_capacity(self.0.len());
        for &i in &self.0 {
            let id = match nodes[i] {
                Term::Parameter(slot) if slot < args.len() => args[slot],
                _ => ExprId::fresh(),
            };
            ids.insert(i, id);
        }
        for &i in &self.0 {
            match &nodes[i] {
                Term::Named(span) => access.target(ids[&i], Callback::Named(*span)),
                Term::Site(many, slots) => {
                    let v = access.node(Key::Value(ids[&i]));
                    access.nodes[v].site = true;
                    access.nodes[v].repeated |= *many;
                    for (role, child) in slots {
                        access.store_role(ids[child], ids[&i], role.clone());
                    }
                }
                Term::Select(base, role) => access.select(ids[base], ids[&i], role.clone()),
                Term::Join(v) => {
                    for from in v {
                        access.alias(ids[from], ids[&i]);
                    }
                }
                _ => {}
            }
        }
        #[cfg(test)]
        REPLAY_NODES.set(REPLAY_NODES.get() + ids.len());
        ids
    }
}

// Each destination has its own normal definitions. Keep child calls as
// row edges. Incoming slots are additional operands evaluated at the
// call, so a saved read never observes a later installation.
struct FieldOutput {
    target: usize,
    role: Role,
    value: usize,
    incoming: bool,
}
struct Setter {
    nodes: Vec<Term>,
    fields: Vec<FieldOutput>,
    entries: Vec<(usize, Role, usize)>,
    // Each child has one result port per destination, even though its
    // source-level return is void.
    calls: HashMap<usize, (usize, usize)>,
    operands: Output,
}
type Reads = HashMap<(usize, Role), Vec<(usize, usize)>>;

fn port(nodes: &mut Vec<Term>) -> usize {
    nodes.push(Term::Join(Vec::new()));
    nodes.len() - 1
}
fn feed(nodes: &mut [Term], value: usize, to: usize) {
    let Term::Join(inputs) = &mut nodes[to] else {
        unreachable!()
    };
    inputs.push(value);
}

fn versions(
    flow: &Flow,
    nodes: &mut Vec<Term>,
    commits: &[Commit],
    reads: &[(usize, usize)],
    initial: usize,
) {
    for &(_, v) in reads {
        nodes[v] = Term::Join(Vec::new());
    }
    for (from, to) in flow.read_versions(flow.at[1], commits, reads, initial, || port(nodes)) {
        feed(nodes, from, to);
    }
}

impl Setter {
    fn collect(plan: &Plan, id: usize, known: &HashMap<usize, Self>) -> Option<Self> {
        let body = &plan.bodies[id];
        if !body.alternatives.is_empty()
            || !body.closures.is_empty()
            || body
                .exits
                .iter()
                .any(|&v| !matches!(&body.nodes[v],Term::Join(arms) if arms.is_empty()))
        {
            return None;
        }
        let mut groups = HashMap::<(usize, Role), Vec<Commit>>::new();
        let mut reads = Reads::new();
        let mut nodes = body.nodes.clone();
        let mut calls = HashMap::new();
        let mut call_inputs = HashMap::new();
        for (point, step) in body.steps.iter().enumerate() {
            let point = point + 1;
            let mut commit = |dst: usize, role: &Role, value, weak| {
                let Term::Parameter(target) = body.nodes[dst] else {
                    return None;
                };
                groups
                    .entry((target, role.clone()))
                    .or_default()
                    .push(Commit { point, value, weak });
                Some(())
            };
            match step {
                Step::Write(dst, role @ Role::Field(_), v, _) => commit(*dst, role, *v, false)?,
                Step::Eval(v) => match &body.nodes[*v] {
                    Term::Select(base, role) if matches!(body.nodes[*base], Term::Parameter(_)) => {
                        let Term::Parameter(p) = body.nodes[*base] else {
                            unreachable!()
                        };
                        reads
                            .entry((p, role.clone()))
                            .or_default()
                            .push((point, *v));
                    }
                    Term::Call(f, args) => {
                        let child = known.get(f)?;
                        let mut bindings = args.clone();
                        for (target, role, _) in &child.entries {
                            let base = *args.get(*target)?;
                            let Term::Parameter(p) = body.nodes[base] else {
                                return None;
                            };
                            let input = nodes.len();
                            nodes.push(Term::Select(base, role.clone()));
                            reads
                                .entry((p, role.clone()))
                                .or_default()
                                .push((point, input));
                            bindings.push(input);
                        }
                        call_inputs.insert(*v, bindings);
                        for (index, field) in child.fields.iter().enumerate() {
                            let value = port(&mut nodes);
                            calls.insert(value, (*v, index));
                            commit(*args.get(field.target)?, &field.role, value, field.incoming)?;
                        }
                    }
                    _ => {}
                },
                Step::Control(_) | Step::Exit(_) | Step::CallEdge(_) | Step::Writable(_) => {}
                _ => return None,
            }
        }
        if groups.is_empty() {
            return None;
        }
        let flow = body.normal_flow();
        let outputs =
            flow.normal_definitions(flow.at[1], flow.at[body.steps.len() + 2], groups.values());
        let mut entries = Vec::new();
        let mut fields = Vec::new();
        for (((target, role), commits), (values, incoming)) in groups.into_iter().zip(outputs) {
            if let Some(uses) = reads.get(&(target, role.clone())) {
                let initial = port(&mut nodes);
                entries.push((target, role.clone(), initial));
                versions(&flow, &mut nodes, &commits, uses, initial);
            }
            if !values.is_empty() {
                let value = nodes.len();
                nodes.push(Term::Join(values));
                fields.push(FieldOutput {
                    target,
                    role,
                    value,
                    incoming,
                });
            }
        }
        // Mark only child results whose definitions survive. The arguments
        // are dependencies for liveness, not aliases of the returned value.
        for (&out, &(call, _)) in &calls {
            nodes[out] = Term::Join(vec![call]);
        }
        for (call, args) in call_inputs {
            nodes[call] = Term::Join(args);
        }
        let operands = Output::collect(&nodes, &fields.iter().map(|f| f.value).collect::<Vec<_>>());
        if operands.0.is_empty() {
            return None;
        }
        for &id in &operands.0 {
            if let Term::Call(f, _) = body.nodes.get(id).unwrap_or(&Term::Plain) {
                let Term::Join(args) = std::mem::replace(&mut nodes[id], Term::Plain) else {
                    return None;
                };
                nodes[id] = Term::Call(*f, args);
            }
        }
        Some(Self {
            nodes,
            fields,
            entries,
            calls,
            operands,
        })
    }
}

// Instantiate a row once in this private subscription. Allocate all IDs
// before connecting edges so loop phis and forward references are valid.
fn bind_setter(
    setters: &HashMap<usize, Setter>,
    root: usize,
    args: &[usize],
    nodes: &mut Vec<Term>,
    reads: &mut Reads,
    point: usize,
    external: &HashSet<usize>,
) -> Option<Vec<usize>> {
    struct Row {
        inputs: Vec<usize>,
        outputs: Vec<usize>,
    }
    let setter = &setters[&root];
    let mut inputs = args.to_vec();
    for (target, role, _) in &setter.entries {
        let value = port(nodes);
        reads
            .entry((*args.get(*target)?, role.clone()))
            .or_default()
            .push((point, value));
        inputs.push(value);
    }
    let mut rows = HashMap::from([(
        root,
        Row {
            inputs,
            outputs: setter.fields.iter().map(|_| port(nodes)).collect(),
        },
    )]);
    let mut pending = vec![root];
    let mut private = HashSet::new();
    for field in &setter.fields {
        private.insert(*args.get(field.target)?);
    }
    while let Some(i) = pending.pop() {
        let row = &setters[&i];
        let source = &row.nodes;
        let mut ids = HashMap::new();
        let args = &rows[&i].inputs;
        let arity = args.len() - row.entries.len();
        for ((_, _, id), input) in row.entries.iter().zip(&args[arity..]) {
            ids.insert(*id, *input);
        }
        for &id in &row.operands.0 {
            if let Term::Parameter(p) = source[id] {
                ids.insert(id, *args.get(p)?);
            } else {
                ids.entry(id).or_insert_with(|| port(nodes));
            }
        }
        for &id in &row.operands.0 {
            let to = ids[&id];
            if let Some(&(call, index)) = row.calls.get(&id) {
                let Term::Call(child, bindings) = &source[call] else {
                    unreachable!()
                };
                let child_row = rows.entry(*child).or_insert_with(|| {
                    pending.push(*child);
                    Row {
                        inputs: bindings.iter().map(|_| port(nodes)).collect(),
                        outputs: setters[child].fields.iter().map(|_| port(nodes)).collect(),
                    }
                });
                feed(nodes, child_row.outputs[index], to);
                continue;
            }
            match &source[id] {
                Term::Parameter(_) | Term::Call(..) => continue,
                Term::Select(base, _) => {
                    let from = ids[base];
                    if private.contains(&from)
                        || (i == root
                            && !matches!(nodes[from], Term::Parameter(_))
                            && !external.contains(&from)
                            && !matches!(source[*base], Term::Select(..)))
                    {
                        return None;
                    }
                }
                Term::Join(v) if v.is_empty() => continue,
                _ => {}
            }
            nodes[to] = source[id].map(|v| ids[&v]);
        }
        for &id in &row.operands.0 {
            if let Term::Call(child, bindings) = &source[id] {
                let child_row = rows.get(child)?;
                for (&arg, &input) in bindings.iter().zip(&child_row.inputs) {
                    if private.contains(&ids[&arg]) {
                        private.insert(input);
                    }
                    feed(nodes, ids[&arg], input);
                }
            }
        }
        for (field, &out) in row.fields.iter().zip(&rows[&i].outputs) {
            feed(nodes, ids[&field.value], out);
        }
    }
    Some(rows.remove(&root)?.outputs)
}

// Resolve local holders by inclusion, including stores through aliases.
// An opaque origin can never certify a single private destination.
fn local_storage(nodes: &[Term], steps: &[Step]) -> Storage {
    let mut graph = Storage::new(nodes.len());
    let mut opaque = Vec::new();
    for (v, node) in nodes.iter().enumerate() {
        match node {
            Term::Site(_, slots) => {
                graph.site(v);
                for (role, child) in slots {
                    graph.store(v, role.clone(), *child);
                }
            }
            Term::Select(base, role) => graph.load(*base, role.clone(), v),
            Term::Join(arms) => {
                for &child in arms {
                    graph.copy(child, v);
                }
            }
            Term::Plain => (),
            _ => opaque.push(v),
        }
    }
    for step in steps {
        if let Step::Write(dst, role, value, _) = step {
            graph.store(*dst, role.clone(), *value);
        }
    }
    graph.resolve(opaque.into_iter());
    graph
}

// The executable row remains responsible for checks and unwinding.
// Only private storage can be reconstructed from its normal definitions.
// Preserve weak collection writes and the initializer on uncovered paths.
fn private_slots(
    plan: &Plan,
    id: usize,
    nodes: &mut Vec<Term>,
    setters: &HashMap<usize, Setter>,
) -> Option<HashSet<usize>> {
    let body = &plan.bodies[id];
    let mut writes = HashMap::<usize, HashMap<Role, Vec<Commit>>>::new();
    let mut reads = Reads::new();
    let mut external = HashSet::new();
    let mut storage = None;
    let mut delegated = false;
    for (point, step) in body.steps.iter().enumerate() {
        let point = point + 1;
        let mut store = |dst, role: Role, value, weak, delegated| {
            if !matches!(
                role,
                Role::Field(_) | Role::Element | Role::Key | Role::Value
            ) {
                return None;
            }
            let site = if matches!(body.nodes[dst], Term::Site(false, _)) {
                dst
            } else {
                if matches!(body.nodes[dst], Term::Parameter(_)) || delegated {
                    return None;
                }
                let graph = storage.get_or_insert_with(|| local_storage(&body.nodes, &body.steps));
                let [site] = graph.sites(dst) else {
                    return None;
                };
                if graph.incomplete(dst) || !matches!(body.nodes[*site], Term::Site(false, _)) {
                    return None;
                }
                *site
            };
            writes
                .entry(site)
                .or_default()
                .entry(role)
                .or_default()
                .push(Commit { point, value, weak });
            Some(())
        };
        match step {
            Step::Write(dst, role, v, _) => store(
                *dst,
                role.clone(),
                *v,
                !matches!(role, Role::Field(_)),
                delegated,
            )?,
            Step::Eval(v) => match &body.nodes[*v] {
                Term::Select(base, role) => {
                    if matches!(nodes[*base], Term::Parameter(_)) || external.contains(base) {
                        external.insert(*v);
                    } else {
                        reads
                            .entry((*base, role.clone()))
                            .or_default()
                            .push((point, *v));
                    }
                }
                Term::Call(f, args) if setters.contains_key(f) => {
                    let values =
                        bind_setter(setters, *f, args, nodes, &mut reads, point, &external)?;
                    nodes[*v] = Term::Plain;
                    delegated = true;
                    for (field, value) in setters[f].fields.iter().zip(values) {
                        store(
                            *args.get(field.target)?,
                            field.role.clone(),
                            value,
                            field.incoming,
                            true,
                        )?;
                    }
                }
                _ => {}
            },
            Step::Control(_) | Step::Exit(_) | Step::CallEdge(_) | Step::Writable(_) => {}
            _ => return None,
        }
    }
    let mut initialized = HashSet::new();
    if writes.is_empty() {
        return Some(initialized);
    }
    let flow = body.normal_flow();
    let mut last = HashMap::new();
    for fields in writes.values() {
        for (role, commits) in fields {
            let point = commits.last()?.point;
            let saved = last.entry(role).or_insert(point);
            *saved = (*saved).max(point);
        }
    }
    for ((base, role), uses) in &reads {
        if !matches!(nodes[*base], Term::Site(false, _))
            && (matches!(role, Role::Any | Role::All)
                || last.get(role).is_some_and(|p| *p > uses[0].0))
        {
            return None;
        }
    }
    let mut outputs = flow
        .normal_definitions(
            flow.at[1],
            flow.at[body.steps.len() + 2],
            writes.values().flat_map(|fields| fields.values()),
        )
        .into_iter();
    for (site, fields) in &writes {
        let site = *site;
        let Term::Site(_, slots) = &mut nodes[site] else {
            unreachable!()
        };
        let mut slots = std::mem::take(slots);
        let mut index: HashMap<_, _> = slots
            .iter()
            .enumerate()
            .map(|(i, (role, _))| (role.clone(), i))
            .collect();
        for role in fields.keys() {
            let role = role.clone();
            let (mut values, entry) = outputs.next().expect("field output");
            if matches!(role, Role::Field(_))
                && let Some(uses) = reads.get(&(site, role.clone()))
            {
                let initial = if let Some(&k) = index.get(&role) {
                    slots[k].1
                } else {
                    port(nodes)
                };
                versions(&flow, nodes, &fields[&role], uses, initial);
            }
            if values.is_empty() {
                continue;
            }
            if matches!(role, Role::Field(_)) {
                initialized.insert(site);
            }
            let pos = index.remove(&role);
            if entry && let Some(k) = pos {
                values.push(slots[k].1);
            }
            let value = if let [only] = values.as_slice() {
                *only
            } else {
                nodes.push(Term::Join(values));
                nodes.len() - 1
            };
            if let Some(k) = pos {
                slots[k].1 = value;
            } else {
                slots.push((role, value));
            }
        }
        nodes[site] = Term::Site(false, slots);
    }
    Some(initialized)
}

// Bind a pure selector to the caller's operand IDs. The inclusion
// fallback can use all selections, whereas a normal return template
// must respect the evaluation time of each selected slot.
fn selector(
    plan: &Plan,
    f: usize,
    args: &[usize],
    nodes: &mut Vec<Term>,
    modified: impl Fn(&Role) -> bool,
) -> Option<Term> {
    let callee = &plan.bodies[f];
    let [exit] = callee.exits.as_slice() else {
        return None;
    };
    let mut mapped = HashMap::<usize, usize>::new();
    for n in Output::for_body(plan, f).0 {
        let value = match &callee.nodes[n] {
            Term::Parameter(p) => *args.get(*p)?,
            Term::Select(base, role) => {
                let base = *mapped.get(base)?;
                if !matches!(nodes[base], Term::Parameter(_)) && modified(role) {
                    return None;
                }
                nodes.push(Term::Select(base, role.clone()));
                nodes.len() - 1
            }
            _ => return None,
        };
        mapped.insert(n, value);
    }
    Some(Term::Join(vec![*mapped.get(exit)?]))
}

// A private initialization is an output relation. Its
// checks still execute in the lexical row, but a subscriber owns the
// selected allocation and all its installed fields together.
struct Factory {
    nodes: Vec<Term>,
    exits: Vec<usize>,
    output: Output,
}

impl Factory {
    fn collect(plan: &Plan, id: usize, setters: &HashMap<usize, Setter>) -> Option<Self> {
        let body = &plan.bodies[id];
        if body.exits.is_empty()
            || !body.alternatives.is_empty()
            || !body.nodes.iter().any(|v| matches!(v, Term::Site(false, _)))
        {
            return None;
        }
        // A cleanup can update the selected object's fields without
        // changing the slot that supplied that object. Only a later
        // write of the selected role can invalidate an evaluated read.
        let mut last_write = HashMap::new();
        for (point, step) in body.steps.iter().enumerate() {
            let role = match step {
                Step::Write(_, role, ..) => role,
                Step::Eval(v)
                    if let Term::Call(f, _) = body.nodes[*v]
                        && let Some(setter) = setters.get(&f) =>
                {
                    for field in &setter.fields {
                        last_write.insert(&field.role, point);
                    }
                    continue;
                }
                _ => continue,
            };
            last_write.insert(role, point);
        }
        if last_write.is_empty()
            && body
                .exits
                .iter()
                .all(|&v| matches!(body.nodes[v], Term::Site(..)))
        {
            return None;
        }
        let mut nodes = body.nodes.clone();
        let initialized = private_slots(plan, id, &mut nodes, setters)?;
        for (point, step) in body.steps.iter().enumerate() {
            // Substitute pure selectors before selecting from a
            // temporary. Never replay an effectful call as a read.
            if let Step::Eval(v) = step
                && let Term::Call(f, args) = &body.nodes[*v]
                && !setters.contains_key(f)
            {
                nodes[*v] = selector(plan, *f, args, &mut nodes, |role| {
                    last_write.get(role).is_some_and(|&last| last > point)
                })?;
            }
        }
        let exits = body.exits.clone();
        let output = Output::collect(&nodes, &exits);
        if output.0.is_empty() || output.contains_closure(plan, id) {
            return None;
        }
        // Follow every possible selection, including joins and stored
        // values. Keep the entire selected graph for binding so aliases
        // within one result refer to the same instances.
        let graph = local_storage(&nodes, &[]);
        if !exits.iter().any(|&v| {
            graph
                .sites(v)
                .iter()
                .any(|site| initialized.is_empty() || initialized.contains(site))
        }) {
            return None;
        }
        Some(Self {
            nodes,
            exits,
            output,
        })
    }
}

// A getter whose outputs are unions of input selections distributes
// over its input columns. A child call is an edge, never a copy of
// the child's selection paths. Keep this proof independent of whether
// any concrete allocation of a receiver is known.
struct Getter {
    extended: Option<Vec<Term>>,
    operands: Output,
    calls: Vec<usize>,
    results: Vec<usize>,
    projected: bool,
}

impl Getter {
    fn collect(
        plan: &Plan,
        id: usize,
        known: &HashMap<usize, Self>,
        setters: &HashMap<usize, Setter>,
    ) -> Option<Self> {
        let body = &plan.bodies[id];
        if body.exits.is_empty() || !body.alternatives.is_empty() {
            return None;
        }
        for step in &body.steps {
            if let Step::Eval(v) = step
                && let Term::Call(f, _) = body.nodes[*v]
                && !setters.contains_key(&f)
                && !known.contains_key(&f)
            {
                return None;
            }
        }
        let mut nodes = body.nodes.clone();
        private_slots(plan, id, &mut nodes, setters)?;
        let mut pending = body.exits.clone();
        let mut seen = HashSet::new();
        let mut results = Vec::new();
        let mut calls = Vec::new();
        let mut inputs = Vec::new();
        let mut projected = false;
        while let Some(v) = pending.pop() {
            if !seen.insert(v) {
                continue;
            }
            match &nodes[v] {
                Term::Join(arms) => pending.extend(arms),
                Term::Select(base, role) if matches!(nodes[*base], Term::Site(false, _)) => {
                    let Term::Site(_, slots) = &nodes[*base] else {
                        unreachable!()
                    };
                    pending.push(slots.iter().find(|(r, _)| r == role)?.1);
                }
                Term::Call(child, args) => {
                    let getter = known.get(child)?;
                    projected |= getter.projected
                        || args
                            .iter()
                            .any(|&arg| matches!(nodes[arg], Term::Select(..)));
                    if args.iter().any(|&v| matches!(nodes[v], Term::Site(..))) {
                        return None;
                    }
                    calls.push(v);
                    inputs.extend(args);
                }
                Term::Parameter(_) | Term::Select(..) | Term::Site(..) => {
                    projected |= matches!(nodes[v], Term::Site(..));
                    inputs.push(v);
                    results.push(v);
                }
                _ => return None,
            }
        }
        let operands = Output::collect(&nodes, &inputs);
        if operands.0.is_empty() || operands.contains_closure(plan, id) {
            return None;
        }
        Some(Self {
            // Delegated reads can introduce new terms, and private
            // installations can change the contents of existing sites.
            extended: operands
                .0
                .iter()
                .any(|&v| v >= body.nodes.len() || matches!(nodes[v], Term::Site(..)))
                .then_some(nodes),
            operands,
            calls,
            results,
            projected,
        })
    }
}

// Every incoming edge contributes to the same final union, so each
// callee needs one set of parameter ports within this subscription.
// Distinct consumers receive distinct ports and reaching memory.
fn bind_getter(
    getters: &HashMap<usize, Getter>,
    plan: &Plan,
    access: &mut Access,
    root: usize,
    args: &[ExprId],
    result: ExprId,
) {
    let mut rows = HashMap::from([(root, args.to_vec())]);
    let mut pending = vec![root];
    while let Some(i) = pending.pop() {
        let row = &getters[&i];
        let nodes = row.extended.as_ref().unwrap_or(&plan.bodies[i].nodes);
        let ids = row.operands.instantiate(access, nodes, &rows[&i]);
        for exit in &row.results {
            access.alias(ids[exit], result);
        }
        for &v in &row.calls {
            let Term::Call(child, inputs) = &nodes[v] else {
                unreachable!()
            };
            let ports = rows.entry(*child).or_insert_with(|| {
                pending.push(*child);
                inputs.iter().map(|_| ExprId::fresh()).collect()
            });
            for (input, &port) in inputs.iter().zip(ports.iter()) {
                access.alias(ids[input], port);
            }
        }
    }
}

// Associate each input of the shared allocation template with the
// formals reaching it on normal exits. Composition unions columns,
// never enumerating the permutations along paths through a diamond.
struct Forward {
    leaf: usize,
    columns: Vec<Vec<usize>>,
}

#[derive(Default)]
struct Factories {
    // Identical formal columns in a forwarding body need just one
    // executable row. Each use still gets its own returned allocation.
    equivalent: HashMap<Site, Site>,
    observed: HashSet<Site>,
    // Result-less reads have no installation graph. Their unwind edge
    // still belongs at each original call, after argument evaluation.
    readers: HashMap<usize, bool>,
    results: HashMap<usize, (Output, bool)>,
    getters: HashMap<usize, Getter>,
    leaves: HashMap<usize, Factory>,
    outputs: HashMap<usize, Forward>,
}

impl Factories {
    fn collect(plan: &Plan, seen: &HashSet<usize>, incoming: &HashMap<usize, Vec<usize>>) -> Self {
        let mut result = Self::default();
        let mut todo = Vec::new();
        let mut setters = HashMap::new();
        // Only a closed, acyclic family of private readers qualifies.
        // Wait for every child before admitting its parent.
        let mut remaining = HashMap::<usize, usize>::new();
        for &owner in incoming.values().flatten() {
            *remaining.entry(owner).or_default() += 1;
        }
        let mut ready: Vec<_> = seen
            .iter()
            .filter(|i| !remaining.contains_key(i))
            .copied()
            .collect();
        while let Some(i) = ready.pop() {
            if let Some(factory) = Factory::collect(plan, i, &setters) {
                let mut columns = Vec::new();
                for &n in &factory.output.0 {
                    if let Term::Parameter(slot) = factory.nodes[n] {
                        if columns.len() <= slot {
                            columns.resize_with(slot + 1, Vec::new);
                        }
                        columns[slot] = vec![slot];
                    }
                }
                result.leaves.insert(i, factory);
                result.outputs.insert(i, Forward { leaf: i, columns });
                todo.push(i);
            } else if let Some(setter) = Setter::collect(plan, i, &setters) {
                setters.insert(i, setter);
            } else if let Some(getter) = Getter::collect(plan, i, &result.getters, &setters) {
                result.getters.insert(i, getter);
            }
            for parent in incoming.get(&i).into_iter().flatten() {
                let n = remaining.get_mut(parent).expect("incoming edge");
                *n -= 1;
                if *n == 0 {
                    ready.push(*parent);
                }
            }
        }
        let mut count = HashMap::<usize, usize>::new();
        while let Some(child) = todo.pop() {
            for &i in incoming.get(&child).into_iter().flatten() {
                let body = &plan.bodies[i];
                let remaining = count.entry(i).or_insert_with(|| {
                    let calls = body.steps.iter().filter(
                        |s| matches!(s, Step::Eval(v) if matches!(body.nodes[*v],Term::Call(..))),
                    );
                    calls.count() + body.alternatives.len()
                });
                *remaining -= 1;
                if *remaining == 0
                    && let Some(output) = result.forward(plan, i)
                {
                    let mut columns = HashMap::new();
                    for (k, step) in body.steps.iter().enumerate() {
                        if let Step::Eval(v) = step
                            && let Term::Call(f, args) = &body.nodes[*v]
                            && let Some(binding) = args
                                .iter()
                                .map(|&a| match body.nodes[a] {
                                    Term::Parameter(p) => Some(Some(p)),
                                    Term::Plain => Some(None),
                                    _ => None,
                                })
                                .collect::<Option<Vec<_>>>()
                        {
                            let site = (i, k, *f);
                            let first = *columns.entry((*f, binding)).or_insert(site);
                            if first != site {
                                result.equivalent.insert(site, first);
                            }
                        }
                    }
                    result.outputs.insert(i, output);
                    todo.push(i);
                }
            }
        }
        result
    }
    fn forward(&self, plan: &Plan, i: usize) -> Option<Forward> {
        let body = &plan.bodies[i];
        if !body.alternatives.is_empty()
            || !body.closures.is_empty()
            || body
                .steps
                .iter()
                .any(|s| matches!(s, Step::Write(..) | Step::Invoke(..)))
        {
            return None;
        }
        let mut todo = body.exits.clone();
        let mut seen = HashSet::new();
        let mut holders = HashMap::new();
        let mut output = None;
        while let Some(v) = todo.pop() {
            if !seen.insert(v) {
                continue;
            }
            let Term::Call(f, args) = &body.nodes[v] else {
                match &body.nodes[v] {
                    Term::Join(arms) => todo.extend(arms),
                    Term::Select(base, role) => {
                        let Term::Site(false, slots) = &body.nodes[*base] else {
                            return None;
                        };
                        // No intervening writes are possible in a forwarding
                        // frame. Follow all alternatives in the selected slot.
                        let fields = holders.entry(*base).or_insert_with(|| {
                            let mut fields = HashMap::<_, Vec<_>>::new();
                            for (field, child) in slots {
                                fields.entry(field).or_default().push(*child);
                            }
                            fields
                        });
                        todo.extend(fields.get(role)?);
                    }
                    _ => return None,
                }
                continue;
            };
            let inner = self.outputs.get(f)?;
            let out = output.get_or_insert_with(|| Forward {
                leaf: inner.leaf,
                columns: vec![vec![]; inner.columns.len()],
            });
            if inner.leaf != out.leaf {
                return None;
            }
            for (sources, targets) in inner.columns.iter().zip(&mut out.columns) {
                for &src in sources {
                    let Term::Parameter(slot) = body.nodes[*args.get(src)?] else {
                        return None;
                    };
                    targets.push(slot);
                }
            }
        }
        let mut output = output?;
        for sources in &mut output.columns {
            sources.sort_unstable();
            sources.dedup();
        }
        Some(output)
    }
    fn bind(&self, access: &mut Access, i: usize, args: &[ExprId], out: ExprId) {
        let relation = &self.outputs[&i];
        let factory = &self.leaves[&relation.leaf];
        let inputs: Vec<_> = relation
            .columns
            .iter()
            .map(|sources| {
                if let [p] = sources.as_slice() {
                    return args[*p];
                }
                let join = ExprId::fresh();
                for &p in sources {
                    access.alias(args[p], join);
                }
                join
            })
            .collect();
        factory
            .output
            .bind(access, &factory.nodes, &factory.exits, &inputs, out);
    }
}

struct Ports {
    output: Output,
    parameters: Vec<ExprId>,
    result: ExprId,
    row: usize,
}
enum Link {
    Apply(Site, Vec<ExprId>, ExprId, Option<ExprId>),
    Steps(Site, Vec<ExprId>, usize, Option<ExprId>, ExprId),
    Control(Boundary),
}

#[cfg(test)]
thread_local! {
    pub(super) static REACTIVATIONS:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
    pub(super) static TARGET_SOLVES:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
    pub(super) static TARGET_EVENTS:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
    pub(super) static TARGET_LOOKUPS:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
    pub(super) static CALLBACK_PROBES:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
    pub(super) static CALLBACK_ROWS:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
    pub(super) static SERIAL_WRITES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static SUBSCRIPTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static PORT_LAYOUT: std::cell::Cell<(usize,usize,usize,usize)> = const { std::cell::Cell::new((0,0,0,0)) };
    pub(super) static PORT_PEAK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static BINDINGS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// A site installed by executable effects and its return must be bound
// in the same invocation. Mark only calls carrying such a result out of
// the frame. A read of a field consumes the holder locally.
fn exported_sites(
    plan: &Plan,
    bodies: &HashSet<usize>,
    factories: &Factories,
    installations: &mut HashSet<Site>,
) -> HashSet<usize> {
    let mut users = HashMap::<usize, Vec<(usize, Option<usize>)>>::new();
    let mut exports: HashSet<_> = factories.outputs.keys().copied().collect();
    let mut forwarded = HashMap::<usize, HashSet<usize>>::new();
    let mut seen = HashSet::new();
    let mut work = Vec::new();
    let mut parameters = Vec::new();
    let mut environments = HashMap::new();
    let mut invocations = HashMap::new();
    for &id in bodies {
        let body = &plan.bodies[id];
        for c in &body.closures {
            environments.insert((id, c.value), &c.captures);
        }
        for step in &body.steps {
            if let Step::Invoke(f, args, out) = step {
                invocations.insert((id, *out), (*f, args));
            }
        }
        // If a value observation prevents reconstruction, a selected
        // allocation still has to travel with its executable stores.
        if !body.exits.is_empty()
            && !factories.outputs.contains_key(&id)
            && !factories.getters.contains_key(&id)
            && (!body.closures.is_empty()
                || body
                    .nodes
                    .iter()
                    .any(|v| matches!(v, Term::Select(..) | Term::Call(..))))
            && (!body.closures.is_empty() || body.nodes.iter().any(|v| matches!(v, Term::Site(..))))
        {
            let mut expanded = None;
            for step in &body.steps {
                if let Step::Eval(v) = step
                    && let Term::Call(f, args) = &body.nodes[*v]
                    && !plan.bodies[*f].exits.is_empty()
                {
                    let nodes = expanded.get_or_insert_with(|| body.nodes.clone());
                    if let Some(value) = selector(plan, *f, args, nodes, |_| false) {
                        nodes[*v] = value;
                    }
                }
            }
            let nodes = expanded.as_ref().unwrap_or(&body.nodes);
            let mut graph = local_storage(nodes, &body.steps);
            // Symbolic sites let selections carry call and formal origins
            // through any number of holders. Only trace the reachable
            // contents, never all temporaries of the enclosing function.
            for (v, node) in nodes.iter().enumerate() {
                if matches!(node, Term::Call(..) | Term::Parameter(_)) {
                    graph.site(v);
                }
            }
            // A callable carries its entire environment, including other
            // closures. Treat captures as ordinary containment edges so
            // projections, aliases and forwarded actuals see the same sites.
            for c in &body.closures {
                graph.site(c.value);
                for &v in &c.captures {
                    graph.store(c.value, Role::Any, v);
                }
            }
            graph.solve();
            graph.index_contents();
            let mut selected = HashSet::new();
            let mut trail = Vec::new();
            for &exit in &body.exits {
                graph.export(exit, 0, &mut selected, &mut trail);
            }
            work.extend(
                trail
                    .iter()
                    .filter(|&&v| matches!(nodes[v], Term::Call(..) | Term::Parameter(_)))
                    .map(|&v| (id, v)),
            );
            selected.retain(|&v| matches!(nodes[v], Term::Site(..)));
            if !selected.is_empty() {
                let containers = graph.containers(selected);
                let carries = |v: &usize| graph.sites(*v).iter().any(|s| containers.contains(s));
                let captures: HashMap<_, _> =
                    body.closures.iter().map(|c| (c.value, c.body)).collect();
                for (k, step) in body.steps.iter().enumerate() {
                    let child = match step {
                        Step::Write(dst, ..) if carries(dst) => None,
                        Step::Eval(v)
                            if let Term::Call(f, args) = &body.nodes[*v]
                                && args.iter().any(carries) =>
                        {
                            Some(*f)
                        }
                        Step::Invoke(v, args, _) if args.iter().any(carries) || carries(v) => {
                            captures.get(v).copied()
                        }
                        _ => continue,
                    };
                    exports.insert(id);
                    if let Some(child) = child {
                        installations.insert((id, k, child));
                    }
                }
            }
        }
        work.extend(body.exits.iter().map(|&v| (id, v)));
        for &child in &body.alternatives {
            users.entry(child).or_default().push((id, None));
        }
    }
    // Follow an actual only when the corresponding formal can itself
    // be returned. A selector applied to [x] does not export the holder.
    while !work.is_empty() || !parameters.is_empty() {
        while let Some((id, v)) = work.pop() {
            if !seen.insert((id, v)) {
                continue;
            }
            // Unresolved invocations are bound by the ordered dispatcher.
            // Their results may select a captured allocation or an input.
            // Demand an instance only if that result reaches a consumer.
            if let Some((f, args)) = invocations.get(&(id, v)) {
                exports.insert(id);
                work.push((id, *f));
                work.extend(args.iter().map(|&v| (id, v)));
            }
            if let Some(captures) = environments.get(&(id, v)) {
                work.extend(captures.iter().map(|&v| (id, v)));
            }
            match &plan.bodies[id].nodes[v] {
                Term::Select(base, _)
                    if !plan.bodies[id].closures.is_empty()
                        || invocations.contains_key(&(id, *base)) =>
                {
                    work.push((id, *base));
                }
                Term::Site(..) => {
                    exports.insert(id);
                }
                Term::Parameter(i) => parameters.push((id, *i)),
                Term::Join(arms) => work.extend(arms.iter().map(|&arm| (id, arm))),
                Term::Call(child, args) => {
                    users.entry(*child).or_default().push((id, Some(v)));
                    for &i in forwarded.get(child).into_iter().flatten() {
                        if let Some(&arg) = args.get(i) {
                            work.push((id, arg));
                        }
                    }
                }
                _ => {}
            }
        }
        while let Some((id, i)) = parameters.pop() {
            if !forwarded.entry(id).or_default().insert(i) {
                continue;
            }
            for &(user, call) in users.get(&id).into_iter().flatten() {
                if let Some(v) = call {
                    if let Term::Call(_, args) = &plan.bodies[user].nodes[v]
                        && let Some(&arg) = args.get(i)
                    {
                        work.push((user, arg));
                    }
                } else {
                    parameters.push((user, i));
                }
            }
        }
    }
    let mut work: Vec<_> = exports.iter().copied().collect();
    while let Some(id) = work.pop() {
        for &(user, _) in users.get(&id).into_iter().flatten() {
            if exports.insert(user) {
                work.push(user);
            }
        }
    }
    exports
}

// A writer may return a fresh object at every level while every caller
// discards it. Only a result with a consumer needs a separate namespace.
// Propagate this demand along the actual expanded edges, leaving other
// writer calls on their shared ports.
fn instance_edges(
    plan: &Plan,
    shared: &mut HashSet<usize>,
    exports: &HashSet<usize>,
    writers: &HashSet<usize>,
    observed: &mut HashSet<Site>,
) -> HashSet<Site> {
    let mut edges = HashSet::new();
    if exports.is_empty() {
        return edges;
    }
    let mut pending: Vec<_> = shared.iter().copied().collect();
    if !shared.contains(&plan.root) {
        pending.push(plan.root);
    }
    while let Some(id) = pending.pop() {
        let body = &plan.bodies[id];
        let mut bind = |k, child| {
            if exports.contains(&child) {
                edges.insert((id, k, child));
                if shared.insert(child) {
                    pending.push(child);
                }
            }
        };
        for (k, &target) in body.alternatives.iter().enumerate() {
            bind(k, target);
        }
        if !body.steps.iter().any(|step| match step {
            Step::Eval(v) => {
                matches!(body.nodes[*v],Term::Call(child,_) if exports.contains(&child))
            }
            _ => false,
        }) {
            continue;
        }
        let used = body.live_storage(false, |f| writers.contains(&f));
        let mut observed_uses = None;
        for (k, step) in body.steps.iter().enumerate() {
            if let Step::Eval(v) = step
                && let Term::Call(child, _) = body.nodes[*v]
                && exports.contains(&child)
            {
                if !used.contains(v) {
                    if !observed_uses.get_or_insert_with(|| body.result_uses(&body.steps))[*v] {
                        continue;
                    }
                    observed.insert((id, k, child));
                }
                bind(k, child);
            }
        }
    }
    edges
}

fn exclusive_edges(plan: &Plan, instances: &HashSet<Site>) -> HashSet<(usize, usize)> {
    let forwarders: HashSet<_> = instances.iter().map(|s| s.0).collect();
    forwarders
        .into_iter()
        .flat_map(|i| {
            plan.bodies[i]
                .exclusive_returns()
                .into_iter()
                .map(move |k| (i, k))
        })
        .collect()
}

// Count lexical predecessors, not paths. A single sender needs no
// intermediate port: bind its operands directly, as for the root.
fn shared_bodies(plan: &Plan) -> (HashSet<usize>, HashSet<Site>, Factories) {
    let mut seen = HashSet::new();
    let mut shared = HashSet::new();
    let mut pending = vec![plan.root];
    while let Some(i) = pending.pop() {
        if !seen.insert(i) {
            shared.insert(i);
            continue;
        }
        let p = &plan.bodies[i];
        pending.extend(&p.alternatives);
        for step in &p.steps {
            if let Step::Eval(id) = step
                && let Term::Call(target, _) = p.nodes[*id]
            {
                pending.push(target);
            }
        }
    }
    if shared.is_empty() {
        return (shared, HashSet::new(), Factories::default());
    }
    // A straight-line writer segment can be bound directly to its
    // subscriber when its children are terminal transfers. Fuse just this
    // last edge: neither recursive expansion nor copying a shared suffix
    // is required. Keep independent receiver bindings for leaf setters.
    let mut writers = HashSet::new();
    let mut incoming = HashMap::<usize, Vec<usize>>::new();
    for &i in &seen {
        let p = &plan.bodies[i];
        for step in &p.steps {
            if matches!(step, Step::Write(..) | Step::Invoke(..)) {
                writers.insert(i);
            }
            if let Step::Eval(id) = step
                && let Term::Call(f, _) = p.nodes[*id]
            {
                incoming.entry(f).or_default().push(i);
            }
        }
        for &f in &p.alternatives {
            incoming.entry(f).or_default().push(i);
        }
    }
    let callers: HashSet<_> = incoming.values().flatten().copied().collect();
    let mut todo: Vec<_> = writers.iter().copied().collect();
    let mut nested = HashMap::<usize, usize>::new();
    while let Some(f) = todo.pop() {
        if let Some(callers) = incoming.get(&f) {
            for &caller in callers {
                *nested.entry(caller).or_default() += 1;
                if writers.insert(caller) {
                    todo.push(caller);
                }
            }
        }
    }
    let mut fused = HashSet::new();
    for &i in &shared {
        let p = &plan.bodies[i];
        if !p.alternatives.is_empty() {
            continue;
        }
        let mut depth = 0;
        if nested.get(&i).copied().unwrap_or_default() > 1
            && p.steps.iter().any(|step| {
                match step {
                    Step::Control(Boundary::Fork) => depth += 1,
                    Step::Control(Boundary::Join | Boundary::Discard) => depth -= 1,
                    Step::Eval(id)
                        if depth > 0
                            && matches!(p.nodes[*id],Term::Call(f,_) if writers.contains(&f)) =>
                    {
                        return true;
                    }
                    _ => {}
                }
                false
            })
        {
            continue;
        }
        // A fresh wrapper around a terminal producer already needs the
        // producer's allocation binders on each incoming edge. Instantiate
        // those directly, without a second, shared set of unused sites.
        let factory = !writers.contains(&i)
            && p.exits
                .iter()
                .any(|&id| matches!(p.nodes[id], Term::Site(..)));
        if !factory && !nested.contains_key(&i) {
            continue;
        }
        let mut children = p.steps.iter().filter_map(|step| match step {
            Step::Eval(id) => match p.nodes[*id] {
                Term::Call(f, _) => Some(f),
                _ => None,
            },
            _ => None,
        });
        if children.all(|f| {
            if factory {
                !callers.contains(&f)
            } else {
                !nested.contains_key(&f)
            }
        }) {
            fused.insert(i);
        }
    }
    // Apply the cut simultaneously. A callee boundary takes precedence
    // over fusion if the two rules meet.
    shared.retain(|i| !fused.contains(i));
    for (&target, owners) in &incoming {
        if owners.iter().any(|owner| fused.contains(owner)) {
            shared.insert(target);
        }
    }
    let mut factories = Factories::collect(plan, &seen, &incoming);
    for &i in &seen {
        if let Some(panic) = plan.bodies[i].leaf_observation() {
            factories.readers.insert(i, panic);
        }
        if let Some(result) = Output::leaf(plan, i) {
            factories.results.insert(i, result);
        }
    }
    // A single caller can still send the same binding down several
    // arms. Give that entry body ports too, or it copies the entire
    // next level once per arm before reaching the shared subgraph.
    shared.extend(factories.equivalent.keys().map(|&(owner, _, _)| owner));
    let mut installations = HashSet::new();
    let mut exports = exported_sites(plan, &seen, &factories, &mut installations);
    // A pure leaf already has a per-subscriber result binder. Keep its
    // body shared. Below each instantiated wrapper, share nonexporting
    // calls as usual, even if their owner has one lexical predecessor.
    exports.retain(|&i| Output::for_body(plan, i).0.is_empty());
    let mut edges = instance_edges(
        plan,
        &mut shared,
        &exports,
        &writers,
        &mut factories.observed,
    );
    edges.retain(|(_, _, child)| !factories.outputs.contains_key(child));
    factories.observed.retain(|s| !installations.contains(s));
    edges.extend(
        installations
            .into_iter()
            .filter(|(owner, _, _)| shared.contains(owner)),
    );
    if !edges.is_empty() {
        // Recursive invocations already have repeated allocation sites.
        // Keep the row boundary on every edge inside the component. Map
        // only reachable bodies, since the plan arena spans other roots.
        let ids: HashMap<_, _> = seen
            .iter()
            .enumerate()
            .map(|(i, &body)| (body, i))
            .collect();
        let mut graph = vec![Vec::new(); ids.len()];
        for (child, parents) in incoming {
            graph[ids[&child]].extend(parents.iter().map(|p| ids[p]));
        }
        let components = crate::semantic::effects::strongly_connected_components(&graph);
        edges.retain(|(owner, _, child)| components[ids[owner]] != components[ids[child]]);
    }
    (shared, edges, factories)
}

// Count the serial multiplicity carried by the installed subscriptions,
// independently of the physical writes created in each row. Acyclic rows
// have a finite path sum even when the expanded call tree is enormous.
#[cfg(test)]
#[derive(Default)]
struct Incidence {
    incoming: usize,
    weight: usize,
    writes: usize,
    children: Vec<usize>,
}
#[cfg(test)]
fn serial_writes(plan: &Plan) -> usize {
    let root = plan.root;
    let mut graph = HashMap::<usize, Incidence>::new();
    let mut pending = vec![root];
    while let Some(i) = pending.pop() {
        let p = &plan.bodies[i];
        let mut row = Incidence::default();
        row.children.extend(&p.alternatives);
        for step in &p.steps {
            if let Step::Eval(id) = step
                && let Term::Call(f, _) = p.nodes[*id]
            {
                row.children.push(f);
            }
            row.writes += usize::from(matches!(step, Step::Write(..)));
        }
        for &child in &row.children {
            let incoming = &mut graph.entry(child).or_default().incoming;
            *incoming += 1;
            if *incoming == 1 && child != root {
                pending.push(child);
            }
        }
        row.incoming = graph.get(&i).map_or(0, |p| p.incoming);
        graph.insert(i, row);
    }
    if graph[&root].incoming != 0 {
        return 0;
    }
    let mut ready = vec![root];
    graph.get_mut(&root).unwrap().weight = 1;
    let mut total = 0usize;
    while let Some(i) = ready.pop() {
        let row = graph.get_mut(&i).unwrap();
        let weight = row.weight;
        total = total.saturating_add(weight.saturating_mul(row.writes));
        for edge in std::mem::take(&mut row.children) {
            let child = graph.get_mut(&edge).unwrap();
            child.weight = child.weight.saturating_add(weight);
            child.incoming -= 1;
            if child.incoming == 0 {
                ready.push(edge);
            }
        }
    }
    total
}

impl Access {
    fn bind_nodes(
        &mut self,
        plan: &Plan,
        i: usize,
        args: &[ExprId],
        out: ExprId,
        row: Option<usize>,
        observed: bool,
    ) -> Vec<ExprId> {
        let program = &plan.bodies[i];
        let values: Vec<_> = program
            .nodes
            .iter()
            .map(|n| {
                if let Term::Parameter(p) = n
                    && let Some(&id) = args.get(*p)
                {
                    id
                } else {
                    ExprId::fresh()
                }
            })
            .collect();
        for (j, node) in program.nodes.iter().enumerate() {
            let id = values[j];
            match node {
                Term::Named(at) => self.target(id, Callback::Named(*at)),
                Term::Site(repeated, slots) => {
                    let v = self.node(Key::Value(id));
                    self.nodes[v].site = true;
                    self.nodes[v].repeated |= *repeated;
                    if let Some(row) = row {
                        self.inputs.allocate(row, v);
                        if observed {
                            self.inputs.observed.insert(v);
                        }
                    }
                    for (role, child) in slots {
                        // An empty inclusion join contributes no initial
                        // element. Ordered stores supply its later contents.
                        if !matches!(&program.nodes[*child],Term::Join(v) if v.is_empty()) {
                            self.store_role(values[*child], id, role.clone());
                        }
                    }
                }
                Term::Join(arms) => {
                    for &v in arms {
                        self.alias(values[v], id);
                    }
                }
                Term::External | Term::Unknown => {
                    let v = self.node(Key::Value(id));
                    self.nodes[v].external = true;
                }
                _ => {}
            }
        }
        for binding in &program.closures {
            let value = values[binding.value];
            let captures: Vec<_> = binding.captures.iter().map(|&id| values[id]).collect();
            // An eta-expanded closure is the captured callable itself. A
            // recursive argument `|y| f(y)` then adds no target that
            // captures its own formal.
            if let Some(k) = plan.bodies[binding.body].forwarded_capture(captures.len()) {
                self.alias(captures[k], value);
                continue;
            }
            for &capture in &captures {
                self.store_role(capture, value, Role::Any);
            }
            self.target(value, Callback::Bound(self.bound.len()));
            self.bound.push((
                Plan {
                    root: binding.body,
                    entry_panic: false,
                    bodies: plan.bodies.clone(),
                },
                captures,
            ));
        }
        for &exit in &program.exits {
            self.alias(values[exit], out);
        }
        values
    }

    fn replay_write(
        &mut self,
        base: ExprId,
        role: &Role,
        value: ExprId,
        at: &Option<Span>,
        span: Span,
    ) {
        if let (Role::Field(name), Some(at)) = (role, at) {
            self.require_access(base, span, AccessReason::MethodWrite(name.clone(), *at));
        }
        if let Some(at) = at
            && !matches!(role, Role::Field(_))
        {
            // Aggregate operations such as sort/swap certainly write the
            // receiver without identifying a particular written element.
            let reason = if *role == Role::Any {
                AccessReason::AggregateWrite(*at)
            } else {
                AccessReason::ElementWrite
            };
            self.require_access(base, span, reason);
        }
        self.checked_store(value, base, span, role.clone())
    }

    pub(super) fn replay(&mut self, plan: &Plan, inputs: &[ExprId], result: ExprId, span: Span) {
        let (shared, instances, factories) = shared_bodies(plan);
        let forwarders = exclusive_edges(plan, &instances);
        // A serial observation owns a subscriber, but its result does
        // not escape. Give all such subtrees a region distinct from every
        // exported result. Each subscription retains its normal and
        // exceptional continuations, even on identical input columns.
        let observed = (!factories.observed.is_empty()).then(ExprId::fresh);
        let mut ports = HashMap::<(Option<ExprId>, Site), Ports>::new();
        let root = (usize::MAX, 0, plan.root);
        let mut rows = Vec::<(usize, bool)>::new();
        let mut work = vec![Link::Apply(root, inputs.to_vec(), result, None)];
        while let Some(task) = work.pop() {
            #[cfg(test)]
            if ports.capacity() + work.capacity() > PORT_PEAK.get() {
                PORT_PEAK.set(ports.capacity() + work.capacity());
                PORT_LAYOUT.set((ports.len(), ports.capacity(), work.len(), work.capacity()));
            }
            let (site, values, start, region, out) = match task {
                Link::Control(b) => {
                    if matches!(b, Boundary::CloseRow(_)) {
                        rows.pop();
                    }
                    self.boundary(b);
                    continue;
                }
                Link::Apply(site @ (owner, _, i), mut args, mut out, region) => {
                    #[cfg(test)]
                    if owner != usize::MAX {
                        SUBSCRIPTIONS.set(SUBSCRIPTIONS.get() + 1);
                        BINDINGS.set(BINDINGS.get() + args.len());
                    }
                    if let Some((output, panic)) = factories.results.get(&i) {
                        let body = &plan.bodies[i];
                        output.bind(self, &body.nodes, &body.exits, &args, out);
                        if *panic {
                            self.boundary(Boundary::Panic);
                        }
                        continue;
                    }
                    let instance = instances.contains(&site);
                    let region = region.filter(|_| instance);
                    if region.is_some() || shared.contains(&owner) && !instance {
                        let key = if region.is_some() {
                            (region, (usize::MAX, 0, i))
                        } else {
                            (
                                None,
                                factories.equivalent.get(&site).copied().unwrap_or(site),
                            )
                        };
                        let first = !ports.contains_key(&key);
                        let body = &plan.bodies[i];
                        let port = ports.entry(key).or_insert_with(|| Ports {
                            output: Output::for_body(plan, i),
                            parameters: args.iter().map(|_| ExprId::fresh()).collect(),
                            result: ExprId::fresh(),
                            row: self.node(Key::Value(ExprId::fresh())),
                        });
                        for (&actual, &formal) in args.iter().zip(&port.parameters) {
                            self.alias(actual, formal);
                            let actual = self.node(Key::Value(actual));
                            let formal = self.node(Key::Value(formal));
                            self.inputs.bind(port.row, formal, actual);
                        }
                        // A returned input belongs to the subscriber, including
                        // when two edges bind the same row in opposite orders.
                        let covered = rows.last().is_some_and(|r| r.1);
                        let projected = factories.getters.get(&i).is_some_and(|g| g.projected);
                        let exits = &plan.bodies[i].exits;
                        if let [v] = exits.as_slice()
                            && let Term::Parameter(p) = plan.bodies[i].nodes[*v]
                            && let Some(&arg) = args.get(p)
                        {
                            self.alias(arg, out);
                        } else if covered {
                            self.alias(port.result, out);
                        } else if projected {
                            bind_getter(&factories.getters, plan, self, i, &args, out);
                        } else if factories.outputs.contains_key(&i) {
                            factories.bind(self, i, &args, out);
                        } else if !port.output.0.is_empty() {
                            port.output.bind(self, &body.nodes, exits, &args, out);
                        } else {
                            self.alias(port.result, out);
                            if !exits.is_empty() {
                                let result = self.node(Key::Value(port.result));
                                let target = self.node(Key::Value(out));
                                self.inputs.return_to(port.row, result, target);
                            }
                        }
                        if !first {
                            self.boundary(Boundary::Subscribe(port.row));
                            continue;
                        }
                        rows.push((port.row, covered || projected));
                        self.boundary(Boundary::OpenRow(port.row));
                        work.push(Link::Control(Boundary::CloseRow(port.row)));
                        args.clone_from(&port.parameters);
                        out = port.result;
                    }
                    #[cfg(test)]
                    ROWS.set(ROWS.get() + 1);
                    let program = &plan.bodies[i];
                    #[cfg(test)]
                    REPLAY_NODES.set(REPLAY_NODES.get() + program.nodes.len());
                    let targets = &program.alternatives;
                    if !targets.is_empty() {
                        for _ in 1..targets.len() {
                            work.push(Link::Control(Boundary::Join));
                        }
                        for (index, &target) in targets.iter().enumerate().rev() {
                            work.push(Link::Apply((i, index, target), args.clone(), out, None));
                            if index + 1 < targets.len() {
                                work.push(Link::Control(Boundary::Fork));
                            }
                            if index > 0 {
                                work.push(Link::Control(Boundary::Arm));
                            }
                        }
                        continue;
                    }
                    let values = self.bind_nodes(
                        plan,
                        i,
                        &args,
                        out,
                        rows.last().map(|r| r.0),
                        region.is_some() && region == observed,
                    );
                    let region = region.or(Some(out));
                    (site, values, 0, region, out)
                }
                Link::Steps(i, values, start, region, out) => (i, values, start, region, out),
            };
            let i = site.2;
            let program = &plan.bodies[i];
            for (k, step) in program.steps.iter().enumerate().skip(start) {
                match step {
                    Step::Control(b) => {
                        #[cfg(test)]
                        if matches!(b, Boundary::Register | Boundary::RegisterRecovery) {
                            REPLAY_REGISTRATIONS.set(REPLAY_REGISTRATIONS.get() + 1);
                        }
                        self.boundary(*b)
                    }
                    Step::CallEdge(_) => self.boundary(Boundary::Panic),
                    Step::Write(base, role, v, at) => {
                        #[cfg(test)]
                        REPLAY_WRITES.set(REPLAY_WRITES.get() + 1);
                        self.replay_write(values[*base], role, values[*v], at, span)
                    }
                    Step::Eval(id) => match &program.nodes[*id] {
                        Term::Select(base, role) => {
                            self.select(values[*base], values[*id], role.clone())
                        }
                        Term::Call(target, args) => {
                            if let Some(&panic) = factories.readers.get(target) {
                                if panic {
                                    self.boundary(Boundary::Panic);
                                }
                                continue;
                            }
                            let inputs = args.iter().map(|&arg| values[arg]).collect();
                            let child = values[*id];
                            work.push(Link::Steps(site, values, k + 1, region, out));
                            let edge = (i, k, *target);
                            work.push(Link::Apply(
                                edge,
                                inputs,
                                child,
                                if factories.observed.contains(&edge) {
                                    observed
                                } else {
                                    region.filter(|_| forwarders.contains(&(i, k)))
                                },
                            ));
                            break;
                        }
                        _ => {}
                    },
                    Step::Writable(value) => {
                        self.require_access(values[*value], span, AccessReason::UnprovenCall)
                    }
                    Step::Invoke(target, args, id) => {
                        // Lexical targets are already call edges in the plan.
                        let inputs = args.iter().map(|&i| values[i]);
                        self.schedule(values[*target], inputs, values[*id], span);
                        self.calls.last_mut().expect("lexical invocation").site = (i, k);
                    }
                    Step::Exit(index) => {
                        if program.exits.len() > 1
                            && let Some(&value) = index.and_then(|index| program.exits.get(index))
                        {
                            let source = self.node(Key::Value(values[value]));
                            let target = self.node(Key::Value(out));
                            self.events.push(Action::Returned(target, source));
                        }
                        self.boundary(Boundary::Return);
                    }
                }
            }
        }
        #[cfg(test)]
        SERIAL_WRITES.set(SERIAL_WRITES.get().saturating_add(serial_writes(plan)));
    }
}

// A call refers to value nodes, just like a store. This also lets a
// closure instance rebind its inputs without re-resolving lexical names.
#[derive(Clone)]
pub(super) struct Indirect {
    // Calls in an uninstantiated closure cannot see executable captures.
    // Keep parameter-dependent declaration checks live in its own frame.
    dormant: Option<usize>,
    site: (usize, usize),
    callee: usize,
    repeated: bool,
    abstract_args: Vec<usize>,
    args: Vec<usize>,
    result: usize,
    span: Span,
}
impl Indirect {
    pub(super) fn remap(&mut self, map: impl Fn(usize) -> usize, repeated: bool, depth: usize) {
        if self.dormant == Some(depth) {
            self.dormant = None;
        }
        self.repeated |= repeated;
        self.callee = map(self.callee);
        self.result = map(self.result);
        for id in &mut self.args {
            *id = map(*id);
        }
    }
}
impl Access {
    pub(super) fn target(&mut self, id: ExprId, cb: Callback) {
        let i = self.node(Key::Value(id));
        self.nodes[i].target = Some(cb);
    }
    pub(super) fn handle(&mut self, id: usize) -> ExprId {
        let key = ExprId::fresh();
        self.keys.insert(Key::Value(key), id);
        key
    }
    pub(super) fn schedule(
        &mut self,
        target: ExprId,
        args: impl Iterator<Item = ExprId>,
        result: ExprId,
        span: Span,
    ) {
        let callee = self.node(Key::Value(target));
        let args = args.map(|a| self.node(Key::Value(a))).collect();
        let result = self.node(Key::Value(result));
        self.events.push(Action::Invoke(self.calls.len()));
        self.calls.push(Indirect {
            dormant: self
                .lambda_starts
                .last()
                .and_then(|frame| (!frame.parameters).then_some(self.lambda_starts.len())),
            site: (usize::MAX, self.calls.len()),
            callee,
            repeated: self.repeats > 0,
            abstract_args: vec![],
            args,
            result,
            span,
        });
    }
}
impl TypeChecker {
    pub(super) fn dispatch_indirect(&self, access: &mut Access, e: &Expr, data: &CallExpr) -> bool {
        let Some(var) = self.symbols.lookup_var(&data.callee) else {
            return false;
        };
        if access.callbacks.contains_key(&var.declaration_span) {
            return false;
        }
        let target = ExprId::fresh();
        access.read(target, var.declaration_span);
        access.schedule(
            target,
            data.args.iter().map(|a| a.expr.id()),
            e.id(),
            e.span(),
        );
        // A bare type variable at declaration time has no concrete
        // capability yet. The ordered plan checks the actual input when
        // instantiated, including calls through callback parameters.
        if !self.local.declared_type_params.is_empty() {
            let call = access.calls.last_mut().expect("scheduled indirect call");
            for (i, arg) in data.args.iter().enumerate() {
                if matches!(self.expr_types.get(&arg.expr.id()),Some(Type::Named(name)) if self.local.declared_type_params.contains(name))
                {
                    call.abstract_args.push(i);
                }
            }
        }
        self.record_array_arguments(access, &data.args, true, None, e.span());
        true
    }
    // Keep a stable event range for each (invocation,target). New
    // candidates can be installed by another callback, including on a
    // loop back-edge. Solve against the schedule at the invocation sites,
    // never a concatenation of all closure bodies after the caller.
    pub(super) fn expand_calls(&self, access: &mut Access) {
        if access.calls.is_empty() {
            return;
        }
        let mut tree = Dispatch::new(access);
        let mut targets = Targets::new(access);
        targets.activate(&tree, access, 0..tree.base, true);
        let mut previous: Option<Previous> = None;
        loop {
            // Drain grounded dependencies before asking for any ordered
            // input. Each activation can add more calls, including calls
            // through closed captures underneath an open invocation.
            while let Some(i) = targets.ready.pop_first() {
                if !targets.active.contains(&i) {
                    continue;
                }
                let Some(direct) = targets.direct(access, &tree, i).or_else(|| {
                    let previous = previous.as_mut()?;
                    previous.resolve(self, access, &tree, &mut targets, i)
                }) else {
                    targets.pending.insert(i);
                    continue;
                };
                if direct.iter().any(|&cb| tree.recursive(access, i, cb)) {
                    targets.pending.insert(i);
                    continue;
                }
                #[cfg(test)]
                CALLBACK_PROBES.set(CALLBACK_PROBES.get() + 1);
                targets.update(
                    &mut tree,
                    self,
                    access,
                    i,
                    direct.into_iter().map(Some).collect(),
                    None,
                );
            }
            let (events, points) = tree.render(&access.events);
            // The earlier solution answers only the ready drain above; it is
            // replaced below, so release it before the next graph is built.
            drop(previous.take());
            if targets.pending.is_empty() {
                access.links = None;
                tree.finish(access, events, &points);
                return;
            }
            #[cfg(test)]
            TARGET_SOLVES.set(TARGET_SOLVES.get() + 1);
            let mut graph = access.storage(true, &events, &access.stores);
            graph.index_contents();
            targets.close_definitions(access, &graph, &points);
            let dependencies = Dependencies::new(access, &graph);
            targets.changed.clear();
            access.links = Some(Vec::new());
            let loads = access.loads.len();
            let mut unresolved = Vec::new();
            let mut updates = Vec::new();
            for i in std::mem::take(&mut targets.pending) {
                if !targets.active.contains(&i) {
                    continue;
                }
                #[cfg(test)]
                CALLBACK_PROBES.set(CALLBACK_PROBES.get() + 1);
                let call = &access.calls[i];
                targets.watch(&dependencies, i, call.callee);
                let mut found = Vec::new();
                let mut seen = HashSet::new();
                let mut unknown = graph.incomplete(call.callee);
                for &site in graph.sites(call.callee) {
                    if let Some(cb) = access.nodes[site].target
                        && seen.insert(cb)
                    {
                        if tree.recursive(access, i, cb)
                            || matches!(cb,Callback::Named(at) if self.field_writes.as_ref().is_none_or(|w|!w.array_methods.contains_key(&at)))
                        {
                            unknown = true;
                        } else {
                            found.push(Some(cb));
                        }
                    }
                }
                if unknown || tree.frames[i].known.contains_key(&None) {
                    found.push(None);
                }
                if found.is_empty() {
                    unresolved.push(i);
                } else {
                    updates.push((i, found));
                }
            }
            let mut changed = false;
            for (i, found) in updates {
                changed |= targets.update(&mut tree, self, access, i, found, Some(&graph));
            }
            if changed {
                targets.pending.extend(unresolved);
            } else if unresolved.is_empty() {
                access.links = None;
                tree.finish(access, events, &points);
                return;
            } else {
                // Only an input with no grounded producer needs an opaque
                // application. Its effects can awaken earlier consumers.
                for i in unresolved {
                    targets.update(&mut tree, self, access, i, vec![None], Some(&graph));
                }
            }
            previous = Some(Previous::new(graph, dependencies, loads));
        }
    }
    pub(super) fn invoke_target(
        &self,
        access: &mut Access,
        target: Callback,
        actuals: &[ExprId],
        result: ExprId,
        span: Span,
    ) {
        match target {
            Callback::Lambda(id, env) => {
                let body = access.forwarded.get(&id).copied().unwrap_or(id);
                access.invoke(body, env, actuals.iter().copied(), result);
            }
            Callback::Bound(id) => {
                let (plan, captures) = &access.bound[id];
                let inputs: Vec<_> = actuals.iter().chain(captures).copied().collect();
                access.replay(&plan.clone(), &inputs, result, span);
            }
            Callback::Named(decl) => {
                let Some(effect) = self.array_call_effect(decl) else {
                    for &arg in actuals {
                        access.publish(arg, span);
                    }
                    return;
                };
                let instance = ExprId::fresh();
                if !access.apply_result(effect, actuals, instance, span) {
                    if effect.may_external {
                        let id = access.node(Key::Value(instance));
                        access.nodes[id].external = true;
                    }
                    access.opaque_result(instance, actuals);
                    for &arg in actuals {
                        access.alias(arg, instance);
                    }
                }
                if !access.applications.contains(&instance) && !effect.installations.is_empty() {
                    access.apply_stores(effect, actuals, instance, span);
                }
                access.alias(instance, result);
                for (slot, &arg) in actuals.iter().enumerate() {
                    access.require_store(arg, span, effect, slot);
                    access.check_argument(arg, span, Some(effect), slot);
                }
            }
        }
    }
}
type Segment = std::ops::Range<usize>;
#[derive(Default)]
struct Frame {
    known: HashMap<Option<Callback>, Segment>,
    live: Vec<Option<Callback>>,
    cyclic: bool,
}
impl Frame {
    // A normal replacement retires the previous definition. Once a
    // retired target returns, widen this feedback edge by union. A live
    // membership change is independent of whether the code already exists.
    fn replace(&mut self, targets: Vec<Option<Callback>>) -> Vec<(Option<Callback>, bool)> {
        let old: HashSet<_> = self.live.iter().copied().collect();
        let mut delta: Vec<_> = targets
            .iter()
            .filter(|t| !old.contains(t))
            .map(|&t| (t, true))
            .collect();
        let reactivated = delta.iter().any(|(t, _)| self.known.contains_key(t));
        #[cfg(test)]
        if reactivated {
            REACTIVATIONS.set(REACTIVATIONS.get() + 1);
        }
        self.cyclic |= reactivated;
        if self.cyclic {
            self.live.extend(delta.iter().map(|&(t, _)| t));
        } else {
            let new: HashSet<_> = targets.iter().copied().collect();
            delta.extend(
                self.live
                    .iter()
                    .filter(|t| !new.contains(t))
                    .map(|&t| (t, false)),
            );
            self.live = targets;
        }
        delta
    }
}

// The last ordered solution, kept while its round's activations add
// value edges. A call whose callee is reached from that solution only
// through those logged copies is answered from the old points-to sets
// when nothing it depends on has been invalidated since. Anything else
// (memory reads, opaque inputs, uncertain values) waits for a new solve.
struct Previous {
    graph: Storage,
    deps: Dependencies,
    loads: usize,
    cursor: usize,
    incoming: HashMap<usize, Vec<usize>>,
    outputs: HashSet<usize>,
}
impl Previous {
    fn new(graph: Storage, deps: Dependencies, loads: usize) -> Self {
        Self {
            graph,
            deps,
            loads,
            cursor: 0,
            incoming: HashMap::new(),
            outputs: HashSet::new(),
        }
    }
    fn resolve(
        &mut self,
        checker: &TypeChecker,
        access: &Access,
        tree: &Dispatch,
        targets: &mut Targets,
        i: usize,
    ) -> Option<Vec<Callback>> {
        if tree.frames[i].known.contains_key(&None) {
            return None;
        }
        let links = access.links.as_ref()?;
        for &(from, to) in &links[self.cursor..] {
            self.incoming.entry(to).or_default().push(from);
        }
        self.cursor = links.len();
        for &(_, _, out) in &access.loads[self.loads..] {
            self.outputs.insert(out);
        }
        self.loads = access.loads.len();
        // Walk backwards from the callee over the logged edges and the
        // old solution's copies and reads. Every port change since the
        // solve came with a logged edge, so the walk sees each new input.
        // A memory read is reused only while nothing new reaches its
        // base: a new pointer could expose contents it never read.
        let old = self.deps.ports;
        let changed = &targets.changed;
        // Old points-to sets already include their old producers, so
        // targets come from old nodes entered from the callee or over a
        // logged edge, and from the new nodes on the way.
        let mut fresh = Vec::new();
        let mut entries = Vec::new();
        let mut slice = Vec::new();
        let mut seen = HashSet::new();
        // Ids at or past `old` reached through the old graph are its own
        // auxiliary entries, not value nodes created since the solve.
        let mut todo = vec![(access.calls[i].callee, false, true, false)];
        while let Some((v, read, entry, internal)) = todo.pop() {
            if entry && v < old {
                entries.push(v);
            }
            if !seen.insert((v, read, internal)) {
                continue;
            }
            if !internal && let Some(from) = self.incoming.get(&v) {
                if read {
                    return None;
                }
                todo.extend(from.iter().map(|&u| (u, false, true, false)));
            }
            if v >= old && !internal {
                let node = &access.nodes[v];
                if node.external || node.origin.is_some() || self.outputs.contains(&v) {
                    return None;
                }
                fresh.push(v);
                continue;
            }
            let roles = self.deps.selectors.get(&v);
            if roles.is_some_and(|roles| roles.iter().any(|r| changed.reads(r)))
                || self.graph.incomplete(v)
            {
                return None;
            }
            if v < old {
                slice.push(v);
            }
            let read = read || roles.is_some();
            let from = self.deps.incoming[v].iter();
            todo.extend(from.map(|&u| (u, read, false, u >= old)));
        }
        let sites = entries.iter().flat_map(|&v| self.graph.sites(v));
        let candidates = fresh
            .iter()
            .chain(sites)
            .filter_map(|&v| access.nodes[v].target);
        let mut found = Vec::new();
        let mut unique = HashSet::new();
        for cb in candidates {
            if !unique.insert(cb) {
                continue;
            }
            if matches!(cb, Callback::Named(at) if checker.field_writes.as_ref().is_none_or(|w| !w.array_methods.contains_key(&at)))
            {
                return None;
            }
            found.push(cb);
        }
        if found.is_empty() {
            return None;
        }
        // Subscribe exactly as a watch on the walked slice would.
        for v in slice {
            if let Some(roles) = self.deps.selectors.get(&v) {
                targets.memory.insert(i);
                for role in roles {
                    targets.readers.entry(role.clone()).or_default().insert(i);
                }
            }
            targets.ports.entry(v).or_default().insert(i);
        }
        for v in fresh {
            targets.ports.entry(v).or_default().insert(i);
        }
        Some(found)
    }
}

// The ordered graph already describes the copies and reads on which
// a target depends. Walk those edges backwards for demanded calls only.
// A new store can introduce a definition that did not reach a read in
// this solve, so subscribe to the role as well as the current RHS.
struct Dependencies {
    incoming: Vec<Vec<usize>>,
    selectors: HashMap<usize, Vec<Role>>,
    ports: usize,
}
impl Dependencies {
    fn new(access: &Access, graph: &Storage) -> Self {
        let mut incoming = vec![Vec::new(); graph.len()];
        for &(from, to) in graph.copies.iter().chain(&graph.loads) {
            incoming[to].push(from);
        }
        let mut selectors = HashMap::<usize, Vec<_>>::new();
        for (_, r, out) in &access.loads {
            selectors.entry(*out).or_default().push(r.clone());
        }
        Self {
            incoming,
            selectors,
            ports: access.nodes.len(),
        }
    }
}

// Ordered cell definitions and reverse users are indexed once. Captures
// of a private cell observe the version at invocation, not at definition.
// A conditional, loop-carried or captured assignment uses the CFG solver.
#[derive(Default)]
struct Targets {
    definitions: HashMap<usize, Vec<(usize, Callback)>>,
    joins: HashMap<usize, usize>,
    settled: HashMap<usize, (usize, Vec<Callback>)>,
    literal: HashSet<usize>,
    reads: HashMap<usize, usize>,
    loaded: usize,
    users: HashMap<usize, HashSet<usize>>,
    ports: HashMap<usize, HashSet<usize>>,
    readers: HashMap<Role, HashSet<usize>>,
    memory: HashSet<usize>,
    references: HashMap<usize, usize>,
    active: HashSet<usize>,
    ready: std::collections::BTreeSet<usize>,
    pending: std::collections::BTreeSet<usize>,
    // Ports and memory roles invalidated since the last ordered solve.
    changed: Changes,
}

#[derive(Default)]
struct Changes {
    roles: HashSet<Role>,
    any: bool,
}
impl Changes {
    fn clear(&mut self) {
        self.roles.clear();
        self.any = false;
    }
    // Mirrors the wake-up rule of Targets::change_role for one reader.
    fn reads(&self, role: &Role) -> bool {
        self.any || self.roles.contains(role) || *role == Role::Any && !self.roles.is_empty()
    }
}

impl Targets {
    fn new(access: &Access) -> Self {
        use Boundary::*;
        let mut this = Self::default();
        let role = Role::cell();
        let mut assignments = HashMap::<usize, usize>::new();
        let mut opaque = HashSet::new();
        for &(value, cell, at, ref r) in &access.stores {
            if *r != role {
                continue;
            }
            *assignments.entry(cell).or_default() += 1;
            if access
                .cells
                .get(&at)
                .and_then(|id| access.keys.get(&Key::Value(*id)))
                == Some(&cell)
            {
                this.literal.insert(cell);
            }
            if access.nodes[value].target.is_none() {
                opaque.insert(cell);
            }
        }
        this.literal.retain(|v| !opaque.contains(v));
        // Record the first common successor after each outer write. Only
        // use this shortcut for cells whose complete set of producers
        // consists of lexical definitions in this frame. An assignment
        // from a nested callback must wake the live readers instead.
        let mut depth = 0usize;
        let mut conditional = HashSet::new();
        let mut ordinary = true;
        for (at, event) in access.events.iter().enumerate() {
            match *event {
                Action::Control(
                    Fork | While | Repeat | Enter | Cleanup | PathCleanup(_) | OpenRow(_),
                ) => depth += 1,
                Action::Control(Discard | Join | Done | Leave | Resume | CloseRow(_)) => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        for cell in conditional.drain() {
                            this.joins.insert(cell, at + 1);
                        }
                    }
                }
                Action::Write(k) => {
                    let (value, cell, _, ref r) = access.stores[k];
                    if *r == role
                        && this.literal.contains(&cell)
                        && let Some(cb @ Callback::Lambda(id, None)) = access.nodes[value].target
                        && access.templates.get(&id).is_some_and(|t| t.depth == 1)
                    {
                        this.definitions.entry(cell).or_default().push((at, cb));
                        if depth != 0 {
                            conditional.insert(cell);
                        } else if let Some(end) = this.joins.get_mut(&cell) {
                            *end = at + 1;
                        }
                    }
                }
                _ => (),
            }
            if matches!(
                event,
                Action::Control(
                    While | Repeat | Register | RegisterRecovery | OpenRow(_) | StartTransfer
                )
            ) {
                ordinary = false;
            }
        }
        this.definitions
            .retain(|cell, v| assignments[cell] == v.len());
        // A branch-local assignment never becomes an unconditional one,
        // including in frames that require dynamic resolution.
        this.joins
            .retain(|cell, _| this.definitions.contains_key(cell));
        for cell in this.joins.keys() {
            this.definitions.remove(cell);
        }
        if !ordinary {
            this.joins.clear();
        }
        this
    }

    // Freeze closed inputs from the same ordered solution as the first
    // open calls. A descendant can request that version later without
    // constructing the graph again. Never cache a captured writer.
    fn close_definitions(&mut self, access: &Access, graph: &Storage, points: &[usize]) {
        for (cell, end) in self.joins.drain() {
            if let Some(sites) = graph.cell_sites(cell, points[end]) {
                let found: Option<Vec<_>> =
                    sites.into_iter().map(|s| access.nodes[s].target).collect();
                if let Some(mut targets) = found {
                    let mut seen = HashSet::new();
                    targets.retain(|&cb| seen.insert(cb));
                    self.settled.insert(cell, (end, targets));
                }
            }
        }
    }
    fn direct(&mut self, access: &Access, tree: &Dispatch, i: usize) -> Option<Vec<Callback>> {
        let binding = Role::cell();
        for &(owner, ref role, out) in &access.loads[self.loaded..] {
            if *role == binding {
                self.reads.insert(out, owner);
            }
        }
        self.loaded = access.loads.len();
        let value = access.calls[i].callee;
        if let Some(&cell) = self.reads.get(&value)
            && self.literal.contains(&cell)
        {
            let at = tree.positions[tree.roots[i]];
            if let Some((end, targets)) = self.settled.get(&cell)
                && *end <= at
            {
                return Some(targets.clone());
            }
            if let Some(defs) = self.definitions.get(&cell) {
                let n = defs.partition_point(|(p, _)| *p < at);
                if n > 0 {
                    return Some(vec![defs[n - 1].1]);
                }
            }
            self.users.entry(cell).or_default().insert(i);
        }
        None
    }
    fn watch(&mut self, deps: &Dependencies, i: usize, callee: usize) {
        if self
            .reads
            .get(&callee)
            .is_some_and(|cell| self.literal.contains(cell))
        {
            return;
        }
        let mut todo = vec![callee];
        let mut seen = HashSet::new();
        while let Some(v) = todo.pop() {
            if !seen.insert(v) {
                continue;
            }
            if v < deps.ports {
                self.ports.entry(v).or_default().insert(i);
                if let Some(roles) = deps.selectors.get(&v) {
                    self.memory.insert(i);
                    for role in roles {
                        self.readers.entry(role.clone()).or_default().insert(i);
                    }
                }
            }
            todo.extend_from_slice(&deps.incoming[v]);
        }
    }
    fn change_role(&mut self, role: &Role) {
        if *role == Role::Any {
            self.changed.any = true;
        } else {
            self.changed.roles.insert(role.clone());
        }
        if *role == Role::Any {
            self.pending.extend(&self.memory);
        } else {
            for key in [role, &Role::Any] {
                if let Some(users) = self.readers.get(key) {
                    self.pending.extend(users);
                }
            }
        }
    }
    fn change_port(&mut self, id: usize) {
        if let Some(users) = self.ports.get(&id) {
            self.pending.extend(users);
        }
    }
    // Reference counts are on materialized ranges. Adding another
    // subscriber never enumerates all paths to its descendants.
    fn activate(&mut self, tree: &Dispatch, access: &Access, range: Segment, live: bool) {
        let mut work = vec![range];
        while let Some(range) = work.pop() {
            let count = self.references.entry(range.start).or_default();
            if live {
                *count += 1;
                if *count != 1 {
                    continue;
                }
            } else {
                *count -= 1;
                if *count != 0 {
                    continue;
                }
            }
            #[cfg(test)]
            TARGET_EVENTS.set(TARGET_EVENTS.get() + range.len());
            for action in &access.events[range] {
                match *action {
                    Action::Invoke(i) if access.calls[i].dormant.is_none() => {
                        if live {
                            self.active.insert(i);
                            self.ready.insert(i);
                        } else {
                            self.active.remove(&i);
                            self.pending.remove(&i);
                        }
                        let frame = &tree.frames[i];
                        work.extend(frame.live.iter().map(|t| frame.known[t].clone()));
                    }
                    Action::Write(k) | Action::Publish(k) => {
                        self.change_role(&access.stores[k].3);
                        if let Some(users) = self.users.get(&access.stores[k].1) {
                            self.pending.extend(users);
                        }
                    }
                    _ => (),
                }
            }
        }
    }
    fn update(
        &mut self,
        tree: &mut Dispatch,
        checker: &TypeChecker,
        access: &mut Access,
        i: usize,
        targets: Vec<Option<Callback>>,
        graph: Option<&Storage>,
    ) -> bool {
        if !self.active.contains(&i) {
            return false;
        }
        let changes = tree.frames[i].replace(targets);
        if changes.is_empty() {
            return false;
        }
        for (target, live) in changes {
            if !tree.frames[i].known.contains_key(&target) {
                let call = access.calls[i].clone();
                let result = access.handle(call.result);
                let args: Vec<_> = call.args.iter().map(|&id| access.handle(id)).collect();
                let resolved =
                    target.ok_or_else(|| graph.expect("opaque call needs ordered inputs"));
                let slots = access.slots.len();
                let nodes = access.nodes.len();
                tree.subscribe(checker, access, i, resolved, (&args, result));
                for (_, role, _) in &access.slots[slots..] {
                    self.change_role(role);
                }
                for node in &access.nodes[nodes..] {
                    for &to in &node.users {
                        if to < nodes {
                            self.change_port(to);
                        }
                    }
                }
                // A shared row may have gained an input without adding
                // any new instructions or value nodes.
                if let Some(owner) = tree.parents[i]
                    && let Some(target) = target
                    && let Some(row) = tree.rows.get(&Invocation {
                        root: tree.roots[i],
                        owner,
                        site: call.site,
                        target,
                    })
                {
                    for &id in &row.arguments {
                        self.change_port(access.keys[&Key::Value(id)]);
                    }
                }
            }
            let range = tree.frames[i].known[&target].clone();
            self.activate(tree, access, range, live);
        }
        self.change_port(access.calls[i].result);
        true
    }
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
enum Identity {
    Lambda(ExprId),
    Named(Span),
    Bound(usize, usize),
}
impl Identity {
    fn of(access: &Access, target: Callback) -> Self {
        match target {
            Callback::Lambda(id, _) => Self::Lambda(id),
            Callback::Named(at) => Self::Named(at),
            Callback::Bound(id) => {
                let plan = &access.bound[id].0;
                Self::Bound(
                    std::sync::Arc::as_ptr(&plan.bodies).cast::<()>() as usize,
                    plan.root,
                )
            }
        }
    }
}

#[derive(Hash, PartialEq, Eq)]
struct Invocation {
    root: usize,
    owner: Callback,
    site: (usize, usize),
    target: Callback,
}
struct CallbackRow {
    arguments: Vec<ExprId>,
    result: ExprId,
    row: usize,
    range: Segment,
}

struct Dispatch {
    roots: Vec<usize>,
    rows: HashMap<Invocation, CallbackRow>,
    shared: HashMap<usize, usize>,
    base: usize,
    frames: Vec<Frame>,
    positions: Vec<usize>,
    parents: Vec<Option<Callback>>,
    // Persistent ancestry preserves lexical identity across environments.
    ancestors: Vec<im::HashSet<Identity>>,
    checks: Vec<(usize, Segment)>,
}
impl Dispatch {
    fn new(access: &Access) -> Self {
        let mut tree = Self {
            roots: (0..access.calls.len()).collect(),
            rows: HashMap::new(),
            shared: HashMap::new(),
            base: access.events.len(),
            frames: vec![],
            positions: vec![],
            parents: vec![None; access.calls.len()],
            ancestors: vec![im::HashSet::new(); access.calls.len()],
            checks: vec![],
        };
        tree.add(&access.events, 0);
        tree
    }
    fn add(&mut self, events: &[Action], start: usize) {
        self.positions.resize(self.parents.len(), 0);
        self.frames.resize_with(self.parents.len(), Frame::default);
        for (at, event) in events.iter().enumerate().skip(start) {
            if let Action::Invoke(id) = event {
                self.positions[*id] = at;
            }
        }
    }
    // The caller's continuation is attached to a program point, never
    // to the history of environments which reached that point.
    fn subscribe(
        &mut self,
        checker: &TypeChecker,
        access: &mut Access,
        i: usize,
        resolution: Result<Callback, &Storage>,
        operands: (&[ExprId], ExprId),
    ) {
        let (actuals, out) = operands;
        let cb = resolution.ok();
        let call = access.calls[i].clone();
        let key = self.parents[i].zip(cb).map(|(owner, target)| Invocation {
            root: self.roots[i],
            owner,
            site: call.site,
            target,
        });
        let (row, args, result) = if let Some(ref key) = key {
            let known = self.rows.get(key);
            let (row, args, result) = if let Some(known) = known {
                (known.row, known.arguments.clone(), known.result)
            } else {
                (
                    access.node(Key::Value(ExprId::fresh())),
                    actuals.iter().map(|_| ExprId::fresh()).collect(),
                    ExprId::fresh(),
                )
            };
            for (&actual, &formal) in actuals.iter().zip(&args) {
                access.alias(actual, formal);
                let a = access.node(Key::Value(actual));
                let f = access.node(Key::Value(formal));
                access.inputs.bind(row, f, a);
            }
            access.alias(result, out);
            if let Some(known) = known {
                self.shared.insert(known.range.start, row);
                self.frames[i].known.insert(cb, known.range.clone());
                return;
            }
            (row, args, result)
        } else {
            (usize::MAX, actuals.to_vec(), out)
        };
        #[cfg(test)]
        CALLBACK_ROWS.set(CALLBACK_ROWS.get() + 1);
        let start = access.events.len();
        let checks = access.required.len();
        let children = access.calls.len();
        let depth = std::mem::replace(&mut access.repeats, usize::from(call.repeated));
        access.boundary(Boundary::Enter);
        match resolution {
            Ok(cb) => checker.invoke_target(access, cb, &args, result, call.span),
            Err(graph) => access.unknown_call(graph, &call, &args, result),
        }
        access.boundary(Boundary::Leave);
        access.repeats = depth;
        let end = access.events.len();
        self.frames[i].known.insert(cb, start..end);
        if let Some(key) = key {
            self.rows.insert(
                key,
                CallbackRow {
                    arguments: args,
                    result,
                    row,
                    range: start..end,
                },
            );
        }
        self.checks.push((start, checks..access.required.len()));
        if let Some(cb) = cb
            && children < access.calls.len()
        {
            let lineage = self.ancestors[i].update(Identity::of(access, cb));
            self.ancestors.resize(access.calls.len(), lineage);
            self.parents.resize(access.calls.len(), Some(cb));
            self.roots.resize(access.calls.len(), self.roots[i]);
        }
        if children < access.calls.len() {
            self.add(&access.events, start);
        }
    }
    fn recursive(&self, access: &Access, id: usize, target: Callback) -> bool {
        #[cfg(test)]
        TARGET_LOOKUPS.set(TARGET_LOOKUPS.get() + 1);
        self.ancestors[id].contains(&Identity::of(access, target))
    }
    // Synthetic frame boundaries keep adjacent ranges' endpoint indices
    // separate. A check at an invocation's entry cannot become a check
    // after the caller's last statement.
    fn render(&self, raw: &[Action]) -> (Vec<Action>, Vec<usize>) {
        enum Part {
            Range(Segment),
            Control(Boundary),
        }
        let mut out = Vec::with_capacity(raw.len());
        let mut points = vec![usize::MAX; raw.len() + 1];
        let mut work = vec![Part::Range(0..self.base)];
        let mut active = HashSet::new();
        while let Some(part) = work.pop() {
            let mut range = match part {
                Part::Control(b) => {
                    out.push(Action::Control(b));
                    continue;
                }
                Part::Range(r) => {
                    if !r.is_empty()
                        && let Some(&row) = self.shared.get(&r.start)
                    {
                        if !active.insert(row) {
                            out.push(Action::Control(Boundary::Subscribe(row)));
                            continue;
                        }
                        out.push(Action::Control(Boundary::OpenRow(row)));
                        work.push(Part::Control(Boundary::CloseRow(row)));
                    }
                    r
                }
            };
            while let Some(at) = range.next() {
                points[at] = out.len();
                if let Action::Invoke(i) = raw[at] {
                    work.push(Part::Range(range.clone()));
                    let frame = &self.frames[i];
                    let count = frame.live.len();
                    for _ in 1..count {
                        work.push(Part::Control(Boundary::Join));
                    }
                    for (k, t) in frame.live.iter().enumerate().rev() {
                        work.push(Part::Range(frame.known[t].clone()));
                        if k + 1 < count {
                            work.push(Part::Control(Boundary::Fork));
                        }
                        if k > 0 {
                            work.push(Part::Control(Boundary::Arm));
                        }
                    }
                    break;
                }
                out.push(raw[at]);
            }
        }
        if self.base == raw.len() {
            points[self.base] = out.len();
        }
        (out, points)
    }
    fn finish(self, access: &mut Access, events: Vec<Action>, points: &[usize]) {
        let mut active = vec![true; access.required.len()];
        for (start, checks) in self.checks {
            if points[start] == usize::MAX {
                active[checks].fill(false);
            }
        }
        let mut keep = active.into_iter();
        access.required.retain_mut(|(_, _, _, point)| {
            if !keep.next().expect("one reachability flag per access check") {
                return false;
            }
            if let Some(p) = point {
                *p = if *p == self.base {
                    events.len()
                } else {
                    points[*p]
                };
            }
            true
        });
        access.events = events;
    }
}
impl Access {
    fn unknown_call(&mut self, graph: &Storage, call: &Indirect, args: &[ExprId], result: ExprId) {
        let handle = self.handle(call.callee);
        self.require_deep_access(handle, call.span, AccessReason::UnprovenCall);
        // An open producer can return static storage even with no arguments.
        // Include the callable itself so retained captures participate in
        // the same publication and weak update as explicit arguments.
        self.nodes[call.result].external = true;
        let common = ExprId::fresh();
        self.retained.insert(self.stores.len());
        self.publish(handle, call.span);
        self.alias(handle, result);
        let mut sites = Vec::new();
        for (i, (&arg, &id)) in args.iter().zip(&call.args).enumerate() {
            if call.abstract_args.binary_search(&i).is_ok() {
                self.alias(arg, result);
                continue;
            }
            self.require_deep_access(arg, call.span, AccessReason::UnprovenCall);
            self.alias(arg, common);
            sites.extend_from_slice(graph.sites(id));
        }
        // The callee may retain a reference to a currently clean object.
        self.retained.insert(self.stores.len());
        self.publish(common, call.span);
        for role in graph.shared_slots(&sites) {
            let contents = ExprId::fresh();
            self.select(common, contents, role.clone());
            self.fork();
            self.checked_store(contents, common, call.span, role);
            self.join();
            self.alias(contents, result);
        }
        self.alias(common, result);
        self.boundary(Boundary::Panic);
    }
}

#[cfg(test)]
#[test]
fn call_storage_retired_writer_restores_checks() {
    let mut access = Access::default();
    let span = Span::new(0, 1, 1, 1);
    let f = ExprId::fresh();
    access.schedule(f, std::iter::empty(), ExprId::fresh(), span);
    let mut tree = Dispatch::new(&access);
    let writer = Some(Callback::Lambda(ExprId::fresh(), None));
    let reader = Some(Callback::Lambda(ExprId::fresh(), None));
    access.events.extend([
        Action::Control(Boundary::Enter),
        Action::Write(0),
        Action::Control(Boundary::Leave),
        Action::Control(Boundary::Enter),
        Action::Control(Boundary::Leave),
    ]);
    access
        .required
        .push((0, span, AccessReason::ElementWrite, Some(2)));
    tree.checks.push((1, 0..1));
    tree.frames[0].known.insert(writer, 1..4);
    tree.frames[0].live = vec![writer];
    // The first change discovers the reader and retires the writer.
    assert_eq!(tree.frames[0].replace(vec![reader]).len(), 2);
    tree.frames[0].known.insert(reader, 4..6);
    let (before, _) = tree.render(&access.events);
    assert!(!before.iter().any(|e| matches!(e, Action::Write(_))));
    // Both targets are now materialized. Only membership changes.
    assert_eq!(tree.frames[0].replace(vec![writer]).len(), 1);
    assert!(tree.frames[0].replace(vec![writer]).is_empty());
    let (after, points) = tree.render(&access.events);
    tree.finish(&mut access, after, &points);
    assert_eq!(access.required.len(), 1);
    let point = access.required[0].3.unwrap();
    assert!(matches!(access.events[point], Action::Write(0)));
}
