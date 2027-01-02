//! Interned identities for compiler symbols.
//!
//! IDs contain an owner and an index. Each compiler session owns reclaimable
//! storage; artifacts serialize names rather than handles. Context-free adapters
//! resolve through the owning session and return shared, owned strings.

use crate::id_collections::IdMap;
use crate::module::ModuleId;
use crate::qualified_name::{NameMetadata, QualifiedName, SyntheticKind};
use std::cell::{Ref, RefCell};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::ops::Index;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

/// Persistent declaration origin; dependency aliases and session-local package
/// indices are deliberately absent. Intern once per module, then reuse its handle.
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
struct SymbolModuleName {
    package: crate::package::PackageIdentity,
    path: crate::module::ModulePath,
    #[serde(skip)]
    namespace: Arc<str>,
}

/// `$pkg<hash>` prefix of every type name declared by `package`. Stable
/// FNV-1a-128 over the canonical identity (not a security hash); a collision is
/// detected by [`SymbolModule::new`] rather than silently merging declarations.
pub fn package_namespace(package: &crate::package::PackageIdentity) -> String {
    let mut hash = 0x6c62272e07bb014262b821756295c58du128;
    for byte in serde_json::to_vec(package).expect("package identity serializes") {
        hash = (hash ^ u128::from(byte)).wrapping_mul(0x1000000000000000000013b);
    }
    format!("$pkg{hash:032x}")
}

/// Resolve the source adapter through the session's typed receiver identity.
/// Qualified declarations named `Self` remain ordinary nominal types.
pub(crate) fn is_self_type_name(name: &str) -> bool {
    let symbols = SymbolInterner::current();
    let table = symbols.inner.table.borrow();
    table
        .find_type(None, None, name)
        .is_some_and(|id| table.self_type == Some(id))
}

/// Register provenance at the point a compiler spelling is created.
pub(crate) fn register_synthetic_name(name: &str, source: &str, kind: SyntheticKind) {
    SymbolInterner::current().with_table_mut(|table| table.names.register(name, source, kind));
}
pub(crate) fn register_monomorph_name(name: &str, source: &str, suffix: &str) {
    SymbolInterner::current()
        .with_table_mut(|table| table.names.register_monomorph(name, source, suffix));
}
/// Executable specialization aliases are separate from semantic IDs. Only
/// storage lowering and emission consult them; type/effect checking never does.
pub(crate) fn register_executable_name(semantic: &str, executable: &str) {
    SymbolInterner::current()
        .with_table_mut(|table| table.names.register_executable(semantic, executable));
}
pub(crate) fn has_executable_aliases() -> bool {
    SymbolInterner::try_current()
        .is_some_and(|symbols| symbols.inner.table.borrow().names.has_executables())
}
pub(crate) fn executable_name(name: &str) -> String {
    let symbols = SymbolInterner::current();
    let table = symbols.inner.table.borrow();
    if let Some(executable) = table.names.executable(name) {
        return executable.to_owned();
    }
    QualifiedName::from_segments(
        name.split("::")
            .map(|segment| table.names.executable(segment).unwrap_or(segment)),
    )
}

pub(crate) fn synthetic_name_kind(name: &str) -> SyntheticKind {
    SymbolInterner::try_current().map_or(SyntheticKind::Source, |symbols| {
        symbols
            .inner
            .table
            .borrow()
            .names
            .kind(QualifiedName::new(name).last_segment())
    })
}
/// Common declaration identity for specialization demand, lexical
/// ownership and source-level projection. Default bodies have their own ID.
pub(crate) fn source_callable(id: FunctionId) -> FunctionId {
    if id.synthetic_kind() == crate::qualified_name::SyntheticKind::InterfaceDefault {
        return id;
    }
    if let Some(owner) = id.owner() {
        FunctionId::method(TypeId::local(source_name(&owner)), id.name())
    } else {
        FunctionId::free(source_name(&id.name()))
    }
}
pub(crate) fn source_name(name: &str) -> String {
    SymbolInterner::try_current().map_or_else(
        || name.to_owned(),
        |symbols| {
            let table = symbols.inner.table.borrow();
            if let Some(source) = table.names.source(name) {
                return source.to_owned();
            }
            match QualifiedName::new(name).split_last() {
                Some((namespace, item)) => table.names.source(item).map_or_else(
                    || name.to_owned(),
                    |source| QualifiedName::join(namespace, source),
                ),
                None => name.to_owned(),
            }
        },
    )
}
pub(crate) fn specialization_name(name: &str) -> String {
    SymbolInterner::try_current().map_or_else(String::new, |symbols| {
        symbols
            .inner
            .table
            .borrow()
            .names
            .specialization(QualifiedName::new(name).last_segment())
            .unwrap_or("")
            .to_owned()
    })
}
pub(crate) fn project_source_names(text: &str, packages: &HashMap<String, String>) -> String {
    SymbolInterner::try_current().map_or_else(
        || text.to_owned(),
        |symbols| symbols.inner.table.borrow().names.project(text, packages),
    )
}
pub(crate) fn project_generic_names(text: &str) -> String {
    SymbolInterner::try_current().map_or_else(
        || text.to_owned(),
        |symbols| symbols.inner.table.borrow().names.source_spelling(text),
    )
}
pub(crate) fn has_internal_module_prefix(name: &str) -> bool {
    matches!(
        synthetic_name_kind(QualifiedName::new(name).first_segment()),
        SyntheticKind::LocalNamespace | SyntheticKind::PackageNamespace
    )
}

/// Namespace that spells a receiving unit's unqualified type inside the scope
/// of another unit whose interface defaults it copied. The
/// entry file's classes keep bare identities (`A`), which the declaring
/// unit's own `A` would shadow; source cannot spell this namespace.
pub(crate) const FOREIGN_RECEIVER_NAMESPACE: &str = "$receiver";

/// [`FOREIGN_RECEIVER_NAMESPACE`] followed by the separator, for scanners that
/// rewrite it inside rendered text.
pub(crate) const FOREIGN_RECEIVER_PREFIX: &str = "$receiver::";

/// Namespace of a standalone (package-less) module identity: `$local::a::b`.
pub(crate) const LOCAL_NAMESPACE: &str = "$local";

/// `name` as a foreign default's scope spells it: see
/// [`FOREIGN_RECEIVER_NAMESPACE`].
pub(crate) fn foreign_receiver_name(name: &str) -> String {
    register_synthetic_name(
        FOREIGN_RECEIVER_NAMESPACE,
        "",
        SyntheticKind::ForeignReceiver,
    );
    QualifiedName::join(FOREIGN_RECEIVER_NAMESPACE, name)
}

/// Session-owned module identity. Artifacts store package/path, never this handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SymbolModule(Handle);

impl SymbolModule {
    pub fn new(package: crate::package::PackageIdentity, path: crate::module::ModulePath) -> Self {
        let package_name = package_namespace(&package);
        register_synthetic_name(&package_name, "", SyntheticKind::PackageNamespace);
        let namespace = QualifiedName::join(package_name, &path.0);
        let name = SymbolModuleName {
            package,
            path,
            namespace: namespace.into(),
        };
        SymbolInterner::current().with_table_mut(|table| {
            #[cfg(test)]
            {
                table.requests += 1;
            }
            if let Some(id) = table.module_ids.get(&name) {
                return *id;
            }
            let name = Arc::new(name);
            let id = Self(table.handle(table.modules.len()));
            if let Some(previous) = table.module_names.get(name.namespace.as_ref()) {
                assert_eq!(
                    table.modules[previous.0.index as usize], name,
                    "package symbol hash collision"
                );
            }
            table.module_names.insert(Arc::clone(&name.namespace), id);
            table.modules.push(Arc::clone(&name));
            table.module_ids.insert(name, id);
            id
        })
    }
    fn spelling(self) -> Arc<SymbolModuleName> {
        self.0
            .with_table(|table| Arc::clone(&table.modules[self.0.index as usize]))
    }
    pub fn namespace(self) -> Arc<str> {
        self.0
            .with_table(|table| Arc::clone(&table.modules[self.0.index as usize].namespace))
    }
    fn for_namespace(namespace: &str) -> Option<Self> {
        SymbolInterner::current()
            .inner
            .table
            .borrow()
            .module_names
            .get(namespace)
            .copied()
    }
    pub fn package(self) -> crate::package::PackageIdentity {
        self.spelling().package.clone()
    }
    pub fn path(self) -> crate::module::ModulePath {
        self.spelling().path.clone()
    }
}
impl Ord for SymbolModule {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.spelling()
            .cmp(&other.spelling())
            .then_with(|| self.0.cmp(&other.0))
    }
}
impl PartialOrd for SymbolModule {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl serde::Serialize for SymbolModule {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serde::Serialize::serialize(&*self.spelling(), serializer)
    }
}
impl<'de> serde::Deserialize<'de> for SymbolModule {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = <SymbolModuleName as serde::Deserialize>::deserialize(deserializer)?;
        Ok(Self::new(name.package, name.path))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
#[serde(rename = "TypeId")]
struct TypeName {
    #[serde(skip_serializing_if = "Option::is_none")]
    module: Option<SymbolModule>,
    namespace: Option<Arc<str>>,
    name: Arc<str>,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
#[serde(rename = "FunctionId")]
struct FunctionName {
    #[serde(skip_serializing_if = "Option::is_none")]
    module: Option<SymbolModule>,
    namespace: Option<Arc<str>>,
    owner: Option<Arc<str>>,
    name: Arc<str>,
    #[serde(default, skip_serializing_if = "SyntheticKind::is_source")]
    kind: SyntheticKind,
}
#[derive(Default)]
struct SymbolTable {
    #[cfg(test)]
    requests: usize,
    owner: u32,
    modules: Vec<Arc<SymbolModuleName>>,
    module_ids: HashMap<Arc<SymbolModuleName>, SymbolModule>,
    module_names: HashMap<Arc<str>, SymbolModule>,
    strings: HashSet<Arc<str>>,
    inserted: Option<Vec<Arc<str>>>,
    scratch_lambdas: Vec<crate::parser::ast::BodyId>,
    scratch_used: usize,
    types: Vec<TypeName>,
    type_ids: HashMap<TypeName, TypeId>,
    /// Reserved receiver identities, seeded once per session.
    self_type: Option<TypeId>,
    self_value: Option<TypeId>,
    functions: Vec<FunctionName>,
    // Only synthetic Option/Result leaf targets have entries. Decode their
    // canonical symbol once, including when a persisted graph is restored.
    adt_targets: IdMap<FunctionId, crate::semantic::intrinsics::AdtMethod>,
    builtin_targets: IdMap<FunctionId, crate::semantic::intrinsics::FreeBuiltin>,
    output_targets: IdMap<FunctionId, crate::semantic::intrinsics::OutputBuiltin>,
    function_ids: HashMap<FunctionName, FunctionId>,
    names: NameMetadata,
}
/// An index is meaningful only in its owner. Owner IDs are never reused.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Handle {
    owner: u32,
    index: u32,
}
impl fmt::Debug for Handle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.owner, self.index)
    }
}
impl Handle {
    fn owner(self) -> SymbolInterner {
        let inner = OWNERS
            .with(|owners| owners.borrow().get(&self.owner).cloned())
            .expect("symbol owner was dropped or belongs to another thread");
        SymbolInterner { inner }
    }
    /// Like `with_table`, but `None` once the owner is gone. Debug output uses
    /// this: diagnostics keep producer identities after their session ends.
    fn try_with_table<R>(self, f: impl FnOnce(&SymbolTable) -> R) -> Option<R> {
        OWNERS.with(|owners| {
            let owners = owners.borrow();
            owners
                .get(&self.owner)
                .map(|owner| f(&owner.table.borrow()))
        })
    }
    fn with_table<R>(self, f: impl FnOnce(&SymbolTable) -> R) -> R {
        // Read adapters borrow the registry entry directly: no weak upgrade or
        // reference-count traffic. These private callbacks only read the table;
        // they must not create/drop owners while the registry is borrowed.
        OWNERS.with(|owners| {
            let owners = owners.borrow();
            let owner = owners
                .get(&self.owner)
                .expect("symbol owner was dropped or belongs to another thread");
            f(&owner.table.borrow())
        })
    }
}
struct InternerOwner {
    id: u32,
    table: RefCell<InternerTable>,
}
#[allow(
    clippy::large_enum_variant,
    reason = "One table per session or worker; inline writable storage avoids a permanent hot-path indirection"
)]
enum InternerTable {
    Writable(SymbolTable),
    Frozen(Arc<SymbolTable>),
}
impl std::ops::Deref for InternerTable {
    type Target = SymbolTable;
    fn deref(&self) -> &SymbolTable {
        match self {
            Self::Writable(table) => table,
            Self::Frozen(table) => table,
        }
    }
}
impl InternerTable {
    fn writable(&mut self) -> &mut SymbolTable {
        match self {
            Self::Writable(table) => table,
            Self::Frozen(_) => panic!("parallel query attempted to intern a symbol"),
        }
    }
}

// Copy symbol IDs resolve through standard formatting/serialization callbacks,
// which cannot accept an interner parameter. This registry is an adapter to
// explicitly owned SymbolInterner arenas; final-owner drop reclaims an arena.
// ACTIVE selects the entered arena, with guards restoring nesting on unwind.
thread_local! {
    static OWNERS: RefCell<HashMap<u32, Rc<InternerOwner>>> = RefCell::new(HashMap::new());
    static ACTIVE: RefCell<Vec<SymbolInterner>> = const { RefCell::new(Vec::new()) };
    // Standalone unit tests exercise compiler phases without a driver. Their
    // arena is reclaimed with each test thread, never used by production code.
    #[cfg(test)]
    static TEST_SYMBOLS: SymbolInterner = SymbolInterner::new();
}
static NEXT_OWNER: AtomicU32 = AtomicU32::new(1);

/// Owns all names for a compilation (or retained incremental analysis).
/// Mutable ownership stays on the coordinator. Scoped query workers install a
/// frozen view of the same identities; independent sessions use independent
/// owners. No interning or resolution acquires a global lock.
#[derive(Clone)]
pub struct SymbolInterner {
    inner: Rc<InternerOwner>,
}
impl Drop for SymbolInterner {
    fn drop(&mut self) {
        // Exactly one registry reference plus this final session reference.
        // All owning references outside OWNERS are wrapped in SymbolInterner,
        // including active scopes and retained artifacts. The registry itself
        // contains no SymbolInterner, so removal cannot recursively borrow it.
        if Rc::strong_count(&self.inner) == 2 {
            let _ = OWNERS.try_with(|owners| {
                owners.borrow_mut().remove(&self.inner.id);
            });
        }
    }
}
impl fmt::Debug for SymbolInterner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SymbolInterner")
            .field("owner", &self.inner.id)
            .finish()
    }
}
impl Default for SymbolInterner {
    fn default() -> Self {
        Self::new()
    }
}
/// A speculative body may intern names before reporting errors. The handles
/// stay local until acceptance, so rollback touches only appended entries.
pub(crate) struct Candidate<'a> {
    owner: &'a SymbolInterner,
    modules: usize,
    types: usize,
    functions: usize,
    names: Option<NameMetadata>,
}
impl Candidate<'_> {
    pub(crate) fn accept(mut self) {
        self.names = None;
    }
}
impl Drop for Candidate<'_> {
    fn drop(&mut self) {
        self.owner.with_table_mut(|table| {
            let strings = table.inserted.take().expect("active candidate");
            let Some(names) = self.names.take() else {
                return;
            };
            table.names = names;
            for name in table.functions.drain(self.functions..) {
                let id = table.function_ids.remove(&name).expect("interned function");
                table.adt_targets.remove(&id);
                table.builtin_targets.remove(&id);
                table.output_targets.remove(&id);
            }
            for name in table.types.drain(self.types..) {
                table.type_ids.remove(&name);
            }
            for module in table.modules.drain(self.modules..) {
                table.module_ids.remove(&module);
                table.module_names.remove(&module.namespace);
            }
            for value in strings {
                table.strings.remove(&value);
            }
        });
    }
}
impl SymbolInterner {
    pub(crate) fn candidate(&self) -> Candidate<'_> {
        self.with_table_mut(|table| {
            table.scratch_used = 0;
            assert!(table.inserted.replace(Vec::new()).is_none());
            Candidate {
                owner: self,
                modules: table.modules.len(),
                types: table.types.len(),
                functions: table.functions.len(),
                names: Some(table.names.clone()),
            }
        })
    }
    #[cfg(test)]
    pub(crate) fn retained_counts(&self) -> [usize; 4] {
        let table = self.inner.table.borrow();
        [
            table.strings.len(),
            table.types.len(),
            table.functions.len(),
            table.modules.len(),
        ]
    }

    pub fn new() -> Self {
        let id = NEXT_OWNER
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .expect("symbol owner IDs exhausted");
        let inner = Rc::new(InternerOwner {
            id,
            table: RefCell::new(InternerTable::Writable(SymbolTable {
                owner: id,
                ..Default::default()
            })),
        });
        OWNERS.with(|owners| {
            owners.borrow_mut().insert(id, Rc::clone(&inner));
        });
        {
            let mut storage = inner.table.borrow_mut();
            let table = storage.writable();
            table.self_type = Some(table.type_id(None, None, "Self"));
            table.self_value = Some(table.type_id(None, None, "self"));
            table
                .names
                .register(LOCAL_NAMESPACE, "", SyntheticKind::LocalNamespace);
            table.names.register(
                FOREIGN_RECEIVER_NAMESPACE,
                "",
                SyntheticKind::ForeignReceiver,
            );
            table
                .names
                .register("$std", "", SyntheticKind::StdNamespace);
        }
        Self { inner }
    }
    /// Select the destination of constructor and serde adapters for this scope.
    /// The guard restores the enclosing owner even when unwinding.
    pub fn enter(&self) -> SymbolInternerGuard {
        ACTIVE.with(|active| {
            let mut active = active.borrow_mut();
            let depth = active.len();
            active.push(self.clone());
            SymbolInternerGuard {
                depth,
                _thread: std::marker::PhantomData,
            }
        })
    }
    fn try_current() -> Option<Self> {
        let current = ACTIVE.with(|active| active.borrow().last().cloned());
        #[cfg(test)]
        {
            current.or_else(|| Some(TEST_SYMBOLS.with(Clone::clone)))
        }
        #[cfg(not(test))]
        {
            current
        }
    }
    pub(crate) fn current() -> Self {
        let current = Self::try_current();
        if let Some(current) = current {
            return current;
        }
        #[cfg(test)]
        {
            TEST_SYMBOLS.with(Clone::clone)
        }
        #[cfg(not(test))]
        {
            panic!("symbol construction requires SymbolInterner::enter or CompilerSession")
        }
    }
    fn with_table_mut<R>(&self, f: impl FnOnce(&mut SymbolTable) -> R) -> R {
        f(self.inner.table.borrow_mut().writable())
    }
    /// Freeze spellings only for the duration of joined worker evaluation.
    /// Moving the table into an Arc is O(1), with no copying or hot-path atomic
    /// operations during ordinary single-threaded interning.
    pub(crate) fn freeze_for_workers(&self) -> FrozenSymbols {
        let mut storage = self.inner.table.borrow_mut();
        assert!(
            matches!(*storage, InternerTable::Writable(_)),
            "nested symbol freeze"
        );
        let InternerTable::Writable(table) = std::mem::replace(
            &mut *storage,
            InternerTable::Writable(SymbolTable::default()),
        ) else {
            unreachable!()
        };
        let table = Arc::new(table);
        *storage = InternerTable::Frozen(Arc::clone(&table));
        FrozenSymbols {
            owner: self.clone(),
            symbols: Some(WorkerSymbols(table)),
        }
    }
    /// Intern a source type spelling explicitly in this owner.
    pub fn intern_type(&self, name: &str) -> TypeId {
        let _scope = self.enter();
        TypeId::from_source_name(name)
    }
    /// Intern a source free-function spelling explicitly in this owner.
    pub fn intern_function(&self, name: &str) -> FunctionId {
        let _scope = self.enter();
        FunctionId::free_from_source_name(name)
    }
    /// Borrow a type name without cloning or allocating. Reject foreign IDs.
    pub fn type_name(&self, id: TypeId) -> Ref<'_, str> {
        assert_eq!(id.0.owner, self.inner.id, "foreign symbol owner");
        Ref::map(self.inner.table.borrow(), |table| {
            table.types[id.0.index as usize].name.as_ref()
        })
    }
    /// Borrow a function name without cloning or allocating. Reject foreign IDs.
    pub fn function_name(&self, id: FunctionId) -> Ref<'_, str> {
        assert_eq!(id.0.owner, self.inner.id, "foreign symbol owner");
        Ref::map(self.inner.table.borrow(), |table| {
            table.functions[id.0.index as usize].name.as_ref()
        })
    }
}
pub(crate) struct FrozenSymbols {
    owner: SymbolInterner,
    symbols: Option<WorkerSymbols>,
}
impl FrozenSymbols {
    pub(crate) fn symbols(&self) -> &WorkerSymbols {
        self.symbols.as_ref().expect("active symbol freeze")
    }
}
impl Drop for FrozenSymbols {
    fn drop(&mut self) {
        self.symbols.take();
        let mut storage = self.owner.inner.table.borrow_mut();
        let InternerTable::Frozen(table) = std::mem::replace(
            &mut *storage,
            InternerTable::Writable(SymbolTable::default()),
        ) else {
            unreachable!("frozen coordinator symbols")
        };
        *storage = InternerTable::Writable(
            Arc::try_unwrap(table)
                .unwrap_or_else(|_| panic!("symbol workers must be joined before thawing")),
        );
    }
}

/// Read-only symbols share storage without locks or serialization. Installing
/// the owner is thread-local and its lifetime is bounded by the worker scope.
#[derive(Clone)]
pub(crate) struct WorkerSymbols(Arc<SymbolTable>);
impl WorkerSymbols {
    pub(crate) fn enter(&self) -> SymbolInterner {
        let inner = Rc::new(InternerOwner {
            id: self.0.owner,
            table: RefCell::new(InternerTable::Frozen(Arc::clone(&self.0))),
        });
        OWNERS.with(|owners| {
            let mut owners = owners.borrow_mut();
            assert!(
                !owners.contains_key(&inner.id),
                "worker symbol owner already installed"
            );
            owners.insert(inner.id, Rc::clone(&inner));
        });
        SymbolInterner { inner }
    }
}

#[must_use]
pub struct SymbolInternerGuard {
    depth: usize,
    _thread: std::marker::PhantomData<Rc<()>>,
}
impl Drop for SymbolInternerGuard {
    fn drop(&mut self) {
        ACTIVE.with(|active| {
            let mut active = active.borrow_mut();
            assert_eq!(
                active.len(),
                self.depth + 1,
                "symbol scopes must be dropped in reverse order"
            );
            active.pop();
        });
    }
}
impl SymbolTable {
    fn handle(&self, index: usize) -> Handle {
        Handle {
            owner: self.owner,
            index: u32::try_from(index).expect("symbol table exhausted"),
        }
    }
    fn find_type(
        &self,
        module: Option<SymbolModule>,
        namespace: Option<&str>,
        name: &str,
    ) -> Option<TypeId> {
        let namespace = match namespace {
            Some(n) => Some(Arc::clone(self.strings.get(n)?)),
            None => None,
        };
        self.type_ids
            .get(&TypeName {
                module,
                namespace,
                name: Arc::clone(self.strings.get(name)?),
            })
            .copied()
    }
    fn find_function(
        &self,
        module: Option<SymbolModule>,
        namespace: Option<&str>,
        owner: Option<&str>,
        name: &str,
        kind: SyntheticKind,
    ) -> Option<FunctionId> {
        let namespace = match namespace {
            Some(n) => Some(Arc::clone(self.strings.get(n)?)),
            None => None,
        };
        let owner = match owner {
            Some(n) => Some(Arc::clone(self.strings.get(n)?)),
            None => None,
        };
        self.function_ids
            .get(&FunctionName {
                module,
                kind,
                namespace,
                owner,
                name: Arc::clone(self.strings.get(name)?),
            })
            .copied()
    }

    fn string(&mut self, name: &str) -> Arc<str> {
        if let Some(value) = self.strings.get(name) {
            return Arc::clone(value);
        }
        let value: Arc<str> = Arc::from(name);
        self.strings.insert(Arc::clone(&value));
        if let Some(inserted) = &mut self.inserted {
            inserted.push(Arc::clone(&value));
        }
        value
    }
    fn type_id(
        &mut self,
        module: Option<SymbolModule>,
        namespace: Option<&str>,
        name: &str,
    ) -> TypeId {
        let key = TypeName {
            module,
            namespace: namespace.map(|n| self.string(n)),
            name: self.string(name),
        };
        if let Some(id) = self.type_ids.get(&key) {
            return *id;
        }
        let id = TypeId(self.handle(self.types.len()));
        self.types.push(key.clone());
        self.type_ids.insert(key, id);
        id
    }
    fn function_id(
        &mut self,
        module: Option<SymbolModule>,
        namespace: Option<&str>,
        owner: Option<&str>,
        name: &str,
        kind: SyntheticKind,
    ) -> FunctionId {
        let key = FunctionName {
            module,
            kind,
            namespace: namespace.map(|n| self.string(n)),
            owner: owner.map(|n| self.string(n)),
            name: self.string(name),
        };
        if let Some(id) = self.function_ids.get(&key) {
            return *id;
        }
        let id = FunctionId(self.handle(self.functions.len()));
        if owner == Some("$adt")
            && module.is_none()
            && namespace.is_none()
            && let Some(method) = crate::semantic::intrinsics::AdtMethod::from_graph_name(name)
        {
            self.adt_targets.insert(id, method);
        }
        if owner == Some("$builtin")
            && module.is_none()
            && namespace.is_none()
            && let Some(builtin) = crate::semantic::intrinsics::FreeBuiltin::from_name(name)
        {
            self.builtin_targets.insert(id, builtin);
        }
        if owner == Some("$output")
            && module.is_none()
            && namespace.is_none()
            && let Some(output) = crate::semantic::intrinsics::OutputBuiltin::from_name(name)
        {
            self.output_targets.insert(id, output);
        }
        self.functions.push(key.clone());
        self.function_ids.insert(key, id);
        id
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct TypeId(Handle);
impl TypeId {
    fn intern(namespace: Option<&str>, name: &str) -> Self {
        match namespace.and_then(SymbolModule::for_namespace) {
            Some(module) => Self::intern_in(Some(module), None, name),
            None => Self::intern_in(None, namespace, name),
        }
    }
    fn intern_in(module: Option<SymbolModule>, namespace: Option<&str>, name: &str) -> Self {
        SymbolInterner::current().with_table_mut(|table| {
            #[cfg(test)]
            {
                table.requests += 1;
            }
            if let Some(module) = module {
                assert_eq!(module.0.owner, table.owner, "foreign module owner");
            }
            table
                .find_type(module, namespace, name)
                .unwrap_or_else(|| table.type_id(module, namespace, name))
        })
    }
    fn spelling(&self) -> TypeName {
        self.0
            .with_table(|table| table.types[self.0.index as usize].clone())
    }
    /// Whether this identity is the unqualified receiver placeholder.
    pub(crate) fn is_self_type(self) -> bool {
        self.0.with_table(|table| table.self_type == Some(self))
    }

    /// Erased storage identity; used exclusively after semantic checking.
    pub(crate) fn executable(self) -> Self {
        let replacement = self.0.with_table(|table| {
            let spelling = &table.types[self.0.index as usize];
            table
                .names
                .executable(&spelling.name)
                .map(|name| (spelling.clone(), name.to_owned()))
        });
        let Some((spelling, name)) = replacement else {
            return self;
        };
        let _symbols = self.0.owner().enter();
        Self::intern_in(spelling.module, spelling.namespace.as_deref(), &name)
    }

    pub fn local(name: impl AsRef<str>) -> Self {
        Self::intern(None, name.as_ref())
    }
    /// The entry file's identity a [`FOREIGN_RECEIVER_PREFIX`] spelling
    /// names, in whichever scope it is resolved.
    pub(crate) fn foreign_receiver_target(&self) -> Option<Self> {
        let prefix = FOREIGN_RECEIVER_NAMESPACE;
        let name = self.0.with_table(|table| {
            let spelling = &table.types[self.0.index as usize];
            (spelling.module.is_none() && spelling.namespace.as_deref() == Some(prefix))
                .then(|| Arc::clone(&spelling.name))
        })?;
        let _symbols = self.0.owner().enter();
        Some(Self::local(&*name))
    }
    pub fn from_source_name(name: &str) -> Self {
        match QualifiedName::new(&name).split_last() {
            Some((namespace, name)) => Self::intern(Some(namespace), name),
            None => Self::local(name),
        }
    }
    /// Legacy spelling qualification. Resolved declarations retain their identity;
    /// consumer aliases belong in the scope, not in the canonical symbol.
    pub fn in_namespace(self, namespace: impl AsRef<str>) -> Self {
        let _symbols = self.0.owner().enter();
        if self.module().is_some() {
            return self;
        }
        Self::intern(Some(namespace.as_ref()), &self.name())
    }
    /// Attach the declaring module, discarding any consumer-local namespace.
    pub fn in_module(self, module: SymbolModule) -> Self {
        let _symbols = self.0.owner().enter();
        Self::intern_in(Some(module), None, &self.name())
    }
    pub fn module(&self) -> Option<SymbolModule> {
        self.spelling().module
    }
    pub fn namespace(&self) -> Option<Arc<str>> {
        let name = self.spelling();
        name.module.map(SymbolModule::namespace).or(name.namespace)
    }
    pub fn name(&self) -> Arc<str> {
        self.0
            .with_table(|table| Arc::clone(&table.types[self.0.index as usize].name))
    }
}
impl From<String> for TypeId {
    fn from(name: String) -> Self {
        Self::from_source_name(&name)
    }
}
impl From<&str> for TypeId {
    fn from(name: &str) -> Self {
        Self::from_source_name(name)
    }
}
impl Default for TypeId {
    fn default() -> Self {
        Self::local("")
    }
}
impl fmt::Display for TypeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let spelling = self.spelling();
        if let Some(namespace) = self.namespace() {
            write!(f, "{namespace}::")?;
        }
        f.write_str(&spelling.name)
    }
}
impl fmt::Debug for TypeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(spelling) = self
            .0
            .try_with_table(|table| table.types[self.0.index as usize].clone())
        else {
            return write!(f, "TypeId({:?})", self.0);
        };
        let mut debug = f.debug_struct("TypeId");
        if let Some(module) = spelling.module {
            debug.field("module", &*module.spelling());
        }
        debug
            .field("namespace", &spelling.namespace)
            .field("name", &spelling.name)
            .finish()
    }
}
// Ordering is lexical rather than allocation-order-dependent, preserving
// deterministic diagnostics and artifacts across concurrent compilations.
impl Ord for TypeId {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.spelling()
            .cmp(&other.spelling())
            .then_with(|| self.0.cmp(&other.0))
    }
}
impl PartialOrd for TypeId {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl serde::Serialize for TypeId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serde::Serialize::serialize(&self.spelling(), serializer)
    }
}
impl<'de> serde::Deserialize<'de> for TypeId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(rename = "TypeId")]
        struct Name {
            module: Option<SymbolModule>,
            namespace: Option<String>,
            name: String,
        }
        let spelling = <Name as serde::Deserialize>::deserialize(deserializer)?;
        Ok(Self::intern_in(
            spelling.module,
            spelling.namespace.as_deref(),
            &spelling.name,
        ))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct FunctionId(Handle);
#[cfg(test)]
std::thread_local! {
    pub(crate) static METHOD_INTERN_REQUESTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl FunctionId {
    fn intern(namespace: Option<&str>, owner: Option<&str>, name: &str) -> Self {
        match namespace.and_then(SymbolModule::for_namespace) {
            Some(module) => Self::intern_in(Some(module), None, owner, name),
            None => Self::intern_in(None, namespace, owner, name),
        }
    }
    fn intern_in(
        module: Option<SymbolModule>,
        namespace: Option<&str>,
        owner: Option<&str>,
        name: &str,
    ) -> Self {
        Self::intern_kind(module, namespace, owner, name, SyntheticKind::Source)
    }
    fn intern_kind(
        module: Option<SymbolModule>,
        namespace: Option<&str>,
        owner: Option<&str>,
        name: &str,
        kind: SyntheticKind,
    ) -> Self {
        SymbolInterner::current().with_table_mut(|table| {
            #[cfg(test)]
            {
                table.requests += 1;
            }
            if let Some(module) = module {
                assert_eq!(module.0.owner, table.owner, "foreign module owner");
            }
            table
                .find_function(module, namespace, owner, name, kind)
                .unwrap_or_else(|| table.function_id(module, namespace, owner, name, kind))
        })
    }
    fn spelling(&self) -> FunctionName {
        self.0
            .with_table(|table| table.functions[self.0.index as usize].clone())
    }
    /// Resolved builtin identity, decoded once when its compiler-owned symbol is interned.
    pub(crate) fn builtin(self) -> Option<crate::semantic::intrinsics::FreeBuiltin> {
        self.0
            .with_table(|table| table.builtin_targets.get(&self).copied())
    }
    /// Output semantics cached at interning, including persisted graph restoration.
    pub(crate) fn output(self) -> Option<crate::semantic::intrinsics::OutputBuiltin> {
        self.0
            .with_table(|table| table.output_targets.get(&self).copied())
    }
    pub(crate) fn adt_method(self) -> Option<crate::semantic::intrinsics::AdtMethod> {
        self.0
            .with_table(|table| table.adt_targets.get(&self).copied())
    }

    pub(crate) fn synthetic_free(name: impl AsRef<str>, kind: SyntheticKind) -> Self {
        Self::intern_kind(None, None, None, name.as_ref(), kind)
    }
    pub(crate) fn synthetic_method(
        owner: TypeId,
        name: impl AsRef<str>,
        kind: SyntheticKind,
    ) -> Self {
        let _symbols = owner.0.owner().enter();
        let owner = owner.spelling();
        Self::intern_kind(
            owner.module,
            owner.namespace.as_deref(),
            Some(&owner.name),
            name.as_ref(),
            kind,
        )
    }
    pub(crate) fn synthetic_kind(self) -> SyntheticKind {
        self.0
            .with_table(|table| table.functions[self.0.index as usize].kind)
    }
    /// Erased executable identity; semantic call graphs retain the original.
    pub(crate) fn executable(self) -> Self {
        let replacement = self.0.with_table(|table| {
            let spelling = &table.functions[self.0.index as usize];
            let name = table.names.executable(&spelling.name);
            let owner = spelling
                .owner
                .as_deref()
                .and_then(|owner| table.names.executable(owner));
            (name.is_some() || owner.is_some()).then(|| {
                (
                    spelling.clone(),
                    name.map(str::to_owned),
                    owner.map(str::to_owned),
                )
            })
        });
        let Some((spelling, name, owner)) = replacement else {
            return self;
        };
        let _symbols = self.0.owner().enter();
        Self::intern_in(
            spelling.module,
            spelling.namespace.as_deref(),
            owner.as_deref().or(spelling.owner.as_deref()),
            name.as_deref().unwrap_or(&spelling.name),
        )
    }

    pub fn free(name: impl AsRef<str>) -> Self {
        Self::intern(None, None, name.as_ref())
    }
    pub fn free_from_source_name(name: &str) -> Self {
        match QualifiedName::new(&name).split_last() {
            Some((namespace, name)) => Self::intern(Some(namespace), None, name),
            None => Self::free(name),
        }
    }
    pub fn method(owner: TypeId, name: impl AsRef<str>) -> Self {
        #[cfg(test)]
        METHOD_INTERN_REQUESTS.set(METHOD_INTERN_REQUESTS.get() + 1);
        let _symbols = owner.0.owner().enter();
        let owner = owner.spelling();
        Self::intern_in(
            owner.module,
            owner.namespace.as_deref(),
            Some(&owner.name),
            name.as_ref(),
        )
    }
    /// The callable identity of a lambda body, shared by the checker's
    /// resolved call graph and the backend's effect inventory. Body identities
    /// are process-unique and the spelling is not a legal identifier, so it
    /// cannot collide with a source function.
    pub fn lambda(body: crate::parser::ast::BodyId) -> Self {
        Self::synthetic_free(format!("<lambda {body}>"), SyntheticKind::Lambda)
    }
    // Only diagnostic rendering needs the syntax-session coordinate.
    // Keep the disjoint process range in the actual callable identity.
    pub(crate) fn lambda_ordinal(&self) -> Option<u64> {
        if !self.is_lambda() {
            return None;
        }
        let raw = self.name();
        let id = raw
            .strip_prefix("<lambda ")?
            .strip_suffix('>')?
            .parse::<u64>()
            .ok()?;
        Some(id & u64::from(u32::MAX))
    }
    // Template prechecks have no body index and publish no callable
    // records. Their identities must be distinct within a candidate, but
    // can be reused after it finishes. Indexed bodies use their own slots.
    pub(crate) fn unindexed_lambda(block: Option<crate::parser::ast::BodyId>) -> Self {
        use crate::parser::ast::BodyId;
        let body = SymbolInterner::current().with_table_mut(|table| {
            if table.inserted.is_none() {
                return block.unwrap_or_else(BodyId::fresh);
            }
            let i = table.scratch_used;
            table.scratch_used += 1;
            if i == table.scratch_lambdas.len() {
                table.scratch_lambdas.push(BodyId::fresh());
            }
            table.scratch_lambdas[i]
        });
        Self::lambda(body)
    }
    /// Whether this is the identity of a lambda body ([`Self::lambda`]).
    pub fn is_lambda(&self) -> bool {
        self.synthetic_kind() == SyntheticKind::Lambda
    }
    /// Legacy spelling qualification. Resolved declarations retain their identity;
    /// consumer aliases belong in the scope, not in the canonical symbol.
    pub fn in_namespace(self, namespace: impl AsRef<str>) -> Self {
        let _symbols = self.0.owner().enter();
        if self.module().is_some() {
            return self;
        }
        let name = self.spelling();
        match SymbolModule::for_namespace(namespace.as_ref()) {
            Some(module) => Self::intern_kind(
                Some(module),
                None,
                name.owner.as_deref(),
                &name.name,
                name.kind,
            ),
            None => Self::intern_kind(
                None,
                Some(namespace.as_ref()),
                name.owner.as_deref(),
                &name.name,
                name.kind,
            ),
        }
    }
    /// Attach the declaring module, discarding any consumer-local namespace.
    pub fn in_module(self, module: SymbolModule) -> Self {
        let _symbols = self.0.owner().enter();
        let name = self.spelling();
        Self::intern_kind(
            Some(module),
            None,
            name.owner.as_deref(),
            &name.name,
            name.kind,
        )
    }
    pub fn module(&self) -> Option<SymbolModule> {
        self.spelling().module
    }
    pub fn namespace(&self) -> Option<Arc<str>> {
        let name = self.spelling();
        name.module.map(SymbolModule::namespace).or(name.namespace)
    }
    pub fn owner(&self) -> Option<Arc<str>> {
        self.0
            .with_table(|table| table.functions[self.0.index as usize].owner.clone())
    }
    pub fn name(&self) -> Arc<str> {
        self.0
            .with_table(|table| Arc::clone(&table.functions[self.0.index as usize].name))
    }
    pub fn unqualified_name(&self) -> Option<Arc<str>> {
        self.0.with_table(|table| {
            let name = &table.functions[self.0.index as usize];
            (name.module.is_none() && name.namespace.is_none() && name.owner.is_none())
                .then(|| Arc::clone(&name.name))
        })
    }
    pub fn owner_type(&self) -> Option<TypeId> {
        let _symbols = self.0.owner().enter();
        let name = self.spelling();
        name.owner
            .map(|owner| TypeId::intern_in(name.module, name.namespace.as_deref(), &owner))
    }
    pub fn is_free_named(&self, expected: &str) -> bool {
        let name = self.spelling();
        name.module.is_none()
            && name.namespace.is_none()
            && name.owner.is_none()
            && name.name.as_ref() == expected
    }
    pub fn is_method_of(&self, expected: &str) -> bool {
        let name = self.spelling();
        name.module.is_none() && name.namespace.is_none() && name.owner.as_deref() == Some(expected)
    }
    pub fn remap_imported_item(&self, item: &str, local: &str) -> Option<Self> {
        let _symbols = self.0.owner().enter();
        if self.is_free_named(item) {
            Some(Self::synthetic_free(local, self.synthetic_kind()))
        } else if self.is_method_of(item) {
            Some(Self::synthetic_method(
                TypeId::local(local),
                self.name(),
                self.synthetic_kind(),
            ))
        } else {
            None
        }
    }
    pub fn resolve_self_owner(self, owner: &TypeId) -> Self {
        if self.owner_type().is_some_and(|id| {
            id.0.with_table(|table| table.self_type == Some(id) || table.self_value == Some(id))
        }) {
            Self::synthetic_method(*owner, self.name(), self.synthetic_kind())
        } else {
            self
        }
    }
}
impl From<String> for FunctionId {
    fn from(name: String) -> Self {
        Self::free_from_source_name(&name)
    }
}
impl From<&str> for FunctionId {
    fn from(name: &str) -> Self {
        Self::free_from_source_name(name)
    }
}
impl Default for FunctionId {
    fn default() -> Self {
        Self::free("")
    }
}
impl fmt::Display for FunctionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = self.spelling();
        if let Some(namespace) = self.namespace() {
            write!(f, "{namespace}::")?;
        }
        if let Some(owner) = name.owner {
            write!(f, "{owner}::")?;
        }
        f.write_str(&name.name)
    }
}
impl fmt::Debug for FunctionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(name) = self
            .0
            .try_with_table(|table| table.functions[self.0.index as usize].clone())
        else {
            return write!(f, "FunctionId({:?})", self.0);
        };
        let mut debug = f.debug_struct("FunctionId");
        if let Some(module) = name.module {
            debug.field("module", &*module.spelling());
        }
        debug
            .field("namespace", &name.namespace)
            .field("owner", &name.owner)
            .field("name", &name.name)
            .finish()
    }
}
impl Ord for FunctionId {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.spelling()
            .cmp(&other.spelling())
            .then_with(|| self.0.cmp(&other.0))
    }
}
impl PartialOrd for FunctionId {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl serde::Serialize for FunctionId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serde::Serialize::serialize(&self.spelling(), serializer)
    }
}
impl<'de> serde::Deserialize<'de> for FunctionId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(rename = "FunctionId")]
        struct Name {
            module: Option<SymbolModule>,
            namespace: Option<String>,
            owner: Option<String>,
            name: String,
            #[serde(default)]
            kind: SyntheticKind,
        }
        let name = <Name as serde::Deserialize>::deserialize(deserializer)?;
        Ok(Self::intern_kind(
            name.module,
            name.namespace.as_deref(),
            name.owner.as_deref(),
            &name.name,
            name.kind,
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum SymbolId {
    Type(TypeId),
    Function(FunctionId),
}

/// Canonical cross-file identity. `SymbolId` describes the declaration within
/// a module; `PackageId` and `ModuleId` identify the parsed source file
/// independent of import aliases. Session handles are never serialized.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ResolvedSymbolId {
    pub package: crate::package::PackageId,
    pub module: ModuleId,
    pub symbol: SymbolId,
}

/// Persistent identity carries source identity rather than a session-local
/// package number or the consumer's dependency alias.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ResolvedSymbolRef {
    pub package: crate::package::PackageIdentity,
    pub module: crate::module::ModulePath,
    pub symbol: SymbolId,
}

type CodegenUnitAliases = std::rc::Rc<std::cell::RefCell<IdMap<FunctionId, Option<FunctionId>>>>;

/// One unit's local spellings resolve to canonical function identities.
/// Clones retain immutable alias snapshots while sharing build-wide declarations.
#[derive(Debug, Clone, Default)]
pub struct FunctionScope {
    aliases: std::rc::Rc<IdMap<FunctionId, FunctionId>>,
    /// Backend unit views share a private overlay; ordinary clones remain snapshots.
    unit_aliases: Option<CodegenUnitAliases>,
    frozen_declarations: bool,
    /// Backend spellings are labels for IDs, never input to an ID parser.
    declarations: std::rc::Rc<std::cell::RefCell<HashMap<String, FunctionId>>>,
}

impl FunctionScope {
    pub(crate) fn fork_codegen_unit(&self, frozen_declarations: bool) -> Self {
        assert!(self.unit_aliases.is_none());
        Self {
            aliases: std::rc::Rc::clone(&self.aliases),
            declarations: std::rc::Rc::clone(&self.declarations),
            unit_aliases: Some(Default::default()),
            frozen_declarations,
        }
    }
    fn alias(&self, id: &FunctionId) -> Option<FunctionId> {
        if let Some(unit) = &self.unit_aliases
            && let Some(value) = unit.borrow().get(id)
        {
            return *value;
        }
        self.aliases.get(id).copied()
    }

    fn snapshot_aliases(&self) -> std::rc::Rc<IdMap<FunctionId, FunctionId>> {
        let mut aliases = std::rc::Rc::clone(&self.aliases);
        if let Some(unit) = &self.unit_aliases {
            let unit = unit.borrow();
            if !unit.is_empty() {
                let aliases = std::rc::Rc::make_mut(&mut aliases);
                for (key, value) in unit.iter() {
                    match value {
                        Some(value) => {
                            aliases.insert(*key, *value);
                        }
                        None => {
                            aliases.remove(key);
                        }
                    }
                }
            }
        }
        aliases
    }

    /// Associate an emitted/lookup spelling with its declaration identity.
    pub fn declare(&self, spelling: &str, id: FunctionId) {
        assert!(
            !self.frozen_declarations,
            "attempt to change frozen function declarations"
        );
        let mut declarations = self.declarations.borrow_mut();
        if id.module().is_none() {
            declarations.insert(id.to_string(), id);
        }
        declarations.insert(spelling.to_owned(), id);
    }
    pub fn lookup_id(&self, spelling: &str) -> FunctionId {
        self.resolve(&FunctionId::free(spelling))
    }
    pub(crate) fn declaration_id(&self, spelling: &str) -> FunctionId {
        self.declarations
            .borrow()
            .get(spelling)
            .copied()
            .unwrap_or_else(|| FunctionId::free(spelling))
    }
    pub fn resolve(&self, id: &FunctionId) -> FunctionId {
        self.alias(id).unwrap_or_else(|| {
            if id.module().is_some() {
                return *id;
            }
            self.declarations
                .borrow()
                .get(&id.to_string())
                .copied()
                .unwrap_or(*id)
        })
    }

    pub fn bind(&mut self, alias: FunctionId, canonical: FunctionId) -> Option<FunctionId> {
        let canonical = self.resolve(&canonical);
        if let Some(unit) = &self.unit_aliases {
            let previous = self.alias(&alias);
            unit.borrow_mut().insert(alias, Some(canonical));
            previous
        } else {
            std::rc::Rc::make_mut(&mut self.aliases).insert(alias, canonical)
        }
    }

    pub fn restore(&mut self, alias: FunctionId, previous: Option<FunctionId>) {
        if let Some(unit) = &self.unit_aliases {
            let mut unit = unit.borrow_mut();
            if previous.is_some() || self.aliases.contains_key(&alias) {
                unit.insert(alias, previous);
            } else {
                unit.remove(&alias);
            }
            return;
        }
        if previous.is_none() && !self.aliases.contains_key(&alias) {
            return;
        }
        let aliases = std::rc::Rc::make_mut(&mut self.aliases);
        match previous {
            Some(id) => {
                aliases.insert(alias, id);
            }
            None => {
                aliases.remove(&alias);
            }
        }
    }
}

/// A function-keyed compiler index with string adapters only at AST/linker
/// boundaries. The stored key is always a [`FunctionId`], preventing it from
/// being accidentally queried with a type or module ID.
#[derive(Debug, Clone)]
pub struct FunctionMap<V> {
    values: IdMap<FunctionId, V>,
    scope: FunctionScope,
}

impl<V> Default for FunctionMap<V> {
    fn default() -> Self {
        Self::with_scope(FunctionScope::default())
    }
}

/// Equal maps hold equal entries, aliases and backend spellings, so either
/// one reproduces the other's serialized form exactly.
impl<V: PartialEq> PartialEq for FunctionMap<V> {
    fn eq(&self, other: &Self) -> bool {
        self.values == other.values
            && *self.scope.snapshot_aliases() == *other.scope.snapshot_aliases()
            && *self.scope.declarations.borrow() == *other.scope.declarations.borrow()
    }
}

impl<V: Clone> FunctionMap<V> {
    /// A copy that shares no spelling registry with `self`, as a decoded copy
    /// would not: later `declare` calls on either side stay private to it.
    pub fn detached_clone(&self) -> Self {
        Self {
            values: self.values.clone(),
            scope: FunctionScope {
                unit_aliases: None,
                frozen_declarations: false,
                aliases: self.scope.snapshot_aliases(),
                declarations: std::rc::Rc::new(std::cell::RefCell::new(
                    self.scope.declarations.borrow().clone(),
                )),
            },
        }
    }
}

impl<V> FunctionMap<V> {
    pub fn with_scope(scope: FunctionScope) -> Self {
        Self {
            values: Default::default(),
            scope,
        }
    }

    pub fn scope(&self) -> &FunctionScope {
        &self.scope
    }

    /// Install the resolution snapshot for the unit being compiled.
    pub fn set_scope(&mut self, scope: FunctionScope) {
        self.scope = scope;
    }

    /// Register a declaration; an own declaration shadows a same-named import.
    pub fn insert(&mut self, name: impl AsRef<str>, value: V) -> Option<V> {
        let id = self.scope.declaration_id(name.as_ref());
        self.scope.restore(id, None);
        self.values.insert(id, value)
    }

    pub fn get(&self, name: &str) -> Option<&V> {
        self.values.get(&self.scope.lookup_id(name))
    }

    pub fn get_id(&self, id: &FunctionId) -> Option<&V> {
        self.values.get(&self.scope.resolve(id))
    }

    pub fn contains_key(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    pub fn ids(&self) -> impl Iterator<Item = &FunctionId> {
        self.values.keys()
    }

    pub fn insert_id(&mut self, id: FunctionId, value: V) -> Option<V> {
        self.values.insert(id, value)
    }

    pub fn remove_id(&mut self, id: &FunctionId) -> Option<V> {
        self.values.remove(id)
    }
}

impl<V> Index<&str> for FunctionMap<V> {
    type Output = V;

    fn index(&self, name: &str) -> &Self::Output {
        self.get(name)
            .expect("function is registered in the current scope")
    }
}

impl<V> Index<&String> for FunctionMap<V> {
    type Output = V;

    fn index(&self, name: &String) -> &Self::Output {
        self.index(name.as_str())
    }
}

impl<K: AsRef<str>, V> FromIterator<(K, V)> for FunctionMap<V> {
    fn from_iter<T: IntoIterator<Item = (K, V)>>(iter: T) -> Self {
        let mut map = Self::default();
        for (name, value) in iter {
            map.insert(name, value);
        }
        map
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn method_identity_keeps_namespace_owner_and_name_separate() {
        let id = FunctionId::method(TypeId::from_source_name("net::Client"), "connect");
        assert_eq!(id.namespace().as_deref(), Some("net"));
        assert_eq!(id.owner().as_deref(), Some("Client"));
        assert_eq!(id.name().as_ref(), "connect");
        assert_eq!(id.to_string(), "net::Client::connect");
    }

    #[test]
    fn imported_class_alias_remaps_only_the_owner() {
        let original = FunctionId::method(TypeId::local("Worker"), "heavy");
        let imported = original.remap_imported_item("Worker", "W").unwrap();
        assert_eq!(imported, FunctionId::method(TypeId::local("W"), "heavy"));
    }

    #[test]
    fn persistent_symbol_reference_distinguishes_packages_and_roundtrips() {
        use crate::package::{PackageIdentity, PackageSourceIdentity};
        let a = ResolvedSymbolRef {
            package: PackageIdentity {
                name: "utility".into(),
                version: "1.0.0".into(),
                source: PackageSourceIdentity::Git {
                    url: "https://example.test/a".into(),
                },
                revision: Some("abc".into()),
            },
            module: crate::module::ModulePath("util::format".into()),
            symbol: SymbolId::Function(FunctionId::free("format")),
        };
        let mut b = a.clone();
        b.package.source = PackageSourceIdentity::Git {
            url: "https://example.test/b".into(),
        };
        assert_ne!(a, b);
        for symbol in [a.symbol.clone(), SymbolId::Type(TypeId::local("Formatter"))] {
            let original = ResolvedSymbolRef {
                symbol,
                ..a.clone()
            };
            let json = serde_json::to_string(&original).unwrap();
            assert_eq!(
                serde_json::from_str::<ResolvedSymbolRef>(&json).unwrap(),
                original
            );
            assert!(!json.contains("alias"));
        }
    }

    #[test]
    fn resolved_identity_uses_stable_module_id_not_alias_text() {
        let symbol = SymbolId::Function(FunctionId::free("run"));
        let a = ResolvedSymbolId {
            package: crate::package::PackageId(0),
            module: ModuleId(7),
            symbol: symbol.clone(),
        };
        let b = ResolvedSymbolId {
            package: crate::package::PackageId(0),
            module: ModuleId(7),
            symbol,
        };
        assert_eq!(a, b);
        let other_package = ResolvedSymbolId {
            package: crate::package::PackageId(1),
            ..b
        };
        assert_ne!(a, other_package);
    }
}

#[cfg(test)]
mod function_scope_tests {
    use super::*;

    #[test]
    fn unit_alias_snapshots_are_isolated_but_declarations_are_shared() {
        let global = FunctionScope::default();
        let mut first = global.clone();
        let mut second = global.clone();
        let alias = FunctionId::free("run");
        let a = FunctionId::free("run").in_namespace("a");
        let b = FunctionId::free("run").in_namespace("b");
        first.bind(alias, a);
        let snapshot = first.clone();
        second.bind(alias, b);
        first.restore(alias, None);
        assert_eq!(global.resolve(&alias), alias);
        assert_eq!(first.resolve(&alias), alias);
        assert_eq!(snapshot.resolve(&alias), a);
        assert_eq!(second.resolve(&alias), b);
        global.declare("shared_linker_label", a);
        assert_eq!(snapshot.lookup_id("shared_linker_label"), a);
        assert_eq!(second.lookup_id("shared_linker_label"), a);
    }

    #[test]
    fn declaration_shadowing_changes_only_the_receiving_map() {
        let mut scope = FunctionScope::default();
        let target = FunctionId::free("target");
        scope.bind(FunctionId::free("local"), target);
        let mut first = FunctionMap::with_scope(scope.clone());
        let mut second = FunctionMap::with_scope(scope.clone());
        first.insert_id(target, 1);
        second.insert_id(target, 2);
        first.insert("local", 3);
        assert_eq!(first.get("local"), Some(&3));
        assert_eq!(second.get("local"), Some(&2));
        assert_eq!(scope.lookup_id("local"), target);
    }

    #[test]
    fn aliases_share_identity_and_restore_shadowed_declarations() {
        let mut scope = FunctionScope::default();
        let mut signatures = FunctionMap::with_scope(scope.clone());
        let mut effects = FunctionMap::with_scope(scope.clone());
        signatures.insert("module.target", "String");
        effects.insert("module.target", true);
        signatures.insert("local", "i64");
        let alias = FunctionId::free_from_source_name("local");
        let old = scope.bind(alias, FunctionId::free_from_source_name("module.target"));
        signatures.set_scope(scope.clone());
        effects.set_scope(scope.clone());
        assert_eq!(signatures.get("local"), Some(&"String"));
        assert_eq!(effects.get("local"), Some(&true));
        signatures.insert("module.target", "bool");
        assert_eq!(signatures.get("local"), Some(&"bool"));
        scope.restore(alias, old);
        signatures.set_scope(scope.clone());
        effects.set_scope(scope.clone());
        assert_eq!(signatures.get("local"), Some(&"i64"));
        assert_eq!(effects.get("local"), None);
    }
}

/// Resolved types keep nominal identities separate from source spellings.
pub type SemanticType = crate::parser::ast::Type<TypeId>;

impl From<crate::parser::ast::Type> for SemanticType {
    fn from(ty: crate::parser::ast::Type) -> Self {
        ty.map_names(|name| TypeId::from_source_name(name))
    }
}
impl From<&crate::parser::ast::Type> for SemanticType {
    fn from(ty: &crate::parser::ast::Type) -> Self {
        ty.map_names(|name| TypeId::from_source_name(name))
    }
}

impl SemanticType {
    pub fn to_source(&self) -> crate::parser::ast::Type {
        self.map_names(ToString::to_string)
    }
}

#[cfg(test)]
mod backend_identity_tests {
    use super::*;
    #[test]
    fn twenty_linker_labels_preserve_structured_declaration_identity() {
        // 5 namespaces x 4 declaration kinds: free function, instance/static
        // method, constructor and compiler-generated closure entry.
        for namespace in [
            None,
            Some("one"),
            Some("one::two"),
            Some("under__score"),
            Some("日本"),
        ] {
            for kind in 0..4 {
                let owner = namespace.map_or_else(
                    || TypeId::local("Owner"),
                    |n| TypeId::local("Owner").in_namespace(n),
                );
                let id = match kind {
                    0 => namespace.map_or_else(
                        || FunctionId::free("run"),
                        |n| FunctionId::free("run").in_namespace(n),
                    ),
                    1 => FunctionId::method(owner, "run"),
                    2 => FunctionId::method(owner, "init"),
                    _ => namespace.map_or_else(
                        || FunctionId::free("$lambda.7"),
                        |n| FunctionId::free("$lambda.7").in_namespace(n),
                    ),
                };
                let mut scope = FunctionScope::default();
                let mut signatures = FunctionMap::with_scope(scope.clone());
                let mut effects = FunctionMap::with_scope(scope.clone());
                // A deliberately unrelated linker spelling cannot recover
                // namespace/owner/name by parsing or component splitting.
                scope.declare("arbitrary.$linker.label", id);
                signatures.insert("arbitrary.$linker.label", 42);
                effects.insert("arbitrary.$linker.label", true);
                assert_eq!(signatures.ids().next(), Some(&id));
                assert_eq!(signatures.get_id(&id), Some(&42));
                assert_eq!(effects.get_id(&id), Some(&true));
                assert_eq!(scope.lookup_id("arbitrary.$linker.label"), id);
                let alias = FunctionId::free("local_alias");
                let previous = scope.bind(alias, id);
                signatures.set_scope(scope.clone());
                effects.set_scope(scope.clone());
                assert_eq!(signatures.get_id(&alias), Some(&42));
                assert_eq!(effects.get_id(&alias), Some(&true));
                scope.restore(alias, previous);
                signatures.set_scope(scope.clone());
                effects.set_scope(scope.clone());
                assert_eq!(signatures.get_id(&alias), None);
                assert_eq!(id.namespace().as_deref(), namespace);
                assert_eq!(id.owner().is_some(), matches!(kind, 1 | 2));
            }
        }
    }
}

#[cfg(test)]
mod intern_tests {
    use super::*;

    #[test]
    fn handles_are_eight_bytes_and_preserve_structural_identity() {
        assert_eq!(std::mem::size_of::<TypeId>(), 8);
        assert_eq!(std::mem::size_of::<FunctionId>(), 8);
        let ty = TypeId::from_source_name("ns::Owner");
        assert_eq!(ty, TypeId::local("Owner").in_namespace("ns"));
        let method = FunctionId::method(ty, "call");
        assert_eq!(method.owner_type(), Some(ty));
        assert_ne!(method, FunctionId::free_from_source_name("ns::Owner::call"));
        assert_eq!(method.to_string(), "ns::Owner::call");
    }

    #[test]
    fn artifact_roundtrip_uses_names_not_allocation_order() {
        let source = r#"{"namespace":"日本::nested","owner":"Owner","name":"run"}"#;
        let id: FunctionId = serde_json::from_str(source).unwrap();
        assert_eq!(serde_json::to_string(&id).unwrap(), source);
        assert_eq!(
            id,
            FunctionId::method(TypeId::local("Owner").in_namespace("日本::nested"), "run")
        );
        let source = r#"{"namespace":null,"name":"Item"}"#;
        let id: TypeId = serde_json::from_str(source).unwrap();
        assert_eq!(serde_json::to_string(&id).unwrap(), source);
        assert!(TypeId::local("a") < TypeId::local("z"));
    }

    #[test]
    fn concurrent_sessions_have_independent_handles() {
        let threads: Vec<_> = (0..8)
            .map(|_| {
                std::thread::spawn(|| {
                    (0..500)
                        .map(|i| {
                            FunctionId::method(TypeId::local(format!("intern_test_{i}")), "run")
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let values: Vec<_> = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect();
        assert!(values.windows(2).all(|pair| pair[0] != pair[1]));
    }
}

// Session artifacts preserve resolution scope as well as declaration identity.
impl<V: serde::Serialize> serde::Serialize for FunctionMap<V> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut values: Vec<_> = self.values.iter().collect();
        values.sort_unstable_by_key(|(id, _)| **id);
        let alias_snapshot = self.scope.snapshot_aliases();
        let mut aliases: Vec<_> = alias_snapshot.iter().collect();
        aliases.sort_unstable_by_key(|(id, _)| **id);
        serde::Serialize::serialize(
            &(values, aliases, &*self.scope.declarations.borrow()),
            serializer,
        )
    }
}
impl<'de, V: serde::Deserialize<'de>> serde::Deserialize<'de> for FunctionMap<V> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        type Stored<V> = (
            Vec<(FunctionId, V)>,
            Vec<(FunctionId, FunctionId)>,
            HashMap<String, FunctionId>,
        );
        let (values, aliases, declarations) = Stored::<V>::deserialize(deserializer)?;
        Ok(Self {
            values: values.into_iter().collect(),
            scope: FunctionScope {
                unit_aliases: None,
                frozen_declarations: false,
                aliases: std::rc::Rc::new(aliases.into_iter().collect()),
                declarations: std::rc::Rc::new(std::cell::RefCell::new(declarations)),
            },
        })
    }
}

#[cfg(test)]
mod package_symbol_tests {
    use super::*;

    fn origin(package: usize, path: &str) -> SymbolModule {
        SymbolModule::new(
            crate::package::PackageIdentity {
                name: "utility".into(),
                version: "1.0.0".into(),
                source: crate::package::PackageSourceIdentity::Git {
                    url: format!("https://example.test/package-{package}"),
                },
                revision: Some("abc".into()),
            },
            crate::module::ModulePath(path.into()),
        )
    }

    #[test]
    fn package_symbols_preserve_origin_through_methods_and_artifacts() {
        let a = origin(0, "util::format");
        let b = origin(1, "util::format");
        let first = TypeId::local("Formatter")
            .in_namespace("first_alias")
            .in_module(a);
        let alias = TypeId::local("Formatter")
            .in_namespace("other_alias")
            .in_module(a);
        let other = TypeId::local("Formatter").in_module(b);
        assert_eq!(first, alias);
        assert_ne!(first, other);
        assert_ne!(
            first,
            TypeId::local("Formatter").in_module(origin(0, "other"))
        );
        let method = FunctionId::method(first, "format");
        assert_eq!(method.owner_type(), Some(first));
        assert_ne!(method, FunctionId::method(other, "format"));
        assert_eq!(method.in_namespace("visible"), method);
        assert_eq!(first.in_namespace("visible"), first);
        assert_eq!(
            FunctionId::method(TypeId::local("Self"), "format").resolve_self_owner(&first),
            method
        );
        assert!(
            !FunctionId::free("format")
                .in_module(a)
                .is_free_named("format")
        );
        assert!(!method.is_method_of("Formatter"));
        for id in [
            SymbolId::Type(first),
            SymbolId::Function(method),
            SymbolId::Function(FunctionId::free("format").in_module(a)),
        ] {
            let json = serde_json::to_string(&id).unwrap();
            assert_eq!(serde_json::from_str::<SymbolId>(&json).unwrap(), id);
            assert!(!json.contains("alias"));
            assert!(json.contains("package-0"));
        }
        assert_eq!(std::mem::size_of::<TypeId>(), 8);
        assert_eq!(std::mem::size_of::<FunctionId>(), 8);
    }

    #[test]
    fn same_spelling_functions_do_not_collapse_in_scopes_or_maps() {
        let a = FunctionId::free("format").in_module(origin(0, "util"));
        let b = FunctionId::free("format").in_module(origin(1, "util"));
        let mut scope = FunctionScope::default();
        scope.declare("link_a", a);
        scope.declare("link_b", b);
        // A source spelling with the same display must not override canonical IDs.
        scope.declare("format", FunctionId::free("shadow"));
        scope.bind(FunctionId::free("alias_a"), a);
        scope.bind(FunctionId::free("alias_b"), b);
        let mut map = FunctionMap::with_scope(scope);
        map.insert("link_a", 1);
        map.insert("link_b", 2);
        for restored in [
            map.detached_clone(),
            serde_json::from_str::<FunctionMap<i32>>(&serde_json::to_string(&map).unwrap())
                .unwrap(),
        ] {
            assert_eq!(restored.get_id(&a), Some(&1));
            assert_eq!(restored.get_id(&b), Some(&2));
            assert_eq!(restored.get("alias_a"), Some(&1));
            assert_eq!(restored.get("alias_b"), Some(&2));
            assert_eq!(restored.ids().count(), 2);
        }
    }

    #[test]
    fn repeated_symbols_share_module_handles_across_package_counts() {
        for size in [16, 64, 256, 1024] {
            for packages in [1, 8, size] {
                let mut table = SymbolTable::default();
                let mut modules = HashSet::new();
                let mut symbols = HashSet::new();
                let mut requests = 0;
                for i in 0..size {
                    let module = origin(i % packages, &format!("scaling::m{i}"));
                    modules.insert(module);
                    for _ in 0..8 {
                        let ty = TypeId::local("Formatter").in_module(module);
                        symbols.insert(FunctionId::method(ty, "format"));
                        table.type_id(Some(module), None, "Formatter");
                        table.function_id(
                            Some(module),
                            None,
                            Some("Formatter"),
                            "format",
                            SyntheticKind::Source,
                        );
                        requests += 1;
                    }
                }
                assert_eq!(modules.len(), size);
                assert_eq!(symbols.len(), size);
                assert_eq!(requests, size * 8);
                assert_eq!(table.types.len(), size);
                assert_eq!(table.functions.len(), size);
                assert_eq!(table.strings.len(), 2);
                eprintln!(
                    "symbol modules={size} packages={packages} requests={requests} unique={}",
                    symbols.len()
                );
            }
        }
    }
}

#[cfg(test)]
#[path = "ids_session_tests.rs"]
mod session_tests;

#[cfg(test)]
mod codegen_scope_tests {
    use super::*;
    #[test]
    fn unit_overlay_roundtrip_and_detached_clone_keep_bindings() {
        let mut table = FunctionMap::default();
        table.insert("A", 1);
        table.insert("B", 2);
        let mut base = table.scope().clone();
        base.bind(FunctionId::free("local"), FunctionId::free("A"));
        let mut unit = base.fork_codegen_unit(true);
        unit.bind(FunctionId::free("local"), FunctionId::free("B"));
        table.set_scope(unit.clone());
        let detached = table.detached_clone();
        let decoded: FunctionMap<i32> =
            serde_json::from_str(&serde_json::to_string(&table).unwrap()).unwrap();
        assert_eq!(table, detached);
        assert_eq!(table, decoded);
        unit.restore(FunctionId::free("local"), None);
        assert_eq!(table.get("local"), None);
        assert_eq!(detached.get("local"), Some(&2));
        assert_eq!(decoded.get("local"), Some(&2));
        assert_eq!(base.lookup_id("local"), FunctionId::free("A"));
    }
}

#[cfg(test)]
mod synthetic_identity_tests {
    use super::*;

    #[test]
    fn typed_receiver_identity_preserves_scope_and_roundtrips() {
        for _ in 0..2 {
            let symbols = SymbolInterner::new();
            let _scope = symbols.enter();
            let receiver = TypeId::local("Self");
            assert!(receiver.is_self_type());
            for spelling in ["self", "Selfish", "m::Self", "Self::Member", "Other", ""] {
                assert!(!is_self_type_name(spelling), "{spelling}");
            }
            assert!(!receiver.in_namespace("m").is_self_type());
            let wire = serde_json::to_string(&receiver).unwrap();
            let restored: TypeId = serde_json::from_str(&wire).unwrap();
            assert!(restored.is_self_type());
            let target = TypeId::local("Concrete");
            for name in ["Self", "self"] {
                assert_eq!(
                    FunctionId::method(TypeId::local(name), "run").resolve_self_owner(&target),
                    FunctionId::method(target, "run")
                );
            }
            let ordinary = FunctionId::method(TypeId::local("Selfish"), "run");
            assert_eq!(ordinary.resolve_self_owner(&target), ordinary);
        }
    }

    #[test]
    fn typed_lambda_identity_ignores_spelling_and_survives_rebinding() {
        let lambda = FunctionId::lambda(crate::parser::ast::BodyId::fresh());
        assert!(lambda.is_lambda());
        assert!(!FunctionId::free(lambda.name()).is_lambda());
        assert!(!FunctionId::free("<lambda forged>").is_lambda());
        let ordinary_spelling = FunctionId::synthetic_free("ordinary", SyntheticKind::Lambda);
        assert!(ordinary_spelling.is_lambda());
        assert!(lambda.in_namespace("module").is_lambda());
        let encoded = serde_json::to_string(&lambda).unwrap();
        let other = SymbolInterner::new();
        let _scope = other.enter();
        let restored: FunctionId = serde_json::from_str(&encoded).unwrap();
        assert!(restored.is_lambda());
        assert_eq!(restored.to_string(), lambda.to_string());
        assert_ne!(restored, lambda);
    }

    #[test]
    fn typed_marker_queries_do_not_grow_the_interner() {
        for count in [1, 16, 128, 1024] {
            let symbols = SymbolInterner::new();
            let _scope = symbols.enter();
            let receiver = TypeId::local("Self");
            let lambda = FunctionId::lambda(crate::parser::ast::BodyId::fresh());
            let before = symbols.inner.table.borrow().requests;
            for _ in 0..count {
                assert!(receiver.is_self_type());
                assert!(lambda.is_lambda());
                assert!(is_self_type_name("Self"));
                assert!(!is_self_type_name("unregistered"));
            }
            let table = symbols.inner.table.borrow();
            assert_eq!(table.requests, before);
            assert_eq!(table.types.len(), 2);
            assert_eq!(table.functions.len(), 1);
        }
    }

    #[test]
    fn synthetic_identity_twenty_creation_and_rebinding_perspectives() {
        let owner = TypeId::local("Owner");
        let cases = [
            ("$default$run", SyntheticKind::InterfaceDefault),
            ("$contract$arity2", SyntheticKind::ContractArity),
            ("$contract$into$value", SyntheticKind::ContractInto),
            ("$static$field", SyntheticKind::StaticInitializer),
            ("ordinary", SyntheticKind::Dispatch),
        ];
        for (name, kind) in cases {
            let source = FunctionId::free(name);
            let generated = FunctionId::synthetic_free(name, kind);
            assert_ne!(source, generated);
            assert_eq!(source.synthetic_kind(), SyntheticKind::Source);
            assert_eq!(generated.synthetic_kind(), kind);
            assert_eq!(source.to_string(), generated.to_string());
            assert_eq!(generated.in_namespace("module").synthetic_kind(), kind);
            let method = FunctionId::synthetic_method(owner, name, kind);
            assert_eq!(method.synthetic_kind(), kind);
            assert_ne!(method, FunctionId::method(owner, name));
            assert_eq!(
                method
                    .remap_imported_item("Owner", "Alias")
                    .unwrap()
                    .synthetic_kind(),
                kind
            );
            let bytes = serde_json::to_vec(&method).unwrap();
            assert_eq!(
                serde_json::from_slice::<FunctionId>(&bytes).unwrap(),
                method
            );
        }
        assert_eq!(std::mem::size_of::<FunctionId>(), 8);
    }

    #[test]
    fn synthetic_identity_package_namespace_and_module_are_equal() {
        let module = SymbolModule::new(
            crate::package::PackageIdentity {
                name: "utility".into(),
                version: "1.0.0".into(),
                source: crate::package::PackageSourceIdentity::Git {
                    url: "https://example.test/utility".into(),
                },
                revision: Some("abc".into()),
            },
            crate::module::ModulePath("nested::unit".into()),
        );
        for kind in [
            SyntheticKind::Source,
            SyntheticKind::InterfaceDefault,
            SyntheticKind::ContractArity,
        ] {
            let id = FunctionId::synthetic_method(TypeId::local("Owner"), "method", kind);
            assert_eq!(id.in_namespace(module.namespace()), id.in_module(module));
            let json = serde_json::to_vec(&id.in_module(module)).unwrap();
            let restored: FunctionId = serde_json::from_slice(&json).unwrap();
            assert_eq!(restored.synthetic_kind(), kind);
            assert_eq!(restored.module(), Some(module));
        }
    }

    #[test]
    fn synthetic_identity_kind_queries_do_not_intern_or_allocate_names() {
        let symbols = SymbolInterner::new();
        let _scope = symbols.enter();
        for count in [1, 16, 256, 4096] {
            let ids: Vec<_> = (0..count)
                .map(|i| {
                    FunctionId::synthetic_free(format!("node{i}"), SyntheticKind::ContractArity)
                })
                .collect();
            let requests = symbols.inner.table.borrow().requests;
            for id in ids {
                assert_eq!(id.synthetic_kind(), SyntheticKind::ContractArity);
            }
            assert_eq!(symbols.inner.table.borrow().requests, requests);
        }
    }

    #[test]
    fn synthetic_identity_qualified_generic_provenance() {
        register_monomorph_name("Box$mono$a", "Box", "a");
        register_monomorph_name("Box$mono$b", "Box", "b");
        for namespace in ["$local::module", "alias", "other"] {
            for suffix in ["a", "b"] {
                let name = format!("{namespace}::Box$mono${suffix}");
                assert_eq!(synthetic_name_kind(&name), SyntheticKind::Monomorph);
                assert_eq!(specialization_name(&name), suffix);
                assert_eq!(source_name(&name), format!("{namespace}::Box"));
            }
        }
    }
}
