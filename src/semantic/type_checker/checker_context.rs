use super::*;

#[willow_continuations::checker]
impl TypeChecker {
    /// Configure native synchronous-stack support for the compilation target.
    pub(crate) fn set_declaration_queries(
        &mut self,
        queries: std::rc::Rc<crate::compiler_db::declarations::DeclarationQueries>,
        unit: crate::module::UnitId,
    ) {
        self.declaration_queries = Some((queries, unit));
    }

    pub(crate) fn set_effect_queries(
        &mut self,
        queries: std::rc::Rc<crate::compiler_db::effects::EffectQueries>,
        unit: crate::module::UnitId,
    ) {
        self.capture_call_sites = queries.analysis.borrow().is_some();
        self.effect_queries = Some((queries, unit));
    }

    pub fn with_sync_stack_preemption(mut self, supported: bool) -> Self {
        self.task_sync_preemption = supported;
        self
    }

    pub fn new() -> Self {
        Self::with_journal(&precheck_journal::JournalContext::default())
    }

    /// Proof dependencies are shared only within one producer capture. Returning
    /// from a nested producer also starts an empty memo, so its dependencies
    /// cannot silently substitute for reads of the enclosing producer.
    pub(in crate::semantic) fn ensure_bound_obligation_scope(&mut self) {
        let scope = Some((
            self.symbols.journal.active_capture_id(),
            self.symbols.declaration_revision,
        ));
        if self.bound_obligation_scope != scope {
            self.bound_obligations.clear();
            self.bound_obligation_scope = scope;
        }
    }

    pub(super) fn with_journal(journal: &precheck_journal::JournalContext) -> Self {
        crate::query_stats::add(crate::query_stats::Counter::TypeChecker, 1);
        let mut symbols = SymbolTable::default();
        symbols.journal = journal.clone();
        let resolution = std::rc::Rc::new(ResolutionContext {
            entry_program: false,
            module_path: None,
            class_module_path: None,
            task_sync_preemption: crate::compiler_db::inputs::TargetCapabilities::native()
                .sync_stack_preemption,
            imported_names: ObservedMap::new("resolution.imported_names", journal),
            module_access_names: ObservedMap::new("resolution.module_access_names", journal),
            registration_import_paths: std::rc::Rc::new(HashMap::new()),
            signature_only_modules: ObservedSet::new("resolution.signature_only_modules", journal),
            imported_collection_types: ObservedSet::new(
                "resolution.imported_collection_types",
                journal,
            ),
            imported_collection_targets: ObservedSet::new(
                "resolution.imported_collection_targets",
                journal,
            ),
            array_classes: ObservedMap::new("resolution.array_classes", journal),
            array_abi_files: ObservedSet::new("resolution.array_abi_files", journal),
            provider_template_files: ObservedSet::new(
                "resolution.provider_template_files",
                journal,
            ),
            imported_collection_aliases: ObservedMap::new(
                "resolution.imported_collection_aliases",
                journal,
            ),
            imported_std_functions: ObservedMap::new("resolution.imported_std_functions", journal),
            imported_std_modules: ObservedMap::new("resolution.imported_std_modules", journal),
            imported_blocking_std_functions: ObservedMap::new(
                "resolution.imported_blocking_std_functions",
                journal,
            ),
            imported_output_functions: ObservedMap::new(
                "resolution.imported_output_functions",
                journal,
            ),
            enforce_send_sync: false,
            field_writes: None,
            nonpreemptible_module_methods: HashMap::new(),
        });
        let mut checker = Self::empty(resolution, symbols, Default::default(), Default::default());
        checker.register_builtin_functions();
        checker.register_builtin_modules();
        checker.register_builtin_panic_surface();
        checker
    }

    pub(super) fn empty(
        resolution: std::rc::Rc<ResolutionContext>,
        symbols: SymbolTable,
        effect_index: crate::compiler_db::effects::SharedCallableIndex,
        nonpreemptible_methods: std::sync::Arc<crate::compiler_db::HelperSummary>,
    ) -> Self {
        let journal = symbols.journal.clone();
        let array_evidence = resolution
            .field_writes
            .as_ref()
            .map(|writes| writes.arrays())
            .unwrap_or_default();
        Self {
            array_evidence,
            effect_index,
            nonpreemptible_methods,
            proofs: Default::default(),
            generics: generics::Generics::new(&journal),
            marker_roots: None,
            callback_environments: Default::default(),
            bound_obligations: ObservedMap::new("resolution.bound_obligations", &journal),
            bound_obligation_scope: None,
            marker_contracts: ObservedMap::new("resolution.marker_contracts", &journal),
            marker_contract_proven: ObservedSet::new("resolution.marker_contract_proven", &journal),
            resolution,
            signature_metadata: false,
            body_queries: None,
            prechecks: None,
            declaration_cache: None,
            precheck_state: Default::default(),
            body_query_error: None,
            effect_queries: None,
            declaration_queries: None,
            checked_bodies: Vec::new(),
            reused_bodies: Vec::new(),
            lambdas: Default::default(),
            #[cfg(test)]
            inline_lambda_rechecks: 0,
            symbols,
            local: body::BodyState::default(),
            errors: Vec::new(),
            error_generation: 0,
            enum_variant_resolutions: Default::default(),
            pattern_resolutions: Default::default(),
            arm_leaves: HashMap::new(),
            expr_types: Default::default(),
            prechecked_array_args: Default::default(),
            reference_arg_modes: Default::default(),
            shared_array_spawns: Default::default(),
            array_loan_provenance: Default::default(),
            normalized_types: HashMap::new(),
            signatures: Default::default(),
            static_call_classes: Default::default(),
            builtin_calls: Default::default(),
            lambda_captures: Default::default(),
            reported_class_cycles: ObservedSet::new("resolution.reported_class_cycles", &journal),
            invalid_type_names: std::rc::Rc::new(std::cell::RefCell::new(ObservedSet::new(
                "resolution.invalid_type_names",
                &journal,
            ))),
            import_type_hints: Default::default(),
            fully_qualified_collection_types: ObservedSet::new(
                "resolution.fully_qualified_collection_types",
                &journal,
            ),
            missing_collection_imports_reported: ObservedSet::new(
                "resolution.missing_collection_imports_reported",
                &journal,
            ),
            resolved_calls: HashMap::new(),
            static_reads: HashMap::new(),
            unsafe_static_accesses: Vec::new(),
            interaction_transfers: Vec::new(),
            interaction_flow_nodes: HashMap::new(),
            static_sync: HashMap::new(),
            static_markers: Default::default(),
            analysis_calls: Default::default(),
            output_conversions: Default::default(),
            pending_constructor_flow: Vec::new(),
            analysis_symbols: Default::default(),
            member_uses: HashMap::new(),
            capture_call_sites: false,
            source_imports_checked: false,
            template_precheck: false,
            source_contract_region: false,
            task_method_calls: Vec::new(),
            loan_retention: HashMap::new(),
            effect_inputs: Default::default(),
            indirect_lock: Default::default(),
            unindexed_lambdas: Default::default(),
            effect_graph_only: None,
            param_judgment: None,
            unanswered_dispatch: false,
            closed_world: None,
            judged_effects: HashMap::new(),
            judged_locks: HashMap::new(),
            scalar_lock_waits: HashMap::new(),
        }
    }

    /// Name the module whose items this checker is about to check, so its own declarations get
    /// a canonical identity. Call
    /// before `check_module_program`; the entry program leaves it unset.
    pub(crate) fn capture_generic_call_targets(&mut self) {
        self.capture_call_sites = true;
    }

    pub fn set_module_path(&mut self, path: &str) {
        self.module_path = Some(path.to_string());
    }

    pub(crate) fn set_class_module_path(&mut self, path: &str) {
        self.class_module_path = Some(path.to_string());
    }

    /// Enable the Send/Sync async checks. Turned on when targeting multi-worker
    /// execution.
    pub fn set_enforce_send_sync(&mut self, on: bool) {
        self.enforce_send_sync = on;
    }

    /// Supply the whole-program field-write summary before registering any
    /// class, so imported and local `FieldInfo`s agree.
    pub(crate) fn set_field_writes(
        &mut self,
        writes: std::rc::Rc<crate::semantic::field_writes::FieldWrites>,
    ) {
        self.callback_environments = Default::default();
        self.array_evidence = writes.arrays();
        self.field_writes = Some(writes);
    }

    /// This single-body check needs the whole unit: see `unanswered_dispatch`.
    pub(crate) fn has_unanswered_dispatch(&self) -> bool {
        self.unanswered_dispatch
    }

    /// Read other array evidence than the revision's own, such as the evidence
    /// of the source templates.
    pub(crate) fn use_array_evidence(
        &mut self,
        evidence: std::rc::Rc<crate::semantic::array_evidence::ArrayEvidence>,
    ) {
        self.array_evidence = evidence;
    }

    /// Where the bodies of a retained check belong.
    pub(crate) fn array_anchors(
        &self,
    ) -> Option<std::rc::Rc<std::cell::RefCell<crate::semantic::array_evidence::Anchors>>> {
        self.array_evidence.anchors()
    }

    /// Whether an instance field may be written after construction.
    pub(super) fn field_reassigned(&self, field: &FieldDecl) -> bool {
        let value = self
            .field_writes
            .as_ref()
            .is_some_and(|writes| writes.is_reassigned(&field.name, field.span));
        if self.symbols.journal.is_active() {
            self.symbols.journal.read(
                precheck_journal::Key::new(
                    "field_write",
                    Some(
                        crate::compiler_db::syntax::artifact((&field.name, field.span))
                            .expect("field dependency"),
                    ),
                ),
                value.into(),
            );
        }
        value
    }

    /// Seed the non-preemptible methods of imported classes (keyed by receiver
    /// class name -> source module display name and reason) so a cross-module
    /// typed-receiver call to one is flagged E0810. Call before
    /// `check_program`.
    pub fn set_nonpreemptible_module_methods(
        &mut self,
        methods: HashMap<FunctionId, (String, NonpreemptibleReason)>,
    ) {
        self.nonpreemptible_module_methods = methods;
    }

    /// The one name an enum answers to build-wide, given any spelling this unit
    /// can reach it by. Every other type name is its own identity
    /// and passes through: a class or interface is only ever registered by one
    /// unit's checker, while enums are registered by every unit that can see
    /// them and share one back-end table.
    pub(in crate::semantic) fn canonical_type_name(&self, name: &str) -> String {
        match self.symbols.lookup_enum(name) {
            Some(info) => info.name.clone(),
            None => name.to_string(),
        }
    }

    /// Whether this unit may write the enum's members with no enum name in
    /// front of them. A unit spells an enum bare when it declares it or when it
    /// item-imported it; one that only reaches the enum through
    /// `module::Enum` may not, so a module's variants stay invisible to its
    /// importers even though both now agree on the enum's identity.
    ///
    pub(in crate::semantic) fn enum_nameable_bare(&self, identity: &str) -> bool {
        self.symbols.enum_nameable_bare(identity)
    }

    /// Check a name as written in source, before normalization turns an alias
    /// into an identity. Do not apply this to inferred types or hierarchy
    /// lookups: those must be able to use transitive signature metadata.
    pub(super) fn check_source_type_name(&mut self, name: &str, span: Span) -> bool {
        let Some((module, _)) = QualifiedName::new(&name).split_last() else {
            return true;
        };
        if self.signature_metadata
            || crate::module::std_registry::is_std_path(name)
            || self.symbols.lookup_class(name).is_some_and(|class| {
                self.array_abi_files
                    .contains(&class.declaration_span.file_id)
            })
            || !self.signature_only_modules.contains(module)
            || self.source_module_in_scope(module)
        {
            return true;
        }
        self.push(
            Diagnostic::new(
                Severity::Error,
                ErrorCode::E0350,
                format!("cannot name type `{name}`: module `{module}` is not imported"),
            )
            .with_label(Label::primary(
                span,
                "type is outside this file's import scope",
            ))
            .with_help(format!(
                "import `{module}` in this file before naming its types"
            )),
        );
        false
    }

    /// Whether this file can spell `module::Type`. Every file sees the builtin
    /// function modules (`text`, `time`, ...), but those declare no types: a
    /// user module of the same name is in scope only when this file imports it.
    pub(super) fn source_module_in_scope(&self, module: &str) -> bool {
        self.symbols.lookup_module(module).is_some()
            && (!crate::stdlib_schema::is_function_module(module)
                || self.imported_names.contains_key(module))
    }

    pub(super) fn check_source_type_access(&mut self, ty: &Type, span: Span) {
        match ty {
            Type::Named(name) => {
                self.check_source_type_name(name, span);
            }
            Type::Generic(name, args) => {
                self.check_source_type_name(name, span);
                for arg in args {
                    self.check_source_type_access(arg, span);
                }
            }
            Type::Array(element) | Type::FixedArray(element, _) | Type::Reference(element, _) => {
                self.check_source_type_access(element, span)
            }
            Type::Fn(params, ret, _) | Type::Closure(params, ret, _) => {
                for param in params {
                    self.check_source_type_access(param, span);
                }
                self.check_source_type_access(ret, span);
            }
            _ => {}
        }
    }

    pub(super) fn normalize_type(&mut self, ty: &Type, span: Span) -> Type {
        if !self.symbols.interactions_enabled {
            return self.normalize_type_prepared(ty, span);
        }
        let input = self.interaction_storage_type(ty.clone(), false, span);
        let normalized = self.normalize_type_prepared(&input, span);
        self.interaction_storage_type(normalized, false, span)
    }

    pub(super) fn normalize_type_prepared(&mut self, ty: &Type, span: Span) -> Type {
        self.record_signature_type(ty, span);
        if let Type::Generic(name, args) = ty
            && let Some(template) = self.generics.classes.get(name).cloned()
        {
            if let Some(storage) = &template.abi_storage {
                if B::from_name(name) == Some(B::Array) {
                    self.check_collection_type_imported(B::Array.source_name(), span);
                }
                if let Some((module, item)) = self.resolve_fully_qualified_std_item(name, span)
                    && module == "collections"
                {
                    self.record_signature_collection(item);
                }
                if args.len() != template.type_params.len() {
                    self.generic_error(
                        span,
                        "wrong number of type arguments for bundled declaration",
                    );
                    return Self::error_type();
                }
                let normalized: Vec<_> = args
                    .iter()
                    .map(|arg| self.normalize_type_prepared(arg, span))
                    .collect();
                let bindings = template
                    .type_params
                    .iter()
                    .cloned()
                    .zip(normalized)
                    .collect();
                let concrete = crate::semantic::generic_inference::substitute(storage, &bindings);
                self.record_signature_normalized(ty, &concrete);
                return concrete;
            }
            // A bundled method signature resolves in its provider's namespace.
            // A generic class in the importing file can share a collection name.
            if template.span.file_id != span.file_id
                && self.array_abi_files.contains(&span.file_id)
                && stdlib_schema::type_item("collections", name).is_some()
            {
                let args = args
                    .iter()
                    .map(|arg| self.normalize_type_prepared(arg, span))
                    .collect();
                let concrete = self.normalize_std_type_item(name, "collections", name, args, span);
                self.record_signature_normalized(ty, &concrete);
                return concrete;
            }
        }
        if let Type::Generic(name, args) = ty
            && !self.generics.method_params.is_empty()
            && self.generics.classes.contains_key(name)
            && args
                .iter()
                .any(|arg| generic_methods::mentions_params(arg, &self.generics.method_params))
        {
            // A generic method's signature: the class is instantiated per call.
            let args = args
                .iter()
                .map(|arg| self.normalize_type_prepared(arg, span))
                .collect();
            return Type::Generic(name.clone(), args);
        }
        if let Type::Generic(name, args) = ty
            && let Some(concrete) = self.instantiate_class_prepared(name, args, span)
        {
            self.record_signature_normalized(ty, &concrete);
            return concrete;
        }
        if let Type::Named(name) = ty
            && self.generics.classes.contains_key(name)
        {
            self.generic_error_with_code(
                ErrorCode::E1001,
                span,
                format!("generic class `{name}` requires explicit type arguments"),
            );
            return Self::error_type();
        }

        // Declaration parameters shadow module types, including enum names
        // predeclared before registration. Preserve them for substitution.
        if let Type::Named(name) = ty
            && self.local.declared_type_params.contains(name)
        {
            return ty.clone();
        }
        if let Type::Named(name) | Type::Generic(name, _) = ty
            && !self.check_source_type_name(name, span)
        {
            return Type::Void;
        }
        let normalized = self.normalize_type_inner(ty, span);
        // A failed normalization answers `Void` after reporting (a malformed
        // builtin generic); recording that would hand lowering a type the
        // program never wrote. Everything else is the annotation's meaning.
        if normalized != *ty && !(normalized == Type::Void && *ty != Type::Void) {
            self.record_signature_normalized(ty, &normalized);
        }
        normalized
    }

    pub(super) fn normalize_type_inner(&mut self, ty: &Type, span: Span) -> Type {
        // Instantiation aliases preserve the caller's scope until checked HIR
        // and backend signatures resolve the carried nominal declaration.
        if let Type::Named(name) = ty
            && self.generics.nominal_aliases.contains_key(name)
        {
            return ty.clone();
        }
        match ty {
            Type::Reference(element, mutable) => Type::Reference(
                Box::new(self.normalize_type_prepared(element, span)),
                *mutable,
            ),
            Type::FixedArray(element, n) => {
                Type::FixedArray(Box::new(self.normalize_type_prepared(element, span)), *n)
            }
            Type::Array(element) => Type::Array(Box::new(
                self.normalize_type_prepared(element.as_ref(), span),
            )),
            Type::Generic(name, args) => {
                let args = args
                    .iter()
                    .map(|arg| self.normalize_type_prepared(arg, span))
                    .collect::<Vec<_>>();
                if B::from_name(name) == Some(B::Array) {
                    self.check_collection_type_imported(B::Array.source_name(), span);
                    return self.normalize_std_type_item(
                        name,
                        "collections",
                        B::Array.source_name(),
                        args,
                        span,
                    );
                }
                if let Some(item) = self.imported_collection_aliases.get(name).cloned() {
                    return self.normalize_std_type_item(name, "collections", &item, args, span);
                }
                if let Some((module, item)) = self.resolve_fully_qualified_std_item(name, span) {
                    if module == "collections" {
                        self.record_signature_collection(item.clone());
                    }
                    return self.normalize_std_type_item(name, &module, &item, args, span);
                }
                if let Some((module, item)) = self.resolve_imported_std_module_item(name, span) {
                    return self.normalize_std_type_item(name, &module, &item, args, span);
                }
                Type::Generic(
                    if self.generics.nominal_aliases.contains_key(name) {
                        name.clone()
                    } else {
                        self.canonical_type_name(name)
                    },
                    args,
                )
            }
            Type::Named(name) => {
                if self.imported_collection_aliases.contains_key(name) {
                    self.push(
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E1001,
                            if self
                                .imported_collection_aliases
                                .get(name)
                                .is_some_and(|item| item == "Array")
                            {
                                format!(
                                    "cannot infer element type for `{name}`; specify `{name}<T>`"
                                )
                            } else {
                                format!("type `{name}` expects type arguments")
                            },
                        )
                        .with_label(Label::primary(span, "missing type arguments")),
                    );
                    Type::Void
                } else if let Some((module, item)) =
                    self.resolve_fully_qualified_std_item(name, span)
                {
                    self.normalize_std_type_item(name, &module, &item, Vec::new(), span)
                } else if let Some((module, item)) =
                    self.resolve_imported_std_module_item(name, span)
                {
                    self.normalize_std_type_item(name, &module, &item, Vec::new(), span)
                } else {
                    match self.canonical_type_name(name) {
                        canonical if canonical == *name => ty.clone(),
                        canonical => Type::Named(canonical),
                    }
                }
            }
            Type::Fn(params, ret, bound) => Type::Fn(
                params
                    .iter()
                    .map(|param| self.normalize_type_prepared(param, span))
                    .collect(),
                Box::new(self.normalize_type_prepared(ret.as_ref(), span)),
                bound
                    .as_ref()
                    .map(|clause| self.resolve_interaction_clause(clause, &[])),
            ),
            Type::Closure(params, ret, bound) => Type::Closure(
                params
                    .iter()
                    .map(|param| self.normalize_type_prepared(param, span))
                    .collect(),
                Box::new(self.normalize_type_prepared(ret.as_ref(), span)),
                bound
                    .as_ref()
                    .map(|clause| self.resolve_interaction_clause(clause, &[])),
            ),
            Type::I8
            | Type::I16
            | Type::I32
            | Type::U16
            | Type::U32
            | Type::U64
            | Type::Char
            | Type::U8
            | Type::I64
            | Type::F64
            | Type::Bool
            | Type::String
            | Type::Void
            | Type::Never => ty.clone(),
        }
    }

    pub(super) fn normalize_param_types(&mut self, params: &[Param]) -> Vec<Type> {
        params
            .iter()
            .map(|param| self.normalize_type(&param.ty, param.type_span))
            .collect()
    }

    pub(super) fn normalize_param_infos(&mut self, params: &[Param]) -> Vec<ParamInfo> {
        params
            .iter()
            .map(|param| ParamInfo {
                ty: self.normalize_type(&param.ty, param.type_span),
                mode: param.mode.clone(),
                sending: param.sending,
                span: param.span,
                type_span: param.type_span,
            })
            .collect()
    }

    pub(super) fn normalize_std_type_item(
        &mut self,
        source_name: &str,
        module: &str,
        item: &str,
        args: Vec<Type>,
        span: Span,
    ) -> Type {
        let Some((expected, builtin_name)) = stdlib_schema::type_item(module, item) else {
            return Type::Generic(source_name.to_string(), args);
        };
        if args.len() != expected {
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    if args.is_empty() {
                        ErrorCode::E1001
                    } else {
                        ErrorCode::E0201
                    },
                    format!(
                        "`{source_name}` expects {expected} type argument{}, got {}",
                        if expected == 1 { "" } else { "s" },
                        args.len()
                    ),
                )
                .with_label(Label::primary(span, "wrong number of type arguments")),
            );
            // Do not manufacture a malformed builtin generic and let later
            // phases index missing arguments. The diagnostic above owns this
            // expression; Void is the compiler's established fail-safe type.
            return Type::Void;
        }

        if expected == 0 {
            Type::Named(builtin_name.to_string())
        } else if B::from_name(builtin_name) == Some(B::Array) {
            Type::Array(Box::new(
                args.into_iter().next().expect("validated Array arity"),
            ))
        } else {
            Type::Generic(builtin_name.to_string(), args)
        }
    }

    /// The source class owning one array storage type. The bundled module is
    /// registered before the modules its instantiations name, so those
    /// entries keep their canonical spelling instead of a declaration key.
    pub(in crate::semantic) fn array_class(&self, storage: &Type) -> Option<&String> {
        self.array_classes
            .get(&self.declaration_type_key(storage))
            .or_else(|| self.array_classes.get(storage))
    }

    /// Fixed arrays use the dynamic Array declaration for source methods.
    pub(super) fn array_storage_method_class(&self, receiver: &Type) -> Option<&String> {
        match receiver {
            Type::FixedArray(elem, _) => self
                .array_classes
                .get(&Type::Array(Box::new(self.declaration_type_key(elem))))
                .or_else(|| self.array_classes.get(&Type::Array(elem.clone()))),
            Type::Array(_) => self.array_class(receiver),
            _ => None,
        }
    }

    /// Shared generic signatures use nominal aliases. Key storage dispatch by
    /// declaration identity so inferred local spellings and imported aliases agree.
    pub(in crate::semantic) fn declaration_type_key(&self, storage: &Type) -> Type {
        storage.map_names(|name| self.declaration_name_key(name))
    }

    /// One type name's declaration identity, the same in every unit and spelling.
    pub(in crate::semantic) fn declaration_name_key(&self, name: &str) -> String {
        let identity = self
            .symbols
            .lookup_class(name)
            .map(|info| (&info.name, info.declaration_span))
            .or_else(|| {
                self.symbols
                    .lookup_enum(name)
                    .map(|info| (&info.name, info.declaration_span))
            })
            .or_else(|| {
                self.symbols
                    .lookup_interface(name)
                    .map(|info| (&info.name, info.declaration_span))
            });
        identity.map_or_else(
            || name.to_owned(),
            |(identity, span)| {
                // Specializations share a declaration span but remain distinct.
                let specialization = crate::semantic::ids::specialization_name(identity);
                format!(
                    "$declaration${}:{}:{specialization}",
                    span.file_id.0, span.start
                )
            },
        )
    }

    /// A concrete signature can already be present through the instance
    /// table. Storage normalization and ABI access still come from the
    /// declaring class, never from the spelling of a receiver.
    pub(crate) fn register_receiver_storage(
        &mut self,
        class: &ClassDecl,
        registered_name: &str,
        module_prefix: Option<&str>,
    ) {
        if let Some(storage) = &class.abi_storage {
            let storage = self.normalize_decl_type(storage, class.span, module_prefix);
            let key = self.declaration_type_key(&storage);
            self.array_classes.insert(key, registered_name.to_owned());
            self.array_abi_files.insert(class.span.file_id);
            self.normalized_types
                .insert(Type::Named(registered_name.to_owned()), storage);
        }
    }

    pub(super) fn class_info_from_decl(
        &mut self,
        class: &ClassDecl,
        registered_name: &str,
        module_prefix: Option<&str>,
        isolation: Option<&precheck::ClassIsolation>,
    ) -> ClassInfo {
        self.register_receiver_storage(class, registered_name, module_prefix);
        let mut fields = HashMap::new();
        let mut methods = HashMap::new();
        let mut static_props = HashMap::new();
        let mut instance_field_order: Vec<(String, Type)> = Vec::new();

        for (decl_index, field) in class.fields.iter().enumerate() {
            let ty = self.normalize_decl_type(&field.ty, field.span, module_prefix);
            if field.is_static() {
                // Static properties live in global storage, not instance layout.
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
                        reassigned: self.field_reassigned(field),
                    },
                );
            }
        }
        let constructor = class.constructors.first().map(|ctor| {
            let params = ctor
                .params
                .iter()
                .map(|p| self.normalize_decl_type(&p.ty, p.type_span, module_prefix))
                .collect();
            crate::semantic::symbols::ConstructorInfo {
                isolated_body: isolation
                    .and_then(|i| i.constructor)
                    .unwrap_or_else(|| transfer_ownership::isolated_body(&ctor.body))
                    && ctor
                        .params
                        .iter()
                        .all(|p| !matches!(p.mode, ParamMode::Reference { .. })),
                param_infos: self.normalize_decl_param_infos(&ctor.params, module_prefix),
                params,
                public: ctor.public(),
                protected: ctor.protected(),
                declaration_span: ctor.span,
            }
        });
        for (index, method) in class.methods.iter().enumerate() {
            let outer_metadata = self.signature_metadata;
            self.signature_metadata |= method.is_interface_default;
            let outer_params = (!method.type_params.is_empty())
                .then(|| self.enter_method_type_params(&method.type_params));
            let params = method
                .params
                .iter()
                .map(|param| self.normalize_decl_type(&param.ty, param.type_span, module_prefix))
                .collect();
            methods.insert(
                method.name.clone(),
                MethodInfo {
                    receiver_mutable: method.receiver_mutable,
                    isolated_body: isolation.map_or_else(
                        || transfer_ownership::isolated_body(&method.body),
                        |i| i.methods[index],
                    ),
                    effect_contracts: self
                        .resolve_interaction_contracts(&method.effect_contracts, &method.params),
                    array_body_optimization: method.array_body_optimization,
                    param_infos: self.normalize_decl_param_infos(&method.params, module_prefix),
                    params,

                    is_static: method.is_static(),
                    return_type: self.normalize_decl_type(
                        &method.return_type,
                        method.span,
                        module_prefix,
                    ),
                    public: method.public(),
                    protected: method.protected(),
                    is_open: method.is_open(),
                    is_override: method.is_override(),
                    declaration_span: method.span,
                    type_params: method.type_params.clone(),
                    bounds: if method.bounds.is_empty() || module_prefix.is_some() {
                        crate::semantic::symbols::qualify_bounds(
                            &method.bounds,
                            &method.type_params,
                            &|ty| qualify_type_for_module(ty, module_prefix),
                        )
                    } else {
                        self.normalize_bounds(&method.bounds)
                    },
                },
            );
            if let Some(outer) = outer_params {
                self.leave_method_type_params(outer);
            }
            self.signature_metadata = outer_metadata;
        }

        ClassInfo {
            name: registered_name.to_string(),
            public: class.public(),
            is_open: class.is_open(),
            base_class: class
                .base_class
                .as_ref()
                .map(|base| qualified_type_path_name(base, module_prefix)),
            implements: class
                .implements
                .iter()
                .enumerate()
                .map(|(index, iface)| {
                    if index < class.source_implements_len {
                        self.normalize_decl_type(iface, class.span, module_prefix)
                    } else {
                        // Inherited contracts already name declarations in the
                        // dependency closure, not source imports of this file.
                        qualify_type_for_module(iface, module_prefix)
                            .map_names(|name| self.canonical_type_name(name))
                    }
                })
                .collect(),
            declaration_span: class.span,
            fields,
            methods,
            static_props,
            instance_field_order,
            constructor,
            bounds: Vec::new(),
        }
    }

    pub(super) fn normalize_decl_type(
        &mut self,
        ty: &Type,
        span: Span,
        module_prefix: Option<&str>,
    ) -> Type {
        if module_prefix.is_some() {
            qualify_type_for_module(ty, module_prefix)
        } else {
            self.normalize_type(ty, span)
        }
    }

    pub(super) fn normalize_decl_param_infos(
        &mut self,
        params: &[Param],
        module_prefix: Option<&str>,
    ) -> Vec<ParamInfo> {
        params
            .iter()
            .map(|param| ParamInfo {
                ty: self.normalize_decl_type(&param.ty, param.type_span, module_prefix),
                mode: param.mode.clone(),
                sending: param.sending,
                span: param.span,
                type_span: param.type_span,
            })
            .collect()
    }

    pub(super) fn base_class_requiring_initialization(&self, base_name: &str) -> Option<ClassInfo> {
        let mut current = Some(base_name.to_string());
        let mut seen = HashSet::new();
        while let Some(name) = current {
            if !seen.insert(name.clone()) {
                return None;
            }
            let class = self.symbols.lookup_class(&name)?;
            if class.constructor.is_some() || !class.instance_field_order.is_empty() {
                return Some(class.clone());
            }
            current = class.base_class.clone();
        }
        None
    }

    /// No memberwise signature exists when an ancestor declares `init`: an
    /// intermediate subclass must supply its own initializer (E0848).
    pub(super) fn implicit_constructor_field_infos(
        &self,
        class_name: &str,
    ) -> Option<Vec<(String, String, FieldInfo)>> {
        let mut chain = Vec::new();
        let mut current = Some(class_name.to_string());
        let mut seen = HashSet::new();
        while let Some(name) = current {
            if !seen.insert(name.clone()) {
                break;
            }
            let Some(class) = self.symbols.lookup_class(&name) else {
                break;
            };
            #[cfg(test)]
            subclass_constructor_tests::FIELD_CHAIN_VISITS.with(|n| n.set(n.get() + 1));
            if class.constructor.is_some() {
                return None;
            }
            let class_fields = class
                .instance_field_order
                .iter()
                .filter_map(|(field_name, _)| {
                    class
                        .fields
                        .get(field_name)
                        .cloned()
                        .map(|field| (field_name.clone(), field))
                })
                .collect::<Vec<_>>();
            // Keep the lookup owner, as lookup_field_in_hierarchy does: module
            // bodies bind their receiver under a local alias, while ClassInfo::name
            // can be qualified. Visibility compares against that receiver key.
            chain.push((name, class_fields));
            current = class.base_class.clone();
        }

        let mut fields = Vec::new();
        let mut names = HashSet::new();
        for (owner, class_fields) in chain.into_iter().rev() {
            for (name, field) in class_fields {
                if names.insert(name.clone()) {
                    fields.push((owner.clone(), name, field));
                }
            }
        }
        Some(fields)
    }

    /// Element type `T` of a `Channel<T>` used in a select case, or `Void` with a
    /// diagnostic if the operand is not a channel.
    pub(super) fn select_channel_elem<'a>(
        &mut self,
        ch_ty: &'a Type,
        span: Span,
    ) -> std::borrow::Cow<'a, Type> {
        use std::borrow::Cow;
        match channel_element_type(ch_ty) {
            Some(t) => Cow::Borrowed(t),
            None if Self::contains_error_type(ch_ty) => Cow::Owned(Self::error_type()),
            None => {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0201,
                        format!(
                            "select case requires a `Channel<T>`, found `{}`",
                            self.diagnostic_type_name(ch_ty)
                        ),
                    )
                    .with_label(Label::primary(span, "not a channel")),
                );
                Cow::Owned(Self::error_type())
            }
        }
    }

    pub(super) fn reference_place_info(
        &mut self,
        expr: &Expr,
        arg_span: Span,
        checked: bool,
    ) -> Option<ReferencePlaceInfo> {
        match expr {
            Expr {
                kind: ExprKind::Var { name },
                ..
            } => {
                self.record_binding_use(name, expr.span(), "reference-argument");
                let Some(var_info) = self.symbols.lookup_var(name).cloned() else {
                    if !checked {
                        self.check_expr(expr);
                    }
                    return None;
                };
                // Place checking bypasses check_expr, but the argument still
                // needs its authoritative type when lowered as a reference.
                self.expr_types.insert(expr.id(), var_info.ty.clone());
                self.record_array_access(expr, &var_info.ty);
                Some(ReferencePlaceInfo {
                    name: name.clone(),
                    ty: var_info.ty,
                    mutable: var_info.mutable,
                    is_param: var_info.is_param,
                    declaration_span: var_info.declaration_span,
                    immutable_reason: None,
                })
            }
            Expr {
                kind:
                    ExprKind::FieldAccess {
                        object: obj,
                        field: field_name,
                    },
                span,
                ..
            } => {
                let obj_ty = if checked && let Some(ty) = self.expr_types.get(&obj.id()) {
                    ty.clone()
                } else {
                    self.check_expr(obj)
                };
                let field_ty = self.resolve_field(&obj_ty, field_name, *span, true, "read");
                // Reference arguments check places directly, bypassing
                // check_expr's type recording. Lowering still needs the
                // resolved field type, including imported specializations.
                self.expr_types.insert(expr.id(), field_ty.clone());
                if matches!(field_ty, Type::Void) {
                    return None;
                }
                // `PanicInfo` is runtime-owned panic metadata: direct assignment
                // is already rejected, and `&mut info.line` must not be a way
                // around that.
                let panic_info_field = obj_ty == Type::Named("PanicInfo".to_string());
                Some(ReferencePlaceInfo {
                    name: reference_place_key(expr).unwrap_or_else(|| field_name.clone()),
                    ty: field_ty,
                    mutable: !panic_info_field,
                    is_param: false,
                    declaration_span: *span,
                    immutable_reason: panic_info_field
                        .then_some("fields of `PanicInfo` are read-only"),
                })
            }
            Expr {
                kind: ExprKind::Index { array, index },
                span,
                ..
            } => {
                let elem_ty = if checked {
                    self.expr_types[&expr.id()].clone()
                } else {
                    self.check_index(array, index, *span)
                };
                if matches!(elem_ty, Type::Void) {
                    return None;
                }
                self.expr_types.insert(expr.id(), elem_ty.clone());
                Some(ReferencePlaceInfo {
                    name: reference_place_key(expr).unwrap_or_else(|| "array element".to_string()),
                    ty: elem_ty,
                    mutable: true,
                    is_param: false,
                    declaration_span: *span,
                    immutable_reason: None,
                })
            }
            _ => {
                if !checked {
                    self.check_expr(expr);
                }
                let mut diagnostic = Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E1704,
                    "cannot pass non-place expression by reference",
                )
                .with_label(Label::primary(arg_span, "not an assignable place"));

                if matches!(
                    expr,
                    Expr {
                        kind: ExprKind::Call { .. },
                        ..
                    }
                ) {
                    diagnostic = diagnostic.with_help("function call results are temporaries");
                }

                self.push(diagnostic);
                None
            }
        }
    }

    pub(super) fn push_mut_reference_alias_diagnostic(
        &mut self,
        name: &str,
        current_span: Span,
        previous_span: Span,
        previous_label: &'static str,
    ) {
        self.push(
            Diagnostic::new(
                Severity::Error,
                ErrorCode::E1706,
                format!(
                    "cannot pass `{}` while it aliases a mutable reference",
                    name
                ),
            )
            .with_label(Label::primary(
                current_span,
                "same place aliases a mutable reference argument",
            ))
            .with_label(Label::secondary(previous_span, previous_label))
            .with_help("pass distinct mutable locals or split the call into separate steps"),
        );
    }

    pub(super) fn lookup_field_in_hierarchy(
        &self,
        class_name: &str,
        field_name: &str,
    ) -> Option<(String, FieldInfo)> {
        let mut current = Some(class_name.to_string());
        let mut seen = HashSet::new();
        while let Some(name) = current {
            if !seen.insert(name.clone()) {
                return None;
            }
            let class = self.symbols.lookup_class(&name)?;
            if let Some(field) = class.fields.get(field_name) {
                return Some((name, field.clone()));
            }
            current = class.base_class.clone();
        }
        None
    }

    pub(super) fn lookup_method_in_hierarchy(
        &self,
        class_name: &str,
        method_name: &str,
    ) -> Option<(String, MethodInfo)> {
        let owner = self.resolved_method_class(class_name, method_name)?;
        let method = self
            .symbols
            .lookup_class(&owner)?
            .methods
            .get(method_name)?;
        Some((owner, method.clone()))
    }

    pub(super) fn lookup_method_in_ancestors(
        &self,
        base_class_name: &str,
        method_name: &str,
    ) -> Option<(String, MethodInfo)> {
        self.lookup_method_in_hierarchy(base_class_name, method_name)
    }

    pub(super) fn lookup_static_prop_in_hierarchy(
        &self,
        class_name: &str,
        prop_name: &str,
    ) -> Option<(String, StaticPropInfo)> {
        let mut current = Some(class_name.to_string());
        let mut seen = HashSet::new();
        while let Some(name) = current {
            if !seen.insert(name.clone()) {
                return None;
            }
            let class = self.symbols.lookup_class(&name)?;
            if let Some(prop) = class.static_props.get(prop_name) {
                return Some((name, prop.clone()));
            }
            current = class.base_class.clone();
        }
        None
    }

    pub(super) fn member_names_in_hierarchy(
        &self,
        class_name: &str,
        fields: bool,
        statics: bool,
    ) -> Vec<String> {
        let mut names = Vec::new();
        let mut current = Some(class_name.to_string());
        let mut seen = HashSet::new();
        while let Some(name) = current {
            if !seen.insert(name.clone()) {
                break;
            }
            let Some(class) = self.symbols.lookup_class(&name) else {
                break;
            };
            let private_access = self.can_access_private_member(&name);
            let protected_access = self.can_access_protected_member(&name);
            // Error-only traversal: cap hierarchy depth and inspected entries,
            // including inaccessible members, independently of emitted names.
            if fields && statics {
                names.extend(
                    class
                        .static_props
                        .iter()
                        .take(256)
                        .filter(|(n, f)| {
                            n.len() <= 128
                                && (f.public || private_access || (f.protected && protected_access))
                        })
                        .take(256 - names.len())
                        .map(|(n, _)| n.clone()),
                );
            } else if fields {
                names.extend(
                    class
                        .fields
                        .iter()
                        .take(256)
                        .filter(|(n, f)| {
                            n.len() <= 128
                                && (f.public || private_access || (f.protected && protected_access))
                        })
                        .take(256 - names.len())
                        .map(|(n, _)| n.clone()),
                );
            } else {
                names.extend(
                    class
                        .methods
                        .iter()
                        .take(256)
                        .filter(|(n, m)| {
                            n.len() <= 128
                                // Constructors require `new`, unlike fields named `init`.
                                && n.as_str() != "init"
                                && m.is_static == statics
                                && (m.public || private_access || (m.protected && protected_access))
                        })
                        .take(256 - names.len())
                        .map(|(n, _)| n.clone()),
                );
            }
            if names.len() >= 256 || seen.len() >= 64 {
                break;
            }
            current = class.base_class.clone();
        }
        names
    }

    pub(super) fn unify_ternary_types(&self, then_ty: &Type, else_ty: &Type) -> Option<Type> {
        if Self::contains_error_type(then_ty) || Self::contains_error_type(else_ty) {
            return Some(Self::error_type());
        }
        if then_ty == else_ty {
            return Some(then_ty.clone());
        }

        if let Some(joined) = self.join_interaction_types(then_ty, else_ty) {
            return Some(joined);
        }
        if let Some(merged) = self.merge_inferred_enum_types(then_ty, else_ty) {
            return Some(merged);
        }
        match (then_ty, else_ty) {
            _ if check_lambda_match::array_placeholder_matches(then_ty, else_ty) => {
                Some(else_ty.clone())
            }
            _ if self.types_compatible(then_ty, else_ty) => Some(then_ty.clone()),
            _ if self.types_compatible(else_ty, then_ty) => Some(else_ty.clone()),
            _ => self.join_interaction_types(then_ty, else_ty),
        }
    }

    /// Two values of distinct types that both convert to the type their
    /// expression flows into (return type, `let` annotation, argument) take
    /// that type, e.g. two classes implementing one interface.
    pub(super) fn unify_to_expected(
        &self,
        expected: Option<&Type>,
        a: &Type,
        b: &Type,
    ) -> Option<Type> {
        let expected = expected?;
        #[cfg(test)]
        UNIFY_TO_EXPECTED_CALLS.with(|count| count.set(count.get() + 1));
        (self.types_compatible(expected, a) && self.types_compatible(expected, b))
            .then(|| expected.clone())
    }

    /// Help for a `match`/ternary whose values have incompatible types and no
    /// expected type: name a base class or interface of `a` that `b` also
    /// converts to, when one exists. Diagnostic path only.
    pub(super) fn common_supertype_help(&self, a: &Type, b: &Type) -> String {
        let mut current = match a {
            Type::Named(name) => Some(name.clone()),
            _ => None,
        };
        let mut seen = HashSet::new();
        let mut common = None;
        while let Some(name) = current.take() {
            if !seen.insert(name.clone()) {
                break;
            }
            let Some(info) = self.symbols.lookup_class(&name) else {
                break;
            };
            let base = info.base_class.clone().map(Type::Named);
            common = info
                .implements
                .iter()
                .chain(base.iter())
                .find(|candidate| self.types_compatible(candidate, b))
                .cloned();
            if common.is_some() {
                break;
            }
            current = info.base_class.clone();
        }
        match common {
            Some(ty) => {
                let ty = self.diagnostic_type_name(&ty);
                format!(
                    "both values convert to `{ty}`; give the expression that type, e.g. `let value: {ty} = ...;` or a `-> {ty}` return type"
                )
            }
            None => "every value must have one type; annotate the destination (`let value: T = ...;`) with a type all values convert to".to_string(),
        }
    }

    pub(super) fn merge_inferred_enum_types(&self, left: &Type, right: &Type) -> Option<Type> {
        if !self.generic_partially_matches(left, right) {
            return None;
        }
        let (Type::Generic(name, args), Type::Generic(_, other)) = (left, right) else {
            return None;
        };
        Some(Type::Generic(
            name.clone(),
            args.iter()
                .zip(other)
                .map(|(a, b)| {
                    if *a == Type::Void {
                        b.clone()
                    } else {
                        self.join_interaction_types(a, b)
                            .unwrap_or_else(|| a.clone())
                    }
                })
                .collect(),
        ))
    }

    // Recovery-only nominal marker: cannot be spelled by source syntax and never
    // reaches lowering, since its creation requires an error diagnostic.
    pub(super) fn error_type() -> Type {
        Type::Named("\0diagnostic-error".into())
    }
    pub(super) fn is_error_type(ty: &Type) -> bool {
        matches!(ty, Type::Named(name) if Self::is_error_name(name))
    }
    /// Diagnostic consumers cannot use a partially recovered compound type either.
    /// Keep this separate from structural compatibility: a valid sibling type
    /// must still be checked when only one component is erroneous.
    pub(super) fn contains_error_type(ty: &Type) -> bool {
        let mut current = ty;
        let mut pending: Vec<&[Type]> = Vec::new();
        loop {
            let ty = current;
            #[cfg(test)]
            RECOVERY_TYPE_VISITS.with(|visits| visits.set(visits.get() + 1));
            match ty {
                Type::Named(name) if Self::is_error_name(name) => return true,
                Type::Array(element)
                | Type::FixedArray(element, _)
                | Type::Reference(element, _) => {
                    current = element;
                    continue;
                }
                Type::Generic(name, args) => {
                    if Self::is_error_name(name) {
                        return true;
                    }
                    pending.push(args);
                }
                Type::Fn(params, result, _) | Type::Closure(params, result, _) => {
                    pending.push(std::slice::from_ref(result.as_ref()));
                    pending.push(params);
                }
                _ => {}
            }
            loop {
                let Some(siblings) = pending.last_mut() else {
                    return false;
                };
                if let Some((next, rest)) = siblings.split_first() {
                    current = next;
                    *siblings = rest;
                    break;
                }
                pending.pop();
            }
        }
    }

    pub(super) fn is_error_name(name: &str) -> bool {
        name == "\0diagnostic-error"
    }

    pub(super) fn unknown_type_help(&self, name: &str) -> String {
        let value = self.unknown_type_help_value(name);
        if self.symbols.journal.is_active() {
            self.symbols.journal.read(
                precheck_journal::Key::new("type_help", Some(name.into())),
                value.clone().into(),
            );
        }
        value
    }
    pub(super) fn unknown_type_help_value(&self, name: &str) -> String {
        let hints = self.import_type_hints.get_or_init(|| {
            let mut hints: HashMap<String, Vec<String>> = HashMap::new();
            for (name, public) in self
                .symbols
                .classes
                .values()
                .map(|v| (&v.name, v.public))
                .chain(self.symbols.enums.values().map(|v| (&v.name, v.public)))
                .chain(
                    self.symbols
                        .interfaces
                        .values()
                        .map(|v| (&v.name, v.public)),
                )
            {
                if public && let Some((_, short)) = QualifiedName::new(&name).split_last() {
                    let names = hints.entry(short.to_owned()).or_default();
                    names.push(name.clone());
                    names.sort_unstable();
                    names.dedup();
                    names.truncate(5);
                }
            }
            hints
        });
        if let Some(names) = hints.get(name) {
            return format!(
                "import the type: {}",
                names
                    .iter()
                    .take(5)
                    .map(|n| format!("`import {n};`"))
                    .collect::<Vec<_>>()
                    .join(" or ")
            );
        }
        // A fixed built-in vocabulary keeps typo recovery independent of the
        // number of declarations; exact missing-import hints above take priority.
        let builtins = [
            B::Array.source_name(),
            B::Map.source_name(),
            "FrozenArray",
            "Channel",
            "String",
            B::Option.source_name(),
            B::Result.source_name(),
            "Task",
        ];
        if let Some(suggestion) = suggest_similar_name(
            name,
            builtins.iter().filter(|candidate| **candidate != name),
        ) {
            return format!("did you mean `{suggestion}`?");
        }
        "define a class, enum, or interface with this name, or check the spelling".into()
    }

    pub(super) fn validate_type(&mut self, ty: &Type, span: Span) {
        match ty {
            Type::Reference(element, _) => self.validate_type(element, span),
            // Recovery and partial-inference markers are compiler-owned, not source names.
            ty if Self::is_error_type(ty)
                || crate::semantic::generic_inference::is_enum_hole(ty) => {}
            Type::FixedArray(element, _) => self.validate_type(element, span),
            Type::Array(element) => self.validate_type(element, span),
            Type::Generic(name, args) => {
                if builtin_types::is(ty, B::Map) {
                    self.check_collection_type_imported(B::Map.source_name(), span);
                }
                self.reject_bound_only_value_type(name, span);
                self.check_type_argument_count(name, args.len(), span);
                self.check_declared_type_bounds(name, args, span);
                // A private generic is as private as a private plain type:
                // `m::Hidden<i64>` answers to the same rule as `m::Hidden`.
                self.check_type_visibility(name, span);
                for arg in args {
                    self.validate_type(arg, span);
                }
            }
            Type::Fn(params, ret, _) | Type::Closure(params, ret, _) => {
                for param in params {
                    self.validate_type(param, span);
                }
                self.validate_type(ret, span);
            }
            Type::I8
            | Type::I16
            | Type::I32
            | Type::U16
            | Type::U32
            | Type::U64
            | Type::Char
            | Type::U8
            | Type::I64
            | Type::F64
            | Type::Bool
            | Type::String
            | Type::Void
            | Type::Never => {}
            Type::Named(name)
                if matches!(
                    B::from_name(name),
                    Some(
                        B::AtomicI64
                            | B::AtomicBool
                            | B::CancellationToken
                            | B::TaskScope
                            | B::Cancelled
                    )
                ) || matches!(name.as_str(), "TcpListener" | "TcpStream") =>
            {
                // Compiler-known runtime primitives. TCP handles are opaque,
                // GC-managed objects constructed only by `std::net`.
            }
            // A type parameter of the declaration under validation: `T` in
            // `enum Wrap<T> { Val(T) }` is bound by the declaration itself.
            Type::Named(name) if self.local.declared_type_params.contains(name) => {}
            Type::Named(name) => {
                // A named type must resolve to a known class or enum (including
                // module-qualified ones like `geometry::Point`, which are
                // registered under that key). Reject unknown names and module
                // names used as a type.
                if self.symbols.lookup_class(name).is_none()
                    && self.symbols.lookup_enum(name).is_none()
                    && self.symbols.lookup_interface(name).is_none()
                {
                    self.invalid_type_names.borrow_mut().insert(name.clone());
                    let diag = if self.symbols.lookup_module(name).is_some() {
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E0835,
                            format!("`{name}` is a module, not a type"),
                        )
                        .with_label(Label::primary(span, "module used as a type"))
                        .with_help(format!(
                            "a module is a namespace; import a type from it or write `{name}::TypeName`"
                        ))
                    } else if let Some(arguments) = missing_builtin_type_arguments(name) {
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E1001,
                            format!("type `{name}` requires type arguments"),
                        )
                        .with_label(Label::primary(span, "missing type arguments"))
                        .with_help(format!("write `{name}<{arguments}>` with concrete types"))
                    } else {
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E0350,
                            format!("cannot find type `{name}`"),
                        )
                        .with_label(Label::primary(span, "not a known type"))
                        .with_help(self.unknown_type_help(name))
                    };
                    self.push(diag);
                }
                self.reject_bound_only_value_type(name, span);
                // A generic enum or interface is a type family, not a type: the
                // bare name supplies no type arguments, so nothing downstream can
                // instantiate it.
                self.check_type_argument_count(name, 0, span);
                self.check_type_visibility(name, span);
            }
        }
    }

    /// E0836 for a value use of a bound-only interface: one with a generic
    /// method has no vtable, so it is usable only as a generic bound, in
    /// `implements` and in `extends`, whose heads never reach here.
    pub(super) fn reject_bound_only_value_type(&mut self, name: &str, span: Span) {
        let Some((method, method_span)) = self.bound_only_method(name) else {
            return;
        };
        let shown = QualifiedName::new(name).last_segment().to_string();
        self.push(
            Diagnostic::new(
                Severity::Error,
                ErrorCode::E0836,
                format!(
                    "interface `{shown}` has method `{method}` with its own type parameters and can be used only as a generic bound"
                ),
            )
            .with_label(Label::primary(span, "used as a value type"))
            .with_label(Label::secondary(method_span, "method with type parameters declared here"))
            .with_help(format!(
                "write `fn f<M: {shown}>(x: M)` or `class C<M: {shown}>`"
            )),
        );
    }

    pub(super) fn enter_type_parameters(
        &mut self,
        params: body::DeclaredTypeParams,
    ) -> body::DeclaredTypeParams {
        std::mem::replace(&mut self.local.declared_type_params, params)
    }

    /// Check a written type's type-argument count against the declaration
    /// its head names. Only declarations the symbol table owns
    /// are judged here; a compiler-known generic (`Map<K, V>`, `Task<T>`,
    /// `Mutex<T>`, ...) is not a symbol, and the std ones already have their
    /// arity checked when the spelling is normalized.
    ///
    /// Silently accepting a wrong count is what let `Option`, `Option<i64, i64>`
    /// and `Foo<i64>` reach codegen: the checker treated the first as an
    /// uninstantiated `Type::Named` (so `Some(..)` failed to resolve against it)
    /// and handed the others to the walker, which rejected them as an ICE.
    pub(super) fn check_type_argument_count(&mut self, name: &str, given: usize, span: Span) {
        if B::from_name(name) == Some(B::LocalTask) && given != 1 {
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0201,
                    "LocalTask requires exactly one result type argument",
                )
                .with_label(Label::primary(span, "use LocalTask<T>")),
            );
            return;
        }
        let (kind, params): (&str, Vec<String>) = if let Some(info) = self.symbols.lookup_enum(name)
        {
            ("enum", info.type_params.clone())
        } else if let Some(info) = self.symbols.lookup_interface(name) {
            ("interface", info.type_params.clone())
        } else if self.symbols.lookup_class(name).is_some() {
            ("class", Vec::new())
        } else if given > 0 && !compiler_known_generic_head(name) {
            // `Type::Named` reports its own unknown names; a generic head
            // that resolves to nothing is the same defect one spelling wider.
            self.invalid_type_names.borrow_mut().insert(name.to_owned());
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0350,
                    format!("cannot find type `{name}`"),
                )
                .with_label(Label::primary(span, "not a known type"))
                .with_help(self.unknown_type_help(name)),
            );
            return;
        } else {
            return;
        };
        let expected = params.len();
        if given == expected {
            return;
        }
        let plural = |n: usize| if n == 1 { "" } else { "s" };
        let verb = |n: usize| if n == 1 { "was" } else { "were" };
        let spelled = format!("{name}<{}>", params.join(", "));
        let diag = if expected == 0 {
            Diagnostic::new(
                Severity::Error,
                ErrorCode::E0201,
                format!(
                    "{kind} `{name}` is not generic, but {given} type argument{} {} given",
                    plural(given),
                    verb(given)
                ),
            )
            .with_label(Label::primary(span, "unexpected type arguments"))
            .with_help(format!("write `{name}` without type arguments"))
        } else if given == 0 {
            let example = std::iter::repeat_n("i64", expected)
                .collect::<Vec<_>>()
                .join(", ");
            Diagnostic::new(
                Severity::Error,
                ErrorCode::E1001,
                format!(
                    "{kind} `{name}` expects {expected} type argument{}, but none were given",
                    plural(expected)
                ),
            )
            .with_label(Label::primary(span, "missing type arguments"))
            .with_help(format!(
                "write `{spelled}` with concrete types, e.g. `{name}<{example}>`"
            ))
        } else {
            Diagnostic::new(
                Severity::Error,
                ErrorCode::E0201,
                format!(
                    "{kind} `{name}` expects {expected} type argument{}, but {given} {} given",
                    plural(expected),
                    verb(given)
                ),
            )
            .with_label(Label::primary(span, "wrong number of type arguments"))
            .with_help(format!("write `{spelled}`"))
        };
        self.push(diag);
    }

    /// Diagnose omitted Option/Result constructor parameters at an inference
    /// boundary. Contextual calls and method receivers may still resolve them.
    /// Also retains the binding diagnostic for fieldless user enum constructors.
    pub(super) fn unresolved_generic_enum_diagnostic(
        &self,
        init: &Expr,
        ty: &Type,
        span: Span,
        var: &str,
    ) -> Option<Diagnostic> {
        // A user enum's fieldless constructor supplies no evidence for its
        // parameters. Diagnose the unresolved binding before it reaches LIR.
        if let Expr {
            kind: ExprKind::StaticCall { data: call },
            ..
        } = init
            && call.args.is_empty()
            && call.type_args.is_empty()
            && let Type::Generic(name, args) = ty
            && !matches!(B::from_name(name), Some(B::Option | B::Result))
            && args.contains(&Type::Void)
            && let Some(info) = self.symbols.lookup_enum(name)
            && info
                .variants
                .iter()
                .any(|variant| variant.name == call.method && variant.payload_types.is_empty())
        {
            return Some(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E1001,
                    format!("cannot infer type arguments for `{name}::{}`", call.method),
                )
                .with_label(Label::primary(span, "type annotation required"))
                .with_help(format!("add a concrete type annotation to `{var}`")),
            );
        }
        // Only omitted parameters are holes. An explicitly written `void`, or
        // the inferred payload type of `Some(void_call())`, is a real type.
        let (name, variant) = match init {
            Expr {
                kind: ExprKind::StaticCall { data: call },
                ..
            } if call.type_args.is_empty() => (call.class.as_str(), call.method.as_str()),
            Expr {
                kind: ExprKind::Call { data: call },

                id: _call_id,
                ..
            } if matches!(call.callee.as_str(), "Ok" | "Err")
                && self
                    .enum_variant_resolutions
                    .get(&_call_id.to_owned())
                    .is_some_and(|name| B::from_name(name) == Some(B::Result)) =>
            {
                (B::Result.source_name(), call.callee.as_str())
            }
            _ => return None,
        };
        let Type::Generic(actual_name, args) = ty else {
            return None;
        };
        if actual_name != name {
            return None;
        }
        #[cfg(test)]
        CONSTRUCTOR_INFERENCE_CHECKS.with(|checks| checks.set(checks.get() + 1));
        let var_label = if var == "_" { "x" } else { var };
        let (code, message, label, hint) = match (B::from_name(name), variant, args.as_slice()) {
            (Some(B::Option), "None", [Type::Void]) => (
                ErrorCode::E1001,
                "cannot infer type parameter `T` for `Option::None`".to_string(),
                "type annotation required",
                format!("add a type annotation, e.g. `let {var_label}: Option<i64> = ...;`"),
            ),
            (Some(B::Result), "Ok", [_, Type::Void]) => (
                ErrorCode::E1001,
                "cannot infer error type `E` for `Result::Ok`".to_string(),
                "error type is unknown",
                format!(
                    "add a type annotation, e.g. `let {var_label}: Result<i64, String> = ...;`"
                ),
            ),
            (Some(B::Result), "Err", [Type::Void, _]) => (
                ErrorCode::E1001,
                "cannot infer success type `T` for `Result::Err`".to_string(),
                "success type is unknown",
                format!(
                    "add a type annotation, e.g. `let {var_label}: Result<i64, String> = ...;`"
                ),
            ),
            _ => return None,
        };
        Some(
            Diagnostic::new(Severity::Error, code, message)
                .with_label(Label::primary(span, label))
                .with_help(hint),
        )
    }

    // Exact-type builtin contracts stay exact for valid values. On recovery,
    // compare known components so unrelated sibling mismatches remain visible.
    pub(super) fn recovery_types_compatible(&self, expected: &Type, actual: &Type) -> bool {
        (Self::contains_error_type(expected) || Self::contains_error_type(actual))
            && self.same_type_identity(expected, actual)
    }

    pub(super) fn types_compatible(&self, expected: &Type, actual: &Type) -> bool {
        // A diverging expression produces no value and can flow into any
        // expected type. This is directional: concrete values cannot become Never.
        Self::is_error_type(expected) || Self::is_error_type(actual)
            || *actual == Type::Never || self.same_type_identity(expected, actual)
            // A Void-placeholder generic (e.g. Option<Void> from None) matches any
            // concrete instantiation of the same generic enum.
            || matches!((expected, actual),
                (Type::Generic(en, _), Type::Generic(an, args))
                    if en == an && args.iter().all(|a| *a == Type::Void)
                        && self.symbols.lookup_enum(en).map(|e| !e.type_params.is_empty()).unwrap_or(false))
            // Result::Ok(v) produces Result<T,Void>; Result::Err(e) → Result<Void,E>
            // Accept if the non-Void type parameters match
            || self.generic_partially_matches(expected, actual)
            // An empty array literal `[]` produces `Array<Void>`, an unresolved
            // element type that a concrete `Array<T>` annotation resolves.
            || matches!((expected, actual),
                (Type::Array(e), Type::Array(a)) if **e == Type::Void || **a == Type::Void)
            // `Map::new()` produces `Map<Void, Void>`, resolved by the annotation.
            || (builtin_types::binary_args(expected, B::Map).is_some()
                && builtin_types::binary_args(actual, B::Map)
                    .is_some_and(|(key, value)| *key == Type::Void && *value == Type::Void))
            || self.is_subtype(actual, expected)
            || self.same_interface(expected, actual)
    }

    /// Structural equality through imported declaration aliases. Containers stay
    /// invariant: subtype conversion of an element does not convert its array.
    /// Visit each pair once, without allocating normalized copies of the types.
    /// Whether an implementing method's parameter `actual` accepts every
    /// argument the interface parameter `expected` admits. Types match by
    /// identity, except that a task-local `fn(...)` parameter accepts the
    /// shareable kind an interface requires: the kinds share one runtime
    /// representation, and a callee that assumes less is sound.
    pub(super) fn same_param_contract(&self, expected: &Type, actual: &Type) -> bool {
        if self.symbols.interactions_enabled {
            return self.callable_kinds_widen(expected, actual);
        }
        match (expected, actual) {
            (Type::Fn(ep, er, _), Type::Closure(ap, ar, _)) => {
                ep.len() == ap.len()
                    && ep
                        .iter()
                        .zip(ap)
                        .all(|(e, a)| self.same_type_identity(e, a))
                    && self.same_type_identity(er, ar)
            }
            _ => self.same_type_identity(expected, actual),
        }
    }

    /// Returning a stronger callable guarantee is sound; requiring a stronger
    /// parameter guarantee is not. Reverse only the callable-kind direction,
    /// while keeping all parameter/result component identities exact.
    pub(super) fn same_return_contract(&self, expected: &Type, actual: &Type) -> bool {
        self.same_param_contract(actual, expected)
    }

    pub(super) fn same_type_identity(&self, expected: &Type, actual: &Type) -> bool {
        self.same_type_identity_inner(expected, actual, false)
    }

    pub(super) fn same_storage_identity(&self, expected: &Type, actual: &Type) -> bool {
        self.same_type_identity_inner(expected, actual, true)
    }

    fn same_type_identity_inner(
        &self,
        mut expected: &Type,
        mut actual: &Type,
        storage: bool,
    ) -> bool {
        let name_eq = |a: &str, b: &str| {
            a == b
                || match (self.symbols.lookup_class(a), self.symbols.lookup_class(b)) {
                    // A shared instantiation alias may carry the declaring
                    // module's qualified spelling of a locally named instance.
                    // The instance name encodes its arguments, so one
                    // declaration with one unqualified name is one type.
                    (Some(a), Some(b)) => {
                        a.name == b.name
                            || (a.declaration_span == b.declaration_span
                                && QualifiedName::new(&a.name).last_segment()
                                    == QualifiedName::new(&b.name).last_segment())
                    }
                    _ => false,
                }
                || match (
                    self.symbols.lookup_interface(a),
                    self.symbols.lookup_interface(b),
                ) {
                    (Some(a), Some(b)) => a.name == b.name,
                    _ => false,
                }
                || match (self.symbols.lookup_enum(a), self.symbols.lookup_enum(b)) {
                    (Some(a), Some(b)) => a.name == b.name,
                    _ => false,
                }
        };
        let mut pending: Vec<(&[Type], &[Type])> = Vec::new();
        loop {
            let (a, b) = (expected, actual);
            let declared = |bound: Option<&std::sync::Arc<EffectClause>>| {
                !storage || bound.is_none_or(|b| b.inferred.is_none())
            };
            let a_bound = a.effect_bound().filter(|bound| declared(Some(bound)));
            let b_bound = b.effect_bound().filter(|bound| declared(Some(bound)));
            if a_bound != b_bound {
                return false;
            }
            #[cfg(test)]
            TYPE_IDENTITY_VISITS.with(|visits| visits.set(visits.get() + 1));
            let invalid = |ty: &Type| matches!(ty, Type::Named(n) | Type::Generic(n, _) if self.invalid_type_names.borrow().contains(n));
            match (a, b) {
                _ if invalid(a)
                    || invalid(b)
                    || Self::is_error_type(a)
                    || Self::is_error_type(b) => {}
                (Type::Named(a), Type::Named(b)) if name_eq(a, b) => {}
                (Type::FixedArray(a, n), Type::FixedArray(b, m)) if n == m => {
                    expected = a;
                    actual = b;
                    continue;
                }
                (Type::Reference(a, am), Type::Reference(b, bm)) if am == bm => {
                    expected = a;
                    actual = b;
                    continue;
                }
                (Type::Array(a), Type::Array(b)) => {
                    expected = a;
                    actual = b;
                    continue;
                }
                (Type::Generic(a, aa), Type::Generic(b, ba))
                    if name_eq(a, b) && aa.len() == ba.len() =>
                {
                    pending.push((aa, ba));
                }
                (Type::Fn(aa, ar, _), Type::Fn(ba, br, _))
                | (Type::Closure(aa, ar, _), Type::Closure(ba, br, _))
                    if aa.len() == ba.len() =>
                {
                    pending.push((std::slice::from_ref(ar), std::slice::from_ref(br)));
                    pending.push((aa, ba));
                }
                (Type::I8, Type::I8)
                | (Type::I16, Type::I16)
                | (Type::I32, Type::I32)
                | (Type::U16, Type::U16)
                | (Type::U32, Type::U32)
                | (Type::U64, Type::U64)
                | (Type::Char, Type::Char)
                | (Type::U8, Type::U8)
                | (Type::I64, Type::I64)
                | (Type::F64, Type::F64)
                | (Type::Bool, Type::Bool)
                | (Type::String, Type::String)
                | (Type::Void, Type::Void)
                | (Type::Never, Type::Never) => {}
                // Unlike matching shapes, an unresolved subtree cannot support
                // a mismatch diagnostic. Keep checking any known siblings.
                _ if Self::contains_error_type(a) || Self::contains_error_type(b) => {}
                _ => return false,
            }
            // Retain sibling slices instead of one work item per sibling:
            // wide signatures use constant space, nested ones O(depth).
            loop {
                let Some((aa, ba)) = pending.pop() else {
                    return true;
                };
                let (Some((a, ar)), Some((b, br))) = (aa.split_first(), ba.split_first()) else {
                    continue;
                };
                if !ar.is_empty() {
                    pending.push((ar, br));
                }
                expected = a;
                actual = b;
                break;
            }
        }
    }

    /// Two spellings of ONE interface: `Describable`, bound bare by an item
    /// import, against the `proto::Describable` a module that imported it the
    /// same way now writes in its public signature. An interface
    /// is registered under the access spelling of whichever unit brought it in,
    /// so only its registered name is an identity both units share -- the
    /// reasoning `class_extends` already applies to classes.
    pub(super) fn same_interface(&self, expected: &Type, actual: &Type) -> bool {
        let named = |ty: &Type| match ty {
            Type::Named(name) | Type::Generic(name, _) => self.symbols.lookup_interface(name),
            _ => None,
        };
        named(expected).is_some()
            && named(actual).is_some()
            && self.canonical_interface_type(expected) == self.canonical_interface_type(actual)
    }

    /// Allow `GenericEnum<Void, ...>` to match `GenericEnum<T, ...>` when
    /// Void is used as a placeholder for an unresolved type parameter.
    /// Only applied to generic enums registered in the symbol table (e.g. Option, Result).
    /// NOT applied to built-in non-enum generics like Channel, Future, Task, JoinHandle.
    pub(super) fn generic_partially_matches(&self, expected: &Type, actual: &Type) -> bool {
        match (expected, actual) {
            (Type::Generic(en, eargs), Type::Generic(an, aargs)) if en == an => {
                // Only apply to registered generic enums (not Channel/Future/Task/JoinHandle)
                let is_enum = self
                    .symbols
                    .lookup_enum(en)
                    .map(|e| !e.type_params.is_empty())
                    .unwrap_or(false);
                is_enum
                    && eargs.len() == aargs.len()
                    && eargs
                        .iter()
                        .zip(aargs.iter())
                        .all(|(e, a)| e == a || *e == Type::Void || *a == Type::Void)
            }
            _ => false,
        }
    }

    pub(super) fn is_subtype(&self, actual: &Type, expected: &Type) -> bool {
        // An interface default's opaque receiver converts to its interface,
        // and on from there.
        if let (Type::Named(name), Some(interface)) = (actual, &self.local.self_interface)
            && is_self_type_name(name)
        {
            return self.types_compatible(expected, interface);
        }
        match (actual, expected) {
            (Type::Named(child), Type::Named(parent)) => {
                // A class is a subtype of its base class, and of any interface it
                // implements (directly or through an ancestor); an interface is a
                // subtype of any interface it transitively extends.
                self.class_extends(child, parent)
                    || self.class_implements_interface(child, expected)
                    || self.interface_extends(child, parent)
            }
            // A class is a subtype of a generic interface instantiation it
            // implements, e.g. `Dog` <: `Box<String>`.
            (Type::Named(child), Type::Generic(_, _)) => {
                self.class_implements_interface(child, expected)
            }
            // A generic interface instantiation is a subtype of every
            // interface its declaration extends: `extends` names no type
            // arguments (E0427), so `Get<i64>` <: `Base`.
            (Type::Generic(child, _), Type::Named(parent)) => self.interface_extends(child, parent),
            (Type::Fn(..) | Type::Closure(..), Type::Fn(..) | Type::Closure(..)) => {
                self.callable_subtype(actual, expected)
            }
            (Type::Generic(..), Type::Generic(..)) => self.callable_kinds_widen(actual, expected),
            _ => false,
        }
    }

    /// Whether `actual` converts to `expected` by widening callable kinds
    /// only: identical types, a callable subtype, or the same immutable
    /// builtin (`Option`, `Result`, `FrozenArray`, `FrozenMap`, `Task`)
    /// whose arguments widen. Those builtins never store a new value into
    /// an existing instance, so a shareable function value read through
    /// them is still one that fits the task-local kind; mutable containers
    /// stay invariant because a store through the wider view would put a
    /// task-local value where the narrower one promises a shareable one.
    pub(super) fn callable_kinds_widen(&self, actual: &Type, expected: &Type) -> bool {
        let mut pending = vec![(actual, expected)];
        while let Some((actual, expected)) = pending.pop() {
            #[cfg(test)]
            TYPE_IDENTITY_VISITS.with(|n| n.set(n.get() + 1));
            match (actual, expected) {
                (
                    Type::Fn(ap, ar, _) | Type::Closure(ap, ar, _),
                    Type::Fn(ep, er, _) | Type::Closure(ep, er, _),
                ) => {
                    if matches!((actual, expected), (Type::Closure(..), Type::Fn(..)))
                        || ap.len() != ep.len()
                        || !self.interaction_subtype(actual, expected)
                    {
                        return false;
                    }
                    pending.push((ar, er));
                    pending.extend(ep.iter().zip(ap));
                }
                (Type::Generic(an, aa), Type::Generic(en, ea))
                    if an == en
                        && aa.len() == ea.len()
                        && matches!(
                            B::from_name(an),
                            Some(B::Option | B::Result | B::FrozenArray | B::FrozenMap | B::Task)
                        ) =>
                {
                    pending.extend(aa.iter().zip(ea));
                }
                _ => {
                    if !self.same_type_identity(expected, actual) {
                        return false;
                    }
                }
            }
        }
        true
    }

    pub(super) fn callable_subtype(&self, actual: &Type, expected: &Type) -> bool {
        matches!(
            (actual, expected),
            (
                Type::Fn(..) | Type::Closure(..),
                Type::Fn(..) | Type::Closure(..)
            )
        ) && self.callable_kinds_widen(actual, expected)
    }

    /// True when error type `e1` can be converted to `e2` for `?` automatic
    /// error conversion: `e1` is a concrete class implementing `Into<e2>`.
    ///
    pub(super) fn err_converts_via_into(&self, e1: &Type, e2: &Type) -> bool {
        let Type::Named(e1_name) = e1 else {
            return false;
        };
        self.class_implements_interface(
            e1_name,
            &Type::Generic("Into".to_string(), vec![e2.clone()]),
        )
    }

    pub(super) fn class_extends(&self, child: &str, parent: &str) -> bool {
        // Compare class identity by the registered (canonical) name so a
        // directly-imported subclass alias (`Dog`) is recognized as extending a
        // module base whose `base_class` is qualified (`shp::Animal`), and the
        // bare imported parent alias (`Animal`) matches it.
        let canon = |n: &str| -> String {
            self.symbols
                .lookup_class(n)
                .map(|c| c.name.clone())
                .unwrap_or_else(|| n.to_string())
        };
        let parent_canon = canon(parent);
        let mut current = Some(child.to_string());
        let mut seen = HashSet::new();
        while let Some(name) = current {
            if canon(&name) == parent_canon {
                return true;
            }
            if !seen.insert(name.clone()) {
                return false;
            }
            let Some(class) = self.symbols.lookup_class(&name) else {
                return false;
            };
            let Some(base) = &class.base_class else {
                return false;
            };
            current = Some(base.clone());
        }
        false
    }

    /// The `extends` cycle on `class_name`'s base chain, as canonical names in
    /// chain order starting at the first class the walk met twice, or `None`
    /// when the chain ends at a class with no (registered) base. A class that
    /// merely extends INTO a cycle gets that cycle back too; the caller tells
    /// the two apart by membership.
    ///
    /// Identity is the registered `ClassInfo::name`, as in `class_extends`, so
    /// a chain that comes back through an imported alias still closes.
    pub(super) fn class_extends_cycle(&self, class_name: &str) -> Option<Vec<String>> {
        let mut chain: Vec<String> = Vec::new();
        let mut current = Some(class_name.to_string());
        while let Some(name) = current {
            let class = self.symbols.lookup_class(&name)?;
            if let Some(start) = chain.iter().position(|seen| *seen == class.name) {
                return Some(chain.split_off(start));
            }
            chain.push(class.name.clone());
            current = class.base_class.clone();
        }
        None
    }

    pub(super) fn is_class_type(&self, ty: &Type) -> bool {
        match ty {
            Type::Named(name) => self.symbols.lookup_class(name).is_some(),
            _ => false,
        }
    }

    pub(super) fn can_access_private_member(&self, owner: &str) -> bool {
        let Some(current) = self.local.current_class.as_deref() else {
            return false;
        };
        current == owner
            || match (
                self.symbols.lookup_class(current),
                self.symbols.lookup_class(owner),
            ) {
                // Shared generic instances can be registered under both their local
                // and provider-qualified spelling. Require declaration AND instance
                // identity, not merely a matching short class name.
                (Some(current), Some(owner)) => {
                    current.name == owner.name
                        || (current.declaration_span == owner.declaration_span
                            && QualifiedName::new(&current.name).last_segment()
                                == QualifiedName::new(&owner.name).last_segment())
                }
                _ => false,
            }
    }

    /// Returns true when the current class is `owner` or a subclass of `owner`.
    pub(super) fn can_access_protected_member(&self, owner: &str) -> bool {
        match self.local.current_class.as_deref() {
            Some(current) => current == owner || self.class_extends(current, owner),
            None => false,
        }
    }

    pub(super) fn push(&mut self, d: Diagnostic) {
        let mut d = self.with_capture_cause(d);
        if d.severity == Severity::Error {
            d.production.checker_error = true;
            self.error_generation += 1;
        }
        self.errors.push(d);
    }

    /// An error with a single primary label, the most common diagnostic
    /// shape in the checker; callers may add helps, notes or fixes.
    pub(super) fn error_at(
        code: ErrorCode,
        message: impl Into<String>,
        span: Span,
        label: impl Into<String>,
    ) -> Diagnostic {
        Diagnostic::new(Severity::Error, code, message).with_label(Label::primary(span, label))
    }

    /// Push [`Self::error_at`].
    pub(super) fn push_error(
        &mut self,
        code: ErrorCode,
        message: impl Into<String>,
        span: Span,
        label: impl Into<String>,
    ) {
        self.push(Self::error_at(code, message, span, label));
    }

    /// Push "mismatched types: expected `E`, found `F`" labelled
    /// "expected `E`" at `span`, using the given error code.
    pub(super) fn push_type_mismatch_with_code(
        &mut self,
        code: ErrorCode,
        expected: &Type,
        found: &Type,
        span: Span,
    ) {
        let diagnostic = self.type_mismatch_diagnostic(code, expected, found, span);
        self.push(diagnostic);
    }

    pub(super) fn type_mismatch_diagnostic(
        &self,
        code: ErrorCode,
        expected: &Type,
        found: &Type,
        span: Span,
    ) -> Diagnostic {
        let expected_name = self.diagnostic_type_name(expected);
        let found_name = self.diagnostic_type_name(found);
        let diagnostic = Self::error_at(
            code,
            format!("mismatched types: expected `{expected_name}`, found `{found_name}`"),
            span,
            format!("expected `{expected_name}`"),
        );
        self.with_callable_kind_help(diagnostic, expected, found)
    }

    /// [`Self::push_type_mismatch`] for a mismatch caused by `value`: a task
    /// whose result would fit gets the `join` hint.
    pub(super) fn push_value_type_mismatch(
        &mut self,
        expected: &Type,
        found: &Type,
        span: Span,
        value: &Expr,
    ) {
        let code = ErrorCode::E0201;
        let diagnostic = self.type_mismatch_diagnostic(code, expected, found, span);
        self.push(self.with_task_join_help(diagnostic, expected, found, value));
    }

    /// When `value` is a task whose result fits `expected`, say how to get
    /// the result: call a spawned callee directly, or join the handle.
    pub(super) fn with_task_join_help(
        &self,
        diagnostic: Diagnostic,
        expected: &Type,
        found: &Type,
        value: &Expr,
    ) -> Diagnostic {
        let Some(output) = types::join_handle_result_type(found) else {
            return diagnostic;
        };
        if Self::contains_error_type(&output) || !self.types_compatible(expected, &output) {
            return diagnostic;
        }
        let output = self.diagnostic_type_name(&output);
        let found = self.diagnostic_type_name(found);
        let help = match expr_text::simple_expr_text(value) {
            Some(text) => match text.strip_prefix("spawn ") {
                Some(call) => format!(
                    "`{text}` starts a task and gives `{found}`; call `{call}` directly for its `{output}` result, or join the task with `.join()`"
                ),
                None => format!(
                    "`{text}` is a `{found}`; write `{text}.join()` to wait for its `{output}` result"
                ),
            },
            None => format!(
                "this value is a `{found}`; call `.join()` on it to wait for its `{output}` result"
            ),
        };
        diagnostic.with_help(help)
    }

    /// Report an ordinary type compatibility violation.
    pub(super) fn push_type_mismatch(&mut self, expected: &Type, found: &Type, span: Span) {
        let code = ErrorCode::E0201;
        self.push_type_mismatch_with_code(code, expected, found, span);
    }

    /// Reject a non-`bool` `if`/`while` condition unless its expression
    /// already reported an error or recovered to the error type.
    pub(super) fn check_condition_is_bool(
        &mut self,
        cond: &Expr,
        cond_ty: &Type,
        errors_before: usize,
    ) {
        if *cond_ty != Type::Bool
            && self.error_generation == errors_before
            && !Self::contains_error_type(cond_ty)
        {
            let found = self.diagnostic_type_name(cond_ty);
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0201,
                    format!("condition must be `bool`, found `{found}`"),
                )
                .with_label(Label::primary(
                    cond.span(),
                    format!("expected `bool`, found `{found}`"),
                ))
                .with_help("use an explicit comparison, e.g. `!= 0`"),
            );
        }
    }

    pub(super) fn push_legacy_this_error(&mut self, span: Span) {
        self.push(
            Diagnostic::new(
                Severity::Error,
                ErrorCode::E0550,
                "receiver alias `this` is not supported",
            )
            .with_label(Label::primary(span, "`this` used as a receiver"))
            .with_help("use `self` inside instance methods"),
        );
    }
}
