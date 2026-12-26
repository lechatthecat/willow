//! Incremental SCC membership and order shared by dependency domains.
use super::order::ComponentOrder;
use std::collections::{BTreeMap, BTreeSet};

pub(super) trait Edges<K: Copy + Ord> {
    fn contains(&self, key: K) -> bool;
    fn keys(&self) -> impl ExactSizeIterator<Item = K>;
    fn dependencies(&self, key: K) -> impl ExactSizeIterator<Item = K>;
    fn readers(&self, key: K) -> impl ExactSizeIterator<Item = K>;
}

#[derive(Clone)]
pub(super) struct Topology<K: Copy + Ord> {
    pub indexes: im::OrdMap<K, usize>,
    pub components: im::Vector<usize>,
    pub members: im::Vector<im::Vector<K>>,
    pub rank: ComponentOrder,
}

pub(super) struct Editor<'a, K: Copy + Ord, G: Edges<K>> {
    pub rows: &'a G,
    pub topology: &'a mut Option<std::sync::Arc<Topology<K>>>,
    pub visits: &'a mut usize,
    pub dirty: &'a mut BTreeSet<K>,
    pub reordered: Option<&'a mut BTreeSet<K>>,
}

impl<K: Copy + Ord, G: Edges<K>> Editor<'_, K, G> {
    pub fn replace(&mut self, key: K, old_edges: &BTreeSet<K>, new_edges: &BTreeSet<K>) {
        if !(self.preserves_topology(key, old_edges, new_edges)
            || new_edges.is_subset(old_edges) && self.split_topology(key, new_edges)
            || self.insert_topology(key, new_edges)
            || old_edges.is_subset(new_edges) && self.repair_topology(key, new_edges)
            || self.replace_topology_edges(key, old_edges, new_edges))
            && let Some(old) = self.topology.take()
        {
            *self.visits += old.rank.work();
            if let Some(reordered) = &mut self.reordered {
                reordered.extend(old.indexes.keys().copied());
                *self.visits += old.indexes.len();
            }
        }
    }
    /// Condensation membership/order remains valid when removing an edge
    /// between components or adding an edge towards an earlier component.
    /// Intra-component additions cannot split it; removing an internal edge
    /// can split a multi-node component and requires recomputation.
    fn preserves_topology(&self, key: K, old: &BTreeSet<K>, new: &BTreeSet<K>) -> bool {
        if !self.rows.contains(key) {
            return false;
        }
        let Some(topology) = self.topology.as_ref() else {
            return false;
        };
        let Some(&index) = topology.indexes.get(&key) else {
            return false;
        };
        if old == new {
            return true;
        }
        let component = topology.components[index];
        for removed in old.difference(new) {
            let target = topology.components[topology.indexes[removed]];
            if target == component && topology.members[component].len() > 1 {
                return false;
            }
        }
        for added in new.difference(old) {
            let Some(&index) = topology.indexes.get(added) else {
                return false;
            };
            let target = topology.components[index];
            if target != component
                && topology.rank.position(target) >= topology.rank.position(component)
            {
                return false;
            }
        }
        true
    }

    /// Removing edges cannot merge SCCs. Recompute only the old component;
    /// every other component keeps its membership and dependency order.
    fn split_topology(&mut self, key: K, edges: &BTreeSet<K>) -> bool {
        let Some(topology) = self.topology.as_ref() else {
            return false;
        };
        let Some(&index) = topology.indexes.get(&key) else {
            return false;
        };
        let component = topology.components[index];
        let members = topology.members[component].clone();
        if let Some(reordered) = &mut self.reordered {
            reordered.extend(members.iter().copied());
        }
        let indexes: BTreeMap<_, _> = members
            .iter()
            .enumerate()
            .map(|(i, &key)| (key, i))
            .collect();
        let mut edge_visits = 0;
        let adjacency: Vec<Vec<usize>> = members
            .iter()
            .map(|member| {
                let reads: BTreeSet<_> = if *member == key {
                    edges.clone()
                } else {
                    self.rows.dependencies(*member).collect()
                };
                edge_visits += reads.len();
                reads
                    .iter()
                    .filter_map(|target| indexes.get(target).copied())
                    .collect()
            })
            .collect();
        *self.visits += members.len() + edge_visits;
        let groups = crate::semantic::effects::strongly_connected_components(&adjacency);
        let count = groups.iter().copied().max().map_or(0, |group| group + 1);
        if count <= 1 {
            return true;
        }
        // Every fragment may retain support from the old cycle. Restart
        // each fragment even when its own equation was not edited.
        self.dirty.extend(members.iter().copied());
        let order: Vec<_> = (0..count).collect();
        let topology = std::sync::Arc::make_mut(self.topology.as_mut().expect("retained topology"));
        let mut previous = component;
        let mut ids = vec![component; count];
        // Keep the old component ID for the first fragment in dependency order.
        // New component IDs match their stable order-slot IDs.
        for &group in order.iter().skip(1) {
            let id = topology.members.len();
            assert_eq!(topology.rank.insert_after(Some(previous)), id);
            previous = id;
            ids[group] = id;
            topology.members.push_back(im::Vector::new());
        }
        topology.members[component].clear();
        for (i, &member) in members.iter().enumerate() {
            let id = ids[groups[i]];
            topology.components[topology.indexes[&member]] = id;
            topology.members[id].push_back(member);
        }
        true
    }

    /// A newly demanded node whose dependencies already have positions can
    /// be inserted directly after those dependencies. Only a self-edge can
    /// be cyclic here: no existing indexed node refers to an absent node.
    fn insert_topology(&mut self, key: K, edges: &BTreeSet<K>) -> bool {
        let Some(topology) = self.topology.as_ref() else {
            return false;
        };
        if topology.indexes.contains_key(&key) {
            return false;
        }
        let mut previous = None;
        for target in edges {
            if *target == key {
                continue;
            }
            let Some(&index) = topology.indexes.get(target) else {
                return false;
            };
            let group = topology.components[index];
            if previous
                .is_none_or(|old| topology.rank.position(old) < topology.rank.position(group))
            {
                previous = Some(group);
            }
        }
        let topology = std::sync::Arc::make_mut(self.topology.as_mut().expect("retained topology"));
        let component = topology.members.len();
        assert_eq!(topology.rank.insert_after(previous), component);
        topology.indexes.insert(key, topology.components.len());
        topology.components.push_back(component);
        topology.members.push_back(im::vector![key]);
        *self.visits += 1 + edges.len();
        true
    }

    /// Repair an edge insertion using only the forward/reverse cones
    /// in the violated interval, as in the shared effect solver.
    fn repair_topology(&mut self, key: K, edges: &BTreeSet<K>) -> bool {
        let Some(topology) = self.topology.as_ref() else {
            return false;
        };
        let Some(&index) = topology.indexes.get(&key) else {
            return false;
        };
        let caller = topology.components[index];
        let low = topology.rank.position(caller);
        let mut high = low;
        let mut pending = Vec::new();
        for target in edges {
            let Some(&index) = topology.indexes.get(target) else {
                return false;
            };
            let group = topology.components[index];
            let position = topology.rank.position(group);
            if position > low {
                high = high.max(position);
                pending.push(group);
            }
        }
        let mut before = BTreeSet::new();
        while let Some(group) = pending.pop() {
            if group == caller {
                before.insert(group);
                continue;
            }
            if topology.rank.position(group) < low || !before.insert(group) {
                continue;
            }
            for node in &topology.members[group] {
                *self.visits += 1 + self.rows.dependencies(*node).len();
                for dependency in self.rows.dependencies(*node) {
                    pending.push(topology.components[topology.indexes[&dependency]]);
                }
            }
        }
        let mut after = BTreeSet::new();
        pending.push(caller);
        while let Some(group) = pending.pop() {
            if topology.rank.position(group) > high || !after.insert(group) {
                continue;
            }
            for node in &topology.members[group] {
                *self.visits += 1 + self.rows.readers(*node).len();
                for reader in self.rows.readers(*node) {
                    pending.push(topology.components[topology.indexes[&reader]]);
                }
            }
        }
        let merging: BTreeSet<_> = before.intersection(&after).copied().collect();
        let mut ordered: Vec<_> = before
            .union(&after)
            .map(|&group| (topology.rank.position(group), group))
            .collect();
        ordered.sort_unstable();
        if let Some(reordered) = &mut self.reordered {
            for (_, group) in &ordered {
                reordered.extend(topology.members[*group].iter().copied());
            }
        }
        let slots: Vec<_> = ordered
            .iter()
            .map(|&(_, group)| topology.rank.locations[group])
            .collect();
        let sequence: Vec<_> = ordered
            .iter()
            .filter(|(_, group)| before.contains(group) && !merging.contains(group))
            .chain(ordered.iter().filter(|(_, group)| merging.contains(group)))
            .chain(
                ordered
                    .iter()
                    .filter(|(_, group)| after.contains(group) && !merging.contains(group)),
            )
            .map(|&(_, group)| group)
            .collect();
        let topology = std::sync::Arc::make_mut(self.topology.as_mut().expect("retained topology"));
        for (group, slot) in sequence.into_iter().zip(slots) {
            topology.rank.locations[group] = slot;
        }
        if !merging.is_empty() {
            // Every merged component restarts together, even if the edited
            // equation also removed its only effect seed.
            for &group in &merging {
                self.dirty.extend(topology.members[group].iter().copied());
                if group == caller {
                    continue;
                }
                for member in std::mem::take(&mut topology.members[group]) {
                    topology.components[topology.indexes[&member]] = caller;
                    topology.members[caller].push_back(member);
                }
            }
        }
        true
    }

    /// Treat simultaneous removals/additions as a split followed by an order
    /// repair. Other owners' equations are unchanged during this operation.
    fn replace_topology_edges(&mut self, key: K, old: &BTreeSet<K>, new: &BTreeSet<K>) -> bool {
        if old.is_subset(new) || new.is_subset(old) {
            return false;
        }
        let retained = old.intersection(new).copied().collect();
        if !(self.preserves_topology(key, old, &retained) || self.split_topology(key, &retained)) {
            return false;
        }
        self.preserves_topology(key, &retained, new) || self.repair_topology(key, new)
    }

    pub fn topology(&mut self) -> std::sync::Arc<Topology<K>> {
        if let Some(topology) = self.topology.as_ref() {
            return topology.clone();
        }
        *self.visits += self.rows.keys().len();
        let keys: Vec<_> = self.rows.keys().collect();
        let indexes: im::OrdMap<_, _> = keys.iter().enumerate().map(|(i, &key)| (key, i)).collect();
        let adjacency: Vec<Vec<usize>> = keys
            .iter()
            .map(|key| {
                self.rows
                    .dependencies(*key)
                    .map(|dependency| indexes[&dependency])
                    .collect()
            })
            .collect();
        *self.visits += adjacency.iter().map(Vec::len).sum::<usize>();
        let components = crate::semantic::effects::strongly_connected_components(&adjacency);
        let count = components.iter().copied().max().map_or(0, |c| c + 1);
        let mut members = vec![Vec::new(); count];
        for (i, &component) in components.iter().enumerate() {
            members[component].push(keys[i]);
        }
        // Shared Tarjan IDs are assigned as components close: dependencies first.
        let order: Vec<_> = (0..count).collect();
        let rank = ComponentOrder::from_sequence(&order);
        let topology = std::sync::Arc::new(Topology {
            indexes,
            components: components.into_iter().collect(),
            members: members
                .into_iter()
                .map(|row| row.into_iter().collect())
                .collect(),
            rank,
        });
        *self.topology = Some(topology.clone());
        topology
    }
}

/// Value operations for the common component reset/commit scheduler.
pub(super) trait Domain<K: Copy + Ord> {
    type Value: Clone + Eq;
    type Snapshot;
    const DYNAMIC: bool = false;
    fn schedule_work(&mut self, _visits: usize) {}
    fn begin_component(&mut self) {}
    fn snapshot(&self, key: K) -> Self::Snapshot;
    fn answer(&self, key: K) -> Self::Value;
    fn initial_answer(&mut self, key: K) -> Self::Value {
        self.answer(key)
    }
    fn reset(&mut self, key: K, previous: &Self::Value);
    fn evaluate(&mut self, key: K) -> bool;
    fn restore(&mut self, key: K, previous: Self::Snapshot);
    fn topology_changed(&self) -> bool {
        false
    }
    fn readers(&self, key: K) -> impl Iterator<Item = K>;
}

/// Pending component representatives in an indexed heap. Comparisons read
/// current order labels; relabeling leaves relative order unchanged. Before
/// an order edit is adopted, only moved representatives are removed using
/// the previous order, then reinserted using the new order.
pub(super) struct Schedule<K: Copy + Ord + std::hash::Hash> {
    heap: Vec<K>,
    positions: std::collections::HashMap<K, usize>,
    work: usize,
}

impl<K: Copy + Ord + std::hash::Hash> Default for Schedule<K> {
    fn default() -> Self {
        Self {
            heap: Vec::new(),
            positions: std::collections::HashMap::new(),
            work: 0,
        }
    }
}

impl<K: Copy + Ord + std::hash::Hash> Schedule<K> {
    fn less(&mut self, a: K, b: K, topology: &Topology<K>) -> bool {
        self.work += 1;
        let position = |key| {
            topology
                .rank
                .position(topology.components[topology.indexes[&key]])
        };
        (position(a), a) < (position(b), b)
    }
    fn swap(&mut self, a: usize, b: usize) {
        self.work += 1;
        self.heap.swap(a, b);
        self.positions.insert(self.heap[a], a);
        self.positions.insert(self.heap[b], b);
    }
    fn up(&mut self, mut at: usize, topology: &Topology<K>) -> usize {
        while at > 0 {
            let parent = (at - 1) / 2;
            if !self.less(self.heap[at], self.heap[parent], topology) {
                break;
            }
            self.swap(at, parent);
            at = parent;
        }
        at
    }
    fn down(&mut self, mut at: usize, topology: &Topology<K>) {
        loop {
            let left = 2 * at + 1;
            if left >= self.heap.len() {
                break;
            }
            let right = left + 1;
            let child = if right < self.heap.len()
                && self.less(self.heap[right], self.heap[left], topology)
            {
                right
            } else {
                left
            };
            if !self.less(self.heap[child], self.heap[at], topology) {
                break;
            }
            self.swap(at, child);
            at = child;
        }
    }
    fn remove(&mut self, key: K, topology: &Topology<K>) -> bool {
        self.work += 1;
        let Some(at) = self.positions.remove(&key) else {
            return false;
        };
        self.heap.swap_remove(at);
        if at < self.heap.len() {
            self.positions.insert(self.heap[at], at);
            let at = self.up(at, topology);
            self.down(at, topology);
        }
        true
    }
    fn insert(&mut self, key: K, topology: &Topology<K>) {
        self.work += 1;
        let component = topology.components[topology.indexes[&key]];
        let representative = topology.members[component][0];
        if self.positions.contains_key(&representative) {
            return;
        }
        self.positions.insert(representative, self.heap.len());
        self.heap.push(representative);
        self.up(self.heap.len() - 1, topology);
    }
    fn pop(&mut self, topology: &Topology<K>) -> Option<K> {
        let key = *self.heap.first()?;
        self.remove(key, topology);
        Some(key)
    }
    pub fn reconcile(&mut self, previous: &Topology<K>, current: &Topology<K>, moved: BTreeSet<K>) {
        let mut pending = Vec::new();
        for key in moved {
            if self.remove(key, previous) {
                pending.push(key);
            }
        }
        for key in pending {
            if current.indexes.contains_key(&key) {
                self.insert(key, current);
            }
        }
    }

    /// Restart complete components and expose only changed stable answers.
    /// An interruption retains the pending heap and bottom-up progress, and
    /// returns only the active component. A transfer that discovers new
    /// dependencies is rolled back: it may have read their old values.
    pub fn run<D: Domain<K>>(
        &mut self,
        topology: &Topology<K>,
        dirty: BTreeSet<K>,
        domain: &mut D,
    ) -> BTreeSet<K> {
        use std::collections::VecDeque;
        let Topology {
            indexes,
            components,
            members,
            ..
        } = topology;
        domain.schedule_work(dirty.len());
        for key in dirty {
            self.insert(key, topology);
        }
        while let Some(key) = self.pop(topology) {
            let component = components[indexes[&key]];
            domain.begin_component();
            domain.schedule_work(1 + 6 * members[component].len());
            let previous: BTreeMap<_, _> = members[component]
                .iter()
                .map(|&key| (key, domain.initial_answer(key)))
                .collect();
            let mut queue: VecDeque<_> = members[component].iter().copied().collect();
            let mut queued: BTreeSet<_> = members[component].iter().copied().collect();
            for &key in &members[component] {
                domain.reset(key, &previous[&key]);
            }
            // Resetting owner records can itself discover stage dependencies.
            // Repair their order before any transfer can consume stale answers.
            if D::DYNAMIC && domain.topology_changed() {
                domain.schedule_work(std::mem::take(&mut self.work));
                return members[component].iter().copied().collect();
            }
            while let Some(key) = queue.pop_front() {
                queued.remove(&key);
                domain.schedule_work(1);
                let snapshot = D::DYNAMIC.then(|| domain.snapshot(key));
                let changed = domain.evaluate(key);
                if D::DYNAMIC && domain.topology_changed() {
                    domain.restore(key, snapshot.expect("dynamic transfer snapshot"));
                    domain.schedule_work(std::mem::take(&mut self.work));
                    return members[component].iter().copied().collect();
                }
                if changed {
                    let mut visits = 0;
                    for reader in domain.readers(key) {
                        visits += 1;
                        if components[indexes[&reader]] == component && queued.insert(reader) {
                            queue.push_back(reader);
                        }
                    }
                    domain.schedule_work(visits);
                }
            }
            for &key in &members[component] {
                if domain.answer(key) == previous[&key] {
                    continue;
                }
                let mut visits = 0;
                for reader in domain.readers(key) {
                    visits += 1;
                    let next = components[indexes[&reader]];
                    if next != component {
                        self.insert(reader, topology);
                    }
                }
                domain.schedule_work(visits);
            }
        }
        domain.schedule_work(std::mem::take(&mut self.work));
        BTreeSet::new()
    }
}

pub(super) fn solve_components<K: Copy + Ord + std::hash::Hash, D: Domain<K>>(
    topology: &Topology<K>,
    dirty: BTreeSet<K>,
    domain: &mut D,
) -> BTreeSet<K> {
    let mut schedule = Schedule::default();
    let mut restart = schedule.run(topology, dirty, domain);
    for key in schedule.heap {
        restart.extend(
            topology.members[topology.components[topology.indexes[&key]]]
                .iter()
                .copied(),
        );
    }
    restart
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Default)]
    struct Rows(BTreeMap<u32, (BTreeSet<u32>, BTreeSet<u32>)>);

    impl Edges<u32> for Rows {
        fn contains(&self, key: u32) -> bool {
            self.0.contains_key(&key)
        }
        fn keys(&self) -> impl ExactSizeIterator<Item = u32> {
            self.0.keys().copied()
        }
        fn dependencies(&self, key: u32) -> impl ExactSizeIterator<Item = u32> {
            self.0[&key].0.iter().copied()
        }
        fn readers(&self, key: u32) -> impl ExactSizeIterator<Item = u32> {
            self.0[&key].1.iter().copied()
        }
    }

    #[test]
    fn pending_heap_repairs_only_reordered_representatives() {
        for size in [8_u32, 32, 128, 512] {
            let mut rows = Rows(
                (0..size)
                    .map(|key| (key, (BTreeSet::new(), BTreeSet::new())))
                    .collect(),
            );
            let mut topology = None;
            let mut visits = 0;
            let mut dirty = BTreeSet::new();
            let previous = Editor {
                reordered: None,
                rows: &rows,
                topology: &mut topology,
                visits: &mut visits,
                dirty: &mut dirty,
            }
            .topology();
            let position = |key| {
                previous
                    .rank
                    .position(previous.components[previous.indexes[&key]])
            };
            let first = (0..size).min_by_key(|&key| position(key)).unwrap();
            let last = (0..size).max_by_key(|&key| position(key)).unwrap();
            let mut schedule = Schedule::default();
            for key in 0..size {
                schedule.insert(key, &previous);
            }
            schedule.work = 0;
            let mut reordered = BTreeSet::new();
            Editor {
                reordered: Some(&mut reordered),
                rows: &rows,
                topology: &mut topology,
                visits: &mut visits,
                dirty: &mut dirty,
            }
            .replace(first, &BTreeSet::new(), &BTreeSet::from([last]));
            rows.0.get_mut(&first).unwrap().0.insert(last);
            rows.0.get_mut(&last).unwrap().1.insert(first);
            let current = topology.unwrap();
            assert_eq!(reordered.len(), 2);
            schedule.reconcile(&previous, &current, reordered);
            assert!(
                schedule.work <= 16 * size.ilog2() as usize + 32,
                "size={size} queue_work={}",
                schedule.work
            );
            let mut popped = Vec::new();
            while let Some(key) = schedule.pop(&current) {
                popped.push(key);
            }
            assert_eq!(popped.len(), size as usize);
            assert_eq!(
                popped.iter().copied().collect::<BTreeSet<_>>().len(),
                size as usize
            );
            assert!(popped.windows(2).all(|pair| {
                let position = |key| {
                    current
                        .rank
                        .position(current.components[current.indexes[&key]])
                };
                position(pair[0]) <= position(pair[1])
            }));
            assert!(
                popped.iter().position(|&key| key == last)
                    < popped.iter().position(|&key| key == first)
            );
        }
    }

    #[test]
    fn shared_topology_handles_non_stage_nodes_and_snapshot_splits() {
        let mut rows = Rows::default();
        rows.0
            .insert(0, ([1].into_iter().collect(), [1].into_iter().collect()));
        rows.0
            .insert(1, ([0].into_iter().collect(), [0, 2].into_iter().collect()));
        rows.0
            .insert(2, ([1].into_iter().collect(), BTreeSet::new()));
        let mut topology = None;
        let mut visits = 0;
        let mut dirty = BTreeSet::new();
        let accepted = Editor {
            reordered: None,
            rows: &rows,
            topology: &mut topology,
            visits: &mut visits,
            dirty: &mut dirty,
        }
        .topology();
        assert_eq!(
            accepted.components[accepted.indexes[&0]],
            accepted.components[accepted.indexes[&1]]
        );
        let untouched = accepted.components[accepted.indexes[&2]];
        visits = 0;
        Editor {
            reordered: None,
            rows: &rows,
            topology: &mut topology,
            visits: &mut visits,
            dirty: &mut dirty,
        }
        .replace(1, &rows.0[&1].0, &BTreeSet::new());
        rows.0.get_mut(&1).expect("existing reader").0.clear();
        rows.0
            .get_mut(&0)
            .expect("existing dependency")
            .1
            .remove(&1);
        let candidate = Editor {
            reordered: None,
            rows: &rows,
            topology: &mut topology,
            visits: &mut visits,
            dirty: &mut dirty,
        }
        .topology();
        assert_ne!(
            candidate.components[candidate.indexes[&0]],
            candidate.components[candidate.indexes[&1]]
        );
        assert_eq!(candidate.components[candidate.indexes[&2]], untouched);
        assert_eq!(dirty, [0, 1].into_iter().collect());
        assert_eq!(visits, 3, "only the old component and its retained edge");
        assert_eq!(
            accepted.components[accepted.indexes[&0]],
            accepted.components[accepted.indexes[&1]]
        );
        assert!(
            candidate
                .rank
                .position(candidate.components[candidate.indexes[&1]])
                < candidate
                    .rank
                    .position(candidate.components[candidate.indexes[&0]])
        );
    }
}
