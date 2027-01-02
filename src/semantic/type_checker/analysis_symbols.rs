use super::*;
use crate::parser::ast::ExprKind;
use crate::qualified_name::QualifiedName;
use crate::semantic::analysis_symbols::Declaration;
use crate::semantic::builtin_types::BuiltinTypeId as Builtin;

impl TypeChecker {
    pub(super) fn record_annotation_uses(
        &mut self,
        program: &Program,
        mut contributions: Option<&mut crate::compiler_db::resident::ImportUses>,
    ) {
        if let Some((queries, unit)) = &self.effect_queries {
            queries
                .snapshot
                .borrow()
                .record_annotation_start(*unit, self.analysis_symbols.references.len());
        }
        if !self.capture_call_sites && program.imports.is_empty() {
            return;
        }
        let owners = crate::semantic::analysis_symbols::TypeParameterScopes::new(program);
        for import in &program.imports {
            if !self.capture_call_sites {
                break;
            }
            let local = import
                .alias
                .as_deref()
                .unwrap_or_else(|| QualifiedName::new(&import.path).last_segment());
            if self.symbols.lookup_class(local).is_some()
                || self.symbols.lookup_enum(local).is_some()
                || self.symbols.lookup_interface(local).is_some()
            {
                self.record_type_reference(
                    &import.path,
                    &Type::Named(self.canonical_type_name(local)),
                    import.span,
                );
                // Import targets own the final path token, before any alias.
                self.analysis_symbols
                    .references
                    .last_mut()
                    .expect("type reference was just recorded")
                    .role = "import-target".into();
            } else if let Some(info) = self.symbols.lookup_func(local) {
                let name = QualifiedName::new(&import.path).last_segment();
                self.analysis_symbols.reference(
                    import.span,
                    name,
                    Declaration::new(name, "function", info.declaration_span, None),
                    "import-target",
                    false,
                );
            }
        }
        let mut editable = None;
        for usage in &program.type_uses {
            if usage.lexical_self {
                if self.capture_call_sites {
                    let canonical = self.canonical_type_name(&usage.name);
                    self.record_type_reference("Self", &Type::Named(canonical), usage.span);
                    if let Some(reference) = self.analysis_symbols.references.last_mut() {
                        reference.role = "self-type".into();
                    }
                }
                continue;
            }
            if let Some(owner) = owners.owner(usage) {
                if !self.capture_call_sites {
                    continue;
                }
                self.analysis_symbols.reference(
                    usage.span,
                    &usage.name,
                    Declaration::new(&usage.name, "type-parameter", owner, None),
                    "type",
                    false,
                );
                continue;
            }
            if let Some(name) = self.used_import_name(&usage.name, usage.span) {
                if let Some(uses) = &mut contributions {
                    uses.annotation(
                        program,
                        &mut editable,
                        usage.span,
                        name,
                        &mut self.analysis_symbols.used_imports,
                    );
                } else if !self.analysis_symbols.used_imports.contains(name) {
                    self.analysis_symbols.used_imports.insert(name.to_owned());
                }
            }
            if !self.capture_call_sites {
                continue;
            }
            let canonical = self.canonical_type_name(&usage.name);
            let before = self.analysis_symbols.references.len();
            self.record_type_reference(&usage.name, &Type::Named(canonical.clone()), usage.span);
            if !self.analysis_symbols.references[before..]
                .iter()
                .any(|r| r.role == "type")
            {
                let ty = match canonical.as_str() {
                    "i8" => Type::I8,
                    "i16" => Type::I16,
                    "i32" => Type::I32,
                    "u16" => Type::U16,
                    "u32" => Type::U32,
                    "u64" => Type::U64,
                    "char" => Type::Char,
                    "u8" => Type::U8,
                    "i64" => Type::I64,
                    "f64" => Type::F64,
                    "bool" => Type::Bool,
                    "String" => Type::String,
                    "void" => Type::Void,
                    _ => Type::Named(canonical.clone()),
                };
                self.analysis_symbols.reference(
                    usage.span,
                    &usage.name,
                    Declaration::new(&canonical, "builtin-type", Span::new(0, 0, 0, 0), Some(ty)),
                    "type",
                    false,
                );
            }
        }
    }
    pub(super) fn record_variant_use(&mut self, owner: &str, name: &str, span: Span) {
        self.record_variant_reference(owner, name, span, false);
    }
    pub(super) fn record_variant_pattern(&mut self, owner: &str, name: &str, span: Span) {
        self.record_variant_reference(owner, name, span, true);
    }
    fn record_variant_reference(&mut self, owner: &str, name: &str, span: Span, pattern: bool) {
        if self.capture_call_sites
            && let Some(info) = self.symbols.lookup_enum(owner)
        {
            self.analysis_symbols.member_references.push(
                crate::semantic::analysis_symbols::MemberReference {
                    owner: info.declaration_span,
                    name: name.into(),
                    span,
                    kind: "variant".into(),
                    pattern,
                },
            );
        }
    }
    pub(super) fn mark_import_used(&mut self, written: &str, span: Span) {
        if let Some(name) = self.used_import_name(written, span)
            && !self.analysis_symbols.used_imports.contains(name)
        {
            self.analysis_symbols.used_imports.insert(name.to_owned());
        }
    }

    fn used_import_name<'a>(&self, written: &'a str, span: Span) -> Option<&'a str> {
        #[cfg(test)]
        super::import_diagnostic_tests::IMPORT_PROBES.with(|count| count.set(count.get() + 1));
        let first = QualifiedName::new(written).first_segment();
        if let Some(declaration) = self.imported_names.get(first) {
            (*declaration != Some(span)).then_some(first)
        } else {
            // The unaliased collections module also exposes its bare type names.
            (matches!(
                Builtin::from_name(first),
                Some(Builtin::Array | Builtin::Map)
            ) && self.imported_std_modules.contains_key("collections"))
            .then_some("collections")
        }
    }

    // During source rejection these warnings are hidden. The resident
    // candidate needs their ordinary votes if the next edit fixes the body.
    pub(crate) fn deferred_import_warnings(&mut self, program: &Program) -> Vec<Diagnostic> {
        if self.error_generation == 0 {
            return Vec::new();
        }
        let before = self.errors.len();
        let generation = std::mem::take(&mut self.error_generation);
        self.warn_unused_imports(program);
        self.error_generation = generation;
        self.errors.split_off(before)
    }

    pub(super) fn warn_unused_imports(&mut self, program: &Program) {
        // Do not add speculative warnings to a unit that failed type checking.
        if self.source_imports_checked || self.error_generation != 0 {
            return;
        }
        let mut reported = HashSet::new();
        for import in &program.imports {
            // Generic item lowering creates an unspellable module alias. The
            // original source import was checked before that lowering; this
            // compiler provenance must not produce another unused-import warning.
            if import
                .alias
                .as_deref()
                .is_some_and(crate::semantic::ids::has_internal_module_prefix)
            {
                continue;
            }
            let local = import
                .alias
                .as_deref()
                .unwrap_or_else(|| QualifiedName::new(&import.path).last_segment());
            // Invalid std imports are diagnosed by the import phase and never
            // registered here. Do not warn about a declaration that failed.
            if crate::module::std_registry::is_std_path(&import.path)
                && self.imported_names.get(local) != Some(&Some(import.span))
            {
                continue;
            }
            if !self.analysis_symbols.used_imports.contains(local) && reported.insert(local) {
                self.push(Self::unused_import_warning(import, local));
            }
        }
    }

    pub(crate) fn take_region_imports(&mut self) -> HashSet<String> {
        std::mem::take(&mut self.analysis_symbols.used_imports)
    }

    pub(crate) fn unused_import_warning(
        import: &crate::parser::ast::ImportDecl,
        local: &str,
    ) -> Diagnostic {
        let mut warning = Diagnostic::new(
            Severity::Warning,
            ErrorCode::W2003,
            format!("unused import `{local}`"),
        )
        .with_label(Label::primary(import.span, "not used in this module"))
        .with_help(format!(
            "remove the import of `{}` if it is unnecessary",
            import.path
        ));
        crate::diagnostics::checking::Stage::Imports
            .stamp(std::slice::from_mut(&mut warning), Some(import.span));
        warning
    }

    fn record_import_use(&mut self, written: &str, span: Span) {
        let first = QualifiedName::new(&written).first_segment();
        if let Some(&Some(declaration)) = self.imported_names.get(first) {
            self.analysis_symbols.reference(
                span,
                first,
                Declaration::new(first, "import", declaration, None),
                "import",
                false,
            );
        }
    }
    pub(super) fn record_binding_use(&mut self, name: &str, span: Span, role: &str) {
        if !self.capture_call_sites {
            return;
        }
        if let Some(info) = self.symbols.lookup_var(name) {
            let target = Declaration::new(
                name,
                if info.is_param {
                    "parameter"
                } else {
                    "binding"
                },
                info.declaration_span,
                None,
            );
            self.analysis_symbols
                .reference(span, name, target, role, false);
        }
    }
    pub(super) fn record_member_use(
        &mut self,
        name: &str,
        kind: &str,
        span: Span,
        declaration: Span,
        ty: Type,
        role: &str,
    ) {
        if self.capture_call_sites {
            self.analysis_symbols.reference(
                span,
                name,
                Declaration::new(name, kind, declaration, Some(ty)),
                role,
                true,
            );
        }
    }
    /// Classify only references produced while checking this storage expression.
    /// Compound lowering captures the source place in a reserved temporary: its
    /// initializer supplies both the source read and the element-write evidence.
    pub(super) fn record_element_write(
        &mut self,
        expression: &Expr,
        start: usize,
        keep_read: bool,
    ) {
        if !self.capture_call_sites {
            return;
        }
        let mut target = expression;
        while let Expr {
            kind: ExprKind::Index { array, .. },
            ..
        } = target
        {
            target = array;
        }
        if !matches!(
            target,
            Expr {
                kind: ExprKind::Var { .. },
                ..
            } | Expr {
                kind: ExprKind::FieldAccess { .. },
                ..
            } | Expr {
                kind: ExprKind::StaticField { .. },
                ..
            }
        ) {
            return;
        }
        let end = self.analysis_symbols.references.len();
        for index in start..end {
            let reference = &mut self.analysis_symbols.references[index];
            if reference.span == target.span()
                && matches!(
                    reference.target.kind.as_str(),
                    "binding" | "parameter" | "field" | "static-field"
                )
            {
                if keep_read {
                    let mut write = reference.clone();
                    write.role = "write-element".into();
                    self.analysis_symbols.references.push(write);
                } else {
                    reference.role = "write-element".into();
                }
            }
        }
    }
    pub(super) fn record_method_use(
        &mut self,
        name: &str,
        kind: &str,
        span: Span,
        declaration: Span,
        args: &[CallArg],
    ) {
        self.record_typed_method_use(name, kind, span, declaration, args, None);
    }
    /// `signature` is the callee's parameters and return as seen through this
    /// receiver, so generic owners report their instantiated member type.
    pub(super) fn record_typed_method_use(
        &mut self,
        name: &str,
        kind: &str,
        mut span: Span,
        declaration: Span,
        args: &[CallArg],
        signature: Option<(&[crate::semantic::symbols::ParamInfo], &Type)>,
    ) {
        if let Some(arg) = args.first() {
            span.end = arg.span.start;
        }
        if self.capture_call_sites && self.local.implicit_display_span != Some(span) {
            self.member_uses.insert(
                (span.file_id, span.start),
                self.analysis_symbols.references.len(),
            );
            self.analysis_symbols.reference(
                span,
                name,
                Declaration::new(name, kind, declaration, None),
                "member",
                true,
            );
            if let Some((params, result)) = signature {
                self.analysis_symbols
                    .references
                    .last_mut()
                    .expect("reference recording appended the reference being annotated")
                    .ty = Some(Type::Fn(
                    params
                        .iter()
                        .map(|p| p.ty.clone().with_parameter_mode(&p.mode))
                        .collect(),
                    Box::new(result.clone()),
                    None,
                ));
            }
        }
    }
    /// Re-role the member use just recorded as a call.
    pub(super) fn mark_last_member_use_call(&mut self) {
        if self.capture_call_sites
            && self.local.implicit_display_span.is_none()
            && let Some(r) = self.analysis_symbols.references.last_mut()
        {
            r.role = "call".into();
        }
    }
    /// A successfully checked member call that recorded no source method is a
    /// builtin (`Array::len`, `AtomicI64::add`, `String::len`, ...). Record it
    /// as a proven non-source target so rename can skip same-spelled tokens.
    /// O(1): the indexed member use counts only if it was recorded after
    /// `start` (receiver chains such as `a.m().len()` share this start).
    pub(super) fn record_builtin_method_use(
        &mut self,
        call: Expr<&MethodCallExpr>,
        start: usize,
        errors: usize,
        result: &Type,
    ) {
        if !self.capture_call_sites
            || self.error_generation != errors
            || self
                .member_uses
                .get(&(call.span.file_id, call.span.start))
                .is_some_and(|&i| {
                    i >= start
                        && self.analysis_symbols.references.get(i).is_some_and(|r| {
                            r.role == "member"
                                && r.span.file_id == call.span.file_id
                                && r.span.start == call.span.start
                        })
                })
        {
            return;
        }
        // Reuse checked argument types, including contextual closure inference.
        // Builtins have no source declaration; their signature is specialized
        // to this successful call. Never re-check arguments to obtain metadata.
        let params: Option<Vec<_>> = call
            .args
            .iter()
            .map(|arg| self.expr_types.get(&arg.expr.id()).cloned())
            .collect();
        self.record_method_use(
            &call.method,
            "builtin-method",
            call.span,
            Span::new(0, 0, 0, 0),
            &call.args,
        );
        self.analysis_symbols
            .references
            .last_mut()
            .expect("reference recording appended the reference being annotated")
            .ty = params.map(|params| Type::Fn(params, Box::new(result.clone()), None));
        self.mark_last_member_use_call();
    }
    /// Builtin static calls have an exact parser token and no source declaration.
    /// The resolver calls this only after successful checking, excluding source
    /// members and enum variants. Reuse checked types without revisiting args.
    pub(super) fn record_builtin_static_call(
        &mut self,
        name: &str,
        call_span: Span,
        token: Span,
        args: &[CallArg],
        result: &Type,
    ) {
        let params: Option<Vec<_>> = args
            .iter()
            .map(|arg| self.expr_types.get(&arg.expr.id()).cloned())
            .collect();
        self.member_uses.insert(
            (call_span.file_id, call_span.start),
            self.analysis_symbols.references.len(),
        );
        self.analysis_symbols.reference(
            token,
            name,
            Declaration::new(name, "builtin-function", Span::dummy(), None),
            "call",
            false,
        );
        self.analysis_symbols
            .references
            .last_mut()
            .expect("reference recording appended the reference being annotated")
            .ty = params.map(|params| Type::Fn(params, Box::new(result.clone()), None));
    }

    /// Contextual constructor inference can replace placeholder return types
    /// after resolution. Update the already-recorded call in O(1) index lookups.
    pub(super) fn finalize_builtin_static_call(&mut self, expr: &Expr, result: &Type) {
        if !self.capture_call_sites {
            return;
        }
        if let Expr {
            kind: ExprKind::StaticCall { data: call },
            span: _call_span,
            ..
        } = expr
            && let Some(&index) = self
                .member_uses
                .get(&(_call_span.to_owned().file_id, _call_span.to_owned().start))
            && let Some(reference) = self.analysis_symbols.references.get_mut(index)
            && reference.span == call.method_span
            && reference.target.kind == "builtin-function"
            && let Some(Type::Fn(_, return_type, _)) = &mut reference.ty
            && return_type.as_ref() != result
        {
            **return_type = result.clone();
        }
    }

    pub(super) fn record_type_use(&mut self, written: &str, normalized: &Type, span: Span) {
        self.mark_import_used(written, span);
        self.record_type_reference(written, normalized, span);
    }

    /// Capture declaration/type reference evidence without counting a source use.
    /// Import declarations need this evidence for navigation but cannot use themselves
    /// or another import merely by spelling its module in their declaration path.
    fn record_type_reference(&mut self, written: &str, normalized: &Type, span: Span) {
        if !self.capture_call_sites {
            return;
        }
        self.record_import_use(written, span);
        let name = match normalized {
            Type::Named(n) | Type::Generic(n, _) => n.as_str(),
            _ => return,
        };
        let target = if let Some(info) = self.symbols.lookup_class(name) {
            Some(Declaration::new(
                &info.name,
                "class",
                info.declaration_span,
                None,
            ))
        } else if let Some(info) = self.symbols.lookup_interface(name) {
            Some(Declaration::new(
                &info.name,
                "interface",
                info.declaration_span,
                None,
            ))
        } else {
            self.symbols
                .lookup_enum(name)
                .map(|info| Declaration::new(&info.name, "enum", info.declaration_span, None))
        };
        let target = target.unwrap_or_else(|| {
            Declaration::new(
                name,
                "builtin-type",
                Span::new(0, 0, 0, 0),
                Some(normalized.clone()),
            )
        });
        self.analysis_symbols
            .reference(span, written, target, "type", false);
    }
    pub(super) fn record_symbol_use(&mut self, expr: &Expr) {
        match expr {
            Expr {
                kind: ExprKind::Var { name },
                span,
                ..
            } if self.symbols.lookup_var(name).is_none() => self.mark_import_used(name, *span),
            Expr {
                kind: ExprKind::Call { data: call },
                span: _call_span,
                ..
            } if self.symbols.lookup_var(&call.callee).is_none() => {
                self.mark_import_used(&call.callee, _call_span.to_owned())
            }
            Expr {
                kind: ExprKind::New { data: call },
                span: _call_span,
                ..
            } => self.mark_import_used(&call.class_name, _call_span.to_owned()),
            Expr {
                kind: ExprKind::StaticCall { data: call },
                span: _call_span,
                ..
            } => self.mark_import_used(&call.class, _call_span.to_owned()),
            Expr {
                kind: ExprKind::StaticField { data: field },
                span: _field_span,
                ..
            } => self.mark_import_used(&field.class, _field_span.to_owned()),
            _ => {}
        }
        if !self.capture_call_sites {
            return;
        }
        if let Some(output) = self.output_function(expr) {
            let (local, written, args) = match expr {
                Expr {
                    kind: ExprKind::Call { data: c },
                    ..
                } => (c.callee.as_str(), c.callee.as_str(), c.args.as_slice()),
                Expr {
                    kind: ExprKind::StaticCall { data: c },
                    ..
                } => (c.class.as_str(), c.method.as_str(), c.args.as_slice()),
                _ => unreachable!(),
            };
            self.record_import_use(local, expr.span());
            let name = output.name();
            self.analysis_symbols.reference(
                expr.span(),
                written,
                Declaration::new(name, "builtin-function", Span::dummy(), None),
                "call",
                false,
            );
            if let Some(ty) = args
                .first()
                .and_then(|arg| self.expr_types.get(&arg.expr.id()))
            {
                self.analysis_symbols
                    .references
                    .last_mut()
                    .expect("reference recording appended the reference being annotated")
                    .ty = Some(Type::Fn(vec![ty.clone()], Box::new(Type::Void), None));
            }
            return;
        }
        match expr {
            Expr {
                kind: ExprKind::Var { name },
                span,
                ..
            } => {
                self.record_binding_use(name, *span, "read");
                if self.symbols.lookup_var(name).is_none() {
                    self.record_import_use(name, *span);
                    if let Some(info) = self.symbols.lookup_func(name) {
                        let d = Declaration::new(
                            name,
                            "function",
                            info.declaration_span,
                            Some(if info.constant.is_some() {
                                info.return_type.clone()
                            } else {
                                Type::Fn(
                                    info.params.clone(),
                                    Box::new(info.return_type.clone()),
                                    None,
                                )
                            }),
                        );
                        self.analysis_symbols
                            .reference(*span, name, d, "value", false);
                    }
                }
            }
            Expr {
                kind: ExprKind::Call { data: call },
                span: _call_span,
                ..
            } => {
                self.record_binding_use(&call.callee, _call_span.to_owned(), "call");
                if self.symbols.lookup_var(&call.callee).is_none() {
                    self.record_import_use(&call.callee, _call_span.to_owned());
                    if let Some(info) = self.symbols.lookup_func(&call.callee) {
                        let name = QualifiedName::new(&call.callee).last_segment();
                        self.analysis_symbols.reference(
                            _call_span.to_owned(),
                            name,
                            Declaration::new(name, "function", info.declaration_span, None),
                            "call",
                            false,
                        );
                        // Builtin free functions have no declaration to supply
                        // their signature to the semantic snapshot.
                        if info.declaration_span == Span::dummy() {
                            self.analysis_symbols
                                .references
                                .last_mut()
                                .expect(
                                    "reference recording appended the reference being annotated",
                                )
                                .ty = Some(Type::Fn(
                                info.params.clone(),
                                Box::new(info.return_type.clone()),
                                None,
                            ));
                        }
                    }
                }
            }
            Expr {
                kind: ExprKind::New { data: call },
                span: _call_span,
                id: _call_id,
                ..
            } => {
                if let Some(ty) = self.expr_types.get(&_call_id.to_owned()).cloned() {
                    self.record_type_use(&call.class_name, &ty, _call_span.to_owned());
                }
            }
            Expr {
                kind: ExprKind::StaticCall { data: call },
                span: _call_span,
                id: _call_id,
                ..
            } => {
                // The body target can be an ancestor for a static method.
                // Navigation/rename still belongs to the written receiver type.
                let name = self
                    .resolve_static_call_class_quiet(&call.class)
                    .filter(|name| self.symbols.lookup_class(name).is_some())
                    .or_else(|| {
                        self.static_call_classes
                            .get(&_call_id.to_owned())
                            .map(ToString::to_string)
                    })
                    .unwrap_or_else(|| call.class.clone());
                self.record_type_use(&call.class, &Type::Named(name), _call_span.to_owned());
            }
            Expr {
                kind:
                    ExprKind::Print {
                        expr: value,
                        newline,
                    },
                span,
                ..
            } => {
                let name = if *newline { "println" } else { "print" };
                self.analysis_symbols.reference(
                    *span,
                    name,
                    Declaration::new(name, "builtin-function", Span::new(0, 0, 0, 0), None),
                    "call",
                    false,
                );
                if let Some(ty) = self.expr_types.get(&value.id()) {
                    self.analysis_symbols
                        .references
                        .last_mut()
                        .expect("reference recording appended the reference being annotated")
                        .ty = Some(Type::Fn(vec![ty.clone()], Box::new(Type::Void), None));
                }
            }
            Expr {
                kind: ExprKind::StaticField { data: field },
                span: _field_span,
                id: _field_id,
                ..
            } => {
                let name = self
                    .static_call_classes
                    .get(&_field_id.to_owned())
                    .map(ToString::to_string)
                    .unwrap_or_else(|| field.class.clone());
                self.record_type_use(&field.class, &Type::Named(name), _field_span.to_owned());
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod buildgraph_tests {
    use super::*;
    use crate::{lexer::Lexer, parser::Parser};
    #[test]
    fn compound_element_roles_scale_with_sites_and_index_depth() {
        for n in [16, 64, 256, 1024] {
            for depth in [1, 4, 16] {
                let mut source = format!(
                    "fn f() {{ let xs = {}1{}; let i = 0;",
                    "[".repeat(depth),
                    "]".repeat(depth)
                );
                source.push_str(&format!("xs{} += 1;", "[i]".repeat(depth)).repeat(n));
                source.push('}');
                let (program, parse) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
                assert!(parse.is_empty());
                let mut checker = TypeChecker::new();
                checker.capture_call_sites = true;
                checker.check_program(&program);
                assert!(checker.errors.is_empty(), "{:?}", checker.errors);
                let references = &checker.analysis_symbols.references;
                for (name, role, count) in [
                    ("xs", "read", n),
                    ("xs", "write-element", n),
                    ("i", "read", n * depth),
                ] {
                    assert_eq!(
                        references
                            .iter()
                            .filter(|r| r.written == name && r.role == role)
                            .count(),
                        count,
                        "n={n}, depth={depth}, {name}/{role}"
                    );
                }
                // Four synthetic temporary references per lowered assignment.
                assert_eq!(references.len(), n * (depth + 6));
            }
        }
    }
    #[test]
    fn element_mutation_roles_scale_with_sites() {
        for n in [16, 64, 256, 1024] {
            let mut source = String::from("fn f() { let xs = [1]; let i = 0;");
            source.push_str(&"xs[i] = xs[i] + 1;".repeat(n));
            source.push('}');
            let (program, parse) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
            assert!(parse.is_empty());
            let mut checker = TypeChecker::new();
            checker.capture_call_sites = true;
            checker.check_program(&program);
            assert!(checker.errors.is_empty(), "{:?}", checker.errors);
            let references = &checker.analysis_symbols.references;
            assert_eq!(
                references
                    .iter()
                    .filter(|r| r.role == "write-element")
                    .count(),
                n
            );
            assert_eq!(
                references.iter().filter(|r| r.role == "read").count(),
                3 * n
            );
        }
    }
}

#[cfg(test)]
mod output_tests {
    use super::*;

    #[test]
    fn multi_output_implicit_display_has_no_source_method_reference() {
        let source = "class Record { pub fn to_string(self) -> String { return \"record\"; } } fn main() { let to_string = new Record(); println(to_string, 1); }";
        let tokens = crate::lexer::Lexer::new(source).tokenize().expect("lex");
        let (program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let mut checker = TypeChecker::new();
        checker.capture_call_sites = true;
        checker.check_program(&program);
        assert!(checker.errors.is_empty(), "{:?}", checker.errors);
        assert!(
            !checker
                .analysis_symbols
                .references
                .iter()
                .any(|reference| reference.target.name == "to_string"
                    && reference.target.kind == "method")
        );
        assert!(
            checker
                .analysis_symbols
                .references
                .iter()
                .any(|reference| reference.target.name == "to_string"
                    && reference.target.kind == "binding")
        );
    }
}
