//! Persistent dependency identities shared by body and stage scheduling.
use super::topology::{Edges, Editor, Topology};
use super::{FunctionId, Key};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Node {
    Body(FunctionId),
    Stage(Key),
}

#[derive(Clone, Default)]
struct Rows(
    im::OrdMap<Node, im::OrdSet<Node>>,
    im::OrdMap<Node, im::OrdSet<Node>>,
);
impl Edges<Node> for Rows {
    fn contains(&self, key: Node) -> bool {
        self.0.contains_key(&key)
    }
    fn keys(&self) -> impl ExactSizeIterator<Item = Node> {
        self.0.keys().copied()
    }
    fn dependencies(&self, key: Node) -> impl ExactSizeIterator<Item = Node> {
        self.0[&key].iter().copied()
    }
    fn readers(&self, key: Node) -> impl ExactSizeIterator<Item = Node> {
        self.1[&key].iter().copied()
    }
}

#[derive(Clone, Default)]
pub(super) struct Graph {
    rows: Rows,
    topology: Option<Arc<Topology<Node>>>,
    dirty: BTreeSet<Node>,
    reordered: BTreeSet<Node>,
    visits: usize,
    generation: usize,
    discovering: bool,
    pending_dependencies: BTreeMap<Node, BTreeSet<Node>>,
}
impl Graph {
    pub fn replace(&mut self, key: Node, mut dependencies: BTreeSet<Node>) {
        if self.discovering {
            self.pending_dependencies.insert(key, dependencies.clone());
            dependencies.extend(self.rows.0.get(&key).into_iter().flatten().copied());
        }
        self.replace_committed(key, dependencies);
    }

    fn replace_committed(&mut self, key: Node, dependencies: BTreeSet<Node>) {
        let old: BTreeSet<_> = self
            .rows
            .0
            .get(&key)
            .into_iter()
            .flatten()
            .copied()
            .collect();
        self.visits += 1 + old.len() + dependencies.len();
        let fresh = !self.rows.0.contains_key(&key);
        if fresh {
            self.dirty.insert(key);
        }
        if fresh || old != dependencies {
            self.generation += 1;
        }
        self.rows.0.entry(key).or_default();
        self.rows.1.entry(key).or_default();
        for &dependency in &dependencies {
            let fresh = !self.rows.0.contains_key(&dependency);
            self.rows.0.entry(dependency).or_default();
            self.rows.1.entry(dependency).or_default();
            if fresh {
                self.dirty.insert(dependency);
                Editor {
                    reordered: Some(&mut self.reordered),
                    rows: &self.rows,
                    topology: &mut self.topology,
                    visits: &mut self.visits,
                    dirty: &mut self.dirty,
                }
                .replace(dependency, &BTreeSet::new(), &BTreeSet::new());
            }
        }
        if old == dependencies
            && self
                .topology
                .as_ref()
                .is_some_and(|t| t.indexes.contains_key(&key))
        {
            return;
        }
        Editor {
            reordered: Some(&mut self.reordered),
            rows: &self.rows,
            topology: &mut self.topology,
            visits: &mut self.visits,
            dirty: &mut self.dirty,
        }
        .replace(key, &old, &dependencies);
        for dependency in old.difference(&dependencies) {
            self.rows
                .1
                .get_mut(dependency)
                .expect("dependency reverse index")
                .remove(&key);
        }
        for dependency in dependencies.difference(&old) {
            self.rows
                .1
                .get_mut(dependency)
                .expect("dependency reverse index")
                .insert(key);
        }
        self.rows.0.insert(key, dependencies.into_iter().collect());
        if self
            .topology
            .as_ref()
            .is_some_and(|t| t.members.len() > 2 * t.indexes.len())
        {
            let old = self.topology.take().expect("oversized mixed topology");
            self.reordered.extend(old.indexes.keys().copied());
            self.visits += old.rank.work() + old.indexes.len();
        }
    }
    pub fn commit_dependencies(&mut self) {
        self.discovering = false;
        for (key, dependencies) in std::mem::take(&mut self.pending_dependencies) {
            self.replace_committed(key, dependencies);
        }
    }

    pub fn remove_stage(&mut self, key: Key) {
        self.remove(Node::Stage(key));
    }

    fn remove(&mut self, node: Node) {
        if !self.rows.0.contains_key(&node) {
            return;
        }
        self.replace_committed(node, BTreeSet::new());
        let readers = self.rows.1[&node].clone();
        for reader in readers {
            let mut dependencies: BTreeSet<_> = self.rows.0[&reader].iter().copied().collect();
            dependencies.remove(&node);
            self.replace_committed(reader, dependencies);
        }
        if let Some(topology) = &mut self.topology {
            let topology = Arc::make_mut(topology);
            if let Some(index) = topology.indexes.remove(&node) {
                let component = topology.components[index];
                debug_assert_eq!(topology.members[component].len(), 1);
                topology.members[component].clear();
            }
        }
        self.rows.0.remove(&node);
        self.rows.1.remove(&node);
        self.dirty.remove(&node);
        self.pending_dependencies.remove(&node);
        self.generation += 1;
    }

    #[cfg(test)]
    pub fn measurements(&self) -> (usize, usize) {
        let mut entries =
            self.rows.0.len() + self.rows.1.len() + self.dirty.len() + self.reordered.len();
        entries += self.rows.0.values().map(im::OrdSet::len).sum::<usize>();
        entries += self.rows.1.values().map(im::OrdSet::len).sum::<usize>();
        entries += self.pending_dependencies.len()
            + self
                .pending_dependencies
                .values()
                .map(BTreeSet::len)
                .sum::<usize>();
        let mut work = self.visits;
        if let Some(t) = &self.topology {
            work += t.rank.work();
            entries += t.indexes.len()
                + t.components.len()
                + t.members.len()
                + t.members.iter().map(im::Vector::len).sum::<usize>()
                + t.rank.nodes.len()
                + t.rank.groups.len()
                + t.rank.locations.len();
        }
        (work, entries)
    }

    /// Cold discovery adds observations before any accepted answer exists.
    /// Build its final condensation once, rather than repairing each discovery.
    pub fn defer_topology(&mut self) {
        self.discovering = true;
        if let Some(topology) = self.topology.take() {
            self.visits += topology.rank.work();
        }
    }

    pub fn accept(&mut self) {
        self.seal();
        self.dirty.clear();
        self.reordered.clear();
    }

    pub fn seal(&mut self) {
        self.commit_dependencies();
        Editor {
            reordered: Some(&mut self.reordered),
            rows: &self.rows,
            topology: &mut self.topology,
            visits: &mut self.visits,
            dirty: &mut self.dirty,
        }
        .topology();
    }

    pub fn ordered_bodies(&mut self, bodies: &[FunctionId]) -> Vec<FunctionId> {
        let topology = Editor {
            reordered: Some(&mut self.reordered),
            rows: &self.rows,
            topology: &mut self.topology,
            visits: &mut self.visits,
            dirty: &mut self.dirty,
        }
        .topology();
        let mut groups = vec![Vec::new(); topology.members.len()];
        for &body in bodies {
            let index = topology.indexes[&Node::Body(body)];
            groups[topology.components[index]].push(body);
        }
        topology
            .rank
            .sequence()
            .into_iter()
            .flat_map(|component| std::mem::take(&mut groups[component]))
            .collect()
    }
}

// The evaluator and stage tables share one scheduling transaction. Reads made
// while this domain is active observe the current component approximation;
// they never launch an independent stage fixed point.
struct Evaluation<'a, 'p> {
    eval: &'a mut super::super::Evaluator<'p>,
    generation: usize,
    initial: &'a mut BTreeMap<Node, Answer>,
    reset: &'a mut BTreeSet<Node>,
    retired: &'a mut BTreeMap<FunctionId, Option<Arc<super::super::Summary>>>,
}

#[derive(Clone, PartialEq, Eq)]
enum Answer {
    Body(Option<Arc<super::super::Summary>>),
    Stage(super::Expr),
}

enum Snapshot {
    Body(
        Option<Arc<super::super::Summary>>,
        Option<Arc<super::summaries::Summary>>,
    ),
    Stage(Arc<super::Expr>),
}

impl super::topology::Domain<Node> for Evaluation<'_, '_> {
    type Value = Answer;
    type Snapshot = Snapshot;
    const DYNAMIC: bool = true;

    fn schedule_work(&mut self, visits: usize) {
        self.eval.stages.borrow_mut().mixed.visits += visits;
    }

    fn snapshot(&self, key: Node) -> Snapshot {
        match key {
            Node::Body(owner) => Snapshot::Body(
                self.eval.index.get(&owner).map_or_else(
                    || self.retired[&owner].clone(),
                    |&i| Some(self.eval.summaries[i].clone()),
                ),
                self.eval.stages.borrow().summaries.get(&owner).cloned(),
            ),
            Node::Stage(key) => {
                Snapshot::Stage(self.eval.stages.borrow().tables.nodes[&key].value.clone())
            }
        }
    }

    fn answer(&self, key: Node) -> Answer {
        match key {
            Node::Body(owner) => Answer::Body(self.eval.index.get(&owner).map_or_else(
                || self.retired[&owner].clone(),
                |&i| Some(self.eval.summaries[i].clone()),
            )),
            Node::Stage(key) => Answer::Stage(self.eval.stages.borrow().tables.answer(key)),
        }
    }

    fn initial_answer(&mut self, key: Node) -> Answer {
        if let Some(answer) = self.initial.get(&key) {
            return answer.clone();
        }
        let answer = self.answer(key);
        self.initial.insert(key, answer.clone());
        answer
    }

    fn reset(&mut self, key: Node, _: &Answer) {
        if !self.reset.insert(key) {
            return;
        }
        #[cfg(test)]
        super::super::EDIT_NODE_RESETS.with(|counts| {
            *counts.borrow_mut().entry(format!("{key:?}")).or_default() += 1;
        });
        match key {
            Node::Body(owner) => {
                let Some(&index) = self.eval.index.get(&owner) else {
                    self.retired.insert(owner, None);
                    return;
                };
                self.eval.summaries[index] = Arc::default();
                super::super::publish_symbolic_stage(self.eval, index);
            }
            Node::Stage(key) => {
                let mut store = self.eval.stages.borrow_mut();
                Arc::make_mut(store.tables.nodes.get_mut(&key).expect("mixed stage")).value =
                    Arc::default();
            }
        }
    }

    fn evaluate(&mut self, key: Node) -> bool {
        match key {
            Node::Body(owner) => {
                let Some(&index) = self.eval.index.get(&owner) else {
                    return false;
                };
                #[cfg(test)]
                super::super::EDIT_BODY_VISITS.with(|visits| {
                    *visits.borrow_mut().entry(owner.to_string()).or_default() += 1;
                });
                self.eval.work += self.eval.bodies[index].sites.len() + 1;
                let (summary, _) = self
                    .eval
                    .body(index, None, &std::collections::HashSet::new());
                let changed = Arc::make_mut(&mut self.eval.summaries[index]).join(&summary);
                if changed {
                    super::super::publish_symbolic_stage(self.eval, index);
                }
                changed
            }
            Node::Stage(key) => self.eval.stages.borrow_mut().tables.evaluate(key),
        }
    }

    fn restore(&mut self, key: Node, snapshot: Snapshot) {
        match (key, snapshot) {
            (Node::Body(owner), Snapshot::Body(body, symbolic)) => {
                if let Some(&index) = self.eval.index.get(&owner) {
                    self.eval.summaries[index] = body.expect("local body snapshot");
                } else {
                    self.retired.insert(owner, body);
                }
                if let Some(symbolic) = symbolic {
                    self.eval
                        .stages
                        .borrow_mut()
                        .install(owner, symbolic.as_ref().clone());
                } else {
                    self.eval
                        .stages
                        .borrow_mut()
                        .replace_import(&BTreeSet::from([owner]), BTreeMap::new());
                }
            }
            (Node::Stage(key), Snapshot::Stage(value)) => {
                Arc::make_mut(
                    self.eval
                        .stages
                        .borrow_mut()
                        .tables
                        .nodes
                        .get_mut(&key)
                        .expect("mixed stage"),
                )
                .value = value;
            }
            _ => unreachable!("mixed snapshot identity"),
        }
    }

    fn topology_changed(&self) -> bool {
        self.eval.stages.borrow().mixed.generation != self.generation
    }

    fn readers(&self, key: Node) -> impl Iterator<Item = Node> {
        self.eval.stages.borrow().mixed.rows.1[&key]
            .clone()
            .into_iter()
    }
}

impl super::super::Evaluator<'_> {
    pub(in crate::semantic::param_effects) fn solve_edits(
        &mut self,
        changed: BTreeSet<FunctionId>,
        mut retired: BTreeMap<FunctionId, Option<Arc<super::super::Summary>>>,
    ) {
        let imported: BTreeSet<_> = self
            .foreign
            .values()
            .flat_map(|summary| summary.symbolic.keys().copied())
            .collect();
        let mut dirty: BTreeSet<_> = changed
            .into_iter()
            .chain(retired.keys().copied())
            .map(Node::Body)
            .collect();
        {
            let mut store = self.stages.borrow_mut();
            store.coordinated = true;
            store.mixed.discovering = true;
            // A retired owner's record is gone whatever the other bodies
            // answer. Drop it before any transfer: an edited body can call an
            // owner that left the inventory, and that read has no local edge
            // which would order it after the retirement.
            let gone = retired
                .keys()
                .filter(|owner| !imported.contains(owner))
                .copied()
                .collect();
            store.replace_import(&gone, BTreeMap::new());
            dirty.extend(store.tables.queued.iter().copied().map(Node::Stage));
            dirty.extend(store.invalidated.iter().copied().map(Node::Body));
        }
        // Keep the pre-edit answers and the once-only reset inventory across
        // discovery repairs. Partial bottom-up values remain valid; only the
        // transfer which discovered a dependency is rolled back.
        let mut initial = BTreeMap::new();
        let mut reset = BTreeSet::new();
        let mut schedule = super::topology::Schedule::default();
        let mut previous_topology: Option<Arc<Topology<Node>>> = None;
        loop {
            let (topology, generation, reordered) = {
                let mut store = self.stages.borrow_mut();
                let graph = &mut store.mixed;
                let topology = Editor {
                    reordered: Some(&mut graph.reordered),
                    rows: &graph.rows,
                    topology: &mut graph.topology,
                    visits: &mut graph.visits,
                    dirty: &mut graph.dirty,
                }
                .topology();
                dirty.append(&mut graph.dirty);
                (
                    topology,
                    graph.generation,
                    std::mem::take(&mut graph.reordered),
                )
            };
            if let Some(previous) = previous_topology {
                schedule.reconcile(previous.as_ref(), topology.as_ref(), reordered);
            }
            dirty = schedule.run(
                &topology,
                dirty,
                &mut Evaluation {
                    eval: self,
                    generation,
                    initial: &mut initial,
                    reset: &mut reset,
                    retired: &mut retired,
                },
            );
            if dirty.is_empty() {
                break;
            }
            previous_topology = Some(topology);
        }
        let mut store = self.stages.borrow_mut();
        store.mixed.commit_dependencies();
        for owner in retired.keys() {
            store.mixed.remove(Node::Body(*owner));
            store.forget_reader(*owner);
            self.reads.borrow_mut().replace(*owner, im::OrdSet::new());
            self.capture_indexes.borrow_mut().remove(owner);
        }
        // Every stage equation touched by this transaction was scheduled by
        // the mixed graph. Discard the independent solver's pending bookkeeping.
        store.tables.queue.clear();
        store.tables.queued.clear();
        store.tables.dirty.clear();
        store.tables.before.clear();
        store.tables.changed.clear();
        store.invalidated.clear();
        store.coordinated = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newly_discovered_leaf_is_indexed_and_scheduled() {
        let existing = Node::Body(FunctionId::free("existing"));
        let fresh = Node::Body(FunctionId::free("fresh"));
        let mut graph = Graph::default();
        graph.replace(existing, BTreeSet::new());
        graph.accept();
        graph.replace(fresh, BTreeSet::new());
        graph.seal();
        assert!(
            graph
                .topology
                .as_ref()
                .unwrap()
                .indexes
                .contains_key(&fresh)
        );
        assert_eq!(graph.dirty, BTreeSet::from([fresh]));
    }

    #[test]
    fn mixed_component_solver_removes_cyclic_support_and_cuts_off_unchanged_answers() {
        struct Values {
            graph: Graph,
            values: BTreeMap<Node, bool>,
            seeds: BTreeSet<Node>,
            visits: BTreeMap<Node, usize>,
            interrupt: bool,
        }
        impl super::super::topology::Domain<Node> for Values {
            type Value = bool;
            type Snapshot = bool;
            const DYNAMIC: bool = true;
            fn snapshot(&self, key: Node) -> bool {
                self.values[&key]
            }
            fn answer(&self, key: Node) -> bool {
                self.values[&key]
            }
            fn reset(&mut self, key: Node, _: &bool) {
                self.values.insert(key, false);
            }
            fn evaluate(&mut self, key: Node) -> bool {
                *self.visits.entry(key).or_default() += 1;
                let value = self.seeds.contains(&key)
                    || self.graph.rows.0[&key]
                        .iter()
                        .any(|dependency| self.values[dependency]);
                let previous = self.values.insert(key, value).unwrap();
                value != previous
            }
            fn topology_changed(&self) -> bool {
                self.interrupt
            }
            fn restore(&mut self, key: Node, previous: bool) {
                self.values.insert(key, previous);
            }
            fn readers(&self, key: Node) -> impl Iterator<Item = Node> {
                self.graph.rows.1[&key].iter().copied()
            }
        }
        let owner = FunctionId::free("mixed_solver_owner");
        let body = Node::Body(owner);
        let stage = Node::Stage(Key {
            owner,
            level: 1,
            residual: false,
        });
        let user = Node::Body(FunctionId::free("mixed_solver_user"));
        let unrelated = Node::Body(FunctionId::free("mixed_solver_unrelated"));
        let mut graph = Graph::default();
        graph.replace(body, BTreeSet::from([stage]));
        graph.replace(stage, BTreeSet::from([body]));
        graph.replace(user, BTreeSet::from([stage]));
        graph.replace(unrelated, BTreeSet::new());
        graph.seal();
        let topology = graph.topology.as_ref().unwrap().clone();
        let mut values = Values {
            graph,
            values: BTreeMap::from([
                (body, true),
                (stage, true),
                (user, true),
                (unrelated, false),
            ]),
            seeds: BTreeSet::from([body]),
            visits: BTreeMap::new(),
            interrupt: false,
        };
        super::super::topology::solve_components(&topology, BTreeSet::from([body]), &mut values);
        assert!(values.values[&stage]);
        assert!(!values.visits.contains_key(&user));
        values.interrupt = true;
        let restart = super::super::topology::solve_components(
            &topology,
            BTreeSet::from([body]),
            &mut values,
        );
        assert_eq!(restart, BTreeSet::from([body, stage]));
        assert!(!values.values[&body]);
        assert!(!values.values[&stage]);
        assert!(!values.visits.contains_key(&user));
        // The pending component is still bottom-up and unpublished. Restore
        // the accepted values for the independent decreasing-edit control.
        values.values.insert(body, true);
        values.values.insert(stage, true);
        values.interrupt = false;
        values.seeds.clear();
        values.visits.clear();
        super::super::topology::solve_components(&topology, BTreeSet::from([body]), &mut values);
        assert!(!values.values[&body]);
        assert!(!values.values[&stage]);
        assert!(!values.values[&user]);
        assert!(values.visits.contains_key(&user));
        assert!(!values.visits.contains_key(&unrelated));
    }

    #[test]
    fn dependency_removals_wait_for_commit_but_additions_are_visible() {
        let a = Node::Body(FunctionId::free("transaction_a"));
        let b = Node::Body(FunctionId::free("transaction_b"));
        let c = Node::Body(FunctionId::free("transaction_c"));
        let mut graph = Graph::default();
        graph.replace(a, BTreeSet::from([b]));
        graph.seal();
        let accepted = graph.clone();
        graph.defer_topology();
        graph.replace(a, BTreeSet::new());
        assert!(graph.rows.0[&a].contains(&b));
        graph.replace(a, BTreeSet::from([c]));
        assert_eq!(graph.rows.0[&a], im::ordset![b, c]);
        graph.seal();
        assert_eq!(graph.rows.0[&a], im::ordset![c]);
        assert!(!graph.rows.1[&b].contains(&a));
        assert!(graph.rows.1[&c].contains(&a));
        assert!(graph.pending_dependencies.is_empty());
        assert_eq!(accepted.rows.0[&a], im::ordset![b]);
    }

    #[test]
    fn mixed_cycles_split_without_mutating_accepted_snapshot() {
        let a = FunctionId::free("mixed_a");
        let b = FunctionId::free("mixed_b");
        let other = FunctionId::free("unrelated_body");
        let stage = Node::Stage(Key {
            owner: a,
            level: 1,
            residual: false,
        });
        let mut graph = Graph::default();
        graph.replace(Node::Body(a), BTreeSet::from([Node::Body(b)]));
        graph.replace(Node::Body(b), BTreeSet::from([stage]));
        graph.replace(stage, BTreeSet::from([Node::Body(a)]));
        graph.replace(Node::Body(other), BTreeSet::new());
        graph.ordered_bodies(&[a, b, other]);
        graph.accept();
        let accepted = graph.clone();
        let topology = accepted.topology.as_ref().unwrap();
        let component = topology.components[topology.indexes[&stage]];
        assert_eq!(topology.members[component].len(), 3);
        graph.replace(Node::Body(a), BTreeSet::new());
        let order = graph.ordered_bodies(&[a, b, other]);
        let position = |body| order.iter().position(|&id| id == body).unwrap();
        assert!(position(a) < position(b));
        assert_eq!(
            accepted.topology.as_ref().unwrap().members[component].len(),
            3
        );
        assert!(graph.dirty.contains(&stage));
        assert!(!graph.dirty.contains(&Node::Body(other)));
        graph.replace(Node::Body(a), BTreeSet::from([Node::Body(b)]));
        graph.ordered_bodies(&[a, b, other]);
        let topology = graph.topology.as_ref().unwrap();
        let component = topology.components[topology.indexes[&stage]];
        assert_eq!(topology.members[component].len(), 3);
    }
}
