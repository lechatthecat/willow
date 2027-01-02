//! Compile-time value versions. Forwarding nodes use the shared effect solver;
//! they are neither runtime calls nor declarations of an interaction ceiling.
use super::*;
use crate::semantic::call_graph::CallSites;
use std::collections::BTreeSet;
use std::sync::Arc;
mod captures;
use captures::{Cell, Role};

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct Node {
    pub owner: FunctionId,
    pub span: Span,
    pub binding: String,
    pub edges: CallSites,
    pub seeds: Vec<Arc<EffectClause>>,
    #[serde(default)]
    role: Role,
    #[serde(default)]
    aliases: BTreeSet<FunctionId>,
}

#[derive(Clone)]
pub(super) struct Binding {
    name: String,
    depth: usize,
    declaration: Span,
    ty: Type,
}

#[derive(Clone, Default)]
pub(super) struct Snapshot {
    bindings: Vec<Binding>,
    reachable: bool,
    cells: Vec<Cell>,
}

pub(super) struct Branch {
    entry: Snapshot,
    joined: Option<Snapshot>,
    // Pattern bypass and failed guards reach the next arm; successful bodies do not.
    next: Option<Snapshot>,
}

struct Loop {
    header: Snapshot,
    exit: Snapshot,
    breaks: Option<Snapshot>,
    scope: usize,
    mutations: Snapshot,
    mutation_index: HashMap<(usize, Span, String), usize>,
}

#[derive(Default)]
struct Scope {
    cleanups: Vec<Arc<Cleanup>>,
    recovered: Option<Snapshot>,
}

#[derive(Clone)]
struct Cleanup {
    inputs: Snapshot,
    normal: Snapshot,
    exception: Option<Snapshot>,
    transfers: Vec<interaction_bounds::BoundTransfer>,
    frontiers: HashMap<FunctionId, Arc<Frontier>>,
    recovers: bool,
    protected: HashMap<FunctionId, Node>,
    activations: Vec<Cell>,
}

#[derive(Clone, Default)]
struct Frontier {
    targets: BTreeSet<FunctionId>,
    witnesses: std::collections::BTreeMap<FunctionId, Span>,
    seeds: HashSet<Arc<EffectClause>>,
    unknown: bool,
}

pub(super) struct Deferred {
    saved: State,
    entry: Snapshot,
    inputs: Snapshot,
    transfers: usize,
}

pub(super) struct State {
    reachable: bool,
    cells: Vec<Cell>,
    cell_index: HashMap<(usize, Span), Vec<usize>>,
    activations: Vec<Cell>,
    loops: Vec<Loop>,
    branches: Vec<Branch>,
    scopes: Vec<Scope>,
    active_cleanups: usize,
    observed_hazards: HashSet<ExprId>,
    exception: Option<Snapshot>,
    template: bool,
    serial: usize,
    allocated: Vec<FunctionId>,
    pub(super) frozen_defer: Option<ExprId>,
}
impl Default for State {
    fn default() -> Self {
        Self {
            reachable: true,
            cells: Vec::new(),
            cell_index: HashMap::new(),
            activations: Vec::new(),
            loops: Vec::new(),
            branches: Vec::new(),
            scopes: Vec::new(),
            active_cleanups: 0,
            observed_hazards: HashSet::new(),
            exception: None,
            template: false,
            serial: 0,
            allocated: Vec::new(),
            frozen_defer: None,
        }
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static WORK: std::cell::Cell<[usize; 5]> = const { std::cell::Cell::new([0; 5]) };
    pub(super) static SNAPSHOT_PEAK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static SNAPSHOT_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
fn count(index: usize, amount: usize) {
    #[cfg(test)]
    WORK.with(|n| {
        let mut v = n.get();
        v[index] += amount;
        n.set(v);
    });
    #[cfg(not(test))]
    let _ = (index, amount);
}

impl TypeChecker {
    #[cfg(test)]
    fn flow_measure_snapshots(&self) {
        let slots = self
            .local
            .interaction_flow
            .branches
            .iter()
            .map(|b| {
                std::iter::once(&b.entry)
                    .chain(b.joined.iter())
                    .chain(b.next.iter())
                    .map(|s| s.bindings.len() + s.cells.len())
                    .sum::<usize>()
            })
            .sum();
        SNAPSHOT_PEAK.with(|peak| peak.set(peak.get().max(slots)));
    }
    fn flow_snapshot(&self) -> Snapshot {
        if !self.symbols.interactions_enabled {
            return Snapshot::default();
        }
        let mut bindings = Vec::new();
        for (name, depth, info) in self.symbols.visible_locals() {
            count(0, 1);
            if info.mutable && Self::has_inferred_interactions(&info.ty) {
                bindings.push(Binding {
                    name: name.to_owned(),
                    depth,
                    declaration: info.declaration_span,
                    ty: info.ty.clone(),
                });
            }
        }
        bindings.sort_by(|a, b| (a.depth, &a.name).cmp(&(b.depth, &b.name)));
        Snapshot {
            bindings,
            reachable: self.local.interaction_flow.reachable,
            cells: self.local.interaction_flow.cells.clone(),
        }
    }

    fn flow_current(&self, shape: &Snapshot) -> Snapshot {
        #[cfg(test)]
        SNAPSHOT_WORK.with(|n| {
            n.set(n.get() + shape.bindings.len() + self.local.interaction_flow.cells.len())
        });
        let mut result = shape.clone();
        result.reachable = self.local.interaction_flow.reachable;
        result.cells = self.local.interaction_flow.cells.clone();
        for binding in &mut result.bindings {
            if let Some(info) = self.symbols.local_at(binding.depth, &binding.name)
                && info.declaration_span == binding.declaration
            {
                binding.ty = info.ty.clone();
            }
        }
        result
    }

    fn flow_restore(&mut self, state: &Snapshot) {
        #[cfg(test)]
        SNAPSHOT_WORK.with(|n| n.set(n.get() + state.bindings.len() + state.cells.len()));
        for binding in &state.bindings {
            self.symbols.refine_local_type(
                binding.depth,
                &binding.name,
                binding.declaration,
                &binding.ty,
            );
        }
        self.local.interaction_flow.reachable = state.reachable;
        self.local.interaction_flow.cells = state.cells.clone();
        self.flow_reindex_cells();
    }

    fn flow_join(&self, target: &mut Option<Snapshot>, incoming: Snapshot) {
        if !incoming.reachable {
            return;
        }
        let Some(joined) = target else {
            *target = Some(incoming);
            return;
        };
        #[cfg(test)]
        SNAPSHOT_WORK.with(|n| {
            n.set(
                n.get()
                    + joined.bindings.len()
                    + incoming.bindings.len()
                    + joined.cells.len()
                    + incoming.cells.len(),
            )
        });
        let mut views: HashMap<_, _> = joined
            .cells
            .iter()
            .enumerate()
            .map(|(i, cell)| (cell.view_key(), i))
            .collect();
        for cell in &incoming.cells {
            let key = cell.view_key();
            if let Some(&index) = views.get(&key) {
                let old = &mut joined.cells[index];
                if let Some(sticky) = &cell.sticky {
                    old.sticky = Some(
                        old.sticky
                            .as_ref()
                            .and_then(|prior| self.join_interaction_types(prior, sticky))
                            .unwrap_or_else(|| sticky.clone()),
                    );
                }
            } else {
                views.insert(key, joined.cells.len());
                joined.cells.push(cell.clone());
            }
        }
        let values: HashMap<_, _> = incoming
            .bindings
            .iter()
            .map(|b| ((b.depth, b.declaration, b.name.as_str()), &b.ty))
            .collect();
        for a in &mut joined.bindings {
            if let Some(b) = values.get(&(a.depth, a.declaration, a.name.as_str()))
                && let Some(ty) = self.join_interaction_types(&a.ty, b)
            {
                a.ty = ty;
            }
        }
    }

    fn flow_node(&mut self, span: Span, binding: &str) -> FunctionId {
        let owner = self
            .local
            .current_effect_callable
            .unwrap_or_else(|| FunctionId::free("<initializer>"));
        let serial = self.local.interaction_flow.serial;
        self.local.interaction_flow.serial += 1;
        let id = FunctionId::synthetic_free(
            format!(
                "$flow {owner} {}:{}:{} {serial}",
                span.file_id.0, span.start, span.end
            ),
            crate::qualified_name::SyntheticKind::InteractionFlow,
        );
        self.interaction_flow_nodes.insert(
            id,
            Node {
                owner,
                span,
                binding: binding.to_owned(),
                edges: CallSites::default(),
                seeds: Vec::new(),
                role: Role::Value,
                aliases: BTreeSet::new(),
            },
        );
        self.local.interaction_flow.allocated.push(id);
        count(1, 1);
        id
    }

    fn flow_seed(&mut self, node: FunctionId, clause: Option<&Arc<EffectClause>>, span: Span) {
        let node = self
            .interaction_flow_nodes
            .get_mut(&node)
            .expect("flow node");
        if let Some(clause) = clause {
            if let Some(origins) = &clause.inferred {
                for &origin in origins {
                    node.edges.targets.insert(origin);
                    node.edges.call_spans.entry(origin).or_insert(span);
                    count(2, 1);
                }
            }
            if clause.resolved.is_some() || clause.inferred.is_none() {
                node.seeds.push(clause.clone());
            }
        } else {
            node.edges.has_unknown = true;
            node.edges.unknown_span = Some(span);
        }
    }

    fn flow_version(&mut self, ty: &Type, span: Span, binding: &str, seed: bool) -> Type {
        let mut result = ty.clone();
        let mut pending = vec![&mut result];
        while let Some(ty) = pending.pop() {
            match ty {
                Type::Fn(params, result, bound) | Type::Closure(params, result, bound) => {
                    if bound.as_ref().is_some_and(|b| b.inferred.is_some()) {
                        let id = self.flow_node(span, binding);
                        if seed {
                            self.flow_seed(id, bound.as_ref(), span);
                        }
                        *bound = Some(Arc::new(EffectClause {
                            inferred: Some(BTreeSet::from([id])),
                            names: Vec::new(),
                            callbacks: Vec::new(),
                            span,
                            resolved: None,
                        }));
                    }
                    pending.push(result);
                    pending.extend(params);
                }
                Type::Generic(_, args) => pending.extend(args),
                Type::Array(v) | Type::FixedArray(v, _) | Type::Reference(v, _) => pending.push(v),
                _ => {}
            }
        }
        result
    }

    fn flow_connect(&mut self, target: &Type, value: &Type, span: Span) {
        let mut pending = vec![(target, value)];
        while let Some((target, value)) = pending.pop() {
            match (target, value) {
                (
                    Type::Fn(tp, tr, tb) | Type::Closure(tp, tr, tb),
                    Type::Fn(vp, vr, vb) | Type::Closure(vp, vr, vb),
                ) => {
                    if let Some(ids) = tb.as_ref().and_then(|b| b.inferred.as_ref()) {
                        for &id in ids {
                            if self.interaction_flow_nodes.contains_key(&id) {
                                self.flow_seed(id, vb.as_ref(), span);
                            }
                        }
                    }
                    pending.push((tr, vr));
                    pending.extend(tp.iter().zip(vp));
                }
                (Type::Generic(_, a), Type::Generic(_, b)) => pending.extend(a.iter().zip(b)),
                (Type::Array(a), Type::Array(b))
                | (Type::FixedArray(a, _), Type::FixedArray(b, _))
                | (Type::Reference(a, _), Type::Reference(b, _)) => pending.push((a, b)),
                _ => {}
            }
        }
    }

    pub(super) fn flow_assignment(&mut self, name: &str, prior: &Type, value: &Type, span: Span) {
        if !self.symbols.interactions_enabled
            || !self.local.interaction_flow.reachable
            || !Self::has_inferred_interactions(prior)
        {
            return;
        }
        let result = map_inferred_values(prior, value, |bound| {
            let id = self.flow_node(span, name);
            self.flow_seed(id, bound.as_ref(), span);
            Some(Arc::new(EffectClause {
                inferred: Some(BTreeSet::from([id])),
                names: Vec::new(),
                callbacks: Vec::new(),
                span,
                resolved: None,
            }))
        });
        let result = self.flow_capture_write(name, &result, span);
        self.symbols
            .lookup_var_mut(name)
            .expect("assignment binding")
            .ty = result;
    }

    pub(super) fn flow_fork(&mut self) {
        if !self.symbols.interactions_enabled {
            return;
        }
        let entry = self.flow_snapshot();
        self.local.interaction_flow.branches.push(Branch {
            entry,
            joined: None,
            next: None,
        });
        #[cfg(test)]
        self.flow_measure_snapshots();
    }
    pub(super) fn flow_arm(&mut self) {
        if !self.symbols.interactions_enabled {
            return;
        }
        let mut branch = self
            .local
            .interaction_flow
            .branches
            .pop()
            .expect("flow branch");
        self.flow_join(&mut branch.joined, self.flow_current(&branch.entry));
        self.flow_restore(&branch.entry);
        self.local.interaction_flow.branches.push(branch);
        #[cfg(test)]
        self.flow_measure_snapshots();
    }
    pub(super) fn flow_match_pattern(&mut self, refutable: bool) {
        if !self.symbols.interactions_enabled {
            return;
        }
        let mut branch = self
            .local
            .interaction_flow
            .branches
            .pop()
            .expect("match branch");
        branch.next = refutable.then(|| self.flow_current(&branch.entry));
        self.local.interaction_flow.branches.push(branch);
        #[cfg(test)]
        self.flow_measure_snapshots();
    }
    pub(super) fn flow_match_guard(&mut self, outcome: Option<bool>) {
        if !self.symbols.interactions_enabled {
            return;
        }
        let mut branch = self
            .local
            .interaction_flow
            .branches
            .pop()
            .expect("match branch");
        if outcome != Some(true) {
            self.flow_join(&mut branch.next, self.flow_current(&branch.entry));
        }
        if outcome == Some(false) {
            self.flow_unreachable();
        }
        self.local.interaction_flow.branches.push(branch);
        #[cfg(test)]
        self.flow_measure_snapshots();
    }
    pub(super) fn flow_match_arm(&mut self) {
        if !self.symbols.interactions_enabled {
            return;
        }
        let mut branch = self
            .local
            .interaction_flow
            .branches
            .pop()
            .expect("match branch");
        self.flow_join(&mut branch.joined, self.flow_current(&branch.entry));
        let next = branch.next.take().unwrap_or_else(|| {
            let mut state = branch.entry.clone();
            state.reachable = false;
            state
        });
        self.flow_restore(&next);
        self.flow_drop_locals();
        self.local.interaction_flow.branches.push(branch);
        #[cfg(test)]
        self.flow_measure_snapshots();
    }
    pub(super) fn flow_join_branch(&mut self, include_entry: bool) {
        if !self.symbols.interactions_enabled {
            return;
        }
        let mut branch = self
            .local
            .interaction_flow
            .branches
            .pop()
            .expect("flow branch");
        self.flow_join(&mut branch.joined, self.flow_current(&branch.entry));
        if include_entry {
            self.flow_join(&mut branch.joined, branch.entry.clone());
        }
        let result = branch.joined.unwrap_or_else(|| {
            let mut entry = branch.entry;
            entry.reachable = false;
            entry
        });
        self.flow_restore(&result);
    }
    pub(super) fn flow_unreachable(&mut self) {
        self.local.interaction_flow.reachable = false;
    }
    pub(super) fn flow_scope(&mut self) {
        if self.symbols.interactions_enabled {
            self.local.interaction_flow.scopes.push(Scope::default());
        }
    }

    pub(super) fn flow_loop(&mut self, span: Span) {
        if !self.symbols.interactions_enabled {
            return;
        }
        let mut header = self.flow_snapshot();
        for binding in &mut header.bindings {
            binding.ty = self.flow_version(&binding.ty, span, &binding.name, true);
        }
        self.flow_restore(&header);
        let scope = self.local.interaction_flow.scopes.len();
        let mut mutations = header.clone();
        for binding in &mut mutations.bindings {
            binding.ty = self.flow_version(&binding.ty, span, "loop writes", false);
        }
        self.local.interaction_flow.loops.push(Loop {
            exit: header.clone(),
            header,
            breaks: None,
            scope,
            mutation_index: mutations
                .bindings
                .iter()
                .enumerate()
                .map(|(i, b)| ((b.depth, b.declaration, b.name.clone()), i))
                .collect(),
            mutations,
        });
    }
    pub(super) fn flow_loop_condition(&mut self, always: bool) {
        if !self.symbols.interactions_enabled {
            return;
        }
        let mut frame = self.local.interaction_flow.loops.pop().expect("loop");
        frame.exit = self.flow_current(&frame.header);
        if always {
            frame.exit.reachable = false;
        }
        self.local.interaction_flow.loops.push(frame);
    }
    fn flow_backedge(&mut self, header: &Snapshot, current: &Snapshot, span: Span) {
        if !current.reachable {
            return;
        }
        for (head, value) in header.bindings.iter().zip(&current.bindings) {
            self.flow_connect(&head.ty, &value.ty, span);
        }
    }
    pub(super) fn flow_end_loop(&mut self, span: Span) {
        if !self.symbols.interactions_enabled {
            return;
        }
        let frame = self.local.interaction_flow.loops.pop().expect("loop");
        let current = self.flow_current(&frame.header);
        self.flow_capture_backedge(&frame, &current, span);
        self.flow_backedge(&frame.header, &current, span);
        let mut exit = frame.breaks;
        let mut normal_exit = frame.exit.clone();
        if current.reachable {
            let mut views: HashSet<_> = normal_exit.cells.iter().map(Cell::view_key).collect();
            for cell in current.cells {
                if views.insert(cell.view_key()) {
                    normal_exit.cells.push(cell);
                }
            }
        }
        self.flow_join(&mut exit, normal_exit);
        self.flow_restore(&exit.unwrap_or_else(|| {
            let mut state = frame.exit;
            state.reachable = false;
            state
        }));
    }
    pub(super) fn flow_jump(&mut self, is_break: bool, span: Span) {
        if !self.symbols.interactions_enabled {
            return;
        }
        let Some(frame) = self.local.interaction_flow.loops.pop() else {
            return;
        };
        let mut frame = frame;
        self.flow_apply_scopes(frame.scope, false);
        let state = self.flow_current(&frame.header);
        if is_break {
            self.flow_join(&mut frame.breaks, state);
        } else {
            self.flow_capture_backedge(&frame, &state, span);
            self.flow_backedge(&frame.header, &state, span);
        }
        self.local.interaction_flow.loops.push(frame);
        self.flow_unreachable();
    }
}

impl TypeChecker {
    /// Shared SCC closure for real dependency readers and cleanup input holes.
    /// A component is processed once after its dependencies; no repeated rounds.
    fn flow_frontiers(&self, members: &HashSet<FunctionId>) -> HashMap<FunctionId, Arc<Frontier>> {
        let mut ids: Vec<_> = members.iter().copied().collect();
        ids.sort_unstable();
        let indices: HashMap<_, _> = ids.iter().enumerate().map(|(n, id)| (*id, n)).collect();
        let adjacency: Vec<Vec<_>> = ids
            .iter()
            .map(|id| {
                self.interaction_flow_nodes[id]
                    .edges
                    .targets
                    .iter()
                    .filter_map(|id| indices.get(id).copied())
                    .collect()
            })
            .collect();
        let groups = crate::semantic::effects::strongly_connected_components(&adjacency);
        let count = groups.iter().max().map_or(0, |n| n + 1);
        let mut frontiers = vec![Frontier::default(); count];
        let mut edges = vec![BTreeSet::new(); count];
        for (index, id) in ids.iter().enumerate() {
            let group = groups[index];
            let node = &self.interaction_flow_nodes[id];
            frontiers[group].seeds.extend(node.seeds.iter().cloned());
            frontiers[group].unknown |= node.edges.has_unknown;
            for target in &node.edges.targets {
                if let Some(&other) = indices.get(target) {
                    if groups[other] != group {
                        edges[group].insert(groups[other]);
                    }
                } else {
                    frontiers[group].targets.insert(*target);
                    let span = node
                        .edges
                        .call_spans
                        .get(target)
                        .copied()
                        .unwrap_or(node.span);
                    frontiers[group]
                        .witnesses
                        .entry(*target)
                        .and_modify(|existing| *existing = (*existing).min(span))
                        .or_insert(span);
                }
            }
        }
        let mut done: Vec<Arc<Frontier>> = Vec::with_capacity(count);
        for (mut frontier, edges) in frontiers.into_iter().zip(edges) {
            for edge in edges {
                let incoming = &done[edge];
                count_work(&incoming.targets, &incoming.seeds);
                frontier.targets.extend(incoming.targets.iter().copied());
                for (&target, &span) in &incoming.witnesses {
                    frontier
                        .witnesses
                        .entry(target)
                        .and_modify(|existing| *existing = (*existing).min(span))
                        .or_insert(span);
                }
                frontier.seeds.extend(incoming.seeds.iter().cloned());
                frontier.unknown |= incoming.unknown;
            }
            done.push(Arc::new(frontier));
        }
        ids.into_iter()
            .enumerate()
            .map(|(n, id)| (id, done[groups[n]].clone()))
            .collect()
    }

    pub(super) fn flow_terminal_reads(&self) -> HashMap<FunctionId, Arc<BTreeSet<FunctionId>>> {
        let members = self.interaction_flow_nodes.keys().copied().collect();
        let frontiers = self.flow_frontiers(&members);
        let mut groups = HashMap::new();
        frontiers
            .into_iter()
            .map(|(id, frontier)| {
                let key = Arc::as_ptr(&frontier);
                let targets = groups
                    .entry(key)
                    .or_insert_with(|| Arc::new(frontier.targets.clone()))
                    .clone();
                (id, targets)
            })
            .collect()
    }

    pub(super) fn flow_begin_defer(&mut self) -> Option<Deferred> {
        if !self.symbols.interactions_enabled {
            return None;
        }
        let entry = self.flow_snapshot();
        let saved = std::mem::take(&mut self.local.interaction_flow);
        self.local.interaction_flow.serial = saved.serial;
        self.local.interaction_flow.template = true;
        let mut inputs = entry.clone();
        inputs.reachable = true;
        for binding in &mut inputs.bindings {
            binding.ty = self.flow_version(&binding.ty, binding.declaration, &binding.name, false);
        }
        inputs.cells = self.flow_template_cells(&entry.cells);
        self.flow_restore(&inputs);
        Some(Deferred {
            saved,
            entry,
            inputs,
            transfers: self.interaction_transfers.len(),
        })
    }

    pub(super) fn flow_end_defer(&mut self, deferred: Option<Deferred>, recovers: bool) {
        let Some(mut deferred) = deferred else {
            return;
        };
        let normal = self.flow_current(&deferred.inputs);
        let exception = self
            .local
            .interaction_flow
            .exception
            .take()
            .map(|state| project(&deferred.inputs, &state));
        let transfers = self.interaction_transfers.split_off(deferred.transfers);
        let allocated = std::mem::take(&mut self.local.interaction_flow.allocated);
        let activations = std::mem::take(&mut self.local.interaction_flow.activations);
        let protected: HashSet<_> = allocated
            .iter()
            .filter(|id| {
                self.interaction_flow_nodes
                    .get(id)
                    .is_some_and(|n| !matches!(n.role, Role::Value))
            })
            .copied()
            .collect();
        let holes = inferred_ids(&deferred.inputs);
        let members: HashSet<_> = allocated
            .iter()
            .filter(|id| !holes.contains(id) && !protected.contains(id))
            .copied()
            .collect();
        let normalized = self.flow_frontiers(&members);
        let mut roots = inferred_ids(&normal);
        if let Some(exception) = &exception {
            roots.extend(inferred_ids(exception));
        }
        roots.extend(transfers.iter().map(|t| t.owner));
        // Captured views can outlive the cleanup's lexical bindings. Their
        // deferred write summaries are roots too, including version nodes
        // introduced to avoid flattening successive exposed-write unions.
        for cell in normal
            .cells
            .iter()
            .chain(exception.iter().flat_map(|state| &state.cells))
            .chain(&activations)
        {
            inferred_type_ids(&cell.ty, &mut roots);
            if let Some(sticky) = &cell.sticky {
                inferred_type_ids(sticky, &mut roots);
            }
        }
        let protected = self.flow_normalize_protected(&protected, &normalized, &mut roots);
        let frontiers = normalized
            .into_iter()
            .filter(|(id, _)| roots.contains(id))
            .collect();
        // Template nodes and holes must never become active proof roots.
        for id in &allocated {
            self.interaction_flow_nodes.remove(id);
        }
        deferred.saved.serial = self.local.interaction_flow.serial;
        self.local.interaction_flow = deferred.saved;
        self.flow_restore(&deferred.entry);
        let summary = Arc::new(Cleanup {
            inputs: deferred.inputs,
            normal,
            exception,
            transfers,
            frontiers,
            recovers,
            protected,
            activations,
        });
        if let Some(scope) = self.local.interaction_flow.scopes.last_mut() {
            scope.cleanups.push(summary);
            self.local.interaction_flow.active_cleanups += 1;
        }
    }

    fn flow_substitution(
        &self,
        inputs: &Snapshot,
        actual: &Snapshot,
    ) -> HashMap<FunctionId, Option<Arc<EffectClause>>> {
        let mut result = HashMap::new();
        let values: HashMap<_, _> = actual
            .bindings
            .iter()
            .map(|b| ((b.depth, b.declaration, b.name.as_str()), &b.ty))
            .collect();
        for input in &inputs.bindings {
            let actual = values
                .get(&(input.depth, input.declaration, input.name.as_str()))
                .copied()
                .unwrap_or(&input.ty);
            let mut pending = vec![(&input.ty, actual)];
            while let Some((left, right)) = pending.pop() {
                match (left, right) {
                    (
                        Type::Fn(lp, lr, lb) | Type::Closure(lp, lr, lb),
                        Type::Fn(rp, rr, rb) | Type::Closure(rp, rr, rb),
                    ) => {
                        for &id in lb
                            .as_ref()
                            .and_then(|b| b.inferred.as_ref())
                            .into_iter()
                            .flatten()
                        {
                            result.insert(id, rb.clone());
                        }
                        pending.push((lr, rr));
                        pending.extend(lp.iter().zip(rp));
                    }
                    (Type::Generic(_, a), Type::Generic(_, b)) => pending.extend(a.iter().zip(b)),
                    (Type::Array(a), Type::Array(b))
                    | (Type::FixedArray(a, _), Type::FixedArray(b, _))
                    | (Type::Reference(a, _), Type::Reference(b, _)) => pending.push((a, b)),
                    _ => {}
                }
            }
        }
        result
    }

    fn flow_instantiate_origin(
        &mut self,
        origin: FunctionId,
        cleanup: &Cleanup,
        substitutions: &HashMap<FunctionId, Option<Arc<EffectClause>>>,
        copies: &mut HashMap<FunctionId, FunctionId>,
        span: Span,
    ) -> FunctionId {
        if let Some(&id) = copies.get(&origin) {
            return id;
        }
        if !substitutions.contains_key(&origin) && !cleanup.frontiers.contains_key(&origin) {
            return origin;
        }
        let id = self.flow_node(span, "deferred value");
        copies.insert(origin, id);
        if let Some(clause) = substitutions.get(&origin) {
            self.flow_seed(id, clause.as_ref(), span);
        } else {
            let frontier = &cleanup.frontiers[&origin];
            for target in &frontier.targets {
                let witness = frontier.witnesses.get(target).copied().unwrap_or(span);
                if let Some(clause) = substitutions.get(target) {
                    self.flow_seed(id, clause.as_ref(), witness);
                } else {
                    // Protected cells/writers have already received application
                    // identities. Never retain a removed template identity.
                    let target = copies.get(target).copied().unwrap_or(*target);
                    self.interaction_flow_nodes
                        .get_mut(&id)
                        .expect("node")
                        .edges
                        .targets
                        .insert(target);
                    self.interaction_flow_nodes
                        .get_mut(&id)
                        .expect("node")
                        .edges
                        .call_spans
                        .insert(target, witness);
                    count(2, 1);
                }
            }
            let node = self.interaction_flow_nodes.get_mut(&id).expect("node");
            node.seeds.extend(frontier.seeds.iter().cloned());
            node.seeds.sort_by_cached_key(|clause| {
                serde_json::to_vec(clause).expect("interaction clause serializes")
            });
            node.edges.has_unknown |= frontier.unknown;
            count(4, frontier.targets.len() + frontier.seeds.len());
        }
        id
    }

    fn flow_instantiate_state(
        &mut self,
        state: &Snapshot,
        cleanup: &Cleanup,
        substitutions: &HashMap<FunctionId, Option<Arc<EffectClause>>>,
        copies: &mut HashMap<FunctionId, FunctionId>,
    ) -> Snapshot {
        let mut result = state.clone();
        for binding in &mut result.bindings {
            let mut pending = vec![&mut binding.ty];
            while let Some(ty) = pending.pop() {
                match ty {
                    Type::Fn(params, result, clause) | Type::Closure(params, result, clause) => {
                        if let Some(bound) = clause
                            && let Some(origins) = &bound.inferred
                        {
                            let mut replacement = (**bound).clone();
                            replacement.inferred = Some(
                                origins
                                    .iter()
                                    .map(|&origin| {
                                        self.flow_instantiate_origin(
                                            origin,
                                            cleanup,
                                            substitutions,
                                            copies,
                                            bound.span,
                                        )
                                    })
                                    .collect(),
                            );
                            *bound = Arc::new(replacement);
                        }
                        pending.push(result);
                        pending.extend(params);
                    }
                    Type::Generic(_, args) => pending.extend(args),
                    Type::Array(v) | Type::FixedArray(v, _) | Type::Reference(v, _) => {
                        pending.push(v)
                    }
                    _ => {}
                }
            }
        }
        result
    }

    fn flow_apply_cleanup(
        &mut self,
        cleanup: &Cleanup,
        input: &Snapshot,
    ) -> (Snapshot, Option<Snapshot>) {
        let substitutions = self.flow_substitution(&cleanup.inputs, input);
        let mut copies = HashMap::new();
        self.flow_activate_cleanup(cleanup, input, &substitutions, &mut copies);
        let mut normal = overlay(
            input,
            &self.flow_instantiate_state(&cleanup.normal, cleanup, &substitutions, &mut copies),
        );
        normal.cells =
            self.flow_remap_cells(&cleanup.normal.cells, cleanup, &substitutions, &mut copies);
        let exception = cleanup.exception.as_ref().map(|state| {
            let mut result = overlay(
                input,
                &self.flow_instantiate_state(state, cleanup, &substitutions, &mut copies),
            );
            result.cells =
                self.flow_remap_cells(&state.cells, cleanup, &substitutions, &mut copies);
            result
        });
        for transfer in &cleanup.transfers {
            let mut transfer = transfer.clone();
            transfer.owner = self.flow_instantiate_origin(
                transfer.owner,
                cleanup,
                &substitutions,
                &mut copies,
                transfer.span,
            );
            self.interaction_transfers.push(transfer);
        }
        (normal, exception)
    }

    fn flow_cleanups(
        &mut self,
        cleanups: &[Arc<Cleanup>],
        input: Snapshot,
        exceptional: bool,
    ) -> (Snapshot, Option<Snapshot>) {
        let mut normal = (!exceptional).then_some(input.clone());
        let mut exception = exceptional.then_some(input.clone());
        for cleanup in cleanups.iter().rev() {
            let mut next_normal = None;
            let mut next_exception = None;
            if let Some(state) = normal.take() {
                let (after, failure) = self.flow_apply_cleanup(cleanup, &state);
                self.flow_join(&mut next_normal, after);
                if let Some(failure) = failure {
                    self.flow_join(&mut next_exception, failure);
                }
            }
            if let Some(state) = exception.take() {
                let (after, failure) = self.flow_apply_cleanup(cleanup, &state);
                if cleanup.recovers {
                    self.flow_join(&mut next_normal, after);
                } else {
                    self.flow_join(&mut next_exception, after);
                }
                if let Some(failure) = failure {
                    self.flow_join(&mut next_exception, failure);
                }
            }
            normal = next_normal;
            exception = next_exception;
        }
        let normal = normal.unwrap_or_else(|| {
            let mut state = input;
            state.reachable = false;
            state
        });
        (normal, exception)
    }

    fn flow_apply_scopes(&mut self, base: usize, exceptional: bool) {
        if self.local.interaction_flow.active_cleanups == 0 && !self.local.interaction_flow.template
        {
            return;
        }
        let entry = self.flow_snapshot();
        if !entry.reachable {
            return;
        }
        let mut normal = (!exceptional).then_some(entry.clone());
        let mut exception = exceptional.then_some(entry.clone());
        for index in (base..self.local.interaction_flow.scopes.len()).rev() {
            let cleanups = self.local.interaction_flow.scopes[index].cleanups.clone();
            if cleanups.is_empty() {
                continue;
            }
            let mut next_exception = None;
            if let Some(state) = normal.take() {
                let (after, failure) = self.flow_cleanups(&cleanups, state, false);
                if after.reachable {
                    normal = Some(after);
                }
                if let Some(failure) = failure {
                    self.flow_join(&mut next_exception, failure);
                }
            }
            if let Some(state) = exception.take() {
                let (recovered, failure) = self.flow_cleanups(&cleanups, state, true);
                if recovered.reachable {
                    let mut joined = self.local.interaction_flow.scopes[index].recovered.take();
                    self.flow_join(&mut joined, recovered);
                    self.local.interaction_flow.scopes[index].recovered = joined;
                }
                if let Some(failure) = failure {
                    self.flow_join(&mut next_exception, failure);
                }
            }
            exception = next_exception;
        }
        if self.local.interaction_flow.template
            && let Some(exception) = exception
        {
            let mut existing = self.local.interaction_flow.exception.take();
            self.flow_join(&mut existing, exception);
            self.local.interaction_flow.exception = existing;
        }
        if exceptional {
            self.flow_restore(&entry);
        } else {
            self.flow_restore(&normal.unwrap_or_else(|| {
                let mut state = entry;
                state.reachable = false;
                state
            }));
        }
    }

    pub(super) fn flow_leave_scope(&mut self) {
        if !self.symbols.interactions_enabled {
            return;
        }
        let index = self
            .local
            .interaction_flow
            .scopes
            .len()
            .checked_sub(1)
            .expect("cleanup scope");
        self.flow_apply_scopes(index, false);
        let scope = self
            .local
            .interaction_flow
            .scopes
            .pop()
            .expect("cleanup scope");
        self.local.interaction_flow.active_cleanups -= scope.cleanups.len();
        if let Some(recovered) = scope.recovered {
            let mut state = Some(self.flow_current(&recovered));
            self.flow_join(&mut state, recovered);
            self.flow_restore(&state.expect("recovered flow"));
        }
    }
    pub(super) fn flow_return(&mut self) {
        if self.symbols.interactions_enabled {
            self.flow_apply_scopes(0, false);
            self.flow_unreachable();
        }
    }
    pub(super) fn flow_panic(&mut self) {
        if !self.symbols.interactions_enabled || !self.local.interaction_flow.reachable {
            return;
        }
        self.flow_apply_scopes(0, true);
    }
}

fn inferred_ids(snapshot: &Snapshot) -> HashSet<FunctionId> {
    let mut result = HashSet::new();
    for binding in &snapshot.bindings {
        inferred_type_ids(&binding.ty, &mut result);
    }
    result
}
fn inferred_type_ids(ty: &Type, result: &mut HashSet<FunctionId>) {
    let mut pending = vec![ty];
    while let Some(ty) = pending.pop() {
        match ty {
            Type::Fn(params, returned, bound) | Type::Closure(params, returned, bound) => {
                result.extend(
                    bound
                        .as_ref()
                        .and_then(|b| b.inferred.as_ref())
                        .into_iter()
                        .flatten()
                        .copied(),
                );
                pending.push(returned);
                pending.extend(params);
            }
            Type::Generic(_, args) => pending.extend(args),
            Type::Array(v) | Type::FixedArray(v, _) | Type::Reference(v, _) => pending.push(v),
            _ => {}
        }
    }
}

fn count_work(targets: &BTreeSet<FunctionId>, seeds: &HashSet<Arc<EffectClause>>) {
    count(3, targets.len() + seeds.len());
}

impl TypeChecker {
    pub(super) fn flow_enter_callable(&mut self) -> (State, Snapshot) {
        let snapshot = self.flow_snapshot();
        let previous = std::mem::take(&mut self.local.interaction_flow);
        (previous, snapshot)
    }
    pub(super) fn flow_exit_callable(&mut self, mut saved: (State, Snapshot)) {
        if saved.0.template {
            saved
                .0
                .allocated
                .append(&mut self.local.interaction_flow.allocated);
            saved
                .0
                .activations
                .append(&mut self.local.interaction_flow.activations);
        }
        self.local.interaction_flow = saved.0;
        self.flow_restore(&saved.1);
    }
}

fn project(shape: &Snapshot, values: &Snapshot) -> Snapshot {
    let indexed: HashMap<_, _> = values
        .bindings
        .iter()
        .map(|b| ((b.depth, b.declaration, b.name.as_str()), &b.ty))
        .collect();
    let mut result = shape.clone();
    result.reachable = values.reachable;
    result.cells = values.cells.clone();
    for b in &mut result.bindings {
        if let Some(ty) = indexed.get(&(b.depth, b.declaration, b.name.as_str())) {
            b.ty = (*ty).clone();
        }
    }
    result
}
fn overlay(base: &Snapshot, values: &Snapshot) -> Snapshot {
    project(base, values)
}

impl TypeChecker {
    pub(super) fn flow_reachable(&self) -> bool {
        self.local.interaction_flow.reachable
    }
    pub(super) fn flow_early_return(&mut self) {
        if !self.symbols.interactions_enabled || self.local.interaction_flow.active_cleanups == 0 {
            return;
        }
        let entry = self.flow_snapshot();
        self.flow_apply_scopes(0, false);
        self.flow_restore(&entry);
    }
}

fn map_inferred_values(
    expected: &Type,
    actual: &Type,
    mut replace: impl FnMut(&Option<Arc<EffectClause>>) -> Option<Arc<EffectClause>>,
) -> Type {
    let mut result = expected.clone();
    let mut pending = vec![(&mut result, actual)];
    while let Some((left, right)) = pending.pop() {
        match (left, right) {
            (
                Type::Fn(lp, lr, lb) | Type::Closure(lp, lr, lb),
                Type::Fn(rp, rr, rb) | Type::Closure(rp, rr, rb),
            ) => {
                if lb.as_ref().is_some_and(|b| b.inferred.is_some()) {
                    *lb = replace(rb);
                }
                pending.push((lr, rr));
                pending.extend(lp.iter_mut().zip(rp));
            }
            (Type::Generic(_, a), Type::Generic(_, b)) => pending.extend(a.iter_mut().zip(b)),
            (Type::Array(a), Type::Array(b))
            | (Type::FixedArray(a, _), Type::FixedArray(b, _))
            | (Type::Reference(a, _), Type::Reference(b, _)) => pending.push((a, b)),
            _ => {}
        }
    }
    result
}
impl TypeChecker {
    pub(super) fn replace_inferred_values(expected: &Type, actual: &Type) -> Type {
        map_inferred_values(expected, actual, Clone::clone)
    }
}

impl TypeChecker {
    pub(super) fn flow_observe_expr(&mut self, expr: &Expr) {
        if !self.symbols.interactions_enabled
            || !self
                .local
                .interaction_flow
                .observed_hazards
                .insert(expr.id())
        {
            return;
        }
        if let ExprKind::ArrayLiteral { elements } = &expr.kind {
            for element in elements {
                self.flow_expose_value(element);
            }
        }
        if self.local.interaction_flow.frozen_defer != Some(expr.id()) {
            self.flow_call_mutations(expr);
        }
        if matches!(expr.kind, ExprKind::TryPropagate { .. }) {
            self.flow_early_return();
        } else if self.local.interaction_flow.frozen_defer != Some(expr.id())
            && super::recovery_loans::may_panic(expr, &self.expr_types, &self.builtin_calls)
        {
            self.flow_panic();
        }
    }

    // The invocation is delayed, while its callee and arguments were checked
    // in registration order. Its unwind edge sees cleanup-time lexical values.
    pub(super) fn flow_frozen_cleanup(&mut self, expr: &Expr) {
        if !self.symbols.interactions_enabled {
            return;
        }
        let callee = match &expr.kind {
            ExprKind::Call { data } => self.symbols.lookup_var(&data.callee).map(|v| v.ty.clone()),
            ExprKind::MethodCall { data } => self.expr_types.get(&data.object.id()).cloned(),
            _ => None,
        };
        let deferred = self.flow_begin_defer();
        self.flow_invocation_mutations(expr, Some(callee));
        if super::recovery_loans::may_panic(expr, &self.expr_types, &self.builtin_calls) {
            self.flow_panic();
        }
        if self.expr_types.get(&expr.id()) == Some(&Type::Never) {
            self.flow_unreachable();
        }
        self.flow_end_defer(deferred, false);
    }
}

impl TypeChecker {
    pub(super) fn flow_restore_capture_entry(&mut self, entry: Snapshot) {
        if self.symbols.interactions_enabled {
            self.flow_restore(&entry);
        }
    }
}
