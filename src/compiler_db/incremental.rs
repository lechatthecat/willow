//! Pure syntax queries; source capture and artifact I/O stay at the caller.
use super::retained::Retained;
use super::tracked::{
    InputNode, QueryNode, QueryOutcome, QueryProvider, QueryValue, ResultFingerprint,
    TrackedQueryTable, TrackedStats, query_ready,
};
use crate::{
    diagnostics::{Diagnostic, FileId, Span},
    module::UnitId,
    parser::ast::{BodyId, Program},
    semantic::ids::FunctionId,
};
use anyhow::Result;
#[path = "persistent_admission.rs"]
pub(crate) mod admission;
pub(crate) mod bytes;
pub(crate) mod disk_buffers;
use bytes::Bytes;
use serde_json::Value;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
};

/// Persistent source/index inventories with cached payload accounting. Mutating
/// one key copies only that key's value; candidate clones share all map roots.
pub(crate) trait InventoryMeasure: Clone + Retained {
    fn inventory_measure(&self) -> (usize, usize);
}
macro_rules! constant_inventory_measure { ($($ty:ty),*) => { $(impl InventoryMeasure for $ty {
    fn inventory_measure(&self)->(usize,usize) {(self.heap_bytes(),1)}
})* }; }
constant_inventory_measure!(
    String,
    bool,
    u64,
    FunctionId,
    Span,
    PathBuf,
    super::tracked::Durability,
    Source,
    BodyBinding,
    SourceOwner,
    CompactJson,
    im::OrdSet<FunctionId>,
    im::HashSet<BodyId>
);
impl<T: InventoryMeasure> InventoryMeasure for Vec<T> {
    fn inventory_measure(&self) -> (usize, usize) {
        self.iter().fold(
            (self.capacity() * std::mem::size_of::<T>(), 1),
            |(bytes, work), item| {
                let (b, w) = item.inventory_measure();
                (bytes + b, work + w)
            },
        )
    }
}
impl<T: InventoryMeasure> InventoryMeasure for Rc<T> {
    fn inventory_measure(&self) -> (usize, usize) {
        let (bytes, work) = self.as_ref().inventory_measure();
        (
            2 * std::mem::size_of::<usize>() + std::mem::size_of::<T>() + bytes,
            work,
        )
    }
}
impl<A: InventoryMeasure, B: InventoryMeasure> InventoryMeasure for (A, B) {
    fn inventory_measure(&self) -> (usize, usize) {
        let (a, aw) = self.0.inventory_measure();
        let (b, bw) = self.1.inventory_measure();
        (a + b, aw + bw)
    }
}
impl<T: InventoryMeasure> InventoryMeasure for std::collections::BTreeSet<T> {
    fn inventory_measure(&self) -> (usize, usize) {
        self.iter().fold(
            (self.len() * (std::mem::size_of::<T>() + 64) * 2, 1),
            |(bytes, work), item| {
                let (b, w) = item.inventory_measure();
                (bytes + b, work + w)
            },
        )
    }
}
#[derive(Clone)]
struct InventoryEntry<V> {
    value: V,
    bytes: usize,
}
pub(crate) struct InventoryMap<K, V> {
    values: im::HashMap<K, std::sync::Arc<InventoryEntry<V>>>,
    bytes: usize,
    accounting: usize,
}
impl<K: Clone + Eq + std::hash::Hash, V> Clone for InventoryMap<K, V> {
    fn clone(&self) -> Self {
        Self {
            values: self.values.clone(),
            bytes: self.bytes,
            accounting: 0,
        }
    }
}
impl<K, V> Default for InventoryMap<K, V> {
    fn default() -> Self {
        Self {
            values: im::HashMap::new(),
            bytes: 0,
            accounting: 0,
        }
    }
}
impl<K: Clone + Eq + std::hash::Hash + Retained, V: InventoryMeasure> InventoryMap<K, V> {
    pub(crate) fn insert(&mut self, key: K, value: V) -> Option<V> {
        let (value_bytes, work) = value.inventory_measure();
        self.accounting += 1 + work;
        let bytes = key.heap_bytes() + value_bytes;
        let old = self
            .values
            .insert(key, std::sync::Arc::new(InventoryEntry { value, bytes }));
        self.bytes += bytes;
        if let Some(old) = &old {
            self.bytes -= old.bytes;
        }
        old.map(|old| std::sync::Arc::unwrap_or_clone(old).value)
    }
    fn replace(&mut self, key: K, value: V) {
        let (value_bytes, work) = value.inventory_measure();
        self.accounting += 1 + work;
        let bytes = key.heap_bytes() + value_bytes;
        let old = self
            .values
            .insert(key, std::sync::Arc::new(InventoryEntry { value, bytes }));
        self.bytes += bytes;
        if let Some(old) = old {
            self.bytes -= old.bytes;
        }
    }
    #[cfg(test)]
    fn len(&self) -> usize {
        self.values.len()
    }
    fn get<Q: ?Sized + Eq + std::hash::Hash>(&self, key: &Q) -> Option<&V>
    where
        K: std::borrow::Borrow<Q>,
    {
        self.values.get(key).map(|entry| &entry.value)
    }
    fn contains_key<Q: ?Sized + Eq + std::hash::Hash>(&self, key: &Q) -> bool
    where
        K: std::borrow::Borrow<Q>,
    {
        self.values.contains_key(key)
    }
    fn remove<Q: ?Sized + Eq + std::hash::Hash>(&mut self, key: &Q) -> Option<V>
    where
        K: std::borrow::Borrow<Q>,
    {
        let old = self.values.remove(key)?;
        self.accounting += 1;
        self.bytes -= old.bytes;
        Some(std::sync::Arc::unwrap_or_clone(old).value)
    }
    fn discard<Q: ?Sized + Eq + std::hash::Hash>(&mut self, key: &Q)
    where
        K: std::borrow::Borrow<Q>,
    {
        if let Some(old) = self.values.remove(key) {
            self.accounting += 1;
            self.bytes -= old.bytes;
        }
    }
    fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.values.iter().map(|(key, entry)| (key, &entry.value))
    }
    fn keys(&self) -> impl Iterator<Item = &K> {
        self.values.keys()
    }
    fn values(&self) -> impl Iterator<Item = &V> {
        self.values.values().map(|entry| &entry.value)
    }
    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
    #[cfg(test)]
    fn capacity(&self) -> usize {
        self.values.len()
    }
    fn clear(&mut self) {
        let accounting = self.accounting;
        *self = Self::default();
        self.accounting = accounting;
    }
    fn update<R>(&mut self, key: K, apply: impl FnOnce(&mut V) -> R) -> R
    where
        V: Default,
    {
        if !self.values.contains_key(&key) {
            self.replace(key.clone(), V::default());
        }
        let entry = std::sync::Arc::make_mut(
            self.values
                .get_mut(&key)
                .expect("the mutable input entry was inserted when absent"),
        );
        let result = apply(&mut entry.value);
        let (value_bytes, work) = entry.value.inventory_measure();
        self.accounting += 1 + work;
        let bytes = key.heap_bytes() + value_bytes;
        self.bytes = self.bytes - entry.bytes + bytes;
        entry.bytes = bytes;
        result
    }
}
impl<K: Clone + Eq + std::hash::Hash + Retained, V: InventoryMeasure> Retained
    for InventoryMap<K, V>
{
    fn heap_bytes(&self) -> usize {
        self.bytes + self.values.len() * (std::mem::size_of::<(K, V)>() + 128) * 2
    }
}
impl Retained for im::OrdSet<FunctionId> {
    fn heap_bytes(&self) -> usize {
        self.len() * (std::mem::size_of::<FunctionId>() + 64) * 2
    }
}
impl Retained for im::HashSet<BodyId> {
    fn heap_bytes(&self) -> usize {
        self.len() * (std::mem::size_of::<BodyId>() + 64) * 2
    }
}
struct InventorySet<K> {
    values: InventoryMap<K, u64>,
}
impl<K: Clone + Eq + std::hash::Hash> Clone for InventorySet<K> {
    fn clone(&self) -> Self {
        Self {
            values: self.values.clone(),
        }
    }
}
impl<K> Default for InventorySet<K> {
    fn default() -> Self {
        Self {
            values: InventoryMap::default(),
        }
    }
}
impl<K: Clone + Eq + std::hash::Hash + Retained> InventorySet<K> {
    fn insert(&mut self, key: K) -> bool {
        self.values.insert(key, 0).is_none()
    }
    fn iter(&self) -> impl Iterator<Item = &K> {
        self.values.keys()
    }
}
impl<K: Clone + Eq + std::hash::Hash + Retained> FromIterator<K> for InventorySet<K> {
    fn from_iter<T: IntoIterator<Item = K>>(values: T) -> Self {
        let mut result = Self::default();
        for value in values {
            result.insert(value);
        }
        result
    }
}
impl<K: Clone + Eq + std::hash::Hash + Retained> Retained for InventorySet<K> {
    fn heap_bytes(&self) -> usize {
        self.values.heap_bytes()
    }
}

#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Source {
    file: FileId,
    text: String,
}

/// Classification accompanies the existing cache key; consumers never decode
/// declaration kinds from that key. The serialized identity remains unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceOwnerKind {
    Function,
    Other,
}
#[derive(Debug, Clone)]
pub(crate) struct SourceOwner {
    wire: String,
    kind: SourceOwnerKind,
}
impl SourceOwner {
    pub(crate) fn function(name: &str) -> Self {
        Self {
            wire: format!("Function:{name}"),
            kind: SourceOwnerKind::Function,
        }
    }
    pub(crate) fn function_name(&self) -> Option<&str> {
        match self.kind {
            SourceOwnerKind::Function => Some(&self.wire["Function:".len()..]),
            SourceOwnerKind::Other => None,
        }
    }
    pub(crate) fn wire_key(&self) -> &str {
        &self.wire
    }
}
impl PartialEq for SourceOwner {
    fn eq(&self, other: &Self) -> bool {
        self.wire == other.wire
    }
}
impl Eq for SourceOwner {}
impl Ord for SourceOwner {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.wire.cmp(&other.wire)
    }
}
impl PartialOrd for SourceOwner {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl std::hash::Hash for SourceOwner {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.wire.hash(state);
    }
}
impl std::borrow::Borrow<str> for SourceOwner {
    fn borrow(&self) -> &str {
        self.wire_key()
    }
}
impl serde::Serialize for SourceOwner {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.wire_key())
    }
}
impl<'de> serde::Deserialize<'de> for SourceOwner {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = <String as serde::Deserialize>::deserialize(deserializer)?;
        // Persisted caches use the original textual declaration keys. Decode
        // their tag once at this boundary, just as AST capture supplies it below.
        let kind = if wire.starts_with("Function:") {
            SourceOwnerKind::Function
        } else {
            SourceOwnerKind::Other
        };
        Ok(Self { wire, kind })
    }
}
impl Retained for SourceOwner {
    fn heap_bytes(&self) -> usize {
        self.wire.heap_bytes()
    }
}

pub(crate) type TokenInventory = Vec<(String, Span)>;
pub(crate) type TokenPairs = (Rc<TokenInventory>, Rc<TokenInventory>);

#[derive(Default)]
pub(crate) struct SyntaxQueries {
    table: TrackedQueryTable,
    source_roots: InventoryMap<PathBuf, super::tracked::Durability>,
    interface_dispatch: InventoryMap<UnitId, Vec<FunctionId>>,
    pub(crate) dispatch_classes: InventoryMap<UnitId, std::collections::BTreeSet<String>>,
    captured: InventoryMap<PathBuf, Source>,
    source_paths: InventoryMap<UnitId, PathBuf>,
    owner_changes: InventoryMap<PathBuf, Vec<(SourceOwner, bool)>>,
    source_body_changes: InventoryMap<PathBuf, Vec<SourceOwner>>,
    advanced: bool,
    bodies: InventoryMap<BodyId, BodyBinding>,
    prepared: HashMap<BodyId, PreparedBody>,
    symbols: HashMap<(UnitId, String), Rc<Value>>,
    effect_functions: InventoryMap<UnitId, im::OrdSet<FunctionId>>,
    effect_inventory_owners: usize,
    effect_dependency_reads: std::cell::Cell<usize>,
    effect_epochs: InventoryMap<UnitId, u64>,
    reference_symbols: InventorySet<super::references::SymbolId>,
    reference_uses: InventorySet<super::references::SymbolUseId>,
    effects: HashMap<UnitId, PreparedEffects>,
    derived: HashMap<QueryNode, DerivedValue>,
    checked_roots: std::collections::HashSet<BodyId>,
    changed_body_units: InventoryMap<UnitId, im::HashSet<BodyId>>,
    token_pairs: InventoryMap<PathBuf, TokenPairs>,
    captured_nodes: std::collections::HashSet<InputNode>,
    captured_node_bytes: usize,
    pending_dispatch: InventoryMap<UnitId, std::collections::BTreeSet<String>>,
    pending_interface: InventoryMap<UnitId, Vec<FunctionId>>,
    pending_effect: InventoryMap<UnitId, im::OrdSet<FunctionId>>,
    // Advanced once per revision whose source edits move retained coordinates.
    // A derived memo records the epoch its presentation spans belong to.
    coordinate_epoch: u64,
    coordinates_shifted: bool,
}
impl std::fmt::Debug for SyntaxQueries {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyntaxQueries")
            .field("revision", &self.table.revision())
            .field("stats", &self.stats())
            .finish()
    }
}
impl SyntaxQueries {
    pub(crate) fn capture_interface_dispatch(
        &mut self,
        unit: UnitId,
        inputs: &std::collections::BTreeMap<FunctionId, Vec<FunctionId>>,
    ) -> Result<()> {
        for old in self.interface_dispatch.remove(&unit).unwrap_or_default() {
            if !inputs.contains_key(&old) {
                self.capture_input(
                    InputNode::InterfaceDispatch(unit, old),
                    value(serde_json::json!([]))?,
                )?;
            }
        }
        self.interface_dispatch
            .replace(unit, inputs.keys().copied().collect());
        for (&id, targets) in inputs {
            self.capture_input(
                InputNode::InterfaceDispatch(unit, id),
                value(serde_json::to_value(targets)?)?,
            )?;
        }
        Ok(())
    }
    pub(crate) fn interface_dispatch_targets(
        &self,
        unit: UnitId,
        id: FunctionId,
    ) -> Result<Vec<FunctionId>> {
        let result = self.table.read(
            &self.provider(),
            QueryNode::InterfaceDispatchTargets(unit, id),
        )?;
        result.get::<CompactJson>().decode()
    }

    pub(crate) fn dispatch_targets(
        &self,
        unit: UnitId,
        class: crate::semantic::ids::TypeId,
        method: &str,
    ) -> Result<Vec<FunctionId>> {
        let result = self.table.read(
            &super::dispatch::DispatchProvider,
            QueryNode::DispatchTargets(unit, class, method.to_owned()),
        )?;
        result.get::<CompactJson>().decode()
    }

    pub(crate) fn capture_references(
        &mut self,
        uses: Vec<(super::references::SymbolUseId, Value)>,
        members: &std::collections::BTreeMap<
            super::references::SymbolId,
            Vec<super::references::SymbolUseId>,
        >,
    ) -> Result<()> {
        let current_uses: std::collections::BTreeSet<_> =
            uses.iter().map(|(id, _)| id.clone()).collect();
        let removed: Vec<_> = self
            .reference_uses
            .iter()
            .filter(|id| !current_uses.contains(*id))
            .cloned()
            .collect();
        for id in removed {
            self.capture_input(InputNode::ResolvedReference(id), value(Value::Null)?)?;
        }
        self.reference_uses = current_uses.into_iter().collect();
        // Coordinates remain in the snapshot's typed references. This tracked
        // inventory owns only semantic input bytes, so location-only edits do
        // not invalidate reverse-reference dependencies.
        for (id, mut reference) in uses {
            if let Some(object) = reference.as_object_mut() {
                object.remove("location");
            }
            let node = InputNode::ResolvedReference(id.clone());
            let previous = self
                .table
                .contains_input(&node)
                .then(|| self.table.input(&node));
            let canonical = CompactJson::reuse(
                &reference,
                previous
                    .as_ref()
                    .and_then(QueryValue::downcast::<CompactJson>),
            )?;
            self.capture_input(node, canonical.into_query())?;
            self.read_resolved_reference(id)?;
        }
        let removed: Vec<_> = self
            .reference_symbols
            .iter()
            .filter(|id| !members.contains_key(*id))
            .cloned()
            .collect();
        for id in removed {
            self.capture_input(
                InputNode::ReferenceMembers(id),
                QueryValue::new(
                    Vec::<super::references::SymbolUseId>::new(),
                    ResultFingerprint::bytes(b"reference-members"),
                ),
            )?;
        }
        self.reference_symbols = members.keys().cloned().collect();
        for (symbol, ids) in members {
            self.capture_input(
                InputNode::ReferenceMembers(symbol.clone()),
                QueryValue::new(ids.clone(), ResultFingerprint::bytes(b"reference-members")),
            )?;
        }
        Ok(())
    }
    fn read_resolved_reference(
        &mut self,
        id: super::references::SymbolUseId,
    ) -> Result<QueryValue> {
        if self.reference_uses.insert(id.clone()) {
            self.capture_input(
                InputNode::ResolvedReference(id.clone()),
                value(Value::Null)?,
            )?;
        }
        self.table
            .read(&self.provider(), QueryNode::ResolvedReference(id))
    }
    #[cfg(test)]
    pub(crate) fn resolved_reference(
        &mut self,
        id: super::references::SymbolUseId,
    ) -> Result<Value> {
        let result = self.read_resolved_reference(id)?;
        result.get::<CompactJson>().decode()
    }
    pub(crate) fn read_references(
        &mut self,
        symbol: super::references::SymbolId,
    ) -> Result<QueryValue> {
        if self.reference_symbols.insert(symbol.clone()) {
            self.capture_input(
                InputNode::ReferenceMembers(symbol.clone()),
                QueryValue::new(
                    Vec::<super::references::SymbolUseId>::new(),
                    ResultFingerprint::bytes(b"reference-members"),
                ),
            )?;
        }
        self.table
            .read(&self.provider(), QueryNode::SymbolReferences(symbol))
    }
    #[cfg(test)]
    pub(crate) fn references(&mut self, symbol: super::references::SymbolId) -> Result<Vec<Value>> {
        let result = self.read_references(symbol)?;
        result
            .get::<Vec<(super::references::SymbolUseId, CompactJson)>>()
            .iter()
            .map(|(_, semantic)| semantic.decode())
            .collect()
    }

    pub(crate) fn read_visible_scope(&self, unit: UnitId, path: &Path) -> Result<QueryValue> {
        self.table.read(
            &self.provider(),
            QueryNode::VisibleScope(unit, path.to_owned()),
        )
    }
    #[cfg(test)]
    pub(crate) fn visible_scope(
        &mut self,
        unit: UnitId,
        path: &Path,
        declarations: Value,
    ) -> Result<Value> {
        self.shared_visible_scope(unit, path, declarations, CompactJson::new(&Value::Null)?)?;
        self.read_visible_scope(unit, path)?
            .get::<ScopeValue>()
            .declarations
            .decode()
    }
    pub(crate) fn shared_visible_scope(
        &mut self,
        unit: UnitId,
        path: &Path,
        declarations: Value,
        common: CompactJson,
    ) -> Result<()> {
        let node = InputNode::VisibleDeclarations(unit);
        let previous = self
            .table
            .contains_input(&node)
            .then(|| self.table.input(&node));
        let declarations = CompactJson::reuse(
            &declarations,
            previous
                .as_ref()
                .and_then(QueryValue::downcast::<ScopeValue>)
                .map(|scope| &scope.declarations),
        )?;
        let fingerprint = declarations.bytes.fingerprint();
        self.capture_input(
            node,
            QueryValue::new(
                ScopeValue {
                    declarations,
                    common,
                },
                fingerprint,
            ),
        )?;
        self.read_visible_scope(unit, path)?;
        Ok(())
    }

    pub(crate) fn candidate(&self) -> Result<Self> {
        let mut candidate = Self {
            table: self.table.candidate()?,
            source_roots: self.source_roots.clone(),
            dispatch_classes: self.dispatch_classes.clone(),
            interface_dispatch: self.interface_dispatch.clone(),
            captured: InventoryMap::default(),
            source_paths: InventoryMap::default(),
            owner_changes: InventoryMap::default(),
            source_body_changes: InventoryMap::default(),
            advanced: false,
            bodies: InventoryMap::default(),
            prepared: HashMap::new(),
            symbols: HashMap::new(),
            effect_functions: self.effect_functions.clone(),
            effect_inventory_owners: 0,
            effect_dependency_reads: Default::default(),
            effect_epochs: self.effect_epochs.clone(),
            reference_symbols: self.reference_symbols.clone(),
            reference_uses: self.reference_uses.clone(),
            effects: HashMap::new(),
            derived: HashMap::new(),
            checked_roots: Default::default(),
            changed_body_units: Default::default(),
            token_pairs: InventoryMap::default(),
            captured_nodes: Default::default(),
            captured_node_bytes: 0,
            pending_dispatch: self.dispatch_classes.clone(),
            pending_interface: self.interface_dispatch.clone(),
            pending_effect: self.effect_functions.clone(),
            coordinate_epoch: self.coordinate_epoch,
            coordinates_shifted: false,
        };
        for (node, payload) in [
            (
                InputNode::CompilerStamp,
                serde_json::json!(env!("CARGO_PKG_VERSION")),
            ),
            (
                InputNode::StdlibStamp,
                serde_json::json!(env!("CARGO_PKG_VERSION")),
            ),
            (
                InputNode::RuntimeAbiRevision,
                serde_json::json!(willow_abi::OBJECT_LAYOUT_REVISION),
            ),
        ] {
            candidate.capture_input(node, value(payload)?)?;
        }
        Ok(candidate)
    }
    pub(crate) fn configure_sources(&mut self, graph: Option<&crate::package::PackageGraph>) {
        use super::tracked::Durability;
        use crate::package::PackageSourceIdentity;
        self.source_roots.clear();
        for package in graph.into_iter().flat_map(|graph| &graph.packages) {
            let immutable = matches!(
                package.identity.source,
                PackageSourceIdentity::Git { .. } | PackageSourceIdentity::GitSubdirectory { .. }
            ) && package.identity.revision.is_some()
                && package.checksum.is_some();
            self.source_roots.replace(
                package.root.clone(),
                if immutable {
                    Durability::High
                } else {
                    Durability::Low
                },
            );
        }
    }
    fn source_durability(&self, path: &Path) -> super::tracked::Durability {
        path.ancestors()
            .find_map(|root| self.source_roots.get(root).copied())
            .unwrap_or_default()
    }
    pub(crate) fn capture_input(&mut self, node: InputNode, payload: QueryValue) -> Result<()> {
        if !self.captured_nodes.insert(node.clone()) {
            anyhow::ensure!(
                self.table.matches_inputs(&[(node.clone(), payload)]),
                "input changed after capture in one candidate: {node:?}"
            );
            return Ok(());
        }
        self.captured_node_bytes += node.heap_bytes();
        match &node {
            InputNode::DispatchDeclaration(unit, _) => {
                self.pending_dispatch.discard(unit);
            }
            InputNode::InterfaceDispatch(unit, _) => {
                self.pending_interface.discard(unit);
            }
            InputNode::EffectRoots(unit) => {
                self.pending_effect.discard(unit);
            }
            _ => {}
        }
        if !self.advanced
            && !self
                .table
                .matches_inputs(&[(node.clone(), payload.clone())])
        {
            self.table.advance_candidate()?;
            self.advanced = true;
        }
        self.table.capture_candidate(node, payload);
        Ok(())
    }
    pub(crate) fn read_with(
        &self,
        provider: &impl QueryProvider,
        node: QueryNode,
    ) -> Result<QueryValue> {
        self.table.read(provider, node)
    }
    fn provider(&self) -> SyntaxProvider<'_> {
        SyntaxProvider {
            source_paths: &self.source_paths,
            interface_dispatch: &self.interface_dispatch,
            bodies: &self.bodies,
            prepared: &self.prepared,
            effects: &self.effects,
            effect_dependency_reads: &self.effect_dependency_reads,
            derived: &self.derived,
        }
    }
    pub(crate) fn capture_semantic(
        &mut self,
        unit: UnitId,
        reads: Vec<(String, Rc<Value>)>,
    ) -> Result<()> {
        for (key, result) in reads {
            if let Some(previous) = self.symbols.get(&(unit, key.clone())) {
                anyhow::ensure!(
                    Rc::ptr_eq(previous, &result) || previous == &result,
                    "semantic input changed during candidate: {key}"
                );
                continue;
            }
            let node = InputNode::SemanticSymbol(unit, key.clone());
            // A restored symbol already owns compact canonical bytes. Compare
            // its expanded bytes before constructing another compressed value;
            // warm read-only analyses otherwise clone, hash and compress every
            // first semantic read merely to discover the input is unchanged.
            let previous = self
                .table
                .contains_input(&node)
                .then(|| self.table.input(&node));
            let payload = CompactJson::reuse(
                result.as_ref(),
                previous
                    .as_ref()
                    .and_then(QueryValue::downcast::<CompactJson>),
            )?
            .into_query();
            if !self.advanced
                && !self
                    .table
                    .matches_inputs(&[(node.clone(), payload.clone())])
            {
                self.table.advance_candidate()?;
                self.advanced = true;
            }
            self.table.capture_candidate(node, payload);
            self.symbols.insert((unit, key), result);
        }
        Ok(())
    }
    pub(crate) fn register_body(&mut self, unit: UnitId, body: BodyId, path: &Path, owner: &str) {
        self.bodies.replace(
            body,
            BodyBinding {
                unit,
                path: path.to_owned(),
                owner: owner.to_owned(),
            },
        );
    }
    pub(crate) fn validate_body(
        &mut self,
        unit: UnitId,
        body: BodyId,
        path: &Path,
        owner: &str,
        reads: Vec<(String, Rc<Value>)>,
    ) -> Result<bool> {
        self.capture_semantic(unit, reads)?;
        self.register_body(unit, body, path, owner);
        self.checked_roots.insert(body);
        Ok(matches!(
            self.table
                .evaluate(&self.provider(), QueryNode::TypedBody(body))?,
            QueryOutcome::Ready(_)
        ))
    }
    /// Typed owners whose semantic result changed in this candidate. Source
    /// removals must be supplied separately by the source inventory owner.
    pub(crate) fn changed_bodies(&self) -> std::collections::HashSet<BodyId> {
        self.table
            .changed_queries()
            .iter()
            .filter_map(|node| match node {
                QueryNode::TypedBody(body) => Some(*body),
                _ => None,
            })
            .collect()
    }

    pub(crate) fn changed_bodies_in(&self, unit: UnitId) -> std::collections::HashSet<BodyId> {
        self.changed_body_units
            .get(&unit)
            .map(|bodies| bodies.iter().copied().collect())
            .unwrap_or_default()
    }
    pub(crate) fn declarations_changed(&self, unit: UnitId) -> bool {
        self.source_paths.get(&unit).is_some_and(|path| {
            self.table
                .changed_queries()
                .contains(&QueryNode::SyntaxDeclarations(path.clone()))
        })
    }
    /// Source body deltas include unchecked templates, which have no TypedBody memo.
    pub(crate) fn source_body_changes(&self, unit: UnitId) -> Vec<SourceOwner> {
        self.source_paths
            .get(&unit)
            .and_then(|path| self.source_body_changes.get(path))
            .cloned()
            .unwrap_or_default()
    }
    pub(crate) fn source_owner_span(&self, unit: UnitId, owner: &SourceOwner) -> Option<Span> {
        let path = self.source_paths.get(&unit)?;
        let parsed = self.table.peek(&QueryNode::Parse(path.clone()))?;
        parsed.get::<ParsedValue>().owner_spans.get(owner).copied()
    }
    pub(crate) fn effect_source_changes(&self, unit: UnitId) -> Option<Vec<(SourceOwner, bool)>> {
        let path = self.source_paths.get(&unit)?;
        if self
            .table
            .changed_queries()
            .contains(&QueryNode::SyntaxImports(path.clone()))
        {
            return None;
        }
        Some(self.owner_changes.get(path).cloned().unwrap_or_default())
    }
    pub(crate) fn body_source_owner(&self, body: BodyId) -> Option<String> {
        Some(self.bodies.get(&body)?.owner.clone())
    }

    pub(crate) fn publish_body(
        &mut self,
        unit: UnitId,
        body: BodyId,
        result: Value,
        reads: Vec<(String, Rc<Value>)>,
        children: Vec<BodyId>,
    ) -> Result<()> {
        let keys = reads.iter().map(|(key, _)| key.clone()).collect();
        self.capture_semantic(unit, reads)?;
        self.prepared.insert(
            body,
            PreparedBody {
                result: CompactJson::new(&result)?,
                keys,
                children,
            },
        );
        self.table
            .read(&self.provider(), QueryNode::TypedBody(body))?;
        if self
            .table
            .changed_queries()
            .contains(&QueryNode::TypedBody(body))
        {
            self.changed_body_units
                .update(unit, |bodies| bodies.insert(body));
        }
        Ok(())
    }
    #[cfg(test)]
    pub(crate) fn validate_derived(
        &mut self,
        node: QueryNode,
        dependencies: Vec<QueryNode>,
    ) -> Result<Option<Value>> {
        self.validate_derived_typed(node, dependencies)
    }

    /// Decode directly into the caller's owned type. The graph retains only
    /// stable wire bytes; callers may mutate results without changing a memo.
    pub(crate) fn validate_derived_typed<V: serde::de::DeserializeOwned>(
        &mut self,
        node: QueryNode,
        dependencies: Vec<QueryNode>,
    ) -> Result<Option<V>> {
        self.capture_input(
            InputNode::DerivedDependencies(node.clone()),
            QueryValue::new(
                dependencies,
                ResultFingerprint::bytes(b"derived-dependencies-v1"),
            ),
        )?;
        match self.table.evaluate(&self.provider(), node)? {
            QueryOutcome::Ready(result) => {
                let wire = result.get::<DerivedValue>().wire.decode()?;
                match wire.split_first() {
                    Some((&DERIVED_WIRE_VERSION, payload)) => {
                        Ok(Some(serde_json::from_slice(payload)?))
                    }
                    _ => Ok(None), // An older wire schema must be recomputed.
                }
            }
            QueryOutcome::Deferred(_) => Ok(None),
        }
    }
    /// Record that this revision's correspondence moves retained coordinates.
    pub(crate) fn shift_coordinates(&mut self) {
        if !self.coordinates_shifted {
            self.coordinates_shifted = true;
            self.coordinate_epoch += 1;
        }
    }
    /// How a validated derived memo's presentation spans relate to the
    /// current source. Memos are relocated only when read, so one skipped in
    /// a shifted revision is more than one correspondence behind.
    pub(crate) fn derived_coordinates(&self, node: &QueryNode) -> DerivedCoordinates {
        let epoch = self
            .table
            .peek(node)
            .map_or(0, |memo| memo.get::<DerivedValue>().epoch);
        if epoch == self.coordinate_epoch {
            DerivedCoordinates::Current
        } else if self.coordinates_shifted && epoch + 1 == self.coordinate_epoch {
            DerivedCoordinates::Previous
        } else {
            DerivedCoordinates::Stale
        }
    }
    pub(crate) fn refresh_derived(
        &self,
        node: QueryNode,
        wire: impl serde::Serialize,
    ) -> Result<()> {
        let mut encoded = vec![DERIVED_WIRE_VERSION];
        serde_json::to_writer(&mut encoded, &wire)?;
        let previous = self.table.peek(&node);
        let previous = previous.as_ref().map(|value| value.get::<DerivedValue>());
        let value = if let Some(previous) = previous
            && previous.wire.len() == encoded.len()
            && previous.wire.decode()?.as_ref() == encoded
        {
            if previous.epoch == self.coordinate_epoch {
                return Ok(());
            }
            // Coordinates can advance while this particular body's wire stays
            // identical. Refresh only the epoch, keeping both compact buffers.
            DerivedValue {
                epoch: self.coordinate_epoch,
                ..previous.clone()
            }
        } else {
            let canonical = serde_json::to_vec(&super::syntax::without_spans(&wire))?;
            let canonical = if let Some(previous) = previous
                && previous.canonical.len() == canonical.len()
                && previous.canonical.decode()?.as_ref() == canonical
            {
                previous.canonical.clone()
            } else {
                derived_bytes(canonical)
            };
            DerivedValue {
                wire: derived_bytes(encoded),
                canonical,
                epoch: self.coordinate_epoch,
            }
        };
        let fingerprint = value.canonical.fingerprint();
        self.table
            .refresh_value(&node, QueryValue::new(value, fingerprint))
    }
    pub(crate) fn publish_derived(
        &mut self,
        node: QueryNode,
        wire: impl serde::Serialize,
        dependencies: Vec<QueryNode>,
    ) -> Result<()> {
        self.capture_input(
            InputNode::DerivedDependencies(node.clone()),
            QueryValue::new(
                dependencies,
                ResultFingerprint::bytes(b"derived-dependencies-v1"),
            ),
        )?;
        let canonical = serde_json::to_vec(&super::syntax::without_spans(&wire))?;
        let mut encoded = vec![DERIVED_WIRE_VERSION];
        serde_json::to_writer(&mut encoded, &wire)?;
        let wire = encoded;
        let canonical = derived_bytes(canonical);
        let fingerprint = canonical.fingerprint();
        let value = DerivedValue {
            wire: derived_bytes(wire),
            canonical,
            epoch: self.coordinate_epoch,
        };
        self.derived.insert(node.clone(), value.clone());
        self.table.read(&self.provider(), node.clone())?;
        // Also replaces an old-schema green memo without another JSON pass.
        self.table
            .refresh_value(&node, QueryValue::new(value, fingerprint))
    }
    fn capture_effect_epoch(&mut self, unit: UnitId) -> Result<()> {
        let node = InputNode::EffectRoots(unit);
        if self.captured_nodes.contains(&node) {
            return Ok(());
        }
        let changed = self
            .changed_body_units
            .get(&unit)
            .is_some_and(|ids| !ids.is_empty());
        let value = self.effect_epochs.update(unit, |epoch| {
            if changed {
                *epoch = epoch.checked_add(1).expect("effect input epoch exhausted");
            }
            *epoch
        });
        self.capture_input(
            node,
            QueryValue::new(value, ResultFingerprint::bytes(b"effect-unit-epoch-v1")),
        )
    }
    pub(crate) fn validate_effects(&mut self, unit: UnitId, _roots: Vec<BodyId>) -> Result<bool> {
        self.capture_effect_epoch(unit)?;
        Ok(matches!(
            self.table
                .evaluate(&self.provider(), QueryNode::EffectInventory(unit))?,
            QueryOutcome::Ready(_)
        ))
    }
    #[cfg(test)]
    pub(crate) fn publish_effects(
        &mut self,
        unit: UnitId,
        roots: Vec<BodyId>,
        imported: Vec<(UnitId, FunctionId)>,
        inventory: HashMap<FunctionId, super::effects::CapturedEffect>,
        mut source_units: Vec<UnitId>,
        _metadata: Value,
    ) -> Result<()> {
        source_units.extend(imported.iter().map(|(unit, _)| *unit));
        source_units.sort();
        source_units.dedup();
        let mut updates: HashMap<_, _> = inventory
            .into_iter()
            .map(|(id, effect)| (id, Some(effect)))
            .collect();
        if let Some(old) = self.effect_functions.get(&unit) {
            for &id in old {
                updates.entry(id).or_insert(None);
            }
        }
        self.publish_effect_delta(unit, roots, imported, updates, source_units)
    }
    pub(crate) fn effect_dependency_reads(&self) -> usize {
        self.effect_dependency_reads.get()
    }
    pub(crate) fn effect_inventory_owners(&self) -> usize {
        self.effect_inventory_owners
    }
    pub(crate) fn has_effect_inventory(&self, unit: UnitId) -> bool {
        self.table
            .peek(&QueryNode::EffectInventory(unit))
            .is_some_and(|value| value.downcast::<EffectInventoryValue>().is_some())
    }
    pub(crate) fn effect_inventory_ids(&self, unit: UnitId) -> Vec<FunctionId> {
        self.effect_functions
            .get(&unit)
            .map(|ids| ids.iter().copied().collect())
            .unwrap_or_default()
    }
    pub(crate) fn publish_effect_delta(
        &mut self,
        unit: UnitId,
        _roots: Vec<BodyId>,
        _imported: Vec<(UnitId, FunctionId)>,
        updates: HashMap<FunctionId, Option<super::effects::CapturedEffect>>,
        source_units: Vec<UnitId>,
    ) -> Result<()> {
        self.capture_effect_epoch(unit)?;
        let mut inventory = self
            .table
            .peek(&QueryNode::EffectInventory(unit))
            .and_then(|value| value.downcast::<EffectInventoryValue>().cloned())
            .unwrap_or_default();
        let mut changed = false;
        let mut added = Vec::new();
        for (function, effect) in updates {
            self.effect_inventory_owners += 1;
            let previous = inventory.functions.get(&function);
            if previous.map(|value| value.as_ref()) == effect.as_ref() {
                continue;
            }
            changed = true;
            if let Some(previous) = previous {
                inventory.bytes -= previous.as_ref().retained_bytes();
            }
            match &effect {
                Some(effect) => {
                    let stored = std::sync::Arc::new(effect.clone());
                    inventory.bytes += stored.as_ref().retained_bytes();
                    if inventory.functions.insert(function, stored).is_none() {
                        added.push(function);
                    }
                    self.effect_functions
                        .update(unit, |functions| functions.insert(function));
                }
                None => {
                    inventory.functions.remove(&function);
                    self.effect_functions
                        .update(unit, |functions| functions.remove(&function));
                }
            }
            self.capture_input(
                InputNode::ComputedEffect(unit, function),
                QueryValue::new(effect, ResultFingerprint::bytes(b"computed-effect")),
            )?;
        }
        if changed {
            inventory.stamp = inventory
                .stamp
                .checked_add(1)
                .expect("effect stamp exhausted");
        }
        self.effects.insert(
            unit,
            PreparedEffects {
                inventory,
                source_units,
            },
        );
        self.table
            .read(&self.provider(), QueryNode::EffectInventory(unit))?;
        // Root capability memos keep their captured input alive during graph
        // compaction. Existing owners retain these nodes without being reread.
        for function in added {
            self.table.read(
                &self.provider(),
                QueryNode::EffectCapabilities(unit, function),
            )?;
        }
        Ok(())
    }
    pub(crate) fn effect_capabilities(
        &self,
        unit: UnitId,
        id: FunctionId,
    ) -> Result<super::effects::EffectCapabilities> {
        Ok(*self
            .table
            .read(&self.provider(), QueryNode::EffectCapabilities(unit, id))?
            .get::<super::effects::EffectCapabilities>())
    }
    pub(crate) fn effect_evidence(
        &self,
        unit: UnitId,
        id: FunctionId,
    ) -> Result<super::effects::EffectEvidence> {
        Ok(self
            .table
            .read(&self.provider(), QueryNode::EffectEvidence(unit, id))?
            .get::<super::effects::EffectEvidence>()
            .clone())
    }
    pub(crate) fn finish(&mut self) -> Result<(usize, usize)> {
        // Candidate metadata starts from the accepted inventories so capture
        // can publish removals. Units not captured in this revision must not
        // keep deleted classes/functions rooted during graph compaction.
        for unit in self.pending_dispatch.keys() {
            self.dispatch_classes.discard(unit);
        }
        for unit in self.pending_interface.keys() {
            self.interface_dispatch.discard(unit);
        }
        for unit in self.pending_effect.keys() {
            self.effect_functions.discard(unit);
            self.effect_epochs.discard(unit);
        }
        self.pending_dispatch.clear();
        self.pending_interface.clear();
        self.pending_effect.clear();
        let (nodes, edges) = if self.table.needs_compaction() {
            let mut index_work =
                self.dispatch_classes.values.len() + self.interface_dispatch.values.len();
            let captured = &self.captured_nodes;
            let bodies = &self.bodies;
            let classes: std::collections::HashSet<_> = self
                .dispatch_classes
                .values()
                .flatten()
                .inspect(|_| index_work += 1)
                .map(|name| crate::semantic::ids::TypeId::from_source_name(name))
                .collect();
            let interfaces: std::collections::HashSet<_> = self
                .interface_dispatch
                .values()
                .flatten()
                .inspect(|_| index_work += 1)
                .filter_map(FunctionId::owner_type)
                .collect();
            let effects = &self.effect_functions;
            let size = self.table.compact_rooted(
                |node| match node {
                    QueryNode::EffectCapabilities(unit, id) => {
                        effects.get(unit).is_some_and(|ids| ids.contains(id))
                    }
                    QueryNode::ClassLayout(id) | QueryNode::GcLayout(id) => {
                        classes.contains(id)
                            || captured.contains(&InputNode::LayoutDeclaration(*id))
                    }
                    QueryNode::InterfaceLayout(id) => {
                        interfaces.contains(id)
                            || captured.contains(&InputNode::InterfaceDeclaration(*id))
                    }
                    QueryNode::TypedBody(id)
                    | QueryNode::NormalizedBody(id)
                    | QueryNode::DefiniteAssignment(id)
                    | QueryNode::AsyncBorrowReport(id)
                    | QueryNode::ResolvedReferences(id)
                    | QueryNode::DirectEffects(id)
                    | QueryNode::LirBody(id) => bodies.contains_key(id),
                    _ => false,
                },
                |node| captured.contains(node),
            );
            self.table.account_reclamation_indexes(index_work);
            size
        } else {
            self.table.graph_size()
        };
        anyhow::ensure!(nodes <= 1_000_000, "revision query node limit exceeded");
        anyhow::ensure!(
            edges <= 8_000_000,
            "revision dependency edge limit exceeded"
        );
        // Providers only need these payloads while publishing a memo. Ready
        // memos own the accepted values; a new candidate prepares fresh inputs.
        // Drop the backing tables too, rather than retaining their capacity.
        self.prepared = HashMap::new();
        self.derived = HashMap::new();
        self.effects = HashMap::new();
        self.symbols = HashMap::new();
        Ok((nodes, edges))
    }
    pub(crate) fn signature_bytes(&self, path: &Path, owner: &str) -> Result<Vec<u8>> {
        Ok(self
            .table
            .read(
                &self.provider(),
                QueryNode::SyntaxSignature(path.to_owned(), owner.to_owned()),
            )?
            .get::<CompactJson>()
            .bytes
            .decode()?
            .into_owned())
    }

    /// Owner is a declaration path, e.g. `Function:f` or `Class:C/methods:f`.
    #[cfg(test)]
    pub(crate) fn signature(&self, path: &Path, owner: &str) -> Result<Value> {
        self.table
            .read(
                &self.provider(),
                QueryNode::SyntaxSignature(path.to_owned(), owner.to_owned()),
            )?
            .get::<CompactJson>()
            .decode()
    }
    #[cfg(test)]
    pub(crate) fn body_syntax(&self, path: &Path, owner: &str) -> Result<Value> {
        self.table
            .read(
                &self.provider(),
                QueryNode::BodySyntax(path.to_owned(), owner.to_owned()),
            )?
            .get::<CompactJson>()
            .decode()
    }
    #[cfg(test)]
    pub(crate) fn recomputations(&self, node: &QueryNode) -> usize {
        self.table.recomputations(node)
    }
    #[cfg(test)]
    pub(crate) fn query_dependencies(&self, node: &QueryNode) -> Vec<QueryNode> {
        self.table.query_dependencies(node)
    }
    pub(crate) fn retained_query_bytes(&self) -> usize {
        #[cfg(test)]
        if *crate::diagnostic_settings::RETAIN_PROFILE {
            eprintln!(
                "retained_payloads={:?} auxiliary_prepared={} auxiliary_derived={} auxiliary_effects={} auxiliary_symbols={} table={}",
                self.table.retention_profile(),
                self.prepared.heap_bytes(),
                self.derived.heap_bytes(),
                self.effects.heap_bytes(),
                self.symbols.heap_bytes(),
                self.table.retained_bytes()
            );
        }
        self.table.retained_bytes()
            + self.source_roots.heap_bytes()
            + self.owner_changes.heap_bytes()
            + self.source_body_changes.heap_bytes()
            + self.effect_epochs.heap_bytes()
            + self.interface_dispatch.heap_bytes()
            + self.dispatch_classes.heap_bytes()
            + self.captured.heap_bytes()
            + self.source_paths.heap_bytes()
            + self.bodies.heap_bytes()
            + self.prepared.heap_bytes()
            + self.symbols.heap_bytes()
            + self.effect_functions.heap_bytes()
            + self.reference_symbols.heap_bytes()
            + self.reference_uses.heap_bytes()
            + self.effects.heap_bytes()
            + self.derived.heap_bytes()
            + self.checked_roots.capacity() * std::mem::size_of::<BodyId>() * 2
            + self.changed_body_units.heap_bytes()
            + self.token_pairs.heap_bytes()
            + self.captured_node_bytes
            + self.captured_nodes.capacity() * std::mem::size_of::<InputNode>() * 2
    }
    pub(crate) fn verification_dump(&self) -> String {
        self.table.verification_dump()
    }
    pub(crate) fn stats(&self) -> TrackedStats {
        let mut stats = self.table.stats();
        stats.auxiliary_accounting_entries = self.source_roots.accounting
            + self.interface_dispatch.accounting
            + self.dispatch_classes.accounting
            + self.captured.accounting
            + self.source_paths.accounting
            + self.owner_changes.accounting
            + self.source_body_changes.accounting
            + self.bodies.accounting
            + self.effect_functions.accounting
            + self.effect_epochs.accounting
            + self.reference_symbols.values.accounting
            + self.reference_uses.values.accounting
            + self.changed_body_units.accounting
            + self.token_pairs.accounting
            + self.pending_dispatch.accounting
            + self.pending_interface.accounting
            + self.pending_effect.accounting
            + self.captured_nodes.len();
        stats
    }
    pub(crate) fn take_token_pairs(&mut self, path: &Path) -> Option<TokenPairs> {
        self.token_pairs.remove(path)
    }
    pub(crate) fn parse(
        &mut self,
        path: &Path,
        file: FileId,
        source: &str,
    ) -> Result<(Program, Vec<Diagnostic>, bool)> {
        let previous = self.table.peek(&QueryNode::Parse(path.to_owned()));
        let captured = Source {
            file,
            text: source.to_owned(),
        };
        if let Some(previous) = self.captured.get(path) {
            anyhow::ensure!(
                previous == &captured,
                "source changed during candidate evaluation: {}",
                path.display()
            );
        } else {
            let node = InputNode::Source(path.to_owned());
            let value = QueryValue::new(
                captured.clone(),
                ResultFingerprint::bytes(source.as_bytes()),
            );
            if !self.advanced && !self.table.matches_inputs(&[(node.clone(), value.clone())]) {
                self.table.advance_candidate()?;
                self.advanced = true;
            }
            self.table
                .capture_candidate_with_durability(node, value, self.source_durability(path));
            self.source_paths
                .replace(crate::module::ModuleId(file.0), path.to_owned());
            self.captured.replace(path.to_owned(), captured);
        }
        let result = self
            .table
            .read(&self.provider(), QueryNode::Parse(path.to_owned()))?;
        self.table.read(
            &self.provider(),
            QueryNode::SyntaxDeclarations(path.to_owned()),
        )?;
        self.table
            .read(&self.provider(), QueryNode::SyntaxImports(path.to_owned()))?;
        let parsed = result.get::<ParsedValue>();
        let mut owner_changes = Vec::new();
        let mut source_body_changes = Vec::new();
        if let Some(previous) = &previous {
            let old = &previous.get::<ParsedValue>().owners;
            for (owner, (signature, body)) in &parsed.owners {
                if old.get(owner).is_none_or(|(_, before)| before != body) {
                    source_body_changes.push(owner.clone());
                }
                if old.get(owner).is_none_or(|(before, _)| before != signature) {
                    owner_changes.push((owner.clone(), true));
                }
            }
            for owner in old.keys() {
                if !parsed.owners.contains_key(owner) {
                    owner_changes.push((owner.clone(), false));
                    source_body_changes.push(owner.clone());
                }
            }
        }
        if previous.is_none() {
            source_body_changes.extend(parsed.owners.keys().cloned());
        }
        if !self.source_body_changes.contains_key(path) {
            self.source_body_changes
                .replace(path.to_owned(), source_body_changes);
        }
        self.owner_changes.replace(path.to_owned(), owner_changes);
        // Parsing is the capture boundary. Publish owner projections as
        // independent inputs: a changed file must not recompute every body's
        // otherwise-equal syntax/signature query through one Parse dependency.
        for (owner, (signature, body)) in &parsed.owners {
            self.capture_input(
                InputNode::SyntaxSignature(path.to_owned(), owner.wire_key().to_owned()),
                signature.clone().into_query(),
            )?;
            self.capture_input(
                InputNode::BodySyntax(path.to_owned(), owner.wire_key().to_owned()),
                body.clone().into_query(),
            )?;
        }
        if let Some(previous) = &previous {
            for owner in previous.get::<ParsedValue>().owners.keys() {
                if !parsed.owners.contains_key(owner) {
                    self.capture_input(
                        InputNode::SyntaxSignature(path.to_owned(), owner.wire_key().to_owned()),
                        value(Value::Null)?,
                    )?;
                    self.capture_input(
                        InputNode::BodySyntax(path.to_owned(), owner.wire_key().to_owned()),
                        value(Value::Null)?,
                    )?;
                }
            }
        }
        if let Some(previous) = previous {
            let before = &previous.get::<ParsedValue>().tokens;
            let old = decode_tokens(before)?;
            let new = if before == &parsed.tokens {
                Rc::clone(&old)
            } else {
                decode_tokens(&parsed.tokens)?
            };
            self.token_pairs.replace(path.to_owned(), (old, new));
        }
        Ok(serde_json::from_slice(&parsed.wire.decode()?)?)
    }
}

#[cfg(test)]
thread_local! {
    static TOKEN_DECODINGS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
fn decode_tokens(bytes: &Bytes) -> Result<Rc<TokenInventory>> {
    #[cfg(test)]
    TOKEN_DECODINGS.set(TOKEN_DECODINGS.get() + 1);
    Ok(Rc::new(serde_json::from_slice(&bytes.decode()?)?))
}

// A compiler-version-bound derived wire; bump when its payload contract changes.
// Semantic static targets are now total for checked static expressions;
// constructor summaries append base/self-use flags to the field bits.
// Includes direct-child capture retention and continuation callable inventory.
// Canonical spans preserve optional-marker presence (including spawn).
// Ordered field operations and invocation identity are part of derived effects.
// Exit ordinals associate returned receivers with reaching field definitions.
// Callable loans, mixed write witnesses and payload-transfer flags are contracts.
// Executable LIR stores explicit local, capture and ABI-environment identities.
// Typed bodies retain interaction value versions and capture write projections.
const DERIVED_WIRE_VERSION: u8 = 28;

#[cfg(test)]
thread_local! {
    static DERIVED_ENCODINGS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
fn derived_bytes(bytes: Vec<u8>) -> Bytes {
    #[cfg(test)]
    DERIVED_ENCODINGS.set(DERIVED_ENCODINGS.get() + 1);
    bytes.into()
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct DerivedValue {
    // Preparation and the memo share immutable buffers; publication is O(1)
    // beyond the single encoding/canonicalization pass.
    wire: Bytes,
    canonical: Bytes,
    #[serde(default)]
    epoch: u64,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum DerivedCoordinates {
    Current,
    /// The current correspondence maps these spans.
    Previous,
    /// Recompute: no single correspondence maps these spans.
    Stale,
}
impl PartialEq for DerivedValue {
    fn eq(&self, other: &Self) -> bool {
        self.canonical == other.canonical
    }
}
impl Eq for DerivedValue {}

#[derive(serde::Serialize, serde::Deserialize)]
struct ParsedValue {
    wire: Bytes,
    canonical: Bytes,
    tokens: Bytes,
    declarations: CompactJson,
    imports: CompactJson,
    // Precomputed per-owner projections keep lookups independent of file size.
    owners: HashMap<SourceOwner, (CompactJson, CompactJson)>,
    #[serde(default)]
    owner_spans: HashMap<SourceOwner, Span>,
}
impl PartialEq for ParsedValue {
    fn eq(&self, other: &Self) -> bool {
        self.canonical == other.canonical
    }
}
impl Eq for ParsedValue {}

#[derive(Clone)]
struct BodyBinding {
    unit: UnitId,
    path: PathBuf,
    owner: String,
}
struct PreparedBody {
    result: CompactJson,
    keys: Vec<String>,
    children: Vec<BodyId>,
}
// Every lambda binds to its enclosing declaration's BodySyntax. Copying that
// entire syntax into every typed result costs O(body count * declaration size).
// The table-local exact change stamp preserves syntax invalidation in O(1)
// space per body, without relying on a hash for equality or retaining old trees.
#[derive(PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct TypedBodyValue {
    syntax_node: QueryNode,
    syntax_revision: super::tracked::Revision,
    result: CompactJson,
}
impl Retained for TypedBodyValue {
    fn heap_bytes(&self) -> usize {
        self.syntax_node.heap_bytes() + self.result.heap_bytes()
    }
}

struct PreparedEffects {
    inventory: EffectInventoryValue,
    source_units: Vec<UnitId>,
}
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
struct EffectInventoryValue {
    #[serde(with = "effect_inventory_functions")]
    functions: im::OrdMap<FunctionId, std::sync::Arc<super::effects::CapturedEffect>>,
    // Advanced only after exact per-owner comparisons find a changed value.
    stamp: u64,
    #[serde(skip)]
    bytes: usize,
}
mod effect_inventory_functions {
    use super::*;
    type Functions = im::OrdMap<FunctionId, std::sync::Arc<super::super::effects::CapturedEffect>>;
    pub(super) fn serialize<S: serde::Serializer>(
        functions: &Functions,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(functions.iter())
    }
    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Functions, D::Error> {
        let entries = <Vec<(
            FunctionId,
            std::sync::Arc<super::super::effects::CapturedEffect>,
        )> as serde::Deserialize>::deserialize(deserializer)?;
        let mut result = Functions::new();
        for (id, value) in entries {
            if result.insert(id, value).is_some() {
                return Err(serde::de::Error::custom("duplicate effect owner"));
            }
        }
        Ok(result)
    }
}
impl PartialEq for EffectInventoryValue {
    fn eq(&self, other: &Self) -> bool {
        self.stamp == other.stamp
    }
}
impl Eq for EffectInventoryValue {}
struct SyntaxProvider<'a> {
    source_paths: &'a InventoryMap<UnitId, PathBuf>,
    interface_dispatch: &'a InventoryMap<UnitId, Vec<FunctionId>>,
    bodies: &'a InventoryMap<BodyId, BodyBinding>,
    prepared: &'a HashMap<BodyId, PreparedBody>,
    effects: &'a HashMap<UnitId, PreparedEffects>,
    effect_dependency_reads: &'a std::cell::Cell<usize>,
    derived: &'a HashMap<QueryNode, DerivedValue>,
}
/// Immutable canonical JSON without the per-field allocation overhead of Value.
/// Encoding happens once; equality and fingerprints compare the same bytes.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct CompactJson {
    bytes: Bytes,
}

#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ScopeValue {
    declarations: CompactJson,
    common: CompactJson,
}
impl Retained for ScopeValue {
    fn heap_bytes(&self) -> usize {
        self.declarations.heap_bytes() + self.common.heap_bytes()
    }
}

pub(super) mod packed_buffer {
    use std::cell::RefCell;
    thread_local! {
        // Retain codec workspaces, not query payloads. Creating a fresh zlib
        // window for every immutable query buffer repeatedly zeros large tables.
        static ENCODER: RefCell<flate2::Compress> = RefCell::new(flate2::Compress::new(flate2::Compression::fast(), true));
        static DECODER: RefCell<flate2::Decompress> = RefCell::new(flate2::Decompress::new(true));
    }
    const LIMIT: usize = 128 * 1024 * 1024;
    pub(crate) fn compress_bytes(bytes: &[u8], minimum: usize) -> anyhow::Result<Option<Vec<u8>>> {
        if bytes.len() < minimum {
            return Ok(None);
        }
        anyhow::ensure!(bytes.len() <= LIMIT, "query buffer size limit");
        let packed = ENCODER.with_borrow_mut(|encoder| -> anyhow::Result<_> {
            encoder.reset();
            let mut packed = Vec::with_capacity(bytes.len() + bytes.len() / 8 + 128);
            let status = encoder.compress_vec(bytes, &mut packed, flate2::FlushCompress::Finish)?;
            anyhow::ensure!(
                status == flate2::Status::StreamEnd && encoder.total_in() == bytes.len() as u64,
                "incomplete query compression"
            );
            Ok(packed)
        })?;
        Ok((packed.len() < bytes.len()).then_some(packed))
    }
    #[cfg(test)]
    pub(super) fn compress(bytes: &[u8]) -> anyhow::Result<Option<String>> {
        Ok(compress_bytes(bytes, 4096)?
            .filter(|p| p.len().div_ceil(3) * 4 < bytes.len())
            .map(|p| encode_bytes(&p)))
    }
    pub(crate) fn encode_bytes(bytes: &[u8]) -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }
    pub(crate) fn decode_bytes(text: &str) -> anyhow::Result<Vec<u8>> {
        use base64::Engine as _;
        Ok(base64::engine::general_purpose::STANDARD.decode(text)?)
    }
    #[cfg(test)]
    pub(super) fn expand(length: usize, text: &str) -> anyhow::Result<Vec<u8>> {
        anyhow::ensure!(length <= LIMIT, "expanded query buffer size limit");
        let packed = decode_bytes(text)?;
        expand_bytes(length, &packed)
    }
    pub(crate) fn expand_bytes(length: usize, packed: &[u8]) -> anyhow::Result<Vec<u8>> {
        anyhow::ensure!(length <= LIMIT, "expanded query buffer size limit");
        let bytes = DECODER.with_borrow_mut(|decoder| -> anyhow::Result<_> {
            decoder.reset(true);
            let mut bytes = Vec::with_capacity(length + 1);
            let status =
                decoder.decompress_vec(packed, &mut bytes, flate2::FlushDecompress::Finish)?;
            anyhow::ensure!(
                status == flate2::Status::StreamEnd
                    && bytes.len() == length
                    && decoder.total_in() == packed.len() as u64,
                "invalid expanded query buffer"
            );
            Ok(bytes)
        })?;
        Ok(bytes)
    }
}
#[cfg(test)]
thread_local! {
    static COMPACT_ENCODINGS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static COMPACT_DECODINGS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
impl CompactJson {
    pub(crate) fn new(value: &Value) -> Result<Self> {
        Ok(Self::from_bytes(serde_json::to_vec(value)?))
    }
    /// Reuse exact immutable payloads before hashing or compressing them again.
    /// Compare expanded bytes, retaining neither a duplicate tree nor old revisions.
    fn reuse(value: &Value, previous: Option<&Self>) -> Result<Self> {
        let encoded = serde_json::to_vec(value)?;
        if let Some(previous) = previous
            && previous.bytes.len() == encoded.len()
            && previous.bytes.decode()?.as_ref() == encoded
        {
            return Ok(previous.clone());
        }
        Ok(Self::from_bytes(encoded))
    }
    fn from_bytes(bytes: Vec<u8>) -> Self {
        #[cfg(test)]
        COMPACT_ENCODINGS.set(COMPACT_ENCODINGS.get() + 1);
        Self {
            bytes: bytes.into(),
        }
    }
    fn decode<T: serde::de::DeserializeOwned>(&self) -> Result<T> {
        #[cfg(test)]
        COMPACT_DECODINGS.set(COMPACT_DECODINGS.get() + 1);
        Ok(serde_json::from_slice(&self.bytes.decode()?)?)
    }
    fn into_query(self) -> QueryValue {
        let fingerprint = self.bytes.fingerprint();
        QueryValue::new(self, fingerprint)
    }
}
impl Retained for CompactJson {
    fn heap_bytes(&self) -> usize {
        2 * std::mem::size_of::<usize>() + self.bytes.retained()
    }
}
pub(crate) fn value(value: Value) -> Result<QueryValue> {
    Ok(CompactJson::new(&value)?.into_query())
}
// Build one inventory directly from typed declarations. Body projections are
// indexed once; header projections skip executable body fields.
type DeclarationIndex = HashMap<SourceOwner, (Value, Value, Span)>;
fn index_declarations(items: &[crate::parser::ast::Item], index: &mut DeclarationIndex) {
    use crate::parser::ast::Item;
    fn insert<T: serde::Serialize, B: serde::Serialize>(
        index: &mut DeclarationIndex,
        wire: String,
        kind: SourceOwnerKind,
        decl: &T,
        body: &B,
        span: Span,
    ) {
        index.insert(
            SourceOwner { wire, kind },
            (
                super::syntax::header(decl),
                super::syntax::semantic(body),
                span,
            ),
        );
    }
    for item in items {
        match item {
            Item::Effect(e) => insert(
                index,
                format!("Effect:{}", e.name),
                SourceOwnerKind::Other,
                e,
                &(),
                e.span,
            ),
            Item::Function(f) => insert(
                index,
                format!("Function:{}", f.name),
                SourceOwnerKind::Function,
                f,
                &f.body,
                f.span,
            ),
            Item::Class(c) => {
                let prefix = format!("Class:{}", c.name);
                insert(
                    index,
                    prefix.clone(),
                    SourceOwnerKind::Other,
                    c,
                    &(),
                    c.span,
                );
                for m in &c.methods {
                    insert(
                        index,
                        format!("{prefix}/methods:{}", m.name),
                        SourceOwnerKind::Other,
                        m,
                        &m.body,
                        m.span,
                    );
                }
                for (i, c) in c.constructors.iter().enumerate() {
                    insert(
                        index,
                        format!("{prefix}/constructors:{i}"),
                        SourceOwnerKind::Other,
                        c,
                        &c.body,
                        c.span,
                    );
                }
                for f in &c.fields {
                    insert(
                        index,
                        format!("{prefix}/fields:{}", f.name),
                        SourceOwnerKind::Other,
                        f,
                        &f.initializer,
                        f.span,
                    );
                }
            }
            Item::Interface(i) => {
                let prefix = format!("Interface:{}", i.name);
                insert(
                    index,
                    prefix.clone(),
                    SourceOwnerKind::Other,
                    i,
                    &(),
                    i.span,
                );
                for m in &i.methods {
                    insert(
                        index,
                        format!("{prefix}/methods:{}", m.name),
                        SourceOwnerKind::Other,
                        m,
                        &m.default_body,
                        m.span,
                    );
                }
            }
            Item::Enum(e) => insert(
                index,
                format!("Enum:{}", e.name),
                SourceOwnerKind::Other,
                e,
                &(),
                e.span,
            ),
        }
    }
}

impl QueryProvider for SyntaxProvider<'_> {
    fn contains_body(&self, body: BodyId) -> bool {
        self.bodies.contains_key(&body)
    }
    #[allow(
        clippy::too_many_lines,
        reason = "the QueryNode dispatch keeps each query's dependency reads beside its result and Deferred exits, making cache invalidation dependencies auditable"
    )]
    fn compute(
        &self,
        table: &TrackedQueryTable,
        node: &QueryNode,
    ) -> Result<QueryOutcome<QueryValue>> {
        let value = match node {
            QueryNode::CompilerEnvironment => {
                let compiler = table.input(&InputNode::CompilerStamp);
                let stdlib = table.input(&InputNode::StdlibStamp);
                let runtime = table.input(&InputNode::RuntimeAbiRevision);
                value(serde_json::json!([
                    compiler.get::<CompactJson>().decode::<Value>()?,
                    stdlib.get::<CompactJson>().decode::<Value>()?,
                    runtime.get::<CompactJson>().decode::<Value>()?
                ]))
            }
            QueryNode::Parse(path) => {
                query_ready!(table.evaluate(self, QueryNode::CompilerEnvironment));
                let input = table.input(&InputNode::Source(path.clone()));
                let source = input.get::<Source>();
                let mut inventory = Vec::new();
                let (program, diagnostics, lexer_failed) = if path
                    .extension()
                    .is_some_and(|e| e == "rs")
                {
                    let (program, diagnostics) =
                        crate::rust_module::parse(path, &source.text, source.file);
                    (program, diagnostics, false)
                } else {
                    match crate::lexer::Lexer::with_file_id(&source.text, source.file).tokenize() {
                        Ok(tokens) => {
                            inventory = tokens
                                .iter()
                                .map(|token| {
                                    (
                                        source
                                            .text
                                            .get(token.span.start..token.span.end)
                                            .unwrap_or("")
                                            .to_owned(),
                                        token.span,
                                    )
                                })
                                .collect();
                            let (program, diagnostics) =
                                crate::parser::Parser::with_source(tokens, &source.text).parse();
                            (program, diagnostics, false)
                        }
                        Err(diagnostics) => (
                            Program {
                                interaction_syntax: false,
                                instantiation_types: Vec::new(),
                                type_uses: vec![],
                                module: None,
                                imports: vec![],
                                items: vec![],
                            },
                            diagnostics.into_iter().collect::<Vec<_>>(),
                            true,
                        ),
                    }
                };
                let mut index = DeclarationIndex::new();
                index_declarations(&program.items, &mut index);
                let owner_spans = index
                    .iter()
                    .map(|(owner, (_, _, span))| (owner.clone(), *span))
                    .collect();
                let owners = index
                    .into_iter()
                    .map(|(owner, (signature, body, _))| {
                        Ok((
                            owner,
                            (CompactJson::new(&signature)?, CompactJson::new(&body)?),
                        ))
                    })
                    .collect::<Result<_>>()?;
                let canonical =
                    super::syntax::without_ids(&(&program, &diagnostics, lexer_failed, &inventory));
                let fingerprint = ResultFingerprint::bytes(&canonical);
                Ok(QueryValue::new(
                    ParsedValue {
                        wire: serde_json::to_vec(&(&program, &diagnostics, lexer_failed))?.into(),
                        canonical: canonical.into(),
                        tokens: serde_json::to_vec(&inventory)?.into(),
                        declarations: CompactJson::new(&super::syntax::header(&program.items))?,
                        imports: CompactJson::new(&super::syntax::semantic(&program.imports))?,
                        owners,
                        owner_spans,
                    },
                    fingerprint,
                ))
            }
            QueryNode::SyntaxDeclarations(path) | QueryNode::SyntaxImports(path) => {
                let parsed = query_ready!(table.evaluate(self, QueryNode::Parse(path.clone())));
                let parsed = parsed.get::<ParsedValue>();
                if matches!(node, QueryNode::SyntaxImports(_)) {
                    Ok(parsed.imports.clone().into_query())
                } else {
                    Ok(parsed.declarations.clone().into_query())
                }
            }
            QueryNode::SyntaxSignature(path, owner) | QueryNode::BodySyntax(path, owner) => {
                let input = if matches!(node, QueryNode::BodySyntax(_, _)) {
                    InputNode::BodySyntax(path.clone(), owner.clone())
                } else {
                    InputNode::SyntaxSignature(path.clone(), owner.clone())
                };
                if table.contains_input(&input) {
                    return Ok(QueryOutcome::Ready(table.input(&input)));
                }
                // An owner never observed in this file still has to track its
                // possible future addition. A captured removal uses Null above.
                let parsed = query_ready!(table.evaluate(self, QueryNode::Parse(path.clone())));
                match parsed.get::<ParsedValue>().owners.get(owner.as_str()) {
                    Some((signature, body)) => {
                        Ok((if matches!(node, QueryNode::BodySyntax(_, _)) {
                            body
                        } else {
                            signature
                        })
                        .clone()
                        .into_query())
                    }
                    None => value(Value::Null),
                }
            }
            QueryNode::NormalizedBody(_)
            | QueryNode::DirectEffects(_)
            | QueryNode::DefiniteAssignment(_)
            | QueryNode::AsyncBorrowReport(_)
            | QueryNode::ResolvedReferences(_)
            | QueryNode::LirBody(_)
            | QueryNode::LirUnit(_) => {
                let Some(prepared) = self.derived.get(node) else {
                    return Ok(QueryOutcome::Deferred(Box::new(node.clone())));
                };
                let dependencies = table.input(&InputNode::DerivedDependencies(node.clone()));
                for dependency in dependencies.get::<Vec<QueryNode>>() {
                    query_ready!(table.evaluate(self, dependency.clone()));
                }
                let fingerprint = prepared.canonical.fingerprint();
                Ok(QueryValue::new(prepared.clone(), fingerprint))
            }
            QueryNode::EffectInventory(unit) => {
                let Some(prepared) = self.effects.get(unit) else {
                    return Ok(QueryOutcome::Deferred(Box::new(node.clone())));
                };
                self.effect_dependency_reads.set(
                    self.effect_dependency_reads.get()
                        + 1
                        + usize::from(self.source_paths.contains_key(unit))
                        + self.interface_dispatch.get(unit).map_or(0, Vec::len)
                        + prepared.source_units.len(),
                );
                table.input(&InputNode::EffectRoots(*unit));
                // Source capture establishes the current unit inventory. Body
                // journals separately force completion after type-only changes;
                // no per-function dependency inventory is rebuilt here.
                if let Some(path) = self.source_paths.get(unit) {
                    query_ready!(table.evaluate(self, QueryNode::Parse(path.clone())));
                }
                for &id in self.interface_dispatch.get(unit).into_iter().flatten() {
                    query_ready!(
                        table.evaluate(self, QueryNode::InterfaceDispatchTargets(*unit, id))
                    );
                }
                for unit in &prepared.source_units {
                    query_ready!(table.evaluate(self, QueryNode::EffectInventory(*unit)));
                }
                Ok(QueryValue::new(
                    prepared.inventory.clone(),
                    ResultFingerprint::bytes(b"effect-inventory-v1"),
                ))
            }
            QueryNode::EffectCapabilities(unit, function)
            | QueryNode::EffectEvidence(unit, function) => {
                let captured = table.input(&InputNode::ComputedEffect(*unit, *function));
                let effect = captured
                    .get::<Option<super::effects::CapturedEffect>>()
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("unknown effect function {function:?}"))?;
                if matches!(node, QueryNode::EffectCapabilities(_, _)) {
                    Ok(QueryValue::new(
                        effect.capabilities,
                        ResultFingerprint::bytes(b"effect-capability-v1"),
                    ))
                } else {
                    Ok(QueryValue::new(
                        effect.evidence.clone(),
                        ResultFingerprint::bytes(b"effect-evidence-v1"),
                    ))
                }
            }
            QueryNode::ResolvedReference(id) => {
                Ok(table.input(&InputNode::ResolvedReference(id.clone())))
            }
            QueryNode::SymbolReferences(symbol) => {
                let members = table.input(&InputNode::ReferenceMembers(symbol.clone()));
                let mut references = Vec::new();
                for id in members.get::<Vec<super::references::SymbolUseId>>() {
                    references.push((
                        id.clone(),
                        query_ready!(
                            table.evaluate(self, QueryNode::ResolvedReference(id.clone()))
                        )
                        .get::<CompactJson>()
                        .clone(),
                    ));
                }
                Ok(QueryValue::new(
                    references,
                    ResultFingerprint::bytes(b"symbol-references"),
                ))
            }
            QueryNode::InterfaceDispatchTargets(unit, id) => {
                Ok(table.input(&InputNode::InterfaceDispatch(*unit, *id)))
            }
            QueryNode::DispatchTargets(..) => {
                return super::dispatch::DispatchProvider.compute(table, node);
            }
            QueryNode::SemanticSignature(unit, key) => {
                if let Ok(crate::semantic::symbols::SymbolRead::Dispatch(class, method)) =
                    serde_json::from_str(key)
                {
                    return table.evaluate(self, QueryNode::DispatchTargets(*unit, class, method));
                }
                Ok(table.input(&InputNode::SemanticSymbol(*unit, key.clone())))
            }
            QueryNode::VisibleScope(unit, path) => {
                query_ready!(table.evaluate(self, QueryNode::SyntaxDeclarations(path.clone())));
                query_ready!(table.evaluate(self, QueryNode::SyntaxImports(path.clone())));
                Ok(table.input(&InputNode::VisibleDeclarations(*unit)))
            }
            QueryNode::TypedBody(body) => {
                let binding = self
                    .bodies
                    .get(body)
                    .ok_or_else(|| anyhow::anyhow!("unregistered body {body:?}"))?;
                let Some(prepared) = self.prepared.get(body) else {
                    return Ok(QueryOutcome::Deferred(Box::new(node.clone())));
                };
                let syntax_node =
                    QueryNode::BodySyntax(binding.path.clone(), binding.owner.clone());
                let (_, syntax_revision) =
                    query_ready!(table.read_stamped(self, syntax_node.clone()));
                query_ready!(table.evaluate(
                    self,
                    QueryNode::SyntaxSignature(binding.path.clone(), binding.owner.clone()),
                ));
                for key in &prepared.keys {
                    query_ready!(table.evaluate(
                        self,
                        QueryNode::SemanticSignature(binding.unit, key.clone()),
                    ));
                }
                for child in &prepared.children {
                    query_ready!(table.evaluate(self, QueryNode::TypedBody(*child)));
                }
                Ok(QueryValue::new(
                    TypedBodyValue {
                        syntax_node,
                        syntax_revision,
                        result: prepared.result.clone(),
                    },
                    prepared.result.bytes.fingerprint(),
                ))
            }
            _ => anyhow::bail!("unsupported syntax query {node:?}"),
        }?;
        Ok(QueryOutcome::Ready(value))
    }
}

impl Retained for Source {
    fn heap_bytes(&self) -> usize {
        self.text.heap_bytes()
    }
}
impl Retained for BodyBinding {
    fn heap_bytes(&self) -> usize {
        self.path.heap_bytes() + self.owner.heap_bytes()
    }
}
impl Retained for PreparedBody {
    fn heap_bytes(&self) -> usize {
        self.result.heap_bytes() + self.keys.heap_bytes() + self.children.heap_bytes()
    }
}
impl Retained for PreparedEffects {
    fn heap_bytes(&self) -> usize {
        self.inventory.heap_bytes() + self.source_units.heap_bytes()
    }
}
impl Retained for ParsedValue {
    fn heap_bytes(&self) -> usize {
        6 * std::mem::size_of::<usize>()
            + self.wire.retained()
            + self.canonical.retained()
            + self.tokens.retained()
            + self.declarations.heap_bytes()
            + self.imports.heap_bytes()
            + self.owners.heap_bytes()
            + self.owner_spans.heap_bytes()
    }
}
impl Retained for DerivedValue {
    fn heap_bytes(&self) -> usize {
        4 * std::mem::size_of::<usize>() + self.wire.retained() + self.canonical.retained()
    }
}
impl Retained for EffectInventoryValue {
    fn heap_bytes(&self) -> usize {
        self.bytes + self.functions.len() * 64
    }
}

#[cfg(test)]
mod tests;

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct SyntaxSnapshot {
    table: super::tracked::DiskTable,
    dispatch_classes: Vec<(UnitId, std::collections::BTreeSet<String>)>,
    #[serde(default)]
    coordinate_epoch: u64,
    #[serde(default)]
    effect_epochs: Vec<(UnitId, u64)>,
    #[serde(default)]
    interface_dispatch: Vec<(UnitId, Vec<FunctionId>)>,
}
impl SyntaxSnapshot {
    pub(crate) fn record_counts(&self) -> (usize, usize, usize) {
        self.table.record_counts()
    }
}
impl SyntaxQueries {
    /// Reference an identical parsed artifact instead of persisting its program
    /// tree again. A transformed program must retain its own representation.
    pub(crate) fn shared_program(
        &self,
        file: FileId,
        program: &serde_json::value::RawValue,
    ) -> Result<Option<PathBuf>> {
        let Some(path) = self.source_paths.get(&crate::module::ModuleId(file.0)) else {
            return Ok(None);
        };
        let Some(value) = self.table.peek(&QueryNode::Parse(path.clone())) else {
            return Ok(None);
        };
        let wire = value.get::<ParsedValue>().wire.decode()?;
        let (parsed, _, _): (
            &serde_json::value::RawValue,
            serde::de::IgnoredAny,
            serde::de::IgnoredAny,
        ) = serde_json::from_slice(&wire)?;
        Ok((parsed.get() == program.get()).then(|| path.clone()))
    }
    pub(crate) fn shared_program_record(&self, path: &Path, expected: &str) -> Result<Program> {
        use sha2::Digest;
        let value = self
            .table
            .peek(&QueryNode::Parse(path.to_owned()))
            .ok_or_else(|| anyhow::anyhow!("missing shared parsed program"))?;
        let wire = value.get::<ParsedValue>().wire.decode()?;
        let (program, _, _): (
            &serde_json::value::RawValue,
            serde::de::IgnoredAny,
            serde::de::IgnoredAny,
        ) = serde_json::from_slice(&wire)?;
        anyhow::ensure!(
            format!(
                "{:x}",
                crate::hex::Hex(&sha2::Sha256::digest(program.get().as_bytes()))
            ) == expected,
            "shared parsed program checksum mismatch"
        );
        Ok(serde_json::from_str(program.get())?)
    }
    pub(crate) fn disk_snapshot(&self) -> Result<SyntaxSnapshot> {
        Ok(SyntaxSnapshot {
            table: self.table.disk_snapshot_filtered(|node| match node {
                QueryNode::Parse(path) => self.captured.contains_key(path),
                QueryNode::EffectInventory(unit) => self.effect_functions.contains_key(unit),
                QueryNode::EffectCapabilities(unit, function)
                | QueryNode::EffectEvidence(unit, function) => self
                    .effect_functions
                    .get(unit)
                    .is_some_and(|functions| functions.contains(function)),
                QueryNode::InterfaceDispatchTargets(unit, function) => self
                    .interface_dispatch
                    .get(unit)
                    .is_some_and(|functions| functions.contains(function)),
                QueryNode::VisibleScope(unit, _) => self.source_paths.contains_key(unit),
                QueryNode::TypedBody(body)
                | QueryNode::NormalizedBody(body)
                | QueryNode::DirectEffects(body)
                | QueryNode::DefiniteAssignment(body)
                | QueryNode::AsyncBorrowReport(body)
                | QueryNode::ResolvedReferences(body) => self.bodies.contains_key(body),
                _ => true,
            })?,
            dispatch_classes: self
                .dispatch_classes
                .iter()
                .map(|(unit, classes)| (*unit, classes.clone()))
                .collect(),
            coordinate_epoch: self.coordinate_epoch,
            effect_epochs: self
                .effect_epochs
                .iter()
                .map(|(unit, epoch)| (*unit, *epoch))
                .collect(),
            interface_dispatch: self
                .interface_dispatch
                .iter()
                .map(|(unit, functions)| (*unit, functions.clone()))
                .collect(),
        })
    }
    pub(crate) fn from_disk(snapshot: SyntaxSnapshot) -> Result<Self> {
        let mut dispatch_classes = InventoryMap::default();
        for (unit, classes) in snapshot.dispatch_classes {
            anyhow::ensure!(
                dispatch_classes.insert(unit, classes).is_none(),
                "duplicate dispatch inventory"
            );
        }
        let table = TrackedQueryTable::from_disk(snapshot.table)?;
        let mut effect_epochs = InventoryMap::default();
        let mut effect_functions = InventoryMap::default();
        for (unit, epoch) in snapshot.effect_epochs {
            anyhow::ensure!(
                effect_epochs.insert(unit, epoch).is_none(),
                "duplicate effect epoch"
            );
            if let Some(value) = table.peek(&QueryNode::EffectInventory(unit)) {
                let inventory = value.get::<EffectInventoryValue>();
                effect_functions.insert(unit, inventory.functions.keys().copied().collect());
            }
        }
        let mut interface_dispatch = InventoryMap::default();
        for (unit, functions) in snapshot.interface_dispatch {
            anyhow::ensure!(
                interface_dispatch.insert(unit, functions).is_none(),
                "duplicate interface dispatch inventory"
            );
        }
        Ok(Self {
            table,
            effect_epochs,
            effect_functions,
            interface_dispatch,
            dispatch_classes,
            coordinate_epoch: snapshot.coordinate_epoch,
            ..Self::default()
        })
    }
}

/// An explicit, closed codec keeps unrecognized Any payloads out of disk state.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct DiskValue {
    kind: DiskKind,
    // Decode directly into the known type; never allocate a second generic
    // JSON tree for the entire query closure.
    payload: std::sync::Arc<serde_json::value::RawValue>,
}
#[derive(Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
enum DiskKind {
    Source,
    Parsed,
    Compact,
    Scope,
    Typed,
    Dispatch,
    Children,
    Derived,
    Dependencies,
    EffectInventory,
    EffectCapabilities,
    EffectEvidence,
    ComputedEffect,
    Epoch,
}
impl PartialEq for DiskValue {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind && self.payload.get() == other.payload.get()
    }
}
impl Eq for DiskValue {}
impl std::hash::Hash for DiskValue {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.kind, state);
        std::hash::Hash::hash(self.payload.get(), state);
    }
}
impl DiskValue {
    fn query_kind(node: &QueryNode) -> Result<DiskKind> {
        Ok(match node {
            QueryNode::EffectInventory(_) => DiskKind::EffectInventory,
            QueryNode::EffectCapabilities(..) => DiskKind::EffectCapabilities,
            QueryNode::EffectEvidence(..) => DiskKind::EffectEvidence,
            QueryNode::InterfaceDispatchTargets(..) => DiskKind::Compact,
            QueryNode::Parse(_) => DiskKind::Parsed,
            QueryNode::TypedBody(_) => DiskKind::Typed,
            QueryNode::NormalizedBody(_)
            | QueryNode::DirectEffects(_)
            | QueryNode::DefiniteAssignment(_)
            | QueryNode::AsyncBorrowReport(_)
            | QueryNode::ResolvedReferences(_) => DiskKind::Derived,
            QueryNode::CompilerEnvironment
            | QueryNode::SyntaxDeclarations(_)
            | QueryNode::SyntaxImports(_)
            | QueryNode::SyntaxSignature(..)
            | QueryNode::BodySyntax(..)
            | QueryNode::SemanticSignature(..)
            | QueryNode::DispatchTargets(..) => DiskKind::Compact,
            QueryNode::VisibleScope(..) => DiskKind::Scope,
            _ => anyhow::bail!("unsupported disk query"),
        })
    }
    fn input_kind(node: &InputNode) -> Result<DiskKind> {
        Ok(match node {
            InputNode::EffectRoots(_) => DiskKind::Epoch,
            InputNode::ComputedEffect(..) => DiskKind::ComputedEffect,
            InputNode::InterfaceDispatch(..) => DiskKind::Compact,
            InputNode::VisibleDeclarations(_) => DiskKind::Scope,
            InputNode::Source(_) => DiskKind::Source,
            InputNode::DerivedDependencies(_) => DiskKind::Dependencies,
            InputNode::SyntaxSignature(..)
            | InputNode::BodySyntax(..)
            | InputNode::SemanticSymbol(..)
            | InputNode::CompilerStamp
            | InputNode::StdlibStamp
            | InputNode::RuntimeAbiRevision => DiskKind::Compact,
            InputNode::DispatchDeclaration(..) => DiskKind::Dispatch,
            InputNode::DispatchChildren(..) => DiskKind::Children,
            _ => anyhow::bail!("unsupported disk input"),
        })
    }
    fn encode(
        kind: DiskKind,
        value: &QueryValue,
        buffers: &mut disk_buffers::Buffers,
    ) -> Result<Self> {
        fn encode_as<T: serde::Serialize + 'static>(
            value: &QueryValue,
        ) -> Result<Box<serde_json::value::RawValue>> {
            let value = value
                .downcast::<T>()
                .ok_or_else(|| anyhow::anyhow!("disk payload type mismatch"))?;
            Ok(serde_json::value::to_raw_value(value)?)
        }
        let payload = if let Some(payload) = disk_buffers::encode(kind, value, buffers)? {
            payload
        } else {
            match kind {
                DiskKind::EffectInventory => encode_as::<EffectInventoryValue>(value)?,
                DiskKind::EffectCapabilities => {
                    encode_as::<super::effects::EffectCapabilities>(value)?
                }
                DiskKind::EffectEvidence => encode_as::<super::effects::EffectEvidence>(value)?,
                DiskKind::ComputedEffect => {
                    encode_as::<Option<super::effects::CapturedEffect>>(value)?
                }
                DiskKind::Epoch => encode_as::<u64>(value)?,
                DiskKind::Source => encode_as::<Source>(value)?,
                DiskKind::Parsed => encode_as::<ParsedValue>(value)?,
                DiskKind::Compact => encode_as::<CompactJson>(value)?,
                DiskKind::Scope => encode_as::<ScopeValue>(value)?,
                DiskKind::Typed => encode_as::<TypedBodyValue>(value)?,
                DiskKind::Dispatch => encode_as::<super::dispatch::DispatchDeclaration>(value)?,
                DiskKind::Children => encode_as::<Vec<String>>(value)?,
                DiskKind::Derived => encode_as::<DerivedValue>(value)?,
                DiskKind::Dependencies => encode_as::<Vec<QueryNode>>(value)?,
            }
        };
        Ok(Self {
            kind,
            payload: payload.into(),
        })
    }
    pub(crate) fn query(
        node: &QueryNode,
        value: &QueryValue,
        buffers: &mut disk_buffers::Buffers,
    ) -> Result<Self> {
        Self::encode(Self::query_kind(node)?, value, buffers)
    }
    pub(crate) fn input(
        node: &InputNode,
        value: &QueryValue,
        buffers: &mut disk_buffers::Buffers,
    ) -> Result<Self> {
        Self::encode(Self::input_kind(node)?, value, buffers)
    }
    pub(crate) fn check_query(&self, node: &QueryNode) -> Result<()> {
        anyhow::ensure!(
            self.kind == Self::query_kind(node)?,
            "wrong disk query payload"
        );
        Ok(())
    }
    pub(crate) fn check_input(&self, node: &InputNode) -> Result<()> {
        anyhow::ensure!(
            self.kind == Self::input_kind(node)?,
            "wrong disk input payload"
        );
        Ok(())
    }
    pub(crate) fn decode(
        self,
        fingerprint: ResultFingerprint,
        buffers: &[disk_buffers::Buffer],
    ) -> Result<QueryValue> {
        if let Some(value) =
            disk_buffers::decode(self.kind, self.payload.get(), fingerprint, buffers)?
        {
            return Ok(value);
        }
        fn decode_as<T: serde::de::DeserializeOwned + Eq + Retained + 'static>(
            payload: &str,
            fingerprint: ResultFingerprint,
        ) -> Result<QueryValue> {
            Ok(QueryValue::new(
                serde_json::from_str::<T>(payload)?,
                fingerprint,
            ))
        }
        match self.kind {
            DiskKind::EffectInventory => {
                let mut inventory: EffectInventoryValue = serde_json::from_str(self.payload.get())?;
                inventory.bytes = inventory
                    .functions
                    .values()
                    .map(|value| value.as_ref().retained_bytes())
                    .sum();
                Ok(QueryValue::new(inventory, fingerprint))
            }
            DiskKind::EffectCapabilities => {
                decode_as::<super::effects::EffectCapabilities>(self.payload.get(), fingerprint)
            }
            DiskKind::EffectEvidence => {
                decode_as::<super::effects::EffectEvidence>(self.payload.get(), fingerprint)
            }
            DiskKind::ComputedEffect => {
                decode_as::<Option<super::effects::CapturedEffect>>(self.payload.get(), fingerprint)
            }
            DiskKind::Epoch => decode_as::<u64>(self.payload.get(), fingerprint),
            DiskKind::Source => decode_as::<Source>(self.payload.get(), fingerprint),
            DiskKind::Parsed => decode_as::<ParsedValue>(self.payload.get(), fingerprint),
            DiskKind::Compact => decode_as::<CompactJson>(self.payload.get(), fingerprint),
            DiskKind::Scope => decode_as::<ScopeValue>(self.payload.get(), fingerprint),
            DiskKind::Typed => decode_as::<TypedBodyValue>(self.payload.get(), fingerprint),
            DiskKind::Dispatch => {
                decode_as::<super::dispatch::DispatchDeclaration>(self.payload.get(), fingerprint)
            }
            DiskKind::Children => decode_as::<Vec<String>>(self.payload.get(), fingerprint),
            DiskKind::Derived => decode_as::<DerivedValue>(self.payload.get(), fingerprint),
            DiskKind::Dependencies => decode_as::<Vec<QueryNode>>(self.payload.get(), fingerprint),
        }
    }
}

#[cfg(test)]
mod disk_snapshot_tests;
