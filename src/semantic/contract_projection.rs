//! Complete semantic inputs for descriptive current-revision effect refinement.
//! Provider contract solutions remain independent of this projection.
use super::call_graph::{CallGraph, CallProjection, CheckedDispatch};
use super::effects::{EffectEquation, EffectFacts, EffectProblem, RuntimeEffects};
use super::ids::FunctionId;
use crate::compiler_db::effects::EffectWitness;
use crate::diagnostics::Span;
use crate::module::UnitId;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    Own,
    ExportedRoot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reference {
    Callable {
        unit: UnitId,
        owner: FunctionId,
        role: Role,
    },
    Opaque,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Inputs {
    pub(crate) equations: im::OrdMap<FunctionId, std::sync::Arc<EffectEquation<EffectWitness>>>,
    pub(crate) references: im::HashMap<FunctionId, Reference>,
    pub(crate) dispatch: im::HashMap<FunctionId, std::sync::Arc<HashMap<CheckedDispatch, Span>>>,
    pub(crate) terminals: im::HashSet<FunctionId>,
    pub(crate) own: im::HashMap<FunctionId, FunctionId>,
    pub(crate) roots: im::HashMap<FunctionId, FunctionId>,
}

struct Capture {
    terminals: im::HashSet<FunctionId>,
    problem: EffectProblem<EffectWitness>,
    references: HashMap<FunctionId, Reference>,
    dispatch: HashMap<FunctionId, HashMap<CheckedDispatch, Span>>,
}

/// One semantic seed producer feeds the provider and optional final view.
/// Foreign terminal summaries and future-dispatch boundaries are explicitly
/// separate from local seeds before any effects can become indistinguishable.
pub(crate) struct Problem {
    provider: EffectProblem<EffectWitness>,
    capture: Option<Capture>,
    unknown: RuntimeEffects,
}

impl Problem {
    pub(crate) fn new(
        provider: EffectProblem<EffectWitness>,
        capture: bool,
        unknown: RuntimeEffects,
    ) -> Self {
        let capture = capture.then(|| Capture {
            problem: provider.clone(),
            references: HashMap::new(),
            dispatch: HashMap::new(),
            terminals: Default::default(),
        });
        Self {
            provider,
            capture,
            unknown,
        }
    }

    pub(crate) fn body(mut self, id: FunctionId) -> Self {
        self.provider = self.provider.body(id);
        if let Some(capture) = &mut self.capture {
            // A symbolic parameter group needs its producer's ownership and
            // binding proof before it can participate in an absence proof.
            let next = if super::param_effects::Judgment::is_judgment_node(&id) {
                std::mem::take(&mut capture.problem).seed(id, self.unknown, None)
            } else {
                std::mem::take(&mut capture.problem).body(id)
            };
            capture.problem = next;
        }
        self
    }

    pub(crate) fn seed(
        mut self,
        id: FunctionId,
        effects: RuntimeEffects,
        witness: Option<EffectWitness>,
    ) -> Self {
        if let Some(capture) = &mut self.capture
            && !capture.references.contains_key(&id)
        {
            capture.problem =
                std::mem::take(&mut capture.problem).seed(id, effects, witness.clone());
        }
        self.provider = self.provider.seed(id, effects, witness);
        self
    }

    pub(crate) fn terminal(mut self, id: FunctionId, effects: RuntimeEffects) -> Self {
        if let Some(capture) = &mut self.capture {
            capture.terminals.insert(id);
        }
        self.seed(id, effects, None)
    }

    pub(crate) fn reference(mut self, id: FunctionId, reference: Reference) -> Self {
        if let Some(capture) = &mut self.capture {
            capture.references.insert(id, reference);
            let effects = if reference == Reference::Opaque {
                self.unknown
            } else {
                RuntimeEffects::NONE
            };
            capture.problem = std::mem::take(&mut capture.problem).seed(id, effects, None);
        }
        self
    }

    pub(crate) fn boundary(
        mut self,
        id: FunctionId,
        dispatch: CheckedDispatch,
        span: Span,
    ) -> Self {
        if let Some(capture) = &mut self.capture {
            capture
                .dispatch
                .entry(id)
                .or_default()
                .entry(dispatch)
                .and_modify(|old| *old = (*old).min(span))
                .or_insert(span);
        }
        self
    }

    pub(crate) fn provider_seed(
        mut self,
        id: FunctionId,
        effects: RuntimeEffects,
        witness: Option<EffectWitness>,
    ) -> Self {
        self.provider = self.provider.seed(id, effects, witness);
        self
    }

    pub(crate) fn inputs(&self, graph: &CallGraph) -> Option<Inputs> {
        let capture = self.capture.as_ref()?;
        let mut current = CallGraph::default();
        let mut dispatch = capture.dispatch.clone();
        for (&owner, original) in graph.iter() {
            let mut sites = original.clone();
            if let Some(projection) = original.projection.as_ref().filter(|projection| {
                projection
                    .direct_targets
                    .union(&projection.virtual_targets)
                    .copied()
                    .eq(original.targets.iter().copied())
                    && (projection.virtual_targets.is_empty() || !projection.dispatch.is_empty())
            }) {
                let CallProjection {
                    direct_targets,
                    direct_spawned_only,
                    boundary_unknown_only,
                    ..
                } = projection.as_ref();
                sites.targets = direct_targets.clone();
                sites.spawned_only = direct_spawned_only.clone();
                if *boundary_unknown_only && !projection.dispatch.is_empty() {
                    sites.has_unknown = false;
                }
                let slots = dispatch.entry(owner).or_default();
                for (slot, span) in &projection.dispatch {
                    slots
                        .entry(slot.clone())
                        .and_modify(|old| *old = (*old).min(*span))
                        .or_insert(*span);
                }
            } else if original.projection.is_some() || !original.virtual_calls.is_empty() {
                sites.has_unknown = true;
            }
            current.merge(owner, sites);
        }
        Some(Inputs {
            equations: capture
                .problem
                .equations(&current)
                .into_iter()
                .filter(|(id, _)| !unsupported(*id))
                .map(|(id, e)| (id, std::sync::Arc::new(e)))
                .collect(),
            references: capture.references.iter().map(|(&id, &r)| (id, r)).collect(),
            dispatch: dispatch
                .into_iter()
                .filter(|(id, _)| !unsupported(*id))
                .map(|(id, slots)| (id, std::sync::Arc::new(slots)))
                .collect(),
            terminals: capture.terminals.clone(),
            ..Default::default()
        })
    }

    pub(crate) fn solve_reachable(self, graph: &CallGraph) -> EffectFacts<EffectWitness> {
        self.provider.solve_reachable(graph)
    }
}

impl Inputs {
    pub(crate) fn retire(&mut self, owner: FunctionId) {
        self.equations.remove(&owner);
        self.references.remove(&owner);
        self.dispatch.remove(&owner);
        self.terminals.remove(&owner);
        self.own.remove(&owner);
        self.roots.remove(&owner);
    }

    /// Ordinary owners are independent. Judgment nodes are never reusable
    /// evidence here: every edge into one remains an unknown terminal.
    pub(crate) fn replace_owners(
        &mut self,
        owners: &[(FunctionId, FunctionId)],
        replacement: Option<&Self>,
    ) {
        for &(owner, source) in owners {
            self.retire(owner);
            let Some(next) = replacement else {
                continue;
            };
            if let Some(equation) = next.equations.get(&source) {
                self.equations
                    .insert(owner, std::sync::Arc::clone(equation));
            }
            if let Some(reference) = next.references.get(&source) {
                self.references.insert(owner, *reference);
            }
            if let Some(dispatch) = next.dispatch.get(&source) {
                self.dispatch.insert(owner, std::sync::Arc::clone(dispatch));
            }
            if let Some(&own) = next.own.get(&source) {
                self.own
                    .insert(owner, if own == source { owner } else { own });
            }
            if let Some(&root) = next.roots.get(&source) {
                self.roots
                    .insert(owner, if root == source { owner } else { root });
            }
        }
        if let Some(next) = replacement {
            // Terminal foreign and intrinsic references have no owned body.
            // Do not replace retained ordinary equations with a region's view.
            for (&id, equation) in &next.equations {
                if unsupported(id)
                    || self.roots.contains_key(&id)
                    || (next.roots.contains_key(&id) && !next.terminals.contains(&id))
                {
                    continue;
                }
                if next.terminals.contains(&id) {
                    self.terminals.insert(id);
                }
                self.equations.insert(id, std::sync::Arc::clone(equation));
                match next.references.get(&id) {
                    Some(reference) => {
                        self.references.insert(id, *reference);
                    }
                    None => {
                        self.references.remove(&id);
                    }
                }
            }
        }
    }
}

/// These shared analysis nodes do not yet have independently replaceable
/// producer ownership. Missing edges into them are explicit unknowns.
pub(crate) fn unsupported(id: FunctionId) -> bool {
    use crate::qualified_name::SyntheticKind;
    matches!(
        id.synthetic_kind(),
        SyntheticKind::Judgment
            | SyntheticKind::ContractArity
            | SyntheticKind::ContractInto
            | SyntheticKind::Dispatch
            | SyntheticKind::Indirect { .. }
    )
}

impl Inputs {
    /// Once per accepted batch, retire unreferenced imported terminals. This
    /// does not rescan a unit for each replaced owner or each changed region.
    pub(crate) fn compact(&mut self) {
        let mut live = std::collections::HashSet::new();
        let mut work: Vec<_> = self
            .roots
            .values()
            .chain(self.own.values())
            .copied()
            .collect();
        while let Some(id) = work.pop() {
            if unsupported(id) || !live.insert(id) {
                continue;
            }
            if let Some(equation) = self.equations.get(&id) {
                work.extend(equation.edges.iter().map(|e| e.0));
            }
        }
        let retired: Vec<_> = self
            .equations
            .keys()
            .filter(|id| !live.contains(id))
            .copied()
            .collect();
        for id in retired {
            self.equations.remove(&id);
        }
        self.terminals.retain(|id| live.contains(id));
        self.references.retain(|id, _| live.contains(id));
        self.dispatch.retain(|id, _| live.contains(id));
    }
}
