//! Persistent current-revision projection. Ordinary batches touch only their
//! changed inputs, mapping readers, solver region and output roots.
use super::*;

type ReferenceKey = (UnitId, FunctionId, Role);

#[derive(Default)]
pub(in crate::compiler_db::effects) struct Cache {
    state: Option<Arc<State>>,
    dirty: HashSet<UnitId>,
    structural: bool,
}

impl Cache {
    pub(in crate::compiler_db::effects) fn accepted(state: Arc<State>) -> Self {
        Self {
            state: Some(state),
            ..Self::default()
        }
    }
}

#[derive(Clone, Default)]
pub(in crate::compiler_db::effects) struct State {
    inputs: im::HashMap<UnitId, Arc<Inputs>>,
    solution: EffectSolution<EffectWitness>,
    facts: Arc<Facts>,
    references: im::OrdMap<ReferenceKey, im::OrdSet<Target>>,
    roots: im::OrdMap<FunctionId, im::OrdSet<Target>>,
    bindings: im::OrdMap<Target, im::OrdSet<ReferenceKey>>,
    dispatch: im::OrdMap<FunctionId, Arc<EffectEquation<EffectWitness>>>,
    defined: im::OrdSet<FunctionId>,
    incoming: im::OrdMap<FunctionId, im::OrdSet<FunctionId>>,
}

pub(crate) fn changed_keys<'a, K: Clone + Ord, V: PartialEq>(
    before: &'a im::OrdMap<K, V>,
    after: &'a im::OrdMap<K, V>,
) -> impl Iterator<Item = K> + 'a {
    before
        .diff(after)
        .inspect(|_| crate::query_stats::add(crate::query_stats::Counter::ProjectionInputs, 1))
        .map(|item| match item {
            im::ordmap::DiffItem::Add(key, _) | im::ordmap::DiffItem::Remove(key, _) => key.clone(),
            im::ordmap::DiffItem::Update { new: (key, _), .. } => key.clone(),
        })
}

fn reference_key(reference: &Reference) -> Option<ReferenceKey> {
    match reference {
        Reference::Callable { unit, owner, role } => Some((*unit, *owner, *role)),
        Reference::Opaque => None,
    }
}

fn remove_reader<K: Clone + Ord, V: Clone + Ord>(
    index: &mut im::OrdMap<K, im::OrdSet<V>>,
    key: &K,
    reader: &V,
) {
    if let Some(readers) = index.get_mut(key) {
        readers.remove(reader);
        if readers.is_empty() {
            index.remove(key);
        }
    }
}

impl EffectQueries {
    pub(crate) fn invalidate_contract_projection(&self) {
        let mut cache = self.contract_projection_solution.borrow_mut();
        cache.state = None;
        cache.structural = true;
        cache.dirty.clear();
    }

    pub(in crate::compiler_db::effects) fn touch_contract_projection(&self, unit: UnitId) {
        self.contract_projection_solution
            .borrow_mut()
            .dirty
            .insert(unit);
    }

    pub(crate) fn current_contract_effects(&self) -> Arc<Facts> {
        Arc::clone(&self.current_projection_state().facts)
    }

    pub(in crate::compiler_db::effects) fn current_projection_state(&self) -> Arc<State> {
        let (previous, dirty, structural) = {
            let cache = self.contract_projection_solution.borrow();
            if !cache.structural
                && cache.dirty.is_empty()
                && let Some(state) = &cache.state
            {
                return Arc::clone(state);
            }
            (cache.state.clone(), cache.dirty.clone(), cache.structural)
        };
        let previous = previous.or_else(|| {
            (!structural)
                .then(|| {
                    self.fallback
                        .as_ref()
                        .map(|base| base.current_projection_state())
                })
                .flatten()
        });
        let state = if let Some(previous) = previous {
            if dirty.is_empty() {
                previous
            } else {
                let updates: Vec<_> = dirty
                    .into_iter()
                    .map(|unit| (unit, self.projection_unit(unit).unwrap_or_default()))
                    .collect();
                match previous.update(&updates) {
                    Some(next) => Arc::new(next),
                    None => Arc::new(self.cold_projection()),
                }
            }
        } else {
            Arc::new(self.cold_projection())
        };
        self.contract_projection_solution
            .replace(Cache::accepted(Arc::clone(&state)));
        state
    }

    fn cold_projection(&self) -> State {
        let mut inputs = HashMap::new();
        self.projection_inputs(&mut inputs);
        crate::query_stats::add(
            crate::query_stats::Counter::ProjectionCold,
            1 + inputs.len()
                + inputs
                    .values()
                    .map(|input| input.equations.len())
                    .sum::<usize>(),
        );
        let mut dispatch = BTreeMap::new();
        for (&unit, input) in &inputs {
            for (&owner, slots) in &input.dispatch {
                if slots.is_empty() {
                    continue;
                }
                dispatch.insert(
                    qualified(unit, owner),
                    EffectEquation {
                        seed: EffectSummary::default(),
                        edges: vec![],
                    },
                );
            }
        }
        self.project_dispatch(&inputs, &mut dispatch);
        let mut state = State {
            inputs: inputs.into_iter().collect(),
            dispatch: dispatch
                .into_iter()
                .map(|(id, eq)| (id, Arc::new(eq)))
                .collect(),
            ..State::default()
        };
        let mut equations: BTreeMap<_, _> = state
            .dispatch
            .iter()
            .map(|(&id, eq)| (id, eq.as_ref().clone()))
            .collect();
        for (&unit, input) in &state.inputs {
            for (&owner, &root) in &input.roots {
                state
                    .roots
                    .entry(qualified(unit, root))
                    .or_default()
                    .insert((unit, owner));
            }
            for (role, mapping) in [(Role::Own, &input.own), (Role::ExportedRoot, &input.roots)] {
                for (&owner, &root) in mapping {
                    state
                        .bindings
                        .entry((unit, root))
                        .or_default()
                        .insert((unit, owner, role));
                }
            }
            for (&id, reference) in &input.references {
                if let Some(key) = reference_key(reference) {
                    state.references.entry(key).or_default().insert((unit, id));
                }
            }
            for &id in input.equations.keys().chain(
                input
                    .dispatch
                    .iter()
                    .filter_map(|(id, slots)| (!slots.is_empty()).then_some(id)),
            ) {
                equations.insert(qualified(unit, id), state.assemble(unit, id));
            }
        }
        state.defined = equations.keys().copied().collect();
        let missing: Vec<_> = equations
            .values()
            .flat_map(|eq| &eq.edges)
            .map(|edge| edge.0)
            .filter(|id| !equations.contains_key(id))
            .collect();
        for id in missing {
            equations.insert(id, unknown());
        }
        for (&id, eq) in &equations {
            for &(target, _) in &eq.edges {
                state.incoming.entry(target).or_default().insert(id);
            }
        }
        state.solution.apply_delta(
            equations
                .into_iter()
                .map(|(id, eq)| (id, Some(eq)))
                .collect(),
        );
        let mut facts = Facts::new();
        for (&root, owners) in &state.roots {
            for &owner in owners {
                facts.insert(owner, state.summary(root));
            }
        }
        state.facts = Arc::new(facts);
        state
    }
}

impl State {
    fn summary(&self, root: FunctionId) -> EffectSummary<EffectWitness> {
        self.solution
            .facts
            .get(&root)
            .cloned()
            .unwrap_or_else(|| unknown().seed)
    }

    fn assemble(&self, unit: UnitId, id: FunctionId) -> EffectEquation<EffectWitness> {
        let input = &self.inputs[&unit];
        let original = input
            .equations
            .get(&id)
            .filter(|_| !crate::semantic::contract_projection::unsupported(id));
        crate::query_stats::add(
            crate::query_stats::Counter::ProjectionEquations,
            1 + original.map_or(0, |eq| eq.edges.len()),
        );
        let mut equation = original.map_or_else(unknown, |eq| eq.as_ref().clone());
        for (target, _) in &mut equation.edges {
            *target = qualified(unit, *target);
        }
        if original.is_some()
            && let Some(reference) = input.references.get(&id)
        {
            let target = reference_key(reference).and_then(|(provider, owner, role)| {
                let input = self.inputs.get(&provider)?;
                let root = match role {
                    Role::Own => input.own.get(&owner),
                    Role::ExportedRoot => input.roots.get(&owner),
                }?;
                input
                    .equations
                    .contains_key(root)
                    .then(|| qualified(provider, *root))
            });
            if let Some(target) = target {
                equation.edges.push((
                    target,
                    RuntimeEffects::ALL.union(RuntimeEffects::MAY_CHECKED_PANIC),
                ));
            } else {
                equation = unknown();
            }
        }
        if let Some(dispatch) = self.dispatch.get(&qualified(unit, id)) {
            for bit in crate::semantic::effects::witnessed_effects() {
                if dispatch.seed.intersects(bit) {
                    equation.seed.add_effect(bit, dispatch.seed.witness(bit));
                }
            }
            equation.edges.extend_from_slice(&dispatch.edges);
        }
        equation
    }

    fn update(&self, updates: &[(UnitId, Arc<Inputs>)]) -> Option<Self> {
        let empty = Inputs::default();
        let mut next = self.clone();
        let mut changed = HashSet::new();
        let mut mappings = HashSet::new();
        let mut owners = HashSet::new();
        for (unit, input) in updates {
            let old = self.inputs.get(unit).map(Arc::as_ref).unwrap_or(&empty);
            // A different set of checked dispatch slots requires the shared
            // declaration index to be rebuilt. Source spans do not affect it.
            if changed_keys(&old.dispatch, &input.dispatch).any(|id| {
                match (old.dispatch.get(&id), input.dispatch.get(&id)) {
                    (Some(a), Some(b)) => {
                        a.len() != b.len() || a.keys().any(|key| !b.contains_key(key))
                    }
                    (Some(slots), None) | (None, Some(slots)) => !slots.is_empty(),
                    (None, None) => false,
                }
            }) {
                return None;
            }
            for id in changed_keys(&old.equations, &input.equations)
                .chain(changed_keys(&old.references, &input.references))
            {
                changed.insert((*unit, id));
                if let Some(key) = old.references.get(&id).and_then(reference_key) {
                    remove_reader(&mut next.references, &key, &(*unit, id));
                }
                if let Some(key) = input.references.get(&id).and_then(reference_key) {
                    next.references.entry(key).or_default().insert((*unit, id));
                }
                // A mapping can be unchanged while its equation appears or
                // disappears. Its readers must still lose/regain that proof.
                if old.equations.contains_key(&id) != input.equations.contains_key(&id) {
                    mappings.extend(
                        self.bindings
                            .get(&(*unit, id))
                            .into_iter()
                            .flatten()
                            .copied(),
                    );
                }
            }
            for (role, old_map, new_map) in [
                (Role::Own, &old.own, &input.own),
                (Role::ExportedRoot, &old.roots, &input.roots),
            ] {
                for owner in changed_keys(old_map, new_map) {
                    let key = (*unit, owner, role);
                    mappings.insert(key);
                    if let Some(root) = old_map.get(&owner) {
                        remove_reader(&mut next.bindings, &(*unit, *root), &key);
                    }
                    if let Some(root) = new_map.get(&owner) {
                        next.bindings.entry((*unit, *root)).or_default().insert(key);
                    }
                    if role == Role::ExportedRoot {
                        owners.insert((*unit, owner));
                        if let Some(root) = old_map.get(&owner) {
                            remove_reader(
                                &mut next.roots,
                                &qualified(*unit, *root),
                                &(*unit, owner),
                            );
                        }
                        if let Some(root) = new_map.get(&owner) {
                            next.roots
                                .entry(qualified(*unit, *root))
                                .or_default()
                                .insert((*unit, owner));
                        }
                    }
                }
            }
            next.inputs.insert(*unit, Arc::clone(input));
        }
        for mapping in mappings {
            changed.extend(next.references.get(&mapping).into_iter().flatten().copied());
        }
        let mut equations = BTreeMap::new();
        for (unit, id) in changed {
            let qualified = qualified(unit, id);
            let equation = if next.inputs[&unit].equations.contains_key(&id)
                || next.inputs[&unit]
                    .dispatch
                    .get(&id)
                    .is_some_and(|slots| !slots.is_empty())
            {
                Some(next.assemble(unit, id))
            } else {
                None
            };
            if equation.is_some() {
                next.defined.insert(qualified);
            } else {
                next.defined.remove(&qualified);
            }
            if self.solution.equation(qualified) != equation.as_ref() {
                equations.insert(qualified, equation);
            }
        }
        let mut targets = HashSet::new();
        for (&id, eq) in &equations {
            targets.insert(id);
            for &(target, _) in self
                .solution
                .equation(id)
                .into_iter()
                .flat_map(|eq| &eq.edges)
            {
                remove_reader(&mut next.incoming, &target, &id);
                targets.insert(target);
            }
            for &(target, _) in eq.iter().flat_map(|eq| &eq.edges) {
                next.incoming.entry(target).or_default().insert(id);
                targets.insert(target);
            }
        }
        for target in targets {
            if !next.defined.contains(&target) {
                if next.incoming.contains_key(&target) {
                    if self.solution.equation(target) != Some(&unknown()) {
                        equations.insert(target, Some(unknown()));
                    } else {
                        equations.remove(&target);
                    }
                } else if self.solution.equation(target).is_some() {
                    equations.insert(target, None);
                } else {
                    equations.remove(&target);
                }
            }
        }
        let Ok(()) = next
            .solution
            .apply_region(equations.into_iter().collect(), || {
                Ok::<_, std::convert::Infallible>(())
            });
        for id in &next.solution.affected {
            owners.extend(next.roots.get(id).into_iter().flatten().copied());
        }
        let mut facts = self.facts.as_ref().clone();
        crate::query_stats::add(crate::query_stats::Counter::ProjectionRoots, owners.len());
        for (unit, owner) in owners {
            if let Some(root) = next.inputs[&unit].roots.get(&owner) {
                let summary = next.summary(qualified(unit, *root));
                if facts.get(&(unit, owner)) != Some(&summary) {
                    facts.insert((unit, owner), summary);
                }
            } else {
                facts.remove(&(unit, owner));
            }
        }
        next.facts = Arc::new(facts);
        Some(next)
    }
}

#[cfg(test)]
#[path = "retained_tests.rs"]
mod tests;
