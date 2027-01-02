mod checker_context;

use crate::parser::ast::ExprKind;
use crate::semantic::builtin_constructors::{BuiltinConstructor, ConstructorParam};
use crate::semantic::ids::is_self_type_name;
mod contracts;
#[cfg(test)]
mod contracts_tests;
#[cfg(test)]
mod core_models;
mod effect_contracts;
pub(crate) mod interaction_bounds;
mod interaction_flow;
#[cfg(test)]
mod positive_effect_tests;
use crate::id_collections::IdMap;
pub use effect_contracts::{PanicBasis, PanicEvidence, PanicStatus, RuntimeChecks};
pub(crate) mod lock_order;
pub(crate) mod purity;
#[cfg(test)]
mod sending_tests;
#[cfg(test)]
mod shared_access_tests;
#[cfg(test)]
mod task_loan_diagnostic_tests;
mod task_loan_diagnostics;
#[cfg(test)]
mod task_loan_flow_tests;

use crate::qualified_name::QualifiedName;
use crate::semantic::async_borrows::ReferenceArgMode;
pub(crate) mod analysis;
pub(crate) mod body;
pub(crate) use body::BodyEnvironment;
pub(crate) mod recovery_loans;
use crate::semantic::intrinsics::{
    AdtMethod, Intrinsic, MethodLookup, MethodName, OutputBuiltin, ResolvedMethod,
};
mod bounds;
mod builtin_methods;
mod check;
mod check_calls;
mod check_collections;
mod check_concurrency;
mod empty_arrays;
#[cfg(test)]
mod empty_arrays_tests;
mod generic_methods;
use builtin_methods::{ArityText, BuiltinArgument, BuiltinArity, constructor_arity};
mod callable_capture;
mod capture_flow;
mod check_decls;
mod check_lambda_match;
mod exhaustiveness;
pub(crate) mod expr_text;
pub(crate) mod generics;
pub(crate) mod precheck;
pub(crate) mod precheck_journal;
mod signature;
mod verification;
mod wait_dispatch;
pub use check_lambda_match::LambdaCapture;
#[cfg(test)]
mod api_naming_tests;
#[cfg(test)]
mod builtin_contract_tests;
#[cfg(test)]
mod builtin_method_diagnostic_tests;
mod check_ops;
#[cfg(test)]
mod class_cycle_tests;
mod constant_arithmetic;
mod constructor_flow;
mod diagnostics;
#[cfg(test)]
mod function_flow_tests;
mod indirect_lock;
#[cfg(test)]
mod match_guard_tests;
#[cfg(test)]
mod nested_pattern_tests;
#[cfg(test)]
mod never_tests;
mod resolve;
mod returns;
mod send_sync;
#[cfg(test)]
mod string_pattern_tests;
pub(crate) use send_sync::suggestion_loan_types;
mod array_access;
mod static_sharing;
#[cfg(test)]
mod subclass_constructor_tests;
#[cfg(test)]
mod super_call_tests;
mod transfer_ownership;
pub use transfer_ownership::ArrayLoanProvenance;
#[cfg(test)]
mod type_arity_tests;
pub(crate) mod types;
pub(crate) use analysis::*;
#[cfg(test)]
use check::check_source;
use diagnostics::*;
use returns::ReturnSite;
pub(crate) use types::*;

use super::symbols::{ClassInfo, FieldInfo, MethodInfo, ParamInfo, StaticPropInfo, SymbolTable};
use crate::compiler_db::effects::{
    DirectLockEffects, LOCK_EFFECT_WAIT, LockEffectCallsite, LockEffectCause, LockEffectKind,
};
use crate::diagnostics::{Diagnostic, ErrorCode, Label, Severity, Span};
use crate::module::std_registry;
use crate::parser::ast::*;
use crate::semantic::builtin_types::{self, BuiltinTypeId as B};
use crate::semantic::call_graph::ClassHierarchy;
use crate::semantic::concurrency::NonpreemptibleReason;
use crate::semantic::ids::{FunctionId, TypeId};
use crate::stdlib_schema;
use precheck_journal::{Map as ObservedMap, Set as ObservedSet};
use std::collections::{HashMap, HashSet};

/// Unit-level declaration and name-resolution inputs. Body evaluators share
/// this allocation; declaration registration is the only mutating phase.
#[derive(Clone)]
pub struct ResolutionContext {
    pub(crate) array_classes: ObservedMap<Type, String>,
    pub(crate) array_abi_files: ObservedSet<crate::diagnostics::FileId>,
    /// Files of imported modules whose generic templates this unit
    /// instantiates. Their spellings follow the provider's imports, which the
    /// provider's own check validates.
    provider_template_files: ObservedSet<crate::diagnostics::FileId>,
    /// Whether the items being checked belong to the ENTRY program rather than
    /// an imported module. Only [`ReturnSite::EntryMain`] reads it, and only to
    /// decide whether a `main` is the real entry point — a module's `main` is
    /// an ordinary function. `check_program` sets it; a pass that
    /// ever checks module bodies must clear it first.
    pub(crate) entry_program: bool,
    /// The canonical path of the module these items belong to, when they are a
    /// MODULE's. A type declared here is registered under
    /// `module::Name` as well as the bare spelling its own body uses, and
    /// `normalize_type` answers the bare spelling with the qualified identity,
    /// so one enum has ONE name in every unit that can see it. `None` for the
    /// entry program, whose declarations are already unique build-wide.
    pub(crate) module_path: Option<String>,
    /// Build registration spelling used by class layouts and methods.
    pub(crate) class_module_path: Option<String>,
    task_sync_preemption: bool,
    /// Names introduced by imports (module access names and item-import locals),
    /// used to reject local declarations that collide with an import. The span
    /// is the item-import's location, or `None` for module access names.
    imported_names: ObservedMap<String, Option<Span>>,
    /// Canonical declaration routes retained for direct registration APIs.
    /// Driver registrations additionally borrow package-aware per-unit paths.
    module_access_names: ObservedMap<String, String>,
    /// Shared source-import routes built once with the dependency index.
    registration_import_paths: std::rc::Rc<HashMap<String, String>>,
    /// Dependency metadata needed by imported signatures, without a source
    /// import in this unit. Lookups on inferred types still use the metadata;
    /// explicitly written type names must pass `check_source_type_name` first.
    signature_only_modules: ObservedSet<String>,
    /// Collection type names made available by `std::collections` imports.
    imported_collection_types: ObservedSet<String>,
    imported_collection_targets: ObservedSet<String>,
    /// Local aliases for collection types imported from `std::collections`.
    imported_collection_aliases: ObservedMap<String, String>,
    /// Imported std module namespaces, keyed by their local access name.
    imported_std_modules: ObservedMap<String, ImportedStdModule>,
    /// Directly imported synchronous std::fs functions, keyed by their local
    /// alias. These block a native worker and therefore participate in E2604.
    imported_blocking_std_functions: ObservedMap<String, &'static str>,
    imported_output_functions: ObservedMap<String, OutputBuiltin>,
    imported_std_functions: ObservedMap<String, (String, String)>,
    /// Enforce the Send/Sync async checks (E2402). Compiler entry points
    /// always enable these; direct checker tests can isolate individual rules.
    enforce_send_sync: bool,
    /// Whole-program instance-field reassignments. The driver
    /// supplies one summary for every unit; a direct `check_program` derives
    /// it from its own program.
    field_writes: Option<std::rc::Rc<crate::semantic::field_writes::FieldWrites>>,
    /// Non-preemptible methods of IMPORTED classes, keyed by the receiver class
    /// name as the type checker sees it (`module::Class::method` for a
    /// whole-module import, `Local::method` for a direct class import), mapped
    /// to the source module's display name and the reason. Seeded from
    /// `main.rs` before `check_program`. The helper's definition span lives in
    /// another file the entry diagnostic map cannot render, so the E0810 uses a
    /// note instead of a secondary label.
    nonpreemptible_module_methods: HashMap<FunctionId, (String, NonpreemptibleReason)>,
}

pub(crate) struct ModuleAlias<'a> {
    pub id: crate::module::ModuleId,
    pub spelling: &'a str,
    pub registered: &'a str,
    pub program: &'a Program,
}

pub struct TypeChecker {
    /// Array evidence of the revision this checker reads.
    array_evidence: std::rc::Rc<crate::semantic::array_evidence::ArrayEvidence>,
    // Analysis outputs belong to a checking region, not its immutable name
    // environment. Replacing them must not copy every imported declaration.
    effect_index: crate::compiler_db::effects::SharedCallableIndex,
    nonpreemptible_methods: std::sync::Arc<crate::compiler_db::HelperSummary>,
    pub(crate) proofs: verification::VerificationSession,
    pub(crate) generics: generics::Generics,
    // Declaration-epoch caches: cleared before registering each program.
    marker_roots: Option<send_sync::MarkerRoots>,
    callback_environments: array_access::Environments,
    bound_obligations: ObservedMap<bounds::BoundObligationKey, Option<bounds::Unsatisfied>>,
    bound_obligation_scope: Option<(Option<u64>, u64)>,
    marker_contracts: ObservedMap<String, Option<send_sync::Marker>>,
    marker_contract_proven: ObservedSet<(Type, send_sync::Marker)>,

    /// Injected signatures carry provider metadata, not names written in this unit.
    signature_metadata: bool,
    resolution: std::rc::Rc<ResolutionContext>,
    pub(crate) prechecks: Option<std::rc::Rc<precheck::Cache>>,
    pub(crate) declaration_cache: Option<std::rc::Rc<precheck::Cache>>,
    precheck_state: precheck::Session,
    body_queries: Option<std::rc::Rc<crate::compiler_db::body::BodyQueries>>,
    body_query_error: Option<anyhow::Error>,
    effect_queries: Option<(
        std::rc::Rc<crate::compiler_db::effects::EffectQueries>,
        crate::module::UnitId,
    )>,
    declaration_queries: Option<(
        std::rc::Rc<crate::compiler_db::declarations::DeclarationQueries>,
        crate::module::UnitId,
    )>,
    pub(crate) checked_bodies: Vec<BodyId>,
    /// Injected interface-default copies whose interface-level check this
    /// unit reuses instead of checking them itself.
    pub(crate) reused_bodies: Vec<BodyId>,
    /// Lambdas checked as their own `typed_body` inside the current body.
    lambdas: body::LambdaChildren,
    /// Lambdas that were checked inline because their body query had already
    /// been evaluated; tests assert this stays zero.
    #[cfg(test)]
    pub(crate) inline_lambda_rechecks: usize,
    local: body::BodyState,
    pub symbols: SymbolTable,
    pub errors: Vec<Diagnostic>,
    /// Monotonic error generation, independent of body-output swaps/replay.
    /// Condition recovery must distinguish errors from warnings in O(1).
    error_generation: usize,
    /// Maps the ID of an UNQUALIFIED enum-variant construction (`Ok(42)` in an
    /// expected-enum position) to the enum it resolved to. The backend consults
    /// this to lower such a `Call` as a variant allocation instead of a function
    /// call. The variant name is the call's callee.
    pub enum_variant_resolutions: IdMap<ExprId, String>,
    /// Maps an unqualified match pattern's ID (`Ok(v)` / `Closed`, which parse as
    /// `ClassDowncast` / `Binding`) to the enum-variant pattern it was
    /// reinterpreted as when the scrutinee is an enum. The backend consults this
    /// to lower the arm as a variant match.
    pub pattern_resolutions: IdMap<PatternId, Pattern>,
    /// Syntax-only arm-exit facts; transported with body outputs for HIR reuse.
    pub arm_leaves: HashMap<BodyId, bool>,
    /// The resolved type of every checked expression, keyed by its node ID. The
    /// authoritative record for consumers (HIR lowering) that must not
    /// re-derive types from the AST (typed HIR lowering checker pivot). A node ID is
    /// syntax identity rather than a source coordinate, so a pass that rebuilds
    /// a node cannot silently inherit its neighbour's type.
    pub expr_types: IdMap<ExprId, Type>,
    // One-shot argument results used to infer a source Array static call.
    prechecked_array_args: IdMap<ExprId, Type>,
    /// Reference modes and async retention of resolved calls, keyed by argument identity.
    pub reference_arg_modes: IdMap<ExprId, ReferenceArgMode>,
    pub shared_array_spawns: crate::id_collections::IdSet<ExprId>,
    pub array_loan_provenance: Vec<ArrayLoanProvenance>,
    /// What every type ANNOTATION the checker normalized became: the written
    /// spelling (`Arr<i64>`, `std::result::Result<i64, String>`, a module's own
    /// `Level`) mapped to the type the rest of the compiler uses for it. HIR lowering takes
    /// annotations straight off the AST,
    /// which is the one place a written spelling could still reach the back end
    /// and be turned down as an unknown type.
    pub normalized_types: HashMap<Type, Type>,
    signatures: signature::SignatureSession,
    /// Resolved class/module identity for every static call and field, including
    /// unchanged spellings. Interned identities avoid per-site name allocation.
    pub static_call_classes: IdMap<ExprId, crate::semantic::ids::TypeId>,
    pub builtin_calls: crate::semantic::intrinsics::BuiltinCalls,
    /// What each lambda captures from its enclosing function, keyed by the
    /// lambda expression's ID and ordered as the closure environment lays the
    /// slots out. An empty vector denotes a non-capturing
    /// lambda; an absent entry is a missing required fact at lowering.
    pub lambda_captures: IdMap<ExprId, Vec<LambdaCapture>>,
    /// Canonical names of every class already labelled by an E0423 class
    /// `extends` cycle diagnostic. Each member of a cycle discovers the same
    /// cycle from its own declaration; the first one in declaration order
    /// reports it and the rest stay silent.
    reported_class_cycles: ObservedSet<String>,
    invalid_type_names: std::rc::Rc<std::cell::RefCell<ObservedSet<String>>>,
    import_type_hints: std::rc::Rc<std::cell::OnceCell<HashMap<String, Vec<String>>>>,
    /// Collection type names referenced through fully-qualified `std` paths.
    fully_qualified_collection_types: ObservedSet<String>,
    /// Suppress duplicate missing-import diagnostics per type name.
    missing_collection_imports_reported: ObservedSet<String>,
    resolved_calls: HashMap<FunctionId, crate::semantic::call_graph::CallSites>,
    static_reads: HashMap<FunctionId, HashSet<FunctionId>>,
    unsafe_static_accesses: Vec<(FunctionId, Diagnostic)>,
    interaction_transfers: Vec<interaction_bounds::BoundTransfer>,
    interaction_flow_nodes: HashMap<FunctionId, interaction_flow::Node>,
    static_sync: HashMap<(TypeId, Span), bool>,
    static_markers: send_sync::MarkerCache,
    pub(crate) analysis_calls: IdMap<ExprId, Option<FunctionId>>,
    /// Implicit display calls keyed by the original output argument.
    pub(crate) output_conversions: IdMap<ExprId, ExprId>,
    /// Constructor bodies whose call-agnostic flow reported a missing field;
    /// `finish_effect_analysis` decides their E0842 with panic facts.
    pending_constructor_flow: Vec<crate::parser::ast::BodyId>,
    analysis_symbols: crate::semantic::analysis_symbols::Facts,
    /// Latest `analysis_symbols.references` index of a member use per call
    /// start, so builtin-call classification is O(1) instead of rescanning
    /// argument references. Entries are validated on read because
    /// `analysis_symbols` is swapped per body.
    member_uses: HashMap<(crate::diagnostics::FileId, usize), usize>,
    capture_call_sites: bool,
    /// Source import diagnostics were already emitted before generic expansion.
    pub(crate) source_imports_checked: bool,
    /// Template pre-check before generic expansion: effects are solved and
    /// reported once by the final checking phase.
    pub(crate) template_precheck: bool,
    /// Refresh the diagnostic contribution that would be exposed if
    /// expansion stopped, even when the current fragment is valid.
    pub(crate) source_contract_region: bool,
    task_method_calls: Vec<crate::compiler_db::effects::TaskMethodCall>,
    /// Per-callable argument retention, for loans to spawned calls.
    loan_retention: HashMap<FunctionId, crate::compiler_db::effects::LoanRetention>,
    effect_inputs: crate::compiler_db::effects::EffectInputs,
    /// Function values and indirect calls for E2604.
    indirect_lock: crate::semantic::indirect_lock::IndirectInputs,
    unindexed_lambdas: check_lambda_match::UnindexedLambdas,
    effect_graph_only: Option<crate::semantic::call_graph::CallGraph>,
    /// Shared parameterized-effect judgment of the current effect region.
    param_judgment: Option<crate::semantic::param_effects::Judgment>,
    /// A single-body check passed a function value into a dispatch whose
    /// candidates it did not capture.
    unanswered_dispatch: bool,
    /// Whether the checked unit is the entry program, fixed by an abstract
    /// template checker that has no effect owner of its own.
    closed_world: Option<bool>,
    /// Closed per-bit summaries of this unit's callables, captured for the
    /// AI snapshot when one is being built.
    judged_effects: HashMap<FunctionId, crate::semantic::param_effects::Judged>,
    /// Lock-held call sites judged with their arguments: `None` when the
    /// call cannot wait, otherwise the certainty that it may.
    judged_locks: HashMap<Span, Option<crate::semantic::param_effects::Certainty>>,
    scalar_lock_waits: HashMap<Span, crate::compiler_db::effects::waiting::ArgumentWait>,
}

/// Internal callable identity for a non-generic interface default body. The
/// `$default$` spelling cannot be written as a Willow method name, so it cannot
/// collide with a source declaration. Keeping this distinct from the interface
/// dispatch union means an unused default (all implementations override it)
/// does not taint the interface method.
pub(crate) fn interface_default_effect_id(interface: &str, method: &str) -> FunctionId {
    FunctionId::synthetic_method(
        TypeId::from_source_name(interface),
        format!("$default${method}"),
        crate::qualified_name::SyntheticKind::InterfaceDefault,
    )
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct ImportedStdModule {
    module: String,
    span: Span,
}

struct ReferencePlaceInfo {
    name: String,
    ty: Type,
    mutable: bool,
    is_param: bool,
    declaration_span: Span,
    /// Set when the place is immutable because of what it *is* rather than how
    /// it was declared (a `PanicInfo` field). `&mut` on such a place is
    /// reported with this message instead of the "declare it `mut`" advice,
    /// which would be unactionable.
    immutable_reason: Option<&'static str>,
}

/// Context passed to call resolution. An independently checked argument can
/// reuse both its type and its failure when the result supplies a new hint.
#[derive(Clone, Copy, Default)]
struct CallContext<'a> {
    expected: Option<&'a Type>,
    checked: bool,
}

impl std::ops::Deref for TypeChecker {
    type Target = ResolutionContext;
    fn deref(&self) -> &Self::Target {
        &self.resolution
    }
}
impl std::ops::DerefMut for TypeChecker {
    fn deref_mut(&mut self) -> &mut Self::Target {
        std::rc::Rc::make_mut(&mut self.resolution)
    }
}

impl Default for TypeChecker {
    fn default() -> Self {
        Self::new()
    }
}

fn value_param_infos(params: &[Type]) -> Vec<ParamInfo> {
    params
        .iter()
        .map(|ty| ParamInfo {
            ty: ty.parameter_value_type().clone(),
            mode: ty.parameter_mode(),
            sending: false,
            span: Span::dummy(),
            type_span: Span::dummy(),
        })
        .collect()
}

fn param_infos_from_decl(params: &[Param], module_prefix: Option<&str>) -> Vec<ParamInfo> {
    params
        .iter()
        .map(|param| ParamInfo {
            ty: qualify_type_for_module(&param.ty, module_prefix),
            mode: param.mode.clone(),
            sending: param.sending,
            span: param.span,
            type_span: param.type_span,
        })
        .collect()
}

/// Build the [`ClassInfo`] a MODULE exports for one of its classes.
///
/// `qualify` turns a type as the module wrote it into the name that type
/// answers to in the checker doing the registering: a module-local name gets
/// the module's spelling, and a name the module reached through an item import
/// of its own gets the key the DECLARING module's type is registered under. It replaces a
/// plain `module_prefix`, which prefixed every
/// bare name blindly and so exported `mid::Parcel` — a class no unit declares —
/// for a base, field, or parameter that came from `import base::Parcel;`.
fn imported_class_info_from_decl(
    class: &ClassDecl,
    registered_name: &str,
    qualify: &dyn Fn(&Type) -> Type,
    reassigned: &dyn Fn(&FieldDecl) -> bool,
) -> ClassInfo {
    let qualify_params = |params: &[Param]| -> Vec<ParamInfo> {
        params
            .iter()
            .map(|param| ParamInfo {
                ty: qualify(&param.ty),
                mode: param.mode.clone(),
                sending: param.sending,
                span: param.span,
                type_span: param.type_span,
            })
            .collect()
    };
    let mut fields = HashMap::new();
    let mut methods = HashMap::new();
    let mut static_props = HashMap::new();
    let mut instance_field_order: Vec<(String, Type)> = Vec::new();

    for (decl_index, field) in class.fields.iter().enumerate() {
        let ty = qualify(&field.ty);
        if field.is_static() {
            static_props.insert(
                field.name.clone(),
                StaticPropInfo {
                    constant_data: field.is_static_constant(),
                    ty,
                    is_mut: field.is_mut(),
                    public: field.public(),
                    protected: field.protected(),
                    decl_index,
                    declaration_span: field.span,
                },
            );
        } else {
            instance_field_order.push((field.name.clone(), ty.clone()));
            fields.insert(
                field.name.clone(),
                FieldInfo {
                    ty,
                    public: field.public(),
                    protected: field.protected(),
                    declaration_span: field.span,
                    reassigned: reassigned(field),
                },
            );
        }
    }
    let constructor = class.constructors.first().map(|ctor| {
        let params = ctor.params.iter().map(|p| qualify(&p.ty)).collect();
        crate::semantic::symbols::ConstructorInfo {
            isolated_body: transfer_ownership::isolated_body(&ctor.body)
                && ctor
                    .params
                    .iter()
                    .all(|p| !matches!(p.mode, ParamMode::Reference { .. })),
            param_infos: qualify_params(&ctor.params),
            params,
            public: ctor.public(),
            protected: ctor.protected(),
            declaration_span: ctor.span,
        }
    });
    for method in &class.methods {
        // A method's own type parameters are not provider declarations.
        let own = |ty: &Type| {
            if method.type_params.is_empty() {
                qualify(ty)
            } else {
                qualify_except(ty, &method.type_params, qualify)
            }
        };
        let qualify = &own;
        let qualify_params = |params: &[Param]| -> Vec<ParamInfo> {
            params
                .iter()
                .map(|param| ParamInfo {
                    ty: qualify(&param.ty),
                    mode: param.mode.clone(),
                    sending: param.sending,
                    span: param.span,
                    type_span: param.type_span,
                })
                .collect()
        };
        let params = method
            .params
            .iter()
            .map(|param| qualify(&param.ty))
            .collect();
        methods.insert(
            method.name.clone(),
            MethodInfo {
                receiver_mutable: method.receiver_mutable,
                isolated_body: transfer_ownership::isolated_body(&method.body),
                effect_contracts: method.effect_contracts.clone(),
                array_body_optimization: method.array_body_optimization,
                param_infos: qualify_params(&method.params),
                params,

                is_static: method.is_static(),
                return_type: qualify(&method.return_type),
                public: method.public(),
                protected: method.protected(),
                is_open: method.is_open(),
                is_override: method.is_override(),
                declaration_span: method.span,
                type_params: method.type_params.clone(),
                bounds: crate::semantic::symbols::qualify_bounds(
                    &method.bounds,
                    &method.type_params,
                    qualify,
                ),
            },
        );
    }

    ClassInfo {
        name: registered_name.to_string(),
        public: class.public(),
        is_open: class.is_open(),
        base_class: class.base_class.as_ref().map(|base| {
            // Both spellings of a base go through `qualify`. A bare one for the
            // same reason a field type does: `extends Parcel` under
            // `import base::Parcel;` names the base module's class, not one of
            // this module's. A QUALIFIED one because the module wrote it in its
            // own spelling of that module -- `extends biz::Amount` -- which the
            // checker may have registered under another.
            let written = base.spelling();
            match &qualify(&Type::Named(written)) {
                Type::Named(qualified) => qualified.clone(),
                other => type_name(other),
            }
        }),
        implements: class.implements.iter().map(&qualify).collect(),
        declaration_span: class.span,
        fields,
        methods,
        static_props,
        instance_field_order,
        constructor,
        bounds: crate::semantic::symbols::qualify_bounds(
            &class.bounds,
            &class.type_params,
            qualify,
        ),
    }
}

fn missing_builtin_type_arguments(name: &str) -> Option<&'static str> {
    match B::from_name(name) {
        Some(B::Task | B::LocalTask) => Some("void"),
        Some(B::Map | B::FrozenMap) => Some("K, V"),
        Some(B::Result) => Some("T, E"),
        Some(
            B::Option
            | B::TaskResult
            | B::Future
            | B::JoinHandle
            | B::Array
            | B::FrozenArray
            | B::Channel
            | B::BlockingCell
            | B::BlockingRwCell
            | B::Mutex
            | B::RwLock
            | B::Range,
        ) => Some("T"),
        _ => None,
    }
}

/// Whether a generic head is compiler-known without a symbol table entry.
fn compiler_known_generic_head(name: &str) -> bool {
    B::from_name(name).is_some()
}

#[cfg(test)]
#[path = "type_checker_tests.rs"]
mod tests;

#[cfg(test)]
mod continuation_depth_tests;

mod analysis_symbols;

#[cfg(test)]
thread_local! {
    static TYPE_IDENTITY_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod type_identity_scaling_tests;

#[cfg(test)]
mod contextual_arrays_tests;

#[cfg(test)]
mod map_inference_reentry_tests;

#[cfg(test)]
thread_local! {
    static UNIFY_TO_EXPECTED_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod contextual_values_tests;

#[cfg(test)]
mod contextual_ctor_args_tests;

#[cfg(test)]
mod diagnostic_recovery_tests;

#[cfg(test)]
mod discarded_task_tests;
#[cfg(test)]
mod task_start_tests;

#[cfg(test)]
mod generic_lambda_tests;

#[cfg(test)]
mod loop_exit_arms_tests;

#[cfg(test)]
mod import_diagnostic_tests;

#[cfg(test)]
mod unsupported_syntax_diagnostic_tests;

#[cfg(test)]
thread_local! {
    static RECOVERY_TYPE_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod generic_variant_tests;

#[cfg(test)]
mod constructor_inference_tests;

#[cfg(test)]
mod generic_new_inference_tests;

#[cfg(test)]
mod type_parameter_bound_tests;

#[cfg(test)]
mod generic_method_tests;

#[cfg(test)]
mod defer_await_diagnostic_tests;
#[cfg(test)]
mod follow_on_hint_tests;
#[cfg(test)]
mod lock_escape_cascade_tests;
#[cfg(test)]
mod primitive_static_hint_tests;

#[cfg(test)]
mod common_mistake_hint_tests;

#[cfg(test)]
thread_local! {
    static CONSTRUCTOR_INFERENCE_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod function_value_unification_tests;

#[cfg(test)]
mod enum_pattern_mismatch_tests;

mod storage_spelling;
pub(super) use storage_spelling::bundled_storage_spelling;

mod local_tasks;
mod native_handles;

mod output;

mod construction;
use construction::Construction;

mod unconditional_recursion;

#[cfg(test)]
mod call_reference_markers_tests;

/// Qualify a provider signature type, leaving `params` (a generic method's
/// own type parameters) as written, even when nested in a type.
pub(super) fn qualify_except(
    ty: &Type,
    params: &[String],
    qualify: &dyn Fn(&Type) -> Type,
) -> Type {
    let mut own = false;
    ty.map_names(|name| {
        own |= params.contains(name);
        name.clone()
    });
    if !own {
        return qualify(ty);
    }
    // The whole type is qualified at once, so whole-type rewrites (the
    // bundled storage spelling of `Array<U>`) still apply; the method's own
    // parameters are hidden behind names no declaration can spell.
    let hidden = |name: &String| {
        params
            .iter()
            .position(|param| param == name)
            .map(|index| format!("$method_param${index}"))
    };
    let qualified = qualify(&ty.map_names(|name| hidden(name).unwrap_or_else(|| name.clone())));
    qualified.map_names(|name| {
        name.strip_prefix("$method_param$")
            .and_then(|index| index.parse::<usize>().ok())
            .and_then(|index| params.get(index))
            .cloned()
            .unwrap_or_else(|| name.clone())
    })
}

#[cfg(test)]
mod member_suggestion_tests;

#[cfg(test)]
mod generic_constructor_diagnostic_tests;
