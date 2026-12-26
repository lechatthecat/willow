//! The cut between editable bodies in the inclusion graph. A body owns its
//! nested expressions, including lambdas. Only values crossing a signature
//! or shared storage slot survive the solve. Counts make removal reversible
//! without visiting the other suppliers of the same value.
use super::*;
use crate::module::UnitId;
use std::rc::Rc;

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum Slot {
    Param(FunctionId, usize),
    Result(FunctionId),
    Storage(String),
    Escaped(FunctionId),
    OpaqueEscape,
    StorageEscape,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Fact {
    Target(FunctionId, u16),
    Unknown(u8),
}

#[derive(Default, PartialEq, Eq)]
struct Contribution {
    reads: HashSet<Slot>,
    writes: HashMap<Slot, HashSet<Fact>>,
    // Preserve reference direction when only the caller is in the region.
    references: Vec<bool>,
    indirect_writer: bool,
}

impl Contribution {
    // A forwarding edge without a value still propagates future changes.
    // It has no reference count to acquire or release in the meantime.
    fn supplied(&self) -> impl Iterator<Item = (&Slot, &HashSet<Fact>)> {
        self.writes.iter().filter(|(_, facts)| !facts.is_empty())
    }
}

type Key = (UnitId, FunctionId);
type Counts = im::HashMap<Fact, usize>;
#[derive(Default, Clone)]
pub(crate) struct Index {
    // Only a whole-unit solve can certify that no other body exposes
    // storage. A unit with no initial function values skipped that solve.
    declared_exposure: im::HashMap<UnitId, bool>,
    active_units: im::HashSet<UnitId>,
    bodies: im::HashMap<Key, Rc<Contribution>>,
    readers: crate::compiler_db::evidence::Readers<(UnitId, Slot), FunctionId>,
    incoming: im::HashMap<(UnitId, Slot), Counts>,
}

/// Reconstruct only the inclusion graph from the accepted typed records.
/// Consumer discovery must not run effects, proofs or body checking for
/// every intermediate forwarding step.
pub(crate) fn replay(
    unit: UnitId,
    program: &Program,
    root: &crate::semantic::type_checker::body::TypedBody,
    children: &[(BodyId, crate::semantic::type_checker::body::TypedBody)],
    queries: &EffectQueries,
) -> Vec<crate::semantic::indirect_lock::IndirectCall> {
    let mut inputs = root.indirect_inputs();
    if children.is_empty() {
        resolve(
            program,
            &root.expr_types,
            &root.analysis_calls,
            &root.builtin_calls,
            &mut inputs,
            Some((queries, unit)),
            None,
            unit.role() == crate::module::UnitRole::Entry,
        );
    } else {
        let mut types = root.expr_types.clone();
        let mut calls = root.analysis_calls.clone();
        let mut builtins = root.builtin_calls.clone();
        for (_, child) in children {
            inputs.extend(child.indirect_inputs());
            types.extend(child.expr_types.clone());
            calls.extend(child.analysis_calls.clone());
            builtins.extend(child.builtin_calls.clone());
        }
        resolve(
            program,
            &types,
            &calls,
            &builtins,
            &mut inputs,
            Some((queries, unit)),
            None,
            unit.role() == crate::module::UnitRole::Entry,
        );
    }
    inputs.calls
}

impl Index {
    pub(crate) fn active(&self, unit: UnitId) -> bool {
        self.active_units.contains(&unit)
    }
    pub(super) fn observe(&mut self, unit: UnitId, exposed: bool) {
        self.active_units.insert(unit);
        self.declared_exposure.insert(unit, exposed);
    }
    fn remove(&mut self, key: Key) {
        let Some(body) = self.bodies.remove(&key) else {
            return;
        };
        for slot in &body.reads {
            let port = (key.0, slot.clone());
            self.readers.remove(&port, &key.1);
        }
        for (slot, facts) in body.supplied() {
            let port = (key.0, slot.clone());
            let counts = self.incoming.get_mut(&port).expect("indexed flow inputs");
            for fact in facts {
                let count = counts.get_mut(fact).expect("indexed flow value");
                *count -= 1;
                if *count == 0 {
                    counts.remove(fact);
                }
            }
            if counts.is_empty() {
                self.incoming.remove(&port);
            }
        }
    }

    fn insert(&mut self, key: Key, body: Rc<Contribution>) {
        for slot in &body.reads {
            self.readers.add((key.0, slot.clone()), key.1);
        }
        for (slot, facts) in body.supplied() {
            let counts = self.incoming.entry((key.0, slot.clone())).or_default();
            for &fact in facts {
                *counts.entry(fact).or_default() += 1;
            }
        }
        self.active_units.insert(key.0);
        self.bodies.insert(key, body);
    }

    pub(crate) fn replace(&mut self, key: Key, next: Option<&Self>) {
        let body = next.and_then(|next| next.bodies.get(&key));
        if self.bodies.get(&key) == body {
            return;
        }
        self.remove(key);
        if let Some(body) = body {
            self.insert(key, Rc::clone(body));
        }
    }

    /// Supply only the signatures referenced by this fragment. Missing
    /// imported targets keep the cold solver's external-call semantics.
    pub(super) fn prepare(
        &self,
        unit: UnitId,
        b: &mut Builder<'_>,
        inputs: &IndirectInputs,
        queries: &crate::compiler_db::effects::EffectQueries,
    ) {
        let mut seen = HashSet::new();
        b.solver.owner = SHARED;
        for &id in b
            .resolved
            .values()
            .flatten()
            .chain(inputs.values.iter().filter_map(|v| v.target.as_ref()))
            .chain(inputs.super_calls.iter().map(|(_, id)| id))
        {
            if id.is_lambda() || b.solver.signatures.contains_key(&id) || !seen.insert(id) {
                continue;
            }
            let key = (unit, id);
            let body = self.bodies.get(&key);
            if body.is_some() || queries.has_retained_body(unit, id) {
                let refs = body.map_or(&[][..], |v| v.references.as_slice());
                let mut sig = b.signature(id, refs.len());
                sig.references.clone_from_slice(refs);
                b.solver.register_signature(id, sig);
            }
        }
    }

    pub(crate) fn has_owner(&self, key: Key) -> bool {
        self.bodies.contains_key(&key)
    }

    pub(crate) fn storage_exposed(&self, unit: UnitId) -> bool {
        self.declared_exposure.get(&unit) == Some(&true)
            || self.incoming.contains_key(&(unit, Slot::StorageEscape))
    }

    // When the initial solve was skipped, a fragment cannot reconstruct
    // dormant suppliers, forwarding paths or storage escapes in other bodies.
    pub(crate) fn missing_flow_inventory(&self, unit: UnitId, roots: &[FunctionId]) -> bool {
        !self.declared_exposure.contains_key(&unit)
            && roots.iter().any(|&id| {
                self.bodies
                    .get(&(unit, id))
                    .is_some_and(|body| !body.reads.is_empty() || !body.writes.is_empty())
            })
    }

    pub(crate) fn changed_owner(&self, next: &Self, key: Key) -> bool {
        self.bodies.get(&key) != next.bodies.get(&key)
    }

    pub(crate) fn forwards(&self, key: Key) -> bool {
        self.bodies
            .get(&key)
            .is_some_and(|body| body.indirect_writer || !body.writes.is_empty())
    }

    fn supply(&self, unit: UnitId, slot: &Slot, solver: &mut Solver, node: usize) -> usize {
        let Some(counts) = self.incoming.get(&(unit, slot.clone())) else {
            return 0;
        };
        let mut facts = counts.keys().copied().collect::<Vec<_>>();
        facts.sort_unstable();
        for fact in facts {
            match fact {
                Fact::Target(id, depth) => solver.target(node, id, depth),
                Fact::Unknown(reason) => solver.unknown(node, reason),
            }
        }
        counts.len()
    }

    // Indirect calls can activate more indirect calls through the result.
    // Demand each absent signature once as the normal solver drains its queue.
    pub(super) fn solve(
        &self,
        unit: UnitId,
        solver: &mut Solver,
        ports: &mut HashMap<usize, Slot>,
        queries: &EffectQueries,
    ) {
        let mut seen = HashSet::new();
        let mut loaded = 0;
        solver.owner = SHARED;
        solver.solve_with(|solver, id| {
            if !seen.insert(id) {
                return;
            }
            if !solver.signatures.contains_key(&id) {
                let body = self.bodies.get(&(unit, id));
                if body.is_none() && !queries.has_retained_body(unit, id) {
                    return;
                }
                let references = body.map(|v| v.references.clone()).unwrap_or_default();
                let params = (0..references.len())
                    .map(|i| {
                        let node = solver.node();
                        ports.insert(node, Slot::Param(id, i));
                        node
                    })
                    .collect();
                let result = solver.node();
                ports.insert(result, Slot::Result(id));
                solver.register_signature(
                    id,
                    Signature {
                        params,
                        references,
                        result,
                    },
                );
            }
            let result = solver.signatures[&id].result;
            if solver.nodes[result].owner == SHARED && solver.nodes[result].edges.is_empty() {
                loaded += self.supply(unit, &Slot::Result(id), solver, result);
            }
        });
        if loaded != 0 {
            crate::query_stats::query_cache(|| {
                serde_json::json!({"flow_indirect":{"targets":seen.len(),"edges":loaded}})
                    .to_string()
            });
        }
    }

    pub(super) fn seed(&mut self, unit: UnitId, b: &mut Builder<'_>, ports: &HashMap<usize, Slot>) {
        for &root in &b.roots {
            self.remove((unit, root));
        }
        b.storage_escape |= self.storage_exposed(unit);
        let mut loaded = 0;
        let mut ports_read = 0;
        for (&node, slot) in ports {
            // Writing into an absent callee does not read the other
            // arguments. A reference parameter can have a reverse edge.
            if b.solver.nodes[node].owner == SHARED && b.solver.nodes[node].edges.is_empty() {
                continue;
            }
            let count = self.supply(unit, slot, &mut b.solver, node);
            ports_read += usize::from(count != 0);
            loaded += count;
        }
        // A public result may pass through a helper that never invokes
        // the value. Keep escapes by target, independent of which signatures
        // happened to be materialized at the exposing site.
        let escaped: Vec<_> = b
            .solver
            .signatures
            .keys()
            .copied()
            .filter(|&id| self.incoming.contains_key(&(unit, Slot::Escaped(id))))
            .collect();
        for id in escaped {
            b.solver.escape_target(id);
        }
        if self.incoming.contains_key(&(unit, Slot::OpaqueEscape)) {
            b.solver.escape_unknown();
        }
        crate::query_stats::query_cache(|| {
            serde_json::json!({"flow_constraints":{"ports":ports_read,"edges":loaded}}).to_string()
        });
    }

    pub(super) fn capture(&mut self, unit: UnitId, b: &Builder<'_>, ports: &HashMap<usize, Slot>) {
        let mut bodies = HashMap::<FunctionId, Contribution>::new();
        for &index in b.solver.storage_sources.iter().flatten() {
            let owner = b.roots[index as usize];
            bodies
                .entry(owner)
                .or_default()
                .writes
                .entry(Slot::StorageEscape)
                .or_default()
                .insert(Fact::Unknown(STORAGE));
        }
        for (&node, slot) in ports {
            if let Slot::Param(id, _) = slot
                && let Some(&owner) = b.roots.get(b.solver.nodes[node].owner as usize)
            {
                // Direct invocation of a parameter needs no intermediate
                // expression node, so it can read a port with no out-edges.
                if b.solver.nodes[node].callable {
                    let body = bodies.entry(owner).or_default();
                    body.reads.insert(slot.clone());
                    body.reads.insert(Slot::Escaped(*id));
                    body.reads.insert(Slot::OpaqueEscape);
                }
                if *id == owner
                    && !b.solver.signatures[id].references.is_empty()
                    && b.solver.nodes[node].callable
                {
                    let body = bodies.entry(owner).or_default();
                    if body.references.is_empty() {
                        body.references = b.solver.signatures[id].references.clone();
                    }
                }
            }
        }
        for (from, node) in b.solver.nodes.iter().enumerate() {
            if let Some(&owner) = b.roots.get(node.owner as usize) {
                if b.solver.forwards_arguments(from) {
                    bodies.entry(owner).or_default().indirect_writer = true;
                }
                // Escape is a source of external arguments, independent of
                // ordinary calls. Attribute it to the escaping expression.
                if b.solver.escapes(from) || node.edges.contains(&b.escape) {
                    if node.unknown != 0 {
                        bodies
                            .entry(owner)
                            .or_default()
                            .writes
                            .entry(Slot::OpaqueEscape)
                            .or_default()
                            .insert(Fact::Unknown(EXTERNAL));
                    }
                    for &target in node.targets.keys() {
                        bodies
                            .entry(owner)
                            .or_default()
                            .writes
                            .entry(Slot::Escaped(target))
                            .or_default()
                            .insert(Fact::Unknown(EXTERNAL));
                    }
                }
            }
            for &to in &node.edges {
                let dest = &b.solver.nodes[to];
                if !node.callable && !dest.callable {
                    continue;
                }
                if let Some(slot) = ports.get(&from)
                    && let Some(&owner) = b.roots.get(dest.owner as usize)
                {
                    bodies.entry(owner).or_default().reads.insert(slot.clone());
                }
                if let Some(slot) = ports.get(&to)
                    && let Some(&owner) = b.roots.get(node.owner as usize)
                {
                    let facts = bodies
                        .entry(owner)
                        .or_default()
                        .writes
                        .entry(slot.clone())
                        .or_default();
                    for (&target, &depth) in &node.targets {
                        facts.insert(Fact::Target(target, depth + 1));
                    }
                    if node.unknown != 0 {
                        facts.insert(Fact::Unknown(node.unknown));
                    }
                }
            }
        }
        for (id, body) in bodies {
            self.insert((unit, id), Rc::new(body));
        }
    }

    // Only a change of membership, not multiplicity, changes the solution.
    // Schedule just the immediate frontier. Its new writes determine the next one.
    pub(crate) fn consumers(
        &self,
        unit: UnitId,
        next: &Self,
        roots: &[FunctionId],
        lexical: &HashSet<FunctionId>,
    ) -> anyhow::Result<Vec<FunctionId>> {
        if self.bodies.is_empty() && next.bodies.is_empty() {
            return Ok(Vec::new());
        }
        let mut seen: HashSet<_> = roots.iter().copied().collect();
        let mut touched = HashSet::new();
        let mut pending = Vec::new();
        for &id in roots {
            let key = (unit, id);
            let old = self.bodies.get(&key);
            let new = next.bodies.get(&key);
            if lexical.is_empty() && old == new {
                continue;
            }
            for body in old.into_iter().chain(new) {
                for slot in body.writes.keys() {
                    let port = (unit, slot.clone());
                    if !touched.insert(slot.clone()) {
                        continue;
                    }
                    let before = self.incoming.get(&port);
                    let after = next.incoming.get(&port);
                    if after.is_some_and(|a| {
                        a.keys()
                            .any(|f| matches!(f,Fact::Target(id,_) if lexical.contains(id)))
                    }) || before.map_or(0, Counts::len) != after.map_or(0, Counts::len)
                        || before.is_some_and(|b| {
                            b.keys().any(|k| !after.is_some_and(|a| a.contains_key(k)))
                        })
                    {
                        pending.push(slot.clone());
                    }
                }
            }
        }
        let mut readers = Vec::new();
        let mut visited = HashSet::new();
        let mut edges = 0;
        while let Some(slot) = pending.pop() {
            if !visited.insert(slot.clone()) {
                continue;
            }
            for &reader in self.readers.get(&(unit, slot))? {
                edges += 1;
                if seen.insert(reader) {
                    readers.push(reader);
                }
            }
        }
        crate::query_stats::query_cache(|| {
            serde_json::json!({"flow_delta":{"slots":visited.len(),"edges":edges,"consumers":readers.len()}}).to_string()
        });
        readers.sort_unstable();
        Ok(readers)
    }
}

impl Builder<'_> {
    pub(super) fn ports(&self) -> HashMap<usize, Slot> {
        let mut ports = HashMap::new();
        for (&id, sig) in &self.solver.signatures {
            for (i, &node) in sig.params.iter().enumerate() {
                ports.insert(node, Slot::Param(id, i));
            }
            ports.insert(sig.result, Slot::Result(id));
        }
        for (name, &node) in &self.fields {
            ports.insert(node, Slot::Storage(name.clone()));
        }
        ports
    }
}
