use super::*;
use crate::id_collections::{IdMap, IdSet};
use crate::semantic::builtin_types::BuiltinTypeId as Builtin;

/// Recovery can reuse an expression's type even when the expression reported
/// an error. Match controls and statement arms receive no result-type context.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum FailedCheck {
    Value(ExprId),
    Condition(ExprId),
    ArmBlock(BodyId),
}

// Keep parameter membership indexed and cache serialization in declaration order.
#[cfg(not(test))]
pub(super) type DeclaredTypeParams = indexmap::IndexSet<String>;
#[cfg(test)]
pub(super) type DeclaredTypeParams = indexmap::IndexSet<String, crate::counted_hashes::KeyHasher>;

/// Ephemeral callable state. A root body starts empty; nested lambda checking
/// keeps this same lexical/inference state until independent lambda inputs exist.
/// Immutable declarations and unit orchestration are deliberately absent.
pub(super) struct BodyState {
    pub(super) interaction_flow: super::interaction_flow::State,
    pub(super) array_access: super::array_access::Access,
    pub(super) native_captures: IdMap<ExprId, Vec<String>>,
    /// Direct child capture inputs for the enclosing ownership walk. Child
    /// output tables stay in their own artifacts; no descendant tables are
    /// copied into ancestors. This projection is discarded with the root body.
    // Name, checked type, and whether the capture mutates the binding.
    pub(super) ownership_captures: IdMap<ExprId, Vec<(String, Type, bool)>>,
    /// One causal witness per expression/binding, shared across alias chains.
    /// Diagnostic-only: callable kinds remain the authority for sharing.
    pub(super) callable_causes: HashMap<Span, std::rc::Rc<Label>>,
    pub(super) capture_bindings: super::callable_capture::CaptureBindings,
    pub(super) capture_flow: super::capture_flow::Inputs,
    pub(super) capture_syntax: IdMap<ExprId, super::check_lambda_match::CaptureSyntax>,
    pub(super) failed_checks: HashSet<FailedCheck>,
    /// Nesting depth of enclosing loops; `break`/`continue` outside a loop is
    /// E0904. Reset to 0 inside a lambda body (a loop outside the lambda is
    /// not breakable from within it).
    pub(crate) loop_depth: u32,
    /// Nesting depth of enclosing `lock` statements. The depth keeps the
    /// await scan from reporting the same `await` once per enclosing lock. Reset inside a lambda body, which only gets
    /// CONSTRUCTED in the section and holds nothing when it runs.
    ///
    pub(crate) lock_depth: u32,
    /// Lexical statement-block depth within the current function-like body.
    /// The outer function/method body is depth 1. Reset for lambdas so recovery
    /// capability cannot cross a function boundary.
    pub(crate) lexical_block_depth: u32,
    /// Capture arguments awaiting the body-local exclusive-loan proof.
    pub(super) task_loan_args: IdSet<ExprId>,
    /// Calls to `@sending` functions: their results are fresh owned values.
    pub(super) sending_results: IdSet<ExprId>,
    /// Arguments bound to `@sending` parameters: each call transfers them.
    pub(super) sending_args: IdSet<ExprId>,
    /// The function body whose returns must be fresh (`@sending fn`) and the
    /// `@sending` parameters it owns.
    pub(super) sending_body: Option<(BodyId, bool, Vec<String>)>,
    /// Coverage facts reused by source retention, scoped to the current body.
    pub(super) exhaustive_matches: IdSet<ExprId>,
    /// The type parameters of the generic declaration whose written types are
    /// being normalized or validated (`T` inside `enum Wrap<T>` or `interface Conv<T>`).
    /// A bare `T` there names a parameter, not a missing type, so
    /// [`Self::validate_type`] accepts it; every other position sees an empty
    /// list and reports the name as unknown.
    pub(super) declared_type_params: DeclaredTypeParams,
    /// Empty array bindings awaiting a concrete same-body use.
    pub(super) inferred_arrays: HashMap<Span, super::empty_arrays::PendingArray>,
    /// Value-only paths whose sibling match arms can supply an array element type.
    pub(super) contextual_array_values: IdSet<ExprId>,
    pub(super) inferred_array_values: IdMap<ExprId, super::empty_arrays::PendingArrayValue>,
    /// Push calls whose argument was already checked to infer the receiver.
    pub(super) inferred_array_calls: IdSet<ExprId>,
    /// Expected result of a method call checked against a declared type, for
    /// a generic method whose type arguments only the result can decide.
    pub(super) expected_method_results: IdMap<ExprId, Type>,
    /// Element-independent calls awaiting their concrete source specialization.
    pub(super) pending_array_methods: IdSet<ExprId>,
    /// The callable whose check reads array evidence. Its nested lambdas read
    /// on its behalf, so they never replace it.
    pub(super) array_reader: Option<crate::semantic::array_evidence::Reader>,
    /// Unannotated map constructors and uses awaiting their first insertion.
    pub(super) inferred_maps: HashMap<Span, Vec<ExprId>>,
    /// Every use recorded in `inferred_maps`, for the lambda boundary: a use
    /// typed before its map is resolved holds a placeholder.
    pub(super) pending_map_uses: IdSet<ExprId>,
    /// Assignment statements already reported as writes to a capture. The lambda body is
    /// checked again afterwards, where
    /// the target still resolves to the enclosing function's immutable local;
    /// without this the same statement would also be reported as an ordinary
    /// mutability error, which points the reader at the wrong fix.
    pub(super) capture_writes: HashSet<Span>,
    /// `&mut name` arguments that would write a capture which cannot be
    /// written (immutable local or captured parameter), keyed by argument
    /// span. Reported only once the callee's parameter is known to be `&mut`:
    /// an `&T` parameter reborrows the capture read-only.
    pub(super) capture_reference_writes: HashMap<Span, (String, Span)>,
    /// Binding identities captured by the lambda currently being checked.
    pub(super) current_capture_declarations: HashSet<Span>,
    pub(super) current_return_type: Type,
    /// Present while inferring a lambda. The inner slot holds the join of
    /// its explicit exits, initially empty. Nested callables save and restore it.
    pub(super) lambda_exits: Option<Option<Type>>,
    /// The inferred lambda is a call argument: the callee's signature may
    /// still supply omitted Option/Result parameters of its returns.
    pub(super) lambda_holes_deferred: bool,
    pub(super) current_class: Option<String>,
    /// While an interface default body is checked once for every receiver: the interface type
    /// its opaque `Self` converts to.
    pub(super) self_interface: Option<Type>,
    /// Calls written with `spawn`: only their arguments cross a task
    /// boundary. Unallocated in a body without `spawn`.
    pub(super) spawned_calls: IdSet<ExprId>,
    pub(super) local_executor_depth: u32,
    pub(super) local_spawned_calls: IdSet<ExprId>,
    /// Spawn arguments already checked against a resolved parameter contract.
    /// The common expression tail checks all remaining specialized call paths.
    pub(super) checked_spawn_captures: IdSet<ExprId>,
    /// The statically resolved targets of each call in this body, for the
    /// ownership walk's argument-retention facts. Empty when unknown.
    pub(super) call_targets: IdMap<ExprId, Vec<FunctionId>>,
    /// A display conversion has no method token in the source.
    pub(super) implicit_display_span: Option<Span>,
    /// Unique, synchronous calls back to the current callable.
    pub(super) recursive_calls: IdSet<ExprId>,
    /// Set while checking a `static fn` body — `self` is unavailable there
    /// (static member support §9.2 → E0550).
    pub(super) in_static_method: bool,
    /// Set while checking a `static` property initializer — `self` is unavailable
    /// there (static member support §10.3 → E0550).
    pub(super) in_static_initializer: bool,
    /// Set while checking an `init(...)` constructor body — `return <value>` is
    /// rejected (constructor support §8 → E0102).
    pub(super) in_constructor: bool,
    /// The function-like body currently being checked. A lambda is its own
    /// callable: body queries provide its contextual identity; standalone
    /// block lambdas use their block identity. Neither charges the parent
    /// with the lambda's calls or waits.
    pub(super) old_entry_names: std::collections::HashMap<String, Span>,
    pub(super) contract_post: bool,
    pub(super) inside_old: bool,
    pub(super) current_effect_callable: Option<FunctionId>,
    /// The body query being evaluated, so a lambda expression can resolve to
    /// its contextual body identity (`BodyOwner::Lambda { parent, expr }`).
    pub(super) current_body: Option<BodyId>,
}

impl Default for BodyState {
    fn default() -> Self {
        Self {
            interaction_flow: Default::default(),
            array_access: Default::default(),
            callable_causes: HashMap::new(),
            capture_bindings: Default::default(),
            capture_flow: Default::default(),
            capture_syntax: Default::default(),
            failed_checks: HashSet::new(),
            loop_depth: 0,
            lock_depth: 0,
            lexical_block_depth: 0,
            task_loan_args: Default::default(),
            native_captures: Default::default(),
            ownership_captures: Default::default(),
            sending_results: Default::default(),
            sending_args: Default::default(),
            sending_body: None,
            exhaustive_matches: Default::default(),
            declared_type_params: Default::default(),
            inferred_arrays: HashMap::new(),
            contextual_array_values: Default::default(),
            inferred_array_values: Default::default(),
            inferred_array_calls: Default::default(),
            expected_method_results: Default::default(),
            pending_array_methods: Default::default(),
            array_reader: None,
            inferred_maps: HashMap::new(),
            pending_map_uses: Default::default(),
            capture_writes: HashSet::new(),
            capture_reference_writes: HashMap::new(),
            current_capture_declarations: HashSet::new(),
            current_return_type: Type::Void,
            lambda_exits: None,
            lambda_holes_deferred: false,
            current_class: None,
            self_interface: None,
            spawned_calls: Default::default(),
            local_executor_depth: 0,
            local_spawned_calls: Default::default(),
            checked_spawn_captures: Default::default(),
            call_targets: Default::default(),
            implicit_display_span: None,
            recursive_calls: Default::default(),
            in_static_method: false,
            in_static_initializer: false,
            in_constructor: false,
            old_entry_names: Default::default(),
            contract_post: false,
            inside_old: false,
            current_effect_callable: None,
            current_body: None,
        }
    }
}

/// Where one lambda's own outputs join its parent's: the
/// parent's own diagnostic and task-site counts when the lambda was checked.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct LambdaSplice {
    body: BodyId,
    errors: usize,
    task_sites: usize,
}

/// The lambdas checked inside the body being evaluated. Each one's outputs are
/// stored under its own `typed_body` key and referenced from here, so a nested
/// lambda's tables live in exactly one artifact.
#[derive(Default)]
pub(super) struct LambdaChildren {
    splices: Vec<LambdaSplice>,
    /// Fresh child results, in splice order, so the first absorption of the
    /// root does not read back what it has just written.
    resident: Vec<TypedBody>,
    /// Diagnostics reported by the children and their descendants.
    nested_errors: usize,
}

/// The tables one body writes. Swapped out around a lambda so the lambda's
/// outputs start empty and can be stored under the lambda's own key.
#[derive(Default)]
pub(super) struct BodyOutputs {
    // Marker dependency reads must belong to each independently cached lambda.
    static_sync: HashMap<(TypeId, Span), bool>,
    static_markers: super::send_sync::MarkerCache,
    errors: Vec<Diagnostic>,
    expr_types: IdMap<ExprId, Type>,
    reference_arg_modes: IdMap<ExprId, ReferenceArgMode>,
    shared_array_spawns: crate::id_collections::IdSet<ExprId>,
    array_loan_provenance: Vec<super::ArrayLoanProvenance>,
    enum_variant_resolutions: IdMap<ExprId, String>,
    pattern_resolutions: IdMap<PatternId, Pattern>,
    arm_leaves: HashMap<BodyId, bool>,
    normalized_types: HashMap<Type, Type>,
    static_call_classes: IdMap<ExprId, crate::semantic::ids::TypeId>,
    builtin_calls: crate::semantic::intrinsics::BuiltinCalls,
    lambda_captures: IdMap<ExprId, Vec<LambdaCapture>>,
    lock_edges: HashMap<FunctionId, HashSet<FunctionId>>,
    resolved_calls: HashMap<FunctionId, crate::semantic::call_graph::CallSites>,
    static_reads: HashMap<FunctionId, HashSet<FunctionId>>,
    unsafe_static_accesses: Vec<(FunctionId, Diagnostic)>,
    interaction_transfers: Vec<super::interaction_bounds::BoundTransfer>,
    interaction_flow_nodes: HashMap<FunctionId, super::interaction_flow::Node>,
    analysis_calls: IdMap<ExprId, Option<FunctionId>>,
    output_conversions: IdMap<ExprId, ExprId>,
    analysis_symbols: crate::semantic::analysis_symbols::Facts,
    task_method_calls: Vec<crate::compiler_db::effects::TaskMethodCall>,
    loan_retention: HashMap<FunctionId, crate::compiler_db::effects::LoanRetention>,
    lock_direct: HashMap<FunctionId, DirectLockEffects>,
    lock_direct_sites: Vec<LockEffectCause>,
    lock_sites: Vec<LockEffectCallsite>,
    indirect_lock: crate::semantic::indirect_lock::IndirectInputs,
    pending_constructor_flow: Vec<BodyId>,
    lambdas: LambdaChildren,
}

// Diagnostic's public representation deliberately skips production metadata.
// The caller stamps the callable, stage and ordinal after replay, but only
// the original body producer knows which passes emitted each diagnostic.
mod body_diagnostics {
    use super::Diagnostic;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(
        items: &[Diagnostic],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(
            items
                .iter()
                .map(|d| (d, d.production.early_only, d.production.final_only)),
        )
    }
    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<Diagnostic>, D::Error> {
        let items = Vec::<(Diagnostic, bool, bool)>::deserialize(deserializer)?;
        Ok(items
            .into_iter()
            .map(|(mut diagnostic, early, late)| {
                diagnostic.production.early_only = early;
                diagnostic.production.final_only = late;
                diagnostic
            })
            .collect())
    }
}

/// Body-local query output. Declaration metadata is shared by the evaluator,
/// never copied into each body artifact. A lambda's outputs are its own
/// artifact; the parent keeps only the splice points.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct TypedBody {
    id: BodyId,
    #[serde(with = "body_diagnostics")]
    diagnostics: Vec<Diagnostic>,
    pub(in crate::semantic) expr_types: IdMap<ExprId, Type>,
    reference_arg_modes: IdMap<ExprId, ReferenceArgMode>,
    shared_array_spawns: crate::id_collections::IdSet<ExprId>,
    array_loan_provenance: Vec<super::ArrayLoanProvenance>,
    enum_variant_resolutions: IdMap<ExprId, String>,
    pattern_resolutions: IdMap<PatternId, Pattern>,
    arm_leaves: HashMap<BodyId, bool>,
    #[serde(with = "crate::compiler_db::map_entries")]
    normalized_types: HashMap<Type, Type>,
    static_call_classes: IdMap<ExprId, crate::semantic::ids::TypeId>,
    pub(in crate::semantic) builtin_calls: crate::semantic::intrinsics::BuiltinCalls,
    lambda_captures: IdMap<ExprId, Vec<LambdaCapture>>,
    #[serde(with = "crate::compiler_db::map_entries")]
    lock_edges: HashMap<FunctionId, HashSet<FunctionId>>,
    #[serde(with = "crate::compiler_db::map_entries")]
    resolved_calls: HashMap<FunctionId, crate::semantic::call_graph::CallSites>,
    #[serde(with = "crate::compiler_db::map_entries")]
    static_reads: HashMap<FunctionId, HashSet<FunctionId>>,
    unsafe_static_accesses: Vec<(FunctionId, Diagnostic)>,
    interaction_transfers: Vec<super::interaction_bounds::BoundTransfer>,
    #[serde(default, with = "crate::compiler_db::map_entries")]
    interaction_flow_nodes: HashMap<FunctionId, super::interaction_flow::Node>,
    pub(in crate::semantic) analysis_calls: IdMap<ExprId, Option<FunctionId>>,
    output_conversions: IdMap<ExprId, ExprId>,
    analysis_symbols: crate::semantic::analysis_symbols::Facts,
    task_method_calls: Vec<crate::compiler_db::effects::TaskMethodCall>,
    #[serde(with = "crate::compiler_db::map_entries")]
    loan_retention: HashMap<FunctionId, crate::compiler_db::effects::LoanRetention>,
    #[serde(with = "crate::compiler_db::map_entries")]
    lock_direct: HashMap<FunctionId, DirectLockEffects>,
    lock_direct_sites: Vec<LockEffectCause>,
    lock_sites: Vec<LockEffectCallsite>,
    pub(in crate::semantic) indirect_lock: crate::semantic::indirect_lock::IndirectInputs,
    /// Constructors whose lexical flow left a field possibly uninitialized;
    /// unit finish refines them with checker-owned panic facts.
    pending_constructor_flow: Vec<BodyId>,
    collection_names: HashSet<String>,
    missing_collections: HashSet<String>,
    lambdas: Vec<LambdaSplice>,
    nested_errors: usize,
    #[serde(skip)]
    resident: Vec<TypedBody>,
}

impl TypedBody {
    pub(crate) fn identity(&self) -> BodyId {
        self.id
    }

    pub(crate) fn same_contract_sites(&self, other: &Self) -> bool {
        self.resolved_calls == other.resolved_calls
    }

    // Callers consume these temporary records only after the producer has
    // checked the edited body. Preserve only unambiguous labels on
    // surviving targets. The source checker validates changed direct
    // bindings separately before reusing their siblings' evidence.
    pub(crate) fn moved_contract_calls(
        mut self,
        mut current: Self,
        id: FunctionId,
    ) -> Option<(HashMap<Span, Span>, Vec<FunctionId>)> {
        let old = self.resolved_calls.get_mut(&id)?;
        let new = current.resolved_calls.get_mut(&id)?;
        let previous = std::mem::take(&mut old.call_spans);
        let next = std::mem::take(&mut new.call_spans);
        let mut changed: HashSet<_> = old
            .targets
            .symmetric_difference(&new.targets)
            .copied()
            .collect();
        if let (Some(old), Some(new)) = (&mut old.projection, &mut new.projection) {
            // Direct provenance repeats the bindings above, but a virtual
            // edge can mask a changed direct binding in the aggregate set.
            // Validate both deltas while retaining every dispatch and spawn
            // distinction in the structural comparison below.
            changed.extend(old.direct_targets.symmetric_difference(&new.direct_targets));
            old.direct_targets.clear();
            new.direct_targets.clear();
        }
        let before = std::mem::take(&mut old.targets);
        let after = std::mem::take(&mut new.targets);
        if self.resolved_calls != current.resolved_calls {
            return None;
        }
        let mut positions = HashMap::new();
        let mut removed = HashSet::new();
        for (target, from) in previous {
            if before.contains(&target) && !after.contains(&target) {
                removed.insert(from);
                continue;
            }
            let to = *next.get(&target)?;
            if positions.insert(from, to).is_some_and(|other| other != to) {
                return None;
            }
        }
        positions.retain(|from, _| !removed.contains(from));
        Some((positions, changed.into_iter().collect()))
    }

    pub(crate) fn update_waits(
        &self,
        function: &FunctionDecl,
        waits: &mut crate::semantic::permanent_wait::RetainedWaits,
    ) -> bool {
        waits.update(
            function,
            &self.expr_types,
            &self.static_call_classes,
            &self.builtin_calls,
            &self.analysis_calls,
        )
    }

    pub(super) fn new(
        id: BodyId,
        outputs: BodyOutputs,
        collection_names: HashSet<String>,
        missing_collections: HashSet<String>,
    ) -> Self {
        Self {
            id,
            diagnostics: outputs.errors,
            expr_types: outputs.expr_types,
            reference_arg_modes: outputs.reference_arg_modes,
            shared_array_spawns: outputs.shared_array_spawns,
            array_loan_provenance: outputs.array_loan_provenance,
            enum_variant_resolutions: outputs.enum_variant_resolutions,
            pattern_resolutions: outputs.pattern_resolutions,
            arm_leaves: outputs.arm_leaves,
            normalized_types: outputs.normalized_types,
            static_call_classes: outputs.static_call_classes,
            builtin_calls: outputs.builtin_calls,
            lambda_captures: outputs.lambda_captures,
            lock_edges: outputs.lock_edges,
            resolved_calls: outputs.resolved_calls,
            static_reads: outputs.static_reads,
            unsafe_static_accesses: outputs.unsafe_static_accesses,
            interaction_transfers: outputs.interaction_transfers,
            interaction_flow_nodes: outputs.interaction_flow_nodes,
            analysis_calls: outputs.analysis_calls,
            output_conversions: outputs.output_conversions,
            analysis_symbols: outputs.analysis_symbols,
            task_method_calls: outputs.task_method_calls,
            loan_retention: outputs.loan_retention,
            lock_direct: outputs.lock_direct,
            lock_direct_sites: outputs.lock_direct_sites,
            lock_sites: outputs.lock_sites,
            indirect_lock: outputs.indirect_lock,
            pending_constructor_flow: outputs.pending_constructor_flow,
            collection_names,
            missing_collections,
            lambdas: outputs.lambdas.splices,
            nested_errors: outputs.lambdas.nested_errors,
            resident: outputs.lambdas.resident,
        }
    }

    pub(crate) fn sharing_sites(&self) -> Vec<Span> {
        self.unsafe_static_accesses
            .iter()
            .filter_map(|(_, d)| d.primary_span())
            .collect()
    }

    pub(crate) fn indirect_inputs(&self) -> crate::semantic::indirect_lock::IndirectInputs {
        self.indirect_lock.clone()
    }
    pub(crate) fn analysis_symbols(&self) -> crate::semantic::analysis_symbols::Facts {
        self.analysis_symbols.clone()
    }

    pub(crate) fn snapshot_tables(
        self,
        types: &mut IdMap<ExprId, Type>,
        calls: &mut IdMap<ExprId, Option<FunctionId>>,
        patterns: &mut IdMap<PatternId, Pattern>,
    ) {
        types.extend(self.expr_types);
        calls.extend(self.analysis_calls);
        patterns.extend(self.pattern_resolutions);
    }

    /// Merge this body's tables and then its lambdas' in preorder, the order
    /// in which inline checking last wrote each key.
    pub(crate) fn merge_tables(
        self,
        unit: &mut crate::compiler_db::CheckedUnit,
        queries: &crate::compiler_db::body::BodyQueries,
    ) -> anyhow::Result<()> {
        unit.expr_types.extend(self.expr_types);
        unit.reference_arg_modes.extend(self.reference_arg_modes);
        unit.shared_array_spawns.extend(self.shared_array_spawns);
        unit.array_loan_provenance
            .extend(self.array_loan_provenance);
        unit.enum_variant_resolutions
            .extend(self.enum_variant_resolutions);
        unit.pattern_resolutions.extend(self.pattern_resolutions);
        unit.analysis_calls.extend(self.analysis_calls);
        unit.output_conversions.extend(self.output_conversions);
        unit.arm_leaves.extend(self.arm_leaves);
        unit.static_call_classes.extend(self.static_call_classes);
        unit.builtin_calls.extend(self.builtin_calls);
        unit.lambda_captures.extend(self.lambda_captures);
        for splice in self.lambdas {
            queries.read(splice.body)?.merge_tables(unit, queries)?;
        }
        Ok(())
    }

    pub(crate) fn lambda_bodies(&self) -> impl Iterator<Item = BodyId> + '_ {
        self.lambdas.iter().map(|splice| splice.body)
    }
}

struct BodyChecker {
    id: BodyId,
    state: TypeChecker,
}

/// A resident declaration environment contains no empty checker output tables,
/// inference queues or proof engines. Those belong to the active body evaluator.
pub(crate) struct BodyEnvironment {
    resolution: std::rc::Rc<ResolutionContext>,
    pub(crate) symbols: SymbolTable,
    hierarchy: std::sync::Arc<crate::semantic::call_graph::ClassHierarchy>,
    helpers: std::sync::Arc<crate::compiler_db::HelperSummary>,
    aliases: std::rc::Rc<ObservedMap<String, String>>,
    arrays: Vec<(String, std::rc::Rc<ClassDecl>, Option<String>)>,
    capture: bool,
    invalid: std::rc::Rc<std::cell::RefCell<ObservedSet<String>>>,
    hints: std::rc::Rc<std::cell::OnceCell<HashMap<String, Vec<String>>>>,
    qualified: ObservedSet<String>,
    missing: ObservedSet<String>,
}

impl BodyEnvironment {
    /// Generic lowering may replace an item import with its module.
    /// Preserve its source spelling for the next precheck without copying
    /// the resolution environment on every body evaluation.
    pub(crate) fn source_imports(&mut self, imports: &[crate::parser::ast::ImportDecl]) {
        for import in imports {
            let name = import
                .alias
                .as_deref()
                .unwrap_or_else(|| import.path.rsplit("::").next().expect("import name"));
            if !self.resolution.imported_names.contains_key(name) {
                std::rc::Rc::make_mut(&mut self.resolution)
                    .imported_names
                    .insert(name.to_owned(), Some(import.span));
            }
        }
    }

    /// Equal dispatch declarations have the same memoized answers.
    pub(crate) fn share_hierarchy(&mut self, previous: &Self) {
        if !std::sync::Arc::ptr_eq(&self.hierarchy, &previous.hierarchy)
            && self.hierarchy.same_declarations(&previous.hierarchy)
        {
            self.hierarchy = previous.hierarchy.clone();
        }
    }

    pub(crate) fn body_region(
        &self,
        queries: std::rc::Rc<crate::compiler_db::effects::EffectQueries>,
        unit: crate::module::UnitId,
    ) -> TypeChecker {
        let mut body = TypeChecker::empty(
            std::rc::Rc::clone(&self.resolution),
            self.symbols.fork_body_scope(),
            Default::default(),
            std::sync::Arc::clone(&self.helpers),
        );
        body.effect_index.hierarchy = self.hierarchy.clone();
        body.generics.nominal_aliases = std::rc::Rc::clone(&self.aliases);
        for (name, template, path) in &self.arrays {
            body.generics
                .classes
                .insert(name.clone(), std::rc::Rc::clone(template));
            if let Some(path) = path {
                body.generics.class_paths.insert(name.clone(), path.clone());
            }
        }
        body.capture_call_sites = self.capture;
        body.effect_queries = Some((queries, unit));
        // A rejected body's unknown types must not poison later diagnostics.
        body.invalid_type_names =
            std::rc::Rc::new(std::cell::RefCell::new(self.invalid.borrow().clone()));
        body.import_type_hints = std::rc::Rc::clone(&self.hints);
        body.fully_qualified_collection_types = self.qualified.clone();
        body.missing_collection_imports_reported = self.missing.clone();
        body
    }

    #[cfg(test)]
    pub(crate) fn shares_body_environment(&self, body: &TypeChecker) -> bool {
        std::rc::Rc::ptr_eq(&self.resolution, &body.resolution)
            && self.symbols.shares_declarations(&body.symbols)
    }
}

impl BodyChecker {
    fn new(id: BodyId, declarations: &TypeChecker) -> Self {
        let mut state = declarations.fork_body();
        state.body_queries = declarations.body_queries.clone();
        state.local.current_body = Some(id);
        Self { id, state }
    }

    fn finish(self) -> TypedBody {
        let mut state = self.state;
        let mut outputs = BodyOutputs::default();
        state.swap_body_outputs(&mut outputs);
        TypedBody::new(
            self.id,
            outputs,
            state.fully_qualified_collection_types.into_raw(),
            state.missing_collection_imports_reported.into_raw(),
        )
    }
}

#[willow_continuations::checker]
impl TypeChecker {
    /// Retain declarations and resolution identities, without retaining the
    /// last body's expression tables or replaying its declaration producer.
    pub(crate) fn frozen_body_environment(&self) -> BodyEnvironment {
        let arrays = ["$std::collections::Array", Builtin::Array.source_name()]
            .into_iter()
            .filter_map(|name| {
                let template = self.generics.classes.get(name)?;
                template.abi_storage.as_ref()?;
                Some((
                    name.to_owned(),
                    std::rc::Rc::clone(template),
                    self.generics.class_paths.get(name).cloned(),
                ))
            })
            .collect();
        BodyEnvironment {
            resolution: std::rc::Rc::clone(&self.resolution),
            symbols: self.symbols.fork_body_scope(),
            // prepare_effect_region reconstructs the owned inventory from
            // the selected syntax. Only receiver dispatch crosses edits.
            hierarchy: self.effect_index.hierarchy.clone(),
            helpers: std::sync::Arc::clone(&self.nonpreemptible_methods),
            aliases: std::rc::Rc::clone(&self.generics.nominal_aliases),
            arrays,
            capture: self.capture_call_sites,
            invalid: std::rc::Rc::clone(&self.invalid_type_names),
            hints: std::rc::Rc::clone(&self.import_type_hints),
            qualified: self.fully_qualified_collection_types.clone(),
            missing: self.missing_collection_imports_reported.clone(),
        }
    }

    /// Start a body evaluator over this checker's frozen declarations. Sharing
    /// the resolution context and declaration symbols is O(1); only the
    /// per-unit diagnostic deduplication sets are copied, and those are
    /// bounded by the handful of std collection names.
    pub(super) fn fork_body(&self) -> TypeChecker {
        let mut body = TypeChecker::empty(
            std::rc::Rc::clone(&self.resolution),
            self.symbols.fork_body_scope(),
            self.effect_index.clone(),
            std::sync::Arc::clone(&self.nonpreemptible_methods),
        );
        // The parent may select source or revised concrete evidence while
        // retaining the same declaration environment.
        body.array_evidence = std::rc::Rc::clone(&self.array_evidence);
        // Carried nominal aliases are declaration metadata too. Share their
        // normalization identities without copying them for every body.
        body.generics.nominal_aliases = std::rc::Rc::clone(&self.generics.nominal_aliases);
        body.generics.inferred_storage = self.generics.inferred_storage.clone();
        body.capture_call_sites = self.capture_call_sites;
        body.effect_queries = self.effect_queries.clone();
        body.marker_roots = self.marker_roots.clone();
        body.invalid_type_names = self.invalid_type_names.clone();
        body.import_type_hints = self.import_type_hints.clone();
        body.fully_qualified_collection_types = self.fully_qualified_collection_types.clone();
        body.missing_collection_imports_reported = self.missing_collection_imports_reported.clone();
        // Array annotations in a body normalize through the bundled template,
        // which is a declaration like any other the body reads.
        for name in ["$std::collections::Array", Builtin::Array.source_name()] {
            if let Some(template) = self.generics.classes.get(name)
                && template.abi_storage.is_some()
            {
                body.generics
                    .classes
                    .insert(name.to_owned(), std::rc::Rc::clone(template));
                if let Some(path) = self.generics.class_paths.get(name) {
                    body.generics
                        .class_paths
                        .insert(name.to_owned(), path.clone());
                }
            }
        }
        body
    }

    pub(crate) fn set_body_queries(
        &mut self,
        queries: std::rc::Rc<crate::compiler_db::body::BodyQueries>,
    ) {
        self.symbols.reads = queries.reads.clone();
        self.body_queries = Some(queries);
    }

    pub(crate) fn finish_body_queries(&mut self) -> anyhow::Result<()> {
        match self.body_query_error.take() {
            Some(error) => Err(error),
            None => self
                .effect_queries
                .as_ref()
                .map_or(Ok(()), |(queries, _)| queries.require_available()),
        }
    }

    /// Evaluate one body against shared declarations, then aggregate its owned
    /// outputs in source order. Repeated requests replay the immutable artifact.
    pub(super) fn query_body(
        &mut self,
        id: BodyId,
        syntax: &impl serde::Serialize,
        check: impl FnOnce(&mut TypeChecker),
    ) {
        let parent_flow = self.flow_enter_callable();
        let parent_access = std::mem::take(&mut self.local.array_access);
        let parent_reader = self.local.array_reader.take();
        self.query_body_with_array_access(id, syntax, |checker| {
            check(checker);
            checker.check_array_access();
        });
        self.local.array_access = parent_access;
        self.local.array_reader = parent_reader;
        self.flow_exit_callable(parent_flow);
    }

    fn query_body_with_array_access(
        &mut self,
        id: BodyId,
        syntax: &impl serde::Serialize,
        check: impl FnOnce(&mut TypeChecker),
    ) {
        if self.prechecks.is_some() {
            if !self.symbols.journal.is_active()
                && let Some(syntax) = self.precheck_state.body(id).cloned()
            {
                self.precheck_operation(format!("body:{id:?}"), id, syntax, |checker| {
                    checker
                        .prechecks
                        .as_ref()
                        .expect("precheck caching was enabled before body replay")
                        .bodies
                        .set(
                            checker
                                .prechecks
                                .as_ref()
                                .expect("precheck caching was enabled before body replay")
                                .bodies
                                .get()
                                + 1,
                        );
                    check(checker);
                });
                return;
            }
            let cache = self
                .prechecks
                .as_ref()
                .expect("precheck caching was enabled before body replay");
            cache.bodies.set(cache.bodies.get() + 1);
        }
        let Some(queries) = self.body_queries.clone() else {
            check(self);
            return;
        };
        queries.capture_expanded(id, syntax);
        if self.body_query_error.is_some() {
            return;
        }
        if let Err(error) = queries
            .prepare_dispatch(id, &self.effect_index.hierarchy)
            .and_then(|()| queries.validate_candidate(id, &self.symbols))
        {
            self.body_query_error = Some(error);
            return;
        }
        let result = queries.evaluate(id, || {
            let mut body = BodyChecker::new(id, self);
            check(&mut body.state);
            body.state.finish_body_queries()?;
            Ok(body.finish())
        });
        let body = match result {
            Ok(body) => body,
            Err(error) => {
                self.body_query_error = Some(error);
                return;
            }
        };
        queries.snapshot_dependencies(id, &self.symbols);
        if let Err(error) = queries.publish_tracked(id, &self.symbols) {
            self.body_query_error = Some(error);
            return;
        }
        self.checked_bodies.push(id);
        if let Err(error) = self.absorb_body(body, Some(&queries)) {
            self.body_query_error = Some(error);
        }
    }

    /// Merge one evaluated body into this checker: its own tables first, then
    /// each lambda in preorder, with diagnostics and task-method sites
    /// interleaved exactly as inline checking produced them.
    pub(super) fn absorb_body(
        &mut self,
        body: TypedBody,
        queries: Option<&crate::compiler_db::body::BodyQueries>,
    ) -> anyhow::Result<()> {
        self.unsafe_static_accesses
            .extend(body.unsafe_static_accesses);
        self.interaction_transfers
            .extend(body.interaction_transfers);
        self.merge_flow_nodes(body.interaction_flow_nodes);
        self.loan_retention.extend(body.loan_retention);
        for (caller, reads) in body.static_reads {
            self.static_reads.entry(caller).or_default().extend(reads);
        }
        for (caller, sites) in body.resolved_calls {
            let current = self.resolved_calls.entry(caller).or_default();
            current.merge(sites);
        }
        self.expr_types.extend(body.expr_types);
        self.analysis_calls.extend(body.analysis_calls);
        self.output_conversions.extend(body.output_conversions);
        self.analysis_symbols.extend(match queries {
            Some(queries) => queries.resolved_references(body.id, &body.analysis_symbols)?,
            None => body.analysis_symbols,
        });
        self.reference_arg_modes.extend(body.reference_arg_modes);
        self.shared_array_spawns.extend(body.shared_array_spawns);
        self.array_loan_provenance
            .extend(body.array_loan_provenance);
        self.enum_variant_resolutions
            .extend(body.enum_variant_resolutions);
        self.pattern_resolutions.extend(body.pattern_resolutions);
        self.arm_leaves.extend(body.arm_leaves);
        self.normalized_types.extend(body.normalized_types);
        self.static_call_classes.extend(body.static_call_classes);
        self.builtin_calls.extend(body.builtin_calls);
        self.lambda_captures.extend(body.lambda_captures);
        for (caller, targets) in body.lock_edges {
            self.effect_inputs
                .edges
                .entry(caller)
                .or_default()
                .extend(targets);
        }
        for (caller, cause) in body.lock_direct {
            self.effect_inputs
                .direct
                .entry(caller)
                .or_default()
                .merge(cause);
        }
        self.effect_inputs
            .direct_sites
            .extend(body.lock_direct_sites);
        self.effect_inputs.sites.extend(body.lock_sites);
        self.indirect_lock.extend(body.indirect_lock);
        self.pending_constructor_flow
            .extend(body.pending_constructor_flow);
        self.fully_qualified_collection_types
            .extend(body.collection_names);
        self.missing_collection_imports_reported
            .extend(body.missing_collections);

        let mut ordered = OrderedOutputs {
            diagnostics: body.diagnostics.into_iter(),
            sites: body.task_method_calls.into_iter().peekable(),
            errors: 0,
            taken: 0,
        };
        let mut resident = body.resident.into_iter();
        for splice in body.lambdas {
            ordered.absorb_until(self, splice.errors, splice.task_sites);
            let child = match resident.next() {
                Some(child) => child,
                None => queries
                    .ok_or_else(|| anyhow::anyhow!("missing precheck lambda output"))?
                    .read(splice.body)?,
            };
            self.absorb_body(child, queries)?;
        }
        ordered.absorb_until(self, usize::MAX, usize::MAX);
        Ok(())
    }

    pub(super) fn swap_body_outputs(&mut self, outputs: &mut BodyOutputs) {
        use std::mem::swap;
        swap(&mut self.errors, &mut outputs.errors);
        swap(&mut self.expr_types, &mut outputs.expr_types);
        swap(
            &mut self.shared_array_spawns,
            &mut outputs.shared_array_spawns,
        );
        swap(
            &mut self.array_loan_provenance,
            &mut outputs.array_loan_provenance,
        );
        swap(&mut self.arm_leaves, &mut outputs.arm_leaves);
        swap(
            &mut self.reference_arg_modes,
            &mut outputs.reference_arg_modes,
        );
        swap(
            &mut self.enum_variant_resolutions,
            &mut outputs.enum_variant_resolutions,
        );
        swap(
            &mut self.pattern_resolutions,
            &mut outputs.pattern_resolutions,
        );
        swap(&mut self.normalized_types, &mut outputs.normalized_types);
        swap(
            &mut self.static_call_classes,
            &mut outputs.static_call_classes,
        );
        swap(&mut self.builtin_calls, &mut outputs.builtin_calls);
        swap(&mut self.lambda_captures, &mut outputs.lambda_captures);
        swap(&mut self.effect_inputs.edges, &mut outputs.lock_edges);
        swap(&mut self.resolved_calls, &mut outputs.resolved_calls);
        swap(&mut self.static_reads, &mut outputs.static_reads);
        swap(&mut self.static_sync, &mut outputs.static_sync);
        swap(&mut self.static_markers, &mut outputs.static_markers);
        swap(
            &mut self.interaction_flow_nodes,
            &mut outputs.interaction_flow_nodes,
        );
        swap(
            &mut self.interaction_transfers,
            &mut outputs.interaction_transfers,
        );
        swap(
            &mut self.unsafe_static_accesses,
            &mut outputs.unsafe_static_accesses,
        );
        swap(&mut self.analysis_calls, &mut outputs.analysis_calls);
        swap(
            &mut self.output_conversions,
            &mut outputs.output_conversions,
        );
        swap(&mut self.analysis_symbols, &mut outputs.analysis_symbols);
        swap(&mut self.task_method_calls, &mut outputs.task_method_calls);
        swap(&mut self.loan_retention, &mut outputs.loan_retention);
        swap(&mut self.effect_inputs.direct, &mut outputs.lock_direct);
        swap(
            &mut self.effect_inputs.direct_sites,
            &mut outputs.lock_direct_sites,
        );
        swap(&mut self.effect_inputs.sites, &mut outputs.lock_sites);
        swap(&mut self.indirect_lock, &mut outputs.indirect_lock);
        swap(
            &mut self.pending_constructor_flow,
            &mut outputs.pending_constructor_flow,
        );
        swap(&mut self.lambdas, &mut outputs.lambdas);
    }

    /// Diagnostics this body has reported so far, its lambdas' included. A
    /// lambda's diagnostics live in its own artifact rather than in `errors`.
    pub(super) fn error_count(&self) -> usize {
        self.errors.len() + self.lambdas.nested_errors
    }

    /// Check a lambda body as its own `typed_body` query.
    ///
    /// The lambda is typed where it is written, against the enclosing body's
    /// visible locals and inference state, but everything it outputs goes to
    /// fresh tables that are stored under the lambda's `BodyId`. The parent
    /// records only where the lambda's diagnostics fall among its own.
    ///
    /// Already evaluated or identity-less lambdas retain inline checking.
    pub(super) fn check_lambda_body(
        &mut self,
        l: Expr<&LambdaExpr>,
        body: Option<BodyId>,
        callable: Option<FunctionId>,
        expected_params: Option<&[Type]>,
        expected_return: Option<&Type>,
        expected_closure: bool,
    ) -> (Type, Vec<String>) {
        let queries = self.body_queries.clone();
        let query = body
            .zip(queries.as_ref())
            .filter(|(id, queries)| !queries.is_typed(*id) && !self.flow_is_template());
        let Some((id, queries)) = query else {
            #[cfg(test)]
            if body.zip(queries.as_ref()).is_some() {
                self.inline_lambda_rechecks += 1;
            }
            return self.check_lambda_scoped(
                l,
                body,
                callable,
                expected_params,
                expected_return,
                expected_closure,
            );
        };
        let mut saved = BodyOutputs::default();
        self.swap_body_outputs(&mut saved);
        let mut value = None;
        let mut lambda_ty = None;
        let result = queries
            .evaluate_async(id, async {
                value = Some(self.check_lambda_scoped(
                    l,
                    body,
                    callable,
                    expected_params,
                    expected_return,
                    expected_closure,
                ));
                let mut outputs = BodyOutputs::default();
                self.swap_body_outputs(&mut outputs);
                // The lambda's own type is an entry of the ENCLOSING body: that
                // body writes it again after this returns, possibly with a
                // different type.
                lambda_ty = outputs.expr_types.remove(&l.id);
                // A use of a map still awaiting its first insertion carries a
                // placeholder type. Whichever body resolves the map writes the
                // final type for every use, so the placeholder must not reach the
                // stored record, which checked_unit merges after its parent's.
                let pending = &self.local.pending_map_uses;
                if !pending.is_empty() {
                    outputs.expr_types.retain(|id, _| !pending.contains(id));
                }
                Ok(TypedBody::new(id, outputs, HashSet::new(), HashSet::new()))
            })
            .await;
        // Whatever the query did, the parent's tables come back.
        self.swap_body_outputs(&mut saved);
        let (child, value) = match (result, value) {
            (Ok(child), Some(value)) => (child, value),
            (result, value) => {
                if let Err(error) = result {
                    self.body_query_error.get_or_insert(error);
                }
                return match value {
                    Some(value) => value,
                    None => self.check_lambda_scoped(
                        l,
                        body,
                        callable,
                        expected_params,
                        expected_return,
                        expected_closure,
                    ),
                };
            }
        };
        if let Some(ty) = lambda_ty {
            self.expr_types.insert(l.id, ty);
        }
        if let Some(captures) = child.lambda_captures.get(&l.id) {
            self.local.ownership_captures.insert(
                l.id,
                captures
                    .iter()
                    .map(|capture| (capture.name.clone(), capture.ty.clone(), capture.mutable))
                    .collect(),
            );
        }
        self.lambdas.nested_errors += child.diagnostics.len() + child.nested_errors;
        self.lambdas.splices.push(LambdaSplice {
            body: id,
            errors: self.errors.len(),
            task_sites: self.task_method_calls.len(),
        });
        self.lambdas.resident.push(child);
        value
    }
}

/// A body's own diagnostics and task-method sites, consumed in step with the
/// splice points of its lambdas.
struct OrderedOutputs {
    diagnostics: std::vec::IntoIter<Diagnostic>,
    sites: std::iter::Peekable<std::vec::IntoIter<crate::compiler_db::effects::TaskMethodCall>>,
    errors: usize,
    taken: usize,
}

impl OrderedOutputs {
    /// A site recorded when the body had reported `n` diagnostics precedes the
    /// body's diagnostic `n`, and is re-based on the merged list.
    fn absorb_until(&mut self, checker: &mut TypeChecker, errors: usize, sites: usize) {
        loop {
            if self.taken < sites
                && self
                    .sites
                    .peek()
                    .is_some_and(|site| site.diagnostic_index <= self.errors)
            {
                let mut site = self
                    .sites
                    .next()
                    .expect("peek verified the next diagnostic site");
                site.diagnostic_index = checker.errors.len();
                checker.task_method_calls.push(site);
                self.taken += 1;
            } else if self.errors < errors
                && let Some(diagnostic) = self.diagnostics.next()
            {
                checker.push(diagnostic);
                self.errors += 1;
            } else {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler_db::{body::BodyQueries, ids::BodyIndex};
    use crate::module::{UnitId, artifacts::UnitArtifacts};
    use std::{fmt::Debug, hash::Hash, rc::Rc};

    #[test]
    fn contract_site_relocation_preserves_dispatch_and_spawn_changes() {
        use crate::semantic::call_graph::{
            CallProjection, CallSites, CheckedDispatch, DispatchKind,
        };

        let owner = FunctionId::free("owner");
        let first = FunctionId::free("first");
        let second = FunctionId::free("second");
        let witness = FunctionId::free("witness");
        let span = Span::new(10, 15, 1, 11);
        let moved = Span::new(20, 25, 1, 21);
        let body = |calls| {
            let mut output = BodyOutputs::default();
            output.resolved_calls.insert(owner, calls);
            TypedBody::new(BodyId::fresh(), output, HashSet::new(), HashSet::new())
        };
        for masked in [false, true] {
            for (from, to) in [(first, second), (second, first)] {
                let before = CallSites {
                    targets: if masked {
                        [from, to, witness].into()
                    } else {
                        [from, witness].into()
                    },
                    call_spans: if masked {
                        [(from, span), (to, span), (witness, span)].into()
                    } else {
                        [(from, span), (witness, span)].into()
                    },
                    projection: Some(Box::new(CallProjection {
                        direct_targets: [from, witness].into(),
                        virtual_targets: if masked {
                            [from, to].into()
                        } else {
                            Default::default()
                        },
                        ..Default::default()
                    })),
                    ..Default::default()
                };
                for change in [
                    "retarget",
                    "spawn",
                    "dispatch",
                    "unknown",
                    "missing_provenance",
                ] {
                    let mut after = before.clone();
                    let projection = after.projection.as_mut().unwrap();
                    projection.direct_targets = [to, witness].into();
                    if !masked {
                        after.targets = [to, witness].into();
                        after.call_spans.remove(&from);
                    }
                    after.call_spans.insert(to, moved);
                    after.call_spans.insert(witness, moved);
                    if masked {
                        after.call_spans.insert(from, moved);
                    }
                    match change {
                        "spawn" => {
                            projection.direct_spawned_only.insert(to);
                        }
                        "dispatch" => {
                            projection.dispatch.insert(
                                CheckedDispatch {
                                    kind: DispatchKind::Static,
                                    spawned: false,
                                },
                                moved,
                            );
                        }
                        "unknown" => {
                            projection.boundary_unknown_only = true;
                        }
                        "missing_provenance" => {
                            after.projection = None;
                        }
                        _ => {}
                    }
                    let result = body(before.clone()).moved_contract_calls(body(after), owner);
                    if change == "retarget" {
                        let (positions, bindings) =
                            result.expect("independent witness survives retargeting");
                        // An unmasked removed call shared this span, so its
                        // label cannot be unambiguously reused.
                        assert_eq!(positions.get(&span), masked.then_some(&moved));
                        assert_eq!(
                            bindings.into_iter().collect::<HashSet<_>>(),
                            [from, to].into()
                        );
                    } else {
                        assert!(result.is_none(), "{masked} {change}");
                    }
                }
            }
        }
    }

    fn parse(source: &str) -> Program {
        let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
        let (program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{errors:?}\n{source}");
        program
    }

    fn queries(program: &mut Program) -> Rc<BodyQueries> {
        let artifacts = UnitArtifacts::new().unwrap();
        let mut index = BodyIndex::default();
        index.register_program(program);
        index.register_unit(program, UnitId::ENTRY);
        Rc::new(BodyQueries::new(
            Rc::clone(&artifacts.store),
            Rc::new(index),
        ))
    }

    // Independent checkers allocate different lambda identities. Compare a
    // bijection across the whole map, preserving every other field and reuse.
    fn align_lambda_ids(
        actual: &mut serde_json::Value,
        expected: &serde_json::Value,
        forward: &mut HashMap<String, String>,
        reverse: &mut HashMap<String, String>,
    ) {
        use serde_json::Value;
        match (actual, expected) {
            (Value::Object(a), Value::Object(e)) => {
                if a.get("kind").and_then(Value::as_str) == Some("Lambda")
                    && e.get("kind").and_then(Value::as_str) == Some("Lambda")
                {
                    let left = a["name"].as_str().unwrap().to_owned();
                    let right = e["name"].as_str().unwrap().to_owned();
                    assert_eq!(forward.entry(left.clone()).or_insert(right.clone()), &right);
                    assert_eq!(reverse.entry(right.clone()).or_insert(left.clone()), &left);
                    a.insert("name".into(), Value::String(right));
                }
                for (key, value) in a {
                    if let Some(other) = e.get(key) {
                        align_lambda_ids(value, other, forward, reverse);
                    }
                }
            }
            (Value::Array(a), Value::Array(e)) => {
                for (value, other) in a.iter_mut().zip(e) {
                    align_lambda_ids(value, other, forward, reverse);
                }
            }
            _ => {}
        }
    }

    fn assert_map_eq<K: Eq + Hash + Debug, V: serde::Serialize, S: std::hash::BuildHasher>(
        actual: &HashMap<K, V, S>,
        expected: &HashMap<K, V, S>,
        name: &str,
    ) {
        assert_eq!(actual.len(), expected.len(), "{name} length");
        let mut forward = HashMap::new();
        let mut reverse = HashMap::new();
        for (key, value) in expected {
            let found = actual
                .get(key)
                .unwrap_or_else(|| panic!("{name} missing {key:?}"));
            let mut found = serde_json::to_value(found).unwrap();
            let expected = serde_json::to_value(value).unwrap();
            align_lambda_ids(&mut found, &expected, &mut forward, &mut reverse);
            assert_eq!(found, expected, "{name} at {key:?}");
        }
    }

    fn resolved_pattern_value(pattern: &Pattern) -> serde_json::Value {
        fn remove_synthetic_ids(value: &mut serde_json::Value) {
            match value {
                serde_json::Value::Object(fields) => {
                    fields.remove("id");
                    for value in fields.values_mut() {
                        remove_synthetic_ids(value);
                    }
                }
                serde_json::Value::Array(values) => {
                    for value in values {
                        remove_synthetic_ids(value);
                    }
                }
                _ => {}
            }
        }
        // Resolving a binding spelling to an enum variant allocates fresh
        // pattern IDs in each checker; source table keys must still match.
        let mut value = serde_json::to_value(pattern).unwrap();
        remove_synthetic_ids(&mut value);
        value
    }

    fn compare(source: &str) -> (TypeChecker, Rc<BodyQueries>, Program) {
        compare_program(parse(source))
    }

    /// Instantiate and expand generic templates the way the driver does
    /// before body queries run: templates are checked by a checker without
    /// queries, and only the expanded, template-free program reaches the
    /// cached body checker.
    /// Arrays instantiate the bundled source template, so every program
    /// expands even without templates of its own.
    fn expand_generics(program: &mut Program) {
        let mut checker = TypeChecker::new();
        crate::register_prelude(&mut checker).unwrap();
        checker.check_program(program);
        let mut seen = HashSet::new();
        while let Some(instance) = checker.generics.pending.pop_front() {
            let (file, name, kind) = match &instance.item {
                Item::Function(f) => (f.span.file_id, f.name.clone(), 0u8),
                Item::Class(c) => (c.span.file_id, c.name.clone(), 1u8),
                Item::Interface(i) => (i.span.file_id, i.name.clone(), 2u8),
                Item::Enum(_) | Item::Effect(_) => unreachable!(),
            };
            if seen.insert((file, name, kind)) {
                checker.check_generic_instance(instance);
            }
        }
        assert!(
            checker
                .errors
                .iter()
                .all(|d| d.severity != crate::diagnostics::Severity::Error),
            "{:?}",
            checker.errors
        );
        checker.expand_generics(program, &mut generics::FreshIds::default());
    }

    fn compare_program(program: Program) -> (TypeChecker, Rc<BodyQueries>, Program) {
        compare_program_with_concurrency(program, false)
    }

    fn compare_program_with_concurrency(
        mut program: Program,
        enforce: bool,
    ) -> (TypeChecker, Rc<BodyQueries>, Program) {
        let queries = queries(&mut program);
        let mut standalone = TypeChecker::new();
        standalone.set_enforce_send_sync(enforce);
        standalone.check_program(&program);
        let mut cached = TypeChecker::new();
        cached.set_enforce_send_sync(enforce);
        cached.set_body_queries(Rc::clone(&queries));
        cached.check_program(&program);
        cached.finish_body_queries().unwrap();
        assert_eq!(
            serde_json::to_value(&cached.errors).unwrap(),
            serde_json::to_value(&standalone.errors).unwrap(),
            "ordered diagnostics"
        );
        assert_map_eq(&cached.expr_types, &standalone.expr_types, "expr_types");
        assert_eq!(cached.shared_array_spawns, standalone.shared_array_spawns);
        assert_array_loan_provenance_equal(
            &cached.array_loan_provenance,
            &standalone.array_loan_provenance,
        );
        assert_eq!(cached.arm_leaves, standalone.arm_leaves);
        assert_map_eq(
            &cached.reference_arg_modes,
            &standalone.reference_arg_modes,
            "reference_arg_modes",
        );
        assert_map_eq(
            &cached.enum_variant_resolutions,
            &standalone.enum_variant_resolutions,
            "enum_variant_resolutions",
        );
        assert_eq!(
            cached.pattern_resolutions.len(),
            standalone.pattern_resolutions.len()
        );
        for (id, pattern) in &standalone.pattern_resolutions {
            assert_eq!(
                resolved_pattern_value(&cached.pattern_resolutions[id]),
                resolved_pattern_value(pattern)
            );
        }
        assert_map_eq(
            &cached.normalized_types,
            &standalone.normalized_types,
            "normalized_types",
        );
        assert_eq!(cached.builtin_calls, standalone.builtin_calls);
        assert_map_eq(
            &cached.static_call_classes,
            &standalone.static_call_classes,
            "static_call_classes",
        );
        assert_map_eq(
            &cached.lambda_captures,
            &standalone.lambda_captures,
            "lambda_captures",
        );
        // Session lambdas have contextual identities, while standalone block
        // lambdas use syntax identities. Named callables' edges must agree.
        let named_edges = |checker: &TypeChecker| {
            let mut edges = checker.effect_inputs.edges.clone();
            edges.retain(|caller, _| !caller.is_lambda());
            edges
        };
        assert_eq!(named_edges(&cached), named_edges(&standalone));
        // Direct causes: named callables by key, lambdas as a multiset.
        let split_direct = |checker: &TypeChecker| {
            let mut named = checker.effect_inputs.direct.clone();
            named.retain(|caller, _| !caller.is_lambda());
            let mut lambdas: Vec<_> = checker
                .effect_inputs
                .direct
                .iter()
                .filter(|(caller, _)| caller.is_lambda())
                .map(|(_, cause)| serde_json::to_string(cause).unwrap())
                .collect();
            lambdas.sort();
            (named, lambdas)
        };
        let (cached_direct, cached_lambdas) = split_direct(&cached);
        let (standalone_direct, standalone_lambdas) = split_direct(&standalone);
        assert_map_eq(&cached_direct, &standalone_direct, "lock_direct_effects");
        assert_eq!(
            cached_lambdas, standalone_lambdas,
            "lambda lock_direct_effects"
        );
        assert_eq!(
            serde_json::to_value(&cached.effect_inputs.sites).unwrap(),
            serde_json::to_value(&standalone.effect_inputs.sites).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&cached.effect_inputs.direct_sites).unwrap(),
            serde_json::to_value(&standalone.effect_inputs.direct_sites).unwrap()
        );
        // checked_unit rebuilds the tables from the stored records, parents
        // before their lambdas; that path must agree as well.
        let mut unit = crate::compiler_db::CheckedUnit::from(TypeChecker::new());
        for &root in &cached.checked_bodies {
            queries
                .read(root)
                .unwrap()
                .merge_tables(&mut unit, &queries)
                .unwrap();
        }
        assert_eq!(unit.arm_leaves, standalone.arm_leaves);
        assert_map_eq(
            &unit.expr_types,
            &standalone.expr_types,
            "stored expr_types",
        );
        assert_eq!(unit.shared_array_spawns, standalone.shared_array_spawns);
        assert_array_loan_provenance_equal(
            &unit.array_loan_provenance,
            &standalone.array_loan_provenance,
        );
        assert_map_eq(
            &unit.lambda_captures,
            &standalone.lambda_captures,
            "stored lambda_captures",
        );
        assert_map_eq(
            &unit.reference_arg_modes,
            &standalone.reference_arg_modes,
            "stored reference_arg_modes",
        );
        (cached, queries, program)
    }

    #[test]
    fn typed_body_matches_standalone_forward_calls_defaults_and_ordered_statics() {
        let (checker, _, _) = compare(
            r#"
            fn first() -> i64 { return later(); }
            interface I { fn defaultValue(self) -> i64 { return later(); } }
            class C {
                pub static first: i64 = 1;
                pub static second: i64 = C::first + 1;
                value: i64;
                pub init(self, value: i64) { self.value = value; }
                pub fn get(self) -> i64 { return self.value + later(); }
                pub static fn create() -> C { return new C(C::second); }
            }
            fn later() -> i64 { return 40; }
            fn main() { let c = C::create(); println(first() + c.get()); }
        "#,
        );
        assert!(checker.errors.is_empty(), "{:?}", checker.errors);
        let (invalid, _, _) = compare(
            "class C { pub static first: i64 = C::second; pub static second: i64 = C::first; } fn main() {}",
        );
        assert!(
            invalid
                .errors
                .iter()
                .any(|error| error.code == ErrorCode::E0838)
        );
    }

    #[test]
    fn typed_body_array_access_diagnostics_survive_lambda_splicing_and_replay() {
        let (checker, queries, program) =
            compare("fn bad(a: [i64; 1]) { let alias = a; let f = || { alias[0] = 2; }; f(); }");
        assert!(
            checker
                .errors
                .iter()
                .any(|d| d.message.contains("read-only array argument"))
        );
        let Item::Function(function) = &program.items[0] else {
            panic!()
        };
        let computations = queries.stats().computations;
        let replayed = queries
            .evaluate(function.body.id, || panic!("body was recomputed"))
            .unwrap();
        assert!(
            replayed
                .diagnostics
                .iter()
                .any(|d| d.message.contains("read-only array argument"))
        );
        assert_eq!(queries.stats().computations, computations);
    }

    #[test]
    fn typed_body_matches_standalone_inference_captures_enum_and_reference_tables() {
        let (checker, _, _) = compare(
            r#"
            import std::collections::Map as Dict;
            enum Choice { Yes(i64), No }
            fn infer() -> i64 {
                let mut values = Dict::new();
                values.insert(1, 41);
                let offset = 1;
                let add = |x: i64| x + offset;
                let choice: Choice = Yes(add(1));
                return match choice { Yes(value) => value, No => 0 };
            }
            fn read(value: &i64) -> i64 { return value; }
            fn main() { let n = infer(); println(read(&n)); }
        "#,
        );
        assert!(checker.errors.is_empty(), "{:?}", checker.errors);
        assert!(!checker.reference_arg_modes.is_empty());
        assert!(!checker.enum_variant_resolutions.is_empty());
        assert!(!checker.pattern_resolutions.is_empty());
        assert!(!checker.static_call_classes.is_empty());
        assert!(
            checker
                .lambda_captures
                .values()
                .any(|captures| !captures.is_empty())
        );
        assert!(checker.expr_types.values().any(|ty| matches!(ty, Type::Generic(name, args) if name == "Map" && args == &[Type::I64, Type::I64])));
    }

    #[test]
    fn typed_body_ownership_observes_direct_child_captures() {
        for depth in [1, 8, 32] {
            let mut body = String::from("println(a[0]);");
            for _ in 0..depth {
                body = format!("let saved = || {{ {body} }};");
            }
            let mut program = parse(&format!(
                "import std::collections::Array; fn retain(a: Array<i64>) {{ {body} }} fn main() {{ let a = [1]; retain(a); let m = Mutex::new(a); }}"
            ));
            let queries = queries(&mut program);
            let mut standalone = TypeChecker::new();
            standalone.set_enforce_send_sync(true);
            standalone.check_program(&program);
            assert!(
                standalone
                    .errors
                    .iter()
                    .any(|diagnostic| diagnostic.code == ErrorCode::E2408),
                "{:?}",
                standalone.errors
            );
            for _ in 0..2 {
                let mut cached = TypeChecker::new();
                cached.set_enforce_send_sync(true);
                cached.set_body_queries(Rc::clone(&queries));
                cached.check_program(&program);
                cached.finish_body_queries().unwrap();
                assert_eq!(
                    serde_json::to_value(&cached.errors).unwrap(),
                    serde_json::to_value(&standalone.errors).unwrap(),
                    "depth={depth}"
                );
            }
            // A direct-capture projection is ephemeral. Serialized parent
            // artifacts retain only their own output table, never descendants.
            let mut capture_entries = 0;
            for id in queries.index().ids() {
                let body = queries.read(id).unwrap();
                capture_entries += body.lambda_captures.len();
                assert!(body.lambda_captures.len() <= 1);
            }
            assert_eq!(capture_entries, depth);
            assert_eq!(queries.stats().computations, depth + 2);
        }
    }

    #[test]
    fn typed_body_preserves_reference_modes_and_retention() {
        let (checker, queries, program) = compare(
            "fn read(x: &i64) {} fn mutate(x: &mut i64) {} fn other() -> i64 { return 0; } fn make(x: &i64) -> Task<i64> { return spawn other(); } fn main() { let mut x = 1; let t = spawn read(&x); mutate(&mut x); t.join(); let independent = make(&x); }",
        );
        assert!(checker.errors.is_empty(), "{:?}", checker.errors);
        assert_eq!(checker.reference_arg_modes.len(), 3);
        for mode in [
            ReferenceArgMode {
                mutable: false,
                retained: true,
            },
            ReferenceArgMode {
                mutable: true,
                retained: false,
            },
            ReferenceArgMode {
                mutable: false,
                retained: false,
            },
        ] {
            assert!(
                checker
                    .reference_arg_modes
                    .values()
                    .any(|value| *value == mode)
            );
        }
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
            assert_eq!(errors[0].code, ErrorCode::E1706);
        }
    }

    #[test]
    fn typed_body_mutable_capture_metadata_survives_splicing() {
        let (checker, _, _) = compare(
            r#"
            fn make() -> fn() -> i64 {
                let mut n = 0;
                let read = || n;
                let change = || { let inner = || { n = n + 1; }; inner(); };
                change();
                return read;
            }
            fn main() { let f = make(); println(f()); }
        "#,
        );
        assert!(checker.errors.is_empty(), "{:?}", checker.errors);
        let mutable: Vec<_> = checker
            .lambda_captures
            .values()
            .flatten()
            .filter(|capture| capture.mutable)
            .collect();
        assert_eq!(mutable.len(), 2);
        assert_eq!(mutable[0].declaration_span, mutable[1].declaration_span);
        let encoded = serde_json::to_string(&checker.lambda_captures).unwrap();
        let decoded: IdMap<ExprId, Vec<LambdaCapture>> = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, checker.lambda_captures);
    }

    #[test]
    fn typed_body_capture_reference_metadata_survives_splicing() {
        let (checker, _, _) = compare(
            "fn bump(n: &mut i64) { n = n + 1; } fn make() -> fn() -> i64 { let mut n = 0; let read = || n; let change = || { let inner = || { bump(&mut n); }; inner(); }; change(); return read; } fn main() { let f = make(); println(f()); }",
        );
        assert!(checker.errors.is_empty(), "{:?}", checker.errors);
        let mutable: Vec<_> = checker
            .lambda_captures
            .values()
            .flatten()
            .filter(|capture| capture.mutable)
            .collect();
        assert_eq!(mutable.len(), 2);
        assert_eq!(mutable[0].declaration_span, mutable[1].declaration_span);
        assert_eq!(checker.reference_arg_modes.len(), 1);
    }

    #[test]
    fn typed_body_preserves_arm_leaves_through_lambda_splices_and_replay() {
        let (checker, _, program) = compare(
            r#"
            fn choose(flag: bool) -> i64 {
                let f = |x: bool| -> i64 {
                    match x { true => { return 1; } false => { return 2; } }
                };
                match flag {
                    true => { match flag { true => { return f(flag); } false => { return 3; } } }
                    false => { return 4; }
                }
            }
        "#,
        );
        assert!(checker.errors.is_empty(), "{:?}", checker.errors);
        assert_eq!(checker.arm_leaves.len(), 6);
        super::analysis::ARM_BLOCK_VISITS.set(0);
        let (_, errors) = crate::ir::lower::lower_program_with(
            &program,
            &crate::ir::lower::SemanticFacts::from_checker(&checker),
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(super::analysis::ARM_BLOCK_VISITS.get(), 0);
    }

    #[test]
    fn typed_body_aggregates_transitive_recursive_lock_effects() {
        let (checker, _, _) = compare(
            r#"
            fn first(ch: Channel<i64>, n: i64) -> i64 { return second(ch, n); }
            fn second(ch: Channel<i64>, n: i64) -> i64 {
                if n <= 0 { return ch.recv(); }
                return first(ch, n - 1);
            }
            fn main() {
                let mutex = Mutex::new(0);
                let ch: Channel<i64> = Channel::new();
                lock mutex as value { let result = first(ch, 1); }
            }
        "#,
        );
        assert_eq!(
            checker
                .errors
                .iter()
                .filter(|error| error.code == ErrorCode::E2604)
                .count(),
            1
        );
    }

    #[test]
    fn import_declarations_do_not_count_as_usage_with_capture() {
        let dependency = parse("pub class Point { pub x: i64; } pub enum Status { Ready }");
        for (item, body, expected) in [
            ("Point", "", vec!["helpers", "Point"]),
            ("Status", "", vec!["helpers", "Status"]),
            ("Point", "let p = new Point(1);", vec!["helpers"]),
            ("Point", "let p = new helpers::Point(1);", vec!["Point"]),
            (
                "Point",
                "let build = || new Point(1); let p = build();",
                vec!["helpers"],
            ),
        ] {
            let source = format!("import helpers; import helpers::{item}; fn main() {{ {body} }}");
            let mut program = parse(&source);
            let mut baseline = None;
            for capture in [false, true] {
                // Capture modes have separate query stores, like separate compilations.
                let queries = queries(&mut program);
                let mut evaluated = None;
                for cached in [false, true, true] {
                    let mut checker = TypeChecker::new();
                    checker.capture_call_sites = capture;
                    checker.register_module("helpers", "helpers", "helpers.wi", &dependency);
                    checker.register_item_import(item, "helpers", item, program.imports[1].span);
                    if cached {
                        checker.set_body_queries(Rc::clone(&queries));
                    }
                    checker.check_program(&program);
                    checker.finish_body_queries().unwrap();
                    let names: Vec<_> = checker
                        .errors
                        .iter()
                        .map(|d| {
                            assert_eq!(d.code, ErrorCode::W2003, "{source}: {d:?}");
                            d.message.clone()
                        })
                        .collect();
                    assert_eq!(
                        names,
                        expected
                            .iter()
                            .map(|name| format!("unused import `{name}`"))
                            .collect::<Vec<_>>(),
                        "capture={capture}, cached={cached}: {source}"
                    );
                    let diagnostics = serde_json::to_value(&checker.errors).unwrap();
                    if let Some(previous) = &baseline {
                        assert_eq!(&diagnostics, previous);
                    } else {
                        baseline = Some(diagnostics);
                    }
                    if capture {
                        assert!(
                            checker
                                .analysis_symbols
                                .references
                                .iter()
                                .any(|r| r.span == program.imports[1].span
                                    && r.role == "import-target"),
                            "declaration reference lost"
                        );
                    }
                    if cached {
                        let computations = queries.stats().computations;
                        assert!(computations > 0);
                        if let Some(previous) = evaluated {
                            assert_eq!(computations, previous, "replay recomputed");
                        }
                        evaluated = Some(computations);
                    }
                }
            }
        }
    }

    #[test]
    fn enum_alias_usage_survives_body_replay() {
        for source in super::super::import_diagnostic_tests::enum_alias_sources() {
            let mut program = parse(&source);
            let queries = queries(&mut program);
            let mut evaluated = None;
            for cached in [false, true, true] {
                let mut checker = TypeChecker::new();
                crate::register_prelude(&mut checker).unwrap();
                if cached {
                    checker.set_body_queries(Rc::clone(&queries));
                }
                checker.check_program(&program);
                checker.finish_body_queries().unwrap();
                assert!(
                    checker.errors.is_empty(),
                    "cached={cached}, {source}: {:?}",
                    checker.errors
                );
                let alias = if source.contains("as outcomes") {
                    "outcomes"
                } else {
                    "res"
                };
                assert!(
                    checker.analysis_symbols.used_imports.contains(alias),
                    "cached={cached}: {source}"
                );
                if cached {
                    let computations = queries.stats().computations;
                    if let Some(previous) = evaluated {
                        assert_eq!(computations, previous, "replay recomputed: {source}");
                    }
                    evaluated = Some(computations);
                }
            }
        }
    }

    #[test]
    fn typed_body_retains_import_usage() {
        for source in [
            "import std::fs; fn main() { let result = fs::read_to_string(\"x\"); }",
            "import std::fs; fn main() { let run = || fs::read_to_string(\"x\"); let result = run(); }",
            "import std::fs; fn main() {}",
        ] {
            let mut program = parse(source);
            let queries = queries(&mut program);
            let mut checker = TypeChecker::new();
            checker.set_body_queries(Rc::clone(&queries));
            checker.check_program(&program);
            checker.finish_body_queries().unwrap();
            let mut standalone = TypeChecker::new();
            standalone.check_program(&program);
            assert_eq!(
                standalone.analysis_symbols.used_imports,
                checker.analysis_symbols.used_imports
            );
            assert_eq!(
                serde_json::to_value(&standalone.errors).unwrap(),
                serde_json::to_value(&checker.errors).unwrap()
            );
            let mut replay = TypeChecker::new();
            replay.set_body_queries(queries);
            replay.check_program(&program);
            replay.finish_body_queries().unwrap();
            assert_eq!(
                checker.analysis_symbols.used_imports,
                replay.analysis_symbols.used_imports
            );
            assert_eq!(
                serde_json::to_value(&checker.errors).unwrap(),
                serde_json::to_value(&replay.errors).unwrap()
            );
            assert_eq!(
                checker
                    .errors
                    .iter()
                    .filter(|d| d.code == ErrorCode::W2003)
                    .count(),
                usize::from(source.ends_with("main() {}"))
            );
        }
    }

    #[test]
    fn typed_body_preserves_collection_prelude() {
        let (checker, _, _) = compare(
            r#"
            fn first() { let values: Array<i64> = [1]; let mut map: Map<i64, i64> = Map::new(); map.insert(1, 2); }
            fn second() { let values: Array<i64> = [2]; let mut map: Map<i64, i64> = Map::new(); map.insert(3, 4); }
        "#,
        );
        assert_eq!(
            checker
                .errors
                .iter()
                .filter(|error| error.code == ErrorCode::E0350 && error.message.contains("`Array`"))
                .count(),
            0
        );
        assert_eq!(
            checker
                .errors
                .iter()
                .filter(|error| error.code == ErrorCode::E0350 && error.message.contains("`Map`"))
                .count(),
            0
        );
    }

    #[test]
    fn collection_prelude_covers_parameter_annotations() {
        for source in [
            "fn len(xs: Array<i64>) -> i64 { return 0; }",
            "class C { pub init(self, xs: Array<i64>) {} }",
            "class C { pub fn get(self, xs: Map<i64, i64>) {} }",
        ] {
            let (checker, _, _) = compare(source);
            assert!(
                !checker.errors.iter().any(|e| e.code == ErrorCode::E0350),
                "{:?}",
                checker.errors
            );
        }
    }

    #[test]
    fn typed_body_mixed_wait_contract_evidence_replays() {
        for body in ["c.get(); sleep(1);", "sleep(1); c.get();"] {
            for (contract, root) in [("no_suspend", "sleep"), ("no_block", "BlockingCell.get")] {
                let source =
                    format!("@effects({contract}) fn f(c: BlockingCell<i64>) {{ {body} }}");
                let (checker, queries, _) = compare(&source);
                let error = checker
                    .errors
                    .iter()
                    .find(|d| d.code == ErrorCode::E2610)
                    .expect("mixed waits must survive stored body replay");
                assert!(
                    error
                        .labels
                        .iter()
                        .any(|l| l.message == format!("root operation `{root}`")),
                    "{error:?}"
                );
                assert!(queries.stats().hits > 0);
            }
        }
    }

    fn assert_array_loan_provenance_equal(
        actual: &[super::super::ArrayLoanProvenance],
        expected: &[super::super::ArrayLoanProvenance],
    ) {
        // Lambda artifacts are spliced in source order; standalone checking
        // completes children before their parent. Group order carries no meaning.
        let mut actual: Vec<_> = actual.iter().collect();
        let mut expected: Vec<_> = expected.iter().collect();
        actual.sort_unstable_by_key(|group| group.expressions[0].0);
        expected.sort_unstable_by_key(|group| group.expressions[0].0);
        assert_eq!(actual, expected);
    }

    #[test]
    fn shared_array_cleanup_facts_survive_body_cache_replay() {
        let (checker, _, _) = compare_program_with_concurrency(
            parse(
                "import std::collections::Array; fn read(xs:Array<i64>)->i64{return xs.len();} fn report(xs:Array<i64>){let a=spawn read(xs);let b=spawn read(xs);a.join();b.join();}",
            ),
            true,
        );
        assert!(
            checker
                .errors
                .iter()
                .all(|d| d.severity != crate::diagnostics::Severity::Error),
            "{:?}",
            checker.errors
        );
        assert_eq!(checker.shared_array_spawns.len(), 2);
    }

    #[test]
    fn shared_array_whole_body_provenance_survives_cache_replay() {
        for tail in ["ys[0]=2;", "let keep=||xs.len();"] {
            let (checker, _, _) = compare_program_with_concurrency(
                parse(&format!(
                    "import std::collections::Array;fn read(xs:Array<i64>)->i64{{return xs.len();}}fn report(xs:Array<i64>,ys:&mut Array<i64>){{let a=read(xs);let b=read(xs);{tail}}}"
                )),
                true,
            );
            assert!(
                checker
                    .errors
                    .iter()
                    .all(|d| d.severity != crate::diagnostics::Severity::Error),
                "{:?}",
                checker.errors
            );
            assert!(
                checker
                    .array_loan_provenance
                    .iter()
                    .any(|g| g.blocked && g.expressions.len() >= 2)
            );
        }
    }

    #[test]
    fn typed_body_computations_scale_with_roots_and_cache_replays_keep_local_tables() {
        for count in [16, 64, 256] {
            let source: String = (0..count)
                .map(|i| format!("fn body_{i}() -> i64 {{ return 1 + 2; }}\n"))
                .collect();
            let (checker, queries, program) = compare(&source);
            assert!(checker.errors.is_empty(), "{:?}", checker.errors);
            // One evaluation per root, then compare()'s stored-record rebuild
            // reads each root once more.
            assert_eq!(queries.stats().computations, count);
            assert_eq!(queries.stats().calls, 2 * count);
            assert_eq!(queries.stats().hits, count);
            let body = checker.fork_body();
            assert!(Rc::ptr_eq(&checker.resolution, &body.resolution));
            assert!(std::ptr::eq(&*checker.symbols, &*body.symbols));
            assert!(body.expr_types.is_empty());
            assert!(body.normalized_types.is_empty());
            assert!(body.lambda_captures.is_empty());
            assert!(body.errors.is_empty());
            let mut expressions = 0;
            for item in &program.items {
                let Item::Function(function) = item else {
                    panic!()
                };
                for _ in 0..3 {
                    let typed = queries
                        .evaluate(function.body.id, || panic!("body was recomputed"))
                        .unwrap();
                    assert_eq!(typed.id, function.body.id);
                    assert!(typed.diagnostics.is_empty());
                    assert_eq!(typed.expr_types.len(), 3);
                    for (id, ty) in &typed.expr_types {
                        assert_eq!(checker.expr_types.get(id), Some(ty));
                    }
                    expressions += typed.expr_types.len();
                }
            }
            assert_eq!(checker.expr_types.len(), 3 * count);
            assert_eq!(expressions, 9 * count);
            assert_eq!(queries.stats().computations, count);
            assert_eq!(queries.stats().calls, 5 * count);
            assert_eq!(queries.stats().hits, 4 * count);
        }
    }

    /// every lambda body is its own typed record, checked once
    /// under its contextual `BodyId`, and the spliced tables still match an
    /// inline check exactly, including diagnostic order around lambdas.
    fn assert_lambdas_typed_once(source: &str) -> TypeChecker {
        let (checker, queries, _) = compare(source);
        assert_eq!(checker.inline_lambda_rechecks, 0);
        let bodies = queries.index().len();
        // Every body is evaluated once; compare()'s stored-record rebuild then
        // reads each one once more, as a hit.
        assert_eq!(queries.stats().computations, bodies);
        assert_eq!(queries.stats().calls, 2 * bodies);
        assert_eq!(queries.stats().hits, bodies);
        let mut lambdas = 0;
        for id in queries.index().ids() {
            let typed = queries.read(id).unwrap();
            for lambda in typed.lambda_bodies() {
                assert!(queries.is_typed(lambda));
                lambdas += 1;
            }
        }
        // Each lambda is spliced into exactly one parent record.
        assert_eq!(lambdas, checker.lambda_captures.len());
        assert_eq!(queries.stats().computations, bodies);
        checker
    }

    #[test]
    fn nested_lambda_bodies_are_typed_once_in_every_root_kind() {
        let checker = assert_lambdas_typed_once(
            r#"
            import std::collections::Map as Dict;
            class C {
                value: i64;
                pub init(self, v: i64) { let f = |x: i64| x + v; self.value = f(1); }
                pub fn get(self) -> i64 {
                    let base = self.value;
                    let f = |x: i64| { let h = |z: i64| z + base; return h(x); };
                    return f(1);
                }
            }
            fn infer() -> i64 {
                let mut values = Dict::new();
                values.insert(1, 41);
                let read = |k: i64| { let inner = |j: i64| j + k; return inner(k); };
                return read(1);
            }
            fn main() { let c = new C(1); println(c.get() + infer()); }
        "#,
        );
        assert!(checker.errors.is_empty(), "{:?}", checker.errors);
        assert_eq!(checker.lambda_captures.len(), 5);
    }

    #[test]
    fn lambda_body_diagnostics_keep_source_order_between_parent_errors() {
        let checker = assert_lambdas_typed_once(
            r#"
            fn bad() {
                let before: String = 1;
                let f = |x: i64| {
                    let s: String = x;
                    let g = |y: i64| { let t: bool = y; return y; };
                    let mid: bool = 2;
                    return g(x);
                };
                let after: String = 3;
            }
            fn main() { bad(); }
        "#,
        );
        assert_eq!(checker.errors.len(), 5, "{:?}", checker.errors);
    }

    #[test]
    fn lock_effects_inside_lambda_bodies_match_inline_checking() {
        // Depth, unrelated lexical bodies, and direct/helper call forms must
        // retain identical source names in cached and inline diagnostics.
        for depth in [1, 2, 4, 8, 16] {
            for unrelated in [0, 1, 8, 32] {
                for call in ["recv(ch)", "ch.recv()"] {
                    let mut body = format!("lock mutex as value {{ let r = {call}; }} return n;");
                    for level in 1..depth {
                        body = format!("let f{level} = |n: i64| {{ {body} }}; return f{level}(n);");
                    }
                    let prefix = (0..unrelated)
                        .map(|slot| format!("let unrelated{slot} = || 1;"))
                        .collect::<String>();
                    let source = format!(
                        "fn recv(ch: Channel<i64>) -> i64 {{ return ch.recv(); }}
                        fn main() {{
                            let mutex = Mutex::new(0);
                            let ch: Channel<i64> = Channel::new();
                            {prefix}
                            let f = |n: i64| {{ {body} }};
                            println(f(1));
                        }}"
                    );
                    let checker = assert_lambdas_typed_once(&source);
                    assert!(
                        checker
                            .errors
                            .iter()
                            .any(|error| error.code == ErrorCode::E2604)
                    );
                }
            }
        }
    }

    #[test]
    fn result_lambda_context_records_scale_linearly() {
        for count in [4usize, 16, 64] {
            for nested in [false, true] {
                let mut body = "return Result::Ok(x);".to_string();
                for level in (0..count).rev() {
                    let inner = if nested {
                        body.as_str()
                    } else {
                        "return Result::Ok(x);"
                    };
                    let declaration = format!(
                        "let f{level}: fn(i64) -> Result<i64, String> = |x| {{ {inner} }};"
                    );
                    body = if nested {
                        format!("{declaration} return Result::Ok(f{level}(x)?);")
                    } else {
                        format!("{declaration} {body}")
                    };
                }
                let source =
                    format!("fn f(x: i64) -> Result<i64, String> {{ {body} }} fn main() {{}}");
                let mut program = parse(&source);
                let queries = queries(&mut program);
                let mut checker = TypeChecker::new();
                crate::register_prelude(&mut checker).unwrap();
                checker.set_body_queries(Rc::clone(&queries));
                checker.check_program(&program);
                checker.finish_body_queries().unwrap();
                assert_eq!(checker.inline_lambda_rechecks, 0);
                assert_eq!(queries.stats().computations, count + 2);
                assert!(checker.errors.is_empty(), "{:?}", checker.errors);
                assert_eq!(checker.lambda_captures.len(), count);
            }
        }
    }

    #[test]
    fn lambda_body_records_scale_linearly_with_nesting_depth() {
        for depth in [4usize, 16, 64] {
            let mut body = "return x;".to_string();
            for level in (0..depth).rev() {
                body = format!(
                    "let f{level} = |x{level}: i64| {{ let x = x{level}; {body} }}; return f{level}(x);"
                );
            }
            let source = format!("fn f(x: i64) -> i64 {{ {body} }} fn main() {{ println(f(1)); }}");
            let checker = assert_lambdas_typed_once(&source);
            assert!(checker.errors.is_empty(), "{:?}", checker.errors);
            assert_eq!(checker.lambda_captures.len(), depth);
        }
    }

    /// lambda semantic indexing acceptance: every single-file example that writes a
    /// lambda types identically with per-lambda records and inline checking.
    #[test]
    fn lambda_examples_match_inline_typing() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut checked = 0;
        let mut entries: Vec<_> = ["example", "tests/regressions"]
            .into_iter()
            .flat_map(|corpus| std::fs::read_dir(root.join(corpus)).unwrap())
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "wi"))
            .collect();
        entries.sort();
        for path in entries {
            let source = std::fs::read_to_string(&path).unwrap();
            if !["= |", "(|", ", |"]
                .iter()
                .any(|form| source.contains(form))
            {
                continue;
            }
            let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
            let (mut program, errors) = crate::parser::Parser::new(tokens).parse();
            // Module imports, including source-backed std modules, need the
            // driver; those examples run in integration.
            if !errors.is_empty()
                || !program
                    .imports
                    .iter()
                    .all(|import| crate::module::std_registry::is_builtin_std_path(&import.path))
            {
                continue;
            }
            // Interface defaults are injected before checking, as in the driver.
            let desugared = crate::desugar::DesugarPass::run(&mut program, &mut []);
            assert!(desugared.diagnostics.is_empty(), "{}", path.display());
            expand_generics(&mut program);
            let (checker, _, _) = compare_program(program);
            assert_eq!(checker.inline_lambda_rechecks, 0, "{}", path.display());
            checked += 1;
        }
        assert!(checked >= 10, "only {checked} lambda examples checked");
    }

    /// Lambdas passed to generic functions reach the cached
    /// checker only inside expanded instantiations, as in the driver; the
    /// per-lambda records must then match inline checking.
    #[test]
    fn expanded_generic_lambda_calls_match_inline_typing() {
        let mut program = parse(
            r#"
            import std::collections::Array;
            fn map<T, U>(xs: Array<T>, f: fn(T) -> U) -> Array<U> {
                let out: Array<U> = [];
                for x in xs { out.push(f(x)); }
                return out;
            }
            fn apply<T, U>(x: T, f: fn(T) -> U) -> U { return f(x); }
            fn main() {
                let k = 3;
                let ys = map([1, 2], |x| x * 2);
                let n: i64 = apply(ys[0], |a| apply(a, |b| b + k));
                let s = map(ys, |y| { if y > 2 { return "big"; } return "small"; });
                println(n);
                println(s[0]);
            }
        "#,
        );
        expand_generics(&mut program);
        assert!(program.items.iter().all(|item| match item {
            Item::Function(f) => f.type_params.is_empty(),
            _ => true,
        }));
        let (checker, _, _) = compare_program(program);
        assert!(checker.errors.is_empty(), "{:?}", checker.errors);
        assert_eq!(checker.inline_lambda_rechecks, 0);
        assert_eq!(checker.lambda_captures.len(), 4);
    }

    /// A map whose element types are inferred from a use inside a lambda:
    /// the placeholder type seen by the lambda must not survive in the stored
    /// lambda record that checked_unit merges after the resolving parent.
    #[test]
    fn inferred_map_uses_inside_lambdas_keep_resolved_types_in_stored_records() {
        let (checker, _, _) = compare(
            r#"
            import std::collections::Map as Dict;
            fn main() {
                let mut values = Dict::new();
                let size = || values.len();
                let peek = |k: i64| { let inner = || values.len() + k; return inner(); };
                values.insert(1, 41);
                println(size() + peek(1));
            }
        "#,
        );
        assert_eq!(checker.inline_lambda_rechecks, 0);
    }
}
