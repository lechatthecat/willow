//! Retained semantic-report projections. Updates visit the changed owners and
//! their reverse closure; immutable maps preserve the baseline for comparison.
use super::*;
use crate::ai::{Location, SymbolKind, evidence::Certainty};
use crate::qualified_name::QualifiedName;
use std::cmp::Reverse;
use std::collections::BinaryHeap;

/// Coordinate maps are captured with source input, independently of semantic
/// rebuilding. A spatial index selects only moved witness coordinates.
#[derive(Default)]
pub(super) struct RelocationIndex(BTreeMap<String, Vec<(usize, usize, usize)>>);
impl RelocationIndex {
    fn new(changes: &[crate::ai::VerificationRelocation], workspace: &str) -> Self {
        let mut result = Self::default();
        for change in changes {
            result
                .0
                .entry(relative(&change.path, workspace))
                .or_default()
                .push((change.old_start, change.old_end, change.new_start));
        }
        for ranges in result.0.values_mut() {
            ranges.sort_unstable();
        }
        result
    }
    pub(super) fn apply(&self, location: &mut Location) {
        let Some(ranges) = self.0.get(&location.path) else {
            return;
        };
        let at = ranges.partition_point(|(old, _, _)| *old <= location.start);
        if let Some(&(old_start, old_end, new_start)) =
            at.checked_sub(1).and_then(|i| ranges.get(i))
            && location.end <= old_end
        {
            location.start = new_start + (location.start - old_start);
            location.end = new_start + (location.end - old_start);
        }
    }
}

impl CausePaths {
    fn remove_leaf(&mut self, address: &(String, u8)) {
        if let Some(value) = self.leaves.remove(address)
            && let Some(location) = value.location
        {
            self.locations
                .remove(&(location.path, location.start, address.0.clone(), address.1));
        }
    }
    fn insert_leaf(&mut self, address: (String, u8), value: CauseLeaf) {
        self.remove_leaf(&address);
        if let Some(location) = &value.location {
            self.locations.insert(
                (
                    location.path.clone(),
                    location.start,
                    address.0.clone(),
                    address.1,
                ),
                location.end,
            );
        }
        self.leaves.insert(address, value);
    }
    // This is coordinate input repair, not semantic witness reconstruction.
    // A persistent spatial index touches each moved leaf at most once and keeps
    // only current coordinates; old captures retain their own map roots.
    fn relocate(
        &mut self,
        changes: &[crate::ai::VerificationRelocation],
        workspace: &str,
    ) -> usize {
        let maps = RelocationIndex::new(changes, workspace);
        let mut moved = Vec::new();
        for (path, ranges) in &maps.0 {
            let mut coverage: Vec<(usize, usize)> = Vec::new();
            for &(start, end, _) in ranges {
                if let Some(last) = coverage.last_mut()
                    && start <= last.1
                {
                    last.1 = last.1.max(end);
                } else {
                    coverage.push((start, end));
                }
            }
            for (start, end) in coverage {
                for ((p, at, owner, bit), _) in self
                    .locations
                    .range((path.clone(), start, String::new(), 0)..)
                {
                    if p != path || *at > end {
                        break;
                    }
                    moved.push((owner.clone(), *bit));
                }
            }
        }
        let visits = moved.len();
        for address in moved {
            if let Some(old) = self.leaves.get(&address) {
                let mut value = old.clone();
                if let Some(location) = &mut value.location {
                    maps.apply(location);
                }
                if &value != old {
                    self.insert_leaf(address, value);
                }
            }
        }
        visits
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Route {
    distance: usize,
    root: String,
    next: String,
}

#[derive(Clone)]
pub(super) struct ReportState {
    pub(super) functions: im::OrdMap<String, std::sync::Arc<Function>>,
    pub(super) ids: im::OrdMap<String, String>,
    types: Arc<display::TypeNames>,
    reverse: im::OrdMap<String, im::OrdSet<String>>,
    asynchronous: im::OrdSet<String>,
    routes: im::OrdMap<(String, u8), Route>,
}
impl ReportState {
    pub(super) fn new(
        snapshot: &Snapshot,
        ids: im::OrdMap<String, String>,
        types: Arc<display::TypeNames>,
    ) -> Self {
        let mut reverse: im::OrdMap<String, im::OrdSet<String>> = im::OrdMap::new();
        for function in &snapshot.functions {
            for callee in &function.callees {
                reverse
                    .entry(callee.clone())
                    .or_default()
                    .insert(function.id.clone());
            }
        }
        Self {
            functions: snapshot
                .functions
                .iter()
                .map(|f| (f.id.clone(), std::sync::Arc::new(f.clone())))
                .collect(),
            ids,
            types,
            reverse,
            asynchronous: snapshot.semantic.async_functions.iter().cloned().collect(),
            routes: im::OrdMap::new(),
        }
    }
    fn closure(&self, seeds: impl IntoIterator<Item = String>) -> (BTreeSet<String>, usize) {
        let mut affected: BTreeSet<_> = seeds.into_iter().collect();
        let mut edges = 0;
        let mut pending: VecDeque<_> = affected.iter().cloned().collect();
        while let Some(id) = pending.pop_front() {
            for caller in self.reverse.get(&id).into_iter().flatten() {
                edges += 1;
                if affected.insert(caller.clone()) {
                    pending.push_back(caller.clone());
                }
            }
        }
        (affected, edges)
    }
    pub(super) fn replace_leaves(&self, patch: &Snapshot, causes: &mut CausePaths) {
        for f in &patch.functions {
            let key = &self.ids[&f.id];
            if f.unknown && super::super::super::bundled_source(&f.module).is_none() {
                causes.unknown.insert(key.clone());
            } else {
                causes.unknown.remove(key);
            }
            for i in 0..RuntimeEffects::BIT_COUNT {
                let bit = RuntimeEffects::from_bit(i).bits();
                let address = (key.clone(), bit);
                causes.remove_leaf(&address);
                let witness = patch
                    .semantic
                    .witnesses
                    .get(&f.id)
                    .into_iter()
                    .flatten()
                    .filter(|fact| fact.effect == bit && fact.witness.location().is_some())
                    // Preserve the historical lexical wire-order tie break. This
                    // serialization is an ordering key, never an internal query.
                    .min_by_key(|fact| {
                        serde_json::to_value(fact)
                            .expect("witness serializes")
                            .to_string()
                    });
                if let Some(fact) = witness {
                    let witness = &fact.witness;
                    let mut location = witness.location().cloned();
                    if let Some(location) = &mut location {
                        location.path = relative(&location.path, &patch.workspace);
                    }
                    let certainty = if witness
                        .cause
                        .as_ref()
                        .is_some_and(|cause| cause.is_conservative)
                    {
                        CauseCertainty::ConservativeBound
                    } else {
                        match &witness.certainty {
                            None => CauseCertainty::CompilerProven,
                            Some(Certainty::ConservativeBound) => CauseCertainty::ConservativeBound,
                            Some(Certainty::CompilerFact) => {
                                CauseCertainty::Other("compiler-fact".into())
                            }
                            Some(Certainty::Other(value)) => CauseCertainty::from(value.as_str()),
                        }
                    };
                    causes.insert_leaf(
                        address,
                        CauseLeaf {
                            location,
                            certainty,
                        },
                    );
                }
            }
        }
    }
    fn transmits(&self, caller: &str, callee: &str, bit: u8) -> bool {
        self.functions
            .get(caller)
            .is_some_and(|f| f.runtime_effects & bit != 0)
            && !(bit
                & RuntimeEffects::MAY_BLOCK
                    .union(RuntimeEffects::MAY_SUSPEND)
                    .bits()
                != 0
                && self.asynchronous.contains(callee))
    }
    /// Nearest source witness, then stable source identity and next-hop identity.
    /// Distance strictly decreases along next hops, including within cycles.
    pub(super) fn repair_causes(
        &mut self,
        affected: &BTreeSet<String>,
        causes: &mut CausePaths,
    ) -> (usize, usize, usize) {
        let mut visits = 0;
        let mut edge_visits = 0;
        let mut queue_operations = 0;
        for i in 0..RuntimeEffects::BIT_COUNT {
            let bit = RuntimeEffects::from_bit(i).bits();
            for id in affected {
                self.routes.remove(&(id.clone(), bit));
                if let Some(key) = self.ids.get(id) {
                    causes.next.remove(&(key.clone(), bit));
                }
            }
            let mut queue = BinaryHeap::new();
            for id in affected {
                let Some(f) = self.functions.get(id) else {
                    continue;
                };
                visits += 1;
                if causes.leaves.contains_key(&(self.ids[id].clone(), bit)) {
                    queue_operations += 1;
                    queue.push(Reverse((
                        Route {
                            distance: 0,
                            root: self.ids[id].clone(),
                            next: self.ids[id].clone(),
                        },
                        id.clone(),
                        id.clone(),
                    )));
                }
                for callee in &f.callees {
                    edge_visits += 1;
                    if !affected.contains(callee)
                        && self.transmits(id, callee, bit)
                        && let Some(route) = self.routes.get(&(callee.clone(), bit))
                    {
                        queue_operations += 1;
                        queue.push(Reverse((
                            Route {
                                distance: route.distance + 1,
                                root: route.root.clone(),
                                next: self.ids[callee].clone(),
                            },
                            id.clone(),
                            callee.clone(),
                        )));
                    }
                }
            }
            while let Some(Reverse((route, id, next))) = queue.pop() {
                queue_operations += 1;
                let address = (id.clone(), bit);
                if self.routes.get(&address).is_some_and(|old| old <= &route) {
                    continue;
                }
                self.routes.insert(address, route.clone());
                if id != next {
                    causes
                        .next
                        .insert((self.ids[&id].clone(), bit), self.ids[&next].clone());
                }
                for caller in self.reverse.get(&id).into_iter().flatten() {
                    edge_visits += 1;
                    if affected.contains(caller) && self.transmits(caller, &id, bit) {
                        queue_operations += 1;
                        queue.push(Reverse((
                            Route {
                                distance: route.distance + 1,
                                root: route.root.clone(),
                                next: self.ids[&id].clone(),
                            },
                            caller.clone(),
                            id.clone(),
                        )));
                    }
                }
            }
        }
        (visits, edge_visits, queue_operations)
    }
}

impl Capture {
    pub(super) fn update(
        &self,
        patch: &Snapshot,
        removed_functions: &[String],
        removed_symbols: &[String],
        relocations: &[crate::ai::VerificationRelocation],
        diagnostics: Vec<DiagnosticFact>,
    ) -> Result<Self> {
        // The producer supplies ordinary declaration and body deltas. Ambiguous
        // identities and structural namespace changes use its full fallback.
        let mut next = self.clone();
        next.coordinate_updates = next.causes.relocate(relocations, &patch.workspace);
        let seeds = patch
            .functions
            .iter()
            .map(|f| f.id.clone())
            .chain(removed_functions.iter().cloned());
        let (mut affected, mut graph_edges) = next.retained.closure(seeds);
        graph_edges +=
            next.remove_previous_declarations(patch, removed_functions, removed_symbols)?;
        next.update_symbol_declarations(patch)?;
        graph_edges += next.update_retained_functions(patch)?;
        let (new_affected, new_edges) = next.retained.closure(affected.iter().cloned());
        affected.extend(new_affected);
        graph_edges += new_edges;
        let mut owners = function_owner_ranges(patch);
        let extra = next.reference_edges(patch, &mut owners);
        graph_edges += next.update_function_facts(patch, extra, removed_functions.len())?;
        next.graph_edges = graph_edges;
        next.retained.replace_leaves(patch, &mut next.causes);
        (next.witness_updates, next.witness_edges, next.witness_queue) =
            next.retained.repair_causes(&affected, &mut next.causes);
        for id in removed_symbols.iter().chain(removed_functions) {
            if !next.retained.functions.contains_key(id) {
                next.retained.ids.remove(id);
            }
        }
        next.update_diagnostics(
            &self.baseline.diagnostics,
            diagnostics,
            patch,
            relocations,
            &mut owners,
        )?;
        // This private capture is compared in memory; the public report receives
        // the independently captured source-tree digest, not a serialized baseline.
        matching::update_shapes(
            &mut next.shapes,
            &mut next.lambda_owners,
            patch,
            &next.retained.ids,
        )?;
        next.baseline.revision = patch.revision.clone();
        Ok(next)
    }

    fn remove_previous_declarations(
        &mut self,
        patch: &Snapshot,
        removed_functions: &[String],
        removed_symbols: &[String],
    ) -> Result<usize> {
        let mut graph_edges = 0;
        for id in patch
            .functions
            .iter()
            .map(|f| &f.id)
            .chain(removed_functions)
        {
            if let Some(old) = self.retained.functions.get(id) {
                graph_edges += old.callees.len();
                for callee in &old.callees {
                    if let Some(callers) = self.retained.reverse.get_mut(callee) {
                        callers.remove(id);
                    }
                }
            }
        }
        for id in removed_functions {
            self.retained.functions.remove(id);
            self.retained.asynchronous.remove(id);
            self.retained.reverse.remove(id);
        }
        for id in removed_symbols.iter().chain(removed_functions) {
            if let Some(key) = self.retained.ids.get(id) {
                self.shapes.remove(key);
                self.kinds.remove(key);
                self.display_names.remove(key);
                self.panic_evidence.remove(key);
                if matching::is_lambda(key)
                    && let Some(owner) = matching::scope(key)
                    && let Some(lambdas) = self.lambda_owners.get_mut(&owner)
                {
                    lambdas.remove(key);
                    if lambdas.is_empty() {
                        self.lambda_owners.remove(&owner);
                    }
                }
                if let Some(old) = self.baseline.facts.remove(key) {
                    self.baseline.public_count -=
                        usize::from(public_signature(old.signature.as_ref()));
                    graph_edges += old.callees.len();
                    for callee in &old.callees {
                        if let Some(callers) = self.baseline.callers.get_mut(callee) {
                            callers.remove(key);
                        }
                    }
                }
                self.baseline.callers.remove(key);
                self.baseline.refresh_effect_fact_index(key)?;
                self.contracts.remove(key);
                self.violations.remove(key);
                Node::remove(&mut self.contract_index, &hash(key), key);
                for bit in 0..RuntimeEffects::BIT_COUNT {
                    let address = (key.clone(), RuntimeEffects::from_bit(bit).bits());
                    self.causes.remove_leaf(&address);
                }
                self.causes.unknown.remove(key);
            }
        }
        Ok(graph_edges)
    }

    fn update_symbol_declarations(&mut self, patch: &Snapshot) -> Result<()> {
        for symbol in &patch.semantic.symbols {
            if !matches!(
                symbol.kind,
                SymbolKind::Function
                    | SymbolKind::Method
                    | SymbolKind::Constructor
                    | SymbolKind::Class
                    | SymbolKind::Interface
                    | SymbolKind::Enum
                    | SymbolKind::Variant
                    | SymbolKind::Field
                    | SymbolKind::StaticField
                    | SymbolKind::Const
            ) {
                continue;
            }
            let Some(location) = &symbol.location else {
                continue;
            };
            if super::super::super::bundled_source(&location.path).is_some() {
                continue;
            }
            let key = self
                .retained
                .ids
                .get(&symbol.id)
                .cloned()
                .unwrap_or_else(|| {
                    QualifiedName::join(
                        QualifiedName::joined(
                            relative(&location.path, &patch.workspace),
                            &symbol.kind,
                        ),
                        format_args!(
                            "{}#0",
                            symbol.source_name.as_deref().unwrap_or(&symbol.name)
                        ),
                    )
                });
            self.retained.ids.insert(symbol.id.clone(), key.clone());
            self.kinds.insert(key.clone(), symbol.kind.clone().into());
            let mut fact = self.baseline.facts.get(&key).map_or(
                Fact {
                    signature: None,
                    effects: None,
                    body: String::new(),
                    callees: vec![],
                },
                |f| (**f).clone(),
            );
            self.baseline.public_count -= usize::from(public_signature(fact.signature.as_ref()));
            fact.signature = Some(declaration_signature(symbol, &self.retained.types));
            self.baseline.public_count += usize::from(public_signature(fact.signature.as_ref()));
            self.baseline.facts.insert(key.clone(), Arc::new(fact));
            self.baseline.refresh_effect_fact_index(&key)?;
            if symbol.details.effect_contracts.is_empty() {
                self.contracts.remove(&key);
                self.violations.remove(&key);
                Node::remove(&mut self.contract_index, &hash(&key), &key);
            } else {
                let contract: BTreeSet<_> =
                    symbol.details.effect_contracts.iter().cloned().collect();
                Node::insert(
                    &mut self.contract_index,
                    &hash(&key),
                    &key,
                    hash_serialized(&(&contract, self.panic_evidence.get(&key)))?,
                );
                self.contracts.insert(key, contract);
            }
        }
        Ok(())
    }

    fn update_retained_functions(&mut self, patch: &Snapshot) -> Result<usize> {
        let mut graph_edges = 0;
        // Establish all new function identities before resolving their edges.
        for f in &patch.functions {
            if !self.retained.ids.contains_key(&f.id) {
                let key = QualifiedName::from_segments([
                    relative(&f.module, &patch.workspace).as_str(),
                    "function",
                    &f.name,
                ]);
                self.retained.ids.insert(f.id.clone(), key.clone());
                self.kinds.insert(key.clone(), SymbolKind::Function.into());
                self.baseline.facts.insert(
                    key,
                    Arc::new(Fact {
                        signature: None,
                        effects: None,
                        body: String::new(),
                        callees: vec![],
                    }),
                );
            }
            let key = &self.retained.ids[&f.id];
            self.kinds
                .entry(key.clone())
                .or_insert_with(|| SymbolKind::Function.into())
                .synthetic = f.synthetic_kind;
            match matching::display_name(key, f) {
                Some(display) => {
                    self.display_names.insert(key.clone(), display);
                }
                None => {
                    self.display_names.remove(key);
                }
            }
        }
        for f in &patch.functions {
            self.retained
                .functions
                .insert(f.id.clone(), std::sync::Arc::new(f.clone()));
            if patch.semantic.async_functions.contains(&f.id) {
                self.retained.asynchronous.insert(f.id.clone());
            } else {
                self.retained.asynchronous.remove(&f.id);
            }
            graph_edges += f.callees.len();
            for callee in &f.callees {
                ensure!(
                    self.retained.ids.contains_key(callee),
                    "missing retained callee"
                );
                self.retained
                    .reverse
                    .entry(callee.clone())
                    .or_default()
                    .insert(f.id.clone());
            }
        }
        Ok(graph_edges)
    }

    fn reference_edges<'a>(
        &self,
        patch: &'a Snapshot,
        owners: &mut OwnerRanges<'a>,
    ) -> HashMap<&'a str, Vec<String>> {
        // Assign changed references with the same ordered interval sweep as cold
        // capture, including nested callable ownership. Unchanged declarations
        // are resolved through the retained identity table.
        let mut refs: BTreeMap<&str, Vec<_>> = BTreeMap::new();
        for r in &patch.semantic.references {
            if let Some(key) = self.retained.ids.get(&r.target) {
                refs.entry(&r.location.path)
                    .or_default()
                    .push((&r.location, key));
            }
        }
        let mut extra: HashMap<&str, Vec<String>> = HashMap::new();
        for (path, refs) in &mut refs {
            let Some(ranges) = owners.get_mut(path) else {
                continue;
            };
            // Match cold capture when injected copies share the source span:
            // the declaration owns references, not a forwarding copy.
            ranges.sort_by_cached_key(|(start, end, id)| {
                (
                    *start,
                    Reverse(*end),
                    self.baseline.facts[&self.retained.ids[*id]]
                        .signature
                        .is_some(),
                    *id,
                )
            });
            refs.sort_by_key(|(location, _)| location.start);
            let mut cursor = 0;
            let mut stack: Vec<(usize, usize, &str)> = Vec::new();
            for (location, target) in refs {
                while cursor < ranges.len() && ranges[cursor].0 <= location.start {
                    let range = ranges[cursor];
                    cursor += 1;
                    while stack.last().is_some_and(|r| r.1 <= range.0) {
                        stack.pop();
                    }
                    stack.push(range);
                }
                while stack.last().is_some_and(|r| r.1 < location.end) {
                    stack.pop();
                }
                if let Some((_, _, id)) = stack.last()
                    && self.retained.ids[*id] != **target
                {
                    extra.entry(id).or_default().push((*target).clone());
                }
            }
        }
        extra
    }

    fn update_function_facts(
        &mut self,
        patch: &Snapshot,
        mut extra: HashMap<&str, Vec<String>>,
        removed_count: usize,
    ) -> Result<usize> {
        let mut graph_edges = 0;
        self.fact_updates = removed_count;
        for f in &patch.functions {
            let key = &self.retained.ids[&f.id];
            let old = self
                .baseline
                .facts
                .get(key)
                .context("retained function fact")?
                .clone();
            let mut fact = (*old).clone();
            fact.body = f.body_fingerprint.clone();
            fact.callees = f
                .callees
                .iter()
                .map(|id| self.retained.ids[id].clone())
                .chain(extra.remove(f.id.as_str()).unwrap_or_default())
                .collect();
            fact.callees.sort();
            fact.callees.dedup();
            let waiting = RuntimeEffects::MAY_BLOCK
                .union(RuntimeEffects::MAY_SUSPEND)
                .bits();
            let mut bits = patch
                .semantic
                .compiler_effects
                .get(&f.id)
                .map_or(f.runtime_effects, |checked| {
                    (f.runtime_effects & !waiting) | (checked & waiting)
                });
            self.panic_evidence.remove(key);
            if let Some(evidence) = patch.semantic.panic_evidence.get(&f.id) {
                if evidence.status == crate::semantic::type_checker::PanicStatus::Proven {
                    bits &= !RuntimeEffects::MAY_PANIC
                        .union(RuntimeEffects::MAY_CHECKED_PANIC)
                        .bits();
                }
                self.panic_evidence.insert(key.clone(), evidence.clone());
            }
            fact.effects = Some(EffectState {
                may: bits,
                unknown: if f.unknown {
                    RuntimeEffects::ALL.bits() & !bits
                } else {
                    0
                },
            });
            graph_edges += old.callees.len() + fact.callees.len();
            for callee in &old.callees {
                if let Some(callers) = self.baseline.callers.get_mut(callee) {
                    callers.remove(key);
                }
            }
            for callee in &fact.callees {
                self.baseline
                    .callers
                    .entry(callee.clone())
                    .or_default()
                    .insert(key.clone());
            }
            self.baseline.facts.insert(key.clone(), Arc::new(fact));
            self.baseline.refresh_effect_fact_index(key)?;
            self.fact_updates += 1;
            if let Some(contract) = self.contracts.get(key) {
                // A dependency can invalidate a proof without changing this
                // body's source or runtime effect bits. Keep that evidence in
                // the persistent comparison index, updating only patched owners.
                Node::insert(
                    &mut self.contract_index,
                    &hash(key),
                    key,
                    hash_serialized(&(contract, self.panic_evidence.get(key)))?,
                );
                if bits & contract_bits(contract) != 0
                    || (f.unknown && contract_bits(contract) != 0)
                {
                    self.violations.insert(key.clone());
                } else {
                    self.violations.remove(key);
                }
            }
        }
        Ok(graph_edges)
    }

    fn update_diagnostics(
        &mut self,
        previous_diagnostics: &[DiagnosticFact],
        diagnostics: Vec<DiagnosticFact>,
        patch: &Snapshot,
        relocations: &[crate::ai::VerificationRelocation],
        owners: &mut OwnerRanges<'_>,
    ) -> Result<()> {
        let relocation = RelocationIndex::new(relocations, &patch.workspace);
        let mut old_sites = HashMap::new();
        for diagnostic in previous_diagnostics {
            for site in &diagnostic.locations {
                let mut location = Location {
                    display: None,
                    path: site.path.clone(),
                    start: site.start,
                    end: site.end,
                };
                relocation.apply(&mut location);
                old_sites.insert(
                    (
                        diagnostic.code.clone(),
                        diagnostic.message.clone(),
                        site.path.clone(),
                        location.start,
                        location.end,
                        site.anchor.clone(),
                    ),
                    site.owner.clone(),
                );
            }
        }
        self.baseline.diagnostics = diagnostics;
        let mut diagnostic_sites: BTreeMap<&str, Vec<_>> = BTreeMap::new();
        for diagnostic in &mut self.baseline.diagnostics {
            for site in &mut diagnostic.locations {
                site.owner = old_sites
                    .get(&(
                        diagnostic.code.clone(),
                        diagnostic.message.clone(),
                        relative(&site.path, &patch.workspace),
                        site.start,
                        site.end,
                        site.anchor.clone(),
                    ))
                    .cloned()
                    .flatten();
                diagnostic_sites.entry(&site.path).or_default().push((
                    &mut site.owner,
                    site.start,
                    site.end,
                ));
            }
        }
        for (path, sites) in &mut diagnostic_sites {
            let Some(ranges) = owners.get_mut::<str>(path) else {
                continue;
            };
            ranges.sort_by_key(|(start, end, _)| (*start, Reverse(*end)));
            sites.sort_by_key(|(_, start, _)| *start);
            let mut cursor = 0;
            let mut stack: Vec<(usize, usize, &str)> = Vec::new();
            for (owner, start, end) in sites {
                while cursor < ranges.len() && ranges[cursor].0 <= *start {
                    let range = ranges[cursor];
                    cursor += 1;
                    while stack.last().is_some_and(|r| r.1 <= range.0) {
                        stack.pop();
                    }
                    stack.push(range);
                }
                while stack.last().is_some_and(|r| r.1 < *end) {
                    stack.pop();
                }
                if let Some((_, _, id)) = stack.last() {
                    **owner = Some(self.retained.ids[*id].clone());
                }
            }
        }
        self.baseline.normalize_diagnostics(&patch.workspace);
        self.baseline.reindex_diagnostics()?;
        Ok(())
    }
}

type OwnerRanges<'a> = BTreeMap<&'a str, Vec<(usize, usize, &'a str)>>;

fn function_owner_ranges(patch: &Snapshot) -> OwnerRanges<'_> {
    let mut owners: BTreeMap<&str, Vec<(usize, usize, &str)>> = BTreeMap::new();
    for f in &patch.functions {
        for location in &f.locations {
            owners
                .entry(&location.path)
                .or_default()
                .push((location.start, location.end, &f.id));
        }
    }
    owners
}
