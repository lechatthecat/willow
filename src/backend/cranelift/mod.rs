mod local_storage;
use crate::id_collections::{IdMap, IdSet};
use crate::ir::lowered::LirLocalId;
use crate::parser::ast::ExprKind;
use crate::qualified_name::QualifiedName;
use crate::semantic::ids::is_self_type_name;
use anyhow::Result;
use cranelift_codegen::ir::{
    AbiParam, InstBuilder, MemFlagsData, StackSlotData, StackSlotKind, TrapCode, UserFuncName,
    condcodes::IntCC, types,
};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_module::{DataDescription, DataId, FuncId, Linkage, Module};
use cranelift_object::ObjectBuilder;
use local_storage::LocalStorage;
#[cfg(test)]
use willow_abi::runtime_symbols::names as rt;
mod cleanup_stack;
mod handle_debug;
mod runtime_names;
use cleanup_stack::Chain;
mod debug_info;
mod function_cache;
mod runtime_module;
pub(crate) use function_cache::cache_path as function_cache_path;
use runtime_module::RuntimeObjectModule as ObjectModule;
pub use runtime_module::supports_direct_runtime_calls;
use std::collections::{HashMap, HashSet};

use crate::backend::abi;
use crate::ir::module_init::{InitUnitId, ModuleInitPlan};
use crate::parser::ast::*;
use crate::semantic::builtin_types::{self, BuiltinTypeId as B};
use crate::semantic::ids::{FunctionId, SemanticType as Type, TypeId};
type EnumInfo = crate::semantic::symbols::EnumInfo<TypeId>;
type InterfaceInfo = crate::semantic::symbols::InterfaceInfo<TypeId>;
use crate::{BuildMode, CompilerOptions};

mod array_loop;
mod borrowed;
use borrowed::Storage;
mod function_index;
use function_index::FunctionMap;
mod context;
pub(crate) use context::CheckedUnitInput;
pub use context::StandaloneUnitInput;
mod module_index;
use module_index::ModuleSymbols;
mod type_index;
use type_index::{TypeMap, TypeScope, VtableMap};

/// `(canonical interface, method)` -> every function a vtable slot for that
/// method can hold; see `Codegen::interface_slot_targets`.
type InterfaceSlotTargets = HashMap<(TypeId, String), Vec<Option<SlotTarget>>>;
#[cfg(test)]
thread_local! {
    static MODULE_ALIAS_TARGET_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static METHOD_ALIAS_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static INSTANTIATION_ALIAS_WRITES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// One interface slot body, or the static class of its re-dispatching thunk.
#[derive(Clone, Copy, Debug)]
struct SlotTarget {
    id: FunctionId,
    /// Static class of a re-dispatching slot; resolve only after all declarations.
    virtual_class: Option<TypeId>,
    /// A synchronous method roots `self` on entry before its first safepoint,
    /// or never reaches one; an async constructor allocates its frame first.
    roots_receiver: bool,
}
mod ast_passes;
mod async_codegen;
mod block_layout;
mod call_audit;
mod class_view;
mod suspension_plan;
use class_view::ClassView;
mod compile;
pub(crate) use compile::UnitBody;
pub use compile::{DeclaredModule, DeclaredProgram, ItemBinding, ModuleSpelling, UnitImports};
mod emit;
mod emit_collections;
mod emit_expr;
mod emit_interface;
mod emit_match;
mod emit_object;
mod emit_option_result;
mod emit_pow;
mod emit_pow_f64;
mod emit_stmt;
mod flat_calls;
mod flat_control;
mod flat_objects;
mod flat_references;
mod frame_plan;
mod gc_codegen;
mod indirect_leaf;
mod lir_gen;
mod local_maps;
mod native_dispatch;
mod nonnegative;
mod option_repr;
mod panic_effect;
mod root_aliases;
mod root_effect;
mod scalar_append;
mod scalar_codegen;
mod stack_slots;
mod static_data;
mod std_collection;
mod symbols;
mod transient_roots;
mod type_helpers;
mod vtable_layout;
use ast_passes::*;
use gc_codegen::*;
use option_repr::*;
use std_collection::*;
use symbols::*;
use type_helpers::*;

const USER_MAIN_SYMBOL: &str = "willow_user_main";
/// Generated function that initializes all `static` properties before `main`
/// (static member support §13.5).
const STATIC_INIT_SYMBOL: &str = "__willow_static_init";
const GC_REF_MASK_BITS: usize = 64;
#[cfg(test)]
const OBJECT_FIELD_MASK_CAPACITY: usize = GC_REF_MASK_BITS - 1;
const ASYNC_FRAME_HEADER_WORDS: usize = willow_abi::async_frame::HEADER_WORDS as usize;
const ASYNC_FRAME_GC_SLOT_CAPACITY: usize = GC_REF_MASK_BITS - ASYNC_FRAME_HEADER_WORDS;
const ASYNC_FRAME_LARGE_WARNING_BYTES: usize = 8 * 1024;
const COOP_POLL_PREEMPTED: i64 = willow_abi::RuntimePollResult::Preempted as i64;
const COOP_POLL_PANICKED: i64 = willow_abi::RuntimePollResult::Panicked as i64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsyncFrameSizeWarning {
    pub source_file: String,
    pub function_name: String,
    pub span: crate::diagnostics::Span,
    pub size_bytes: usize,
}

#[derive(Debug, Clone)]
struct ParamDebug {
    name: String,
    ty: Type,
    mode: ParamMode,
}

#[derive(Clone, Copy)]
struct StringLiteralData {
    bytes: DataId,
    slot: DataId,
}

/// Canonical declarations, mutated only during the declaration phase.
/// Body contexts hold shared borrows of this database.
pub struct BuildCodegenDb {
    static_init_order: Option<std::sync::Arc<[crate::compiler_db::ids::StaticId]>>,
    func_ids: FunctionMap<'static, FuncId>,
    func_return_types: FunctionMap<'static, Type>,
    fn_types: FunctionMap<'static, Type>,
    func_param_modes: FunctionMap<'static, Vec<ParamMode>>,
    func_param_debug: FunctionMap<'static, Vec<ParamDebug>>,
    function_may_panic: FunctionMap<'static, bool>,
    known_modules: ModuleSymbols<'static>,
    method_functions: HashMap<TypeId, HashSet<FunctionId>>,
    lambda_body_names: HashMap<crate::parser::ast::BodyId, FunctionId>,
    cooperative_leaves: std::collections::HashSet<FunctionId>,
    body_queries: Option<std::rc::Rc<crate::compiler_db::body::BodyQueries>>,
    layout_queries: std::rc::Rc<crate::compiler_db::layout::LayoutQueries>,
    build_mode: BuildMode,
    overflow_checks: crate::driver::OverflowChecks,
    /// Source call frames and statement sites for panic stacks: debug builds
    /// and release builds with `--debug-info`.
    call_trace: bool,
    enum_infos: TypeMap<'static, EnumInfo>,
    class_descriptor_ids: TypeMap<'static, DataId>,
    lir_queries: Option<std::rc::Rc<crate::compiler_db::lir::LirQueries>>,
    vtable_ids: VtableMap<'static, DataId>,
    vtable_thunk_ids: HashMap<(String, String), FuncId>,
    interface_slot_targets: InterfaceSlotTargets,
    async_methods: HashSet<FunctionId>,
    static_storage: TypeMap<'static, HashMap<String, StaticStorageInfo>>,
    module_init_plan: ModuleInitPlan,
}

/// Mutable object output, independent of unit resolution and frozen metadata.
struct EmissionState {
    continuation_metadata: String,
    frame_plans: indexmap::IndexMap<FuncId, frame_plan::FramePlan>,
    runtime_names: HashMap<String, String>,
    rust_bridge_symbols: HashMap<(u32, String), String>,
    handle_debug_outputs: HashMap<Type, Option<DataId>>,
    enum_payload_layouts: HashMap<Type, HashMap<String, std::sync::Arc<EnumPayloadLayout>>>,
    module: ObjectModule,
    static_objects: static_data::StaticObjects,
    string_literals: HashMap<String, StringLiteralData>,
    string_counter: usize,
    /// One static slot per capture-free function value this object refers
    /// to: the shared, permanently rooted object for that code word.
    function_value_slots: HashMap<FuncId, DataId>,
    runtime_declared: bool,
    interface_slot_summaries: std::cell::RefCell<emit_interface::InterfaceAnalysis>,
    /// Positive native-method proofs, populated once per prepared unit.
    interface_leaf_methods: HashSet<FunctionId>,
    native_panic_facts: HashMap<crate::module::UnitId, HashMap<FunctionId, bool>>,
    unit_static_inits: HashMap<InitUnitId, UnitStaticInit>,
    initialized_static_data: HashSet<crate::compiler_db::ids::StaticId>,
    gc_bitmap_descriptors: HashMap<Vec<u64>, (DataId, u64)>,
    gc_layout_descriptors: HashMap<willow_abi::GcLayoutDescriptor, DataId>,
    gc_header_templates: HashMap<DataId, DataId>,
    gc_array_templates: HashMap<(DataId, DataId, i64, i64), DataId>,
    async_frame_size_warnings: Vec<AsyncFrameSizeWarning>,
    symbol_owners: HashMap<String, SymbolOwner>,
    symbol_conflicts: Vec<SymbolConflict>,
}

/// Build coordinator: no current-unit aliases, source paths, or LIR live here.
pub struct Codegen {
    db: BuildCodegenDb,
    output: EmissionState,
    generated_func_ids: HashMap<FunctionId, FuncId>,
    frozen: bool,
}

/// A fresh declaration/emission scope. All local state dies with this context,
/// including on errors and unwinding; canonical metadata is never copied.
pub struct UnitCodegenContext<'a> {
    static_init_order: Option<std::sync::Arc<[crate::compiler_db::ids::StaticId]>>,
    checked: Option<crate::ir::lower::SemanticFacts<'a>>,
    declarations_open: bool,
    output: &'a mut EmissionState,
    type_scope: TypeScope,
    func_ids: FunctionMap<'a, FuncId>,
    func_return_types: FunctionMap<'a, Type>,
    fn_types: FunctionMap<'a, Type>,
    func_param_modes: FunctionMap<'a, Vec<ParamMode>>,
    func_param_debug: FunctionMap<'a, Vec<ParamDebug>>,
    function_may_panic: FunctionMap<'a, bool>,
    known_modules: ModuleSymbols<'a>,
    method_functions: Storage<'a, HashMap<TypeId, HashSet<FunctionId>>>,
    lambda_body_names: Storage<'a, HashMap<crate::parser::ast::BodyId, FunctionId>>,
    cooperative_leaves: Storage<'a, std::collections::HashSet<FunctionId>>,
    body_queries: Option<std::rc::Rc<crate::compiler_db::body::BodyQueries>>,
    layout_queries: std::rc::Rc<crate::compiler_db::layout::LayoutQueries>,
    build_mode: BuildMode,
    overflow_checks: crate::driver::OverflowChecks,
    /// Source call frames and statement sites for panic stacks: debug builds
    /// and release builds with `--debug-info`.
    call_trace: bool,
    enum_infos: TypeMap<'a, EnumInfo>,
    class_descriptor_ids: TypeMap<'a, DataId>,
    lir_queries: Option<std::rc::Rc<crate::compiler_db::lir::LirQueries>>,
    vtable_ids: VtableMap<'a, DataId>,
    vtable_thunk_ids: Storage<'a, HashMap<(String, String), FuncId>>,
    interface_slot_targets: Storage<'a, InterfaceSlotTargets>,
    async_methods: Storage<'a, HashSet<FunctionId>>,
    static_storage: TypeMap<'a, HashMap<String, StaticStorageInfo>>,
    module_init_plan: Storage<'a, ModuleInitPlan>,
    visible_modules: HashSet<String>,
    builtin_module_aliases: HashMap<String, String>,
    lambda_names: IdMap<ExprId, FunctionId>,
    generated_lambda_names: HashMap<BodyId, Vec<(ExprId, FunctionId)>>,
    generated_lir: HashMap<FunctionId, (crate::module::UnitId, BodyId, ExprId)>,
    /// The lambda expressions among `lambda_names` whose lifted body is a
    /// safepoint-free leaf, so it can neither raise nor reach a GC point. Their closures tag
    /// the code word.
    leaf_lambdas: IdSet<ExprId>,
    indirect_leaves: indirect_leaf::Candidates,
    effect_queries: Option<(
        std::rc::Rc<crate::compiler_db::effects::EffectQueries>,
        crate::module::UnitId,
    )>,
    source_file: String,
    dispatch_cache: std::cell::RefCell<emit_interface::DispatchCache>,
    lir_functions: HashMap<FunctionId, crate::ir::lowered::LirFunction>,
    lir_lambdas: IdMap<ExprId, crate::ir::lowered::LirFunction>,
}

/// Whether `symbol` belongs to the runtime or to the compiler rather than to
/// user code (shared compiler infrastructure, catalog item 8).
///
/// The runtime library owns `willow_*` and the compiler owns `__willow_*` for
/// its own generated data. A user definition landing on one of those names is
/// not a link error — the generated object simply defines it, and every call
/// the program makes reaches the user's version instead of the runtime's. That
/// is silent, so the name has to be refused up front.
///
/// Three shapes deliberately fall outside the reserved set:
///
/// * `willow_user_main`, which the compiler assigns to `fn main` — reserving it
///   would reject every program.
/// * Anything carrying a mangling separator (`.` or `$`). A runtime symbol is
///   always a plain C identifier, so a joined symbol like `willow_box.get`
///   cannot collide with one however its components are spelled. Only an
///   entry-file free function reaches the linker as a bare name, which makes
///   that the only declaration this check can fire on.
/// * `willow__*` with two underscores, which no runtime symbol uses.
#[cfg(test)]
fn is_reserved_symbol(symbol: &str) -> bool {
    symbols::LinkerNamespace::of(symbol).is_reserved()
}

/// The source item that claimed a linker symbol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolOwner {
    /// How to describe the item to the user, e.g. "function `bar` in module `foo`".
    pub item: String,
    pub source_file: String,
    pub span: crate::diagnostics::Span,
}

/// Why a declaration cannot have the linker symbol it asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SymbolConflictKind {
    /// The symbol belongs to the runtime ABI or to the compiler's own internal
    /// namespace. Defining it in user code silently replaces the runtime's
    /// version for every call the generated program makes.
    Reserved,
    /// Another source item already claimed this symbol.
    Duplicate { previous: SymbolOwner },
}

/// A declaration that cannot be given the linker symbol its name maps to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolConflict {
    pub symbol: String,
    pub kind: SymbolConflictKind,
    pub owner: SymbolOwner,
}

/// Codegen metadata for one static property's global storage.
#[derive(Clone)]
struct StaticStorageInfo {
    data_id: DataId,
    array_length: Option<usize>,
    ty: Type,
}

/// One static-property initializer to replay in `__willow_static_init`.
#[derive(Clone)]
struct StaticInitItem {
    is_mut: bool,
    class_key: String,
    field: String,
    initializer: FunctionDecl,
    id: Option<crate::compiler_db::ids::StaticId>,
    /// The initializer expression's own semantic body, so its lowered IR is
    /// read by identity like every other emission target. `None` on the
    /// standalone path, which has no body index.
    body: Option<crate::parser::ast::BodyId>,
    ty: Type,
}

#[derive(Default)]
struct UnitStaticInit {
    items: Vec<StaticInitItem>,
}

#[cfg(test)]
impl Codegen {
    /// A backend over fresh layout tables, for unit tests without a session.
    pub(crate) fn for_tests(opts: &CompilerOptions) -> Result<Self> {
        Self::new(opts, Default::default())
    }
}

impl Codegen {
    /// Supply the resolver's initialization nodes before declaring units.
    pub fn set_module_init_plan(&mut self, plan: ModuleInitPlan) {
        self.db.module_init_plan = plan;
    }
    /// Builds a backend that reads class/interface facts from the session's
    /// `layouts` tables; it never allocates tables of its own.
    #[cfg(test)]
    pub(crate) fn new(
        opts: &CompilerOptions,
        layouts: std::rc::Rc<crate::compiler_db::layout::LayoutQueries>,
    ) -> Result<Self> {
        Self::new_cached(opts, layouts, None)
    }

    pub(crate) fn new_cached(
        opts: &CompilerOptions,
        layouts: std::rc::Rc<crate::compiler_db::layout::LayoutQueries>,
        cache: Option<std::path::PathBuf>,
    ) -> Result<Self> {
        let isa_builder = cranelift_native::builder().map_err(|e| anyhow::anyhow!("{}", e))?;
        let mut flag_builder = settings::builder();
        // Scalar ADTs are I128 SSA values, lowered to two integer ABI words.
        flag_builder.set("enable_llvm_abi_extensions", "true")?;
        flag_builder.set("enable_pinned_reg", "true")?;
        // Keep function cache-line placement stable across runtime-only link
        // changes, including async entry points and internal math helpers.
        // The shared ISA setting reaches every ObjectModule definition and
        // preserves any larger alignment required by the target or constants.
        flag_builder.set("log2_min_function_alignment", "6")?;
        // Apple Silicon requires position-independent executable text.
        if cfg!(target_vendor = "apple") {
            flag_builder.set("is_pic", "true")?;
        }
        match opts.target.build_mode {
            BuildMode::Debug => {
                flag_builder.set("opt_level", "none")?;
                // Debug builds favor compilation latency over spill minimization.
                // Apply this to every emitted body through the shared ISA.
                flag_builder.set("regalloc_algorithm", "single_pass")?;
            }
            BuildMode::Release => flag_builder.set("opt_level", "speed")?,
        }
        let tls_model = if cfg!(target_os = "windows") {
            "coff"
        } else if cfg!(target_os = "macos") {
            "macho"
        } else {
            "elf_gd"
        };
        flag_builder.set("tls_model", tls_model)?;
        // Touch every intervening stack page before a large frame is used.
        // Otherwise a generated prologue can jump over the OS guard page and
        // corrupt an adjacent mapping before the runtime can diagnose overflow.
        flag_builder.set("enable_probestack", "true")?;
        flag_builder.set("probestack_strategy", "inline")?;
        flag_builder.set("probestack_size_log2", "12")?;
        let flags = settings::Flags::new(flag_builder);
        let isa = isa_builder.finish(flags)?;
        // Reference lowering follows the target pointer width, but shared payload
        // storage and runtime layouts still assume 64 bits. Keep this
        // guard until reference-width support's runtime/layout migrations and native-target
        // execution gate are complete; the lowering seam alone is insufficient.
        if isa.pointer_bits() != 64 {
            anyhow::bail!(
                "unsupported target `{}`: willow requires a 64-bit target, but this one has \
                 {}-bit pointers (the runtime ABI passes every reference as a 64-bit word)",
                isa.triple(),
                isa.pointer_bits(),
            );
        }
        let obj_builder =
            ObjectBuilder::new(isa, "willow", cranelift_module::default_libcall_names())?;
        // An explicit runtime path may name a dynamic library/import library.
        // Only the built-in static-runtime link model promises direct calls.
        let mut module = ObjectModule::new(obj_builder, opts.target.runtime_lib.is_none());
        module.enable_debug_info(opts.target.emit_debug_info);
        module.configure_cache(cache);

        let type_scope = TypeScope::default();
        let function_scope = crate::semantic::ids::FunctionScope::default();
        let mut codegen = Self {
            db: BuildCodegenDb {
                static_init_order: None,
                func_ids: FunctionMap::with_scope(function_scope.clone()),
                func_return_types: FunctionMap::with_scope(function_scope.clone()),
                fn_types: FunctionMap::with_scope(function_scope.clone()),
                func_param_modes: FunctionMap::with_scope(function_scope.clone()),
                func_param_debug: FunctionMap::with_scope(function_scope.clone()),
                function_may_panic: FunctionMap::with_scope(function_scope),
                known_modules: ModuleSymbols::default(),
                method_functions: HashMap::new(),
                lambda_body_names: HashMap::new(),
                cooperative_leaves: std::collections::HashSet::new(),
                body_queries: None,
                layout_queries: layouts,
                build_mode: opts.target.build_mode,
                overflow_checks: opts.target.resolved_overflow_checks(),
                call_trace: opts.target.call_trace_enabled(),
                enum_infos: TypeMap::with_scope(type_scope.clone()),
                class_descriptor_ids: TypeMap::with_scope(type_scope.clone()),
                lir_queries: None,
                vtable_ids: VtableMap::with_scope(type_scope.clone()),
                vtable_thunk_ids: HashMap::new(),
                interface_slot_targets: HashMap::new(),
                async_methods: HashSet::new(),
                static_storage: TypeMap::with_scope(type_scope),
                module_init_plan: ModuleInitPlan::default(),
            },
            output: EmissionState {
                continuation_metadata: String::new(),
                frame_plans: indexmap::IndexMap::new(),
                runtime_names: HashMap::new(),
                rust_bridge_symbols: HashMap::new(),
                handle_debug_outputs: HashMap::new(),
                enum_payload_layouts: HashMap::new(),
                module,
                static_objects: Default::default(),
                string_literals: HashMap::new(),
                string_counter: 0,
                function_value_slots: HashMap::new(),
                runtime_declared: false,
                interface_slot_summaries: Default::default(),
                interface_leaf_methods: HashSet::new(),
                native_panic_facts: HashMap::new(),
                unit_static_inits: HashMap::new(),
                initialized_static_data: HashSet::new(),
                gc_bitmap_descriptors: HashMap::new(),
                gc_layout_descriptors: HashMap::new(),
                gc_header_templates: HashMap::new(),
                gc_array_templates: HashMap::new(),
                async_frame_size_warnings: Vec::new(),
                symbol_owners: HashMap::new(),
                symbol_conflicts: Vec::new(),
            },
            generated_func_ids: HashMap::new(),
            frozen: false,
        };
        // Define the private, self-contained floating exponentiation helpers
        // once per output object. They are local symbols and import no libm.
        codegen.declaration_context().declare_native_pow_f64()?;
        Ok(codegen)
    }

    pub fn take_async_frame_size_warnings(&mut self) -> Vec<AsyncFrameSizeWarning> {
        std::mem::take(&mut self.output.async_frame_size_warnings)
    }

    /// Symbol conflicts recorded so far. The driver renders these instead of the
    /// generic codegen error, because they are user errors with a source
    /// location, not internal compiler failures.
    pub fn take_symbol_conflicts(&mut self) -> Vec<SymbolConflict> {
        std::mem::take(&mut self.output.symbol_conflicts)
    }

    pub fn embed_runtime_metadata(&mut self, metadata: &str) -> Result<()> {
        let data_id = self.output.module.declare_data(
            "willow_runtime_metadata_v1",
            Linkage::Export,
            false,
            false,
        )?;
        let mut data = DataDescription::new();
        let mut bytes = b"willow_runtime_metadata_v1\n".to_vec();
        bytes.extend_from_slice(metadata.as_bytes());
        bytes.extend_from_slice(self.output.continuation_metadata.as_bytes());
        bytes.push(0);
        data.define(bytes.into_boxed_slice());
        self.output.module.define_data(data_id, &data)?;
        Ok(())
    }

    pub fn finish(mut self) -> Result<Vec<u8>> {
        self.finish_frame_plans()?;
        self.output.module.finish_optional_functions()?;
        let obj = self.output.module.finish_with_debug()?;
        debug_info::emit_object(obj)
    }
}

impl UnitCodegenContext<'_> {
    /// Look up a declared runtime/user function id by symbol name, with a clear
    /// panic if it was never declared (e.g. a backend symbol missing from
    /// `abi.rs`) instead of an opaque index-out-of-bounds.
    fn func_id(&self, name: &str) -> FuncId {
        if crate::backend::abi::runtime_symbol(name).is_some_and(|symbol| {
            symbol
                .effects()
                .contains(crate::backend::abi::RuntimeEffects::MAY_PANIC)
        }) {
            panic!(
                "backend: MAY_PANIC runtime symbol `{name}` cannot be emitted from a raw Codegen call"
            );
        }
        *self
            .func_ids
            .get(name)
            .unwrap_or_else(|| panic!("backend: undeclared runtime symbol `{name}`"))
    }

    fn record_async_frame_size_warning(
        &mut self,
        function_name: &str,
        span: crate::diagnostics::Span,
        layout: &AsyncFrameLayout,
    ) {
        let size_bytes = willow_abi::async_frame::data_slot_offset(
            layout.slot_count() as u32,
            reference_type(self.output.module.target_config()).bytes(),
        ) as usize;
        if size_bytes >= ASYNC_FRAME_LARGE_WARNING_BYTES {
            self.output
                .async_frame_size_warnings
                .push(AsyncFrameSizeWarning {
                    source_file: self.source_file.clone(),
                    function_name: function_name.to_string(),
                    span,
                    size_bytes,
                });
        }
    }

    /// Record `symbol` as belonging to `item`, or fail if it is already spoken
    /// for (shared compiler infrastructure, catalog item 8).
    ///
    /// Two ways a user declaration can lose this race. It can land in the
    /// runtime's namespace, in which case the generated object defines a symbol
    /// the runtime library also defines and every runtime call in the program
    /// reaches the user's version instead — a miscompile with no diagnostic at
    /// all. Or it can collide with another user declaration, because `::` is
    /// flattened to `__` and nothing stops a name from containing `__` already;
    /// that one currently surfaces as a Cranelift duplicate-definition ICE with
    /// no source location.
    ///
    /// Both are reported here, with a span, and stop the compile.
    pub(super) fn claim_symbol(
        &mut self,
        symbol: &str,
        item: impl Into<String>,
        span: crate::diagnostics::Span,
    ) -> Result<()> {
        self.claim_symbol_inner(symbol, item, span, false)
    }

    // Only compiler-generated bridge imports and ABI shims may claim the
    // reserved namespace. Duplicate ownership is still checked.
    pub(super) fn claim_bridge_symbol(
        &mut self,
        symbol: &str,
        item: impl Into<String>,
        span: crate::diagnostics::Span,
    ) -> Result<()> {
        self.claim_symbol_inner(symbol, item, span, true)
    }

    fn claim_symbol_inner(
        &mut self,
        symbol: &str,
        item: impl Into<String>,
        span: crate::diagnostics::Span,
        compiler_generated: bool,
    ) -> Result<()> {
        let owner = SymbolOwner {
            item: item.into(),
            source_file: self.source_file.clone(),
            span,
        };

        let kind = if !compiler_generated && symbols::LinkerNamespace::of(symbol).is_reserved() {
            Some(SymbolConflictKind::Reserved)
        } else {
            self.output
                .symbol_owners
                .get(symbol)
                .cloned()
                .map(|previous| SymbolConflictKind::Duplicate { previous })
        };

        if let Some(kind) = kind {
            self.output.symbol_conflicts.push(SymbolConflict {
                symbol: symbol.to_string(),
                kind,
                owner,
            });
            // Stop immediately. Continuing would declare a symbol whose
            // `func_ids` entry now points at the wrong function, and the
            // resulting signature mismatch would abort inside Cranelift before
            // the driver could render this conflict.
            anyhow::bail!("symbol conflict on `{symbol}`");
        }

        self.output.symbol_owners.insert(symbol.to_string(), owner);
        Ok(())
    }

    fn install_function_scope(&mut self, scope: crate::semantic::ids::FunctionScope) {
        *self.dispatch_cache.get_mut() = Default::default();
        self.func_ids.set_scope(scope.clone());
        self.func_return_types.set_scope(scope.clone());
        self.fn_types.set_scope(scope.clone());
        self.func_param_modes.set_scope(scope.clone());
        self.func_param_debug.set_scope(scope.clone());
        self.function_may_panic.set_scope(scope);
    }

    fn bind_function_alias(
        &mut self,
        alias: FunctionId,
        canonical: FunctionId,
    ) -> Option<FunctionId> {
        let mut scope = self.func_ids.scope().clone();
        let previous = scope.bind(alias, canonical);
        self.install_function_scope(scope);
        previous
    }

    /// Install one immutable resolution snapshot in every type-index view.
    /// Updating another unit's snapshot never mutates a previously held view.
    fn install_type_scope(&mut self, scope: TypeScope) {
        *self.dispatch_cache.get_mut() = Default::default();
        self.type_scope = scope.clone();
        self.enum_infos.set_scope(scope.clone());
        self.class_descriptor_ids.set_scope(scope.clone());
        self.vtable_ids.set_scope(scope.clone());
        self.static_storage.set_scope(scope);
    }

    fn bind_type_alias(&mut self, alias: &str, target: &str) -> Option<type_index::TypeBinding> {
        let mut scope = self.type_scope.clone();
        let previous = scope.bind(alias, target);
        self.install_type_scope(scope);
        previous
    }

    fn bind_canonical_type_alias(
        &mut self,
        alias: &str,
        target: &str,
    ) -> Option<type_index::TypeBinding> {
        let mut scope = self.type_scope.clone();
        let previous = scope.bind_canonical(alias, target);
        self.install_type_scope(scope);
        previous
    }

    fn restore_type_alias(&mut self, alias: &str, previous: Option<type_index::TypeBinding>) {
        let mut scope = self.type_scope.clone();
        scope.restore(alias, previous);
        self.install_type_scope(scope);
    }

    /// Bind only this unit's enum spellings. Enum/class/interface collisions
    /// resolve through the unit overlay; canonical metadata is never aliased.
    fn bind_unit_enum_aliases(&mut self, aliases: &[(String, EnumInfo)]) {
        let mut scope = self.type_scope.clone();
        for (name, info) in aliases {
            // The unit checker supplies identity; metadata remains build-wide.
            if self.enum_infos.get_canonical(&info.name).is_none() {
                self.assert_declaring();
                self.enum_infos.insert(info.name, info.clone());
            }
            scope.bind_canonical(name, &info.name.to_string());
        }
        self.install_type_scope(scope);
    }

    /// Generic nominal arguments use private `$type$mono$...` spellings.
    /// Bind their canonical declarations in each unit's fresh alias overlay,
    /// without duplicating class layouts or interface/vtable metadata.
    fn bind_unit_instantiation_types(&mut self, program: &Program) {
        let mut scope = self.type_scope.clone();
        for (alias, info) in &program.instantiation_types {
            #[cfg(test)]
            INSTANTIATION_ALIAS_WRITES.with(|writes| writes.set(writes.get() + 1));
            scope.bind_canonical(alias, info.name());
        }
        self.install_type_scope(scope);
    }

    /// This unit's alias-resolving view of the frozen class and interface
    /// layouts.
    fn classes(&self) -> ClassView<'_> {
        ClassView::new(&self.type_scope, &self.layout_queries)
    }

    fn is_interface_pair<N: type_index::TypeLookup>(
        &self,
        ty: &crate::parser::ast::Type<N>,
    ) -> bool {
        matches!(ty, crate::parser::ast::Type::Named(n) | crate::parser::ast::Type::Generic(n, _) if self.classes().is_interface(n))
    }

    fn is_inline_pair<N: builtin_types::TypeName + type_index::TypeLookup>(
        &self,
        ty: &crate::parser::ast::Type<N>,
    ) -> bool {
        option_repr::is_scalar_pair(ty) || self.is_interface_pair(ty)
    }

    fn clif_type<N: builtin_types::TypeName + type_index::TypeLookup>(
        &self,
        ty: &crate::parser::ast::Type<N>,
    ) -> cranelift_codegen::ir::Type {
        if self.is_interface_pair(ty) {
            types::I128
        } else {
            clif_type(reference_type(self.output.module.target_config()), ty)
        }
    }

    /// The lowered IR for one emission target.
    ///
    /// On the session path the caller supplies the body's own identity, so no
    /// name re-keying stands between a unit's lowering and its emission: the
    /// artifact is read straight out of `lir_body(BodyId)` and renamed to the
    /// symbol this unit compiles it under. `None` is the standalone path, which
    /// has no body index and holds a whole unit's IR in `lir_functions`.
    fn take_lir_body(
        &mut self,
        body: Option<crate::parser::ast::BodyId>,
        name: FunctionId,
    ) -> Result<crate::ir::lowered::LirFunction> {
        if let Some(body) = body {
            // ExprIds identify source syntax; copied defaults have distinct
            // BodyIds. Expose only this body's direct lambda constructions.
            self.lambda_names.clear();
            if let Some(generated) = self.generated_lambda_names.get(&body) {
                self.lambda_names.extend(generated.iter().copied());
            }
            self.leaf_lambdas.clear();
            let lir_queries = self
                .lir_queries
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("missing LIR query session"))?;
            let overflow_checks = self.overflow_checks;
            if let Some(queries) = &self.body_queries {
                for (expr, child) in queries.index().child_lambdas(body) {
                    let name = *self.lambda_body_names.get(&child).ok_or_else(|| {
                        anyhow::anyhow!("lambda body {child:?} has no declared symbol")
                    })?;
                    self.lambda_names.insert(expr, name);
                    // Each lambda has one constructing body, so every lifted
                    // body is inspected once here and once when emitted.
                    if root_effect::is_safepoint_free_leaf(
                        &lir_queries.body(child)?,
                        overflow_checks,
                    ) {
                        self.leaf_lambdas.insert(expr);
                    }
                }
            }
            let mut function = lir_queries.body(body)?;
            function.name = name;
            return Ok(function);
        }
        if let Some((unit, parent, id)) = self.generated_lir.get(&name).copied() {
            let mut function = self
                .lir_queries
                .as_ref()
                .expect("generated callable query session")
                .generated_body(unit, parent, id)?;
            function.name = name;
            return Ok(function);
        }
        self.lir_functions
            .remove(&name)
            .ok_or_else(|| anyhow::anyhow!("function `{name}` has no lowered IR"))
    }

    /// The lifted lambdas of one unit, in declaration order, paired with the
    /// symbols this unit's declaration phase gave them.
    ///
    /// Walking the unit for lambda identities is O(AST); the declaration phase,
    /// the panic-effect analysis and the emission plan all need the same list in
    /// the same order, so it is walked once here and carried on the declared
    /// unit. Empty on the standalone path, which has no body
    /// index.
    fn unit_lambda_bodies(
        &self,
        program: &Program,
        lambdas: &[(String, Expr<&LambdaExpr>)],
    ) -> Result<Vec<crate::parser::ast::BodyId>> {
        let Some(queries) = &self.body_queries else {
            return Ok(Vec::new());
        };
        let bodies = queries.index().lambda_declarations(program)?;
        anyhow::ensure!(
            bodies.len() == lambdas.len(),
            "lambda identity/declaration count mismatch"
        );
        Ok(bodies)
    }

    fn bind_lambda_body_names(
        &mut self,
        bodies: &[crate::parser::ast::BodyId],
        lambdas: &[(String, Expr<&LambdaExpr>)],
    ) {
        for (body, (name, _)) in bodies.iter().zip(lambdas) {
            self.lambda_body_names
                .insert(*body, self.func_ids.scope().lookup_id(name));
        }
    }

    pub fn register_lir_functions(&mut self, lir: crate::ir::lowered::LirProgram) {
        self.lir_functions = lir
            .functions
            .into_iter()
            .map(|mut function| {
                function.name = self.func_ids.scope().resolve(&function.name);
                (function.name, function)
            })
            .collect();
        let overflow_checks = self.overflow_checks;
        for lambda in lir.lambdas {
            if root_effect::is_safepoint_free_leaf(&lambda.function, overflow_checks) {
                self.leaf_lambdas.insert(lambda.id);
            }
            if let Some(name) = self.lambda_names.get(&lambda.id) {
                let mut function = lambda.function;
                function.name = *name;
                self.lir_functions.insert(function.name, function);
            } else {
                self.lir_lambdas.insert(lambda.id, lambda.function);
            }
        }
    }

    /// The type as the ENUM tables spell it: every enum name replaced by the one
    /// identity it answers to build-wide, every other name left exactly as the
    /// unit wrote it.
    ///
    /// This is what the SIGNATURE tables record. They are compared, by name,
    /// against HIR types the checker produced for another unit, and a class or
    /// interface reached by a direct type import (`import proto::Describable;`)
    /// is spelled by its local name on both sides — canonicalizing that half
    /// alone makes `Describable` and `proto::Describable` two types and every
    /// cross-unit call falls out of the walker's subset. An enum is different:
    /// the checker itself normalizes enum types to the identity, so the
    /// signature has to as well.
    pub(super) fn canonical_enum_type<N: type_index::TypeLookup>(
        &self,
        ty: &crate::parser::ast::Type<N>,
    ) -> Type {
        ty.map_names(|name| {
            let id = name.type_id();
            self.enum_infos
                .get_id(&id)
                .map(|info| info.name)
                .unwrap_or(id)
        })
    }

    /// The type as the TABLES spell it: every declared name replaced by the one
    /// identity it answers to build-wide.
    ///
    /// The unit being declared may write a type its own way — `Level` for
    /// `signal::Level`, `Grade` under `import signal::Level as Grade;`,
    /// `sales::Amount` for a class the graph registered as `market::Amount`
    /// — and those spellings live only for that unit's own phase
    /// ([`UnitCodegenContext::bind_unit_enum_aliases`],
    /// [`UnitCodegenContext::alias_unit_module_spellings`]). The tables outlive it, are
    /// rebuilt by every LATER unit's declaration phase, and are compared
    /// against HIR types the checker already normalized, so recording the
    /// written spelling leaves the two halves unable to agree that `Grade` and
    /// `signal::Level` are one type — or, worse, silently
    /// rewrites an inherited layout to nothing once the alias is gone. A name that is already
    /// an identity passes through.
    pub(super) fn canonical_declared_type<N: type_index::TypeLookup>(
        &self,
        ty: &crate::parser::ast::Type<N>,
    ) -> Type {
        ty.map_executable_names(|name| self.canonical_declared_id(&name.type_id()))
    }

    fn canonical_declared_id(&self, id: &TypeId) -> TypeId {
        // Already scope-independent; resolving it would hand back the bare
        // entry name a later unit's own type can shadow.
        if id.foreign_receiver_target().is_some() {
            return *id;
        }
        if let Some(info) = self.enum_infos.get_id(id) {
            return info.name;
        }
        let resolved = self.type_scope.resolve(id);
        if self.layout_queries.has_layout(resolved)
            || self.layout_queries.has_class(resolved)
            || self.layout_queries.has_interface(resolved)
        {
            resolved
        } else {
            *id
        }
    }

    /// Rebind the FUNCTION half of one unit's single-item imports, in import
    /// order.
    ///
    /// `func_ids` is global and keyed by the local name, so the binding that
    /// stands is whichever unit bound it last: two files that both say
    /// `import <module>::add;` for different modules share the name `add`, and
    /// the unit whose bodies are being lowered has to hold it.
    ///
    /// Only the function half is rebound. A direct TYPE import aliases whole
    /// compiled tables — layouts, vtables, interface info — that the classes
    /// declared against them are already compiled to, and re-aliasing those
    /// between two units' bodies changes dispatch under compiled code.
    fn rebind_item_import_functions(&mut self, items: &[compile::ItemBinding]) {
        for item in items {
            self.bind_item_import_function(&item.local, &item.module, &item.item);
        }
    }

    /// Bind a single-item import: the local name aliases the module function's
    /// mangled symbol (`{module}__{item}`), so an unqualified call to `local`
    /// lowers to the module function. Must be called after the module is
    /// compiled. No-op if the symbol is absent (the type checker already
    /// reported the error).
    pub fn register_item_import(&mut self, local: &str, module: &str, item: &str) {
        if self.bind_item_import_function(local, module, item) {
            return;
        }
        // Direct TYPE import: alias the compiled tables of the
        // module-qualified type (`module::Item`) under the unqualified `local`
        // name, so the entry's use of `local` resolves to the module's symbols.
        let qualified = QualifiedName::join(module, item);
        if self.classes().is_class(&qualified)
            || self.enum_infos.contains_key(&qualified)
            || self.classes().is_interface(&qualified)
        {
            self.bind_type_alias(local, &qualified);
        }
        for (alias, full) in self.item_import_method_aliases(local, module, item) {
            self.bind_function_alias(
                FunctionId::free(&alias),
                self.func_ids.scope().lookup_id(&full),
            );
        }
    }

    /// Every `(local alias, mangled symbol)` pair binding the methods of the
    /// class `{module}::{item}` under the local name an item import gave it.
    ///
    /// Empty when the item is not a class: only a class carries methods that
    /// have to answer under a second spelling. A method is reached as
    /// `{receiver class}.{method}` by both the walker
    /// (`class_method_symbol_name`) and the emitter, so an item-imported class
    /// needs one alias per method or every call on it is unresolvable —
    /// which, for a module body, is a hard `E0800` rather than a fallback.
    ///
    fn item_import_method_aliases(
        &self,
        local: &str,
        module: &str,
        item: &str,
    ) -> Vec<(String, String)> {
        let qualified = QualifiedName::join(module, item);
        if !self.classes().is_class(&qualified) {
            return Vec::new();
        }
        let owner = TypeId::from_source_name(&qualified);
        self.method_functions
            .get(&owner)
            .into_iter()
            .flatten()
            .map(|id| {
                #[cfg(test)]
                METHOD_ALIAS_VISITS.with(|count| count.set(count.get() + 1));
                (
                    class_member_symbol(local, id.name().as_ref()),
                    self.class_method_symbol(&qualified, id.name().as_ref()),
                )
            })
            .collect()
    }

    /// The function half of [`UnitCodegenContext::register_item_import`]: bind `local` to
    /// the mangled symbol of `module`'s `item`, with the signature tables that
    /// travel with it. Returns whether such a function exists.
    fn bind_item_import_function(&mut self, local: &str, module: &str, item: &str) -> bool {
        let module_prefix = self
            .known_modules
            .linker_prefix(module)
            .cloned()
            .unwrap_or_else(|| module_symbol_prefix(module));
        let mangled = module_item_symbol(&module_prefix, item);
        if self.func_ids.contains_key(&mangled) {
            self.bind_function_alias(
                FunctionId::free(local),
                self.func_ids.scope().lookup_id(&mangled),
            );
            return true;
        }

        false
    }

    fn alias_function_symbol(&mut self, alias: &str, canonical: &str) {
        if self.func_ids.contains_key(canonical) {
            let alias = FunctionId::free(alias);
            self.bind_function_alias(alias, self.func_ids.scope().lookup_id(canonical));
        }
    }

    fn alias_class_symbol(&mut self, alias: &str, canonical: &str) {
        if self.classes().is_class(canonical) {
            self.bind_type_alias(alias, canonical);
        }
    }

    /// Bind this unit's written module/type prefixes to canonical declarations.
    /// Module aliases affect only `known_modules` resolution and type aliases
    /// affect only `type_scope`; neither creates a layout or function definition.
    /// A unit may shadow another module's canonical source spelling, so freeze
    /// each alias target to its declaration identity before installing it.
    fn alias_unit_module_spellings(&mut self, spellings: &[compile::ModuleSpelling]) {
        let mut modules = Vec::with_capacity(spellings.len());
        let mut types = Vec::new();
        // Declaration reads never follow unit aliases, including aliases already
        // installed by item imports or enum normalization before this phase.
        for spelling in spellings {
            if spelling.access == spelling.graph_name {
                continue;
            }
            #[cfg(test)]
            MODULE_ALIAS_TARGET_VISITS.with(|count| count.set(count.get() + 1));
            if let Some(id) = self.known_modules.canonical_id(&spelling.canonical_path) {
                modules.push((spelling.access.clone(), id));
            }
            for name in &spelling.types {
                #[cfg(test)]
                MODULE_ALIAS_TARGET_VISITS.with(|count| count.set(count.get() + 1));
                let canonical = QualifiedName::join(&spelling.canonical_path, name);
                let id = TypeId::from_source_name(&canonical);
                if self.layout_queries.has_class(id)
                    || self.layout_queries.has_interface(id)
                    || self.enum_infos.get_canonical_id(&id).is_some()
                {
                    types.push((QualifiedName::join(&spelling.access, name), canonical));
                }
            }
        }
        if !modules.is_empty() {
            *self.dispatch_cache.get_mut() = Default::default();
        }
        for (access, id) in modules {
            self.known_modules.bind(access, id);
        }
        for (alias, canonical) in types {
            self.bind_canonical_type_alias(&alias, &canonical);
        }
    }

    /// While compiling a module body, bind the types this unit IMPORTED by
    /// single-item import under the local names it spells them by
    /// (`import proto::Describable;` -> `Describable`), for the length of this
    /// unit's bodies.
    ///
    /// The declaration phase deliberately does not do this — aliasing whole
    /// compiled tables per module changes what the classes declared after it
    /// are compiled against — and only the function half is
    /// rebound before the bodies. The type half is needed here all the same:
    /// the interface table is one flat build-wide namespace keyed by the
    /// CANONICAL name, so a module body that names an imported interface found
    /// nothing under `Describable`, and both back ends then read the value as a
    /// class. With one implementation that silently called it directly; with
    /// two it reached the "no virtual slot but N candidate implementations"
    /// invariant of interface dispatch and aborted the compile.
    ///
    /// Classes need no such alias: [`resolve_class_key`] already resolves a
    /// bare class name against every module's tables. Enums have their own, per
    /// unit and from that unit's own checker
    /// ([`UnitCodegenContext::bind_unit_enum_aliases`]).
    ///
    /// Installed BEFORE [`UnitCodegenContext::alias_module_local_types`] so a module's own
    /// declaration still wins over anything it imported under the same name.
    fn alias_item_import_types(&mut self, items: &[compile::ItemBinding]) {
        for item in items {
            let qualified = QualifiedName::join(&item.module, &item.item);
            if self.classes().is_interface(&qualified)
                || self.classes().is_class(&qualified)
                || self.enum_infos.contains_key(&qualified)
            {
                self.bind_type_alias(&item.local, &qualified);
            }
            // A class's methods travel with the name: `import leaf::Box;` then
            // `b.get()` mangles to `Box.get`, which is nothing this build
            // declared. The entry file gets these from
            // `register_item_import`; a module unit gets them here, under the
            // snapshot, so the next unit's bodies do not inherit this one's
            // spelling.
            for (alias, full) in
                self.item_import_method_aliases(&item.local, &item.module, &item.item)
            {
                self.alias_function_symbol(&alias, &full);
            }
        }
    }

    /// Bind module-local interfaces under their unqualified names for body
    /// compilation. Enum aliases are installed from the unit's
    /// checker by `bind_unit_enum_aliases`: their identity uses the canonical
    /// path, which can differ from `mod_name`. Rebinding them here would
    /// overwrite that identity and lose variant metadata.
    fn alias_module_local_types(&mut self, program: &Program, mod_name: &str) {
        for item in &program.items {
            let Item::Interface(interface) = item else {
                continue;
            };
            let name = &interface.name;
            let qualified = QualifiedName::join(mod_name, name);
            self.bind_type_alias(name, &qualified);
        }
    }

    fn class_method_symbol(&self, class_name: &str, method_name: &str) -> String {
        class_method_symbol_name(&self.known_modules, class_name, method_name)
    }

    // ── Class helpers ─────────────────────────────────────────────────────────

    fn register_class_layout(&mut self, c: &ClassDecl) -> Result<()> {
        self.assert_declaring();
        *self.dispatch_cache.get_mut() = Default::default();
        self.restore_type_alias(&c.name, None);
        let own: Vec<(String, Type)> = c
            .fields
            .iter()
            .filter(|f| !f.is_static())
            // Under the identity the tables answer to, not this unit's
            // spelling of it: the layout is build-wide and every later unit
            // reads it with its own aliases installed.
            .map(|f| (f.name.clone(), self.canonical_declared_type(&f.ty)))
            .collect();
        let class_id = TypeId::from_source_name(&c.name).executable();
        let base = self.layout_queries.class_base(class_id, || {
            c.base_class.as_ref().map(|path| {
                // `TypePath::name()` deliberately returns only the final segment,
                // which is right for diagnostics but not for backend identity. A
                // qualified base must keep its module/alias prefix so it matches
                // the key `declare_module` registered (`lib::Parcel`).
                // Resolved NOW, while this unit's own spellings are installed: the
                // frozen edge is read again by every later unit.
                let name = path.spelling();
                self.type_scope.resolve(&TypeId::from_source_name(&name))
            })
        })?;
        // Only `open` and `override` instance methods get a virtual slot. A
        // plain method can neither be overridden nor override anything, so its
        // callee is fixed at compile time; static methods and constructors have
        // no receiver to dispatch on at all.
        let methods = c
            .methods
            .iter()
            .filter(|method| !method.is_static() && (method.is_open() || method.is_override()))
            .map(|method| method.name.clone())
            .collect();
        self.layout_queries
            .register_class(class_id, base, own, methods);
        // The runtime type_id lives at offset 0 of the class DESCRIPTOR, which
        // word 0 of every object of the class points at.
        self.layout_queries.register_runtime_type(class_id)?;
        Ok(())
    }

    /// Complete every layout registered since the last call. Field layouts and
    /// virtual slot orders are one parent-first query evaluation, so a class's
    /// inherited fields keep their order and type when a child redeclares a
    /// name, and an override keeps its inherited slot index. Work is bounded
    /// by the newly registered declarations plus the layouts they copy. The
    /// results stay in the shared queries; [`UnitCodegenContext::classes`] reads them.
    fn finalize_class_layouts(&self) -> Result<()> {
        self.assert_declaring();
        let completed = self.layout_queries.complete_pending_classes()?;
        self.layout_queries.prepare_gc_layouts(&completed, |id| {
            self.enum_infos.get(&id).is_none_or(|info| {
                info.variants
                    .iter()
                    .any(|variant| !variant.payload_types.is_empty())
            })
        })?;
        crate::query_stats::add(crate::query_stats::Counter::ClassLayout, completed.len());
        crate::query_stats::add(crate::query_stats::Counter::ClassVslots, completed.len());
        Ok(())
    }

    /// Find the func_id for `class_name::method_name`, searching the class and
    /// then its ancestors (an inherited method satisfies the interface).
    fn resolve_class_method_func_id(&self, class_name: &str, method_name: &str) -> Option<FuncId> {
        let mangled = self.resolve_class_method_symbol(class_name, method_name)?;
        self.func_ids.get(&mangled).copied()
    }

    fn resolve_class_method_symbol(&self, class_name: &str, method_name: &str) -> Option<String> {
        let defining =
            self.dispatch_cache
                .borrow_mut()
                .defining
                .resolve(class_name, method_name, |name| {
                    let mangled = class_method_symbol_name(&self.known_modules, name, method_name);
                    let defines = self.func_ids.contains_key(&mangled);
                    let parent = if defines {
                        None
                    } else {
                        self.classes().base(name).map(|base| base.to_string())
                    };
                    (defines, parent)
                })?;
        Some(class_method_symbol_name(
            &self.known_modules,
            &defining,
            method_name,
        ))
    }
}

/// A fully lowered cleanup region and its lexical capture identities.
pub(super) type DeferredAction = crate::ir::lowered::LirDeferBody;

/// One queued defer: the deferred action, the async
/// registration-flag offset (None for sync), and the hidden frame bindings to
/// re-insert at flush time — coop loop bodies restore `vars`, so the names
/// must be rebound before the flush emits (async only; sync uses stack slots
/// still in scope).
#[derive(Clone)]
pub(super) struct DeferEntry {
    id: usize,
    action: std::rc::Rc<DeferredAction>,
    flag_offset: Option<i32>,
    sync_flag_slot: Option<cranelift_codegen::ir::StackSlot>,
    bindings: std::rc::Rc<Vec<(LirLocalId, VarStorage)>>,
    vars_at_registration: std::rc::Rc<LocalStorage>,
    /// The deferred body contains a direct call to the compiler-known
    /// `recover()` builtin. Calls hidden behind another function/lambda do not
    /// grant recovery capability.
    recovery_capable: bool,
}

/// Persistent bindings mirror LIR registration states. No block/edge copies
/// ancestors, actions, or captured binding maps.
#[derive(Clone, Default)]
struct DeferStack {
    // Guarded frames use the lexical site's registration flag, allowing one
    // cleanup body to serve exits before and after a site's registration.
    frames: Chain<(Chain<std::rc::Rc<DeferEntry>>, bool)>,
    identity: usize,
    unguarded: bool,
    ancestors: Chain<(usize, bool)>,
    sequence: std::rc::Rc<std::cell::Cell<usize>>,
}
impl DeferStack {
    fn fresh_identity(&self) -> usize {
        let id = self
            .sequence
            .get()
            .checked_add(1)
            .expect("defer identity overflow");
        self.sequence.set(id);
        id
    }
    fn len(&self) -> usize {
        self.frames.len()
    }
    fn pop(&mut self) {
        self.frames.pop().expect("cleanup frame");
        (self.identity, self.unguarded) = self.ancestors.pop().expect("cleanup parent");
    }
    #[cfg(test)]
    fn push(&mut self, entries: Vec<std::rc::Rc<DeferEntry>>) {
        self.push_guarded(entries, false);
    }
    fn push_guarded(&mut self, entries: Vec<std::rc::Rc<DeferEntry>>, guarded: bool) {
        self.ancestors.push((self.identity, self.unguarded));
        self.unguarded |= !guarded && !entries.is_empty();
        let mut frame = Chain::default();
        for entry in entries {
            frame.push(entry);
        }
        self.identity = self.fresh_identity();
        self.frames.push((frame, guarded));
    }
}

#[derive(Hash, PartialEq, Eq)]
struct SyncCancelCleanupKey {
    return_target: Option<cranelift_codegen::ir::Block>,
    defers: usize,
    consumed: usize,
    panic_target: Option<cranelift_codegen::ir::Block>,
    roots: usize,
    panic_depth: usize,
    recover_depth: usize,
    call_depth: usize,
    reference_depth: usize,
    native_active: bool,
}

#[derive(Clone, Copy)]
enum RootDepth {
    Value(cranelift_codegen::ir::Value),
    Variable(cranelift_frontend::Variable),
}

#[derive(Clone)]
pub(super) struct PanicScope {
    /// Preparations live before this lexical scope must be replayed on recovery.
    call_frames_at_entry: im::Vector<(String, crate::diagnostics::Span)>,
    reference_scopes_at_entry: im::Vector<im::Vector<FlatReferenceDebug>>,
    cleanup: cranelift_codegen::ir::Block,
    resume: cranelift_codegen::ir::Block,
    root_depth_at_entry: RootDepth,
    defer_depth: usize,
    vars_before: std::rc::Rc<LocalStorage>,
    /// Native-stack root depth at cooperative scope entry. `None` for an
    /// ordinary synchronous function.
    coop_root_depth_at_entry: Option<usize>,
    program: std::rc::Rc<crate::ir::lowered::cleanup::PanicProgram>,
    entries: std::rc::Rc<HashMap<crate::ir::lowered::LirDeferId, std::rc::Rc<DeferEntry>>>,
    parent_cleanup: Option<cranelift_codegen::ir::Block>,
}

/// A `lock` critical section currently being emitted. The
/// lock is held for exactly the CFG paths that leave the section, so release is
/// driven from the same unwinding the `defer` machinery already performs.
#[derive(Clone)]
pub(super) struct LockGroupMember {
    mode: LockMode,
    handle_offset: i32,
    value_offset: i32,
    value_ty: Type,
}

#[derive(Clone)]
pub(super) struct CoopLockScope {
    members: Vec<LockGroupMember>,
    /// Mutex/read/write selects the runtime state machine and whether cleanup
    /// commits the frame-backed binding before release.
    mode: LockMode,
    /// Frame offset of the evaluated lock handle. The release hook zeroes it,
    /// so no path can commit or release the same acquisition twice, and the
    /// cancel entry reads it to find a lock the cancelled task still holds.
    handle_offset: i32,
    /// Frame offset of this acquisition's registration token.
    token_offset: i32,
    /// Frame offset of the protected value's binding slot — the value committed
    /// back on a clean exit.
    value_offset: i32,
    /// Frame offset of the acquisition phase word (`LockStmt::phase_frame_key`):
    /// non-zero exactly while the binding slot holds a value this section
    /// loaded and has not committed yet.
    phase_offset: i32,
    /// Protected value type: the binding slot's load type, and whether the
    /// commit needs a GC write barrier.
    value_ty: Type,
    /// `defer_stack` depth of the critical section's own defer frame. Release
    /// happens immediately after that frame unwinds, so the section's defers
    /// run holding the lock and the enclosing scopes' defers run without it.
    defer_depth: usize,
}

/// A `lock` site a suspending function's cancel entry has to clean up:
/// enough to drop a pending wait, commit a value the cancelled task had
/// already loaded, and release a lock it still owns.
///
/// It carries the same phase / value / ordering information as
/// [`CoopLockScope`] because the cancel entry has to reproduce the clean-exit
/// contract — commit through the write barrier, then release, then drop the
/// frame root — at the right point in the defer sequence, and the frame is all
/// it has to work from.
#[derive(Clone)]
pub(super) struct AsyncLockSite {
    members: Vec<LockGroupMember>,
    mode: LockMode,
    handle_offset: i32,
    token_offset: i32,
    phase_offset: i32,
    value_offset: i32,
    value_ty: Type,
    /// Position in the function's cleanup sequence, shared with
    /// [`AsyncDeferSite::order`]: assigned where the critical section OPENS, so
    /// reverse order runs the section's own defers first, then this release,
    /// then the defers registered around it.
    order: usize,
}

/// One `defer` site inside a suspending function: the deferred action,
/// the frame offset of its registration flag, and any hidden frame-backed
/// operand bindings the action references.
#[derive(Clone)]
pub(super) struct AsyncDeferSite {
    action: std::rc::Rc<DeferredAction>,
    flag_offset: i32,
    bindings: std::rc::Rc<Vec<(LirLocalId, VarStorage)>>,
    recovery_capable: bool,
    /// Position in the function's cleanup sequence, shared with
    /// [`AsyncLockSite::order`] so the cancel entry can interleave the two
    /// kinds of cleanup instead of running all defers and then all releases.
    order: usize,
}

/// Instantiated physical payload layout, reused by every store of a variant.
struct EnumPayloadLayout {
    tag: i64,
    is_heap: bool,
    fields: Vec<(Type, i32)>,
    gc_layout: GcLayoutMetadata,
}

/// A patchable shadow-root capacity check; `base` is the static root count
/// at the check, so the patched count covers pushes above it.
#[derive(Clone, Copy)]
struct RootReservation {
    count: cranelift_codegen::ir::Inst,
    check: cranelift_codegen::ir::Inst,
    cold_call: cranelift_codegen::ir::Inst,
    base: usize,
}

/// Per-function emitter with independently owned state for each responsibility.
/// Unit metadata and shared object output remain borrowed, never copied.
struct FuncGen<'a, 'b> {
    handle_debug_outputs: &'a HashMap<Type, Option<DataId>>,
    enum_payload_layouts: &'a mut HashMap<Type, HashMap<String, std::sync::Arc<EnumPayloadLayout>>>,
    builder: &'a mut FunctionBuilder<'b>,
    module: &'a mut ObjectModule,
    gc_bitmap_descriptors: &'a mut HashMap<Vec<u64>, (DataId, u64)>,
    gc_layout_descriptors: &'a mut HashMap<willow_abi::GcLayoutDescriptor, DataId>,
    gc_header_templates: &'a mut HashMap<DataId, DataId>,
    gc_array_templates: &'a mut HashMap<(DataId, DataId, i64, i64), DataId>,
    func_ids: &'a FunctionMap<'a, FuncId>,
    func_return_types: &'a FunctionMap<'a, Type>,
    fn_types: &'a FunctionMap<'a, Type>,
    func_param_modes: &'a FunctionMap<'a, Vec<ParamMode>>,
    func_param_debug: &'a FunctionMap<'a, Vec<ParamDebug>>,
    runtime_names: &'a HashMap<String, String>,
    function_may_panic: &'a FunctionMap<'a, bool>,
    known_modules: &'a ModuleSymbols<'a>,
    /// The module access names the file being compiled imports.
    /// Read only to resolve a bare module class name, and read there because
    /// eligibility resolves it from the same set.
    visible_modules: &'a HashSet<String>,
    /// Local alias -> canonical builtin schema module, for the file being
    /// compiled. Only the LIR path reads it.
    builtin_module_aliases: &'a HashMap<String, String>,
    lambda_names: &'a IdMap<ExprId, FunctionId>,
    leaf_lambdas: &'a IdSet<ExprId>,
    cooperative_leaves: &'a HashSet<FunctionId>,
    indirect_leaves: &'a indirect_leaf::Candidates,
    static_objects: &'a mut static_data::StaticObjects,
    string_literals: &'a HashMap<String, StringLiteralData>,
    function_value_slots: &'a mut HashMap<FuncId, DataId>,
    /// This unit's alias-resolving view of the frozen class layouts, base
    /// edges, runtime type ids, virtual slot orders and interface
    /// compositions. The runtime id is not stored
    /// inline in the object: word 0 points at the class DESCRIPTOR, which
    /// holds the id at its own offset 0.
    classes: ClassView<'a>,
    static_storage: &'a TypeMap<'a, HashMap<String, StaticStorageInfo>>,
    enum_infos: &'a TypeMap<'a, EnumInfo>,
    /// Maps class name → its descriptor data symbol, the value stored in word 0
    /// of every object of that class.
    class_descriptor_ids: &'a TypeMap<'a, DataId>,
    /// Shared across functions until scoped metadata changes.
    dispatch_cache: &'a std::cell::RefCell<emit_interface::DispatchCache>,
    /// Static `(class, interface)` vtable data objects for class→interface boxing.
    vtable_ids: &'a VtableMap<'a, DataId>,
    interface_slot_targets: &'a InterfaceSlotTargets,
    interface_slot_summaries: &'a std::cell::RefCell<emit_interface::InterfaceAnalysis>,
    interface_leaf_methods: &'a HashSet<FunctionId>,
    cleanup: CleanupState,
    reuse: LirReuseState,
    diagnostics: FunctionDiagnostics<'a>,
    suspension: SuspensionState,
    locals: FunctionLocals<'a>,
    roots: FunctionRoots,
    gates: BarrierGates,
}

/// The serving runtime's barrier gate cells, read from the pinned context once
/// per function at its entry. The cells belong to the runtime, which a function
/// invocation never changes, so every barrier reuses the entry values instead
/// of copying the pinned register and reloading the cell pointer.
#[derive(Default)]
struct BarrierGates {
    context: Option<cranelift_codegen::ir::Value>,
    mark_phase: Option<cranelift_codegen::ir::Value>,
    card_epoch: Option<cranelift_codegen::ir::Value>,
}

#[derive(Default)]
struct CleanupState {
    /// Lexical scope frames of registered `defer` actions: synthetic
    /// statements whose operands were already evaluated into hidden locals,
    /// plus (async only) the frame offset of the registration FLAG consumed
    /// before cleanup begins.
    defer_stack: DeferStack,
    defer_counter: usize,
    /// Pre-zeroed registration flags for synchronous defer sites in the
    /// lexical block currently being emitted, keyed by source span.
    sync_defer_flags: im::HashMap<crate::ir::lowered::LirDeferId, cranelift_codegen::ir::StackSlot>,
    /// Synchronous lexical scopes that are valid recovery continuations.
    /// These continuations apply to synchronous panic unwinding.
    panic_scopes: Chain<PanicScope>,
    /// Defer registrations already consumed on the cleanup path currently
    /// being emitted. A nested panic must not execute them again.
    unavailable_defer_ids: im::HashSet<usize>,
    /// Identity of the consumed-registration set during normal defer replay.
    sync_cancel_defer_context: usize,
    /// Number of compiler-generated panic-defer entries surrounding the code
    /// currently being emitted. A nested panic abandons each before raising
    /// its own panic record.
    panic_defer_codegen_depth: usize,
    /// Direct `recover()` calls lower to the runtime capability only while a
    /// recovery-capable deferred HIR body is being emitted. Helpers/lambdas
    /// are separate functions and therefore start at zero.
    recover_eligible_depth: usize,
    /// Scope resume blocks that have an incoming recovery edge.
    panic_recovery_targets: HashSet<cranelift_codegen::ir::Block>,
    /// Shared abnormal return used by synchronous non-boundary functions.
    /// Callees return an ABI-safe neutral value while panic state remains
    /// active; callers branch before observing that value.
    panic_return_block: Option<cranelift_codegen::ir::Block>,
    /// Shadow-root depth inherited from the caller at function entry. Omitted
    /// for synchronous bodies proven unable to push roots (root_effect).
    panic_function_root_depth: Option<cranelift_codegen::ir::Value>,
    /// Observed post-call depth at entry to a fresh continuation block. Reuse
    /// is restricted to this block before any intervening call instruction.
    panic_depth_snapshot: Option<(cranelift_codegen::ir::Block, cranelift_codegen::ir::Value)>,
    emitting_sync_cancel_cleanup: bool,
    sync_cancel_cleanups: HashMap<SyncCancelCleanupKey, cranelift_codegen::ir::Block>,
    sync_cancel_suffixes: HashMap<
        (
            usize,
            usize,
            Option<cranelift_codegen::ir::Block>,
            cranelift_codegen::ir::Block,
        ),
        cranelift_codegen::ir::Block,
    >,
    /// Invocation-constant native-stack safepoint countdown pointer (null outside
    /// task stacks) known to dominate the current LIR block.
    sync_native_active: Option<cranelift_codegen::ir::Value>,
    lir_cleanup_exit: Option<(cranelift_codegen::ir::Block, usize, bool)>,
    /// Async defer sites recorded while emitting a poll fn — consumed by the
    /// generated cancel entry.
    collected_defer_sites: Vec<AsyncDeferSite>,
    /// `lock` critical sections enclosing the code currently being emitted,
    /// outermost first.
    lock_scopes: Chain<CoopLockScope>,
    /// Every `lock` site seen while emitting a poll fn — consumed by the
    /// generated cancel entry, which has no lexical context of its own.
    collected_lock_sites: Vec<AsyncLockSite>,
    /// Monotonic sequence shared by `collected_defer_sites` and
    /// `collected_lock_sites`, so the cancel entry can merge them back into one
    /// reverse-lexical cleanup order.
    collected_cleanup_order: usize,
}

#[derive(Default)]
struct LirReuseState {
    scalar_appends: std::rc::Rc<scalar_append::Prepared>,
    append_loop: Option<scalar_append::Cached>,
    root_aliases: HashMap<crate::ir::lowered::LirLocalId, crate::ir::lowered::LirLocalId>,
    /// Array loads the current GC-free run of LIR instructions can reuse;
    /// `None` outside such a run.
    lir_reuse: Option<transient_roots::LirReuse>,
    lir_nonnegative: nonnegative::Proof,
    /// Frame slot the array fault paths share for their operands; see
    /// `emit_array_access`.
    array_fault_spill: Option<cranelift_codegen::ir::StackSlot>,
    /// Frame slot every indirect call site shares for its panic-depth
    /// snapshot; the value lives only from one call's snapshot to its
    /// check, so one slot per function suffices. See `emit_lir_indirect_call`.
    indirect_depth_spill: Option<cranelift_codegen::ir::StackSlot>,
    indirect_leaf_promoted: bool,
    interface_call_promoted: bool,
    array_backedge: Option<cranelift_codegen::ir::Block>,
    rolling_remainder: Option<array_loop::RollingRemainder>,
    loop_poll: Option<emit_stmt::LoopPoll>,
    /// Preserve live loop registers only; entry polls use the ordinary ABI.
    preserving_loop_poll: bool,
}

struct FunctionDiagnostics<'a> {
    /// Debug call-chain frames installed by this generated function and not
    /// yet popped on the source path currently being emitted.
    callstack_frame_depth: usize,
    /// Source call frames opened before their argument expressions. They can
    /// span LIR edges and must be replayed when a cooperative poll resumes.
    lir_call_frames: im::Vector<(String, crate::diagnostics::Span)>,
    lir_reference_scopes: im::Vector<im::Vector<FlatReferenceDebug>>,
    /// Source span of the statement being emitted. Debug builds publish it as
    /// the runtime fault site before every runtime call that can raise, so a
    /// fault with no location of its own (array bounds, a blocked channel op,
    /// an awaited cancelled task) still records `file:line:column` in its
    /// `PanicInfo`.
    fault_site_span: Option<crate::diagnostics::Span>,
    /// Build mode for debug checks and instrumentation.
    build_mode: BuildMode,
    overflow_checks: crate::driver::OverflowChecks,
    /// Publish source call frames and statement sites (see `Codegen`).
    call_trace: bool,
    /// Source file path used in runtime diagnostics.
    source_file: &'a str,
    /// Source-level owner of diagnostic locations (including class qualification).
    diagnostic_function: String,
    diagnostic_async: bool,
    /// One function-local symbol identity for the immutable helper descriptor.
    /// Re-declaring the same data at each cold call would keep distinct address
    /// values live across hot loops and force their poll gates to spill.
    overflow_helper_literal: Option<cranelift_codegen::ir::GlobalValue>,
    /// One source-file lookup/declaration per function, including a missing literal.
    fault_file_literal: Option<Option<cranelift_codegen::ir::GlobalValue>>,
    /// A proven runtime-only body has published its marker at entry; no body
    /// operation can replace it, so subsequent runtime calls need no store.
    stack_helper_established: bool,
}

#[derive(Default)]
struct SuspensionState {
    /// When emitting a cooperative poll fn: the async frame pointer, so a
    /// `return` inside nested statement control flow (e.g. a statement-position
    /// match arm) stores the result and returns the Ready status
    /// instead of a future pointer.
    coop_frame: Option<cranelift_codegen::ir::Value>,
    coop_suspend_points: Option<CoopSuspendPoints>,
    /// Byte offset of the poll frame's `__result` slot, when it has one.
    coop_result_offset: Option<i32>,
    /// Base pointer of this function's heap async frame, if one was allocated
    /// (functions with values that must survive suspension).
    async_frame: Option<cranelift_codegen::ir::Value>,
    /// For a suspending function with a frame: maps each GC-managed frame-backed name
    /// (param or annotated local) to its byte offset in the frame.
    async_frame_offsets: HashMap<crate::diagnostics::Span, i32>,
    /// LIR-owned async frame slots. This is the identity map used by the LIR
    /// poll emitter; source spans remain available only for diagnostics.
    lir_frame_offsets: HashMap<crate::ir::lowered::LirLocalId, i32>,
    lir_confined_maps: bool,
    lir_preselected_receives: std::collections::HashSet<crate::ir::lowered::LirLocalId>,
    cleanup_selector_offset: Option<i32>,
    lir_defer_offsets: HashMap<crate::ir::lowered::LirDeferId, i32>,
    lir_send_offsets: HashMap<crate::ir::lowered::LirLocalId, i32>,
    /// Frame locals filled by an ordinary suspending call.
    direct_await_tasks: std::rc::Rc<std::collections::HashSet<crate::ir::lowered::LirLocalId>>,
    /// Set while initializing an explicit same-task callee frame instead of
    /// publishing a spawned task.
    initializing_callee: bool,
    /// Publishing a frame must finish registering its lexical loan cleanup
    /// before a pending cancellation can unwind the parent.
    publishing_task: bool,
    local_spawn: bool,
}

#[derive(Default)]
struct FunctionLocals<'a> {
    /// When compiling `fn main() -> Result<void, E>`: the error payload type `E`.
    /// Each return inspects the Result and exits accordingly.
    main_result_err_ty: Option<Type>,
    // Cleanup snapshots share unchanged slots; writes copy radix-vector paths.
    vars: LocalStorage,
    current_class: Option<&'a str>,
    is_async: bool,
    terminated: bool,
    /// Locals of this function whose address is taken by some `&place`
    /// argument. They are bound to a stack slot at their declaration instead of
    /// to an SSA variable, so the slot exists on every path and is written
    /// exactly where the binding says.
    address_taken: HashSet<LirLocalId>,
}

#[derive(Default)]
struct FunctionRoots {
    /// Number of GC roots currently on the root stack for this function invocation.
    gc_root_count: usize,
    root_reservation: Option<RootReservation>,
    root_peak_count: usize,
    /// Temporary roots indexed by live root depth and spill width.
    temporary_root_slots: HashMap<(usize, u32), cranelift_codegen::ir::StackSlot>,
    /// Cooperative poll functions may keep a GC local in a native stack slot
    /// when liveness proves that its value does not cross a suspension. Track
    /// those binding roots separately so every poll return can pop them and a
    /// resumed poll can register the fresh invocation's corresponding slots.
    /// `None` outside a cooperative poll function.
    coop_shadow_roots: Option<CoopShadowRoots>,
}

#[derive(Default)]
struct CoopShadowRoots {
    /// Stable native-stack countdown shared with synchronous callees.
    poll_counter: Option<cranelift_codegen::ir::Value>,
    /// Binding-root slots active at the current source position, in shadow-stack
    /// order. Temporary expression roots are deliberately excluded: reaching a
    /// suspension while one is active is a codegen invariant violation.
    active: im::Vector<cranelift_codegen::ir::StackSlot>,
    /// Every binding-root slot allocated in the poll function. Dispatch clears
    /// these slots before examining the saved state, so resume-time tracing sees
    /// null rather than stale bytes from the new native stack frame.
    all: Vec<cranelift_codegen::ir::StackSlot>,
}

impl CoopShadowRoots {
    fn push_binding(&mut self, slot: cranelift_codegen::ir::StackSlot) {
        assert!(
            self.all
                .last()
                .is_none_or(|last| last.as_u32() < slot.as_u32()),
            "binding root slots must be allocated and tracked once"
        );
        self.active.push_back(slot);
        self.all.push(slot);
    }
}

#[derive(Clone, Default)]
struct CoopSuspendPoints(std::rc::Rc<std::cell::RefCell<Vec<CoopSuspendPoint>>>);

impl CoopSuspendPoints {
    fn len(&self) -> usize {
        self.0.borrow().len()
    }
    fn push(&self, point: CoopSuspendPoint) {
        self.0.borrow_mut().push(point);
    }
}

struct CoopSuspendPoint {
    resume: cranelift_codegen::ir::Block,
    roots: im::Vector<cranelift_codegen::ir::StackSlot>,
    call_frames: im::Vector<(String, crate::diagnostics::Span)>,
    reference_restore: Option<cranelift_codegen::ir::Block>,
}

#[derive(Clone, PartialEq)]
struct FlatReferenceDebug {
    argument: crate::ir::lowered::LirOperand,
    callee: FunctionId,
    index: usize,
}

/// Size of the reference cell a `&`/`&mut` argument points to: a managed base
/// word (null for native stack storage) followed by a byte offset. Passing the
/// owner and offset instead of an interior pointer lets a moving collection
/// relocate the owner without pinning it (relocatable roots).
const REFERENCE_CELL_BYTES: u32 = 16;

#[derive(Clone)]
enum VarStorage {
    Value {
        var: Variable,
    },
    Stack {
        slot: cranelift_codegen::ir::StackSlot,
        ty: Type,
    },
    /// A `&`/`&mut` parameter: `var` holds the address of the caller's
    /// reference cell, never a raw interior pointer.
    ReferencePtr {
        var: Variable,
        ty: Type,
    },
    /// A copied {owner, offset} cell in the stable async frame. Only the
    /// owner word is traced; each access derives the current target address.
    FrameReference {
        offset: i32,
        ty: Type,
    },
    /// A slot inside the heap async frame (async frame roots). `offset` is the byte
    /// offset of the slot from the frame base; the frame base lives in
    /// `FuncGen.suspension.async_frame`. Used for values that must survive `await`.
    Frame {
        offset: i32,
        ty: Type,
    },
}

impl VarStorage {
    fn async_local(local: &crate::ir::lowered::LirLocal, offset: i32) -> Self {
        if local.storage_kind == crate::ir::lowered::LirStorageKind::ReferenceCell {
            Self::FrameReference {
                offset,
                ty: local.ty.clone(),
            }
        } else {
            Self::Frame {
                offset,
                ty: if local.storage_kind == crate::ir::lowered::LirStorageKind::Continuation {
                    Type::I64
                } else {
                    local.ty.clone()
                },
            }
        }
    }
}

/// Async-task frame slot indices used with [`async_frame_slot_offset`].
/// The header layout is shared with the runtime through [`willow_abi::async_frame`].
/// Every async/task frame begins with these fixed data slots after its header:
/// slot 0 holds the task's RESULT value, slot 1 holds its scheduler TASK ID.
const FRAME_SLOT_RESULT: usize = willow_abi::continuation_frame::RESULT_SLOT;
const FRAME_SLOT_TASK_ID: usize = willow_abi::continuation_frame::TASK_ID_SLOT;

/// Frame-header status bits and terminal codes come from [`willow_abi::frame_status`]
/// and [`willow_abi::FrameTerminalStatus`], shared with the runtime.
/// Bits 0..2 are the terminal code (0 pending, 1 completed, 2 cancelled,
/// 3 panicked); higher bits carry sticky flags such as cancel-requested.
const WILLOW_FRAME_STATUS_TERMINAL_MASK: i64 = willow_abi::frame_status::TERMINAL_MASK;
const WILLOW_FRAME_STATUS_CANCELLED: i64 = willow_abi::FrameTerminalStatus::Cancelled as i64;

/// Byte offset of data slot `n` from the frame base, using the shared ABI layout.
fn async_frame_slot_offset(n: usize, pointer_bytes: u32) -> i32 {
    willow_abi::async_frame::data_slot_offset(n as u32, pointer_bytes) as i32
}

impl<'a, 'b> FuncGen<'a, 'b> {
    /// All entry paths start with the same empty emission state. Callers only
    /// supply the state specific to their body, poll entry or cancellation entry.
    /// Async bodies use the cooperative poll path, so `is_async` starts false
    /// even when the diagnostic owner is an async source function.
    fn new(builder: &'a mut FunctionBuilder<'b>, unit: &'a mut UnitCodegenContext<'_>) -> Self {
        Self {
            builder,
            handle_debug_outputs: &unit.output.handle_debug_outputs,
            module: &mut unit.output.module,
            gc_bitmap_descriptors: &mut unit.output.gc_bitmap_descriptors,
            gc_layout_descriptors: &mut unit.output.gc_layout_descriptors,
            gc_header_templates: &mut unit.output.gc_header_templates,
            gc_array_templates: &mut unit.output.gc_array_templates,
            func_ids: &unit.func_ids,
            func_return_types: &unit.func_return_types,
            fn_types: &unit.fn_types,
            func_param_modes: &unit.func_param_modes,
            func_param_debug: &unit.func_param_debug,
            runtime_names: &unit.output.runtime_names,
            function_may_panic: &unit.function_may_panic,
            known_modules: &unit.known_modules,
            visible_modules: &unit.visible_modules,
            builtin_module_aliases: &unit.builtin_module_aliases,
            lambda_names: &unit.lambda_names,
            leaf_lambdas: &unit.leaf_lambdas,
            cooperative_leaves: &unit.cooperative_leaves,
            indirect_leaves: &unit.indirect_leaves,
            static_objects: &mut unit.output.static_objects,
            string_literals: &unit.output.string_literals,
            function_value_slots: &mut unit.output.function_value_slots,
            classes: ClassView::new(&unit.type_scope, &unit.layout_queries),
            static_storage: &unit.static_storage,
            enum_infos: &unit.enum_infos,
            class_descriptor_ids: &unit.class_descriptor_ids,
            dispatch_cache: &unit.dispatch_cache,
            vtable_ids: &unit.vtable_ids,
            interface_slot_targets: &unit.interface_slot_targets,
            interface_slot_summaries: &unit.output.interface_slot_summaries,
            interface_leaf_methods: &unit.output.interface_leaf_methods,
            enum_payload_layouts: &mut unit.output.enum_payload_layouts,
            cleanup: CleanupState::default(),
            reuse: LirReuseState::default(),
            diagnostics: FunctionDiagnostics {
                callstack_frame_depth: 0,
                lir_call_frames: im::Vector::new(),
                lir_reference_scopes: im::Vector::new(),
                fault_site_span: None,
                build_mode: unit.build_mode,
                overflow_checks: unit.overflow_checks,
                call_trace: unit.call_trace,
                source_file: &unit.source_file,
                diagnostic_function: String::new(),
                diagnostic_async: false,
                overflow_helper_literal: None,
                fault_file_literal: None,
                stack_helper_established: false,
            },
            suspension: SuspensionState::default(),
            locals: FunctionLocals::default(),
            roots: FunctionRoots::default(),
            gates: BarrierGates::default(),
        }
    }
}

impl<'a, 'b> FuncGen<'a, 'b> {
    /// Cranelift 0.134 requires the target pointer type when lowering the
    /// implicit address calculation performed by stack-slot loads/stores.
    fn stack_load(
        &mut self,
        ty: cranelift_codegen::ir::Type,
        slot: cranelift_codegen::ir::StackSlot,
    ) -> cranelift_codegen::ir::Value {
        let ptr_ty = reference_type(self.module.target_config());
        self.builder.ins().stack_load(ptr_ty, ty, slot, 0)
    }

    fn stack_store(
        &mut self,
        value: cranelift_codegen::ir::Value,
        slot: cranelift_codegen::ir::StackSlot,
    ) {
        if let Some(reuse) = &mut self.reuse.lir_reuse {
            reuse.slots.remove(&slot);
        }
        let ptr_ty = reference_type(self.module.target_config());
        self.builder.ins().stack_store(ptr_ty, value, slot, 0);
    }

    /// Look up a declared runtime/user function id by symbol name, with a clear
    /// panic if it was never declared (e.g. a backend symbol missing from
    /// `abi.rs`) instead of an opaque index-out-of-bounds.
    fn func_id(&self, name: &str) -> FuncId {
        if crate::backend::abi::runtime_symbol(name).is_some_and(|symbol| {
            symbol
                .effects()
                .contains(crate::backend::abi::RuntimeEffects::MAY_PANIC)
        }) {
            panic!(
                "backend: MAY_PANIC runtime symbol `{name}` must be emitted through the runtime-call API"
            );
        }
        *self
            .func_ids
            .get(name)
            .unwrap_or_else(|| panic!("backend: undeclared runtime symbol `{name}`"))
    }
    fn is_interface_pair(&self, ty: &Type) -> bool {
        matches!(ty, Type::Named(n) | Type::Generic(n, _) if self.classes.is_interface(n))
    }

    fn is_inline_pair(&self, ty: &Type) -> bool {
        option_repr::is_scalar_pair(ty) || self.is_interface_pair(ty)
    }

    fn clif_type(&self, ty: &Type) -> cranelift_codegen::ir::Type {
        if self.is_interface_pair(ty) {
            types::I128
        } else {
            clif_type(reference_type(self.module.target_config()), ty)
        }
    }

    fn value_slot_kind(&self, ty: &Type) -> willow_abi::SlotKind {
        if self.is_interface_pair(ty) {
            willow_abi::SlotKind::InterfacePair
        } else {
            type_helpers::value_slot_kind(ty, self.enum_infos)
        }
    }

    fn option_repr(&self, ty: &Type) -> Option<option_repr::OptionRepr> {
        option_repr::option_inner(ty).map(|inner| self.option_payload_repr(inner))
    }

    fn option_payload_repr(&self, inner: &Type) -> option_repr::OptionRepr {
        if self.is_interface_pair(inner) {
            option_repr::OptionRepr::BoxedTaggedEnum
        } else {
            option_repr::option_payload_repr(inner, self.enum_infos)
        }
    }

    /// Bind a by-value parameter as a plain SSA variable. GC-managed values
    /// bound this way are NOT rooted; only a body that can never reach a
    /// safepoint may bind them so.
    fn bind_unrooted_param(
        &mut self,
        name: &LirLocalId,
        ty: &Type,
        val: cranelift_codegen::ir::Value,
    ) {
        let var = self.builder.declare_var(self.clif_type(ty));
        self.builder.def_var(var, val);
        self.locals.vars.insert(*name, VarStorage::Value { var });
    }

    fn bind_param(
        &mut self,
        name: &LirLocalId,
        ty: &Type,
        mode: &ParamMode,
        val: cranelift_codegen::ir::Value,
    ) {
        match mode {
            ParamMode::Value if is_gc_managed(ty, self.enum_infos) => {
                // GC-managed value parameters must live in a stack slot so the
                // GC can find and trace them during any allocation in the body.
                let slot = self.builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    self.clif_type(ty).bytes(),
                    0,
                ));
                self.stack_store(val, slot);
                self.emit_push_root_slot(slot);
                self.locals.vars.insert(
                    *name,
                    VarStorage::Stack {
                        slot,
                        ty: ty.clone(),
                    },
                );
            }
            ParamMode::Value if self.locals.address_taken.contains(name) => {
                // The body passes `&name` somewhere, so the parameter needs an
                // address that exists from entry rather than one conjured at
                // whichever `&` the control flow happens to reach first.
                let storage = self.create_local_stack_slot(ty, val);
                self.locals.vars.insert(*name, storage);
            }
            ParamMode::Value => self.bind_unrooted_param(name, ty, val),
            ParamMode::Reference { .. } => {
                let ptr_ty = reference_type(self.module.target_config());
                let var = self.builder.declare_var(ptr_ty);
                self.builder.def_var(var, val);
                self.locals.vars.insert(
                    *name,
                    VarStorage::ReferencePtr {
                        var,
                        ty: ty.clone(),
                    },
                );
            }
        }
    }

    /// Bind a parameter directly into an async frame slot (async frame roots): store
    /// the incoming value at `offset` and record `Frame` storage so all later
    /// reads/writes go through the heap frame, which survives `await`.
    fn bind_param_framed(
        &mut self,
        name: &LirLocalId,
        ty: &Type,
        val: cranelift_codegen::ir::Value,
        offset: i32,
    ) {
        let base = self
            .suspension
            .async_frame
            .expect("bind_param_framed requires an allocated async frame");
        self.emit_gc_heap_store(base, offset, val, ty, GcStoreDestination::AsyncFrameSlot);
        self.locals.vars.insert(
            *name,
            VarStorage::Frame {
                offset,
                ty: ty.clone(),
            },
        );
    }

    fn create_local_stack_slot(
        &mut self,
        ty: &Type,
        val: cranelift_codegen::ir::Value,
    ) -> VarStorage {
        let slot = self.builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            self.clif_type(ty).bytes().max(8),
            0,
        ));
        self.stack_store(val, slot);
        VarStorage::Stack {
            slot,
            ty: ty.clone(),
        }
    }

    fn load_var(&mut self, storage: &VarStorage) -> cranelift_codegen::ir::Value {
        match storage {
            VarStorage::Value { var, .. } => self.builder.use_var(*var),
            VarStorage::Stack { slot, ty } => self.stack_load(self.clif_type(ty), *slot),
            VarStorage::ReferencePtr { var, ty } => {
                let ptr = self.reference_cell_address(*var);
                self.builder.ins().load(
                    self.classes
                        .clif_type(reference_type(self.module.target_config()), ty),
                    MemFlagsData::new(),
                    ptr,
                    0,
                )
            }
            VarStorage::FrameReference { offset, ty } => {
                let cell = self.frame_reference_cell(*offset);
                let address = self.reference_cell_value_address(cell);
                let clif_ty = self.clif_type(ty);
                self.builder
                    .ins()
                    .load(clif_ty, MemFlagsData::new(), address, 0)
            }
            VarStorage::Frame { offset, ty } => {
                let base = self
                    .suspension
                    .async_frame
                    .expect("frame-backed var requires an allocated async frame");
                self.builder.ins().load(
                    self.classes
                        .clif_type(reference_type(self.module.target_config()), ty),
                    MemFlagsData::new(),
                    base,
                    *offset,
                )
            }
        }
    }

    fn store_var(&mut self, storage: &VarStorage, val: cranelift_codegen::ir::Value) {
        match storage {
            VarStorage::Value { var, .. } => self.builder.def_var(*var, val),
            VarStorage::Stack { slot, .. } => {
                self.stack_store(val, *slot);
            }
            VarStorage::ReferencePtr { var, ty } => {
                let cell = self.builder.use_var(*var);
                self.store_indirect_reference(cell, val, ty);
            }
            VarStorage::FrameReference { offset, ty } => {
                let cell = self.frame_reference_cell(*offset);
                self.store_indirect_reference(cell, val, ty);
            }
            VarStorage::Frame { offset, ty } => {
                let base = self
                    .suspension
                    .async_frame
                    .expect("frame-backed var requires an allocated async frame");
                self.emit_gc_heap_store(base, *offset, val, ty, GcStoreDestination::AsyncFrameSlot);
            }
        }
    }

    /// Re-derive a reference parameter's address from its caller-owned cell
    /// (`base + offset`, see [`REFERENCE_CELL_BYTES`]). The caller roots the
    /// base slot, so a moving collection rewrites it; deriving the address at
    /// each access means no interior pointer is held across a GC point.
    fn reference_cell_address(&mut self, cell: Variable) -> cranelift_codegen::ir::Value {
        let cell = self.builder.use_var(cell);
        self.reference_cell_value_address(cell)
    }

    fn frame_reference_cell(&mut self, offset: i32) -> cranelift_codegen::ir::Value {
        self.builder.ins().iadd_imm_s(
            self.suspension.async_frame.expect("reference frame"),
            i64::from(offset),
        )
    }

    fn reference_cell_value_address(
        &mut self,
        cell: cranelift_codegen::ir::Value,
    ) -> cranelift_codegen::ir::Value {
        let ptr_ty = reference_type(self.module.target_config());
        let base = self
            .builder
            .ins()
            .load(ptr_ty, MemFlagsData::new(), cell, 0);
        let offset = self
            .builder
            .ins()
            .load(ptr_ty, MemFlagsData::new(), cell, 8);
        self.builder.ins().iadd(base, offset)
    }

    /// Store through the reference cell `cell` (`{base, offset}`). A managed
    /// value passes the cell's base (a payload start, or null for a native
    /// stack slot) with the slot, so the barrier can publish a value stored
    /// into a shared object and remember the slot's card.
    fn store_indirect_reference(
        &mut self,
        cell: cranelift_codegen::ir::Value,
        val: cranelift_codegen::ir::Value,
        ty: &Type,
    ) {
        if !is_gc_managed(ty, self.enum_infos) {
            let address = self.reference_cell_value_address(cell);
            self.builder
                .ins()
                .store(MemFlagsData::new(), val, address, 0);
            return;
        }
        let ptr_ty = reference_type(self.module.target_config());
        let base = self
            .builder
            .ins()
            .load(ptr_ty, MemFlagsData::new(), cell, 0);
        let offset = self
            .builder
            .ins()
            .load(ptr_ty, MemFlagsData::new(), cell, 8);
        let slot = self.builder.ins().iadd(base, offset);
        self.emit_indirect_reference_store(base, slot, val);
    }

    /// If `target_ty` is an interface and `value`'s static type is a class that
    /// implements it, box the value; otherwise return it unchanged. Used at the
    /// MVP coercion sites: let init, function args, return, and assignment.
    fn coerce_to_target(
        &mut self,
        value: cranelift_codegen::ir::Value,
        value_ty: &Type,
        target_ty: &Type,
    ) -> cranelift_codegen::ir::Value {
        // A canonical `Option<T>` is deliberately not unwrapped here: its
        // payload coercion happens inside explicit `Some(...)` construction.
        // The interface name comes from either a plain interface (`Animal`) or a
        // generic interface instantiation (`Box<String>`); type args do not
        // change the vtable, so boxing is identical.
        let iface_name = match target_ty {
            Type::Named(n) | Type::Generic(n, _) => n,
            _ => return value,
        };
        if !self.classes.is_interface(iface_name) {
            return value;
        }
        // Already an interface value (same interface): identity.
        if let Type::Named(vn) | Type::Generic(vn, _) = value_ty
            && vn == iface_name
        {
            return value;
        }
        // Shared supertables preserve the target's method numbering. Only
        // static table pointers are followed; the object stays unchanged.
        if let Type::Named(vn) | Type::Generic(vn, _) = value_ty
            && self.classes.is_interface(vn)
        {
            return match vtable_layout::super_path(&self.classes, vn, iface_name) {
                Some(path) if !path.is_empty() => self.emit_interface_rewiden(value, &path),
                _ => value,
            };
        }
        if self.coercion_boxes(value_ty, target_ty)
            && let Type::Named(class_name) = value_ty
        {
            return self.emit_interface_box(
                value,
                &class_name.to_string(),
                &iface_name.to_string(),
            );
        }
        value
    }

    /// Whether [`Self::coerce_to_target`] pairs a class object with a vtable.
    /// Interface values are inline object/vtable pairs, so
    /// this builds no heap box: no coercion reaches a GC safepoint, and
    /// callers may keep using relocatably rooted operands across one.
    fn coercion_boxes(&self, value_ty: &Type, target_ty: &Type) -> bool {
        matches!(target_ty, Type::Named(n) | Type::Generic(n, _) if self.classes.is_interface(n))
            && matches!(value_ty, Type::Named(n) if self.classes.is_class(n))
    }

    /// Declared explicit method parameter types, excluding the receiver.
    fn method_param_types(&self, mangled: &str) -> Option<Vec<Type>> {
        match self.fn_types.get(mangled) {
            Some(Type::Fn(params, _, _)) if !params.is_empty() => Some(params[1..].to_vec()),
            _ => None,
        }
    }

    fn static_call_class_name(&self, class_name: &str) -> String {
        if is_self_type_name(class_name) {
            self.locals.current_class.unwrap_or(class_name).to_string()
        } else {
            class_name.to_string()
        }
    }

    /// Convert a raw i64 word back to the appropriate CLIF value for the given type.
    fn coerce_i64_to(
        &mut self,
        raw: cranelift_codegen::ir::Value,
        ty: &Type,
    ) -> cranelift_codegen::ir::Value {
        match ty {
            Type::F64 => self
                .builder
                .ins()
                .bitcast(types::F64, MemFlagsData::new(), raw),
            ty if ty.scalar_layout().is_some_and(|l| l.bits < 64) => {
                let target = self.clif_type(ty);
                self.builder.ins().ireduce(target, raw)
            }
            Type::Bool => self.builder.ins().ireduce(types::I8, raw),
            _ => raw,
        }
    }

    /// Convert a CLIF value of the given type to a raw i64 word (inverse of
    /// [`coerce_i64_to`]). Used to store array elements through the uniform
    /// 64-bit-word array ABI.
    fn coerce_to_i64(
        &mut self,
        val: cranelift_codegen::ir::Value,
        ty: &Type,
    ) -> cranelift_codegen::ir::Value {
        match ty {
            Type::F64 => self
                .builder
                .ins()
                .bitcast(types::I64, MemFlagsData::new(), val),
            ty if ty.scalar_layout().is_some() => self.widen_integer(val, ty),
            Type::Bool => self.builder.ins().uextend(types::I64, val),
            _ => val,
        }
    }

    /// Resolve the concrete payload types for an enum variant.
    /// For generic enums, substitutes type arguments from the scrutinee type.
    fn resolve_variant_payload_types(
        &self,
        enum_name: &str,
        variant: &str,
        scrutinee_ty: &Type,
    ) -> Vec<Type> {
        let Some(enum_info) = self.enum_infos.get(enum_name) else {
            return vec![];
        };
        // Instantiate with type args from the scrutinee if available.
        let type_args: &[Type] = if let Type::Generic(n, args) = scrutinee_ty {
            if n == &TypeId::from_source_name(enum_name) {
                args.as_slice()
            } else {
                &[]
            }
        } else {
            &[]
        };
        let concrete = if enum_info.type_params.is_empty() || type_args.is_empty() {
            enum_info.clone()
        } else {
            enum_info.instantiate(type_args)
        };
        concrete
            .variants
            .iter()
            .find(|v| v.name == variant)
            .map(|v| v.payload_types.clone())
            .unwrap_or_default()
    }

    fn enum_variant_tag(&self, enum_name: &str, variant: &str) -> i64 {
        self.enum_infos
            .get(enum_name)
            .and_then(|e| e.variants.iter().find(|v| v.name == variant))
            .map(|v| v.tag)
            .unwrap_or(0)
    }

    fn enum_is_gc_object_type(&self, enum_name: &str) -> bool {
        self.enum_infos
            .get(enum_name)
            .map(|e| e.variants.iter().any(|v| !v.payload_types.is_empty()))
            .unwrap_or(false)
    }

    /// Load a `ClassName::property` static value from its global storage
    /// (static member support §13.4). The slot holds 8 bytes; the clif type comes from the
    /// property's declared type.
    /// Find a static property's storage, walking the class hierarchy so an
    /// inherited static (`Child::prop` declared on `Base`) resolves to the
    /// declaring class (static member support §16.2). Static members are non-virtual.
    fn lookup_static_storage(&self, class: &str, field: &str) -> Option<StaticStorageInfo> {
        lookup_static_storage_in(self.static_storage, &self.classes, class, field)
    }
}

/// [`FuncGen::lookup_static_storage`] over the raw tables, so LIR eligibility
/// can ask the same question before a `FuncGen` exists. One walk, two callers:
/// the walker must not admit a read the emitter would then resolve differently.
fn lookup_static_storage_in(
    static_storage: &TypeMap<HashMap<String, StaticStorageInfo>>,
    classes: &ClassView<'_>,
    class: &str,
    field: &str,
) -> Option<StaticStorageInfo> {
    let mut current = Some(TypeId::from_source_name(class));
    let mut seen = std::collections::HashSet::new();
    while let Some(name) = current {
        if !seen.insert(name) {
            break;
        }
        if let Some(info) = static_storage
            .get_id(&name)
            .and_then(|fields| fields.get(field))
        {
            return Some(info.clone());
        }
        current = classes.base(&name);
    }
    None
}

fn function_call_return_type(f: &FunctionDecl) -> Type {
    f.return_type.clone().into()
}

fn method_call_return_type(m: &MethodDecl) -> Type {
    m.return_type.clone().into()
}

fn param_debug_from_params(params: &[Param]) -> Vec<ParamDebug> {
    params
        .iter()
        .map(|param| ParamDebug {
            name: param.name.clone(),
            ty: param.ty.clone().into(),
            mode: param.mode.clone(),
        })
        .collect()
}

fn reference_mode_name(mode: &ParamMode) -> &'static str {
    match mode {
        ParamMode::Reference { mutable: true, .. } => "&mut",
        ParamMode::Reference { mutable: false, .. } => "&",
        ParamMode::Value => "value",
    }
}

fn reference_place_kind(expr: &Expr) -> &'static str {
    match expr {
        Expr {
            kind: ExprKind::Var { .. },
            ..
        } => "local",
        Expr {
            kind: ExprKind::FieldAccess { .. },
            ..
        } => "field",
        Expr {
            kind: ExprKind::Index { .. },
            ..
        } => "array_element",
        _ => "expression",
    }
}

use crate::diagnostics::source_map::reference_place_name;

fn channel_runtime_symbol(ty: &Type, symbols: [&'static str; 4]) -> &'static str {
    symbols[match ty {
        Type::I8
        | Type::I16
        | Type::I32
        | Type::U16
        | Type::U32
        | Type::U64
        | Type::Char
        | Type::U8
        | Type::I64 => 0,
        Type::Bool => 1,
        Type::F64 => 2,
        _ => 3,
    }]
}

fn param_abi_type(
    param: &Param,
    pointer_type: cranelift_codegen::ir::Type,
    classes: ClassView<'_>,
) -> cranelift_codegen::ir::Type {
    match &param.mode {
        ParamMode::Reference { .. } => pointer_type,
        ParamMode::Value if matches!(&param.ty, crate::parser::ast::Type::Named(n) | crate::parser::ast::Type::Generic(n, _) if classes.is_interface(n)) => {
            types::I128
        }
        ParamMode::Value => clif_type(pointer_type, &param.ty),
    }
}

#[cfg(test)]
fn gc_ref_mask_for_layout(layout: &[(String, Type)], enum_infos: &TypeMap<EnumInfo>) -> u64 {
    crate::compiler_db::layout::GcTraceLayout::from_fields(layout, |ty| {
        Ok(is_gc_managed(ty, enum_infos))
    })
    .expect("GC classification")
    .mask
}

// ─── Async frame GC metadata ─────────────────────────────────────────────────
//
// A suspending function whose locals are live across a poll return spills them into a
// heap-allocated frame. The runtime allocator
// `willow_async_frame_alloc(slot_count, gc_slot_mask)`
// (crates/willow_runtime/src/async_frame.rs) lays out
// `[state | slot_count | status | data slot 0 | data slot 1 | …]` and shifts
// `gc_slot_mask` past the 3-word header internally. `AsyncFrameLayout` is the
// compiler side: the ordered data-slot layout built by the async state-machine
// emitter and the GC reference mask the runtime needs to trace only the
// heap-reference slots.

/// One data slot of a suspending function's heap frame (excludes the fixed
/// `state`/`slot_count`/`status` header words, which are never GC references).
#[derive(Debug, Clone, PartialEq)]
pub struct AsyncFrameSlot {
    pub storage_kind: crate::ir::lowered::LirStorageKind,
    /// Diagnostic location only. Physical identity is the slot's index;
    /// logical local/defer identities live in the LIR layout's offset maps.
    pub source_span: Option<crate::diagnostics::Span>,
    pub name: String,
    pub ty: Type,
}

/// GC trace metadata for a suspending function frame: the data-slot layout plus the GC
/// reference mask consumed by `willow_async_frame_alloc`. Bit K of
/// `gc_slot_mask` is set iff data slot K holds a GC-managed heap reference.
#[derive(Debug, Clone, PartialEq)]
pub struct AsyncFrameLayout {
    pub slots: Vec<AsyncFrameSlot>,
    pub gc_slot_mask: u64,
    pub gc_payload_bitmap: Vec<u64>,
}

impl AsyncFrameSlot {
    fn scalar_padding() -> Self {
        Self {
            storage_kind: crate::ir::lowered::LirStorageKind::Value,
            source_span: None,
            name: "__scalar_padding".to_string(),
            ty: Type::I64,
        }
    }
}

impl AsyncFrameLayout {
    /// Build a layout from ordered slots, computing the GC reference mask.
    ///
    /// A slot is a GC reference exactly when `is_gc_managed` is true for its
    /// type, so the same predicate governs frame tracing, shadow-stack rooting,
    /// and object-field masks. In particular: class references, strings,
    /// arrays, with-payload (and generic) enums, and `T?` wrapping any of those
    /// are traced; `i64`/`f64`/`bool`/`void`, fieldless enums (immediate tags),
    /// and `T?` of a primitive are not. Channel/Future are opaque runtime
    /// pointers without a `GcHeader`, so they are NOT marked traceable here
    /// either (tracing them would crash the collector, see managed-reference classification);
    /// JoinHandle is represented as a GC async-frame pointer and is traceable.
    pub fn try_new(slots: Vec<AsyncFrameSlot>, enum_infos: &TypeMap<EnumInfo>) -> Result<Self> {
        let mut gc_payload_bitmap =
            vec![0u64; (slots.len() + ASYNC_FRAME_HEADER_WORDS).div_ceil(64)];
        for (k, slot) in slots.iter().enumerate() {
            if slot.storage_kind != crate::ir::lowered::LirStorageKind::Continuation
                && (matches!(
                    slot.storage_kind,
                    crate::ir::lowered::LirStorageKind::GcOwner
                        | crate::ir::lowered::LirStorageKind::ReferenceCell
                ) || (!option_repr::is_scalar_pair(&slot.ty)
                    && is_gc_managed(&slot.ty, enum_infos)))
            {
                let word = k + ASYNC_FRAME_HEADER_WORDS;
                gc_payload_bitmap[word / 64] |= 1 << (word % 64);
            }
        }
        let gc_slot_mask = slots
            .iter()
            .take(ASYNC_FRAME_GC_SLOT_CAPACITY)
            .enumerate()
            .fold(0u64, |mask, (k, slot)| {
                if slot.storage_kind != crate::ir::lowered::LirStorageKind::Continuation
                    && (matches!(
                        slot.storage_kind,
                        crate::ir::lowered::LirStorageKind::GcOwner
                            | crate::ir::lowered::LirStorageKind::ReferenceCell
                    ) || (!option_repr::is_scalar_pair(&slot.ty)
                        && is_gc_managed(&slot.ty, enum_infos)))
                {
                    mask | (1u64 << k)
                } else {
                    mask
                }
            });
        Ok(Self {
            slots,
            gc_slot_mask,
            gc_payload_bitmap,
        })
    }

    /// Number of data slots (the `slot_count` argument to the runtime allocator).
    pub fn slot_count(&self) -> usize {
        self.slots.len()
    }

    /// Whether data slot `k` holds a GC-managed heap reference.
    #[cfg(test)]
    pub fn slot_is_gc_ref(&self, k: usize) -> bool {
        k < self.slots.len() && {
            let word = k + ASYNC_FRAME_HEADER_WORDS;
            self.gc_payload_bitmap[word / 64] & (1 << (word % 64)) != 0
        }
    }
}

/// The element type of an `Array<T>` or `Range<i64>`, or `Void` for any other
/// type (a recovery path after a type error).
fn array_element_type(ty: &Type) -> Type {
    match ty {
        Type::Array(elem) => (**elem).clone(),
        // FrozenArray<T> indexing yields T.
        Type::Generic(_, _) if builtin_types::unary_arg(ty, B::FrozenArray).is_some() => {
            builtin_types::unary_arg(ty, B::FrozenArray)
                .expect("the guarded FrozenArray type has an element argument")
                .clone()
        }
        Type::Generic(name, args)
            if crate::semantic::builtin_types::resolve_name(name)
                == Some(crate::semantic::builtin_types::BuiltinTypeId::Range)
                && args.as_slice() == [Type::I64] =>
        {
            Type::I64
        }
        _ => Type::Void,
    }
}

/// The error payload type `E` if `f` returns `Result<void, E>`, else `None`.
/// Such a function (when it is `main`) lowers to a void `willow_user_main` that
/// inspects the result and exits accordingly.
fn main_result_err_type(f: &FunctionDecl) -> Option<Type> {
    builtin_types::binary_args(&f.return_type, B::Result)
        .filter(|(ok, _)| **ok == (Type::Void).to_source())
        .map(|(_, err)| err.into())
}

#[cfg(test)]
mod symbol_namespace_tests;

#[cfg(test)]
mod tests;

// ── Reference debug string collection helpers ────────────────────────────────

// ── String literal collection helpers ─────────────────────────────────────────

// ── Lambda collection helpers ─────────────────────────────────────────────────

// ── Spawn-site collection helpers ────────────────────────────────────────────
// Returns (span, tramp_name, callee_name) for every Expr::Spawn in the program.

// ── Nil-check string pre-scan ─────────────────────────────────────────────────
// Collect all field names and method names referenced in the program so their
// string literals can be pre-declared before any function is compiled.

/// Address-stable bindings are explicit places in the executable LIR. Include
/// cleanup regions because their captures may take an outer binding's address.
pub(super) fn lir_address_taken_locals(
    function: &crate::ir::lowered::LirFunction,
) -> HashSet<LirLocalId> {
    use crate::ir::lowered::LirInst;
    let mut taken = HashSet::new();
    let mut pending = vec![(
        function,
        function
            .locals
            .iter()
            .map(|local| Some(local.id))
            .collect::<Vec<_>>(),
    )];
    while let Some((function, to_root)) = pending.pop() {
        for instruction in function.blocks.iter().flat_map(|block| &block.instrs) {
            match instruction {
                LirInst::Compute { value, .. } => {
                    for operand in value.operands() {
                        if let Some(local) = operand.borrowed_local()
                            && let Some(root) = to_root[local.0 as usize]
                        {
                            taken.insert(root);
                        }
                    }
                }
                LirInst::Defer { body, .. } => {
                    let child = body
                        .function
                        .locals
                        .iter()
                        .map(|local| {
                            local
                                .capture_source
                                .and_then(|parent| to_root[parent.0 as usize])
                        })
                        .collect();
                    pending.push((&body.function, child));
                }
                _ => {}
            }
        }
    }
    taken
}

#[cfg(test)]
mod class_layout_tests;

impl Codegen {
    pub fn set_rust_bridge_symbols(&mut self, symbols: &crate::rust_bridge_ir::RustBridgeSymbols) {
        self.output.rust_bridge_symbols = symbols
            .iter()
            .map(|(key, symbol)| (key.clone(), symbol.abi_symbol.clone()))
            .collect();
    }
}
