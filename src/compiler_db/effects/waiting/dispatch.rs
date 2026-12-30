//! Complete dynamic waiting calls from the current declaration producers.
use super::*;
use crate::semantic::ids::TypeId;
use crate::semantic::wait_summary::{
    Control, Term,
    dispatch::{Inventory, Kind},
};
use std::collections::BTreeSet;

type Target = (UnitId, FunctionId);
type ClassKey = (UnitId, TypeId);
type ClassQuery = (ClassKey, String);
pub(super) type Controls =
    HashMap<(FunctionId, usize), (UnitId, Kind, Arc<HashMap<String, String>>)>;

impl EffectQueries {
    pub(crate) fn require_wait_declarations(&self) -> anyhow::Result<()> {
        let mut base = self;
        while let Some(previous) = &base.fallback {
            base = previous;
        }
        for unit in base.names.values().copied().chain([UnitId::ENTRY]) {
            anyhow::ensure!(
                self.wait_inventory(unit).is_some(),
                "missing completed waiting declaration producer"
            );
        }
        Ok(())
    }

    pub(crate) fn wait_inventory(&self, unit: UnitId) -> Option<Arc<Inventory>> {
        self.wait_declarations
            .borrow()
            .get(&unit)
            .cloned()
            .or_else(|| self.fallback.as_ref()?.wait_inventory(unit))
    }

    pub(crate) fn validate_wait_inventory(
        &self,
        unit: UnitId,
        fragment: &Inventory,
    ) -> anyhow::Result<()> {
        let accepted = self
            .wait_inventory(unit)
            .ok_or_else(|| anyhow::anyhow!("missing final waiting declarations"))?;
        for (name, class) in &fragment.classes {
            let old = accepted.classes.get(name).ok_or_else(|| {
                anyhow::anyhow!("new waiting dispatch class {name} needs its declaration producer")
            })?;
            anyhow::ensure!(
                class.base == old.base && class.methods.is_subset(&old.methods),
                "changed waiting dispatch declaration needs its full producer"
            );
        }
        anyhow::ensure!(
            fragment
                .interfaces
                .keys()
                .all(|id| accepted.interfaces.contains_key(id)),
            "new waiting interface needs its declaration producer"
        );
        Ok(())
    }

    fn wait_target(
        &self,
        unit: UnitId,
        target: FunctionId,
        imports: &HashMap<String, String>,
    ) -> Option<Target> {
        // Region lookup deliberately preserves unit-local interface aliases
        // as runtime leaves. Declaration identity must instead name the same
        // provider in a cold and retained revision.
        let mut declarations = self;
        while let Some(previous) = &declarations.fallback {
            declarations = previous;
        }
        declarations
            .external_target(unit, &target, imports)
            .or_else(|| target.namespace().is_none().then_some((unit, target)))
    }

    fn wait_class(
        &self,
        unit: UnitId,
        class: TypeId,
        imports: &HashMap<String, String>,
    ) -> Option<ClassKey> {
        let (unit, method) =
            self.wait_target(unit, FunctionId::method(class, "$wait_type"), imports)?;
        Some((unit, method.owner_type()?))
    }

    pub(super) fn complete_wait_dispatch(
        &self,
        summaries: &mut HashMap<FunctionId, Summary>,
        names: &mut HashMap<FunctionId, String>,
        controls: &Controls,
    ) -> (bool, HashSet<FunctionId>, HashSet<FunctionId>) {
        let mut base = self;
        while let Some(previous) = &base.fallback {
            base = previous;
        }
        let required: HashSet<_> = base
            .names
            .values()
            .copied()
            .chain([UnitId::ENTRY])
            .collect();
        let inventory: Option<HashMap<_, _>> = required
            .into_iter()
            .map(|unit| Some((unit, self.wait_inventory(unit)?)))
            .collect();
        let Some(inventory) = inventory else {
            let changed = replace_dynamic(summaries, controls, |_| None);
            return (false, changed, HashSet::new());
        };
        let mut choices = HashSet::new();
        let mut unknown = Summary::new(0);
        unknown.entry = unknown.control(Control::Wait);
        summaries.insert(unknown_target(), unknown);
        names.insert(unknown_target(), "unresolved target".into());
        let mut classes = Vec::new();
        let mut interfaces: HashMap<Target, HashMap<Target, Option<BTreeSet<String>>>> =
            HashMap::new();
        let mut incomplete_interfaces = HashSet::new();
        for (&unit, declared) in &inventory {
            for class in declared.classes.values() {
                classes.push(crate::semantic::dispatch_forest::Class {
                    key: (unit, class.name),
                    base: class.base.map(|base| {
                        self.wait_class(unit, base, &declared.imports)
                            .unwrap_or((unit, base))
                    }),
                    methods: class
                        .methods
                        .iter()
                        .map(|&method| (method.name().to_string(), qualified(unit, method)))
                        .collect(),
                });
            }
            for (&method, targets) in &declared.interfaces {
                let Some(key) = self.wait_target(unit, method, &declared.imports) else {
                    continue;
                };
                let union = interfaces.entry(key).or_default();
                for (target, selection) in targets {
                    let Some(target) = self.wait_target(unit, *target, &declared.imports) else {
                        incomplete_interfaces.insert(key);
                        continue;
                    };
                    let keys = union.entry(target).or_default();
                    if selection.complete {
                        keys.get_or_insert_default()
                            .extend(selection.keys.iter().cloned());
                    }
                }
            }
        }
        let mut class_queries = HashSet::new();
        let mut requested: HashMap<(FunctionId, usize), Resolved> = HashMap::new();
        let mut widths: HashMap<ClassQuery, usize> = HashMap::new();
        let mut interface_widths: HashMap<(Target, Option<String>), usize> = HashMap::new();
        for (&site, (unit, kind, imports)) in controls {
            let Some(Control::Dispatch { arguments, .. }) = summaries
                .get(&site.0)
                .and_then(|summary| summary.controls.get(site.1))
            else {
                continue;
            };
            if base.in_dependency_package(*unit)
                && matches!(
                    kind,
                    Kind::Interface { .. } | Kind::Class { open: true, .. }
                )
            {
                continue;
            }
            let resolved = match kind {
                Kind::Class {
                    receiver, method, ..
                } => {
                    let Some(receiver) = self.wait_class(*unit, *receiver, imports) else {
                        continue;
                    };
                    let query = (receiver, method.clone());
                    class_queries.insert(query.clone());
                    widths
                        .entry(query.clone())
                        .and_modify(|width| *width = (*width).max(arguments.len()))
                        .or_insert(arguments.len());
                    Resolved::Class(query)
                }
                Kind::Interface { method, key } => {
                    let Some(method) = self.wait_target(*unit, *method, imports) else {
                        continue;
                    };
                    let query = (method, key.clone());
                    interface_widths
                        .entry(query.clone())
                        .and_modify(|width| *width = (*width).max(arguments.len()))
                        .or_insert(arguments.len());
                    Resolved::Interface(query)
                }
                Kind::Static => continue,
            };
            requested.insert(site, resolved);
        }
        let forest = crate::semantic::dispatch_forest::complete(&classes, &class_queries);
        let ids: Vec<_> = forest
            .unions
            .iter()
            .map(|union| {
                let (unit, class) = classes[union.class].key;
                FunctionId::free_from_source_name(&format!(
                    "$wait_dispatch::{}::{class}::{}",
                    unit.0, union.method
                ))
            })
            .collect();
        let mut arities: Vec<_> = forest
            .unions
            .iter()
            .map(|union| {
                let query = (classes[union.class].key, union.method.clone());
                widths.get(&query).copied().unwrap_or(0).max(
                    union
                        .implementation
                        .and_then(|target| summaries.get(&target).map(|s| s.parameters))
                        .unwrap_or(0),
                )
            })
            .collect();
        for (index, union) in forest.unions.iter().enumerate().rev() {
            for &child in &union.children {
                arities[index] = arities[index].max(arities[child]);
            }
        }
        let mut representatives = ids.clone();
        for (index, union) in forest.unions.iter().enumerate().rev() {
            let mut targets: Vec<_> = union
                .implementation
                .into_iter()
                .chain(union.children.iter().map(|&child| representatives[child]))
                .collect();
            let mut incomplete = union.incomplete;
            targets.retain(|target| {
                let present = summaries.contains_key(target);
                incomplete |= !present;
                present
            });
            targets.sort_unstable();
            targets.dedup();
            if targets.len() == 1 && !incomplete {
                representatives[index] = targets[0];
            }
            let summary = union_summary(targets, arities[index], incomplete);
            choices.insert(ids[index]);
            names.insert(
                ids[index],
                format!("{}::{}", classes[union.class].key.1, union.method),
            );
            summaries.insert(ids[index], summary);
        }
        let interface_ids = complete_interfaces(
            summaries,
            names,
            &mut choices,
            interfaces,
            incomplete_interfaces,
            interface_widths,
        );
        let changed = replace_dynamic(summaries, controls, |site| match requested.get(site)? {
            Resolved::Class(query) => forest.queries.get(query).map(|&index| ids[index]),
            Resolved::Interface(query) => interface_ids.get(query).copied(),
        });
        (true, changed, choices)
    }
}

type InterfaceMembers = HashMap<Target, HashMap<Target, Option<BTreeSet<String>>>>;
type InterfaceQuery = (Target, Option<String>);

fn complete_interfaces(
    summaries: &mut HashMap<FunctionId, Summary>,
    names: &mut HashMap<FunctionId, String>,
    choices: &mut HashSet<FunctionId>,
    interfaces: InterfaceMembers,
    mut incomplete_interfaces: HashSet<Target>,
    interface_widths: HashMap<InterfaceQuery, usize>,
) -> HashMap<InterfaceQuery, FunctionId> {
    let mut interface_ids = HashMap::new();
    // Wildcards are shared across every instantiation instead of copied at
    // every call or receiver key. Exact memberships are indexed once.
    let mut indexes = HashMap::new();
    for (method, members) in interfaces {
        let mut all = BTreeSet::new();
        let mut wild = BTreeSet::new();
        let mut keyed: HashMap<String, BTreeSet<_>> = HashMap::new();
        for (target, keys) in members {
            let target = qualified(target.0, target.1);
            if !summaries.contains_key(&target) {
                incomplete_interfaces.insert(method);
                continue;
            }
            all.insert(target);
            if let Some(keys) = keys {
                for key in keys {
                    keyed.entry(key).or_default().insert(target);
                }
            } else {
                wild.insert(target);
            }
        }
        indexes.insert(method, (all, wild, keyed));
    }
    let mut wild_ids = HashMap::new();
    for ((method, key), width) in interface_widths {
        let id = FunctionId::free_from_source_name(&format!(
            "$wait_interface::{}::{}::{key:?}",
            method.0.0, method.1
        ));
        let mut targets = Vec::new();
        if let Some((all, wild, keyed)) = indexes.get(&method) {
            if let Some(key) = &key {
                targets.extend(keyed.get(key).into_iter().flatten().copied());
                if !wild.is_empty() {
                    let wild_id = *wild_ids.entry((method, width)).or_insert_with(|| {
                        let id = FunctionId::free_from_source_name(&format!(
                            "$wait_interface_wild::{}::{}::{width}",
                            method.0.0, method.1
                        ));
                        summaries.insert(
                            id,
                            union_summary(wild.iter().copied().collect(), width, false),
                        );
                        choices.insert(id);
                        names.insert(id, method.1.to_string());
                        id
                    });
                    targets.push(wild_id);
                }
                if targets.is_empty() {
                    targets.extend(all.iter().copied());
                }
            } else {
                targets.extend(all.iter().copied());
            }
        }
        summaries.insert(
            id,
            union_summary(targets, width, incomplete_interfaces.contains(&method)),
        );
        choices.insert(id);
        names.insert(id, method.1.to_string());
        interface_ids.insert((method, key), id);
    }
    interface_ids
}

enum Resolved {
    Class(ClassQuery),
    Interface((Target, Option<String>)),
}

fn unknown_target() -> FunctionId {
    FunctionId::free_from_source_name("$wait_dispatch_unknown")
}

fn union_summary(mut targets: Vec<FunctionId>, width: usize, incomplete: bool) -> Summary {
    let mut summary = Summary::new(width);
    let arguments = (0..width)
        .map(|slot| summary.terms.push(Term::Formal(slot)))
        .collect();
    if incomplete || targets.is_empty() {
        targets.push(unknown_target());
    }
    targets.sort_unstable();
    targets.dedup();
    summary.entry = summary.control(Control::Dispatch { targets, arguments });
    summary
}

fn replace_dynamic(
    summaries: &mut HashMap<FunctionId, Summary>,
    controls: &Controls,
    mut resolve: impl FnMut(&(FunctionId, usize)) -> Option<FunctionId>,
) -> HashSet<FunctionId> {
    let mut changed = HashSet::new();
    for (&(owner, node), (_, kind, _)) in controls {
        if matches!(kind, Kind::Static) {
            continue;
        }
        let Some(summary) = summaries.get_mut(&owner) else {
            continue;
        };
        let Some(Control::Dispatch { targets, .. }) = summary.controls.get_mut(node) else {
            continue;
        };
        if let Some(target) = resolve(&(owner, node)) {
            *targets = vec![target];
        } else {
            summary.controls[node] = Control::Wait;
        }
        changed.insert(owner);
    }
    changed
}
