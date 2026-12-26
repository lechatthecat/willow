//! Finite owner-coordinate equations for demanded returned-function stages.
//! Residual stages exclude pass-through returns; callers substitute those
//! values directly rather than closing them through an owner table.

pub(super) mod summaries;
pub(super) mod values;

use super::{Certainty, FunctionId, Judged};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct Key {
    pub owner: FunctionId,
    pub level: usize,
    pub residual: bool,
}

impl Key {
    fn graph_node(self) -> FunctionId {
        FunctionId::synthetic_free(
            format!("$stage {} {} {}", self.owner, self.level, self.residual),
            crate::qualified_name::SyntheticKind::Judgment,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Hole {
    Param(u32),
    Capture(u32),
    /// Lexical identity retained only in caller-side residual assignments.
    External(FunctionId, u32),
    Slot {
        level: usize,
        argument: u32,
    },
}

/// Bit masks on holes describe both the propagated effects and certainty.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Expr {
    pub bits: Judged,
    /// Symbolic callable effects retained for the shared judgment graphs.
    /// Keeping targets here preserves graph provenance instead of reducing
    /// a stage to anonymous bits before the graph consumers resolve it.
    pub calls: BTreeMap<FunctionId, Judged>,
    pub holes: BTreeMap<Hole, Judged>,
    pub chainless: bool,
}

fn compose(value: Judged, path: Judged) -> Judged {
    let present = value.may() & path.may();
    let proven = value.proven & path.proven;
    let bound = (value.proven | value.bound) & (path.proven | path.bound) & !proven;
    Judged {
        proven,
        bound,
        unknown: present & !(proven | bound),
    }
}

fn cap_mask(certainty: Certainty) -> Judged {
    match certainty {
        Certainty::Proven => Judged {
            proven: Judged::BITS,
            ..Judged::default()
        },
        Certainty::Bound => Judged {
            bound: Judged::BITS,
            ..Judged::default()
        },
        Certainty::Unknown => Judged {
            unknown: Judged::BITS,
            ..Judged::default()
        },
    }
}

impl Expr {
    pub fn parameter(hole: Hole) -> Self {
        Self {
            holes: BTreeMap::from([(hole, cap_mask(Certainty::Proven))]),
            ..Self::default()
        }
    }

    pub fn join(&mut self, other: &Self) -> bool {
        let mut changed = false;
        let bits = self.bits.join(other.bits);
        if self.bits != bits {
            self.bits = bits;
            changed = true;
        }
        if other.chainless && !self.chainless {
            self.chainless = true;
            changed = true;
        }
        for (&target, &mask) in &other.calls {
            let old = self.calls.entry(target).or_default();
            let joined = old.join(mask);
            if *old != joined {
                *old = joined;
                changed = true;
            }
        }
        for (&hole, &mask) in &other.holes {
            let old = self.holes.entry(hole).or_default();
            let joined = old.join(mask);
            if *old != joined {
                *old = joined;
                changed = true;
            }
        }
        changed
    }

    fn capped_calls(&self, mask: Judged) -> BTreeMap<FunctionId, Judged> {
        self.calls
            .iter()
            .filter_map(|(&target, &bits)| {
                let bits = compose(bits, mask);
                (bits.may() != 0).then_some((target, bits))
            })
            .collect()
    }

    fn through(&self, mask: Judged) -> Self {
        Self {
            bits: compose(self.bits, mask),
            calls: self.capped_calls(mask),
            holes: self
                .holes
                .iter()
                .filter_map(|(&hole, &bits)| {
                    let bits = compose(bits, mask);
                    (bits.may() != 0).then_some((hole, bits))
                })
                .collect(),
            chainless: self.chainless,
        }
    }

    /// Apply one caller's assignment to the owner's solved stage. Unmapped
    /// holes retain their coordinates, enabling explicit slot renaming.
    pub fn substitute(&self, assignment: &BTreeMap<Hole, Expr>, cap: Certainty) -> Self {
        self.substitute_lookup(|hole| assignment.get(&hole), cap)
    }

    fn substitute_lookup<'a>(
        &self,
        lookup: impl Fn(Hole) -> Option<&'a Expr>,
        cap: Certainty,
    ) -> Self {
        let mask = cap_mask(cap);
        let mut out = Self {
            bits: compose(self.bits, mask),
            calls: self.capped_calls(mask),
            chainless: self.chainless,
            ..Self::default()
        };
        for (&hole, &path) in &self.holes {
            let path = compose(path, mask);
            match lookup(hole) {
                Some(value) => {
                    out.join(&value.through(path));
                }
                None if path.may() != 0 => {
                    out.holes.insert(hole, path);
                }
                None => {}
            }
        }
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Read {
    pub table: Key,
    pub assignment: BTreeMap<Hole, Expr>,
    pub cap: Certainty,
    pub frame: Option<FrameBinding>,
    /// Coordinate changes for holes not supplied by an explicit assignment.
    /// These apply once to the table answer, never to the remaining stages.
    pub rename: Renaming,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Renaming {
    pub parameters_at: Option<usize>,
    pub slot_shift: isize,
}

impl Renaming {
    fn apply(self, hole: Hole) -> Hole {
        match hole {
            Hole::Param(argument) if self.parameters_at.is_some() => Hole::Slot {
                level: self.parameters_at.expect("guarded parameter level"),
                argument,
            },
            Hole::Slot { level, argument } => Hole::Slot {
                level: level
                    .checked_add_signed(self.slot_shift)
                    .expect("bound earlier slots must be assigned before renaming"),
                argument,
            },
            other => other,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FrameBinding {
    pub previous: im::Vector<std::sync::Arc<[Expr]>>,
    pub first: usize,
    pub current_level: usize,
    pub current: std::sync::Arc<[Expr]>,
}

impl Read {
    pub fn lookup(&self, hole: Hole) -> Option<&Expr> {
        if let Some(expr) = self.assignment.get(&hole) {
            return Some(expr);
        }
        let frame = self.frame.as_ref()?;
        let (level, argument) = match hole {
            Hole::Slot { level, argument } => (level, argument),
            Hole::Param(argument) if frame.first == 0 => (0, argument),
            _ => return None,
        };
        if level == frame.current_level {
            return frame.current.get(argument as usize);
        }
        let index = level.checked_sub(frame.first)?;
        frame.previous.get(index)?.get(argument as usize)
    }
    fn assigned_slot(&self, hole: Hole) -> bool {
        let Some(frame) = &self.frame else {
            return false;
        };
        let level = match hole {
            Hole::Slot { level, .. } => level,
            Hole::Param(_) if frame.first == 0 => 0,
            _ => return false,
        };
        level == frame.current_level
            || level
                .checked_sub(frame.first)
                .is_some_and(|index| index < frame.previous.len())
    }

    pub fn apply(&self, value: &Expr) -> Expr {
        let mask = cap_mask(self.cap);
        let mut out = Expr {
            bits: compose(value.bits, mask),
            calls: value.capped_calls(mask),
            chainless: value.chainless,
            ..Expr::default()
        };
        for (&hole, &path) in &value.holes {
            let path = compose(path, mask);
            if let Some(replacement) = self.lookup(hole) {
                out.join(&replacement.through(path));
            } else if self.assigned_slot(hole) {
                // A supplied invocation frame with no such argument is
                // unresolved, not a future slot that may be shifted back.
                out.bits = out.bits.join(compose(cap_mask(Certainty::Unknown), path));
            } else if path.may() != 0 {
                let entry = out.holes.entry(self.rename.apply(hole)).or_default();
                *entry = entry.join(path);
            }
        }
        out
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Equation {
    pub own: Expr,
    pub reads: Vec<Read>,
}

impl Equation {
    /// Adding terms to the same equations can continue the current least
    /// fixpoint. Rebinding/removing terms must invalidate the old answer.
    fn extends(&self, previous: &Self) -> bool {
        let mut own = previous.own.clone();
        own.join(&self.own);
        if own != self.own {
            return false;
        }
        let mut reads: BTreeMap<Key, Vec<&Read>> = BTreeMap::new();
        for read in &self.reads {
            reads.entry(read.table).or_default().push(read);
        }
        previous.reads.iter().all(|old| {
            reads.get(&old.table).is_some_and(|candidates| {
                candidates.iter().any(|new| {
                    if old.cap != new.cap
                        || old.frame != new.frame
                        || old.rename != new.rename
                        || old.assignment.len() != new.assignment.len()
                    {
                        return false;
                    }
                    old.assignment.iter().all(|(hole, expr)| {
                        new.assignment.get(hole).is_some_and(|next| {
                            let mut joined = expr.clone();
                            joined.join(next);
                            joined == *next
                        })
                    })
                })
            })
        })
    }
}

#[derive(Clone, Default)]
struct Node {
    graph_id: Option<FunctionId>,
    equation: std::sync::Arc<Equation>,
    value: std::sync::Arc<Expr>,
    readers: im::OrdSet<Key>,
}

mod mixed;
mod order;
#[cfg(test)]
use order::ComponentOrder;

pub(super) mod topology;
use topology::{Edges, Editor, Topology};

impl Edges<Key> for im::OrdMap<Key, std::sync::Arc<Node>> {
    fn contains(&self, key: Key) -> bool {
        self.contains_key(&key)
    }
    fn keys(&self) -> impl ExactSizeIterator<Item = Key> {
        self.keys().copied()
    }
    fn dependencies(&self, key: Key) -> impl ExactSizeIterator<Item = Key> {
        self[&key].equation.reads.iter().map(|read| read.table)
    }
    fn readers(&self, key: Key) -> impl ExactSizeIterator<Item = Key> {
        self[&key].readers.iter().copied()
    }
}

/// Equations are monotone over finite bits and owner/slot coordinates.
/// Recursive reads consume the committed approximation, never recursively
/// expand an environment. Reverse readers schedule all changed dependencies.
#[derive(Clone, Default)]
pub(super) struct Tables {
    nodes: im::OrdMap<Key, std::sync::Arc<Node>>,
    graph_keys: im::OrdMap<FunctionId, Key>,
    queue: VecDeque<Key>,
    queued: BTreeSet<Key>,
    pub evaluations: usize,
    scheduler_work: usize,
    components_solved: usize,
    pub substitutions: usize,
    pub hole_applications: usize,
    before: BTreeMap<Key, Expr>,
    changed: BTreeSet<Key>,
    dirty: BTreeSet<Key>,
    topology: Option<std::sync::Arc<Topology<Key>>>,
    retention_visits: usize,
    topology_visits: usize,
}

impl topology::Domain<Key> for Tables {
    type Value = Expr;
    type Snapshot = std::sync::Arc<Expr>;

    fn begin_component(&mut self) {
        self.components_solved += 1;
    }

    fn schedule_work(&mut self, visits: usize) {
        self.scheduler_work += visits;
    }

    fn snapshot(&self, key: Key) -> Self::Snapshot {
        self.nodes[&key].value.clone()
    }

    fn answer(&self, key: Key) -> Expr {
        Tables::answer(self, key)
    }

    fn reset(&mut self, key: Key, previous: &Expr) {
        self.before.entry(key).or_insert_with(|| previous.clone());
        std::sync::Arc::make_mut(self.nodes.get_mut(&key).expect("component member")).value =
            std::sync::Arc::default();
        self.queued.remove(&key);
    }

    fn evaluate(&mut self, key: Key) -> bool {
        Tables::evaluate(self, key)
    }

    fn restore(&mut self, key: Key, previous: Self::Snapshot) {
        std::sync::Arc::make_mut(self.nodes.get_mut(&key).expect("component member")).value =
            previous;
    }

    fn readers(&self, key: Key) -> impl Iterator<Item = Key> {
        self.nodes[&key].readers.iter().copied()
    }
}

impl Tables {
    fn enqueue(&mut self, key: Key) {
        if self.queued.insert(key) {
            self.queue.push_back(key);
        }
    }

    #[cfg(test)]
    pub fn define(&mut self, key: Key, equation: Equation) {
        self.define_many([(key, equation)]);
    }

    /// At a completed publication boundary, retain exactly the equations
    /// reachable from observed reads and published symbolic expressions.
    /// Trace graph provenance too: it can refer to a table without a Read.
    fn retain_reachable(&mut self, roots: impl IntoIterator<Item = Key>) -> BTreeSet<Key> {
        debug_assert!(self.queue.is_empty() && self.dirty.is_empty());
        let mut live = BTreeSet::new();
        let mut pending: Vec<_> = roots.into_iter().collect();
        while let Some(key) = pending.pop() {
            if !live.insert(key) {
                continue;
            }
            let Some(node) = self.nodes.get(&key) else {
                continue;
            };
            self.retention_visits += 1;
            let mut expressions = vec![node.value.as_ref(), &node.equation.own];
            for read in &node.equation.reads {
                self.retention_visits += 1;
                pending.push(read.table);
                expressions.extend(read.assignment.values());
                if let Some(frame) = &read.frame {
                    expressions.extend(frame.current.iter());
                    for row in &frame.previous {
                        expressions.extend(row.iter());
                    }
                }
            }
            for expression in expressions {
                self.retention_visits += expression.calls.len();
                pending.extend(
                    expression
                        .calls
                        .keys()
                        .filter_map(|id| self.graph_keys.get(id))
                        .copied(),
                );
            }
        }
        self.retention_visits += self.nodes.len();
        let removed: BTreeSet<_> = self
            .nodes
            .keys()
            .filter(|key| !live.contains(key))
            .copied()
            .collect();
        if removed.is_empty() {
            return removed;
        }
        for key in &removed {
            let node = self.nodes.remove(key).expect("unreachable table");
            if let Some(id) = node.graph_id {
                self.graph_keys.remove(&id);
            }
            for read in &node.equation.reads {
                if let Some(dependency) = self.nodes.get_mut(&read.table) {
                    std::sync::Arc::make_mut(dependency).readers.remove(key);
                }
            }
            self.queued.remove(key);
            self.before.remove(key);
            self.changed.remove(key);
        }
        // No retained equation reads a removed node. Rebuild its compact
        // component inventory if a subsequent update needs SCC processing.
        if let Some(old) = self.topology.take() {
            self.topology_visits += old.rank.work();
        }
        removed
    }

    pub fn define_many(&mut self, equations: impl IntoIterator<Item = (Key, Equation)>) {
        let mut reset = Vec::new();
        for (key, equation) in equations {
            // A defined, unchanged equation retains both its dependency index
            // and topology. Placeholder nodes still need their graph identity.
            if self
                .nodes
                .get(&key)
                .is_some_and(|node| node.graph_id.is_some() && node.equation.as_ref() == &equation)
            {
                continue;
            }
            let new_edges: BTreeSet<_> = equation.reads.iter().map(|read| read.table).collect();
            let old_edges: BTreeSet<_> = self
                .nodes
                .get(&key)
                .into_iter()
                .flat_map(|node| node.equation.reads.iter().map(|read| read.table))
                .collect();
            Editor {
                reordered: None,
                rows: &self.nodes,
                topology: &mut self.topology,
                visits: &mut self.topology_visits,
                dirty: &mut self.dirty,
            }
            .replace(key, &old_edges, &new_edges);
            let node = std::sync::Arc::make_mut(self.nodes.entry(key).or_default());
            let graph_id = *node.graph_id.get_or_insert_with(|| key.graph_node());
            self.graph_keys.insert(graph_id, key);
            if self
                .nodes
                .get(&key)
                .is_some_and(|node| node.equation.as_ref() == &equation)
            {
                continue;
            }
            let extends = equation.extends(&self.nodes[&key].equation);
            // An effect/assignment edit often leaves most dependency edges
            // unchanged. Preserve their reverse entries and update only the delta.
            for dependency in old_edges.difference(&new_edges) {
                if let Some(node) = self.nodes.get_mut(dependency) {
                    std::sync::Arc::make_mut(node).readers.remove(&key);
                }
            }
            for &dependency in new_edges.difference(&old_edges) {
                std::sync::Arc::make_mut(self.nodes.entry(dependency).or_default())
                    .readers
                    .insert(key);
            }
            std::sync::Arc::make_mut(self.nodes.entry(key).or_default()).equation =
                std::sync::Arc::new(equation);
            if !extends && self.nodes[&key].value.as_ref() != &Expr::default() {
                reset.push(key);
            }
            self.enqueue(key);
        }
        self.dirty.extend(reset);
        // Merges leave vacant order slots so local repair does not renumber
        // unrelated components. Rebuild only after enough splits accumulate
        // to pay for compaction; retained slots stay bounded by live nodes.
        if self
            .topology
            .as_ref()
            .is_some_and(|topology| topology.members.len() > 2 * topology.indexes.len())
        {
            let old = self.topology.take().expect("oversized topology");
            self.topology_visits += old.rank.work();
        }
    }

    fn evaluate(&mut self, key: Key) -> bool {
        self.evaluations += 1;
        let node = &self.nodes[&key];
        let mut value = node.equation.own.clone();
        for read in &node.equation.reads {
            self.substitutions += 1;
            self.hole_applications += self.nodes[&read.table].value.holes.len();
            value.join(&read.apply(&self.answer(read.table)));
        }
        let previous = self.answer(key);
        self.before.entry(key).or_insert_with(|| previous.clone());
        let node = std::sync::Arc::make_mut(self.nodes.get_mut(&key).expect("defined stage"));
        std::sync::Arc::make_mut(&mut node.value).join(&value);
        self.answer(key) != previous
    }

    fn topology(&mut self) -> std::sync::Arc<Topology<Key>> {
        Editor {
            reordered: None,
            rows: &self.nodes,
            topology: &mut self.topology,
            visits: &mut self.topology_visits,
            dirty: &mut self.dirty,
        }
        .topology()
    }

    /// Decreasing edits restart a complete component, then propagate only
    /// committed changes. Value-only edits reuse the retained condensation.
    fn solve_replacements(&mut self) {
        if self.dirty.is_empty() {
            return;
        }
        let topology = self.topology();
        let dirty = std::mem::take(&mut self.dirty);
        let restart = topology::solve_components(topology.as_ref(), dirty, self);
        assert!(
            restart.is_empty(),
            "stage equations have fixed topology while solving"
        );
    }

    pub fn solve(&mut self) {
        self.solve_replacements();
        while let Some(key) = self.queue.pop_front() {
            if !self.queued.remove(&key) {
                continue;
            }
            if self.evaluate(key) {
                let readers: Vec<_> = self.nodes[&key].readers.iter().copied().collect();
                for reader in readers {
                    self.enqueue(reader);
                }
            }
        }
    }

    /// Report committed answer changes only, excluding temporary resets.
    pub fn take_changes(&mut self) -> BTreeSet<Key> {
        for (key, old) in std::mem::take(&mut self.before) {
            if self.answer(key) != old {
                self.changed.insert(key);
            }
        }
        std::mem::take(&mut self.changed)
    }

    /// Keep closed callable provenance behind one shared graph reference.
    /// Only the open effect/parameter answer flows through table readers.
    fn answer(&self, key: Key) -> Expr {
        let value = &self.nodes[&key].value;
        Expr {
            calls: if value.calls.is_empty() {
                BTreeMap::new()
            } else {
                BTreeMap::from([(
                    self.nodes[&key].graph_id.expect("defined stage graph"),
                    cap_mask(Certainty::Proven),
                )])
            },
            bits: value.bits,
            holes: value.holes.clone(),
            chainless: value.chainless,
        }
    }

    fn graph_expression(&self, id: FunctionId) -> Option<Expr> {
        let key = self.graph_keys.get(&id)?;
        let value = &self.nodes[key].value;
        Some(Expr {
            calls: value.calls.clone(),
            bits: value.bits,
            ..Expr::default()
        })
    }

    #[cfg(test)]
    pub fn get(&self, key: Key) -> Option<&Expr> {
        self.nodes.get(&key).map(|node| node.value.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key(name: &str, residual: bool) -> Key {
        Key {
            owner: FunctionId::free(name),
            level: 1,
            residual,
        }
    }
    fn io() -> Expr {
        Expr {
            bits: Judged {
                proven: 64,
                ..Judged::default()
            },
            ..Expr::default()
        }
    }

    #[test]
    fn symbolic_call_targets_survive_substitution_and_certainty_caps() {
        let target = FunctionId::free("effect_origin");
        let actual = Expr {
            calls: BTreeMap::from([(target, cap_mask(Certainty::Proven))]),
            ..Expr::default()
        };
        let parameter = Expr::parameter(Hole::Param(0));
        let assignment = BTreeMap::from([(Hole::Param(0), actual.clone())]);
        let proven = parameter.substitute(&assignment, Certainty::Proven);
        assert_eq!(proven.calls[&target].proven, Judged::BITS);
        let bound = parameter.substitute(&assignment, Certainty::Bound);
        assert_eq!(bound.calls[&target].bound, Judged::BITS);
        assert_eq!(bound.calls[&target].proven, 0);
        let mut joined = bound;
        assert!(joined.join(&actual));
        assert_eq!(joined.calls[&target].proven, Judged::BITS);
        let mut tables = Tables::default();
        let k = key("symbolic_origin", false);
        tables.define(
            k,
            Equation {
                own: actual,
                reads: vec![],
            },
        );
        tables.solve();
        let read = Read {
            table: k,
            assignment: BTreeMap::new(),
            cap: Certainty::Bound,
            frame: None,
            rename: Renaming::default(),
        };
        assert_eq!(
            read.apply(tables.get(k).unwrap()).calls[&target].bound,
            Judged::BITS
        );
    }

    #[test]
    fn ordered_edge_edits_reuse_condensation_without_visiting_dependencies() {
        for depth in [8, 32, 128, 512] {
            let mut tables = Tables::default();
            let read = |table| Read {
                table,
                assignment: BTreeMap::new(),
                cap: Certainty::Proven,
                frame: None,
                rename: Renaming::default(),
            };
            let leaf = key("ordered_leaf", false);
            tables.define(
                leaf,
                Equation {
                    own: io(),
                    reads: vec![],
                },
            );
            let mut previous = leaf;
            for i in 0..depth {
                let next = key(&format!("ordered_{i}"), false);
                tables.define(
                    next,
                    Equation {
                        own: io(),
                        reads: vec![read(previous)],
                    },
                );
                previous = next;
            }
            tables.solve();
            tables.topology();
            let visits = tables.topology_visits;
            let evaluations = tables.evaluations;
            tables.define(
                previous,
                Equation {
                    own: io(),
                    reads: vec![],
                },
            );
            tables.solve();
            tables.define(
                previous,
                Equation {
                    own: io(),
                    reads: vec![read(leaf)],
                },
            );
            tables.solve();
            assert_eq!(tables.topology_visits, visits, "depth={depth}");
            assert_eq!(tables.evaluations - evaluations, 2, "depth={depth}");
            assert_eq!(tables.get(previous).expect("root").bits.proven, 64);
        }
    }

    #[test]
    fn unchanged_component_answer_stops_reader_recomputation() {
        for depth in [8, 32, 128, 512] {
            let mut tables = Tables::default();
            let leaf = key("unchanged_leaf", false);
            tables.define(
                leaf,
                Equation {
                    own: io(),
                    reads: vec![],
                },
            );
            let read = |table| Read {
                table,
                assignment: BTreeMap::new(),
                cap: Certainty::Proven,
                frame: None,
                rename: Renaming::default(),
            };
            let root = key("edited_root", false);
            tables.define(
                root,
                Equation {
                    own: io(),
                    reads: vec![read(leaf)],
                },
            );
            let mut previous = root;
            for i in 0..depth {
                let next = key(&format!("unchanged_reader_{i}"), false);
                tables.define(
                    next,
                    Equation {
                        own: Expr::default(),
                        reads: vec![read(previous)],
                    },
                );
                previous = next;
            }
            tables.solve();
            tables.take_changes();
            let before = tables.evaluations;
            tables.define(
                root,
                Equation {
                    own: Expr::default(),
                    reads: vec![read(leaf)],
                },
            );
            tables.solve();
            assert_eq!(tables.evaluations - before, 1, "depth={depth}");
            assert!(tables.take_changes().is_empty());
            let topology_visits = tables.topology_visits;
            tables.define(
                root,
                Equation {
                    own: io(),
                    reads: vec![read(leaf)],
                },
            );
            tables.solve();
            tables.define(
                root,
                Equation {
                    own: Expr::default(),
                    reads: vec![read(leaf)],
                },
            );
            tables.solve();
            assert_eq!(
                tables.topology_visits, topology_visits,
                "value-only edits scanned topology at depth={depth}"
            );
            assert_eq!(tables.get(previous).expect("last reader").bits.proven, 64);
            // Closing a cycle while removing its only seed must use the
            // new SCC, not the cached acyclic component membership.
            tables.define(
                leaf,
                Equation {
                    own: Expr::default(),
                    reads: vec![read(root)],
                },
            );
            tables.solve();
            assert_eq!(tables.get(previous).expect("last reader").bits.may(), 0);
            assert!(tables.topology_visits > topology_visits);
            tables.define(
                leaf,
                Equation {
                    own: io(),
                    reads: vec![],
                },
            );
            tables.solve();
            assert_eq!(tables.get(previous).expect("last reader").bits.proven, 64);
        }
    }

    #[test]
    fn unchanged_definitions_preserve_pending_work_and_placeholders() {
        let mut tables = Tables::default();
        let target = key("unchanged_definition_target", false);
        let root = key("unchanged_definition_root", false);
        let equation = Equation {
            own: Expr::default(),
            reads: vec![Read {
                table: target,
                assignment: BTreeMap::new(),
                cap: Certainty::Proven,
                frame: None,
                rename: Renaming::default(),
            }],
        };
        tables.define(root, equation.clone());
        assert!(tables.nodes[&target].graph_id.is_none());
        tables.define(
            target,
            Equation {
                own: io(),
                reads: vec![],
            },
        );
        let queued = tables.queue.len();
        tables.define(root, equation.clone());
        assert_eq!(tables.queue.len(), queued);
        tables.solve();
        tables.topology();
        let work = tables.evaluations;
        let topology = tables.topology.clone().expect("retained topology");
        tables.define(root, equation);
        tables.solve();
        assert_eq!(tables.evaluations, work);
        assert!(std::sync::Arc::ptr_eq(
            &topology,
            tables.topology.as_ref().expect("same topology")
        ));
        assert_eq!(tables.get(root).expect("root answer").bits.proven, 64);
        assert!(tables.nodes[&target].graph_id.is_some());
    }

    #[test]
    fn batched_cycle_edits_schedule_one_component() {
        for size in [8, 32, 128, 512] {
            let keys: Vec<_> = (0..size)
                .map(|i| key(&format!("batch_cycle_{i}"), false))
                .collect();
            let equations = |seeded| {
                keys.iter()
                    .enumerate()
                    .map(|(i, &key)| {
                        (
                            key,
                            Equation {
                                own: if seeded { io() } else { Expr::default() },
                                reads: vec![Read {
                                    table: keys[(i + 1) % size],
                                    assignment: BTreeMap::new(),
                                    cap: Certainty::Proven,
                                    frame: None,
                                    rename: Renaming::default(),
                                }],
                            },
                        )
                    })
                    .collect::<Vec<_>>()
            };
            let mut tables = Tables::default();
            tables.define_many(equations(true));
            tables.solve();
            tables.topology();
            let before = tables.components_solved;
            tables.define_many(equations(false));
            tables.solve();
            let after = tables.components_solved;
            assert_eq!(after - before, 1, "size={size}");
            for key in keys {
                assert_eq!(tables.get(key).expect("cleared cycle").bits.may(), 0);
            }
        }
    }

    #[test]
    fn newly_demanded_resolved_nodes_preserve_existing_topology() {
        for size in [8, 32, 128, 512] {
            let mut tables = Tables::default();
            for i in 0..size {
                tables.define(
                    key(&format!("existing_stage_{i}"), false),
                    Equation {
                        own: io(),
                        reads: vec![],
                    },
                );
            }
            tables.solve();
            tables.topology();
            let visits = tables.topology_visits;
            let fresh = key("fresh_resolved_stage", false);
            let dependency = key("existing_stage_0", false);
            let read = |table| Read {
                table,
                assignment: BTreeMap::new(),
                cap: Certainty::Proven,
                frame: None,
                rename: Renaming::default(),
            };
            tables.define(
                fresh,
                Equation {
                    own: Expr::default(),
                    reads: vec![read(dependency), read(fresh)],
                },
            );
            tables.solve();
            assert_eq!(tables.topology_visits, visits + 3);
            assert_eq!(tables.get(fresh).expect("new stage").bits.proven, 64);
            tables.define(dependency, Equation::default());
            tables.solve();
            assert_eq!(tables.get(fresh).expect("cleared self cycle").bits.may(), 0);
            assert_eq!(tables.topology_visits, visits + 3);
        }
    }

    #[test]
    fn incremental_three_node_graph_edits_match_reachability() {
        let keys = [
            key("edit_graph_a", false),
            key("edit_graph_b", false),
            key("edit_graph_c", false),
        ];
        let equation = |mask: u16, node: usize| Equation {
            own: if node == 0 { io() } else { Expr::default() },
            reads: (0..3)
                .filter(|target| mask & (1 << (node * 3 + target)) != 0)
                .map(|target| Read {
                    table: keys[target],
                    assignment: BTreeMap::new(),
                    cap: Certainty::Proven,
                    frame: None,
                    rename: Renaming::default(),
                })
                .collect(),
        };
        let check = |tables: &Tables, mask: u16| {
            for (source, &source_key) in keys.iter().enumerate() {
                let mut seen = [false; 3];
                let mut pending = vec![source];
                while let Some(node) = pending.pop() {
                    if std::mem::replace(&mut seen[node], true) {
                        continue;
                    }
                    for target in 0..3 {
                        if mask & (1 << (node * 3 + target)) != 0 {
                            pending.push(target);
                        }
                    }
                }
                assert_eq!(
                    tables.get(source_key).expect("graph answer").bits.may(),
                    if seen[0] { 64 } else { 0 },
                    "mask={mask}, source={source}"
                );
            }
        };
        for mask in 0..512_u16 {
            let mut tables = Tables::default();
            tables.define_many((0..3).map(|node| (keys[node], equation(mask, node))));
            tables.solve();
            tables.topology();
            check(&tables, mask);
            for (source, &source_key) in keys.iter().enumerate() {
                for row in 0..8_u16 {
                    let edited = (mask & !(7 << (source * 3))) | (row << (source * 3));
                    tables.define(source_key, equation(edited, source));
                    tables.solve();
                    check(&tables, edited);
                    tables.define(source_key, equation(mask, source));
                    tables.solve();
                    check(&tables, mask);
                }
            }
        }
    }

    #[test]
    fn local_cycle_merge_ignores_unrelated_components_and_clears_seed() {
        for width in [8, 32, 128, 512] {
            let mut tables = Tables::default();
            let a = key("merge_a", false);
            let b = key("merge_b", false);
            let read = |table| Read {
                table,
                assignment: BTreeMap::new(),
                cap: Certainty::Proven,
                frame: None,
                rename: Renaming::default(),
            };
            tables.define(
                b,
                Equation {
                    own: io(),
                    reads: vec![],
                },
            );
            tables.define(
                a,
                Equation {
                    own: Expr::default(),
                    reads: vec![read(b)],
                },
            );
            for i in 0..width {
                tables.define(
                    key(&format!("merge_unrelated_{i}"), false),
                    Equation {
                        own: io(),
                        reads: vec![],
                    },
                );
            }
            tables.solve();
            tables.topology();
            let visits = tables.topology_visits;
            tables.define(
                b,
                Equation {
                    own: Expr::default(),
                    reads: vec![read(a)],
                },
            );
            tables.solve();
            assert!(tables.topology_visits - visits <= 6, "width={width}");
            assert_eq!(tables.get(a).expect("merged a").bits.may(), 0);
            assert_eq!(tables.get(b).expect("merged b").bits.may(), 0);
            let topology = tables.topology.as_ref().expect("retained topology");
            assert_eq!(
                topology.components[topology.indexes[&a]],
                topology.components[topology.indexes[&b]]
            );
        }
    }

    #[test]
    fn registering_reader_shares_dependency_equation_across_snapshots() {
        let dependency = key("shared_equation", false);
        let reader = key("new_reader", false);
        let mut accepted = Tables::default();
        accepted.define(
            dependency,
            Equation {
                own: io(),
                reads: vec![],
            },
        );
        accepted.solve();
        let mut candidate = accepted.clone();
        candidate.define(
            reader,
            Equation {
                own: Expr::default(),
                reads: vec![Read {
                    table: dependency,
                    assignment: BTreeMap::new(),
                    cap: Certainty::Proven,
                    frame: None,
                    rename: Renaming::default(),
                }],
            },
        );
        candidate.solve();
        assert!(std::sync::Arc::ptr_eq(
            &accepted.nodes[&dependency].equation,
            &candidate.nodes[&dependency].equation,
        ));
        assert!(std::sync::Arc::ptr_eq(
            &accepted.nodes[&dependency].value,
            &candidate.nodes[&dependency].value,
        ));
        assert!(accepted.nodes[&dependency].readers.is_empty());
        assert!(candidate.nodes[&dependency].readers.contains(&reader));
        assert_eq!(candidate.get(reader).unwrap().bits.proven, 64);
    }

    #[test]
    fn candidate_edit_shares_unrelated_table_payloads() {
        for size in [32, 128, 512, 2048] {
            let keys: Vec<_> = (0..size)
                .map(|i| key(&format!("shared_payload_{i}"), false))
                .collect();
            let mut accepted = Tables::default();
            accepted.define_many(keys.iter().map(|&key| (key, Equation::default())));
            accepted.solve();
            accepted.take_changes();
            accepted.topology();
            let mut candidate = accepted.clone();
            candidate.define(
                keys[0],
                Equation {
                    own: io(),
                    reads: vec![],
                },
            );
            candidate.solve();
            assert_eq!(candidate.get(keys[0]).unwrap().bits.proven, 64);
            assert_eq!(accepted.get(keys[0]).unwrap().bits.may(), 0);
            for key in &keys[1..] {
                assert!(std::sync::Arc::ptr_eq(
                    &accepted.nodes[key],
                    &candidate.nodes[key]
                ));
            }
        }
    }

    #[test]
    fn candidate_table_edits_preserve_accepted_snapshot() {
        let mut accepted = Tables::default();
        let a = key("snapshot_a", false);
        let b = key("snapshot_b", false);
        let read = |table| Read {
            table,
            assignment: BTreeMap::new(),
            cap: Certainty::Proven,
            frame: None,
            rename: Renaming::default(),
        };
        accepted.define_many([
            (
                a,
                Equation {
                    own: io(),
                    reads: vec![read(b)],
                },
            ),
            (
                b,
                Equation {
                    own: Expr::default(),
                    reads: vec![read(a)],
                },
            ),
        ]);
        accepted.solve();
        accepted.take_changes();
        accepted.topology();
        let mut candidate = accepted.clone();
        candidate.define(b, Equation::default());
        candidate.solve();
        assert_eq!(candidate.get(b).unwrap().bits.may(), 0);
        assert_eq!(accepted.get(b).unwrap().bits.proven, 64);
        let original = accepted.topology.as_ref().unwrap();
        assert_eq!(
            original.components[original.indexes[&a]],
            original.components[original.indexes[&b]]
        );
        let edited = candidate.topology.as_ref().unwrap();
        assert_ne!(
            edited.components[edited.indexes[&a]],
            edited.components[edited.indexes[&b]]
        );
        candidate.retain_reachable([]);
        assert!(candidate.nodes.is_empty());
        assert_eq!(accepted.nodes.len(), 2);
    }

    #[test]
    fn unreachable_table_cycles_are_collected_but_graph_provenance_is_retained() {
        let mut tables = Tables::default();
        let a = key("collected_a", false);
        let b = key("collected_b", false);
        let published = key("collected_published", false);
        let read = |table| Read {
            table,
            assignment: BTreeMap::new(),
            cap: Certainty::Proven,
            frame: None,
            rename: Renaming::default(),
        };
        tables.define_many([
            (
                a,
                Equation {
                    own: io(),
                    reads: vec![read(b)],
                },
            ),
            (
                b,
                Equation {
                    own: Expr::default(),
                    reads: vec![read(a)],
                },
            ),
        ]);
        tables.solve();
        // The published equation references a graph node without a Read edge.
        tables.define(
            published,
            Equation {
                own: Expr {
                    calls: BTreeMap::from([(a.graph_node(), cap_mask(Certainty::Proven))]),
                    ..Expr::default()
                },
                reads: vec![],
            },
        );
        tables.solve();
        assert!(tables.retain_reachable([published]).is_empty());
        tables.define(published, Equation::default());
        tables.solve();
        assert_eq!(tables.retain_reachable([published]), BTreeSet::from([a, b]));
        assert_eq!(tables.nodes.len(), 1);
        assert_eq!(tables.graph_keys.len(), 1);
        assert!(tables.nodes[&published].readers.is_empty());
        tables.define(
            a,
            Equation {
                own: io(),
                reads: vec![],
            },
        );
        tables.solve();
        assert_eq!(tables.get(a).expect("recreated table").bits.proven, 64);
    }

    #[test]
    fn mixed_dependency_replacement_splits_and_merges_locally() {
        for width in [8, 32, 128, 512] {
            let mut tables = Tables::default();
            let a = key("mixed_a", false);
            let b = key("mixed_b", false);
            let c = key("mixed_c", false);
            let read = |table| Read {
                table,
                assignment: BTreeMap::new(),
                cap: Certainty::Proven,
                frame: None,
                rename: Renaming::default(),
            };
            tables.define_many([
                (
                    a,
                    Equation {
                        own: io(),
                        reads: vec![read(b)],
                    },
                ),
                (
                    b,
                    Equation {
                        own: Expr::default(),
                        reads: vec![read(a)],
                    },
                ),
                (
                    c,
                    Equation {
                        own: Expr::default(),
                        reads: vec![read(a)],
                    },
                ),
            ]);
            for i in 0..width {
                tables.define(
                    key(&format!("mixed_unrelated_{i}"), false),
                    Equation {
                        own: io(),
                        reads: vec![],
                    },
                );
            }
            tables.solve();
            tables.topology();
            let visits = tables.topology_visits;
            // Break a-b, create a-c, and remove the only IO seed together.
            tables.define(
                a,
                Equation {
                    own: Expr::default(),
                    reads: vec![read(c)],
                },
            );
            tables.solve();
            assert!(tables.topology_visits - visits <= 16, "width={width}");
            for key in [a, b, c] {
                assert_eq!(tables.get(key).expect("edited answer").bits.may(), 0);
            }
            let topology = tables.topology.as_ref().expect("retained topology");
            let group = |key| topology.components[topology.indexes[&key]];
            assert_eq!(group(a), group(c));
            assert_ne!(group(a), group(b));
        }
    }

    #[test]
    fn repeated_merge_split_edits_bound_retained_order_slots() {
        let mut tables = Tables::default();
        let a = key("repeated_merge_a", false);
        let b = key("repeated_merge_b", false);
        let read = |table| Read {
            table,
            assignment: BTreeMap::new(),
            cap: Certainty::Proven,
            frame: None,
            rename: Renaming::default(),
        };
        tables.define(
            a,
            Equation {
                own: io(),
                reads: vec![read(b)],
            },
        );
        tables.define(b, Equation::default());
        tables.solve();
        tables.topology();
        for iteration in 0..512 {
            tables.define(
                b,
                Equation {
                    own: Expr::default(),
                    reads: vec![read(a)],
                },
            );
            tables.solve();
            assert_eq!(tables.get(b).expect("merged answer").bits.proven, 64);
            tables.define(b, Equation::default());
            tables.solve();
            assert_eq!(tables.get(b).expect("split answer").bits.may(), 0);
            let topology = tables.topology.as_ref().expect("solved topology");
            assert!(
                topology.members.len() <= 2 * topology.indexes.len(),
                "edit={iteration}"
            );
            assert_eq!(topology.rank.nodes.len(), topology.members.len());
        }
    }

    #[test]
    fn component_order_handles_adverse_insertions() {
        for mode in 0..3 {
            let mut order = ComponentOrder::from_sequence(&[0]);
            let mut expected = vec![0];
            for id in 1..1024 {
                let position: usize = match mode {
                    0 => 0,
                    1 => id,
                    _ => id / 2,
                };
                assert_eq!(
                    order.insert_after(position.checked_sub(1).map(|i| expected[i])),
                    id
                );
                expected.insert(position, id);
            }
            for pair in expected.windows(2) {
                assert!(
                    order.position(pair[0]) < order.position(pair[1]),
                    "mode={mode}, pair={pair:?}"
                );
            }
            assert!(order.work() < 50_000, "mode={mode}");
        }
    }

    #[test]
    fn small_component_split_does_not_scan_unrelated_components() {
        for width in [8_usize, 32, 128, 512] {
            let mut tables = Tables::default();
            let a = key("local_split_a", false);
            let b = key("local_split_b", false);
            let read = |table| Read {
                table,
                assignment: BTreeMap::new(),
                cap: Certainty::Proven,
                frame: None,
                rename: Renaming::default(),
            };
            tables.define(
                a,
                Equation {
                    own: io(),
                    reads: vec![read(b)],
                },
            );
            tables.define(
                b,
                Equation {
                    own: Expr::default(),
                    reads: vec![read(a)],
                },
            );
            for i in 0..width {
                tables.define(
                    key(&format!("unrelated_split_{i}"), false),
                    Equation {
                        own: io(),
                        reads: vec![],
                    },
                );
            }
            tables.solve();
            tables.topology();
            let visits = tables.topology_visits;
            let order_work = tables
                .topology
                .as_ref()
                .expect("retained component order")
                .rank
                .work();
            tables.define(b, Equation::default());
            tables.solve();
            assert_eq!(tables.topology_visits - visits, 3, "width={width}");
            let work = tables
                .topology
                .as_ref()
                .expect("retained component order")
                .rank
                .work()
                - order_work;
            assert!(
                work <= 16 * (width.ilog2() as usize + 2),
                "width={width}, work={work}"
            );
            assert_eq!(tables.get(a).expect("independent seed").bits.proven, 64);
            assert_eq!(tables.get(b).expect("split fragment").bits.may(), 0);
        }
    }

    #[test]
    fn splitting_component_clears_self_supported_fragments() {
        let mut tables = Tables::default();
        let seed = key("split_seed", false);
        let a = key("split_a", false);
        let b = key("split_b", false);
        let read = |table| Read {
            table,
            assignment: BTreeMap::new(),
            cap: Certainty::Proven,
            frame: None,
            rename: Renaming::default(),
        };
        tables.define(
            seed,
            Equation {
                own: io(),
                reads: vec![read(a)],
            },
        );
        tables.define(
            a,
            Equation {
                own: Expr::default(),
                reads: vec![read(seed), read(b), read(a)],
            },
        );
        tables.define(
            b,
            Equation {
                own: Expr::default(),
                reads: vec![read(a), read(b)],
            },
        );
        tables.solve();
        // Materialize the retained condensation before splitting its cycle.
        tables.topology();
        assert_eq!(tables.get(b).expect("seeded fragment").bits.proven, 64);
        tables.define(
            a,
            Equation {
                own: Expr::default(),
                reads: vec![read(b), read(a)],
            },
        );
        tables.solve();
        assert_eq!(tables.get(seed).expect("independent seed").bits.proven, 64);
        assert_eq!(tables.get(a).expect("first fragment").bits.may(), 0);
        assert_eq!(tables.get(b).expect("unchanged fragment").bits.may(), 0);
        tables.define(
            a,
            Equation {
                own: Expr::default(),
                reads: vec![read(seed), read(b), read(a)],
            },
        );
        tables.solve();
        assert_eq!(tables.get(b).expect("restored cycle").bits.proven, 64);
    }

    #[test]
    fn recursive_stage_permutation_keeps_callers_separate_and_removes_effects() {
        let k = key("relay", true);
        let mut tables = Tables::default();
        let swap = BTreeMap::from([
            (Hole::Param(0), Expr::parameter(Hole::Param(1))),
            (Hole::Param(1), Expr::parameter(Hole::Param(0))),
        ]);
        tables.define(
            k,
            Equation {
                own: Expr::parameter(Hole::Param(0)),
                reads: vec![Read {
                    table: k,
                    assignment: swap,
                    cap: Certainty::Bound,
                    frame: None,
                    rename: Renaming::default(),
                }],
            },
        );
        tables.solve();
        let stage = tables.get(k).expect("stage");
        let pure = BTreeMap::from([
            (Hole::Param(0), Expr::default()),
            (Hole::Param(1), Expr::default()),
        ]);
        assert_eq!(stage.substitute(&pure, Certainty::Proven).bits.may(), 0);
        let mut loud = pure;
        loud.insert(Hole::Param(1), io());
        assert_eq!(stage.substitute(&loud, Certainty::Proven).bits.bound, 64);
        assert!(tables.evaluations <= 4);
        tables.define(k, Equation::default());
        tables.solve();
        assert_eq!(tables.get(k), Some(&Expr::default()));
    }

    #[test]
    fn removing_external_effect_clears_recursive_readers() {
        let seed = key("seed", false);
        let a = key("a", true);
        let b = key("b", true);
        let read = |table| Read {
            table,
            assignment: BTreeMap::new(),
            cap: Certainty::Proven,
            frame: None,
            rename: Renaming::default(),
        };
        let mut tables = Tables::default();
        tables.define(
            seed,
            Equation {
                own: io(),
                reads: vec![],
            },
        );
        tables.define(
            a,
            Equation {
                own: Expr::default(),
                reads: vec![read(seed), read(b)],
            },
        );
        tables.define(
            b,
            Equation {
                own: Expr::default(),
                reads: vec![read(a)],
            },
        );
        tables.solve();
        assert_eq!(tables.get(b).expect("reader").bits.proven, 64);
        tables.define(seed, Equation::default());
        tables.solve();
        assert_eq!(tables.get(a).expect("a").bits.may(), 0);
        assert_eq!(tables.get(b).expect("b").bits.may(), 0);
    }

    #[test]
    fn residual_and_full_stages_do_not_mix_pass_through_returns() {
        let full = key("pick", false);
        let residual = key("pick", true);
        let mut tables = Tables::default();
        tables.define(
            full,
            Equation {
                own: io(),
                reads: vec![],
            },
        );
        tables.define(residual, Equation::default());
        tables.solve();
        assert_eq!(tables.get(full).expect("full").bits.proven, 64);
        assert_eq!(tables.get(residual).expect("residual").bits.may(), 0);
    }
}
