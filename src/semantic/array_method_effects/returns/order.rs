//! Keep read locations symbolic until actual argument identity is known.
//! Body-local node numbers address all outputs, stores and reads together.
use super::*;
use storage::{Boundary, ControlStream};
pub(crate) mod getters;
mod inputs;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum WriteWitness {
    Ordinary(Option<String>),
    Synchronized,
    /// A joined operation may need both receiver permission and payload transfer.
    Mixed,
}

impl WriteWitness {
    fn merge(&mut self, other: &Self) {
        if self != other {
            *self = if matches!((&*self, other), (Self::Ordinary(_), Self::Ordinary(_))) {
                Self::Ordinary(None)
            } else {
                Self::Mixed
            };
        }
    }
    pub(crate) fn transfers_payload(&self) -> bool {
        matches!(self, Self::Synchronized | Self::Mixed)
    }

    pub(crate) fn as_ref(&self) -> Option<&String> {
        match self {
            Self::Ordinary(label) => label.as_ref(),
            Self::Synchronized | Self::Mixed => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum Step {
    Eval(Id),
    CallEdge(Id),
    // Callee, argument terms, result, and explicit mutable argument positions.
    Invoke(Id, Vec<Id>, Id, Vec<usize>),
    Writable(Id),
    // No caller witness is needed for a direct write through an
    // immutable Array formal, already rejected at the declaration.
    Write(Id, Role, Id, Option<Span>),
    Control(Boundary),
    // Index in Program::exits, independent of local node renumbering.
    // Synthetic exits (e.g. propagation) retain an unfiltered edge.
    Exit(Option<usize>),
}

impl ControlStream for Step {
    fn control(b: Boundary) -> Self {
        if b == Boundary::Return {
            Self::Exit(None)
        } else {
            Self::Control(b)
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Program {
    pub nodes: Vec<Node>,
    pub steps: Vec<Step>,
    pub exits: Vec<Id>,
    pub alternatives: Vec<Id>,
    pub closures: Vec<Closure>,
    #[serde(default)]
    pub binding_stable: bool,
    #[serde(default)]
    pub borrowed_parameters: std::collections::BTreeMap<usize, Span>,
    #[serde(default)]
    // Defaults collected before contextual lambda typing, overridable only
    // by a checked mutable argument at one invocation.
    pub inferred_parameters: std::collections::BTreeSet<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) struct Closure {
    pub value: Id,
    pub body: Id,
    pub captures: Vec<Id>,
}

#[cfg(test)]
thread_local! { pub(crate) static FORWARD_BINDINGS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

#[derive(Clone)]
enum NormalResult {
    Parameter(usize),
    Closure(Id, Vec<Id>),
    Value(Node),
    Invoke(Id, Vec<Id>),
}
#[derive(Clone)]
struct NormalProof {
    nodes: Vec<NormalResult>,
    root: Id,
}

type Port = (Id, Id);
type ForwardKey = (Id, Vec<Port>);
fn forwarding(
    key: ForwardKey,
    graph: &storage::Storage,
    bindings: &HashMap<Id, (Id, Vec<Port>)>,
    proofs: &HashMap<Id, Option<Arc<NormalProof>>>,
    cache: &mut HashMap<ForwardKey, Option<Vec<Port>>>,
    active: &mut HashSet<Id>,
) -> Option<Vec<Port>> {
    if let Some(value) = cache.get(&key) {
        return value.clone();
    }
    #[cfg(test)]
    FORWARD_BINDINGS.set(FORWARD_BINDINGS.get() + 1);
    if !active.insert(key.0) {
        return None;
    }
    let result = (|| {
        let proof = proofs.get(&key.0)?.as_ref()?;
        let mut values: Vec<Vec<Port>> = Vec::new();
        for node in &proof.nodes {
            let mut value = match node {
                NormalResult::Parameter(p) => vec![*key.1.get(*p)?],
                NormalResult::Value(Node::Join(arms)) => arms
                    .iter()
                    .flat_map(|i| values[*i].iter().copied())
                    .collect(),
                NormalResult::Invoke(target, args) => {
                    let args = args
                        .iter()
                        .map(|i| {
                            let [v] = values[*i].as_slice() else {
                                return None;
                            };
                            Some(*v)
                        })
                        .collect::<Option<Vec<_>>>()?;
                    let mut out = Vec::new();
                    for target in &values[*target] {
                        if !bindings.contains_key(&target.0) {
                            return None;
                        }
                        if graph.sites(target.0).is_empty() {
                            return None;
                        }
                        for site in graph.sites(target.0) {
                            let (body, captures) = bindings.get(site)?;
                            let actuals = args.iter().chain(captures).copied().collect();
                            out.extend(forwarding(
                                (*body, actuals),
                                graph,
                                bindings,
                                proofs,
                                cache,
                                active,
                            )?);
                        }
                    }
                    out
                }
                // Allocation and evaluated reads retain their invocation
                // identity and reaching memory in the general graph.
                _ => return None,
            };
            value.sort_unstable();
            value.dedup();
            values.push(value);
        }
        Some(values[proof.root].clone())
    })();
    active.remove(&key.0);
    // Only complete proofs are stable when new callable facts arrive.
    if result.is_some() {
        cache.insert(key, result.clone());
    }
    result
}

pub(crate) struct BodyArena {
    programs: Vec<Program>,
    summaries: std::sync::OnceLock<getters::Analysis>,
}
impl From<Vec<Program>> for BodyArena {
    fn from(programs: Vec<Program>) -> Self {
        Self {
            programs,
            summaries: Default::default(),
        }
    }
}
impl std::ops::Deref for BodyArena {
    type Target = Vec<Program>;
    fn deref(&self) -> &Self::Target {
        &self.programs
    }
}
impl std::fmt::Debug for BodyArena {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.programs.fmt(f)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Plan {
    pub root: Id,
    pub entry_panic: bool,
    pub bodies: Arc<BodyArena>,
    pub write_labels: Arc<HashMap<Span, WriteWitness>>,
}

// Shared source spans can represent several complete generic/dispatch contexts.
// Join their executions in one arena rather than discarding ordered evidence.
pub(crate) fn join_orders(facts: &mut [Effect], entries: &[(Span, usize)]) {
    let mut indices = HashMap::new();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for &(span, index) in entries {
        let group = *indices.entry(span).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[group].push(index);
    }
    let mut arena: Option<Arc<BodyArena>> = None;
    let mut wrappers = Vec::new();
    let mut assignments = Vec::new();
    for group in groups {
        if group.len() < 2 {
            continue;
        }
        let Some(first) = facts[group[0]].order.as_ref() else {
            continue;
        };
        if group.iter().any(|&i| {
            facts[i]
                .order
                .as_ref()
                .is_none_or(|p| !Arc::ptr_eq(&p.bodies, &first.bodies))
        }) {
            continue;
        }
        let mut roots: Vec<_> = group
            .iter()
            .map(|&i| facts[i].order.as_ref().expect("complete plan group").root)
            .collect();
        let mut seen = HashSet::new();
        roots.retain(|root| seen.insert(*root));
        let panic = group.iter().any(|&i| {
            facts[i]
                .order
                .as_ref()
                .expect("complete plan group")
                .entry_panic
        });
        let root = if roots.len() == 1 {
            roots[0]
        } else {
            if arena
                .as_ref()
                .is_some_and(|a| !Arc::ptr_eq(a, &first.bodies))
            {
                continue;
            }
            arena.get_or_insert_with(|| first.bodies.clone());
            let root = first.bodies.len() + wrappers.len();
            wrappers.push(Program {
                binding_stable: roots.iter().all(|i| first.bodies[*i].binding_stable),
                alternatives: roots,
                ..Default::default()
            });
            root
        };
        assignments.push((group, root, panic));
    }
    if let Some(old) = arena {
        // Exactly one arena copy, shared by every exported plan. Internal edges
        // are indices; callback environment arenas remain separate namespaces.
        let mut bodies = old.programs.clone();
        bodies.extend(wrappers);
        let bodies: Arc<BodyArena> = Arc::new(bodies.into());
        for fact in facts.iter_mut() {
            if let Some(plan) = &mut fact.order
                && Arc::ptr_eq(&plan.bodies, &old)
            {
                plan.bodies = bodies.clone();
            }
            for input in fact.callbacks.values_mut().flatten() {
                let plan = match input {
                    CallableInput::Closure(plan) | CallableInput::Environment { plan, .. } => plan,
                    CallableInput::Named(_) => continue,
                };
                if Arc::ptr_eq(&plan.bodies, &old) {
                    plan.bodies = bodies.clone();
                }
            }
        }
    }
    for (group, root, panic) in assignments {
        let mut labels = facts[group[0]]
            .order
            .as_ref()
            .expect("complete order group")
            .write_labels
            .clone();
        for index in &group {
            let other = &facts[*index]
                .order
                .as_ref()
                .expect("complete order group")
                .write_labels;
            if !Arc::ptr_eq(&labels, other) {
                for (at, label) in other.iter() {
                    Arc::make_mut(&mut labels)
                        .entry(*at)
                        .and_modify(|old| old.merge(label))
                        .or_insert_with(|| label.clone());
                }
            }
        }
        for index in group {
            let plan = facts[index].order.as_mut().expect("complete plan group");
            plan.root = root;
            plan.entry_panic = panic;
            plan.write_labels = labels.clone();
        }
    }
}

fn environment_arena(
    inputs: &[ClosedInput],
    programs: &[Program],
    extra: &[Program],
) -> Arc<BodyArena> {
    Arc::new(
        if inputs.iter().any(|(_, _, actuals)| {
            actuals
                .iter()
                .any(|(_, target)| matches!(target, Err((_, Some(_)))))
        }) {
            programs.iter().chain(extra).cloned().collect()
        } else {
            Vec::new()
        }
        .into(),
    )
}

// Number only the bodies reachable from the artifact's ordered roots.
// Arena addresses identify input namespaces during collection only.
// Neither these addresses nor unrelated declaration numbers are encoded.
#[derive(Default)]
struct Programs {
    ids: HashMap<(*const BodyArena, Id), Id>,
    bodies: Vec<Program>,
    write_labels: std::collections::BTreeMap<Span, WriteWitness>,
    label_arenas: HashSet<*const HashMap<Span, WriteWitness>>,
    used_writes: HashSet<Span>,
}
#[cfg(test)]
thread_local! {
    pub(crate) static JOURNAL_BODIES:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
}
impl Programs {
    fn insert(&mut self, plan: &Plan) -> (Id, bool) {
        if self.label_arenas.insert(Arc::as_ptr(&plan.write_labels)) {
            for (at, label) in plan.write_labels.iter() {
                self.write_labels
                    .entry(*at)
                    .and_modify(|old| old.merge(label))
                    .or_insert_with(|| label.clone());
            }
        }
        let arena = Arc::as_ptr(&plan.bodies);
        let mut todo = VecDeque::new();
        let link = |id, ids: &mut HashMap<_, _>, todo: &mut VecDeque<_>| {
            let next = ids.len();
            *ids.entry((arena, id)).or_insert_with(|| {
                todo.push_back(id);
                next
            })
        };
        let root = link(plan.root, &mut self.ids, &mut todo);
        while let Some(i) = todo.pop_front() {
            #[cfg(test)]
            JOURNAL_BODIES.set(JOURNAL_BODIES.get() + 1);
            let mut p = plan.bodies[i].clone();
            for step in &p.steps {
                if let Step::Write(_, _, _, Some(at)) = step {
                    self.used_writes.insert(*at);
                }
            }
            let mut bind = |id: &mut Id| *id = link(*id, &mut self.ids, &mut todo);
            for node in &mut p.nodes {
                if let Node::Call(id, _) = node {
                    bind(id);
                }
            }
            for closure in &mut p.closures {
                bind(&mut closure.body);
            }
            p.alternatives.iter_mut().for_each(bind);
            self.bodies.push(p);
        }
        (root, plan.entry_panic)
    }
}

pub(crate) fn method_fingerprint(
    methods: impl Iterator<Item = Option<Effect>>,
) -> serde_json::Value {
    let mut table = Programs::default();
    let mut arenas = HashMap::new();
    let mut nodes = Vec::new();
    let mut link = |summary: super::Summary| {
        let mapped = arenas.entry(Arc::as_ptr(&summary.nodes)).or_default();
        append_nodes(&summary.nodes, summary.root, mapped, &mut nodes)
    };
    let roots: Vec<_> = methods
        .map(|effect| {
            effect.map(|mut effect| {
                let root = effect.order.take().map(|plan| table.insert(&plan));
                let callbacks: Vec<_> = std::mem::take(&mut effect.callbacks)
                    .into_iter()
                    .map(|(slot, inputs)| {
                        let values: Vec<Result<_, _>> = inputs
                            .into_iter()
                            .map(|input| match input {
                                CallableInput::Named(span) => Ok(span),
                                CallableInput::Closure(plan) => Err((table.insert(&plan), None)),
                                CallableInput::Environment { plan, value, call } => {
                                    Err((table.insert(&plan), Some((value, call))))
                                }
                            })
                            .collect();
                        (slot, values)
                    })
                    .collect();
                let summary = effect.summary.take().map(&mut link);
                let replacements: Vec<_> = std::mem::take(&mut effect.replacements)
                    .into_iter()
                    .map(|(slot, values)| {
                        (slot, values.into_iter().map(&mut link).collect::<Vec<_>>())
                    })
                    .collect();
                let installations: Vec<_> = std::mem::take(&mut effect.installations)
                    .into_iter()
                    .map(
                        |Installation {
                             group,
                             target,
                             path,
                             role,
                             value,
                             inputs,
                         }| {
                            (group, target, path, role, link(value), inputs)
                        },
                    )
                    .collect();
                (
                    effect,
                    root,
                    callbacks,
                    summary,
                    replacements,
                    installations,
                )
            })
        })
        .collect();
    serde_json::to_value((
        roots,
        table.bodies,
        nodes,
        table
            .write_labels
            .into_iter()
            .filter(|(at, _)| table.used_writes.contains(at))
            .collect::<Vec<_>>(),
    ))
    .expect("call dependencies")
}
impl Plan {
    fn local(&self) -> (Vec<Program>, Vec<(Span, WriteWitness)>) {
        let mut table = Programs::default();
        table.insert(self);
        (
            table.bodies,
            table
                .write_labels
                .into_iter()
                .filter(|(at, _)| table.used_writes.contains(at))
                .collect(),
        )
    }
}
impl PartialEq for Plan {
    fn eq(&self, other: &Self) -> bool {
        self.entry_panic == other.entry_panic
            && (Arc::ptr_eq(&self.bodies, &other.bodies)
                && Arc::ptr_eq(&self.write_labels, &other.write_labels)
                && self.root == other.root
                || self.local() == other.local())
    }
}
impl Eq for Plan {}
impl serde::Serialize for Plan {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        (self.entry_panic, self.local()).serialize(s)
    }
}
impl<'de> serde::Deserialize<'de> for Plan {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let (entry_panic, (bodies, labels)) =
            <(bool, (Vec<Program>, Vec<(Span, WriteWitness)>))>::deserialize(d)?;
        Ok(Self {
            root: 0,
            entry_panic,
            bodies: Arc::new(bodies.into()),
            write_labels: Arc::new(labels.into_iter().collect()),
        })
    }
}

// Intern operator nodes only once their inputs have been numbered in
// control-flow order. References to a saved expression reuse its result,
// including the versions of any loads that supplied its operands.
#[derive(Default)]
struct ScalarNumbers {
    // Structural equality is evidence for an observed scalar only. Never
    // substitute a temporary allocation in a call, store or return.
    observations: HashMap<Id, (Id, Option<usize>)>,
    // Even a private write can invalidate the contents of a temporary
    // without changing the caller-visible memory version.
    mutation: usize,
    forwarded: HashMap<Id, Subscript>,
    interned: HashMap<(Operator, [Subscript; 2]), usize>,
    resolved: HashMap<usize, Subscript>,
    agreements: HashMap<usize, Subscript>,
    pending: Vec<usize>,
}

impl ScalarNumbers {
    fn agreement(&self, key: Subscript) -> Option<Subscript> {
        let Subscript::Operation(i) = key else {
            return None;
        };
        self.agreements.get(&i).copied()
    }

    fn apply(
        &mut self,
        op: Operator,
        a: Option<Subscript>,
        b: Option<Subscript>,
    ) -> Option<Subscript> {
        if op == Operator::Choice
            && let Some(k) = b.and_then(|k| self.agreement(k))
        {
            return Some(k);
        }
        #[cfg(test)]
        storage::measure(|m| m.operands += 2);
        let args = [a?, b?];
        let next = self.interned.len();
        let id = *self.interned.entry((op, args)).or_insert(next);
        // Keep the complete pattern and guard key until every arm has
        // contributed. A disagreement cannot be undone by a later arm.
        let [left, right] = args;
        let common = match op {
            Operator::Branches if left == right => Some(left),
            Operator::PatternBody => Some(right),
            Operator::MatchArm if left == Subscript::Constructor => self.agreement(right),
            Operator::MatchArm => self
                .agreement(left)
                .filter(|&v| self.agreement(right) == Some(v)),
            _ => None,
        };
        if let Some(v) = common {
            self.agreements.insert(id, v);
        }
        Some(Subscript::Operation(id))
    }

    fn number(&mut self, key: Subscript, keys: &Subscripts, numbers: &[Id]) -> Subscript {
        if let Subscript::Operation(root) = key {
            self.pending.push(root);
        }
        while let Some(&id) = self.pending.last() {
            if !self.resolved.contains_key(&id) {
                let (op, args) = keys.operations[id];
                if let Some(child) = args.iter().find_map(|a| match a {
                    Subscript::Operation(i) if !self.resolved.contains_key(i) => Some(*i),
                    _ => None,
                }) {
                    self.pending.push(child);
                    continue;
                }
                // Only the receiver of a resolved observation can use
                // content equality. Store arguments retain their identities.
                let [receiver, rhs] = args;
                let lhs = if op == Operator::Argument {
                    self.receiver(receiver, Some(keys))
                } else {
                    None
                };
                let args = [
                    lhs.unwrap_or_else(|| self.canonical(receiver, numbers)),
                    self.canonical(rhs, numbers),
                ];
                let k = self
                    .apply(op, Some(args[0]), Some(args[1]))
                    .expect("both operands are known");
                self.resolved.insert(id, k);
            }
            self.pending.pop();
        }
        self.canonical(key, numbers)
    }

    fn write<'a>(
        &mut self,
        (base, role, value, at): (Id, &'a Role, Id, Option<Span>),
        indices: Option<&Subscripts>,
        numbers: &[Id],
    ) -> Transition<'a> {
        let [index, scalar] = indices
            .and_then(|keys| {
                let operands = keys.writes.get(&at?)?;
                Some(operands.map(|v| v.map(|k| self.number(k, keys, numbers))))
            })
            .unwrap_or_default();
        let value = scalar.unwrap_or_else(|| self.canonical(Subscript::Value(value), numbers));
        Transition::Write(
            numbers[base],
            role,
            value,
            at.is_some_and(|span| !indices.is_some_and(|keys| keys.local.contains(&span))),
            index,
        )
    }

    fn receiver(&self, operand: Subscript, keys: Option<&Subscripts>) -> Option<Subscript> {
        let id = match operand {
            Subscript::Value(id) | Subscript::Observation(id) | Subscript::Evaluation(_, id) => id,
            Subscript::Operation(i) => *keys?.choices.get(&i)?,
            _ => return None,
        };
        self.observation(id).map(Subscript::Value)
    }

    fn observation(&self, id: Id) -> Option<Id> {
        let &(number, saved) = self.observations.get(&id)?;
        saved.is_none_or(|v| v == self.mutation).then_some(number)
    }

    fn canonical(&self, key: Subscript, numbers: &[Id]) -> Subscript {
        match key {
            Subscript::Value(v) => self
                .forwarded
                .get(&v)
                .copied()
                .unwrap_or(Subscript::Value(numbers[v])),
            Subscript::Observation(v) if self.forwarded.contains_key(&v) => self.forwarded[&v],
            // A mutable temporary may itself be installed, including
            // through a conditional expression. Only a reader can use
            // its versioned contents in place of its lexical identity.
            Subscript::Observation(v) => match self.observations.get(&v) {
                Some(&(number, None)) => Subscript::Value(number),
                _ => key,
            },
            Subscript::Operation(i) => self.resolved[&i],
            _ => key,
        }
    }
}

type LoadKey<'a> = (Id, &'a Role, Option<Subscript>, usize);
type ReadKey = ((ReadOwner, usize), Subscript, usize);

type Application = (Id, Vec<Option<Subscript>>, Id);
type Outcome = Option<(Id, Option<Subscript>)>;

struct Evaluation {
    key: Application,
    memory: Id,
    saved: Vec<Option<Subscript>>,
    branches: Vec<(Id, Option<Id>)>,
}

impl Evaluation {
    fn new(key: Application) -> Self {
        Self {
            memory: key.2,
            key,
            saved: Vec::new(),
            branches: Vec::new(),
        }
    }
    fn get(&self, v: Operand) -> Option<Subscript> {
        match v {
            Operand::Input(i) => self.key.1.get(i).copied().flatten(),
            Operand::Saved(i) => self.saved[i],
            Operand::Constant(k) => Some(k),
            Operand::Unknown => None,
        }
    }
}

#[derive(Default)]
struct ReadNumbers<'a> {
    frames: &'a [FrameEffects],
    applications: HashMap<Application, Outcome>,
    contents: HashMap<Application, Id>,
    ordinals: HashMap<Id, Id>,
    observed: HashSet<Id>,
    initializers: HashMap<(Initializer, Subscript), Id>,
    updates: HashMap<(Id, &'a Role, Option<Subscript>, Subscript), Id>,
    local_text: Option<&'a HashMap<String, usize>>,
    imported_text: HashMap<&'a str, usize>,
    #[cfg(test)]
    work: usize,
    loads: HashMap<LoadKey<'a>, (Id, bool)>,
    reads: HashMap<ReadKey, Id>,
    scalars: ScalarNumbers,
    weak: bool,
}

impl<'a> ReadNumbers<'a> {
    fn next_number(&self) -> Id {
        usize::MAX
            - self.loads.len()
            - self.reads.len()
            - self.contents.len()
            - self.initializers.len()
            - self.updates.len()
    }

    // Number a callee's access using the same versioned loads as inline
    // code. Synthetic numbers never become replay node IDs or dominators.
    fn load(&mut self, source: Id, role: &'a Role, index: Option<Subscript>, memory: Id) -> Id {
        let next = self.next_number();
        self.loads
            .entry((source, role, index, memory))
            .or_insert((next, false))
            .0
    }

    fn read(
        &mut self,
        method: (ReadOwner, usize),
        operands: Subscript,
        version: Id,
        site: Option<Id>,
    ) -> Id {
        let next = site.unwrap_or_else(|| self.next_number());
        *self
            .reads
            .entry((method, operands, version))
            .or_insert(next)
    }

    fn invoke(
        &mut self,
        (id, f, args): (Id, Id, &[Id]),
        keys: Option<&Subscripts>,
        numbers: &mut [Id],
        memory: Id,
        transfers: &mut TransferNumbers<'a>,
    ) -> Option<Id> {
        let (f, args) = keys
            .and_then(|k| k.projected.get(&id))
            .map_or((f, args), |(target, bindings)| {
                (*target, bindings.as_slice())
            });
        let frame = &self.frames[f];
        frame.summary.as_ref()?;
        // Observations can use content equality for a scalar reader or
        // the initial contents of another fresh producer. Executable calls
        // and writes to input storage always retain the storage bindings.
        let mut inputs: Vec<_> = args
            .iter()
            .map(|&v| (v > PLAIN).then_some(Subscript::Value(v)))
            .collect();
        if let Some(keys) = keys {
            if frame.reads_only
                && matches!(
                    keys.loads.get(&id),
                    Some(ScalarLoad::Read {
                        index_use: true,
                        ..
                    })
                )
            {
                // A separate index evaluation keeps its own failure edge.
                return None;
            }
            if let Some(actuals) = keys.actuals.get(&id) {
                for &(i, k) in actuals {
                    if let Some(slot) = inputs.get_mut(i) {
                        *slot = Some(k);
                    }
                }
            }
        }
        for k in inputs.iter_mut().flatten() {
            if (frame.deterministic || frame.contents)
                && let Some(content) = self.scalars.receiver(*k, keys)
            {
                *k = content;
            } else {
                *k = match keys {
                    Some(keys) => self.scalars.number(*k, keys, numbers),
                    None => self.scalars.canonical(*k, numbers),
                };
            }
        }
        let key = (f, inputs, memory);
        if frame.contents {
            // A freshly allocated result has reproducible initial contents,
            // but its allocation is unique to this execution. Only scalar
            // observations can consult this number, never a storage operand.
            if key.1.iter().all(Option::is_some) {
                let next = self.next_number();
                let first = *self.contents.entry(key).or_insert(next);
                self.scalars
                    .observations
                    .insert(id, (first, Some(self.scalars.mutation)));
            }
            return Some(memory);
        }
        let (after, result) = self.evaluate(key, transfers)?;
        if let Some(k) = result {
            if let Subscript::Value(v) = k {
                numbers[id] = v;
            }
            self.scalars.forwarded.insert(id, k);
        }
        Some(after)
    }

    // Interpret shared frames using a stack of bindings. Cache successes
    // and failed proofs. Control and unwind always stay in the replay plan.
    fn evaluate(&mut self, key: Application, transfers: &mut TransferNumbers<'a>) -> Outcome {
        if let Some(&out) = self.applications.get(&key) {
            return out;
        }
        let mut stack = Vec::new();
        let mut frame = Evaluation::new(key);
        let mut work = self.frames[frame.key.0].edges;
        loop {
            let plan = self.frames[frame.key.0].summary.as_ref()?;
            let mut failed = false;
            while let Some(op) = plan.ops.get(frame.saved.len()) {
                #[cfg(test)]
                {
                    self.work += 1;
                }
                if let Operation::Call(f, args) = op {
                    let child = (
                        *f,
                        args.iter().map(|&v| frame.get(v)).collect(),
                        frame.memory,
                    );
                    match self.applications.get(&child) {
                        None => {
                            // Each source edge can justify a new binding. A
                            // compact DAG may also denote exponentially many
                            // serial executions. Keep their original call
                            // identities when a proof needs more expansion.
                            let Some(left) = work.checked_sub(1) else {
                                let root = stack.into_iter().next().unwrap_or(frame);
                                self.applications.insert(root.key, None);
                                return None;
                            };
                            work = left;
                            stack.push(frame);
                            frame = Evaluation::new(child);
                            break;
                        }
                        Some(Some((memory, value))) => {
                            frame.memory = *memory;
                            frame.saved.push(*value);
                        }
                        Some(None) if self.frames[*f].reads_only => frame.saved.push(None),
                        Some(None) => {
                            failed = true;
                            break;
                        }
                    }
                } else {
                    match self.operation(op, &mut frame, transfers) {
                        Some(v) => frame.saved.push(v),
                        None => {
                            failed = true;
                            break;
                        }
                    }
                }
            }
            if !failed && frame.saved.len() != plan.ops.len() {
                continue;
            }
            let out = if failed {
                None
            } else {
                let value = plan
                    .results
                    .first()
                    .and_then(|&v| frame.get(v))
                    .filter(|&k| plan.results.iter().all(|&v| frame.get(v) == Some(k)));
                // Prefer an exact expression. Otherwise use the whole
                // application as a scalar value number. The original
                // declaration identifies the control function, all actuals
                // and the entry version identify its inputs. Never export
                // this number as a storage alias or executable call.
                let value = value.or_else(|| {
                    (self.frames[frame.key.0].deterministic
                        && frame.key.1.iter().all(Option::is_some))
                    .then_some(Subscript::Application(self.applications.len()))
                });
                Some((frame.memory, value))
            };
            self.applications.insert(frame.key, out);
            let Some(parent) = stack.pop() else {
                return out;
            };
            frame = parent;
        }
    }

    fn operation(
        &mut self,
        op: &'a Operation,
        frame: &mut Evaluation,
        transfers: &mut TransferNumbers<'a>,
    ) -> Option<Option<Subscript>> {
        match *op {
            Operation::Load(base, ref role, index) => {
                let Some(Subscript::Value(base)) = frame.get(base) else {
                    return Some(None);
                };
                let index = if let Some(v) = index {
                    let Some(k) = frame.get(v) else {
                        return Some(None);
                    };
                    Some(k)
                } else {
                    None
                };
                return Some(Some(Subscript::Value(self.load(
                    base,
                    role,
                    index,
                    frame.memory,
                ))));
            }
            Operation::Text(ref text) => {
                // Text numbers are local to a body. Import once into the
                // caller's namespace, keeping disjoint foreign IDs.
                let next = usize::MAX - self.imported_text.len();
                let id = *self.imported_text.entry(text.as_str()).or_insert_with(|| {
                    self.local_text
                        .and_then(|m| m.get(text))
                        .copied()
                        .unwrap_or(next)
                });
                return Some(Some(Subscript::Text(id)));
            }
            Operation::Read(owner, name, inputs) => {
                let (Some(Subscript::Text(name)), Some(inputs)) =
                    (frame.get(name), frame.get(inputs))
                else {
                    return Some(None);
                };
                return Some(Some(Subscript::Value(self.read(
                    (owner, name),
                    inputs,
                    frame.memory,
                    None,
                ))));
            }
            Operation::Guard => {
                let &(entry, _) = frame.branches.last()?;
                if entry != frame.memory {
                    return None;
                }
            }
            Operation::Apply(op, args) => {
                let [a, b] = args.map(|v| frame.get(v));
                return Some(self.scalars.apply(op, a, b));
            }
            Operation::Write(base, ref role, index, value) => {
                let Subscript::Value(base) = frame.get(base)? else {
                    return None;
                };
                let index = match index {
                    Some(i) => Some(frame.get(i)?),
                    None => None,
                };
                let write = Transition::Write(base, role, frame.get(value)?, true, index);
                let op = transfers.operation(write);
                frame.memory = transfers.state(frame.memory, op, None).0;
            }
            Operation::Fork => frame.branches.push((frame.memory, None)),
            Operation::Arm => {
                let (start, left) = frame.branches.last_mut()?;
                if left.is_some_and(|prior| prior != frame.memory) {
                    return None;
                }
                *left = Some(frame.memory);
                frame.memory = *start;
            }
            Operation::Join => {
                let (entry, left) = frame.branches.pop()?;
                if frame.memory != left.unwrap_or(entry) {
                    return None;
                }
            }
            Operation::Call(..) => unreachable!(),
        }
        Some(None)
    }

    // Invoke a closed expression over the current capture versions. Loads
    // belong to this invocation. An operator memo from another invocation
    // cannot stand in for a read of a captured cell.
    fn reader(
        &mut self,
        reader: &'a Reader,
        keys: &'a Subscripts,
        numbers: &mut [Id],
        memory: Id,
    ) -> (Subscript, Subscript) {
        let saved = std::mem::take(&mut self.scalars.resolved);
        let mut operations = Subscript::Constructor;
        for &(id, base, ref role) in &reader.loads {
            let source = self.scalars.observation(base).unwrap_or(numbers[base]);
            let index = keys
                .indices
                .get(&id)
                .map(|&k| self.scalars.number(k, keys, numbers));
            numbers[id] = self.load(source, role, index, memory);
            operations = self
                .scalars
                .apply(
                    Operator::ArrayItem,
                    Some(operations),
                    Some(Subscript::Value(numbers[id])),
                )
                .expect("resolved reader load");
        }
        let result = self.scalars.number(reader.result, keys, numbers);
        self.scalars.resolved = saved;
        (operations, result)
    }

    // A load can have an equal value without dominating this use. Only
    // return a replacement when the earlier load is on the common prefix.
    fn number(
        &mut self,
        nodes: &'a [Node],
        id: Id,
        indices: Option<&'a Subscripts>,
        numbers: &mut [Id],
        (version, prefix): (usize, bool),
    ) -> Option<Id> {
        // Agreement licenses scalar observations only. Keep the join of
        // allocation IDs intact for stores and executable calls.
        if let Node::Join(arms) = &nodes[id]
            && let Some((&first, rest)) = arms.split_first()
            && let Some(contents) = self.scalars.observation(first)
            && rest
                .iter()
                .all(|&v| self.scalars.observation(v) == Some(contents))
        {
            self.scalars
                .observations
                .insert(id, (contents, Some(self.scalars.mutation)));
            return None;
        }
        if let Some(keys) = indices
            && let Some(&(kind, ref items)) = keys.initializers.get(&id)
        {
            let mut contents = Subscript::EmptyArray;
            for &item in items {
                let value = self
                    .scalars
                    .receiver(item, Some(keys))
                    .unwrap_or_else(|| self.scalars.number(item, keys, numbers));
                contents = self
                    .scalars
                    .apply(Operator::ArrayItem, Some(contents), Some(value))
                    .expect("initializer operands");
            }
            let next = self.next_number();
            let first = *self.initializers.entry((kind, contents)).or_insert(next);
            self.scalars
                .observations
                .insert(id, (first, Some(self.scalars.mutation)));
            return None;
        }
        let (base, role) = match &nodes[id] {
            Node::Select(base, role) => (base, role),
            node if let Some(m) = indices => match m.loads.get(&id) {
                Some(ScalarLoad::Projection(base, role)) if matches!(node, Node::Plain) => {
                    (base, role)
                }
                Some(ScalarLoad::Read {
                    operation: Some(method),
                    scalar,
                    operands,
                    ..
                }) => {
                    // Capture the version at the read, even if a local
                    // saves this scalar for use after a later mutation.
                    let inputs = self
                        .scalars
                        .receiver(*operands, Some(m))
                        .unwrap_or_else(|| self.scalars.number(*operands, m, numbers));
                    let first = self.read(*method, inputs, version, Some(id));
                    if *scalar && matches!(node, Node::Plain | Node::Join(_)) {
                        numbers[id] = first;
                    }
                    let saved = (!scalar).then_some(self.scalars.mutation);
                    self.scalars.observations.insert(id, (first, saved));
                    return None;
                }
                _ => return None,
            },
            _ => return None,
        };
        let subscript = match role {
            Role::Field(_) | Role::Payload(..) => None,
            Role::Element if self.weak => None,
            Role::Element
                if let Some(m) = indices
                    && let Some(index) = m.indices.get(&id) =>
            {
                Some(self.scalars.number(*index, m, numbers))
            }
            _ => return None,
        };
        let mut source = numbers[*base];
        if !self.weak
            && let Some(contents) = self.scalars.observation(*base)
        {
            if matches!(nodes[id], Node::Plain) {
                source = contents;
            } else {
                // An intermediate selection can feed another observation,
                // but a write through it still belongs to this allocation.
                let child = self.load(contents, role, subscript, version);
                self.scalars
                    .observations
                    .insert(id, (child, Some(self.scalars.mutation)));
            }
        }
        let key = (source, role, subscript, version);
        let (first, dominates) = *self.loads.entry(key).or_insert((id, prefix));
        numbers[id] = first;
        dominates.then_some(first)
    }
}

#[derive(Default)]
struct Numbers {
    dominating: HashMap<Id, Id>,
    // The incoming version keeps an argument evaluation that may have
    // changed storage distinct even when its value is unused downstream.
    at_call: HashMap<Id, usize>,
}

// Number immutable bindings and projections in evaluation order. A write,
// call or join of different memory states gives later reads a new version.
// Identity of an allocation, closure or unresolved value stays lexical.
fn value_numbers(
    body: &Program,
    blocks: &FoldBlocks,
    indices: Option<&Subscripts>,
    numbers: &mut [Id],
) -> Numbers {
    let FoldBlocks { flow, ops, loops } = blocks;
    let mut result = Numbers::default();
    let mut remaining: Vec<_> = flow.prev.iter().map(Vec::len).collect();
    // Flow removes unreachable predecessors. Only the entry can
    // start this walk, even if a dead block also has no predecessors.
    let mut ready = vec![0];
    let mut versions = vec![(0, true); remaining.len()];
    let mut reads = ReadNumbers::default();
    // Reads on the straight-line prefix of a version dominate its
    // later uses. A sibling arm can supply equal arguments but cannot
    // remove another arm's read until their tails also match.
    while let Some(block) = ready.pop() {
        let (mut version, mut prefix) = versions[block];
        for &index in &ops[block] {
            match body.steps[index] {
                Step::Eval(id) if matches!(body.nodes[id], Node::Call(..)) => {
                    result.at_call.insert(id, version);
                }
                Step::Eval(id) => {
                    if let Some(first) =
                        reads.number(&body.nodes, id, indices, numbers, (version, prefix))
                        && first != id
                        && matches!(body.nodes[id], Node::Select(..))
                    {
                        result.dominating.insert(id, first);
                    }
                    continue;
                }
                Step::Write(..) | Step::Invoke(..) => {}
                Step::Control(Boundary::While | Boundary::Repeat) if !loops[&index].reads_only => {}
                _ => continue,
            }
            version = index + 1;
            prefix = true;
        }
        prefix &= flow.next[block].len() == 1;
        for &next in &flow.next[block] {
            if remaining[next] == flow.prev[next].len() {
                versions[next] = (version, prefix);
            } else if versions[next].0 != version {
                versions[next] = (body.steps.len() + 1 + next, true);
            }
            remaining[next] -= 1;
            if remaining[next] == 0 {
                ready.push(next);
            }
        }
    }
    result
}

// Once the interior is folded, a loop is one operation for its parent. Keep its
// original range for replay, including test, back edges and nonlocal exits.
// Only outermost loops need an entry, so nested bodies are never recopied.
struct FoldBlocks {
    flow: storage::Flow,
    ops: Vec<Vec<usize>>,
    loops: HashMap<usize, LoopRange>,
}

struct LoopRange {
    end: usize,
    reads_only: bool,
}

// A nested loop may precede a common call if it cannot change the
// reaching storage or leave the surrounding frame.
fn loop_read(step: &Step, body: &Program, frames: &[FrameEffects]) -> bool {
    match step {
        Step::Eval(id) => !matches!(body.nodes[*id], Node::Call(f, _) if !frames[f].reads_only),
        Step::Control(_) => true,
        _ => false,
    }
}

impl FoldBlocks {
    fn index_operations(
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

    fn new(body: &Program, frames: &[FrameEffects]) -> Self {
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

// Parameter identities and compaction belong to the whole program.
// Retain elimination order until all representatives have been chosen.
#[derive(Default)]
struct FoldState {
    compact: bool,
    values: Vec<Id>,
    redirects: HashMap<Id, Id>,
    calls: Vec<(Id, Id)>,
    transfers: Option<HashMap<Id, Invocation>>,
    private_sites: Vec<bool>,
    confined: Vec<bool>,
    private_calls: HashSet<Id>,
    scalar_args: HashMap<Id, Id>,
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
struct Invocation {
    memory: Id,
    back_edges: Id,
    remaining: usize,
}

// Only a selection used as a destination can make stores through two
// different expressions alias. In particular, storing two rows in the
// same local array does not expose either row through the other.
#[derive(Default)]
struct DestinationSlot {
    selected: Option<Id>,
    contents: Vec<Id>,
}

impl DestinationSlot {
    fn merge(&mut self, mut other: Self, pending: &mut Vec<(Id, Id)>) {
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

#[derive(Clone, Copy)]
struct Callees<'a> {
    frames: &'a [FrameEffects],
    programs: &'a [Program],
    arena: &'a Arena,
}

// A visibility query borrows the normalized reader graph and the ordered
// writers. Bind only nodes reached by destinations, without copying the
// callee's instructions or expanding the contents of every returned site.
struct Projection<'a> {
    callees: Callees<'a>,
    body: &'a Program,
    environments: Vec<(&'a [Node], Vec<Id>)>,
    imported: Vec<(usize, Id)>,
    ids: HashMap<(usize, Id), Id>,
    writers: HashMap<Id, usize>,
    stores: Vec<(Id, Id, &'a Role, Id)>,
    selections: Vec<(Id, Id)>,
    opaque: Vec<Id>,
}

impl<'a> Projection<'a> {
    fn new(body: &'a Program, callees: Callees<'a>) -> Self {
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

    fn len(&self) -> usize {
        self.body.nodes.len() + self.imported.len()
    }

    fn node(&self, id: Id) -> (usize, &'a Node) {
        if let Some(node) = self.body.nodes.get(id) {
            return (0, node);
        }
        let (env, local) = self.imported[id - self.body.nodes.len()];
        (env, &self.environments[env].0[local])
    }

    fn bind(&mut self, env: usize, local: Id) -> Id {
        if env == 0 {
            return local;
        }
        let (nodes, args) = &self.environments[env];
        match nodes[local] {
            Node::Parameter(slot) => args.get(slot).copied().unwrap_or(UNKNOWN),
            Node::Plain | Node::Diverge => PLAIN,
            Node::Unknown | Node::External | Node::Named(_) => UNKNOWN,
            _ => *self.ids.entry((env, local)).or_insert_with(|| {
                let id = self.body.nodes.len() + self.imported.len();
                self.imported.push((env, local));
                id
            }),
        }
    }

    fn enter(&mut self, parent: usize, args: &[Id], nodes: &'a [Node]) -> usize {
        let actuals = args.iter().map(|&v| self.bind(parent, v)).collect();
        let env = self.environments.len();
        self.environments.push((nodes, actuals));
        env
    }

    // The projection is a set of possible stores for one invocation. Only
    // live results need a distinct environment: the same allocation can be
    // both returned and installed. Never coalesce the executable steps.
    fn project_writer(&mut self, call: Id, live: bool) {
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

    fn result(&mut self, id: Id, parent: usize, f: Id, args: &[Id], pending: &mut Vec<(Id, Id)>) {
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

// Union only the destination identities required by stores. An alias
// also equates like-named slots. Resolve collisions on the same worklist
// as projections, even for cyclic object graphs.
struct Destinations<'a> {
    parent: Vec<Id>,
    weight: Vec<usize>,
    slots: HashMap<Id, HashMap<&'a Role, DestinationSlot>>,
    pending: Vec<(Id, Id)>,
    seen: Vec<bool>,
}

impl<'a> Destinations<'a> {
    fn grow(&mut self, len: usize) {
        if self.parent.len() < len {
            self.parent.extend(self.parent.len()..len);
            self.weight.resize(len, 1);
            self.seen.resize(len, false);
        }
    }

    fn store(&mut self, owner: Id, role: &'a Role, child: Id) {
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

    fn root(&mut self, mut id: Id) -> Id {
        while self.parent[id] != id {
            self.parent[id] = self.parent[self.parent[id]];
            id = self.parent[id];
        }
        id
    }

    fn alias(&mut self, a: Id, b: Id) {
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

    fn owners(graph: &mut Projection<'a>, indices: Option<&Subscripts>) -> Vec<Id> {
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
    fn project_calls(&mut self, graph: &mut Projection<'_>) {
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
                Node::Parameter(_) | Node::External | Node::Unknown => external[id] = true,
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
    fn classify_sites(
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
                Node::Unknown | Node::External | Node::Parameter(_) | Node::Named(_) => {
                    visible.push(id)
                }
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
    fn bind_scalars(&mut self, body: &Program, frames: &[FrameEffects], keys: &Subscripts) {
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

    fn arguments(&self, id: Id, args: &[Id], numbers: &[Id]) -> CallInputs {
        CallInputs {
            values: args.iter().map(|&v| numbers[v]).collect(),
            scalars: self.scalar_args.get(&id).copied(),
        }
    }

    fn prepare(&mut self, body: &Program) {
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

#[derive(PartialEq, Eq, Hash)]
struct CallInputs {
    values: Vec<Id>,
    scalars: Option<Id>,
}

// A path number describes the ordered storage transfer from the frame
// entry. Loop headers introduce a symbolic back edge, Done closes it.
// Likewise Register, Cleanup and Resume delimit a handler and its body.
// Compare the complete transfers at the join, keeping one intact path
// for Flow::build to connect to the actual exit and unwind destinations.
// No loop unrolling or enumeration of paths through nested choices.
#[derive(Hash, PartialEq, Eq)]
enum Transition<'a> {
    Control(Boundary),
    Choice(Id, Id, bool),
    GuardFailure(Id),
    Load(Id),
    Call(Id, CallInputs),
    Write(Id, &'a Role, Subscript, bool, Option<Subscript>),
    Private(Id, Id),
    PrivateLoad(Id, Id),
    Observe(Subscript, Subscript),
    Writable(Id),
    Site(usize),
}

impl Transition<'_> {
    fn preserves_memory(&self, step: &Step, state: &FoldState) -> bool {
        use Boundary::*;
        matches!(step, Step::Write(base, ..) if state.private_sites[*base])
            || matches!(
                self,
                Self::Control(Register | RegisterRecovery | Cleanup | Resume)
                    | Self::Load(_)
                    | Self::Observe(..)
                    | Self::PrivateLoad(..)
            )
    }
}

#[derive(Clone, Copy, Default)]
struct PathState {
    id: Id,
    memory: Id,
    // A confined allocation has a lexical ordinal on this predecessor.
    // Keep the destination in the transfer even for equal initializers.
    allocations: usize,
    // The incoming gap already reaches the current handler, including
    // through forks that have no intervening storage operations.
    panic: bool,
}

#[derive(Clone, Copy)]
struct ForkState {
    mutation: usize,
    entry: PathState,
    other: PathState,
    start: usize,
    values: usize,
    left: Option<(PathState, usize, usize)>,
}

// Registrations do not change storage. Two arms can do the same work
// under different handlers. Move the choice to the cleanup, leaving the
// common work protected at precisely the original registration point.
// Keep consecutive registrations together: choosing their handlers
// independently would allow impossible mixtures of stores on unwind.
#[derive(Clone, Copy)]
struct HandlerRange {
    register: usize,
    inner: usize,
    cleanup: usize,
    resume: usize,
}

struct HandlerJoins<'a> {
    body: &'a Program,
    operations: &'a [Id],
    // Intrusive step order allows an enclosing choice to reuse the entire
    // conditional cleanup without walking or copying its alternatives.
    next: Vec<usize>,
    prev: Vec<usize>,
    mate: Vec<usize>,
    multiple: bool,
}

impl HandlerJoins<'_> {
    fn link(&mut self, a: usize, b: usize) {
        self.next[a] = b;
        self.prev[b] = a;
    }

    fn group(&self, i: usize) -> Option<HandlerRange> {
        if self.body.steps.get(i) != Some(&Step::Control(Boundary::Register)) {
            return None;
        }
        let mut inner = i;
        while self.body.steps.get(self.next[inner]) == Some(&Step::Control(Boundary::Register)) {
            let candidate = self.next[inner];
            if self.next[self.mate[self.mate[candidate]]] != self.mate[inner] {
                break;
            }
            inner = candidate;
        }
        Some(HandlerRange {
            register: i,
            inner,
            cleanup: self.mate[inner],
            resume: self.mate[self.mate[i]],
        })
    }

    // Give a group one entry. The remaining registrations are local
    // to the selected alternative. They still protect one another in
    // reverse order, including a panic inside an earlier cleanup.
    fn handler_body(&mut self, h: HandlerRange) -> Option<(usize, usize)> {
        let outer = self.mate[h.register];
        if h.register != h.inner {
            let first = self.next[h.register];
            let protected = self.next[h.inner];
            self.link(h.register, protected);
            let last = self.prev[h.cleanup];
            self.link(h.inner, h.cleanup);
            self.link(self.prev[outer], self.next[outer]);
            self.link(last, outer);
            self.link(outer, first);
        }
        (self.next[outer] != h.resume).then_some((self.next[outer], self.prev[h.resume]))
    }

    // Match the ordered operations between registrations. A load number
    // includes its index and reaching memory version. Fresh sites and
    // opaque evaluations keep their lexical identity.
    fn same(&self, a: usize, b: usize, pairs: &mut Vec<(Id, Id)>) -> bool {
        match (&self.body.steps[a], &self.body.steps[b]) {
            (Step::Control(Boundary::Guard | Boundary::Discard), _) => false,
            // Compare a nested choice by its interned transfer before
            // pairing any of its definitions. A failed match then stops
            // here instead of rescanning the same divergent subtree.
            (Step::Control(Boundary::Fork), Step::Control(Boundary::Fork)) => {
                self.operations[self.mate[a]] == self.operations[self.mate[b]]
            }
            (Step::Control(x), Step::Control(y)) => x == y,
            _ if self.operations[a] != self.operations[b] => false,
            (Step::Eval(x), Step::Eval(y)) => {
                pairs.push((*y, *x));
                true
            }
            _ => true,
        }
    }

    fn same_cleanup(
        &self,
        left: HandlerRange,
        right: HandlerRange,
        pairs: &mut Vec<(Id, Id)>,
    ) -> bool {
        let (mut a, mut b) = (left.cleanup, right.cleanup);
        while a != left.resume && b != right.resume {
            if !self.same(a, b, pairs) {
                return false;
            }
            a = self.next[a];
            b = self.next[b];
        }
        a == left.resume && b == right.resume
    }

    // A choice of protected calls can have unrelated continuations.
    // Move the choice into the common dynamic scope, just after the
    // shared prefix. Both the normal and exceptional entries to a
    // cleanup then use the same call, with the original resume target.
    // No graph edge crosses from a cleanup into a sibling's clone.
    fn factor_prefix(
        &mut self,
        fork: usize,
        arm: usize,
        join: usize,
        last_effects: (usize, usize),
        pairs: &mut Vec<(Id, Id)>,
    ) -> Option<(usize, usize)> {
        use Boundary::*;
        let (mut a, mut b) = (self.next[fork], self.next[arm]);
        let (mut left, mut right) = (arm, join);
        let mut pending = 0usize;
        let mut looping = false;
        let mut split = None;
        while a != left && b != right && self.same(a, b, pairs) {
            match self.body.steps[a] {
                Step::Control(Register | RegisterRecovery) => pending += 1,
                Step::Control(kind @ (Cleanup | While | Repeat)) => {
                    // Only remove matched closing boundaries. An outer
                    // continuation specific to one arm must stay there.
                    if self.mate[a] != self.prev[left] || self.mate[b] != self.prev[right] {
                        break;
                    }
                    left = self.mate[a];
                    right = self.mate[b];
                    if kind == Cleanup {
                        pending -= 1;
                        // Even when the body starts with a choice, its
                        // common entry lets share_transfers compare calls
                        // in the same dynamic context after the join.
                        if pending == 0 && !looping {
                            split = Some((a, b, left, right, pairs.len()));
                        }
                    } else {
                        looping = true;
                    }
                }
                Step::Control(Panic | Test) => {}
                Step::Control(_) | Step::Exit(_) => break,
                // A pending registration protects the rest of that
                // arm. A loop also needs equal back-edge storage:
                // branch-local stores can affect the next iteration.
                Step::Eval(id)
                    if matches!(self.body.nodes[id], Node::Call(..))
                        && pending == 0
                        && left != arm
                        && (!looping || last_effects == (a, b)) =>
                {
                    split = Some((a, b, left, right, pairs.len()));
                }
                _ => {}
            }
            a = self.next[a];
            b = self.next[b];
        }
        let (a, b, left, right, count) = split?;
        pairs.truncate(count);
        let head = self.next[fork];
        let suffixes = [(self.next[a], left), (self.next[b], right)];
        self.link(self.prev[arm], self.next[join]);
        self.link(self.prev[fork], head);
        self.link(a, fork);
        for ((first, end), (entry, exit)) in suffixes.into_iter().zip([(fork, arm), (arm, join)]) {
            if first == end {
                self.link(entry, exit);
            } else {
                self.link(entry, first);
                self.link(self.prev[end], exit);
            }
        }
        self.link(join, left);
        Some((a, b))
    }

    fn merge(&mut self, fork: usize, arm: usize, join: usize, pairs: &mut Vec<(Id, Id)>) -> bool {
        let (mut a, mut b) = (self.next[fork], self.next[arm]);
        let mut different = None;
        let mut open = Vec::new();
        let mut invoked = false;
        while a != arm || b != join {
            let (left, right) = (self.group(a), self.group(b));
            if left.is_some() || right.is_some() {
                open.push((left, right));
                if let Some(h) = left {
                    a = self.next[h.inner];
                }
                if let Some(h) = right {
                    b = self.next[h.inner];
                }
                continue;
            }
            if let Some(&(l, r)) = open.last()
                && (l.is_some_and(|h| h.cleanup == a) || r.is_some_and(|h| h.cleanup == b))
            {
                if l.is_some_and(|h| h.cleanup != a) || r.is_some_and(|h| h.cleanup != b) {
                    return false;
                }
                open.pop();
                let save = pairs.len();
                let equal = l
                    .zip(r)
                    .is_some_and(|(x, y)| self.same_cleanup(x, y, pairs));
                if !equal {
                    pairs.truncate(save);
                    // Different registration points cannot choose arms
                    // independently. Keep their original correlation.
                    if different.replace((l, r)).is_some() {
                        self.multiple = true;
                        return false;
                    }
                }
                if let Some(h) = l {
                    a = self.next[h.resume];
                }
                if let Some(h) = r {
                    b = self.next[h.resume];
                }
                continue;
            }
            if a == arm || b == join || !self.same(a, b, pairs) {
                return false;
            }
            if let Step::Eval(i) = self.body.steps[a] {
                invoked |= matches!(self.body.nodes[i], Node::Call(..));
            }
            a = self.next[a];
            b = self.next[b];
        }
        if !invoked || !open.is_empty() {
            return false;
        }
        let Some((left, right)) = different else {
            return false;
        };
        // Retain the protected sequence with its registration. If the
        // other arm had no handler, its empty cleanup is a real bypass
        // on both the normal and exceptional edges.
        let before = self.prev[fork];
        let after = self.next[join];
        let kept = if let Some(h) = left {
            self.link(before, self.next[fork]);
            self.link(self.prev[arm], after);
            h
        } else {
            for pair in pairs {
                *pair = (pair.1, pair.0);
            }
            self.link(before, self.next[arm]);
            self.link(self.prev[join], after);
            right.expect("one handler")
        };
        let bodies = [left, right].map(|part| part.and_then(|h| self.handler_body(h)));
        let mut end = self.mate[kept.register];
        for (start, part) in [fork, arm].into_iter().zip(bodies) {
            self.link(end, start);
            end = start;
            if let Some((first, last)) = part {
                self.link(start, first);
                end = last;
            }
        }
        self.link(end, join);
        self.link(join, kept.resume);
        true
    }
}

// A choice of handler stacks cannot be represented as independent
// choices at each registration. Keep each alternative's complete LIFO
// order, indexed by the point reached in the common instruction stream.
struct Protected {
    end: usize,
    work: Vec<usize>,
    cleanup: Option<usize>,
    arms: std::collections::LinkedList<Vec<(usize, usize)>>,
}

enum Piece {
    Op(usize),
    Control(Boundary),
    Range(std::ops::Range<usize>),
}

impl HandlerJoins<'_> {
    fn protected(
        &self,
        order: &[usize],
        pos: &[usize],
        start: usize,
        end: usize,
    ) -> Option<Protected> {
        use Boundary::*;
        let mut work = Vec::new();
        let mut stack = Vec::new();
        let mut cleanup = None;
        let mut i = start;
        while i < end {
            let index = order[i];
            match self.body.steps[index] {
                Step::Control(Register) if cleanup.is_none() => stack.push((work.len(), index)),
                Step::Control(Cleanup) if !stack.is_empty() && cleanup.is_none() => {
                    cleanup = Some(work.len());
                    // All registrations must unwind together. A jump
                    // to a different scope still needs its own graph.
                    for &(_, reg) in stack.iter().rev() {
                        if order.get(i) != Some(&self.mate[reg]) {
                            return None;
                        }
                        i = pos[self.mate[order[i]]];
                        if i >= end {
                            return None;
                        }
                        i += 1;
                    }
                    continue;
                }
                Step::Control(
                    Register | RegisterRecovery | Cleanup | Resume | Guard | Discard | Fork | Arm
                    | Join,
                ) => return None,
                _ => work.push(index),
            }
            i += 1;
        }
        Some(Protected {
            work,
            cleanup,
            end,
            arms: std::collections::LinkedList::from([stack]),
        })
    }

    fn emit(&self, plan: Protected, pos: &[usize], out: &mut Vec<Piece>) {
        use Boundary::*;
        let at = plan.cleanup.expect("shared unwind");
        let mut positions = vec![false; at + 1];
        for &(pos, _) in plan.arms.iter().flatten() {
            positions[pos] = true;
        }
        let mut stages = Vec::new();
        for (i, registered) in positions.into_iter().enumerate() {
            if registered {
                stages.push(i);
                out.push(Piece::Control(Register));
            }
            if i < at {
                out.push(Piece::Op(plan.work[i]));
            }
        }
        out.push(Piece::Control(PathCleanup(stages.len())));
        let arms = plan.arms.len();
        for (i, mut stack) in plan.arms.into_iter().enumerate() {
            if i > 0 {
                out.push(Piece::Control(Arm));
            }
            if i + 1 < arms {
                out.push(Piece::Control(Fork));
            }
            // A failure in one cleanup must continue through the
            // remaining handlers of this arm only.
            out.extend((0..stack.len()).map(|_| Piece::Control(Register)));
            for (stage, &offset) in stages.iter().enumerate().rev() {
                if stage + 1 < stages.len() {
                    out.push(Piece::Control(Landing(stage)));
                }
                while let Some(&(_, reg)) = stack.last().filter(|(p, _)| *p == offset) {
                    stack.pop();
                    let cleanup = self.mate[reg];
                    out.push(Piece::Range(pos[cleanup]..pos[self.mate[cleanup]] + 1));
                }
            }
        }
        out.extend((1..arms).map(|_| Piece::Control(Join)));
        out.push(Piece::Control(Resume));
        out.extend(plan.work[at..].iter().copied().map(Piece::Op));
    }

    fn staged(&self, order: &[usize], redirects: &mut Vec<(Id, Id)>) -> Option<Vec<Step>> {
        use Boundary::*;
        let mut pos = vec![0; self.body.steps.len()];
        for (i, &v) in order.iter().enumerate() {
            pos[v] = i;
        }
        let mut plans: HashMap<usize, Protected> = HashMap::new();
        let mut forks = Vec::new();
        for (i, &index) in order.iter().enumerate() {
            match self.body.steps[index] {
                Step::Control(Fork) => forks.push((i, None)),
                Step::Control(Arm) => forks.last_mut().expect("fork").1 = Some(i),
                Step::Control(Join | Discard) => {
                    let (fork, arm) = forks.pop().expect("fork");
                    let Some(arm) = arm else {
                        continue;
                    };
                    if self.body.steps[index] != Step::Control(Join) {
                        continue;
                    }
                    let mut take = |start, end| {
                        if plans.get(&start).is_some_and(|p| p.end == end) {
                            plans.remove(&start)
                        } else {
                            self.protected(order, &pos, start, end)
                        }
                    };
                    let (left, right) = (take(fork + 1, arm), take(arm + 1, i));
                    let saved = redirects.len();
                    let common = left.as_ref().zip(right.as_ref()).and_then(|(a, b)| {
                        let at = a.cleanup.or(b.cleanup)?;
                        if a.cleanup.is_some_and(|p| p != at)
                            || b.cleanup.is_some_and(|p| p != at)
                            || a.work.len() != b.work.len()
                        {
                            return None;
                        }
                        let mut invoked = false;
                        for (&x, &y) in a.work.iter().zip(&b.work) {
                            if !self.same(x, y, redirects) {
                                return None;
                            }
                            if let Step::Eval(v) = self.body.steps[x] {
                                invoked |= matches!(self.body.nodes[v], Node::Call(..));
                            }
                        }
                        invoked.then_some(at)
                    });
                    if let Some(at) = common {
                        let mut plan = left.expect("common work");
                        plan.cleanup = Some(at);
                        plan.end = i + 1;
                        plan.arms.append(&mut right.expect("common work").arms);
                        plans.insert(fork, plan);
                    } else {
                        redirects.truncate(saved);
                        for (start, plan) in [(fork + 1, left), (arm + 1, right)] {
                            if let Some(p) = plan
                                && p.arms.len() > 1
                            {
                                plans.insert(start, p);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if plans.is_empty() {
            return None;
        }
        // Expand each retained range once. A cleanup can itself
        // contain a protected choice, so apply its plan on the same
        // work list instead of recopying a nested cleanup's events.
        let mut out = Vec::with_capacity(order.len());
        let mut todo = vec![Piece::Range(0..order.len())];
        while let Some(piece) = todo.pop() {
            match piece {
                Piece::Control(b) => out.push(Step::Control(b)),
                Piece::Op(i) => out.push(self.body.steps[i].clone()),
                Piece::Range(range) => {
                    for i in range.clone() {
                        if let Some(plan) = plans.remove(&i) {
                            todo.push(Piece::Range(plan.end..range.end));
                            let base = todo.len();
                            self.emit(plan, &pos, &mut todo);
                            todo[base..].reverse();
                            break;
                        }
                        out.push(self.body.steps[order[i]].clone());
                    }
                }
            }
        }
        debug_assert!(plans.is_empty());
        Some(out)
    }
}

fn factor_handlers(
    body: &Program,
    operations: &[Id],
    order: &mut Vec<usize>,
    redirects: &mut Vec<(Id, Id)>,
) -> Option<Vec<Step>> {
    use Boundary::*;
    let n = body.steps.len();
    let mut graph = HandlerJoins {
        body,
        operations,
        next: vec![n; n + 1],
        prev: vec![n; n + 1],
        mate: vec![n; n],
        multiple: false,
    };
    let mut last = n;
    let mut registrations = Vec::new();
    let mut cleanups = Vec::new();
    let mut loops = Vec::new();
    let mut last_effect = n;
    let mut forks = Vec::new();
    let mut registered = 0;
    let mut pairs = Vec::new();
    for &i in order.iter() {
        graph.link(last, i);
        last = i;
        match body.steps[i] {
            Step::Control(Register | RegisterRecovery) => {
                registered += 1;
                registrations.push(i);
            }
            Step::Control(Cleanup) => {
                graph.mate[registrations.pop().expect("registration")] = i;
                cleanups.push(i);
            }
            Step::Control(Resume) => graph.mate[cleanups.pop().expect("cleanup")] = i,
            Step::Control(While | Repeat) => loops.push(i),
            Step::Control(Done) => graph.mate[loops.pop().expect("loop")] = i,
            Step::Control(Fork) => forks.push((i, None, registered, false)),
            // Guard failure enters the other arm after executing the
            // first prefix. These invocations are not mutually exclusive.
            Step::Control(Guard) => forks.last_mut().expect("guard").3 = true,
            Step::Control(Arm) => forks.last_mut().expect("fork").1 = Some((i, last_effect)),
            Step::Control(Join | Discard) => {
                let (fork, arm, start, guarded) = forks.pop().expect("fork");
                graph.mate[fork] = i;
                if !guarded
                    && registered != start
                    && let Some((arm, left_effect)) = arm
                    && body.steps[i] == Step::Control(Join)
                {
                    pairs.clear();
                    graph.link(i, n);
                    if !graph.merge(fork, arm, i, &mut pairs) {
                        pairs.clear();
                        let Some((common, removed)) = graph.factor_prefix(
                            fork,
                            arm,
                            i,
                            (left_effect, last_effect),
                            &mut pairs,
                        ) else {
                            continue;
                        };
                        if (left_effect, last_effect) == (common, removed) {
                            last_effect = common;
                        }
                    }
                    redirects.append(&mut pairs);
                    last = graph.prev[n];
                }
            }
            Step::Eval(id) if !matches!(body.nodes[id], Node::Call(..)) => {}
            Step::Control(Panic | Test) => {}
            _ => last_effect = i,
        }
    }
    graph.link(last, n);
    order.clear();
    let mut i = graph.next[n];
    while i != n {
        order.push(i);
        i = graph.next[i];
    }
    if graph.multiple {
        graph.staged(order, redirects)
    } else {
        None
    }
}

// A possible panic adds an exceptional successor at a gap between
// transfers. It does not change the normal path. Keep the source index
// of one such edge per gap, including the gaps before and after an arm.
// Only combine gaps after proving the entire control skeleton equal:
// each then has the same active handlers, loop targets and memory.
struct TransferOrder {
    steps: Vec<usize>,
    unwind: Vec<usize>,
}

impl TransferOrder {
    fn new(steps: usize) -> Self {
        let mut unwind = Vec::with_capacity(steps + 1);
        unwind.push(usize::MAX);
        Self {
            steps: Vec::with_capacity(steps),
            unwind,
        }
    }

    fn push(&mut self, index: usize) {
        self.steps.push(index);
        self.unwind.push(usize::MAX);
    }

    // The region has only one normal storage state. Keep its possible
    // unwind in the gap at that state, under the same enclosing handlers.
    // Each step visited here is removed, even for nested regions.
    fn collapse(&mut self, start: usize, mut entry: PathState) -> PathState {
        self.steps.truncate(start);
        while self.unwind.len() > start + 1 {
            let edge = self.unwind.pop().expect("region gap");
            self.unwind[start] = self.unwind[start].min(edge);
        }
        entry.panic |= self.unwind[start] != usize::MAX;
        entry
    }

    fn merge(&mut self, fork: usize, arm: usize) {
        let len = arm - fork - 1;
        debug_assert_eq!(self.steps.len() - arm - 1, len);
        // Compact the retained arm in place. Charge the copy and union
        // to the equally long discarded arm, even for nested choices.
        self.steps.copy_within(fork + 1..arm, fork);
        self.steps.truncate(arm - 1);
        for i in fork..arm {
            let edge = self.unwind[i + 1].min(self.unwind[i + 2 + len]);
            self.unwind[i] = if i == fork {
                self.unwind[i].min(edge)
            } else {
                edge
            };
        }
        self.unwind.truncate(arm);
    }

    fn finish(mut self) -> Vec<usize> {
        // The original capacity includes every retained panic. Fill the
        // gaps backwards so that we never overwrite an unread step.
        let mut extra = self.unwind.iter().filter(|&&i| i != usize::MAX).count();
        self.steps.resize(self.steps.len() + extra, 0);
        for (i, edge) in self.unwind.into_iter().enumerate().rev() {
            if extra == 0 {
                break;
            }
            if edge != usize::MAX {
                extra -= 1;
                self.steps[i + extra] = edge;
            }
            if i > 0 {
                self.steps[i - 1 + extra] = self.steps[i - 1];
            }
        }
        self.steps
    }
}

// A jump immediately followed by its lexical cleanup has only one
// normal continuation. Route it from the cleanup's normal exit. A panic
// in the protected region or the cleanup still takes its own unwind edge.
fn route_jumps(steps: &mut Vec<Step>) {
    use Boundary::*;
    let jump = |s: &Step| matches!(s, Step::Control(Break | Continue) | Step::Exit(_));
    if !steps
        .windows(2)
        .any(|p| jump(&p[0]) && p[1] == Step::Control(Cleanup))
    {
        return;
    }
    let mut pending = Vec::new();
    let input = std::mem::take(steps);
    steps.reserve_exact(input.len());
    for step in input {
        match step {
            Step::Control(Cleanup) => {
                pending.push(if steps.last().is_some_and(jump) {
                    steps.pop()
                } else {
                    None
                });
            }
            Step::Control(Resume) => {
                steps.push(step);
                steps.extend(pending.pop().expect("cleanup"));
                continue;
            }
            _ => {}
        }
        steps.push(step);
    }
}

// Only a reachable latch or continue carries another storage version
// into a loop. Keep every control edge (including a possible zero-trip
// exit), but don't manufacture a memory definition for an acyclic entry.
fn acyclic_entries(steps: &[Step]) -> Vec<bool> {
    use Boundary::*;
    let mut entries = vec![false; steps.len()];
    let mut loops = Vec::new();
    let mut forks = Vec::new();
    let mut normal = true;
    for (i, step) in steps.iter().enumerate() {
        match step {
            Step::Control(While | Repeat) => {
                loops.push((i, false, normal));
                normal = true;
            }
            Step::Control(Fork) => forks.push((normal, normal)),
            Step::Control(Arm) => {
                let (entry, left) = forks.last_mut().expect("fork");
                *left = normal;
                normal = *entry;
            }
            Step::Control(Join) => normal |= forks.pop().expect("fork").1,
            Step::Control(Discard) => normal = forks.pop().expect("fork").0,
            Step::Control(Continue) => {
                if let Some(frame) = loops.last_mut() {
                    frame.1 |= normal;
                }
                normal = false;
            }
            Step::Control(Break) | Step::Exit(_) => normal = false,
            Step::Control(Done) => {
                let (start, continued, outer) = loops.pop().expect("loop");
                entries[start] = !normal && !continued;
                normal = outer;
            }
            _ => {}
        }
    }
    entries
}

struct LoopRegion {
    start: usize,
    entry: PathState,
    outer_jump: usize,
    parent: Id,
    exit: Option<Id>,
}

// Track effects by source position so folding a child never invalidates
// the enclosing region's test. Loop jumps constrain choices in their
// loop, but cannot escape a storage-neutral loop.
#[derive(Default)]
struct Regions {
    observed: usize,
    jump: usize,
    loops: Vec<LoopRegion>,
    acyclic: Vec<bool>,
    // Each entry holds the parent loop and the memory at the back edge.
    // Zero denotes the frame outside all loops.
    back_edges: Vec<(Id, Id)>,
    enclosing: Id,
}

impl Regions {
    fn observe(&mut self, index: usize, step: &Step, memory: Id) {
        // The loop's output is the common memory on all its exits.
        // An optional iteration must also account for the zero-trip path.
        if matches!(
            step,
            Step::Control(Boundary::Break | Boundary::Repeat | Boundary::Test)
        ) && let Some(frame) = self.loops.last_mut()
            && frame.parent == self.enclosing
        {
            let prior = frame.exit.get_or_insert(memory);
            if *prior != memory {
                *prior = usize::MAX;
            }
            self.acyclic[index] = true;
        }
        if matches!(step, Step::Control(Boundary::Break | Boundary::Continue)) {
            self.jump = index + 1;
        } else if !matches!(step, Step::Control(b) if b.preserves_storage()) {
            self.observed = index + 1;
        }
    }

    fn neutral(&self, start: usize) -> bool {
        self.observed.max(self.jump) <= start
    }

    fn enter(&mut self, i: usize, start: usize, path: PathState) {
        self.loops.push(LoopRegion {
            start,
            entry: path,
            outer_jump: self.jump,
            parent: self.enclosing,
            exit: None,
        });
        if !self.acyclic[i] {
            self.back_edges.push((self.enclosing, 0));
            self.enclosing = self.back_edges.len();
        }
    }

    fn close(
        &mut self,
        i: usize,
        output: &mut TransferOrder,
        path: &mut PathState,
    ) -> Option<PathState> {
        let LoopRegion {
            start,
            entry,
            outer_jump,
            parent,
            exit,
        } = self.loops.pop().expect("loop");
        if parent != self.enclosing {
            self.back_edges[self.enclosing - 1].1 = path.memory;
            self.enclosing = parent;
        } else if exit == Some(path.memory) {
            self.acyclic[i] = true;
        } else {
            // Preserve the positions of distinct definitions relative
            // to every exit when a single memory number cannot suffice.
            path.memory = path.id;
        }
        self.jump = outer_jump;
        self.neutral(output.steps[start])
            .then(|| output.collapse(start, entry))
    }

    fn record(&self, state: &mut FoldState, call: Id, memory: Id) {
        // For visible writes the new version includes the callee and
        // operands. Calls preserving memory use the ordered call identity
        // to distinguish different results and serial executions.
        if let Some(transfers) = &mut state.transfers {
            transfers.insert(
                call,
                Invocation {
                    memory,
                    back_edges: self.enclosing,
                    remaining: 0,
                },
            );
        }
    }

    fn bind(mut self, state: &mut FoldState) {
        let Some(transfers) = &mut state.transfers else {
            return;
        };
        if self.back_edges.is_empty() || transfers.len() < 2 {
            return;
        }
        // Intern from the outside in. A different back-edge definition
        // changes every enclosed input, without copying ancestor vectors.
        let mut versions = HashMap::new();
        for i in 0..self.back_edges.len() {
            let (parent, memory) = self.back_edges[i];
            let outer = if parent == 0 {
                0
            } else {
                self.back_edges[parent - 1].1
            };
            let next = versions.len() + 1;
            self.back_edges[i].1 = *versions.entry((outer, memory)).or_insert(next);
        }
        for invocation in transfers.values_mut() {
            if invocation.back_edges != 0 {
                invocation.back_edges = self.back_edges[invocation.back_edges - 1].1;
            }
        }
    }
}

#[derive(Default)]
struct TransferNumbers<'a> {
    operations: HashMap<Transition<'a>, Id>,
    states: HashMap<(Id, Id), (Id, Option<Id>)>,
}

impl<'a> TransferNumbers<'a> {
    fn operation(&mut self, transition: Transition<'a>) -> Id {
        #[cfg(test)]
        storage::measure(|m| m.keys += 1);
        let next = self.operations.len() + 1;
        *self.operations.entry(transition).or_insert(next)
    }

    fn state(&mut self, entry: Id, op: Id, value: Option<Id>) -> (Id, Option<Id>) {
        let next = self.states.len() + 1;
        *self.states.entry((entry, op)).or_insert((next, value))
    }

    fn guard_failure(&mut self, miss: Id, failure: Id) -> PathState {
        let guard = self.operation(Transition::GuardFailure(failure));
        let (id, _) = self.state(miss, guard, None);
        PathState {
            id,
            memory: id,
            allocations: 0,
            panic: false,
        }
    }

    // Equal normal successors can still have different calls, return
    // values or exceptional paths. Keep the call's own transfer identity.
    fn advance(
        &mut self,
        path: &mut PathState,
        op: Id,
        value: Option<Id>,
        normal: Option<Id>,
        changes: bool,
        joined: Option<Id>,
    ) -> (Id, Option<Id>) {
        let (id, first) = self.state(path.id, op, value);
        path.id = id;
        path.panic = false;
        let mut transfer = id;
        if let Some(memory) = joined {
            path.memory = memory;
        } else if changes {
            transfer = self.state(path.memory, op, None).0;
            path.memory = normal.unwrap_or(transfer);
        }
        (transfer, first)
    }
}

impl<'a> ReadNumbers<'a> {
    // A committed update belongs to this arm. Only immutable snapshots
    // or contents untouched since the fork can flow to another arm.
    fn invalidate_branch(&mut self, entry: Id) {
        if self.scalars.mutation != entry {
            self.scalars.mutation += 1;
        }
    }
    fn observe_inputs(&mut self, indices: Option<&Subscripts>) {
        if let Some(keys) = indices {
            for load in keys.loads.values() {
                if let ScalarLoad::Projection(base, _) = load {
                    self.observed.insert(*base);
                }
            }
            for reader in keys.readers.values() {
                self.observed.extend(reader.loads.iter().map(|v| v.1));
            }
        }
    }
    fn data_step(
        &mut self,
        step: &'a Step,
        nodes: &'a [Node],
        indices: Option<&'a Subscripts>,
        numbers: &mut [Id],
        state: &FoldState,
        (i, memory): (Id, Id),
    ) -> Option<Transition<'a>> {
        Some(match *step {
            Step::Eval(id) => match &nodes[id] {
                Node::Select(..)
                    if let Some(&ordinal) = self.ordinals.get(&id)
                        && let Some(contents) = self.scalars.observation(id) =>
                {
                    Transition::PrivateLoad(ordinal, contents)
                }
                Node::Select(..) => Transition::Load(numbers[id]),
                Node::Call(target, args) => {
                    Transition::Call(*target, state.arguments(id, args, numbers))
                }
                _ => return None,
            },
            Step::Write(base, ref role, v, at) => {
                let write = self.scalars.write((base, role, v, at), indices, numbers);
                let prior = self.scalars.observation(base);
                self.scalars.mutation += 1;
                if self.observed.contains(&base)
                    && let Some(&ordinal) = self.ordinals.get(&base)
                    && let Some(old) = prior
                    && let Transition::Write(_, _, rhs, _, index) = write
                    && (index.is_some() || matches!(role, Role::Field(_)))
                    && !matches!(rhs, Subscript::Value(UNKNOWN | PLAIN))
                {
                    let next = self.next_number();
                    let updated = *self.updates.entry((old, role, index, rhs)).or_insert(next);
                    self.scalars
                        .observations
                        .insert(base, (updated, Some(self.scalars.mutation)));
                    Transition::Private(ordinal, updated)
                } else {
                    write
                }
            }
            Step::Writable(id) => Transition::Writable(numbers[id]),
            Step::Invoke(target, ref args, out, _) => {
                if !self.weak
                    && args.is_empty()
                    && let Some(keys) = indices
                    && let Some(reader) = keys.readers.get(&target)
                {
                    let (operations, value) = self.reader(reader, keys, numbers, memory);
                    self.scalars.forwarded.insert(out, value);
                    Transition::Observe(operations, value)
                } else {
                    self.scalars.mutation += 1;
                    Transition::Site(i)
                }
            }
            Step::CallEdge(_) => Transition::Site(i),
            Step::Control(_) | Step::Exit(_) => unreachable!(),
        })
    }
}

impl ForkState {
    fn merge(
        self,
        discard: bool,
        path: &mut PathState,
        output: &mut TransferOrder,
        values: &mut Vec<Id>,
        redirects: &mut Vec<(Id, Id)>,
        joined_memory: &mut Option<Id>,
    ) -> Option<(Id, Id)> {
        let (left, right) = if let Some((left, end, mid)) = self.left {
            if left.id == path.id && !discard {
                // Equal transfers have the same ordered definitions.
                // Pair only eliminated values, never a representative
                // from an unrelated, still-live arm. Each discarded
                // definition is visited once, even in a deep diamond.
                debug_assert_eq!(mid - self.values, values.len() - mid);
                redirects.extend(
                    values[mid..]
                        .iter()
                        .copied()
                        .zip(values[self.values..mid].iter().copied()),
                );
                values.truncate(mid);
                output.merge(self.start, end);
                path.panic |= left.panic;
                return None;
            }
            if left.memory == path.memory {
                *joined_memory = Some(path.memory);
            }
            (left.id, path.id)
        } else {
            if path.memory == self.other.memory {
                *joined_memory = Some(path.memory);
            }
            (path.id, self.other.id)
        };
        *path = self.entry;
        Some((left, right))
    }
}

fn fold_joins(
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

fn finish_joins(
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

// Whole-region folding can remove the surrounding control flow too.
// For surviving alternatives share the invocation alone. Leave every
// argument evaluation, registration, and continuation at its own site.
// Loop inputs already include their back-edge versions. A cleanup with
// distinct incoming definitions still owns its own control graph because
// Flow::finish_cleanup can instantiate it for each unwind destination.
fn share_transfers(body: &mut Program, state: &mut FoldState) -> bool {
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

// A writer can supply the incoming state of a later invocation only
// along a common path. Keep independent terminal calls on the ordinary
// continuation pass, even when a choice has many arms.
fn serial_writers(body: &Program, frames: &[FrameEffects]) -> bool {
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

// A pair of mutually exclusive calls has one observable instance when
// target and argument identities agree. Coexisting sequential calls never
// pass this test. Fold inner branches first, without expanding a callee.
fn fold_alternatives(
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

fn fold_region(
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

// Cut only at a complete lexical join. A return in the retained
// prefix still exits its call frame without running the shared tail.
fn linear_suffix(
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

// Unknown plans (including dispatch families and recursive components)
// consume all inputs. In a complete plan an absent formal has no path to
// an observable storage operation, return, or capture.
fn demanded(inputs: &[Option<Vec<bool>>], target: Id, slot: usize) -> bool {
    inputs[target]
        .as_ref()
        .is_none_or(|used| used.get(slot) == Some(&true))
}

#[derive(Clone, Default)]
struct FrameEffects {
    // A stable computation can allocate or write. Only a scalar result
    // with no writes to incoming storage can use an application number.
    stable: bool,
    confined: bool,
    fresh: bool,
    outer_fresh: bool,
    // Canonical producer and operand positions for an untouched result.
    // Only used by the visibility projection. Replay keeps every step.
    producer: Option<(Id, Vec<Option<usize>>)>,
    contents: bool,
    deterministic: bool,
    summary: Option<Summary>,
    edges: usize,
    result: Option<Id>,
    written: Option<WriteSites>,
    // Leaf readers have no nested replay to share. Keep their scalar
    // observations local without adding call and unwind blocks.
    leaf_reader: bool,
    may_panic: bool,
    reads_only: bool,
    forwards: bool,
}

// Each frame owns only its local operations. A call references another
// summary and binds its inputs, even if the callee performs writes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Operand {
    Input(usize),
    Saved(usize),
    Constant(Subscript),
    Unknown,
}

#[derive(Clone, PartialEq, Eq)]
enum Operation {
    Text(String),
    Read(ReadOwner, Operand, Operand),
    Guard,
    Load(Operand, Role, Option<Operand>),
    Apply(Operator, [Operand; 2]),
    Call(Id, Vec<Operand>),
    Write(Operand, Role, Option<Operand>, Operand),
    Fork,
    Arm,
    Join,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct Summary {
    ops: Vec<Operation>,
    results: Vec<Operand>,
    writes: bool,
}

struct Builder<'a> {
    nodes: &'a [Node],
    ordered: Option<&'a HashMap<Id, Node>>,
    keys: &'a Subscripts,
    frames: &'a [FrameEffects],
    values: HashMap<Id, Operand>,
    observations: HashMap<Id, Operand>,
    expressions: HashMap<Id, Operand>,
    literals: Vec<(&'a str, Operand)>,
    summary: Summary,
}

impl Summary {
    pub(super) fn scalar(g: &Payloads) -> Option<Self> {
        Self::build(
            &g.nodes,
            &g.steps,
            Some(&g.ordered),
            &g.subscripts,
            &[],
            &g.exits,
        )
    }

    fn build(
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
    fn node(&self, id: Id) -> &'a Node {
        self.ordered
            .and_then(|m| m.get(&id))
            .unwrap_or(&self.nodes[id])
    }

    fn value(&self, id: Id) -> Operand {
        match self.node(id) {
            Node::Parameter(i) => Operand::Input(*i),
            _ => self.values.get(&id).copied().unwrap_or(Operand::Unknown),
        }
    }

    fn emit(&mut self, op: Operation) -> Operand {
        let id = self.summary.ops.len();
        self.summary.ops.push(op);
        Operand::Saved(id)
    }

    fn operand(&mut self, k: Subscript) -> Operand {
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
    fn expression(&mut self, k: Subscript) -> Operand {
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

    fn step(&mut self, step: &Step) -> Option<()> {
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
    fn bind_targets(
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

// Roots are only a quick rejection for visibly external actuals.
// The proof of privacy always uses the precise targets and values.
#[derive(Clone, Default)]
struct WriteSites {
    direct: bool,
    // Every nonlocal destination is the formal itself. A caller
    // supplying a private site can discharge that destination without
    // expanding the writer into each ancestor.
    direct_formals: bool,
    roots: Vec<usize>,
    steps: Vec<(usize, ResultUse)>,
    aliases: Vec<Id>,
    exclusive: HashSet<usize>,
    returns: bool,
    forwarded: Option<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResultUse {
    Discarded,
    Exit,
    Store,
    Local,
}

// The allocation owns its outer fields only. Selected children require
// destination resolution even when their holder came from a fresh factory.
fn fresh_outer(nodes: &[Node], base: Id, frames: &[FrameEffects]) -> bool {
    match nodes[base] {
        Node::Site(..) => true,
        Node::Call(f, _) => frames[f].outer_fresh,
        _ => false,
    }
}

impl WriteSites {
    fn confined(&self, body: &Program, callees: Callees<'_>) -> bool {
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

    fn origin(&self, id: Id) -> Id {
        self.aliases.get(id).copied().unwrap_or(id)
    }
}

impl FrameEffects {
    fn complete_result(&self, arena: &Arena) -> bool {
        self.result
            .is_some_and(|root| arena.summaries[root].complete)
    }
    fn direct_writes(&self) -> bool {
        self.reads_only || self.written.as_ref().is_some_and(|w| w.direct)
    }

    fn preserves_inputs(&self) -> bool {
        self.reads_only || self.deterministic || self.contents
    }

    fn set_summary(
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

    fn destinations<'a>(&'a self, args: &'a [Id]) -> Option<impl Iterator<Item = Id> + 'a> {
        let slots = &self.written.as_ref()?.roots;
        if slots.last().is_some_and(|&slot| slot >= args.len()) {
            return None;
        }
        Some(slots.iter().map(|&slot| args[slot]))
    }
}

// A reader's freshly allocated sites are scoped by the call that produced
// them. They can be selected without importing the entire return graph.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum WriterOrigin {
    Local(Id),
    Returned(Id, Id),
    Choice(Id),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ProjectionKey<'a> {
    Reader(Id, Id),
    Path(WriterOrigin, Id),
    Slot(WriterOrigin, &'a Role),
}

enum ProjectionTask<'a> {
    Result(Id, Id),
    Select(&'a Role),
    Project(WriterOrigin, &'a Role),
    Merge(usize),
    Cache(ProjectionKey<'a>),
}

#[cfg(test)]
thread_local! {
    static WRITER_PATHS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
}

struct WriterOrigins<'a> {
    pending: Vec<ProjectionTask<'a>>,
    results: Vec<WriterOrigin>,
    nodes: &'a [Node],
    arena: &'a Arena,
    mutable: &'a [bool],
    values: Vec<WriterOrigin>,
    choices: Vec<Vec<WriterOrigin>>,
    slots: HashMap<(Id, &'a Role), Option<Id>>,
    cache: HashMap<ProjectionKey<'a>, Option<WriterOrigin>>,
}

impl<'a> WriterOrigins<'a> {
    // Distinct holders can contain the same destination. Keep alternatives
    // as shared nodes until all requested slots have been selected.
    fn merge(&mut self, n: usize) -> Option<WriterOrigin> {
        let start = self.results.len() - n;
        let first = *self.results.get(start)?;
        if self.results[start..].iter().all(|&v| v == first) {
            self.results.truncate(start);
            return Some(first);
        }
        self.choices.push(self.results.split_off(start));
        Some(WriterOrigin::Choice(self.choices.len() - 1))
    }

    fn resolve(&mut self, task: ProjectionTask<'a>) -> Option<WriterOrigin> {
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

    fn evaluate(&mut self) -> Option<WriterOrigin> {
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
    fn indirect(&self, v: Id) -> bool {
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
    fn writer_aliases(&self, frames: &[FrameEffects], arena: &Arena) -> Vec<Id> {
        self.writer_bindings(frames, arena).0
    }

    fn writer_bindings(&self, frames: &[FrameEffects], arena: &Arena) -> (Vec<Id>, Vec<bool>) {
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

    fn writer_origins(&self, frames: &[FrameEffects], arena: &Arena, mutable: &[bool]) -> Vec<Id> {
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

    fn resolve_closure_results(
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
    fn callable_selections(&self, outputs: &HashSet<Id>) -> storage::Storage {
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

    fn normal_results(&self, frames: &[FrameEffects], arena: &Arena) -> Option<NormalProof> {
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
    fn closure_results(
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

    fn forward_results(&mut self, frames: &[FrameEffects], arena: &Arena) {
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

    fn write_sites(&self, frames: &[FrameEffects], arena: &Arena) -> Option<WriteSites> {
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
    fn fresh_outer_result(&self, frames: &[FrameEffects]) -> bool {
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

    fn frame_effects(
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
    fn storage_paths(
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
    fn join_forwarded_inputs(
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
    fn reader_uses(&self, frames: &[FrameEffects]) -> Option<Vec<bool>> {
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
    fn storage_operands(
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
    fn exit_calls(&self, frames: &[FrameEffects]) -> HashSet<Id> {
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
    fn append_continuations(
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
    fn replay_inputs(&self, indices: &Subscripts, live: &mut Vec<Id>) -> Option<Vec<bool>> {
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

    fn mark_live(&self, ids: &mut [Id], keep_loads: bool) {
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
    fn compact(&mut self, mut ids: Vec<Id>) {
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
    fn private_sites(&self, allow_writes: bool, initializer: impl Fn(Id) -> bool) -> Vec<bool> {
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

    fn extracted_bindings_safe(&self) -> bool {
        let private = self.private_sites(true, |_| false);
        self.nodes
            .iter()
            .all(|node| !matches!(node, Node::Unknown | Node::External))
            && self.steps.iter().all(|step| {
                !matches!(step, Step::Writable(_))
                    && !matches!(step, Step::Write(base, role, _, _)
                        if matches!(role, Role::Any | Role::All)
                            || (*role == Role::cell() && !private[*base]))
            })
    }

    fn private_slots(&self, allow_writes: bool) -> Vec<Option<(Role, Id)>> {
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

    fn stable_slot_aliases(&self) -> Vec<Id> {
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

    fn forward_stable_slots(&mut self, keys: &mut Subscripts) -> bool {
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
    fn forward_elements(&mut self, keys: &Subscripts) {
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

    fn schedule_loads(&mut self) {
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

    fn resolve_edges(&mut self, entry: &[bool], complete: &[bool]) {
        self.schedule_loads();
        // Retain the edge for unknown or forwarded potentially failing
        // operations. A fully replayed body supplies its own panic points.
        self.steps.retain_mut(|s| {
            if let Step::CallEdge(id) = s {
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
    fn forward(&self, inputs: &[Option<Vec<bool>>]) -> Option<Id> {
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

// A transparent invoker calls one of its formals once, with an optional
// entry failure. Its arguments and result must be unchanged. Retain all
// other bodies, especially branches, cleanups and multiple invocations.
struct Invoker {
    target: Id,
    inputs: Vec<Id>,
    panic: bool,
}

impl Program {
    fn invoker(&self) -> Option<Invoker> {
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
    fn close_callbacks(programs: &mut Vec<Self>, invokers: &[Option<Invoker>]) {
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
    fn bind_invocations(&mut self, invokers: &[Option<Invoker>]) {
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
    fn transfer(&self) -> Option<Boundary> {
        match self {
            Step::Exit(_) => Some(Boundary::Return),
            Step::Control(b @ (Boundary::Break | Boundary::Continue)) => Some(*b),
            _ => None,
        }
    }

    fn inputs(&self, pending: &mut Vec<Id>) {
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
    fn remap(&mut self, mut value: impl FnMut(Id) -> Id) {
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

// Package a lexical function as an ordinary plan with extra arguments
// for the captured values. Only the binding is evaluated at definition.
// An inner closure captures the enclosing invocation's local node IDs.
impl Payloads {
    // Check lexical targets once before splitting off closure bodies.
    // The enclosing declaration, complete actual vector and entry memory
    // determine the capture expressions too. Named calls are checked on
    // their original edges as each callee publishes its frame effects.
    fn lexical_reader(&self) -> bool {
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

struct ClosureProof {
    owner: usize,
    spans: Vec<Span>,
    arity: usize,
    references: HashSet<Id>,
    panic_only: HashSet<Id>,
    obligation_free: bool,
    source_safe: bool,
    immutable_carriers: HashSet<Id>,
    children: Vec<Id>,
}

struct CallProof {
    independent: Vec<bool>,
    good: Vec<bool>,
    obligation_free: Vec<bool>,
    users: Vec<Vec<Id>>,
}

impl CallProof {
    fn dependency_users(
        edges: &[Vec<Id>],
        good: &mut [bool],
        extracted: std::ops::Range<usize>,
    ) -> Vec<Vec<Id>> {
        let components = super::super::super::effects::strongly_connected_components(edges);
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
    fn independent_entries(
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
    fn invalidate(values: &mut [bool], users: &[Vec<Id>], mut queue: VecDeque<Id>) {
        while let Some(id) = queue.pop_front() {
            values[id] = false;
            for &user in &users[id] {
                if std::mem::replace(&mut values[user], false) {
                    queue.push_back(user);
                }
            }
        }
    }
    fn propagate(&mut self, queue: VecDeque<Id>) {
        Self::invalidate(&mut self.obligation_free, &self.users, queue.clone());
        Self::invalidate(&mut self.independent, &self.users, queue.clone());
        Self::invalidate(&mut self.good, &self.users, queue);
    }
}

// Callable descriptors are body identities, not storage identities. Capture
// environments remain conjunctive in the execution proof and ordered replay.
struct CallableFlow {
    facts: Vec<HashSet<Id>>,
    users: Vec<HashSet<Id>>,
    invokes: Vec<Vec<Id>>,
    returns: Vec<Id>,
    carriers: HashMap<Id, HashMap<Role, Vec<Id>>>,
    projections: Vec<Vec<(Role, Id)>>,
    queue: VecDeque<(Id, Id)>,
}

#[cfg(test)]
thread_local! {
    static CALLABLE_FLOW_FACTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CALLABLE_FLOW_EDGES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CALLABLE_FLOW_STATE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl CallableFlow {
    fn insert(&mut self, port: Id, target: Id) {
        if self.facts[port].insert(target) {
            #[cfg(test)]
            CALLABLE_FLOW_FACTS.set(CALLABLE_FLOW_FACTS.get() + 1);
            self.queue.push_back((port, target));
        }
    }

    fn edge(&mut self, from: Id, to: Id) {
        if self.users[from].insert(to) {
            #[cfg(test)]
            CALLABLE_FLOW_EDGES.set(CALLABLE_FLOW_EDGES.get() + 1);
            let targets: Vec<_> = self.facts[from].iter().copied().collect();
            for target in targets {
                self.insert(to, target);
            }
        }
    }

    fn drain(&mut self) {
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

    fn build(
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
                        if let Some(values) = actuals.get(&(i, *p)) {
                            for &value in values {
                                flow.edge(value, out);
                            }
                        } else {
                            flow.insert(out, unknown);
                        }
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

#[cfg(test)]
#[test]
fn callable_return_flow_preserves_unknowns_and_scales_by_dimension() {
    fn run(programs: &[Program]) -> (Vec<HashSet<Id>>, Vec<Id>) {
        let mut size = programs.len();
        let offsets = programs
            .iter()
            .map(|body| {
                let offset = size;
                size += body.nodes.len();
                offset
            })
            .collect::<Vec<_>>();
        CALLABLE_FLOW_FACTS.set(0);
        CALLABLE_FLOW_EDGES.set(0);
        let facts = CallableFlow::build(
            &programs.iter().collect::<Vec<_>>(),
            &offsets,
            size,
            &HashMap::new(),
            &HashMap::new(),
            &HashSet::new(),
        );
        (facts, offsets)
    }
    for grounded in [false, true] {
        let mut bodies = vec![
            Program {
                nodes: vec![Node::Call(0, vec![])],
                exits: vec![0],
                ..Default::default()
            },
            Program::default(),
        ];
        if grounded {
            bodies[0]
                .nodes
                .extend([Node::Plain, Node::Join(vec![0, 1])]);
            bodies[0].closures.push(Closure {
                value: 1,
                body: 1,
                captures: vec![],
            });
            bodies[0].exits = vec![2];
        }
        let (facts, offsets) = run(&bodies);
        assert_eq!(
            facts[offsets[0]],
            HashSet::from([if grounded { 1 } else { bodies.len() }])
        );
    }
    for approved in [false, true] {
        let bodies = [
            Program {
                nodes: vec![Node::Parameter(0)],
                exits: vec![0],
                ..Default::default()
            },
            Program {
                nodes: vec![Node::Plain],
                closures: vec![Closure {
                    value: 0,
                    body: 1,
                    captures: vec![],
                }],
                ..Default::default()
            },
        ];
        let actuals = if approved {
            HashMap::from([((0, 0), vec![3])])
        } else {
            HashMap::new()
        };
        let facts = CallableFlow::build(
            &bodies.iter().collect::<Vec<_>>(),
            &[2, 3],
            4,
            &HashMap::new(),
            &actuals,
            &HashSet::new(),
        );
        assert_eq!(facts[2], HashSet::from([if approved { 1 } else { 2 }]));
    }
    for depth in [4, 8, 16, 32] {
        let mut bodies = (0..depth)
            .map(|i| {
                if i % 2 == 0 {
                    Program {
                        nodes: vec![Node::Call(i + 1, vec![])],
                        exits: vec![0],
                        ..Default::default()
                    }
                } else {
                    Program {
                        nodes: vec![Node::Plain, Node::Plain],
                        exits: vec![1],
                        steps: vec![Step::Invoke(0, vec![], 1, Vec::new())],
                        closures: vec![Closure {
                            value: 0,
                            body: i + 1,
                            captures: vec![],
                        }],
                        ..Default::default()
                    }
                }
            })
            .collect::<Vec<_>>();
        bodies.push(Program {
            nodes: vec![Node::Plain],
            exits: vec![0],
            closures: vec![Closure {
                value: 0,
                body: depth + 1,
                captures: vec![],
            }],
            ..Default::default()
        });
        bodies.push(Program::default());
        let (facts, offsets) = run(&bodies);
        assert_eq!(facts[offsets[0]], HashSet::from([depth + 1]));
        assert!(CALLABLE_FLOW_FACTS.get() <= 4 * (depth + 2));
        assert!(CALLABLE_FLOW_EDGES.get() <= 3 * (depth + 2));
        assert!(CALLABLE_FLOW_STATE.get() <= 16 * (depth + 2));
        println!(
            "callable return depth={depth} facts={} edges={} state={}",
            CALLABLE_FLOW_FACTS.get(),
            CALLABLE_FLOW_EDGES.get(),
            CALLABLE_FLOW_STATE.get()
        );
    }
    for width in [4, 8, 16, 32] {
        let mut bodies = vec![Program::default(); width + 1];
        bodies[0] = Program {
            nodes: vec![Node::Plain; width + 2],
            exits: vec![width],
            ..Default::default()
        };
        for i in 0..width {
            bodies[0].closures.push(Closure {
                value: i,
                body: i + 1,
                captures: vec![],
            });
        }
        bodies[0].nodes[width] = Node::Join((0..width).collect());
        bodies[0].nodes[width + 1] = Node::Unknown;
        let (facts, offsets) = run(&bodies);
        assert_eq!(facts[offsets[0] + width].len(), width);
        assert!(CALLABLE_FLOW_FACTS.get() <= 5 * (width + 2));
        assert!(CALLABLE_FLOW_EDGES.get() <= 2 * (width + 2));
        assert!(CALLABLE_FLOW_STATE.get() <= 12 * (width + 2));
        println!(
            "callable return width={width} facts={} edges={} state={}",
            CALLABLE_FLOW_FACTS.get(),
            CALLABLE_FLOW_EDGES.get(),
            CALLABLE_FLOW_STATE.get()
        );
        bodies[0].nodes[width] = Node::Join((0..width).chain([width + 1]).collect());
        let (facts, offsets) = run(&bodies);
        assert!(facts[offsets[0] + width].contains(&bodies.len()));
        assert_eq!(facts[offsets[0] + width].len(), width + 1);
    }
}

fn bind_closures(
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

impl CallbackSlot {
    fn index(&self) -> usize {
        match *self {
            Self::Direct(i) | Self::Elements(i, _) => i,
        }
    }

    fn actuals<'a>(&self, g: &Payloads, body: &'a Program, at: Id) -> Option<&'a [Id]> {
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

type ClosedInput = (Id, usize, Vec<(Id, Result<Span, (Id, Option<(Id, Id)>)>)>);

struct PreparedOrder {
    write_labels: Arc<HashMap<Span, WriteWitness>>,
    programs: Vec<Program>,
    extra: Vec<Program>,
    closure_proofs: Vec<ClosureProof>,
    closure_occurrences: Vec<HashMap<Span, usize>>,
    complete: Vec<bool>,
    references: HashMap<Id, Vec<(Id, Id)>>,
    lexical_readers: Vec<bool>,
    needs_order: Vec<bool>,
    users: Vec<Vec<usize>>,
    missing: Vec<usize>,
}

impl Proofs {
    #[cfg(test)]
    fn closure_non_rebinding(extra: &[Program], start: usize) -> Vec<bool> {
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

    // Prove only the absence of formal rebinding. Value dependencies are
    // conjunctive, so no per-value set of callable targets is materialized.
    fn non_rebinding_calls(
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
        let mut actuals = HashMap::<(Id, usize), Vec<Id>>::new();
        for (&callee, sites) in references {
            let (span, count, slots) = &self.closed[&callee];
            if sites.len() != *count || self.escaped.contains(span) {
                continue;
            }
            for slot in slots {
                if !matches!(slot, CallbackSlot::Direct(_)) {
                    continue;
                }
                let mut values = Vec::new();
                let valid = sites.iter().all(|&(caller, at)| {
                    let Some(ids) = slot.actuals(&self.bodies[caller], &programs[caller], at)
                    else {
                        return false;
                    };
                    values.extend(ids.iter().map(|id| offsets[caller] + id));
                    true
                });
                if valid && !values.is_empty() {
                    actuals.insert((callee, slot.index()), values);
                }
            }
        }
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
        let mut proof = CallProof {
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

    fn closed_inputs(
        &self,
        programs: &[Program],
        extra: &[Program],
        start: usize,
        references: HashMap<Id, Vec<(Id, Id)>>,
    ) -> Vec<ClosedInput> {
        inputs::collect(self, programs, extra, start, references)
    }

    fn summary(&mut self, i: Id, body: &Program, frames: &[FrameEffects]) -> Option<Summary> {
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

    fn publish_cycles(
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
            let components = super::super::super::effects::strongly_connected_components(users);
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
    fn named_result_proofs(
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
    fn prepare_order(&mut self, effects: &[Effect]) -> PreparedOrder {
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
                g.unstable |= matches!(node, Node::External);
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
        if !self.bodies.iter().any(|g| {
            !g.reference_calls.is_empty()
                || !g.lambda_steps.is_empty()
                || g.steps
                    .iter()
                    .any(|s| matches!(s, Step::Write(..) | Step::Invoke(..)))
        }) {
            return;
        }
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
        } = self.prepare_order(effects);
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
    fn bind_callbacks(programs: &mut Vec<Program>) {
        if programs.iter().any(|body| !body.closures.is_empty()) {
            let invokers: Vec<_> = programs.iter().map(Program::invoker).collect();
            for body in programs.iter_mut() {
                body.bind_invocations(&invokers);
            }
            Program::close_callbacks(programs, &invokers);
        }
    }
    fn publish_callbacks(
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
            if let Some(targets) = targets {
                effects[callee].callbacks.insert(slot, targets);
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static WITHOUT_PROOFS: std::cell::Cell<bool> = const {std::cell::Cell::new(false)};
    pub(crate) static ORDER_INPUT_NODES: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    pub(crate) static ORDER_INPUT_STEPS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    pub(crate) static ORDER_INPUT_EDGES: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static LAMBDA_DEMAND_WORK: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    pub(crate) static LEXICAL_WRITES: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
}

#[cfg(test)]
mod projection_tests {
    use super::*;

    #[test]
    fn nested_writer_footprints_share_equal_inputs() {
        for depth in [1, 4, 16, 64] {
            let mut programs = vec![Program {
                nodes: vec![Node::Parameter(0), Node::Site(false, vec![])],
                steps: vec![Step::Write(0, Role::Element, 1, None)],
                ..Default::default()
            }];
            for f in 0..depth {
                programs.push(Program {
                    nodes: vec![
                        Node::Parameter(0),
                        Node::Call(f, vec![0]),
                        Node::Call(f, vec![0]),
                    ],
                    steps: vec![Step::Eval(1), Step::Eval(2)],
                    ..Default::default()
                });
            }
            let mut frames = Vec::new();
            let arena = Arena::default();
            for program in &programs {
                frames.push(program.frame_effects(&frames, &Effect::default(), &arena));
            }
            let body = Program {
                nodes: vec![Node::Site(false, vec![]), Node::Call(depth, vec![0])],
                ..Default::default()
            };
            let mut graph = Projection::new(
                &body,
                Callees {
                    frames: &frames,
                    programs: &programs,
                    arena: &arena,
                },
            );
            graph.project_writer(1, false);
            assert_eq!(graph.stores.len(), 1);
            assert_eq!(graph.environments.len(), depth + 2);
            assert_eq!(graph.imported.len(), 2 * depth + 1);
            assert!(programs.iter().skip(1).all(|p| p.steps.len() == 2));
        }
    }

    #[test]
    fn discarded_writer_exits_do_not_expand_forwarded_results() {
        for depth in [1, 4, 16, 64] {
            let mut programs = vec![Program {
                nodes: vec![Node::Parameter(0), Node::Site(false, vec![])],
                steps: vec![Step::Write(0, Role::Element, 1, None)],
                exits: vec![1],
                ..Default::default()
            }];
            for f in 0..depth {
                programs.push(Program {
                    nodes: vec![
                        Node::Parameter(0),
                        Node::Call(f, vec![0]),
                        Node::Call(f, vec![0]),
                        Node::Join(vec![1, 2]),
                    ],
                    steps: vec![Step::Eval(1), Step::Eval(2)],
                    exits: vec![3],
                    ..Default::default()
                });
            }
            let mut frames = Vec::new();
            let arena = Arena::default();
            for program in &programs {
                frames.push(program.frame_effects(&frames, &Effect::default(), &arena));
            }
            let body = Program {
                nodes: vec![Node::Site(false, vec![]), Node::Call(depth, vec![0])],
                steps: vec![Step::Eval(1)],
                ..Default::default()
            };
            let mut graph = Projection::new(
                &body,
                Callees {
                    frames: &frames,
                    programs: &programs,
                    arena: &arena,
                },
            );
            WRITER_VISITS.set(0);
            FoldState::default().project_calls(&mut graph);
            assert_eq!(WRITER_VISITS.get(), 2 * depth + 1);
            assert_eq!(graph.stores.len(), 1);
            assert!(graph.writers.is_empty());
            assert_eq!(graph.environments.len(), depth + 2);
            assert_eq!(graph.imported.len(), 2 * depth + 1);
        }
    }

    #[test]
    fn live_writer_results_keep_their_installed_allocations() {
        // Both calls install and return a new row on the same object.
        // The two uses must each reach their own installation.
        let programs = [
            Program {
                nodes: vec![Node::Parameter(0), Node::Site(false, vec![])],
                steps: vec![Step::Write(0, Role::Element, 1, None)],
                exits: vec![1],
                ..Default::default()
            },
            Program {
                nodes: vec![
                    Node::Parameter(0),
                    Node::Call(0, vec![0]),
                    Node::Call(0, vec![0]),
                    Node::Site(false, vec![]),
                ],
                steps: vec![
                    Step::Eval(1),
                    Step::Eval(2),
                    Step::Write(1, Role::Element, 3, None),
                    Step::Write(2, Role::Element, 3, None),
                ],
                ..Default::default()
            },
        ];
        let mut frames = Vec::new();
        let arena = Arena::default();
        for program in &programs {
            frames.push(program.frame_effects(&frames, &Effect::default(), &arena));
        }
        let body = Program {
            nodes: vec![Node::Site(false, vec![]), Node::Call(1, vec![0])],
            ..Default::default()
        };
        let mut graph = Projection::new(
            &body,
            Callees {
                frames: &frames,
                programs: &programs,
                arena: &arena,
            },
        );
        graph.project_writer(1, false);
        assert_eq!(graph.stores.len(), 4);
        let owners = Destinations::owners(&mut graph, None);
        let mut installed = HashSet::new();
        for &(_, base, _, _) in &graph.stores[..2] {
            let env = graph.writers[&base];
            let row = graph.ids[&(env, 1)];
            assert!(
                graph.stores[2..]
                    .iter()
                    .any(|&(_, dest, _, value)| dest == 0 && value == row)
            );
            assert_eq!(owners[base], owners[row]);
            assert!(installed.insert(owners[row]));
        }
    }

    #[test]
    fn initializer_operands_share_prefixes_across_join_arms() {
        for width in [1, 4, 16, 64] {
            for arms in [2, 4, 8, 16] {
                let mut keys = Subscripts::default();
                let mut nodes = vec![Node::Unknown, Node::Plain];
                for _ in 0..arms {
                    let inputs = (0..width).map(|i| Subscript::Literal(i as i128)).collect();
                    keys.initializers
                        .insert(nodes.len(), (Initializer::Object(0), inputs));
                    nodes.push(Node::Site(false, vec![]));
                }
                let join = nodes.len();
                nodes.push(Node::Join((2..join).collect()));
                let mut numbers: Vec<_> = (0..nodes.len()).collect();
                let mut reads = ReadNumbers::default();
                for id in 2..=join {
                    reads.number(&nodes, id, Some(&keys), &mut numbers, (0, false));
                    assert_eq!(numbers[id], id);
                    assert_eq!(
                        reads.scalars.observation(id).unwrap(),
                        reads.scalars.observation(2).unwrap()
                    );
                }
                println!(
                    "initializer measurements {width} {arms} {} {}",
                    reads.scalars.interned.len(),
                    reads.scalars.observations.len()
                );
                assert_eq!(reads.initializers.len(), 1);
                assert_eq!(reads.scalars.interned.len(), width);
                assert_eq!(reads.scalars.observations.len(), arms + 1);
                reads.scalars.mutation += 1;
                assert!(reads.scalars.observation(join).is_none());
            }
        }
    }

    #[test]
    fn projected_contents_keep_distinct_storage() {
        for depth in [3, 7, 16, 64] {
            for width in [2, 4, 8, 16] {
                let mut keys = Subscripts::default();
                let mut nodes = vec![Node::Unknown, Node::Plain];
                for _ in 0..width {
                    let base = nodes.len();
                    keys.initializers
                        .insert(base, (Initializer::Array, vec![Subscript::Literal(1)]));
                    nodes.push(Node::Site(false, vec![]));
                    for i in 1..=depth {
                        keys.indices.insert(base + i, Subscript::Literal(0));
                        nodes.push(Node::Select(base + i - 1, Role::Element));
                    }
                }
                let mut numbers: Vec<_> = (0..nodes.len()).collect();
                let mut reads = ReadNumbers::default();
                for id in 2..nodes.len() {
                    reads.number(&nodes, id, Some(&keys), &mut numbers, (0, false));
                    assert_eq!(numbers[id], id);
                    let level = (id - 2) % (depth + 1);
                    assert_eq!(
                        reads.scalars.observation(id).unwrap(),
                        reads.scalars.observation(2 + level).unwrap()
                    );
                }
                // One lexical load per selection and one shared content
                // projection per level, even with many independent roots.
                println!(
                    "path measurements {depth} {width} {} {}",
                    reads.loads.len(),
                    reads.scalars.observations.len()
                );
                assert_eq!(reads.loads.len(), depth * (width + 1));
                assert_eq!(reads.initializers.len(), 1);
                reads.scalars.mutation += 1;
                assert!((2..nodes.len()).all(|v| reads.scalars.observation(v).is_none()));
            }
        }
    }

    #[test]
    fn fresh_observations_share_content_only_until_mutation() {
        let frames = [FrameEffects {
            stable: true,
            contents: true,
            reads_only: true,
            summary: Some(Summary::default()),
            ..Default::default()
        }];
        for depth in [3, 7, 16, 64] {
            for width in [2, 4, 8, 16] {
                let mut reads = ReadNumbers {
                    frames: &frames,
                    ..Default::default()
                };
                let mut transfers = TransferNumbers::default();
                let n = 3 + depth * width;
                let mut numbers: Vec<_> = (0..n).collect();
                let mut versions = HashSet::new();
                for memory in 0..depth {
                    let base = 3 + memory * width;
                    for id in base..base + width {
                        assert_eq!(
                            reads.invoke((id, 0, &[2]), None, &mut numbers, memory, &mut transfers),
                            Some(memory)
                        );
                        assert_eq!(numbers[id], id);
                        let operand = Subscript::Observation(id);
                        assert_eq!(reads.scalars.canonical(operand, &numbers), operand);
                        let content = reads.scalars.observation(id).unwrap();
                        assert_eq!(Some(content), reads.scalars.observation(base));
                        assert_eq!(versions.insert(content), id == base);
                    }
                    reads.scalars.mutation += 1;
                    assert!(reads.scalars.observation(base).is_none());
                }
                let retained = reads.scalars.observations.len();
                println!(
                    "content measurements {depth} {width} {} {retained}",
                    reads.contents.len()
                );
                assert_eq!(reads.contents.len(), depth);
                assert_eq!(retained, depth * width);
                assert!(reads.scalars.forwarded.is_empty());
            }
        }
    }

    #[test]
    fn reader_applications_keep_control_inputs_and_versions() {
        // An opaque scalar computation (for instance a local reduction)
        // behind a diamond of forwarding readers. Each result must keep
        // the original input and the version, even across nested calls.
        for depth in [3, 7, 16, 64] {
            for width in [2, 4, 8, 16] {
                let mut frames = vec![FrameEffects {
                    deterministic: true,
                    reads_only: true,
                    summary: Some(Summary::default()),
                    ..Default::default()
                }];
                for callee in 0..depth {
                    let ops = (0..width)
                        .map(|_| Operation::Call(callee, vec![Operand::Input(0)]))
                        .collect();
                    let results = (0..width).map(Operand::Saved).collect();
                    frames.push(FrameEffects {
                        deterministic: true,
                        reads_only: true,
                        summary: Some(Summary {
                            ops,
                            results,
                            writes: false,
                        }),
                        edges: depth * width,
                        ..Default::default()
                    });
                }
                let mut reads = ReadNumbers {
                    frames: &frames,
                    ..Default::default()
                };
                let mut transfers = TransferNumbers::default();
                let mut values = HashSet::new();
                for version in 0..2 {
                    for input in [0, 1] {
                        let key = (depth, vec![Some(Subscript::Literal(input))], version);
                        let result = reads.evaluate(key.clone(), &mut transfers).unwrap();
                        assert!(values.insert(result.1.unwrap()));
                        for _ in 0..width {
                            assert_eq!(reads.evaluate(key.clone(), &mut transfers), Some(result));
                        }
                    }
                }
                let work = reads.work;
                let cached = reads.applications.len();
                println!("application measures {depth} {width} {work} {cached}");
                assert_eq!(work, 4 * depth * (width + 1));
                assert_eq!(cached, 4 * (depth + 1));
                assert_eq!(
                    reads.evaluate((0, vec![None], 0), &mut transfers),
                    Some((0, None))
                );
            }
        }
    }

    #[test]
    fn composed_match_reads_share_operands_and_versions() {
        use crate::semantic::builtin_types::BuiltinTypeId;
        use Operand::{Constant, Input, Saved};
        use Operator::{Choice, MatchArm, PatternBody};
        for depth in [3, 7, 16, 64] {
            for width in [2, 4, 8, 16] {
                let mut frames = Vec::new();
                let mut retained = 0;
                for level in 0..=depth {
                    let mut ops = Vec::new();
                    let mut arms = Constant(Subscript::Constructor);
                    if level == 0 {
                        ops.push(Operation::Text("len".to_owned()));
                    }
                    for arm in 0..width {
                        let result = Saved(ops.len());
                        ops.push(if level == 0 {
                            Operation::Read(
                                ReadOwner::Builtin(BuiltinTypeId::Array),
                                Saved(0),
                                Input(0),
                            )
                        } else {
                            Operation::Call(level - 1, vec![Input(0), Input(1)])
                        });
                        let pattern = Constant(Subscript::Literal(arm as i128));
                        let pair = Saved(ops.len());
                        ops.push(Operation::Apply(PatternBody, [pattern, result]));
                        let next = Saved(ops.len());
                        ops.push(Operation::Apply(MatchArm, [arms, pair]));
                        arms = next;
                    }
                    let value = Saved(ops.len());
                    ops.push(Operation::Apply(Choice, [Input(1), arms]));
                    retained += ops.len();
                    frames.push(FrameEffects {
                        summary: Some(Summary {
                            ops,
                            results: vec![value],
                            writes: false,
                        }),
                        edges: depth * width,
                        reads_only: true,
                        ..Default::default()
                    });
                }
                let mut reads = ReadNumbers {
                    frames: &frames,
                    ..Default::default()
                };
                let mut transfers = TransferNumbers::default();
                let mut result = None;
                for version in 0..2 {
                    let args = vec![Some(Subscript::Value(2)), Some(Subscript::Literal(0))];
                    let key = (depth, args, version);
                    let out = reads.evaluate(key.clone(), &mut transfers).unwrap();
                    assert_eq!(out.0, version);
                    assert!(out.1.is_some() && out.1 != result);
                    result = out.1;
                    for _ in 0..width {
                        assert_eq!(reads.evaluate(key.clone(), &mut transfers), Some(out));
                    }
                }
                let work = reads.work;
                let cached = reads.applications.len();
                let keys = reads.scalars.interned.len();
                println!("match measurements {depth} {width} {retained} {work} {cached} {keys}");
                assert_eq!(retained, 1 + (depth + 1) * (3 * width + 1));
                // Each version resumes one suspended call per level.
                assert_eq!(work, 2 * (retained + depth));
                assert_eq!(cached, 2 * (depth + 1));
                assert_eq!(keys, 4 * width);
                assert_eq!(reads.reads.len(), 2);
            }
        }
    }

    #[test]
    fn composed_effects_keep_shared_frames_and_serial_versions() {
        use Boundary::{Arm, Fork, Join};
        for depth in [3, 8, 32, 64] {
            for width in [2, 4, 8] {
                for serial in [false, true] {
                    let mut frames = Vec::new();
                    let mut retained = 0;
                    let edges = depth * width;
                    for level in 0..=depth {
                        let mut nodes = vec![Node::Parameter(0), Node::Parameter(1)];
                        let mut steps = Vec::new();
                        if level == 0 {
                            steps.push(Step::Write(
                                0,
                                Role::Field("row".into()),
                                1,
                                Some(Span::new(1, 2, 1, 1)),
                            ));
                        } else {
                            for i in 0..width {
                                if !serial && i + 1 < width {
                                    steps.push(Step::Control(Fork));
                                }
                                steps.push(Step::Eval(nodes.len()));
                                nodes.push(Node::Call(level - 1, vec![0, 1]));
                                if !serial && i + 1 < width {
                                    steps.push(Step::Control(Arm));
                                }
                            }
                            if !serial {
                                steps.extend(vec![Step::Control(Join); width - 1]);
                            }
                        }
                        let summary = Summary::build(
                            &nodes,
                            &steps,
                            None,
                            &Subscripts::default(),
                            &frames,
                            &[],
                        )
                        .unwrap();
                        retained += summary.ops.len();
                        frames.push(FrameEffects {
                            summary: Some(summary),
                            edges,
                            ..Default::default()
                        });
                    }
                    let mut reads = ReadNumbers {
                        frames: &frames,
                        ..Default::default()
                    };
                    let mut transfers = TransferNumbers::default();
                    let application = (
                        depth,
                        vec![Some(Subscript::Value(2)), Some(Subscript::Value(3))],
                        0,
                    );
                    let out = reads.evaluate(application.clone(), &mut transfers);
                    let work = reads.work;
                    for _ in 0..width {
                        assert_eq!(reads.evaluate(application.clone(), &mut transfers), out);
                    }
                    let cached = reads.applications.len();
                    let states = transfers.states.len();
                    println!(
                        "composition work {depth} {width} {serial} {retained} {work} {cached} {states}"
                    );
                    assert_eq!(reads.work, work);
                    assert_eq!(
                        retained,
                        1 + if serial {
                            edges
                        } else {
                            depth * (4 * width - 3)
                        }
                    );
                    if serial {
                        // More serial versions than explicit call edges.
                        assert_eq!(out, None);
                        assert!(
                            states > 1
                                && states <= edges
                                && cached <= edges + 1
                                && work <= 3 * edges
                        );
                    } else {
                        assert_eq!(out, Some((1, None)));
                        assert_eq!(cached, depth + 1);
                        assert_eq!(states, 1);
                        assert_eq!(work, retained + depth);
                    }
                }
            }
        }
    }

    #[test]
    fn composed_field_readers_reuse_segments_per_memory_version() {
        for depth in [1, 4, 16, 64] {
            let mut frames = Vec::new();
            for level in 0..depth {
                let mut body = Program {
                    nodes: vec![Node::Parameter(0)],
                    ..Default::default()
                };
                if level > 0 {
                    body.nodes.push(Node::Call(level - 1, vec![0]));
                }
                let last = body.nodes.len();
                body.nodes
                    .push(Node::Select(last - 1, Role::Field("next".into())));
                let steps: Vec<_> = (1..=last).map(Step::Eval).collect();
                let summary = Summary::build(
                    &body.nodes,
                    &steps,
                    None,
                    &Subscripts::default(),
                    &frames,
                    &[last],
                )
                .unwrap();
                assert_eq!(summary.ops.len(), 1 + usize::from(level > 0));
                frames.push(FrameEffects {
                    summary: Some(summary),
                    edges: depth,
                    reads_only: true,
                    ..Default::default()
                });
            }

            let mut reads = ReadNumbers {
                frames: &frames,
                ..Default::default()
            };
            for version in 0..4 {
                let mut transfers = TransferNumbers::default();
                let key = (depth - 1, vec![Some(Subscript::Value(2))], version);
                let first = reads.evaluate(key.clone(), &mut transfers).unwrap();
                for _ in 0..64 {
                    assert_eq!(reads.evaluate(key.clone(), &mut transfers), Some(first));
                }
                assert_eq!(reads.loads.len(), depth * (version + 1));
                assert_eq!(reads.applications.len(), depth * (version + 1));
            }
        }
    }

    #[test]
    fn repeated_reader_paths_share_resolved_and_unknown_prefixes() {
        for depth in [1, 4, 16, 64] {
            let mut arena = Arena::default();
            let mut root = arena.intern(Node::Parameter(0));
            for _ in 0..depth {
                root = arena.select(root, Role::Element);
            }
            let frames = [FrameEffects {
                reads_only: true,
                result: Some(root),
                ..Default::default()
            }];
            for calls in [1, 4, 16, 64] {
                for known in [false, true] {
                    let mut body = Program {
                        nodes: vec![Node::Parameter(0)],
                        ..Default::default()
                    };
                    if known {
                        for child in 0..depth {
                            body.nodes
                                .push(Node::Site(false, vec![(Role::Element, child)]));
                        }
                    }
                    let start = body.nodes.len();
                    for _ in 0..calls {
                        body.nodes.push(Node::Call(0, vec![start - 1]));
                    }
                    WRITER_PATHS.set(0);
                    let aliases = body.writer_aliases(&frames, &arena);
                    assert_eq!(WRITER_PATHS.get(), depth);
                    for (id, &origin) in aliases.iter().enumerate().skip(start) {
                        assert_eq!(origin, if known { 0 } else { id });
                    }
                }
            }
        }
    }

    #[test]
    fn shallow_writes_bind_only_demanded_result_levels() {
        for depth in [4, 16, 64] {
            let mut results = vec![Node::Plain];
            for i in 0..depth {
                results.push(Node::Site(false, vec![(Role::Element, i)]));
            }
            let arena = Arena {
                nodes: results,
                ..Default::default()
            };
            let frames = [FrameEffects {
                reads_only: true,
                result: Some(depth),
                ..Default::default()
            }];
            for calls in [1, 4, 16, 64] {
                let mut body = Program::default();
                for _ in 0..calls {
                    let id = body.nodes.len();
                    body.nodes.extend([
                        Node::Call(0, vec![]),
                        Node::Select(id, Role::Element),
                        Node::Site(false, vec![]),
                    ]);
                    body.steps
                        .push(Step::Write(id + 1, Role::Element, id + 2, None));
                }
                let mut graph = Projection::new(
                    &body,
                    Callees {
                        frames: &frames,
                        programs: &[],
                        arena: &arena,
                    },
                );
                let owners = Destinations::owners(&mut graph, None);
                let rows: HashSet<_> = (0..calls).map(|i| owners[3 * i + 1]).collect();
                assert_eq!(rows.len(), calls);
                assert_eq!(graph.imported.len(), 3 * calls);
            }
        }
    }
}

#[cfg(test)]
#[test]
fn ordered_mutation_witnesses_survive_serialization_and_joins() {
    let at = Span::new(10, 14, 1, 11);
    let bodies: Arc<BodyArena> = Arc::new(
        vec![Program {
            nodes: vec![Node::Parameter(0), Node::Plain],
            steps: vec![Step::Write(0, Role::Element, 1, Some(at))],
            ..Default::default()
        }]
        .into(),
    );
    let plan = |name: &str| Plan {
        root: 0,
        entry_panic: false,
        bodies: bodies.clone(),
        write_labels: Arc::new(HashMap::from([(
            at,
            WriteWitness::Ordinary(Some(name.into())),
        )])),
    };
    let original = plan("Array::sort");
    let serialized = serde_json::to_string(&original).unwrap();
    let restored: Plan = serde_json::from_str(&serialized).unwrap();
    let before = method_fingerprint(
        [Some(Effect {
            order: Some(original.clone()),
            ..Default::default()
        })]
        .into_iter(),
    );
    getters::Analysis::get(&original);
    assert!(original.bodies.summaries.get().is_some());
    assert!(restored.bodies.summaries.get().is_none());
    assert_eq!(serde_json::to_string(&original).unwrap(), serialized);
    assert_eq!(
        method_fingerprint(
            [Some(Effect {
                order: Some(original.clone()),
                ..Default::default()
            })]
            .into_iter()
        ),
        before
    );
    assert_eq!(original, restored);
    assert_ne!(original, plan("Array::swap"));
    let effect = |plan| Effect {
        order: Some(plan),
        ..Default::default()
    };
    assert_ne!(
        method_fingerprint([Some(effect(original.clone()))].into_iter()),
        method_fingerprint([Some(effect(plan("Array::swap")))].into_iter())
    );
    let mut facts = vec![effect(original), effect(plan("Array::swap"))];
    join_orders(&mut facts, &[(at, 0), (at, 1)]);
    for fact in &facts {
        assert_eq!(
            fact.order
                .as_ref()
                .expect("complete order group")
                .write_labels
                .get(&at),
            Some(&WriteWitness::Ordinary(None))
        );
    }
    assert!(Arc::ptr_eq(
        &facts[0]
            .order
            .as_ref()
            .expect("complete order group")
            .write_labels,
        &facts[1]
            .order
            .as_ref()
            .expect("complete order group")
            .write_labels
    ));
}

#[cfg(test)]
#[test]
fn complete_plan_joins_share_arena_and_preserve_incomplete_contexts() {
    for n in [2, 16, 64] {
        let bodies: Arc<BodyArena> = Arc::new(vec![Program::default(); n].into());
        let source = Span::new(0, 1, 1, 1);
        let make = |i| Effect {
            order: Some(Plan {
                root: i,
                entry_panic: i == 1,
                bodies: bodies.clone(),
                write_labels: Arc::default(),
            }),
            ..Default::default()
        };
        let mut facts: Vec<_> = (0..n).map(make).collect();
        facts[0].callbacks.insert(
            0,
            vec![CallableInput::Closure(Plan {
                root: 0,
                entry_panic: false,
                bodies: bodies.clone(),
                write_labels: Arc::default(),
            })],
        );
        let entries: Vec<_> = (0..n).map(|i| (source, i)).collect();
        join_orders(&mut facts, &entries);
        let joined = facts[0].order.as_ref().unwrap();
        assert_eq!(joined.bodies.len(), n + 1);
        assert_eq!(
            joined.bodies[joined.root].alternatives,
            (0..n).collect::<Vec<_>>()
        );
        assert!(joined.entry_panic);
        assert!(
            facts
                .iter()
                .all(|f| Arc::ptr_eq(&f.order.as_ref().unwrap().bodies, &joined.bodies))
        );
        let CallableInput::Closure(callback) = &facts[0].callbacks[&0][0] else {
            panic!("closure")
        };
        assert!(Arc::ptr_eq(&callback.bodies, &joined.bodies));
        let mut incomplete = vec![make(0), Effect::default()];
        join_orders(&mut incomplete, &[(source, 0), (source, 1)]);
        assert!(incomplete[1].order.is_none());
        assert!(Arc::ptr_eq(
            &incomplete[0].order.as_ref().unwrap().bodies,
            &bodies
        ));
    }
}

#[cfg(test)]
#[test]
fn stable_local_slots_preserve_identity_and_exposed_uses() {
    for exposed in 0..6 {
        let role = Role::Field("slot".into());
        let mut program = Program {
            nodes: vec![
                Node::Site(false, vec![]),
                Node::Site(false, vec![(role.clone(), 0)]),
                Node::Select(1, role.clone()),
                Node::Select(1, role.clone()),
            ],
            steps: vec![
                Step::Eval(0),
                Step::Eval(2),
                Step::Control(Boundary::Panic),
                Step::Eval(3),
            ],
            ..Default::default()
        };
        match exposed {
            0 => {}
            1 => program.nodes.push(Node::Call(0, vec![1])),
            2 => program.closures.push(Closure {
                value: 3,
                body: 0,
                captures: vec![1],
            }),
            3 => program.exits.push(1),
            4 => program.steps.push(Step::Write(1, role, 0, None)),
            5 => program.nodes.push(Node::Join(vec![1])),
            _ => unreachable!(),
        }
        let steps = program.steps.clone();
        let mut keys = Subscripts::default();
        keys.loads
            .insert(3, ScalarLoad::Projection(2, Role::Element));
        keys.operations.push((
            Operator::Index,
            [Subscript::Value(2), Subscript::Literal(0)],
        ));
        keys.outputs.push(Subscript::Observation(2));
        program.forward_stable_slots(&mut keys);
        let expected = if exposed == 0 { 0 } else { 2 };
        assert_eq!(
            keys.loads.get(&3),
            Some(&ScalarLoad::Projection(expected, Role::Element))
        );
        assert_eq!(keys.operations[0].1[0], Subscript::Value(expected));
        assert_eq!(keys.outputs, vec![Subscript::Observation(expected)]);
        if exposed == 0 {
            assert_eq!(
                program.steps,
                vec![Step::Eval(0), Step::Control(Boundary::Panic)]
            );
        } else {
            assert_eq!(program.steps, steps);
        }
        assert_eq!(program.nodes[0], Node::Site(false, vec![]));
        for id in [2, 3] {
            if exposed == 0 {
                assert_eq!(program.nodes[id], Node::Join(vec![0]));
            } else {
                assert!(matches!(program.nodes[id], Node::Select(1, _)));
            }
        }
    }
}

#[cfg(test)]
#[test]
fn closure_binding_certificates_reject_nested_hazards() {
    let leaf = Program {
        nodes: vec![Node::Plain],
        ..Default::default()
    };
    let parent = Program {
        nodes: vec![Node::Plain],
        closures: vec![Closure {
            value: 0,
            body: 10,
            captures: vec![0],
        }],
        ..Default::default()
    };
    assert_eq!(
        Proofs::closure_non_rebinding(&[leaf.clone(), parent.clone()], 10),
        vec![true, true]
    );
    for node in [Node::Unknown, Node::External, Node::Call(0, vec![])] {
        let mut bad = leaf.clone();
        bad.nodes.push(node);
        assert_eq!(
            Proofs::closure_non_rebinding(&[bad, parent.clone()], 10),
            vec![false, false]
        );
    }
    for step in [
        Step::Write(0, Role::cell(), 0, None),
        Step::Write(0, Role::Any, 0, None),
        Step::Write(0, Role::All, 0, None),
        Step::Writable(0),
        Step::CallEdge(0),
        Step::Invoke(0, vec![], 0, Vec::new()),
    ] {
        let mut bad = leaf.clone();
        bad.steps.push(step);
        assert_eq!(
            Proofs::closure_non_rebinding(&[bad, parent.clone()], 10),
            vec![false, false]
        );
    }
    for body in [0, 11, usize::MAX] {
        let mut bad = parent.clone();
        bad.closures[0].body = body;
        assert_eq!(
            Proofs::closure_non_rebinding(&[leaf.clone(), bad], 10),
            vec![true, false]
        );
    }
    let mut field = leaf;
    field
        .steps
        .push(Step::Write(0, Role::Field("x".into()), 0, None));
    assert_eq!(
        Proofs::closure_non_rebinding(&[field, parent], 10),
        vec![true, true]
    );
}

#[cfg(test)]
#[test]
fn callable_slot_certificates_preserve_rebinding_and_escape_boundaries() {
    for role in [
        Role::Field("slot".into()),
        Role::Element,
        Role::Payload("Box".into(), 0),
    ] {
        let base = Program {
            nodes: vec![
                Node::Plain,
                Node::Site(false, vec![(role.clone(), 0)]),
                Node::Select(1, role.clone()),
            ],
            steps: vec![Step::Write(1, role.clone(), 0, None)],
            ..Default::default()
        };
        assert!(base.private_slots(true)[1].is_some());
        assert!(base.private_slots(false)[1].is_none());
        assert_eq!(base.stable_slot_aliases()[2], 2);
        for escape in 0..5 {
            let mut body = base.clone();
            match escape {
                0 => body.nodes.push(Node::Join(vec![1])),
                1 => body.steps.push(Step::Invoke(0, vec![1], 0, Vec::new())),
                2 => body.exits.push(1),
                3 => body.closures.push(Closure {
                    value: 0,
                    body: 0,
                    captures: vec![1],
                }),
                4 => body.steps.push(Step::Write(1, Role::Any, 0, None)),
                _ => unreachable!(),
            }
            assert!(body.private_slots(true)[1].is_none());
        }
    }
}

#[cfg(test)]
#[test]
fn allocation_subscription_requires_exclusive_occurrences() {
    let mut body = Program {
        nodes: vec![Node::Call(0, vec![]), Node::Call(0, vec![])],
        steps: vec![Step::Eval(0), Step::Eval(1)],
        ..Default::default()
    };
    assert!(!body.exclusive_steps(&[0, 1]));
    body.steps[1] = Step::Eval(0);
    assert!(!body.exclusive_steps(&[0, 1]));
    body.steps = vec![
        Step::Control(Boundary::Fork),
        Step::Eval(0),
        Step::Control(Boundary::Arm),
        Step::Eval(1),
        Step::Control(Boundary::Join),
    ];
    assert!(body.exclusive_steps(&[1, 3]));
    body.steps = vec![
        Step::Control(Boundary::While),
        Step::Eval(0),
        Step::Control(Boundary::Done),
    ];
    assert!(!body.exclusive_steps(&[1]));
}

#[cfg(test)]
#[test]
fn outer_allocation_proof_preserves_borrowed_children_and_unknowns() {
    let frames = [
        FrameEffects {
            outer_fresh: true,
            ..Default::default()
        },
        FrameEffects::default(),
    ];
    let nodes = vec![
        Node::Parameter(0),
        Node::Site(false, vec![(Role::Element, 0)]),
        Node::Select(1, Role::Element),
        Node::Call(0, vec![0]),
        Node::Call(1, vec![0]),
        Node::Join(vec![1, 3]),
        Node::Join(vec![1, 0]),
        Node::Join(vec![]),
        Node::Join(vec![8]),
        Node::Join(vec![1, 1]),
        Node::Unknown,
    ];
    for (root, expected) in [
        (0, false),
        (1, true),
        (2, false),
        (3, true),
        (4, false),
        (5, true),
        (6, false),
        (7, false),
        (8, false),
        (9, true),
        (10, false),
    ] {
        let body = Program {
            nodes: nodes.clone(),
            exits: vec![root],
            ..Default::default()
        };
        assert_eq!(body.fresh_outer_result(&frames), expected, "root {root}");
    }
    assert!(!frames[0].contents);
    assert!(frames[0].result.is_none());
}

#[cfg(test)]
thread_local! {
    static OUTER_PROOF_STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
#[test]
fn outer_allocation_proof_depth_and_fanout_share_completed_nodes() {
    for depth in [4, 16, 64, 256] {
        for width in [2, 8, 32] {
            let mut body = Program {
                nodes: vec![Node::Site(false, vec![])],
                ..Default::default()
            };
            for level in 1..=depth {
                body.nodes.push(Node::Join(vec![level - 1; width]));
            }
            body.exits = vec![depth];
            OUTER_PROOF_STEPS.set(0);
            assert!(body.fresh_outer_result(&[]));
            let work = OUTER_PROOF_STEPS.get();
            assert_eq!(work, depth * width + depth + 2);
            println!(
                "outer proof depth={depth} width={width} work={work} nodes={}",
                body.nodes.len()
            );
            body.nodes[0] = Node::Parameter(0);
            assert!(!body.fresh_outer_result(&[]));
        }
    }
}

#[cfg(test)]
#[test]
fn producer_identity_forwards_borrowed_children_only_when_unobserved() {
    let role = Role::Field("row".into());
    let leaf = Program {
        nodes: vec![Node::Parameter(0), Node::Site(false, vec![])],
        steps: vec![Step::Write(1, role.clone(), 0, None)],
        exits: vec![1],
        ..Default::default()
    };
    let arena = Arena::default();
    let mut frame = leaf.frame_effects(&[], &Effect::default(), &arena);
    frame.set_summary(
        None,
        0,
        None,
        &leaf,
        Callees {
            frames: &[],
            programs: &[],
            arena: &arena,
        },
    );
    assert!(frame.confined && frame.outer_fresh && !frame.fresh);
    let frames = [frame];
    let programs = [leaf];
    let callees = Callees {
        frames: &frames,
        programs: &programs,
        arena: &arena,
    };
    for modification in 0..5 {
        let mut parent = Program {
            nodes: vec![
                Node::Parameter(0),
                Node::Call(0, vec![0]),
                Node::Select(1, role.clone()),
            ],
            steps: vec![Step::Eval(1)],
            exits: vec![1],
            ..Default::default()
        };
        match modification {
            0 => (),
            1 => parent.steps.push(Step::Write(1, role.clone(), 0, None)),
            2 => parent.steps.push(Step::Write(2, Role::Element, 0, None)),
            3 => parent
                .steps
                .insert(0, Step::Write(2, Role::Element, 0, None)),
            4 => parent.steps.push(Step::Write(0, Role::Element, 1, None)),
            _ => unreachable!(),
        }
        let mut frame = parent.frame_effects(&frames, &Effect::default(), &arena);
        frame.set_summary(None, 0, None, &parent, callees);
        assert_eq!(
            frame.producer,
            (modification == 0).then_some((0, vec![Some(0)])),
            "modification {modification}"
        );
    }
}

impl Program {
    fn obligation_free(&self, panic_only: &HashSet<Id>, child: impl Fn(Id) -> bool) -> bool {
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

#[cfg(test)]
#[test]
fn closure_capability_demand_rejects_hidden_effects() {
    let base = Program {
        nodes: vec![
            Node::Parameter(0),
            Node::Site(false, vec![(Role::Element, 0)]),
            Node::Select(1, Role::Element),
        ],
        steps: vec![Step::Eval(2)],
        exits: vec![2],
        ..Default::default()
    };
    assert!(base.obligation_free(&HashSet::new(), |_| false));
    for node in [Node::Unknown, Node::External, Node::Call(0, vec![0])] {
        let mut body = base.clone();
        body.nodes.push(node);
        assert!(!body.obligation_free(&HashSet::new(), |_| false));
    }
    for step in [
        Step::Write(0, Role::Element, 1, None),
        Step::Writable(0),
        Step::Invoke(0, vec![1], 2, Vec::new()),
        Step::CallEdge(1),
        Step::Control(Boundary::RegisterRecovery),
    ] {
        let mut body = base.clone();
        body.steps.push(step);
        assert!(!body.obligation_free(&HashSet::new(), |_| false));
    }
    let mut packaging = base;
    packaging.steps.push(Step::CallEdge(1));
    assert!(packaging.obligation_free(&HashSet::from([1]), |_| false));
}

#[cfg(test)]
#[test]
fn closure_capability_demand_depth_and_fanout_share_child_proofs() {
    for depth in [4, 16, 64, 256] {
        for width in [2, 8, 32] {
            let mut proofs = vec![true];
            LAMBDA_DEMAND_WORK.set(0);
            for level in 0..depth {
                let body = Program {
                    nodes: vec![Node::Plain; 2 * width],
                    closures: (0..width)
                        .map(|value| Closure {
                            value,
                            body: level,
                            captures: vec![],
                        })
                        .collect(),
                    steps: (0..width)
                        .flat_map(|value| {
                            [
                                Step::CallEdge(width + value),
                                Step::Invoke(value, vec![], width + value, Vec::new()),
                            ]
                        })
                        .collect(),
                    ..Default::default()
                };
                let result = body.obligation_free(&HashSet::new(), |child| {
                    proofs.get(child).copied().unwrap_or(false)
                });
                assert!(result);
                proofs.push(result);
            }
            assert_eq!(LAMBDA_DEMAND_WORK.get(), 7 * depth * width);
            let missing = Program {
                nodes: vec![Node::Plain],
                closures: vec![Closure {
                    value: 0,
                    body: proofs.len(),
                    captures: vec![],
                }],
                ..Default::default()
            };
            assert!(!missing.obligation_free(&HashSet::new(), |child| {
                proofs.get(child).copied().unwrap_or(false)
            }));
        }
    }
}

impl Program {
    // Calls and exact invocation outputs are covered by the shared proof
    // dependency graph; mutation and unknown source operations seed failure.
    // Named bodies may retain unused arena sentinels. Only values in the
    // executable operand closure can make this proof incomplete.
    fn known_obligation_inputs(&self) -> bool {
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
            if matches!(node, Node::Unknown | Node::External) {
                return false;
            }
            node.each(|child| pending.push(child));
        }
        true
    }

    fn obligation_seed(&self, panic_only: &HashSet<Id>, lexical: bool) -> bool {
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

#[cfg(test)]
#[test]
fn callable_carriers_preserve_provenance_and_scale_across_dimensions() {
    for depth in [1, 4, 16] {
        for width in [1, 4, 8] {
            for targets in [1, 4, 8] {
                for unknown in [false, true] {
                    let mut bodies = Vec::<Program>::new();
                    let mut marks = Vec::new();
                    let mut leaf = Program::default();
                    for target in 0..targets {
                        leaf.nodes
                            .push(Node::Named(Span::new(target, target + 1, 1, 1)));
                    }
                    let missing = leaf.nodes.len();
                    leaf.nodes.push(Node::Unknown);
                    let mut exits = Vec::new();
                    for _ in 0..width {
                        let id = leaf.nodes.len();
                        let mut slots: Vec<_> = (0..targets)
                            .map(|target| (Role::Payload("Packet".into(), 0), target))
                            .collect();
                        slots.push((Role::Payload("Packet".into(), 1), missing));
                        if unknown {
                            slots.push((Role::Payload("Packet".into(), 0), missing));
                        }
                        leaf.nodes.push(Node::Site(false, slots));
                        marks.push((0, id));
                        exits.push(id);
                    }
                    leaf.exits = exits;
                    bodies.push(leaf);
                    for level in 0..depth {
                        let mut layer = Program {
                            nodes: vec![Node::Call(level, vec![])],
                            ..Default::default()
                        };
                        for _ in 0..width {
                            let id = layer.nodes.len();
                            layer.nodes.push(Node::Site(
                                false,
                                vec![(Role::Payload("Layer".into(), 0), 0)],
                            ));
                            marks.push((bodies.len(), id));
                            layer.exits.push(id);
                        }
                        bodies.push(layer);
                    }
                    let query = bodies.len();
                    let mut consumer = Program {
                        nodes: vec![Node::Call(query - 1, vec![])],
                        ..Default::default()
                    };
                    for id in 0..depth {
                        consumer
                            .nodes
                            .push(Node::Select(id, Role::Payload("Layer".into(), 0)));
                    }
                    consumer
                        .nodes
                        .push(Node::Select(depth, Role::Payload("Packet".into(), 0)));
                    bodies.push(consumer);
                    let target_start = bodies.len();
                    bodies.extend((0..targets).map(|_| Program::default()));
                    let named: HashMap<_, _> = (0..targets)
                        .map(|target| (Span::new(target, target + 1, 1, 1), target_start + target))
                        .collect();
                    let mut size = bodies.len();
                    let offsets: Vec<_> = bodies
                        .iter()
                        .map(|body| {
                            let offset = size;
                            size += body.nodes.len();
                            offset
                        })
                        .collect();
                    let carriers: HashSet<_> =
                        marks.iter().map(|&(body, id)| offsets[body] + id).collect();
                    CALLABLE_FLOW_FACTS.set(0);
                    CALLABLE_FLOW_EDGES.set(0);
                    let facts = CallableFlow::build(
                        &bodies.iter().collect::<Vec<_>>(),
                        &offsets,
                        size,
                        &named,
                        &HashMap::new(),
                        &carriers,
                    );
                    let mut expected: HashSet<_> = (target_start..target_start + targets).collect();
                    if unknown {
                        expected.insert(bodies.len());
                    }
                    assert_eq!(facts[offsets[query] + depth + 1], expected);
                    let input = (depth + 1) * (width + 1) * (targets + 1);
                    assert!(CALLABLE_FLOW_FACTS.get() <= 32 * input);
                    assert!(CALLABLE_FLOW_EDGES.get() <= 16 * input);
                    assert!(CALLABLE_FLOW_STATE.get() <= 64 * input);
                    let unmarked = CallableFlow::build(
                        &bodies.iter().collect::<Vec<_>>(),
                        &offsets,
                        size,
                        &named,
                        &HashMap::new(),
                        &HashSet::new(),
                    );
                    assert_eq!(
                        unmarked[offsets[query] + depth + 1],
                        HashSet::from([bodies.len()])
                    );
                }
            }
        }
    }
}

#[cfg(test)]
#[test]
fn obligation_inputs_ignore_unreachable_slots_but_preserve_unknowns() {
    let base = Program {
        nodes: vec![
            Node::Unknown,
            Node::External,
            Node::Parameter(0),
            Node::Join(vec![3, 0]),
        ],
        exits: vec![2],
        ..Default::default()
    };
    assert!(base.known_obligation_inputs());
    for id in [0, 1, 3, 99] {
        let mut body = base.clone();
        body.exits.push(id);
        assert!(!body.known_obligation_inputs());
        body.exits.pop();
        body.steps.push(Step::Invoke(2, vec![], id, Vec::new()));
        assert!(!body.known_obligation_inputs());
        body.steps.clear();
        body.closures.push(Closure {
            value: 2,
            body: 0,
            captures: vec![id],
        });
        assert!(!body.known_obligation_inputs());
    }
    for node in [
        Node::Select(0, Role::Element),
        Node::Site(false, vec![(Role::Element, 1)]),
        Node::Call(0, vec![0]),
    ] {
        let mut body = base.clone();
        body.nodes.push(node);
        body.exits = vec![4];
        assert!(!body.known_obligation_inputs());
    }
}

fn publish_closure_verdicts(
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

#[cfg(test)]
#[test]
fn independent_callable_exports_require_complete_body_dependencies() {
    for mode in 0..13 {
        let proof = Proofs::new(1, HashMap::new());
        let programs = [Program::default()];
        let mut body = Program {
            nodes: vec![Node::Plain],
            ..Default::default()
        };
        match mode {
            0 => {}
            1 => body.nodes[0] = Node::Unknown,
            2 => body.steps.push(Step::Writable(0)),
            3 => body.steps.push(Step::CallEdge(0)),
            4 => body.nodes[0] = Node::Call(0, vec![]),
            5 => body.steps.push(Step::Write(0, Role::cell(), 0, None)),
            6 => {}
            7..=12 => {
                body.nodes
                    .push(Node::Site(mode == 11, vec![(Role::cell(), 0)]));
                body.steps.push(Step::Write(1, Role::cell(), 0, None));
                match mode {
                    8 => body.nodes.push(Node::Call(0, vec![1])),
                    9 => body.closures.push(Closure {
                        value: 0,
                        body: 0,
                        captures: vec![1],
                    }),
                    10 => body.exits.push(1),
                    12 => body.steps.push(Step::Write(1, Role::Any, 0, None)),
                    _ => {}
                }
            }
            _ => unreachable!(),
        }
        let metadata = [ClosureProof {
            owner: 0,
            spans: vec![],
            arity: 0,
            references: HashSet::new(),
            panic_only: HashSet::new(),
            obligation_free: false,
            source_safe: mode != 6,
            immutable_carriers: HashSet::new(),
            children: vec![],
        }];
        let mut complete = [false];
        let result = proof.non_rebinding_calls(
            &programs,
            &[body],
            &metadata,
            &HashMap::new(),
            &mut complete,
        );
        assert_eq!(result.independent[1], matches!(mode, 0 | 7), "mode={mode}");
        assert!(!result.good[1]);
    }
    let proof = Proofs::new(1, HashMap::new());
    let programs = [Program::default()];
    let extra = [Program {
        nodes: vec![Node::Call(0, vec![])],
        ..Default::default()
    }];
    let metadata = [ClosureProof {
        owner: 0,
        spans: vec![],
        arity: 0,
        references: HashSet::new(),
        panic_only: HashSet::new(),
        obligation_free: false,
        source_safe: true,
        immutable_carriers: HashSet::new(),
        children: vec![],
    }];
    let mut complete = [true];
    let mut result =
        proof.non_rebinding_calls(&programs, &extra, &metadata, &HashMap::new(), &mut complete);
    assert!(result.independent[1]);
    result.propagate(VecDeque::from([0]));
    assert!(!result.independent[1]);
}

#[cfg(test)]
#[test]
fn synchronized_write_witness_survives_serialization_and_mixed_join() {
    let witnesses = [
        WriteWitness::Ordinary(None),
        WriteWitness::Ordinary(Some("a".into())),
        WriteWitness::Ordinary(Some("b".into())),
        WriteWitness::Synchronized,
        WriteWitness::Mixed,
    ];
    for a in &witnesses {
        for b in &witnesses {
            let mut ab = a.clone();
            ab.merge(b);
            let mut ba = b.clone();
            ba.merge(a);
            assert_eq!(ab, ba);
            let mut again = ab.clone();
            again.merge(&ab);
            assert_eq!(ab, again);
            assert_eq!(
                ab.transfers_payload(),
                a.transfers_payload() || b.transfers_payload()
            );
            for c in &witnesses {
                let mut left = ab.clone();
                left.merge(c);
                let mut bc = b.clone();
                bc.merge(c);
                let mut right = a.clone();
                right.merge(&bc);
                assert_eq!(left, right);
            }
        }
    }
    let at = Span::new(10, 14, 1, 11);
    let bodies: Arc<BodyArena> = Arc::new(
        vec![Program {
            nodes: vec![
                Node::Parameter(0),
                Node::Plain,
                Node::Select(0, Role::GuardedCell),
            ],
            borrowed_parameters: std::collections::BTreeMap::from([(0, at)]),
            inferred_parameters: std::collections::BTreeSet::from([0]),
            steps: vec![
                Step::Eval(2),
                Step::Write(0, Role::cell(), 1, Some(at)),
                Step::Invoke(0, vec![2], 1, vec![0]),
            ],
            ..Default::default()
        }]
        .into(),
    );
    let make = |witness| Plan {
        root: 0,
        entry_panic: false,
        bodies: bodies.clone(),
        write_labels: Arc::new(HashMap::from([(at, witness)])),
    };
    let synchronized = make(WriteWitness::Synchronized);
    let restored: Plan =
        serde_json::from_str(&serde_json::to_string(&synchronized).unwrap()).unwrap();
    assert_eq!(synchronized, restored);
    assert_eq!(
        restored.write_labels.get(&at),
        Some(&WriteWitness::Synchronized)
    );
    let mut effects = vec![
        Effect {
            order: Some(synchronized),
            ..Default::default()
        },
        Effect {
            order: Some(make(WriteWitness::Ordinary(Some("value".into())))),
            ..Default::default()
        },
    ];
    join_orders(&mut effects, &[(at, 0), (at, 1)]);
    for effect in effects {
        let plan = effect.order.unwrap();
        assert_eq!(plan.write_labels.get(&at), Some(&WriteWitness::Mixed));
        let restored: Plan = serde_json::from_str(&serde_json::to_string(&plan).unwrap()).unwrap();
        assert_eq!(restored.write_labels.get(&at), Some(&WriteWitness::Mixed));
    }
}
