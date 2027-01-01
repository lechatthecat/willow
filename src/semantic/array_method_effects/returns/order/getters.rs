//! Pure ordered storage summaries shared by every invocation in an arena.
use super::Node as Term;
use super::*;
use storage::{Commit, Flow, Storage};

#[cfg(test)]
thread_local! { pub(crate) static GETTER_CERT_STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

pub(crate) struct Output(pub(crate) Vec<usize>);
impl Output {
    pub(crate) fn for_body(plan: &Plan, i: usize) -> Self {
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
    pub(crate) fn leaf(plan: &Plan, i: usize) -> Option<(Self, bool)> {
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
    pub(crate) fn collect(nodes: &[Term], exits: &[usize]) -> Self {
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
    pub(crate) fn contains_closure(&self, plan: &Plan, id: usize) -> bool {
        let body = &plan.bodies[id];
        if body.closures.is_empty() {
            return false;
        }
        let bindings: HashSet<_> = body.closures.iter().map(|c| c.value).collect();
        self.0.iter().any(|v| bindings.contains(v))
    }
}

// Resolve structural aliases only after ordered private-slot reconstruction.
// Sites keep their identity; ambiguous fields and cycles remain conservative.
fn normalize_projections(nodes: &mut [Term]) -> bool {
    let mut fields = HashMap::new();
    for (id, node) in nodes.iter().enumerate() {
        if let Term::Site(false, slots) = node {
            for (role, value) in slots {
                fields
                    .entry((id, role.clone()))
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some(*value));
            }
        }
    }
    let mut state = vec![0u8; nodes.len()];
    let mut resolved = vec![None; nodes.len()];
    let mut changed = false;
    for root in 0..nodes.len() {
        let mut todo = vec![(root, false)];
        while let Some((id, finish)) = todo.pop() {
            if state[id] == 2 {
                continue;
            }
            if !finish {
                if state[id] == 1 {
                    state[id] = 2;
                    continue;
                }
                state[id] = 1;
                todo.push((id, true));
                match &nodes[id] {
                    Term::Join(arms) if arms.len() == 1 => todo.push((arms[0], false)),
                    Term::Select(base, _) => todo.push((*base, false)),
                    _ => (),
                }
                continue;
            }
            let target = match &nodes[id] {
                Term::Join(arms) if arms.len() == 1 => resolved[arms[0]],
                Term::Select(base, role) => {
                    let Some(base) = resolved[*base] else {
                        state[id] = 2;
                        continue;
                    };
                    if matches!(role, Role::Field(_)) {
                        if let Some(Some(value)) = fields.get(&(base, role.clone())) {
                            if state[*value] != 2 {
                                todo.push((id, true));
                                todo.push((*value, false));
                                continue;
                            }
                            resolved[*value]
                        } else {
                            Some(id)
                        }
                    } else {
                        Some(id)
                    }
                }
                _ => Some(id),
            };
            resolved[id] = target;
            state[id] = 2;
        }
    }
    for id in 0..nodes.len() {
        if let Some(target) = resolved[id] {
            if target != id {
                let replacement = Term::Join(vec![target]);
                changed |= nodes[id] != replacement;
                nodes[id] = replacement;
            } else if let Term::Select(base, _) = &mut nodes[id]
                && let Some(target) = resolved[*base]
                && target != *base
            {
                *base = target;
                changed = true;
            }
        }
    }
    changed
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
    arity: usize,
    projections: Vec<usize>,
    nodes: Vec<Term>,
    fields: Vec<FieldOutput>,
    entries: Vec<(usize, Role, usize)>,
    // Each child has one result port per destination, even though its
    // source-level return is void.
    calls: HashMap<usize, (usize, usize)>,
    operands: Output,
    execution: Option<SetterExecution>,
}
struct SetterExecution {
    destinations: HashSet<(usize, Role)>,
    panic: bool,
}

// Audit executable terms independently of result liveness. A normal-exit
// transfer alone cannot account for writes before an exceptional exit.
fn private_execution(
    plan: &Plan,
    id: usize,
    call: impl FnMut(usize, &[usize]) -> Option<bool>,
    write: impl FnMut(usize, &Role) -> Option<()>,
) -> Option<bool> {
    private_execution_body(&plan.bodies[id], call, write)
}

fn private_execution_body(
    body: &Program,
    mut call: impl FnMut(usize, &[usize]) -> Option<bool>,
    mut write: impl FnMut(usize, &Role) -> Option<()>,
) -> Option<bool> {
    // Closure descriptors are inert. Invocations are still rejected below,
    // and output reconstruction separately rejects escaping closure identities.
    if !body.alternatives.is_empty() {
        return None;
    }
    let mut pending = body.exits.clone();
    let mut panic = false;
    for step in &body.steps {
        #[cfg(test)]
        GETTER_CERT_STEPS.set(GETTER_CERT_STEPS.get() + 1);
        match step {
            Step::Eval(v) => pending.push(*v),
            Step::Write(dst, role, value, _) => {
                write(*dst, role)?;
                pending.extend([*dst, *value]);
            }
            Step::Exit(_) => (),
            Step::Control(Boundary::Panic) => panic = true,
            Step::Control(
                Boundary::Fork
                | Boundary::Guard
                | Boundary::Discard
                | Boundary::Arm
                | Boundary::Join
                | Boundary::Enter
                | Boundary::Return
                | Boundary::Leave
                | Boundary::Break
                | Boundary::Continue
                | Boundary::While
                | Boundary::Test
                | Boundary::Repeat
                | Boundary::Done,
            ) => (),
            _ => return None,
        }
    }
    let mut seen = HashSet::new();
    while let Some(v) = pending.pop() {
        if !seen.insert(v) {
            continue;
        }
        #[cfg(test)]
        GETTER_CERT_STEPS.set(GETTER_CERT_STEPS.get() + 1);
        match &body.nodes[v] {
            Term::Call(f, args) => {
                panic |= call(*f, args)?;
                pending.extend(args);
            }
            Term::Join(arms) => pending.extend(arms),
            Term::Select(base, _) => pending.push(*base),
            Term::Site(_, fields) => pending.extend(fields.iter().map(|(_, v)| v)),
            Term::Parameter(_) | Term::Plain | Term::Named(_) => (),
            Term::Diverge => panic = true,
            Term::Unknown | Term::Acquired | Term::External => return None,
        }
    }
    Some(panic)
}

// Intern selector prefixes across the arena. These are input expressions,
// never storage instances; concrete identities are bound at each call.
#[derive(Default)]
struct Prefixes {
    nodes: Vec<Term>,
    interned: HashMap<Term, usize>,
}
struct PrefixState {
    roles: HashSet<Role>,
    storage: Storage,
    actuals: HashMap<(usize, Vec<usize>), Vec<usize>>,
}
impl Prefixes {
    fn intern(&mut self, node: Term) -> usize {
        if let Some(&id) = self.interned.get(&node) {
            return id;
        }
        let id = self.nodes.len();
        self.interned.insert(node.clone(), id);
        self.nodes.push(node);
        id
    }

    fn roles(body: &Program, setters: &HashMap<usize, Setter>) -> Option<HashSet<Role>> {
        let roles = std::cell::RefCell::new(HashSet::new());
        private_execution_body(
            body,
            |f, _| {
                let proof = setters.get(&f)?.execution.as_ref()?;
                roles
                    .borrow_mut()
                    .extend(proof.destinations.iter().map(|(_, r)| r.clone()));
                Some(proof.panic)
            },
            |_, role| {
                if matches!(role, Role::Any | Role::All) {
                    return None;
                }
                roles.borrow_mut().insert(role.clone());
                Some(())
            },
        )?;
        let roles = roles.into_inner();
        if roles.contains(&Role::Any) || roles.contains(&Role::All) {
            return None;
        }
        Some(roles)
    }

    // Materialize only demanded paths, sharing equal prefixes at this call.
    fn expressions(
        &self,
        roots: &[usize],
        args: &[usize],
        nodes: &mut Vec<Term>,
    ) -> Option<Vec<usize>> {
        let mut mapped = HashMap::new();
        let mut todo: Vec<_> = roots.iter().map(|&r| (r, false)).collect();
        while let Some((id, ready)) = todo.pop() {
            if mapped.contains_key(&id) {
                continue;
            }
            match &self.nodes[id] {
                Term::Parameter(p) => {
                    mapped.insert(id, *args.get(*p)?);
                }
                Term::Select(base, role) => {
                    if !ready {
                        todo.push((id, true));
                        todo.push((*base, false));
                        continue;
                    }
                    let value = nodes.len();
                    nodes.push(Term::Select(mapped[base], role.clone()));
                    mapped.insert(id, value);
                }
                _ => return None,
            }
        }
        roots.iter().map(|r| mapped.get(r).copied()).collect()
    }

    fn lift(
        &mut self,
        body: &Program,
        setters: &HashMap<usize, Setter>,
    ) -> Option<(Program, usize, Vec<usize>)> {
        let arity = body
            .nodes
            .iter()
            .filter_map(|n| {
                if let Term::Parameter(p) = n {
                    Some(p + 1)
                } else {
                    None
                }
            })
            .max()
            .unwrap_or(0);
        #[cfg(test)]
        if PREFIXES_DISABLED.get() {
            return Some((body.clone(), arity, Vec::new()));
        }
        let mut lifted = body.clone();
        let mut contexts = HashMap::new();
        for (id, node) in body.nodes.iter().enumerate() {
            if let Term::Call(f, args) = node
                && let Some(child) = setters.get(f)
                && !child.projections.is_empty()
            {
                if !body.binding_stable {
                    return None;
                }
                let key = (*f, args.clone());
                if !contexts.contains_key(&key) {
                    let mut bindings = args.get(..child.arity)?.to_vec();
                    bindings.extend(self.expressions(
                        &child.projections,
                        args,
                        &mut lifted.nodes,
                    )?);
                    contexts.insert(key.clone(), bindings);
                }
                lifted.nodes[id] = Term::Call(*f, contexts[&key].clone());
            }
        }
        if !body.binding_stable {
            return Some((lifted, arity, Vec::new()));
        }
        let Some(roles) = Self::roles(body, setters) else {
            return Some((lifted, arity, Vec::new()));
        };
        let mut paths = HashMap::new();
        let mut projections = Vec::new();
        let mut ports = HashMap::new();
        for start in 0..lifted.nodes.len() {
            let mut todo = vec![(start, false)];
            let mut visiting = HashSet::new();
            while let Some((id, ready)) = todo.pop() {
                if paths.contains_key(&id) {
                    continue;
                }
                if !ready && !visiting.insert(id) {
                    paths.insert(id, None);
                    continue;
                }
                if ready {
                    visiting.remove(&id);
                }
                let path = match &lifted.nodes[id] {
                    Term::Parameter(p) if *p < arity => Some(self.intern(Term::Parameter(*p))),
                    Term::Select(base, role)
                        if matches!(role, Role::Field(_)) && !roles.contains(role) =>
                    {
                        if !ready {
                            todo.push((id, true));
                            todo.push((*base, false));
                            continue;
                        }
                        paths
                            .get(base)
                            .copied()
                            .flatten()
                            .map(|p| self.intern(Term::Select(p, role.clone())))
                    }
                    _ => None,
                };
                paths.insert(id, path);
            }
        }
        for (id, node) in lifted.nodes.iter_mut().enumerate() {
            if matches!(node, Term::Select(..))
                && let Some(path) = paths[&id]
            {
                let next = projections.len();
                let port = *ports.entry(path).or_insert_with(|| {
                    projections.push(path);
                    next
                });
                *node = Term::Parameter(arity + port);
            }
        }
        Some((lifted, arity, projections))
    }

    // Prefix reads use original initializer state only when the entire caller
    // cannot change any traversed role or replace a root. Final destinations
    // are checked independently by the private-storage proof.
    fn actuals(
        &self,
        body: &Program,
        callee: usize,
        args: &[usize],
        setters: &HashMap<usize, Setter>,
        state: &mut Option<Option<PrefixState>>,
    ) -> Option<Vec<usize>> {
        let setter = &setters[&callee];
        if setter.projections.is_empty() {
            return Some(args.to_vec());
        }
        if !body.binding_stable {
            return None;
        }
        let state = state
            .get_or_insert_with(|| {
                Some(PrefixState {
                    roles: Self::roles(body, setters)?,
                    storage: local_storage(&body.nodes, &[]),
                    actuals: HashMap::new(),
                })
            })
            .as_mut()?;
        let key = (callee, args.to_vec());
        if let Some(values) = state.actuals.get(&key) {
            return Some(values.clone());
        }
        let roles = &state.roles;
        let storage = &state.storage;
        let mut mapped = HashMap::new();
        let mut todo: Vec<_> = setter.projections.iter().map(|&r| (r, false)).collect();
        while let Some((id, ready)) = todo.pop() {
            if mapped.contains_key(&id) {
                continue;
            }
            let value = match &self.nodes[id] {
                Term::Parameter(p) => *args.get(*p)?,
                Term::Select(base, role) => {
                    if roles.contains(role) || matches!(role, Role::Any | Role::All) {
                        return None;
                    }
                    if !ready {
                        todo.push((id, true));
                        todo.push((*base, false));
                        continue;
                    }
                    let base = mapped[base];
                    let [site] = storage.sites(base) else {
                        return None;
                    };
                    if storage.incomplete(base) {
                        return None;
                    }
                    let Term::Site(false, slots) = &body.nodes[*site] else {
                        return None;
                    };
                    let mut matching = slots.iter().filter(|(r, _)| r == role);
                    let value = matching.next()?.1;
                    if matching.next().is_some() {
                        return None;
                    }
                    value
                }
                _ => return None,
            };
            mapped.insert(id, value);
        }
        let mut values = args.get(..setter.arity)?.to_vec();
        values.extend(setter.projections.iter().map(|r| mapped[r]));
        state.actuals.insert(key, values.clone());
        Some(values)
    }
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
    fn collect(
        plan: &Plan,
        id: usize,
        known: &HashMap<usize, Self>,
        prefixes: &mut Prefixes,
    ) -> Option<Self> {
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
        let (lifted, arity, projections) = prefixes.lift(body, known)?;
        let body = &lifted;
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
        let destinations = std::cell::RefCell::new(HashSet::new());
        let panic = private_execution_body(
            body,
            |callee, args| {
                let proof = known.get(&callee)?.execution.as_ref()?;
                for (slot, role) in &proof.destinations {
                    let Term::Parameter(target) = body.nodes[*args.get(*slot)?] else {
                        return None;
                    };
                    destinations.borrow_mut().insert((target, role.clone()));
                }
                Some(proof.panic)
            },
            |dst, role| {
                let Term::Parameter(target) = body.nodes[dst] else {
                    return None;
                };
                destinations.borrow_mut().insert((target, role.clone()));
                Some(())
            },
        );
        let execution = panic.map(|panic| SetterExecution {
            destinations: destinations.into_inner(),
            panic,
        });
        Some(Self {
            arity,
            projections,
            nodes,
            fields,
            entries,
            calls,
            operands,
            execution,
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
pub(crate) fn local_storage(nodes: &[Term], steps: &[Step]) -> Storage {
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
    prefixes: &Prefixes,
) -> Option<HashSet<usize>> {
    let body = &plan.bodies[id];
    let mut writes = HashMap::<usize, HashMap<Role, Vec<Commit>>>::new();
    let mut reads = Reads::new();
    let mut external = HashSet::new();
    let mut storage = None;
    let mut delegated = false;
    let mut prefix_state = None;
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
                    let args = prefixes.actuals(body, *f, args, setters, &mut prefix_state)?;
                    let values =
                        bind_setter(setters, *f, &args, nodes, &mut reads, point, &external)?;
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
pub(crate) fn selector(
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
pub(crate) struct Factory {
    pub(crate) nodes: Vec<Term>,
    pub(crate) exits: Vec<usize>,
    pub(crate) output: Output,
}

impl Factory {
    fn collect(
        plan: &Plan,
        id: usize,
        setters: &HashMap<usize, Setter>,
        prefixes: &Prefixes,
    ) -> Option<Self> {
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
        private_slots(plan, id, &mut nodes, setters, prefixes)?;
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
                .any(|site| matches!(nodes[*site], Term::Site(false, _)))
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
pub(crate) struct Getter {
    pub(crate) extended: Option<Vec<Term>>,
    pub(crate) operands: Output,
    pub(crate) calls: Vec<usize>,
    pub(crate) results: Vec<usize>,
    pub(crate) projected: bool,
    pub(crate) elision: Option<bool>,
    exclusive: bool,
    allocating: bool,
}

impl Getter {
    fn collect(
        plan: &Plan,
        id: usize,
        known: &HashMap<usize, Self>,
        setters: &HashMap<usize, Setter>,
        prefixes: &Prefixes,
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
        private_slots(plan, id, &mut nodes, setters, prefixes)?;
        let normalized = normalize_projections(&mut nodes);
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
        let mut occurrences = Vec::new();
        let wanted: HashSet<_> = calls.iter().copied().collect();
        let mut mapped = HashSet::new();
        for (step, operation) in body.steps.iter().enumerate() {
            if let Step::Eval(v) = operation
                && wanted.contains(v)
            {
                mapped.insert(*v);
                occurrences.push(step);
            }
        }
        let exclusive = mapped.len() == wanted.len()
            && body.exclusive_steps(&occurrences)
            && calls.iter().all(|&v| {
                let Term::Call(child, _) = nodes[v] else {
                    unreachable!()
                };
                known[&child].exclusive
            });
        let allocating = operands
            .0
            .iter()
            .any(|&v| matches!(nodes[v], Term::Site(..)))
            || calls.iter().any(|&v| {
                let Term::Call(child, _) = nodes[v] else {
                    unreachable!()
                };
                known[&child].allocating
            });
        if allocating && !exclusive {
            return None;
        }
        // Borrowed-only exports cannot merge independently allocated results.
        // Every setter destination, including exceptional-only writes, must
        // be private before its execution can be replaced by the result graph.
        let elision = if operands
            .0
            .iter()
            .any(|&v| matches!(nodes[v], Term::Site(..)))
        {
            None
        } else {
            let storage = local_storage(&body.nodes, &body.steps);
            let private = |dst| {
                let [site] = storage.sites(dst) else {
                    return None;
                };
                (!storage.incomplete(dst) && matches!(body.nodes[*site], Term::Site(false, _)))
                    .then_some(())
            };
            let mut prefix_state = None;
            private_execution(
                plan,
                id,
                |callee, args| {
                    if let Some(setter) = setters.get(&callee) {
                        let proof = setter.execution.as_ref()?;
                        let args =
                            prefixes.actuals(body, callee, args, setters, &mut prefix_state)?;
                        for (slot, _) in &proof.destinations {
                            private(*args.get(*slot)?)?;
                        }
                        Some(proof.panic)
                    } else {
                        known.get(&callee)?.elision
                    }
                },
                |dst, _| private(dst),
            )
        };
        Some(Self {
            // Delegated reads can introduce new terms, and private
            // installations can change the contents of existing sites.
            extended: (normalized
                || operands
                    .0
                    .iter()
                    .any(|&v| v >= body.nodes.len() || matches!(nodes[v], Term::Site(..))))
            .then_some(nodes),
            operands,
            calls,
            results,
            projected,
            elision,
            exclusive,
            allocating,
        })
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static PREFIXES_DISABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(crate) static GETTER_ANALYSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static GETTER_SUMMARY_NODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static GETTER_SUBSTITUTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static GETTER_RETAINED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static GETTER_JOIN_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Default)]
pub(crate) struct Normalized {
    pub nodes: Vec<Term>,
    pub roots: HashMap<usize, usize>,
}
#[derive(Default)]
struct Composer {
    graph: Normalized,
    interned: HashMap<Term, usize>,
    contexts: HashMap<Vec<Option<usize>>, usize>,
    substitutions: HashMap<(usize, usize), usize>,
}
impl Composer {
    fn node(&mut self, mut node: Term) -> usize {
        if let Term::Join(inputs) = &mut node {
            let mut flat = Vec::new();
            for &i in inputs.iter() {
                match &self.graph.nodes[i] {
                    Term::Join(arms) => flat.extend(arms),
                    _ => flat.push(i),
                }
            }
            #[cfg(test)]
            GETTER_JOIN_WORK.set(GETTER_JOIN_WORK.get() + flat.len());
            flat.sort_unstable();
            flat.dedup();
            if let [only] = flat.as_slice() {
                return *only;
            }
            *inputs = flat;
        }
        if let Some(id) = self.interned.get(&node) {
            return *id;
        }
        let id = self.graph.nodes.len();
        self.interned.insert(node.clone(), id);
        self.graph.nodes.push(node);
        #[cfg(test)]
        GETTER_SUMMARY_NODES.set(GETTER_SUMMARY_NODES.get() + 1);
        id
    }
    fn substitute(&mut self, root: usize, args: &[Option<usize>]) -> Option<usize> {
        let next = self.contexts.len();
        let context = *self.contexts.entry(args.to_vec()).or_insert(next);
        let mut pending = vec![(root, false)];
        while let Some((id, ready)) = pending.pop() {
            if self.substitutions.contains_key(&(id, context)) {
                continue;
            }
            let node = self.graph.nodes[id].clone();
            if !ready {
                pending.push((id, true));
                match &node {
                    Term::Select(base, _) => pending.push((*base, false)),
                    Term::Join(arms) => pending.extend(arms.iter().map(|i| (*i, false))),
                    _ => (),
                }
                continue;
            }
            let value = match node {
                Term::Parameter(slot) => args.get(slot).copied().flatten()?,
                Term::Select(base, role) => {
                    self.node(Term::Select(self.substitutions[&(base, context)], role))
                }
                Term::Join(arms) => self.node(Term::Join(
                    arms.iter()
                        .map(|i| self.substitutions[&(*i, context)])
                        .collect(),
                )),
                _ => return None,
            };
            self.substitutions.insert((id, context), value);
            #[cfg(test)]
            GETTER_SUBSTITUTIONS.set(GETTER_SUBSTITUTIONS.get() + 1);
        }
        self.substitutions.get(&(root, context)).copied()
    }
    fn getter(&mut self, plan: &Plan, id: usize, getter: &Getter) -> Option<usize> {
        getter.elision?;
        let nodes = getter.extended.as_ref().unwrap_or(&plan.bodies[id].nodes);
        let mut mapped = HashMap::<usize, Option<usize>>::new();
        for &i in &getter.operands.0 {
            // Erased or unsupported actuals may occupy unused formal slots.
            // Keep them unknown; substitution fails if an output demands one.
            let value = (|| {
                let node = match &nodes[i] {
                    Term::Parameter(slot) => Term::Parameter(*slot),
                    Term::Select(base, role) => {
                        Term::Select(mapped.get(base).copied().flatten()?, role.clone())
                    }
                    Term::Join(arms) => Term::Join(
                        arms.iter()
                            .map(|v| mapped.get(v).copied().flatten())
                            .collect::<Option<Vec<_>>>()?,
                    ),
                    _ => return None,
                };
                Some(self.node(node))
            })();
            mapped.insert(i, value);
        }
        let mut outputs = getter
            .results
            .iter()
            .map(|i| mapped.get(i).copied().flatten())
            .collect::<Option<Vec<_>>>()?;
        for &call in &getter.calls {
            let Term::Call(child, inputs) = &nodes[call] else {
                return None;
            };
            let root = *self.graph.roots.get(child)?;
            let args = inputs
                .iter()
                .map(|i| mapped.get(i).copied().flatten())
                .collect::<Vec<_>>();
            outputs.push(self.substitute(root, &args)?);
        }
        Some(self.node(Term::Join(outputs)))
    }
}

pub(crate) struct Analysis {
    pub factories: Arc<HashMap<usize, Factory>>,
    pub getters: Arc<HashMap<usize, Getter>>,
    pub normalized: Arc<Normalized>,
}
impl Analysis {
    pub fn get(plan: &Plan) -> &Self {
        plan.bodies.summaries.get_or_init(|| Self::collect(plan))
    }
    fn collect(plan: &Plan) -> Self {
        #[cfg(test)]
        GETTER_ANALYSES.set(GETTER_ANALYSES.get() + 1);
        let mut composer = Composer::default();
        let mut incoming = vec![Vec::new(); plan.bodies.len()];
        let mut remaining = vec![0usize; plan.bodies.len()];
        for (owner, body) in plan.bodies.iter().enumerate() {
            let mut children = body.alternatives.clone();
            for step in &body.steps {
                if let Step::Eval(v) = step
                    && let Term::Call(child, _) = body.nodes[*v]
                {
                    children.push(child);
                }
            }
            for child in children {
                incoming[child].push(owner);
                remaining[owner] += 1;
            }
        }
        let mut ready: Vec<_> = (0..remaining.len())
            .filter(|i| remaining[*i] == 0)
            .collect();
        let mut setters = HashMap::new();
        let mut prefixes = Prefixes::default();
        let mut factories = HashMap::new();
        let mut getters = HashMap::new();
        while let Some(i) = ready.pop() {
            if let Some(factory) = Factory::collect(plan, i, &setters, &prefixes) {
                getters.insert(
                    i,
                    Getter {
                        extended: Some(factory.nodes.clone()),
                        operands: Output(factory.output.0.clone()),
                        calls: Vec::new(),
                        results: factory.exits.clone(),
                        projected: true,
                        elision: None,
                        exclusive: true,
                        allocating: true,
                    },
                );
                factories.insert(i, factory);
            } else if let Some(setter) = Setter::collect(plan, i, &setters, &mut prefixes) {
                setters.insert(i, setter);
            } else if let Some(getter) = Getter::collect(plan, i, &getters, &setters, &prefixes) {
                if let Some(root) = composer.getter(plan, i, &getter) {
                    composer.graph.roots.insert(i, root);
                }
                getters.insert(i, getter);
            }
            for &owner in &incoming[i] {
                remaining[owner] -= 1;
                if remaining[owner] == 0 {
                    ready.push(owner);
                }
            }
        }
        #[cfg(test)]
        {
            let node_units = |nodes: &[Term]| {
                let mut units = nodes.len();
                for node in nodes {
                    node.each(|_| units += 1);
                }
                units
            };
            let mut units = node_units(&composer.graph.nodes) + composer.graph.roots.len();
            for getter in getters.values() {
                units += getter.operands.0.len() + getter.results.len() + getter.calls.len();
                if let Some(nodes) = &getter.extended {
                    units += node_units(nodes);
                }
            }
            for factory in factories.values() {
                units += node_units(&factory.nodes) + factory.exits.len() + factory.output.0.len();
            }
            GETTER_RETAINED.set(GETTER_RETAINED.get() + units);
        }
        Self {
            factories: Arc::new(factories),
            getters: Arc::new(getters),
            normalized: Arc::new(composer.graph),
        }
    }
}

#[cfg(test)]
mod projection_normalization_tests {
    use super::*;

    #[test]
    fn structural_projection_preserves_identity_and_unknowns() {
        let field = Role::Field("value".into());
        let mut nodes = vec![
            Term::Parameter(0),
            Term::Site(false, vec![(field.clone(), 0)]),
            Term::Join(vec![1]),
            Term::Select(2, field.clone()),
            Term::Site(false, vec![(field.clone(), 0), (field.clone(), 1)]),
            Term::Select(4, field.clone()),
            Term::Join(vec![7]),
            Term::Join(vec![6]),
            Term::Select(6, field.clone()),
            Term::Site(true, vec![(field.clone(), 0)]),
            Term::Select(9, field.clone()),
            Term::Join(vec![0, 1]),
            Term::Select(11, field),
        ];
        let original = nodes.clone();
        assert!(normalize_projections(&mut nodes));
        assert_eq!(nodes[3], Term::Join(vec![0]));
        for id in [0, 1, 4, 5, 6, 7, 8, 9, 10, 11, 12] {
            assert_eq!(nodes[id], original[id], "node {id}");
        }
        assert!(!normalize_projections(&mut nodes));
    }
}

#[cfg(test)]
#[test]
fn allocating_getter_rejects_sequential_descendant() {
    use super::Program;
    let leaf = Program {
        nodes: vec![
            Term::Parameter(0),
            Term::Site(false, vec![(Role::Field("row".into()), 0)]),
            Term::Join(vec![1]),
        ],
        exits: vec![2],
        ..Default::default()
    };
    let sequential = Program {
        nodes: vec![
            Term::Parameter(0),
            Term::Call(0, vec![0]),
            Term::Call(0, vec![0]),
            Term::Join(vec![1, 2]),
        ],
        steps: vec![Step::Eval(1), Step::Eval(2)],
        exits: vec![3],
        ..Default::default()
    };
    let parent = Program {
        nodes: vec![Term::Parameter(0), Term::Call(1, vec![0])],
        steps: vec![Step::Eval(1)],
        exits: vec![1],
        ..Default::default()
    };
    let plan = Plan {
        root: 2,
        entry_panic: false,
        bodies: Arc::new(vec![leaf, sequential, parent].into()),
        write_labels: Default::default(),
    };
    let analysis = Analysis::get(&plan);
    assert!(analysis.factories.contains_key(&0));
    assert!(analysis.getters.contains_key(&0));
    assert!(!analysis.getters.contains_key(&1));
    assert!(!analysis.getters.contains_key(&2));
}
