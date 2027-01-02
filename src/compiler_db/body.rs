//! Evictable body query values. Only artifact references remain resident.
use super::incremental::SourceOwner;
use super::normalize::{LambdaSplit, StdCollectionImports};
use super::{ids::BodyIndex, query::QueryTable};
use crate::id_collections::IdMap;
use crate::parser::ast::{
    ConstructorDecl, FieldDecl, FunctionDecl, Item, LambdaBody, MethodDecl, Program,
};
use crate::semantic::symbols::{SymbolRead, SymbolTable};
use crate::{
    module::artifacts::ArtifactStore, parser::ast::BodyId, semantic::type_checker::body::TypedBody,
};
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use super::checks::{CheckInput, CheckKind, CheckRecord, CheckValue};
// Workers compute query results without touching the thread-confined artifact
// pack. The coordinator spools each result once, then the memo retains only its
// offset. The same query cell owns computation in both serial and parallel use.
struct BorrowRecord(std::sync::Mutex<BorrowStorage>);
enum BorrowStorage {
    Fresh(crate::semantic::async_borrows::BorrowReport),
    Stored(usize),
}
impl BorrowRecord {
    fn materialize(
        &self,
        store: &ArtifactStore,
    ) -> Result<crate::semantic::async_borrows::BorrowReport> {
        let mut storage = self.0.lock().expect("borrow result publication poisoned");
        match &*storage {
            BorrowStorage::Stored(offset) => {
                let offset = *offset;
                drop(storage);
                store.read(offset)
            }
            BorrowStorage::Fresh(report) => {
                let offset = store.write(report)?;
                let BorrowStorage::Fresh(report) =
                    std::mem::replace(&mut *storage, BorrowStorage::Stored(offset))
                else {
                    unreachable!()
                };
                Ok(report)
            }
        }
    }
}

type SignatureKey = (crate::module::UnitId, SymbolRead);
struct ReuseCandidate {
    record: usize,
    signatures: Vec<(SymbolRead, Rc<serde_json::Value>)>,
}

#[derive(serde::Serialize, serde::Deserialize)]
enum NormalizedBody {
    Function(Box<FunctionDecl>),
    Method(MethodDecl),
    Constructor(ConstructorDecl),
    Static(FieldDecl),
    /// A lambda's own body, with its nested lambdas detached.
    Lambda(LambdaBody),
}

impl NormalizedBody {
    /// Walk the body with the normalizer. Constructors and static initializers
    /// are outside the normalization boundary, so they use a walk-only pass
    /// that only splits or reattaches lambdas.
    fn walk(&mut self, imports: &StdCollectionImports, walk_only: &StdCollectionImports) {
        use super::normalize::*;
        match self {
            Self::Function(function) => normalize_std_collection_function(function, imports),
            Self::Method(method) => normalize_std_collection_method(method, imports),
            Self::Constructor(constructor) => {
                normalize_std_collection_block(&mut constructor.body, walk_only)
            }
            Self::Static(field) => {
                if let Some(expr) = &mut field.initializer {
                    normalize_std_collection_expr(expr, walk_only)
                }
            }
            Self::Lambda(_) => unreachable!("lambda bodies are split from their root"),
        }
    }
}

fn canonical_typed_body(body: &TypedBody) -> Result<serde_json::Value> {
    let mut value = super::syntax::semantic_artifact(body)?;
    // These fields use sequence encoding because their map keys are structured.
    // Canonicalize only unordered collections, preserving diagnostic/source order.
    for name in ["lock_edges", "resolved_calls", "static_reads"] {
        if let Some(entries) = value
            .get_mut(name)
            .and_then(serde_json::Value::as_array_mut)
        {
            for entry in entries {
                if name == "resolved_calls"
                    && let Some(calls) = entry
                        .get_mut(1)
                        .and_then(|calls| calls.get_mut("virtual_calls"))
                        .and_then(serde_json::Value::as_array_mut)
                {
                    calls.sort_by_cached_key(|value| {
                        serde_json::to_vec(value).expect("canonical key")
                    });
                }
                let targets = if name != "resolved_calls" {
                    entry.get_mut(1)
                } else {
                    entry.get_mut(1).and_then(|calls| calls.get_mut("targets"))
                };
                if let Some(targets) = targets.and_then(serde_json::Value::as_array_mut) {
                    targets.sort_by_cached_key(|value| {
                        serde_json::to_vec(value).expect("canonical key")
                    });
                }
            }
        }
    }
    for name in ["collection_names", "missing_collections"] {
        if let Some(values) = value
            .get_mut(name)
            .and_then(serde_json::Value::as_array_mut)
        {
            values.sort_by_cached_key(|value| serde_json::to_vec(value).expect("canonical key"));
        }
    }
    Ok(value)
}

struct BodyTracking {
    syntax: Rc<std::cell::RefCell<super::incremental::SyntaxQueries>>,
    owners: HashMap<BodyId, (std::path::PathBuf, String)>,
    units: HashMap<crate::module::UnitId, Vec<BodyId>>,
}

/// Snapshot-local record references preserve sharing without retaining offsets
/// into the session's temporary artifact pack. Symbol identities use their
/// existing name-based serializers.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct BodySnapshot<Record = TypedBody> {
    checks: Vec<((BodyId, CheckKind), CheckRecord)>,
    records: Vec<Record>,
    typed: Vec<(BodyId, usize)>,
    dependencies: Vec<(BodyId, Vec<SymbolRead>)>,
    signatures: Vec<(SignatureKey, serde_json::Value)>,
}

pub(crate) struct BodyQueries {
    pub(crate) reads: crate::semantic::symbols::SymbolReadContext,
    expanded: std::cell::RefCell<HashMap<BodyId, Rc<serde_json::Value>>>,
    checks: std::cell::RefCell<HashMap<(BodyId, CheckKind), Rc<CheckRecord>>>,
    active_checks: std::cell::RefCell<HashSet<(BodyId, CheckKind)>>,
    /// A reduced body scope could not resolve a template supplied by the
    /// declaration pass. Its provisional diagnostics cannot be published.
    pub(crate) missing_template: std::cell::Cell<bool>,
    pub(crate) signature_checks: std::cell::Cell<usize>,
    pub(crate) concurrency_checks: std::cell::Cell<usize>,
    pub(crate) async_borrow_checks: std::cell::Cell<usize>,
    store: Rc<ArtifactStore>,
    index: Rc<BodyIndex>,
    typed: QueryTable<BodyId, usize>,
    tracking: std::cell::RefCell<Option<BodyTracking>>,
    /// Completed contextual checks, indexed by shared source syntax.
    typed_sources: std::cell::RefCell<HashMap<(std::path::PathBuf, String), BodyId>>,
    dispatch: std::cell::RefCell<
        HashMap<crate::module::UnitId, std::sync::Arc<crate::semantic::call_graph::ClassHierarchy>>,
    >,
    correspondence: std::cell::RefCell<super::syntax::Correspondence>,
    candidates: std::cell::RefCell<HashMap<BodyId, ReuseCandidate>>,
    // Region stores never become disk or cross-revision replay candidates.
    // Their declaration environment and read graph remain live.
    region_only: bool,
    signatures: std::cell::RefCell<HashMap<SignatureKey, Rc<serde_json::Value>>>,
    dependencies: std::cell::RefCell<
        std::collections::HashMap<BodyId, Vec<crate::semantic::symbols::SymbolRead>>,
    >,
    typechecks: std::cell::Cell<usize>,
    reused: std::cell::Cell<usize>,
    seeded: std::cell::RefCell<std::collections::HashSet<BodyId>>,
    normalized: QueryTable<BodyId, usize>,
    assignment: QueryTable<BodyId, Vec<bool>>,
    borrows: QueryTable<BodyId, BorrowRecord>,
}

impl BodyQueries {
    /// The live declaration environments own invalidation. Retain immutable
    /// typed records, without the structural replay keys used by disk sessions.
    pub(crate) fn retain_typed_records(&self) {
        *self.expanded.borrow_mut() = HashMap::new();
        *self.checks.borrow_mut() = HashMap::new();
        *self.active_checks.borrow_mut() = HashSet::new();
        *self.candidates.borrow_mut() = HashMap::new();
        *self.signatures.borrow_mut() = HashMap::new();
        *self.dependencies.borrow_mut() = HashMap::new();
        self.tracking.borrow_mut().take();
        self.typed_sources.borrow_mut().clear();
        self.normalized.release_completed();
        self.assignment.release_completed();
        self.borrows.release_completed();
        *self.dispatch.borrow_mut() = HashMap::new();
    }
    pub(crate) fn with_query_context(mut self, context: &super::query::QueryContext) -> Self {
        self.typed.set_context(context);
        self.normalized.set_context(context);
        self.assignment.set_context(context);
        self.borrows.set_context(context);
        self
    }

    pub(crate) fn reuse_checks(
        &self,
        previous: &Self,
        correspondence: &super::syntax::Correspondence,
    ) {
        self.checks
            .borrow_mut()
            .clone_from(&previous.checks.borrow());
        self.correspondence.borrow_mut().spans = correspondence.spans.clone();
    }
    pub(crate) fn cached_check(
        &self,
        body: BodyId,
        kind: CheckKind,
        syntax: &serde_json::Value,
        input: impl Fn(&CheckInput) -> serde_json::Value,
    ) -> Result<Option<CheckValue>> {
        let checks = self.checks.borrow();
        let Some(record) = checks.get(&(body, kind)) else {
            return Ok(None);
        };
        if record.syntax.as_ref() != syntax
            || record
                .inputs
                .iter()
                .any(|(key, value)| input(key) != *value)
        {
            return Ok(None);
        }
        let value = self.remap_cached(&record.value)?;
        let updated = CheckRecord {
            syntax: record.syntax.clone(),
            inputs: record.inputs.clone(),
            value: value.clone(),
        };
        drop(checks);
        self.checks
            .borrow_mut()
            .insert((body, kind), Rc::new(updated));
        self.active_checks.borrow_mut().insert((body, kind));
        Ok(Some(value))
    }
    pub(crate) fn store_check(&self, body: BodyId, kind: CheckKind, record: CheckRecord) {
        self.checks
            .borrow_mut()
            .insert((body, kind), Rc::new(record));
        self.active_checks.borrow_mut().insert((body, kind));
    }

    pub(crate) fn finish_checks(&self) {
        let active = self.active_checks.borrow();
        self.checks
            .borrow_mut()
            .retain(|key, _| active.contains(key));
    }
    pub(crate) fn semantic_check_entries(&self) -> usize {
        self.checks.borrow().len()
    }

    pub(crate) fn disk_snapshot(&self) -> Result<BodySnapshot<Box<serde_json::value::RawValue>>> {
        let mut records = Vec::new();
        let mut typed = Vec::new();
        let mut copied = HashMap::new();
        for (id, _) in self.index.entries() {
            let Some(record) = self.typed.ready(&id) else {
                continue;
            };
            let slot = match copied.entry(*record) {
                std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let slot = records.len();
                    // The pack already owns the serialized record.
                    // Preserve it without constructing another typed tree just
                    // to serialize it again; restoration still decodes TypedBody.
                    records.push(
                        self.store
                            .read::<Box<serde_json::value::RawValue>>(*record)?,
                    );
                    *entry.insert(slot)
                }
            };
            typed.push((id, slot));
        }
        Ok(BodySnapshot {
            checks: self
                .active_checks
                .borrow()
                .iter()
                .filter_map(|key| self.checks.borrow().get(key).map(|r| (*key, (**r).clone())))
                .collect(),
            records,
            typed,
            dependencies: self
                .dependencies
                .borrow()
                .iter()
                .map(|(&body, reads)| (body, reads.clone()))
                .collect(),
            signatures: self
                .signatures
                .borrow()
                .iter()
                .map(|(key, value)| (key.clone(), (**value).clone()))
                .collect(),
        })
    }

    pub(crate) fn from_disk(
        snapshot: BodySnapshot,
        store: Rc<ArtifactStore>,
        index: Rc<BodyIndex>,
    ) -> Result<Self> {
        let mut seen = HashSet::new();
        for &(body, slot) in &snapshot.typed {
            anyhow::ensure!(index.owner(body).is_some(), "cached body has no owner");
            anyhow::ensure!(slot < snapshot.records.len(), "invalid cached body record");
            anyhow::ensure!(seen.insert(body), "duplicate cached body identity");
        }
        let queries = Self::new(store, index);
        for (key, record) in snapshot.checks {
            let mut input_keys = HashSet::new();
            anyhow::ensure!(
                record.inputs.iter().all(|(input, _)| {
                    input_keys.insert(input)
                        && !matches!(input, CheckInput::SignatureSymbol(SymbolRead::Dispatch(..)))
                }),
                "invalid or duplicate cached check dependency"
            );
            anyhow::ensure!(
                record.inputs.iter().all(|(input, _)| matches!(
                    (key.1, input),
                    (
                        CheckKind::Signature,
                        CheckInput::SignatureType(..) | CheckInput::SignatureSymbol(..)
                    ) | (
                        CheckKind::Concurrency,
                        CheckInput::Helper(..)
                            | CheckInput::Class(..)
                            | CheckInput::Method(..)
                            | CheckInput::Target
                    )
                )),
                "invalid signature check inputs"
            );
            anyhow::ensure!(
                matches!(
                    (key.1, &record.value),
                    (CheckKind::Signature, CheckValue::Signature(..))
                        | (CheckKind::Concurrency, CheckValue::Concurrency(..))
                ),
                "invalid cached check kind"
            );
            anyhow::ensure!(
                queries
                    .checks
                    .borrow_mut()
                    .insert(key, Rc::new(record))
                    .is_none(),
                "duplicate cached check"
            );
        }
        let records = snapshot
            .records
            .iter()
            .map(|body| queries.store.write(body))
            .collect::<Result<Vec<_>>>()?;
        for (body, slot) in snapshot.typed {
            queries.typed.seed(body, records[slot]);
        }
        for (body, reads) in snapshot.dependencies {
            anyhow::ensure!(
                queries
                    .dependencies
                    .borrow_mut()
                    .insert(body, reads)
                    .is_none(),
                "duplicate cached body dependencies"
            );
        }
        for (key, value) in snapshot.signatures {
            anyhow::ensure!(
                queries
                    .signatures
                    .borrow_mut()
                    .insert(key, Rc::new(value))
                    .is_none(),
                "duplicate cached signature"
            );
        }
        Ok(queries)
    }

    pub(crate) fn interface_dispatch_targets(
        &self,
        unit: crate::module::UnitId,
        inputs: std::collections::BTreeMap<
            crate::semantic::ids::FunctionId,
            Vec<crate::semantic::ids::FunctionId>,
        >,
    ) -> Result<
        std::collections::BTreeMap<
            crate::semantic::ids::FunctionId,
            Vec<crate::semantic::ids::FunctionId>,
        >,
    > {
        let tracking = self.tracking.borrow();
        let Some(tracking) = tracking.as_ref() else {
            return Ok(inputs);
        };
        tracking
            .syntax
            .borrow_mut()
            .capture_interface_dispatch(unit, &inputs)?;
        inputs
            .into_keys()
            .map(|id| {
                Ok((
                    id,
                    tracking
                        .syntax
                        .borrow()
                        .interface_dispatch_targets(unit, id)?,
                ))
            })
            .collect()
    }

    pub(crate) fn prepare_dispatch(
        &self,
        body: BodyId,
        hierarchy: &std::sync::Arc<crate::semantic::call_graph::ClassHierarchy>,
    ) -> Result<()> {
        let Some((unit, _)) = self.index.owner(body) else {
            return Ok(());
        };
        if self.dispatch.borrow().contains_key(&unit) {
            return Ok(());
        }
        if let Some(tracking) = self.tracking.borrow().as_ref() {
            super::dispatch::capture(&mut tracking.syntax.borrow_mut(), unit, hierarchy)?;
        }
        self.dispatch.borrow_mut().insert(unit, hierarchy.clone());
        Ok(())
    }
    fn dispatch_result(
        &self,
        unit: crate::module::UnitId,
        class: crate::semantic::ids::TypeId,
        method: &str,
    ) -> Vec<crate::semantic::ids::FunctionId> {
        if let Some(tracking) = self.tracking.borrow().as_ref() {
            return tracking
                .syntax
                .borrow()
                .dispatch_targets(unit, class, method)
                .expect("captured dispatch declarations");
        }
        self.dispatch.borrow()[&unit].dispatch_targets(&class.to_string(), method)
    }
    pub(crate) fn dispatch_targets(
        &self,
        body: BodyId,
        class: crate::semantic::ids::TypeId,
        method: &str,
    ) -> Vec<crate::semantic::ids::FunctionId> {
        self.reads
            .record(|| SymbolRead::Dispatch(class, method.to_owned()));
        let (unit, _) = self
            .index
            .owner(body)
            .expect("registered dispatch consumer");
        self.dispatch_result(unit, class, method)
    }

    #[cfg(test)]
    pub(crate) fn reuse_from(
        &self,
        previous: &Self,
        units: &std::collections::HashSet<crate::module::UnitId>,
    ) -> Result<()> {
        // Injected defaults can have several keys referencing one immutable
        // record. Preserve that sharing when compacting a revision's pack.
        let mut copied = std::collections::HashMap::new();
        for (id, unit) in self.index.entries() {
            if units.contains(&unit)
                && let Some(record) = previous.typed.ready(&id)
            {
                let target = match copied.entry(*record) {
                    std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        let body: TypedBody = previous.store.read(*record)?;
                        *entry.insert(self.store.write(&body)?)
                    }
                };
                if let Some(reads) = previous.dependencies.borrow().get(&id) {
                    self.dependencies.borrow_mut().insert(id, reads.clone());
                    for read in reads {
                        let key = (unit, read.clone());
                        if let Some(value) = previous.signatures.borrow().get(&key) {
                            self.signatures.borrow_mut().insert(key, Rc::clone(value));
                        }
                    }
                }
                self.typed.seed(id, target);
                self.seeded.borrow_mut().insert(id);
            }
        }
        Ok(())
    }

    pub(crate) fn signature_edge_count(&self) -> usize {
        self.dependencies.borrow().values().map(Vec::len).sum()
    }
    pub(crate) fn distinct_signature_count(&self) -> usize {
        self.signatures.borrow().len()
    }

    pub(crate) fn configure_tracking(
        &self,
        syntax: Rc<std::cell::RefCell<super::incremental::SyntaxQueries>>,
        owners: HashMap<BodyId, (std::path::PathBuf, String)>,
    ) {
        let mut units: HashMap<_, Vec<_>> = HashMap::new();
        for (&body, (path, owner)) in &owners {
            if let Some((unit, _)) = self.index.owner(body) {
                syntax.borrow_mut().register_body(unit, body, path, owner);
                units.entry(unit).or_default().push(body);
            }
        }
        *self.tracking.borrow_mut() = Some(BodyTracking {
            syntax,
            owners,
            units,
        });
    }

    pub(crate) fn remap_cached<V: serde::Serialize + serde::de::DeserializeOwned>(
        &self,
        value: &V,
    ) -> Result<V> {
        self.correspondence.borrow().remap(value)
    }

    pub(crate) fn lowering_dependencies(
        &self,
        unit: crate::module::UnitId,
    ) -> Vec<super::tracked::QueryNode> {
        use super::tracked::QueryNode;
        let tracking = self.tracking.borrow();
        let Some(tracking) = tracking.as_ref() else {
            return Vec::new();
        };
        let mut deps = Vec::new();
        if let Some(bodies) = tracking.units.get(&unit) {
            for &body in bodies {
                if self.normalized.is_ready(&body) {
                    deps.push(QueryNode::NormalizedBody(body));
                } else if self.typed.is_ready(&body) {
                    deps.push(QueryNode::TypedBody(body));
                } else if let Some((path, owner)) = tracking.owners.get(&body) {
                    deps.push(QueryNode::BodySyntax(path.clone(), owner.clone()));
                    deps.push(QueryNode::SyntaxSignature(path.clone(), owner.clone()));
                }
            }
        }
        deps.sort_by_cached_key(|node| format!("{node:?}"));
        deps
    }

    fn tracked_reads(
        &self,
        id: BodyId,
        symbols: &SymbolTable,
    ) -> Vec<(String, Rc<serde_json::Value>)> {
        let Some((unit, _)) = self.index.owner(id) else {
            return Vec::new();
        };
        let mut reads: Vec<_> = self
            .dependencies(id)
            .unwrap_or_default()
            .iter()
            .map(|read| {
                (
                    serde_json::to_string(read).expect("symbol dependency serializes"),
                    self.signature(unit, read, symbols),
                )
            })
            .collect();
        if let Some(value) = self.expanded.borrow().get(&id) {
            reads.push((format!("expanded_body:{id:?}"), Rc::clone(value)));
        }
        reads
    }

    pub(crate) fn capture_expanded(&self, id: BodyId, syntax: &impl serde::Serialize) {
        use sha2::{Digest, Sha256};
        if self.tracking.borrow().is_none() {
            return;
        }
        let value = super::syntax::semantic(syntax);
        let digest = Sha256::digest(serde_json::to_vec(&value).expect("expanded syntax"));
        let value = Rc::new(serde_json::json!(format!("{:x}", crate::hex::Hex(&digest))));
        let mut expanded = self.expanded.borrow_mut();
        expanded.insert(id, Rc::clone(&value));
        let mut pending = vec![id];
        while let Some(parent) = pending.pop() {
            for (_, child) in self.index.child_lambdas(parent) {
                expanded.insert(child, Rc::clone(&value));
                pending.push(child);
            }
        }
    }

    /// Copy syntax-stable candidate records, but do not publish a typed memo
    /// until the checker supplies the current frozen declaration scope.
    pub(crate) fn reuse_body_candidates(
        &self,
        previous: &Self,
        bodies: &HashSet<BodyId>,
        correspondence: &super::syntax::Correspondence,
    ) -> Result<()> {
        self.correspondence.borrow_mut().spans = correspondence.spans.clone();
        let coordinates_changed = correspondence.spans.iter().any(|(old, new)| old != new);
        if coordinates_changed && let Some(tracking) = self.tracking.borrow().as_ref() {
            tracking.syntax.borrow_mut().shift_coordinates();
        }
        let mut copied = HashMap::new();
        for &id in bodies {
            if self.typed.is_ready(&id) {
                continue;
            }
            let Some((unit, _)) = previous.index.owner(id) else {
                continue;
            };
            let Some(reads) = previous.dependencies(id) else {
                continue;
            };
            let Some(record) = previous.typed.ready(&id) else {
                continue;
            };
            let signatures: Option<Vec<_>> = reads
                .iter()
                .map(|read| {
                    previous
                        .signatures
                        .borrow()
                        .get(&(unit, read.clone()))
                        .cloned()
                        .map(|value| (read.clone(), value))
                })
                .collect();
            let Some(signatures) = signatures else {
                continue;
            };
            let target = match copied.entry(*record) {
                std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let target = if coordinates_changed {
                        let body: TypedBody = previous.store.read(*record)?;
                        self.store.write(&correspondence.remap(&body)?)?
                    } else {
                        self.store.copy_record(&previous.store, *record)?
                    };
                    *entry.insert(target)
                }
            };
            self.dependencies.borrow_mut().insert(id, reads);
            self.candidates.borrow_mut().insert(
                id,
                ReuseCandidate {
                    record: target,
                    signatures,
                },
            );
        }
        Ok(())
    }

    fn signature(
        &self,
        unit: crate::module::UnitId,
        read: &SymbolRead,
        symbols: &SymbolTable,
    ) -> Rc<serde_json::Value> {
        self.signatures
            .borrow_mut()
            .entry((unit, read.clone()))
            .or_insert_with(|| {
                Rc::new(match read {
                    SymbolRead::Dispatch(class, method) => {
                        serde_json::to_value(self.dispatch_result(unit, *class, method))
                            .expect("dispatch serialization")
                    }
                    _ => symbols.symbol_value(read),
                })
            })
            .clone()
    }

    /// The dependency check uses only recorded lookups. In particular a body
    /// edit of a callee changes no declaration read by its caller.
    pub(crate) fn validate_candidate(&self, id: BodyId, symbols: &SymbolTable) -> Result<()> {
        let mut pending = vec![id];
        let mut candidates = Vec::new();
        while let Some(body) = pending.pop() {
            let Some(candidate) = self.candidates.borrow_mut().remove(&body) else {
                // A missing artifact still demands the semantic query before
                // checking; publication below makes the deferred result available.
                if body == id
                    && let Some(tracking) = self.tracking.borrow().as_ref()
                    && let Some((path, owner)) = tracking.owners.get(&id)
                    && let Some((unit, _)) = self.index.owner(id)
                {
                    let reads = self.tracked_reads(id, symbols);
                    tracking
                        .syntax
                        .borrow_mut()
                        .validate_body(unit, id, path, owner, reads)?;
                }
                return Ok(());
            };
            let Some((unit, _)) = self.index.owner(body) else {
                return Ok(());
            };
            if self.tracking.borrow().is_none()
                && !candidate
                    .signatures
                    .iter()
                    .all(|(read, old)| *self.signature(unit, read, symbols) == **old)
            {
                return Ok(());
            }
            candidates.push((body, candidate.record));
            pending.extend(self.index.child_lambdas(body).map(|(_, child)| child));
        }
        if let Some(tracking) = self.tracking.borrow().as_ref() {
            for (body, _) in &candidates {
                let (unit, _) = self.index.owner(*body).expect("candidate owner");
                let reads = self.tracked_reads(*body, symbols);
                tracking.syntax.borrow_mut().capture_semantic(unit, reads)?;
            }
            let Some((path, owner)) = tracking.owners.get(&id) else {
                return Ok(());
            };
            let (unit, _) = self.index.owner(id).expect("candidate owner");
            let reads = self.tracked_reads(id, symbols);
            if !tracking
                .syntax
                .borrow_mut()
                .validate_body(unit, id, path, owner, reads)?
            {
                return Ok(());
            }
        }
        for (body, record) in candidates {
            self.typed.seed(body, record);
            self.seeded.borrow_mut().insert(body);
        }
        Ok(())
    }

    pub(crate) fn snapshot_dependencies(&self, id: BodyId, symbols: &SymbolTable) {
        // Nested lambdas are visited from a worklist in preorder so native
        // stack use does not grow with lambda nesting depth.
        let mut pending = vec![id];
        while let Some(id) = pending.pop() {
            if !self.snapshot_body_dependencies(id, symbols) {
                continue;
            }
            let start = pending.len();
            pending.extend(self.index.child_lambdas(id).map(|(_, child)| child));
            pending[start..].reverse();
        }
    }

    /// Snapshot one body's reads; false when the body is not indexed.
    fn snapshot_body_dependencies(&self, id: BodyId, symbols: &SymbolTable) -> bool {
        use super::ids::BodyOwner;
        let Some((unit, owner)) = self.index.owner(id) else {
            return false;
        };
        let owner_read = match owner {
            BodyOwner::Function(function) => Some(match function.owner_type() {
                Some(owner) => SymbolRead::Class(owner.name().to_string()),
                None => SymbolRead::Function(function.name().to_string()),
            }),
            BodyOwner::InterfaceDefault(function) => function
                .owner_type()
                .map(|owner| SymbolRead::Interface(owner.name().to_string())),
            BodyOwner::Constructor { owner, .. } => {
                Some(SymbolRead::Class(owner.name().to_string()))
            }
            BodyOwner::StaticInitializer(field) => {
                Some(SymbolRead::Class(field.owner.name().to_string()))
            }
            BodyOwner::Lambda { .. } => None,
        };
        let mut dependencies = self.dependencies.borrow_mut();
        let reads = dependencies.entry(id).or_default();
        if let Some(owner) = owner_read
            && !reads.contains(&owner)
        {
            reads.push(owner);
        }
        // Preserve the complete read inventory. Only materialize replay
        // signatures when a later query can actually consume the snapshot.
        if !self.region_only {
            for read in reads {
                self.signature(unit, read, symbols);
            }
        }
        true
    }

    pub(crate) fn publish_tracked(&self, id: BodyId, symbols: &SymbolTable) -> Result<()> {
        let tracking = self.tracking.borrow();
        let Some(tracking) = tracking.as_ref() else {
            return Ok(());
        };
        let mut pending = vec![id];
        let mut order = Vec::new();
        while let Some(body) = pending.pop() {
            order.push(body);
            pending.extend(self.index.child_lambdas(body).map(|(_, child)| child));
        }
        for body in order.into_iter().rev() {
            let Some((path, owner)) = tracking.owners.get(&body) else {
                continue;
            };
            let Some((unit, _)) = self.index.owner(body) else {
                continue;
            };
            let Some(record) = self.typed.ready(&body) else {
                continue;
            };
            self.typed_sources
                .borrow_mut()
                .insert((path.clone(), owner.clone()), body);
            let reads = self.tracked_reads(body, symbols);
            if tracking
                .syntax
                .borrow_mut()
                .validate_body(unit, body, path, owner, reads.clone())?
            {
                continue;
            }
            let result: TypedBody = self.store.read(*record)?;
            let result = canonical_typed_body(&result)?;
            let children = self
                .index
                .child_lambdas(body)
                .map(|(_, child)| child)
                .filter(|child| self.typed.is_ready(child))
                .collect();
            tracking
                .syntax
                .borrow_mut()
                .publish_body(unit, body, result, reads, children)?;
        }
        Ok(())
    }

    pub(crate) fn dependencies(
        &self,
        id: BodyId,
    ) -> Option<Vec<crate::semantic::symbols::SymbolRead>> {
        self.dependencies.borrow().get(&id).cloned()
    }

    fn mark_reused(&self, id: BodyId) {
        if self.seeded.borrow_mut().remove(&id) {
            self.reused.set(self.reused.get() + 1);
        }
    }
    pub(crate) fn source_body_changes(&self, unit: crate::module::UnitId) -> Vec<SourceOwner> {
        self.tracking
            .borrow()
            .as_ref()
            .map(|tracking| tracking.syntax.borrow().source_body_changes(unit))
            .unwrap_or_default()
    }
    pub(crate) fn source_owner_span(
        &self,
        unit: crate::module::UnitId,
        owner: &SourceOwner,
    ) -> Option<crate::diagnostics::Span> {
        self.tracking
            .borrow()
            .as_ref()
            .and_then(|tracking| tracking.syntax.borrow().source_owner_span(unit, owner))
    }
    pub(crate) fn effect_source_changes(
        &self,
        unit: crate::module::UnitId,
    ) -> Option<Vec<(SourceOwner, bool)>> {
        self.tracking
            .borrow()
            .as_ref()
            .and_then(|tracking| tracking.syntax.borrow().effect_source_changes(unit))
    }
    pub(crate) fn declarations_changed(&self, unit: crate::module::UnitId) -> bool {
        self.tracking
            .borrow()
            .as_ref()
            .is_some_and(|tracking| tracking.syntax.borrow().declarations_changed(unit))
    }
    pub(crate) fn changed_bodies_in(&self, unit: crate::module::UnitId) -> HashSet<BodyId> {
        self.tracking
            .borrow()
            .as_ref()
            .map(|tracking| tracking.syntax.borrow().changed_bodies_in(unit))
            .unwrap_or_default()
    }
    pub(crate) fn indirect_inputs(
        &self,
        id: BodyId,
    ) -> Result<crate::semantic::indirect_lock::IndirectInputs> {
        Ok(self.read(id)?.indirect_inputs())
    }
    pub(crate) fn typechecks(&self) -> usize {
        self.typechecks.get()
    }
    pub(crate) fn reused(&self) -> usize {
        self.reused.get()
    }
    pub(crate) fn index(&self) -> &BodyIndex {
        &self.index
    }
    #[cfg(test)]
    pub(crate) fn stats(&self) -> super::query::QueryStats {
        self.typed.stats()
    }

    pub(crate) fn region(store: Rc<ArtifactStore>, index: Rc<BodyIndex>) -> Self {
        Self {
            region_only: true,
            ..Self::new(store, index)
        }
    }

    pub(crate) fn new(store: Rc<ArtifactStore>, index: Rc<BodyIndex>) -> Self {
        {
            let context = super::query::QueryContext::default();
            Self {
                reads: Default::default(),
                expanded: Default::default(),
                checks: Default::default(),
                active_checks: Default::default(),
                missing_template: Default::default(),
                signature_checks: Default::default(),
                concurrency_checks: Default::default(),
                async_borrow_checks: Default::default(),
                store,
                index,
                typed: QueryTable::in_context("typed_body", &context),
                tracking: Default::default(),
                typed_sources: Default::default(),
                dispatch: Default::default(),
                correspondence: Default::default(),
                candidates: Default::default(),
                region_only: false,
                signatures: Default::default(),
                dependencies: Default::default(),
                typechecks: Default::default(),
                reused: Default::default(),
                seeded: Default::default(),
                normalized: QueryTable::in_context("normalized_body", &context),
                assignment: QueryTable::in_context("definite_assignment", &context),
                borrows: QueryTable::in_context("async_borrow_report", &context),
            }
        }
    }

    pub(crate) fn derived<V: serde::Serialize + serde::de::DeserializeOwned>(
        &self,
        id: BodyId,
        node: super::tracked::QueryNode,
        extra: Option<Vec<super::tracked::QueryNode>>,
        compute: impl FnOnce() -> Result<V>,
    ) -> Result<V> {
        self.derived_with(id, node, extra, compute, false)
    }

    /// `projection` marks a value cheaply copied from the current checked body,
    /// whose spans reused-body relocation already updated. A valid memo then
    /// only records the dependency; its wire is never presented, so shifted
    /// unchanged bodies need no presentation refresh.
    fn derived_with<V: serde::Serialize + serde::de::DeserializeOwned>(
        &self,
        id: BodyId,
        node: super::tracked::QueryNode,
        extra: Option<Vec<super::tracked::QueryNode>>,
        compute: impl FnOnce() -> Result<V>,
        projection: bool,
    ) -> Result<V> {
        use super::tracked::QueryNode;
        let tracking = self.tracking.borrow().as_ref().and_then(|tracking| {
            tracking
                .owners
                .get(&id)
                .map(|(path, owner)| (Rc::clone(&tracking.syntax), path.clone(), owner.clone()))
        });
        let Some((syntax, path, owner)) = tracking else {
            return compute();
        };
        // A default injected from another unit reuses that unit's check, so
        // only its source body has a typed memo in the syntax queries.
        let deps = extra.unwrap_or_else(|| {
            let typed = if self.typed.is_ready(&id) {
                id
            } else {
                // Reconciliation can split shared syntax identities. The
                // declaring syntax owner still identifies the completed check.
                self.typed_sources
                    .borrow()
                    .get(&(path.clone(), owner))
                    .copied()
                    .unwrap_or_else(|| self.index.source_body(id))
            };
            let mut deps = vec![QueryNode::TypedBody(typed)];
            // Direct effects and borrow reports inspect checked body syntax,
            // expression types and reference modes, not import lists. Resolved
            // references are a projection of those same checked facts. Resolution
            // changes invalidate those facts through the typed body's reads;
            // its syntax revision also covers nested bodies and syntax-only edits.
            if !matches!(
                node,
                QueryNode::DirectEffects(_)
                    | QueryNode::AsyncBorrowReport(_)
                    | QueryNode::ResolvedReferences(_)
            ) {
                deps.push(QueryNode::SyntaxImports(path));
            }
            deps
        });
        let cached = syntax
            .borrow_mut()
            .validate_derived_typed::<V>(node.clone(), deps.clone())?;
        if let Some(value) = cached {
            if projection {
                return compute();
            }
            use super::incremental::DerivedCoordinates;
            let result = match syntax.borrow().derived_coordinates(&node) {
                DerivedCoordinates::Current => return Ok(value),
                DerivedCoordinates::Previous => self.correspondence.borrow().remap(&value)?,
                DerivedCoordinates::Stale => compute()?,
            };
            syntax.borrow_mut().refresh_derived(node, &result)?;
            return Ok(result);
        }
        let result = compute()?;
        let wire = &result;
        syntax.borrow_mut().publish_derived(node, wire, deps)?;
        Ok(result)
    }

    pub(crate) fn resolved_references(
        &self,
        id: BodyId,
        facts: &crate::semantic::analysis_symbols::Facts,
    ) -> Result<crate::semantic::analysis_symbols::Facts> {
        self.derived_with(
            id,
            super::tracked::QueryNode::ResolvedReferences(id),
            None,
            || Ok(facts.clone()),
            true,
        )
    }

    pub(crate) fn definite_assignment_in_scope(
        &self,
        id: BodyId,
        symbols: &SymbolTable,
        compute: impl FnOnce() -> Vec<bool>,
    ) -> Result<std::sync::Arc<Vec<bool>>> {
        use super::tracked::QueryNode;
        let info = self.tracking.borrow().as_ref().and_then(|tracking| {
            tracking
                .owners
                .get(&id)
                .map(|(path, owner)| (Rc::clone(&tracking.syntax), path.clone(), owner.clone()))
        });
        let Some((syntax, path, owner)) = info else {
            return self.definite_assignment(id, compute);
        };
        let Some((unit, owner_id)) = self.index.owner(id) else {
            return self.definite_assignment(id, compute);
        };
        let mut reads = self.reads.current();
        if let super::ids::BodyOwner::Constructor { owner, .. } = owner_id {
            let key = SymbolRead::Class(owner.name().to_string());
            if !reads.contains(&key) {
                reads.push(key);
            }
        }
        let mut deps = vec![
            QueryNode::BodySyntax(path.clone(), owner.clone()),
            QueryNode::SyntaxSignature(path, owner),
        ];
        let values = reads
            .iter()
            .map(|read| {
                let key = serde_json::to_string(read).expect("symbol read serializes");
                deps.push(QueryNode::SemanticSignature(unit, key.clone()));
                (key, self.signature(unit, read, symbols))
            })
            .collect();
        syntax.borrow_mut().capture_semantic(unit, values)?;
        self.assignment.query(id, || {
            self.derived(id, QueryNode::DefiniteAssignment(id), Some(deps), || {
                Ok(compute())
            })
        })
    }

    /// Constructor flow depends on the current body's checked expression types.
    /// It runs inside typed_body, before that result is published, so querying
    /// typed_body here would introduce a dependency cycle.
    pub(crate) fn definite_assignment(
        &self,
        id: BodyId,
        compute: impl FnOnce() -> Vec<bool>,
    ) -> Result<std::sync::Arc<Vec<bool>>> {
        self.assignment.query(id, || Ok(compute()))
    }

    pub(crate) fn async_borrow_report(
        &self,
        id: BodyId,
        compute: impl FnOnce() -> crate::semantic::async_borrows::BorrowReport,
    ) -> Result<crate::semantic::async_borrows::BorrowReport> {
        let mut fresh = None;
        let record = self.borrows.query(id, || {
            let report = self.derived(
                id,
                super::tracked::QueryNode::AsyncBorrowReport(id),
                None,
                || {
                    // Count actual checker execution, not cache validation/restoration.
                    self.async_borrow_checks
                        .set(self.async_borrow_checks.get() + 1);
                    Ok(compute())
                },
            )?;
            let record = self.store.write(&report)?;
            fresh = Some(report);
            Ok(BorrowRecord(std::sync::Mutex::new(BorrowStorage::Stored(
                record,
            ))))
        })?;
        match fresh {
            Some(report) => Ok(report),
            None => record.materialize(&self.store),
        }
    }

    pub(crate) fn check_async_borrows(
        &self,
        program: &Program,
        types: &IdMap<crate::parser::ast::ExprId, crate::parser::ast::Type>,
        modes: &IdMap<crate::parser::ast::ExprId, crate::semantic::async_borrows::ReferenceArgMode>,
        calls: &crate::semantic::intrinsics::BuiltinCalls,
    ) -> Result<Vec<crate::diagnostics::Diagnostic>> {
        use crate::semantic::async_borrows::{self, BorrowRoot};
        // Incremental validation owns revision-local observation state. Keep its
        // existing demand-driven path; cold independent reports use immutable
        // checked facts and publish artifact offsets only after joining.
        if self.tracking.borrow().is_none() && super::parallel::workers() > 1 {
            let mut outputs = Vec::new();
            let mut pending = Vec::new();
            let mut seen = HashSet::new();
            for job in async_borrows::jobs(program, modes) {
                let id = match job.root() {
                    BorrowRoot::Block(id) => id,
                    BorrowRoot::Initializer(expr) => self
                        .initializer(expr)
                        .ok_or_else(|| anyhow::anyhow!("missing initializer identity: {expr:?}"))?,
                };
                // Repeated contextual defaults have the same query identity;
                // diagnostic aggregation already keeps only their first site.
                if !seen.insert(id) {
                    continue;
                }
                let index = outputs.len();
                if self.borrows.is_ready(&id) {
                    outputs.push(Some(
                        self.async_borrow_report(id, || unreachable!("cached borrow report"))?,
                    ));
                } else {
                    outputs.push(None);
                    pending.push((index, id, job));
                }
            }
            let borrows = &self.borrows;
            let before = borrows.stats().computations;
            let reports = super::parallel::map(pending, |(index, id, job)| {
                let report = borrows.query(id, || {
                    Ok(BorrowRecord(std::sync::Mutex::new(BorrowStorage::Fresh(
                        job.check(types, modes, calls),
                    ))))
                });
                (index, report)
            });
            self.async_borrow_checks
                .set(self.async_borrow_checks.get() + borrows.stats().computations - before);
            for (index, report) in reports {
                outputs[index] = Some(report?.materialize(&self.store)?);
            }
            let reports = outputs
                .into_iter()
                .flat_map(|report| report.expect("joined borrow report"))
                .collect();
            return Ok(async_borrows::collect_reports(reports));
        }
        async_borrows::check_with(program, types, modes, calls, |root, compute| {
            let id = match root {
                BorrowRoot::Block(id) => id,
                BorrowRoot::Initializer(expr) => self
                    .initializer(expr)
                    .ok_or_else(|| anyhow::anyhow!("missing initializer identity: {expr:?}"))?,
            };
            self.async_borrow_report(id, compute)
        })
    }

    pub(crate) fn evaluate(
        &self,
        id: BodyId,
        compute: impl FnOnce() -> Result<TypedBody>,
    ) -> Result<TypedBody> {
        crate::compiler_stack::run_ready(self.evaluate_async(id, async { compute() }))
    }

    pub(crate) async fn evaluate_async(
        &self,
        id: BodyId,
        compute: impl std::future::Future<Output = Result<TypedBody>>,
    ) -> Result<TypedBody> {
        self.mark_reused(id);
        let mut fresh = None;
        let artifact = self
            .typed
            .query_async(id, async {
                self.typechecks.set(self.typechecks.get() + 1);
                let reads = self.reads.begin();
                let value = compute.await?;
                self.dependencies.borrow_mut().insert(id, reads.finish());
                let artifact = self.store.write(&value)?;
                fresh = Some(value);
                Ok(artifact)
            })
            .await?;
        match fresh {
            Some(value) => Ok(value),
            None => self.store.read(*artifact),
        }
    }

    /// Whether `id`'s typed body has been evaluated in this session.
    pub(crate) fn is_typed(&self, id: BodyId) -> bool {
        self.typed.is_ready(&id)
    }

    pub(crate) fn read(&self, id: BodyId) -> Result<TypedBody> {
        let record = self.typed_record(id)?;
        self.store.read(*record)
    }

    pub(crate) fn read_small(&self, id: BodyId) -> Result<TypedBody> {
        self.store.read_small(*self.typed_record(id)?)
    }

    /// The declaration environment and this body's syntax are unchanged. Only
    /// a dependency summary is being evaluated in a candidate checking region.
    pub(crate) fn inherit_typed_body(&self, previous: &TypedBody, id: BodyId) -> Result<()> {
        let record = self.store.write(previous)?;
        self.typed.seed(id, record);
        self.seeded.borrow_mut().insert(id);
        Ok(())
    }

    fn typed_record(&self, id: BodyId) -> Result<std::sync::Arc<usize>> {
        self.mark_reused(id);
        self.typed.query(id, || {
            // An injected non-generic default uses the canonical interface's
            // checked body. Concrete generic instances already have own keys.
            let source = self.index.source_body(id);
            anyhow::ensure!(source != id, "typed body requested before checking: {id:?}");
            Ok(*self.typed_record(source)?)
        })
    }

    /// A root body's normalized syntax. Its lambdas are stored as their own
    /// records keyed by contextual `BodyId`, so each lambda body is normalized
    /// and serialized once; the returned tree has them reattached.
    fn normalized_body(
        &self,
        id: BodyId,
        imports: &StdCollectionImports,
        walk_only: &StdCollectionImports,
        source: impl FnOnce() -> NormalizedBody,
    ) -> Result<NormalizedBody> {
        let mut fresh = None;
        let record = self.normalized.query(id, || {
            self.typed_record(id)?;
            let (body, lambdas) = self.derived(
                id,
                super::tracked::QueryNode::NormalizedBody(id),
                None,
                || {
                    let mut body = source();
                    let target = if matches!(
                        body,
                        NormalizedBody::Function(_) | NormalizedBody::Method(_)
                    ) {
                        imports
                    } else {
                        walk_only
                    };
                    target.install_split(LambdaSplit::detach(Rc::clone(&self.index), id));
                    body.walk(imports, walk_only);
                    let lambdas = target.take_split().expect("installed split").finish()?;
                    Ok((body, lambdas))
                },
            )?;
            let mut resident = std::collections::HashMap::with_capacity(lambdas.len());
            for (lambda, lambda_body) in lambdas {
                let record = self.derived(
                    lambda,
                    super::tracked::QueryNode::NormalizedBody(lambda),
                    None,
                    || Ok(NormalizedBody::Lambda(lambda_body)),
                )?;
                self.normalized
                    .query(lambda, || self.store.write(&record))?;
                let NormalizedBody::Lambda(lambda_body) = record else {
                    unreachable!()
                };
                resident.insert(lambda, lambda_body);
            }
            let record = self.store.write(&body)?;
            fresh = Some((body, resident));
            Ok(record)
        })?;
        let (mut body, resident) = match fresh {
            Some(fresh) => fresh,
            None => (self.store.read(*record)?, self.stored_lambdas(id)?),
        };
        if resident.is_empty() {
            return Ok(body);
        }
        walk_only.install_split(LambdaSplit::attach(Rc::clone(&self.index), id, resident));
        body.walk(walk_only, walk_only);
        walk_only.take_split().expect("installed split").finish()?;
        Ok(body)
    }

    /// Every stored lambda record beneath `root`, read once each.
    fn stored_lambdas(
        &self,
        root: BodyId,
    ) -> Result<std::collections::HashMap<BodyId, LambdaBody>> {
        let mut bodies = std::collections::HashMap::new();
        let mut stack = vec![root];
        while let Some(parent) = stack.pop() {
            for (_, lambda) in self.index.child_lambdas(parent) {
                if !self.normalized.is_ready(&lambda) {
                    continue;
                }
                let record = self.normalized.query(lambda, || {
                    anyhow::bail!("normalized lambda evicted: {lambda:?}")
                })?;
                let NormalizedBody::Lambda(body) = self.store.read(*record)? else {
                    anyhow::bail!("lambda body kind mismatch")
                };
                bodies.insert(lambda, body);
                stack.push(lambda);
            }
        }
        Ok(bodies)
    }

    /// Assemble declaration input from memoized body transformations. Imports
    /// are indexed once per unit. This preserves the established normalization
    /// boundary: constructors/static expressions/default templates are unchanged.
    pub(crate) fn normalized_program(&self, program: &Program) -> Result<Program> {
        use super::normalize::*;
        let imports = std_collection_imports(program);
        let walk_only = StdCollectionImports::walk_only();
        let mut items = Vec::with_capacity(program.items.len());
        for item in &program.items {
            items.push(match item {
                Item::Effect(e) => Item::Effect(e.clone()),
                Item::Function(function) => {
                    let body =
                        self.normalized_body(function.body.id, &imports, &walk_only, || {
                            NormalizedBody::Function(Box::new(function.clone()))
                        })?;
                    let NormalizedBody::Function(function) = body else {
                        anyhow::bail!("function body kind mismatch")
                    };
                    Item::Function(*function)
                }
                Item::Class(class) => {
                    let mut class = class.clone();
                    for field in &mut class.fields {
                        normalize_std_collection_type(&mut field.ty, &imports);
                    }
                    class.methods = class
                        .methods
                        .into_iter()
                        .map(|method| {
                            let body =
                                self.normalized_body(method.body.id, &imports, &walk_only, || {
                                    NormalizedBody::Method(method)
                                })?;
                            let NormalizedBody::Method(method) = body else {
                                anyhow::bail!("method body kind mismatch")
                            };
                            Ok(method)
                        })
                        .collect::<Result<_>>()?;
                    class.constructors = class
                        .constructors
                        .into_iter()
                        .map(|constructor| {
                            let body = self.normalized_body(
                                constructor.body.id,
                                &imports,
                                &walk_only,
                                || NormalizedBody::Constructor(constructor),
                            )?;
                            let NormalizedBody::Constructor(constructor) = body else {
                                anyhow::bail!("constructor body kind mismatch")
                            };
                            Ok(constructor)
                        })
                        .collect::<Result<_>>()?;
                    class.fields = class
                        .fields
                        .into_iter()
                        .map(|field| {
                            let Some(id) = field
                                .initializer
                                .as_ref()
                                .filter(|_| field.is_static())
                                .and_then(|expr| self.initializer(expr.id()))
                            else {
                                return Ok(field);
                            };
                            let body = self.normalized_body(id, &imports, &walk_only, || {
                                NormalizedBody::Static(field)
                            })?;
                            let NormalizedBody::Static(field) = body else {
                                anyhow::bail!("static body kind mismatch")
                            };
                            Ok(field)
                        })
                        .collect::<Result<_>>()?;
                    Item::Class(class)
                }
                Item::Enum(_) | Item::Interface(_) => {
                    let mut item = item.clone();
                    normalize_std_collection_item(&mut item, &imports);
                    item
                }
            });
        }
        Ok(Program {
            interaction_syntax: program.interaction_syntax,
            instantiation_types: program.instantiation_types.clone(),
            type_uses: program.type_uses.clone(),
            module: program.module.clone(),
            imports: program.imports.clone(),
            items,
        })
    }

    pub(crate) fn initializer(&self, expr: crate::parser::ast::ExprId) -> Option<BodyId> {
        self.index.initializer_body(expr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::module::{UnitId, artifacts::UnitArtifacts};
    use crate::parser::{
        ast::*,
        iter::{AstEvent, AstWalk},
    };
    use crate::semantic::TypeChecker;

    fn prepare(source: &str, desugar: bool) -> (Program, Rc<BodyQueries>, TypeChecker) {
        let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
        let (mut program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{errors:?}\n{source}");
        let mut index = BodyIndex::default();
        index.register_program(&program);
        if desugar {
            let output = crate::desugar::DesugarPass::run(&mut program, &mut []);
            assert!(output.diagnostics.is_empty(), "{:?}", output.diagnostics);
        }
        index.register_unit(&mut program, UnitId::ENTRY);
        let artifacts = UnitArtifacts::new().unwrap();
        let queries = Rc::new(BodyQueries::new(
            Rc::clone(&artifacts.store),
            Rc::new(index),
        ));
        let mut checker = TypeChecker::new();
        checker.set_body_queries(Rc::clone(&queries));
        checker.check_program(&program);
        checker.finish_body_queries().unwrap();
        assert!(checker.errors.is_empty(), "{:?}", checker.errors);
        (program, queries, checker)
    }

    #[test]
    fn parallel_borrow_queries_match_serial_diagnostics_and_linear_counts() {
        for size in [4, 16, 64] {
            let mut source = String::from("fn read(x: &i64) -> i64 { return x; }");
            for index in 0..size {
                source.push_str(&format!(
                    "fn root{index}() {{ let x = {index}; let _task = spawn read(&x); }}"
                ));
            }
            let mut expected = None;
            for workers in [1, 2, 4] {
                super::super::parallel::with_workers(workers, || {
                    let (program, queries, checker) = prepare(&source, false);
                    for _ in 0..2 {
                        let errors = queries
                            .check_async_borrows(
                                &program,
                                &checker.expr_types,
                                &checker.reference_arg_modes,
                                &checker.builtin_calls,
                            )
                            .unwrap();
                        let wire = serde_json::to_value(&errors).unwrap();
                        if let Some(expected) = &expected {
                            assert_eq!(&wire, expected);
                        } else {
                            expected = Some(wire);
                        }
                        assert_eq!(errors.len(), size);
                    }
                    assert_eq!(queries.async_borrow_checks.get(), size);
                    assert_eq!(queries.borrows.stats().computations, size);
                    assert_eq!(queries.borrows.stats().hits, size);
                });
            }
        }
    }

    #[test]
    fn disk_body_snapshot_preserves_shared_records_and_dependencies() {
        let (_, queries, _) = prepare(
            "interface I { fn value(self) -> i64 { return 7; } } class A implements I {} class B implements I {} fn main() {}",
            true,
        );
        let ids: Vec<_> = queries.index.entries().map(|(id, _)| id).collect();
        for &id in &ids {
            queries.typed_record(id).unwrap();
        }
        let read = SymbolRead::Function("snapshot_dependency".into());
        let signature = Rc::new(serde_json::json!({"return_type": "i64"}));
        for &id in &ids {
            queries
                .dependencies
                .borrow_mut()
                .insert(id, vec![read.clone()]);
            let (unit, _) = queries.index.owner(id).unwrap();
            queries
                .signatures
                .borrow_mut()
                .insert((unit, read.clone()), Rc::clone(&signature));
        }
        let snapshot = queries.disk_snapshot().unwrap();
        assert!(snapshot.records.len() < snapshot.typed.len());
        let record_count = snapshot.records.len();
        let bytes = serde_json::to_vec(&snapshot).unwrap();
        let index = serde_json::from_slice(&serde_json::to_vec(&*queries.index).unwrap()).unwrap();
        let artifacts = UnitArtifacts::new().unwrap();
        let store = Rc::clone(&artifacts.store);
        let restored = BodyQueries::from_disk(
            serde_json::from_slice(&bytes).unwrap(),
            store,
            Rc::new(index),
        )
        .unwrap();
        assert_eq!(restored.signature_edge_count(), ids.len());
        assert_eq!(
            restored.distinct_signature_count(),
            queries.distinct_signature_count()
        );
        assert_eq!(*restored.signatures.borrow(), *queries.signatures.borrow());
        assert_eq!(
            *restored.dependencies.borrow(),
            *queries.dependencies.borrow()
        );
        assert!(restored.tracking.borrow().is_none());
        assert_eq!(restored.stats().computations, 0);
        assert_eq!(
            restored.disk_snapshot().unwrap().records.len(),
            record_count
        );
        for id in ids {
            let before: TypedBody = queries
                .store
                .read(*queries.typed_record(id).unwrap())
                .unwrap();
            let after: TypedBody = restored
                .store
                .read(*restored.typed_record(id).unwrap())
                .unwrap();
            assert_eq!(
                canonical_typed_body(&before).unwrap(),
                canonical_typed_body(&after).unwrap()
            );
            assert_eq!(restored.dependencies(id), Some(vec![read.clone()]));
        }
        let mut invalid: BodySnapshot = serde_json::from_slice(&bytes).unwrap();
        invalid.typed[0].1 = invalid.records.len();
        assert!(
            BodyQueries::from_disk(
                invalid,
                Rc::clone(&restored.store),
                Rc::clone(&restored.index)
            )
            .is_err()
        );
        let mut duplicate: BodySnapshot = serde_json::from_slice(&bytes).unwrap();
        duplicate.typed.push(duplicate.typed[0]);
        assert!(
            BodyQueries::from_disk(
                duplicate,
                Rc::clone(&restored.store),
                Rc::clone(&restored.index)
            )
            .is_err()
        );
    }

    fn roots(program: &Program) -> Vec<AstEvent<'_>> {
        let mut roots = Vec::new();
        for item in &program.items {
            match item {
                Item::Effect(_) => {}
                Item::Function(function) => roots.push(AstEvent::Block(&function.body)),
                Item::Class(class) => {
                    roots.extend(
                        class
                            .methods
                            .iter()
                            .map(|method| AstEvent::Block(&method.body)),
                    );
                    roots.extend(
                        class
                            .constructors
                            .iter()
                            .map(|constructor| AstEvent::Block(&constructor.body)),
                    );
                    roots.extend(
                        class
                            .fields
                            .iter()
                            .filter_map(|field| field.initializer.as_ref().map(AstEvent::Expr)),
                    );
                }
                Item::Interface(interface) => roots.extend(
                    interface
                        .methods
                        .iter()
                        .filter_map(|method| method.default_body.as_ref().map(AstEvent::Block)),
                ),
                Item::Enum(_) => {}
            }
        }
        roots
    }

    fn identities(program: &Program) -> (Vec<BodyId>, Vec<ExprId>) {
        let mut blocks = Vec::new();
        let mut expressions = Vec::new();
        for event in roots(program).into_iter().flat_map(AstWalk::new) {
            match event {
                AstEvent::Block(block) => blocks.push(block.id),
                AstEvent::Expr(expr) => expressions.push(expr.id()),
                _ => {}
            }
        }
        (blocks, expressions)
    }

    fn assert_repeated_normalization(program: &Program, queries: &BodyQueries, count: usize) {
        let expected = super::super::normalize::normalize_std_collection_program(program);
        let expected = serde_json::to_value(expected).unwrap();
        for iteration in 0..4 {
            let normalized = queries.normalized_program(program).unwrap();
            assert_eq!(identities(&normalized), identities(program));
            assert_eq!(serde_json::to_value(normalized).unwrap(), expected);
            assert_eq!(queries.normalized.stats().computations, count);
            assert_eq!(queries.normalized.stats().calls, count * (iteration + 1));
            assert_eq!(queries.normalized.stats().hits, count * iteration);
        }
    }

    #[test]
    fn body_candidates_validate_only_signatures_actually_read() {
        for count in [4, 16, 64] {
            let source = format!(
                "fn target() -> i64 {{ return 1; }} fn caller() -> i64 {{ return target(); }} {}",
                (0..count)
                    .map(|i| format!("fn other_{i}() -> i64 {{ return {i}; }}"))
                    .collect::<String>()
            );
            let (mut program, previous, _) = prepare(&source, false);
            let ids: HashSet<_> = previous.index.entries().map(|(id, _)| id).collect();
            let Item::Function(target) = &mut program.items[0] else {
                panic!()
            };
            target.return_type = Type::Bool;
            let target_id = target.body.id;
            let artifacts = UnitArtifacts::new().unwrap();
            let next = Rc::new(BodyQueries::new(
                Rc::clone(&artifacts.store),
                Rc::clone(&previous.index),
            ));
            next.reuse_body_candidates(&previous, &ids, &Default::default())
                .unwrap();
            let mut checker = TypeChecker::new();
            checker.set_body_queries(Rc::clone(&next));
            checker.check_program(&program);
            checker.finish_body_queries().unwrap();
            assert!(!checker.errors.is_empty());
            assert_eq!(
                next.typechecks(),
                2,
                "only changed owner and its actual caller"
            );
            assert_eq!(next.reused(), count);
            println!(
                "typed signature unrelated={count} edges={} distinct_signatures={} typechecks={} reused={} aggregate_typechecks={}",
                next.signature_edge_count(),
                next.distinct_signature_count(),
                next.typechecks(),
                next.reused(),
                count + 2
            );
            assert!(
                next.dependencies(target_id)
                    .unwrap()
                    .contains(&SymbolRead::Function("target".into()))
            );
            // Every unique lookup signature is normalized only once, despite
            // repeated consumers. There is no all-declarations scan per body.
            assert!(next.signatures.borrow().len() < (count + 2) * 5);
        }
    }

    #[test]
    fn method_owner_body_reuse_tracks_intermediate_override_after_warm_lookup() {
        let (mut program, previous, _) = prepare(
            "open class Base { pub open fn m(self) -> i64 { return 1; } } \
             open class Mid extends Base { pub fn n(self) -> i64 { return 2; } } class Leaf extends Mid {} \
             fn first(x: Leaf) -> i64 { return x.m(); } \
             fn second(x: Leaf) -> i64 { return x.m(); } fn unrelated() {}",
            false,
        );
        let Item::Class(mid) = &mut program.items[1] else {
            panic!()
        };
        mid.methods[0].name = "m".into();
        mid.methods[0]
            .modifiers
            .insert(crate::parser::ast::Modifiers::OVERRIDE);
        let ids: HashSet<_> = previous.index.entries().map(|(id, _)| id).collect();
        let artifacts = UnitArtifacts::new().unwrap();
        let next = Rc::new(BodyQueries::new(
            Rc::clone(&artifacts.store),
            Rc::clone(&previous.index),
        ));
        next.reuse_body_candidates(&previous, &ids, &Default::default())
            .unwrap();
        let mut checker = TypeChecker::new();
        checker.set_body_queries(Rc::clone(&next));
        checker.check_program(&program);
        checker.finish_body_queries().unwrap();
        assert!(checker.errors.is_empty(), "{:?}", checker.errors);
        for item in &program.items {
            if let Item::Function(f) = item
                && matches!(f.name.as_str(), "first" | "second")
            {
                assert!(
                    next.dependencies(f.body.id)
                        .unwrap()
                        .contains(&SymbolRead::MethodOwner("Leaf".into(), "m".into()))
                );
                assert!(
                    checker.checked_bodies.contains(&f.body.id),
                    "{} was incorrectly reused",
                    f.name
                );
            }
        }
    }

    #[test]
    fn body_only_change_reuses_caller_and_unrelated_bodies() {
        let (program, previous, _) = prepare(
            "fn target() -> i64 { return 1; } fn caller() -> i64 { return target(); } fn unrelated() {}",
            false,
        );
        let Item::Function(target) = &program.items[0] else {
            panic!()
        };
        let ids: HashSet<_> = previous
            .index
            .entries()
            .map(|(id, _)| id)
            .filter(|id| *id != target.body.id)
            .collect();
        let artifacts = UnitArtifacts::new().unwrap();
        let next = Rc::new(BodyQueries::new(
            Rc::clone(&artifacts.store),
            Rc::clone(&previous.index),
        ));
        next.reuse_body_candidates(&previous, &ids, &Default::default())
            .unwrap();
        let mut checker = TypeChecker::new();
        checker.set_body_queries(Rc::clone(&next));
        checker.check_program(&program);
        checker.finish_body_queries().unwrap();
        assert!(checker.errors.is_empty());
        assert_eq!(next.typechecks(), 1);
        assert_eq!(next.reused(), 2);
    }

    #[test]
    fn borrowed_task_queries_ignore_unrelated_roots() {
        for count in [1, 32, 128] {
            let mut source = String::from(
                "fn read(x: &i64) -> i64 { return x; } fn main() { let x = 1; let _t = spawn read(&x); }",
            );
            for index in 0..count {
                source.push_str(&format!("fn idle{index}() -> i64 {{ return {index}; }}"));
            }
            let (program, queries, checker) = prepare(&source, false);
            for _ in 0..2 {
                let errors = queries
                    .check_async_borrows(
                        &program,
                        &checker.expr_types,
                        &checker.reference_arg_modes,
                        &checker.builtin_calls,
                    )
                    .unwrap();
                assert_eq!(errors.len(), 1, "{errors:?}");
                assert_eq!(errors[0].code, crate::diagnostics::ErrorCode::E1708);
            }
            assert_eq!(queries.borrows.stats().computations, 1, "roots={count}");
            assert_eq!(queries.borrows.stats().hits, 1, "roots={count}");
        }
    }

    #[test]
    fn body_analysis_queries_reuse_results_and_preserve_diagnostics() {
        let (program, queries, checker) = prepare(
            "fn read(x: &i64) -> i64 { return x; } fn main() { let x = 1; let _t = spawn read(&x); }",
            false,
        );
        let expected = crate::semantic::async_borrows::check(
            &program,
            &checker.expr_types,
            &checker.reference_arg_modes,
            &checker.builtin_calls,
        );
        assert!(!expected.is_empty());
        for _ in 0..4 {
            let actual = queries
                .check_async_borrows(
                    &program,
                    &checker.expr_types,
                    &checker.reference_arg_modes,
                    &checker.builtin_calls,
                )
                .unwrap();
            assert_eq!(
                serde_json::to_value(actual).unwrap(),
                serde_json::to_value(&expected).unwrap()
            );
        }
        assert_eq!(queries.borrows.stats().computations, 1);
        assert_eq!(queries.borrows.stats().hits, 3);
        let (program, queries, _) = prepare(
            "class C { value: i64; pub init(self) { self.value = 42; } }",
            false,
        );
        let Item::Class(class) = &program.items[0] else {
            panic!()
        };
        let result = queries
            .definite_assignment(class.constructors[0].body.id, || panic!("recomputed flow"))
            .unwrap();
        // One own field, then the base-exit, violation and before-base-init flags.
        assert_eq!(*result, [false; 4]);
        assert_eq!(queries.assignment.stats().computations, 1);
        assert_eq!(queries.assignment.stats().hits, 1);
    }

    /// Spec 9.3: typed_body is acyclic by design. An evaluation that re-enters
    /// its own key is an ICE naming the key chain, never a hang, and the failed
    /// keys stay failed so a repeated request cannot turn them into a success.
    #[test]
    fn self_dependent_body_query_is_an_ice_not_a_hang() {
        let tokens = crate::lexer::Lexer::new("fn f() {} fn g() {}")
            .tokenize()
            .unwrap();
        let (mut program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let mut index = BodyIndex::default();
        index.register_program(&program);
        index.register_unit(&mut program, UnitId::ENTRY);
        let artifacts = UnitArtifacts::new().unwrap();
        let queries = BodyQueries::new(Rc::clone(&artifacts.store), Rc::new(index));
        let Item::Function(f) = &program.items[0] else {
            panic!()
        };
        let Item::Function(g) = &program.items[1] else {
            panic!()
        };
        let (f, g) = (f.body.id, g.body.id);
        let cyclic = queries.evaluate(f, || {
            queries.evaluate(g, || {
                queries.evaluate(f, || unreachable!("cycle must not recompute"))
            })
        });
        let error = format!("{:#}", cyclic.err().expect("cycle is an error"));
        assert!(error.contains("E0800"), "{error}");
        assert!(
            error.contains(&format!(
                "typed_body({f:?}) -> typed_body({g:?}) -> typed_body({f:?})"
            )),
            "{error}"
        );
        // Both frames are poisoned: no recomputation, no artifact, no hang.
        assert!(queries.evaluate(f, || unreachable!()).is_err());
        assert!(queries.evaluate(g, || unreachable!()).is_err());
        assert!(queries.read(f).is_err());
        // The third frame is rejected on entry, so only two frames ever ran.
        assert_eq!(queries.stats().max_depth, 2);
    }

    #[test]
    fn borrow_report_query_order_does_not_change_emission_order() {
        use crate::semantic::async_borrows::{self, BorrowRoot};
        let (program, queries, checker) = prepare(
            "fn read(x: &i64) -> i64 { return x; } fn first() { let x = 1; let _t = spawn read(&x); } fn second() { let x = 2; let _t = spawn read(&x); }",
            false,
        );
        let mut reports = Vec::new();
        let expected = async_borrows::check_with(
            &program,
            &checker.expr_types,
            &checker.reference_arg_modes,
            &checker.builtin_calls,
            |root, compute| {
                let BorrowRoot::Block(id) = root else {
                    panic!()
                };
                let report = compute();
                reports.push((id, report.clone()));
                Ok(report)
            },
        )
        .unwrap();
        assert_eq!(expected.len(), 2);
        for (id, report) in reports.into_iter().rev() {
            queries.async_borrow_report(id, || report).unwrap();
        }
        let actual = queries
            .check_async_borrows(
                &program,
                &checker.expr_types,
                &checker.reference_arg_modes,
                &checker.builtin_calls,
            )
            .unwrap();
        assert_eq!(
            serde_json::to_value(actual).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
        assert_eq!(queries.borrows.stats().computations, 2);
        assert_eq!(queries.borrows.stats().hits, 2);
    }

    #[test]
    fn body_analysis_query_work_scales_with_distinct_bodies() {
        for count in [16, 64, 256] {
            let source: String = (0..count)
                .map(|i| {
                    format!("class C{i} {{ value: i64; pub init(self) {{ self.value = 42; }} }}\n")
                })
                .collect();
            let (program, queries, _) = prepare(&source, false);
            for item in program.items.iter().rev() {
                let Item::Class(class) = item else { panic!() };
                for _ in 0..4 {
                    assert_eq!(
                        *queries
                            .definite_assignment(class.constructors[0].body.id, || panic!(
                                "recomputed flow"
                            ))
                            .unwrap(),
                        [false; 4]
                    );
                }
            }
            assert_eq!(queries.assignment.stats().computations, count);
            assert_eq!(queries.assignment.stats().hits, 4 * count);
        }
    }

    #[test]
    fn normalized_body_queries_match_program_alias_and_declaration_semantics() {
        let (program, queries, _) = prepare(
            r#"
            import std::collections::Array as Values;
            import std::collections::Map as Dict;
            import std::env as environment;
            enum Payload { List(Values<i64>) }
            interface Catalog {
                fn values(self, input: Values<i64>) -> Values<i64> { return input; }
            }
            class C {
                pub static seed: i64 = 1;
                data: Values<i64>;
                pub init(self, data: Values<i64>) { self.data = data; }
                pub fn copy(self, input: Values<i64>) -> Values<i64> { return input; }
                pub static fn count() -> i64 { return environment::args_len(); }
            }
            fn copy(input: Values<i64>) -> Values<i64> {
                let mut map = Dict::new(); map.insert(1, 2); return input;
            }
        "#,
            false,
        );
        // Function, two methods, constructor, and static initializer. Interface
        // templates retain the existing signature-only normalization boundary.
        assert_repeated_normalization(&program, &queries, 5);
    }

    #[test]
    fn normalized_body_queries_preserve_nested_lambda_wait_spawn_join_ids_and_checked_types() {
        let (program, queries, checker) = prepare(
            r#"
            fn apply(f: fn(i64) -> i64, n: i64) -> i64 { return f(n); }
            fn fetch() -> i64 { sleep(1); return 2; }
            fn main() {
                let extra = 40;
                let task = spawn fetch();
                println(apply(|x: i64| {
                    let nested = |y: i64| y + extra;
                    return nested(x);
                }, fetch()));
                println(task.join());
            }
        "#,
            false,
        );
        // Three roots plus two lambda records.
        assert_repeated_normalization(&program, &queries, 5);
        // The root record keeps only a placeholder where each lambda was, so
        // every lambda body is serialized once, under its own key.
        let Item::Function(main) = &program.items[2] else {
            panic!()
        };
        let record = queries.normalized.ready(&main.body.id).unwrap();
        let NormalizedBody::Function(stored) = queries.store.read(*record).unwrap() else {
            panic!()
        };
        let mut placeholders = 0;
        for event in AstWalk::new(AstEvent::Block(&stored.body)) {
            if let AstEvent::Expr(Expr {
                kind: ExprKind::Lambda { data: lambda },
                ..
            }) = event
            {
                assert!(matches!(&lambda.body, LambdaBody::Block(b) if b.stmts.is_empty()));
                placeholders += 1;
            }
        }
        assert_eq!(placeholders, 1);
        let normalized = queries.normalized_program(&program).unwrap();
        let mut rechecked = TypeChecker::new();
        rechecked.check_program(&normalized);
        assert!(rechecked.errors.is_empty(), "{:?}", rechecked.errors);
        assert_eq!(checker.expr_types, rechecked.expr_types);
        assert_eq!(checker.lambda_captures.len(), 2);
        let mut lambdas = 0;
        let mut ordinary_fetches = 0;
        let mut spawned_fetches = 0;
        let mut joins = 0;
        for event in roots(&normalized).into_iter().flat_map(AstWalk::new) {
            match event {
                AstEvent::Expr(Expr {
                    kind: ExprKind::Lambda { .. },
                    ..
                }) => lambdas += 1,
                AstEvent::Expr(Expr {
                    kind: ExprKind::Call { data: call },
                    ..
                }) if call.callee == "fetch" => {
                    if call.spawn.is_some() {
                        spawned_fetches += 1;
                    } else {
                        ordinary_fetches += 1;
                    }
                }
                AstEvent::Expr(Expr {
                    kind: ExprKind::MethodCall { data: call },
                    ..
                }) if call.method.as_str() == "join" => joins += 1,
                _ => {}
            }
        }
        assert_eq!(
            (lambdas, ordinary_fetches, spawned_fetches, joins),
            (2, 1, 1, 1)
        );
    }

    #[test]
    fn normalized_body_query_computations_are_once_per_root_at_increasing_sizes() {
        for count in [16, 64, 256] {
            let source: String = (0..count)
                .map(|i| format!("fn body_{i}() -> i64 {{ return 1 + 2; }}\n"))
                .collect();
            let (program, queries, _) = prepare(&source, false);
            assert_repeated_normalization(&program, &queries, count);
            assert_eq!(queries.typed.stats().computations, count);
        }
    }

    #[test]
    fn normalized_injected_defaults_reuse_canonical_typed_artifact() {
        let (program, queries, _) = prepare(
            r#"
            interface I { fn value(self) -> i64 { return 42; } }
            class A implements I {}
            class B implements I {}
            fn main() { let a = new A(); let b = new B(); println(a.value() + b.value()); }
        "#,
            true,
        );
        let Item::Interface(interface) = &program.items[0] else {
            panic!()
        };
        let source = interface.methods[0].default_body.as_ref().unwrap().id;
        let source_record = queries.typed_record(source).unwrap();
        let mut instances = Vec::new();
        for item in &program.items {
            if let Item::Class(class) = item {
                let method = &class.methods[0];
                assert!(method.is_default_injected);
                assert_ne!(method.body.id, source);
                assert_eq!(queries.index.source_body(method.body.id), source);
                assert_eq!(
                    *queries.typed_record(method.body.id).unwrap(),
                    *source_record
                );
                instances.push(method.body.id);
            }
        }
        assert_eq!(instances.len(), 2);
        assert_ne!(instances[0], instances[1]);
        let typed_computations = queries.typed.stats().computations;
        assert_repeated_normalization(&program, &queries, 3);
        assert_eq!(queries.typed.stats().computations, typed_computations);
    }

    // Measurement harness for shared default-body analysis; no production behavior changes.
    #[test]
    fn default_body_clone_measurements() {
        use crate::ir::{lower, lowered};
        use crate::semantic::ids::{FunctionId, TypeId};
        for width in [1, 16, 64] {
            for statements in [1, 16, 64] {
                for dispatch in [false, true] {
                    let body = (0..statements)
                        .map(|i| format!("let v{i}: i64 = {i};"))
                        .collect::<String>();
                    let result = if dispatch { "self.seed()" } else { "42" };
                    let classes = (0..width)
                        .map(|i| format!("class C{i} implements I {{ pub fn seed(self) -> i64 {{ return {i}; }} }}"))
                        .collect::<String>();
                    let source = format!(
                        "interface I {{ fn seed(self) -> i64; fn value(self) -> i64 {{ {body} return {result}; }} }} {classes} fn main() {{}}"
                    );
                    let (program, queries, checker) = prepare(&source, true);
                    let Item::Interface(interface) = &program.items[0] else {
                        panic!()
                    };
                    let canonical = interface
                        .methods
                        .iter()
                        .find_map(|m| m.default_body.as_ref())
                        .unwrap();
                    let nodes = |b: &Block| AstWalk::new(AstEvent::Block(b)).count();
                    let per_body = nodes(canonical);
                    let record = queries.typed_record(canonical.id).unwrap();
                    let mut retained_nodes = 0;
                    let mut identities = std::collections::HashSet::new();
                    for item in &program.items {
                        if let Item::Class(class) = item {
                            let m = class.methods.iter().find(|m| m.name == "value").unwrap();
                            retained_nodes += nodes(&m.body);
                            assert!(identities.insert(m.body.id));
                            assert_ne!(m.body.id, canonical.id);
                            assert_eq!(*queries.typed_record(m.body.id).unwrap(), *record);
                        }
                    }
                    let before_repeat = queries.typed.stats().computations;
                    for &id in &identities {
                        assert_eq!(*queries.typed_record(id).unwrap(), *record);
                    }
                    assert_eq!(queries.typed.stats().computations, before_repeat);
                    assert_eq!(retained_nodes, width * per_body);
                    // One main, one default and one explicit seed per receiver.
                    assert_eq!(queries.typechecks(), width + 2);
                    let tables = lower::SemanticFacts::from_checker(&checker);
                    let (hir, gaps) = lower::lower_program_with(&program, &tables);
                    assert!(gaps.is_empty(), "{gaps:?}");
                    let lir = lowered::lower_program(&hir);
                    let functions: HashMap<_, _> =
                        lir.functions.iter().map(|f| (f.name, f)).collect();
                    let mut shapes = std::collections::HashSet::new();
                    let mut receiver_shapes = std::collections::HashSet::new();
                    let mut bytes = 0;
                    for i in 0..width {
                        let name =
                            FunctionId::method(TypeId::from_source_name(&format!("C{i}")), "value");
                        let f = functions.get(&name).unwrap();
                        let mut wire = serde_json::to_value(f).unwrap();
                        bytes += serde_json::to_vec(&wire).unwrap().len();
                        // Only erase the exported symbol. Receiver types, calls,
                        // spans, locals and instructions remain part of equality.
                        wire.as_object_mut().unwrap().remove("name");
                        shapes.insert(serde_json::to_string(&wire).unwrap());
                        fn rename_receiver(value: &mut serde_json::Value, receiver: &str) {
                            match value {
                                serde_json::Value::String(s) if s == receiver => *s = "C0".into(),
                                serde_json::Value::Array(a) => {
                                    for v in a {
                                        rename_receiver(v, receiver);
                                    }
                                }
                                serde_json::Value::Object(o) => {
                                    for v in o.values_mut() {
                                        rename_receiver(v, receiver);
                                    }
                                }
                                _ => {}
                            }
                        }
                        rename_receiver(&mut wire, &format!("C{i}"));
                        receiver_shapes.insert(serde_json::to_string(&wire).unwrap());
                    }
                    println!(
                        "NON15 width={width} statements={statements} dispatch={dispatch} ast_events_per_body={per_body} retained_copy_events={retained_nodes} typechecks={} default_typed_records=1 repeat_typed_computations=0 lir_bodies={width} symbol_erased_shapes={} receiver_renamed_shapes={} lir_json_bytes={bytes}",
                        queries.typechecks(),
                        shapes.len(),
                        receiver_shapes.len()
                    );
                }
            }
        }
    }

    /// a default whose signature names `Self` is typed once for
    /// the interface: next to the same program without it, it adds one body
    /// check whatever the receiver count, and every copy reuses the canonical
    /// record.
    #[test]
    fn self_signature_default_is_typed_once_for_every_receiver() {
        let computations = |receivers: usize, with_self: bool| {
            let classes: String = (0..receivers)
                .map(|i| format!("class C{i} implements I {{}}"))
                .collect();
            let calls: String = (0..receivers)
                .map(|i| {
                    if with_self {
                        format!("println(new C{i}().pick(new C{i}()).value());")
                    } else {
                        format!("println(new C{i}().value());")
                    }
                })
                .collect();
            let pick = if with_self {
                "fn pick(self, other: Self) -> Self { return other; }"
            } else {
                ""
            };
            let (program, queries, _) = prepare(
                &format!(
                    "interface I {{ fn value(self) -> i64 {{ return 42; }} {pick} }} {classes} fn main() {{ {calls} }}"
                ),
                true,
            );
            let Item::Interface(interface) = &program.items[0] else {
                panic!()
            };
            let mut copies = 0;
            for item in &program.items {
                if let Item::Class(class) = item {
                    for method in &class.methods {
                        assert!(method.is_default_injected);
                        let source = queries.index.source_body(method.body.id);
                        let canonical = interface
                            .methods
                            .iter()
                            .find(|m| m.name == method.name)
                            .and_then(|m| m.default_body.as_ref())
                            .unwrap();
                        assert_eq!(source, canonical.id);
                        assert_eq!(
                            *queries.typed_record(method.body.id).unwrap(),
                            *queries.typed_record(source).unwrap()
                        );
                        copies += 1;
                    }
                }
            }
            assert_eq!(copies, if with_self { 2 } else { 1 } * receivers);
            queries.typechecks()
        };
        let added = |receivers| computations(receivers, true) - computations(receivers, false);
        assert_eq!(added(1), 1);
        assert_eq!(added(4), 1);
        assert_eq!(added(16), 1);
    }

    /// lambdas in constructors, static initializers and each
    /// copy of an injected default get their own normalized records, and the
    /// walk-only split leaves bodies outside the normalization boundary as
    /// written.
    #[test]
    fn normalized_lambda_records_cover_every_root_kind() {
        let (program, queries, _) = prepare(
            r#"
            import std::collections::Map as Dict;
            interface I { fn twice(self, n: i64) -> i64 { let d = |x: i64| { let m: Dict<i64, i64> = Dict::new(); return x * 2; }; return d(n); } }
            class A implements I {}
            class B implements I {}
            class C {
                pub static f: fn(i64) -> i64 = |x: i64| x + 1;
                value: i64;
                pub init(self, v: i64) { let g = |x: i64| { let h = |y: i64| y + v; return h(x); }; self.value = g(1); }
            }
            fn main() { let c = new C(1); println(new A().twice(2) + new B().twice(3)); }
        "#,
            true,
        );
        let lambdas = queries.index.lambda_declarations(&program).unwrap().len();
        assert_eq!(lambdas, 5);
        // main + A.twice + B.twice + C.init + C.f + five lambda records.
        assert_repeated_normalization(&program, &queries, 5 + lambdas);
    }

    /// a lambda nested `depth` deep is normalized and stored
    /// once, so records and stored bytes grow linearly with depth instead of
    /// each ancestor re-serializing every nested body.
    #[test]
    fn normalized_lambda_records_scale_linearly_with_nesting_depth() {
        let mut per_lambda = Vec::new();
        for depth in [4usize, 16, 64] {
            let mut body = "return x;".to_string();
            for level in (0..depth).rev() {
                body = format!(
                    "let f{level} = |x{level}: i64| {{ let x = x{level}; {body} }}; return f{level}(x);"
                );
            }
            let source = format!("fn f(x: i64) -> i64 {{ {body} }} fn main() {{ println(f(1)); }}");
            let (program, queries, _) = prepare(&source, false);
            let before = queries.store.written();
            queries.normalized_program(&program).unwrap();
            let bytes = queries.store.written() - before;
            assert_eq!(queries.normalized.stats().computations, 2 + depth);
            let (program, queries, _) = prepare(&source, false);
            assert_repeated_normalization(&program, &queries, 2 + depth);
            per_lambda.push(bytes / depth as u64);
        }
        // Constant bytes per lambda (identifier widths grow logarithmically).
        assert!(per_lambda[2] <= per_lambda[0] * 2, "{per_lambda:?}");
    }
    #[test]
    fn revision_copy_preserves_shared_default_artifacts() {
        for count in [16, 64, 256] {
            let source = format!(
                "interface I {{ fn value(self) -> i64 {{ return 42; }} }} {}",
                (0..count)
                    .map(|i| format!("class C{i} implements I {{}}\n"))
                    .collect::<String>()
            );
            let (program, previous, _) = prepare(&source, true);
            let Item::Interface(interface) = &program.items[0] else {
                panic!()
            };
            let canonical = interface.methods[0].default_body.as_ref().unwrap().id;
            let aliases: Vec<_> = program
                .items
                .iter()
                .filter_map(|item| {
                    let Item::Class(class) = item else {
                        return None;
                    };
                    Some(class.methods[0].body.id)
                })
                .collect();
            for &id in &aliases {
                previous.typed_record(id).unwrap();
            }
            let artifacts = UnitArtifacts::new().unwrap();
            let next = BodyQueries::new(Rc::clone(&artifacts.store), Rc::clone(&previous.index));
            next.reuse_from(&previous, &std::collections::HashSet::from([UnitId::ENTRY]))
                .unwrap();
            let record = *next.typed_record(canonical).unwrap();
            for &id in &aliases {
                assert_eq!(*next.typed_record(id).unwrap(), record);
            }
            let distinct = |queries: &BodyQueries| {
                queries
                    .index
                    .entries()
                    .filter_map(|(id, _)| queries.typed.ready(&id).map(|record| *record))
                    .collect::<std::collections::HashSet<_>>()
                    .len()
            };
            assert_eq!(distinct(&next), distinct(&previous));
            assert_eq!(next.typechecks(), 0);
            println!(
                "revision shared_defaults={count} distinct_records={} copied_bytes={}",
                distinct(&next),
                next.store.written()
            );
        }
    }
}
