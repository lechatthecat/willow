//! Instantiate ordered field operations once per lexical invocation.
//! Parameters and captured values come from the caller. Only a local
//! allocation receives a new site, shared by all of this frame's outputs.
use super::*;
use crate::semantic::array_method_effects::returns::order::WriteWitness;

use crate::semantic::array_method_effects::returns::order::getters::{
    Analysis, Factory, Getter, Normalized, Output, local_storage, selector,
};
use crate::semantic::array_method_effects::returns::{Plan, Step};
use std::sync::Arc;

#[cfg(test)]
thread_local! {
    pub(super) static GETTER_ELISION_DISABLED:std::cell::Cell<bool>=const{std::cell::Cell::new(false)};
    pub(super) static GETTER_ELISIONS:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
    pub(super) static GETTER_BIND_EDGES:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
    pub(super) static ENV_CREATOR_REPLAYS:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
    pub(super) static ENV_SNAPSHOT_VISITS:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
    pub(super) static ENV_RETAINED:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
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
impl Output {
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
                #[cfg(test)]
                GETTER_BIND_EDGES.set(GETTER_BIND_EDGES.get() + 1);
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
    getters: Arc<HashMap<usize, Getter>>,
    normalized: Arc<Normalized>,
    leaves: Arc<HashMap<usize, Factory>>,
    outputs: HashMap<usize, Forward>,
}

impl Factories {
    fn collect(plan: &Plan, seen: &HashSet<usize>, incoming: &HashMap<usize, Vec<usize>>) -> Self {
        let analysis = Analysis::get(plan);
        let mut result = Self {
            normalized: analysis.normalized.clone(),
            getters: analysis.getters.clone(),
            leaves: analysis.factories.clone(),
            ..Default::default()
        };
        let mut todo = Vec::new();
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
            if let Some(factory) = result.leaves.get(&i) {
                let mut columns = Vec::new();
                for &n in &factory.output.0 {
                    if let Term::Parameter(slot) = factory.nodes[n] {
                        if columns.len() <= slot {
                            columns.resize_with(slot + 1, Vec::new);
                        }
                        columns[slot] = vec![slot];
                    }
                }
                result.outputs.insert(i, Forward { leaf: i, columns });
                todo.push(i);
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
            if let Step::Invoke(f, args, out, _) = step {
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
                        Step::Invoke(v, args, _, _) if args.iter().any(carries) || carries(v) => {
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

// A snapshot copies only reachable sites. All values referring to the same
// cell share its imported site, so subsequent callee stores remain visible.
struct Snapshot<'a> {
    source: &'a Access,
    graph: &'a Storage,
    point: usize,
    origin: Option<Span>,
    publication_origin: Option<Span>,
    values: HashMap<usize, ExprId>,
    sites: HashMap<usize, ExprId>,
    pending: Vec<usize>,
    seen: HashSet<usize>,
    expanded: HashSet<usize>,
}
impl Snapshot<'_> {
    fn value(&mut self, access: &mut Access, value: usize) -> ExprId {
        let out = *self.values.entry(value).or_insert_with(ExprId::fresh);
        let publication_origin = self.publication_origin.or_else(|| {
            self.source
                .nodes
                .get(value)
                .and_then(|node| node.publication_origin)
        });
        if publication_origin.is_some() {
            let node = access.node(Key::Value(out));
            access.nodes[node].publication_origin = publication_origin;
        }
        if self.graph.incomplete(value) {
            let node = access.node(Key::Value(out));
            access.note_producer(node);
            access.nodes[node].external = true;
            if self.origin.is_some() {
                access.note_producer(node);
                access.nodes[node].origin = self.origin;
            }
        }
        for &site in self.graph.sites(value) {
            let id = *self.sites.entry(site).or_insert_with(ExprId::fresh);
            if self.seen.insert(site) {
                self.pending.push(site);
            }
            access.alias(id, out);
        }
        out
    }
    fn import(&mut self, access: &mut Access, root: usize) -> ExprId {
        self.seen.clear();
        let out = self.value(access, root);
        while let Some(site) = self.pending.pop() {
            #[cfg(test)]
            ENV_SNAPSHOT_VISITS.set(ENV_SNAPSHOT_VISITS.get() + 1);
            let id = self.sites[&site];
            let first = self.expanded.insert(site);
            let target = access.node(Key::Value(id));
            access.nodes[target].site = true;
            access.nodes[target].closed_targets = !self.graph.incomplete(site);
            if let Some(node) = self.source.nodes.get(site) {
                access.nodes[target].publication_origin =
                    self.publication_origin.or(node.publication_origin);
                access.nodes[target].repeated = node.repeated;
                access.note_producer(target);
                access.nodes[target].external = node.external;
                if node.target.is_none() && self.origin.is_some() {
                    access.note_producer(target);
                    access.nodes[target].origin = self.origin;
                }
                match node.target {
                    Some(Callback::Named(span)) => access.target(id, Callback::Named(span)),
                    Some(Callback::Bound(index)) => {
                        let (plan, captures) = &self.source.bound[index];
                        let plan = plan.clone();
                        let captures = captures
                            .iter()
                            .map(|id| self.value(access, self.source.keys[&Key::Value(*id)]))
                            .collect();
                        if first {
                            let index = access.bound.len();
                            access.bound.push((plan, captures));
                            access.target(id, Callback::Bound(index));
                        }
                    }
                    Some(Callback::Lambda(..)) => {
                        // Creator plans publish Bound closures; retain uncertainty
                        // if an unsupported target ever reaches this boundary.
                        access.note_producer(target);
                        access.nodes[target].external = true;
                        access.note_producer(target);
                        access.nodes[target].origin = self.origin;
                    }
                    None => {}
                }
            } else {
                access.note_producer(target);
                access.nodes[target].external = true;
                access.note_producer(target);
                access.nodes[target].origin = self.origin;
            }
            for (role, values) in self.graph.snapshot_contents(site, self.point) {
                for value in values {
                    let value = self.value(access, value);
                    if first {
                        access.store_role(value, id, role.clone());
                    }
                }
            }
        }
        out
    }
}

pub(super) struct Creator {
    // Retain the arena whose address forms the context cache key.
    _plan: Plan,
    access: Access,
    graph: Storage,
}

impl TypeChecker {
    pub(super) fn bind_environment_inputs(
        &mut self,
        inputs: &std::collections::BTreeMap<
            usize,
            Vec<crate::semantic::array_method_effects::CallableInput>,
        >,
        params: &[(Span, bool, bool)],
    ) {
        use crate::semantic::array_method_effects::CallableInput;
        let mut groups = HashMap::<_, (Plan, Vec<(usize, usize, usize)>)>::new();
        for (&slot, targets) in inputs {
            for input in targets {
                if let CallableInput::Environment { plan, value, call } = input {
                    groups
                        .entry((std::sync::Arc::as_ptr(&plan.bodies), plan.root))
                        .or_insert_with(|| (plan.clone(), Vec::new()))
                        .1
                        .push((slot, *value, *call));
                }
            }
        }
        for (_, (plan, observations)) in groups {
            let key = (std::sync::Arc::as_ptr(&plan.bodies) as usize, plan.root);
            let context = if let Some(context) = self.callback_environments.contexts.get(&key) {
                context.clone()
            } else {
                let mut creator = Access {
                    active: true,
                    observed_body: Some(plan.root),
                    ..Default::default()
                };
                creator
                    .observations
                    .resize(plan.bodies[plan.root].nodes.len(), None);
                // Parameters of the abstract creator are unknown actual contexts,
                // never independent empty storage or proven callback targets.
                let arity = plan.bodies[plan.root]
                    .nodes
                    .iter()
                    .filter_map(|node| {
                        if let Term::Parameter(p) = node {
                            Some(p + 1)
                        } else {
                            None
                        }
                    })
                    .max()
                    .unwrap_or(0);
                let args: Vec<_> = (0..arity)
                    .map(|_| {
                        let id = ExprId::fresh();
                        let node = creator.node(Key::Value(id));
                        creator.note_producer(node);
                        creator.nodes[node].external = true;
                        id
                    })
                    .collect();
                #[cfg(test)]
                ENV_CREATOR_REPLAYS.set(ENV_CREATOR_REPLAYS.get() + 1);
                creator.replay(&plan, &args, ExprId::fresh(), Span::dummy());
                self.expand_calls(&mut creator);
                let mut graph = creator.storage(true, &creator.events, &creator.stores);
                graph.index_contents();
                #[cfg(test)]
                ENV_RETAINED.set(
                    ENV_RETAINED.get() + creator.nodes.len() + creator.events.len() + graph.len(),
                );
                let context = std::rc::Rc::new(Creator {
                    _plan: plan.clone(),
                    access: creator,
                    graph,
                });
                self.callback_environments
                    .contexts
                    .insert(key, context.clone());
                context
            };
            let creator = &context.access;
            let graph = &context.graph;
            let mut snapshots = HashMap::new();
            for &(slot, target, call) in &observations {
                let origin = params[slot].0;
                let access = &mut self.local.array_access;
                let value = if let Some((_, point)) = creator.observations[call] {
                    let root = creator.keys[&Key::Value(creator.observed_values[target])];
                    let snapshot = snapshots.entry(point).or_insert_with(|| Snapshot {
                        source: creator,
                        graph,
                        point,
                        origin: None,
                        publication_origin: None,
                        values: HashMap::new(),
                        sites: HashMap::new(),
                        pending: Vec::new(),
                        seen: HashSet::new(),
                        expanded: HashSet::new(),
                    });
                    snapshot.origin = (!params[slot].2).then_some(origin);
                    snapshot.publication_origin =
                        access.shared_parameters.contains(&origin).then_some(origin);
                    snapshot.import(access, root)
                } else {
                    let id = ExprId::fresh();
                    let node = access.node(Key::Value(id));
                    access.note_producer(node);
                    access.nodes[node].external = true;
                    access.note_producer(node);
                    access.nodes[node].origin = (!params[slot].2).then_some(origin);
                    access.nodes[node].publication_origin =
                        access.shared_parameters.contains(&origin).then_some(origin);
                    id
                };
                if params[slot].1 {
                    let target = access.node(Key::Binding(origin));
                    let value = access.node(Key::Value(value));
                    access.slots.push((target, Role::Element, value));
                } else {
                    access.edge(Key::Value(value), Key::Binding(origin));
                }
            }
        }
    }
}

impl Access {
    fn bind_nodes(
        &mut self,
        plan: &Plan,
        body: (usize, &[usize]),
        args: &[ExprId],
        out: ExprId,
        row: Option<usize>,
        observed: bool,
    ) -> Vec<ExprId> {
        let (i, mutable) = body;
        let program = &plan.bodies[i];
        // Bind one view per formal, even when several terms name that formal.
        // Grants apply only to inferred defaults in this invocation; neither
        // the actual producer nor the reusable program acquires permission.
        let mut granted: HashSet<_> = mutable.iter().copied().collect();
        if !granted.is_empty() {
            let inferred: HashSet<_> = program.inferred_parameters.iter().copied().collect();
            granted.retain(|p| inferred.contains(p));
        }
        let mut parameters = std::borrow::Cow::Borrowed(args);
        for (&slot, &origin) in &program.borrowed_parameters {
            if !granted.contains(&slot)
                && let Some(&value) = args.get(slot)
            {
                parameters.to_mut()[slot] = self.borrow_callable_value(value, origin, false);
            }
        }
        let values: Vec<_> = program
            .nodes
            .iter()
            .map(|n| {
                if let Term::Parameter(p) = n
                    && let Some(&id) = parameters.get(*p)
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
                    self.note_producer(v);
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
                    write_labels: plan.write_labels.clone(),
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
        labels: &HashMap<Span, WriteWitness>,
    ) {
        let witness = at.and_then(|at| labels.get(&at));
        if witness.is_some_and(WriteWitness::transfers_payload) {
            self.require_deep_access(value, span, AccessReason::Transfer);
            self.synchronized_stores.insert(self.stores.len());
            if witness == Some(&WriteWitness::Synchronized) {
                self.checked_store(value, base, span, role.clone());
                return;
            }
        }
        if let Some(at) = at
            && let Some(label) = labels.get(at)
        {
            let reason = label
                .as_ref()
                .map_or(AccessReason::AggregateWrite(*at), |label| {
                    AccessReason::MethodWrite(label.clone(), *at)
                });
            self.require_access(base, span, reason);
        } else if let (Role::Field(name), Some(at)) = (role, at) {
            self.require_access(base, span, AccessReason::MethodWrite(name.clone(), *at));
        }
        if let Some(at) = at
            && !labels.contains_key(at)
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
        if at.is_none() && *role == Role::cell() {
            // Extracted closures have no enclosing subscript occurrence, but
            // captured bindings and protected slots still need write permission.
            self.require_access(base, span, AccessReason::CellWrite);
        }
        self.checked_store(value, base, span, role.clone())
    }

    fn observe_step(&mut self, body: usize, step: &Step) {
        if self.observed_body == Some(body)
            && let Step::Eval(id) | Step::CallEdge(id) = step
        {
            self.observations[*id] = Some((0, self.events.len()));
        }
    }

    fn record_return(
        &mut self,
        exits: &[usize],
        values: &[ExprId],
        out: ExprId,
        index: Option<usize>,
    ) {
        if exits.len() > 1
            && let Some(&value) = index.and_then(|index| exits.get(index))
        {
            let source = self.node(Key::Value(values[value]));
            let target = self.node(Key::Value(out));
            self.events.push(Action::Returned(target, source));
        }
        self.boundary(Boundary::Return);
    }

    fn bind_summary_result(
        &mut self,
        factories: &Factories,
        plan: &Plan,
        i: usize,
        args: &[ExprId],
        out: ExprId,
    ) -> bool {
        if let Some((output, panic)) = factories.results.get(&i) {
            let body = &plan.bodies[i];
            output.bind(self, &body.nodes, &body.exits, args, out);
            if *panic {
                self.boundary(Boundary::Panic);
            }
            return true;
        }
        let elision = factories.getters.get(&i).and_then(|g| g.elision);
        #[cfg(test)]
        let elision = elision.filter(|_| !GETTER_ELISION_DISABLED.get());
        if let Some(panic) = elision {
            #[cfg(test)]
            GETTER_ELISIONS.set(GETTER_ELISIONS.get() + 1);
            if let Some(root) = factories.normalized.roots.get(&i) {
                let output = Output::collect(&factories.normalized.nodes, &[*root]);
                #[cfg(test)]
                GETTER_BIND_EDGES.set(GETTER_BIND_EDGES.get() + output.0.len());
                output.bind(self, &factories.normalized.nodes, &[*root], args, out);
            } else {
                bind_getter(&factories.getters, plan, self, i, args, out);
            }
            if panic {
                self.boundary(Boundary::Panic);
            }
            return true;
        }
        false
    }

    pub(super) fn replay(&mut self, plan: &Plan, inputs: &[ExprId], result: ExprId, span: Span) {
        self.replay_with_modes(plan, inputs, result, span, &[]);
    }

    fn replay_with_modes(
        &mut self,
        plan: &Plan,
        inputs: &[ExprId],
        result: ExprId,
        span: Span,
        mutable: &[usize],
    ) {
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
                    if self.bind_summary_result(&factories, plan, i, &args, out) {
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
                        } else if factories.outputs.contains_key(&i) {
                            factories.bind(self, i, &args, out);
                        } else if projected {
                            bind_getter(&factories.getters, plan, self, i, &args, out);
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
                        (i, if site == root { mutable } else { &[] }),
                        &args,
                        out,
                        rows.last().map(|r| r.0),
                        region.is_some() && region == observed,
                    );
                    if self.observed_body == Some(i) {
                        self.observed_values.clone_from(&values);
                    }
                    let region = region.or(Some(out));
                    (site, values, 0, region, out)
                }
                Link::Steps(i, values, start, region, out) => (i, values, start, region, out),
            };
            let i = site.2;
            let program = &plan.bodies[i];
            for (k, step) in program.steps.iter().enumerate().skip(start) {
                self.observe_step(i, step);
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
                        self.replay_write(
                            values[*base],
                            role,
                            values[*v],
                            at,
                            span,
                            &plan.write_labels,
                        )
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
                    Step::Invoke(target, args, id, mutable) => {
                        // Lexical targets are already call edges in the plan.
                        let inputs = args.iter().map(|&i| values[i]);
                        self.schedule(values[*target], inputs, values[*id], span);
                        let call = self.calls.last_mut().expect("lexical invocation");
                        call.site = (i, k);
                        call.mutable_arguments.clone_from(mutable);
                    }
                    Step::Exit(index) => {
                        self.record_return(&program.exits, &values, out, *index);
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
    result_aliases: bool,
    mutable_arguments: Vec<usize>,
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
    pub(super) fn borrow_callable_value(
        &mut self,
        value: ExprId,
        origin: Span,
        captured: bool,
    ) -> ExprId {
        let view = ExprId::fresh();
        self.alias(value, view);
        let node = self.node(Key::Value(view));
        self.nodes[node].callable_loan = Some(origin);
        self.callable_loans_dirty = true;
        if captured {
            self.nodes[node].origin = Some(origin);
            self.non_array_origins.insert(origin);
        }
        view
    }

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
            result_aliases: true,
            mutable_arguments: Vec::new(),
            args,
            result,
            span,
        });
    }
}
impl TypeChecker {
    pub(super) fn dispatch_indirect(
        &self,
        access: &mut Access,
        e: &Expr,
        data: &CallExpr,
        result_aliases: bool,
    ) -> bool {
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
        // Independent values carry no writable storage. Abstract generic inputs
        // defer the same obligation until their concrete instantiation.
        let call = access.calls.last_mut().expect("scheduled indirect call");
        call.result_aliases = result_aliases;
        call.mutable_arguments = data
            .args
            .iter()
            .enumerate()
            .filter_map(|(i, arg)| {
                matches!(
                    arg.mode,
                    CallArgMode::Reference {
                        mut_span: Some(_),
                        ..
                    }
                )
                .then_some(i)
            })
            .collect();
        for (i, arg) in data.args.iter().enumerate() {
            if self.expr_types.get(&arg.expr.id()).is_some_and(|ty| {
                self.storage_independent(ty, &mut access.independent)
                    || matches!(ty, Type::Named(name) if self.local.declared_type_params.contains(name))
            }) {
                call.abstract_args.push(i);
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
        access.producer_changes = Some(HashSet::new());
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
                if access.callable_loans_dirty {
                    targets.pending.insert(i);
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
                access.producer_changes = None;
                tree.finish(access, events, &points);
                return;
            }
            #[cfg(test)]
            TARGET_SOLVES.set(TARGET_SOLVES.get() + 1);
            let mut graph = access.storage(true, &events, &access.stores);
            graph.index_contents();
            access.index_symbolic_invocations(&graph);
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
                access.producer_changes = None;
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
        operands: (&[ExprId], &[usize]),
        result: ExprId,
        span: Span,
    ) {
        let (actuals, mutable) = operands;
        match target {
            Callback::Lambda(id, env) => {
                if self.lambda_non_rebinding(access, id) {
                    access.non_rebinding_calls.insert(result);
                }
                let body = access.forwarded.get(&id).copied().unwrap_or(id);
                access.invoke(body, env, actuals.iter().copied(), result, span);
            }
            Callback::Bound(id) => {
                let (plan, captures) = access.bound[id].clone();
                let captures: Vec<_> = captures
                    .into_iter()
                    .map(|value| {
                        access.active_callable_loan.map_or(value, |origin| {
                            access.borrow_callable_value(value, origin, true)
                        })
                    })
                    .collect();
                let inputs: Vec<_> = actuals.iter().chain(&captures).copied().collect();
                access.replay_with_modes(&plan, &inputs, result, span, mutable);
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
                        access.note_producer(id);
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
    initializers: HashMap<usize, HashSet<Role>>,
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
    fn initializations(&mut self, access: &mut Access, nodes: usize, slots: usize) {
        if let Some(changes) = &mut access.producer_changes {
            for id in changes.drain() {
                if let Some(roles) = self.initializers.remove(&id) {
                    for role in roles {
                        self.change_role(&role);
                    }
                }
                self.change_port(id);
            }
        }
        for (parent, role, _) in &access.slots[slots..] {
            let node = &access.nodes[*parent];
            if *parent >= nodes && !node.produced && !node.external && node.origin.is_none() {
                self.initializers
                    .entry(*parent)
                    .or_default()
                    .insert(role.clone());
            } else {
                self.change_role(role);
            }
        }
    }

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
                        // Retention publications target isolated synthetic
                        // sinks, not existing memory. Escape checks remain in
                        // the event stream; real writes still invalidate reads.
                        if !access.retained.contains(&k) {
                            self.change_role(&access.stores[k].3);
                        }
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
                self.initializations(access, nodes, slots);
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
                        loan: access.callable_loans.get(&call.callee).copied(),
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
    loan: Option<Span>,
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
            loan: access.callable_loans.get(&call.callee).copied(),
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
        let prior_loan = access.active_callable_loan;
        access.active_callable_loan = access.callable_loans.get(&call.callee).copied();
        match resolution {
            Ok(cb) => checker.invoke_target(
                access,
                cb,
                (&args, &call.mutable_arguments),
                result,
                call.span,
            ),
            Err(graph) => access.unknown_call(graph, &call, &args, result),
        }
        access.active_callable_loan = prior_loan;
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
        for observation in &mut access.observations {
            if let Some((_, point)) = observation {
                *point = if *point == self.base {
                    events.len()
                } else {
                    points[*point]
                };
                if *point == usize::MAX {
                    *observation = None;
                }
            }
        }
        access.events = events;
    }
}
impl Access {
    // Two provenance bits distinguish a deferred formal requirement from a
    // genuinely opaque producer. Projection edges retain the formal dependency;
    // the exported execution plan retains the actual role/path for substitution.
    fn index_symbolic_invocations(&mut self, graph: &Storage) {
        #[cfg(test)]
        {
            SYMBOLIC_STATES.set(SYMBOLIC_STATES.get() + graph.len());
            SYMBOLIC_EDGES.set(SYMBOLIC_EDGES.get() + graph.copies.len() + graph.loads.len());
        }
        let mut bits = vec![0u8; graph.len()];
        let mut users = vec![Vec::new(); graph.len()];
        for &(from, to) in graph.copies.iter().chain(&graph.loads) {
            users[from].push(to);
        }
        let mut loans = vec![None; bits.len()];
        let mut pending = Vec::new();
        for (i, node) in self.nodes.iter().take(bits.len()).enumerate() {
            loans[i] = node.callable_loan;
            bits[i] = if node.symbolic {
                1
            } else if node.external || node.origin.is_some() {
                2
            } else {
                0
            };
            if bits[i] != 0 || loans[i].is_some() {
                pending.push(i);
            }
        }
        while let Some(from) = pending.pop() {
            #[cfg(test)]
            SYMBOLIC_VISITS.set(SYMBOLIC_VISITS.get() + users[from].len());
            for &to in &users[from] {
                let next = bits[to] | bits[from];
                let loan_changed = loans[to].is_none() && loans[from].is_some();
                if loan_changed {
                    loans[to] = loans[from];
                }
                if next != bits[to] || loan_changed {
                    bits[to] = next;
                    pending.push(to);
                }
            }
        }
        self.callable_loans_dirty = false;
        self.callable_loans = loans
            .into_iter()
            .enumerate()
            .filter_map(|(i, loan)| loan.map(|loan| (i, loan)))
            .collect();
        self.symbolic_invocations = bits
            .into_iter()
            .enumerate()
            .filter_map(|(i, bits)| (bits == 1).then_some(i))
            .collect();
    }

    fn unknown_call(&mut self, graph: &Storage, call: &Indirect, args: &[ExprId], result: ExprId) {
        let handle = self.handle(call.callee);
        let symbolic = self.symbolic_invocations.contains(&call.callee);
        if !symbolic {
            self.require_deep_access(handle, call.span, AccessReason::UnprovenCall);
        }
        // An open producer can return static storage even with no arguments.
        // Include the callable itself so retained captures participate in
        // the same publication and weak update as explicit arguments.
        self.note_producer(call.result);
        self.nodes[call.result].external = true;
        let common = ExprId::fresh();
        let publication = self.stores.len();
        if !symbolic {
            self.publish(handle, call.span);
        }
        if self.stores.len() > publication {
            self.retained.insert(publication);
        }
        if call.result_aliases {
            self.alias(handle, result);
        }
        let mut sites = Vec::new();
        for (i, (&arg, &id)) in args.iter().zip(&call.args).enumerate() {
            if call.abstract_args.binary_search(&i).is_ok() {
                if call.result_aliases {
                    self.alias(arg, result);
                }
                continue;
            }
            self.require_deep_access(arg, call.span, AccessReason::UnprovenCall);
            self.alias(arg, common);
            sites.extend_from_slice(graph.sites(id));
        }
        // The callee may retain a reference to a currently clean object.
        let publication = self.stores.len();
        self.publish(common, call.span);
        if self.stores.len() > publication {
            self.retained.insert(publication);
        }
        for role in graph.shared_slots(&sites) {
            let contents = ExprId::fresh();
            self.select(common, contents, role.clone());
            self.fork();
            self.checked_store(contents, common, call.span, role);
            self.join();
            if call.result_aliases {
                self.alias(contents, result);
            }
        }
        if call.result_aliases {
            self.alias(common, result);
        }
        self.boundary(Boundary::Panic);
    }
}

#[cfg(test)]
#[test]
fn call_storage_fresh_initialization_invalidates_on_new_producers() {
    for kind in 0..6 {
        let mut access = Access {
            producer_changes: Some(HashSet::new()),
            ..Default::default()
        };
        let mut targets = Targets::default();
        let value = ExprId::fresh();
        let parent = ExprId::fresh();
        access.store_role(value, parent, Role::Any);
        let id = access.keys[&Key::Value(parent)];
        targets.initializations(&mut access, 0, 0);
        assert!(!targets.changed.any);
        assert!(targets.initializers.contains_key(&id));
        // Both ends already exist. A new producer must wake consumers even
        // when no newly allocated node points back to an old port.
        targets.ports.entry(id).or_default().insert(7);
        let nodes = access.nodes.len();
        let slots = access.slots.len();
        match kind {
            0 => access.alias(value, parent),
            1 => access.select(value, parent, Role::Element),
            2 => access.edge(
                Key::BindingContents(Span::new(0, 1, 1, 1)),
                Key::Value(parent),
            ),
            3 => {
                access.note_producer(id);
                access.nodes[id].external = true;
            }
            4 => {
                access.note_producer(id);
                access.nodes[id].origin = Some(Span::new(0, 1, 1, 1));
            }
            5 => access.store_role(value, parent, Role::Any),
            _ => unreachable!(),
        }
        targets.initializations(&mut access, nodes, slots);
        assert!(targets.changed.any, "producer kind {kind}");
        if kind != 5 {
            assert!(!targets.initializers.contains_key(&id));
            assert!(targets.pending.contains(&7));
        }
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

#[cfg(test)]
#[test]
fn allocating_getter_subscriptions_own_distinct_sites() {
    use crate::semantic::array_method_effects::returns::order::Program;
    let body = Program {
        nodes: vec![
            Term::Parameter(0),
            Term::Site(false, vec![(Role::Field("row".into()), 0)]),
            Term::Join(vec![1]),
        ],
        exits: vec![2],
        ..Default::default()
    };
    let plan = Plan {
        root: 0,
        entry_panic: false,
        bodies: Arc::new(vec![body].into()),
        write_labels: Default::default(),
    };
    let analysis = Analysis::get(&plan);
    assert!(analysis.factories.contains_key(&0));
    let mut access = Access::default();
    let input = ExprId::fresh();
    for _ in 0..2 {
        bind_getter(
            &analysis.getters,
            &plan,
            &mut access,
            0,
            &[input],
            ExprId::fresh(),
        );
    }
    assert_eq!(access.nodes.iter().filter(|node| node.site).count(), 2);
    assert!(access.nodes.iter().all(|node| !node.repeated));
}

#[cfg(test)]
#[test]
fn captured_and_protected_cell_replay_requires_definite_write_capability() {
    let mut access = Access {
        active: true,
        ..Default::default()
    };
    let base = ExprId::fresh();
    let value = ExprId::fresh();
    let call = Span::new(4, 5, 1, 5);
    access.replay_write(base, &Role::cell(), value, &None, call, &HashMap::new());
    assert_eq!(access.required.len(), 1);
    assert_eq!(access.required[0].2, AccessReason::CellWrite);
    let origin = Span::new(0, 1, 1, 1);
    let diagnostic = access.required[0].2.diagnostic(call, origin);
    assert_eq!(diagnostic.code, ErrorCode::E0301);
    assert!(diagnostic.labels.iter().any(|label| label.span == origin));
    assert!(diagnostic.helps.iter().any(|help| help.contains("&mut")));
    assert!(!diagnostic.undetermined);
}

#[cfg(test)]
#[test]
fn inferred_callable_modes_are_invocation_local() {
    use crate::semantic::array_method_effects::returns::order::Program;
    let at = Span::new(10, 12, 1, 1);
    for inferred in [false, true] {
        let plan = Plan {
            root: 0,
            entry_panic: false,
            bodies: Arc::new(
                vec![Program {
                    nodes: vec![Term::Parameter(0)],
                    borrowed_parameters: std::collections::BTreeMap::from([(0, at)]),
                    inferred_parameters: if inferred {
                        std::collections::BTreeSet::from([0])
                    } else {
                        Default::default()
                    },
                    ..Default::default()
                }]
                .into(),
            ),
            write_labels: Default::default(),
        };
        for order in [[true, false, true], [false, true, false]] {
            let mut access = Access::default();
            let input = ExprId::fresh();
            let source = access.node(Key::Value(input));
            access.nodes[source].origin = Some(at);
            for mutable in order {
                let values = access.bind_nodes(
                    &plan,
                    (0, if mutable { &[0] } else { &[] }),
                    &[input],
                    ExprId::fresh(),
                    None,
                    false,
                );
                let node = access.node(Key::Value(values[0]));
                assert_eq!(
                    access.nodes[node].callable_loan.is_some(),
                    !inferred || !mutable
                );
                assert_eq!(access.nodes[source].origin, Some(at));
                assert!(access.nodes[source].callable_loan.is_none());
            }
        }
    }
}

#[cfg(test)]
#[test]
fn conditional_storage_mixed_write_preserves_both_obligations() {
    use crate::semantic::array_method_effects::returns::order::WriteWitness;
    let at = Span::new(1, 3, 1, 2);
    for (borrowed_receiver, borrowed_payload) in [(false, false), (false, true), (true, false)] {
        let mut access = Access {
            active: true,
            publication_contract: true,
            ..Default::default()
        };
        let (base, value) = (ExprId::fresh(), ExprId::fresh());
        for (expr, borrowed) in [(base, borrowed_receiver), (value, borrowed_payload)] {
            let id = access.node(Key::Value(expr));
            access.note_producer(id);
            access.nodes[id].origin = borrowed.then_some(at);
        }
        let labels = HashMap::from([(at, WriteWitness::Mixed)]);
        access.replay_write(base, &Role::Element, value, &Some(at), at, &labels);
        let ds = access.solve();
        if borrowed_payload {
            assert!(
                ds.iter().any(|(_, _, r)| *r == AccessReason::Transfer),
                "{ds:?}"
            );
        } else if borrowed_receiver {
            assert!(
                ds.iter()
                    .any(|(_, _, r)| matches!(r, AccessReason::AggregateWrite(_))),
                "{ds:?}"
            );
        } else {
            assert!(ds.is_empty(), "{ds:?}");
        }
    }
}
