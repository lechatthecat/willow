//! Demand-loaded effect facts from a completed, freshly validated check.
//! The cache stores per-callable summaries and source identities, never ASTs,
//! expression tables, or unrelated executable bodies.
use super::*;
pub(crate) mod resident;
use crate::compiler_db::persistent::summary_store::{self, Store};

use crate::semantic::effects::{
    EffectEquation, EffectProblem, EffectSolution, EffectSummary, StoredEffectSolution,
};

pub(crate) struct Prepared {
    snapshot: Snapshot,
    pub(crate) graph: StoredEffectSolution<()>,
    pub(crate) state: Option<incremental_snapshot::VerificationSnapshotState>,
}
pub(crate) struct GraphReuse(
    std::cell::RefCell<Option<EffectSolution<()>>>,
    std::cell::Cell<bool>,
    std::cell::RefCell<Vec<FunctionId>>,
);
impl GraphReuse {
    pub(crate) fn new(previous: Option<EffectSolution<()>>) -> Self {
        Self(
            std::cell::RefCell::new(previous),
            std::cell::Cell::new(false),
            Default::default(),
        )
    }
    pub(super) fn remove(&self, ids: impl IntoIterator<Item = String>) {
        self.2
            .borrow_mut()
            .extend(ids.into_iter().map(FunctionId::free));
    }
    pub(super) fn changed(&self) -> Vec<(String, u16, bool)> {
        let borrowed = self.0.borrow();
        let Some(solution) = borrowed.as_ref() else {
            return vec![];
        };
        solution
            .affected
            .iter()
            .filter_map(|id| {
                let effects = solution.facts.get(id)?.effects();
                Some((
                    id.name().to_string(),
                    effects.intersection(RuntimeEffects::ALL).bits(),
                    effects.contains(RuntimeEffects::MAY_CHECKED_PANIC),
                ))
            })
            .collect()
    }
    #[cfg(test)]
    pub(super) fn propagate(
        &self,
        functions: &mut [Function],
        spawned: &std::collections::HashSet<(usize, usize)>,
    ) {
        self.propagate_boundary(functions, spawned, None);
    }
    pub(super) fn propagate_boundary(
        &self,
        functions: &mut [Function],
        spawned: &std::collections::HashSet<(usize, usize)>,
        fixed: Option<&std::collections::HashSet<String>>,
    ) {
        let mut solution = self.0.borrow_mut().take().unwrap_or_else(|| {
            EffectProblem::<()>::new()
                .solve_incremental(&crate::semantic::call_graph::CallGraph::default(), None)
        });
        let restored = solution.facts.len();
        let ids: Vec<_> = functions.iter().map(|f| FunctionId::free(&f.id)).collect();
        let index: HashMap<_, _> = functions
            .iter()
            .enumerate()
            .map(|(i, f)| (f.id.as_str(), i))
            .collect();
        // A delta carries explicit removals. Do not scan the retained graph
        // merely to filter every old node out of that removal pass.
        let inventory_visits = if self.1.get() { 0 } else { restored };
        let mut changed: Vec<_> = if self.1.get() {
            Vec::new()
        } else {
            let current: std::collections::HashSet<_> = ids.iter().copied().collect();
            solution
                .facts
                .iter()
                .filter_map(|(&id, _)| (!current.contains(&id)).then_some((id, None)))
                .collect()
        };
        changed.extend(self.2.borrow_mut().drain(..).map(|id| (id, None)));
        let unknown = RuntimeEffects::MAY_CHECKED_PANIC;
        let all = RuntimeEffects::ALL.union(unknown);
        let mut edges = 0;
        for (i, function) in functions.iter().enumerate() {
            if self.1.get() && fixed.is_some_and(|ids| ids.contains(&function.id)) {
                continue;
            }
            let mut seed = RuntimeEffects::NONE;
            for bit in 0..RuntimeEffects::BIT_COUNT {
                let flag = RuntimeEffects::from_bit(bit);
                if function.runtime_effects & flag.bits() != 0 {
                    seed = seed.union(flag);
                }
            }
            if function.unknown {
                seed = seed.union(unknown);
            }
            let targets: Vec<_> = function
                .callees
                .iter()
                .filter_map(|name| {
                    let &j = index.get(name.as_str())?;
                    Some((
                        ids[j],
                        if spawned.contains(&(i, j)) {
                            all.difference(RuntimeEffects::MAY_SUSPEND)
                        } else {
                            all
                        },
                    ))
                })
                .collect();
            edges += targets.len();
            let equation = EffectEquation {
                seed: EffectSummary::new(seed, None),
                edges: targets,
            };
            if solution.equation(ids[i]) != Some(&equation) {
                changed.push((ids[i], Some(equation)));
            }
        }
        drop(index);
        solution.apply_delta(changed);
        for (function, id) in functions.iter_mut().zip(ids) {
            let effects = solution
                .facts
                .get(&id)
                .expect("solved snapshot node")
                .effects();
            function.runtime_effects = effects.intersection(RuntimeEffects::ALL).bits();
            function.unknown = effects.contains(unknown);
        }
        crate::query_stats::query_cache(|| {
            serde_json::json!({
                "snapshot_effects": true,
                "cache_restoration": { "graph_summaries": restored },
                "cache_validation": { "equations": functions.len(), "edges": edges },
                "semantic_analysis": { "effect_summaries": solution.recomputed, "inventory_visits": inventory_visits }
            })
            .to_string()
        });
        *self.0.borrow_mut() = Some(solution);
    }
}
pub(crate) struct Projection {
    pub(crate) service: Option<crate::semantic::verification::service::Receipt>,
    pub(crate) state: incremental_snapshot::VerificationSnapshotState,
    pub(crate) graph: GraphReuse,
    pub(crate) generation: Option<String>,
}
impl Default for Projection {
    fn default() -> Self {
        Self {
            service: None,
            state: incremental_snapshot::VerificationSnapshotState::for_cache(),
            graph: GraphReuse::new(None),
            generation: None,
        }
    }
}
pub(crate) fn prepare(
    frontend: &crate::Frontend,
    entry: &Path,
    source: &str,
    project: Option<&Path>,
    mut projection: Projection,
) -> Result<Prepared> {
    let scope = frontend.db.effects.snapshot.borrow().clone();
    projection.graph.1.set(scope.is_active());
    let restored = projection.state.stored_owners();
    let update = incremental_snapshot::cached_snapshot(
        frontend,
        entry,
        source,
        project,
        &mut projection.state,
        &scope,
        &projection.graph,
    )?;
    let snapshot = match update {
        incremental_snapshot::SnapshotOutcome::Done(
            incremental_snapshot::VerificationSnapshotUpdate::Full(snapshot),
        ) => snapshot,
        incremental_snapshot::SnapshotOutcome::Done(_) => {
            projection.state.finish_cache(&projection.graph)?
        }
        incremental_snapshot::SnapshotOutcome::Retry(retry) => anyhow::bail!("{retry}"),
    };
    crate::query_stats::query_cache(|| {
        serde_json::json!({
        "cache_restoration": { "projection_owners": restored },
        "semantic_analysis": { "projection_items": projection.state.projection_items_cloned(), "boundary_functions": projection.state.boundary_functions() }
    }).to_string()
    });
    let graph = projection
        .graph
        .0
        .into_inner()
        .context("missing snapshot graph")?
        .store();
    Ok(Prepared {
        snapshot,
        graph,
        state: Some(projection.state),
    })
}

#[derive(Clone, Serialize, Deserialize)]
struct Header {
    version: u32,
    compiler: String,
    compatibility: String,
    workspace: String,
    revision: String,
    root: Option<ModuleEvidence>,
    prelude: Vec<symbols::Symbol>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Shard {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    interactions: Option<super::effect_states::InteractionFacts>,
    // Boundary facts are still useful to independent edits. A query that
    // actually reaches this record needs the full resolver.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    requires_context: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    judged: Option<crate::semantic::param_effects::Judged>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    current_judged: Option<crate::semantic::param_effects::Judged>,
    /// This proof closes the whole declaration inventory, not just this body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    current_revision: Option<String>,
    function: Function,
    symbol: Option<symbols::Symbol>,
    // Source spelling and the receiver form are live selector metadata.
    // The general snapshot encoding intentionally skips both fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    method: Option<(String, bool)>,
    complete: Option<bool>,
    witnesses: Option<Vec<evidence::EffectFact>>,
    compiler: Option<u16>,
    panic: Option<crate::semantic::type_checker::PanicEvidence>,
    calls: Vec<semantic::EffectCall>,
    asynchronous: bool,
    unresolved: Vec<semantic::UnresolvedCall>,
}

pub(crate) fn save(path: &Path, prepared: Prepared) -> Result<Option<String>> {
    let Some(records) = Resident::new(prepared)? else {
        return Ok(None);
    };
    records.save(path)?;
    Ok(Some(records.header.revision))
}

struct Record {
    // Keep one payload per function. A high-degree callee must be usable as a
    // boundary input without decoding its body-sized outgoing edge inventory.
    boundary: Option<Box<Target>>,
    payload: summary_store::Packed,
}
impl Record {
    fn new(shard: Shard) -> Result<Self> {
        let payload = summary_store::Packed::encode(&shard)?;
        let boundary =
            (payload.expanded_len() > 4096).then(|| Box::new(Target::new(shard.function)));
        Ok(Self { boundary, payload })
    }
    fn target(&self) -> Result<Target> {
        if let Some(target) = &self.boundary {
            return Ok((**target).clone());
        }
        Ok(Target::new(self.payload.decode::<Shard>()?.function))
    }
}

/// A record as its callers see it, without its outgoing calls.
#[derive(Clone)]
struct Target {
    function: Function,
    /// Every call the record itself makes is resolved.
    resolved: bool,
}
impl Target {
    fn new(mut function: Function) -> Self {
        let resolved = function.unresolved.is_empty();
        function.callees = Vec::new();
        function.unresolved = Vec::new();
        Self { function, resolved }
    }
}

// Only local names that collide with a callable require this data.
// Coordinates are relative to the owner at the last successful check.
#[derive(Default)]
struct Candidates {
    owner: Option<(String, Location)>,
    symbols: Vec<symbols::Symbol>,
}
type SelectorCollisions = HashMap<String, HashMap<String, Candidates>>;
// A selector is a declaration name, stable for the life of a body-only
// revision. Keep its spellings and candidate ids in sorted, contiguous
// storage. An edit only replaces the record at the selected identity.
#[derive(Default)]
struct Selectors {
    text: String,
    names: Vec<(std::ops::Range<usize>, std::ops::Range<usize>)>,
    ids: Vec<std::ops::Range<usize>>,
}
impl Selectors {
    fn freeze(index: BTreeMap<String, Vec<String>>) -> Self {
        let mut result = Self::default();
        for (name, ids) in index {
            let offset = result.text.len();
            result.text.push_str(&name);
            let range = offset..result.text.len();
            let start = result.ids.len();
            for id in ids {
                let pos = result.text.len();
                result.text.push_str(&id);
                result.ids.push(pos..result.text.len());
            }
            result.names.push((range, start..result.ids.len()));
        }
        result
    }
    fn lookup(&self, name: &str) -> Option<usize> {
        self.names
            .binary_search_by(|(key, _)| self.text[key.clone()].cmp(name))
            .ok()
    }
    fn candidates(&self, index: usize) -> impl Iterator<Item = &str> {
        self.ids[self.names[index].1.clone()]
            .iter()
            .map(|range| &self.text[range.clone()])
    }
}
pub(crate) struct Resident {
    revision: resident::Revision,
    header: Header,
    selectors: Selectors,
    // Source overloads have distinct symbol identities but share the
    // executable init equation. A dormant template has no such equation.
    constructors: HashMap<String, Vec<symbols::Symbol>>,
    constructor_selectors: HashMap<String, Vec<String>>,
    omitted: HashMap<String, std::collections::HashSet<String>>,
    blockers: SelectorCollisions,
    modules: HashMap<String, ModuleEvidence>,
    // Dense, stable slots avoid pinning individual cold scratch pages per
    // function. A body publication replaces one slot without moving peers.
    functions: HashMap<String, usize>,
    shards: Vec<Option<Record>>,
    free_slots: Vec<usize>,
}
fn constructor_id(symbol: &symbols::Symbol) -> Option<String> {
    if symbol.kind != SymbolKind::Constructor {
        return None;
    }
    let (owner, _) = symbol.source_name.as_deref()?.rsplit_once('#')?;
    Some(node_id(&symbol.location.as_ref()?.path, owner))
}
fn selector_suffixes(name: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(name), |suffix| {
        suffix.split_once("::").map(|(_, rest)| rest)
    })
}

impl Resident {
    fn prelude(snapshot: &Snapshot) -> Vec<symbols::Symbol> {
        snapshot
            .semantic
            .symbols
            .iter()
            .filter(|s| {
                matches!(
                    s.kind,
                    SymbolKind::Class | SymbolKind::Enum | SymbolKind::Interface
                ) && s
                    .location
                    .as_ref()
                    .is_some_and(|l| l.path.starts_with("<std>"))
            })
            .cloned()
            .collect()
    }
    fn anchors(snapshot: &Snapshot) -> HashMap<String, Vec<(usize, usize, usize)>> {
        let function_index: HashMap<_, _> = snapshot
            .functions
            .iter()
            .enumerate()
            .map(|(index, function)| (function.id.as_str(), index))
            .collect();
        let mut anchors: HashMap<String, Vec<(usize, usize, usize)>> = HashMap::new();
        for flow in &snapshot.semantic.flows {
            if let Some(&index) = function_index.get(flow.function.as_str())
                && let Some(location) = snapshot.functions[index].locations.first()
            {
                anchors.entry(location.path.clone()).or_default().push((
                    location.start,
                    location.end,
                    index,
                ));
            }
        }
        for values in anchors.values_mut() {
            values.sort_unstable();
        }
        anchors
    }

    pub(crate) fn source_fingerprint(&self, path: &Path) -> Option<&str> {
        self.revision.fingerprint(path.to_str()?)
    }
    pub(crate) fn revision(&self) -> &str {
        &self.header.revision
    }
    pub(crate) fn new(prepared: Prepared) -> Result<Option<Self>> {
        Self::from_snapshot(prepared.snapshot)
    }
    pub(crate) fn from_snapshot(snapshot: Snapshot) -> Result<Option<Self>> {
        Self::project(snapshot, None, None)
    }
    // Generic aggregation already merged runtime bounds, compiler facts,
    // panic evidence and call sites by source declaration. The inverse
    // instance graph disambiguates caller impact only. Effects walk forward.
    fn contextual_functions(snapshot: &Snapshot) -> std::collections::HashSet<String> {
        snapshot
            .semantic
            .interop
            .bridges
            .iter()
            .map(|b| b.function.clone())
            .collect()
    }
    fn retain_effect_facts(snapshot: &mut Snapshot) -> Vec<symbols::Symbol> {
        let mut old = std::mem::take(&mut snapshot.semantic);
        let mut omitted_symbols = Vec::new();
        snapshot.semantic = SemanticFacts {
            modules: std::mem::take(&mut old.modules),
            symbols: std::mem::take(&mut old.symbols)
                .into_iter()
                .filter_map(|symbol| {
                    if matches!(symbol.kind, SymbolKind::Function | SymbolKind::Method)
                        || (matches!(
                            symbol.kind,
                            SymbolKind::Class | SymbolKind::Enum | SymbolKind::Interface
                        ) && symbol
                            .location
                            .as_ref()
                            .is_some_and(|l| l.path.starts_with("<std>")))
                    {
                        Some(symbol)
                    } else {
                        omitted_symbols.push(symbol);
                        None
                    }
                })
                .collect(),
            interactions: std::mem::take(&mut old.interactions),
            judged: std::mem::take(&mut old.judged),
            current_judged: std::mem::take(&mut old.current_judged),
            flows: std::mem::take(&mut old.flows),
            witnesses: std::mem::take(&mut old.witnesses),
            compiler_effects: std::mem::take(&mut old.compiler_effects),
            panic_evidence: std::mem::take(&mut old.panic_evidence),
            effect_calls: std::mem::take(&mut old.effect_calls),
            async_functions: std::mem::take(&mut old.async_functions),
            unresolved_calls: std::mem::take(&mut old.unresolved_calls),
            ..Default::default()
        };
        drop(old);
        snapshot.semantic.flows.iter_mut().for_each(|flow| {
            if let Some(location) = flow.nodes.get(flow.entry).map(|node| node.location.clone()) {
                flow.nodes = vec![semantic::FlowNode {
                    location,
                    successors: vec![],
                    loop_header: false,
                }];
                flow.entry = 0;
            }
        });
        omitted_symbols
    }
    fn project(
        mut snapshot: Snapshot,
        retained_selectors: Option<&Selectors>,
        changed: Option<&std::collections::HashSet<String>>,
    ) -> Result<Option<Self>> {
        let contextual = Self::contextual_functions(&snapshot);
        let revision_index = resident::Revision::new(&snapshot)?;
        let revision = revision_index.value()?;
        // Drop non-effect facts before constructing selector/presentation indexes.
        // Snapshot validation keeps its complete payload checksum; effects queries
        // carry the content-bound input identity shared by cold and retained paths.
        let anchors = Self::anchors(&snapshot);
        let omitted_symbols = Self::retain_effect_facts(&mut snapshot);
        snapshot.revision = snapshot.digest()?;
        let session = direct::DirectSession::new(snapshot)?;
        let mut selectors: BTreeMap<String, Vec<String>> = BTreeMap::new();
        if retained_selectors.is_none() {
            for (id, selector) in session.callable_symbols(&direct::SelectorFilter::default()) {
                for suffix in selector_suffixes(&selector) {
                    selectors
                        .entry(suffix.to_owned())
                        .or_default()
                        .push(id.clone());
                }
            }
        }
        // Only a collision with a callable can block a summary lookup.
        // A patch may introduce a local masking an untouched declaration, so
        // consult the frozen project's selector map even for a one-body patch.
        let selectors = Selectors::freeze(selectors);
        let callable_names = retained_selectors.unwrap_or(&selectors);
        // Name resolution also considers locals/imports. A summary-only selection
        // must never erase an ambiguity with a local declaration. Store
        // only collisions, indexed in both directions for replacement.
        let mut omitted: HashMap<String, std::collections::HashSet<String>> = HashMap::new();
        let mut blockers: SelectorCollisions = HashMap::new();
        let mut constructor_selectors = HashMap::<String, Vec<String>>::new();
        let mut constructors = HashMap::<String, Vec<symbols::Symbol>>::new();
        for symbol in omitted_symbols {
            if let Some(id) = constructor_id(&symbol) {
                if retained_selectors.is_none() {
                    let qualified = session.selector(&symbol);
                    let source = qualified
                        .rsplit_once('#')
                        .map_or(qualified.as_str(), |v| v.0);
                    for suffix in selector_suffixes(source) {
                        let ids = constructor_selectors.entry(suffix.to_owned()).or_default();
                        if ids.last() != Some(&id) {
                            ids.push(id.clone());
                        }
                    }
                }
                constructors.entry(id).or_default().push(symbol);
                continue;
            }
            let mut matches = std::collections::HashSet::new();
            let owner = || {
                symbol.location.as_ref().and_then(|location| {
                    let values = anchors.get(&location.path)?;
                    let at = values
                        .partition_point(|(start, _, _)| *start <= location.start)
                        .checked_sub(1)?;
                    let (_, end, index) = values[at];
                    (location.end <= end).then(|| &session.session.snapshot.functions[index])
                })
            };
            let qualified = session.selector(&symbol);
            for name in [
                qualified.as_str(),
                symbol.name.as_str(),
                direct::local_plain(&symbol.kind, &qualified).unwrap_or(&qualified),
            ] {
                let mut suffix = name;
                loop {
                    if callable_names.lookup(suffix).is_some() {
                        matches.insert(suffix);
                    }
                    let Some((_, rest)) = suffix.split_once("::") else {
                        break;
                    };
                    suffix = rest;
                }
            }
            if !matches.is_empty() {
                let declaration = owner();
                let key = declaration.map(|f| f.id.clone()).unwrap_or_default();
                for name in matches {
                    omitted
                        .entry(key.clone())
                        .or_default()
                        .insert(name.to_owned());
                    blockers
                        .entry(name.to_owned())
                        .or_default()
                        .entry(key.clone())
                        .or_insert_with(|| Candidates {
                            owner: declaration
                                .and_then(|f| Some((f.name.clone(), f.locations.first()?.clone()))),
                            symbols: Vec::new(),
                        })
                        .symbols
                        .push(symbol.clone());
                }
            }
        }
        let mut snapshot = session.session.snapshot;
        let prelude = Self::prelude(&snapshot);
        let symbols: HashMap<_, _> = snapshot
            .semantic
            .symbols
            .drain(..)
            .map(|s| (s.id.clone(), s))
            .collect();
        let complete: HashMap<_, _> = snapshot
            .semantic
            .flows
            .drain(..)
            .map(|f| (f.function, f.complete))
            .collect();
        // Effects resolve selectors before persistence. The restored session uses
        // only module presentation, never project dependency lists.
        for module in &mut snapshot.semantic.modules {
            module.dependencies.clear();
        }
        let header = Header {
            version: snapshot.version,
            compiler: snapshot.compiler,
            compatibility: snapshot.compatibility,
            workspace: snapshot.workspace,
            revision,
            root: snapshot.semantic.modules.first().cloned(),
            prelude,
        };
        let mut functions = HashMap::with_capacity(snapshot.functions.len());
        let mut shards = Vec::with_capacity(snapshot.functions.len());
        for mut function in snapshot.functions {
            if changed.is_some_and(|set| !set.contains(&function.id)) {
                continue;
            }
            function.rename_calls = Vec::new();
            function.rename_imports = Vec::new();
            let id = function.id.clone();
            let (current_judged, current_revision) =
                take_current_judgment(&mut snapshot.semantic, &id, &header.revision);
            let shard = Shard {
                requires_context: contextual.contains(&id)
                    || needs_body_context(
                        &function,
                        symbols.contains_key(&id),
                        constructors.contains_key(&id),
                    ),
                interactions: snapshot.semantic.interactions.remove(&id),
                judged: snapshot.semantic.judged.remove(&id),
                current_judged,
                current_revision,
                method: symbols
                    .get(&id)
                    .filter(|s| s.kind == SymbolKind::Method)
                    .map(|s| {
                        (
                            s.source_name
                                .clone()
                                .unwrap_or_else(|| function.name.clone()),
                            s.details.is_static,
                        )
                    }),
                symbol: symbols.get(&id).cloned(),
                complete: complete.get(&id).copied(),
                witnesses: snapshot.semantic.witnesses.remove(&id),
                compiler: snapshot.semantic.compiler_effects.remove(&id),
                panic: snapshot.semantic.panic_evidence.remove(&id),
                calls: snapshot
                    .semantic
                    .effect_calls
                    .remove(&id)
                    .unwrap_or_default(),
                asynchronous: snapshot.semantic.async_functions.remove(&id),
                unresolved: snapshot
                    .semantic
                    .unresolved_calls
                    .remove(&id)
                    .unwrap_or_default(),
                function,
            };
            functions.insert(id, shards.len());
            shards.push(Some(Record::new(shard)?));
        }
        if changed.is_none() {
            summary_store::Packed::compact(
                shards
                    .iter_mut()
                    .flatten()
                    .map(|record| &mut record.payload),
            );
        }
        Ok(Some(Self {
            revision: revision_index,
            header,
            selectors,
            constructors,
            constructor_selectors,
            omitted,
            blockers,
            modules: snapshot
                .semantic
                .modules
                .into_iter()
                .skip(1) // the entry module is already owned by the header
                .map(|module| (module.path.clone(), module))
                .collect(),
            functions,
            shards,
            free_slots: Vec::new(),
        }))
    }
    pub(crate) fn save(&self, path: &Path) -> Result<()> {
        summary_store::replace(path, |writer| {
            writer.insert("header", &self.header)?;
            for (slot, (range, _)) in self.selectors.names.iter().enumerate() {
                let selector = &self.selectors.text[range.clone()];
                if !self.blockers.contains_key(selector) {
                    let ids: Vec<_> = self.selectors.candidates(slot).collect();
                    writer.insert(&format!("selector/{selector}"), &ids)?;
                }
            }
            for (path, fingerprint) in self.revision.sources() {
                // One authenticated record distinguishes absent optional
                // module metadata from a truncated or corrupt module.
                writer.insert(
                    &format!("source/{path}"),
                    &(fingerprint, self.modules.get(path)),
                )?;
            }
            for (id, &slot) in &self.functions {
                writer.insert_packed(
                    &format!("function/{id}"),
                    &self.shards[slot]
                        .as_ref()
                        .context("vacant effect slot")?
                        .payload,
                )?;
            }
            Ok(())
        })
    }
}

fn take_current_judgment(
    semantic: &mut SemanticFacts,
    id: &str,
    revision: &str,
) -> (
    Option<crate::semantic::param_effects::Judged>,
    Option<String>,
) {
    let judged = semantic
        .current_judged
        .remove(id)
        .filter(|current| semantic.judged.get(id) != Some(current));
    (judged, judged.map(|_| revision.to_owned()))
}

/// Abstract dispatch slots carry equations but no independent implementation.
/// Concrete unindexed source bodies need their full declaration context.
fn needs_body_context(function: &Function, has_symbol: bool, constructor: bool) -> bool {
    !has_symbol
        && !function.locations.is_empty()
        && !constructor
        && !QualifiedName::new(&function.name).has_item("init")
        && bundled_source(&function.module).is_none()
        && !matches!(
            function.synthetic_kind,
            crate::qualified_name::SyntheticKind::Dispatch
                | crate::qualified_name::SyntheticKind::Lambda
                | crate::qualified_name::SyntheticKind::Indirect { .. }
        )
}

pub(crate) fn load(path: &Path, revision: &str, selector: &str) -> Result<direct::DirectSession> {
    let mut store = Store::open(path)?;
    let header: Header = store.read("header")?;
    ensure!(
        header.revision == revision && header.compiler == compiler_identity(),
        "stale effect summaries"
    );
    let roots: Vec<String> = store.read(&format!("selector/{selector}"))?;
    ensure!(!roots.is_empty(), "empty effect selection");
    let mut seen = std::collections::HashSet::new();
    let mut pending = roots;
    let mut shards = BTreeMap::new();
    let mut paths = BTreeSet::new();
    if let Some(root) = &header.root {
        paths.insert(root.path.clone());
    }
    paths.extend(
        header
            .prelude
            .iter()
            .filter_map(|s| s.location.as_ref().map(|l| l.path.clone())),
    );
    while let Some(id) = pending.pop() {
        if !seen.insert(id.clone()) {
            continue;
        }
        let shard: Shard = store.read(&format!("function/{id}"))?;
        ensure!(
            !shard.requires_context,
            "contextual effect evidence for {} ({:?})",
            shard.function.name,
            shard.function.synthetic_kind
        );
        ensure!(
            shard.current_judged.is_none() || shard.current_revision.as_deref() == Some(revision),
            "current effect projection requires its checked whole revision"
        );
        ensure!(shard.function.id == id, "effect summary identity mismatch");
        shard.dependencies(&mut pending);
        if !shard.function.module.is_empty() {
            paths.insert(shard.function.module.clone());
        }
        paths.extend(shard.function.locations.iter().map(|l| l.path.clone()));
        if let Some(symbol) = &shard.symbol
            && let Some(location) = &symbol.location
        {
            paths.insert(location.path.clone());
        }
        for fact in shard.witnesses.iter().flatten() {
            if let Some(location) = fact.witness.location() {
                paths.insert(location.path.clone());
            }
        }
        shards.insert(id, shard);
    }
    let function_count = shards.len();
    let mut sources = BTreeMap::new();
    let mut modules = BTreeMap::new();
    for path in paths {
        let (fingerprint, module): (String, Option<ModuleEvidence>) =
            store.read(&format!("source/{path}"))?;
        sources.insert(path.clone(), fingerprint);
        if let Some(module) = module {
            ensure!(module.path == path, "summary module identity mismatch");
            modules.insert(path, module);
        }
    }
    let mut snapshot = assemble_unsealed(header, shards, sources, modules, &Default::default())?;
    snapshot.revision = snapshot.digest()?;
    let mut session = direct::DirectSession::new(snapshot)?;
    session.session.source_revision = revision.to_owned();
    crate::query_stats::query_cache(|| {
        serde_json::json!({
        "effect_summary_query": true,
        "cache_restoration": { "function_summaries": function_count, "records": store.records, "bytes": store.bytes, "expanded_bytes": store.expanded_bytes, "index_reads": store.index_reads },
        "semantic_analysis": { "body_checks": 0 }
    }).to_string()
    });
    Ok(session)
}

fn assemble_unsealed(
    header: Header,
    shards: BTreeMap<String, Shard>,
    sources: BTreeMap<String, String>,
    modules: BTreeMap<String, ModuleEvidence>,
    joins: &std::collections::HashSet<String>,
) -> Result<Snapshot> {
    let mut snapshot = Snapshot {
        edit_context: None,
        version: header.version,
        compiler: header.compiler,
        compatibility: header.compatibility,
        workspace: header.workspace,
        revision: String::new(),
        sources,
        functions: Vec::new(),
        semantic: SemanticFacts::default(),
    };
    snapshot.semantic.symbols = header.prelude;
    if let Some(mut root) = header.root {
        root.dependencies.clear();
        snapshot.semantic.modules.push(root);
    }
    for (path, mut module) in modules {
        if snapshot
            .semantic
            .modules
            .first()
            .is_some_and(|root| root.path == path)
        {
            continue;
        }
        module.dependencies.clear();
        snapshot.semantic.modules.push(module);
    }
    let mut dispatch = false;
    for (id, mut shard) in shards {
        if (shard.function.synthetic_kind == crate::qualified_name::SyntheticKind::Dispatch
            || joins.contains(&id))
            && shard.function.unresolved.is_empty()
        {
            // A method can gain or lose effects without changing its slot.
            // Reuse the union edges, then close only the selected graph.
            dispatch = true;
            shard.function.runtime_effects = 0;
            shard.function.unknown = false;
        }
        if shard.current_revision.as_deref() == Some(header.revision.as_str())
            && let Some(judged) = shard.current_judged
        {
            snapshot.semantic.current_judged.insert(id.clone(), judged);
        }
        if let Some(interactions) = shard.interactions {
            snapshot
                .semantic
                .interactions
                .insert(id.clone(), interactions);
        }
        if let Some(judged) = shard.judged {
            snapshot.semantic.judged.insert(id.clone(), judged);
        }
        if let Some(mut symbol) = shard.symbol {
            if let Some((name, is_static)) = shard.method {
                symbol.source_name = Some(name);
                symbol.details.is_static = is_static;
            }
            snapshot.semantic.symbols.push(symbol);
        }
        if let Some(complete) = shard.complete {
            let location = shard
                .function
                .locations
                .first()
                .cloned()
                .context("missing effect body location")?;
            snapshot.semantic.flows.push(semantic::Flow {
                function: id.clone(),
                nodes: vec![semantic::FlowNode {
                    location,
                    successors: vec![],
                    loop_header: false,
                }],
                entry: 0,
                complete,
            });
        }
        if let Some(witnesses) = shard.witnesses {
            snapshot.semantic.witnesses.insert(id.clone(), witnesses);
        }
        if let Some(bits) = shard.compiler {
            snapshot.semantic.compiler_effects.insert(id.clone(), bits);
        }
        if let Some(panic) = shard.panic {
            snapshot.semantic.panic_evidence.insert(id.clone(), panic);
        }
        if !shard.calls.is_empty() {
            snapshot
                .semantic
                .effect_calls
                .insert(id.clone(), shard.calls);
        }
        if !shard.unresolved.is_empty() {
            snapshot
                .semantic
                .unresolved_calls
                .insert(id.clone(), shard.unresolved);
        }
        if shard.asynchronous {
            snapshot.semantic.async_functions.insert(id);
        }
        snapshot.functions.push(shard.function);
    }
    // The full declaration producer emits the values of its symbol-ID
    // BTreeMap. Preserve this order across the independently loaded groups.
    if !snapshot.semantic.symbols.is_empty() {
        snapshot
            .semantic
            .symbols
            .sort_unstable_by(|a, b| a.id.cmp(&b.id));
    }
    if dispatch {
        let spawned = semantic::spawn_only_edges(&snapshot);
        graph::propagate(&mut snapshot.functions, &spawned);
    }
    Ok(snapshot)
}

impl Resident {
    #[cfg(test)]
    pub(crate) fn selected(&self, selector: &str) -> Result<Snapshot> {
        let mut snapshot = self.select_unsealed_with(
            selector,
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &|_, _, _| None,
            &|_| {},
        )?;
        snapshot.revision = snapshot.digest()?;
        Ok(snapshot)
    }
    fn select_constructors(
        &self,
        selector: &str,
        current: &impl Fn(&str, &str, &Location) -> Option<(Location, Option<FunctionId>)>,
        pending: &mut Vec<String>,
        collisions: &mut Vec<symbols::Symbol>,
    ) -> Result<Vec<String>> {
        let mut constructor_paths = Vec::new();
        if let Some(ids) = self.constructor_selectors.get(selector) {
            for id in ids {
                if self.functions.contains_key(id) {
                    pending.push(id.clone());
                }
                for mut symbol in self.constructors[id].iter().cloned() {
                    let loc = symbol.location.as_mut().context("constructor location")?;
                    let (name, _) = symbol
                        .source_name
                        .as_ref()
                        .and_then(|s| s.rsplit_once('#'))
                        .context("constructor name")?;
                    if let Some((mut new, _)) = current(id, name, loc) {
                        // The selector points at the init token, not the body.
                        new.end = new.start + (loc.end - loc.start);
                        *loc = new;
                    }
                    constructor_paths.push(loc.path.clone());
                    collisions.push(symbol);
                }
            }
        }
        Ok(constructor_paths)
    }
    /// Assemble current selected records. The caller must finish any live
    /// refinement and seal the payload before exposing a valid snapshot.
    pub(crate) fn select_unsealed_with(
        &self,
        selector: &str,
        flows: &FlowOrigins,
        injected: &HashMap<String, (UnitId, FunctionId)>,
        joins: &std::collections::HashSet<String>,
        current: &impl Fn(&str, &str, &Location) -> Option<(Location, Option<FunctionId>)>,
        select_owners: &impl Fn(&mut HashMap<String, (Location, FunctionId)>),
    ) -> Result<Snapshot> {
        let mut pending: Vec<_> = self
            .selectors
            .lookup(selector)
            .into_iter()
            .flat_map(|slot| self.selectors.candidates(slot))
            .map(str::to_owned)
            .collect();
        let mut collisions = Vec::new();
        let constructor_paths =
            self.select_constructors(selector, current, &mut pending, &mut collisions)?;
        ensure!(
            !pending.is_empty() || !collisions.is_empty(),
            "unavailable retained selector"
        );
        let mut shards = BTreeMap::new();
        let mut shifted = HashMap::new();
        let mut moved = HashMap::new();
        let mut loaded = 0;
        let mut paths = BTreeSet::new();
        if let Some(root) = &self.header.root {
            paths.insert(root.path.clone());
        }
        paths.extend(self.header.prelude.iter().filter_map(|symbol| {
            symbol
                .location
                .as_ref()
                .map(|location| location.path.clone())
        }));
        while let Some(id) = pending.pop() {
            if shards.contains_key(&id) {
                continue;
            }
            let slot = self.functions.get(&id).context("missing retained callee")?;
            let record = &self.shards[*slot]
                .as_ref()
                .context("vacant effect slot")?
                .payload;
            loaded += record.len();
            let mut shard: Shard = record.decode()?;
            ensure!(
                !shard.requires_context || injected.contains_key(&id),
                "contextual effect evidence for {} ({:?})",
                shard.function.name,
                shard.function.synthetic_kind
            );
            if let Some((new, root)) = shard.locate(&id, injected.contains_key(&id), current)? {
                moved.insert(id.clone(), (new, root));
            }
            shard.dependencies(&mut pending);
            if !shard.function.module.is_empty() {
                paths.insert(shard.function.module.clone());
            }
            paths.extend(
                shard
                    .function
                    .locations
                    .iter()
                    .map(|location| location.path.clone()),
            );
            for fact in shard.witnesses.iter().flatten() {
                if let Some(location) = fact.witness.location() {
                    paths.insert(location.path.clone());
                }
            }
            shards.insert(id, shard);
        }
        paths.extend(constructor_paths);
        if let Some(owners) = self.blockers.get(selector) {
            for (id, candidates) in owners {
                // Imports have stable source positions. An edit to the
                // import list would already have replaced this revision.
                if candidates.owner.is_none()
                    && candidates
                        .symbols
                        .iter()
                        .all(|s| s.kind == SymbolKind::Import)
                {
                    for symbol in &candidates.symbols {
                        paths.insert(
                            symbol
                                .location
                                .as_ref()
                                .context("missing import location")?
                                .path
                                .clone(),
                        );
                        collisions.push(symbol.clone());
                    }
                    continue;
                }
                let (name, old) = candidates
                    .owner
                    .as_ref()
                    .context("selector needs declaration context")?;
                let (new, _) = current(id, name, old).context("missing selector coordinates")?;
                paths.insert(new.path.clone());
                for source in &candidates.symbols {
                    let mut symbol = source.clone();
                    let location = symbol.location.as_mut().context("unlocated collision")?;
                    ensure!(
                        location.start >= old.start && location.end <= old.end,
                        "nonlocal collision"
                    );
                    location.start = new.start + (location.start - old.start);
                    location.end = new.start + (location.end - old.start);
                    location.display = None;
                    collisions.push(symbol);
                }
            }
        }
        let mut sources = BTreeMap::new();
        let mut modules = BTreeMap::new();
        for path in paths {
            sources.insert(
                path.clone(),
                self.revision
                    .fingerprint(&path)
                    .context("missing retained source")?
                    .to_owned(),
            );
            if let Some(module) = self.modules.get(&path) {
                modules.insert(path, module.clone());
            }
        }
        crate::query_stats::query_cache(|| {
            serde_json::json!({"resident_effect_query":{"records_loaded":shards.len(),"selector_candidates":collisions.len(),"memory_bytes_read":loaded,"disk_bytes_read":0}}).to_string()
        });
        if !moved.is_empty() {
            select_owners(&mut moved);
            for (id, (new, root)) in &moved {
                let shard = shards.get_mut(id).context("missing lexical projection")?;
                shard.function.name =
                    generics::source_spelling(&lambda_name(*root, new.start, new.end));
                shifted.insert(id.clone(), node_id(&new.path, &shard.function.name));
            }
            // Precise indirect buckets are content-addressed by their
            // targets. Re-key only the requested closure, in dependency
            // order, after all reads have used the stored identities.
            for shard in shards.values_mut() {
                let f = &mut shard.function;
                if let crate::qualified_name::SyntheticKind::Indirect { slot, .. } =
                    f.synthetic_kind
                    && f.id.contains(":flow:")
                    && f.callees.iter().any(|k| shifted.contains_key(k))
                {
                    let mut next: Vec<_> = if let Some(targets) = flows.lexical.get(&f.id) {
                        targets
                            .iter()
                            .map(|(key, owner, raw)| {
                                if let Some(root) = owner
                                    && let Some((loc, current)) = moved.get(key)
                                {
                                    let owner = if current == root
                                        || !crate::semantic::ids::specialization_name(
                                            &current.name(),
                                        )
                                        .is_empty()
                                        || current.owner().is_some_and(|s| {
                                            !crate::semantic::ids::specialization_name(&s)
                                                .is_empty()
                                        }) {
                                        *current
                                    } else {
                                        *root
                                    };
                                    node_id(&loc.path, &lambda_name(owner, loc.start, loc.end))
                                } else {
                                    raw.clone()
                                }
                            })
                            .collect()
                    } else {
                        f.callees
                            .iter()
                            .map(|k| shifted.get(k).unwrap_or(k).clone())
                            .collect()
                    };
                    next.sort_unstable();
                    shifted.insert(
                        f.id.clone(),
                        indirect::flow_id(slot as usize, !f.unresolved.is_empty(), &next),
                    );
                }
            }
            shards = shards
                .into_values()
                .map(|mut shard| {
                    shard.remap(&shifted);
                    (shard.function.id.clone(), shard)
                })
                .collect();
        }
        let mut header = self.header.clone();
        header.prelude.extend(collisions);
        assemble_unsealed(header, shards, sources, modules, joins)
    }
}

impl Shard {
    fn locate(
        &mut self,
        id: &str,
        injected: bool,
        current: &impl Fn(&str, &str, &Location) -> Option<(Location, Option<FunctionId>)>,
    ) -> Result<Option<(Location, FunctionId)>> {
        if let Some(old) = self.function.locations.first().cloned()
            && let Some((new, root)) = current(id, &self.function.name, &old)
        {
            self.relocate(&old, &new);
            return Ok(root.map(|root| (new, root)));
        }
        ensure!(
            !injected
                && self.function.synthetic_kind
                    != crate::qualified_name::SyntheticKind::InterfaceDefault,
            "missing current default-method anchor for {} in {:?}",
            self.function.name,
            self.function.locations.first()
        );
        Ok(None)
    }

    fn remap(&mut self, keys: &HashMap<String, String>) {
        let rename = |key: &mut String| {
            if let Some(next) = keys.get(key) {
                key.clone_from(next);
            }
        };
        rename(&mut self.function.id);
        for fact in self.witnesses.iter_mut().flatten() {
            if let Some(key) = &mut fact.witness.owner {
                rename(key);
            }
            if let Some(key) = &mut fact.witness.target {
                rename(key);
            }
        }
        self.function.callees.iter_mut().for_each(rename);
        self.function.callees.sort_unstable();
        for site in &mut self.calls {
            rename(&mut site.target);
        }
        for site in &mut self.unresolved {
            if let Some(key) = &mut site.target {
                rename(key);
            }
        }
    }
    fn dependencies(&self, pending: &mut Vec<String>) {
        pending.extend(self.function.callees.iter().cloned());
    }
    fn relocate(&mut self, old: &Location, new: &Location) {
        let location = |location: &mut Location| {
            if location.path != old.path || location.start < old.start || location.end > old.end {
                return;
            }
            // A dormant generic has no executable body to republish. Its
            // unresolved evidence covers the whole declaration, including
            // edits that changed the closing offset.
            let whole = location.start == old.start && location.end == old.end;
            location.start = new.start + location.start - old.start;
            location.end = if whole {
                new.end
            } else {
                new.start + location.end - old.start
            };
            // Presentation obtains exact display positions from current source.
            location.display = None;
        };
        for value in &mut self.function.locations {
            location(value);
        }
        if let Some(value) = &mut self.function.body_location {
            location(value);
        }
        if let Some(value) = self
            .symbol
            .as_mut()
            .and_then(|symbol| symbol.location.as_mut())
        {
            location(value);
        }
        for fact in self.witnesses.iter_mut().flatten() {
            if let Some(cause) = &mut fact.witness.cause {
                if let Some(value) = cause.location_mut() {
                    location(value);
                }
                if let Some(lock) = &mut cause.lock
                    && let Some(evidence::SourcePoint::Located(value)) = &mut lock.target
                {
                    location(value);
                }
            }
            if let Some(value) = fact
                .paths
                .as_mut()
                .and_then(|paths| paths.location.as_mut())
                .and_then(Option::as_mut)
            {
                location(value);
            }
        }
        for call in &mut self.calls {
            location(&mut call.location);
            if let Some(value) = &mut call.task_site {
                location(value);
            }
        }
        for call in &mut self.unresolved {
            location(&mut call.location);
            if let Some(value) = &mut call.task_site {
                location(value);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::{Diagnostic, DiagnosticEmitter, SourceMap, source_map::SourceLookup};
    struct Quiet;
    impl DiagnosticEmitter for Quiet {
        fn emit(&mut self, _: &Diagnostic, _: &dyn SourceLookup) -> std::io::Result<()> {
            Ok(())
        }
    }
    #[test]
    fn current_projection_cache_requires_the_same_whole_revision() {
        let root = std::env::temp_dir().join(format!(
            "willow-current-projection-cache-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let entry = root.join("main.wi");
        std::fs::write(
            root.join("api.wi"),
            "pub interface Reader{fn read(self);}pub fn invoke(value:Reader){value.read();}",
        )
        .unwrap();
        std::fs::write(
            &entry,
            "import api;class C implements api::Reader{pub fn read(self){}}fn main(){}",
        )
        .unwrap();
        let snapshot = crate::CompilerSession::new(
            entry.to_str().unwrap(),
            "",
            &crate::CompilerOptions::debug(),
            None,
        )
        .analysis_with_emitter(&mut Quiet)
        .unwrap();
        let mut records = Resident::new(Prepared {
            snapshot,
            state: None,
            graph: EffectProblem::<()>::new()
                .solve_incremental(&crate::semantic::call_graph::CallGraph::default(), None)
                .store(),
        })
        .unwrap()
        .unwrap();
        let cold = records.selected("invoke").unwrap();
        assert!(!cold.semantic.current_judged.is_empty());
        let revision = records.header.revision.clone();
        let file = root.join("effect.cache");
        records.save(&file).unwrap();
        assert!(load(&file, &revision, "invoke").is_ok());
        records.header.revision = "changed whole revision".into();
        let changed = records.selected("invoke").unwrap();
        assert!(changed.semantic.current_judged.is_empty());
        assert!(changed.semantic.judged.values().any(|j| j.unknown != 0));
        records.save(&file).unwrap();
        assert!(load(&file, &records.header.revision, "invoke").is_err());
        records.header.revision = revision.clone();
        for record in records.shards.iter_mut().flatten() {
            let mut shard: Shard = record.payload.decode().unwrap();
            shard.current_revision = None;
            *record = Record::new(shard).unwrap();
        }
        records.save(&file).unwrap();
        assert!(load(&file, &revision, "invoke").is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn snapshot_graph_summaries_cut_off_unchanged_and_masked_edits() {
        for size in [32, 256, 2000] {
            let input: Vec<_> = (0..size)
                .map(|i| Function {
                    synthetic_kind: crate::qualified_name::SyntheticKind::Source,
                    identity: None,
                    source_name: None,
                    body_id: None,
                    body_location: None,
                    rename_calls: vec![],
                    rename_imports: vec![],
                    id: format!("item{i}"),
                    module: "m".into(),
                    name: format!("item{i}"),
                    locations: vec![],
                    synthetic: false,
                    fingerprint: String::new(),
                    body_fingerprint: String::new(),
                    callees: if i + 1 < size {
                        vec![format!("item{}", i + 1)]
                    } else {
                        vec![]
                    },
                    runtime_effects: 0,
                    unknown: false,
                    unresolved: vec![],
                })
                .collect();
            let masked = std::collections::HashSet::from([(size - 2, size - 1)]);
            let first = GraphReuse::new(None);
            first.propagate(&mut input.clone(), &masked);
            assert_eq!(first.0.borrow().as_ref().unwrap().recomputed, size);
            let restored = first.0.into_inner().unwrap().store().restore().unwrap();
            let next = GraphReuse::new(Some(restored));
            next.propagate(&mut input.clone(), &masked);
            assert_eq!(next.0.borrow().as_ref().unwrap().recomputed, 0);
            for unknown in [false, true] {
                let restored = next.0.borrow().as_ref().unwrap().store().restore().unwrap();
                let edit = GraphReuse::new(Some(restored));
                let mut changed = input.clone();
                changed[size - 1].runtime_effects = RuntimeEffects::MAY_SUSPEND.bits();
                changed[size - 1].unknown = unknown;
                let mut expected = changed.clone();
                graph::propagate(&mut expected, &masked);
                edit.propagate(&mut changed, &masked);
                assert_eq!(
                    serde_json::to_value(changed).unwrap(),
                    serde_json::to_value(expected).unwrap()
                );
                assert_eq!(
                    edit.0.borrow().as_ref().unwrap().recomputed,
                    if unknown { size } else { 2 }
                );
            }
        }
    }
    #[test]
    fn effect_summary_cache_preserves_outputs_and_loads_only_reachable_functions() {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        for size in [2, 32, 256] {
            for shape in ["plain", "chain", "fanout", "cycle", "locks", "class"] {
                let root = std::env::temp_dir().join(format!(
                    "willow-effect-summary-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                ));
                std::fs::create_dir_all(root.join("src")).unwrap();
                std::fs::write(
                    root.join("project.toml"),
                    "[project]\nname='summary_example'\nversion='1.0.0'\n[willow]\nmanifest-version=1\n",
                ).unwrap();
                let entry = root.join("src/main.wi");
                std::fs::write(
                    root.join("src/helper.wi"),
                    "pub fn unused() -> i64 { return 7; }\n",
                )
                .unwrap();
                let mut source = String::from("import helper;\n");
                if shape == "class" {
                    source.push_str("class Box { pub fn value(self) -> i64 { return 1; } }\n");
                }
                for i in 0..size {
                    source.push_str(&format!("fn item{i}() -> i64 {{ "));
                    if shape == "locks" {
                        source.push_str("let m = Mutex::new(1); let ch = Channel<i64>::new(); ch.close(); lock m as v { v; } ");
                    }
                    if shape == "cycle" {
                        source.push_str(&format!("item{}(); ", (i + 1) % size));
                    } else if matches!(shape, "chain" | "locks") && i + 1 < size {
                        source.push_str(&format!("item{}(); ", i + 1));
                    } else if shape == "fanout" && i == 0 {
                        for j in 1..size {
                            source.push_str(&format!("item{j}(); "));
                        }
                    }
                    source.push_str("return 1; }\n");
                }
                source.push_str("fn main() { println(item0()); }\n");
                std::fs::write(&entry, &source).unwrap();
                let map = SourceMap::new(entry.to_str().unwrap(), &source);
                let mut inputs = crate::compiler_db::inputs::CompilerInputs::native(
                    crate::CompilerOptions::debug(),
                    root.clone(),
                )
                .resolve_project(Some(&root))
                .unwrap();
                inputs.capture_analysis = true;
                let frontend = crate::run_frontend_revision(
                    &source,
                    &root.join("src"),
                    &map,
                    inputs,
                    &mut Quiet,
                    None,
                    None,
                )
                .unwrap();
                let snapshot =
                    crate::ai::snapshot(&frontend, &entry, &source, Some(&root)).unwrap();
                assert!(
                    snapshot
                        .semantic
                        .modules
                        .iter()
                        .any(|m| !m.dependencies.is_empty())
                );
                assert_eq!(snapshot.revision, snapshot.digest().unwrap());
                let revision = resident::Revision::new(&snapshot).unwrap().value().unwrap();
                let mut baseline = direct::DirectSession::new(snapshot.clone()).unwrap();
                let expected = baseline
                    .query_typed_with_options(
                        direct::DirectCommand::Effects,
                        "item0",
                        &direct::SelectorFilter::default(),
                        direct::DirectQueryOptions::default(),
                    )
                    .unwrap();
                assert_eq!(baseline.session.revision(), revision);
                assert_eq!(snapshot.revision, baseline.snapshot().revision);
                let path = root.join("effects.cache");
                assert_eq!(
                    save(
                        &path,
                        Prepared {
                            snapshot,
                            state: None,
                            graph: EffectProblem::<()>::new()
                                .solve_incremental(
                                    &crate::semantic::call_graph::CallGraph::default(),
                                    None
                                )
                                .store()
                        }
                    )
                    .unwrap(),
                    Some(revision.clone()),
                    "{shape} summaries not retained"
                );
                let mut stored = Store::open(&path).unwrap();
                let header: Header = stored.read("header").unwrap();
                let root_module = header.root.unwrap();
                assert!(root_module.dependencies.is_empty());
                let (_, duplicate): (String, Option<ModuleEvidence>) = stored
                    .read(&format!("source/{}", root_module.path))
                    .unwrap();
                assert!(duplicate.is_none());
                assert!(
                    stored
                        .read::<ModuleEvidence>(&format!("module/{}", root_module.path))
                        .is_err()
                );
                let mut restored = load(&path, &revision, "item0").unwrap();
                assert_eq!(restored.session.revision(), revision);
                assert_eq!(
                    restored.snapshot().functions.len(),
                    if matches!(shape, "plain" | "class") {
                        1
                    } else {
                        size
                    }
                );
                let actual = restored
                    .query_typed_with_options(
                        direct::DirectCommand::Effects,
                        "item0",
                        &direct::SelectorFilter::default(),
                        direct::DirectQueryOptions::default(),
                    )
                    .unwrap();
                assert_eq!(
                    serde_json::to_value(actual).unwrap(),
                    serde_json::to_value(expected).unwrap(),
                    "{shape} {size}"
                );
                if shape == "class" {
                    for selector in ["Box::value", "value"] {
                        let mut method = load(&path, &revision, selector).unwrap();
                        assert_eq!(method.snapshot().functions.len(), 1);
                        let query = |session: &mut direct::DirectSession| {
                            serde_json::to_value(
                                session
                                    .query_typed_with_options(
                                        direct::DirectCommand::Effects,
                                        selector,
                                        &direct::SelectorFilter::default(),
                                        direct::DirectQueryOptions::default(),
                                    )
                                    .unwrap(),
                            )
                            .unwrap()
                        };
                        assert_eq!(query(&mut method), query(&mut baseline));
                    }
                }
                assert!(load(&path, "wrong revision", "item0").is_err());
                std::fs::remove_dir_all(root).unwrap();
            }
        }
    }
}
