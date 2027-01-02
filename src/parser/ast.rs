use crate::diagnostics::Span;
use crate::qualified_name::QualifiedName;

mod modifiers;
pub use modifiers::Modifiers;
use modifiers::declaration;

/// Syntax identity, independent of source coordinates. Cloning a checked node
/// preserves its identity; newly constructed syntax always receives a fresh ID,
/// so a rebuilt or synthesized node never inherits another node's checker entry
/// the way a shared `Span` used to.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename = "willow::parser::ExprId")]
pub struct ExprId(u64);

/// The same identity for patterns; `Pattern::id` is what the checker's binding
/// and match tables are keyed by.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename = "willow::parser::PatternId")]
pub struct PatternId(u64);

/// Identity of executable syntax, independent of source spans. Cloning a body
/// preserves its immutable source artifact; new syntax receives a fresh ID.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename = "willow::parser::BodyId")]
pub struct BodyId(u64);
impl BodyId {
    /// Display coordinate in the current syntax session, never an identity.
    pub(crate) fn next_ordinal() -> u64 {
        BODY_IDS.with(|slot| slot.get().next & u64::from(u32::MAX))
    }

    pub(crate) fn raw(self) -> u64 {
        self.0
    }
    pub fn fresh() -> Self {
        // Body identities use a separate typed namespace: registering blocks
        // must not renumber expressions or their stable textual LIR names.
        Self(BODY_IDS.with(|slot| {
            let mut ids = slot.get();
            let id = ids.fresh_from(&NEXT_BODY_RANGE);
            slot.set(ids);
            id
        }))
    }
}

impl std::fmt::Display for BodyId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::fmt::Display for ExprId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The one identity no syntax node may receive: `ExprId::placeholder()` is the
/// temporary that ownership traversals swap into a slot while they move the
/// real node out, so a real node carrying it would alias the placeholder in
/// every checker table keyed by identity. The range allocator hands out ids
/// starting just past it.
const PLACEHOLDER_ID: u64 = 0;

/// Where the process-wide range allocator starts: just past the reserved
/// placeholder, so the first range of the first session never yields it.
const FIRST_RANGE_START: u64 = PLACEHOLDER_ID + 1;
const _: () = assert!(
    FIRST_RANGE_START > PLACEHOLDER_ID,
    "syntax identity ranges must start past the reserved placeholder"
);

// Reserve a disjoint range per session (or direct-parser thread). The hot
// allocation path touches only TLS. A new range also handles counter exhaustion
// without wrapping identities that may survive in cached/prelude syntax.
#[derive(Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
struct NodeIds {
    next: u64,
    end: u64,
}

impl NodeIds {
    fn fresh(&mut self) -> u64 {
        self.fresh_from(&NEXT_NODE_RANGE)
    }

    /// The allocator behind [`NodeIds::fresh`], with the range source passed
    /// in so a test can drive a pristine one from `FIRST_RANGE_START`.
    fn fresh_from(&mut self, next_range: &std::sync::atomic::AtomicU64) -> u64 {
        if self.next == self.end {
            const RANGE: u64 = 1 << 32;
            self.next = next_range
                .fetch_update(
                    std::sync::atomic::Ordering::Relaxed,
                    std::sync::atomic::Ordering::Relaxed,
                    |next| next.checked_add(RANGE),
                )
                .expect("syntax identity namespaces exhausted");
            self.end = self.next + RANGE;
        }
        let id = self.next;
        self.next += 1;
        id
    }
}

static NEXT_BODY_RANGE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(FIRST_RANGE_START);
static NEXT_NODE_RANGE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(FIRST_RANGE_START);

/// Reserve cached identities before constructing any syntax in this session.
pub(crate) fn reserve_cached_ids(ends: [u64; 2]) -> anyhow::Result<()> {
    anyhow::ensure!(
        ends.iter()
            .all(|end| *end > 0 && *end <= u64::MAX - (1 << 32)),
        "invalid cached syntax range"
    );
    NEXT_BODY_RANGE.fetch_max(ends[0], std::sync::atomic::Ordering::Relaxed);
    NEXT_NODE_RANGE.fetch_max(ends[1], std::sync::atomic::Ordering::Relaxed);
    BODY_IDS.with(|slot| slot.set(NodeIds::default()));
    NODE_IDS.with(|slot| slot.set(NodeIds::default()));
    Ok(())
}
pub(crate) fn cached_id_ends() -> [u64; 2] {
    [
        NEXT_BODY_RANGE.load(std::sync::atomic::Ordering::Relaxed),
        NEXT_NODE_RANGE.load(std::sync::atomic::Ordering::Relaxed),
    ]
}

// Allocation caches, not semantic session state: disjoint atomic-reserved ranges
// keep identities unique across independently compiled/retained syntax. AST
// constructors and serde callbacks have no allocator parameter; thread caching
// avoids an atomic operation per node. NodeIdSession scopes/restores both ranges.
thread_local! {
    static BODY_IDS: std::cell::Cell<NodeIds> = const {
        std::cell::Cell::new(NodeIds { next: 0, end: 0 })
    };
    static NODE_IDS: std::cell::Cell<NodeIds> = const {
        std::cell::Cell::new(NodeIds { next: 0, end: 0 })
    };
}

fn fresh_node_id() -> u64 {
    let id = NODE_IDS.with(|slot| {
        let mut ids = slot.get();
        let id = ids.fresh();
        slot.set(ids);
        id
    });
    debug_assert_ne!(
        id, PLACEHOLDER_ID,
        "fresh syntax identity collided with the reserved placeholder"
    );
    id
}

/// Restores the enclosing allocator even after an error or panic. The guard
/// cannot move across threads; syntax IDs themselves remain freely movable.
pub(crate) struct NodeIdSession {
    previous: NodeIds,
    previous_bodies: NodeIds,
    _thread_bound: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl NodeIdSession {
    pub(crate) fn enter() -> Self {
        Self {
            previous: NODE_IDS.with(|slot| slot.replace(NodeIds::default())),
            previous_bodies: BODY_IDS.with(|slot| slot.replace(NodeIds::default())),
            _thread_bound: std::marker::PhantomData,
        }
    }
}

impl Drop for NodeIdSession {
    fn drop(&mut self) {
        NODE_IDS.with(|slot| slot.set(self.previous));
        BODY_IDS.with(|slot| slot.set(self.previous_bodies));
    }
}

impl ExprId {
    pub(crate) fn raw(self) -> u64 {
        self.0
    }
    pub(crate) fn placeholder() -> Self {
        Self(PLACEHOLDER_ID)
    }
    pub fn fresh() -> Self {
        Self(fresh_node_id())
    }
}
impl PatternId {
    pub(crate) fn raw(self) -> u64 {
        self.0
    }
    pub fn fresh() -> Self {
        Self(fresh_node_id())
    }
}

/// `Eq`/`Hash` so a written type can key the checker's normalization table: HIR lowering
/// re-spells an AST annotation with what the
/// checker made of it.
pub enum Type<Name = String> {
    I64,
    I8,
    I16,
    I32,
    U16,
    U32,
    U64,
    Char,
    U8,
    F64,
    Bool,
    String,
    Void,
    Named(Name),
    Array(Box<Type<Name>>),
    /// Statically sized, non-resizable array.
    FixedArray(Box<Type<Name>>, u64),
    Generic(Name, Vec<Type<Name>>),
    /// `fn(T1, T2) -> R`, shareable kind: a function value whose captured
    /// environment is empty or entirely immutable and Send + Sync, so the
    /// value may cross task boundaries. Named functions are this kind.
    ///
    /// Both callable kinds print as `fn(...) -> R` and share ONE runtime
    /// representation: a GC object with native, init, spawn and capability
    /// words, followed by captures. Bit 0 of the native entry tags a no-panic
    /// target; the capability selects native or resumable indirect dispatch.
    /// The code takes the object as a hidden TRAILING argument, which a named
    /// function simply never reads, so a named function needs no wrapper.
    /// The kinds differ only in what the checker knows about the environment:
    /// a `Fn` is usable wherever a [`Type::Closure`] is expected (top-level
    /// subsumption, no conversion code); the reverse is rejected.
    Fn(
        Vec<Type<Name>>,
        Box<Type<Name>>,
        Option<std::sync::Arc<EffectClause>>,
    ),
    /// Reference mode in a callable parameter slot; never a first-class value.
    Reference(Box<Type<Name>>, bool),
    /// `fn(T1, T2) -> R`, task-local kind: the captured environment may hold
    /// mutable or non-Send state, so the value is neither Send nor Sync.
    /// Written `fn(...)` annotations default to this kind outside the
    /// Send-required positions ([`SEND_ONLY_BUILTINS`] arguments).
    Closure(
        Vec<Type<Name>>,
        Box<Type<Name>>,
        Option<std::sync::Arc<EffectClause>>,
    ),
    /// Bottom type — coerces to any type (used for panic/return arms in match)
    Never,
}

/// Builtins whose type arguments must be Send (or Send + Sync): a written
/// `fn(...)` argument of one of these is the shareable callable kind.
pub const SEND_ONLY_BUILTINS: &[&str] = &[
    "Channel",
    "Mutex",
    "RwLock",
    "BlockingCell",
    "BlockingRwCell",
    "Task",
    "JoinHandle",
    "Future",
    "TaskResult",
];

#[path = "integer.rs"]
mod integer;
pub use integer::IntegerLayout;

#[cfg(test)]
thread_local! {
    pub(crate) static HASHED_TYPE_NODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static SERIALIZED_EXPR_NODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static SERIALIZED_TYPE_NODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static REBUILT_TYPE_NODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[path = "effect_clause.rs"]
mod effect_clause;
#[path = "type_tree.rs"]
mod type_tree;
pub use effect_clause::{EffectClause, EffectDecl, EffectName, InteractionRow};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Program {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interaction_syntax: bool,
    /// Compiler-owned nominal identities carried across generic instantiation
    /// scopes. Synthetic aliases cannot be spelled by source programs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub instantiation_types: Vec<(String, crate::semantic::symbols::InstantiationType)>,
    /// Source spelling/position of each explicit type head, recorded once by the parser.
    pub type_uses: Vec<TypeUse>,
    /// Optional `module path;` declaration at the top of the file. The path is
    /// normalized to a `::`-joined canonical form (see ImportDecl.path).
    pub module: Option<ModuleDecl>,
    pub imports: Vec<ImportDecl>,
    pub items: Vec<Item>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TypeUse {
    /// Lexical alias: navigable to its owner, but not an editable owner spelling.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lexical_self: bool,
    pub name: String,
    pub span: Span,
}

/// `module myapp::util;` — the namespace this source file claims to define.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ModuleDecl {
    pub path: String,
    pub span: Span,
}

/// `import math;` or `import math as m;`. The parser expands
/// `import math::{add, sub};` into two ordinary declarations.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ImportDecl {
    pub path: String,
    pub alias: Option<String>,
    pub span: Span,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum Item {
    Effect(EffectDecl),
    Function(FunctionDecl),
    Class(ClassDecl),
    Enum(EnumDecl),
    // Payload consumed by the interface type checker/codegen.
    #[allow(
        dead_code,
        reason = "Retain interface metadata for type checking and serialization"
    )]
    Interface(InterfaceDecl),
}

/// `T: Show + Eq` on a type parameter, written inline (`<T: Show + Eq>`) or in
/// a declaration's `where` clause. Each listed type names an interface the
/// type argument must implement; the generic body may call its methods on `T`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TypeBound {
    pub parameter: String,
    pub interfaces: Vec<Type>,
    pub span: Span,
}

/// The interfaces `parameter` is bounded by, in declaration order.
pub fn bounds_of<'a>(bounds: &'a [TypeBound], parameter: &str) -> &'a [Type] {
    bounds
        .iter()
        .find(|bound| bound.parameter == parameter)
        .map_or(&[], |bound| bound.interfaces.as_slice())
}

/// `interface Animal { fn speak(self) -> String; }`
///
/// An interface is a named set of required instance methods with no bodies,
/// no fields, and no constructors. Classes declare conformance via an
/// `implements` clause. See requirements/willow_interface_requirements.md.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[allow(
    dead_code,
    reason = "Retain interface metadata for type checking and serialization"
)] // fields consumed by the interface type checker
pub struct InterfaceDecl {
    /// Lexically free import spellings from generic defaults, captured during parsing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub default_import_uses: Vec<String>,
    pub name: String,
    pub public: bool,
    /// Generic type parameter names in declaration order (`interface Foo<T, U>`).
    /// Empty for non-generic interfaces.
    pub type_params: Vec<String>,
    /// Interface bounds on `type_params` (`interface Holder<T: Show>`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bounds: Vec<TypeBound>,
    /// Super-interfaces this interface extends (`interface B extends A`),
    /// inheriting their required methods. Names may be `::`
    /// qualified. v1 supports a single super-interface.
    pub extends: Vec<String>,
    pub methods: Vec<InterfaceMethodDecl>,
    /// For a generic interface's concrete instance, the written
    /// instantiation it stands for (`Get<i64>`): `self` in its defaults has
    /// that type. `None` for a declared interface.
    pub instance_of: Option<Type>,
    /// Set by generic expansion on a generic template it keeps as a
    /// declaration: its defaults were abstract-checked against the
    /// pre-expansion templates, which the expanded program no longer has.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub template_checked: bool,
    pub span: Span,
}

/// A built-in negative effect contract on a callable declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum EffectContractKind {
    Uses,
    NoNamed,
    /// A compiler-only body constraint, checked separately from waiting effects.
    Pure,
    Verified,
    /// Stateful VC generation, selected only by `@verified(heap)`.
    VerificationHeap,
    /// `@sending`: every returned value is fresh and unaliased, so the caller
    /// receives exclusive ownership (checked in the callee body).
    Sending,
    NoWait,
    NoBlock,
    NoSuspend,
    NoIo,
    NoFsWrite,
    NoFsRead,
    NoConsole,
    NoNet,
    NoProcess,
    NoOtherIo,

    /// No IO except effects of invoked callback parameters.
    NoIoExceptCallbacks,
    NoPanic,
    NoAlloc,
}

impl EffectContractKind {
    /// For negative guarantees, excluding every I/O category excludes aggregate I/O.
    /// This is not a normalization of possible runtime effects.
    pub fn normalize_forbidden(bits: u16) -> u16 {
        use willow_abi::RuntimeEffects as E;
        if bits & E::IO_CATEGORIES.bits() == E::IO_CATEGORIES.bits() {
            bits | E::MAY_IO.bits()
        } else {
            bits
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Uses => "uses",
            Self::NoNamed => "no_named",
            Self::Pure => "pure",
            Self::Verified => "verified",
            Self::VerificationHeap => "verified_heap",
            Self::Sending => "sending",
            Self::NoWait => "no_wait",
            Self::NoBlock => "no_block",
            Self::NoSuspend => "no_suspend",
            Self::NoIo => "no_io",
            Self::NoFsWrite => "no_fs_write",
            Self::NoFsRead => "no_fs_read",
            Self::NoConsole => "no_console",
            Self::NoNet => "no_net",
            Self::NoProcess => "no_process",
            Self::NoOtherIo => "no_other_io",

            Self::NoIoExceptCallbacks => "no_io_except_callbacks",
            Self::NoPanic => "no_panic",
            Self::NoAlloc => "no_alloc",
        }
    }

    pub fn forbidden(self) -> willow_abi::RuntimeEffects {
        use willow_abi::RuntimeEffects as E;
        match self {
            Self::Pure
            | Self::Verified
            | Self::VerificationHeap
            | Self::Sending
            | Self::Uses
            | Self::NoNamed => E::NONE,
            Self::NoWait => E::MAY_BLOCK.union(E::MAY_SUSPEND),
            Self::NoBlock => E::MAY_BLOCK,
            Self::NoSuspend => E::MAY_SUSPEND,
            Self::NoIo | Self::NoIoExceptCallbacks => E::MAY_IO.union(E::IO_CATEGORIES),
            Self::NoFsWrite => E::IO_FS_WRITE,
            Self::NoFsRead => E::IO_FS_READ,
            Self::NoConsole => E::IO_CONSOLE,
            Self::NoNet => E::IO_NET,
            Self::NoProcess => E::IO_PROCESS,
            Self::NoOtherIo => E::IO_OTHER,

            Self::NoPanic => E::MAY_PANIC.union(E::MAY_CHECKED_PANIC),
            Self::NoAlloc => E::MAY_ALLOCATE,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EffectContract {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interaction: Option<std::sync::Arc<EffectClause>>,
    pub kind: EffectContractKind,
    pub span: Span,
}

impl EffectContract {
    pub fn display_name(&self) -> std::borrow::Cow<'_, str> {
        if let Some(clause) = &self.interaction {
            let names = clause
                .names
                .iter()
                .map(|n| n.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            if self.kind == EffectContractKind::NoNamed {
                return format!("no_{names}").into();
            }
            return clause.source_text().into();
        }
        self.kind.name().into()
    }
}

/// A required method signature inside an interface (no body).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[allow(
    dead_code,
    reason = "Retain interface metadata for type checking and serialization"
)] // fields consumed by the interface type checker
pub struct InterfaceMethodDecl {
    #[serde(default)]
    pub receiver_mutable: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effect_contracts: Vec<EffectContract>,
    pub name: String,
    /// The method's own type parameters (`fn apply<U>(self, ...)`). An
    /// interface declaring one is usable only as a generic bound.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_params: Vec<String>,
    /// Interface bounds on `type_params`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bounds: Vec<TypeBound>,
    pub params: Vec<Param>,
    pub is_static: bool,
    pub return_type: Type,
    /// A default method body (`fn m(self) { ... }`), if provided. Classes that
    /// implement the interface but do not override `m` inherit this body. `None` for a
    /// signature-only (required) method.
    pub default_body: Option<Block>,
    pub span: Span,
}

/// Qualified type path: `Animal` or `animal::Animal`
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum TypePath {
    Local(String),
    Qualified(Vec<String>),
}

impl TypePath {
    pub fn name(&self) -> &str {
        match self {
            TypePath::Local(n) => n,
            TypePath::Qualified(parts) => parts.last().map(|s| s.as_str()).unwrap_or(""),
        }
    }

    /// The source spelling: the local name, or the segments joined as a
    /// qualified name.
    pub fn spelling(&self) -> String {
        match self {
            TypePath::Local(name) => name.clone(),
            TypePath::Qualified(parts) => QualifiedName::from_segments(parts),
        }
    }
}

declaration! {
    pub struct ClassDecl {
        /// Compiler-assigned storage for a bundled ABI declaration; never parsed from user source.
        #[serde(default)]
        pub abi_storage: Option<Type>,
        #[serde(default)]
        pub type_params: Vec<String>,
        /// Interface bounds on `type_params` (`class SortedList<T: Comparable<T>>`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub bounds: Vec<TypeBound>,
        pub name: String,
        modifiers { public => PUBLIC, is_open => OPEN }
        pub base_class: Option<TypePath>,
        /// Interfaces this class declares conformance to via `implements I, J`.
        /// Each entry is a `Type` so generic interfaces (`implements From<E>`) carry
        /// their type arguments. Consumed by the conformance checker.
        pub implements: Vec<Type>,
        /// Original source prefix; desugaring appends inherited contracts. Only
        /// the source entries require import visibility at this declaration site.
        pub source_implements_len: usize,
        /// Source spans of the written `implements` entries, parallel to the
        /// first `source_implements_len` entries; empty for synthesized classes.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub implements_spans: Vec<Span>,
        pub fields: Vec<FieldDecl>,
        pub methods: Vec<MethodDecl>,
        /// `init(self, ...)` constructors. MVP allows at most one.
        /// Empty when the class relies on the implicit memberwise constructor.
        pub constructors: Vec<ConstructorDecl>,
        pub span: Span,
    }
}

impl ClassDecl {
    /// Whether any method declares its own type parameters.
    pub(crate) fn has_generic_methods(&self) -> bool {
        self.methods.iter().any(|m| !m.type_params.is_empty())
    }

    /// The receiver in this declaration's type-parameter scope.
    /// Concrete monomorphizations have no parameters and use their own name.
    pub(crate) fn receiver_type(&self) -> Type {
        if let Some(storage) = &self.abi_storage {
            return storage.clone();
        }
        if self.type_params.is_empty() {
            Type::Named(self.name.clone())
        } else {
            Type::Generic(
                self.name.clone(),
                self.type_params.iter().cloned().map(Type::Named).collect(),
            )
        }
    }
}

declaration! {
    /// An `init(self, params...) { ... }` constructor declaration. No
    /// return type; `self` is bound in the body and omitted from `params`.
    pub struct ConstructorDecl {
        modifiers { public => PUBLIC, protected => PROTECTED }
        pub params: Vec<Param>,
        pub body: Block,
        pub span: Span,
    }
}

declaration! {
    pub struct FieldDecl {
        pub name: String,
        pub ty: Type,
        modifiers {
            public => PUBLIC,
            protected => PROTECTED,
            is_static => STATIC,
            is_mut => MUT,
        }
        /// Required initializer for static properties (MVP); `None` for instance
        /// fields, which are initialized through constructors.
        pub initializer: Option<Expr>,
        /// Retained by signature-only imported declarations after dropping the initializer.
        #[serde(default)]
        pub static_constant: bool,
        pub span: Span,
    }
}

impl FieldDecl {
    pub(crate) fn is_static_constant(&self) -> bool {
        self.static_constant || self.static_array_value().is_some()
    }

    pub(crate) fn static_array_value(&self) -> Option<ConstValue> {
        if !self.is_static() || self.is_mut() {
            return None;
        }
        let value =
            super::decl::const_value(&self.name, &self.ty, self.span, self.initializer.as_ref()?)
                .ok()?;
        matches!(value, ConstValue::Array { .. }).then_some(value)
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MethodConstraint {
    pub parameter: String,
    pub alternatives: Vec<Type>,
}

/// Exact source-body proofs used by bounded storage-operation lowering.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ArrayBodyOptimization {
    #[default]
    None,
    Length,
    Append,
}

declaration! {
    pub struct MethodDecl {
        #[serde(default)]
        pub receiver_mutable: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub effect_contracts: Vec<EffectContract>,
        #[serde(default)]
        pub array_body_optimization: ArrayBodyOptimization,
        /// A finite, declaration-checked domain for this method.
        pub constraint: Option<Box<MethodConstraint>>,
        /// The method's own type parameters (`fn map<U>(self, ...)`). A method
        /// with type parameters is a template: every call site instantiates it.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub type_params: Vec<String>,
        /// Interface bounds on `type_params`, inline or from the `where` clause.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub bounds: Vec<TypeBound>,
        pub name: String,
        modifiers {
            public => PUBLIC,
            protected => PROTECTED,
            is_open => OPEN,
            is_override => OVERRIDE,
            is_static => STATIC,
        }
        pub params: Vec<Param>,
        pub return_type: Type,
        pub body: Block,
        pub span: Span,
        /// True for a default-interface-method body injected into this class by the
        /// desugar. The body is the canonical interface default, so
        /// for a NON-generic interface it is type-checked once at the interface level
        /// and skipped here to avoid duplicate diagnostics; generic-interface
        /// injections are left `false` so they are checked with substituted type args.
        pub is_default_injected: bool,
        /// True for ANY method synthesized by default-interface-method injection,
        /// including the generic and cross-module ones that `is_default_injected`
        /// leaves `false` because their bodies still need checking here.
        ///
        /// Default injection consults local and imported ancestor shapes so only the
        /// highest class that needs a default receives a copy; subclasses inherit it
        /// normally.
        pub is_interface_default: bool,
    }
}

declaration! {
    pub struct FunctionDecl {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub requires: Vec<Expr>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub ensures: Vec<Expr>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub effect_contracts: Vec<EffectContract>,
        #[serde(default)]
        pub type_params: Vec<String>,
        /// Interface bounds on `type_params` (`fn max<T: Comparable<T>>`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub bounds: Vec<TypeBound>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub rust_bridge: Option<Box<crate::rust_bridge_ir::RustBridgeSymbol>>,
        pub name: String,
        modifiers {
            public => PUBLIC,
            #[serde(default, skip_serializing_if = "std::ops::Not::not")]
            inferred_array => INFERRED_ARRAY
        }
        pub params: Vec<Param>,
        pub return_type: Type,
        /// Source range of the explicit return annotation, absent for synthetic functions.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub return_type_span: Option<Box<Span>>,
        pub body: Block,
        pub span: Span,
        /// `Some` for a module-level `const NAME: T = literal;`.
        /// The parser represents a constant as a zero-parameter function whose
        /// body returns the literal, so declaration registration, visibility,
        /// item imports and incremental tracking treat it like any other item;
        /// the checker resolves the bare name as a VALUE of type `T`, and
        /// lowering inlines this literal at each use instead of calling.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub constant: Option<ConstValue>,
    }
}

/// The compile-time value of a module-level `const`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum ConstValue {
    Integer(i128),
    Char(char),
    Float(f64),
    Bool(bool),
    String(String),
    Array {
        element: Type,
        elements: std::sync::Arc<Vec<ConstValue>>,
    },
}

impl ConstValue {
    pub fn ty(&self) -> Type {
        match self {
            Self::Integer(_) => Type::I64,
            Self::Char(_) => Type::Char,
            Self::Float(_) => Type::F64,
            Self::Bool(_) => Type::Bool,
            Self::String(_) => Type::String,
            Self::Array { element, .. } => {
                Type::Generic("FrozenArray".into(), vec![element.clone()])
            }
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Param {
    pub name: String,
    pub ty: Type,
    pub mode: ParamMode,
    /// `@sending name: T`: the caller transfers exclusive ownership of the
    /// argument, and the callee body may treat it as a fresh local.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sending: bool,
    pub span: Span,
    pub type_span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ParamMode {
    Value,
    Reference {
        mutable: bool,
        ampersand_span: Span,
        mut_span: Option<Span>,
    },
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CallArg {
    pub expr: Expr,
    pub mode: CallArgMode,
    pub span: Span,
}

impl CallArg {
    pub fn value(expr: Expr) -> Self {
        Self {
            span: expr.span(),
            expr,
            mode: CallArgMode::Value,
        }
    }
}

impl std::ops::Deref for CallArg {
    type Target = Expr;

    fn deref(&self) -> &Self::Target {
        &self.expr
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CallArgMode {
    Value,
    Reference {
        ampersand_span: Span,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mut_span: Option<Span>,
    },
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Block {
    pub id: BodyId,
    pub stmts: Vec<Stmt>,
    pub span: Span,
}

#[derive(Debug)]
pub enum Stmt {
    Let(LetStmt),
    Assign(AssignStmt),
    FieldAssign(FieldAssignStmt),
    /// `super.init(args...);` — constructor-only base initialization.
    SuperInit(SuperInitStmt),
    /// `ClassName::property = value;` — static property assignment.
    StaticFieldAssign(StaticFieldAssignStmt),
    IndexAssign(IndexAssignStmt),
    If(IfStmt),
    While(WhileStmt),
    /// `break;` — exit the innermost enclosing loop.
    Break(crate::diagnostics::Span),
    /// `continue;` — skip to the next iteration of the innermost loop.
    Continue(crate::diagnostics::Span),
    /// `defer <call>;`, `defer match ... { ... }`, or `defer { ... }` — run the
    /// body when the enclosing scope exits (LIFO; fallthrough/return/`?`/
    /// break/continue, panic unwinding and cancellation).
    /// A direct call's receiver and arguments are evaluated at registration.
    Defer(DeferStmt),
    /// `lock <expr> as [mut] <ident> { ... }` — a compiler-managed critical
    /// section over a `Mutex<T>` or `RwLock<T>`.
    Lock(LockStmt),
    For(ForStmt),
    Return(ReturnStmt),
    Expr(ExprStmt),
}

impl Stmt {
    /// The statement's source span. Debug builds publish it as the runtime
    /// fault site so a fault raised inside a runtime helper (array bounds, a
    /// blocked channel op, an awaited cancelled task) still gets a source
    /// location in `PanicInfo`.
    pub fn span(&self) -> Span {
        match self {
            Stmt::Let(s) => s.span,
            Stmt::Assign(s) => s.span,
            Stmt::FieldAssign(s) => s.span,
            Stmt::SuperInit(s) => s.span,
            Stmt::StaticFieldAssign(s) => s.span,
            Stmt::IndexAssign(s) => s.span,
            Stmt::If(s) => s.span,
            Stmt::While(s) => s.span,
            Stmt::Break(s) | Stmt::Continue(s) => *s,
            Stmt::Defer(s) => s.span,
            Stmt::Lock(s) => s.span,
            Stmt::For(s) => s.span,
            Stmt::Return(s) => s.span,
            Stmt::Expr(s) => s.span,
        }
    }
}

/// Which lock discipline a `lock` statement acquires.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum LockMode {
    /// `lock m as [mut] v { ... }` — exclusive access to a `Mutex<T>`.
    Mutex,
    /// `lock read r as v { ... }` — shared access to an `RwLock<T>`.
    Read,
    /// `lock write r as [mut] v { ... }` — exclusive access to an `RwLock<T>`.
    Write,
    /// Compiler-internal simultaneous acquisition; never a source keyword.
    Group,
}

impl LockMode {
    /// How the statement is spelled in source, for diagnostics.
    pub fn keyword(self) -> &'static str {
        match self {
            Self::Mutex => "lock",
            Self::Read => "lock read",
            Self::Write => "lock write",
            Self::Group => "lock group",
        }
    }

    /// The lock type this mode requires as its target.
    pub fn lock_type_name(self) -> &'static str {
        match self {
            Self::Mutex => "Mutex",
            Self::Read | Self::Write => "RwLock",
            Self::Group => "<lock group>",
        }
    }

    /// Read locks hand out a shared view, so their binding is never writable.
    pub fn allows_mut_binding(self) -> bool {
        !matches!(self, Self::Read)
    }
}

/// `lock <expr> as [mut] <ident> { ... }` — a lexical critical section whose
/// acquisition and release the compiler owns end to end.
///
/// `target` is evaluated exactly once, never re-evaluated when a contended
/// acquisition resumes. The body cannot perform a forbidden waiting
/// operation, and nested locks must be provably ordered.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LockTarget {
    pub mode: LockMode,
    pub target: Expr,
    pub target_span: Span,
    pub binding: String,
    pub binding_span: Span,
    pub mutable: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LockStmt {
    /// Proof-only predicates, scoped over the protected bindings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invariants: Vec<Expr>,
    /// Hand-over-hand traversal. The parser encloses this in a `while true`
    /// so all source flow analyses see an ordinary loop with a fresh loan.
    #[serde(default)]
    pub walk: bool,
    pub additional: Vec<LockTarget>,
    pub mode: LockMode,
    pub target: Expr,
    /// Source range of the whole target, from its first token through the
    /// token before `as`. `target.span()` may name only a trailing token
    /// (a field access is anchored at its field name).
    pub target_span: Span,
    pub binding: String,
    pub binding_span: Span,
    pub mutable: bool,
    pub body: Block,
    pub span: Span,
}

/// One lexical view of the protected slot on an evaluated lock handle.
/// Simultaneous acquisition evaluates all targets before any name is bound.
#[derive(Clone, Copy)]
pub struct LockBinding<'a> {
    pub target: &'a Expr,
    pub name: &'a str,
    pub span: Span,
    pub mode: LockMode,
    pub mutable: bool,
}

impl LockStmt {
    pub fn bindings(&self) -> impl Iterator<Item = LockBinding<'_>> {
        std::iter::once(LockBinding {
            target: &self.target,
            name: &self.binding,
            span: self.binding_span,
            mode: self.mode,
            mutable: self.mutable && self.mode.allows_mut_binding(),
        })
        .chain(self.additional.iter().map(|m| LockBinding {
            target: &m.target,
            name: &m.binding,
            span: m.binding_span,
            mode: m.mode,
            mutable: m.mutable && m.mode.allows_mut_binding(),
        }))
    }

    /// `lock <target> as [mut] <binding>` without the body — the part a
    /// diagnostic should underline, since `span` covers the whole critical
    /// section and would render as a page-wide caret run.
    pub fn header_span(&self) -> Span {
        Span::in_file(
            self.span.file_id,
            self.span.start,
            self.binding_span.end,
            self.span.line,
            self.span.col,
        )
    }

    /// Stable synthetic key for the async-frame slot holding the evaluated lock
    /// target. The target is evaluated once, before the task
    /// can park, so the handle has to survive the park in the frame rather than
    /// on the native stack.
    pub fn handle_frame_key(&self) -> Span {
        self.synthetic_frame_key(1)
    }

    /// Stable synthetic key for the async-frame slot holding this acquisition's
    /// registration token. `release`/`commit` prove ownership with it, so a
    /// resumed poll — or the cancel entry — must be able to read it back.
    pub fn token_frame_key(&self) -> Span {
        self.synthetic_frame_key(2)
    }

    /// Stable synthetic key for the async-frame slot holding this acquisition's
    /// PHASE: `0` until the protected value has been loaded into its binding
    /// slot, `1` from then until the value is committed back.
    ///
    /// The cancellation entry needs it. A non-null
    /// handle alone does not mean the cancelled task owns the lock: it is also
    /// non-null while the task is queued, and while a release has already
    /// handed ownership over but the resumed poll has not consumed the handoff
    /// yet. In that last phase the task IS the owner, so an unconditional
    /// commit would publish whatever the binding slot happens to hold — a
    /// value the critical section never produced.
    pub fn phase_frame_key(&self) -> Span {
        self.synthetic_frame_key(3)
    }

    /// Distinct from `span`, `header_span`, `binding_span`, and every span the
    /// body can produce: only the column is perturbed, and no real token starts
    /// at `span.start` with a different column.
    fn synthetic_frame_key(&self, nonce: usize) -> Span {
        Span::in_file(
            self.span.file_id,
            self.span.start,
            self.span.end,
            self.span.line,
            self.span.col + nonce,
        )
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LetStmt {
    #[serde(default)]
    pub synthetic_kind: crate::qualified_name::SyntheticKind,
    #[serde(default)]
    pub type_span: Option<Span>,
    pub name: String,
    pub mutable: bool,
    pub ty: Option<Type>,
    pub init: Expr,
    pub span: Span,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AssignStmt {
    pub name: String,
    pub value: Expr,
    pub span: Span,
}

/// `object.field = value;` — field assignment through self or any object.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FieldAssignStmt {
    pub target_span: Span,
    pub object: Expr,
    pub field: String,
    pub value: Expr,
    pub span: Span,
}

/// `super.init(args...);` — calls the base class constructor from inside an
/// `init` body. The type checker enforces placement and visibility.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SuperInitStmt {
    pub args: Vec<CallArg>,
    pub span: Span,
}

/// `ClassName::property = value;` — assignment to a `static mut` property. `class` may be
/// module-qualified or `Self`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct StaticFieldAssignStmt {
    pub class: String,
    pub field: String,
    pub value: Expr,
    pub span: Span,
}

/// `array[index] = value;` — array element assignment.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct IndexAssignStmt {
    pub array: Expr,
    pub index: Expr,
    pub value: Expr,
    pub span: Span,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct IfStmt {
    pub cond: Expr,
    pub then_block: Block,
    pub else_block: Option<Block>,
    pub span: Span,
}

impl IfStmt {
    /// Standalone lexical blocks use this representation. Source walks can
    /// treat it as straight-line code because there is no skipped else body.
    pub(crate) fn is_unconditional_scope(&self) -> bool {
        self.else_block.is_none() && matches!(self.cond.kind, ExprKind::Bool { value: true })
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DeferStmt {
    pub body: DeferBody,
    pub span: Span,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum DeferBody {
    /// The parser accepts an expression here so the type checker can issue
    /// E0905 for unsupported forms. Valid forms are a direct call/print or a
    /// `match` or `select` expression.
    Expr(Expr),
    Block(Block),
}

impl DeferBody {
    pub fn span(&self) -> Span {
        match self {
            Self::Expr(expr) => expr.span(),
            Self::Block(block) => block.span,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WhileStmt {
    pub cond: Expr,
    #[serde(default)]
    pub invariants: Vec<Expr>,
    #[serde(default)]
    pub variant: Option<Expr>,
    pub body: Block,
    pub span: Span,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ForStmt {
    #[serde(default)]
    pub invariants: Vec<Expr>,
    #[serde(default)]
    pub variant: Option<Expr>,
    pub name: String,
    pub name_span: Span,
    pub iterable: Expr,
    pub body: Block,
    pub span: Span,
}

impl ForStmt {
    /// Stable synthetic keys for compiler-managed loop state in async frames.
    pub fn iter_frame_key(&self) -> Span {
        Span::in_file(
            self.span.file_id,
            self.span.start,
            self.span.end,
            self.span.line,
            self.span.col + 1,
        )
    }

    pub fn index_frame_key(&self) -> Span {
        Span::in_file(
            self.span.file_id,
            self.span.start,
            self.span.end,
            self.span.line,
            self.span.col + 2,
        )
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ReturnStmt {
    pub value: Option<Expr>,
    pub span: Span,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ExprStmt {
    pub expr: Expr,
    pub span: Span,
}

/// An expression has one identity and source location, independent of its kind.
#[derive(Debug)]
pub struct Expr<T = ExprKind> {
    pub kind: T,
    pub span: Span,
    pub id: ExprId,
}

impl<T> Expr<T> {
    /// Borrow or replace the payload without changing this node's identity.
    pub fn with_kind<U>(&self, kind: U) -> Expr<U> {
        Expr {
            kind,
            span: self.span,
            id: self.id,
        }
    }
}
impl<T> std::ops::Deref for Expr<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.kind
    }
}
impl<T> Copy for Expr<&T> {}
impl<T> Clone for Expr<&T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl Clone for Expr<LambdaExpr> {
    fn clone(&self) -> Self {
        self.with_kind(self.kind.clone())
    }
}
impl Clone for Expr<MethodCallExpr> {
    fn clone(&self) -> Self {
        self.with_kind(self.kind.clone())
    }
}

#[derive(Debug)]
pub enum ExprKind {
    Integer {
        value: i128,
    },
    Char {
        value: char,
    },
    Float {
        value: f64,
    },
    Bool {
        value: bool,
    },
    String {
        value: String,
    },
    Var {
        name: String,
    },
    Binary {
        data: Box<BinaryExpr>,
    },
    Unary {
        data: Box<UnaryExpr>,
    },
    Call {
        data: Box<CallExpr>,
    },
    /// `obj.field`
    FieldAccess {
        object: Box<Expr>,
        field: String,
    },
    /// `obj.method(args)`
    MethodCall {
        data: Box<MethodCallExpr>,
    },
    /// `ClassName::method(args)` — static/constructor call
    StaticCall {
        data: Box<StaticCallExpr>,
    },
    /// `ClassName::property` — static property read. No parens; the
    /// value is loaded from the class's static global storage.
    StaticField {
        data: StaticFieldExpr,
    },
    /// `new ClassName(args...)` — object construction via a constructor. Resolves to an
    /// explicit `init` or an implicit memberwise
    /// constructor.
    New {
        data: Box<NewExpr>,
    },
    /// `ClassName { field: value, ... }`
    ObjectLiteral {
        data: Box<ObjectLiteralExpr>,
    },
    /// `select { ... }` readiness cases and their executable bodies
    Select {
        data: SelectExpr,
    },
    Print {
        expr: Box<Expr>,
        newline: bool,
    },
    Ternary {
        data: Box<TernaryExpr>,
    },
    /// `start..end` — half-open i64 range for `for` loops
    Range {
        data: Box<RangeExpr>,
    },
    /// `|params| expr` or `|params| { block }` — anonymous function. It is a
    /// `fn` value when it captures nothing and a `closure` value when it does; the two are
    /// different types.
    Lambda {
        data: Box<LambdaExpr>,
    },
    Match {
        data: Box<MatchExpr>,
    },
    /// `expr?` — propagate Result::Err early (the ? operator)
    TryPropagate {
        expr: Box<Expr>,
    },
    /// `[a, b, c]` — array literal
    ArrayLiteral {
        elements: Vec<Expr>,
    },
    /// `arr[index]` — array index access
    Index {
        array: Box<Expr>,
        index: Box<Expr>,
    },
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LambdaExpr {
    pub params: Vec<LambdaParam>,
    pub return_type: Option<Type>,
    pub body: LambdaBody,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LambdaParam {
    pub name: String,
    pub ty: Option<Type>,
    pub span: Span,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum LambdaBody {
    Expr(Box<Expr>),
    Block(Block),
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TernaryExpr {
    pub condition: Expr,
    pub then_expr: Expr,
    pub else_expr: Expr,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RangeExpr {
    pub start: Expr,
    pub end: Expr,
}

/// `ClassName::property` — a static property read. `class` may be
/// module-qualified (e.g. `geom::Config`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct StaticFieldExpr {
    pub class: String,
    pub field: String,
}

/// `new ClassName(args...)` object construction.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct NewExpr {
    pub class_name: String,
    pub type_args: Vec<Type>,
    pub args: Vec<CallArg>,
}

impl Expr {
    pub(crate) fn take(&mut self) -> Self {
        std::mem::replace(self, super::ownership::placeholder_expr())
    }

    pub fn id(&self) -> ExprId {
        self.id
    }

    /// The `spawn` keyword in front of this call, when it has one.
    pub fn spawn_keyword(&self) -> Option<Span> {
        match self {
            Expr {
                kind: ExprKind::Call { data: c },
                ..
            } => c.spawn,
            Expr {
                kind: ExprKind::MethodCall { data: m },
                ..
            } => m.spawn,
            Expr {
                kind: ExprKind::StaticCall { data: s },
                ..
            } => s.spawn,
            _ => None,
        }
    }

    pub fn span(&self) -> Span {
        self.span
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BinaryExpr {
    pub op: BinOp,
    pub lhs: Expr,
    pub rhs: Expr,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UnaryExpr {
    pub op: UnaryOp,
    pub expr: Expr,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CallExpr {
    #[serde(default)]
    pub type_args: Vec<Type>,
    pub callee: String,
    pub args: Vec<CallArg>,
    /// Span of a leading `spawn` keyword: the call starts its callee
    /// as a task (`spawn f(args)`). `None` for an ordinary call.
    #[serde(default)]
    pub spawn: Option<Span>,
}

/// Immutable member token. Its spelling and lexical classification travel together
/// through AST clones. The serialized syntax keeps the original string format.
#[derive(Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(from = "String")]
pub struct MethodSpelling {
    text: Box<str>,
    kind: crate::semantic::intrinsics::MethodName,
}

impl serde::Serialize for MethodSpelling {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.text)
    }
}

impl From<String> for MethodSpelling {
    fn from(text: String) -> Self {
        Self {
            kind: crate::semantic::intrinsics::MethodName::classify(&text),
            text: text.into_boxed_str(),
        }
    }
}

impl From<&str> for MethodSpelling {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

impl MethodSpelling {
    /// Construct a compiler-generated call with its known builtin token.
    pub(crate) fn fixed(kind: crate::semantic::intrinsics::MethodName) -> Self {
        Self {
            text: kind.fixed_spelling().expect("fixed builtin member").into(),
            kind,
        }
    }

    pub(crate) fn kind(&self) -> crate::semantic::intrinsics::MethodName {
        self.kind
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }
}

impl AsRef<str> for MethodSpelling {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl std::ops::Deref for MethodSpelling {
    type Target = str;
    fn deref(&self) -> &str {
        &self.text
    }
}

impl std::fmt::Debug for MethodSpelling {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.text, f)
    }
}

impl std::fmt::Display for MethodSpelling {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MethodCallExpr {
    pub object: Expr,
    pub method: MethodSpelling,
    /// Explicit method type arguments (`x.map<String>(f)`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_args: Vec<Type>,
    pub args: Vec<CallArg>,
    /// Span of a leading `spawn` keyword: the call starts its callee
    /// as a task (`spawn f(args)`). `None` for an ordinary call.
    #[serde(default)]
    pub spawn: Option<Span>,
    /// First token of the postfix chain that ends in this call, including an
    /// opening parenthesis around the receiver: where a `spawn` prefix goes.
    /// `None` for compiler-built calls.
    #[serde(default)]
    pub chain_start: Option<Span>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct StaticCallExpr {
    pub class: String,
    pub type_args: Vec<Type>,
    pub method: String,
    /// Explicit type arguments of a generic method (`Box<i64>::pair<i64, String>(..)`);
    /// `type_args` are the class's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub method_type_args: Vec<Type>,
    pub args: Vec<CallArg>,
    /// Exact member token, even when qualifier or arguments use the same name.
    pub method_span: Span,
    /// Span of a leading `spawn` keyword: the call starts its callee
    /// as a task (`spawn f(args)`). `None` for an ordinary call.
    #[serde(default)]
    pub spawn: Option<Span>,
}

impl StaticCallExpr {
    /// `Path::Member` written without parentheses: the parser reads an
    /// uppercase member as a fieldless enum variant, so this is also how a
    /// module's `const` (`config::LIMIT`, constant resolution) arrives. The call
    /// span ends at the member token exactly when no argument list follows.
    pub fn is_bare_member(&self, span: Span) -> bool {
        self.args.is_empty() && span.end == self.method_span.end
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ObjectLiteralExpr {
    #[serde(default)]
    pub type_args: Vec<Type>,
    pub class: String,
    pub fields: Vec<ObjectLiteralField>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ObjectLiteralField {
    pub name: String,
    pub value: Expr,
    pub span: Span,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SelectExpr {
    pub cases: Vec<SelectCase>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SelectCase {
    pub kind: SelectCaseKind,
    pub body: Block,
    pub span: Span,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum SelectCaseKind {
    /// `v = ch.recv() => { ... }` — ready when the channel has a value or is
    /// closed (closed-empty selection raises when the receive executes).
    /// `closed_aware` is the `v = ch.recv_opt()` form: `v: Option<T>`, `None`
    /// when the case ran because the channel closed.
    Recv {
        binding: String,
        channel: Expr,
        #[serde(default)]
        closed_aware: bool,
    },
    /// `ch.send(x) => { ... }` — ready immediately for an (unbounded) channel.
    Send { channel: Expr, value: Expr },
    /// `sleep(ms) => { ... }` — ready once `ms` milliseconds have elapsed
    /// since select entry (deadline fixed at entry; select deadline handling).
    Timeout { millis: Expr },
    /// `let v = t.join() => { ... }` — ready when the task reaches a terminal
    /// state; the binding takes the task result. `cancel_aware` is the
    /// `t.join_result()` form, which binds `Result<T, Cancelled>` instead of
    /// panicking on cancellation, exactly as outside `select`.
    Join {
        binding: String,
        task: Expr,
        #[serde(default)]
        cancel_aware: bool,
    },
    /// `default => { ... }` — runs when no other case is ready (non-blocking).
    Default,
}

impl SelectCaseKind {
    /// The first operand evaluated at select entry. For sends the value
    /// is evaluated next, but only a successful commit transfers it.
    pub(crate) fn readiness_operand(&self) -> Option<&Expr> {
        match self {
            Self::Recv { channel, .. } | Self::Send { channel, .. } => Some(channel),
            Self::Timeout { millis } => Some(millis),
            Self::Join { task, .. } => Some(task),
            Self::Default => None,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct EnumDecl {
    pub name: String,
    pub public: bool,
    /// Generic type parameter names, e.g. `["T"]` for `Option<T>`.
    pub type_params: Vec<String>,
    /// Interface bounds on `type_params` (`enum Tree<T: Show>`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bounds: Vec<TypeBound>,
    pub variants: Vec<EnumVariant>,
    pub span: Span,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct EnumVariant {
    pub name: String,
    pub payload: Vec<Type>,
    pub span: Span,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum Pattern {
    Wildcard(Span, PatternId),
    Binding {
        name: String,
        span: Span,
        id: PatternId,
    },
    LiteralBool(bool, Span, PatternId),
    LiteralInt(i128, Span, PatternId),
    LiteralChar(char, Span, PatternId),
    LiteralString(String, Span, PatternId),
    /// `Color::Red` — fieldless enum variant
    EnumVariant {
        enum_name: String,
        variant: String,
        variant_span: Span,
        span: Span,
        id: PatternId,
    },
    /// `Shape::Circle(r)` or `Shape::Rectangle(w, h)` — associated value enum
    /// variant. Each payload position is itself a pattern, so `Some(Ok(v))` or
    /// `Pair(_, Color::Red)` nest; `enum_name` is empty for a bare `Ok(v)`,
    /// which the checker resolves against the scrutinee type.
    EnumVariantTuple {
        enum_name: String,
        variant: String,
        fields: Vec<Pattern>,
        variant_span: Span,
        span: Span,
        id: PatternId,
    },
    /// `Dog(d)` — downcast an interface-typed scrutinee to the concrete class
    /// `Dog`, binding `d: Dog` in the arm. `binding` may be `_`
    /// to match the type without binding.
    ClassDowncast {
        class_name: String,
        binding: String,
        span: Span,
        id: PatternId,
    },
}

impl Pattern {
    pub fn id(&self) -> PatternId {
        match self {
            Self::Wildcard(_, id)
            | Self::LiteralBool(_, _, id)
            | Self::LiteralString(_, _, id)
            | Self::LiteralChar(_, _, id)
            | Self::LiteralInt(_, _, id)
            | Self::Binding { id, .. }
            | Self::EnumVariant { id, .. }
            | Self::EnumVariantTuple { id, .. }
            | Self::ClassDowncast { id, .. } => *id,
        }
    }

    pub fn id_mut(&mut self) -> &mut PatternId {
        match self {
            Self::Wildcard(_, id)
            | Self::LiteralBool(_, _, id)
            | Self::LiteralString(_, _, id)
            | Self::LiteralChar(_, _, id)
            | Self::LiteralInt(_, _, id)
            | Self::Binding { id, .. }
            | Self::EnumVariant { id, .. }
            | Self::EnumVariantTuple { id, .. }
            | Self::ClassDowncast { id, .. } => id,
        }
    }

    pub fn span(&self) -> Span {
        match self {
            Pattern::Binding { span, .. }
            | Pattern::EnumVariant { span, .. }
            | Pattern::EnumVariantTuple { span, .. }
            | Pattern::ClassDowncast { span, .. } => *span,
            Pattern::Wildcard(s, _)
            | Pattern::LiteralBool(_, s, _)
            | Pattern::LiteralString(_, s, _)
            | Pattern::LiteralChar(_, s, _)
            | Pattern::LiteralInt(_, s, _) => *s,
        }
    }

    /// The payload sub-patterns directly inside this one.
    pub fn fields(&self) -> &[Pattern] {
        match self {
            Self::EnumVariantTuple { fields, .. } => fields,
            _ => &[],
        }
    }

    /// Every name this pattern binds, outermost first and left to right, with
    /// the span of the sub-pattern that binds it. `_` is a hole, not a name.
    /// Iterative, so the walk costs no native stack per nesting level.
    pub fn bindings(&self) -> Vec<(&str, Span)> {
        let mut out = Vec::new();
        let mut pending = vec![self];
        while let Some(pattern) = pending.pop() {
            match pattern {
                Self::Binding { name, span, .. } => out.push((name.as_str(), *span)),
                Self::ClassDowncast { binding, span, .. } if binding != "_" => {
                    out.push((binding.as_str(), *span));
                }
                Self::EnumVariantTuple { fields, .. } => pending.extend(fields.iter().rev()),
                _ => {}
            }
        }
        out
    }

    /// The source name of every binding `resolved` (the checker's reading of
    /// this pattern) introduces, in `resolved.bindings()` order. Positions
    /// the checker read as payload-free variants (`None` inside `Some(..)`)
    /// bind nothing, so they are skipped rather than misaligned.
    pub fn source_bindings<'a>(&'a self, resolved: &Pattern) -> Vec<&'a String> {
        let mut out = Vec::new();
        let mut pending = vec![(self, resolved)];
        while let Some((source, resolved)) = pending.pop() {
            match (source, resolved) {
                (Self::Binding { name, .. }, Self::Binding { .. }) => out.push(name),
                (Self::ClassDowncast { binding, .. }, Self::ClassDowncast { .. })
                    if binding != "_" =>
                {
                    out.push(binding);
                }
                // `Some(x)` read as a variant binds `x`; `Some(None)` read as
                // a variant holding a fieldless variant binds nothing.
                (
                    Self::ClassDowncast { binding, .. },
                    Self::EnumVariantTuple { fields: read, .. },
                ) if binding != "_" && matches!(read.as_slice(), [Self::Binding { .. }]) => {
                    out.push(binding);
                }
                (
                    Self::EnumVariantTuple { fields, .. },
                    Self::EnumVariantTuple { fields: read, .. },
                ) => {
                    pending.extend(fields.iter().zip(read).rev());
                }
                _ => {}
            }
        }
        out
    }

    /// A copy of this node without its payload sub-patterns, for rebuilding
    /// a resolved tree without cloning the subtrees being replaced.
    pub fn without_fields(&self) -> Self {
        match self {
            Self::EnumVariantTuple {
                enum_name,
                variant,
                variant_span,
                span,
                id,
                ..
            } => Self::EnumVariantTuple {
                enum_name: enum_name.clone(),
                variant: variant.clone(),
                variant_span: *variant_span,
                fields: Vec::new(),
                span: *span,
                id: *id,
            },
            other => other.clone(),
        }
    }

    /// Whether this (resolved) pattern matches every value without a test:
    /// a name or `_`. Tuples of those are irrefutable too, but still take
    /// the tag test that lowering emits, so they are not "test-free".
    pub fn is_irrefutable_shape(&self) -> bool {
        matches!(self, Self::Wildcard(..) | Self::Binding { .. })
    }

    /// Whether any payload position holds a refutable or binding-free
    /// sub-pattern other than a plain name or `_`, i.e. whether this pattern
    /// needs more than one tag test.
    pub fn is_nested(&self) -> bool {
        self.fields()
            .iter()
            .any(|field| !matches!(field, Self::Binding { .. } | Self::Wildcard(..)))
    }
}

/// Source-like spelling: `E::V(a, (b, _))`, `Some(None)`, `Dog(d)`.
/// Iterative, so deep patterns cost no native stack.
impl std::fmt::Display for Pattern {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        enum Part<'a> {
            Pattern(&'a Pattern),
            Text(&'static str),
        }
        let mut stack = vec![Part::Pattern(self)];
        while let Some(part) = stack.pop() {
            let pattern = match part {
                Part::Text(text) => {
                    f.write_str(text)?;
                    continue;
                }
                Part::Pattern(pattern) => pattern,
            };
            match pattern {
                Self::Wildcard(..) => f.write_str("_")?,
                Self::Binding { name, .. } => f.write_str(name)?,
                Self::LiteralBool(value, ..) => write!(f, "{value}")?,
                Self::LiteralInt(value, ..) => write!(f, "{value}")?,
                Self::LiteralChar(value, ..) => write!(f, "{value:?}")?,
                Self::LiteralString(value, ..) => write!(f, "{value:?}")?,
                Self::EnumVariant {
                    enum_name, variant, ..
                } if enum_name.is_empty() => f.write_str(variant)?,
                Self::EnumVariant {
                    enum_name, variant, ..
                } => write!(f, "{enum_name}::{variant}")?,
                Self::ClassDowncast {
                    class_name,
                    binding,
                    ..
                } => write!(f, "{class_name}({binding})")?,
                Self::EnumVariantTuple {
                    enum_name,
                    variant,
                    fields,
                    ..
                } => {
                    if super::tuples::is_tuple(enum_name) {
                        f.write_str("(")?;
                        stack.push(Part::Text(if fields.len() == 1 { ",)" } else { ")" }));
                    } else {
                        if !enum_name.is_empty() {
                            write!(f, "{enum_name}::")?;
                        }
                        write!(f, "{variant}(")?;
                        stack.push(Part::Text(")"));
                    }
                    for (i, field) in fields.iter().enumerate().rev() {
                        stack.push(Part::Pattern(field));
                        if i > 0 {
                            stack.push(Part::Text(", "));
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

/// One condition of a match arm after its pattern matched: `if cond`, or one
/// `let P = e` link of an `if let ... && let ...` chain. Steps run in order,
/// see the bindings of earlier steps, and a failing step falls through to the
/// next arm exactly as a false guard does.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[allow(
    clippy::large_enum_variant,
    reason = "Inline guard syntax avoids another allocation; full-range integer literals increase alignment"
)]
pub enum Guard {
    If(Expr),
    Let(LetGuard),
}

/// `let pattern = scrutinee` inside a let chain.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LetGuard {
    pub pattern: Pattern,
    pub scrutinee: Expr,
    pub span: Span,
}

impl Guard {
    /// The expression this step evaluates.
    pub fn expr(&self) -> &Expr {
        match self {
            Self::If(expr) => expr,
            Self::Let(step) => &step.scrutinee,
        }
    }

    pub fn expr_mut(&mut self) -> &mut Expr {
        match self {
            Self::If(expr) => expr,
            Self::Let(step) => &mut step.scrutinee,
        }
    }

    pub fn pattern(&self) -> Option<&Pattern> {
        match self {
            Self::If(_) => None,
            Self::Let(step) => Some(&step.pattern),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum MatchBody {
    Expr(Box<Expr>),
    Block(Block),
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MatchArm {
    pub pattern: Pattern,
    /// `pattern if guard => body`, and the remaining links of an
    /// `if let A = x && let B = y && cond` chain. Evaluated in order after the
    /// pattern's bindings are in scope; a failing step falls through to the
    /// next arm, so a guarded arm never counts toward exhaustiveness.
    pub guard: Vec<Guard>,
    pub body: MatchBody,
    pub span: Span,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MatchExpr {
    /// Unterminated match statement at the end of a source match-arm block.
    #[serde(default)]
    pub block_arm_tail: bool,
    pub scrutinee: Box<Expr>,
    pub arms: Vec<MatchArm>,
    /// The surface syntax this `match` was written as. `if let` / `while let`
    /// are parsed into a `match` whose last arm is a synthetic `_`; only diagnostics look at this.
    ///
    pub source: MatchSource,
}

/// Which surface form produced a [`MatchExpr`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum MatchSource {
    #[default]
    Match,
    /// `if let P = e { .. } [else { .. }]` → `match e { P => { .. }, _ => { .. } }`.
    IfLet,
    /// `while let P = e { .. }` → `while true { match e { P => { .. }, _ => { break; } } }`.
    WhileLet,
    /// Destructuring let's remainder: a binding scope, not a source block.
    TupleLet,
    /// `let P = e else { diverge };` → `match e { P => { rest }, _ => { diverge } }`.
    /// The first arm is the rest of the enclosing block.
    LetElse,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    /// `**`. Right-associative and tighter than `*` and unary negation, so
    /// `-2 ** 2` is `-(2 ** 2)` and `2 ** 3 ** 2` is `2 ** (3 ** 2)`.
    Pow,
    /// Bitwise `&`, `|`, `^` on `i64`.
    BitAnd,
    BitOr,
    BitXor,
    /// `<<` and arithmetic (sign-extending) `>>` on `i64`. The shift amount
    /// must be in `0..64`: out of range panics in debug builds and is masked
    /// to its low six bits in release builds.
    Shl,
    Shr,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
}

impl BinOp {
    /// Bitwise and shift operators require matching integer types.
    pub fn is_integer_only(&self) -> bool {
        matches!(
            self,
            BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor | BinOp::Shl | BinOp::Shr
        )
    }

    pub fn symbol(&self) -> &'static str {
        match self {
            BinOp::Add => "+",
            BinOp::Sub => "-",
            BinOp::Mul => "*",
            BinOp::Div => "/",
            BinOp::Rem => "%",
            BinOp::Pow => "**",
            BinOp::BitAnd => "&",
            BinOp::BitOr => "|",
            BinOp::BitXor => "^",
            BinOp::Shl => "<<",
            BinOp::Shr => ">>",
            BinOp::Eq => "==",
            BinOp::Ne => "!=",
            BinOp::Lt => "<",
            BinOp::Le => "<=",
            BinOp::Gt => ">",
            BinOp::Ge => ">=",
            BinOp::And => "&&",
            BinOp::Or => "||",
        }
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum UnaryOp {
    Neg,
    /// `!`: logical not on `bool`, bitwise complement on integers.
    Not,
}

#[cfg(test)]
mod node_identity_tests {
    #[test]
    fn body_identity_allocation_preserves_expression_numbers_and_nested_sessions() {
        use super::*;
        let _session = NodeIdSession::enter();
        let first = ExprId::fresh();
        let first_body = BodyId::fresh();
        for _ in 0..100 {
            BodyId::fresh();
        }
        assert_eq!(ExprId::fresh().0, first.0 + 1);
        let nested;
        {
            let _nested_session = NodeIdSession::enter();
            nested = BodyId::fresh();
            assert_ne!(nested, first_body);
        }
        assert_eq!(ExprId::fresh().0, first.0 + 2);
        let last_body = BodyId::fresh();
        assert_eq!(last_body.0, first_body.0 + 101);
        assert_ne!(last_body, nested);
    }

    use super::*;
    use std::collections::HashSet;

    #[test]
    fn session_identity_matrix() {
        // Twenty independent session sizes exercise nesting, clone stability,
        // retained identities and restoration of a direct-parser allocator.
        let mut seen = HashSet::new();
        for count in 1..=20 {
            let before = ExprId::fresh();
            assert!(seen.insert(before));
            {
                let _outer = NodeIdSession::enter();
                let first = ExprId::fresh();
                assert!(seen.insert(first));
                for _ in 0..count {
                    let _inner = NodeIdSession::enter();
                    let expr = Expr {
                        kind: ExprKind::Integer { value: 1 },
                        span: Span::dummy(),
                        id: ExprId::fresh(),
                    };
                    assert_eq!(expr.id(), expr.clone().id());
                    assert!(seen.insert(expr.id()));
                    let pattern = Pattern::Wildcard(Span::dummy(), PatternId::fresh());
                    assert_eq!(pattern.id(), pattern.clone().id());
                    assert_ne!(expr.id().0, pattern.id().0);
                }
                assert_eq!(ExprId::fresh().0, first.0 + 1);
            }
            let after = ExprId::fresh();
            assert_eq!(after.0, before.0 + 1);
            assert!(seen.insert(after));
        }
    }

    #[test]
    fn concurrent_sessions_and_cross_thread_syntax() {
        let handles: Vec<_> = (0..8)
            .map(|_| {
                std::thread::spawn(|| {
                    let _session = NodeIdSession::enter();
                    (0..128).map(|_| ExprId::fresh()).collect::<Vec<_>>()
                })
            })
            .collect();
        let mut seen = HashSet::new();
        for handle in handles {
            for id in handle.join().unwrap() {
                assert!(seen.insert(id));
            }
        }
        assert!(seen.insert(ExprId::fresh()));
    }

    #[test]
    fn panic_restores_enclosing_allocator() {
        let before = ExprId::fresh();
        let mut retained = None;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _session = NodeIdSession::enter();
            retained = Some(ExprId::fresh());
            panic!("abort compilation");
        }));
        assert!(result.is_err());
        let after = ExprId::fresh();
        assert_eq!(after.0, before.0 + 1);
        assert_ne!(retained.unwrap(), after);
    }

    #[test]
    fn exhausted_local_range_reserves_another_namespace() {
        let mut ids = NodeIds::default();
        let first = ids.fresh();
        ids.next = ids.end - 1;
        let last = ids.fresh();
        let rollover = ids.fresh();
        assert_ne!(first, last);
        assert_ne!(rollover, last);
        assert_eq!(ids.fresh(), rollover + 1);
    }

    /// the process-wide allocator used to start at 0, so the
    /// first real node of the first session carried `ExprId::placeholder()`.
    /// Drive a pristine allocator from the same start the static uses.
    #[test]
    fn pristine_allocator_never_yields_placeholder() {
        use std::sync::atomic::AtomicU64;
        let ranges = AtomicU64::new(FIRST_RANGE_START);
        let mut ids = NodeIds::default();
        let first = ids.fresh_from(&ranges);
        assert_ne!(first, PLACEHOLDER_ID);
        assert_eq!(first, FIRST_RANGE_START);
        assert_ne!(ExprId(first), ExprId::placeholder());

        // Ranges are contiguous and ascending, so no later range can circle
        // back to the reserved identity either: force several rollovers and
        // check the first id of each, plus its neighbours.
        for _ in 0..8 {
            ids.next = ids.end - 1;
            let last = ids.fresh_from(&ranges);
            let rollover = ids.fresh_from(&ranges);
            assert_ne!(last, PLACEHOLDER_ID);
            assert_ne!(rollover, PLACEHOLDER_ID);
            assert!(rollover > last);
        }

        // A second, independent allocator sharing the same range source is
        // what a parallel session looks like; it must skip the placeholder too.
        let mut other = NodeIds::default();
        assert_ne!(other.fresh_from(&ranges), PLACEHOLDER_ID);
    }

    /// Smoke test: `PatternId` shares the allocator, so it inherits the
    /// reservation, and a fresh session (what every compile enters) hands
    /// neither kind of node the placeholder. Other tests in this binary may
    /// have drawn ids first, so only `tests/node_id_reserved.rs` observes the
    /// process's very first allocation.
    #[test]
    fn fresh_session_ids_are_distinct_from_placeholder() {
        let _session = NodeIdSession::enter();
        for _ in 0..64 {
            let expr = Expr {
                kind: ExprKind::Integer { value: 1 },
                span: Span::dummy(),
                id: ExprId::fresh(),
            };
            assert_ne!(expr.id(), ExprId::placeholder());
            assert_ne!(expr.id().0, PLACEHOLDER_ID);
            let pattern = Pattern::Wildcard(Span::dummy(), PatternId::fresh());
            assert_ne!(pattern.id().0, PLACEHOLDER_ID);
        }
    }

    /// The swap temporary that ownership traversals leave behind must stay
    /// recognizable as the placeholder and must not be confused with any id
    /// the allocator can produce.
    #[test]
    fn placeholder_expr_carries_reserved_identity() {
        let placeholder = super::super::ownership::placeholder_expr();
        assert_eq!(placeholder.id(), ExprId::placeholder());
        assert_eq!(placeholder.id().0, PLACEHOLDER_ID);
        let _session = NodeIdSession::enter();
        assert_ne!(ExprId::fresh(), placeholder.id());
    }
}
