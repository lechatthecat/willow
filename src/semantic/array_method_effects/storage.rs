//! Inclusion constraints for allocation identity. A load or store watches
//! its base. Each newly reachable allocation installs an edge to or from
//! its role slot. Late edges replay existing facts, so statement order and
//! loop back-edges cannot hide aliases.
use super::returns::Role;
use std::collections::{HashMap, HashSet};

// One column per formal. The same offset in two columns denotes the
// same incoming edge. Never join independent lists of receivers and RHSs.
#[derive(Default)]
pub(crate) struct Bindings {
    columns: HashMap<usize, (usize, Vec<usize>)>,
    allocations: HashMap<usize, usize>,
    pub observed: HashSet<usize>,
    results: HashMap<usize, Vec<(usize, usize)>>,
}

// A normal return describes an ordered transfer relative to the incoming
// bindings. Read ports name evaluated values, so a later store to the same
// field cannot change an earlier snapshot. Panic edges use the original
// graph at each commit, never the normal return's final definitions.
#[derive(Clone)]
enum Transfer {
    Bind(usize, usize),
    Read(usize, Role, usize),
    Write(usize, Role, usize),
}

#[derive(Default)]
struct Segment {
    first: usize,
    operations: Vec<Transfer>,
    projections: HashMap<(usize, Role), usize>,
    commits: Vec<(usize, usize)>,
    observations: Vec<(usize, Option<(Role, usize)>)>,
    joining: bool,
    branches: usize,
    loops: usize,
    // A return bypasses the rest of its frame. Visible commits in
    // that frame require coverage on every normal predecessor.
    frames: Vec<(bool, bool)>,
    conditional: bool,
    writer: bool,
    snapshots: bool,
    row: usize,
    // Index of the already bound child and its position among local events.
    child: Option<(usize, usize)>,
}

struct LocalWrite {
    slot: usize,
    point: usize,
    next: usize,
    value: usize,
    weak: bool,
}

struct Output {
    start: usize,
    end: usize,
    ops: Vec<Transfer>,
    result: Option<(usize, usize)>,
}

// In reverse order keep the closest reader and the closest one through
// a different operand. A copy into a possible alias cannot change the
// field of the operand it just read, even if both denote the same site.
#[derive(Default)]
struct Readers {
    base: usize,
    latest: usize,
    other: usize,
}

impl Readers {
    fn observe(&mut self, base: usize, at: usize) {
        if self.base != base {
            self.other = self.latest;
            self.base = base;
        }
        self.latest = at;
    }

    fn observed_since(&self, at: usize, unchanged: Option<usize>) -> bool {
        if unchanged == Some(self.base) {
            self.other > at
        } else {
            self.latest > at
        }
    }
}

impl Segment {
    fn visible_write(&mut self) {
        self.projections = HashMap::new();
        self.joining |= self.loops != 0;
        if let Some(frame) = self.frames.last_mut() {
            frame.1 = true;
        }
    }

    // Only reads which can observe an earlier write constrain ordering.
    // Distinct fields commute, even when their receivers alias. Keep the
    // ordered graph when distinct bases can write the same slot.
    fn join_writes(
        &mut self,
        end: usize,
        graph: &mut Storage,
        defs: &mut Definitions,
        upper: &Storage,
    ) -> bool {
        let Some(&(first, _)) = self.commits.first() else {
            return true;
        };
        let flow = &graph.flow;
        let mut groups = HashMap::<(usize, Role), Vec<_>>::new();
        let mut first_field = HashMap::new();
        let mut destinations = HashSet::new();
        let mut first_write = HashMap::new();
        for &(point, k) in &self.commits {
            let Transfer::Write(base, ref role, value) = self.operations[k] else {
                unreachable!()
            };
            let commits = groups.entry((base, role.clone())).or_default();
            let (_, owner) = first_field.entry(role).or_insert((point, base));
            if commits.is_empty() {
                // Only commute distinct receivers with disjoint storage.
                if *owner != base
                    && (upper.incomplete(*owner)
                        || upper.incomplete(base)
                        || upper.sites(*owner).is_empty()
                        || upper.sites(base).is_empty())
                {
                    return false;
                }
                for site in upper.sites(base) {
                    if !destinations.insert((site, role)) {
                        return false;
                    }
                }
            }
            commits.push(Commit {
                point,
                value,
                weak: false,
            });
            for at in flow.points(point) {
                first_write.entry(flow.at[at]).or_insert(point);
            }
        }
        let entry = flow.at[self.first + 1];
        let mut pending = Vec::new();
        let mut seen = HashSet::new();
        // Only evaluated reads feeding a commit need replay. Checks
        // and the return value still use the original control graph.
        let mut live = HashSet::new();
        for op in self.operations.iter().rev() {
            match *op {
                Transfer::Write(base, _, value) => {
                    defs.require(&mut live, base);
                    defs.require(&mut live, value);
                }
                Transfer::Read(base, _, out) if live.contains(&out) => {
                    defs.require(&mut live, base)
                }
                Transfer::Bind(formal, actual) if live.contains(&formal) => {
                    defs.require(&mut live, actual)
                }
                _ => {}
            }
        }
        // Read ports are evaluated at the read, before the final commits.
        // Index the reaching value by receiver and block. A subsequent
        // conditional write must use that value, not the row's input.
        let mut reads = HashMap::new();
        let mut origins = HashMap::new();
        for op in &self.operations {
            if let Transfer::Read(base, role, out) = op {
                let base = origins.get(base).copied().unwrap_or(*base);
                reads.insert(*out, base);
                // A selection from an unchanged local holder with one
                // initializer denotes that exact operand, even when
                // the operand is a different object at each subscription.
                if defs.local(base)
                    && !defs.modified.contains(&base)
                    && let Some(slot) = defs.slots.get(&(base, role.clone()))
                    && let Some([child]) = defs.sources.get(slot).map(Vec::as_slice)
                {
                    origins.insert(*out, origins.get(child).copied().unwrap_or(*child));
                }
            }
        }
        let mut rereads = HashMap::<_, Vec<_>>::new();
        let mut resolved = HashSet::new();
        let mut disjoint = HashMap::new();
        for (point, role) in &self.observations {
            let point = *point;
            if let Some((_, out)) = role
                && !live.contains(out)
            {
                continue;
            }
            if let Some((field, _)) = role
                && !matches!(field, Role::Any | Role::All)
                && first_field
                    .get(field)
                    .is_none_or(|&(first, _)| first >= point)
            {
                continue;
            }
            if point <= first {
                continue;
            }
            if let Some((field, out)) = role
                && let Some(&base) = reads.get(out)
                && !matches!(field, Role::Any | Role::All)
            {
                let key = (base, field.clone());
                if groups.contains_key(&key) && !flow.instances.contains_key(&point) {
                    rereads.entry(key).or_default().push((point, *out));
                    resolved.insert(*out);
                    continue;
                }
                if *disjoint.entry((base, field)).or_insert_with(|| {
                    !upper.incomplete(base)
                        && !upper.sites(base).is_empty()
                        && !upper
                            .sites(base)
                            .iter()
                            .any(|site| destinations.contains(&(site, field)))
                        && first_field.get(field).is_some_and(|(_, dst)| {
                            !upper.incomplete(*dst) && !upper.sites(*dst).is_empty()
                        })
                }) {
                    continue;
                }
            }
            for at in flow.points(point) {
                let block = flow.at[at];
                if first_write.get(&block).is_some_and(|&write| write < point) {
                    return false;
                }
                if block != entry {
                    pending.extend(&flow.prev[block]);
                }
            }
        }
        while let Some(block) = pending.pop() {
            if first_write.contains_key(&block) {
                return false;
            }
            if block != entry && seen.insert(block) {
                pending.extend(&flow.prev[block]);
            }
        }
        self.operations.retain(|op| match *op {
            Transfer::Read(_, _, out) => !resolved.contains(&out),
            Transfer::Write(..) => false,
            Transfer::Bind(..) => true,
        });
        let mut writes = Vec::new();
        let groups: Vec<_> = groups.into_iter().collect();
        let outputs = flow.normal_definitions(entry, flow.at[end], groups.iter().map(|(_, v)| v));
        for (((base, role), commits), (mut values, uncovered)) in groups.into_iter().zip(outputs) {
            if values.is_empty() {
                continue;
            }
            let mut old = None;
            let mut incoming = || {
                *old.get_or_insert_with(|| {
                    let id = graph.entries.len();
                    graph.entries.push(Entry::default());
                    self.operations.push(Transfer::Read(base, role.clone(), id));
                    id
                })
            };
            if uncovered {
                values.push(incoming());
            }
            if let Some(reads) = rereads.remove(&(base, role.clone())) {
                let initial = incoming();
                defs.bind_rereads(graph, entry, &commits, reads, initial);
            }
            let port = graph.len();
            graph.entries.push(Entry::default());
            for value in values {
                graph.copy(value, port);
                defs.add(value, port);
            }
            writes.push(Transfer::Write(base, role, port));
        }
        self.operations.extend(writes);
        true
    }

    // The return is a union of evaluated sources. Collapse private
    // versions (including cycles) to their frontier at the call edge.
    // Equal projections share a port until the next observable write.
    fn import_result(
        &mut self,
        (port, target): (usize, usize),
        ops: &[Transfer],
        graph: &mut Storage,
        defs: &mut Definitions,
    ) {
        let mut slots = HashMap::new();
        for op in ops {
            if let Transfer::Read(base, ref role, out) = *op
                && defs.local(base)
                && !defs.modified.contains(&base)
                && let Some(&slot) = defs.slots.get(&(base, role.clone()))
            {
                slots.insert(out, slot);
            }
        }
        let mut pending = vec![defs.root(port)];
        let mut seen = HashSet::new();
        let mut leaves = Vec::new();
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                continue;
            }
            if let Some(slot) = slots.get(&id) {
                pending.push(*slot);
            } else if let Some(inputs) = defs.sources.get(&id) {
                pending.extend(inputs);
            } else {
                leaves.push(id);
            }
        }
        let mut mapped = HashMap::new();
        let mut live = HashSet::new();
        for &id in &leaves {
            defs.require(&mut live, id);
        }
        for op in ops.iter().rev() {
            if let Transfer::Read(base, _, out) = *op
                && live.contains(&out)
            {
                defs.require(&mut live, base);
            }
        }
        for op in ops {
            match *op {
                Transfer::Bind(formal, actual) => {
                    mapped.insert(formal, actual);
                }
                Transfer::Read(base, ref role, out) if live.contains(&out) => {
                    let receiver = mapped.get(&base).copied().unwrap_or(base);
                    let receiver = defs.receivers.get(&receiver).copied().unwrap_or(receiver);
                    let id = *self
                        .projections
                        .entry((receiver, role.clone()))
                        .or_insert_with(|| {
                            let id = graph.len();
                            graph.entries.push(Entry::default());
                            defs.original.insert(id, defs.lexical(out));
                            self.operations
                                .push(Transfer::Read(receiver, role.clone(), id));
                            id
                        });
                    mapped.insert(out, id);
                }
                _ => {}
            }
        }
        for leaf in leaves {
            defs.add(mapped.get(&leaf).copied().unwrap_or(leaf), target);
        }
        self.snapshots = true;
    }

    // Only compose normal exits. The control graph keeps the original
    // operations for checks, saved results and each exceptional exit.
    // A later commit to the same receiver supersedes an earlier one
    // unless an intervening read can observe that version.
    fn compose(
        self,
        outputs: &[Output],
        definitions: &Definitions,
        upper: &Storage,
    ) -> Vec<Transfer> {
        let Some((edge, at)) = self.child else {
            return self.operations;
        };
        let (before, after) = self.operations.split_at(at);
        let child = &outputs[edge].ops;
        let operations = before.iter().chain(child).chain(after);
        let copies = definitions.copies(operations.clone());
        let mut writes = HashMap::new();
        let mut reads = HashMap::<_, Readers>::new();
        let mut wildcard = 0;
        let mut needed = HashSet::new();
        let mut live = Vec::new();

        for (i, op) in operations.rev().enumerate() {
            #[cfg(test)]
            COMPOSE_VISITS.set(COMPOSE_VISITS.get() + 1);
            match *op {
                Transfer::Write(base, ref role, value) => {
                    if let Some(next) = writes.insert((base, role), i + 1)
                        && wildcard < next
                        && upper.sites(base).iter().all(|site| {
                            reads
                                .get(&(*site, role))
                                .is_none_or(|r| !r.observed_since(next, copies.get(&i).copied()))
                        })
                    {
                        continue;
                    }
                    definitions.require(&mut needed, base);
                    definitions.require(&mut needed, value);
                }
                Transfer::Read(base, ref role, out) => {
                    if !needed.contains(&out) {
                        continue;
                    }
                    definitions.require(&mut needed, base);
                    if matches!(role, Role::Any | Role::All) {
                        wildcard = i + 1;
                    } else if matches!(role, Role::Field(_)) {
                        for &site in upper.sites(definitions.lexical(base)) {
                            reads.entry((site, role)).or_default().observe(base, i + 1);
                        }
                    }
                }
                Transfer::Bind(formal, actual) => {
                    if !needed.contains(&formal) {
                        continue;
                    }
                    definitions.require(&mut needed, actual);
                }
            }
            live.push(op.clone());
        }
        live.reverse();
        live
    }
}

impl Bindings {
    pub fn has_results(&self) -> bool {
        !self.results.is_empty()
    }

    pub fn allocate(&mut self, row: usize, site: usize) {
        self.allocations.insert(site, row);
    }

    fn substitute(
        &self,
        row: usize,
        index: usize,
        ops: &[Transfer],
        columns: &[usize],
        definitions: &Definitions,
    ) -> Option<Vec<Transfer>> {
        let input = |v| match self.columns.get(&v) {
            Some((owner, values)) if *owner == row => {
                values.get(index).copied().map(|id| definitions.root(id))
            }
            _ => Some(v),
        };
        columns
            .iter()
            .filter(|id| definitions.users.contains_key(id))
            .map(|&formal| Some(Transfer::Bind(formal, input(formal)?)))
            .chain(ops.iter().map(|op| {
                Some(match *op {
                    Transfer::Bind(formal, actual) => Transfer::Bind(formal, input(actual)?),
                    Transfer::Read(base, ref role, out) => {
                        Transfer::Read(input(base)?, role.clone(), out)
                    }
                    Transfer::Write(base, ref role, value) => {
                        Transfer::Write(input(base)?, role.clone(), input(value)?)
                    }
                })
            }))
            .collect()
    }

    // Only visible commits need replay. Local branches and cycles
    // are already edges between the evaluated values. Conditional
    // visible effects and multiple changing children retain CFG edges to
    // avoid flattening a DAG of subscriptions into a tree of operations.
    fn outputs(
        &self,
        events: &[Action],
        stores: &[(usize, usize, crate::diagnostics::Span, Role)],
        loads: &[(usize, Role, usize)],
        graph: &mut Storage,
        definitions: &mut Definitions,
        upper: &Storage,
    ) -> Vec<Output> {
        use Boundary::*;

        // Operands inside immutable value definitions (join arms and
        // initializer slots) can refer to any column, including one that
        // isn't itself a load base or a store operand.
        let mut columns = HashMap::<usize, Vec<usize>>::new();
        for (&formal, (row, _)) in &self.columns {
            columns.entry(*row).or_default().push(formal);
        }
        let mut outputs = Vec::new();
        let mut stack = Vec::<Segment>::new();
        let mut summaries = HashMap::new();
        let mut indices = HashMap::<usize, usize>::new();
        for (i, event) in events.iter().enumerate() {
            match *event {
                Action::Control(OpenRow(row)) => stack.push(Segment {
                    row,
                    first: i,
                    ..Default::default()
                }),
                Action::Control(b @ (CloseRow(row) | Subscribe(row))) => {
                    let mut start = i;
                    if matches!(b, CloseRow(_)) {
                        let mut segment = stack.pop().expect("open row");
                        start = segment.first;
                        if !segment.conditional
                            && segment.branches == 0
                            && segment.loops == 0
                            && segment.frames.is_empty()
                            && (!segment.joining
                                || segment.child.is_none()
                                    && segment.join_writes(i, graph, definitions, upper))
                        {
                            let summary = if segment.writer {
                                Some((true, segment.compose(&outputs, definitions, upper)))
                            } else {
                                segment.snapshots.then_some((false, segment.operations))
                            };
                            summaries.insert(row, summary);
                        }
                    }
                    let edge = indices.entry(row).or_default();
                    let index = *edge;
                    *edge += 1;
                    let Some(summary) = summaries.get(&row) else {
                        if let Some(parent) = stack.last_mut() {
                            parent.conditional = true;
                        }
                        continue;
                    };
                    let Some((writer, ops)) = summary else {
                        continue;
                    };
                    let bound = self.substitute(
                        row,
                        index,
                        ops,
                        columns.get(&row).map_or(&[], Vec::as_slice),
                        definitions,
                    );
                    // A getter with private updates has no commit to
                    // replay. Its evaluated reads are inputs of the
                    // enclosing transfer at this exact call site.
                    if !writer {
                        if let Some(ops) = bound {
                            // No visible store crosses this edge. Preserve
                            // the caller's entry state even when the shared
                            // CFG exit has several unrelated predecessors.
                            let result = self.results.get(&row).and_then(|v| v.get(index)).copied();
                            if let (Some(parent), Some(pair)) = (stack.last_mut(), result) {
                                parent.observations.push((i, None));
                                parent.import_result(pair, &ops, graph, definitions);
                            }
                            outputs.push(Output {
                                start,
                                end: i + 1,
                                ops: if result.is_some() { ops } else { Vec::new() },
                                result,
                            });
                        }
                        continue;
                    }
                    if let Some(parent) = stack.last_mut() {
                        parent.visible_write();
                        parent.conditional |=
                            parent.branches != 0 || parent.child.is_some() || bound.is_none();
                        parent.writer = true;
                        if !parent.conditional {
                            parent.child = Some((outputs.len(), parent.operations.len()));
                        }
                    }
                    if let Some(ops) = bound {
                        outputs.push(Output {
                            start,
                            end: i + 1,
                            ops,
                            result: None,
                        });
                    }
                }
                Action::Returned(..) | Action::Control(Panic | Register | Cleanup | Resume) => (),
                _ => {
                    let Some(segment) = stack.last_mut() else {
                        continue;
                    };
                    match *event {
                        Action::Control(Enter) => segment.frames.push((false, false)),
                        Action::Control(Return) => {
                            if let Some(frame) = segment.frames.last_mut() {
                                frame.0 = true;
                            } else {
                                segment.conditional = true;
                            }
                        }
                        Action::Control(Leave) => {
                            if let Some((returns, writes)) = segment.frames.pop()
                                && writes
                            {
                                segment.joining |= returns;
                                segment.visible_write();
                            }
                        }
                        Action::Control(Repeat | While) => segment.loops += 1,
                        Action::Control(Done) if segment.loops > 0 => segment.loops -= 1,
                        Action::Control(Test | Break | Continue) if segment.loops > 0 => (),
                        Action::Control(Fork) => segment.branches += 1,
                        Action::Control(Arm | Guard) if segment.branches > 0 => (),
                        Action::Control(Join | Discard) if segment.branches > 0 => {
                            segment.branches -= 1
                        }
                        Action::Load(k) => {
                            let (base, ref role, out) = loads[k];
                            segment.observations.push((i, Some((role.clone(), out))));
                            // A mixed value keeps its full reaching union.
                            // Only a single defining read can replace it.
                            if definitions.snapshots.contains(&out) {
                                segment.snapshots = true;
                            } else if matches!(definitions.projected.get(&out), Some(Some(_))) {
                                segment.operations.push(Transfer::Read(
                                    definitions.root(base),
                                    role.clone(),
                                    out,
                                ));
                            }
                        }
                        Action::Publish(k)
                            if matches!(stores[k].3, Role::Element | Role::Key | Role::Value) =>
                        {
                            let base = stores[k].1;
                            let site = definitions.root(base);
                            // Only a private allocation starts from its own
                            // initializer on every entry. Escaping or shared
                            // collections retain the guarded weak solution.
                            if self.allocations.get(&site) != Some(&segment.row)
                                || !definitions.local(site)
                            {
                                segment.conditional = true;
                                continue;
                            }
                        }
                        Action::Write(k) if matches!(stores[k].3, Role::Field(_)) => {
                            let (value, base, _, ref role) = stores[k];
                            if definitions.local(definitions.root(base)) {
                                continue;
                            }
                            segment.visible_write();
                            segment.writer = true;
                            segment.joining |= segment.branches != 0;
                            segment.commits.push((i, segment.operations.len()));
                            segment.operations.push(Transfer::Write(
                                definitions.root(base),
                                role.clone(),
                                definitions.root(value),
                            ));
                        }
                        _ => segment.conditional = true,
                    }
                }
            }
        }
        outputs
    }

    pub fn bind(&mut self, row: usize, formal: usize, actual: usize) {
        self.columns
            .entry(formal)
            .or_insert_with(|| (row, vec![]))
            .1
            .push(actual);
    }
    pub fn return_to(&mut self, row: usize, result: usize, target: usize) {
        self.results.entry(row).or_default().push((result, target));
    }
    pub fn remap(&mut self, i: usize, map: &impl Fn(usize) -> usize) {
        if let Some(results) = self.results.get(&i) {
            self.results.insert(
                map(i),
                results.iter().map(|&(a, b)| (map(a), map(b))).collect(),
            );
        }
        if let Some(&row) = self.allocations.get(&i) {
            self.allocate(map(row), map(i));
            if self.observed.contains(&i) {
                self.observed.insert(map(i));
            }
        }
        if let Some((row, inputs)) = self.columns.get(&i) {
            self.columns.insert(
                map(i),
                (map(*row), inputs.iter().copied().map(map).collect()),
            );
        }
    }
}

// A join and a constructor slot both collect references. Keep their
// defining edges symbolic until a subscriber supplies its formals and
// read snapshots. Allocation identities themselves are never substituted
// by the contents of their slots.
#[derive(Default)]
struct Definitions {
    original: HashMap<usize, usize>,
    receivers: HashMap<usize, usize>,
    snapshots: HashSet<usize>,
    projected: HashMap<usize, Option<(usize, Role)>>,
    roots: Vec<usize>,
    passed: HashSet<usize>,
    slots: HashMap<(usize, Role), usize>,
    modified: HashSet<usize>,
    private: HashSet<usize>,
    initializers: HashMap<usize, Vec<usize>>,
    sources: HashMap<usize, Vec<usize>>,
    users: HashMap<usize, Vec<usize>>,
}

impl Definitions {
    // Intern evaluated selector prefixes by their mapping from each
    // possible allocation of the same operand. This preserves argument
    // correlation across shared rows even when two paths end at the
    // same *set* of sites in a different order. A missing, ambiguous or
    // externally supplied slot ends the proof. Never substitute the
    // actual stored value or elide the executable loads.
    fn index_receivers(&mut self, upper: &Storage, repeated: &impl Fn(usize, usize) -> bool) {
        let mut states = HashMap::<usize, (usize, Vec<usize>)>::new();
        let mut canonical = HashMap::new();
        for &actual in &self.passed {
            let mut path = Vec::new();
            let mut current = actual;
            while !states.contains_key(&current)
                && let Some(Some((parent, role))) = self.projected.get(&current)
            {
                path.push((current, role));
                current = self.root(*parent);
                if path.len() > self.projected.len() {
                    path.clear();
                    break;
                }
            }
            if path.is_empty() {
                continue;
            }
            states.entry(current).or_insert_with(|| {
                let key = (current, upper.sites(current).to_vec());
                canonical.insert(key.clone(), current);
                key
            });
            for (id, role) in path.into_iter().rev() {
                let (root, bases) = &states[&current];
                let select = |&site: &usize| {
                    if repeated(current, site) || matches!(role, Role::Any | Role::All) {
                        return None;
                    }
                    let slot = *upper.slots.get(&(site, role.clone()))?;
                    if upper.incomplete(slot)
                        || upper
                            .slots
                            .get(&(site, Role::Any))
                            .is_some_and(|&v| upper.incomplete(v) || !upper.sites(v).is_empty())
                    {
                        return None;
                    }
                    let [target] = upper.sites(slot) else {
                        return None;
                    };
                    (!repeated(id, *target)).then_some(*target)
                };
                let state = if !bases.is_empty()
                    && !upper.incomplete(current)
                    && !upper.incomplete(id)
                    && let Some(targets) = bases.iter().map(select).collect::<Option<Vec<_>>>()
                {
                    (*root, targets)
                } else {
                    (id, upper.sites(id).to_vec())
                };
                let representative = *canonical.entry(state.clone()).or_insert(id);
                states.insert(id, state);
                if representative != id {
                    self.receivers.insert(id, representative);
                }
                current = id;
            }
        }
    }

    fn lexical(&self, id: usize) -> usize {
        self.original.get(&id).copied().unwrap_or(id)
    }

    fn root(&self, id: usize) -> usize {
        let root = self.roots[id];
        if root == usize::MAX { id } else { root }
    }

    fn add(&mut self, source: usize, target: usize) {
        self.sources.entry(target).or_default().push(source);
        self.users.entry(source).or_default().push(target);
    }

    fn bind_rereads(
        &mut self,
        graph: &mut Storage,
        entry: usize,
        commits: &[Commit],
        reads: Vec<(usize, usize)>,
        initial: usize,
    ) {
        let inputs = graph
            .flow
            .read_versions(entry, commits, &reads, initial, || {
                let port = graph.entries.len();
                graph.entries.push(Entry::default());
                port
            });
        for (source, out) in inputs {
            self.add(source, out);
        }
    }

    fn local(&self, base: usize) -> bool {
        self.private.contains(&base) && !self.passed.contains(&base)
    }

    // Mark the inputs of a surviving normal effect. A read is a leaf
    // until its evaluation point is reached in the reverse scan. Keep
    // nested initializer and join edges shared, even in diamonds.
    fn require(&self, needed: &mut HashSet<usize>, value: usize) {
        let mut pending = Vec::<usize>::new();
        let mut next = Some(value);
        while let Some(id) = next {
            #[cfg(test)]
            DEPENDENCY_VISITS.set(DEPENDENCY_VISITS.get() + 1);
            if needed.insert(id) {
                if let Some(inputs) = self.sources.get(&id) {
                    pending.extend(inputs);
                }
                if let Some(children) = self.initializers.get(&id) {
                    pending.extend(children);
                }
            }
            next = pending.pop();
        }
    }

    // Equivalence is a flat lattice. A cycle initially has no evidence.
    // Propagate an origin once, then at most one change to disagreement.
    // Only the subgraph of the values actually stored is inspected.
    fn origins(&self, values: &mut HashMap<usize, usize>, roots: impl Iterator<Item = usize>) {
        let mut pending: Vec<_> = roots.collect();
        let mut seen = HashSet::new();
        let mut users = HashMap::<_, Vec<_>>::new();
        let mut work = Vec::new();
        while let Some(id) = pending.pop() {
            #[cfg(test)]
            DEPENDENCY_VISITS.set(DEPENDENCY_VISITS.get() + 1);
            if !seen.insert(id) {
                continue;
            }
            // A projection may itself name an evaluated join. Follow
            // that edge before assigning the result a canonical origin.
            if let Some(&source) = values.get(&id)
                && source != id
            {
                values.remove(&id);
                users.entry(source).or_default().push(id);
                pending.push(source);
            } else if let Some(inputs) = self.sources.get(&id) {
                for &source in inputs {
                    users.entry(source).or_default().push(id);
                    pending.push(source);
                }
            } else {
                work.push(id);
            }
        }
        while let Some(id) = work.pop() {
            let v = values.get(&id).copied().unwrap_or(id);
            for &target in users.get(&id).into_iter().flatten() {
                #[cfg(test)]
                DEPENDENCY_VISITS.set(DEPENDENCY_VISITS.get() + 1);

                if let Some(old) = values.get_mut(&target) {
                    if *old == v || *old == usize::MAX {
                        continue;
                    }
                    *old = usize::MAX;
                } else {
                    values.insert(target, v);
                }
                work.push(target);
            }
        }
    }

    // Reads of the same field agree only until the next visible commit.
    // The reaching graph also carries saved and returned values through
    // private stores, including loop joins and early returns.
    fn copies<'a>(
        &self,
        operations: impl DoubleEndedIterator<Item = &'a Transfer> + Clone,
    ) -> HashMap<usize, usize> {
        let mut values = HashMap::new();
        let mut reads = HashMap::new();
        let mut canonical = HashMap::new();
        let mut candidates = Vec::new();
        let len = operations.clone().count();
        for (i, op) in operations.enumerate() {
            #[cfg(test)]
            COMPOSE_VISITS.set(COMPOSE_VISITS.get() + 1);
            let get = |v| values.get(&v).copied().unwrap_or(v);
            match *op {
                Transfer::Read(base, ref role, out) => {
                    let origin = self.slots.get(&(get(base), role.clone())).and_then(|slot| {
                        let [v] = self.sources.get(slot)?.as_slice() else {
                            return None;
                        };
                        (!self.modified.contains(&get(base))).then(|| get(*v))
                    });
                    let value = origin.unwrap_or_else(|| {
                        let key = (base, role, candidates.len());
                        let v = *canonical.entry(key).or_insert(out);
                        reads.insert(v, key);
                        v
                    });
                    values.insert(out, value);
                }
                Transfer::Write(_, ref role, value) => candidates.push((len - i - 1, role, value)),
                Transfer::Bind(formal, actual) => {
                    values.insert(formal, get(actual));
                }
            }
        }
        self.origins(&mut values, candidates.iter().map(|w| w.2));
        candidates
            .into_iter()
            .enumerate()
            .filter_map(|(epoch, (i, role, value))| {
                let (base, from, at) = reads.get(values.get(&value)?)?;
                (*from == role && *at == epoch).then_some((i, *base))
            })
            .collect()
    }

    // Allocate a new port only downstream of a changed column or read.
    // In particular, never walk an incoming argument's whole initializer
    // graph once per subscriber. Reserve before linking to close cycles.
    fn instantiate(&self, graph: &mut Storage, ops: &[Transfer]) -> HashMap<usize, usize> {
        let mut values = HashMap::new();
        let mut pending = Vec::new();
        for op in ops {
            let id = match *op {
                Transfer::Read(_, _, out) => {
                    values.insert(out, graph.entries.len());
                    graph.entries.push(Entry::default());
                    out
                }
                Transfer::Bind(formal, _) => formal,
                Transfer::Write(..) => continue,
            };
            if self.users.contains_key(&id) {
                pending.push(id);
            }
        }
        let seeds = pending.len();
        let mut cursor = 0;
        while cursor < pending.len() {
            let id = pending[cursor];
            cursor += 1;
            if let Some(users) = self.users.get(&id) {
                for &target in users {
                    values.entry(target).or_insert_with(|| {
                        pending.push(target);
                        graph.entries.push(Entry::default());
                        graph.entries.len() - 1
                    });
                }
            }
        }
        // The actual can itself be a projection or a join in the
        // enclosing segment. Its port is now available in either case.
        for op in ops {
            if let Transfer::Bind(formal, actual) = *op {
                values.insert(formal, *values.get(&actual).unwrap_or(&actual));
            }
        }
        for &id in &pending[seeds..] {
            for source in &self.sources[&id] {
                #[cfg(test)]
                SUBSCRIBER_EDGES.set(SUBSCRIBER_EDGES.get() + 1);
                graph.copy(*values.get(source).unwrap_or(source), values[&id]);
            }
        }
        values
    }
}

#[derive(Default)]
struct Entry {
    sites: Vec<usize>,
    uses: Vec<usize>,
    watches: Vec<(Role, usize, bool)>,
}

type LiveVersions = std::cell::RefCell<HashMap<(usize, usize), std::rc::Rc<[usize]>>>;

#[derive(Default)]
pub(crate) struct Storage {
    entries: Vec<Entry>,
    wildcard_reads: bool,
    roles: HashMap<usize, Role>,
    slots: HashMap<(usize, Role), usize>,
    guarded: HashMap<(usize, usize), Vec<(usize, usize)>>,
    owners: HashMap<usize, usize>,
    first_write: HashMap<usize, usize>,
    component: Vec<usize>,
    // A conditional receiver has one answer per possible object. Its own
    // exact replacement kills the bypass only on the corresponding tag.
    replacements: HashMap<usize, (usize, usize)>,
    // Normal predecessor -> (joined result tag, value on this edge).
    returned: HashMap<usize, (usize, usize)>,
    // The same choice occurs at a shared entry. Each predecessor
    // supplies its own actual for each formal receiver.
    arguments: HashMap<(usize, usize, usize), usize>,
    // A selected local carries the binding that reached the load.
    // The predecessor of a local join selects both the receiver and
    // the field definition. Keep the evaluated load as its own tag.
    binding_loads: HashMap<usize, (usize, Option<usize>)>,
    // A complete normal transfer changes only its bound destinations.
    // All other slots flow from this subscriber's entry, even when a
    // different caller wrote them in the same lexical row.
    normal_inputs: HashMap<usize, usize>,
    history: HashMap<(usize, usize), Vec<(usize, usize)>>,
    // Versions that reach the entry of a block without a definition of
    // the slot inside it, keyed by (slot, block). Repeated exports and
    // origin queries from the same block share one predecessor walk.
    // Any change to history, flow, normal inputs or ranks clears it.
    live: LiveVersions,
    pub flow: Flow,
    bypass: HashMap<usize, Vec<Bypass>>,
    uncertain: HashSet<usize>,
    // Optional abstract external heap used by capability checking. Reserved
    // producer IDs are distinct from the load values and never mean freshness.
    abstract_sites: HashSet<usize>,
    abstract_loads: HashMap<usize, usize>,
    abstract_initial: HashSet<(usize, Role, usize)>,
    indirect: HashMap<usize, Vec<usize>>,
    by_site: HashMap<usize, Vec<usize>>,
    seen: HashSet<(usize, usize)>,
    pending: Vec<(usize, usize)>,
    pub copies: Vec<(usize, usize)>,
    pub contents: Vec<(usize, usize)>,
    pub loads: Vec<(usize, usize)>,
}

impl Storage {
    pub fn new(n: usize) -> Self {
        let mut s = Self::default();
        s.entries.resize_with(n, Entry::default);
        s
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn fresh(&mut self) -> usize {
        let id = self.entries.len();
        self.entries.push(Entry::default());
        id
    }
    pub fn fresh_site(&mut self) -> usize {
        let id = self.fresh();
        self.site(id);
        id
    }
    pub fn abstract_root(&mut self, root: usize) {
        if self.abstract_sites.insert(root) {
            #[cfg(test)]
            measure(|m| m.abstract_addresses += 1);
        }
        self.site(root);
    }
    pub fn abstract_load(&mut self, value: usize, producer: usize) {
        self.abstract_loads.insert(value, producer);
    }
    pub fn inherit_abstract_initial(&mut self, upper: &Self) {
        for &site in &upper.abstract_sites {
            self.abstract_root(site);
        }
        for (site, role, producer) in &upper.abstract_initial {
            self.store(*site, role.clone(), *producer);
        }
    }
    pub fn sites(&self, id: usize) -> &[usize] {
        &self.entries[id].sites
    }
    pub fn site(&mut self, id: usize) {
        if self.seen.insert((id, id)) {
            self.pending.push((id, id));
        }
    }
    pub fn copy(&mut self, from: usize, to: usize) {
        #[cfg(test)]
        measure(|m| m.links += 1);
        self.copies.push((from, to));
        let src = &mut self.entries[from];
        src.uses.push(to);
        #[cfg(test)]
        measure(|m| m.attempts += src.sites.len());
        self.pending.extend(
            src.sites
                .iter()
                .map(|&site| (to, site))
                .filter(|edge| self.seen.insert(*edge)),
        );
    }
    pub fn load(&mut self, base: usize, role: Role, result: usize) {
        let role = role.storage();
        if role == Role::Any && !std::mem::replace(&mut self.wildcard_reads, true) {
            // A first wildcard subscriber may arrive after concrete slots.
            let slots: Vec<_> = self
                .slots
                .iter()
                .filter_map(|((site, role), slot)| {
                    (!matches!(role, Role::Any | Role::All)).then_some((*site, *slot))
                })
                .collect();
            for (site, slot) in slots {
                let all = self.slot(site, Role::All);
                self.copy(slot, all);
            }
        }
        self.watch(base, role, result, false);
        self.loads.push((base, result));
    }
    pub fn store(&mut self, base: usize, role: Role, value: usize) {
        self.watch(base, role, value, true);
    }
    fn watch(&mut self, base: usize, role: Role, value: usize, store: bool) {
        self.entries[base]
            .watches
            .push((role.clone(), value, store));
        // Result subscriptions can arrive after their receiver facts. Deliver
        // those facts now; future facts are delivered by the delta worklist.
        for i in 0..self.entries[base].sites.len() {
            let site = self.entries[base].sites[i];
            self.apply_watch(site, role.clone(), value, store);
        }
    }
    fn apply_watch(&mut self, site: usize, role: Role, v: usize, store: bool) {
        // Wildcard reads see all writes. Wildcard writes reach
        // every read without merging distinct concrete roles.
        let wildcard = role == Role::Any;
        let slot = self.slot(site, role.clone());
        if !store
            && self.abstract_sites.contains(&site)
            && let Some(&producer) = self.abstract_loads.get(&v)
            && self.abstract_initial.insert((site, role, producer))
        {
            #[cfg(test)]
            measure(|m| m.abstract_transitions += 1);
            self.abstract_root(producer);
            self.copy(producer, slot);
        }
        if store {
            self.copy(v, slot);
            if !wildcard && self.wildcard_reads {
                let all = self.slot(site, Role::All);
                self.copy(v, all);
            }
        } else {
            self.copy(slot, v);
            let other = self.slot(site, if wildcard { Role::All } else { Role::Any });
            self.copy(other, v);
        }
    }
    fn slot(&mut self, site: usize, role: Role) -> usize {
        let role = role.storage();
        *self.slots.entry((site, role.clone())).or_insert_with(|| {
            let slot = self.entries.len();
            self.entries.push(Entry::default());
            self.contents.push((slot, site));
            self.roles.insert(slot, role);
            self.owners.insert(slot, site);
            slot
        })
    }
    // Demand only the receivers of executed operations, including
    // operands that can feed a dynamic slot. Every assignment base is
    // seeded, while constructor slots are attached to their own site.
    pub fn restrict_to_bases(&mut self, bases: impl Iterator<Item = usize>) {
        let mut incoming = vec![Vec::new(); self.entries.len()];
        for &(from, to) in self.copies.iter().chain(&self.loads) {
            incoming[to].push(from);
        }
        let mut needed = vec![false; incoming.len()];
        let mut work: Vec<_> = bases.collect();
        while let Some(id) = work.pop() {
            if !std::mem::replace(&mut needed[id], true) {
                work.append(&mut incoming[id]);
                for (_, value, store) in &self.entries[id].watches {
                    if *store {
                        work.push(*value);
                    }
                }
            }
        }
        self.pending.retain(|edge| {
            if needed[edge.0] {
                true
            } else {
                self.seen.remove(edge);
                false
            }
        });
        for (id, entry) in self.entries.iter_mut().enumerate() {
            if needed[id] {
                entry.watches.retain(|(_, to, _)| needed[*to]);
                entry.uses.retain(|&to| needed[to]);
            }
        }
    }
    pub fn solve(&mut self) {
        self.solve_with(|_, _, _| {});
    }
    // Subscribers receive each new fact once, including facts added by another
    // subscriber. This keeps dependent callable results on the same worklist.
    pub fn solve_with(&mut self, mut reached: impl FnMut(&mut Self, usize, usize)) {
        #[cfg(test)]
        measure(|m| m.queued += self.pending.len());
        while let Some((id, site)) = self.pending.pop() {
            #[cfg(test)]
            SITE_VISITS.set(SITE_VISITS.get() + 1);
            #[cfg(test)]
            let before = self.pending.len();
            let watch_count = self.entries[id].watches.len();
            self.entries[id].sites.push(site);
            reached(self, id, site);
            // A watch installed below receives this fact via copy. Send
            // the delta only to subscribers already present on arrival.
            #[cfg(test)]
            measure(|m| m.attempts += self.entries[id].uses.len());
            self.pending.extend(
                self.entries[id]
                    .uses
                    .iter()
                    .map(|&next| (next, site))
                    .filter(|edge| self.seen.insert(*edge)),
            );
            if !self.bypass.is_empty() {
                self.reached(id, Some(site));
            }
            if !self.guarded.is_empty()
                && let Some(edges) = self.guarded.remove(&(id, site))
            {
                #[cfg(test)]
                measure(|m| m.hits += edges.len());
                for (src, dst) in edges {
                    self.copy(src, dst);
                }
            }
            for i in 0..watch_count {
                let (role, v, store) = self.entries[id].watches[i].clone();
                self.apply_watch(site, role, v, store);
            }
            #[cfg(test)]
            measure(|m| {
                m.queued += self.pending.len() - before;
                m.peak = m.peak.max(
                    self.pending.capacity()
                        + self.entries.capacity()
                        + self.seen.capacity()
                        + self.copies.capacity()
                        + self.abstract_sites.capacity()
                        + self.abstract_loads.capacity()
                        + self.abstract_initial.capacity(),
                );
                m.facts += 1;
            });
        }
    }
}
#[cfg(test)]
#[derive(Debug, Copy, Clone, Default)]
pub(crate) struct Work {
    pub abstract_addresses: usize,
    pub abstract_transitions: usize,
    pub points: usize,
    pub blocks: usize,
    pub edges: usize,
    pub handlers: usize,
    pub versions: usize,
    pub facts: usize,
    pub queued: usize,
    pub attempts: usize,
    pub hits: usize,
    pub links: usize,
    pub peak: usize,
    pub proof_steps: usize,
    pub keys: usize,
    pub operands: usize,
    pub calls: usize,
    pub representatives: usize,
    pub scratch: usize,
}
#[cfg(test)]
pub(super) fn measure(add: impl FnOnce(&mut Work)) {
    let mut work = WORK.get();
    add(&mut work);
    WORK.set(work);
}
#[cfg(test)]
thread_local! {
pub(crate) static WORK:std::cell::Cell<Work>=std::cell::Cell::new(Work::default());
pub(crate) static SITE_VISITS:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
pub(crate) static LIVE_VISITS:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};}

// Control boundaries are shared by resolved call summaries and direct
// checker edges. Each arm starts from the same incoming field versions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) enum Boundary {
    Fork,
    Guard,
    Discard,
    Arm,
    Join,
    Enter,
    Return,
    Leave,
    Register,
    RegisterRecovery,
    Cleanup,
    Resume,
    Panic,
    Break,
    Continue,
    While,
    Test,
    Repeat,
    Done,
    // A protected region can have several registration points and a
    // different stack of handlers on each alternative. Each exceptional
    // entry selects only the suffix registered when execution stopped.
    PathCleanup(usize),
    Landing(usize),
    // One callee graph can serve callers with different continuations.
    // Row ports belong to a single use of a frozen plan. Unlike a local
    // transfer they can have subscribers in different enclosing frames.
    OpenRow(usize),
    CloseRow(usize),
    Subscribe(usize),
    StartTransfer,
    EndTransfer(usize),
    ReuseTransfer(usize),
}

impl Boundary {
    // In a balanced region these boundaries can only pass the incoming
    // storage through, possibly also unwinding. A nonlocal exit or recovery
    // has its own continuation even when no storage has been written.
    pub(super) fn preserves_storage(self) -> bool {
        use Boundary::*;
        matches!(
            self,
            Fork | Arm | Join | While | Repeat | Test | Done | Register | Cleanup | Resume | Panic
        )
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Action {
    Load(usize),
    Write(usize),
    Publish(usize),
    Invoke(usize),
    Returned(usize, usize),
    Control(Boundary),
}

// Evaluation happens after the operands, before committing the result.
// The two front ends supply the same events. Only the typed front end
// can refine a potential ABI failure with a resolved intrinsic.
use crate::parser::ast::{Expr, ExprKind};
pub(crate) trait ControlStream: Sized {
    fn control(b: Boundary) -> Self;

    fn uses_callee_edges(expr: &Expr) -> bool {
        matches!(
            expr.kind,
            ExprKind::Call { .. } | ExprKind::StaticCall { .. } | ExprKind::MethodCall { .. }
        )
    }

    fn evaluate(out: &mut Vec<Self>, expr: &Expr, may_fail: impl FnOnce() -> bool) {
        match expr.kind {
            // The error arm remains open for the implicit conversion.
            ExprKind::TryPropagate { .. } => out.push(Self::control(Boundary::Fork)),
            // Reading a valid field and initializing literal slots have
            // no recoverable failure after evaluation of their operands.
            ExprKind::FieldAccess { .. }
            | ExprKind::ObjectLiteral { .. }
            | ExprKind::ArrayLiteral { .. } => {}
            _ if may_fail() => out.push(Self::control(Boundary::Panic)),
            _ => {}
        }
    }
    fn propagation_exit(out: &mut Vec<Self>) {
        out.extend([Boundary::Return, Boundary::Join].map(Self::control));
    }
    fn register(out: &mut Vec<Self>, start: usize, recovers: bool) -> Vec<Self> {
        let body = out.split_off(start);
        out.push(Self::control(if recovers {
            Boundary::RegisterRecovery
        } else {
            Boundary::Register
        }));
        body
    }
    fn cleanup(out: &mut Vec<Self>, body: Vec<Self>) {
        out.push(Self::control(Boundary::Cleanup));
        out.extend(body);
        out.push(Self::control(Boundary::Resume));
    }
    fn indexed_write(out: &mut Vec<Self>, write: Self) {
        out.push(Self::control(Boundary::Panic));
        out.push(write);
    }
}

impl ControlStream for Action {
    fn control(b: Boundary) -> Self {
        Self::Control(b)
    }
}

// Both direct actions and instantiated programs lower their boundaries
// through this builder. Points between two terminators share one block.
#[derive(Default)]
pub(crate) struct Flow {
    pub at: Vec<usize>,
    pub cyclic: Vec<bool>,
    pub next: Vec<Vec<usize>>,
    pub prev: Vec<Vec<usize>>,
    // Extra control contexts reference the same lexical operations. The
    // point number distinguishes the reaching definitions in each one.
    extra: Vec<usize>,
    // Nonlexical landing blocks are already connected to their own
    // destination. They never form part of an enclosing lexical slice.
    landings: HashSet<usize>,
    handler_depth: HashMap<usize, usize>,
    instances: HashMap<usize, Vec<usize>>,
}
type Handler = std::collections::BTreeMap<(usize, usize), usize>;
#[derive(Default)]
struct CleanupEntries {
    heads: HashMap<(usize, usize), Vec<(usize, usize)>>,
    targets: Vec<Vec<usize>>,
}

// Child regions have independent pending-exit ports. A parent needs
// only the landing and the normal successor of an immediate child.
struct CleanupRegion {
    entry: usize,
    exit: usize,
    resume: usize,
    limit: usize,
    points: std::ops::Range<usize>,
}
struct CleanupFrame {
    exits: Handler,
    first: usize,
    start: usize,
    nested: Vec<CleanupRegion>,
    recovers: bool,
    same_input: bool,
    entries: Option<Box<CleanupEntries>>,
}

impl CleanupFrame {
    fn begin(
        b: Boundary,
        handlers: &mut Vec<Handler>,
        registrations: &mut Vec<(bool, usize)>,
        last_effect: usize,
        first: usize,
        start: usize,
    ) -> Self {
        let mut exits = handlers.pop().expect("registered");
        let (recovers, registration) = registrations.pop().expect("registration");
        // Normal completion and exits after the last
        // registration start at the top of the stack.
        let entries = if let Boundary::PathCleanup(count) = b {
            let mut entries = CleanupEntries::default();
            entries.targets.resize_with(count - 1, Vec::new);
            for stage in (0..count - 1).rev() {
                registrations.pop().expect("registration");
                for (dest, head) in handlers.pop().expect("registered") {
                    exits.entry(dest).or_insert(usize::MAX);
                    entries.heads.entry(dest).or_default().push((stage, head));
                }
            }
            Some(Box::new(entries))
        } else {
            None
        };
        Self {
            exits,
            first,
            start,
            nested: Vec::new(),
            recovers,
            same_input: entries.is_none() && registration >= last_effect,
            entries,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Commit {
    pub point: usize,
    pub value: usize,
    // An optional write contributes a value without killing its input.
    pub weak: bool,
}

#[cfg(test)]
thread_local! {
    pub(crate) static DEFINITION_VISITS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    pub(crate) static DEFINITION_NODES: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
}

// Persistent sets of destinations overwritten on every remaining path.
// An edge shares the root. A store changes only its path through the tree,
// and a join skips identical subtrees. Roots 0 and 1 mean empty and full.
struct Kills(Vec<[usize; 2]>);
impl Kills {
    fn branch(&mut self, children: [usize; 2]) -> usize {
        if children[0] == children[1] && children[0] <= 1 {
            return children[0];
        }
        self.0.push(children);
        self.0.len() - 1
    }

    fn include(&mut self, root: usize, slot: usize, bit: usize) -> usize {
        if root == 1 || bit == 0 {
            return 1;
        }
        let mut children = self.0[root];
        let child = &mut children[usize::from(slot & bit != 0)];
        let next = self.include(*child, slot, bit >> 1);
        if next == *child {
            return root;
        }
        *child = next;
        self.branch(children)
    }

    fn intersect(&mut self, a: usize, b: usize) -> usize {
        if a == b || a == 0 || b == 1 {
            return a;
        }
        if b == 0 || a == 1 {
            return b;
        }
        let l = self.0[a];
        let r = self.0[b];
        let pair = [self.intersect(l[0], r[0]), self.intersect(l[1], r[1])];
        if pair == l {
            a
        } else if pair == r {
            b
        } else {
            self.branch(pair)
        }
    }

    fn contains(&self, mut root: usize, slot: usize, mut bit: usize) -> bool {
        while root > 1 {
            root = self.0[root][usize::from(slot & bit != 0)];
            bit >>= 1;
        }
        root == 1
    }
}

impl Flow {
    fn block(&mut self) -> usize {
        let b = self.next.len();
        self.next.push(vec![]);
        self.prev.push(vec![]);
        b
    }
    fn link(&mut self, a: usize, b: usize) {
        self.next[a].push(b);
        self.prev[b].push(a);
    }
    // Each registration owns a single cleanup block. Exiting edges carry
    // their destination and the depth to which they must unwind. Remaining
    // cleanups are shared tails, even with many returns and panic points.
    fn route(&mut self, from: usize, destination: (usize, usize), stack: &mut [Handler]) {
        let (mark, target) = destination;
        if stack.len() > mark {
            let depth = stack.len();
            let exits = stack.last_mut().expect("active cleanup");
            let head = *exits.entry(destination).or_insert_with(|| {
                let head = self.block();
                self.handler_depth.insert(head, depth);
                head
            });
            self.link(from, head);
        } else {
            self.link(from, target);
        }
    }
    pub fn actions<'a>(
        &'a self,
        events: &'a [Action],
    ) -> impl Iterator<Item = (usize, &'a Action)> {
        events.iter().enumerate().chain(
            self.extra
                .iter()
                .enumerate()
                .map(move |(i, &source)| (events.len() + 1 + i, &events[source])),
        )
    }
    // Bind each evaluated read to the definition at that point, before
    // later replacements. One demanded entry port per block breaks loops
    // and shares joins. Cleanup copies use their own predecessor edges.
    pub fn read_versions(
        &self,
        entry: usize,
        commits: &[Commit],
        reads: &[(usize, usize)],
        initial: usize,
        mut fresh: impl FnMut() -> usize,
    ) -> Vec<(usize, usize)> {
        let mut edges = Vec::new();
        let mut inputs = HashMap::from([(entry, initial)]);
        let mut latest = HashMap::new();
        let mut pending = Vec::new();
        let mut stores = commits.iter().peekable();
        let mut previous =
            |block, latest: &HashMap<usize, usize>, fresh: &mut dyn FnMut() -> usize| {
                latest.get(&block).copied().unwrap_or_else(|| {
                    *inputs.entry(block).or_insert_with(|| {
                        let port = fresh();
                        pending.push((block, port));
                        port
                    })
                })
            };
        // The final sentinel records the back-edge definitions too.
        for &(point, out) in reads.iter().chain([&(usize::MAX, 0)]) {
            while let Some(commit) = stores.next_if(|c| c.point < point) {
                for at in self.points(commit.point) {
                    let block = self.at[at];
                    let mut value = commit.value;
                    if commit.weak {
                        let joined = fresh();
                        edges.push((previous(block, &latest, &mut fresh), joined));
                        edges.push((value, joined));
                        value = joined;
                    }
                    latest.insert(block, value);
                }
            }
            if point != usize::MAX {
                for at in self.points(point) {
                    edges.push((previous(self.at[at], &latest, &mut fresh), out));
                }
            }
        }
        while let Some((block, out)) = pending.pop() {
            for &prev in &self.prev[block] {
                let source = latest.get(&prev).copied().unwrap_or_else(|| {
                    *inputs.entry(prev).or_insert_with(|| {
                        let port = fresh();
                        pending.push((prev, port));
                        port
                    })
                });
                edges.push((source, out));
            }
        }
        edges
    }

    // Compute all normal outputs together. Walk backwards from the normal
    // continuation, so unwinding to a different exit cannot kill an input.
    // A store reaches the continuation iff some suffix still needs its slot.
    // At a fork only the intersection of the suffix kills survives.
    pub fn normal_definitions<'a>(
        &self,
        entry: usize,
        exit: usize,
        groups: impl Iterator<Item = &'a Vec<Commit>>,
    ) -> Vec<(Vec<usize>, bool)> {
        let mut stores = HashMap::<_, Vec<_>>::new();
        let mut outputs = Vec::new();
        for (slot, commits) in groups.enumerate() {
            outputs.push((Vec::new(), false));
            for &commit in commits {
                for point in self.points(commit.point) {
                    stores
                        .entry(self.at[point])
                        .or_default()
                        .push((slot, commit));
                }
            }
        }
        if outputs.is_empty() {
            return outputs;
        }
        let bit = outputs.len().next_power_of_two() >> 1;
        let mut kills = Kills(vec![[0; 2], [1; 2]]);
        // Reverse postorder coalesces all forward alternatives before
        // visiting their common prefix. Only back edges require iteration.
        let mut pending = Vec::new();
        let mut stack = vec![(exit, false)];
        let mut queued = HashSet::new();
        while let Some((block, done)) = stack.pop() {
            if done {
                pending.push(block);
            } else if queued.insert(block) {
                stack.push((block, true));
                if block != entry {
                    stack.extend(self.prev[block].iter().map(|&b| (b, false)));
                }
            }
        }
        let mut states = HashMap::from([(exit, 0)]);
        let mut incoming = 1;
        while let Some(block) = pending.pop() {
            queued.remove(&block);
            #[cfg(test)]
            DEFINITION_VISITS.set(DEFINITION_VISITS.get() + 1);
            let mut root = states[&block];
            if let Some(local) = stores.get_mut(&block) {
                // A suffix can only lose kills. Report each reaching commit
                // once. Keep strong kills for later trips round a loop.
                for (slot, commit) in local.iter_mut().rev() {
                    if commit.value != usize::MAX && !kills.contains(root, *slot, bit) {
                        outputs[*slot].0.push(commit.value);
                        commit.value = usize::MAX;
                    }
                    if !commit.weak {
                        root = kills.include(root, *slot, bit);
                    }
                }
            }
            if block == entry {
                incoming = root;
                continue;
            }
            for &prev in &self.prev[block] {
                let old = states.entry(prev).or_insert(1);
                let merged = kills.intersect(*old, root);
                if merged != *old {
                    *old = merged;
                    if queued.insert(prev) {
                        pending.push(prev);
                    }
                }
            }
        }
        for (slot, (_, pass)) in outputs.iter_mut().enumerate() {
            *pass = !kills.contains(incoming, slot, bit);
        }
        #[cfg(test)]
        DEFINITION_NODES.set(DEFINITION_NODES.get() + kills.0.len() + states.len());
        outputs
    }

    pub fn points(&self, point: usize) -> impl Iterator<Item = usize> + '_ {
        std::iter::once(point).chain(self.instances.get(&point).into_iter().flatten().copied())
    }
    // Normal and exceptional contexts reference the same operations.
    // Preserve the reaching definitions for each distinct destination.
    fn finish_cleanup(
        &mut self,
        frame: CleanupFrame,
        contexts: &mut Vec<(usize, usize)>,
        handlers: &mut [Handler],
        call: (usize, usize),
        (block, to): (usize, usize),
        end: usize,
    ) {
        let CleanupFrame {
            exits,
            first,
            start,
            nested,
            recovers,
            same_input,
            entries,
        } = frame;
        // Index the lexical blocks belonging to this landing once.
        // In particular a nested handler's abrupt instances are never
        // copied into its parent's pending-exit key.
        let mut blocks = Vec::new();
        let mut points = Vec::new();
        let (mut b, mut pos) = (first, start);
        for child in &nested {
            blocks.extend(b..child.entry);
            blocks.push(child.resume);
            b = child.limit;
            points.extend(pos..child.points.start);
            pos = child.points.end;
        }
        blocks.extend(b..to);
        if entries.is_some() {
            blocks.retain(|b| !self.landings.contains(b));
        }
        points.extend(pos..self.at.len());
        let indices: HashMap<_, _> = blocks
            .iter()
            .enumerate()
            .map(|(i, &block)| (block, i))
            .collect();
        for (dest, head) in exits {
            // With unchanged protected storage both entries produce the
            // same definitions. Connect the one body to both continuations
            // instead of recursively copying all nested cleanup graphs.
            if same_input && dest == (0, end) {
                self.link(head, first);
                self.route(block, dest, handlers);
                if recovers && call.1 != end {
                    self.route(block, call, handlers);
                }
                continue;
            }
            let offset = self.next.len();
            let depth = handlers.len();
            let remap = |b| indices.get(&b).map_or(b, |i| offset + i);
            for _ in &blocks {
                let id = self.block();
                self.landings.insert(id);
            }
            for child in &nested {
                self.link(child.exit, remap(child.resume));
            }
            if head != usize::MAX {
                self.link(head, remap(first));
            }
            // Share one copy per destination, with entry
            // edges for each active prefix of registrations.
            if let Some(entries) = &entries
                && let Some(heads) = entries.heads.get(&dest)
            {
                for &(stage, source) in heads {
                    for &target in &entries.targets[stage] {
                        self.link(source, remap(target));
                    }
                }
            }
            for &b in &blocks {
                for j in 0..self.next[b].len() {
                    let next = self.next[b][j];
                    // Failure within a cleanup still unwinds to
                    // the enclosing handler, even if that handler
                    // received its first edge inside this body.
                    let target = if self.handler_depth.get(&next).is_some_and(|d| *d <= depth) {
                        next
                    } else {
                        remap(next)
                    };
                    self.link(remap(b), target);
                }
            }
            contexts.extend(points.iter().map(|&i| (i, remap(self.at[i]))));
            self.route(remap(block), dest, handlers);
            // A handler can consume the panic and return
            // from its own frame after intervening cleanups.
            if recovers && dest == (0, end) && call.1 != end {
                self.route(remap(block), call, handlers);
            }
        }
    }

    pub fn build(steps: impl Iterator<Item = Option<Boundary>>) -> Self {
        use Boundary::*;
        let mut g = Self::default();
        let mut block = g.block();
        g.at.push(block);
        let end = g.block();
        let mut calls = vec![(0, end)];
        let mut handlers = Vec::new();
        let mut registrations = vec![];
        let mut last_effect = 0;
        let mut resume = vec![];
        let mut rows = HashMap::new();
        let mut row_depth = 0usize;
        let mut transfers = vec![];
        let mut shared = HashMap::new();
        let mut contexts: Vec<(usize, usize)> = vec![];
        let mut loops: Vec<(usize, usize, usize)> = vec![];
        let mut branches = vec![];
        for step in steps {
            if !step.is_some_and(Boundary::preserves_storage) {
                last_effect = g.at.len();
            }
            if step == Some(Panic) && handlers.is_empty() {
                // The exceptional successor is the terminal sink. No
                // reaching definition is consumed on that edge.
                g.link(block, end);
            } else if let Some(b) = step {
                let to = g.block();
                match b {
                    Enter => {
                        let exit = g.block();
                        calls.push((handlers.len(), exit));
                        g.link(block, to);
                    }
                    Leave => {
                        let (_, exit) = calls.pop().expect("call");
                        g.link(block, exit);
                        g.link(exit, to);
                    }
                    Register | RegisterRecovery => {
                        registrations.push((b == RegisterRecovery, g.at.len()));
                        handlers.push(Handler::new());
                        g.link(block, to);
                    }
                    Cleanup | PathCleanup(_) => {
                        resume.push(CleanupFrame::begin(
                            b,
                            &mut handlers,
                            &mut registrations,
                            last_effect,
                            to,
                            g.at.len(),
                        ));
                        g.link(block, to);
                    }
                    Landing(stage) => {
                        let entries = resume
                            .last_mut()
                            .expect("cleanup")
                            .entries
                            .as_mut()
                            .expect("staged cleanup");
                        entries.targets[stage].push(to);
                        g.link(block, to);
                    }
                    Resume => {
                        let frame = resume.pop().expect("cleanup end");
                        let entry = frame.first;
                        let points = frame.start..g.at.len();
                        g.finish_cleanup(
                            frame,
                            &mut contexts,
                            &mut handlers,
                            *calls.last().expect("frame"),
                            (block, to),
                            end,
                        );
                        // A leaf without alternate landings belongs directly to its
                        // enclosing lexical slice. Keeping that slice together
                        // prevents a panic entry skipping earlier registrations
                        // from returning to the normal destination.
                        if let Some(parent) = resume.last_mut()
                            && parent.entries.is_none()
                            && g.next.len() != to + 1
                        {
                            parent.nested.push(CleanupRegion {
                                entry,
                                exit: block,
                                resume: to,
                                limit: g.next.len(),
                                points,
                            });
                        }
                        g.link(block, to);
                    }
                    OpenRow(id) => {
                        row_depth += 1;
                        let normal = g.block();
                        let panic = g.block();
                        rows.insert(id, (to, normal, panic));
                        // The two exit ports exist before any recursive edge.
                        handlers.push(Handler::from([((0, end), panic)]));
                        g.link(block, to);
                    }
                    CloseRow(id) | Subscribe(id) => {
                        let (entry, normal, panic) = rows[&id];
                        if b == CloseRow(id) {
                            row_depth -= 1;
                            handlers.pop().expect("row unwind port");
                            g.link(block, normal);
                        } else {
                            g.link(block, entry);
                        }
                        g.link(normal, to);
                        g.route(panic, (0, end), &mut handlers);
                    }
                    StartTransfer => {
                        // Intercept escaping panics after all callee-local
                        // cleanup and recovery. The caller's own unwind
                        // destinations are attached at each use below.
                        transfers.push(to);
                        handlers.push(Handler::new());
                        g.link(block, to);
                    }
                    EndTransfer(id) | ReuseTransfer(id) => {
                        let key = (calls.last().expect("frame").1, id);
                        if matches!(b, EndTransfer(_)) {
                            let entry = transfers.pop().expect("shared call");
                            let mut exits = handlers.pop().expect("shared unwind");
                            let panic = exits.remove(&(0, end));
                            debug_assert!(exits.is_empty());
                            shared.insert(key, (entry, block, panic));
                        }
                        let (entry, normal, panic) = shared[&key];
                        if matches!(b, ReuseTransfer(_)) {
                            g.link(block, entry);
                        }
                        g.link(normal, to);
                        if let Some(source) = panic {
                            g.route(source, (0, end), &mut handlers);
                        }
                    }
                    Panic => {
                        g.route(block, (0, end), &mut handlers);
                        g.link(block, to);
                    }
                    Return => g.route(block, *calls.last().expect("frame"), &mut handlers),
                    Test => {
                        g.link(block, loops.last().expect("while condition").2);
                        g.link(block, to);
                    }
                    While | Repeat => {
                        let exit = g.block();
                        let head = g.block();
                        loops.push((handlers.len(), head, exit));
                        g.link(block, head);
                        g.link(head, to);
                        if b == Repeat {
                            g.link(head, exit);
                        }
                    }
                    Done => {
                        let (_, head, exit) = loops.pop().expect("loop");
                        g.link(block, head);
                        g.link(exit, to);
                    }
                    Break | Continue => {
                        if let Some(&(mark, head, exit)) = loops.last() {
                            g.route(
                                block,
                                (mark, if b == Break { exit } else { head }),
                                &mut handlers,
                            );
                        }
                    }
                    Fork => {
                        let other = g.block();
                        branches.push((other, None));
                        g.link(block, to);
                        g.link(block, other);
                    }
                    Guard => {
                        g.link(block, branches.last().expect("guard").0);
                        g.link(block, to);
                    }
                    Arm => {
                        let (other, left) = branches.last_mut().expect("arm");
                        *left = Some(block);
                        g.link(*other, to);
                    }
                    Join => {
                        let (other, left) = branches.pop().expect("join");
                        g.link(block, to);
                        g.link(left.unwrap_or(other), to);
                    }
                    Discard => {
                        let (other, _) = branches.pop().expect("discard");
                        g.link(other, to);
                    }
                }
                block = to;
            }
            g.cyclic.push(!loops.is_empty() || row_depth > 0);
            g.at.push(block);
        }
        g.finish(contexts)
    }
    fn finish(self, contexts: Vec<(usize, usize)>) -> Self {
        let mut g = self;
        g.cyclic.push(false);
        for (source, b) in contexts {
            g.instances.entry(source).or_default().push(g.at.len());
            g.extra.push(source);
            g.at.push(b);
            g.cyclic.push(g.cyclic[source]);
        }
        #[cfg(test)]
        FLOW_PEAK.set(FLOW_PEAK.get().max(g.next.len() + g.at.len()));
        #[cfg(test)]
        measure(|m| {
            m.points += g.at.len();
            m.blocks += g.next.len();
            m.edges += g.next.iter().map(Vec::len).sum::<usize>();
            m.handlers += g.handler_depth.len();
        });
        // A terminator creates a fresh syntactic successor. Only real
        // incoming edges may contribute to its enclosing join.
        let live = g.reachable();
        for incoming in &mut g.prev {
            incoming.retain(|&b| live[b]);
        }
        g
    }
    pub fn reachable(&self) -> Vec<bool> {
        let mut seen = vec![false; self.next.len()];
        let mut todo = vec![0];
        while let Some(b) = todo.pop() {
            if !std::mem::replace(&mut seen[b], true) {
                todo.extend_from_slice(&self.next[b]);
            }
        }
        seen
    }
}

// The weak solution enumerates potential slots only. The first precise
// receiver bypasses every other slot. A second receiver or an unknown
// alternative also enables the one remaining bypass. No edge is retracted.
#[derive(Default)]
struct Bypass {
    old: Vec<(usize, usize, usize)>,
    held: Option<(usize, usize)>,
}

impl Storage {
    // Build this reverse index only for bodies needing a point-sensitive
    // deep check. All is an auxiliary union for wildcard reads and includes
    // displaced versions, so visit the actual roles instead.
    pub fn index_contents(&mut self) {
        if self.by_site.is_empty() {
            for ((site, role), slot) in &self.slots {
                if *role != Role::All {
                    self.by_site.entry(*site).or_default().push(*slot);
                }
            }
        }
    }
    fn reached(&mut self, base: usize, site: Option<usize>) {
        let Some(mut rules) = self.bypass.remove(&base) else {
            return;
        };
        for rule in &mut rules {
            if let Some((old, new)) = rule.held.take() {
                self.copy(old, new);
            }
            for (id, old, new) in rule.old.drain(..) {
                if Some(id) == site {
                    rule.held = Some((old, new));
                } else {
                    self.copy(old, new);
                }
            }
        }
        if rules.iter().any(|r| r.held.is_some()) {
            self.bypass.insert(base, rules);
        }
    }
    pub fn incomplete(&self, id: usize) -> bool {
        self.uncertain.contains(&id)
    }
    pub fn resolve(&mut self, roots: impl Iterator<Item = usize>) {
        self.solve();

        for &(a, b) in &self.loads {
            self.indirect.entry(a).or_default().push(b);
        }
        let mut pending: Vec<_> = roots.chain(self.abstract_sites.iter().copied()).collect();
        while let Some(i) = pending.pop() {
            if self.uncertain.insert(i) {
                let start = self.copies.len();
                self.reached(i, None);
                self.solve();
                for &(from, to) in &self.copies[start..] {
                    if self.uncertain.contains(&from) {
                        pending.push(to);
                    }
                }
                pending.extend_from_slice(&self.entries[i].uses);
                if let Some(users) = self.indirect.get(&i) {
                    pending.extend_from_slice(users);
                }
            }
        }
    }
    // Lexical order is insufficient inside shared rows and duplicated
    // cleanups. Rank the reverse CFG once: Tarjan pops a predecessor
    // component before its successors. A slot cannot have changed in any
    // component before its earliest definition. Keep the whole component
    // live at equality, including all loop-carried and recursive edges.
    fn index_write_order(&mut self) {
        self.invalidate_live();
        if self.history.is_empty()
            || (self.flow.extra.is_empty()
                && self.normal_inputs.is_empty()
                && !self.flow.cyclic.contains(&true))
        {
            return;
        }
        for (&block, &entry) in &self.normal_inputs {
            self.flow.prev[block].push(entry);
        }
        self.component = crate::semantic::effects::strongly_connected_components(&self.flow.prev);
        for &block in self.normal_inputs.keys() {
            self.flow.prev[block].pop();
        }
        self.first_write.clear();
        for &(slot, block) in self.history.keys() {
            let rank = self.component[block];
            self.first_write
                .entry(slot)
                .and_modify(|r| *r = (*r).min(rank))
                .or_insert(rank);
        }
    }

    fn before_write(&self, slot: usize, point: usize) -> bool {
        self.first_write.get(&slot).is_none_or(|&first| {
            if self.component.is_empty() {
                // Local row snapshots are linked before the normal
                // subscriber shortcuts (and their ranks) are available.
                !self.flow.cyclic[point] && first >= point
            } else {
                self.component[self.flow.at[point]] < first
            }
        })
    }

    fn initial_block(&self, slot: usize, block: usize) -> bool {
        block == 0
            || (!self.component.is_empty() && self.component[block] < self.first_write[&slot])
    }

    // An unguarded edge with one predecessor carries that predecessor's
    // definition verbatim. Compress the chain before allocating a join.
    // Otherwise a fan-out of W edges after a W-way join copies W sets
    // of W sites even when the arms immediately overwrite that field.
    fn incoming_version(
        &mut self,
        slot: usize,
        mut block: usize,
        receiver: Option<usize>,
        inputs: &mut HashMap<(usize, usize, Option<usize>), usize>,
        todo: &mut Vec<(usize, usize, Option<usize>)>,
    ) -> usize {
        let mut path = Vec::new();
        let version = loop {
            let key = (slot, block, receiver);
            if let Some(&v) = inputs.get(&key) {
                // A closed cycle of transparent edges has no seed.
                break if v == usize::MAX {
                    self.version(slot)
                } else {
                    v
                };
            }
            if receiver.is_none()
                && let &[pred] = self.predecessors(block)
            {
                inputs.insert(key, usize::MAX);
                path.push(block);
                if let Some(v) = self.last(slot, pred, usize::MAX) {
                    break v;
                }
                if self.initial_block(slot, pred) {
                    break slot;
                }
                block = pred;
            } else {
                let v = self.version(slot);
                inputs.insert(key, v);
                todo.push((block, v, receiver));
                break v;
            }
        };
        for b in path {
            inputs.insert((slot, b, receiver), version);
        }
        version
    }

    // Sparse reaching definitions. Each (block,slot) join is constructed
    // only on demand. Memoizing before visiting predecessors closes cycles.
    fn reaching(
        &mut self,
        slot: usize,
        point: usize,
        receiver: Option<usize>,
        inputs: &mut HashMap<(usize, usize, Option<usize>), usize>,
    ) -> usize {
        if self.before_write(slot, point) {
            return slot;
        }
        let block = self.flow.at[point];
        if let Some(v) = self.last(slot, block, point) {
            return self.under(v, receiver);
        }
        if block == 0 {
            return slot;
        }
        let mut todo = Vec::new();
        let result = self.incoming_version(slot, block, receiver, inputs, &mut todo);
        while let Some((b, to, tag)) = todo.pop() {
            for i in 0..self.predecessors(b).len() {
                let pred = self.predecessors(b)[i];
                let guard = tag.and_then(|tag| {
                    if let Some(&(target, source)) = self.returned.get(&pred)
                        && target == tag
                    {
                        return Some(source);
                    }
                    self.arguments.get(&(b, pred, tag)).copied()
                });
                let mut receiver = guard.or(tag);
                let mut guard = guard;
                if guard.is_none()
                    && let Some(&(binding, point)) = tag.and_then(|v| self.binding_loads.get(&v))
                    && point.is_none_or(|point| {
                        self.flow.at[point] == b && self.last(binding, b, point).is_none()
                    })
                {
                    let version = if let Some(v) = self.last(binding, pred, usize::MAX) {
                        v
                    } else if self.initial_block(binding, pred) {
                        binding
                    } else {
                        self.incoming_version(binding, pred, None, inputs, &mut todo)
                    };
                    guard = Some(version);
                    receiver =
                        if version == binding || self.last(binding, pred, usize::MAX).is_some() {
                            None
                        } else {
                            Some(usize::MAX - 1 - binding)
                        };
                }
                let from = if let Some(v) = self.last(slot, pred, usize::MAX) {
                    self.under(v, receiver)
                } else if self.initial_block(slot, pred) {
                    slot
                } else {
                    self.incoming_version(slot, pred, receiver, inputs, &mut todo)
                };
                // A returned receiver only sees the field versions on
                // edges where that allocation was actually returned. The
                // ordinary, untagged history remains available to aliases.
                if let Some(source) = guard {
                    self.guarded
                        .entry((source, self.owners[&slot]))
                        .or_default()
                        .push((from, to));
                } else {
                    self.copy(from, to);
                }
            }
        }
        result
    }
    fn under(&self, version: usize, receiver: Option<usize>) -> usize {
        if let Some(tag) = receiver
            && let Some(&(base, rhs)) = self.replacements.get(&version)
            && base == tag
        {
            rhs
        } else {
            version
        }
    }

    // Follow a projection when its entire inclusion graph has just
    // one supplying value. The empty wildcard slot contributes no sites.
    // A second installation or an uncertain input stops the proof.
    fn selection_tags(&self) -> Vec<usize> {
        let mut parent: Vec<_> = (0..self.len()).collect();
        let mut count = vec![0usize; self.len()];
        for &(src, dst) in &self.copies {
            if self.sites(src).is_empty() && !self.incomplete(src) {
                continue;
            }
            count[dst] += 1;
            if count[dst] == 1 && !self.seen.contains(&(dst, dst)) && !self.incomplete(dst) {
                parent[dst] = src;
            } else {
                parent[dst] = dst;
            }
        }
        // An ambiguous slot is not a value identity. Different
        // evaluations may see different versions of the same slot.
        for v in 0..self.len() {
            if self.owners.contains_key(&parent[v]) && count[parent[v]] != 1 {
                parent[v] = v;
            }
        }
        let mut queue: Vec<_> = (0..self.len()).filter(|&i| parent[i] == i).collect();
        let mut roots = vec![usize::MAX; self.len()];
        for &v in &queue {
            roots[v] = v;
        }
        while let Some(i) = queue.pop() {
            for &v in &self.entries[i].uses {
                if parent[v] == i && roots[v] == usize::MAX {
                    roots[v] = roots[i];
                    queue.push(v);
                }
            }
        }
        roots
    }

    // Only copies with a single defining edge preserve the evaluated
    // receiver. A fresh selection, replacement of a binding or a phi
    // starts another tag. Cycles without a ground definition have none.
    fn receiver_tags(&self, fixed: impl Fn(usize) -> bool) -> Vec<usize> {
        let n = self.entries.len();
        let mut incoming = vec![0u32; n];
        for &(_, v) in &self.copies {
            incoming[v] += 1;
        }
        let mut tags = vec![usize::MAX; n];
        let mut queue = Vec::new();
        for (i, &count) in incoming.iter().enumerate() {
            if count != 1 || fixed(i) {
                tags[i] = i;
                queue.push(i);
            }
        }
        while let Some(i) = queue.pop() {
            for &v in &self.entries[i].uses {
                if incoming[v] == 1 && tags[v] == usize::MAX {
                    tags[v] = tags[i];
                    queue.push(v);
                }
            }
        }
        tags
    }

    fn predecessors(&self, block: usize) -> &[usize] {
        if let Some(input) = self.normal_inputs.get(&block) {
            std::slice::from_ref(input)
        } else {
            &self.flow.prev[block]
        }
    }
    fn last(&self, slot: usize, block: usize, point: usize) -> Option<usize> {
        let vs = self.history.get(&(slot, block))?;
        let end = vs.partition_point(|(at, _)| *at <= point);
        vs[..end].last().map(|&(_, v)| v)
    }
    fn live_slots(&self, slot: usize, point: usize, mut visit: impl FnMut(usize)) {
        if self.before_write(slot, point) {
            visit(slot);
            return;
        }
        let b = self.flow.at[point];
        if let Some(v) = self.last(slot, b, point) {
            visit(v);
            return;
        }
        if b == 0 {
            visit(slot);
            return;
        }
        let cached = self.live.borrow().get(&(slot, b)).cloned();
        let versions = cached.unwrap_or_else(|| {
            let mut found = Vec::new();
            let mut todo = self.predecessors(b).to_vec();
            let mut seen = HashSet::new();
            while let Some(pred) = todo.pop() {
                if !seen.insert(pred) {
                    continue;
                }
                #[cfg(test)]
                LIVE_VISITS.set(LIVE_VISITS.get() + 1);
                if let Some(v) = self.last(slot, pred, usize::MAX) {
                    found.push(v);
                } else if self.initial_block(slot, pred) {
                    found.push(slot);
                } else {
                    todo.extend_from_slice(self.predecessors(pred));
                }
            }
            let found: std::rc::Rc<[usize]> = found.into();
            self.live
                .borrow_mut()
                .insert((slot, b), std::rc::Rc::clone(&found));
            found
        });
        for &v in versions.iter() {
            visit(v);
        }
    }
    // Record an ordered definition of `slot` at `point`. Additional
    // contexts can precede an earlier lexical point (e.g. a break or
    // return).
    fn define(&mut self, slot: usize, point: usize, version: usize) {
        self.invalidate_live();
        self.first_write
            .entry(slot)
            .or_insert(if self.flow.extra.is_empty() { point } else { 0 });
        self.history
            .entry((slot, self.flow.at[point]))
            .or_default()
            .push((point + 1, version));
    }
    fn invalidate_live(&mut self) {
        let live = self.live.get_mut();
        if !live.is_empty() {
            live.clear();
        }
    }
    // Use only ordinary, fully grounded definitions to close a private
    // binding. An absent or incomplete predecessor still needs its own
    // ordered query at the use site.
    pub fn cell_sites(&self, cell: usize, point: usize) -> Option<Vec<usize>> {
        let slot = *self.slots.get(&(cell, Role::cell()))?;
        if self.flow.at.get(point).is_none() || self.flow.instances.contains_key(&point) {
            return None;
        }
        let mut sites = Vec::new();
        let mut complete = true;
        self.live_slots(slot, point, |v| {
            complete &= !self.incomplete(v) && !self.sites(v).is_empty();
            sites.extend_from_slice(self.sites(v));
        });
        (complete && !sites.is_empty()).then_some(sites)
    }
    // Group possible peer installations by the selected role. Read
    // from the pre-call version so later stores cannot flow backwards.
    pub fn shared_slots(&self, sites: &[usize]) -> HashSet<Role> {
        let mut roles = HashSet::new();
        for &site in sites {
            for &slot in self.by_site.get(&site).into_iter().flatten() {
                if let Some(r) = self.roles.get(&slot) {
                    roles.insert(r.clone());
                }
            }
        }
        roles
    }
    // Reverse the local containment relation once so overlapping
    // argument and capture graphs can query the same exported sites.
    pub fn containers(&self, mut selected: HashSet<usize>) -> HashSet<usize> {
        let mut parents = HashMap::<_, Vec<_>>::new();
        for (&site, slots) in &self.by_site {
            for &slot in slots {
                for &child in self.sites(slot) {
                    parents.entry(child).or_default().push(site);
                }
            }
        }
        let mut pending: Vec<_> = selected.iter().copied().collect();
        while let Some(site) = pending.pop() {
            for &holder in parents.get(&site).into_iter().flatten() {
                if selected.insert(holder) {
                    pending.push(holder);
                }
            }
        }
        selected
    }

    // Contents at an observation retain canonical site identity. Consumers
    // may import these as initial slots and subsequently replay more writes.
    pub fn snapshot_contents(&self, site: usize, point: usize) -> Vec<(Role, Vec<usize>)> {
        self.by_site
            .get(&site)
            .into_iter()
            .flatten()
            .map(|slot| {
                let mut values = Vec::new();
                self.live_slots(*slot, point, |id| values.push(id));
                (self.roles[slot].clone(), values)
            })
            .collect()
    }

    pub fn export(
        &self,
        id: usize,
        point: usize,
        exported: &mut HashSet<usize>,
        trail: &mut Vec<usize>,
    ) {
        if self.sites(id).is_empty() {
            return;
        }
        let mut work = self.sites(id).to_vec();
        while let Some(site) = work.pop() {
            if exported.insert(site) {
                trail.push(site);
                for &slot in self.by_site.get(&site).into_iter().flatten() {
                    self.live_slots(slot, point, |id| work.extend_from_slice(self.sites(id)));
                }
            }
        }
    }
    pub fn current_origin<T>(
        &self,
        root: usize,
        point: usize,
        origin: impl Fn(usize) -> Option<T>,
        deep: impl Fn(usize) -> Option<T>,
    ) -> Option<T> {
        let fallback = deep(root)?;
        if self.history.is_empty() {
            return Some(fallback);
        }
        let mut pending = self.sites(root).to_vec();
        let mut seen = HashSet::new();
        while let Some(site) = pending.pop() {
            if !seen.insert(site) {
                continue;
            }
            for &slot in self.by_site.get(&site).into_iter().flatten() {
                let mut found = None;
                self.live_slots(slot, point, |current| {
                    if found.is_none() {
                        found = origin(current);
                    }
                    if deep(current).is_some() {
                        pending.extend_from_slice(self.sites(current));
                    }
                });
                if found.is_some() {
                    return found;
                }
            }
        }
        None
    }
    fn version(&mut self, slot: usize) -> usize {
        #[cfg(test)]
        measure(|m| m.versions += 1);
        let next = self.entries.len();
        self.entries.push(Entry::default());
        self.contents.push((next, self.owners[&slot]));
        next
    }

    // The first inclusion solution supplies an upper bound on receivers.
    // Split only certain singleton writes. A read is guarded by the site's
    // actual reachability in the refined solution, including late copies.
    pub fn control(&mut self, events: &[Action]) {
        if self.flow.at.is_empty() {
            self.invalidate_live();
            self.flow = Flow::build(events.iter().map(|a| match a {
                Action::Control(b) => Some(*b),
                _ => None,
            }));
        }
    }
    // Demand the RHS relative to a particular reaching destination. A
    // temporary node is a phi over compatible incoming edges. Publish it
    // before following predecessors so cycles close on their own port.
    fn source(
        &mut self,
        bindings: &Bindings,
        cache: &mut HashMap<(usize, usize, usize), usize>,
        base: usize,
        value: usize,
        site: usize,
    ) -> usize {
        let paired = |a, b| {
            let (x, left) = bindings.columns.get(&a)?;
            let (y, right) = bindings.columns.get(&b)?;
            (x == y).then(|| left.iter().copied().zip(right.iter().copied()))
        };
        if paired(base, value).is_none() {
            return value;
        }
        let key = (base, value, site);
        if let Some(&v) = cache.get(&key) {
            return v;
        }
        let mut todo = vec![(base, value)];
        let port = self.entries.len();
        self.entries.push(Entry::default());
        cache.insert(key, port);
        while let Some((base, value)) = todo.pop() {
            let out = cache[&(base, value, site)];
            for (a, b) in paired(base, value).expect("paired ports") {
                #[cfg(test)]
                PAIR_PROBES.set(PAIR_PROBES.get() + 1);
                if paired(a, b).is_some() {
                    let input = *cache.entry((a, b, site)).or_insert_with(|| {
                        let input = self.entries.len();
                        self.entries.push(Entry::default());
                        todo.push((a, b));
                        input
                    });
                    self.copy(input, out);
                } else {
                    self.guarded.entry((a, site)).or_default().push((b, out));
                }
            }
        }
        port
    }

    fn bind_outputs(
        &mut self,
        upper: &Storage,
        outputs: Vec<Output>,
        definitions: &Definitions,
        inputs: &mut HashMap<(usize, usize, Option<usize>), usize>,
        repeated: &impl Fn(usize, usize) -> bool,
    ) {
        // Reserve every post-state first so a back edge can refer to it.
        let mut pending = Vec::new();
        for Output {
            start,
            end,
            ops,
            result,
        } in outputs
        {
            if self.flow.instances.contains_key(&start)
                || self.flow.instances.contains_key(&(end - 1))
                || ops.iter().any(|op| match *op {
                    Transfer::Write(base, ..) => {
                        !matches!(upper.sites(base),[site] if !repeated(base,*site))
                    }
                    Transfer::Read(..) | Transfer::Bind(..) => false,
                })
            {
                continue;
            }
            self.invalidate_live();
            self.normal_inputs
                .insert(self.flow.at[end], self.flow.at[start]);
            let mut last = HashMap::new();
            let mut writes = Vec::new();
            for op in &ops {
                if let Transfer::Write(base, role, _) = op {
                    let site = upper.sites(*base)[0];
                    let slot = self.slot(site, role.clone());
                    let version = self.version(slot);
                    last.insert(slot, version);
                    writes.push((site, slot, version));
                }
            }
            for (slot, version) in last {
                self.history
                    .entry((slot, self.flow.at[end]))
                    .or_default()
                    .insert(0, (end, version));
            }
            pending.push((start, ops, writes, result));
        }
        self.index_write_order();
        let mut returns = HashMap::<usize, HashSet<usize>>::new();
        for (start, ops, writes, result) in pending {
            let mut writes = writes.into_iter();
            let values = definitions.instantiate(self, &ops);
            let bound = |id| *values.get(&id).unwrap_or(&id);
            if let Some((port, target)) = result
                && let Some(&source) = values.get(&definitions.root(port))
                && source != port
            {
                returns.entry(port).or_default().insert(target);
                self.copy(source, target);
            }
            let mut current = HashMap::new();
            for op in ops {
                #[cfg(test)]
                TRANSFER_VISITS.set(TRANSFER_VISITS.get() + 1);
                let mut reaching = |graph: &mut Self, slot, local: bool| {
                    *current.entry(slot).or_insert_with(|| {
                        if local {
                            slot
                        } else {
                            graph.reaching(slot, start, None, inputs)
                        }
                    })
                };
                match op {
                    Transfer::Bind(..) => (),
                    Transfer::Read(base, role, result) => {
                        let source = bound(base);
                        let out = values[&result];
                        self.loads.push((source, out));
                        for &site in upper.sites(definitions.lexical(base)) {
                            for r in [
                                role.clone(),
                                if role == Role::Any {
                                    Role::All
                                } else {
                                    Role::Any
                                },
                            ] {
                                let slot = self.slot(site, r);
                                // Only the initial version refers to the
                                // constructor. A later definition already
                                // carries its own evaluated RHS.
                                let local = definitions.private.contains(&site)
                                    && matches!(role, Role::Key | Role::Value | Role::Element);
                                let input = reaching(self, slot, local);
                                let input = bound(input);
                                self.guarded
                                    .entry((source, site))
                                    .or_default()
                                    .push((input, out));
                            }
                        }
                    }
                    Transfer::Write(base, _, value) => {
                        #[cfg(test)]
                        OUTPUT_WRITES.set(OUTPUT_WRITES.get() + 1);
                        let (site, slot, version) = writes.next().expect("reserved write");
                        let receiver = bound(base);
                        let source = bound(value);
                        self.guarded
                            .entry((receiver, site))
                            .or_default()
                            .push((source, version));
                        let old = bound(reaching(self, slot, false));
                        self.bypass.entry(receiver).or_default().push(Bypass {
                            old: vec![(site, old, version)],
                            held: None,
                        });
                        current.insert(slot, version);
                    }
                }
            }
        }
        // The upper bound needs the unspecialized return edges. In
        // the ordered graph replace only edges with a complete binding,
        // before any inclusion facts have propagated from the ports.
        if !returns.is_empty() {
            self.copies
                .retain(|&(from, to)| !returns.get(&from).is_some_and(|edges| edges.contains(&to)));
            for (port, edges) in returns {
                self.entries[port].uses.retain(|to| !edges.contains(to));
            }
        }
    }

    fn index_definitions(
        &mut self,
        upper: &Storage,
        loads: &[(usize, Role, usize)],
        stores: &[(usize, usize, crate::diagnostics::Span, Role)],
        bindings: &Bindings,
        repeated: &impl Fn(usize, usize) -> bool,
    ) -> Definitions {
        // Push a receiver demand backwards through selectors. The
        // selected value and its base are read at the original load, so
        // later writes never change an already saved argument.
        let mut definitions = Definitions::default();
        if !bindings.columns.is_empty() {
            for (base, role, out) in loads {
                definitions
                    .projected
                    .entry(*out)
                    .and_modify(|v| *v = None)
                    .or_insert_with(|| Some((*base, role.clone())));
            }
            // A unique copy of a result carries the same evaluated
            // projection. Stop at formal columns, sites and load ports.
            let returns: HashSet<_> = bindings
                .results
                .values()
                .flatten()
                .map(|&(_, out)| out)
                .collect();
            definitions.roots = self.receiver_tags(|i| {
                returns.contains(&i)
                    || bindings.columns.contains_key(&i)
                    || definitions.projected.contains_key(&i)
                    || self.seen.contains(&(i, i))
            });
            // Index only lexical edges, before ordered versions or
            // subscription ports can introduce additional predecessors.

            for &(from, out) in &self.copies {
                if definitions.roots[out] == out
                    && !returns.contains(&out)
                    && !bindings.columns.contains_key(&out)
                    && !definitions.projected.contains_key(&out)
                    && !self.seen.contains(&(out, out))
                {
                    definitions.add(definitions.root(from), out);
                }
            }
            for &(_, out) in &self.copies {
                definitions.projected.remove(&out);
            }
            // Only nonescaping sites can use local collection versions.
            // A transfer through a formal can have many consumers, so a
            // read supplied to another row must keep its evaluated port.
            for &site in bindings.allocations.keys() {
                if upper.sites(site) == [site] && self.entries[site].uses.is_empty() {
                    definitions.private.insert(site);
                }
            }
            for &(value, base, _, ref role) in stores {
                definitions.private.remove(&definitions.root(value));
                let base = definitions.root(base);
                if bindings.allocations.contains_key(&base) {
                    definitions
                        .slots
                        .entry((base, role.clone()))
                        .or_insert_with(|| self.slot(base, role.clone()));
                }
                for &site in upper.sites(base) {
                    definitions.modified.insert(site);
                    if base != site || matches!(role, Role::Any | Role::All) {
                        definitions.private.remove(&site);
                    }
                }
            }
            for (_, args) in bindings.columns.values() {
                for &id in args {
                    let id = definitions.root(id);
                    definitions.passed.insert(id);
                }
            }
            if bindings.has_results() {
                definitions.index_receivers(upper, repeated);
            }
            for site in 0..definitions.roots.len() {
                for i in 0..self.entries[site].watches.len() {
                    let (role, child, store) = &self.entries[site].watches[i];
                    if *store {
                        let child = definitions.root(*child);
                        definitions.private.remove(&child);
                        if upper.sites(site) == [site]
                            && (!repeated(site, site) || bindings.allocations.contains_key(&site))
                        {
                            let role = role.clone();
                            let slot = self.slot(site, role.clone());
                            definitions.add(child, slot);
                            if bindings.allocations.contains_key(&site) {
                                definitions.slots.insert((site, role), slot);
                                definitions
                                    .initializers
                                    .entry(site)
                                    .or_default()
                                    .push(child);
                            }
                        }
                    }
                }
            }
        }
        definitions
    }

    fn link_local_definitions(
        &mut self,
        events: &[Action],
        bindings: &Bindings,
        definitions: &mut Definitions,
        local_writes: Vec<LocalWrite>,
        loads: &[(usize, Role, usize)],
        reads: impl Iterator<Item = (usize, usize)>,
    ) {
        // Reuse the lexical CFG and its sparse reaching definitions.
        // A fresh allocation starts at its initializer on entry to
        // this row. Only collection and possibly repeated writes
        // also have a dependency on the previous definition.
        let mut entries = HashMap::new();
        for (i, event) in events.iter().enumerate() {
            if let Action::Control(Boundary::OpenRow(row)) = *event {
                entries.insert(row, self.flow.at[i + 1]);
            }
        }
        let mut local_inputs = HashMap::new();
        for &LocalWrite { slot, .. } in &local_writes {
            let row = bindings.allocations[&self.owners[&slot]];
            if let Some(&entry) = entries.get(&row) {
                local_inputs.insert((slot, entry, None), slot);
            }
        }
        let first = self.copies.len();
        for LocalWrite {
            slot,
            point: i,
            next,
            value,
            weak,
        } in local_writes
        {
            definitions.add(value, next);
            if weak {
                // An empty private collection contributes no operand
                // to a union. Its slot still participates in cycles.
                if matches!(self.roles[&slot], Role::Element | Role::Key | Role::Value) {
                    definitions.sources.entry(slot).or_default();
                }
                let previous = self.reaching(slot, i, None, &mut local_inputs);
                definitions.add(previous, next);
            }
        }
        for (i, k) in reads {
            let (base, ref role, out) = loads[k];
            let site = definitions.root(base);
            if definitions.local(site)
                && definitions.modified.contains(&site)
                && matches!(definitions.projected.get(&out), Some(Some(_)))
                && let Some(&slot) = definitions.slots.get(&(site, role.clone()))
            {
                let version = self.reaching(slot, i, None, &mut local_inputs);
                definitions.add(version, out);
                definitions.snapshots.insert(out);
            }
        }
        for &(src, dst) in &self.copies[first..] {
            definitions.add(src, dst);
        }
    }

    fn index_arguments(&mut self, events: &[Action], bindings: &Bindings, upper: &Storage) {
        let mut calls = HashMap::<usize, Vec<usize>>::new();
        for (i, event) in events.iter().enumerate() {
            if let Action::Control(Boundary::OpenRow(row) | Boundary::Subscribe(row)) = *event {
                calls.entry(row).or_default().push(i);
            }
        }
        for (&formal, (row, actuals)) in &bindings.columns {
            if actuals.len() < 2 || upper.sites(formal).len() < 2 {
                continue;
            }
            let Some(points) = calls.get(row) else {
                continue;
            };
            if points.len() != actuals.len()
                || !matches!(events[points[0]], Action::Control(Boundary::OpenRow(_)))
            {
                continue;
            }
            let entry = self.flow.at[points[0] + 1];
            for (&point, &actual) in points.iter().zip(actuals) {
                let pred = self.flow.at[point];
                self.arguments.insert((entry, pred, formal), actual);
            }
        }
    }

    fn link_bypass(
        &mut self,
        (i, base, mut rule, weak): (usize, usize, Bypass, bool),
        multiple: Option<&HashSet<usize>>,
        repeated: &impl Fn(usize, usize) -> bool,
        inputs: &mut HashMap<(usize, usize, Option<usize>), usize>,
    ) {
        let many = weak && rule.old.len() > 1;
        for (site, old, next) in &mut rule.old {
            if !many || multiple.is_some_and(|m| m.contains(old)) {
                *old = self.reaching(*old, i, None, inputs);
            }
            if weak || repeated(base, *site) {
                self.copy(*old, *next);
            }
        }
        rule.old
            .retain(|&(site, _, _)| !weak && !repeated(base, site));
        if !rule.old.is_empty() {
            self.bypass.entry(base).or_default().push(rule);
        }
    }

    fn multiple_writes(&self) -> HashSet<usize> {
        // A weak write is an inclusion. If this is the only definition
        // of its slot, a back edge can add only the definition itself.
        // Bypass that redundant cycle directly to the initializer. This
        // matters for a shared write with many possible receiver sites.
        let mut multiple = HashSet::new();
        let mut seen = HashSet::new();
        for (&(slot, _), history) in &self.history {
            if !seen.insert(slot) || history.len() > 1 {
                multiple.insert(slot);
            }
        }
        multiple
    }
    fn seed_observations(
        &self,
        events: &[Action],
        bindings: &Bindings,
        upper: &Storage,
        stores: &[(usize, usize, crate::diagnostics::Span, Role)],
        repeated: &impl Fn(usize, usize) -> bool,
        inputs: &mut HashMap<(usize, usize, Option<usize>), usize>,
    ) {
        // A new observation invokes the producer again. Its private
        // allocations start at their constructors, even if a previous
        // subscriber subsequently replaced one of their fields. Keep
        // repeated sites and installations into other storage weak.
        if !bindings.observed.is_empty() {
            let mut fresh = bindings.observed.clone();
            for (value, _, _, _) in stores {
                for site in upper.sites(*value) {
                    fresh.remove(site);
                }
            }
            let entries: HashMap<_, _> = events
                .iter()
                .enumerate()
                .filter_map(|(i, e)| match e {
                    Action::Control(Boundary::OpenRow(row)) => Some((*row, self.flow.at[i + 1])),
                    _ => None,
                })
                .collect();
            for (&slot, &site) in &self.owners {
                if fresh.contains(&site)
                    && !repeated(site, site)
                    && let Some(&entry) = entries.get(&bindings.allocations[&site])
                {
                    inputs.insert((slot, entry, None), slot);
                }
            }
        }
    }
    fn index_binding(
        &mut self,
        upper: &Storage,
        load: &(usize, Role, usize),
        i: usize,
        repeated: &impl Fn(usize, usize) -> bool,
        tags: &mut Option<Vec<usize>>,
    ) {
        let (base, ref role, to) = *load;
        if *role == Role::cell()
            && upper.sites(to).len() > 1
            && let &[site] = upper.sites(base)
            && !repeated(base, site)
            && !self.flow.cyclic[i]
            && self.flow.extra.is_empty()
        {
            let slot = self.slot(site, role.clone());
            let tags = tags.get_or_insert_with(|| upper.selection_tags());
            if tags[to] != usize::MAX {
                self.binding_loads.insert(tags[to], (slot, Some(i)));
                // Virtual tags beyond the value graph are
                // active only upstream of the evaluated load.
                self.binding_loads
                    .insert(usize::MAX - 1 - slot, (slot, None));
            }
        }
    }
    // Capability-qualified projections share physical slots. Canonicalize only
    // the memory solver's view; summary paths retain the access qualifier.
    fn canonical_loads(
        loads: &[(usize, Role, usize)],
    ) -> std::borrow::Cow<'_, [(usize, Role, usize)]> {
        if loads.iter().any(|(_, role, _)| *role == Role::GuardedCell) {
            std::borrow::Cow::Owned(
                loads
                    .iter()
                    .map(|(from, role, to)| (*from, role.clone().storage(), *to))
                    .collect(),
            )
        } else {
            std::borrow::Cow::Borrowed(loads)
        }
    }
    pub fn ordered(
        &mut self,
        upper: &Storage,
        events: &[Action],
        loads: &[(usize, Role, usize)],
        stores: &[(usize, usize, crate::diagnostics::Span, Role)],
        bindings: &Bindings,
        repeated: impl Fn(usize, usize) -> bool,
    ) {
        let canonical = Self::canonical_loads(loads);
        let loads = canonical.as_ref();
        self.wildcard_reads |= loads.iter().any(|(_, r, _)| *r == Role::Any);
        self.control(events);
        let live = self.flow.reachable();
        let mut inputs = HashMap::new();
        let mut actions = Vec::new();
        let mut tags = None;
        let mut tagged = HashMap::new();
        let mut definitions = self.index_definitions(upper, loads, stores, bindings, &repeated);
        let projected = &definitions.projected;
        let mut local_writes = Vec::new();
        let mut filtered = HashMap::<usize, Vec<(usize, usize)>>::new();
        // Allocate all definitions before linking back-edges.
        for i in (0..events.len()).chain(events.len() + 1..self.flow.at.len()) {
            let a = &events[if i < events.len() {
                i
            } else {
                self.flow.extra[i - events.len() - 1]
            }];
            if !live[self.flow.at[i]] {
                continue;
            }
            match *a {
                Action::Write(k) | Action::Publish(k) => {
                    let (value, base, _, role) = &stores[k];
                    let mut rule = Bypass::default();
                    for &site in upper.sites(*base) {
                        let slot = self.slot(site, role.clone());
                        if tags.is_none()
                            && upper.sites(*base).len() > 1
                            && matches!(role, Role::Field(_))
                        {
                            tags = Some(upper.selection_tags());
                        }
                        let origin = |v: usize| {
                            definitions
                                .roots
                                .get(v)
                                .copied()
                                .filter(|&id| id != usize::MAX)
                                .unwrap_or(v)
                        };
                        let mut root = origin(*value);
                        let mut path = Vec::new();
                        // Cache successful and unpaired prefixes. A saved
                        // selection keeps its original load point at every use.
                        while !tagged.contains_key(&(*base, root, site))
                            && let Some(&Some((parent, _))) = projected.get(&root)
                        {
                            #[cfg(test)]
                            PROJECTION_VISITS.set(PROJECTION_VISITS.get() + 1);
                            path.push(root);
                            root = origin(parent);
                            if path.len() > projected.len() {
                                root = *value;
                                path.clear();
                                break;
                            }
                        }
                        let mut source =
                            tagged
                                .get(&(*base, root, site))
                                .copied()
                                .unwrap_or_else(|| {
                                    self.source(bindings, &mut tagged, *base, root, site)
                                });
                        if source == root {
                            for selected in path {
                                tagged.insert((*base, selected, site), selected);
                            }
                            source = *value;
                        } else {
                            for selected in path.into_iter().rev() {
                                let out = self.entries.len();
                                self.entries.push(Entry::default());
                                filtered.entry(selected).or_default().push((source, out));
                                self.loads.push((source, out));
                                tagged.insert((*base, selected, site), out);
                                source = out;
                            }
                        }
                        let next = self.version(slot);
                        if definitions.local(site) && origin(*base) == site {
                            local_writes.push(LocalWrite {
                                slot,
                                point: i,
                                next,
                                value: origin(*value),
                                weak: matches!(a, Action::Publish(_)) || repeated(*base, site),
                            });
                        }
                        if let Some(tags) = &tags
                            && tags[*base] != usize::MAX
                            && !repeated(*base, site)
                            && !self.flow.cyclic[i]
                            && matches!(a, Action::Write(_))
                            && matches!(role, Role::Field(_))
                        {
                            self.replacements.insert(next, (tags[*base], source));
                        }
                        self.define(slot, i, next);
                        self.guarded
                            .entry((*base, site))
                            .or_default()
                            .push((source, next));
                        if self.wildcard_reads && *role != Role::Any {
                            let all = self.slot(site, Role::All);
                            self.copy(next, all);
                        }
                        // Aggregated collection elements are weak updates.
                        rule.old.push((site, slot, next));
                    }
                    actions.push((i, *base, rule, None, matches!(a, Action::Publish(_))));
                }
                Action::Returned(target, source) if upper.sites(target).len() > 1 => {
                    let tags = tags.get_or_insert_with(|| upper.selection_tags());
                    self.returned
                        .insert(self.flow.at[i], (tags[target], source));
                }
                Action::Load(k) => {
                    let (base, _, to) = loads[k];
                    self.index_binding(upper, &loads[k], i, &repeated, &mut tags);
                    self.loads.push((base, to));
                    actions.push((i, base, Bypass::default(), Some(k), false));
                }
                _ => {}
            }
        }
        if !bindings.columns.is_empty() {
            self.seed_observations(events, bindings, upper, stores, &repeated, &mut inputs);
            self.index_arguments(events, bindings, upper);
            if !self.arguments.is_empty() && tags.is_none() {
                tags = Some(upper.selection_tags());
            }
            if !local_writes.is_empty() {
                self.link_local_definitions(
                    events,
                    bindings,
                    &mut definitions,
                    local_writes,
                    loads,
                    actions
                        .iter()
                        .filter_map(|&(i, _, _, load, _)| Some((i, load?))),
                );
            }
            let outputs = bindings.outputs(events, stores, loads, self, &mut definitions, upper);
            self.bind_outputs(upper, outputs, &definitions, &mut inputs, &repeated);
        } else {
            self.index_write_order();
        }
        let multiple = actions
            .iter()
            .any(|(_, _, rule, _, weak)| *weak && rule.old.len() > 1)
            .then(|| self.multiple_writes());
        for (i, base, rule, load, weak) in actions {
            if let Some(k) = load {
                let (_, role, value) = &loads[k];
                for &site in upper.sites(base) {
                    let slot = self.slot(site, role.clone());
                    let tag = tags.as_ref().map(|tags| tags[base]).filter(|&id| {
                        id != usize::MAX
                            && matches!(role, Role::Field(_))
                            && upper.sites(base).len() > 1
                    });
                    let old = self.reaching(slot, i, tag, &mut inputs);
                    let other = self.slot(
                        site,
                        if *role == Role::Any {
                            Role::All
                        } else {
                            Role::Any
                        },
                    );
                    let any = self.reaching(other, i, None, &mut inputs);
                    self.guarded
                        .entry((base, site))
                        .or_default()
                        .extend([(old, *value), (any, *value)]);
                    if let Some(pairs) = filtered.get(value) {
                        for &(parent, out) in pairs {
                            self.guarded
                                .entry((parent, site))
                                .or_default()
                                .extend([(old, out), (any, out)]);
                        }
                    }
                }
            } else {
                self.link_bypass(
                    (i, base, rule, weak),
                    multiple.as_ref(),
                    &repeated,
                    &mut inputs,
                );
            }
        }
        #[cfg(test)]
        VERSION_PEAK.set(VERSION_PEAK.get().max(self.contents.len()));
    }
}
#[cfg(test)]
thread_local! {
pub(crate) static PROJECTION_VISITS:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
pub(crate) static DEPENDENCY_VISITS:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
pub(crate) static COMPOSE_VISITS:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
pub(crate) static TRANSFER_VISITS:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
pub(crate) static OUTPUT_WRITES:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
pub(crate) static SUBSCRIBER_EDGES:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
pub(crate) static PAIR_PROBES:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
pub(crate) static FLOW_PEAK:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
pub(crate) static VERSION_PEAK:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};}

#[test]
fn call_storage_control_graph_shares_unwind_and_cycles() {
    use Boundary::*;
    for n in [1, 4, 16, 64] {
        for (exits, cleanups) in [(n, 1), (1, n), (n, n)] {
            let mut control = vec![Register; cleanups];
            for _ in 0..exits {
                control.extend([Fork, Return, Join, Panic]);
            }
            for _ in 0..cleanups {
                control.extend([Cleanup, Resume]);
            }
            let graph = Flow::build(control.iter().copied().map(Some));
            let edges: usize = graph.next.iter().map(Vec::len).sum();
            let bodies = control.iter().filter(|&&b| b == Cleanup).count();
            let reachable = graph.reachable();
            for (i, &b) in control.iter().enumerate() {
                if b == Cleanup {
                    assert!(reachable[graph.at[i + 1]]);
                }
            }
            println!(
                "unwind exits={exits} cleanups={cleanups} blocks={} edges={edges} bodies={bodies}",
                graph.next.len()
            );
            assert_eq!(bodies, cleanups);
            assert!(edges <= 10 * (exits + cleanups));
        }
        for (sites, cycle) in [(n, 1), (1, n), (n, n)] {
            let mut graph = Storage::new(sites + cycle);
            for site in 0..sites {
                graph.site(site);
                graph.copy(site, sites);
            }
            for i in 0..cycle {
                graph.copy(sites + i, sites + (i + 1) % cycle);
            }
            SITE_VISITS.set(0);
            graph.solve();
            let facts = SITE_VISITS.get();
            assert_eq!(facts, sites * (cycle + 1));
            for i in 0..cycle {
                assert_eq!(graph.sites(sites + i).len(), sites);
            }
            graph.solve();
            assert_eq!(SITE_VISITS.get(), facts);
            println!(
                "storage sites={sites} cycle={cycle} propagated={facts} retained={}",
                graph.seen.len()
            );
        }
    }
}

// Overlap is a common allocation token. A second possible token enables
// the old definition as well as the new one. Neither token is copied to
// other receivers just because they have a possible peer in common.
#[test]
fn call_storage_late_alias_fanout() {
    use crate::diagnostics::Span;
    let field = Role::Field("row".into());
    for width in [2, 4, 8, 16, 32] {
        for late in [false, true] {
            for reverse in [false, true] {
                let writer = width;
                let old = writer + 1;
                let new = old + 1;
                let killed = new + 1;
                let saved = killed + 1;
                let after = saved + 1;
                let end = after + width;
                let n = end + 1;
                let mut upper = Storage::new(n);
                let mut precise = Storage::new(n);
                for graph in [&mut upper, &mut precise] {
                    for site in 0..width {
                        graph.site(site);
                        graph.store(site, field.clone(), old);
                    }
                    for id in [old, new, killed] {
                        graph.site(id);
                    }
                }
                let at = Span::new(1, 2, 1, 1);
                let stores = vec![
                    (new, writer, at, field.clone()),
                    (killed, 0, at, field.clone()),
                ];
                let mut loads = vec![(0, field.clone(), saved)];
                let mut events = vec![Action::Load(0), Action::Write(0)];
                for site in 0..width {
                    let peer = if reverse { width - site - 1 } else { site };
                    upper.copy(peer, writer);
                    if !late || peer == 0 {
                        precise.copy(peer, writer);
                    }
                    events.push(Action::Load(loads.len()));
                    loads.push((site, field.clone(), after + site));
                }
                events.extend([Action::Write(1), Action::Load(loads.len())]);
                loads.push((0, field.clone(), end));
                upper.solve();
                precise.ordered(
                    &upper,
                    &events,
                    &loads,
                    &stores,
                    &Bindings::default(),
                    |_, _| false,
                );
                precise.solve();
                if late {
                    assert_eq!(precise.sites(after), &[new]);
                    for i in 1..width {
                        let site = if reverse { width - i } else { i };
                        precise.copy(site, writer);
                    }
                    precise.solve();
                }
                assert_eq!(precise.sites(saved), &[old]);
                assert_eq!(precise.sites(end), &[killed]);
                for site in 0..width {
                    let got = precise.sites(after + site);
                    assert!(got.len() == 2 && got.contains(&new) && got.contains(&old));
                }
                let versions = precise.history.values().map(Vec::len).sum::<usize>();
                assert_eq!(versions, width + 1);
                let count = SITE_VISITS.get();
                precise.site(0);
                precise.solve();
                assert_eq!(SITE_VISITS.get(), count);
                println!(
                    "alias fanout {width} {late} {reverse} versions={versions} facts={}",
                    precise.seen.len()
                );
            }
        }
    }
}

#[test]
fn call_storage_nested_handler_ports() {
    use Boundary::*;
    for depth in [2, 4, 8, 16, 32, 64] {
        let mut events = Vec::new();
        for _ in 0..depth {
            events.extend([Some(Register), None, Some(Panic), Some(Cleanup)]);
        }
        events.extend(std::iter::repeat_n(Some(Resume), depth));
        let flow = Flow::build(events.into_iter());
        let edges = flow.next.iter().map(Vec::len).sum::<usize>();
        println!(
            "nested cleanup {depth} {} {} {edges}",
            flow.at.len(),
            flow.next.len()
        );
        assert!(flow.at.len() <= 12 * depth && edges <= 15 * depth);
    }
}

#[test]
fn call_storage_identity_subscription_deltas() {
    // Each independent site bit is initially present in the root port.
    // Send it over the same incidences as a fully saturated call graph.
    for (depth, width, sites) in [
        (3, 2, 1),
        (16, 2, 4),
        (32, 2, 4),
        (64, 2, 4),
        (7, 4, 16),
        (7, 4, 64),
        (64, 8, 64),
    ] {
        let rows = 1 + depth * width;
        let mut graph = Storage::new(sites + rows);
        for seed in 0..sites {
            graph.site(seed);
            graph.copy(seed, sites);
        }
        for layer in 0..depth {
            let child = sites + 1 + layer * width;
            let incoming = if layer == 0 { 1 } else { width };
            for parent in child - incoming..child {
                for row in child..child + width {
                    graph.copy(parent, row);
                }
            }
        }
        WORK.set(Default::default());
        graph.solve();
        let facts = graph.seen.len() - sites;
        let attempts = WORK.get().attempts - sites;
        assert_eq!(WORK.get().queued, graph.seen.len());
        println!("identity ports {depth} {width} {sites} {facts} {attempts}");
        assert_eq!(facts, sites * rows);
        assert_eq!(attempts, sites * width * (1 + (depth - 1) * width));
        assert!(graph.pending.is_empty());
    }
}

#[test]
fn call_storage_receiver_pairs_do_not_close_transitively() {
    use crate::diagnostics::Span;
    for n in [1, 4, 16, 64] {
        let role = Role::Field("row".into());
        let old = n + 2;
        let new = old + 1;
        let left = new + 1;
        let right = left + 1;
        let out = right + 1;
        let mut upper = Storage::new(out + 3);
        let mut graph = Storage::new(out + 3);
        for s in [&mut upper, &mut graph] {
            for i in 0..=new {
                s.site(i);
            }
            for i in 0..old {
                s.store(i, role.clone(), old);
            }
            for i in 0..=n {
                s.copy(i, left);
                s.copy(i + 1, right);
            }
        }
        upper.solve();
        let loads = [
            (0, role.clone(), out),
            (right, role.clone(), out + 1),
            (left, role.clone(), out + 2),
        ];
        let stores = [(new, 0, Span::new(1, 2, 1, 1), role.clone())];
        let events = [
            Action::Write(0),
            Action::Load(0),
            Action::Load(1),
            Action::Load(2),
        ];
        graph.ordered(
            &upper,
            &events,
            &loads,
            &stores,
            &Bindings::default(),
            |_, _| false,
        );
        graph.solve();
        assert_eq!(graph.sites(out), &[new]);
        assert_eq!(graph.sites(out + 1), &[old]);
        assert_eq!(graph.sites(out + 2).len(), 2);
    }
}

#[test]
fn aliased_binding_cells_keep_concrete_field_slots_distinct() {
    for role in [Role::Field("field".into()), Role::cell(), Role::Any] {
        let mut graph = Storage::new(6);
        graph.site(0);
        graph.site(1);
        graph.site(2);
        graph.copy(0, 3);
        graph.store(0, Role::cell(), 1);
        graph.store(3, role.clone(), 2);
        graph.load(0, Role::cell(), 4);
        graph.load(3, Role::cell(), 5);
        graph.solve();
        for target in [4, 5] {
            let mut sites = graph.sites(target).to_vec();
            sites.sort_unstable();
            assert_eq!(
                sites,
                if role == Role::Field("field".into()) {
                    vec![1]
                } else {
                    vec![1, 2]
                }
            );
        }
    }
}

#[test]
fn late_result_subscriptions_receive_existing_and_future_facts() {
    for wildcard in [false, true] {
        let mut graph = Storage::new(6);
        let role = Role::Field("row".into());
        graph.site(0);
        graph.site(1);
        graph.store(0, role.clone(), 1);
        graph.solve();
        graph.load(0, if wildcard { Role::Any } else { role.clone() }, 2);
        graph.solve();
        assert_eq!(graph.sites(2), &[1]);
        graph.site(3);
        graph.store(0, role.clone(), 3);
        graph.solve();
        let mut sites = graph.sites(2).to_vec();
        sites.sort_unstable();
        assert_eq!(sites, [1, 3]);
        graph.site(4);
        graph.solve_with(|graph, id, _| {
            if id == 4 {
                graph.store(4, role.clone(), 1);
                graph.load(4, role.clone(), 5);
            }
        });
        assert_eq!(graph.sites(5), &[1]);
    }
}

#[test]
fn conditional_storage_external_graph_preserves_order_and_aliases() {
    let at = crate::diagnostics::Span::new(0, 1, 1, 1);
    let loads = vec![(0, Role::Element, 2), (7, Role::Element, 3)];
    let stores = vec![(1, 0, at, Role::Element)];
    let events = vec![Action::Load(0), Action::Publish(0), Action::Load(1)];
    let build = || {
        let mut graph = Storage::new(8);
        graph.abstract_root(4);
        graph.abstract_load(2, 4);
        graph.abstract_load(3, 4);
        graph.copy(4, 0);
        graph.copy(0, 7);
        graph.site(1);
        graph
    };
    let mut upper = build();
    for (base, role, result) in &loads {
        upper.load(*base, role.clone(), *result);
    }
    upper.store(0, Role::Element, 1);
    upper.resolve([0].into_iter());
    let mut precise = build();
    precise.inherit_abstract_initial(&upper);
    precise.ordered(
        &upper,
        &events,
        &loads,
        &stores,
        &Bindings::default(),
        |_, site| site >= 4,
    );
    precise.resolve([0].into_iter());
    assert!(
        !precise.sites(2).contains(&1),
        "earlier load sees later producer"
    );
    assert!(
        precise.sites(3).contains(&1),
        "alias load loses installed producer"
    );
    assert!(precise.incomplete(2) && precise.incomplete(3));
}

#[test]
fn conditional_storage_external_graph_cycles_are_finite() {
    for n in [8, 16, 32] {
        WORK.set(Work::default());
        let mut graph = Storage::new(2 * n + 1);
        graph.abstract_root(0);
        for i in 0..n {
            let next = (i + 1) % n;
            graph.abstract_load(next, 0);
            graph.load(i, Role::Field("next".into()), next);
        }
        graph.resolve([0].into_iter());
        assert_eq!(graph.abstract_sites.len(), 1);
        assert!(graph.abstract_initial.len() <= (n + 1) * n);
        let work = WORK.get();
        println!("conditional storage cyclic n={n}: {work:?}");
        assert!(work.facts <= graph.len() * (n + 1));
    }
}

#[test]
fn conditional_storage_independent_and_alias_fanout_counts() {
    for shared in [false, true] {
        for n in [8, 16, 32] {
            WORK.set(Work::default());
            let mut graph = Storage::new(4 * n + 1);
            let root = 4 * n;
            if shared {
                graph.abstract_root(root);
            }
            for i in 0..n {
                if shared {
                    graph.copy(root, i);
                    graph.abstract_load(2 * n + i, root);
                } else {
                    graph.site(i);
                }
                graph.site(n + i);
                graph.store(i, Role::Element, n + i);
                graph.load(i, Role::Element, 2 * n + i);
            }
            graph.resolve((0..n).filter(|_| shared));
            let retained: usize = (0..n).map(|i| graph.sites(2 * n + i).len()).sum();
            for i in 0..n {
                assert!(graph.sites(2 * n + i).contains(&(n + i)));
                if !shared {
                    assert_eq!(graph.sites(2 * n + i), &[n + i]);
                }
            }
            assert_eq!(retained, if shared { n * (n + 1) } else { n });
            let work = WORK.get();
            println!(
                "conditional storage alias_fanout shared={shared} n={n} retained={retained}: {work:?}"
            );
            assert!(work.facts <= 8 * n * n + 8 * n);
            assert_eq!(work.abstract_addresses, usize::from(shared));
        }
    }
}
