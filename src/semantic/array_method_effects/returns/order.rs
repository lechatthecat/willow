//! Keep read locations symbolic until actual argument identity is known.
//! Body-local node numbers address all outputs, stores and reads together.
mod fold_state;
mod program_analysis;
mod value_numbers;
use fold_state::fold_alternatives;
mod control_flow;
use control_flow::{acyclic_entries, factor_handlers, route_jumps};
mod callable_evidence;

use super::*;
use storage::{Boundary, ControlStream};
pub(crate) mod getters;
mod inputs;
pub(crate) mod pure_returns;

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

#[cfg(test)]
thread_local! { pub(crate) static CALLBACK_DEPENDENCY_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
#[cfg(test)]
thread_local! { pub(crate) static CALLBACK_WATCH_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
#[cfg(test)]
thread_local! {
    pub(crate) static CALLBACK_WATCH_STATE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static CALLBACK_REUSE_DISABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(crate) static CALLBACK_REPLAY_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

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
    crate::compiler_db::syntax::artifact(method_shape(methods)).expect("call dependencies")
}

/// The same fingerprint with every source location replaced by `map`.
pub(crate) fn located_fingerprint(
    methods: impl Iterator<Item = Option<Effect>>,
    map: &dyn Fn(Span) -> Option<Span>,
) -> serde_json::Value {
    crate::compiler_db::syntax::located(&method_shape(methods), map).expect("call dependencies")
}

fn method_shape(methods: impl Iterator<Item = Option<Effect>>) -> impl serde::Serialize {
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
                             witness,
                             value,
                             inputs,
                         }| {
                            (group, target, path, role, witness, link(value), inputs)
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
    (
        roots,
        table.bodies,
        nodes,
        table
            .write_labels
            .into_iter()
            .filter(|(at, _)| table.used_writes.contains(at))
            .collect::<Vec<_>>(),
    )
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

// A possible panic adds an exceptional successor at a gap between
// transfers. It does not change the normal path. Keep the source index
// of one such edge per gap, including the gaps before and after an arm.
// Only combine gaps after proving the entire control skeleton equal:
// each then has the same active handlers, loop targets and memory.
struct TransferOrder {
    steps: Vec<usize>,
    unwind: Vec<usize>,
}

// A jump immediately followed by its lexical cleanup has only one
// normal continuation. Route it from the cleanup's normal exit. A panic
// in the protected region or the cleanup still takes its own unwind edge.

// Only a reachable latch or continue carries another storage version
// into a loop. Keep every control edge (including a possible zero-trip
// exit), but don't manufacture a memory definition for an acyclic entry.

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

#[derive(Default)]
struct TransferNumbers<'a> {
    operations: HashMap<Transition<'a>, Id>,
    states: HashMap<(Id, Id), (Id, Option<Id>)>,
}

// Whole-region folding can remove the surrounding control flow too.
// For surviving alternatives share the invocation alone. Leave every
// argument evaluation, registration, and continuation at its own site.
// Loop inputs already include their back-edge versions. A cleanup with
// distinct incoming definitions still owns its own control graph because
// Flow::finish_cleanup can instantiate it for each unwind destination.

// A writer can supply the incoming state of a later invocation only
// along a common path. Keep independent terminal calls on the ordinary
// continuation pass, even when a choice has many arms.

// A pair of mutually exclusive calls has one observable instance when
// target and argument identities agree. Coexisting sequential calls never
// pass this test. Fold inner branches first, without expanding a callee.

// Cut only at a complete lexical join. A return in the retained
// prefix still exits its call frame without running the shared tail.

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

// A transparent invoker calls one of its formals once, with an optional
// entry failure. Its arguments and result must be unchanged. Retain all
// other bodies, especially branches, cleanups and multiple invocations.
struct Invoker {
    target: Id,
    inputs: Vec<Id>,
    panic: bool,
}

// Package a lexical function as an ordinary plan with extra arguments
// for the captured values. Only the binding is evaluated at definition.
// An inner closure captures the enclosing invocation's local node IDs.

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
    callable_obligations: Vec<bool>,
    independent: Vec<bool>,
    good: Vec<bool>,
    obligation_free: Vec<bool>,
    users: Vec<Vec<Id>>,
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
    pub(crate) static CONSERVATIVE_CALLABLE_DEMAND: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static WITHOUT_FORMAL_PORTS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static CALLABLE_FLOW_FACTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CALLABLE_FLOW_EDGES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CALLABLE_FLOW_STATE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static CLOSED_INPUT_FACTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static CLOSED_INPUT_DELIVERIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static CLOSED_INPUT_STATE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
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
