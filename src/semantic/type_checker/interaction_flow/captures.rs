//! Mutable capture views and demand-driven write projections share the value graph.
use super::*;

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(super) enum Role {
    #[default]
    Value,
    Cell,
    Writer {
        origin: FunctionId,
        cell: FunctionId,
    },
}

#[derive(Clone)]
pub(super) struct Cell {
    binding: Binding,
    pub(super) ty: Type,
    owner: FunctionId,
    pub(super) sticky: Option<Type>,
}
impl Cell {
    pub(super) fn view_key(&self) -> (usize, Span, String, Type) {
        (
            self.binding.depth,
            self.binding.declaration,
            self.binding.name.clone(),
            self.ty.clone(),
        )
    }
    pub(super) fn same_view(&self, other: &Self) -> bool {
        self.binding.depth == other.binding.depth
            && self.binding.declaration == other.binding.declaration
            && self.binding.name == other.binding.name
            && self.ty == other.ty
    }
    fn matches(&self, binding: &Binding) -> bool {
        self.binding.depth == binding.depth
            && self.binding.declaration == binding.declaration
            && self.binding.name == binding.name
    }
}
#[derive(Default)]
struct OriginClosure {
    values: HashMap<FunctionId, HashSet<Option<FunctionId>>>,
    readers: HashMap<FunctionId, HashSet<FunctionId>>,
    queue: std::collections::VecDeque<(FunctionId, Option<FunctionId>)>,
    pending: Vec<FunctionId>,
}
impl OriginClosure {
    fn insert(&mut self, id: FunctionId, terminal: Option<FunctionId>) {
        count(3, 1);
        if self.values.entry(id).or_default().insert(terminal) {
            self.queue.push_back((id, terminal));
        }
    }
}

fn ids(ty: &Type) -> HashSet<FunctionId> {
    let mut result = HashSet::new();
    inferred_type_ids(ty, &mut result);
    result
}

fn clause(origin: FunctionId, span: Span) -> Arc<EffectClause> {
    Arc::new(EffectClause {
        inferred: Some(BTreeSet::from([origin])),
        names: Vec::new(),
        callbacks: Vec::new(),
        span,
        resolved: None,
    })
}

impl TypeChecker {
    pub(super) fn flow_reindex_cells(&mut self) {
        let state = &mut self.local.interaction_flow;
        state.cell_index.clear();
        for (index, cell) in state.cells.iter().enumerate() {
            state
                .cell_index
                .entry((cell.binding.depth, cell.binding.declaration))
                .or_default()
                .push(index);
        }
    }
    fn flow_push_cell(&mut self, cell: Cell) {
        let state = &mut self.local.interaction_flow;
        state
            .cell_index
            .entry((cell.binding.depth, cell.binding.declaration))
            .or_default()
            .push(state.cells.len());
        state.cells.push(cell);
    }
    fn flow_cells_for(&self, binding: &Binding) -> Vec<Cell> {
        self.local
            .interaction_flow
            .cell_index
            .get(&(binding.depth, binding.declaration))
            .into_iter()
            .flatten()
            .filter_map(|&n| {
                let cell = &self.local.interaction_flow.cells[n];
                cell.matches(binding).then(|| cell.clone())
            })
            .collect()
    }
    fn flow_ensure_cell(&mut self, cell: &Cell) {
        for id in ids(&cell.ty) {
            self.interaction_flow_nodes
                .entry(id)
                .or_insert_with(|| Node {
                    owner: cell.owner,
                    span: cell.binding.declaration,
                    binding: cell.binding.name.clone(),
                    edges: CallSites::default(),
                    seeds: Vec::new(),
                    role: Role::Cell,
                    aliases: BTreeSet::new(),
                });
        }
    }
    fn flow_writer(&mut self, origin: FunctionId, cell: FunctionId, span: Span) -> FunctionId {
        let id = FunctionId::synthetic_free(
            format!("$write {origin} {cell}"),
            crate::qualified_name::SyntheticKind::InteractionFlow,
        );
        if let std::collections::hash_map::Entry::Vacant(entry) =
            self.interaction_flow_nodes.entry(id)
        {
            entry.insert(Node {
                owner: origin,
                span,
                binding: "captured write".into(),
                edges: CallSites::default(),
                seeds: Vec::new(),
                role: Role::Writer { origin, cell },
                aliases: BTreeSet::new(),
            });
            self.local.interaction_flow.allocated.push(id);
            count(1, 1);
        }
        id
    }
    fn flow_writer_type(&mut self, ty: &Type, origin: FunctionId, span: Span) -> Type {
        map_inferred_values(ty, ty, |bound| {
            let targets = bound
                .as_ref()
                .expect("registered interaction flow value")
                .inferred
                .as_ref()
                .expect("registered interaction flow value")
                .iter()
                .map(|&cell| self.flow_writer(origin, cell, span))
                .collect();
            Some(Arc::new(EffectClause {
                inferred: Some(targets),
                names: Vec::new(),
                callbacks: Vec::new(),
                span,
                resolved: None,
            }))
        })
    }
    pub(in crate::semantic::type_checker) fn flow_prepare_captures(
        &mut self,
        captures: &mut [super::super::check_lambda_match::LambdaCapture],
        origin: Option<FunctionId>,
    ) -> Snapshot {
        if !self.symbols.interactions_enabled {
            return Snapshot::default();
        }
        for capture in captures {
            let Some(info) = self.symbols.lookup_var(&capture.name).cloned() else {
                continue;
            };
            if !info.mutable || !Self::has_inferred_interactions(&info.ty) {
                continue;
            }
            let binding = Binding {
                name: capture.name.clone(),
                depth: self
                    .symbols
                    .local_depth(&capture.name)
                    .expect("registered interaction flow value"),
                declaration: info.declaration_span,
                ty: info.ty,
            };
            let mut views = self.flow_cells_for(&binding);
            if views.is_empty() {
                let ty = self.flow_version(&binding.ty, binding.declaration, &binding.name, true);
                for id in ids(&ty) {
                    self.interaction_flow_nodes
                        .get_mut(&id)
                        .expect("registered interaction flow value")
                        .role = Role::Cell;
                }
                let cell = Cell {
                    binding,
                    ty,
                    owner: self
                        .local
                        .current_effect_callable
                        .unwrap_or_else(|| FunctionId::free("<initializer>")),
                    sticky: None,
                };
                self.flow_push_cell(cell.clone());
                self.local.interaction_flow.activations.push(cell.clone());
                views.push(cell);
            }
            let mut ty = None;
            for cell in &views {
                self.flow_ensure_cell(cell);
                if let Some(origin) = origin {
                    let writes = self.flow_writer_type(&cell.ty, origin, capture.declaration_span);
                    self.flow_connect(&cell.ty, &writes, capture.declaration_span);
                }
                ty = Some(ty.map_or_else(
                    || cell.ty.clone(),
                    |prior| {
                        self.join_interaction_types(&prior, &cell.ty)
                            .unwrap_or(prior)
                    },
                ));
            }
            capture.ty = ty.expect("registered interaction flow value");
        }
        self.flow_snapshot()
    }
    pub(in crate::semantic::type_checker) fn flow_install_captures(
        &mut self,
        captures: &[super::super::check_lambda_match::LambdaCapture],
    ) {
        if !self.symbols.interactions_enabled {
            return;
        }
        for capture in captures {
            if let Some(info) = self.symbols.lookup_var_mut(&capture.name)
                && info.mutable
                && info.declaration_span == capture.declaration_span
            {
                info.ty = capture.ty.clone();
            }
        }
    }
    pub(in crate::semantic::type_checker) fn flow_enter_lambda(&mut self) -> (State, Snapshot) {
        let saved = self.flow_enter_callable();
        self.local.interaction_flow.cells = saved.0.cells.clone();
        self.flow_reindex_cells();
        self.local.interaction_flow.template = saved.0.template;
        for cell in self.local.interaction_flow.cells.clone() {
            self.flow_ensure_cell(&cell);
        }
        saved
    }
    pub(in crate::semantic::type_checker) fn flow_drop_locals(&mut self) {
        if !self.symbols.interactions_enabled {
            return;
        }
        self.local.interaction_flow.cells.retain(|cell| {
            self.symbols
                .local_at(cell.binding.depth, &cell.binding.name)
                .is_some_and(|v| v.declaration_span == cell.binding.declaration)
        });
        self.flow_reindex_cells();
    }
    pub(in crate::semantic::type_checker) fn flow_is_template(&self) -> bool {
        self.local.interaction_flow.template
    }

    pub(super) fn flow_capture_write(&mut self, name: &str, value: &Type, span: Span) -> Type {
        let Some(info) = self.symbols.lookup_var(name) else {
            return value.clone();
        };
        let binding = Binding {
            name: name.to_owned(),
            depth: self
                .symbols
                .local_depth(name)
                .expect("registered interaction flow value"),
            declaration: info.declaration_span,
            ty: value.clone(),
        };
        let cells = self.flow_cells_for(&binding);
        let mut result = value.clone();
        for cell in cells {
            self.flow_ensure_cell(&cell);
            self.flow_connect(&cell.ty, value, span);
            if let Some(owner) = self.local.current_effect_callable
                && owner != cell.owner
            {
                let writes = self.flow_writer_type(&cell.ty, owner, span);
                self.flow_connect(&writes, value, span);
            }
            if let Some(sticky) = &cell.sticky {
                result = self
                    .join_interaction_types(&result, sticky)
                    .unwrap_or(result);
            }
        }
        let accumulators: Vec<_> = self
            .local
            .interaction_flow
            .loops
            .iter()
            .filter_map(|l| {
                l.mutation_index
                    .get(&(binding.depth, binding.declaration, binding.name.clone()))
                    .map(|&i| l.mutations.bindings[i].ty.clone())
            })
            .collect();
        for accumulator in accumulators {
            self.flow_connect(&accumulator, value, span);
        }
        result
    }
    pub(super) fn flow_capture_backedge(&mut self, frame: &Loop, current: &Snapshot, span: Span) {
        if !current.reachable {
            return;
        }
        for cell in &current.cells {
            if let Some(&index) = frame.mutation_index.get(&(
                cell.binding.depth,
                cell.binding.declaration,
                cell.binding.name.clone(),
            )) {
                self.flow_ensure_cell(cell);
                self.flow_connect(&cell.ty, &frame.mutations.bindings[index].ty, span);
            }
        }
    }

    pub(super) fn flow_call_mutations(&mut self, expr: &Expr) {
        self.flow_invocation_mutations(expr, None);
    }

    pub(super) fn flow_invocation_mutations(&mut self, expr: &Expr, frozen: Option<Option<Type>>) {
        if !self.local.interaction_flow.reachable {
            return;
        }
        let (callee, args, spawned): (Option<Type>, &[CallArg], bool) = match &expr.kind {
            ExprKind::Call { data } => (
                self.symbols.lookup_var(&data.callee).map(|v| v.ty.clone()),
                &data.args,
                data.spawn.is_some(),
            ),
            ExprKind::MethodCall { data } => (
                self.expr_types.get(&data.object.id()).cloned(),
                &data.args,
                data.spawn.is_some(),
            ),
            ExprKind::StaticCall { data } => (None, &data.args, data.spawn.is_some()),
            ExprKind::New { data } => (None, &data.args, false),
            _ => return,
        };
        let callee = frozen.unwrap_or(callee);
        let opaque = callee
            .as_ref()
            .is_some_and(|ty| !Self::has_inferred_interactions(ty));
        let mut origins = HashSet::new();
        if let Some(ty) = callee {
            origins.extend(ids(&ty));
        }
        for arg in args {
            if let Some(ty) = self.expr_types.get(&arg.expr.id()) {
                origins.extend(ids(ty));
            }
            if matches!(
                arg.mode,
                CallArgMode::Reference {
                    mut_span: Some(_),
                    ..
                }
            ) && let ExprKind::Var { name } = &arg.expr.kind
                && let Some(info) = self.symbols.lookup_var(name).cloned()
                && Self::has_inferred_interactions(&info.ty)
            {
                let unknown = map_inferred_values(&info.ty, &info.ty, |_| None);
                self.flow_assignment(name, &info.ty, &unknown, expr.span);
            }
        }
        if origins.is_empty() && !opaque {
            return;
        }
        let cells = self.local.interaction_flow.cells.clone();
        let mut updates: HashMap<(usize, Span, String), (Binding, Type)> = HashMap::new();
        for cell in cells {
            let Some(info) = self
                .symbols
                .local_at(cell.binding.depth, &cell.binding.name)
            else {
                continue;
            };
            if info.declaration_span != cell.binding.declaration {
                continue;
            }
            let mut writes = opaque.then(|| cell.sticky.clone()).flatten();
            let mut exposed = cell.sticky.clone();
            for &origin in &origins {
                let projected = self.flow_writer_type(&cell.ty, origin, expr.span);
                writes = Some(writes.map_or_else(
                    || projected.clone(),
                    |prior| {
                        self.join_interaction_types(&prior, &projected)
                            .unwrap_or(prior)
                    },
                ));
                if spawned || !args.is_empty() {
                    exposed = Some(exposed.map_or_else(
                        || projected.clone(),
                        |prior| {
                            self.join_interaction_types(&prior, &projected)
                                .unwrap_or(prior)
                        },
                    ));
                }
            }
            if let Some(writes) = writes {
                let key = (
                    cell.binding.depth,
                    cell.binding.declaration,
                    cell.binding.name.clone(),
                );
                if let Some((_, prior)) = updates.get_mut(&key) {
                    if let Some(joined) = self.join_interaction_types(prior, &writes) {
                        *prior = joined;
                    }
                } else {
                    updates.insert(key, (cell.binding.clone(), writes));
                }
            }
            if (spawned || !args.is_empty()) && !origins.is_empty() {
                exposed =
                    exposed.map(|ty| self.flow_version(&ty, expr.span, "exposed writes", true));
            }
            let state = &mut self.local.interaction_flow;
            for &n in state
                .cell_index
                .get(&(cell.binding.depth, cell.binding.declaration))
                .into_iter()
                .flatten()
            {
                if state.cells[n].same_view(&cell) {
                    state.cells[n].sticky = exposed.clone();
                }
            }
        }
        for (_, (binding, writes)) in updates {
            let prior = self
                .symbols
                .local_at(binding.depth, &binding.name)
                .expect("registered interaction flow value")
                .ty
                .clone();
            let writes = self.flow_capture_write(&binding.name, &writes, expr.span);
            let value = self
                .join_interaction_types(&prior, &writes)
                .unwrap_or(prior);
            // Keep successive call results behind one value version. Flattened
            // origin unions would multiply demanded projections across cells.
            let value = self.flow_version(&value, expr.span, &binding.name, true);
            self.symbols.refine_local_type(
                binding.depth,
                &binding.name,
                binding.declaration,
                &value,
            );
        }
    }

    pub(in crate::semantic::type_checker) fn flow_expose_value(&mut self, expr: &Expr) {
        if !self.symbols.interactions_enabled {
            return;
        }
        let Some(ty) = self.expr_types.get(&expr.id()) else {
            return;
        };
        let origins = ids(ty);
        if origins.is_empty() {
            return;
        }
        for cell in self.local.interaction_flow.cells.clone() {
            let mut exposed = cell.sticky.clone();
            for &origin in &origins {
                let writes = self.flow_writer_type(&cell.ty, origin, expr.span);
                exposed = Some(exposed.map_or_else(
                    || writes.clone(),
                    |prior| {
                        self.join_interaction_types(&prior, &writes)
                            .unwrap_or(prior)
                    },
                ));
            }
            let exposed =
                exposed.map(|ty| self.flow_version(&ty, expr.span, "exposed writes", true));
            let state = &mut self.local.interaction_flow;
            for &n in state
                .cell_index
                .get(&(cell.binding.depth, cell.binding.declaration))
                .into_iter()
                .flatten()
            {
                if state.cells[n].same_view(&cell) {
                    state.cells[n].sticky = exposed.clone();
                }
            }
        }
    }

    pub(in crate::semantic::type_checker) fn flow_materialize_projections(&mut self) {
        if !self
            .interaction_flow_nodes
            .values()
            .any(|n| matches!(n.role, Role::Writer { .. }))
        {
            return;
        }
        // Only real callables and the unknown sentinel are terminals. Writer
        // results stay graph nodes rather than nested synthetic identities.
        let mut closure = OriginClosure {
            pending: self.interaction_flow_nodes.keys().copied().collect(),
            ..OriginClosure::default()
        };
        let mut watchers: HashMap<FunctionId, Vec<(FunctionId, FunctionId)>> = HashMap::new();
        let mut initialized = HashSet::new();
        while !closure.pending.is_empty() || !closure.queue.is_empty() {
            while let Some(id) = closure.pending.pop() {
                if !initialized.insert(id) {
                    continue;
                }
                let Some(node) = self.interaction_flow_nodes.get(&id).cloned() else {
                    let terminal = (id.synthetic_kind()
                        != crate::qualified_name::SyntheticKind::InteractionFlow)
                        .then_some(id);
                    closure.insert(id, terminal);
                    continue;
                };
                if node.edges.has_unknown
                    || node
                        .seeds
                        .iter()
                        .any(|s| s.inferred.is_none() || s.resolved.is_some())
                {
                    closure.insert(id, None);
                }
                for target in node.edges.targets {
                    closure.readers.entry(target).or_default().insert(id);
                    closure.pending.push(target);
                    for terminal in closure.values.get(&target).cloned().unwrap_or_default() {
                        closure.insert(id, terminal);
                    }
                }
                if let Role::Writer { origin, cell } = node.role {
                    let aliases = self
                        .interaction_flow_nodes
                        .get(&cell)
                        .map(|n| n.aliases.clone())
                        .unwrap_or_default();
                    for alias in aliases {
                        let target = self.flow_writer(origin, alias, node.span);
                        if target != id {
                            self.interaction_flow_nodes
                                .get_mut(&id)
                                .expect("registered interaction flow value")
                                .edges
                                .targets
                                .insert(target);
                            closure.readers.entry(target).or_default().insert(id);
                            closure.pending.push(target);
                            for terminal in closure.values.get(&target).cloned().unwrap_or_default()
                            {
                                closure.insert(id, terminal);
                            }
                        }
                    }
                    watchers.entry(origin).or_default().push((id, cell));
                    closure.pending.push(origin);
                    for terminal in closure.values.get(&origin).cloned().unwrap_or_default() {
                        self.flow_subscribe_writer(id, cell, terminal, &mut closure);
                    }
                }
            }
            let Some((id, terminal)) = closure.queue.pop_front() else {
                continue;
            };
            for reader in closure.readers.get(&id).cloned().unwrap_or_default() {
                closure.insert(reader, terminal);
            }
            for (writer, cell) in watchers.get(&id).cloned().unwrap_or_default() {
                self.flow_subscribe_writer(writer, cell, terminal, &mut closure);
            }
        }
    }
    fn flow_subscribe_writer(
        &mut self,
        writer: FunctionId,
        cell: FunctionId,
        terminal: Option<FunctionId>,
        closure: &mut OriginClosure,
    ) {
        let Some(origin) = terminal else {
            let node = self
                .interaction_flow_nodes
                .get_mut(&writer)
                .expect("registered interaction flow value");
            node.edges.has_unknown = true;
            closure.insert(writer, None);
            return;
        };
        let span = self.interaction_flow_nodes[&writer].span;
        let target = self.flow_writer(origin, cell, span);
        if target == writer {
            return;
        }
        if self
            .interaction_flow_nodes
            .get_mut(&writer)
            .expect("registered interaction flow value")
            .edges
            .targets
            .insert(target)
        {
            closure.readers.entry(target).or_default().insert(writer);
            closure.pending.push(target);
            for terminal in closure.values.get(&target).cloned().unwrap_or_default() {
                closure.insert(writer, terminal);
            }
        }
    }
    pub(in crate::semantic::type_checker) fn merge_flow_nodes(
        &mut self,
        nodes: HashMap<FunctionId, Node>,
    ) {
        for (id, node) in nodes {
            if let Some(prior) = self.interaction_flow_nodes.get_mut(&id) {
                if matches!(prior.role, Role::Value) && !matches!(node.role, Role::Value) {
                    prior.role = node.role.clone();
                }
                prior.aliases.extend(node.aliases);
                prior.edges.targets.extend(node.edges.targets);
                prior.edges.has_unknown |= node.edges.has_unknown;
                prior.edges.unknown_span = prior.edges.unknown_span.or(node.edges.unknown_span);
                for (id, span) in node.edges.call_spans {
                    prior
                        .edges
                        .call_spans
                        .entry(id)
                        .and_modify(|s| *s = (*s).min(span))
                        .or_insert(span);
                }
                for seed in node.seeds {
                    if !prior.seeds.contains(&seed) {
                        prior.seeds.push(seed);
                    }
                }
            } else {
                self.interaction_flow_nodes.insert(id, node);
            }
        }
    }

    pub(super) fn flow_normalize_protected(
        &self,
        protected: &HashSet<FunctionId>,
        normalized: &HashMap<FunctionId, Arc<Frontier>>,
        roots: &mut HashSet<FunctionId>,
    ) -> HashMap<FunctionId, Node> {
        protected
            .iter()
            .map(|&id| {
                let mut node = self.interaction_flow_nodes[&id].clone();
                let targets = std::mem::take(&mut node.edges.targets);
                for target in targets {
                    if let Some(frontier) = normalized.get(&target) {
                        node.edges.targets.extend(frontier.targets.iter().copied());
                        node.seeds.extend(frontier.seeds.iter().cloned());
                        node.edges.has_unknown |= frontier.unknown;
                        node.edges
                            .call_spans
                            .extend(frontier.witnesses.iter().map(|(&a, &b)| (a, b)));
                    } else {
                        node.edges.targets.insert(target);
                    }
                }
                node.edges
                    .call_spans
                    .retain(|target, _| node.edges.targets.contains(target));
                if let Role::Writer { origin, .. } = node.role {
                    roots.insert(origin);
                }
                (id, node)
            })
            .collect()
    }
    fn flow_link_cells(&mut self, left: &Type, right: &Type, span: Span) {
        let mut pending = vec![(left, right)];
        while let Some((left, right)) = pending.pop() {
            match (left, right) {
                (
                    Type::Fn(lp, lr, lb) | Type::Closure(lp, lr, lb),
                    Type::Fn(rp, rr, rb) | Type::Closure(rp, rr, rb),
                ) => {
                    if let (Some(a), Some(b)) = (
                        lb.as_ref().and_then(|b| b.inferred.as_ref()),
                        rb.as_ref().and_then(|b| b.inferred.as_ref()),
                    ) {
                        for &a in a {
                            for &b in b {
                                if a != b {
                                    self.interaction_flow_nodes
                                        .get_mut(&a)
                                        .expect("active cell")
                                        .aliases
                                        .insert(b);
                                    self.interaction_flow_nodes
                                        .get_mut(&b)
                                        .expect("active cell")
                                        .aliases
                                        .insert(a);
                                    self.flow_seed(a, Some(&clause(b, span)), span);
                                    self.flow_seed(b, Some(&clause(a, span)), span);
                                }
                            }
                        }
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

    pub(super) fn flow_template_cells(&mut self, cells: &[Cell]) -> Vec<Cell> {
        cells
            .iter()
            .map(|cell| {
                let mut proxy = cell.clone();
                proxy.ty =
                    self.flow_version(&cell.ty, cell.binding.declaration, &cell.binding.name, true);
                for id in ids(&proxy.ty) {
                    self.interaction_flow_nodes
                        .get_mut(&id)
                        .expect("registered interaction flow value")
                        .role = Role::Cell;
                }
                self.local.interaction_flow.activations.push(proxy.clone());
                proxy
            })
            .collect()
    }
    pub(super) fn flow_remap_cells(
        &mut self,
        cells: &[Cell],
        cleanup: &Cleanup,
        substitutions: &HashMap<FunctionId, Option<Arc<EffectClause>>>,
        copies: &mut HashMap<FunctionId, FunctionId>,
    ) -> Vec<Cell> {
        cells
            .iter()
            .map(|cell| {
                let mut cell = cell.clone();
                cell.ty = self
                    .flow_instantiate_state(
                        &Snapshot {
                            bindings: vec![Binding {
                                ty: cell.ty.clone(),
                                ..cell.binding.clone()
                            }],
                            reachable: true,
                            cells: Vec::new(),
                        },
                        cleanup,
                        substitutions,
                        copies,
                    )
                    .bindings
                    .remove(0)
                    .ty;
                if let Some(sticky) = cell.sticky.take() {
                    cell.sticky = Some(
                        self.flow_instantiate_state(
                            &Snapshot {
                                bindings: vec![Binding {
                                    ty: sticky,
                                    ..cell.binding.clone()
                                }],
                                reachable: true,
                                cells: Vec::new(),
                            },
                            cleanup,
                            substitutions,
                            copies,
                        )
                        .bindings
                        .remove(0)
                        .ty,
                    );
                }
                cell
            })
            .collect()
    }
    pub(super) fn flow_activate_cleanup(
        &mut self,
        cleanup: &Cleanup,
        input: &Snapshot,
        substitutions: &HashMap<FunctionId, Option<Arc<EffectClause>>>,
        copies: &mut HashMap<FunctionId, FunctionId>,
    ) {
        self.local.interaction_flow.cells = input.cells.clone();
        self.flow_reindex_cells();
        for (&id, node) in &cleanup.protected {
            copies
                .entry(id)
                .or_insert_with(|| self.flow_node(node.span, &node.binding));
        }
        let activated = self.flow_remap_cells(&cleanup.activations, cleanup, substitutions, copies);
        for cell in activated {
            if !self
                .local
                .interaction_flow
                .cells
                .iter()
                .any(|c| c.same_view(&cell))
            {
                self.flow_push_cell(cell.clone());
                self.local.interaction_flow.activations.push(cell);
            }
        }
        for (&old, node) in &cleanup.protected {
            let placeholder = copies[&old];
            let mut mapped = node.clone();
            mapped.edges.targets.clear();
            mapped.aliases = node
                .aliases
                .iter()
                .map(|id| copies.get(id).copied().unwrap_or(*id))
                .collect();
            let id = match node.role {
                Role::Writer { origin, cell } => {
                    let origin = self.flow_instantiate_origin(
                        origin,
                        cleanup,
                        substitutions,
                        copies,
                        node.span,
                    );
                    let cell = copies.get(&cell).copied().unwrap_or(cell);
                    mapped.role = Role::Writer { origin, cell };
                    let canonical = self.flow_writer(origin, cell, node.span);
                    self.flow_seed(placeholder, Some(&clause(canonical, node.span)), node.span);
                    canonical
                }
                _ => placeholder,
            };
            self.merge_flow_nodes(HashMap::from([(id, mapped)]));
            for &target in &node.edges.targets {
                if let Some(bound) = substitutions.get(&target) {
                    self.flow_seed(id, bound.as_ref(), node.span);
                } else {
                    let target = self.flow_instantiate_origin(
                        target,
                        cleanup,
                        substitutions,
                        copies,
                        node.span,
                    );
                    self.flow_seed(id, Some(&clause(target, node.span)), node.span);
                }
            }
        }
        for activation in &cleanup.activations {
            let mapped = self
                .flow_remap_cells(
                    std::slice::from_ref(activation),
                    cleanup,
                    substitutions,
                    copies,
                )
                .remove(0);
            for existing in input.cells.iter().filter(|c| c.matches(&mapped.binding)) {
                self.flow_link_cells(&mapped.ty, &existing.ty, mapped.binding.declaration);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positive_effect_unknown_writer_cycle_stays_unknown() {
        let mut checker = TypeChecker::new();
        let span = Span::dummy();
        let source = checker.flow_node(span, "source");
        let cell = checker.flow_node(span, "cell");
        let writer = checker.flow_writer(source, cell, span);
        checker.flow_seed(source, None, span);
        checker.flow_seed(source, Some(&clause(writer, span)), span);
        checker.flow_materialize_projections();
        assert!(checker.interaction_flow_nodes[&writer].edges.has_unknown);
        assert!(checker.flow_terminal_reads()[&writer].is_empty());
        assert_eq!(checker.interaction_flow_nodes.len(), 3);
    }

    #[test]
    fn positive_effect_writer_cycles_are_finite() {
        for cells in [1, 4, 16] {
            for origins in [1, 4, 16] {
                for unknown in [false, true] {
                    let mut results = Vec::new();
                    for reverse in [false, true] {
                        let mut checker = TypeChecker::new();
                        let span = Span::dummy();
                        let source = checker.flow_node(span, "source");
                        let real: Vec<_> = (0..origins)
                            .map(|n| FunctionId::free(format!("writer{n}")))
                            .collect();
                        let quiet = FunctionId::free("quiet");
                        checker.flow_seed(source, Some(&clause(real[0], span)), span);
                        if unknown {
                            checker.flow_seed(source, None, span);
                        }
                        let mut demands = Vec::new();
                        for _ in 0..cells {
                            let cell = checker.flow_node(span, "cell");
                            let demand = checker.flow_writer(source, cell, span);
                            demands.push(demand);
                            checker.flow_seed(source, Some(&clause(demand, span)), span);
                            let order: Vec<_> = if reverse {
                                (0..origins).rev().collect()
                            } else {
                                (0..origins).collect()
                            };
                            for n in order {
                                let writer = checker.flow_writer(real[n], cell, span);
                                checker.flow_seed(
                                    writer,
                                    Some(&clause(real[(n + 1) % origins], span)),
                                    span,
                                );
                                checker.flow_seed(writer, Some(&clause(quiet, span)), span);
                            }
                        }
                        WORK.with(|n| n.set([0; 5]));
                        checker.flow_materialize_projections();
                        let closure_work = WORK.with(|n| n.get()[3]);
                        let reads = checker.flow_terminal_reads();
                        let terminals = reads[&demands[0]].as_ref().clone();
                        assert!(terminals.contains(&quiet));
                        assert!(real.iter().all(|origin| terminals.contains(origin)));
                        assert!(terminals.iter().all(|id| id.synthetic_kind()
                            != crate::qualified_name::SyntheticKind::InteractionFlow));
                        assert_eq!(
                            checker.interaction_flow_nodes[&demands[0]]
                                .edges
                                .has_unknown,
                            unknown
                        );
                        let nodes = checker.interaction_flow_nodes.len();
                        let edges: usize = checker
                            .interaction_flow_nodes
                            .values()
                            .map(|n| n.edges.targets.len())
                            .sum();
                        let memberships: usize = reads.values().map(|r| r.len()).sum();
                        let bytes = serde_json::to_vec(
                            &checker.interaction_flow_nodes.iter().collect::<Vec<_>>(),
                        )
                        .unwrap()
                        .len();
                        assert!(nodes <= 1 + cells * (origins + 3));
                        assert!(memberships <= nodes * (origins + 1));
                        assert!(closure_work <= 8 * (edges + nodes) * (origins + 2));
                        eprintln!(
                            "writer closure cells={cells} origins={origins} unknown={unknown} reverse={reverse} nodes={nodes} edges={edges} memberships={memberships} delta_attempts={closure_work} bytes={bytes}"
                        );
                        results.push(terminals);
                    }
                    assert_eq!(results[0], results[1]);
                }
            }
        }
    }
}
