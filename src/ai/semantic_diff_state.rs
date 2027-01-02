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
    fn remove_leaf(&mut self, address: &(String, u16)) {
        if let Some(value) = self.leaves.remove(address)
            && let Some(location) = value.location
        {
            self.locations
                .remove(&(location.path, location.start, address.0.clone(), address.1));
        }
    }
    fn insert_leaf(&mut self, address: (String, u16), value: CauseLeaf) {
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
    /// Best route of each function, with the stable key it was indexed under.
    routes: im::OrdMap<(String, u16), (Route, String)>,
    /// Routes of all functions sharing one stable key. Synthetic candidate sets
    /// of one call type share a key, so the key graph can contain a cycle even
    /// though function routes do not; a key's cause link follows its best member.
    key_routes: im::OrdMap<(String, u16), im::OrdSet<(Route, String)>>,
    /// Members of each stable key held by indirect candidate sets. Cold capture
    /// summarizes a shared key as the union of its members; edits keep it so.
    shared: im::OrdMap<String, im::OrdSet<String>>,
}
/// Retain the same category bounds used by contract and growth judgments so
/// category witness routes can traverse callers whose runtime ABI is aggregate-only.
fn report_function(
    f: &Function,
    semantic: &super::super::super::semantic::SemanticFacts,
) -> Function {
    let mut function = f.clone();
    let categories = RuntimeEffects::IO_CATEGORIES.bits();
    function.runtime_effects =
        (function.runtime_effects & !categories) | (summary_bits(semantic, f).0 & categories);
    function
}

impl ReportState {
    pub(super) fn presentation_functions(&self) -> impl Iterator<Item = (&String, &Function)> {
        self.functions
            .iter()
            .filter_map(|(id, function)| self.ids.get(id).map(|key| (key, function.as_ref())))
    }

    pub(super) fn new(
        snapshot: &Snapshot,
        ids: im::OrdMap<String, String>,
        types: Arc<display::TypeNames>,
    ) -> Self {
        let mut reverse: im::OrdMap<String, im::OrdSet<String>> = im::OrdMap::new();
        let mut shared: im::OrdMap<String, im::OrdSet<String>> = im::OrdMap::new();
        for function in &snapshot.functions {
            if is_candidate_set(function)
                && let Some(key) = ids.get(&function.id)
            {
                shared
                    .entry(key.clone())
                    .or_default()
                    .insert(function.id.clone());
            }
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
                .map(|f| {
                    (
                        f.id.clone(),
                        std::sync::Arc::new(report_function(f, &snapshot.semantic)),
                    )
                })
                .collect(),
            ids,
            types,
            reverse,
            asynchronous: snapshot.semantic.async_functions.iter().cloned().collect(),
            routes: im::OrdMap::new(),
            key_routes: im::OrdMap::new(),
            shared,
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
        // Candidate sets can share one stable key, which summarizes their
        // union: the key is unknown when a member is, and a bit's leaf is the
        // best witness of any member, whatever the snapshot order.
        let mut keys: HashMap<&str, Vec<&Function>> = HashMap::new();
        for f in &patch.functions {
            keys.entry(self.ids[&f.id].as_str()).or_default().push(f);
        }
        for (key, members) in keys {
            if members.iter().any(|f| reports_unknown(f)) {
                causes.unknown.insert(key.to_owned());
            } else {
                causes.unknown.remove(key);
            }
            match members
                .iter()
                .filter_map(|f| patch.semantic.descriptive_judged(&f.id).copied())
                .reduce(Judged::join)
            {
                Some(judged) => {
                    causes.judged.insert(key.to_owned(), judged);
                }
                None => {
                    causes.judged.remove(key);
                }
            }
            for i in 0..RuntimeEffects::BIT_COUNT {
                let bit = RuntimeEffects::from_bit(i).bits();
                let address = (key.to_owned(), bit);
                causes.remove_leaf(&address);
                let witness = members
                    .iter()
                    .filter_map(|f| patch.semantic.witnesses.get(&f.id))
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
    fn transmits(&self, caller: &str, callee: &str, bit: u16) -> bool {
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
    /// Distance strictly decreases along function next hops, including within
    /// cycles. A key links through its nearest member, so the key's distance
    /// strictly decreases too: a member at distance `d` reaches a function at
    /// `d - 1`, whose key therefore differs and is at most `d - 1`.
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
            let mut touched = BTreeSet::new();
            for id in affected {
                if let Some((route, key)) = self.routes.remove(&(id.clone(), bit)) {
                    self.remove_key_route(&key, bit, route, id);
                    touched.insert(key);
                }
                if let Some(key) = self.ids.get(id) {
                    touched.insert(key.clone());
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
                    )));
                }
                for callee in &f.callees {
                    edge_visits += 1;
                    if !affected.contains(callee)
                        && self.transmits(id, callee, bit)
                        && let Some((route, _)) = self.routes.get(&(callee.clone(), bit))
                    {
                        queue_operations += 1;
                        queue.push(Reverse((
                            Route {
                                distance: route.distance + 1,
                                root: route.root.clone(),
                                next: self.ids[callee].clone(),
                            },
                            id.clone(),
                        )));
                    }
                }
            }
            while let Some(Reverse((route, id))) = queue.pop() {
                queue_operations += 1;
                let address = (id.clone(), bit);
                if self
                    .routes
                    .get(&address)
                    .is_some_and(|(old, _)| old <= &route)
                {
                    continue;
                }
                let key = self.ids[&id].clone();
                if let Some((old, old_key)) =
                    self.routes.insert(address, (route.clone(), key.clone()))
                {
                    self.remove_key_route(&old_key, bit, old, &id);
                }
                self.key_routes
                    .entry((key, bit))
                    .or_default()
                    .insert((route.clone(), id.clone()));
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
                        )));
                    }
                }
            }
            for key in touched {
                let address = (key, bit);
                match self.key_routes.get(&address).and_then(im::OrdSet::get_min) {
                    Some((route, _)) if route.distance > 0 => {
                        causes.next.insert(address, route.next.clone());
                    }
                    _ => {
                        causes.next.remove(&address);
                    }
                }
            }
        }
        (visits, edge_visits, queue_operations)
    }
    fn remove_key_route(&mut self, key: &str, bit: u16, route: Route, id: &str) {
        let address = (key.to_owned(), bit);
        if let Some(members) = self.key_routes.get_mut(&address) {
            members.remove(&(route, id.to_owned()));
            if members.is_empty() {
                self.key_routes.remove(&address);
            }
        }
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
        let mut shared = BTreeSet::new();
        graph_edges += next.remove_previous_declarations(
            patch,
            removed_functions,
            removed_symbols,
            &mut shared,
        )?;
        next.update_symbol_declarations(patch)?;
        graph_edges += next.update_retained_functions(patch, &mut shared)?;
        let (new_affected, new_edges) = next.retained.closure(affected.iter().cloned());
        affected.extend(new_affected);
        graph_edges += new_edges;
        let mut owners = function_owner_ranges(patch);
        let extra = next.reference_edges(patch, &mut owners);
        graph_edges += next.update_function_facts(patch, extra, removed_functions.len())?;
        next.graph_edges = graph_edges;
        for id in removed_functions
            .iter()
            .chain(patch.functions.iter().map(|f| &f.id))
        {
            next.io_direct.remove(id);
            next.interactions.remove(id);
        }
        for (id, operations) in &patch.semantic.io_operations {
            next.io_direct.insert(id.clone(), operations.clone());
        }
        for (id, interactions) in &patch.semantic.interactions {
            next.interactions.insert(id.clone(), interactions.clone());
        }
        next.retained.replace_leaves(patch, &mut next.causes);
        next.graph_edges += next.merge_shared_keys(&shared)?;
        next.repair_io(&affected)?;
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
        shared: &mut BTreeSet<String>,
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
            if let Some(key) = self.retained.ids.get(id)
                && let Some(members) = self.retained.shared.get_mut(key)
            {
                members.remove(id);
                if members.is_empty() {
                    self.retained.shared.remove(key);
                } else {
                    // Other candidate sets still summarize under this key.
                    shared.insert(key.clone());
                }
            }
            self.retained.functions.remove(id);
            self.retained.asynchronous.remove(id);
            self.retained.reverse.remove(id);
        }
        for id in removed_symbols.iter().chain(removed_functions) {
            if let Some(key) = self.retained.ids.get(id)
                && !self.retained.shared.contains_key(key)
            {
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
                self.io_facts.remove(key);
                Node::remove(&mut self.io_index, &hash(key), key);
                self.contracts.remove(key);
                self.interaction_declarations.remove(key);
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
                SymbolKind::Effect
                    | SymbolKind::Function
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
            if let Some(bound) = &symbol.details.interaction_bound {
                self.interaction_declarations
                    .insert(key.clone(), bound.clone());
            } else {
                self.interaction_declarations.remove(&key);
            }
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

    fn update_retained_functions(
        &mut self,
        patch: &Snapshot,
        shared: &mut BTreeSet<String>,
    ) -> Result<usize> {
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
            if is_candidate_set(f) {
                let members = self.retained.shared.entry(key.clone()).or_default();
                members.insert(f.id.clone());
                if members.len() > 1 {
                    shared.insert(key.clone());
                }
            }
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
            self.retained.functions.insert(
                f.id.clone(),
                std::sync::Arc::new(report_function(f, &patch.semantic)),
            );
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
        for function in &patch.functions {
            if let Some(key) = self.retained.ids.get(&function.id) {
                if let Some(row) = patch
                    .semantic
                    .interactions
                    .get(&function.id)
                    .and_then(|facts| facts.declared.as_ref())
                {
                    self.interaction_declarations
                        .insert(key.clone(), row.clone());
                } else {
                    self.interaction_declarations.remove(key);
                }
            }
        }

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
            let (bits, decided) = summary_bits(&patch.semantic, f);
            self.panic_evidence.remove(key);
            if let Some(evidence) = patch.semantic.panic_evidence.get(&f.id) {
                self.panic_evidence.insert(key.clone(), evidence.clone());
            }
            fact.effects = Some(effect_state(bits, decided, f.unknown));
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
                    || (f.unknown && contract_bits(contract) & !decided != 0)
                {
                    self.violations.insert(key.clone());
                } else {
                    self.violations.remove(key);
                }
            }
        }
        Ok(graph_edges)
    }

    /// Re-summarize stable keys shared by indirect candidate sets as the union
    /// of their members, as cold capture does. A candidate set has no source
    /// span, compiler effect, panic evidence or contract, so its contribution
    /// is a function of its retained record alone. Work is linear in the members
    /// and edges of the touched keys only.
    fn merge_shared_keys(&mut self, keys: &BTreeSet<String>) -> Result<usize> {
        let mut graph_edges = 0;
        for key in keys {
            let Some(members) = self.retained.shared.get(key) else {
                continue;
            };
            let mut callees = Vec::new();
            let mut bits = 0;
            let mut unknown = false;
            let mut reported = false;
            let mut body = String::new();
            for id in members {
                let f = &self.retained.functions[id];
                callees.extend(f.callees.iter().map(|id| self.retained.ids[id].clone()));
                bits |= f.runtime_effects;
                unknown |= f.unknown;
                reported |= reports_unknown(f);
                body.clone_from(&f.body_fingerprint);
            }
            callees.sort();
            callees.dedup();
            let old = self
                .baseline
                .facts
                .get(key)
                .context("shared function fact")?
                .clone();
            let mut fact = (*old).clone();
            fact.body = body;
            fact.callees = callees;
            fact.effects = Some(EffectState {
                may: bits,
                unknown: if unknown {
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
            if reported {
                self.causes.unknown.insert(key.clone());
            } else {
                self.causes.unknown.remove(key);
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

/// A function whose effect causes are reported as missing source: unknown,
/// and not bundled library source.
fn reports_unknown(function: &Function) -> bool {
    function.unknown && super::super::bundled_source(&function.module).is_none()
}

/// Synthetic candidate sets: several of them can share one stable key, which
/// then summarizes their union.
pub(super) fn is_candidate_set(function: &Function) -> bool {
    matches!(
        function.synthetic_kind,
        crate::qualified_name::SyntheticKind::Indirect { .. }
    )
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

impl Capture {
    fn has_io(&self, id: &str) -> bool {
        self.retained
            .ids
            .get(id)
            .and_then(|key| self.baseline.facts.get(key))
            .and_then(|fact| fact.effects.as_ref())
            .is_some_and(|effects| {
                (effects.may | effects.unknown) & RuntimeEffects::MAY_IO.bits() != 0
            })
    }
    /// Clear the reverse closure before propagation, including cycles whose last
    /// seed was removed. Only fixed-size category bits flow across call edges.
    pub(super) fn repair_io(&mut self, affected: &BTreeSet<String>) -> Result<()> {
        use super::super::super::io_effects;
        self.io_edge_visits = 0;
        let mut keys: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for id in affected {
            if let Some(key) = self.retained.ids.get(id) {
                keys.entry(key.clone()).or_default().push(id.clone());
            }
            let mut direct = self
                .io_direct
                .get(id)
                .into_iter()
                .flatten()
                .fold(0, |bits, operation| {
                    bits | io_effects::category_bit(&operation.category)
                });
            if let Some(function) = self.retained.functions.get(id) {
                if function.unknown
                    || (function.callees.is_empty()
                        && direct == 0
                        && function.runtime_effects & RuntimeEffects::MAY_IO.bits() != 0)
                {
                    direct |= io_effects::category_bit("other");
                }
                self.io_categories
                    .insert(id.clone(), if self.has_io(id) { direct } else { 0 });
            } else {
                self.io_categories.remove(id);
            }
        }
        let mut pending: VecDeque<_> = affected.iter().cloned().collect();
        let mut queued = affected.clone();
        while let Some(id) = pending.pop_front() {
            queued.remove(&id);
            let Some(function) = self.retained.functions.get(&id) else {
                continue;
            };
            if !self.has_io(&id) {
                continue;
            }
            let previous = self.io_categories.get(&id).copied().unwrap_or(0);
            let mut bits = previous;
            for callee in &function.callees {
                self.io_edge_visits += 1;
                bits |= self.io_categories.get(callee).copied().unwrap_or(0);
            }
            if bits != previous {
                self.io_categories.insert(id.clone(), bits);
                for caller in self.retained.reverse.get(&id).into_iter().flatten() {
                    if affected.contains(caller) && queued.insert(caller.clone()) {
                        pending.push_back(caller.clone());
                    }
                }
            }
        }
        for (key, changed_members) in keys {
            let members: Vec<_> = if let Some(members) = self.retained.shared.get(&key) {
                members.iter().cloned().collect()
            } else {
                changed_members
            };
            let mut facts = BTreeSet::new();
            for id in members {
                if let Some(interactions) = self.interactions.get(&id) {
                    facts.extend(
                        interactions
                            .names
                            .iter()
                            .map(|name| format!("effect:{name}")),
                    );
                    if interactions.unknown {
                        facts.insert("effect:unknown".into());
                    }
                }
                if !self.has_io(&id) {
                    continue;
                }
                let Some(function) = self.retained.functions.get(&id) else {
                    continue;
                };
                facts.extend(io_effects::names(
                    self.io_categories.get(&id).copied().unwrap_or(0),
                ));
                facts.extend(
                    self.io_direct
                        .get(&id)
                        .into_iter()
                        .flatten()
                        .map(io_effects::operation_name),
                );
                for callee in &function.callees {
                    if let Some(callee_key) = self.retained.ids.get(callee)
                        && self
                            .baseline
                            .facts
                            .get(callee_key)
                            .and_then(|f| f.effects.as_ref())
                            .is_some_and(|e| {
                                (e.may | e.unknown) & RuntimeEffects::MAY_IO.bits() != 0
                            })
                    {
                        facts.insert(format!("io-callee:{callee_key}"));
                    }
                }
            }
            if facts.is_empty() {
                self.io_facts.remove(&key);
                Node::remove(&mut self.io_index, &hash(&key), &key);
            } else {
                Node::insert(
                    &mut self.io_index,
                    &hash(&key),
                    &key,
                    hash_serialized(&facts)?,
                );
                self.io_facts.insert(key, facts);
            }
        }
        Ok(())
    }
}
