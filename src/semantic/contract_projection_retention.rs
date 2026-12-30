//! Reference accounting for unowned equations, including unreachable cycles.
use super::*;
use std::collections::HashSet;

#[derive(Clone, Debug, Default)]
pub(super) struct Index {
    incoming: im::OrdMap<FunctionId, im::OrdSet<FunctionId>>,
    pins: im::OrdMap<FunctionId, usize>,
}

impl Inputs {
    pub(crate) fn initialize_index(&mut self) {
        if self.index.is_some() {
            return;
        }
        let mut index = Index::default();
        for (&owner, equation) in &self.equations {
            for &(target, _) in &equation.edges {
                index.incoming.entry(target).or_default().insert(owner);
            }
        }
        for &target in self.own.values().chain(self.roots.values()) {
            *index.pins.entry(target).or_default() += 1;
        }
        self.index = Some(index);
    }

    pub(super) fn update_retention(&mut self, before: &Self) {
        let index = self.index.as_mut().expect("initialized retention index");
        let mut seeds = HashSet::new();
        for diff in before.equations.diff(&self.equations) {
            use im::ordmap::DiffItem::*;
            let (old, new) = match diff {
                Add(id, value) => (None, Some((*id, value))),
                Remove(id, value) => (Some((*id, value)), None),
                Update { old, new } => (Some((*old.0, old.1)), Some((*new.0, new.1))),
            };
            if let Some((id, eq)) = old {
                seeds.insert(id);
                for &(target, _) in &eq.edges {
                    seeds.insert(target);
                    if let Some(readers) = index.incoming.get_mut(&target) {
                        readers.remove(&id);
                        if readers.is_empty() {
                            index.incoming.remove(&target);
                        }
                    }
                }
            }
            if let Some((id, eq)) = new {
                seeds.insert(id);
                for &(target, _) in &eq.edges {
                    index.incoming.entry(target).or_default().insert(id);
                }
            }
        }
        for (old, new) in [(&before.own, &self.own), (&before.roots, &self.roots)] {
            for diff in old.diff(new) {
                use im::ordmap::DiffItem::*;
                let (old, new) = match diff {
                    Add(_, value) => (None, Some(*value)),
                    Remove(_, value) => (Some(*value), None),
                    Update { old, new } => (Some(*old.1), Some(*new.1)),
                };
                if let Some(id) = old {
                    let pins = index.pins.get_mut(&id).expect("previous pin");
                    *pins -= 1;
                    if *pins == 0 {
                        index.pins.remove(&id);
                        seeds.insert(id);
                    }
                }
                if let Some(id) = new {
                    *index.pins.entry(id).or_default() += 1;
                }
            }
        }
        self.collect_terminals(seeds.into_iter().collect());
    }

    pub(super) fn collect_terminals(&mut self, mut work: Vec<FunctionId>) {
        let index = self.index.as_mut().expect("initialized retention index");
        let mut region = HashSet::new();
        while let Some(id) = work.pop() {
            crate::query_stats::add(crate::query_stats::Counter::ProjectionCleanup, 1);
            if index.pins.contains_key(&id) || !region.insert(id) {
                continue;
            }
            if let Some(eq) = self.equations.get(&id) {
                work.extend(eq.edges.iter().map(|edge| edge.0));
            }
        }
        let mut live = HashSet::new();
        for &id in &region {
            crate::query_stats::add(
                crate::query_stats::Counter::ProjectionCleanup,
                1 + index.incoming.get(&id).map_or(0, |readers| readers.len()),
            );
            if index
                .incoming
                .get(&id)
                .is_some_and(|readers| readers.iter().any(|reader| !region.contains(reader)))
            {
                work.push(id);
            }
        }
        while let Some(id) = work.pop() {
            if !region.contains(&id) || !live.insert(id) {
                continue;
            }
            if let Some(eq) = self.equations.get(&id) {
                work.extend(eq.edges.iter().map(|edge| edge.0));
            }
        }
        for id in region.difference(&live) {
            if let Some(eq) = self.equations.remove(id) {
                for &(target, _) in &eq.edges {
                    if let Some(readers) = index.incoming.get_mut(&target) {
                        readers.remove(id);
                        if readers.is_empty() {
                            index.incoming.remove(&target);
                        }
                    }
                }
            }
            self.references.remove(id);
            self.dispatch.remove(id);
            self.terminals.remove(id);
        }
    }
}
