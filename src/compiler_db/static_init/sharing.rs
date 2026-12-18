//! Reverse reachability from unsafe static accesses in the resolved task
//! graph. Dispatch and indirect nodes are the very same nodes as in the
//! closed proof. New lexical and provider nodes share the same transaction as edge changes.
use super::*;

pub(super) type Key = (UnitId, FunctionId);
#[derive(Default)]
pub(super) struct Changes {
    pub(super) added: Vec<Key>,
    pub(super) retired: Vec<Key>,
    pub(super) edges: Vec<(Key, Key, bool, bool)>,
    pub(super) tasks: Vec<(Key, bool)>,
    pub(super) callbacks: Vec<(Key, usize, bool)>,
    pub(super) values: Vec<(usize, Key, bool)>,
    pub(super) invalidate: u64,
    pub(super) uses: Vec<(usize, bool)>,
}

type Signature = (u64, Option<String>);
pub(super) struct Buckets {
    nodes: HashMap<Signature, usize>,
    all: usize,
    sensitive: HashSet<usize>,
    stale: u64,
    pub(super) uses: [usize; 64],
}
impl Buckets {
    pub(super) fn new(nodes: HashMap<Signature, usize>, all: usize, uses: [usize; 64]) -> Self {
        Self {
            nodes,
            all,
            sensitive: Default::default(),
            stale: 0,
            uses,
        }
    }
    pub(super) fn mark_sensitive(&mut self, unknown: &[bool], blocked: &[bool]) {
        self.sensitive.extend(
            self.nodes
                .values()
                .copied()
                .chain(self.all..self.all + 64)
                .filter(|&node| unknown[node] || blocked[node]),
        );
    }
    pub(super) fn value(
        &self,
        value: &crate::semantic::indirect_lock::FunctionValue,
    ) -> Option<usize> {
        self.nodes.get(&(value.bit, value.key.clone())).copied()
    }
    pub(super) fn resolve(
        &self,
        call: &crate::semantic::indirect_lock::IndirectCall,
    ) -> Option<usize> {
        let node = if call.key.is_none() {
            self.all + call.bit.trailing_zeros() as usize
        } else {
            *self.nodes.get(&(call.bit, call.key.clone()))?
        };
        (call.bit & self.stale == 0 && !self.sensitive.contains(&node)).then_some(node)
    }
}
pub(super) struct Index {
    pub(super) buckets: Buckets,
    nodes: HashMap<Key, usize>,
    dispatch: HashMap<Key, usize>,
    free: Vec<usize>,
    edges: Vec<Vec<usize>>,
    callers: Vec<HashSet<usize>>,
    tasks: HashSet<usize>,
    sites: HashMap<usize, Vec<(Key, Diagnostic)>>,
    unsafe_path: Vec<bool>,
}

pub(super) struct Patch {
    invalidate: u64,
    uses: Vec<(usize, bool)>,
    added: Vec<Key>,
    retired: Vec<Key>,
    tasks: HashMap<usize, bool>,
    edges: HashMap<usize, Vec<usize>>,
    flipped: HashSet<usize>,
    sites: HashMap<usize, Vec<(Key, Diagnostic)>>,
}

impl Index {
    pub(super) fn new(
        nodes: &HashMap<Key, usize>,
        dispatch: &HashMap<Key, usize>,
        edges: &[Vec<usize>],
        tasks: &[(usize, Span)],
        sites: HashMap<usize, Vec<(Key, Diagnostic)>>,
        unsafe_path: Vec<bool>,
        buckets: Buckets,
    ) -> Self {
        let mut callers = vec![HashSet::new(); edges.len()];
        let mut count = 0;
        for (caller, targets) in edges.iter().enumerate() {
            for &target in targets {
                count += 1;
                callers[target].insert(caller);
            }
        }
        proof_visits("sharing_index", edges.len(), count);
        Self {
            buckets,
            nodes: nodes.clone(),
            dispatch: dispatch.clone(),
            free: Vec::new(),
            edges: edges.to_vec(),
            callers,
            tasks: tasks.iter().map(|&(node, _)| node).collect(),
            sites,
            unsafe_path,
        }
    }

    pub(super) fn dispatch(&self, key: Key) -> bool {
        self.dispatch.contains_key(&key)
    }
    fn reserve(&mut self, key: Key) {
        let index = self.free.pop().unwrap_or_else(|| {
            self.callers.push(Default::default());
            self.unsafe_path.push(false);
            self.edges.push(Vec::new());
            self.edges.len() - 1
        });
        self.nodes.insert(key, index);
    }
    fn release(&mut self, key: Key) {
        let Some(node) = self.nodes.remove(&key) else {
            return;
        };
        self.sites.remove(&node);
        self.tasks.remove(&node);
        self.unsafe_path[node] = false;
        for target in self.edges[node].drain(..) {
            self.callers[target].remove(&node);
        }
        for caller in self.callers[node].drain() {
            self.edges[caller].retain(|n| *n != node);
        }
        self.free.push(node);
    }
    // Reserve the same vacant slots during validation and commit. A
    // rejected revision leaves no extra node in the accepted inventory.
    pub(super) fn stage(
        &mut self,
        mut change: Changes,
        accesses: &super::AccessUpdates,
        producer_order: &dyn Fn(UnitId, FunctionId) -> (usize, usize),
    ) -> Option<(Patch, Vec<Diagnostic>)> {
        change.added.retain(|key| !self.nodes.contains_key(key));
        for &key in &change.added {
            self.reserve(key);
        }
        let result = self.stage_edges(&change, accesses, producer_order);
        for &key in change.added.iter().rev() {
            self.release(key);
        }
        let (mut patch, diagnostics) = result?;
        patch.added = change.added;
        patch.retired = change.retired;
        Some((patch, diagnostics))
    }
    fn stage_edges(
        &self,
        change: &Changes,
        accesses: &super::AccessUpdates,
        producer_order: &dyn Fn(UnitId, FunctionId) -> (usize, usize),
    ) -> Option<(Patch, Vec<Diagnostic>)> {
        let tasks: HashMap<_, _> = change
            .tasks
            .iter()
            .map(|&(key, active)| Some((*self.nodes.get(&key)?, active)))
            .collect::<Option<_>>()?;
        let changes = &change.edges;
        let mut deltas = HashMap::<usize, HashMap<usize, isize>>::new();
        for &(owner, target, virtual_call, insert) in changes {
            let root = *self.nodes.get(&owner)?;
            let to = *if virtual_call {
                self.dispatch.get(&target)
            } else {
                self.nodes.get(&target)
            }?;
            *deltas.entry(root).or_default().entry(to).or_default() += if insert { 1 } else { -1 };
        }
        for &(key, to, insert) in &change.callbacks {
            let root = *self.nodes.get(&key)?;
            *deltas.entry(root).or_default().entry(to).or_default() += if insert { 1 } else { -1 };
        }
        for &(root, target, insert) in &change.values {
            let to = *self.nodes.get(&target)?;
            *deltas.entry(root).or_default().entry(to).or_default() += if insert { 1 } else { -1 };
        }
        let mut edges = HashMap::new();
        let mut pending = Vec::new();
        let mut sites = HashMap::new();
        for (key, next) in accesses {
            let node = *self.nodes.get(key)?;
            if self.sites.contains_key(&node) == next.is_empty() {
                pending.push(node);
            }
            sites.insert(
                node,
                next.iter().map(|d| (*key, d.clone())).collect::<Vec<_>>(),
            );
        }
        let effective = |node: &usize| {
            sites
                .get(node)
                .or_else(|| self.sites.get(node))
                .filter(|v| !v.is_empty())
        };
        let mut visits =
            changes.len() + accesses.len() + change.callbacks.len() + change.values.len();
        let mut nodes = deltas.len();
        for (root, mut delta) in deltas {
            // Preserve multiplicity when aliases and virtual dispatch share
            // an endpoint. Edges to safe targets cannot seed a new hazard.
            if effective(&root).is_none()
                && delta.iter().any(|(&to, &d)| {
                    self.unsafe_path[to] && if self.unsafe_path[root] { d < 0 } else { d > 0 }
                })
            {
                pending.push(root);
            }
            visits += self.edges[root].len();
            let mut next = Vec::new();
            for &to in &self.edges[root] {
                if let Some(d) = delta.get_mut(&to)
                    && *d < 0
                {
                    *d += 1;
                } else {
                    next.push(to);
                }
            }
            for (to, d) in delta {
                next.extend(std::iter::repeat_n(to, usize::try_from(d).ok()?));
            }
            edges.insert(root, next);
        }
        let targets = |node: usize| edges.get(&node).unwrap_or(&self.edges[node]);
        let mut flipped = HashSet::new();
        let mut errors = Vec::new();
        if !pending.is_empty() {
            // Restrict the least fixed point to callers of the changed
            // sites. Re-seeding from outside handles cycles losing their
            // last hazardous exit, including simultaneous edge replacements.
            let mut incoming = HashMap::<usize, Vec<usize>>::new();
            for (&owner, outgoing) in &edges {
                visits += outgoing.len();
                for &to in outgoing {
                    incoming.entry(to).or_default().push(owner);
                }
            }
            let callers = |node: usize| {
                self.callers[node]
                    .iter()
                    .filter(|i| !edges.contains_key(*i))
                    .chain(incoming.get(&node).into_iter().flatten())
                    .copied()
            };
            let mut affected = HashSet::new();
            while let Some(node) = pending.pop() {
                if !affected.insert(node) {
                    continue;
                }
                nodes += 1;
                visits += self.callers[node].len() + incoming.get(&node).map_or(0, Vec::len);
                pending.extend(callers(node));
            }
            for &node in &affected {
                visits += targets(node).len();
                if effective(&node).is_some()
                    || targets(node)
                        .iter()
                        .any(|n| !affected.contains(n) && self.unsafe_path[*n])
                {
                    pending.push(node);
                }
            }
            let mut unsafe_now = HashSet::new();
            while let Some(node) = pending.pop() {
                if !unsafe_now.insert(node) {
                    continue;
                }
                nodes += 1;
                visits += self.callers[node].len() + incoming.get(&node).map_or(0, Vec::len);
                pending.extend(callers(node));
            }
            for node in affected {
                if self.unsafe_path[node] != unsafe_now.contains(&node) {
                    flipped.insert(node);
                    if !tasks.contains_key(&node)
                        && self.tasks.contains(&node)
                        && unsafe_now.contains(&node)
                    {
                        pending.push(node);
                    }
                }
            }
        }
        // A newly activated root can reach an existing hazard even if
        // the graph and every reverse-reachability bit stayed identical.
        for (&node, &active) in &tasks {
            nodes += 1;
            if active && (self.unsafe_path[node] ^ flipped.contains(&node)) {
                pending.push(node);
            }
        }
        if !pending.is_empty() {
            let mut seen = HashSet::new();
            while let Some(node) = pending.pop() {
                if !seen.insert(node) {
                    continue;
                }
                nodes += 1;
                errors.extend(effective(&node).into_iter().flatten().cloned());
                visits += targets(node).len();
                pending.extend(
                    targets(node)
                        .iter()
                        .copied()
                        .filter(|n| self.unsafe_path[*n] ^ flipped.contains(n)),
                );
            }
            // Node numbers follow graph identity. The checker emits
            // these accesses in declaration and then expression order.
            errors.sort_by_cached_key(|((unit, id), _)| producer_order(*unit, *id));
        }
        proof_visits("sharing_delta", nodes, visits);
        Some((
            Patch {
                invalidate: change.invalidate,
                uses: change.uses.clone(),
                added: Vec::new(),
                retired: Vec::new(),
                tasks,
                edges,
                flipped,
                sites,
            },
            errors.into_iter().map(|(_, d)| d).collect(),
        ))
    }

    pub(super) fn apply(&mut self, patch: Patch) {
        let Patch {
            invalidate,
            uses,
            added,
            retired,
            tasks,
            edges,
            flipped,
            sites,
        } = patch;
        self.buckets.stale |= invalidate;
        for (slot, insert) in uses {
            if insert {
                self.buckets.uses[slot] += 1;
            } else {
                self.buckets.uses[slot] -= 1;
            }
        }
        for key in added {
            self.reserve(key);
        }
        for (node, active) in tasks {
            if active {
                self.tasks.insert(node);
            } else {
                self.tasks.remove(&node);
            }
        }
        for (node, items) in sites {
            if items.is_empty() {
                self.sites.remove(&node);
            } else {
                self.sites.insert(node, items);
            }
        }
        let mut visits = 0;
        let nodes = edges.len() + flipped.len();
        for (root, next) in edges {
            visits += self.edges[root].len() + next.len();
            for &node in &self.edges[root] {
                self.callers[node].remove(&root);
            }
            for &node in &next {
                self.callers[node].insert(root);
            }
            self.edges[root] = next;
        }
        proof_visits("sharing_commit", nodes, visits);
        for node in flipped {
            self.unsafe_path[node] ^= true;
        }
        for key in retired {
            self.release(key);
        }
    }
}
