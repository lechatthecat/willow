//! Symbolic return summaries and demand construction. Owners, including
//! imported owners, use the same equations and coordinate transformations.
use super::values::{Root, Value};
use super::{
    Certainty, Equation, Expr, FrameBinding, FunctionId, Hole, Key, Read, Renaming, Tables,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::semantic::param_effects) struct Returns {
    pub values: BTreeMap<Root, Value>,
    /// Top-level pass-through components are deliberately outside Res°.
    pub parameters: BTreeSet<Hole>,
    /// Some(empty) is a known pure chainless value, distinct from absence.
    pub closed: Option<Expr>,
    pub unknown: bool,
    pub bound: bool,
}

impl Returns {
    pub fn join(&mut self, other: &Self) {
        self.parameters.extend(other.parameters.iter().copied());
        if let Some(expr) = &other.closed {
            self.closed.get_or_insert_with(Expr::default).join(expr);
        }
        self.unknown |= other.unknown;
        self.bound |= other.bound;
        for value in other.values.values() {
            self.insert(value.clone());
        }
    }

    pub fn insert(&mut self, value: Value) -> bool {
        match self.values.entry(value.root()) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(value);
                true
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => entry.get_mut().join(&value),
        }
    }
}

/// Export this symbolic owner record, not an instantiated return at a
/// particular caller. References keep their global FunctionId across units.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::semantic::param_effects) struct Summary {
    pub call: Expr,
    pub returns: Returns,
}

#[derive(Clone, Default)]
pub(in crate::semantic::param_effects) struct Store {
    collection_pending: bool,
    pub(super) mixed: super::mixed::Graph,
    pub(super) coordinated: bool,
    local_bodies: im::OrdSet<FunctionId>,
    pub(super) summaries: im::OrdMap<FunctionId, std::sync::Arc<Summary>>,
    demanded: im::OrdMap<FunctionId, im::OrdSet<Key>>,
    pub(super) tables: Tables,
    sigma_hole_applications: usize,
    readers: im::OrdMap<Key, im::OrdSet<FunctionId>>,
    pub(super) invalidated: BTreeSet<FunctionId>,
    observed: im::OrdMap<FunctionId, im::OrdSet<Key>>,
    owner_readers: im::OrdMap<FunctionId, im::OrdSet<FunctionId>>,
    observed_owners: im::OrdMap<FunctionId, im::OrdSet<FunctionId>>,
}

impl Store {
    #[cfg(test)]
    pub fn work(&self) -> usize {
        self.tables
            .topology
            .as_ref()
            .map_or(0, |topology| topology.rank.work())
            + self.tables.topology_visits
            + self.tables.retention_visits
            + self.tables.evaluations
            + self.tables.scheduler_work
            + self.tables.substitutions
            + self.tables.hole_applications
            + self.sigma_hole_applications
            + self.mixed.measurements().0
    }

    #[cfg(test)]
    pub fn measurements(&self) -> (usize, usize) {
        let work = self.work();
        let expression_entries = |expr: &Expr| 1 + expr.holes.len() + expr.calls.len();
        // Logical retained entries, including scheduling and reverse indexes.
        // Shared expression storage may be counted through multiple references;
        // this is deliberately not an allocator-byte estimate.
        let mut entries = self.mixed.measurements().1
            + self.local_bodies.len()
            + self.tables.nodes.len()
            + self.tables.graph_keys.len()
            + self.tables.queue.len()
            + self.tables.queued.len()
            + self.tables.dirty.len()
            + self.tables.changed.len()
            + self
                .tables
                .before
                .values()
                .map(expression_entries)
                .sum::<usize>()
            + self.demanded.len()
            + self
                .demanded
                .values()
                .map(|values| values.len())
                .sum::<usize>()
            + self.invalidated.len()
            + self.summaries.len()
            + self.readers.len()
            + self.observed.len()
            + self.owner_readers.len()
            + self.observed_owners.len();
        if let Some(topology) = &self.tables.topology {
            entries += topology.indexes.len()
                + topology.components.len()
                + topology.rank.nodes.len()
                + topology.rank.groups.len()
                + topology.rank.locations.len()
                + topology.members.len()
                + topology.members.iter().map(im::Vector::len).sum::<usize>();
        }
        for node in self.tables.nodes.values() {
            entries += expression_entries(&node.value)
                + expression_entries(&node.equation.own)
                + node.readers.len()
                + node.equation.reads.len();
            for read in &node.equation.reads {
                entries += read
                    .assignment
                    .values()
                    .map(expression_entries)
                    .sum::<usize>();
                if let Some(frame) = &read.frame {
                    entries += frame.current.iter().map(expression_entries).sum::<usize>();
                    for row in &frame.previous {
                        entries += row.iter().map(expression_entries).sum::<usize>();
                    }
                }
            }
        }
        for summary in self.summaries.values() {
            entries += expression_entries(&summary.call) + summary.returns.parameters.len();
            if let Some(expr) = &summary.returns.closed {
                entries += expression_entries(expr);
            }
            for value in summary.returns.values.values() {
                entries += 1;
                value.visit_expressions(|expr| entries += expression_entries(expr));
            }
        }
        entries += self
            .readers
            .values()
            .map(|values| values.len())
            .sum::<usize>()
            + self
                .observed
                .values()
                .map(|values| values.len())
                .sum::<usize>()
            + self
                .owner_readers
                .values()
                .map(|values| values.len())
                .sum::<usize>()
            + self
                .observed_owners
                .values()
                .map(|values| values.len())
                .sum::<usize>();
        (work, entries)
    }

    /// Build the initial condensation over body and demanded-stage identities.
    /// Stage equations depend on their producing body as well as other tables;
    /// bodies observe both table answers and symbolic return shapes.
    pub fn body_order(&mut self, bodies: &[FunctionId], dependencies: &[Vec<usize>]) -> Vec<usize> {
        use super::mixed::Node;
        self.local_bodies = bodies.iter().copied().collect();
        let indexes: BTreeMap<_, _> = bodies.iter().enumerate().map(|(i, &id)| (id, i)).collect();
        for (index, &body) in bodies.iter().enumerate() {
            let mut reads: BTreeSet<_> = dependencies[index]
                .iter()
                .map(|&i| Node::Body(bodies[i]))
                .collect();
            reads.extend(
                self.observed
                    .get(&body)
                    .into_iter()
                    .flatten()
                    .copied()
                    .map(Node::Stage),
            );
            reads.extend(
                self.observed_owners
                    .get(&body)
                    .into_iter()
                    .flatten()
                    .filter(|owner| indexes.contains_key(owner))
                    .copied()
                    .map(Node::Body),
            );
            self.mixed.replace(Node::Body(body), reads);
        }
        for (&key, node) in &self.tables.nodes {
            let mut reads: BTreeSet<_> = node
                .equation
                .reads
                .iter()
                .map(|read| Node::Stage(read.table))
                .collect();
            if indexes.contains_key(&key.owner) {
                reads.insert(Node::Body(key.owner));
            }
            self.mixed.replace(Node::Stage(key), reads);
        }
        let order = self.mixed.ordered_bodies(bodies);
        self.mixed.defer_topology();
        order.into_iter().map(|body| indexes[&body]).collect()
    }

    pub fn update_body_inventory(&mut self, bodies: impl Iterator<Item = FunctionId>) {
        let next: im::OrdSet<_> = bodies.collect();
        for &body in &next {
            if !self.local_bodies.contains(&body) {
                self.mixed
                    .replace(super::mixed::Node::Body(body), BTreeSet::new());
            }
        }
        self.local_bodies = next;
    }

    pub fn replace_body_dependencies(
        &mut self,
        body: FunctionId,
        dependencies: impl Iterator<Item = FunctionId>,
    ) {
        use super::mixed::Node;
        if !self.local_bodies.contains(&body) {
            return;
        }
        let mut reads: BTreeSet<_> = dependencies.map(Node::Body).collect();
        reads.extend(
            self.observed
                .get(&body)
                .into_iter()
                .flatten()
                .copied()
                .map(Node::Stage),
        );
        reads.extend(
            self.observed_owners
                .get(&body)
                .into_iter()
                .flatten()
                .filter(|owner| self.local_bodies.contains(owner))
                .copied()
                .map(Node::Body),
        );
        self.mixed.replace(Node::Body(body), reads);
    }

    /// Installing an edited or imported owner updates every demanded stage.
    /// References discovered by those equations are demanded by the same
    /// queue, so self and mutual references never recursively expand values.
    pub fn install(&mut self, owner: FunctionId, summary: Summary) {
        if self.summaries.get(&owner).map(std::sync::Arc::as_ref) == Some(&summary) {
            return;
        }
        self.summaries.insert(owner, std::sync::Arc::new(summary));
        self.collection_pending = true;
        self.invalidate_owner(owner);
        let keys: Vec<_> = self
            .demanded
            .get(&owner)
            .into_iter()
            .flatten()
            .copied()
            .collect();
        self.construct(keys, true);
    }

    /// Body call-stage updates must not erase independently maintained
    /// symbolic returns or imported stage references.
    pub fn update_call(&mut self, owner: FunctionId, call: Expr) {
        let summary = self.summaries.entry(owner).or_default();
        if summary.call == call {
            return;
        }
        std::sync::Arc::make_mut(summary).call = call;
        self.collection_pending = true;
        self.invalidate_owner(owner);
        let keys = self
            .demanded
            .get(&owner)
            .into_iter()
            .flatten()
            .copied()
            .collect();
        self.construct(keys, true);
    }

    pub fn demand(&mut self, key: Key) {
        self.construct(vec![key], false);
    }

    fn construct(&mut self, keys: Vec<Key>, replace: bool) {
        let mut queue: VecDeque<_> = keys.into_iter().map(|key| (key, replace)).collect();
        let mut equations = Vec::new();
        while let Some((key, replace)) = queue.pop_front() {
            let fresh = self
                .demanded
                .entry(key.owner)
                .or_default()
                .insert(key)
                .is_none();
            if !fresh && !replace {
                continue;
            }
            let equation = self.equation(key);
            for read in &equation.reads {
                queue.push_back((read.table, false));
            }
            if !self.local_bodies.is_empty() {
                use super::mixed::Node;
                let mut reads: BTreeSet<_> = equation
                    .reads
                    .iter()
                    .map(|read| Node::Stage(read.table))
                    .collect();
                if self.local_bodies.contains(&key.owner) {
                    reads.insert(Node::Body(key.owner));
                }
                self.mixed.replace(Node::Stage(key), reads);
            }
            equations.push((key, equation));
        }
        self.collection_pending |= !equations.is_empty();
        self.tables.define_many(equations);
    }

    pub fn read(&mut self, read: &Read) -> Expr {
        self.demand(read.table);
        if !self.coordinated {
            self.tables.solve();
            self.collect_changes();
        }
        let answer = self.tables.answer(read.table);
        self.sigma_hole_applications += answer.holes.len();
        read.apply(&answer)
    }

    /// Register the exact table read by a body, rather than copying the
    /// transitive owner dependency graph into every caller.
    pub fn read_by(&mut self, body: FunctionId, read: &Read) -> Expr {
        let answer = self.read(read);
        self.collection_pending |= self
            .readers
            .entry(read.table)
            .or_default()
            .insert(body)
            .is_none();
        self.observed.entry(body).or_default().insert(read.table);
        answer
    }

    fn collect_changes(&mut self) {
        for key in self.tables.take_changes() {
            self.invalidated
                .extend(self.readers.get(&key).into_iter().flatten().copied());
        }
    }

    pub fn take_invalidated(&mut self) -> BTreeSet<FunctionId> {
        self.tables.solve();
        self.collect_changes();
        std::mem::take(&mut self.invalidated)
    }

    /// Keep reverse edges until a completed body pass replaces its reads.
    /// An unchanged pass therefore neither rebuilds edges nor requests a
    /// whole-store reachability collection.
    pub fn begin_reader(&mut self, body: FunctionId) -> (im::OrdSet<Key>, im::OrdSet<FunctionId>) {
        self.invalidated.remove(&body);
        (
            self.observed.remove(&body).unwrap_or_default(),
            self.observed_owners.remove(&body).unwrap_or_default(),
        )
    }

    pub fn finish_reader(
        &mut self,
        body: FunctionId,
        previous: (im::OrdSet<Key>, im::OrdSet<FunctionId>),
    ) {
        for key in previous.0 {
            if self
                .observed
                .get(&body)
                .is_some_and(|reads| reads.contains(&key))
            {
                continue;
            }
            self.collection_pending = true;
            if let Some(readers) = self.readers.get_mut(&key) {
                readers.remove(&body);
                if readers.is_empty() {
                    self.readers.remove(&key);
                }
            }
        }
        for owner in previous.1 {
            if self
                .observed_owners
                .get(&body)
                .is_some_and(|reads| reads.contains(&owner))
            {
                continue;
            }
            if let Some(readers) = self.owner_readers.get_mut(&owner) {
                readers.remove(&body);
                if readers.is_empty() {
                    self.owner_readers.remove(&owner);
                }
            }
        }
    }

    pub fn forget_reader(&mut self, body: FunctionId) {
        let previous = self.begin_reader(body);
        self.finish_reader(body, previous);
    }

    pub fn observe_owner(&mut self, body: FunctionId, owner: FunctionId) {
        self.owner_readers.entry(owner).or_default().insert(body);
        self.observed_owners.entry(body).or_default().insert(owner);
    }

    pub fn invalidate_owner(&mut self, owner: FunctionId) {
        self.invalidated.extend(
            self.owner_readers
                .get(&owner)
                .into_iter()
                .flatten()
                .copied(),
        );
    }

    /// Close one invocation argument without traversing its future stages.
    #[cfg(test)]
    pub fn close(&mut self, value: &Returns) -> Expr {
        self.close_observed(None, value)
    }

    pub fn close_by(&mut self, body: FunctionId, value: &Returns) -> Expr {
        self.close_observed(Some(body), value)
    }

    fn close_observed(&mut self, reader: Option<FunctionId>, value: &Returns) -> Expr {
        let mut expr = value.closed.clone().unwrap_or_default();
        for &hole in &value.parameters {
            expr.join(&Expr::parameter(hole));
        }
        for element in value.values.values() {
            let read = element.read(&[]);
            let answer = match reader {
                Some(body) => self.read_by(body, &read),
                None => self.read(&read),
            };
            expr.join(&answer);
        }
        if value.unknown {
            expr.bits = expr.bits.join(super::cap_mask(Certainty::Unknown));
        }
        if value.bound {
            expr = expr.through(super::cap_mask(Certainty::Bound));
        }
        expr
    }

    /// Evaluate one invocation through the same owner tables for every
    /// normalized candidate. Closing an argument reads only its call stage.
    /// Symbolic or unknown callees may invoke callbacks passed to them, so
    /// those contributions are bounded and share the body's read tracking.
    pub fn invoke_by(&mut self, body: FunctionId, callee: &Returns, arguments: &[Returns]) -> Expr {
        let arguments: Vec<_> = arguments
            .iter()
            .map(|argument| self.close_observed(Some(body), argument))
            .collect();
        let mut answer = callee.closed.clone().unwrap_or_default();
        for value in callee.values.values() {
            answer.join(&self.read_by(body, &value.read(&arguments)));
        }
        for &hole in &callee.parameters {
            answer.join(&Expr::parameter(hole));
        }
        if callee.unknown {
            answer.bits = answer.bits.join(super::cap_mask(Certainty::Unknown));
        }
        if callee.unknown || !callee.parameters.is_empty() || callee.closed.is_some() {
            for argument in &arguments {
                answer.join(&argument.through(super::cap_mask(Certainty::Bound)));
            }
        }
        if callee.bound {
            answer = answer.through(super::cap_mask(Certainty::Bound));
        }
        answer
    }

    /// Split pass-through values at the Head boundary. Only the remaining
    /// symbolic roots become a residual reference; their environments are
    /// never instantiated here. A forwarded actual retains all its stages.
    #[cfg(test)]
    pub fn result(&mut self, callee: &Value, arguments: &[Returns]) -> Returns {
        self.result_observed(None, callee, arguments)
    }

    #[cfg(test)]
    pub fn result_by(
        &mut self,
        body: FunctionId,
        callee: &Value,
        arguments: &[Returns],
    ) -> Returns {
        self.result_observed(Some(body), callee, arguments)
    }

    /// Return construction for a normalized union uses the same operation
    /// for every known root. Chainless alternatives remain unresolved; they
    /// must not disappear merely because another alternative has a summary.
    pub fn result_union_by(
        &mut self,
        body: FunctionId,
        callee: &Returns,
        arguments: &[Returns],
    ) -> Returns {
        let mut out = Returns {
            bound: callee.bound,
            unknown: callee.unknown || callee.closed.is_some() || !callee.parameters.is_empty(),
            ..Returns::default()
        };
        let closed: Vec<_> = arguments
            .iter()
            .map(|arg| self.close_observed(Some(body), arg))
            .collect();
        for value in callee.values.values() {
            out.join(&self.result_closed(Some(body), value, arguments, &closed));
        }
        out
    }

    #[cfg(test)]
    fn result_observed(
        &mut self,
        reader: Option<FunctionId>,
        callee: &Value,
        arguments: &[Returns],
    ) -> Returns {
        let closed: Vec<_> = arguments
            .iter()
            .map(|arg| self.close_observed(reader, arg))
            .collect();
        self.result_closed(reader, callee, arguments, &closed)
    }

    fn result_closed(
        &mut self,
        reader: Option<FunctionId>,
        callee: &Value,
        arguments: &[Returns],
        closed: &[Expr],
    ) -> Returns {
        if let (Some(body), Value::Head { owner, .. }) = (reader, callee) {
            self.observe_owner(body, *owner);
        }
        let Value::Head {
            owner,
            captures,
            bound,
        } = callee
        else {
            let mut out = Returns::default();
            out.insert(callee.advance(closed));
            return out;
        };
        let Some(summary) = self.summaries.get(owner) else {
            return Returns {
                unknown: true,
                ..Returns::default()
            };
        };
        let returned = &summary.returns;
        let mut out = Returns {
            closed: returned.closed.clone(),
            unknown: returned.unknown,
            bound: *bound || returned.bound,
            ..Returns::default()
        };
        for &hole in &returned.parameters {
            match hole {
                Hole::Param(index) => match arguments.get(index as usize) {
                    Some(actual) => out.join(actual),
                    None => out.unknown = true,
                },
                Hole::Capture(_) => match captures.get(&hole) {
                    Some(expr) => {
                        out.closed.get_or_insert_with(Expr::default).join(expr);
                    }
                    None => out.unknown = true,
                },
                Hole::Slot { .. } | Hole::External(..) => {
                    out.parameters.insert(hole);
                }
            }
        }
        if !returned.values.is_empty() {
            out.insert(callee.residual_result(closed, returned.bound));
        }
        out
    }

    fn equation(&self, key: Key) -> Equation {
        let Some(summary) = self.summaries.get(&key.owner) else {
            return Equation {
                own: Expr {
                    bits: super::cap_mask(Certainty::Unknown),
                    ..Expr::default()
                },
                reads: vec![],
            };
        };
        if key.level == 0 {
            assert!(!key.residual, "residual stages start at one");
            return Equation {
                own: summary.call.clone(),
                reads: vec![],
            };
        }
        let returns = &summary.returns;
        let cap = if returns.bound {
            Certainty::Bound
        } else {
            Certainty::Proven
        };
        let mut equation = Equation::default();
        if !key.residual {
            if key.level == 1 {
                if let Some(expr) = &returns.closed {
                    equation.own.join(expr);
                }
                for &hole in &returns.parameters {
                    equation.own.join(&Expr::parameter(hole));
                }
            } else {
                equation.own.chainless = !returns.parameters.is_empty() || returns.closed.is_some();
            }
            if returns.unknown {
                equation.own.bits = equation.own.bits.join(super::cap_mask(Certainty::Unknown));
            }
        }
        equation.own = equation.own.through(super::cap_mask(cap));
        if !key.residual {
            // The full table adds only pass-through components. Its shared
            // residual is the same node read by Sub values at every caller.
            equation.reads.push(Read {
                table: Key {
                    residual: true,
                    ..key
                },
                assignment: BTreeMap::new(),
                frame: None,
                rename: Renaming::default(),
                cap: Certainty::Proven,
            });
            return equation;
        }
        for value in returns.values.values() {
            let mut read = stage_read(value, key.level);
            if returns.bound {
                read.cap = Certainty::Bound;
            }
            equation.reads.push(read);
        }
        equation
    }

    /// Drop abandoned demand cycles after the final body reads have been
    /// registered. Published expressions are roots even if no local body
    /// currently invokes them; importers must still receive their provenance.
    pub fn collect_unused_tables(&mut self) {
        self.mixed.commit_dependencies();
        if !std::mem::take(&mut self.collection_pending) {
            self.mixed.accept();
            return;
        }
        self.tables.solve();
        self.collect_changes();
        let mut roots: BTreeSet<_> = self.readers.keys().copied().collect();
        let mut visits = self.readers.len() + self.summaries.len();
        let mut add_expression = |expression: &Expr| {
            visits += 1 + expression.calls.len();
            roots.extend(
                expression
                    .calls
                    .keys()
                    .filter_map(|id| self.tables.graph_keys.get(id))
                    .copied(),
            );
        };
        for summary in self.summaries.values() {
            add_expression(&summary.call);
            if let Some(expression) = &summary.returns.closed {
                add_expression(expression);
            }
            for value in summary.returns.values.values() {
                value.visit_expressions(&mut add_expression);
            }
        }
        self.tables.retention_visits += visits;
        for key in self.tables.retain_reachable(roots) {
            self.mixed.remove_stage(key);
            if let Some(keys) = self.demanded.get_mut(&key.owner) {
                keys.remove(&key);
                if keys.is_empty() {
                    self.demanded.remove(&key.owner);
                }
            }
        }
        self.mixed.accept();
    }

    pub fn graph_expressions(&self) -> BTreeMap<FunctionId, Expr> {
        let mut graph: BTreeMap<_, _> = self
            .tables
            .graph_keys
            .keys()
            .filter_map(|&id| self.tables.graph_expression(id).map(|expr| (id, expr)))
            .collect();
        for (&id, summary) in &self.summaries {
            if id.synthetic_kind() == crate::qualified_name::SyntheticKind::Judgment {
                graph.insert(id, summary.call.clone());
            }
        }
        graph
    }

    /// A closed symbolic export includes the reachable owner records once,
    /// retaining all stages and recursive links. No caller's assignment is
    /// expanded and no stage-depth threshold is involved.
    pub fn export(&self, owner: FunctionId) -> BTreeMap<FunctionId, Summary> {
        let mut out = BTreeMap::new();
        let mut queue = vec![owner];
        while let Some(id) = queue.pop() {
            if out.contains_key(&id) {
                continue;
            }
            let summary = self
                .summaries
                .get(&id)
                .map(|summary| summary.as_ref().clone())
                .or_else(|| {
                    self.tables.graph_expression(id).map(|call| Summary {
                        call,
                        ..Summary::default()
                    })
                });
            let Some(summary) = summary else {
                continue;
            };
            let mut dependencies = BTreeSet::new();
            dependencies.extend(summary.call.calls.keys().copied());
            if let Some(expr) = &summary.returns.closed {
                dependencies.extend(expr.calls.keys().copied());
            }
            for value in summary.returns.values.values() {
                value.dependencies(&mut dependencies);
            }
            queue.extend(dependencies);
            out.insert(id, summary);
        }
        out
    }

    /// Replace records owned by one imported unit. The caller supplies its
    /// previous inventory so shared or locally owned records are untouched.
    /// Missing owners become unresolved and invalidate both stage and shape
    /// readers instead of leaving a stale effect answer in the store.
    pub fn replace_import(
        &mut self,
        previous: &BTreeSet<FunctionId>,
        records: BTreeMap<FunctionId, Summary>,
    ) {
        let removed: Vec<_> = previous
            .iter()
            .filter(|id| !records.contains_key(id))
            .copied()
            .collect();
        let mut changed = Vec::new();
        for owner in removed {
            if self.summaries.remove(&owner).is_some() {
                self.collection_pending = true;
                self.invalidate_owner(owner);
                changed.extend(self.demanded.get(&owner).into_iter().flatten().copied());
            }
        }
        for (owner, summary) in records {
            if self.summaries.get(&owner).map(std::sync::Arc::as_ref) != Some(&summary) {
                self.summaries.insert(owner, std::sync::Arc::new(summary));
                self.collection_pending = true;
                self.invalidate_owner(owner);
                changed.extend(self.demanded.get(&owner).into_iter().flatten().copied());
            }
        }
        self.construct(changed, true);
    }

    /// Shared exports can overlap in owner records. Compare borrowed records
    /// before cloning, and publish each changed owner once per import batch.
    pub fn import_shared<'a>(
        &mut self,
        exports: impl IntoIterator<Item = &'a BTreeMap<FunctionId, Summary>>,
    ) {
        let mut changed = BTreeMap::new();
        for records in exports {
            for (&owner, summary) in records {
                if changed
                    .get(&owner)
                    .or_else(|| self.summaries.get(&owner).map(std::sync::Arc::as_ref))
                    != Some(summary)
                {
                    changed.insert(owner, summary.clone());
                }
            }
        }
        self.replace_import(&BTreeSet::new(), changed);
    }

    #[cfg(test)]
    pub fn import(&mut self, records: BTreeMap<FunctionId, Summary>) {
        self.replace_import(&BTreeSet::new(), records);
    }
}

fn stage_read(value: &Value, level: usize) -> Read {
    let (table, assignment, frame, rename, bound) = match value {
        Value::Head {
            owner,
            captures,
            bound,
        } => (
            Key {
                owner: *owner,
                level: level - 1,
                residual: false,
            },
            captures.iter().map(|(&h, e)| (h, e.clone())).collect(),
            None,
            Renaming {
                parameters_at: Some(1),
                slot_shift: 1,
            },
            *bound,
        ),
        Value::Sub {
            owner,
            sigma,
            offset,
            extension,
            bound,
        } => (
            Key {
                owner: *owner,
                level: offset + level,
                residual: true,
            },
            sigma.iter().map(|(&h, e)| (h, e.clone())).collect(),
            Some(FrameBinding {
                previous: extension.clone(),
                first: 1,
                current_level: usize::MAX,
                current: [].into(),
            }),
            Renaming {
                parameters_at: None,
                slot_shift: -(*offset as isize),
            },
            *bound,
        ),
        Value::View {
            owner,
            offset,
            frame,
            captures,
            bound,
        } => (
            Key {
                owner: *owner,
                level: offset + level - 1,
                residual: false,
            },
            captures.iter().map(|(&h, e)| (h, e.clone())).collect(),
            Some(FrameBinding {
                previous: frame.clone(),
                first: 0,
                current_level: usize::MAX,
                current: [].into(),
            }),
            Renaming {
                parameters_at: Some(1),
                slot_shift: 1 - *offset as isize,
            },
            *bound,
        ),
    };
    Read {
        table,
        assignment,
        frame,
        rename,
        cap: if bound {
            Certainty::Bound
        } else {
            Certainty::Proven
        },
    }
}

#[cfg(test)]
mod tests {
    use super::super::Judged;
    use super::super::values::{Assignment, Frame};
    use super::*;

    fn head(owner: FunctionId) -> Value {
        Value::Head {
            owner,
            captures: Assignment::new(),
            bound: false,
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
    fn key(owner: FunctionId, level: usize, residual: bool) -> Key {
        Key {
            owner,
            level,
            residual,
        }
    }

    #[test]
    fn table_collection_keeps_published_provenance_and_releases_abandoned_demands() {
        let owner = FunctionId::free("collected_owner");
        let reader = FunctionId::free("collected_reader");
        let publisher = FunctionId::free("collected_publisher");
        let target = FunctionId::free("collected_target");
        let mut store = Store::default();
        store.install(
            owner,
            Summary {
                call: Expr {
                    calls: BTreeMap::from([(target, super::super::cap_mask(Certainty::Proven))]),
                    ..Expr::default()
                },
                ..Summary::default()
            },
        );
        let read = head(owner).read(&[]);
        let expression = store.read_by(reader, &read);
        store.install(
            publisher,
            Summary {
                returns: Returns {
                    closed: Some(expression),
                    ..Returns::default()
                },
                ..Summary::default()
            },
        );
        store.forget_reader(reader);
        store.collect_unused_tables();
        assert!(store.tables.nodes.contains_key(&read.table));
        assert!(
            store
                .export(publisher)
                .contains_key(&read.table.graph_node())
        );
        store.install(publisher, Summary::default());
        store.collect_unused_tables();
        assert!(store.tables.nodes.is_empty());
        assert!(store.tables.graph_keys.is_empty());
        assert!(store.demanded.is_empty());
        let answer = store.read_by(reader, &read);
        assert!(!answer.calls.is_empty());
        store.collect_unused_tables();
        assert!(store.tables.nodes.contains_key(&read.table));
    }

    #[test]
    fn overlapping_imports_publish_each_owner_once_and_preserve_cached_reads() {
        let owner = FunctionId::free("overlapping_owner");
        let user = FunctionId::free("overlapping_user");
        let records = BTreeMap::from([(
            owner,
            Summary {
                call: io(),
                ..Summary::default()
            },
        )]);
        let mut store = Store::default();
        store.import_shared(std::iter::repeat_n(&records, 512));
        let read = head(owner).read(&[]);
        assert_eq!(store.read_by(user, &read).bits.proven, 64);
        store.take_invalidated();
        store.collect_unused_tables();
        let before = store.measurements();
        store.import_shared(std::iter::repeat_n(&records, 512));
        assert!(store.take_invalidated().is_empty());
        store.collect_unused_tables();
        assert_eq!(store.measurements(), before);
        let edited = BTreeMap::from([(owner, Summary::default())]);
        store.import_shared([&records, &edited]);
        assert_eq!(store.take_invalidated(), BTreeSet::from([user]));
        assert_eq!(store.read_by(user, &read).bits.may(), 0);
    }

    #[test]
    fn shared_reader_fanout_keeps_candidate_removal_local() {
        for count in [8, 32, 128, 512] {
            let owner = FunctionId::free("shared_fanout_owner");
            let read = head(owner).read(&[]);
            let mut accepted = Store::default();
            accepted.install(owner, Summary::default());
            let readers: Vec<_> = (0..count)
                .map(|i| FunctionId::free(format!("shared_reader_{i}")))
                .collect();
            for &reader in &readers {
                accepted.read_by(reader, &read);
            }
            accepted.take_invalidated();
            let mut candidate = accepted.clone();
            candidate.forget_reader(readers[0]);
            candidate.install(
                owner,
                Summary {
                    call: io(),
                    ..Summary::default()
                },
            );
            assert_eq!(
                candidate.take_invalidated(),
                readers[1..].iter().copied().collect()
            );
            assert!(accepted.take_invalidated().is_empty());
            accepted.install(
                owner,
                Summary {
                    call: io(),
                    ..Summary::default()
                },
            );
            assert_eq!(
                accepted.take_invalidated(),
                readers.iter().copied().collect()
            );
        }
    }

    #[test]
    fn candidate_store_preserves_accepted_answers_and_reader_indexes() {
        let owner = FunctionId::free("candidate_store_owner");
        let user = FunctionId::free("candidate_store_reader");
        let read = head(owner).read(&[]);
        let mut accepted = Store::default();
        accepted.install(
            owner,
            Summary {
                call: io(),
                ..Summary::default()
            },
        );
        assert_eq!(accepted.read_by(user, &read).bits.proven, 64);
        accepted.take_invalidated();
        let mut candidate = accepted.clone();
        candidate.install(owner, Summary::default());
        assert_eq!(candidate.take_invalidated(), BTreeSet::from([user]));
        assert_eq!(candidate.read_by(user, &read).bits.may(), 0);
        assert_eq!(accepted.read_by(user, &read).bits.proven, 64);
        assert!(accepted.take_invalidated().is_empty());
        candidate.forget_reader(user);
        candidate.collect_unused_tables();
        assert!(candidate.tables.nodes.is_empty());
        assert!(accepted.readers[&read.table].contains(&user));
        accepted.install(owner, Summary::default());
        assert_eq!(accepted.take_invalidated(), BTreeSet::from([user]));
        assert_eq!(accepted.read_by(user, &read).bits.may(), 0);
    }

    #[test]
    fn unchanged_publication_does_not_rescan_retained_tables() {
        let owner = FunctionId::free("stable_publication_owner");
        let reader = FunctionId::free("stable_publication_reader");
        let mut store = Store::default();
        store.install(
            owner,
            Summary {
                call: io(),
                ..Summary::default()
            },
        );
        let read = head(owner).read(&[]);
        store.read_by(reader, &read);
        store.collect_unused_tables();
        let work = store.tables.retention_visits;
        for _ in 0..512 {
            store.read_by(reader, &read);
            store.collect_unused_tables();
        }
        assert_eq!(store.tables.retention_visits, work);
        store.forget_reader(reader);
        store.collect_unused_tables();
        assert!(store.tables.nodes.is_empty());
        assert!(store.tables.retention_visits > work);
    }

    #[test]
    fn repeated_import_removal_releases_table_and_owner_state() {
        let reader = FunctionId::free("removal_reader");
        let mut store = Store::default();
        for iteration in 0..512 {
            let owner = FunctionId::free(format!("removal_owner_{iteration}"));
            store.import(BTreeMap::from([(
                owner,
                Summary {
                    call: io(),
                    ..Summary::default()
                },
            )]));
            assert_eq!(
                store.read_by(reader, &head(owner).read(&[])).bits.proven,
                64
            );
            store.forget_reader(reader);
            store.replace_import(&BTreeSet::from([owner]), BTreeMap::new());
            store.collect_unused_tables();
            assert!(store.summaries.is_empty());
            assert!(store.demanded.is_empty());
            assert!(store.tables.nodes.is_empty());
            assert!(store.tables.graph_keys.is_empty());
            assert!(store.readers.is_empty());
            assert!(store.observed.is_empty());
            assert!(store.take_invalidated().is_empty());
            assert_eq!(store.measurements().1, 0, "iteration={iteration}");
        }
    }

    #[test]
    fn retained_measurements_include_demand_and_pending_state() {
        let mut store = Store::default();
        let owner = FunctionId::free("retained_measurement_owner");
        let stage = Key {
            owner,
            level: 0,
            residual: false,
        };
        let baseline = store.measurements().1;
        store.demanded.entry(owner).or_default().insert(stage);
        assert_eq!(store.measurements().1, baseline + 2);
        store.invalidated.insert(owner);
        store.tables.queue.push_back(stage);
        store.tables.queued.insert(stage);
        store.tables.dirty.insert(stage);
        store.tables.changed.insert(stage);
        store.tables.before.insert(stage, Expr::default());
        assert_eq!(store.measurements().1, baseline + 8);
        store.tables.before.clear();
        store.tables.changed.clear();
        store.tables.dirty.clear();
        store.tables.queued.clear();
        store.tables.queue.clear();
        store.invalidated.clear();
        store.demanded.clear();
        assert_eq!(store.measurements().1, baseline);
    }

    #[test]
    fn demanded_recursive_export_preserves_caller_isolation_and_edits() {
        let relay = FunctionId::free("relay");
        let lambda = FunctionId::free("lambda");
        let mut store = Store::default();
        store.install(
            lambda,
            Summary {
                call: Expr::parameter(Hole::Capture(0)),
                ..Summary::default()
            },
        );
        let mut returns = Returns {
            bound: true,
            ..Returns::default()
        };
        returns.insert(Value::Head {
            owner: lambda,
            captures: Assignment::from_iter([(Hole::Capture(0), Expr::parameter(Hole::Param(0)))]),
            bound: false,
        });
        returns.insert(Value::Sub {
            owner: relay,
            offset: 0,
            extension: Frame::new(),
            bound: false,
            sigma: Assignment::from_iter([
                (Hole::Param(0), Expr::parameter(Hole::Param(1))),
                (Hole::Param(1), Expr::parameter(Hole::Param(0))),
            ]),
        });
        store.install(
            relay,
            Summary {
                returns,
                ..Summary::default()
            },
        );
        let pure = head(relay)
            .residual_result(&[Expr::default(), Expr::default()], true)
            .read(&[]);
        let loud = head(relay)
            .residual_result(&[Expr::default(), io()], true)
            .read(&[]);
        assert_eq!(store.read(&pure).bits.may(), 0);
        assert_eq!(store.read(&loud).bits.bound, 64);
        assert_eq!(
            store
                .demanded
                .values()
                .map(|values| values.len())
                .sum::<usize>(),
            2
        );
        let mut imported = Store::default();
        imported.import(store.export(relay));
        assert_eq!(imported.read(&pure), store.read(&pure));
        assert_eq!(imported.read(&loud), store.read(&loud));
        // Editing a captured closure invalidates the recursive return table
        // even though the returning owner's symbolic record is unchanged.
        store.install(
            lambda,
            Summary {
                call: io(),
                ..Summary::default()
            },
        );
        imported.import(store.export(relay));
        assert_eq!(imported.read(&pure).bits.bound, 64);
        store.install(lambda, Summary::default());
        imported.import(store.export(relay));
        assert_eq!(imported.read(&pure).bits.may(), 0);
        assert_eq!(imported.read(&loud).bits.may(), 0);
    }

    #[test]
    fn full_return_and_residual_use_distinct_pass_through_components() {
        let owner = FunctionId::free("pick");
        let mut store = Store::default();
        store.install(
            owner,
            Summary {
                returns: Returns {
                    parameters: BTreeSet::from([Hole::Param(0)]),
                    closed: Some(Expr::default()),
                    ..Returns::default()
                },
                ..Summary::default()
            },
        );
        store.demand(key(owner, 2, false));
        store.demand(key(owner, 2, true));
        store.tables.solve();
        assert!(store.tables.get(key(owner, 2, false)).unwrap().chainless);
        assert!(!store.tables.get(key(owner, 2, true)).unwrap().chainless);
        let read = head(owner).residual_result(&[io()], false).read(&[]);
        assert_eq!(store.read(&read).bits.may(), 0);
    }

    #[test]
    fn nested_heads_rename_slots_once_without_rewriting_frames() {
        let owner = FunctionId::free("outer");
        let middle = FunctionId::free("middle");
        let inner = FunctionId::free("inner");
        let mut store = Store::default();
        store.install(
            inner,
            Summary {
                call: Expr::parameter(Hole::Param(0)),
                ..Summary::default()
            },
        );
        for (id, child) in [(middle, inner), (owner, middle)] {
            let mut returns = Returns::default();
            returns.insert(head(child));
            store.install(
                id,
                Summary {
                    returns,
                    ..Summary::default()
                },
            );
        }
        let first = head(owner).residual_result(&[], false);
        assert_eq!(store.read(&first.read(&[io()])).bits.may(), 0);
        let second = first.advance(&[Expr::default()]);
        assert_eq!(store.read(&second.read(&[io()])).bits.proven, 64);
        assert_eq!(store.read(&second.read(&[Expr::default()])).bits.may(), 0);
    }

    #[test]
    fn unchanged_demanded_call_does_not_recompute_on_return_edit() {
        let owner = FunctionId::free("changed_return");
        let mut store = Store::default();
        store.install(
            owner,
            Summary {
                call: io(),
                ..Summary::default()
            },
        );
        let read = head(owner).read(&[]);
        assert_eq!(store.read(&read).bits.proven, 64);
        let before = store.tables.evaluations;
        store.install(
            owner,
            Summary {
                call: io(),
                returns: Returns {
                    unknown: true,
                    ..Returns::default()
                },
            },
        );
        assert_eq!(store.read(&read).bits.proven, 64);
        assert_eq!(store.tables.evaluations, before);
    }

    #[test]
    fn lexical_view_reads_current_and_previous_arguments() {
        let owner = FunctionId::free("sequence");
        let leaf = FunctionId::free("sequence_leaf");
        let mut store = Store::default();
        store.install(
            leaf,
            Summary {
                call: Expr::parameter(Hole::Capture(0)),
                ..Summary::default()
            },
        );
        let mut returns = Returns::default();
        returns.insert(Value::Head {
            owner: leaf,
            bound: false,
            captures: Assignment::from_iter([(Hole::Capture(0), Expr::parameter(Hole::Param(0)))]),
        });
        store.install(
            owner,
            Summary {
                call: Expr::parameter(Hole::Param(0)),
                returns,
            },
        );
        let view = Value::View {
            owner,
            offset: 0,
            frame: Frame::new(),
            captures: Assignment::new(),
            bound: false,
        };
        assert_eq!(store.read(&view.read(&[io()])).bits.proven, 64);
        assert_eq!(store.read(&view.read(&[Expr::default()])).bits.may(), 0);
        let advanced = view.advance(&[io()]);
        assert_eq!(
            store.read(&advanced.read(&[Expr::default()])).bits.proven,
            64
        );
        let missing = view.advance(&[]);
        assert_eq!(
            store.read(&missing.read(&[])).bits.unknown,
            super::super::Judged::BITS
        );
    }

    #[test]
    fn lexical_view_preserves_captured_effects_across_advancement() {
        let owner = FunctionId::free("captured_sequence");
        let leaf = FunctionId::free("captured_sequence_leaf");
        let mut store = Store::default();
        store.install(
            leaf,
            Summary {
                call: Expr::parameter(Hole::Capture(0)),
                ..Summary::default()
            },
        );
        let mut returns = Returns::default();
        returns.insert(Value::Head {
            owner: leaf,
            bound: false,
            captures: Assignment::from_iter([(
                Hole::Capture(0),
                Expr::parameter(Hole::Capture(0)),
            )]),
        });
        store.install(
            owner,
            Summary {
                call: Expr::parameter(Hole::Capture(0)),
                returns,
            },
        );
        for effect in [Expr::default(), io()] {
            let view = Value::View {
                owner,
                offset: 0,
                frame: Frame::new(),
                captures: Assignment::from_iter([(Hole::Capture(0), effect.clone())]),
                bound: false,
            };
            assert_eq!(store.read(&view.read(&[])).bits, effect.bits);
            assert_eq!(store.read(&view.advance(&[]).read(&[])).bits, effect.bits);
        }
    }

    #[test]
    fn head_results_preserve_forwarded_stages_and_split_residuals() {
        let pick = FunctionId::free("split_pick");
        let pure = FunctionId::free("split_pure");
        let loud = FunctionId::free("split_loud");
        let mut store = Store::default();
        store.install(pure, Summary::default());
        store.install(
            loud,
            Summary {
                call: io(),
                ..Summary::default()
            },
        );
        let mut returned = Returns {
            parameters: BTreeSet::from([Hole::Param(0)]),
            bound: true,
            ..Returns::default()
        };
        returned.insert(head(pure));
        store.install(
            pick,
            Summary {
                returns: returned,
                ..Summary::default()
            },
        );
        for (target, expected) in [(pure, 0), (loud, 64)] {
            let mut argument = Returns::default();
            argument.insert(head(target));
            let result = store.result(&head(pick), &[argument]);
            assert_eq!(result.values.len(), 2);
            assert!(result.values.contains_key(&Root::Head(target)));
            assert!(result.values.contains_key(&Root::Sub(pick, 0)));
            assert!(result.bound);
            assert_eq!(store.close(&result).bits.bound, expected);
        }
    }

    #[test]
    fn body_readers_observe_nested_stage_edits_and_drop_removed_reads() {
        let factory = FunctionId::free("observed_factory");
        let leaf = FunctionId::free("observed_leaf");
        let user = FunctionId::free("observed_user");
        let mut store = Store::default();
        store.install(leaf, Summary::default());
        let mut returns = Returns::default();
        returns.insert(head(leaf));
        store.install(
            factory,
            Summary {
                returns,
                ..Summary::default()
            },
        );
        let read = head(factory).residual_result(&[], false).read(&[]);
        assert_eq!(store.read_by(user, &read).bits.may(), 0);
        assert!(store.take_invalidated().is_empty());
        store.collect_unused_tables();
        let accepted = store.clone();
        let visits = store.tables.retention_visits;
        let previous = store.begin_reader(user);
        assert_eq!(store.read_by(user, &read).bits.may(), 0);
        store.finish_reader(user, previous);
        assert!(
            !store.collection_pending,
            "unchanged reads do not request collection"
        );
        store.collect_unused_tables();
        assert_eq!(store.tables.retention_visits, visits);
        assert_eq!(store.readers, accepted.readers);
        assert_eq!(store.observed, accepted.observed);
        store.install(
            leaf,
            Summary {
                call: io(),
                ..Summary::default()
            },
        );
        assert_eq!(store.take_invalidated(), BTreeSet::from([user]));
        assert_eq!(store.read_by(user, &read).bits.proven, 64);
        store.install(leaf, Summary::default());
        assert_eq!(store.take_invalidated(), BTreeSet::from([user]));
        assert_eq!(store.read_by(user, &read).bits.may(), 0);
        store.forget_reader(user);
        store.install(
            leaf,
            Summary {
                call: io(),
                ..Summary::default()
            },
        );
        assert!(store.take_invalidated().is_empty());
    }

    #[test]
    fn result_reads_observe_arguments_and_symbolic_return_shape() {
        let factory = FunctionId::free("observed_result_factory");
        let callback = FunctionId::free("observed_result_callback");
        let user = FunctionId::free("observed_result_user");
        let mut store = Store::default();
        store.install(factory, Summary::default());
        store.install(callback, Summary::default());
        let mut argument = Returns::default();
        argument.insert(head(callback));
        store.result_by(user, &head(factory), &[argument.clone()]);
        assert!(store.take_invalidated().is_empty());
        store.install(
            callback,
            Summary {
                call: io(),
                ..Summary::default()
            },
        );
        assert_eq!(store.take_invalidated(), BTreeSet::from([user]));
        store.result_by(user, &head(factory), &[argument]);
        // Both call tables stay pure; only the returned symbolic shape changes.
        store.install(
            factory,
            Summary {
                returns: Returns {
                    parameters: BTreeSet::from([Hole::Param(0)]),
                    ..Returns::default()
                },
                ..Summary::default()
            },
        );
        assert_eq!(store.take_invalidated(), BTreeSet::from([user]));
        store.forget_reader(user);
        store.install(factory, Summary::default());
        store.install(callback, Summary::default());
        assert!(store.take_invalidated().is_empty());
    }

    #[test]
    fn shared_invocation_binds_actuals_and_tracks_callback_reads() {
        let apply = FunctionId::free("invoke_apply");
        let callback = FunctionId::free("invoke_callback");
        let user = FunctionId::free("invoke_user");
        let mut store = Store::default();
        store.install(
            apply,
            Summary {
                call: Expr::parameter(Hole::Param(0)),
                ..Summary::default()
            },
        );
        store.install(callback, Summary::default());
        let mut callee = Returns::default();
        callee.insert(head(apply));
        let mut actual = Returns::default();
        actual.insert(head(callback));
        assert_eq!(
            store.invoke_by(user, &callee, &[actual.clone()]).bits.may(),
            0
        );
        store.install(
            callback,
            Summary {
                call: io(),
                ..Summary::default()
            },
        );
        assert_eq!(store.take_invalidated(), BTreeSet::from([user]));
        assert_eq!(
            store
                .invoke_by(user, &callee, &[actual.clone()])
                .bits
                .proven,
            64
        );
        callee.bound = true;
        assert_eq!(
            store.invoke_by(user, &callee, &[actual.clone()]).bits.bound,
            64
        );
        let symbolic = Returns {
            parameters: BTreeSet::from([Hole::Param(1)]),
            ..Returns::default()
        };
        let answer = store.invoke_by(user, &symbolic, &[actual.clone()]);
        assert!(answer.holes.contains_key(&Hole::Param(1)));
        assert_eq!(answer.bits.bound, 64);
        let unknown = Returns {
            unknown: true,
            ..Returns::default()
        };
        assert_eq!(
            store.invoke_by(user, &unknown, &[actual]).bits.may(),
            super::super::Judged::BITS
        );
    }

    #[test]
    fn union_results_keep_known_roots_and_chainless_alternatives() {
        let first = FunctionId::free("union_first");
        let second = FunctionId::free("union_second");
        let pure = FunctionId::free("union_pure");
        let loud = FunctionId::free("union_loud");
        let user = FunctionId::free("union_user");
        let mut store = Store::default();
        store.install(pure, Summary::default());
        store.install(
            loud,
            Summary {
                call: io(),
                ..Summary::default()
            },
        );
        for (factory, target) in [(first, pure), (second, loud)] {
            let mut returned = Returns::default();
            returned.insert(head(target));
            store.install(
                factory,
                Summary {
                    returns: returned,
                    ..Summary::default()
                },
            );
        }
        let mut callee = Returns {
            bound: true,
            ..Returns::default()
        };
        callee.insert(head(first));
        callee.insert(head(second));
        let result = store.result_union_by(user, &callee, &[]);
        assert_eq!(result.values.len(), 2);
        assert!(!result.unknown);
        assert_eq!(store.invoke_by(user, &result, &[]).bits.bound, 64);
        callee.parameters.insert(Hole::Param(0));
        let unresolved = store.result_union_by(user, &callee, &[]);
        assert!(unresolved.unknown);
        assert_eq!(unresolved.values.len(), 2);
        assert_eq!(
            store.invoke_by(user, &unresolved, &[]).bits.may(),
            super::super::Judged::BITS
        );
    }

    #[test]
    fn symbolic_export_includes_captured_and_frame_callable_dependencies() {
        let owner = FunctionId::free("export_owner");
        let target = FunctionId::free("export_target");
        let captured = FunctionId::free("export_captured");
        let framed = FunctionId::free("export_framed");
        let direct = FunctionId::free("export_direct");
        let closed = FunctionId::free("export_closed");
        let call = |id| Expr {
            calls: BTreeMap::from([(id, super::super::cap_mask(Certainty::Proven))]),
            ..Expr::default()
        };
        let mut store = Store::default();
        for id in [target, captured, framed, direct, closed] {
            store.install(
                id,
                Summary {
                    call: io(),
                    ..Summary::default()
                },
            );
        }
        let mut returns = Returns {
            closed: Some(call(closed)),
            ..Returns::default()
        };
        let mut frame = Frame::new();
        frame.push_back(vec![call(framed)].into());
        returns.insert(Value::View {
            owner: target,
            offset: 1,
            frame,
            captures: Assignment::from_iter([(Hole::Capture(0), call(captured))]),
            bound: false,
        });
        store.install(
            owner,
            Summary {
                call: call(direct),
                returns,
            },
        );
        let exported = store.export(owner);
        assert_eq!(
            exported.keys().copied().collect::<BTreeSet<_>>(),
            BTreeSet::from([owner, target, captured, framed, direct, closed])
        );
        let mut imported = Store::default();
        imported.import(exported);
        for id in [target, captured, framed, direct, closed] {
            assert_eq!(imported.read(&head(id).read(&[])).bits.proven, 64);
        }
    }

    #[test]
    fn import_replacement_invalidates_removed_owners_without_touching_local_records() {
        let remote = FunctionId::free("removed_remote");
        let local = FunctionId::free("retained_local");
        let user = FunctionId::free("import_reader");
        let mut store = Store::default();
        store.install(
            local,
            Summary {
                call: io(),
                ..Summary::default()
            },
        );
        store.import(BTreeMap::from([(remote, Summary::default())]));
        let read = head(remote).read(&[]);
        assert_eq!(store.read_by(user, &read).bits.may(), 0);
        store.replace_import(&BTreeSet::from([remote]), BTreeMap::new());
        assert_eq!(store.take_invalidated(), BTreeSet::from([user]));
        assert_eq!(
            store.read_by(user, &read).bits.unknown,
            super::super::Judged::BITS
        );
        assert_eq!(store.read(&head(local).read(&[])).bits.proven, 64);
        store.import(BTreeMap::from([(remote, Summary::default())]));
        assert_eq!(store.take_invalidated(), BTreeSet::from([user]));
        assert_eq!(store.read_by(user, &read).bits.may(), 0);
    }

    #[test]
    fn pure_chainless_presence_survives_join_and_export() {
        let owner = FunctionId::free("pure_chainless");
        let mut returns = Returns::default();
        returns.join(&Returns {
            closed: Some(Expr::default()),
            ..Returns::default()
        });
        assert_eq!(returns.closed, Some(Expr::default()));
        let mut store = Store::default();
        store.install(
            owner,
            Summary {
                returns,
                ..Summary::default()
            },
        );
        let mut imported = Store::default();
        imported.import(store.export(owner));
        imported.demand(key(owner, 2, false));
        imported.demand(key(owner, 2, true));
        imported.tables.solve();
        assert!(imported.tables.get(key(owner, 2, false)).unwrap().chainless);
        assert!(!imported.tables.get(key(owner, 2, true)).unwrap().chainless);
    }

    fn capture_composition(n: usize) {
        let factory = FunctionId::free("capture_factory");
        let leaf = FunctionId::free("capture_leaf");
        let mut leaf_call = Expr::default();
        let mut joined = Expr::default();
        for p in 0..n {
            leaf_call.join(&Expr::parameter(Hole::Capture(p as u32)));
            joined.join(&Expr::parameter(Hole::Param(p as u32)));
        }
        let captures = (0..n)
            .map(|e| (Hole::Capture(e as u32), joined.clone()))
            .collect();
        let mut returns = Returns::default();
        returns.insert(Value::Head {
            owner: leaf,
            captures,
            bound: false,
        });
        let mut store = Store::default();
        store.install(
            leaf,
            Summary {
                call: leaf_call,
                ..Summary::default()
            },
        );
        store.install(
            factory,
            Summary {
                returns,
                ..Summary::default()
            },
        );
        let pure_args = vec![Expr::default(); n];
        let mut loud_args = pure_args.clone();
        loud_args[n - 1] = io();
        for k in 0..n {
            let args = if k % 2 == 0 { &pure_args } else { &loud_args };
            let returned = head(factory).residual_result(args, false);
            assert_eq!(
                store.read(&returned.read(&[])).bits.may(),
                if k % 2 == 0 { 0 } else { 64 }
            );
        }
        assert_eq!(
            store
                .demanded
                .values()
                .map(|values| values.len())
                .sum::<usize>(),
            2
        );
        assert!(store.tables.evaluations <= 4);
        assert!(store.tables.hole_applications <= 2 * n);
        assert_eq!(store.sigma_hole_applications, n * n);
        let retained_answer_holes: usize = store
            .tables
            .nodes
            .values()
            .map(|node| node.value.holes.len())
            .sum();
        assert_eq!(retained_answer_holes, 2 * n);
        eprintln!(
            "capcompose n={n} input_capture_holes={} table_evaluations={} table_hole_applications={} sigma_hole_applications={} retained_answer_holes={retained_answer_holes}",
            n * n,
            store.tables.evaluations,
            store.tables.hole_applications,
            store.sigma_hole_applications
        );
    }

    #[test]
    fn capture_composition_8() {
        capture_composition(8);
    }
    #[test]
    fn capture_composition_32() {
        capture_composition(32);
    }
    #[test]
    fn capture_composition_128() {
        capture_composition(128);
    }
    #[test]
    fn capture_composition_512() {
        capture_composition(512);
    }

    #[test]
    fn branch_relays_demand_one_stage_per_owner() {
        for n in [8, 32, 128, 512] {
            let ids: Vec<_> = (0..=n)
                .map(|i| FunctionId::free(format!("relay{i}")))
                .collect();
            let leaf = FunctionId::free("leaf");
            let mut store = Store::default();
            store.install(
                leaf,
                Summary {
                    call: Expr::parameter(Hole::Capture(0)),
                    ..Summary::default()
                },
            );
            let mut returns = Returns::default();
            returns.insert(Value::Head {
                owner: leaf,
                bound: false,
                captures: Assignment::from_iter([(
                    Hole::Capture(0),
                    Expr::parameter(Hole::Param(0)),
                )]),
            });
            store.install(
                ids[0],
                Summary {
                    returns,
                    ..Summary::default()
                },
            );
            for i in 1..=n {
                let mut returns = Returns {
                    bound: true,
                    ..Returns::default()
                };
                for swap in [false, true] {
                    returns.insert(head(ids[i - 1]).residual_result(
                        &[
                            Expr::parameter(Hole::Param(u32::from(swap))),
                            Expr::parameter(Hole::Param(u32::from(!swap))),
                        ],
                        false,
                    ));
                }
                assert_eq!(returns.values.len(), 1);
                store.install(
                    ids[i],
                    Summary {
                        returns,
                        ..Summary::default()
                    },
                );
            }
            let value = head(ids[n]).residual_result(&[Expr::default(), io()], false);
            assert_eq!(store.read(&value.read(&[])).bits.bound, 64);
            let count = store
                .demanded
                .values()
                .map(|values| values.len())
                .sum::<usize>();
            assert_eq!(count, n + 2);
            assert!(store.tables.evaluations <= 3 * count);
            assert!(store.tables.substitutions <= 3 * count);
            eprintln!(
                "branch n={n} tables={count} evaluations={} substitutions={}",
                store.tables.evaluations, store.tables.substitutions
            );
        }
    }
}
