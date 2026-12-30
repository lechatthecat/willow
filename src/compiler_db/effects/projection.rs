//! Resolve descriptive contract equations against the checked revision.
use super::*;
use crate::semantic::call_graph::DispatchKind;
use crate::semantic::contract_projection::{Inputs, Reference, Role};
use crate::semantic::effects::{EffectEquation, EffectSolution, EffectSummary};
use crate::semantic::ids::TypeId;
use crate::semantic::param_effects::Judged;
use std::collections::{BTreeMap, BTreeSet};

type Target = (UnitId, FunctionId);
pub(crate) type Facts = im::OrdMap<Target, EffectSummary<EffectWitness>>;

mod retained;
pub(super) use retained::Cache;
pub(crate) use retained::changed_keys;
type ClassKey = (UnitId, TypeId);
type ClassQuery = (ClassKey, String);
type InterfaceQuery = (Target, Option<String>);

fn qualified(unit: UnitId, id: FunctionId) -> FunctionId {
    FunctionId::free_from_source_name(&format!("$current_unit{}::{id}", unit.0))
}
fn unknown() -> EffectEquation<EffectWitness> {
    EffectEquation {
        seed: EffectSummary::new(
            RuntimeEffects::ALL.union(RuntimeEffects::MAY_CHECKED_PANIC),
            None,
        ),
        edges: vec![],
    }
}
fn union(
    targets: impl IntoIterator<Item = FunctionId>,
    incomplete: bool,
) -> EffectEquation<EffectWitness> {
    let edges: Vec<_> = targets
        .into_iter()
        .map(|id| {
            (
                id,
                RuntimeEffects::ALL.union(RuntimeEffects::MAY_CHECKED_PANIC),
            )
        })
        .collect();
    let seed = if incomplete || edges.is_empty() {
        unknown().seed
    } else {
        EffectSummary::default()
    };
    EffectEquation { seed, edges }
}

impl EffectQueries {
    fn projection_inputs(&self, result: &mut HashMap<UnitId, Arc<Inputs>>) {
        if let Some(previous) = &self.fallback {
            previous.projection_inputs(result);
        }
        result.extend(
            self.contract_projection
                .borrow()
                .iter()
                .map(|(&unit, inputs)| (unit, Arc::clone(inputs))),
        );
    }

    pub(crate) fn projection_unit(&self, unit: UnitId) -> Option<Arc<Inputs>> {
        self.contract_projection
            .borrow()
            .get(&unit)
            .cloned()
            .or_else(|| self.fallback.as_ref()?.projection_unit(unit))
    }

    pub(crate) fn replace_projection_owners(
        &self,
        unit: UnitId,
        owners: &[(FunctionId, FunctionId)],
        region: &Self,
    ) {
        let previous = self.projection_unit(unit).unwrap_or_default();
        let mut next = previous.as_ref().clone();
        let replacement = region.contract_projection.borrow().get(&unit).cloned();
        next.replace_owners(owners, replacement.as_deref());
        self.contract_projection
            .borrow_mut()
            .insert(unit, Arc::new(next));
        self.touch_contract_projection(unit);
    }

    fn project_dispatch(
        &self,
        inputs: &HashMap<UnitId, Arc<Inputs>>,
        equations: &mut BTreeMap<FunctionId, EffectEquation<EffectWitness>>,
    ) {
        let mut base = self;
        while let Some(previous) = &base.fallback {
            base = previous;
        }
        let inventories: Option<HashMap<_, _>> = base
            .names
            .values()
            .copied()
            .chain([UnitId::ENTRY])
            .collect::<HashSet<_>>()
            .into_iter()
            .map(|unit| Some((unit, self.wait_inventory(unit)?)))
            .collect();
        let mut classes = Vec::new();
        let mut interfaces: HashMap<Target, HashMap<FunctionId, Option<BTreeSet<String>>>> =
            HashMap::new();
        let mut incomplete_interfaces = HashSet::new();
        if let Some(inventories) = &inventories {
            for (&unit, inventory) in inventories {
                for class in inventory.classes.values() {
                    classes.push(crate::semantic::dispatch_forest::Class {
                        key: (unit, class.name),
                        base: class.base.map(|name| {
                            self.wait_class(unit, name, &inventory.imports)
                                .unwrap_or((unit, name))
                        }),
                        methods: class
                            .methods
                            .iter()
                            .map(|&id| (id.name().to_string(), qualified(unit, id)))
                            .collect(),
                    });
                }
                for (&method, targets) in &inventory.interfaces {
                    let Some(method) = self.wait_target(unit, method, &inventory.imports) else {
                        continue;
                    };
                    let union = interfaces.entry(method).or_default();
                    for (target, selection) in targets {
                        let Some((provider, target)) =
                            self.wait_target(unit, *target, &inventory.imports)
                        else {
                            incomplete_interfaces.insert(method);
                            continue;
                        };
                        selection.record(union, qualified(provider, target));
                    }
                }
            }
        }
        let mut class_queries = HashSet::new();
        let mut interface_queries = HashSet::new();
        let mut sites = Vec::new();
        for (&unit, input) in inputs {
            for (&owner, slots) in &input.dispatch {
                for slot in slots.keys() {
                    let selection = inventories.as_ref().and_then(|inventories| {
                        let inventory = inventories.get(&unit)?;
                        if base.in_dependency_package(unit) {
                            return None;
                        }
                        match &slot.kind {
                            DispatchKind::Class {
                                receiver, method, ..
                            } => {
                                let query = (
                                    self.wait_class(unit, *receiver, &inventory.imports)?,
                                    method.clone(),
                                );
                                class_queries.insert(query.clone());
                                Some(Selection::Class(query))
                            }
                            DispatchKind::Interface { method, key } => {
                                let query = (
                                    self.wait_target(unit, *method, &inventory.imports)?,
                                    key.clone(),
                                );
                                interface_queries.insert(query.clone());
                                Some(Selection::Interface(query))
                            }
                            DispatchKind::Static => None,
                        }
                    });
                    sites.push((qualified(unit, owner), slot.spawned, selection));
                }
            }
        }
        let forest = crate::semantic::dispatch_forest::complete(&classes, &class_queries);
        let ids: Vec<_> = forest
            .unions
            .iter()
            .map(|node| {
                let (unit, class) = classes[node.class].key;
                FunctionId::free_from_source_name(&format!(
                    "$current_class{}::{class}::{}",
                    unit.0, node.method
                ))
            })
            .collect();
        for (i, node) in forest.unions.iter().enumerate() {
            equations.insert(
                ids[i],
                union(
                    node.implementation
                        .into_iter()
                        .chain(node.children.iter().map(|&child| ids[child])),
                    node.incomplete,
                ),
            );
        }
        let interface_ids = interface_unions(
            interfaces,
            incomplete_interfaces,
            interface_queries,
            equations,
        );
        for (owner, spawned, selection) in sites {
            let target = match selection {
                Some(Selection::Class(query)) => forest.queries.get(&query).map(|&i| ids[i]),
                Some(Selection::Interface(query)) => interface_ids.get(&query).copied(),
                None => None,
            };
            let equation = equations.entry(owner).or_insert_with(unknown);
            if let Some(target) = target {
                let mask = RuntimeEffects::ALL.union(RuntimeEffects::MAY_CHECKED_PANIC);
                equation.edges.push((
                    target,
                    if spawned {
                        mask.difference(RuntimeEffects::MAY_SUSPEND)
                    } else {
                        mask
                    },
                ));
            } else {
                equation.seed.add_effect(
                    RuntimeEffects::ALL.union(RuntimeEffects::MAY_CHECKED_PANIC),
                    None,
                );
            }
        }
    }
}

enum Selection {
    Class(ClassQuery),
    Interface(InterfaceQuery),
}

fn interface_unions(
    interfaces: HashMap<Target, HashMap<FunctionId, Option<BTreeSet<String>>>>,
    incomplete: HashSet<Target>,
    requested: HashSet<InterfaceQuery>,
    equations: &mut BTreeMap<FunctionId, EffectEquation<EffectWitness>>,
) -> HashMap<InterfaceQuery, FunctionId> {
    let mut indexes = HashMap::new();
    for (method, members) in interfaces {
        let mut all = BTreeSet::new();
        let mut wild = BTreeSet::new();
        let mut keyed: HashMap<String, BTreeSet<_>> = HashMap::new();
        for (target, keys) in members {
            all.insert(target);
            if let Some(keys) = keys {
                for key in keys {
                    keyed.entry(key).or_default().insert(target);
                }
            } else {
                wild.insert(target);
            }
        }
        let wild_id = FunctionId::free_from_source_name(&format!(
            "$current_interface_wild{}::{}",
            method.0.0, method.1
        ));
        let has_wild = !wild.is_empty();
        equations.insert(wild_id, union(wild, incomplete.contains(&method)));
        let all_id = FunctionId::free_from_source_name(&format!(
            "$current_interface_all{}::{}",
            method.0.0, method.1
        ));
        equations.insert(all_id, union(all, incomplete.contains(&method)));
        indexes.insert(method, (all_id, has_wild.then_some(wild_id), keyed));
    }
    let mut result = HashMap::new();
    for (method, key) in requested {
        let id = FunctionId::free_from_source_name(&format!(
            "$current_interface{}::{}::{key:?}",
            method.0.0, method.1
        ));
        let mut targets = Vec::new();
        if let Some((all, wild, keyed)) = indexes.get(&method) {
            if let Some(key) = &key {
                targets.extend(keyed.get(key).into_iter().flatten().copied());
                targets.extend(wild);
                // A missing closed membership is unavailable, never an empty proof.
            } else {
                targets.push(*all);
            }
        }
        equations.insert(id, union(targets, incomplete.contains(&method)));
        result.insert((method, key), id);
    }
    result
}

pub(crate) fn refine(original: Judged, projected: &EffectSummary<EffectWitness>) -> Judged {
    let mut result = original;
    for bit in crate::semantic::effects::witnessed_effects() {
        if original.unknown & bit.bits() == 0 {
            continue;
        }
        if !projected.intersects(bit) {
            result.unknown &= !bit.bits();
        } else if projected
            .witness(bit)
            .is_some_and(EffectWitness::is_concrete)
        {
            result.unknown &= !bit.bits();
            result.bound |= bit.bits();
        }
    }
    result
}

#[cfg(test)]
#[path = "projection_tests.rs"]
mod tests;
