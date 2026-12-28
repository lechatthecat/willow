//! The `check_*` type-checking methods (extracted from `mod.rs`). `check_program`
//! stays `pub` (the entry point); the rest are `pub(super)`. As a child module
//! these reach `TypeChecker`'s private fields/methods.

use crate::parser::ast::ExprKind;
use crate::semantic::ids::is_self_type_name;
mod effects;
mod statements;

use crate::qualified_name::QualifiedName;
use std::collections::HashMap;

use crate::diagnostics::{Diagnostic, ErrorCode, FixSuggestion, Label, Severity, Span};
#[cfg(test)]
use crate::lexer::Lexer;
#[cfg(test)]
use crate::parser::Parser;
use crate::parser::ast::*;
use crate::semantic::builtin_types::{self, BuiltinTypeId as B};
use crate::semantic::symbols::*;

use super::*;

#[cfg(test)]
thread_local! {
    static ARRAY_CONSTRUCTOR_ARGUMENT_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static LOCAL_INTERFACE_METHOD_RECORDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[willow_continuations::checker]
impl TypeChecker {
    /// A Rust bridge call is a foreign wait for the lock-effect analysis.
    pub(super) fn check_foreign_call(&mut self, id: ExprId, span: Span) {
        if !self.local.spawned_calls.contains(&id) {
            self.record_direct_lock_effect(span, "extern rust", LockEffectKind::Suspend);
        }
    }

    /// Introduce a lexical binding. Values shadow free functions and builtins.
    pub(super) fn define_var(&mut self, name: String, info: VarInfo) {
        if self.capture_call_sites {
            self.analysis_symbols.declarations.push(
                crate::semantic::analysis_symbols::Declaration::new(
                    &name,
                    if info.is_param {
                        "parameter"
                    } else {
                        "binding"
                    },
                    info.declaration_span,
                    Some(info.ty.clone()),
                ),
            );
        }
        self.record_array_parameter(&name, &info);
        self.symbols.define_var(name, info);
    }

    /// Report E0351 if `name` (a local declaration) collides with an imported
    /// name (a module access name or a directly imported item).
    pub(super) fn check_local_decl_collision_uncached(&mut self, name: &str, span: Span) {
        if let Some(import_span) = self.imported_names.get(name).copied() {
            let mut diag = Diagnostic::new(
                Severity::Error,
                ErrorCode::E0351,
                format!("name `{name}` is defined both by an import and a local declaration"),
            )
            .with_label(Label::primary(span, "local declaration here"));
            if let Some(s) = import_span {
                diag = diag.with_label(Label::secondary(s, "imported here"));
            }
            self.push(diag.with_help("rename the local declaration or the import"));
        }
    }

    /// A `const` and a function of the same name in one file share the item
    /// namespace. Codegen reports the clash only once checking succeeds, and
    /// registration here is last-wins, so a use would be checked against the
    /// wrong declaration first. Keep the first one and report the second.
    pub(super) fn reject_constant_redeclaration_uncached(&mut self, f: &FunctionDecl) -> bool {
        let Some(first) = self.symbols.lookup_func(&f.name) else {
            return false;
        };
        let first_span = first.declaration_span;
        if first_span == f.span
            || first_span.file_id != f.span.file_id
            || (first.constant.is_none() && f.constant.is_none())
        {
            return false;
        }
        let kind = |constant: bool| if constant { "constant" } else { "function" };
        let mut earlier = (first_span, kind(first.constant.is_some()));
        let mut later = (f.span, kind(f.constant.is_some()));
        // An imported module's items are pre-registered last-wins, so the
        // registered one may be the later declaration.
        if earlier.0.start > later.0.start {
            std::mem::swap(&mut earlier, &mut later);
        }
        let ((first_span, first_kind), (second_span, second_kind)) = (earlier, later);
        self.push(
            Diagnostic::new(
                Severity::Error,
                ErrorCode::E0351,
                format!(
                    "{second_kind} `{}` is already declared as a {first_kind}",
                    f.name
                ),
            )
            .with_label(Label::primary(second_span, "second declaration"))
            .with_label(Label::secondary(first_span, "first declared here"))
            .with_help("rename one of them"),
        );
        true
    }

    /// Check the ENTRY program: the file named on the command line.
    ///
    /// Its `main` is the process entry point, which is the one body allowed to
    /// run off the end of a `Result<void, E>`. Use
    /// [`Self::check_module_program`] for an imported module, whose `main`, if
    /// it has one, is an ordinary function.
    pub fn check_program(&mut self, program: &Program) {
        if self.array_abi_files.is_empty() && !self.source_imports_checked {
            // Standalone semantic clients have no module loader. They consume
            // the same source declaration, with an unspellable private route.
            static BUNDLED: std::sync::OnceLock<Program> = std::sync::OnceLock::new();
            let bundled = BUNDLED.get_or_init(|| {
                let tokens = crate::lexer::Lexer::with_file_id(
                    include_str!("../../../std/collections.wi"),
                    crate::diagnostics::FileId(u32::MAX),
                )
                .tokenize()
                .expect("bundled source lexes");
                let (mut program, errors) = crate::parser::Parser::new(tokens).parse();
                assert!(errors.is_empty(), "bundled source parses");
                crate::stdlib_schema::attach_array_storage(&mut program);
                program
            });
            self.register_module_type_signatures(
                "$std::collections",
                "<std>/collections.wi",
                bundled,
            );
        }
        self.entry_program = true;
        self.check_program_items(program);
    }

    /// Check an IMPORTED MODULE's body with a checker of its own.
    ///
    /// Identical to [`Self::check_program`] except that nothing here is the
    /// entry point. The caller is responsible for the module's scope — prelude,
    /// the modules IT imports, its own item imports — exactly as
    /// `typecheck_phase` builds the entry scope, because a module sees its own
    /// imports and not the entry file's.
    pub fn check_module_program(&mut self, program: &Program) {
        self.entry_program = false;
        self.check_program_items(program);
    }

    /// Evaluate source bodies whose declaration environment is already frozen.
    /// The caller validates the unchanged declaration boundary before entering.
    pub(crate) fn check_function_region(&mut self, program: &Program) -> anyhow::Result<()> {
        self.check_region(program, false)
    }

    /// Reconstruct the two source labels of a solved task loan. Only the
    /// body outputs and the retention graph participate in this witness.
    pub(crate) fn check_loan_witnesses(&mut self, program: &Program) -> anyhow::Result<()> {
        self.check_region(program, true)
    }

    fn check_region(&mut self, program: &Program, loan_witnesses: bool) -> anyhow::Result<()> {
        let hierarchy = std::sync::Arc::clone(&self.effect_index.hierarchy);
        self.prepare_effect_region(program, Some(hierarchy));
        let mut uses = (program.items.len() > 1 && !program.imports.is_empty()
            && !program.items.iter().any(|i| matches!(i, Item::Class(c) if c.methods.is_empty() && c.constructors.is_empty())))
            .then(crate::compiler_db::resident::ImportUses::default);
        for item in &program.items {
            match item {
                // The source pass exposes a template's syntax to contract
                // analysis but does not typecheck a concrete specialization
                // into that graph. Its declaration has an isolated checker.
                Item::Function(f) if self.source_contract_region && !f.type_params.is_empty() => {}
                Item::Function(f) => self.check_function_with_imports(f, uses.as_mut()),
                Item::Interface(i) => self.check_default_bodies(i, uses.as_mut()),
                Item::Class(c) => {
                    if c.methods.is_empty() && c.constructors.is_empty() {
                        self.check_static_property_initializers(c);
                    }
                    // The declaration pass already selected the concrete
                    // members in this frozen shell.
                    self.check_member_bodies(c, c.receiver_type(), uses.as_mut(), |_| false);
                }
                _ => anyhow::bail!("unresolved body owner"),
            }
        }
        if loan_witnesses {
            self.task_method_calls.retain(|site| site.loan.is_some());
            self.report_task_method_calls();
            return self.finish_body_queries();
        }
        let issued = self.finish_effect_analysis(program, uses.as_mut());
        if let Some(mut uses) = uses {
            uses.finish(&mut self.analysis_symbols.used_imports);
            self.generics.source_uses = Some(Box::new(uses));
        }
        self.finish_body_queries()?;
        match issued {
            effects::Analysis::DeferredTemplate if self.template_precheck => Ok(()),
            effects::Analysis::Solved(facts) => {
                let Some((queries, unit)) = &self.effect_queries else {
                    anyhow::bail!("missing analysis owner");
                };
                queries.require_phase(*unit, &facts)?;
                if !self.template_precheck {
                    queries.proofs.borrow().require_program(*unit, program)?;
                }
                Ok(())
            }
            _ => anyhow::bail!("incomplete fragment analysis"),
        }
    }

    fn check_function_with_imports(
        &mut self,
        f: &FunctionDecl,
        uses: Option<&mut crate::compiler_db::resident::ImportUses>,
    ) {
        let fixed = uses.as_ref().map(|_| self.take_region_imports());
        self.check_function(f);
        if let (Some(uses), Some(fixed)) = (uses, fixed) {
            uses.record(
                FunctionId::free(&f.name),
                std::mem::replace(&mut self.analysis_symbols.used_imports, fixed),
            );
        }
    }

    /// Expansion can discover instances. Only a concrete result with all
    /// requests served is reusable by any consumer of a closed fragment.
    pub(crate) fn require_closed_instances(
        &self,
        bodies: &crate::compiler_db::body::BodyQueries,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(self.generics.pending.is_empty(), "new generic instance");
        anyhow::ensure!(!bodies.missing_template.get(), "missing generic template");
        Ok(())
    }

    fn check_program_items(&mut self, program: &Program) {
        if self.field_writes.is_none() {
            self.field_writes = Some(std::rc::Rc::new(
                crate::semantic::field_writes::FieldWrites::from_program(program),
            ));
        }
        self.register_instantiation_types(&program.instantiation_types);
        self.prepare_precheck(program);
        // Generic declarations are templates and never enter the ordinary
        // signature-registration pass. Index all declarations first so a
        // template cannot silently replace another template or share a name
        // with a concrete declaration that survives specialization.
        let mut declarations = HashMap::new();
        for item in &program.items {
            let (name, span, kind, generic) = match item {
                Item::Function(f) => (
                    &f.name,
                    f.span,
                    if f.constant.is_some() {
                        "constant"
                    } else {
                        "function"
                    },
                    !f.type_params.is_empty(),
                ),
                Item::Class(c) => (&c.name, c.span, "class", !c.type_params.is_empty()),
                Item::Enum(e) => (&e.name, e.span, "enum", !e.type_params.is_empty()),
                Item::Interface(i) => (&i.name, i.span, "interface", !i.type_params.is_empty()),
            };
            if matches!(name.as_str(), "forall" | "exists") {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E2631,
                        "forall and exists are reserved quantifier names",
                    )
                    .with_label(Label::primary(span, "reserved declaration name")),
                );
            }
            if let Some(&(first_span, first_kind, first_generic)) = declarations.get(name) {
                self.cached_duplicate_declaration(
                    name,
                    (span, kind, generic),
                    (first_span, first_kind, first_generic),
                );
            } else {
                declarations.insert(name, (span, kind, generic));
            }
            match item {
                Item::Function(f) if !f.type_params.is_empty() => {
                    if let Some(attribute) = f
                        .effect_contracts
                        .iter()
                        .find(|a| a.kind == EffectContractKind::Verified)
                    {
                        self.push(
                            Diagnostic::new(
                                Severity::Error,
                                ErrorCode::E2631,
                                "UNKNOWN: @verified requires a concrete top-level function",
                            )
                            .with_label(Label::primary(
                                attribute.span,
                                "generic verification is unsupported",
                            )),
                        );
                    }
                    self.generics.functions.insert(
                        f.name.clone(),
                        self.generics.registry.borrow_mut().intern_function(f),
                    );
                }
                Item::Class(c) if !c.type_params.is_empty() => {
                    self.generics.classes.insert(
                        c.name.clone(),
                        self.generics.registry.borrow_mut().intern_class(c),
                    );
                }
                Item::Class(c) if c.has_generic_methods() => {
                    self.generics
                        .registry
                        .borrow_mut()
                        .intern_generic_method_owner(c);
                }
                _ => {}
            }
        }

        self.bound_obligations.clear();
        self.bound_obligation_scope = None;
        self.marker_contracts.clear();
        self.marker_contract_proven.clear();
        self.register_std_imports(&program.imports);
        // Looping sync helpers indexed by `Class::method`, so a call through a
        // typed non-`self` receiver (`obj.heavy()`) in a task context is flagged
        // E0810 — the AST-only ConcurrencyAnalyzer cannot resolve the receiver
        // type.
        // Helper effects depend on checked call resolution. Collect their
        // diagnostic sites while checking; solve and replay them afterward.
        self.task_method_calls.clear();
        self.loan_retention.clear();

        // Pass 0: enum identities. Normalizing a written type canonicalizes a
        // bare enum name by lookup, so every enum must be findable before any
        // declaration's types are normalized: a class field, interface
        // signature or payload may name an enum declared later in the file. The reserved name
        // is left to pass 1's diagnostic.
        for item in &program.items {
            if let Item::Enum(e) = item
                && e.name != "PanicInfo"
            {
                self.predeclare_enum(e);
            }
        }

        // Pass 1: register class shapes, enum declarations, and interfaces.
        // Interfaces share the top-level namespace with classes/enums/functions
        // and must be registered before class conformance is validated.
        for item in &program.items {
            match item {
                Item::Class(c) => {
                    self.check_local_decl_collision(&c.name, c.span);
                    if c.name == "PanicInfo" {
                        self.push(
                            Diagnostic::new(
                                Severity::Error,
                                ErrorCode::E0351,
                                "`PanicInfo` is a reserved runtime type",
                            )
                            .with_label(Label::primary(c.span, "cannot redeclare `PanicInfo`")),
                        );
                        continue;
                    }
                    if !c.type_params.is_empty() {
                        continue;
                    }
                    self.precheck_declaration(item);
                }
                Item::Enum(e) => {
                    self.check_local_decl_collision(&e.name, e.span);
                    if e.name == "PanicInfo" {
                        self.push(
                            Diagnostic::new(
                                Severity::Error,
                                ErrorCode::E0351,
                                "`PanicInfo` is a reserved runtime type",
                            )
                            .with_label(Label::primary(e.span, "cannot redeclare `PanicInfo`")),
                        );
                        continue;
                    }
                    self.precheck_declaration(item);
                }
                Item::Interface(i) => {
                    self.check_local_decl_collision(&i.name, i.span);
                    if i.name == "PanicInfo" {
                        self.push(
                            Diagnostic::new(
                                Severity::Error,
                                ErrorCode::E0351,
                                "`PanicInfo` is a reserved runtime type",
                            )
                            .with_label(Label::primary(i.span, "cannot redeclare `PanicInfo`")),
                        );
                        continue;
                    }
                    self.precheck_declaration(item);
                }
                _ => {}
            }
        }

        self.signatures.invalidate();
        // Pass 2: register all top-level function signatures
        for item in &program.items {
            if let Item::Function(f) = item {
                self.check_local_decl_collision(&f.name, f.span);
                if self.cached_constant_collision(f) {
                    continue;
                }
                if !f.type_params.is_empty() {
                    continue;
                }
                let info = self.normalized_signature(f);
                self.symbols.define_func(f.name.clone(), info);
            }
        }

        // Build the complete same-file callable index before checking any
        // body. Calls from an earlier definition to a later one must take part
        // in the lock-effect fixpoint just like backward calls do.
        self.prepare_lock_effect_analysis(program);

        if let Some((queries, unit)) = &self.declaration_queries {
            match queries.freeze(*unit, &self.symbols) {
                Ok(mut symbols) => {
                    // Serialized declarations contain no observation state. Keep
                    // the checker's explicit contexts when hydrating the shell.
                    symbols.reads = self.symbols.reads.clone();
                    symbols.journal = self.symbols.journal.clone();
                    self.symbols = symbols;
                }
                Err(error) => {
                    self.body_query_error = Some(error);
                    return;
                }
            }
        }

        // Isolate editable functions' contributions without copying the
        // accumulated set for every body. All other uses stay in the unit.
        // Import diagnostics belong to the source pass. Lowering can
        // replace a receiver spelling and erase the only recorded use.
        let source_pass =
            self.template_precheck && self.generics.registry.borrow().retained_bindings.is_some();
        let mut contributions = (!program.imports.is_empty()
            && (source_pass
                || self
                    .effect_queries
                    .as_ref()
                    .is_some_and(|(q, _)| q.retains_regions())))
        .then(crate::compiler_db::resident::ImportUses::default);
        // All declarations and post-construction writes are fixed for this
        // pass. Resident checking has its own versioned model graph.
        self.marker_roots = (!self
            .effect_queries
            .as_ref()
            .is_some_and(|(q, _)| q.observes_fields()))
        .then(Default::default);
        // Pass 3: check bodies
        for item in &program.items {
            match item {
                Item::Function(f) if f.type_params.is_empty() => {
                    self.check_function_with_imports(f, contributions.as_mut());
                }
                Item::Function(_) => {}
                Item::Class(c) if c.type_params.is_empty() => {
                    self.check_class_with_imports(c, contributions.as_mut())
                }
                Item::Class(_) => {}
                Item::Enum(e) => self.check_enum(e), // validate payload types
                Item::Interface(i) => {
                    self.analysis_symbols
                        .used_imports
                        .extend(i.default_import_uses.iter().cloned());
                    self.check_interface(i, contributions.as_mut());
                }
            }
        }

        self.marker_roots = None;
        if let Some(file) = program.items.iter().find_map(|item| match item {
            Item::Function(f) if !f.type_params.is_empty() => Some(f.span.file_id),
            Item::Class(c) if !c.type_params.is_empty() || c.has_generic_methods() => {
                Some(c.span.file_id)
            }
            Item::Interface(i)
                if !i.type_params.is_empty()
                    && !i.template_checked
                    && (!i.extends.is_empty()
                        || i.methods.iter().any(|m| !m.effect_contracts.is_empty())) =>
            {
                Some(i.span.file_id)
            }
            _ => None,
        }) {
            let start = self.errors.len();
            self.validate_template_owners(
                file,
                program,
                None,
                contributions.as_mut(),
                super::generics::TemplatePass::Unit,
            );
            crate::diagnostics::checking::Stage::Template.stamp(&mut self.errors[start..], None);
        }
        self.finish_effect_analysis(program, contributions.as_mut());
        // Save independent late checks for provisional recovery without
        // making them visible during a rejected attempt.
        let suspended = self.error_generation != 0
            && self
                .effect_queries
                .as_ref()
                .is_some_and(|(q, _)| q.retains_regions())
            && self
                .errors
                .iter()
                .all(|d| d.severity != Severity::Error || d.recheckable());
        let boundary = (self.errors.len(), self.error_generation);
        // Ownership-transfer failures retain resolved types and identities.
        // Keep those errors and also explain a statically visible wait cycle.
        // Other type/flow errors make the wait proof unavailable.
        if self.effect_graph_only.is_none()
            && self.entry_program
            && (suspended || crate::diagnostics::checking::Stage::permits_wait(&self.errors))
        {
            let check = if self
                .effect_queries
                .as_ref()
                .is_some_and(|(queries, _)| queries.retains_regions())
            {
                crate::semantic::permanent_wait::check_retained
            } else {
                crate::semantic::permanent_wait::check
            };
            let mut result = check(
                program,
                &self.expr_types,
                &self.static_call_classes,
                &self.builtin_calls,
                &self.analysis_calls,
            );
            if let Some(retained) = result.retained.take()
                && let Some((queries, _)) = &self.effect_queries
            {
                *queries.retained_waits.borrow_mut() = Some(retained);
            }
            crate::diagnostics::checking::Stage::PermanentWait.stamp(&mut result.diagnostics, None);
            for diagnostic in result.diagnostics {
                self.push(diagnostic);
            }
        }
        if let Some(mut uses) = contributions {
            uses.finish(&mut self.analysis_symbols.used_imports);
            if source_pass {
                self.generics.source_uses = Some(Box::new(uses));
            } else if !uses.empty()
                && let Some((queries, unit)) = &self.effect_queries
            {
                queries.import_uses.borrow_mut().insert(*unit, uses);
            }
        }
        if suspended {
            self.error_generation = 0;
        }
        self.warn_unused_imports(program);
        if suspended {
            self.error_generation = boundary.1;
            let (queries, _) = self.effect_queries.as_ref().expect("retained unit");
            queries
                .deferred_checks
                .borrow_mut()
                .extend(self.errors.drain(boundary.0..));
        }
    }

    /// A static call (not a static field read). `expected` is the contextual
    /// result type: it reaches the arguments of a generic function and of a
    /// lock constructor, so `Mutex::new(Map::new())` expected as
    /// `Mutex<Map<i64, i64>>` types its argument as `Map<i64, i64>`.
    pub(super) fn check_static_call(
        &mut self,
        s: Expr<&StaticCallExpr>,
        context: CallContext<'_>,
    ) -> Type {
        self.note_spawned_call(s.id, s.spawn);
        if let Some(owner) = self.resolve_static_call_class_quiet(&s.class)
            && let Some((name, info)) = self.native_member(&owner, &s.method, false)
        {
            self.check_type_visibility(&owner, s.span);
            self.static_call_classes
                .insert(s.id, TypeId::from_source_name(&owner));
            if !s.type_args.is_empty() {
                self.generic_error(s.span, "native functions do not accept type arguments");
            }
            return self.check_native_member(s.id, s.span, name, info, &s.args, false);
        }
        // Constructor syntax supplies a class argument from the expected array
        // when omitted, then uses the declaration's ordinary static dispatch.
        if self
            .resolve_static_call_class_quiet(&s.class)
            .as_deref()
            .and_then(B::from_name)
            == Some(B::Array)
            && self
                .generics
                .classes
                .contains_key("$std::collections::Array")
        {
            if self
                .resolve_static_call_class_name(&s.class, s.span)
                .is_none()
            {
                return Self::error_type();
            }
            self.check_collection_type_imported(B::Array.source_name(), s.span);
            self.builtin_calls
                .record_array_storage(s.id, &s.method, s.args.len(), true);
            if context.checked
                && (!s.type_args.is_empty() || !matches!(context.expected, Some(Type::Array(_))))
            {
                return self.reuse_checked_type(s.id);
            }
            let inferred;
            let mut checked_argument = None;
            let arguments = if s.type_args.is_empty() {
                inferred = match context.expected {
                    Some(Type::Array(element)) => vec![element.as_ref().clone()],
                    _ => {
                        // Infer from a declared T parameter, then reuse that check
                        // during ordinary argument validation. Nested constructors
                        // must not recursively check their value twice.
                        let template = &self.generics.classes["$std::collections::Array"];
                        let argument = template.methods.iter()
                            .find(|method| method.name == s.method && method.is_static())
                            .and_then(|method| method.params.iter().zip(&s.args).find_map(|(param, arg)| {
                                (matches!(&param.ty, Type::Named(name) if template.type_params.contains(name))
                                    && param.mode == ParamMode::Value && arg.mode == CallArgMode::Value)
                                    .then_some(arg)
                            }));
                        if let Some(argument) = argument {
                            #[cfg(test)]
                            ARRAY_CONSTRUCTOR_ARGUMENT_CHECKS
                                .with(|count| count.set(count.get() + 1));
                            let ty = self.check_expr(&argument.expr);
                            checked_argument = Some((argument.expr.id(), ty.clone()));
                            vec![ty]
                        } else {
                            vec![Type::Void]
                        }
                    }
                };
                &inferred
            } else {
                &s.type_args
            };
            if arguments == &[Type::Void] && s.type_args.is_empty() {
                // Keep an unresolved empty container as a semantic placeholder.
                // Its declaration still owns argument modes, arity and result;
                // only concrete contexts request executable specializations.
                let template = self.generics.classes["$std::collections::Array"].clone();
                let Some(method) = template
                    .methods
                    .iter()
                    .find(|method| method.name == s.method)
                else {
                    self.generic_error(s.span, "constructor is not declared by Array");
                    return Self::error_type();
                };
                if !method.public() || !method.is_static() || method.constraint.is_some() {
                    self.generic_error(
                        s.span,
                        "constructor is not available without a known element type",
                    );
                    return Self::error_type();
                }
                let bindings = template
                    .type_params
                    .iter()
                    .cloned()
                    .zip(arguments.iter().cloned())
                    .collect();
                let params: Vec<_> = method
                    .params
                    .iter()
                    .map(|parameter| ParamInfo {
                        ty: crate::semantic::generic_inference::substitute(
                            &parameter.ty,
                            &bindings,
                        ),
                        mode: parameter.mode.clone(),
                        sending: parameter.sending,
                        span: parameter.span,
                        type_span: parameter.type_span,
                    })
                    .collect();
                self.check_call_argument_count(&s.method, params.len(), s.args.len(), s.span);
                if let Some((id, ty)) = &checked_argument {
                    self.prechecked_array_args.insert(*id, ty.clone());
                }
                self.check_call_args_against_param_infos(&params, &s.args, context.checked);
                if let Some((id, _)) = checked_argument {
                    self.prechecked_array_args.remove(&id);
                }
                self.check_spawn_captures(s.id, &params, &s.args);
                self.record_method_use(&s.method, "method", s.span, method.span, &s.args);
                let result =
                    crate::semantic::generic_inference::substitute(&method.return_type, &bindings);
                let result = self.normalize_type(&result, s.span);
                return result;
            }
            let Some(Type::Named(ref owner)) =
                self.instantiate_class("$std::collections::Array", arguments, s.span)
            else {
                return Self::error_type();
            };
            self.generics.objects.insert(s.id, owner.clone());
            self.static_call_classes
                .insert(s.id, TypeId::from_source_name(owner));
            if let Some((id, ty)) = &checked_argument {
                self.prechecked_array_args.insert(*id, ty.clone());
            }
            let result = self.resolve_static_call(
                owner,
                &[],
                (&s.method, &s.method_type_args),
                &s.args,
                (s.id, s.span, s.method_span),
                context,
            );
            if let Some((id, _)) = checked_argument {
                self.prechecked_array_args.remove(&id);
            }
            self.record_spawnable_lock_effect_call(
                FunctionId::method(TypeId::from_source_name(owner), &s.method),
                s.span,
                s.spawn.is_some(),
            );
            return result;
        }
        let generic_name = QualifiedName::join(&s.class, &s.method);
        if self.generics.functions.contains_key(&generic_name)
            && let Some(ty) = self.check_generic_call_parts(
                &generic_name,
                &s.type_args,
                &s.args,
                s.span,
                s.id,
                context,
            )
        {
            return ty;
        }
        // Only a lock constructor can use a result hint in the remaining
        // static resolvers. All ordinary argument checks already ran.
        if context.checked {
            let lock_context = s.type_args.is_empty()
                && matches!(context.expected, Some(Type::Generic(name, args)) if args.len() == 1
                    && BuiltinConstructor::resolve(name, &s.method).is_some_and(BuiltinConstructor::transfers)
                    && self.resolve_static_call_class_quiet(&s.class).as_deref() == Some(name));
            if !lock_context {
                return self.reuse_checked_type(s.id);
            }
        }
        self.record_static_builtin_lock_effect(s);
        let callee = self.static_method_effect_id(&s.class, &s.method);
        let result = self.resolve_static_call(
            &s.class,
            &s.type_args,
            (&s.method, &s.method_type_args),
            &s.args,
            (s.id, s.span, s.method_span),
            context,
        );
        if let Some(callee) = callee {
            self.record_spawnable_lock_effect_call(callee, s.span, s.spawn.is_some());
        }
        result
    }

    pub(super) fn check_or_reuse_expr(&mut self, expr: &Expr, checked: bool) -> Type {
        if checked && let Some(ty) = self.expr_types.get(&expr.id()).cloned() {
            self.reuse_check_failure(super::body::FailedCheck::Value(expr.id()));
            return ty;
        }
        self.check_expr(expr)
    }

    pub(super) fn check_expr(&mut self, expr: &Expr) -> Type {
        let generation = self.error_generation;
        let mut ty = self.check_expr_inner(expr);
        if self.error_generation == generation
            && matches!(&ty, Type::Generic(name, _) if matches!(B::from_name(name), Some(B::Option | B::Result)))
            && self.report_constructor_holes(expr, &ty)
        {
            ty = Self::error_type();
        }
        self.finish_checked_expr(expr, ty, generation)
    }

    /// Check a value whose omitted enum parameters a sibling branch, the
    /// enclosing operator or `?` may still supply. The enclosing inference
    /// boundary reports whatever stays unresolved.
    pub(super) fn check_branch_value(&mut self, expr: &Expr) -> Type {
        let generation = self.error_generation;
        let ty = self.check_expr_inner(expr);
        self.finish_checked_expr(expr, ty, generation)
    }

    /// Check a value an unannotated lambda returns. The call site may still
    /// complete the inferred type of a call argument; any other lambda's type
    /// is final here.
    pub(super) fn check_lambda_return_value(&mut self, expr: &Expr) -> Type {
        if self.local.lambda_holes_deferred {
            self.check_branch_value(expr)
        } else {
            self.check_expr(expr)
        }
    }

    /// Report omitted Option/Result parameters left after branch merging on
    /// each constructor leaf. Each branch node is visited once.
    fn report_constructor_holes(&mut self, expr: &Expr, ty: &Type) -> bool {
        let mut reported = false;
        let mut pending = vec![expr];
        while let Some(expr) = pending.pop() {
            match expr {
                Expr {
                    kind: ExprKind::Ternary { data: t },
                    ..
                } => {
                    pending.push(&t.else_expr);
                    pending.push(&t.then_expr);
                }
                Expr {
                    kind: ExprKind::Match { data: m },
                    ..
                } => pending.extend(m.arms.iter().rev().filter_map(|arm| match &arm.body {
                    MatchBody::Expr(expr) => Some(expr.as_ref()),
                    _ => None,
                })),
                _ => {
                    if let Some(diag) =
                        self.unresolved_generic_enum_diagnostic(expr, ty, expr.span(), "x")
                    {
                        self.push(diag);
                        reported = true;
                    }
                }
            }
        }
        reported
    }

    /// The common tail of [`Self::check_expr`], shared with contextual checks
    /// that type the node themselves.
    pub(super) fn finish_checked_expr(&mut self, expr: &Expr, ty: Type, generation: usize) -> Type {
        // Imported signatures retain generic class applications until a value
        // reaches this checker. Materialize the class before recording its type
        // or letting a parent expression resolve fields/methods on the value.
        let ty = if let Type::Generic(name, _) = &ty
            && self.generics.classes.contains_key(name)
        {
            self.normalize_type(&ty, expr.span())
        } else {
            ty
        };
        self.record_checked_expr(expr, ty, generation)
    }

    pub(super) fn record_static_target(&mut self, expr: &Expr) {
        // What the written class turned out to name, per call site: HIR lowering
        // rewrites `Level::High` to the build-wide identity `signal::Level::High`
        // with this, because the node's type already carries that identity and
        // the enum tables answer to nothing else.
        let written_class = match expr {
            Expr {
                kind: ExprKind::StaticCall { data: s },
                ..
            } => Some(s.class.as_str()),
            Expr {
                kind: ExprKind::StaticField { data: s },
                ..
            } => Some(s.class.as_str()),
            _ => None,
        };
        if let Some(written) = written_class {
            if self.static_call_classes.contains_key(&expr.id()) {
                return;
            }
            let resolved = self
                .resolve_static_call_class_quiet(written)
                .unwrap_or_else(|| written.to_owned());
            self.static_call_classes.insert(
                expr.id(),
                crate::semantic::ids::TypeId::from_source_name(&resolved),
            );
        }
    }

    /// An exact, successful result needs no new contextual inference.
    pub(super) fn checked_as(&self, id: ExprId, expected: &Type) -> bool {
        self.expr_types.get(&id) == Some(expected)
            && !self
                .local
                .failed_checks
                .contains(&super::body::FailedCheck::Value(id))
    }

    pub(super) fn record_check_failure(&mut self, part: super::body::FailedCheck, failed: bool) {
        if failed {
            self.local.failed_checks.insert(part);
        } else if !self.local.failed_checks.is_empty() {
            self.local.failed_checks.remove(&part);
        }
    }

    pub(super) fn reuse_check_failure(&mut self, part: super::body::FailedCheck) {
        if self.local.failed_checks.contains(&part) {
            // Preserve error recovery in enclosing expressions without emitting
            // another copy of the diagnostic or walking the child again.
            self.error_generation += 1;
        }
    }

    pub(super) fn reuse_checked_type(&mut self, id: ExprId) -> Type {
        self.reuse_check_failure(super::body::FailedCheck::Value(id));
        self.expr_types[&id].clone()
    }

    pub(super) fn record_checked_expr(&mut self, expr: &Expr, ty: Type, generation: usize) -> Type {
        let ty = self.finish_spawn_site(expr, ty, generation);
        let ty = self.reject_unresolved_array_storage(ty, expr.span());
        let ty = self.reject_noninferable_array_value(expr, ty);
        self.record_callable_join(expr, &ty);
        if self.error_generation != 0 {
            self.record_check_failure(
                super::body::FailedCheck::Value(expr.id()),
                self.error_generation != generation,
            );
        }
        let ty = if ty == Type::Void && self.error_generation != generation {
            Self::error_type()
        } else {
            ty
        };
        self.record_static_target(expr);
        // Record the authoritative expression type for downstream consumers
        // (HIR lowering, typed HIR lowering): keyed by node ID, so a pass that rebuilds
        // or duplicates syntax cannot inherit another node's entry the way two
        // nodes sharing a span could.
        self.expr_types.insert(expr.id(), ty.clone());
        self.register_empty_array_value(expr, &ty);
        self.record_array_access(expr, &ty);
        self.record_resolved_call(expr);
        self.record_symbol_use(expr);
        ty
    }

    /// The parser cannot distinguish uppercase class properties from enum variants.
    /// A known class makes a bare member a field; parentheses still mean a call.
    /// Classify by receiver only, so the field resolver walks inheritance once.
    pub(super) fn is_static_field_call(&self, call: Expr<&StaticCallExpr>) -> bool {
        call.is_bare_member(call.span)
            && (self
                .symbols
                .lookup_module_func(&call.class, &call.method)
                .is_some_and(|info| info.constant.is_some())
                || self
                    .resolve_static_call_class_quiet(&call.class)
                    .is_some_and(|name| self.symbols.lookup_class(&name).is_some()))
    }

    /// Record resolution at the checked expression, while lexical bindings and
    /// receiver types are still available. Unknown is explicit for panic safety.
    #[allow(
        clippy::too_many_lines,
        reason = "Keep call-kind recording and its validated resolution invariants together"
    )]
    pub(super) fn record_resolved_call(&mut self, expr: &Expr) {
        if self.local.pending_array_methods.contains(&expr.id()) {
            return;
        }
        use crate::semantic::intrinsics::BuiltinMethod;
        let mut inline_callback = false;
        let resolved = self
            .analysis_calls
            .get(&expr.id())
            .copied()
            .flatten()
            .filter(|id| {
                id.output().is_some()
                    || matches!(
                        expr,
                        Expr {
                            kind: ExprKind::New { .. },
                            ..
                        }
                    )
                    || self
                        .symbols
                        .native_function(&id.to_string())
                        .is_some_and(|info| info.native.is_some())
            });
        let mut targets = match expr {
            _ if resolved.is_some() => {
                vec![resolved.expect("the match guard found a resolved type")]
            }
            // Constant reads inline their value. Keep a string constant's
            // resolved identity outside AI capture too, so allocation proofs
            // distinguish it from a shadowing local without resolving again.
            Expr {
                kind: ExprKind::Var { name },
                id,
                ..
            } if self.symbols.lookup_func(name).is_some_and(|info| {
                self.capture_call_sites || matches!(info.constant, Some(ConstValue::String(_)))
            }) && self.symbols.lookup_var(name).is_none() =>
            {
                let target = self.std_function_target(name).unwrap_or_else(|| {
                    self.builtin_calls.free(id).map_or_else(
                        || FunctionId::free_from_source_name(name),
                        crate::semantic::intrinsics::FreeBuiltin::function_id,
                    )
                });
                self.analysis_calls.insert(*id, Some(target));
                return;
            }
            // Internally generated output nodes use the same trusted runtime edge.
            Expr {
                kind: ExprKind::Print { newline, .. },
                ..
            } => {
                vec![OutputBuiltin::from_newline(*newline).function_id()]
            }
            // A variant constructor (`Err(e)` inferred without context) is a
            // value, like the contextual form that never records a call.
            Expr {
                kind: ExprKind::Call { data: call },

                id: _call_id,
                ..
            } if self
                .enum_variant_resolutions
                .contains_key(&_call_id.to_owned()) =>
            {
                return;
            }
            // Quantifiers bind a predicate in this callable; there is no call or closure.
            Expr {
                kind: ExprKind::Call { data: call },
                ..
            } if (matches!(call.callee.as_str(), "forall" | "exists")
                || call.callee == "old"
                    && (self.local.contract_post
                        || self.symbols.lookup_func("old").is_none()
                            && self.symbols.lookup_var("old").is_none())) =>
            {
                return;
            }
            Expr {
                kind: ExprKind::Call { data: call },

                id: _call_id,
                ..
            } if self.builtin_calls.get(&_call_id.to_owned()) == Some(&Intrinsic::TaskJoin) => {
                vec![Intrinsic::TaskJoin.function_id()]
            }
            Expr {
                kind: ExprKind::Call { data: call },

                id: _call_id,
                ..
            } if self.builtin_calls.free(&_call_id.to_owned()).is_some() => {
                vec![
                    self.builtin_calls
                        .free(&_call_id.to_owned())
                        .expect("the call was resolved as a builtin")
                        .function_id(),
                ]
            }
            Expr {
                kind: ExprKind::Call { data: call },
                ..
            } => {
                if self.symbols.lookup_var(&call.callee).is_some() {
                    Vec::new()
                } else {
                    vec![
                        self.std_function_target(&call.callee)
                            .unwrap_or_else(|| FunctionId::free_from_source_name(&call.callee)),
                    ]
                }
            }
            // A builtin method has no Willow body but a known lowering, so it
            // resolves to its intrinsic target instead of an unknown site.
            Expr {
                kind: ExprKind::MethodCall { data: call },
                ..
            } if self.is_super_receiver(&call.object) => {
                self.super_call_target(call).into_iter().collect()
            }
            Expr {
                kind: ExprKind::MethodCall { data: call },

                id: _call_id,
                ..
            } => self
                .expr_types
                .get(&call.object.id())
                .map(|ty| {
                    let mut targets = if matches!(ty, Type::Array(_) | Type::FixedArray(..))
                        && let Some(&owner) = self.static_call_classes.get(&_call_id.to_owned())
                    {
                        vec![FunctionId::method(owner, &call.method)]
                    } else {
                        self.method_effect_ids(ty, &call.method)
                    };
                    if targets.is_empty() {
                        match self.builtin_calls.effect_method(&_call_id.to_owned()) {
                            Some(BuiltinMethod::Intrinsic(id)) => targets.push(id.function_id()),
                            Some(BuiltinMethod::Adt(method)) => {
                                targets.extend(method.target());
                                inline_callback = method.callback();
                            }
                            None => {}
                        }
                    }
                    targets
                })
                .unwrap_or_default(),
            // Qualified enum construction is a value too. Its representation
            // supplies allocation evidence; it has no missing callable body, so
            // it never enters the call graph. AI capture still needs the
            // resolved variant identity to attach its allocation witness.
            Expr {
                kind: ExprKind::StaticCall { data: call },

                id: _call_id,
                ..
            } if self.is_static_enum_variant(&call.class, &call.method) => {
                if self.capture_call_sites || self.local.in_constructor {
                    let owner = self
                        .static_call_classes
                        .get(&_call_id.to_owned())
                        .copied()
                        .unwrap_or_else(|| TypeId::from_source_name(&call.class));
                    self.analysis_calls
                        .insert(expr.id(), Some(FunctionId::method(owner, &call.method)));
                }
                return;
            }
            // Bare class properties/module constants do not invoke a method.
            // Their initializer dependencies are recorded by the field resolver.
            Expr {
                id: _call_id,
                kind: ExprKind::StaticCall { data: call },
                span: _call_span,
                ..
            } if self.is_static_field_call(Expr {
                span: _call_span.to_owned(),
                id: _call_id.to_owned(),
                kind: call,
            }) =>
            {
                return;
            }
            Expr {
                kind: ExprKind::StaticCall { data: call },

                id: _call_id,
                ..
            } => vec![
                self.static_method_effect_id(&call.class, &call.method)
                    .unwrap_or_else(|| {
                        FunctionId::method(
                            self.static_call_classes
                                .get(&_call_id.to_owned())
                                .copied()
                                .unwrap_or_else(|| TypeId::from_source_name(&call.class)),
                            &call.method,
                        )
                    }),
            ],
            Expr {
                kind: ExprKind::New { data: call },
                ..
            } => vec![FunctionId::method(
                TypeId::from_source_name(
                    &self
                        .resolve_static_call_class_quiet(&call.class_name)
                        .unwrap_or_else(|| call.class_name.clone()),
                ),
                "init",
            )],
            _ => return,
        };
        self.record_recursive_call(expr, &targets);
        self.record_indirect_uses(expr, &targets);
        if self.enforce_send_sync
            && matches!(
                expr,
                Expr {
                    kind: ExprKind::Call { .. },
                    ..
                } | Expr {
                    kind: ExprKind::MethodCall { .. },
                    ..
                } | Expr {
                    kind: ExprKind::StaticCall { .. },
                    ..
                } | Expr {
                    kind: ExprKind::New { .. },
                    ..
                }
            )
        {
            self.local.call_targets.insert(expr.id(), targets.clone());
        }
        // Constructors always record them: E0842 refinement looks up each
        // call's panic fact by expression id.
        if self.capture_call_sites || self.local.in_constructor {
            // Keep only a unique compiler-resolved target. Polymorphic sites
            // remain explicit unknowns, without copying dispatch fan-out per site.
            self.analysis_calls.insert(
                expr.id(),
                if targets.len() == 1 {
                    Some(targets[0])
                } else {
                    None
                },
            );
        }
        let Some(caller) = self.local.current_effect_callable else {
            return;
        };
        // A bound method on an abstract type parameter has no implementation
        // here. Every instance calls its concrete method statically and is
        // solved with that edge, so the template records no unknown call.
        if let ExprKind::MethodCall { data: call } = &expr.kind
            && self.generics.abstract_check
            && matches!(self.expr_types.get(&call.object.id()),
                Some(Type::Named(name)) if self.generics.parameter_names.contains(name))
        {
            return;
        }
        // Preserve the typed receiver for build-wide dispatch. Direct static
        // calls and constructors deliberately do not enter this set.
        let virtual_call = if let Expr {
            kind: ExprKind::MethodCall { data: call },
            ..
        } = expr
            && !self.is_super_receiver(&call.object)
        {
            self.expr_types.get(&call.object.id()).and_then(|ty| {
                let (Type::Named(name) | Type::Generic(name, _)) = ty else {
                    return None;
                };
                let name = if is_self_type_name(name) && self.local.self_interface.is_some() {
                    self.local.current_class.as_ref().unwrap_or(name)
                } else {
                    name
                };
                let owner = self
                    .symbols
                    .lookup_interface(name)
                    .map(|info| &info.name)
                    .or_else(|| self.symbols.lookup_class(name).map(|info| &info.name))?;
                Some(FunctionId::method(
                    TypeId::from_source_name(owner),
                    &call.method,
                ))
            })
        } else {
            None
        };
        use crate::semantic::call_graph::UnsupportedInitialization;
        let unsupported = self.unsupported_call_initialization(
            expr,
            targets.is_empty(),
            inline_callback,
            virtual_call.is_some(),
        );
        for target in &mut targets {
            *target = self.effect_index.local_target(*target);
        }
        let sites = self.resolved_calls.entry(caller).or_default();
        if targets.is_empty()
            && virtual_call.is_none()
            && !matches!(
                unsupported,
                Some(
                    UnsupportedInitialization::IndirectCall
                        | UnsupportedInitialization::InlineCallback
                )
            )
        {
            sites.unknown_span.get_or_insert(expr.span());
        }
        if let Some(target) = virtual_call {
            sites.virtual_spans.entry(target).or_insert(expr.span());
        }
        // Keep one actual source edge per resolved target, including virtual
        // expansion. Effect witness paths must not lose the dispatch call site.
        for &target in &targets {
            if expr.spawn_keyword().is_none() && sites.spawned_only.contains(&target) {
                sites.call_spans.insert(target, expr.span());
            } else {
                sites.call_spans.entry(target).or_insert(expr.span());
            }
        }
        sites.unsupported_initialization.extend(unsupported);
        sites.virtual_calls.extend(virtual_call);
        sites.has_unknown |= targets.is_empty();
        // Keep canonical IDs in typed call-site/dispatch metadata, but connect
        // the unit effect graph to its source-local body IDs. Otherwise a
        // self call in an imported module queries its own unfinished effects.
        for target in targets {
            sites.record_target(target, expr.spawn_keyword().is_some());
        }
    }

    fn unsupported_call_initialization(
        &self,
        expr: &Expr,
        empty_targets: bool,
        inline_callback: bool,
        virtual_call: bool,
    ) -> Option<crate::semantic::call_graph::UnsupportedInitialization> {
        use crate::semantic::call_graph::UnsupportedInitialization;
        if let Expr {
            kind: ExprKind::StaticCall { data: call },

            id: _call_id,
            ..
        } = expr
        {
            let class = self
                .static_call_classes
                .get(&_call_id.to_owned())
                .map(ToString::to_string)
                .unwrap_or_else(|| call.class.clone());
            self.imported_std_modules
                .get(&class)
                .filter(|module| {
                    // Inspect the borrowed schema, without rebuilding builtin
                    // parameter types at every call site.
                    matches!(crate::stdlib_schema::item(&module.module, &call.method).map(|item| &item.kind),
                        Some(crate::stdlib_schema::StdItemKind::Function { params, .. })
                        if params.iter().any(|ty| matches!(ty, crate::stdlib_schema::StdType::Fn(_, _))))
                })
                .map(|_| UnsupportedInitialization::RuntimeCallback)
        } else if empty_targets {
            Some(if inline_callback {
                UnsupportedInitialization::InlineCallback
            } else if matches!(
                expr,
                Expr {
                    kind: ExprKind::Call { .. },
                    ..
                }
            ) {
                UnsupportedInitialization::IndirectCall
            } else if virtual_call {
                UnsupportedInitialization::UnresolvedVirtualCall
            } else {
                UnsupportedInitialization::UnresolvedCall
            })
        } else {
            None
        }
    }

    /// `LIMIT()` where `LIMIT` is a module-level `const`: a
    /// constant is a value, never a callable function, even though it is
    /// registered in the function namespace.
    pub(super) fn reject_constant_call(
        &mut self,
        name: &str,
        info: &FuncInfo,
        args: &[CallArg],
        span: Span,
    ) -> Type {
        for arg in args {
            self.check_expr(&arg.expr);
        }
        self.push(
            Diagnostic::new(
                Severity::Error,
                ErrorCode::E0201,
                format!(
                    "cannot call constant `{name}` of type `{}`",
                    self.diagnostic_type_name(&info.return_type)
                ),
            )
            .with_label(Label::primary(span, "constants are values, not functions"))
            .with_help(format!("use `{name}` without parentheses")),
        );
        Self::error_type()
    }

    /// The class and type arguments a `new` or static call names, unless a
    /// bare static call resolves to the enclosing class's own receiver. When
    /// that class is a generic template, `check_expr_inner` instantiates it
    /// and checks the call against the instance.
    pub(super) fn generic_class_site<'e>(
        &self,
        expr: &'e Expr,
    ) -> Option<(&'e String, &'e Vec<Type>)> {
        match expr {
            Expr {
                kind: ExprKind::StaticCall { data: c },
                ..
            } if c.type_args.is_empty() && self.enclosing_static_receiver(&c.class).is_some() => {
                None
            }
            Expr {
                kind: ExprKind::StaticCall { data: c },
                ..
            } => Some((&c.class, &c.type_args)),
            _ => None,
        }
    }

    pub(super) fn check_new_with_effects(
        &mut self,
        n: &Construction<'_>,
        class: &str,
        checked: bool,
    ) -> Type {
        let result = self.check_new(n, class, checked);
        if let Type::Named(owner) = &result {
            self.static_call_classes
                .insert(n.id, TypeId::from_source_name(owner));
            self.analysis_calls.insert(
                n.id,
                Some(FunctionId::method(TypeId::from_source_name(owner), "init")),
            );
        }
        if self
            .symbols
            .lookup_class(class)
            .is_some_and(|info| info.constructor.is_some())
        {
            self.record_lock_effect_call(
                FunctionId::method(TypeId::from_source_name(class), "init"),
                n.span,
            );
        }
        result
    }

    fn check_expr_inner(&mut self, expr: &Expr) -> Type {
        if let Some(output) = self.output_function(expr) {
            return self.check_output_call(expr, output);
        }
        if let Expr {
            kind: ExprKind::Var { name },
            span,
            ..
        } = expr
            && self.symbols.lookup_var(name).is_none()
            && (self.generics.functions.contains_key(name)
                || self.generics.classes.contains_key(name))
        {
            self.generic_error(
                *span,
                format!(
                    "generic declaration `{name}` cannot be used as a value without instantiation"
                ),
            );
            return Self::error_type();
        }

        // Reject obsolete syntax before specialization can replace the source
        // class name with a monomorphized name or a recovery-only error marker.
        if let Expr {
            id: _literal_id,
            kind: ExprKind::ObjectLiteral { data: literal },
            span: _literal_span,
            ..
        } = expr
        {
            return self.check_object_literal(Expr {
                span: _literal_span.to_owned(),
                id: _literal_id.to_owned(),
                kind: literal,
            });
        }

        if let Some(construction) = Self::construction(expr) {
            return self.check_constructor_call(&construction);
        }
        if let Some((name, type_args, args)) = self.call_form_class(expr) {
            return self.reject_call_form_construction(expr, &name, type_args, args);
        }
        let generic_class = self.generic_class_site(expr);
        if let Some((name, args)) = generic_class
            && let Some(ty) = self.instantiate_class(name, args, expr.span())
        {
            let Type::Named(name) = &ty else {
                return ty;
            };
            self.generics.objects.insert(expr.id(), name.clone());

            let mut concrete = expr.clone();
            match &mut concrete {
                Expr {
                    kind: ExprKind::StaticCall { data: c },
                    ..
                } => {
                    c.class = name.clone();
                    c.type_args.clear();
                }
                _ => unreachable!(),
            }
            return self.check_expr_inner(&concrete);
        }

        match expr {
            Expr {
                kind: ExprKind::Integer { .. },
                ..
            } => self.check_expr_expecting(expr, &Type::I64),
            Expr {
                kind: ExprKind::Char { .. },
                ..
            } => Type::Char,
            Expr {
                kind: ExprKind::Float { .. },
                ..
            } => Type::F64,
            Expr {
                kind: ExprKind::Bool { .. },
                ..
            } => Type::Bool,
            Expr {
                kind: ExprKind::String { .. },
                ..
            } => Type::String,
            Expr {
                kind: ExprKind::Var { name },
                span,
                ..
            } => self.check_variable_value(expr, name, span),
            Expr {
                kind: ExprKind::Binary { .. },
                ..
            }
            | Expr {
                kind: ExprKind::Unary { .. },
                ..
            } => self.check_operator_tree(expr),
            Expr {
                kind: ExprKind::Call { data: c },
                ..
            } if c.callee == "old"
                && (self.local.contract_post
                    || self.symbols.lookup_func("old").is_none()
                        && self.symbols.lookup_var("old").is_none()) =>
            {
                if !self.local.contract_post || self.local.inside_old {
                    self.contract_error(
                        expr.span(),
                        "old is allowed only in ensures and cannot be nested",
                    );
                    Type::I64
                } else if c.args.len() != 1
                    || c.spawn.is_some()
                    || !c.type_args.is_empty()
                    || c.args[0].mode != CallArgMode::Value
                {
                    self.contract_error(expr.span(), "old requires one value expression");
                    Type::I64
                } else {
                    self.local.inside_old = true;
                    let ty = self.check_expr(&c.args[0]);
                    self.local.inside_old = false;
                    if crate::parser::iter::AstWalk::new(crate::parser::iter::AstEvent::Expr(&c.args[0])).any(|event| matches!(event, crate::parser::iter::AstEvent::Expr(Expr { kind: ExprKind::Var { name }, .. }) if name == "result" || self.local.old_entry_names.get(name).is_none_or(|span| self.symbols.lookup_var(name).is_none_or(|var| var.declaration_span != *span)))) {
                        self.contract_error(expr.span(), "old can only read entry parameters, not result or local binders");
                    }
                    if !matches!(ty, Type::Bool | Type::Char | Type::String)
                        && ty.integer_layout().is_none()
                    {
                        self.contract_error(expr.span(), "old requires an integer, bool, char or String value; whole mutable objects are unsupported");
                    }
                    ty
                }
            }
            Expr {
                id: _c_id,
                kind: ExprKind::Call { data: c },
                span: _c_span,
                ..
            } if matches!(c.callee.as_str(), "forall" | "exists") => self.check_quantifier(Expr {
                span: _c_span.to_owned(),
                id: _c_id.to_owned(),
                kind: c,
            }),
            Expr {
                kind: ExprKind::Call { data: c },
                span: _c_span,
                id: _c_id,
                ..
            } => self.check_named_call(Expr {
                span: _c_span.to_owned(),
                id: _c_id.to_owned(),
                kind: c,
            }),
            Expr {
                kind:
                    ExprKind::FieldAccess {
                        object: obj,
                        field: field_name,
                    },
                span,
                ..
            } => {
                let obj_ty = self.check_expr(obj);
                self.resolve_field(&obj_ty, field_name, *span, true, "read")
            }
            Expr {
                kind: ExprKind::MethodCall { data: m },
                span: _m_span,
                id: _m_id,
                ..
            } => self.check_method_call_expecting(
                Expr {
                    span: _m_span.to_owned(),
                    id: _m_id.to_owned(),
                    kind: m,
                },
                None,
                false,
            ),
            Expr {
                id: _s_id,
                kind: ExprKind::StaticCall { data: s },
                span: _s_span,
                ..
            } if self.is_static_field_call(Expr {
                span: _s_span.to_owned(),
                id: _s_id.to_owned(),
                kind: s,
            }) =>
            {
                self.resolve_static_field_read(&s.class, &s.method, _s_span.to_owned(), expr.id())
            }
            Expr {
                kind: ExprKind::StaticCall { data: s },
                span: _s_span,
                id: _s_id,
                ..
            } => self.check_static_call(
                Expr {
                    span: _s_span.to_owned(),
                    id: _s_id.to_owned(),
                    kind: s,
                },
                CallContext::default(),
            ),
            Expr {
                kind: ExprKind::StaticField { data: s },
                span: _s_span,
                ..
            } => self.resolve_static_field_read(&s.class, &s.field, _s_span.to_owned(), expr.id()),
            Expr {
                kind: ExprKind::New { .. },
                ..
            } => unreachable!("construction handled above"),
            Expr {
                id: _o_id,
                kind: ExprKind::ObjectLiteral { data: o },
                span: _o_span,
                ..
            } => self.check_object_literal(Expr {
                span: _o_span.to_owned(),
                id: _o_id.to_owned(),
                kind: o,
            }),
            Expr {
                id: _s_id,
                kind: ExprKind::Select { data: s },
                span: _s_span,
                ..
            } => {
                self.record_direct_lock_effect(
                    _s_span.to_owned(),
                    "select",
                    LockEffectKind::Suspend,
                );
                self.check_select(Expr {
                    span: _s_span.to_owned(),
                    id: _s_id.to_owned(),
                    kind: s,
                });
                Type::Void
            }
            Expr {
                kind: ExprKind::Print { expr: arg, newline },
                ..
            } => self.check_print_expr(arg, OutputBuiltin::from_newline(*newline)),
            Expr {
                id: _t_id,
                kind: ExprKind::Ternary { data: t },
                span: _t_span,
                ..
            } => self.check_ternary_expr(
                Expr {
                    span: _t_span.to_owned(),
                    id: _t_id.to_owned(),
                    kind: t,
                },
                None,
                false,
            ),
            Expr {
                id: _r_id,
                kind: ExprKind::Range { data: r },
                span: _r_span,
                ..
            } => self.check_range(Expr {
                span: _r_span.to_owned(),
                id: _r_id.to_owned(),
                kind: r,
            }),
            Expr {
                kind: ExprKind::Lambda { data: l },
                span: _l_span,
                id: _l_id,
                ..
            } => self.check_lambda(Expr {
                span: _l_span.to_owned(),
                id: _l_id.to_owned(),
                kind: l,
            }),
            Expr {
                kind: ExprKind::Match { data: m },
                span: _m_span,
                id: _m_id,
                ..
            } => self.check_match_expr(
                Expr {
                    span: _m_span.to_owned(),
                    id: _m_id.to_owned(),
                    kind: m,
                },
                None,
                false,
            ),
            Expr {
                kind: ExprKind::TryPropagate { expr: inner },
                span,
                ..
            } => self.check_try_propagate(inner, *span),
            Expr {
                kind: ExprKind::ArrayLiteral { elements },
                span: _span,
                id,
                ..
            } => self.check_array_literal(elements, *id),
            Expr {
                kind: ExprKind::Index { array: arr, index },
                span,
                ..
            } => self.check_index(arr, index, *span),
        }
    }

    fn check_variable_value(&mut self, expr: &Expr, name: &str, span: &Span) -> Type {
        if name == "this" {
            self.push_legacy_this_error(*span);
            return Type::Void;
        }
        // Local variable?
        if let Some(info) = self.symbols.lookup_var(name) {
            if matches!(info.ty, Type::Fn(..) | Type::Closure(..)) {
                self.local
                    .capture_flow
                    .reads
                    .insert(*span, info.declaration_span);
                if matches!(info.ty, Type::Closure(..))
                    && self
                        .local
                        .current_capture_declarations
                        .contains(&info.declaration_span)
                {
                    self.local
                        .capture_flow
                        .origins
                        .entry(info.declaration_span)
                        .or_insert_with(|| super::capture_flow::Origin {
                            binding: None,
                            label: std::rc::Rc::new(Label::secondary(
                                info.declaration_span,
                                format!("captured variable `{name}` has task-local function type"),
                            )),
                        });
                }
            }
            if let Some(cause) = self
                .local
                .capture_bindings
                .get(&info.declaration_span)
                .and_then(Option::as_ref)
                .cloned()
            {
                self.local.callable_causes.insert(*span, cause);
            } else {
                self.local.callable_causes.remove(span);
            }
            if let Some(uses) = self.local.inferred_maps.get_mut(&info.declaration_span) {
                uses.push(expr.id());
                self.local.pending_map_uses.insert(expr.id());
            }
            return info.ty.clone();
        }
        // Named function used as a value: `apply(10, double)` where `double: fn(...)`
        if let Some(info) = self.symbols.lookup_func(name) {
            // A module-level `const` is a value of its declared type,
            // inlined by lowering.
            if info.constant.is_some() {
                return info.return_type.clone();
            }
            let ret = info.return_type.clone();
            let params: Vec<_> = info
                .param_infos
                .iter()
                .map(|param| param.ty.clone().with_parameter_mode(&param.mode))
                .collect();
            // A builtin is lowered inline at each call site, so it has no
            // address to take. Builtins are the functions without a source
            // declaration; a few are defined as real functions.
            let std_target = self.std_function_target(name);
            let not_addressable = if std_target.is_none()
                && info.declaration_span == Span::dummy()
                && !crate::semantic::intrinsics::ADDRESSABLE_BUILTINS.contains(&name)
            {
                Some("a builtin function")
            } else {
                None
            };
            if let Some(kind) = not_addressable {
                self.reject_builtin_function_value(name, kind, &params, *span);
                // The type the call would have, so uses of the
                // value do not report follow-on errors.
                return Type::Fn(params, Box::new(ret));
            }
            let builtin = (std_target.is_none()
                && info.declaration_span == Span::dummy()
                && info.module_path.is_none())
            .then(|| crate::semantic::intrinsics::FreeBuiltin::from_name(name))
            .flatten();
            if let Some(builtin) = builtin {
                self.builtin_calls.record_free(expr.id(), builtin);
            }
            let target = std_target.unwrap_or_else(|| {
                builtin.map_or_else(
                    || FunctionId::free_from_source_name(name),
                    crate::semantic::intrinsics::FreeBuiltin::function_id,
                )
            });
            if std_target.is_some() {
                self.analysis_calls.insert(expr.id(), Some(target));
            }
            let arity = params.len();
            let ty = Type::Fn(params, Box::new(ret));
            self.record_function_value(Some(target), arity, *span, &ty);
            return ty;
        }
        // Give a specialized error for receiver keywords used outside instance methods.
        if name == "self" {
            let diag = if self.local.in_static_method {
                let where_ = self
                    .local
                    .current_class
                    .as_deref()
                    .map(|c| format!(" `{}`", c))
                    .unwrap_or_default();
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0550,
                    format!("`self` is not available in static method{}", where_),
                )
                .with_label(Label::primary(*span, "`self` in a static method"))
                .with_help("static methods have no receiver; use an instance method instead")
            } else if self.local.in_static_initializer {
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0550,
                    "`self` is not available in a static property initializer",
                )
                .with_label(Label::primary(*span, "`self` in static initializer"))
                .with_help("static initializers run before any instance exists")
            } else {
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0550,
                    "`self` can only be used inside an instance method",
                )
                .with_label(Label::primary(*span, "`self` used outside instance method"))
                .with_help("declare the method without `static` to make it an instance method")
            };
            self.push(diag);
            return Type::Void;
        }
        if name == "super" {
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0550,
                    "`super` is not a value",
                )
                .with_label(Label::primary(*span, "`super` used as a value"))
                .with_help(
                    "call a base-class method with `super.method(...)`, or read fields through `self`",
                ),
            );
            return Self::error_type();
        }
        if self.report_contextless_variant(name, *span) {
            return Self::error_type();
        }
        if OutputBuiltin::from_name(name).is_some()
            || self.imported_output_functions.contains_key(name)
        {
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E1001,
                    "a polymorphic output function needs a concrete callback signature",
                )
                .with_label(Label::primary(*span, "argument type is not specified"))
                .with_help(format!(
                    "wrap the function in a typed lambda, for example `|value: i64| {name}(value)`"
                )),
            );
            return Self::error_type();
        }
        self.push(
            Diagnostic::new(
                Severity::Error,
                ErrorCode::E0350,
                format!("cannot find variable `{}`", name),
            )
            .with_label(Label::primary(*span, "not found in this scope")),
        );
        // The error type suppresses cascades: a use of the missing name
        // must not be judged as some guessed type.
        Self::error_type()
    }

    /// Resolve a standard item import after ordinary lexical/declaration shadowing.
    fn std_function_target(&self, name: &str) -> Option<FunctionId> {
        let info = self.symbols.lookup_func(name)?;
        if info.declaration_span != Span::dummy() || info.module_path.is_some() {
            return None;
        }
        let (module, item) = self.imported_std_functions.get(name)?;
        Some(crate::semantic::intrinsics::std_function_id(module, item))
    }

    /// Free builtins without a fixed callable implementation have no standalone address.
    pub(super) fn reject_builtin_function_value(
        &mut self,
        name: &str,
        kind: &str,
        params: &[Type],
        span: Span,
    ) {
        let args = (0..params.len())
            .map(|i| format!("a{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let typed = params
            .iter()
            .enumerate()
            .map(|(i, ty)| format!("a{i}: {}", self.diagnostic_type_name(ty)))
            .collect::<Vec<_>>()
            .join(", ");
        self.push(
            Diagnostic::new(
                Severity::Error,
                ErrorCode::E1001,
                format!("`{name}` is {kind} and cannot be used as a function value"),
            )
            .with_label(Label::primary(span, "named here as a value"))
            .with_help(format!(
                "wrap the call in a lambda instead: `|{typed}| {name}({args})`"
            )),
        );
    }

    fn check_quantifier(&mut self, c: Expr<&CallExpr>) -> Type {
        if c.args.len() != 3 || !c.type_args.is_empty() {
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E2631,
                    "quantifiers require two i64 bounds and one predicate binder",
                )
                .with_label(Label::primary(c.span, "unsupported quantified expression")),
            );
            return Self::error_type();
        }
        self.reject_reference_args(&c.callee, &c.args);
        for bound in &c.args[..2] {
            if self.check_expr(&bound.expr) != Type::I64 {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E2631,
                        "quantifier bounds must have type i64",
                    )
                    .with_label(Label::primary(bound.span, "invalid bound")),
                );
            }
        }
        let Expr {
            kind: ExprKind::Lambda { data: predicate },
            span: _predicate_span,
            ..
        } = &c.args[2].expr
        else {
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E2631,
                    "quantifier predicate must be an expression-bodied |index:i64| binder",
                )
                .with_label(Label::primary(c.args[2].span, "invalid predicate")),
            );
            return Self::error_type();
        };
        if predicate.params.len() != 1
            || predicate.params[0]
                .ty
                .as_ref()
                .is_some_and(|ty| *ty != Type::I64)
            || predicate
                .return_type
                .as_ref()
                .is_some_and(|ty| *ty != Type::Bool)
        {
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E2631,
                    "quantifier predicate requires one i64 binder and a bool result",
                )
                .with_label(Label::primary(
                    _predicate_span.to_owned(),
                    "invalid predicate signature",
                )),
            );
            return Self::error_type();
        }
        let LambdaBody::Expr(body) = &predicate.body else {
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E2631,
                    "quantifier predicates must be expression-bodied",
                )
                .with_label(Label::primary(
                    _predicate_span.to_owned(),
                    "unsupported predicate body",
                )),
            );
            return Self::error_type();
        };
        self.symbols.push_scope();
        self.define_var(
            predicate.params[0].name.clone(),
            VarInfo {
                ty: Type::I64,
                mutable: false,
                is_param: false,
                declaration_span: predicate.params[0].span,
            },
        );
        let ty = self.check_expr(body);
        self.symbols.pop_scope();
        if ty != Type::Bool {
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E2631,
                    "quantifier predicate must have type bool",
                )
                .with_label(Label::primary(body.span(), "invalid predicate result")),
            );
        }
        Type::Bool
    }

    fn check_named_call(&mut self, c: Expr<&CallExpr>) -> Type {
        // Lexical value bindings win over module/free-function names.
        // Looking up the free function first silently compiled
        // `let f = |...| ...; f(...)` as a direct call when a top-level
        // `fn f` also existed.
        self.note_spawned_call(c.id, c.spawn);
        if let Some(var_info) = self.symbols.lookup_var(&c.callee).cloned() {
            if !c.type_args.is_empty() {
                self.generic_error(
                    c.span,
                    format!(
                        "function value `{}` does not accept type arguments",
                        c.callee
                    ),
                );
            }
            match &var_info.ty {
                // Both callable types are called the same way in source; they differ only in what codegen
                //
                // has to load first.
                Type::Fn(param_types, ret) | Type::Closure(param_types, ret) => {
                    self.local
                        .capture_flow
                        .calls
                        .insert(c.span, var_info.declaration_span);
                    if param_types.len() != c.args.len() {
                        self.push(
                            Diagnostic::new(
                                Severity::Error,
                                ErrorCode::E0201,
                                format!(
                                    "function value `{}` takes {} argument(s) but {} were supplied",
                                    c.callee,
                                    param_types.len(),
                                    c.args.len()
                                ),
                            )
                            .with_label(Label::primary(c.span, "wrong number of arguments")),
                        );
                    }
                    let params = value_param_infos(param_types);
                    self.check_call_args_against_param_infos(&params, &c.args, false);
                    self.check_spawn_captures(c.id, &params, &c.args);
                    return ret.as_ref().clone();
                }
                ty => {
                    for arg in &c.args {
                        self.check_expr(&arg.expr);
                    }
                    if Self::contains_error_type(ty) {
                        return Self::error_type();
                    }
                    self.push(
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E0201,
                            format!(
                                "cannot call value `{}` of type `{}`",
                                c.callee,
                                self.diagnostic_type_name(ty)
                            ),
                        )
                        .with_label(Label::primary(c.span, "this binding is not a function")),
                    );
                    return Type::Void;
                }
            }
        }

        if let Some(ty) = self.check_generic_call(c, CallContext::default()) {
            return ty;
        }
        // `Class::method<T>(..)` parses like a qualified generic function call.
        if !c.type_args.is_empty()
            && let Some((qualifier, method)) = QualifiedName::new(&c.callee).split_last()
            && let Some(class) = self.resolve_static_call_class_quiet(qualifier)
            && self.symbols.lookup_class(&class).is_some()
        {
            return self.resolve_static_call(
                qualifier,
                &[],
                (method, &c.type_args),
                &c.args,
                (c.id, c.span, c.span),
                CallContext::default(),
            );
        }
        if !c.type_args.is_empty() {
            self.generic_error(
                c.span,
                format!("function `{}` does not accept type arguments", c.callee),
            );
        }
        // Name resolution has already excluded local and generic bindings.
        // A real declaration (including a constant/import) wins over every builtin.
        let builtin = (self.std_function_target(&c.callee).is_none()
            && self.symbols.lookup_func(&c.callee).is_none_or(|info| {
                info.declaration_span == Span::dummy() && info.module_path.is_none()
            }))
        .then(|| crate::semantic::intrinsics::FreeBuiltin::from_name(&c.callee))
        .flatten();
        if let Some(builtin) = builtin {
            self.builtin_calls.record_free(c.id, builtin);
        }
        use crate::semantic::intrinsics::FreeBuiltin;
        if let Some(f) = builtin.filter(|f| f.interpolates(c.args.len())) {
            self.check_interpolation(c, f.name());
            return f.result();
        }

        // Direct call to a named function.
        if let Some(info) = self.symbols.lookup_func(&c.callee).cloned() {
            if info.constant.is_some() {
                return self.reject_constant_call(&c.callee, &info, &c.args, c.span);
            }
            if info.params.len() != c.args.len() {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0201,
                        format!(
                            "function `{}` takes {} argument(s) but {} were supplied",
                            c.callee,
                            info.params.len(),
                            c.args.len()
                        ),
                    )
                    .with_label(Label::primary(c.span, "wrong number of arguments")),
                );
            }
            if info.foreign {
                self.check_foreign_call(c.id, c.span);
            }
            self.check_call_args_against_param_infos(&info.param_infos, &c.args, false);
            self.check_spawn_captures(c.id, &info.param_infos, &c.args);
            self.record_sending_call(c.id, &info, &c.args);
            if builtin.is_some_and(FreeBuiltin::suspends) && c.spawn.is_none() {
                let operation = builtin
                    .expect("the preceding guard selected a suspending builtin")
                    .name();
                self.record_direct_lock_effect(c.span, operation, LockEffectKind::Suspend);
            }
            if let Some(operation) = self.imported_blocking_std_functions.get(&c.callee).copied() {
                self.record_direct_lock_effect(c.span, operation, LockEffectKind::Block);
            }
            self.record_spawnable_lock_effect_call(
                builtin.map_or_else(
                    || FunctionId::free_from_source_name(&c.callee),
                    FreeBuiltin::function_id,
                ),
                c.span,
                c.spawn.is_some(),
            );
            return function_call_return_type(&info);
        }

        // Join is variadic, but still resolved after local/imported/user
        // functions. Parser spelling never determines its semantic identity.
        if builtin == Some(FreeBuiltin::Join) {
            self.reject_reference_args("join", &c.args);
            let mut outputs = Vec::with_capacity(c.args.len());
            for arg in &c.args {
                let task = self.check_expr(&arg.expr);
                if let Some(output) = builtin_types::unary_arg(&task, B::Task) {
                    outputs.push(output.clone());
                } else {
                    self.push(
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E0201,
                            "join expects task arguments",
                        )
                        .with_label(Label::primary(arg.span, "expected Task<T>")),
                    );
                    outputs.push(Self::error_type());
                }
            }
            if outputs.is_empty() {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0201,
                        "join expects at least one task",
                    )
                    .with_label(Label::primary(c.span, "missing task argument")),
                );
                return Self::error_type();
            }
            self.builtin_calls.record(
                c.id,
                crate::semantic::intrinsics::BuiltinMethod::Intrinsic(Intrinsic::TaskJoin),
                c.args.len(),
                c.args.len(),
            );
            if c.spawn.is_none() {
                self.record_direct_lock_effect(c.span, "join", LockEffectKind::Suspend);
            }
            return if outputs.len() == 1 {
                outputs
                    .pop()
                    .expect("single-result join has exactly one output type")
            } else {
                self.normalize_type(
                    &Type::Generic(crate::parser::tuples::name(outputs.len()), outputs),
                    c.span,
                )
            };
        }

        // Prelude constructors can infer their payload without an outer
        // annotation, just like the qualified Result::Ok/Err forms.
        let inferred_enum = match c.callee.as_str() {
            "Ok" | "Err" => Some(B::Result.source_name()),
            _ => None,
        };
        if let Some(name) = inferred_enum
            && self.prelude_variant_name_is_unshadowed(&c.callee)
            && self
                .symbols
                .lookup_enum(name)
                .is_some_and(|info| info.name == name)
        {
            let ty = self.resolve_static_call(
                name,
                &[],
                (&c.callee, &[]),
                &c.args,
                (c.id, c.span, c.span),
                CallContext::default(),
            );
            self.enum_variant_resolutions.insert(c.id, name.to_string());
            return ty;
        }

        if self.report_contextless_variant(&c.callee, c.span) {
            for arg in &c.args {
                self.check_expr(&arg.expr);
            }
            return Self::error_type();
        }
        let mut diagnostic = Diagnostic::new(
            Severity::Error,
            ErrorCode::E0350,
            format!("cannot find function `{}`", c.callee),
        )
        .with_label(Label::primary(c.span, "not found in this scope"));
        if let Some(name) = self.similar_function_name(&c.callee) {
            diagnostic = diagnostic.with_help(format!("did you mean `{name}`?"));
        }
        self.push(diagnostic);
        Type::Void
    }

    /// A visible free function whose name is a likely typo of `callee`, or
    /// the leading word of it (`yield_now` -> `yield`).
    fn similar_function_name(&self, callee: &str) -> Option<String> {
        let names: Vec<_> = self
            .symbols
            .functions
            .keys()
            .filter(|id| id.namespace().is_none() && id.owner().is_none() && !id.is_lambda())
            .map(|id| id.name())
            // Output builtins are resolved outside the function table.
            .chain(["print", "println", "eprint", "eprintln"].map(std::sync::Arc::<str>::from))
            .filter(|name| {
                name.as_ref() != callee
                    && name.starts_with(|c: char| c.is_ascii_alphabetic())
                    && name.len().abs_diff(callee.len()) <= 2
                    || callee.split('_').next() == Some(name.as_ref())
            })
            .collect();
        if let Some(name) = super::diagnostics::suggest_similar_name(callee, names.iter()) {
            return Some(name);
        }
        let head = callee
            .split('_')
            .next()
            .filter(|head| head.len() >= 3 && *head != callee)?;
        names
            .iter()
            .find(|name| name.as_ref() == head)
            .map(|name| name.to_string())
    }

    pub(super) fn check_print_expr(&mut self, arg: &Expr, output: OutputBuiltin) -> Type {
        let arg_ty = self.check_expr(arg);
        let display_type = if matches!(&arg_ty, Type::Named(name) if is_self_type_name(name)) {
            self.local.self_interface.as_ref().unwrap_or(&arg_ty)
        } else {
            &arg_ty
        };
        // Scalars keep the allocation-free compiler path. Composite values
        // reuse the ordinary checked display method, including its effect edge.
        if matches!(
            &arg_ty,
            Type::Array(_) | Type::FixedArray(..) | Type::Named(_) | Type::Generic(..)
        ) && !Self::contains_error_type(&arg_ty)
            && (matches!(&arg_ty, Type::Array(_) | Type::FixedArray(..))
                || MethodName::ToString.lookup(&arg_ty).identity().is_some()
                || self.type_declares_method(display_type, "to_string"))
        {
            let id = *self
                .output_conversions
                .entry(arg.id())
                .or_insert_with(ExprId::fresh);
            let call = MethodCallExpr {
                // The receiver was already evaluated and checked. Its identity,
                // type and source span are enough for zero-argument display;
                // preserve self/name identity without cloning a nested subtree.
                object: match arg {
                    Expr {
                        kind: ExprKind::Var { .. },
                        ..
                    } => arg.clone(),
                    _ => Expr {
                        kind: ExprKind::Var {
                            name: "$output_value".into(),
                        },
                        span: arg.span(),
                        id: arg.id(),
                    },
                },
                method: "to_string".into(),
                type_args: Vec::new(),
                args: vec![],
                spawn: None,
                chain_start: None,
            };
            let previous = self.local.implicit_display_span.replace(arg.span());
            let result = self.check_receiver_method_call(
                &arg_ty,
                Expr {
                    span: arg.span(),
                    id,
                    kind: &call,
                },
            );
            self.local.implicit_display_span = previous;
            self.expr_types.insert(id, result.clone());
            let conversion = Expr {
                span: arg.span(),
                id,
                kind: ExprKind::MethodCall {
                    data: Box::new(call),
                },
            };
            self.record_array_access(&conversion, &result);
            self.record_resolved_call(&conversion);
            if result == Type::String || Self::contains_error_type(&result) {
                return Type::Void;
            }
        }
        if !matches!(
            &arg_ty,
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
                | Type::Never
        ) && !Self::contains_error_type(&arg_ty)
        {
            let fn_name = output.name();
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E1402,
                    format!(
                        "cannot {fn_name} a value of type `{}`",
                        self.diagnostic_type_name(&arg_ty)
                    ),
                )
                .with_label(Label::primary(
                    arg.span(),
                    "expected a scalar, String, or a value with a to_string() method returning String",
                ))
                .with_help(
                    "convert the value first, e.g. with `match`, `.to_string()`, or `format`",
                ),
            );
        }
        Type::Void
    }

    fn check_ternary_condition(&mut self, condition: &Expr, checked: bool) {
        let part = super::body::FailedCheck::Condition(condition.id());
        if checked {
            self.reuse_check_failure(part);
            return;
        }
        let errors_before = self.error_generation;
        let cond_ty = self.check_expr(condition);
        if cond_ty != Type::Bool
            && self.error_generation == errors_before
            && !Self::contains_error_type(&cond_ty)
        {
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0201,
                    format!(
                        "if-expression condition must be `bool`, found `{}`",
                        self.diagnostic_type_name(&cond_ty)
                    ),
                )
                .with_label(Label::primary(
                    condition.span(),
                    format!(
                        "expected `bool`, found `{}`",
                        self.diagnostic_type_name(&cond_ty)
                    ),
                )),
            );
        }
        if self.error_generation != 0 {
            self.record_check_failure(part, self.error_generation != errors_before);
        }
    }

    pub(super) fn check_ternary_expr(
        &mut self,
        t: Expr<&TernaryExpr>,
        expected: Option<&Type>,
        checked: bool,
    ) -> Type {
        self.check_ternary_condition(&t.condition, checked);
        self.local.array_access.fork();
        let then_ty = match expected {
            Some(ty) => self.check_argument_expecting(&t.then_expr, ty, checked),
            None => self.check_branch_value(&t.then_expr),
        };
        self.local.array_access.arm();
        let else_ty = match expected {
            Some(ty) => self.check_argument_expecting(&t.else_expr, ty, checked),
            None => self.check_branch_value(&t.else_expr),
        };
        self.local.array_access.join();
        // Later child checks may refine the first branch's recorded type.
        let then_ty = self.refreshed_array_type(&t.then_expr, then_ty);
        let else_ty = self.refreshed_array_type(&t.else_expr, else_ty);
        let unified = if expected.is_some_and(crate::semantic::generic_inference::has_enum_hole) {
            match (&then_ty, &else_ty) {
                (Type::Never, _) => Some(else_ty.clone()),
                (_, Type::Never) => Some(then_ty.clone()),
                _ => crate::semantic::generic_inference::merge_enum_holes(&then_ty, &else_ty),
            }
        } else {
            self.unify_ternary_types(&then_ty, &else_ty)
                .or_else(|| self.unify_to_expected(expected, &then_ty, &else_ty))
        };
        if let Some(unified_ty) = unified {
            if expected.is_none() {
                self.resolve_generic_values([&t.then_expr, &t.else_expr], &unified_ty);
                self.resolve_empty_array_expressions(&[&t.then_expr, &t.else_expr], &unified_ty);
            }
            self.validate_type(&unified_ty, t.span);
            unified_ty
        } else {
            let mut diagnostic = Diagnostic::new(
                Severity::Error,
                ErrorCode::E0201,
                format!(
                    "ternary branches have incompatible types: `{}` and `{}`",
                    self.diagnostic_type_name(&then_ty),
                    self.diagnostic_type_name(&else_ty)
                ),
            )
            .with_label(Label::primary(
                t.else_expr.span(),
                format!(
                    "expected `{}`, found `{}`",
                    self.diagnostic_type_name(&then_ty),
                    self.diagnostic_type_name(&else_ty)
                ),
            ))
            .with_label(Label::secondary(
                t.then_expr.span(),
                format!(
                    "this branch has type `{}`",
                    self.diagnostic_type_name(&then_ty)
                ),
            ));
            if expected.is_none() {
                diagnostic = diagnostic.with_help(self.common_supertype_help(&then_ty, &else_ty));
            }
            self.push(diagnostic);
            Type::Void
        }
    }

    /// Record direct built-in waits using the receiver's checked type. This is
    /// shared by the transitive helper summary and the direct lock-body scan:
    /// a user class that happens to name a method `send` must stay effect-free.
    fn record_builtin_lock_effect(
        &mut self,
        intrinsic: Option<Intrinsic>,
        call: Expr<&MethodCallExpr>,
    ) {
        let effect = intrinsic.and_then(|id| match id {
            Intrinsic::CellGet => Some(("BlockingCell.get", LockEffectKind::Block)),
            Intrinsic::CellSet => Some(("BlockingCell.set", LockEffectKind::Block)),
            Intrinsic::RwCellRead => Some(("BlockingRwCell.read", LockEffectKind::Block)),
            Intrinsic::RwCellWrite => Some(("BlockingRwCell.write", LockEffectKind::Block)),
            _ => id.wait_name().map(|name| (name, LockEffectKind::Suspend)),
        });
        if let Some((operation, kind)) = effect
            && !(call.spawn.is_some() && kind == LockEffectKind::Suspend)
        {
            self.record_direct_lock_effect(call.span, operation, kind);
        }
    }

    /// Synchronous compatibility file APIs execute on the current native
    /// worker. Their `_async` counterparts only create a Task here and suspend
    /// later when joined, so they are intentionally absent.
    fn record_static_builtin_lock_effect(&mut self, call: Expr<&StaticCallExpr>) {
        let Some(target) = self.static_method_effect_id(&call.class, &call.method) else {
            return;
        };
        let Some(module) = crate::semantic::intrinsics::std_function_module(target) else {
            return;
        };
        if let Some(operation) = crate::stdlib_schema::item(module, &call.method)
            .and_then(|item| item.blocking_operation)
        {
            self.record_direct_lock_effect(call.span, operation, LockEffectKind::Block);
        }
    }

    pub(super) fn check_range(&mut self, range: Expr<&RangeExpr>) -> Type {
        // A range is a first-class `Range<i64>` value. Its bounds are checked
        // normally; a nested range bound surfaces as a non-`i64` bound below.
        let start_ty = self.check_expr(&range.start);
        let end_ty = self.check_expr(&range.end);

        // Judge each bound independently: an unresolved bound cannot justify
        // a mismatch, but must not hide a real error on the opposite bound.
        if (start_ty != Type::I64 && !Self::contains_error_type(&start_ty))
            || (end_ty != Type::I64 && !Self::contains_error_type(&end_ty))
        {
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0201,
                    format!(
                        "range bounds must be `i64`, found `{}` and `{}`",
                        self.diagnostic_type_name(&start_ty),
                        self.diagnostic_type_name(&end_ty)
                    ),
                )
                .with_label(Label::primary(range.span, "range bounds must be `i64`")),
            );
        }

        range_type()
    }

    pub(super) fn check_method_call_expecting(
        &mut self,
        m: Expr<&MethodCallExpr>,
        expected_receiver: Option<&Type>,
        checked: bool,
    ) -> Type {
        self.note_spawned_call(m.id, m.spawn);
        // `.` is instance member access; module items use `::`. Using
        // `math.add(..)` on a module is an error that points at `::`.
        if let Expr {
            kind: ExprKind::Var { name },
            ..
        } = &m.object
            && self.symbols.lookup_var(name).is_none()
            && self.symbols.lookup_module(name).is_some()
        {
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0835,
                    format!("`{name}` is a module; use `::` to access its items"),
                )
                .with_label(Label::primary(m.span, "module accessed with `.`"))
                .with_help(format!(
                    "write `{name}::{method}(...)` instead of `{name}.{method}(...)`",
                    method = m.method
                )),
            );
            return Type::Void;
        }
        if let Expr {
            kind: ExprKind::Var { .. },
            span: super_span,
            ..
        } = &m.object
            && self.is_super_receiver(&m.object)
        {
            return self.check_super_method_call(m, *super_span);
        }
        let mut obj_ty = match expected_receiver {
            Some(expected) => self.check_argument_expecting(&m.object, expected, checked),
            // A method can resolve an omitted enum parameter (for example
            // `Result::Ok(1).and_then(f)`). Nested argument expressions still
            // use the ordinary inference boundary.
            None => self.check_branch_value(&m.object),
        };
        if let Some(result) = self.infer_empty_array_method(m, &mut obj_ty) {
            return result;
        }
        if Self::contains_error_type(&obj_ty) {
            for arg in &m.args {
                self.check_expr(&arg.expr);
            }
            return Self::error_type();
        }
        let references = self.analysis_symbols.references.len();
        let errors = self.error_generation;
        let result = self.check_receiver_method_call(&obj_ty, m);
        self.record_builtin_method_use(m, references, errors, &result);
        result
    }

    /// No bound of the type parameter declares the method. Name the bounds
    /// it has, an interface that declares the method, and the function
    /// parameter that would carry the operation instead.
    fn explain_parameter_method(
        &self,
        diagnostic: Diagnostic,
        parameter: &str,
        method: &str,
    ) -> Diagnostic {
        // The alphabetically first owner keeps the suggestion deterministic.
        let owner = self
            .symbols
            .interfaces
            .values()
            .filter_map(|info| {
                let found = info.methods.get(method).filter(|m| !m.is_static)?;
                Some((info, found))
            })
            .min_by_key(|(info, _)| info.name.as_str());
        let bounds = self
            .generics
            .parameter_bounds
            .get(parameter)
            .filter(|bounds| !bounds.is_empty())
            .map(|bounds| {
                bounds
                    .iter()
                    .map(|ty| format!("`{}`", self.diagnostic_type_name(ty)))
                    .collect::<Vec<_>>()
                    .join(", ")
            });
        let diagnostic = diagnostic.with_note(match &bounds {
            Some(bounds) => format!(
                "`{parameter}` supports the operations valid for every type, and the methods of its bounds {bounds}; none of them declares `{method}`"
            ),
            None => format!(
                "`{parameter}` has no bounds, so it only supports operations valid for every type"
            ),
        });
        match owner {
            Some((interface, info)) => {
                let bound = if interface.type_params.is_empty() {
                    interface.name.clone()
                } else {
                    format!("{}<{}>", interface.name, vec![parameter; interface.type_params.len()].join(", "))
                };
                let params = info
                    .params
                    .iter()
                    .map(|ty| self.diagnostic_type_name(ty))
                    .collect::<Vec<_>>();
                let params = std::iter::once(parameter.to_string())
                    .chain(params)
                    .collect::<Vec<_>>()
                    .join(", ");
                let result = self.diagnostic_type_name(&info.return_type);
                diagnostic.with_help(format!(
                    "add an interface bound, as in `<{parameter}: {bound}>`, so `{method}` resolves through `{}`; or pass the operation as a parameter, as in `{method}: fn({params}) -> {result}`",
                    interface.name
                ))
            }
            None => diagnostic.with_help(format!(
                "declare an interface with `{method}` and bound `{parameter}` by it, as in `<{parameter}: HasMethod>`, or pass the operation as a function parameter, as in `{method}: fn({parameter}) -> R`"
            )),
        }
    }

    /// Member calls on an already-checked, non-error receiver.
    pub(super) fn check_receiver_method_call(
        &mut self,
        obj_ty: &Type,
        m: Expr<&MethodCallExpr>,
    ) -> Type {
        if let Type::Named(owner) = obj_ty
            && let Some((name, info)) = self.native_member(owner, &m.method, true)
        {
            return self.check_native_member(m.id, m.span, name, info, &m.args, true);
        }
        if let Type::Named(name) = obj_ty
            && self.generics.parameter_names.contains(name)
        {
            match self.bounded_parameter_method(name, m.method.as_str()) {
                super::bounds::BoundMethod::Found(owner, method) => {
                    if method.receiver_mutable {
                        self.local.array_access.require_access(
                            m.object.id(),
                            m.span,
                            super::array_access::AccessReason::MutableReference,
                        );
                    }
                    // A bound's method, with the parameter as `Self`. The
                    // reference names the interface declaration, so refs and
                    // rename of the interface method reach this call; each
                    // instance resolves the concrete method statically.
                    return self.resolve_declared_interface_method(
                        &owner,
                        &method,
                        m.id,
                        (m.method.as_str(), &m.type_args),
                        &m.args,
                        m.span,
                    );
                }
                super::bounds::BoundMethod::Ambiguous(owners)
                    if self.generics.rejected_parameter_methods.insert(m.span) =>
                {
                    let diagnostic = Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0201,
                        format!(
                            "method `{}` on type parameter `{name}` is declared by more than one bound: {}",
                            m.method,
                            owners
                                .iter()
                                .map(|owner| format!("`{owner}`"))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                    )
                    .with_label(Label::primary(m.span, "ambiguous bound method"))
                    .with_help("keep one bound that declares this method; a type has one method of each name, so it cannot satisfy both");
                    self.push(diagnostic);
                    for arg in &m.args {
                        self.check_expr(&arg.expr);
                    }
                    return Self::error_type();
                }
                _ => {}
            }
            if self.generics.rejected_parameter_methods.insert(m.span) {
                let mut diagnostic = Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0350,
                    format!("type parameter `{name}` has no method `{}`", m.method),
                )
                .with_label(Label::primary(m.span, "unknown method on a type parameter"));
                self.label_receiver_call_origin(&mut diagnostic, &m.object, obj_ty);
                let diagnostic = self.explain_parameter_method(diagnostic, name, m.method.as_str());
                let names = self
                    .generics
                    .parameter_bounds
                    .get(name)
                    .into_iter()
                    .flatten()
                    .take(64)
                    .filter_map(|ty| match ty {
                        Type::Named(n) | Type::Generic(n, _) => self.symbols.lookup_interface(n),
                        _ => None,
                    })
                    .flat_map(|iface| {
                        iface
                            .methods
                            .iter()
                            .take(256)
                            .filter(|(_, m)| !m.is_static)
                            .map(|(n, _)| n.as_str())
                    });
                let diagnostic = diagnostic.with_help(member_help(m.method.as_str(), names));
                self.push(diagnostic);
            }
            for arg in &m.args {
                self.check_expr(&arg.expr);
            }
            return Self::error_type();
        }
        if self.generics.rejected_parameter_methods.contains(&m.span) {
            for arg in &m.args {
                self.check_expr(&arg.expr);
            }
            return Self::error_type();
        }
        let spelling = m.method.as_str();
        let name = m.method.kind();
        let (name, spelling, lookup) = if let Some((current, renamed)) = name.replacement()
            && !self.type_declares_method(obj_ty, spelling)
        {
            let replacement = renamed.lookup(obj_ty);
            if replacement.identity().is_some() || self.type_declares_method(obj_ty, current) {
                self.report_renamed_method(obj_ty, m, current);
                (renamed, current, replacement)
            } else {
                // Retired spellings have no builtin signature.
                (name, spelling, MethodLookup::Missing(name))
            }
        } else {
            (name, spelling, name.lookup(obj_ty))
        };
        if let Some((id, arity)) = lookup.identity() {
            self.builtin_calls.record(m.id, id, arity, m.args.len());
        }
        if let MethodLookup::Adt(method) = lookup {
            return self.check_option_result_method_call(obj_ty, m, spelling, method);
        }
        let intrinsic = match &lookup {
            MethodLookup::Intrinsic(sig) => Some(sig.intrinsic),
            _ => None,
        };
        self.record_builtin_lock_effect(intrinsic, m);
        if intrinsic == Some(Intrinsic::ContainerToString) {
            self.check_call_argument_count(spelling, 0, m.args.len(), m.span);
            self.check_value_call_args(&[], &m.args);
            return Type::String;
        }

        let family = builtin_types::resolve(obj_ty).map(|ty| (ty.id, ty.args));
        match family {
            Some((kind @ (B::AtomicI64 | B::AtomicBool), _)) => {
                return self.check_atomic_method_call(
                    kind.source_name(),
                    m,
                    spelling,
                    lookup.into_signature(),
                );
            }
            Some((kind @ (B::CancellationToken | B::TaskScope), _)) => {
                return self.check_task_control_method_call(
                    kind.source_name(),
                    m,
                    spelling,
                    lookup,
                );
            }
            Some((B::Mutex | B::RwLock | B::BlockingCell | B::BlockingRwCell, [elem])) => {
                let Type::Generic(lock, _) = obj_ty else {
                    unreachable!()
                };
                return self.check_lock_method_call(
                    lock,
                    elem,
                    m,
                    spelling,
                    lookup.into_signature(),
                );
            }
            _ => {}
        }
        match lookup {
            MethodLookup::Intrinsic(sig)
                if matches!(
                    sig.intrinsic,
                    Intrinsic::TaskCancel | Intrinsic::TaskIsCancelled
                ) =>
            {
                self.check_builtin_arity(
                    BuiltinArity::new(sig.arity, ArityText::Plain),
                    "Task",
                    spelling,
                    m.args.len(),
                    m.span,
                );
                return sig.return_type(|_| None);
            }
            MethodLookup::Intrinsic(sig) if sig.intrinsic == Intrinsic::ChannelSend => {
                return self.check_channel_send(obj_ty, m, spelling, sig.arity);
            }
            MethodLookup::Intrinsic(sig)
                if matches!(
                    sig.intrinsic,
                    Intrinsic::ChannelRecv | Intrinsic::ChannelRecvOpt | Intrinsic::ChannelClose
                ) =>
            {
                self.check_builtin_arity(
                    BuiltinArity::new(sig.arity, ArityText::Plain),
                    "Channel",
                    spelling,
                    m.args.len(),
                    m.span,
                );
                return sig.return_type(|_| None);
            }
            MethodLookup::Missing(name) => {
                if let Some(attempted) = name.channel()
                    && !matches!(obj_ty, Type::Named(class) if self.symbols.lookup_class(class).is_some())
                {
                    return self.check_invalid_channel_receiver(obj_ty, m, spelling, attempted);
                }
            }
            _ => {}
        }
        if let Type::Array(elem) | Type::FixedArray(elem, _) = obj_ty {
            return self.check_array_method_call(obj_ty, elem, m, spelling, lookup);
        }
        match family {
            Some((B::FrozenArray, [elem])) => {
                return self.check_frozen_array_method_call(elem, m.span, m.kind, spelling, lookup);
            }
            Some((B::Map, [key, value])) => {
                return self.check_map_method_call(obj_ty, (key, value), m, spelling, lookup);
            }
            Some((B::FrozenMap, [key, value])) => {
                return self.check_frozen_map_method_call((key, value), m, spelling, lookup);
            }
            _ => {}
        }
        self.check_task_method_call(obj_ty, m, spelling);
        for callee in self.method_effect_ids(obj_ty, spelling) {
            self.record_spawnable_lock_effect_call(callee, m.span, m.spawn.is_some());
        }
        self.resolve_method(obj_ty, m, spelling, Some((name, lookup.into_signature())))
    }

    fn report_renamed_method(&mut self, obj_ty: &Type, m: Expr<&MethodCallExpr>, current: &str) {
        let mut diagnostic = Diagnostic::new(
            Severity::Error,
            ErrorCode::E0350,
            format!(
                "no method `{}` on type `{}`; it was renamed to `{current}`",
                m.method,
                self.diagnostic_type_name(obj_ty)
            ),
        )
        .with_label(Label::primary(m.span, "old method name"))
        .with_help(format!(
            "builtin and std method names are snake_case: write `.{current}(...)`"
        ));
        self.label_receiver_call_origin(&mut diagnostic, &m.object, obj_ty);
        self.push(diagnostic);
    }
}

/// Test helper: lex+parse+type-check `source`, returning its diagnostics.
#[cfg(test)]
pub(super) fn check_source(source: &str) -> Vec<Diagnostic> {
    let tokens = Lexer::new(source).tokenize().expect("lexing failed");
    let (program, parse_errors) = Parser::new(tokens).parse();
    assert!(
        parse_errors.is_empty(),
        "unexpected parse errors: {parse_errors:?}"
    );

    let mut checker = TypeChecker::new();
    checker.check_program(&program);
    checker.errors
}

/// Walk executable syntax in a deferred body. Lambda bodies are deliberately
/// opaque: they are separate functions, so their control flow cannot escape
/// the defer body that merely constructs the function value. Nested `defer`
/// bodies validate themselves when `check_stmt` reaches them.
pub(super) fn walk_defer_body(
    body: &DeferBody,
    on_stmt: &mut impl FnMut(&Stmt),
    on_expr: &mut impl FnMut(&Expr),
) {
    use crate::parser::iter::{AstEvent, AstWalk};
    let root = match body {
        DeferBody::Expr(expr) => AstEvent::Expr(expr),
        DeferBody::Block(block) => AstEvent::Block(block),
    };
    let mut walk = AstWalk::new(root);
    while let Some(event) = walk.next() {
        match event {
            AstEvent::Stmt(stmt) => {
                on_stmt(stmt);
                if matches!(stmt, Stmt::Defer(_)) {
                    walk.skip_children();
                }
            }
            AstEvent::Expr(expr) => {
                on_expr(expr);
                if matches!(
                    expr,
                    Expr {
                        kind: ExprKind::Lambda { .. },
                        ..
                    }
                ) {
                    walk.skip_children();
                }
            }
            _ => {}
        }
    }
}

fn defer_control_flow_violations(body: &DeferBody) -> Vec<(Span, &'static str)> {
    let mut stmt_violations = Vec::new();
    let mut expr_violations = Vec::new();
    walk_defer_body(
        body,
        &mut |stmt| match stmt {
            Stmt::Return(stmt) => stmt_violations.push((stmt.span, "return")),
            Stmt::Break(span) => stmt_violations.push((*span, "break")),
            Stmt::Continue(span) => stmt_violations.push((*span, "continue")),
            _ => {}
        },
        &mut |expr| {
            if let Expr {
                kind: ExprKind::TryPropagate { .. },
                span,
                ..
            } = expr
            {
                expr_violations.push((*span, "?"));
            }
        },
    );
    stmt_violations.extend(expr_violations);
    stmt_violations
}

/// Whether this deferred AST directly contains the compiler-known
/// `recover()` builtin. The generic defer walker deliberately treats lambdas
/// as opaque, so a helper/lambda cannot inherit the caller's recovery
/// capability.
pub(crate) fn defer_body_contains_direct_recover(
    body: &DeferBody,
    builtins: &crate::semantic::intrinsics::BuiltinCalls,
) -> bool {
    let mut contains = false;
    walk_defer_body(body, &mut |_| {}, &mut |expr| {
        contains |=
            builtins.free(&expr.id()) == Some(crate::semantic::intrinsics::FreeBuiltin::Recover);
    });
    contains
}

#[cfg(test)]
mod lock_effect_dispatch_tests;

#[cfg(test)]
mod condition_recovery_tests;

#[cfg(test)]
mod source_array_constructor_tests;
