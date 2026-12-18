//! Single-evaluator revision validation. Values remain shared; dependency
//! metadata belongs to this engine and is never serialized with an artifact.
use super::retained::Retained;
use crate::{module::UnitId, parser::ast::BodyId, semantic::ids::FunctionId};
use anyhow::{Context, Result};
use std::{
    any::Any,
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
)]
pub(crate) struct Revision(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ResultFingerprint(u128);
impl serde::Serialize for ResultFingerprint {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0.to_string())
    }
}
impl<'de> serde::Deserialize<'de> for ResultFingerprint {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let value = <String as serde::Deserialize>::deserialize(deserializer)?;
        value.parse().map(Self).map_err(serde::de::Error::custom)
    }
}
impl ResultFingerprint {
    /// Callers supply canonical bytes, never Debug output or numeric intern IDs.
    pub(crate) fn bytes(bytes: &[u8]) -> Self {
        Self(
            bytes
                .iter()
                .fold(0x6c62272e07bb014262b821756295c58d, |h, b| {
                    (h ^ u128::from(*b)).wrapping_mul(0x1000000000000000000013b)
                }),
        )
    }
}

/// Stability of a captured input, ordered from frequently edited to immutable.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
)]
pub(crate) enum Durability {
    #[default]
    Low,
    Medium,
    High,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) enum InputNode {
    Source(PathBuf),
    SemanticSymbol(UnitId, String),
    VisibleDeclarations(UnitId),
    DispatchDeclaration(UnitId, crate::semantic::ids::TypeId),
    DispatchChildren(UnitId, crate::semantic::ids::TypeId),
    InterfaceDispatch(UnitId, FunctionId),
    ResolvedReference(super::references::SymbolUseId),
    ReferenceMembers(super::references::SymbolId),
    LayoutDeclaration(crate::semantic::ids::TypeId),
    GcNamedType(crate::semantic::ids::TypeId),
    InterfaceDeclaration(crate::semantic::ids::TypeId),
    DerivedDependencies(QueryNode),
    EffectRoots(UnitId),
    ComputedEffect(UnitId, FunctionId),
    Manifest(PathBuf),
    Lock(PathBuf),
    PackageGraph,
    Options,
    Target,
    RuntimeCapabilities,
    Features,
    CompilerStamp,
    StdlibStamp,
    RuntimeAbiRevision,
    ManifestMode,
    Entry,
    SyntaxSignature(PathBuf, String),
    BodySyntax(PathBuf, String),
}

impl InputNode {
    fn durability(&self) -> Durability {
        match self {
            Self::Manifest(_) | Self::Lock(_) | Self::PackageGraph => Durability::Medium,
            Self::CompilerStamp
            | Self::StdlibStamp
            | Self::RuntimeAbiRevision
            | Self::RuntimeCapabilities => Durability::High,
            // A filesystem path alone never proves immutability.
            _ => Durability::Low,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) enum QueryNode {
    CompilerEnvironment,
    Parse(PathBuf),
    Declarations(UnitId),
    SyntaxDeclarations(PathBuf),
    SyntaxImports(PathBuf),
    VisibleScope(UnitId, PathBuf),
    SyntaxSignature(PathBuf, String),
    BodySyntax(PathBuf, String),
    SemanticSignature(UnitId, String),
    DispatchTargets(UnitId, crate::semantic::ids::TypeId, String),
    InterfaceDispatchTargets(UnitId, FunctionId),
    Signature(UnitId, FunctionId),
    TypedBody(BodyId),
    NormalizedBody(BodyId),
    DefiniteAssignment(BodyId),
    AsyncBorrowReport(BodyId),
    ResolvedReferences(BodyId),
    ResolvedReference(super::references::SymbolUseId),
    SymbolReferences(super::references::SymbolId),
    Effects(FunctionId),
    DirectEffects(BodyId),
    EffectInventory(UnitId),
    EffectCapabilities(UnitId, FunctionId),
    EffectEvidence(UnitId, FunctionId),
    References(UnitId),
    Layout(super::layout::TargetLayoutKey),
    ClassLayout(crate::semantic::ids::TypeId),
    GcLayout(crate::semantic::ids::TypeId),
    InterfaceLayout(crate::semantic::ids::TypeId),
    LirBody(BodyId),
    LirUnit(UnitId),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
enum DependencyNode {
    Input(InputNode),
    Query(QueryNode),
}
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct Dependency {
    node: DependencyNode,
    observed_changed_at: Revision,
}

/// Equality is mandatory even when fingerprints match: collisions cannot cause
/// stale reuse. Each family chooses its semantic, diagnostics-inclusive value.
#[derive(Clone)]
pub(crate) struct QueryValue {
    value: Arc<dyn Any>,
    fingerprint: ResultFingerprint,
    equivalent: fn(&dyn Any, &dyn Any) -> bool,
    retained_bytes: usize,
}
impl QueryValue {
    pub(crate) fn new<V: Eq + Retained + 'static>(
        value: V,
        fingerprint: ResultFingerprint,
    ) -> Self {
        Self {
            retained_bytes: value.retained_bytes(),
            value: Arc::new(value),
            fingerprint,
            equivalent: |a, b| {
                a.downcast_ref::<V>()
                    .zip(b.downcast_ref::<V>())
                    .is_some_and(|(a, b)| a == b)
            },
        }
    }
    fn equivalent(&self, other: &Self) -> bool {
        self.fingerprint == other.fingerprint && (self.equivalent)(&*self.value, &*other.value)
    }
    pub(crate) fn downcast<V: 'static>(&self) -> Option<&V> {
        self.value.downcast_ref()
    }
    pub(crate) fn get<V: 'static>(&self) -> &V {
        self.value
            .downcast_ref()
            .expect("tracked query result type mismatch")
    }
}

#[derive(Clone)]
struct Input {
    value: QueryValue,
    changed_at: Revision,
    durability: Durability,
}
#[derive(Clone)]
struct Memo {
    result: std::result::Result<QueryValue, Arc<str>>,
    verified_at: Revision,
    changed_at: Revision,
    dependencies: Arc<[Dependency]>,
    durability: Durability,
    retained_bytes: usize,
}

#[derive(Default)]
struct Edges {
    ordered: Vec<Dependency>,
    index: Option<HashSet<DependencyNode>>,
}
impl Edges {
    fn insert(&mut self, edge: Dependency) {
        const SMALL: usize = 8;
        if let Some(index) = &mut self.index {
            if !index.insert(edge.node.clone()) {
                return;
            }
        } else {
            if self.ordered.iter().any(|old| old.node == edge.node) {
                return;
            }
            if self.ordered.len() == SMALL {
                let mut index: HashSet<_> = self.ordered.iter().map(|d| d.node.clone()).collect();
                index.insert(edge.node.clone());
                self.index = Some(index);
            }
        }
        self.ordered.push(edge);
    }
}
struct EvalFrame {
    node: QueryNode,
    dependencies: Edges,
    recording: bool,
}
// Purity/ownership sentinel only: evaluation frames and dependency edges live in
// TrackedQueryTable and are passed to providers explicitly. The ambient sentinel
// detects *any* accidental untracked I/O or cross-database read in a provider,
// including APIs that do not receive a table. The pointer is compared, not read.
thread_local! {
    static ACTIVE: Cell<(usize, *const TrackedQueryTable)> = const { Cell::new((0, std::ptr::null())) };
}
pub(crate) fn assert_frozen_read() {
    debug_assert!(
        ACTIVE.with(|n| n.get().0 == 0),
        "frozen read bypasses tracked dependencies"
    );
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct TrackedStats {
    pub inputs_changed: usize,
    pub green_validations: usize,
    pub durability_shortcuts: usize,
    pub dependency_reads: usize,
    pub validated: usize,
    pub invalidation_nodes_visited: usize,
    pub invalidation_edges_visited: usize,
    pub recomputed: usize,
    pub green_after_recompute: usize,
    pub changed: usize,
    pub dependency_edges_visited: usize,
    pub candidate_entries_cloned: usize,
    pub reclamation_nodes_visited: usize,
    pub reclamation_edges_visited: usize,
    pub accounting_entries_visited: usize,
    pub accounting_edges_visited: usize,
    pub reclamation_credit_added: usize,
    pub validation_metadata_entries: usize,
    pub auxiliary_accounting_entries: usize,
    pub memo_entries_written: usize,
}

/// Dispatcher implementations may only read captured inputs and other queries.
/// Source capture, resolution and artifact I/O remain outside this boundary.
pub(crate) trait QueryProvider {
    fn compute(
        &self,
        table: &TrackedQueryTable,
        node: &QueryNode,
    ) -> Result<QueryOutcome<QueryValue>>;
    fn contains_body(&self, _body: BodyId) -> bool {
        false
    }
}

/// A deferred query needs work outside pure evaluation and cannot publish a memo.
pub(crate) enum QueryOutcome<T> {
    Ready(T),
    Deferred(Box<QueryNode>),
}

impl<T> QueryOutcome<T> {
    fn map<U>(self, f: impl FnOnce(T) -> U) -> QueryOutcome<U> {
        match self {
            Self::Ready(value) => QueryOutcome::Ready(f(value)),
            Self::Deferred(node) => QueryOutcome::Deferred(node),
        }
    }
}

// Propagate both a failed read and a deferred dependency through a provider.
macro_rules! query_ready {
    ($read:expr) => {
        match $read? {
            QueryOutcome::Ready(value) => value,
            QueryOutcome::Deferred(node) => return Ok(QueryOutcome::Deferred(node)),
        }
    };
}
pub(crate) use query_ready;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct QueryCycle(Arc<str>);

#[derive(Default)]
pub(crate) struct TrackedQueryTable {
    revision: Revision,
    last_changed: [Revision; 3],
    inputs: super::compact::Map<InputNode, Input>,
    states: RefCell<super::compact::Map<QueryNode, Memo>>,
    source_inputs: im::HashSet<PathBuf>,
    dependents: RefCell<super::compact::Map<DependencyNode, super::compact::Set<QueryNode>>>,
    dirty: RefCell<im::HashSet<QueryNode>>,
    pending_invalidations: RefCell<im::HashSet<DependencyNode>>,
    reverse_bytes: Cell<usize>,
    input_bytes: usize,
    memo_bytes: Cell<usize>,
    dependency_edges: Cell<usize>,
    journal_bytes: Cell<usize>,
    validation_bytes: Cell<usize>,
    demanded_bytes: Cell<usize>,
    reclamation_credit: Cell<usize>,
    last_sweep_work: usize,
    demanded: RefCell<HashSet<QueryNode>>,
    inflight: RefCell<HashSet<QueryNode>>,
    green: RefCell<HashMap<QueryNode, Durability>>,
    changed_queries: RefCell<HashSet<QueryNode>>,
    stack: RefCell<Vec<EvalFrame>>,
    stats: Cell<TrackedStats>,
    #[cfg(test)]
    recomputations: RefCell<HashMap<QueryNode, usize>>,
    // A cycle leaves an unrecorded dependency. Poison the active evaluation,
    // even if a provider catches or reformats the error, until its root unwinds.
    cycle_error: RefCell<Option<Arc<str>>>,
    deferred: Cell<bool>,
}
impl TrackedQueryTable {
    /// A refresh works on an isolated memo graph; failed candidates are dropped.
    /// Payloads and dependency arrays remain shared through Arc.
    pub(crate) fn candidate(&self) -> Result<Self> {
        assert_frozen_read();
        anyhow::ensure!(
            self.stack.borrow().is_empty(),
            "candidate during evaluation"
        );
        Ok(Self {
            revision: self.revision,
            last_changed: self.last_changed,
            inputs: self.inputs.clone(),
            states: RefCell::new(self.states.borrow().clone()),
            source_inputs: self.source_inputs.clone(),
            dependents: RefCell::new(self.dependents.borrow().clone()),
            dirty: RefCell::new(self.dirty.borrow().clone()),
            pending_invalidations: RefCell::new(self.pending_invalidations.borrow().clone()),
            reverse_bytes: Cell::new(self.reverse_bytes.get()),
            input_bytes: self.input_bytes,
            memo_bytes: Cell::new(self.memo_bytes.get()),
            dependency_edges: Cell::new(self.dependency_edges.get()),
            reclamation_credit: Cell::new(self.reclamation_credit.get()),
            last_sweep_work: self.last_sweep_work,
            ..Default::default()
        })
    }

    pub(crate) fn advance_candidate(&mut self) -> Result<()> {
        self.revision = Revision(
            self.revision
                .0
                .checked_add(1)
                .context("revision overflow")?,
        );
        *self.changed_queries.get_mut() = HashSet::new();
        self.journal_bytes.set(0);
        self.green.get_mut().clear();
        self.validation_bytes.set(0);
        Ok(())
    }

    /// Capture each source once before evaluating its queries in a candidate.
    pub(crate) fn capture_candidate(&mut self, node: InputNode, value: QueryValue) {
        let durability = node.durability();
        self.capture_candidate_with_durability(node, value, durability);
    }
    pub(crate) fn capture_candidate_with_durability(
        &mut self,
        node: InputNode,
        value: QueryValue,
        durability: Durability,
    ) {
        assert_frozen_read();
        assert!(self.stack.get_mut().is_empty(), "capture during evaluation");
        if self
            .inputs
            .get(&node)
            .is_none_or(|old| old.durability != durability || !old.value.equivalent(&value))
        {
            let invalidates = self
                .inputs
                .get(&node)
                .map_or(durability, |old| old.durability.max(durability));
            self.changed(invalidates, self.revision);
            self.insert_input(
                node,
                Input {
                    value,
                    changed_at: self.revision,
                    durability,
                },
            );
        }
    }

    // Only descendants of a changed captured input need revision validation.
    // The index is shared by candidates and rebuilt alongside disk validation;
    // unrelated low-durability inputs no longer age every memo in the project.
    fn invalidate(&self, changed: DependencyNode) {
        let mut pending = vec![changed];
        while let Some(node) = pending.pop() {
            self.bump(|s| s.invalidation_nodes_visited += 1);
            let dependents = self
                .dependents
                .borrow()
                .get(&node)
                .cloned()
                .unwrap_or_default();
            for dependent in dependents {
                self.bump(|s| s.invalidation_edges_visited += 1);
                if self.dirty.borrow_mut().insert(dependent.clone()).is_none() {
                    self.green.borrow_mut().remove(&dependent);
                    pending.push(DependencyNode::Query(dependent));
                }
            }
        }
    }
    fn flush_invalidations(&self) {
        let pending = std::mem::take(&mut *self.pending_invalidations.borrow_mut());
        for node in pending {
            self.invalidate(node);
        }
    }
    fn index_dependencies(
        &self,
        node: &QueryNode,
        previous: &[Dependency],
        current: &[Dependency],
    ) {
        let size = |edges: &[Dependency]| {
            Self::dependency_bytes(edges)
                + edges.len() * (node.heap_bytes() + std::mem::size_of::<QueryNode>() + 256)
        };
        self.reverse_bytes
            .set(self.reverse_bytes.get() - size(previous) + size(current));
        let mut index = self.dependents.borrow_mut();
        for dependency in previous {
            if let Some(dependents) = index.get_mut(&dependency.node) {
                dependents.remove(node);
                if dependents.is_empty() {
                    index.remove(&dependency.node);
                }
            }
        }
        for dependency in current {
            index
                .entry(dependency.node.clone())
                .or_default()
                .insert(node.clone());
        }
    }
    fn credit(&self, work: usize) {
        self.reclamation_credit
            .set(self.reclamation_credit.get().saturating_add(work));
        self.bump(|stats| stats.reclamation_credit_added += work);
    }
    fn input_size(node: &InputNode, input: &Input) -> usize {
        node.heap_bytes() + input.value.retained_bytes
    }
    fn insert_input(&mut self, node: InputNode, input: Input) {
        self.pending_invalidations
            .borrow_mut()
            .insert(DependencyNode::Input(node.clone()));
        self.bump(|stats| stats.accounting_entries_visited += 1);
        self.credit(2);
        if let InputNode::Source(path) = &node {
            self.source_inputs.insert(path.clone());
        }
        let key_bytes = node.heap_bytes();
        self.input_bytes += key_bytes + input.value.retained_bytes;
        if let Some(old) = self.inputs.insert(node, input) {
            self.input_bytes -= key_bytes + old.value.retained_bytes;
        }
    }
    fn remove_input(&mut self, node: &InputNode) {
        if let Some(old) = self.inputs.remove(node) {
            self.pending_invalidations
                .borrow_mut()
                .insert(DependencyNode::Input(node.clone()));
            self.input_bytes -= Self::input_size(node, &old);
            if let InputNode::Source(path) = node {
                self.source_inputs.remove(path);
            }
        }
    }
    fn dependency_bytes(edges: &[Dependency]) -> usize {
        edges
            .iter()
            .map(|edge| {
                std::mem::size_of::<Dependency>()
                    + match &edge.node {
                        DependencyNode::Input(node) => node.heap_bytes(),
                        DependencyNode::Query(node) => node.heap_bytes(),
                    }
            })
            .sum()
    }
    fn memo_size(node: &QueryNode, memo: &Memo) -> usize {
        node.heap_bytes() + memo.retained_bytes
    }
    pub(crate) fn needs_compaction(&self) -> bool {
        self.last_sweep_work == 0 || self.reclamation_credit.get() >= self.last_sweep_work.max(128)
    }
    pub(crate) fn graph_size(&self) -> (usize, usize) {
        (self.states.borrow().len(), self.dependency_edges.get())
    }
    #[cfg(test)]
    /// Reclamation is amortized against changed inputs and rebuilt dependencies,
    /// not revisions or validation reads. Persistent candidates share untouched
    /// graph storage. A cold sweep establishes the initial accounting baseline.
    pub(crate) fn compact_amortized(
        &mut self,
        inventory: impl FnMut(&QueryNode) -> bool,
    ) -> (usize, usize) {
        if self.needs_compaction() {
            self.compact(inventory)
        } else {
            self.graph_size()
        }
    }
    #[cfg(test)]
    /// Explicit full collection, also used at serialization boundaries. Each
    /// actual node/edge visit is recorded; no graph scan determines the trigger.
    pub(crate) fn compact(&mut self, inventory: impl FnMut(&QueryNode) -> bool) -> (usize, usize) {
        self.compact_rooted(inventory, |_| false)
    }
    /// Inputs captured by the current candidate are current facts even when no
    /// retained query read them yet. Reclaiming them would make the next
    /// unchanged revision recapture them as changed inputs.
    pub(crate) fn compact_rooted(
        &mut self,
        mut inventory: impl FnMut(&QueryNode) -> bool,
        captured: impl Fn(&InputNode) -> bool,
    ) -> (usize, usize) {
        assert_frozen_read();
        assert!(self.stack.get_mut().is_empty());
        let mut live = std::mem::take(self.demanded.get_mut());
        self.demanded_bytes.set(0);
        let mut states = self.states.borrow_mut();
        let mut node_visits = states.len();
        live.extend(states.keys().filter(|node| inventory(node)).cloned());
        node_visits += live.len();
        let mut pending: Vec<_> = live.iter().cloned().collect();
        let mut inputs = HashSet::new();
        let mut edges = 0;
        while let Some(node) = pending.pop() {
            node_visits += 1;
            if let Some(memo) = states.get(&node) {
                edges += memo.dependencies.len();
                for dependency in memo.dependencies.iter() {
                    match &dependency.node {
                        DependencyNode::Input(input) => {
                            inputs.insert(input.clone());
                        }
                        DependencyNode::Query(query) => {
                            if live.insert(query.clone()) {
                                pending.push(query.clone());
                            }
                        }
                    }
                }
            }
        }
        let dead: Vec<_> = states
            .keys()
            .filter(|node| !live.contains(*node))
            .cloned()
            .collect();
        node_visits += states.len();
        node_visits += dead.len();
        for node in dead {
            if let Some(memo) = states.remove(&node) {
                self.index_dependencies(&node, &memo.dependencies, &[]);
                self.dirty.borrow_mut().remove(&node);
                edges += memo.dependencies.len();
                self.memo_bytes
                    .set(self.memo_bytes.get() - Self::memo_size(&node, &memo));
                self.dependency_edges
                    .set(self.dependency_edges.get() - memo.dependencies.len());
            }
        }
        drop(states);
        let dead: Vec<_> = self
            .inputs
            .keys()
            .filter(|node| !inputs.contains(*node) && !captured(node))
            .cloned()
            .collect();
        node_visits += self.inputs.len();
        node_visits += dead.len();
        for node in dead {
            self.remove_input(&node);
        }
        self.last_sweep_work = self.states.get_mut().len() * 5
            + self.inputs.len() * 2
            + self.dependency_edges.get() * 2;
        self.reclamation_credit.set(0);
        self.bump(|stats| {
            stats.reclamation_nodes_visited += node_visits;
            stats.reclamation_edges_visited += edges;
        });
        self.graph_size()
    }

    pub(crate) fn account_reclamation_indexes(&mut self, entries: usize) {
        self.last_sweep_work += entries;
        self.bump(|stats| stats.reclamation_nodes_visited += entries);
    }
    pub(crate) fn revision(&self) -> Revision {
        self.revision
    }
    /// Results first published or semantically changed in this candidate/revision.
    /// Green validation, recomputation with an equal result, and presentation-only
    /// refreshes are excluded. This is a sparse journal, not an inventory scan.
    /// It records successful memo publication, including changed cached errors;
    /// deferred or cyclic evaluations are not published and are excluded.
    ///
    /// Compaction only evicts cache entries, so it does not report semantic
    /// deletion. Consumers must obtain removed owners from their source inventory.
    /// New candidates, advanced revisions, and disk restoration start empty.
    pub(crate) fn changed_queries(&self) -> std::cell::Ref<'_, HashSet<QueryNode>> {
        self.changed_queries.borrow()
    }

    /// Refresh presentation data only; semantic equality and clocks must stay intact.
    pub(crate) fn refresh_value(&self, node: &QueryNode, value: QueryValue) -> Result<()> {
        assert_frozen_read();
        let mut states = self.states.borrow_mut();
        let Some(memo) = states.get_mut(node) else {
            anyhow::bail!("refresh of unevaluated query {node:?}");
        };
        anyhow::ensure!(
            memo.result.as_ref().is_ok_and(|old| old.equivalent(&value)),
            "semantic result changed during presentation refresh: {node:?}"
        );
        let old_bytes = memo
            .result
            .as_ref()
            .map_or_else(|error| error.len(), |value| value.retained_bytes);
        self.memo_bytes
            .set(self.memo_bytes.get() - old_bytes + value.retained_bytes);
        memo.retained_bytes = memo.retained_bytes - old_bytes + value.retained_bytes;
        memo.result = Ok(value);
        self.bump(|stats| {
            stats.accounting_entries_visited += 1;
            stats.memo_entries_written += 1;
        });
        Ok(())
    }
    pub(crate) fn peek(&self, node: &QueryNode) -> Option<QueryValue> {
        assert_frozen_read();
        match self.states.borrow().get(node) {
            Some(memo) => memo.result.as_ref().ok().cloned(),
            _ => None,
        }
    }
    #[cfg(test)]
    pub(crate) fn recomputations(&self, node: &QueryNode) -> usize {
        self.recomputations.borrow().get(node).copied().unwrap_or(0)
    }
    #[cfg(test)]
    pub(crate) fn query_dependencies(&self, node: &QueryNode) -> Vec<QueryNode> {
        match self.states.borrow().get(node) {
            Some(memo) => memo
                .dependencies
                .iter()
                .filter_map(|edge| match &edge.node {
                    DependencyNode::Query(node) => Some(node.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        }
    }
    pub(crate) fn retained_bytes(&self) -> usize {
        // HAMT paths and occupied leaf storage: a conservative per-entry bound.
        self.input_bytes
            + self.memo_bytes.get()
            + self.journal_bytes.get()
            + self.validation_bytes.get()
            + self.demanded_bytes.get()
            + self.reverse_bytes.get()
            + (self.dirty.borrow().len() + self.pending_invalidations.borrow().len()) * 256
            + self.inputs.len() * (std::mem::size_of::<(InputNode, Input)>() + 128) * 2
            + self.states.borrow().len() * (std::mem::size_of::<(QueryNode, Memo)>() + 128) * 2
    }
    #[cfg(test)]
    pub(crate) fn retention_profile(&self) -> std::collections::BTreeMap<String, usize> {
        let mut profile = std::collections::BTreeMap::new();
        for (node, input) in self.inputs.iter() {
            let name = format!("input:{node:?}")
                .split('(')
                .next()
                .unwrap()
                .to_owned();
            *profile.entry(name).or_default() += input.value.retained_bytes;
        }
        for (node, memo) in self.states.borrow().iter() {
            let name = format!("query:{node:?}")
                .split('(')
                .next()
                .unwrap()
                .to_owned();
            *profile.entry(name).or_default() +=
                memo.result.as_ref().map_or(0, |v| v.retained_bytes);
        }
        profile
    }
    pub(crate) fn verification_dump(&self) -> String {
        let mut rows: Vec<_> = self
            .states
            .borrow()
            .iter()
            .map(|(node, memo)| {
                format!(
                    "{node:?}: fingerprint={:?}, dependencies={:?}",
                    memo.result.as_ref().map(|v| v.fingerprint),
                    memo.dependencies
                )
            })
            .collect();
        rows.sort();
        rows.join("\n")
    }
    pub(crate) fn stats(&self) -> TrackedStats {
        self.stats.get()
    }
    pub(crate) fn matches_inputs(&self, values: &[(InputNode, QueryValue)]) -> bool {
        assert_frozen_read();
        values.iter().all(|(node, value)| {
            self.inputs
                .get(node)
                .is_some_and(|old| old.value.equivalent(value))
        })
    }

    #[cfg(test)]
    /// Commit a fully accepted input batch. Validation happens before this API;
    /// rejected refreshes must never mutate the accepted table.
    pub(crate) fn accept(&mut self, values: Vec<(InputNode, QueryValue)>) -> Result<bool> {
        self.accept_batch(values, false)
    }
    pub(crate) fn replace_inputs(&mut self, values: Vec<(InputNode, QueryValue)>) -> Result<bool> {
        self.accept_batch(values, true)
    }
    fn accept_batch(
        &mut self,
        values: Vec<(InputNode, QueryValue)>,
        replace: bool,
    ) -> Result<bool> {
        assert_frozen_read();
        assert!(
            self.stack.get_mut().is_empty(),
            "input mutation during evaluation"
        );
        let mut unique = HashSet::with_capacity(values.len());
        anyhow::ensure!(
            values.iter().all(|(n, _)| unique.insert(n.clone())),
            "duplicate tracked input"
        );
        let removed = replace && self.inputs.keys().any(|node| !unique.contains(node));
        // Compare each payload once, including large captured source values.
        let changes: Vec<_> = values
            .into_iter()
            .filter(|(node, value)| {
                self.inputs
                    .get(node)
                    .is_none_or(|old| !old.value.equivalent(value))
            })
            .collect();
        if !removed && changes.is_empty() {
            return Ok(false);
        }
        let next = Revision(
            self.revision
                .0
                .checked_add(1)
                .context("revision overflow")?,
        );
        for (node, value) in changes {
            let durability = node.durability();
            self.changed(durability, next);
            self.insert_input(
                node,
                Input {
                    value,
                    changed_at: next,
                    durability,
                },
            );
        }
        if removed {
            let removed_durability = self
                .inputs
                .iter()
                .filter(|(node, _)| !unique.contains(*node))
                .map(|(_, input)| input.durability)
                .max()
                .expect("removed inputs were detected before computing their durability");
            self.changed(removed_durability, next);
        }
        if replace {
            let dead: Vec<_> = self
                .inputs
                .keys()
                .filter(|node| !unique.contains(*node))
                .cloned()
                .collect();
            for node in dead {
                self.remove_input(&node);
            }
        }
        self.revision = next;
        *self.changed_queries.get_mut() = HashSet::new();
        self.journal_bytes.set(0);
        self.green.get_mut().clear();
        self.validation_bytes.set(0);
        Ok(true)
    }

    fn changed(&mut self, durability: Durability, revision: Revision) {
        for clock in &mut self.last_changed[..=durability as usize] {
            *clock = revision;
        }
        self.bump(|s| s.inputs_changed += 1);
    }

    /// Providers may probe an optional captured input only when their missing
    /// branch records another dependency that observes its future appearance.
    pub(crate) fn contains_input(&self, node: &InputNode) -> bool {
        self.assert_active_owner();
        self.inputs.contains_key(node)
    }

    pub(crate) fn input(&self, node: &InputNode) -> QueryValue {
        self.assert_active_owner();
        // Missing inputs are programming errors, not memoizable query failures:
        // a failure without its dependency could otherwise remain green forever.
        let input = self.inputs.get(node).unwrap_or_else(|| {
            panic!(
                "missing captured dependency {node:?} at {:?}",
                self.revision
            )
        });
        self.record(DependencyNode::Input(node.clone()), input.changed_at);
        input.value.clone()
    }
    fn record(&self, node: DependencyNode, changed_at: Revision) {
        if let Some(frame) = self.stack.borrow_mut().last_mut().filter(|f| f.recording) {
            self.bump(|s| s.dependency_reads += 1);
            frame.dependencies.insert(Dependency {
                node,
                observed_changed_at: changed_at,
            });
        }
    }
    /// Read a required value after its inputs or prepared result have been supplied.
    pub(crate) fn read(
        &self,
        provider: &impl QueryProvider,
        node: QueryNode,
    ) -> Result<QueryValue> {
        match self.evaluate(provider, node)? {
            QueryOutcome::Ready(value) => Ok(value),
            QueryOutcome::Deferred(node) => anyhow::bail!("deferred compiler query: {node:?}"),
        }
    }

    pub(crate) fn evaluate(
        &self,
        provider: &impl QueryProvider,
        node: QueryNode,
    ) -> Result<QueryOutcome<QueryValue>> {
        Ok(self.read_stamped(provider, node)?.map(|(value, _)| value))
    }
    /// The stamp changes only when exact query-value equality detects a change.
    /// It is meaningful within this table and its revision candidates only.
    pub(crate) fn read_stamped(
        &self,
        provider: &impl QueryProvider,
        node: QueryNode,
    ) -> Result<QueryOutcome<(QueryValue, Revision)>> {
        if self.demanded.borrow_mut().insert(node.clone()) {
            self.demanded_bytes.set(
                self.demanded_bytes.get()
                    + node.heap_bytes()
                    + (std::mem::size_of::<QueryNode>() + 32) * 2,
            );
        }
        self.flush_invalidations();
        let memo = query_ready!(self.validate(provider, &node));
        self.record(DependencyNode::Query(node), memo.changed_at);
        memo.result
            .map(|value| QueryOutcome::Ready((value, memo.changed_at)))
            .map_err(|error| anyhow::anyhow!("{error}"))
    }
    fn validate(
        &self,
        provider: &impl QueryProvider,
        node: &QueryNode,
    ) -> Result<QueryOutcome<Memo>> {
        // Dependency validation walks an explicit stack: nested bodies form
        // long dependency chains, and native recursion would make the stack
        // grow with source nesting. Only recomputation re-enters the provider.
        let mut frames = match query_ready!(self.begin(provider, node)) {
            Begin::Done(memo) => return Ok(QueryOutcome::Ready(memo)),
            Begin::Frame(frame) => Frames(vec![frame]),
        };
        self.drive(provider, &mut frames)
    }
    fn drive<'a>(
        &'a self,
        provider: &impl QueryProvider,
        frames: &mut Frames<'a>,
    ) -> Result<QueryOutcome<Memo>> {
        let mut child: Option<Memo> = None;
        loop {
            let Frame {
                previous,
                next,
                durability,
                shortcut,
                ..
            } = frames
                .0
                .last_mut()
                .expect("query driving retains an active frame until it returns");
            let old = previous
                .as_ref()
                .expect("green validation frames contain a previous memo");
            // Select an empty slice before iterating: filtering every edge would
            // still scan the entire dependency array on a durability shortcut.
            let dependencies = if *shortcut {
                &[][..]
            } else {
                &old.dependencies[..]
            };
            let mut green = true;
            if let Some(memo) = child.take() {
                *durability = (*durability).min(memo.durability);
                green = memo.changed_at == dependencies[*next].observed_changed_at;
                *next += 1;
            }
            let mut descend = None;
            while green && *next < dependencies.len() {
                let dependency = &dependencies[*next];
                self.bump(|s| s.dependency_edges_visited += 1);
                let changed_at = match &dependency.node {
                    DependencyNode::Input(input) => self.inputs.get(input).map(|v| {
                        *durability = (*durability).min(v.durability);
                        v.changed_at
                    }),
                    DependencyNode::Query(query) => match query_ready!(self.begin(provider, query))
                    {
                        Begin::Done(memo) => {
                            *durability = (*durability).min(memo.durability);
                            Some(memo.changed_at)
                        }
                        Begin::Frame(frame) => {
                            descend = Some(frame);
                            break;
                        }
                    },
                };
                green = changed_at == Some(dependency.observed_changed_at);
                *next += 1;
            }
            if let Some(frame) = descend {
                frames.0.push(frame);
                continue;
            }
            let frame = frames
                .0
                .pop()
                .expect("query driving retains an active frame until it returns");
            let memo = if green {
                self.publish_green(frame)
            } else {
                query_ready!(self.recompute(provider, frame))
            };
            if frames.0.is_empty() {
                return Ok(QueryOutcome::Ready(memo));
            }
            child = Some(memo);
        }
    }
    /// Enter one query: return a current memo, or a frame whose previous
    /// dependencies still need validation. A query without a memo computes.
    fn begin<'a>(
        &'a self,
        provider: &impl QueryProvider,
        node: &QueryNode,
    ) -> Result<QueryOutcome<Begin<'a>>> {
        self.assert_active_owner();
        self.check_cycle()?;
        if let QueryNode::TypedBody(body) | QueryNode::LirBody(body) = node {
            debug_assert!(
                provider.contains_body(*body),
                "dangling BodyId in {node:?} at {:?}",
                self.revision
            );
        }
        if self.inflight.borrow().contains(node) {
            let revision = self.revision;
            let error: Arc<str> = format!(
                "E0800: compiler query cycle: {} -> {node:?} (revision {})",
                self.stack
                    .borrow()
                    .iter()
                    .map(|f| format!("{:?}", f.node))
                    .collect::<Vec<_>>()
                    .join(" -> "),
                revision.0
            )
            .into();
            *self.cycle_error.borrow_mut() = Some(Arc::clone(&error));
            return Err(QueryCycle(error).into());
        }
        let previous = match self.states.borrow().get(node) {
            Some(memo) => {
                if let Some(&durability) = self.green.borrow().get(node) {
                    let mut memo = memo.clone();
                    memo.verified_at = self.revision;
                    memo.durability = durability;
                    return Ok(QueryOutcome::Ready(Begin::Done(memo)));
                }
                debug_assert!(
                    memo.changed_at <= memo.verified_at,
                    "invalid revision in {node:?}"
                );
                if !self.dirty.borrow().contains(node) {
                    return Ok(QueryOutcome::Ready(Begin::Done(memo.clone())));
                }
                Some(memo.clone())
            }
            None => None,
        };
        self.inflight.borrow_mut().insert(node.clone());
        let depth = self.stack.borrow().len();
        self.stack.borrow_mut().push(EvalFrame {
            node: node.clone(),
            dependencies: Edges::default(),
            recording: false,
        });
        ACTIVE.with(|n| n.set((n.get().0 + 1, self)));
        let guard = Guard {
            table: self,
            node: node.clone(),
            depth,
        };
        let Some(old) = &previous else {
            return self
                .recompute(
                    provider,
                    Frame {
                        guard,
                        previous,
                        next: 0,
                        durability: Durability::High,
                        shortcut: false,
                    },
                )
                .map(|outcome| outcome.map(Begin::Done));
        };
        self.bump(|s| s.validated += 1);
        crate::query_stats::tracked_event(node, "validate", self.revision.0);
        let shortcut = self.last_changed[old.durability as usize] <= old.verified_at;
        let durability = if shortcut {
            old.durability
        } else {
            Durability::High
        };
        Ok(QueryOutcome::Ready(Begin::Frame(Frame {
            guard,
            previous,
            next: 0,
            durability,
            shortcut,
        })))
    }
    fn publish_green(&self, frame: Frame<'_>) -> Memo {
        let Frame {
            guard,
            previous,
            durability,
            shortcut,
            ..
        } = frame;
        let node = &guard.node;
        let old = previous.expect("green validation frames contain a previous memo");
        self.bump(|s| {
            s.green_validations += 1;
            s.durability_shortcuts += usize::from(shortcut);
        });
        crate::query_stats::tracked_event(
            node,
            if shortcut {
                "durability-green"
            } else {
                "green"
            },
            self.revision.0,
        );
        let mut memo = old;
        memo.verified_at = self.revision;
        // Semantic backdating does not backdate durability. A child
        // can return the same value while gaining a less stable input.
        memo.durability = durability;
        self.dirty.borrow_mut().remove(node);
        self.green.borrow_mut().insert(node.clone(), durability);
        self.validation_bytes.set(
            self.validation_bytes.get()
                + node.heap_bytes()
                + (std::mem::size_of::<(QueryNode, Durability)>() + 32) * 2,
        );
        self.bump(|stats| stats.validation_metadata_entries += 1);
        memo
    }
    fn recompute(
        &self,
        provider: &impl QueryProvider,
        frame: Frame<'_>,
    ) -> Result<QueryOutcome<Memo>> {
        let Frame {
            guard, previous, ..
        } = frame;
        let node = &guard.node;
        self.stack
            .borrow_mut()
            .last_mut()
            .expect("recomputation runs inside its active query frame")
            .recording = true;
        crate::query_stats::tracked_event(node, "recompute", self.revision.0);
        let result = match provider.compute(self, node) {
            Ok(QueryOutcome::Deferred(node)) => {
                self.deferred.set(true);
                return Ok(QueryOutcome::Deferred(node));
            }
            _ if self.deferred.get() => return Ok(QueryOutcome::Deferred(Box::new(node.clone()))),
            Ok(QueryOutcome::Ready(value)) => Ok(value),
            Err(error) => Err(error),
        };
        self.bump(|s| s.recomputed += 1);
        #[cfg(test)]
        {
            *self
                .recomputations
                .borrow_mut()
                .entry(node.clone())
                .or_default() += 1;
        }
        // Do not publish a failed memo (or a caught-error fallback) whose
        // dependency set is incomplete. Guard removes the Computing entry.
        self.check_cycle()?;
        let result = result.map_err(|e| Arc::<str>::from(format!("{e:#}")));
        let dependencies = std::mem::take(
            &mut self
                .stack
                .borrow_mut()
                .last_mut()
                .expect("recomputation runs inside its active query frame")
                .dependencies,
        )
        .ordered;
        let equal = previous
            .as_ref()
            .is_some_and(|old| match (&old.result, &result) {
                (Ok(a), Ok(b)) => a.equivalent(b),
                (Err(a), Err(b)) => a == b,
                _ => false,
            });
        self.bump(|s| {
            if equal {
                s.green_after_recompute += 1;
            } else {
                s.changed += 1;
            }
        });
        let durability = dependencies
            .iter()
            .map(|edge| match &edge.node {
                DependencyNode::Input(node) => self.inputs[node].durability,
                DependencyNode::Query(node) => self
                    .green
                    .borrow()
                    .get(node)
                    .copied()
                    .unwrap_or(self.states.borrow()[node].durability),
            })
            .min()
            .unwrap_or(Durability::High);
        let dependency_bytes = Self::dependency_bytes(&dependencies);
        let previous_accounting = previous
            .as_ref()
            .map(|memo| (Self::memo_size(node, memo), memo.dependencies.len()));
        self.index_dependencies(
            node,
            previous.as_ref().map_or(&[], |old| &old.dependencies),
            &dependencies,
        );
        let mut memo = Memo {
            retained_bytes: dependency_bytes,
            durability,
            changed_at: if equal {
                previous
                    .as_ref()
                    .expect("an equal result requires a previous memo")
                    .changed_at
            } else {
                self.revision
            },
            verified_at: self.revision,
            // Keep the old Arc if the semantic result is identical.
            result: if equal {
                previous
                    .expect("an equal result requires a previous memo")
                    .result
            } else {
                result
            },
            dependencies: dependencies.into(),
        };
        memo.retained_bytes += memo
            .result
            .as_ref()
            .map_or_else(|error| error.len(), |value| value.retained_bytes);
        self.memo_bytes.set(
            self.memo_bytes.get() - previous_accounting.map_or(0, |v| v.0)
                + Self::memo_size(node, &memo),
        );
        self.dependency_edges.set(
            self.dependency_edges.get() - previous_accounting.map_or(0, |v| v.1)
                + memo.dependencies.len(),
        );
        self.bump(|stats| {
            stats.memo_entries_written += 1;
            stats.accounting_entries_visited += 1;
            stats.accounting_edges_visited += memo.dependencies.len();
        });
        self.credit(6 + 2 * previous_accounting.map_or(0, |v| v.1) + 2 * memo.dependencies.len());
        self.states.borrow_mut().insert(node.clone(), memo.clone());
        self.dirty.borrow_mut().remove(node);
        if !equal {
            self.invalidate(DependencyNode::Query(node.clone()));
        }
        if !equal && self.changed_queries.borrow_mut().insert(node.clone()) {
            self.journal_bytes.set(
                self.journal_bytes.get()
                    + node.heap_bytes()
                    + (std::mem::size_of::<QueryNode>() + 32) * 2,
            );
        }
        Ok(QueryOutcome::Ready(memo))
    }
    fn bump(&self, f: impl FnOnce(&mut TrackedStats)) {
        let before = self.stats.get();
        let mut s = before;
        f(&mut s);
        crate::query_stats::tracked_counts(before, s);
        self.stats.set(s);
    }
    fn check_cycle(&self) -> Result<()> {
        if let Some(error) = self.cycle_error.borrow().as_ref() {
            return Err(QueryCycle(Arc::clone(error)).into());
        }
        Ok(())
    }
    fn assert_active_owner(&self) {
        assert!(
            ACTIVE.with(|n| {
                let (depth, owner) = n.get();
                depth == 0 || std::ptr::eq(owner, self)
            }),
            "cross-database read would lose a dependency at {:?}",
            self.revision
        );
    }
}

/// A query whose previous dependencies are being validated.
struct Frame<'a> {
    guard: Guard<'a>,
    previous: Option<Memo>,
    next: usize,
    durability: Durability,
    shortcut: bool,
}
/// Validation frames. Guards must unwind innermost first, like the native
/// call chain, on errors and panics alike; `Vec` drops front to back.
struct Frames<'a>(Vec<Frame<'a>>);
impl Drop for Frames<'_> {
    fn drop(&mut self) {
        while self.0.pop().is_some() {}
    }
}
enum Begin<'a> {
    Done(Memo),
    Frame(Frame<'a>),
}
/// Restores one query's evaluation state when its validation step ends.
struct Guard<'a> {
    table: &'a TrackedQueryTable,
    node: QueryNode,
    depth: usize,
}
impl Drop for Guard<'_> {
    fn drop(&mut self) {
        let mut stack = self.table.stack.borrow_mut();
        debug_assert_eq!(stack.len(), self.depth + 1, "eval-stack leak");
        debug_assert_eq!(stack.last().map(|f| &f.node), Some(&self.node));
        stack.pop();
        let deferred = self.table.deferred.get();
        if self.depth == 0 {
            self.table.deferred.set(false);
            self.table.cycle_error.borrow_mut().take();
        }
        ACTIVE.with(|n| {
            let (depth, owner) = n.get();
            n.set((depth - 1, if depth == 1 { std::ptr::null() } else { owner }));
        });
        let published = self.table.green.borrow().contains_key(&self.node)
            || matches!(self.table.states.borrow().get(&self.node),Some(memo) if memo.verified_at == self.table.revision);
        if !published
            && !deferred
            && let Some(memo) = self.table.states.borrow_mut().remove(&self.node)
        {
            self.table
                .memo_bytes
                .set(self.table.memo_bytes.get() - TrackedQueryTable::memo_size(&self.node, &memo));
            self.table
                .dependency_edges
                .set(self.table.dependency_edges.get() - memo.dependencies.len());
            self.table.bump(|stats| {
                stats.memo_entries_written += 1;
                stats.accounting_entries_visited += 1;
            });
            self.table.credit(6 + 2 * memo.dependencies.len());
        }
        self.table.inflight.borrow_mut().remove(&self.node);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct InputReader(InputNode);
    impl QueryProvider for InputReader {
        fn compute(
            &self,
            table: &TrackedQueryTable,
            _: &QueryNode,
        ) -> Result<QueryOutcome<QueryValue>> {
            Ok(QueryOutcome::Ready(table.input(&self.0)))
        }
    }
    #[test]
    fn candidate_reclamation_and_accounting_are_amortized() {
        let mut first_work = None;
        for size in [8, 32, 128] {
            let mut accepted = TrackedQueryTable::default();
            accepted
                .accept((0..size).map(|id| (input(id), value(0))).collect())
                .unwrap();
            for id in 0..size {
                accepted.read(&InputReader(input(id)), query(id)).unwrap();
            }
            accepted.compact(|_| true);
            let mut credit = 0;
            let mut work = 0;
            let mut collections = 0;
            for revision in 1..=1024 {
                let mut next = accepted.candidate().unwrap();
                next.advance_candidate().unwrap();
                next.capture_candidate(input(0), value(revision));
                next.read(&InputReader(input(0)), query(0)).unwrap();
                next.compact_amortized(|_| true);
                let stats = next.stats();
                credit += stats.reclamation_credit_added;
                work += stats.reclamation_nodes_visited + stats.reclamation_edges_visited;
                collections += usize::from(stats.reclamation_nodes_visited > 0);
                assert!(
                    work <= 4 * credit,
                    "size={size} revision={revision} work={work} credit={credit}"
                );
                assert_eq!(stats.candidate_entries_cloned, 0);
                assert_eq!(stats.memo_entries_written, 1);
                if revision == 1 {
                    let accounting = (
                        stats.accounting_entries_visited,
                        stats.accounting_edges_visited,
                    );
                    assert_eq!(*first_work.get_or_insert(accounting), accounting);
                }
                accepted = next;
            }
            assert!(collections > 0);
            for _ in 0..8 {
                let mut next = accepted.candidate().unwrap();
                next.read(&InputReader(input(0)), query(0)).unwrap();
                next.compact_amortized(|_| true);
                assert_eq!(next.stats().reclamation_credit_added, 0);
                assert_eq!(next.stats().reclamation_nodes_visited, 0);
                assert_eq!(next.stats().memo_entries_written, 0);
                accepted = next;
            }
        }
    }

    #[test]
    fn green_validation_does_not_rewrite_persistent_memos() {
        for size in [8, 32, 128] {
            let mut accepted = TrackedQueryTable::default();
            accepted
                .accept(vec![(input(0), value(0)), (input(1), value(0))])
                .unwrap();
            for id in 0..size {
                accepted.read(&InputReader(input(0)), query(id)).unwrap();
            }
            let mut next = accepted.candidate().unwrap();
            next.advance_candidate().unwrap();
            next.capture_candidate(input(1), value(1));
            for id in 0..size {
                next.read(&InputReader(input(0)), query(id)).unwrap();
            }
            assert_eq!(next.stats().memo_entries_written, 0);
            assert_eq!(next.stats().validation_metadata_entries, 0);
            assert_eq!(next.stats().invalidation_edges_visited, 0);
            for id in 0..size {
                let states = next.states.borrow();
                let Some(memo) = states.get(&query(id)) else {
                    panic!("missing memo")
                };
                assert_eq!(memo.verified_at, accepted.revision());
            }
        }
    }

    #[test]
    fn changed_query_journal_excludes_equal_recomputation_and_presentation() {
        struct Parity;
        impl QueryProvider for Parity {
            fn compute(
                &self,
                table: &TrackedQueryTable,
                _: &QueryNode,
            ) -> Result<QueryOutcome<QueryValue>> {
                Ok(QueryOutcome::Ready(value(
                    *table.input(&input(0)).get::<i64>() % 2,
                )))
            }
        }
        let mut table = TrackedQueryTable::default();
        table.accept(vec![(input(0), value(0))]).unwrap();
        table.read(&Parity, query(0)).unwrap();
        assert_eq!(*table.changed_queries(), HashSet::from([query(0)]));
        table.accept(vec![(input(0), value(2))]).unwrap();
        assert!(table.changed_queries().is_empty());
        table.read(&Parity, query(0)).unwrap();
        assert_eq!(table.stats().green_after_recompute, 1);
        assert!(table.changed_queries().is_empty());
        table.refresh_value(&query(0), value(0)).unwrap();
        assert!(table.changed_queries().is_empty());
        table.accept(vec![(input(0), value(3))]).unwrap();
        table.read(&Parity, query(0)).unwrap();
        table.read(&Parity, query(0)).unwrap();
        assert_eq!(*table.changed_queries(), HashSet::from([query(0)]));
    }

    #[test]
    fn changed_query_journal_is_candidate_local_and_revision_scoped() {
        let reader = InputReader(input(0));
        let mut accepted = TrackedQueryTable::default();
        accepted.accept(vec![(input(0), value(1))]).unwrap();
        accepted.read(&reader, query(0)).unwrap();
        let mut candidate = accepted.candidate().unwrap();
        assert!(candidate.changed_queries().is_empty());
        candidate.read(&reader, query(0)).unwrap();
        assert!(candidate.changed_queries().is_empty());
        candidate.advance_candidate().unwrap();
        candidate.capture_candidate(input(0), value(2));
        candidate.read(&reader, query(0)).unwrap();
        assert_eq!(*candidate.changed_queries(), HashSet::from([query(0)]));
        assert_eq!(*accepted.peek(&query(0)).unwrap().get::<i64>(), 1);
        assert_eq!(*accepted.changed_queries(), HashSet::from([query(0)]));
        assert!(!candidate.accept(vec![(input(0), value(2))]).unwrap());
        assert_eq!(candidate.changed_queries().len(), 1);
        candidate.advance_candidate().unwrap();
        assert!(candidate.changed_queries().is_empty());
        // Cache eviction is not evidence that the source owner was deleted.
        candidate.compact(|_| false);
        assert!(candidate.changed_queries().is_empty());
        let restored =
            TrackedQueryTable::from_disk(TrackedQueryTable::default().disk_snapshot().unwrap())
                .unwrap();
        assert!(restored.changed_queries().is_empty());
    }

    #[test]
    fn changed_query_journal_excludes_unpublished_deferred_and_cyclic_results() {
        struct Deferred;
        impl QueryProvider for Deferred {
            fn compute(
                &self,
                _: &TrackedQueryTable,
                node: &QueryNode,
            ) -> Result<QueryOutcome<QueryValue>> {
                Ok(QueryOutcome::Deferred(Box::new(node.clone())))
            }
        }
        struct Cycle;
        impl QueryProvider for Cycle {
            fn compute(
                &self,
                table: &TrackedQueryTable,
                node: &QueryNode,
            ) -> Result<QueryOutcome<QueryValue>> {
                table.evaluate(self, node.clone())
            }
        }
        let table = TrackedQueryTable::default();
        assert!(
            matches!(table.evaluate(&Deferred, query(0)).unwrap(), QueryOutcome::Deferred(node) if *node == query(0))
        );
        assert!(table.changed_queries().is_empty());
        assert!(table.read(&Cycle, query(0)).is_err());
        assert!(table.changed_queries().is_empty());
    }

    #[test]
    fn deferred_child_prevents_publication_and_recovers_after_preparation() {
        struct Parent {
            prepared: Cell<bool>,
            fail: bool,
        }
        impl QueryProvider for Parent {
            fn compute(
                &self,
                table: &TrackedQueryTable,
                node: &QueryNode,
            ) -> Result<QueryOutcome<QueryValue>> {
                if node == &query(1) {
                    let input = table.input(&input(0));
                    return Ok(if self.prepared.get() {
                        QueryOutcome::Ready(input)
                    } else {
                        QueryOutcome::Deferred(Box::new(node.clone()))
                    });
                }
                match table.evaluate(self, query(1))? {
                    QueryOutcome::Ready(value) => Ok(QueryOutcome::Ready(value)),
                    QueryOutcome::Deferred(_) if self.fail => anyhow::bail!("incomplete child"),
                    QueryOutcome::Deferred(_) => Ok(QueryOutcome::Ready(value(99))),
                }
            }
        }
        for fail in [false, true] {
            let parent = Parent {
                prepared: Cell::new(false),
                fail,
            };
            let mut table = TrackedQueryTable::default();
            table.accept(vec![(input(0), value(1))]).unwrap();
            assert!(
                matches!(table.evaluate(&parent, query(0)).unwrap(), QueryOutcome::Deferred(node) if *node == query(0))
            );
            assert!(table.states.borrow().is_empty());
            assert!(table.changed_queries().is_empty());
            parent.prepared.set(true);
            assert_eq!(*table.read(&parent, query(0)).unwrap().get::<i64>(), 1);
            table.accept(vec![(input(0), value(2))]).unwrap();
            parent.prepared.set(false);
            // Validation of an existing edge propagates the child's identity
            // and preserves both previous memos for another attempt.
            assert!(
                matches!(table.evaluate(&parent, query(0)).unwrap(), QueryOutcome::Deferred(node) if *node == query(1))
            );
            assert!(table.changed_queries().is_empty());
            assert_eq!(table.states.borrow().len(), 2);
            parent.prepared.set(true);
            assert_eq!(*table.read(&parent, query(0)).unwrap().get::<i64>(), 2);
            assert_eq!(table.changed_queries().len(), 2);
        }
    }

    #[test]
    fn changed_query_journal_tracks_only_demanded_results_and_cached_errors() {
        struct Fallible;
        impl QueryProvider for Fallible {
            fn compute(
                &self,
                table: &TrackedQueryTable,
                _: &QueryNode,
            ) -> Result<QueryOutcome<QueryValue>> {
                let n = *table.input(&input(0)).get::<i64>();
                anyhow::bail!("failure {n}")
            }
        }
        for count in [8, 32, 128] {
            let reader = InputReader(input(0));
            let mut table = TrackedQueryTable::default();
            table.accept(vec![(input(0), value(0))]).unwrap();
            for i in 0..count {
                table.read(&reader, query(i)).unwrap();
            }
            table.accept(vec![(input(0), value(1))]).unwrap();
            table.read(&reader, query(0)).unwrap();
            assert_eq!(*table.changed_queries(), HashSet::from([query(0)]));
            assert!(table.read(&Fallible, query(count)).is_err());
            assert_eq!(
                *table.changed_queries(),
                HashSet::from([query(0), query(count)])
            );
            table.advance_candidate().unwrap();
            assert!(table.read(&Fallible, query(count)).is_err());
            assert!(table.changed_queries().is_empty());
            table.advance_candidate().unwrap();
            table.capture_candidate(input(0), value(2));
            assert!(table.read(&Fallible, query(count)).is_err());
            assert_eq!(*table.changed_queries(), HashSet::from([query(count)]));
        }
    }

    #[test]
    fn durability_shortcuts_skip_edges_and_respect_intervening_revisions() {
        for high in [
            InputNode::CompilerStamp,
            InputNode::StdlibStamp,
            InputNode::RuntimeCapabilities,
        ] {
            let reader = InputReader(high.clone());
            let mut table = TrackedQueryTable::default();
            table
                .accept(vec![(high.clone(), value(1)), (input(0), value(0))])
                .unwrap();
            table.read(&reader, query(0)).unwrap();
            for n in 1..4 {
                table.accept(vec![(input(0), value(n))]).unwrap();
            }
            let before = table.stats();
            assert_eq!(*table.read(&reader, query(0)).unwrap().get::<i64>(), 1);
            assert_eq!(
                table.stats().dependency_edges_visited,
                before.dependency_edges_visited
            );
            assert_eq!(
                table.stats().durability_shortcuts,
                before.durability_shortcuts
            );
            table.accept(vec![(high, value(2))]).unwrap();
            table.accept(vec![(input(0), value(9))]).unwrap();
            assert_eq!(*table.read(&reader, query(0)).unwrap().get::<i64>(), 2);
            assert_eq!(table.stats().recomputed, 2);
        }
    }
    #[test]
    fn local_paths_are_low_and_medium_changes_invalidate_medium_consumers() {
        assert_eq!(input(0).durability(), Durability::Low);
        for node in [
            InputNode::Manifest("project.toml".into()),
            InputNode::Lock("project.lock".into()),
            InputNode::PackageGraph,
        ] {
            assert_eq!(node.durability(), Durability::Medium);
            let reader = InputReader(node.clone());
            let mut table = TrackedQueryTable::default();
            table.accept(vec![(node.clone(), value(1))]).unwrap();
            table.read(&reader, query(0)).unwrap();
            table.accept(vec![(input(0), value(2))]).unwrap();
            table.read(&reader, query(0)).unwrap();
            assert_eq!(table.stats().dependency_edges_visited, 0);
            table.accept(vec![(node, value(3))]).unwrap();
            assert_eq!(*table.read(&reader, query(0)).unwrap().get::<i64>(), 3);
        }
    }
    #[test]
    fn green_parent_inherits_downgraded_dependency_durability() {
        struct Chain(usize);
        impl QueryProvider for Chain {
            fn compute(
                &self,
                table: &TrackedQueryTable,
                node: &QueryNode,
            ) -> Result<QueryOutcome<QueryValue>> {
                let QueryNode::Parse(path) = node else {
                    unreachable!()
                };
                let index: usize = path.file_stem().unwrap().to_str().unwrap().parse().unwrap();
                if index < self.0 {
                    table.evaluate(self, query(index + 1))
                } else {
                    Ok(QueryOutcome::Ready(table.input(&input(0))))
                }
            }
        }
        for depth in [1, 8, 64] {
            for (before, after) in [
                (Durability::High, Durability::Medium),
                (Durability::High, Durability::Low),
                (Durability::Medium, Durability::Low),
            ] {
                let chain = Chain(depth);
                let mut table = TrackedQueryTable::default();
                table.advance_candidate().unwrap();
                table.capture_candidate_with_durability(input(0), value(1), before);
                table.read(&chain, query(0)).unwrap();
                table.advance_candidate().unwrap();
                table.capture_candidate_with_durability(input(0), value(1), after);
                table.read(&chain, query(0)).unwrap();
                assert_eq!(table.stats().dependency_edges_visited, depth + 1);
                assert_eq!(table.stats().recomputed, depth + 2);
                table.advance_candidate().unwrap();
                table.capture_candidate_with_durability(input(0), value(2), after);
                assert_eq!(*table.read(&chain, query(0)).unwrap().get::<i64>(), 2);
                assert_eq!(table.stats().dependency_edges_visited, 2 * (depth + 1));
            }
        }
    }
    #[test]
    fn revision_compaction_bounds_deleted_queries_over_hundreds_of_edits() {
        let mut accepted = TrackedQueryTable::default();
        for revision in 0..400 {
            let mut candidate = accepted.candidate().unwrap();
            candidate
                .accept(vec![(input(revision), value(revision as i64))])
                .unwrap();
            candidate
                .read(&InputReader(input(revision)), query(revision))
                .unwrap();
            assert_eq!(candidate.compact(|_| false), (1, 1));
            assert_eq!(candidate.inputs.len(), 1);
            accepted = candidate;
        }
    }
    #[test]
    fn input_mutation_does_not_walk_ten_thousand_consumers() {
        let reader = InputReader(input(0));
        let mut table = TrackedQueryTable::default();
        table.accept(vec![(input(0), value(0))]).unwrap();
        for i in 0..10_000 {
            table.read(&reader, query(i)).unwrap();
        }
        let before = table.stats();
        table.accept(vec![(input(0), value(1))]).unwrap();
        assert_eq!(table.stats().validated, before.validated);
        assert_eq!(
            table.stats().dependency_edges_visited,
            before.dependency_edges_visited
        );
        assert_eq!(table.stats().recomputed, before.recomputed);
        assert_eq!(
            table.stats().invalidation_edges_visited,
            before.invalidation_edges_visited
        );
        table.read(&reader, query(42)).unwrap();
        assert_eq!(table.stats().recomputed, before.recomputed + 1);
        assert_eq!(
            table.stats().dependency_edges_visited,
            before.dependency_edges_visited + 1
        );
    }

    struct RecoveringCycle {
        length: usize,
        catch: bool,
    }
    impl QueryProvider for RecoveringCycle {
        fn compute(
            &self,
            table: &TrackedQueryTable,
            node: &QueryNode,
        ) -> Result<QueryOutcome<QueryValue>> {
            if node == &query(0) && *table.input(&input(0)).get::<i64>() != 0 {
                return Ok(QueryOutcome::Ready(value(42)));
            }
            let QueryNode::Parse(path) = node else {
                unreachable!()
            };
            let index: usize = path.file_stem().unwrap().to_str().unwrap().parse().unwrap();
            let result = table.evaluate(self, query((index + 1) % self.length));
            if self.catch {
                Ok(result.unwrap_or_else(|_| QueryOutcome::Ready(value(99))))
            } else {
                result.context("dependent query failed")
            }
        }
    }
    #[test]
    fn cycle_failures_recover_after_input_change_from_either_entry() {
        for length in [2, 16, 64] {
            for entry in [0, 1] {
                let mut table = TrackedQueryTable::default();
                let provider = RecoveringCycle {
                    length,
                    catch: false,
                };
                table.accept(vec![(input(0), value(0))]).unwrap();
                assert!(
                    table
                        .read(&provider, query(0))
                        .err()
                        .unwrap()
                        .to_string()
                        .contains("E0800")
                );
                assert!(table.states.borrow().is_empty());
                assert_eq!(table.stats().recomputed, length);
                table.accept(vec![(input(0), value(1))]).unwrap();
                assert_eq!(
                    *table.read(&provider, query(entry)).unwrap().get::<i64>(),
                    42
                );
                assert_eq!(
                    *table
                        .read(&provider, query(1 - entry))
                        .unwrap()
                        .get::<i64>(),
                    42
                );
                let stats = table.stats();
                assert_eq!(stats.recomputed, 2 * length);
                table.read(&provider, query(entry)).unwrap();
                assert_eq!(table.stats(), stats);
                // Now introduce a cycle while validating previously green memos.
                table.accept(vec![(input(0), value(0))]).unwrap();
                assert!(table.read(&provider, query(0)).is_err());
                assert!(table.states.borrow().is_empty());
                table.accept(vec![(input(0), value(1))]).unwrap();
                assert_eq!(*table.read(&provider, query(1)).unwrap().get::<i64>(), 42);
                assert!(table.stack.borrow().is_empty());
                assert_frozen_read();
            }
        }
    }
    #[test]
    fn caught_cycle_cannot_publish_success_with_missing_dependencies() {
        let mut table = TrackedQueryTable::default();
        let provider = RecoveringCycle {
            length: 2,
            catch: true,
        };
        table.accept(vec![(input(0), value(0))]).unwrap();
        for _ in 0..2 {
            assert!(table.read(&provider, query(0)).is_err());
            assert!(table.states.borrow().is_empty());
        }
        table.accept(vec![(input(0), value(1))]).unwrap();
        assert_eq!(*table.read(&provider, query(1)).unwrap().get::<i64>(), 42);
    }
    fn value(n: i64) -> QueryValue {
        QueryValue::new(n, ResultFingerprint::bytes(&n.to_le_bytes()))
    }
    fn input(n: usize) -> InputNode {
        InputNode::Source(format!("{n}.wi").into())
    }
    fn query(n: usize) -> QueryNode {
        QueryNode::Parse(format!("{n}.wi").into())
    }
    struct Graph {
        edges: HashMap<QueryNode, Vec<DependencyNode>>,
        parity: bool,
        fail: bool,
    }
    impl QueryProvider for Graph {
        fn compute(
            &self,
            table: &TrackedQueryTable,
            node: &QueryNode,
        ) -> Result<QueryOutcome<QueryValue>> {
            let mut total = 0;
            for dep in &self.edges[node] {
                let v = match dep {
                    DependencyNode::Input(i) => table.input(i),
                    DependencyNode::Query(q) => query_ready!(table.evaluate(self, q.clone())),
                };
                total += *v.get::<i64>();
            }
            anyhow::ensure!(!self.fail || total >= 0, "negative input");
            Ok(QueryOutcome::Ready(value(if self.parity {
                total % 2
            } else {
                total
            })))
        }
    }
    fn graph(edges: Vec<(usize, Vec<DependencyNode>)>) -> Graph {
        Graph {
            edges: edges.into_iter().map(|(n, e)| (query(n), e)).collect(),
            parity: false,
            fail: false,
        }
    }
    fn q(n: usize) -> DependencyNode {
        DependencyNode::Query(query(n))
    }
    fn i(n: usize) -> DependencyNode {
        DependencyNode::Input(input(n))
    }
    #[test]
    fn nested_backdating_and_same_revision_fast_path() {
        let mut table = TrackedQueryTable::default();
        let mut graph = graph(vec![(0, vec![q(1)]), (1, vec![i(0), i(0), i(0)])]);
        graph.parity = true;
        table.accept(vec![(input(0), value(1))]).unwrap();
        let first = table.read(&graph, query(0)).unwrap();
        let initial = table.stats();
        assert_eq!(initial.recomputed, 2);
        table.read(&graph, query(0)).unwrap();
        assert_eq!(table.stats(), initial);
        assert!(!table.accept(vec![(input(0), value(1))]).unwrap());
        assert_eq!(table.revision(), Revision(1));
        table.accept(vec![(input(0), value(3))]).unwrap();
        let second = table.read(&graph, query(0)).unwrap();
        assert!(Arc::ptr_eq(&first.value, &second.value));
        assert_eq!(table.stats().recomputed, 3); // Only B recomputed.
        assert_eq!(table.stats().green_after_recompute, 1);
        assert_eq!(table.stats().dependency_edges_visited, 2); // Duplicate X reads deduped.
        table.accept(vec![(input(0), value(4))]).unwrap();
        assert_eq!(*table.read(&graph, query(0)).unwrap().get::<i64>(), 0);
        assert_eq!(table.stats().recomputed, 5);
    }
    #[test]
    fn failures_track_dependencies_and_recover() {
        let mut table = TrackedQueryTable::default();
        let mut graph = graph(vec![(0, vec![q(1)]), (1, vec![i(0)])]);
        graph.fail = true;
        table.accept(vec![(input(0), value(-1))]).unwrap();
        assert!(table.read(&graph, query(0)).is_err());
        let stats = table.stats();
        assert!(table.read(&graph, query(0)).is_err());
        assert_eq!(table.stats(), stats);
        table.accept(vec![(input(1), value(99))]).unwrap();
        assert!(table.read(&graph, query(0)).is_err());
        assert_eq!(table.stats().recomputed, 2);
        table.accept(vec![(input(0), value(1))]).unwrap();
        assert_eq!(*table.read(&graph, query(0)).unwrap().get::<i64>(), 1);
        assert_eq!(table.stats().recomputed, 4);
    }
    #[test]
    fn collisions_do_not_backdate_unequal_values() {
        let mut table = TrackedQueryTable::default();
        let fingerprint = ResultFingerprint(0);
        table
            .accept(vec![(input(0), QueryValue::new(1_i64, fingerprint))])
            .unwrap();
        let graph = graph(vec![(0, vec![i(0)])]);
        table.read(&graph, query(0)).unwrap();
        table
            .accept(vec![(input(0), QueryValue::new(2_i64, fingerprint))])
            .unwrap();
        assert_eq!(*table.read(&graph, query(0)).unwrap().get::<i64>(), 2);
        assert_eq!(table.revision(), Revision(2));
    }
    #[test]
    fn result_collision_and_diagnostic_changes_propagate() {
        struct Diagnostics;
        impl QueryProvider for Diagnostics {
            fn compute(
                &self,
                table: &TrackedQueryTable,
                node: &QueryNode,
            ) -> Result<QueryOutcome<QueryValue>> {
                let result = if node == &query(0) {
                    query_ready!(table.evaluate(self, query(1)))
                } else {
                    let input = table.input(&input(0));
                    QueryValue::new(
                        serde_json::json!({ "result": 42, "diagnostics": [{ "code": "E0800", "message": input.get::<i64>().to_string(), "severity": "error", "labels": [], "fixes": [], "notes": [] }] }),
                        ResultFingerprint(0),
                    )
                };
                Ok(QueryOutcome::Ready(result))
            }
        }
        let mut table = TrackedQueryTable::default();
        table.accept(vec![(input(0), value(1))]).unwrap();
        let first = table.read(&Diagnostics, query(0)).unwrap();
        table.accept(vec![(input(0), value(2))]).unwrap();
        let second = table.read(&Diagnostics, query(0)).unwrap();
        assert_ne!(
            first.get::<serde_json::Value>(),
            second.get::<serde_json::Value>()
        );
        assert_eq!(table.stats().recomputed, 4);
        assert_eq!(table.stats().green_after_recompute, 0);
    }
    #[test]
    fn cross_database_reads_cannot_escape_dependency_recording() {
        struct CrossDatabase(TrackedQueryTable);
        impl QueryProvider for CrossDatabase {
            fn compute(
                &self,
                _: &TrackedQueryTable,
                _: &QueryNode,
            ) -> Result<QueryOutcome<QueryValue>> {
                Ok(QueryOutcome::Ready(self.0.input(&input(0))))
            }
        }
        let mut other = TrackedQueryTable::default();
        other.accept(vec![(input(0), value(1))]).unwrap();
        let table = TrackedQueryTable::default();
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                || table.read(&CrossDatabase(other), query(0))
            ))
            .is_err()
        );
        assert_frozen_read();
        assert!(table.stack.borrow().is_empty());
    }
    #[test]
    fn reachable_diamond_and_large_dedup_have_linear_counts() {
        for n in [16, 64, 256] {
            let mut table = TrackedQueryTable::default();
            table
                .accept(vec![(input(0), value(1)), (input(1), value(1))])
                .unwrap();
            let mut edges = vec![(0, (1..=n).flat_map(|j| [q(j), q(j)]).collect())];
            for j in 1..=n {
                edges.push((j, vec![i(0)]));
            }
            for j in n + 1..=n * 4 {
                edges.push((j, vec![i(1)]));
            }
            let graph = graph(edges);
            for j in 0..=n * 4 {
                table.read(&graph, query(j)).unwrap();
            }
            let before = table.stats();
            table.accept(vec![(input(1), value(2))]).unwrap();
            table.read(&graph, query(0)).unwrap();
            let after = table.stats();
            assert_eq!(after.recomputed, before.recomputed);
            assert_eq!(after.validated - before.validated, 0);
            assert_eq!(
                after.dependency_edges_visited - before.dependency_edges_visited,
                0
            );
            eprintln!(
                "tracked fanout={n} unrelated={} validated={} edges={}",
                3 * n,
                after.validated - before.validated,
                after.dependency_edges_visited - before.dependency_edges_visited
            );
        }
    }
    #[test]
    fn cycle_and_panics_release_frames_and_states() {
        let table = TrackedQueryTable::default();
        let graph = graph(vec![(0, vec![q(1)]), (1, vec![q(0)])]);
        let error = table.read(&graph, query(0)).err().unwrap();
        assert!(error.to_string().contains("E0800: compiler query cycle:"));
        assert!(table.stack.borrow().is_empty());
        assert_frozen_read();
        struct Panics;
        impl QueryProvider for Panics {
            fn compute(
                &self,
                _: &TrackedQueryTable,
                _: &QueryNode,
            ) -> Result<QueryOutcome<QueryValue>> {
                panic!("test")
            }
        }
        for _ in 0..2 {
            assert!(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                    || table.read(&Panics, query(8))
                ))
                .is_err()
            );
            assert!(table.stack.borrow().is_empty());
            assert!(!table.states.borrow().contains_key(&query(8)));
            assert_frozen_read();
        }
    }
    #[test]
    fn panic_during_nested_validation_unwinds_every_frame() {
        struct PanicsAt<'a>(&'a Graph, QueryNode);
        impl QueryProvider for PanicsAt<'_> {
            fn compute(
                &self,
                table: &TrackedQueryTable,
                node: &QueryNode,
            ) -> Result<QueryOutcome<QueryValue>> {
                assert_ne!(node, &self.1, "test");
                self.0.compute(table, node)
            }
        }
        let mut table = TrackedQueryTable::default();
        let chain = graph(vec![(0, vec![q(1)]), (1, vec![q(2)]), (2, vec![i(0)])]);
        for v in [1, 2] {
            table.accept(vec![(input(0), value(v))]).unwrap();
            assert_eq!(*table.read(&chain, query(0)).unwrap().get::<i64>(), v);
            table.accept(vec![(input(0), value(v + 10))]).unwrap();
            // Validation holds frames for queries 0, 1 and 2 when query 2's
            // recomputation panics.
            assert!(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                    || table.read(&PanicsAt(&chain, query(2)), query(0))
                ))
                .is_err()
            );
            assert!(table.stack.borrow().is_empty());
            assert!(table.inflight.borrow().is_empty());
            assert_frozen_read();
            assert_eq!(*table.read(&chain, query(0)).unwrap().get::<i64>(), v + 10);
            assert!(table.stack.borrow().is_empty());
        }
    }
    #[test]
    fn duplicate_batch_is_atomic() {
        let mut table = TrackedQueryTable::default();
        assert!(
            table
                .accept(vec![(input(0), value(1)), (input(0), value(2))])
                .is_err()
        );
        assert_eq!(table.revision(), Revision(0));
        assert!(table.inputs.is_empty());
    }
    #[test]
    fn replacing_inputs_prunes_removed_files_and_advances_once() {
        let mut table = TrackedQueryTable::default();
        table
            .replace_inputs(vec![(input(0), value(1)), (input(1), value(2))])
            .unwrap();
        table.replace_inputs(vec![(input(0), value(1))]).unwrap();
        assert_eq!(table.revision(), Revision(2));
        assert_eq!(table.inputs.len(), 1);
        assert_eq!(table.inputs[&input(0)].changed_at, Revision(1));
        assert!(!table.replace_inputs(vec![(input(0), value(1))]).unwrap());
    }
    #[test]
    fn deep_chain_validation_visits_each_reachable_edge_once() {
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                for n in [16, 64, 256] {
                    let mut table = TrackedQueryTable::default();
                    table
                        .accept(vec![(input(0), value(1)), (input(1), value(9))])
                        .unwrap();
                    let mut edges: Vec<_> = (0..n).map(|j| (j, vec![q(j + 1)])).collect();
                    edges.push((n, vec![i(0)]));
                    let mut graph = graph(edges);
                    graph.parity = true;
                    table.read(&graph, query(0)).unwrap();
                    let before = table.stats();
                    table.accept(vec![(input(0), value(3))]).unwrap();
                    table.read(&graph, query(0)).unwrap();
                    let after = table.stats();
                    assert_eq!(after.recomputed - before.recomputed, 1);
                    assert_eq!(
                        after.dependency_edges_visited - before.dependency_edges_visited,
                        n + 1
                    );
                    assert_eq!(after.validated - before.validated, n + 1);
                    eprintln!(
                        "tracked depth={n} validated={} edges={} recomputed=1",
                        n + 1,
                        n + 1
                    );
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }
    #[test]
    fn branch_changes_replace_dependencies_even_when_result_backdates() {
        struct Branch;
        impl QueryProvider for Branch {
            fn compute(
                &self,
                table: &TrackedQueryTable,
                _: &QueryNode,
            ) -> Result<QueryOutcome<QueryValue>> {
                let selector = *table.input(&input(0)).get::<i64>();
                Ok(QueryOutcome::Ready(table.input(&input(if selector == 0 {
                    1
                } else {
                    2
                }))))
            }
        }
        let mut table = TrackedQueryTable::default();
        table
            .accept(vec![
                (input(0), value(0)),
                (input(1), value(7)),
                (input(2), value(7)),
            ])
            .unwrap();
        let first = table.read(&Branch, query(0)).unwrap();
        table.accept(vec![(input(0), value(1))]).unwrap();
        let second = table.read(&Branch, query(0)).unwrap();
        assert!(Arc::ptr_eq(&first.value, &second.value));
        table.accept(vec![(input(1), value(8))]).unwrap();
        table.read(&Branch, query(0)).unwrap();
        assert_eq!(table.stats().recomputed, 2);
        table.accept(vec![(input(2), value(9))]).unwrap();
        assert_eq!(*table.read(&Branch, query(0)).unwrap().get::<i64>(), 9);
        assert_eq!(table.stats().recomputed, 3);
    }
    #[test]
    #[cfg(debug_assertions)]
    fn debug_guards_detect_read_bypass_missing_inputs_and_dangling_bodies() {
        struct Bypass;
        impl QueryProvider for Bypass {
            fn compute(
                &self,
                _: &TrackedQueryTable,
                _: &QueryNode,
            ) -> Result<QueryOutcome<QueryValue>> {
                let old = super::super::query::QueryTable::<i32, i32>::default();
                old.ready(&0);
                Ok(QueryOutcome::Ready(value(0)))
            }
        }
        let table = TrackedQueryTable::default();
        let catches = |f: &dyn Fn()| {
            assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_err())
        };
        catches(&|| {
            let _ = table.read(&Bypass, query(0));
        });
        catches(&|| {
            let _ = table.input(&input(0));
        });
        catches(&|| {
            let _ = table.read(&Bypass, QueryNode::TypedBody(BodyId::fresh()));
        });
        assert!(table.stack.borrow().is_empty());
        assert_frozen_read();
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct DiskTable {
    revision: Revision,
    last_changed: [Revision; 3],
    values: Vec<(super::incremental::DiskValue, ResultFingerprint)>,
    buffers: Vec<super::incremental::disk_buffers::Buffer>,
    inputs: Vec<(InputNode, usize, Revision, Durability)>,
    memos: Vec<DiskMemo>,
}
impl DiskTable {
    fn validate_header(&self) -> Result<()> {
        anyhow::ensure!(self.revision.0 < u64::MAX, "exhausted cached revision");
        anyhow::ensure!(
            self.last_changed.iter().all(|r| *r <= self.revision),
            "invalid change watermark"
        );
        anyhow::ensure!(
            self.last_changed.windows(2).all(|pair| pair[0] >= pair[1]),
            "unordered change watermarks"
        );
        Ok(())
    }
    pub(crate) fn record_counts(&self) -> (usize, usize, usize) {
        (self.inputs.len(), self.memos.len(), self.values.len())
    }
}
#[derive(serde::Serialize, serde::Deserialize)]
struct DiskMemo {
    node: QueryNode,
    value: usize,
    verified_at: Revision,
    changed_at: Revision,
    dependencies: Vec<Dependency>,
    durability: Durability,
}
impl TrackedQueryTable {
    #[cfg(test)]
    pub(crate) fn disk_snapshot(&self) -> Result<DiskTable> {
        self.disk_snapshot_filtered(|_| true)
    }
    pub(crate) fn disk_snapshot_filtered(
        &self,
        mut root: impl FnMut(&QueryNode) -> bool,
    ) -> Result<DiskTable> {
        anyhow::ensure!(self.stack.borrow().is_empty(), "snapshot during evaluation");
        self.flush_invalidations();
        let states = self.states.borrow();
        // Inputs and their projected query results often share the exact same
        // payload. Persist it once and restore its immutable allocation once.
        let mut values = Vec::new();
        let mut buffers = super::incremental::disk_buffers::Buffers::default();
        let mut slots = HashMap::new();
        let mut intern = |value, fingerprint| {
            let index = slots.len();
            *slots
                .entry((value, fingerprint))
                .or_insert_with_key(|entry| {
                    values.push(entry.clone());
                    index
                })
        };
        let mut pending: Vec<_> = states
            .iter()
            .filter_map(|(node, state)| {
                (root(node)
                    && matches!(
                        node,
                        QueryNode::EffectInventory(_)
                            | QueryNode::EffectCapabilities(..)
                            | QueryNode::EffectEvidence(..)
                            | QueryNode::InterfaceDispatchTargets(..)
                            | QueryNode::VisibleScope(..)
                            | QueryNode::TypedBody(_)
                            | QueryNode::Parse(_)
                            | QueryNode::NormalizedBody(_)
                            | QueryNode::DirectEffects(_)
                            | QueryNode::DefiniteAssignment(_)
                            | QueryNode::AsyncBorrowReport(_)
                            | QueryNode::ResolvedReferences(_)
                    )
                    && state.result.is_ok())
                .then_some(node.clone())
            })
            .collect();
        let mut seen = HashSet::new();
        let mut input_nodes = HashSet::new();
        let mut memos = Vec::new();
        while let Some(node) = pending.pop() {
            if !seen.insert(node.clone()) {
                continue;
            }
            let Some(memo) = states.get(&node) else {
                anyhow::bail!("missing snapshot dependency");
            };
            let value = memo
                .result
                .as_ref()
                .map_err(|_| anyhow::anyhow!("failed snapshot dependency"))?;
            for dependency in memo.dependencies.iter() {
                match &dependency.node {
                    DependencyNode::Input(input) => {
                        input_nodes.insert(input.clone());
                    }
                    DependencyNode::Query(query) => pending.push(query.clone()),
                }
            }
            memos.push(DiskMemo {
                value: intern(
                    super::incremental::DiskValue::query(&node, value, &mut buffers)?,
                    value.fingerprint,
                ),
                verified_at: if self.green.borrow().contains_key(&node) {
                    self.revision
                } else {
                    memo.verified_at
                },
                durability: self
                    .green
                    .borrow()
                    .get(&node)
                    .copied()
                    .unwrap_or(memo.durability),
                node,
                changed_at: memo.changed_at,
                dependencies: memo.dependencies.to_vec(),
            });
        }
        let mut inputs = Vec::new();
        for node in input_nodes {
            let input = self.inputs.get(&node).context("missing snapshot input")?;
            inputs.push((
                node.clone(),
                intern(
                    super::incremental::DiskValue::input(&node, &input.value, &mut buffers)?,
                    input.value.fingerprint,
                ),
                input.changed_at,
                input.durability,
            ));
        }
        Ok(DiskTable {
            revision: self.revision,
            last_changed: self.last_changed,
            values,
            buffers: buffers.finish(),
            inputs,
            memos,
        })
    }
    pub(crate) fn from_disk(snapshot: DiskTable) -> Result<Self> {
        snapshot.validate_header()?;
        let mut result = Self {
            revision: snapshot.revision,
            last_changed: snapshot.last_changed,
            ..Self::default()
        };
        crate::query_stats::query_cache(|| {
            serde_json::json!({"cache_restoration": {
            "immutable_buffers": snapshot.buffers.len(), "shared_buffer_bytes": snapshot.buffers.iter().map(super::incremental::disk_buffers::Buffer::len).sum::<usize>()
        }}).to_string()
        });
        let mut decoded = vec![None; snapshot.values.len()];
        let mut read = |index: usize| -> Result<QueryValue> {
            let (value, fingerprint) = snapshot
                .values
                .get(index)
                .context("invalid snapshot payload index")?;
            let slot = &mut decoded[index];
            if slot.is_none() {
                *slot = Some(value.clone().decode(*fingerprint, &snapshot.buffers)?);
            }
            Ok(slot.as_ref().expect("decoded payload").clone())
        };
        for (node, index, changed_at, durability) in snapshot.inputs {
            anyhow::ensure!(
                changed_at <= result.revision
                    && changed_at <= result.last_changed[durability as usize],
                "invalid input timestamp"
            );
            snapshot
                .values
                .get(index)
                .context("invalid snapshot input payload")?
                .0
                .check_input(&node)?;
            let value = read(index)?;
            anyhow::ensure!(
                result
                    .inputs
                    .insert(
                        node,
                        Input {
                            value,
                            changed_at,
                            durability
                        }
                    )
                    .is_none(),
                "duplicate snapshot input"
            );
        }
        let states = result.states.get_mut();
        for memo in snapshot.memos {
            anyhow::ensure!(
                memo.changed_at <= memo.verified_at && memo.verified_at <= result.revision,
                "invalid memo timestamp"
            );
            snapshot
                .values
                .get(memo.value)
                .context("invalid snapshot memo payload")?
                .0
                .check_query(&memo.node)?;
            let value = read(memo.value)?;
            let previous = states.insert(
                memo.node,
                Memo {
                    retained_bytes: Self::dependency_bytes(&memo.dependencies)
                        + value.retained_bytes,
                    result: Ok(value),
                    verified_at: memo.verified_at,
                    changed_at: memo.changed_at,
                    dependencies: memo.dependencies.into(),
                    durability: memo.durability,
                },
            );
            anyhow::ensure!(previous.is_none(), "duplicate snapshot memo");
        }
        result.reverse_bytes.set(
            states
                .iter()
                .map(|(node, memo)| {
                    Self::dependency_bytes(&memo.dependencies)
                        + memo.dependencies.len()
                            * (node.heap_bytes() + std::mem::size_of::<QueryNode>() + 256)
                })
                .sum(),
        );
        // Kahn traversal validates every reference and rejects cycles in O(V+E).
        let mut incoming: HashMap<QueryNode, usize> =
            states.keys().cloned().map(|node| (node, 0)).collect();
        let mut dependents: HashMap<QueryNode, Vec<QueryNode>> = HashMap::new();
        for (node, memo) in states.iter() {
            let mut unique = HashSet::new();
            for dependency in memo.dependencies.iter() {
                anyhow::ensure!(
                    unique.insert(dependency.node.clone()),
                    "duplicate snapshot dependency"
                );
                result
                    .dependents
                    .get_mut()
                    .entry(dependency.node.clone())
                    .or_default()
                    .insert(node.clone());
                let (changed_at, durability) = match &dependency.node {
                    DependencyNode::Input(input) => {
                        let input = result
                            .inputs
                            .get(input)
                            .context("missing snapshot input dependency")?;
                        (input.changed_at, input.durability)
                    }
                    DependencyNode::Query(query) => {
                        let Some(target) = states.get(query) else {
                            anyhow::bail!("missing snapshot query dependency")
                        };
                        *incoming.get_mut(node).expect("indexed node") += 1;
                        dependents
                            .entry(query.clone())
                            .or_default()
                            .push(node.clone());
                        (target.changed_at, target.durability)
                    }
                };
                anyhow::ensure!(
                    dependency.observed_changed_at <= changed_at
                        && (dependency.observed_changed_at == changed_at
                            || changed_at > memo.verified_at)
                        && dependency.observed_changed_at <= memo.verified_at
                        && memo.durability <= durability,
                    "invalid dependency metadata"
                );
            }
        }
        let mut pending: Vec<_> = incoming
            .iter()
            .filter_map(|(node, count)| (*count == 0).then_some(node.clone()))
            .collect();
        let mut visited = 0;
        while let Some(node) = pending.pop() {
            visited += 1;
            let stale =
                states[&node]
                    .dependencies
                    .iter()
                    .any(|dependency| match &dependency.node {
                        DependencyNode::Input(input) => {
                            result.inputs[input].changed_at != dependency.observed_changed_at
                        }
                        DependencyNode::Query(query) => {
                            result.dirty.get_mut().contains(query)
                                || states[query].changed_at != dependency.observed_changed_at
                        }
                    });
            if stale {
                result.dirty.get_mut().insert(node.clone());
            }
            for dependent in dependents.remove(&node).unwrap_or_default() {
                let count = incoming.get_mut(&dependent).expect("indexed dependent");
                *count -= 1;
                if *count == 0 {
                    pending.push(dependent);
                }
            }
        }
        anyhow::ensure!(visited == states.len(), "cyclic snapshot dependencies");
        result.input_bytes = result
            .inputs
            .iter()
            .map(|(node, input)| Self::input_size(node, input))
            .sum();
        result.source_inputs = result
            .inputs
            .keys()
            .filter_map(|node| {
                if let InputNode::Source(path) = node {
                    Some(path.clone())
                } else {
                    None
                }
            })
            .collect();
        result.memo_bytes.set(
            states
                .iter()
                .map(|(node, memo)| Self::memo_size(node, memo))
                .sum(),
        );
        result
            .dependency_edges
            .set(states.values().map(|memo| memo.dependencies.len()).sum());
        result.last_sweep_work =
            states.len() * 3 + result.inputs.len() + result.dependency_edges.get();
        Ok(result)
    }
}
