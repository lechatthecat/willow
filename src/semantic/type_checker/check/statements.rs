use super::super::array_access::AccessReason;
use super::*;
use crate::parser::ast::ExprKind;

#[willow_continuations::checker]
impl TypeChecker {
    pub(in crate::semantic::type_checker) fn check_block(&mut self, block: &Block) {
        self.check_block_scope(block, true);
    }

    pub(in crate::semantic::type_checker) fn check_block_scope(
        &mut self,
        block: &Block,
        lexical: bool,
    ) {
        let capture_errors_start = self.errors.len();
        self.local.lexical_block_depth += u32::from(lexical);
        self.symbols.push_scope();
        self.flow_scope();
        let cleanup = self.local.array_access.cleanup_scope();
        for stmt in &block.stmts {
            self.check_stmt(stmt);
        }
        if lexical {
            self.local.array_access.leave_scope(cleanup);
        }
        self.flow_leave_scope();
        self.finish_empty_array_bindings(block);
        for stmt in &block.stmts {
            if let Stmt::Let(binding) = stmt
                && let Some(uses) = self.local.inferred_maps.remove(&binding.span)
            {
                for id in uses {
                    self.local.pending_map_uses.remove(&id);
                }
                self.push(Diagnostic::new(Severity::Error, ErrorCode::E1001,
                    "cannot infer map key and value types")
                    .with_label(Label::primary(binding.span, "map needs type information"))
                    .with_help("add a Map<K, V> annotation or insert a key and value before using its contents"));
            }
        }
        self.symbols.pop_scope();
        self.flow_drop_locals();
        self.local.lexical_block_depth -= u32::from(lexical);
        if self.local.lexical_block_depth == 0 {
            self.check_local_task_uses(crate::parser::iter::AstEvent::Block(block));
            self.check_transfer_ownership(crate::parser::iter::AstEvent::Block(block));
            self.refine_capture_flow(
                crate::parser::iter::AstEvent::Block(block),
                capture_errors_start,
            );
        }
        self.end_capture_scope(block);
    }

    /// Type-check `lock <target> as [mut] <binding> { .. }`.
    ///
    /// Rules, in the order they are reported:
    ///   * the target must be the lock type the mode requires (E0201),
    ///   * no user-visible suspension inside the critical section (E2604),
    ///   * nested acquisitions must be provably distinct and ordered (E2605).
    ///
    /// Mutex, RwLock read/write, group and walk forms have backend lowering.
    /// E2502 is retired; valid lock forms do not pass through a staging gate.
    /// Acquisition mode determines the runtime lock protocol.
    pub(in crate::semantic::type_checker) fn check_lock_stmt(&mut self, s: &LockStmt) {
        if s.walk
            && (s.mode != LockMode::Mutex
                || !s.additional.is_empty()
                || !matches!(&s.target, Expr { kind: ExprKind::Var { name }, .. } if name != &s.binding))
        {
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0102,
                    "lock walk requires one Mutex cursor variable and a distinct value binding",
                )
                .with_label(Label::primary(
                    s.header_span(),
                    "use `lock walk cursor as value { ... }`",
                )),
            );
        }
        // A target that already reported its own error (an unknown name, a bad
        // call) has a placeholder type; a second "wrong lock type" diagnostic on
        // top of it would only be noise.
        let mut targets = Vec::with_capacity(1 + s.additional.len());
        for binding in s.bindings() {
            let errors = self.error_count();
            let ty = self.check_expr(binding.target);
            let value = if self.error_count() > errors {
                Self::error_type()
            } else {
                self.lock_target_type(binding.mode, binding.target, &ty)
                    .unwrap_or(Type::Never)
            };
            targets.push((binding, value));
        }
        self.symbols.push_scope();
        let mut bindings = std::collections::HashSet::new();
        for (binding, ty) in targets {
            if !s.additional.is_empty() && !bindings.insert(binding.name) {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0351,
                        "duplicate binding in simultaneous lock acquisition",
                    )
                    .with_label(Label::primary(
                        binding.span,
                        "binding already declared in this group",
                    )),
                );
            }
            self.local.array_access.protected_binding(binding);
            self.define_var(
                binding.name.to_owned(),
                VarInfo {
                    ty,
                    mutable: binding.mutable,
                    is_param: false,
                    declaration_span: binding.span,
                },
            );
        }
        self.check_loop_contracts(&s.invariants, None);
        self.flow_panic();
        self.flow_scope();
        self.local.lock_depth += 1;
        self.local.lexical_block_depth += 1;
        let cleanup = self.local.array_access.cleanup_scope();
        for stmt in &s.body.stmts {
            self.check_stmt(stmt);
        }
        self.local.array_access.leave_scope(cleanup);
        self.local.lexical_block_depth -= 1;
        self.local.lock_depth -= 1;
        self.flow_leave_scope();
        self.finish_empty_array_bindings(&s.body);
        self.symbols.pop_scope();
        self.flow_drop_locals();

        // Direct waits were recorded while checking the body. They are
        // diagnosed with transitive effects after all callable bodies exist.
    }

    /// The protected value type `T` when `target_ty` is the lock type `s.mode`
    /// requires, reporting E0201 and returning `None` when it is not.
    pub(super) fn lock_target_type(
        &mut self,
        mode: LockMode,
        target: &Expr,
        target_ty: &Type,
    ) -> Option<Type> {
        let required = mode.lock_type_name();
        if let Some(class) = builtin_types::lock_class(mode)
            && let Some(inner) = builtin_types::unary_arg(target_ty, class)
        {
            return Some(inner.clone());
        }
        // A checker error upstream already reported itself; do not pile on.
        if Self::contains_error_type(target_ty) {
            return Some(Self::error_type());
        }
        if *target_ty == Type::Never {
            return None;
        }

        let mut diagnostic = Diagnostic::new(
            Severity::Error,
            ErrorCode::E0201,
            format!(
                "`{}` requires `{required}<T>`, found `{}`",
                mode.keyword(),
                self.diagnostic_type_name(target_ty)
            ),
        )
        .with_label(Label::primary(
            target.span(),
            format!("expected `{required}<T>`"),
        ));
        // The most likely mistake is reaching for the wrong statement form.
        if let Type::Generic(name, args) = target_ty
            && args.len() == 1
        {
            if B::from_name(name) == Some(B::Mutex) {
                diagnostic = diagnostic.with_help("`Mutex<T>` uses `lock <mutex> as [mut] value`");
            } else if B::from_name(name) == Some(B::RwLock) {
                diagnostic = diagnostic.with_help(
                    "`RwLock<T>` uses `lock read <rwlock> as value` or `lock write <rwlock> as [mut] value`",
                );
            }
        }
        self.push(diagnostic);
        None
    }

    pub(in crate::semantic::type_checker) fn check_stmt(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::Let(s) => self.check_let_stmt(s),
            Stmt::FieldAssign(s) => self.check_field_assign(s),
            Stmt::StaticFieldAssign(s) => self.check_static_field_assign(s),
            Stmt::SuperInit(s) => self.check_super_init(s),
            Stmt::IndexAssign(s) => self.check_index_assign(s),
            Stmt::Assign(s) => self.check_assign_stmt(s),
            Stmt::If(s) => self.check_if_stmt(s),
            Stmt::While(s) => self.check_while_stmt(s),
            Stmt::For(s) => self.check_for_stmt(s),
            Stmt::Break(span) => self.check_loop_exit("break", *span),
            Stmt::Continue(span) => self.check_loop_exit("continue", *span),
            Stmt::Lock(s) => self.check_lock_stmt(s),
            Stmt::Defer(d) => self.check_defer_stmt(d),
            Stmt::Return(s) => self.check_return_stmt(s),
            Stmt::Expr(s) => self.check_expr_stmt(s),
        }
        match stmt {
            Stmt::Let(s) if s.ty.is_some() => self.flow_expose_value(&s.init),
            Stmt::Assign(s)
                if self
                    .symbols
                    .lookup_var(&s.name)
                    .is_some_and(|v| !Self::has_inferred_interactions(&v.ty)) =>
            {
                self.flow_expose_value(&s.value)
            }
            Stmt::FieldAssign(s) => self.flow_expose_value(&s.value),
            Stmt::StaticFieldAssign(s) => self.flow_expose_value(&s.value),
            Stmt::IndexAssign(s) => self.flow_expose_value(&s.value),
            _ => {}
        }
        if matches!(stmt, Stmt::IndexAssign(_) | Stmt::SuperInit(_))
            || matches!(stmt, Stmt::FieldAssign(s) if !matches!(&s.object.kind, ExprKind::Var { name } if name == "self"))
        {
            self.flow_panic();
        }
    }

    pub(super) fn check_loop_exit(&mut self, kw: &str, span: Span) {
        self.flow_jump(kw == "break", span);
        self.local.array_access.loop_jump(kw == "break");
        if self.local.loop_depth == 0 {
            self.push_error(
                ErrorCode::E0904,
                format!("`{kw}` outside of a loop"),
                span,
                format!("`{kw}` is only allowed inside `while` or `for`"),
            );
        }
    }

    pub(super) fn check_let_stmt(&mut self, s: &LetStmt) {
        // The annotation is judged before the initializer so a
        // malformed one (`let x: Option = ...`) is reported ahead of
        // the mismatches it goes on to cause.
        let annotation = s.ty.as_ref().map(|ty| {
            let errors_before = self.error_generation;
            let type_span = s.type_span.unwrap_or(s.span);
            let annotation = self.normalize_type(ty, type_span);
            self.validate_type(&annotation, type_span);
            if self.error_generation == errors_before {
                annotation
            } else {
                // Retain the binding without letting its rejected type
                // cause errors in the initializer or subsequent uses.
                Self::error_type()
            }
        });
        let reference_start = self.analysis_symbols.references.len();
        // Only a direct unannotated binding can enter the existing deferred Map
        // inference path. Nested/escaping constructors need concrete context.
        let deferred_constructor = annotation.is_none()
            && matches!(&s.init.kind, ExprKind::StaticCall { data }
                if data.type_args.is_empty() && data.method == "new"
                    && self.resolve_static_call_class_quiet(&data.class).as_deref() == Some("Map"));
        if deferred_constructor {
            self.local.pending_map_uses.insert(s.init.id());
        }
        let inferred = match &annotation {
            Some(ann) => self.check_expr_expecting(&s.init, ann),
            None => self.check_expr(&s.init),
        };
        if deferred_constructor {
            self.local.pending_map_uses.remove(&s.init.id());
        }
        self.copy_capture_cause(s.init.span(), s.span);
        if s.synthetic_kind == crate::qualified_name::SyntheticKind::CompoundArray {
            self.record_element_write(&s.init, reference_start, true);
        }
        let ty = if let Some(ann) = &annotation {
            if !s.mutable && inferred.callable_kinds_refine(ann) {
                // A written `fn(...)` names both callable kinds. An immutable
                // binding keeps what the initializer knows (a shareable
                // function value stays shareable), so the annotation does
                // not, for instance, stop it from being held across an await.
                inferred
            } else {
                if !self.types_compatible(ann, &inferred) {
                    self.push_let_annotation_mismatch(s, ann, &inferred);
                }
                ann.clone()
            }
        } else {
            // Builtin constructor holes are finalized by check_expr,
            // including recovery from malformed payloads. Keep the
            // existing binding check for user-defined generic enums.
            if !matches!(&inferred, Type::Generic(name, _) if matches!(B::from_name(name), Some(B::Option | B::Result)))
                && let Some(diag) = self.unresolved_generic_enum_diagnostic(
                    &s.init,
                    &inferred,
                    s.init.span(),
                    &s.name,
                )
            {
                self.push(diag);
            }
            inferred
        };
        if annotation.is_none()
            && builtin_types::binary_args(&ty, B::Map)
                .is_some_and(|(key, value)| *key == Type::Void && *value == Type::Void)
        {
            self.local.inferred_maps.insert(s.span, vec![s.init.id()]);
        }
        self.register_empty_array_binding(s, &ty, annotation.is_none());
        // `_` is a wildcard: evaluate the initializer for side effects but do
        // not bind a variable (allows multiple `let _ = expr;` in the same scope).
        if s.name == "_" {
            return;
        }
        // E0351: reject redeclaration in the same scope.
        if let Some(_prev) = self.symbols.lookup_var_current_scope(&s.name) {
            self.push_error(
                ErrorCode::E0351,
                format!("variable `{}` is already defined in this scope", s.name),
                s.span,
                "previous definition here",
            );
        }
        self.bind_capture_cause(s.init.span(), s.span, &ty);
        self.bind_array_local(s);
        self.define_var(
            s.name.clone(),
            VarInfo {
                ty,
                mutable: s.mutable,
                is_param: false,
                declaration_span: s.span,
            },
        );
    }

    /// A `let` initializer incompatible with its annotation. Class-to-class
    /// mismatches (E0201) name the variable and point at the annotation.
    pub(super) fn push_let_annotation_mismatch(
        &mut self,
        s: &LetStmt,
        ann: &Type,
        inferred: &Type,
    ) {
        let code = ErrorCode::E0201;
        if !(self.is_class_type(ann) && self.is_class_type(inferred)) {
            let diagnostic = self.type_mismatch_diagnostic(code, ann, inferred, s.span);
            self.push(self.with_task_join_help(diagnostic, ann, inferred, &s.init));
            return;
        }
        let expected = self.diagnostic_type_name(ann);
        self.push_error(
            code,
            format!(
                "cannot assign `{}` to variable `{}` of type `{expected}`",
                self.diagnostic_type_name(inferred),
                s.name,
            ),
            s.span,
            format!("expected `{expected}` because of this type annotation"),
        );
    }

    pub(super) fn check_field_assign(&mut self, s: &FieldAssignStmt) {
        let obj_ty = self.check_expr(&s.object);
        self.local.array_access.require_access(
            s.object.id(),
            s.target_span,
            AccessReason::FieldWrite,
        );
        let field_ty = self.resolve_field(&obj_ty, &s.field, s.target_span, true, "write");
        let val_ty = if field_ty == Type::Void {
            self.check_expr(&s.value)
        } else {
            self.check_expr_expecting(&s.value, &field_ty)
        };
        self.local
            .array_access
            .write_field(s.value.id(), s.object.id(), s.value.span(), &s.field);
        if field_ty != Type::Void && !self.types_compatible(&field_ty, &val_ty) {
            self.push_value_type_mismatch(&field_ty, &val_ty, s.span, &s.value);
        }
        if obj_ty == Type::Named("PanicInfo".to_string()) {
            self.push_error(
                ErrorCode::E0301,
                "fields of `PanicInfo` are read-only",
                s.span,
                "runtime panic metadata cannot be modified",
            );
        }
    }

    pub(super) fn check_index_assign(&mut self, s: &IndexAssignStmt) {
        let reference_start = self.analysis_symbols.references.len();
        let mut arr_ty = self.check_expr(&s.array);
        self.local
            .array_access
            .require_access(s.array.id(), s.span, AccessReason::ElementWrite);
        self.record_element_write(&s.array, reference_start, false);
        let idx_ty = self.check_expr(&s.index);
        if !matches!(idx_ty, Type::I64) && !Self::contains_error_type(&idx_ty) {
            self.push_error(
                ErrorCode::E0201,
                format!(
                    "array index must be `i64`, found `{}`",
                    self.diagnostic_type_name(&idx_ty)
                ),
                s.index.span(),
                "index is not an `i64`",
            );
        }
        // Checking the index can itself constrain this array through a typed call.
        arr_ty = self
            .expr_types
            .get(&s.array.id())
            .cloned()
            .unwrap_or(arr_ty);
        let inferred_value = if self.pending_empty_array(&s.array) {
            let value = self.check_expr(&s.value);
            if !self.require_array_value(&s.value, &value) {
                return;
            }
            let ty = Type::Array(Box::new(self.array_element_storage_type(value.clone())));
            self.resolve_empty_array_expressions(&[&s.array], &ty);
            arr_ty = self.expr_types[&s.array.id()].clone();
            if !self.require_array_element(&s.array) {
                return;
            }
            Some(value)
        } else {
            None
        };
        match &arr_ty {
            Type::Array(elem) | Type::FixedArray(elem, _) => {
                let val_ty = match &inferred_value {
                    Some(value) => value.clone(),
                    None => self.check_expr_expecting(&s.value, elem),
                };
                if !self.require_array_value(&s.value, &val_ty)
                    || !self.require_array_element(&s.array)
                {
                    return;
                }
                if !self.types_compatible(elem, &val_ty) {
                    let element = self.diagnostic_type_name(elem);
                    self.push(self.with_callable_kind_help(
                        Self::error_at(
                            ErrorCode::E0201,
                            format!(
                                "cannot assign `{}` to an element of `Array<{element}>`",
                                self.diagnostic_type_name(&val_ty),
                            ),
                            s.span,
                            format!("expected `{element}`"),
                        ),
                        elem,
                        &val_ty,
                    ));
                }
            }
            // A known array still provides element context even if a
            // component is erroneous. Other recovery receivers cannot
            // support a not-an-array diagnostic; always check the value.
            ty if *ty == Type::Void || Self::contains_error_type(ty) => {
                self.check_expr(&s.value);
            }
            other => {
                self.check_expr(&s.value);
                self.push_error(
                    ErrorCode::E0201,
                    format!(
                        "cannot index a value of type `{}`",
                        self.diagnostic_type_name(other)
                    ),
                    s.span,
                    "not an array",
                );
            }
        }
        self.local
            .array_access
            .write_storage(s.value.id(), s.array.id(), s.span);
    }

    pub(super) fn check_assign_stmt(&mut self, s: &AssignStmt) {
        self.record_binding_use(&s.name, s.span, "write");
        if s.name == "this" {
            self.push_legacy_this_error(s.span);
            return;
        }
        // Reject direct assignment to `self`.
        if s.name == "self" {
            self.push(
                Self::error_at(
                    ErrorCode::E0301,
                    format!("cannot assign to `{}`", s.name),
                    s.span,
                    "cannot assign to receiver",
                )
                .with_help(format!("to mutate fields, use `{}.field = value`", s.name)),
            );
            return;
        }
        let info = self.symbols.lookup_var(&s.name).cloned();
        let constant = info
            .is_none()
            .then(|| self.symbols.lookup_func(&s.name))
            .flatten()
            .filter(|f| f.constant.is_some())
            .map(|f| f.declaration_span);
        match info {
            None if constant.is_some() => self.push(
                Self::error_at(
                    ErrorCode::E0301,
                    format!("cannot assign to constant `{}`", s.name),
                    s.span,
                    "cannot assign",
                )
                .with_label(Label::secondary(
                    constant.unwrap_or(s.span),
                    "declared as a constant here",
                ))
                .with_help(format!(
                    "declare a mutable local instead: `let mut {} = ...`",
                    s.name.to_lowercase()
                )),
            ),
            None => self.push_error(
                ErrorCode::E0350,
                format!("cannot find variable `{}`", s.name),
                s.span,
                "not found in this scope",
            ),
            Some(mut info) => {
                // A write to a capture was already reported against the
                // capture; reporting the enclosing
                // local's mutability on top of it would point at a fix
                // that does not exist.
                if !info.mutable && !self.local.capture_writes.contains(&s.span) {
                    self.push_immutable_assignment(s, &info);
                }
                let got = if self
                    .local
                    .inferred_arrays
                    .contains_key(&info.declaration_span)
                {
                    let got = self.check_expr(&s.value);
                    self.resolve_empty_array_binding(&s.name, &got);
                    // A call inside the RHS may already have resolved the target.
                    info.ty = self
                        .symbols
                        .lookup_var(&s.name)
                        .expect("checking an assignment RHS preserves its existing target binding")
                        .ty
                        .clone();
                    if self
                        .local
                        .inferred_arrays
                        .contains_key(&info.declaration_span)
                        && got == info.ty
                    {
                        self.record_empty_array_value(info.declaration_span, &s.value);
                    }
                    got
                } else {
                    self.check_expr_expecting(&s.value, &info.ty)
                };
                self.local
                    .array_access
                    .assign(s.value.id(), info.declaration_span, s.span);
                self.copy_capture_cause(s.value.span(), s.span);
                self.bind_capture_cause(s.value.span(), info.declaration_span, &info.ty);
                if !self.types_compatible(&info.ty, &got) {
                    self.push_value_type_mismatch(&info.ty, &got, s.span, &s.value);
                } else {
                    self.flow_assignment(&s.name, &info.ty, &got, s.span);
                }
            }
        }
    }

    /// A write to an immutable local or parameter.
    pub(super) fn push_immutable_assignment(&mut self, s: &AssignStmt, info: &VarInfo) {
        if info.is_param {
            self.push(
                Self::error_at(
                    ErrorCode::E0301,
                    format!("cannot assign to immutable parameter `{}`", s.name),
                    s.span,
                    "cannot assign to parameter",
                )
                .with_help(format!(
                    "introduce a mutable local variable: `let mut {} = {};`",
                    s.name, s.name
                )),
            );
        } else {
            // Build an insertion span just after "let " in the declaration.
            let decl = info.declaration_span;
            let insert_span = Span::in_file(
                decl.file_id,
                decl.start + 4,
                decl.start + 4,
                decl.line,
                decl.col + 4,
            );
            self.push(
                Self::error_at(
                    ErrorCode::E0301,
                    format!("cannot assign to immutable variable `{}`", s.name),
                    s.span,
                    "cannot assign",
                )
                .with_label(Label::secondary(
                    info.declaration_span,
                    "declared immutable here",
                ))
                .with_help(format!("declare it as mutable: `let mut {} = ...`", s.name))
                .with_fix(FixSuggestion::insertion(
                    insert_span,
                    "mut ",
                    "add `mut` here",
                )),
            );
        }
    }

    pub(super) fn check_if_stmt(&mut self, s: &IfStmt) {
        let errors_before = self.error_generation;
        let cond_ty = self.check_expr(&s.cond);
        self.check_condition_is_bool(&s.cond, &cond_ty, errors_before);
        let local = matches!(&s.cond.kind, ExprKind::Call { data } if data.callee == "$local_executor_enter");
        self.local.local_executor_depth += u32::from(local);
        self.local.array_access.fork();
        self.flow_fork();
        if matches!(s.cond.kind, ExprKind::Bool { value: false }) {
            self.flow_unreachable();
        }
        self.check_block(&s.then_block);
        self.local.local_executor_depth -= u32::from(local);
        if let Some(else_b) = &s.else_block {
            self.flow_arm();
            if matches!(s.cond.kind, ExprKind::Bool { value: true }) {
                self.flow_unreachable();
            }
            self.local.array_access.arm();
            self.check_block(else_b);
        }
        self.local.array_access.join();
        self.flow_join_branch(
            s.else_block.is_none() && !matches!(s.cond.kind, ExprKind::Bool { value: true }),
        );
    }

    pub(super) fn check_while_stmt(&mut self, s: &WhileStmt) {
        self.check_loop_contracts(&s.invariants, s.variant.as_ref());
        let errors_before = self.error_generation;
        self.flow_loop(s.span);
        self.local.array_access.while_head();
        let cond_ty = self.check_expr(&s.cond);
        self.local.array_access.while_condition();
        self.flow_loop_condition(matches!(s.cond.kind, ExprKind::Bool { value: true }));
        if matches!(s.cond.kind, ExprKind::Bool { value: false }) {
            self.flow_unreachable();
        }
        self.check_condition_is_bool(&s.cond, &cond_ty, errors_before);
        self.local.loop_depth += 1;
        self.check_block(&s.body);
        self.flow_end_loop(s.span);
        self.local.array_access.done();
        self.local.loop_depth -= 1;
    }

    pub(super) fn check_for_stmt(&mut self, s: &ForStmt) {
        let checked = self.check_expr(&s.iterable);
        let iterable_ty = if self.require_array_element(&s.iterable) {
            checked
        } else {
            Self::error_type()
        };
        let elem_ty = match &iterable_ty {
            ty if Self::contains_error_type(ty) => Self::error_type(),
            Type::Array(elem) | Type::FixedArray(elem, _) => (**elem).clone(),
            ty if builtin_types::binary_args(ty, B::Map).is_some() => {
                let (key, value) = builtin_types::binary_args(ty, B::Map)
                    .expect("the guarded Map type has key and value arguments");
                Type::Generic("$Tuple2".into(), vec![key.clone(), value.clone()])
            }
            ty if builtin_types::unary_arg(ty, B::FrozenArray).is_some() => {
                builtin_types::unary_arg(ty, B::FrozenArray)
                    .expect("the guarded FrozenArray type has an element argument")
                    .clone()
            }
            Type::Generic(name, args)
                if B::from_name(name) == Some(B::Range) && args.as_slice() == [Type::I64] =>
            {
                Type::I64
            }
            Type::Void => Type::Void,
            other => {
                let iterable_name = match &s.iterable {
                    Expr {
                        kind: ExprKind::Var { name },
                        ..
                    } => Some(name.as_str()),
                    _ => None,
                };
                let help = match builtin_types::resolve(other).map(|ty| ty.id) {
                    Some(B::FrozenMap) => {
                        if let Some(name) = iterable_name {
                            format!("`FrozenMap` has no iterator; keep keys in an array and retrieve entries with `{name}.get(key)`")
                        } else {
                            "`FrozenMap` has no iterator; keep keys in an array and retrieve entries with `.get(key)`".into()
                        }
                    }
                    _ => {
                        "use `for item in array { ... }` with `Array<T>` / `FrozenArray<T>` or `for n in start..end { ... }`".into()
                    }
                };
                self.push(
                    Self::error_at(
                        ErrorCode::E0201,
                        format!("cannot iterate over `{}`", self.diagnostic_type_name(other)),
                        s.iterable.span(),
                        "for-in requires an array, Map, or i64 range",
                    )
                    .with_help(help),
                );
                Self::error_type()
            }
        };

        self.flow_loop(s.span);
        self.flow_scope();
        self.symbols.push_scope();
        if s.name != "_" {
            self.local.array_access.extract(
                s.iterable.id(),
                s.name_span,
                builtin_types::is(&iterable_ty, B::Map),
            );
            self.define_var(
                s.name.clone(),
                VarInfo {
                    ty: elem_ty,
                    mutable: false,
                    is_param: false,
                    declaration_span: s.name_span,
                },
            );
        }
        self.symbols.push_scope();
        if !matches!(
            s.iterable,
            Expr {
                kind: ExprKind::Range { .. },
                ..
            }
        ) {
            self.define_var(
                "iteration".into(),
                VarInfo {
                    ty: Type::I64,
                    mutable: false,
                    is_param: false,
                    declaration_span: s.span,
                },
            );
        }
        self.check_loop_contracts(&s.invariants, s.variant.as_ref());
        self.symbols.pop_scope();
        self.flow_drop_locals();
        self.local.array_access.repeat();
        self.local.loop_depth += 1;
        self.local.lexical_block_depth += 1;
        let cleanup = self.local.array_access.cleanup_scope();
        for stmt in &s.body.stmts {
            self.check_stmt(stmt);
        }
        self.local.array_access.leave_scope(cleanup);
        self.flow_leave_scope();
        self.flow_end_loop(s.span);
        self.local.lexical_block_depth -= 1;
        self.local.array_access.done();
        self.local.loop_depth -= 1;
        self.finish_empty_array_bindings(&s.body);
        self.symbols.pop_scope();
        self.flow_drop_locals();
        self.end_capture_scope(&s.body);
    }

    pub(super) fn check_defer_stmt(&mut self, d: &DeferStmt) {
        self.check_defer_body_shape(d);
        let capture_entry = matches!(
            d.body,
            DeferBody::Block(_)
                | DeferBody::Expr(Expr {
                    kind: ExprKind::Match { .. } | ExprKind::Select { .. },
                    ..
                })
        )
        .then(|| self.local.capture_bindings.clone());
        let deferred_flow = super::super::recovery_loans::captured_call(&d.body)
            .is_none()
            .then(|| self.flow_begin_defer())
            .flatten();
        let saved_frozen_defer = std::mem::replace(
            &mut self.local.interaction_flow.frozen_defer,
            super::super::recovery_loans::captured_call(&d.body),
        );
        let mark = self.local.array_access.start_defer(&d.body);
        match &d.body {
            DeferBody::Expr(expr) => {
                self.check_expr(expr);
            }
            DeferBody::Block(block) => self.check_block(block),
        }
        self.local.interaction_flow.frozen_defer = saved_frozen_defer;
        self.flow_end_defer(
            deferred_flow,
            super::super::recovery_loans::defer_recovers(&d.body, &self.builtin_calls),
        );
        if super::super::recovery_loans::captured_call(&d.body).is_some()
            && let DeferBody::Expr(expr) = &d.body
        {
            self.flow_frozen_cleanup(expr);
        }
        self.local.array_access.finish_defer(
            mark,
            super::defer_body_contains_direct_recover(&d.body, &self.builtin_calls),
        );
        if matches!(
            &d.body,
            DeferBody::Expr(Expr { kind: ExprKind::Call { data: call },  id: _call_id, .. }) if self.builtin_calls.free(&_call_id.to_owned()) == Some(crate::semantic::intrinsics::FreeBuiltin::Recover)
        ) {
            self.push(
                Self::error_at(
                    ErrorCode::E0905,
                    "`defer recover();` discards the panic metadata",
                    d.body.span(),
                    "handle `recover()` explicitly in a deferred block or match",
                )
                .with_help("use `defer match recover() { Some(info) => { ... }, None => {} }`"),
            );
        }
        let recovery_capable = defer_body_contains_direct_recover(&d.body, &self.builtin_calls);
        if recovery_capable
            && self.local.lexical_block_depth == 1
            && self.local.current_return_type != Type::Void
        {
            self.push(Self::error_at(ErrorCode::E0205, "an outermost recovery scope cannot complete a non-void function", d.body.span(), "recovery here would leave the function without a return value").with_help(
                    "put the recovery-capable defer in a nested block and return a value after that block",
                ));
        }

        if let Some(entry) = capture_entry {
            self.local.capture_bindings = entry;
        }
    }

    /// Syntactic `defer` restrictions that need no types: the accepted
    /// body forms, recovery placement, control flow and
    /// reference arguments.
    pub(super) fn check_defer_body_shape(&mut self, d: &DeferStmt) {
        // A direct call keeps the original defer contract: receiver
        // and arguments are evaluated at registration. A match/block
        // is evaluated at scope exit, allowing explicit Result
        // handling without changing the parent's result/control flow.
        // A select evaluates at cleanup, like a block or match. Normal
        // cleanup may wait through the native continuation adapter.
        let supported = matches!(
            &d.body,
            DeferBody::Expr(Expr {
                kind: ExprKind::Select { .. },
                ..
            })
        ) || matches!(
            &d.body,
            DeferBody::Expr(
                Expr {
                    kind: ExprKind::Call { .. },
                    ..
                } | Expr {
                    kind: ExprKind::StaticCall { .. },
                    ..
                } | Expr {
                    kind: ExprKind::MethodCall { .. },
                    ..
                } | Expr {
                    kind: ExprKind::Print { .. },
                    ..
                } | Expr {
                    kind: ExprKind::Match { .. },
                    ..
                }
            ) | DeferBody::Block(_)
        );
        if !supported {
            self.push_error(
                ErrorCode::E0905,
                "`defer` expects a call, match expression, or block",
                d.body.span(),
                "use `defer f(args);`, `defer match value { ... }`, or `defer { ... }`",
            );
        }
        for (span, keyword) in defer_control_flow_violations(&d.body) {
            self.local.capture_flow.invalid_defers.insert(d.body.span());
            self.push_error(
                ErrorCode::E0905,
                format!("`{keyword}` is not allowed inside a `defer`"),
                span,
                "a deferred body cannot change its enclosing function or loop",
            );
        }

        // Reference arguments would act on a hidden COPY of the value
        // (operands are stashed at registration), silently missing the
        // caller's variable — reject them in v1 (review fix).
        let ref_arg_span = match &d.body {
            DeferBody::Expr(Expr {
                kind: ExprKind::Call { data: c },
                ..
            }) => c
                .args
                .iter()
                .find(|a| !matches!(a.mode, CallArgMode::Value))
                .map(|a| a.span),
            DeferBody::Expr(Expr {
                kind: ExprKind::StaticCall { data: c },
                ..
            }) => c
                .args
                .iter()
                .find(|a| !matches!(a.mode, CallArgMode::Value))
                .map(|a| a.span),
            DeferBody::Expr(Expr {
                kind: ExprKind::MethodCall { data: m },
                ..
            }) => m
                .args
                .iter()
                .find(|a| !matches!(a.mode, CallArgMode::Value))
                .map(|a| a.span),
            _ => None,
        };
        if let Some(span) = ref_arg_span {
            self.push(
                Self::error_at(
                    ErrorCode::E0905,
                    "reference arguments are not supported in `defer`",
                    span,
                    "the deferred call would mutate a hidden copy, not this variable",
                )
                .with_help("wrap the mutation in a class method and defer that instead"),
            );
        }
    }

    pub(super) fn check_return_stmt(&mut self, s: &ReturnStmt) {
        // In a constructor, a bare `return;` is fine but `return <value>`
        // is rejected (E0102).
        if self.local.in_constructor {
            if let Some(v) = &s.value {
                self.check_expr(v);
                self.push(
                    Self::error_at(
                        ErrorCode::E0102,
                        "constructor `init` cannot return a value",
                        s.span,
                        "remove the returned value",
                    )
                    .with_help("a constructor implicitly returns the new object"),
                );
            }
            self.flow_return();
            self.local.array_access.lambda_exit();
            return;
        }
        // `return Result::Ok();` (zero-arg) is the success value of a
        // `Result<void, E>` function: the Ok payload is void, so no
        // argument is required.
        if let Some(Expr {
            kind: ExprKind::StaticCall { data: sc },

            id: _sc_id,
            ..
        }) = &s.value
        {
            let returns_result_void =
                builtin_types::binary_args(&self.local.current_return_type, B::Result)
                    .is_some_and(|(ok, _)| *ok == Type::Void);
            if returns_result_void
                && B::from_name(&sc.class) == Some(B::Result)
                && sc.method == "Ok"
                && sc.args.is_empty()
            {
                // Record the type anyway: nothing else visits this call,
                // and HIR lowering asks the checker for the type of any
                // static call it cannot resolve itself.
                self.expr_types
                    .insert(_sc_id.to_owned(), self.local.current_return_type.clone());
                self.static_call_classes.insert(
                    _sc_id.to_owned(),
                    crate::semantic::ids::TypeId::from_source_name(&sc.class),
                );
                self.flow_return();
                self.local.array_access.lambda_exit();
                return;
            }
        }
        let ret_ty = match &s.value {
            // Resolve an unqualified variant in `return Ok(42)` against
            // the function's return type. Skipped inside a
            // lambda, where `current_return_type` is not the lambda's.
            Some(v) if self.local.lambda_exits.is_none() => {
                let expected = self.local.current_return_type.clone();
                self.check_expr_expecting(v, &expected)
            }
            Some(v) => self.check_lambda_return_value(v),
            None => Type::Void,
        };
        if let Some(value) = &s.value {
            self.local.array_access.return_value(value.id());
        }
        self.flow_return();
        self.local.array_access.lambda_exit();
        if self.local.lambda_exits.is_some() {
            let merged = self.merge_lambda_exit(ret_ty, s.span, s.value.as_ref());
            self.local.lambda_exits = Some(Some(merged));
            return;
        }
        if !self.types_compatible(&self.local.current_return_type, &ret_ty) {
            let expected = self.local.current_return_type.clone();
            match &s.value {
                Some(value) => self.push_value_type_mismatch(&expected, &ret_ty, s.span, value),
                None => self.push_type_mismatch(&expected, &ret_ty, s.span),
            }
        }
    }

    pub(in crate::semantic::type_checker) fn merge_lambda_exit(
        &mut self,
        ty: Type,
        span: Span,
        value: Option<&Expr>,
    ) -> Type {
        let Some(Some(previous)) = self.local.lambda_exits.take() else {
            return ty;
        };
        if previous == ty || previous == Type::Never {
            return ty;
        }
        if ty == Type::Never {
            return previous;
        }
        if let Some(merged) = self.unify_ternary_types(&previous, &ty) {
            return merged;
        }
        match value {
            Some(expr) => self.push_value_type_mismatch(&previous, &ty, span, expr),
            None => self.push_type_mismatch(&previous, &ty, span),
        }
        previous
    }

    pub(super) fn check_expr_stmt(&mut self, s: &ExprStmt) {
        let errors_before = self.error_generation;
        let ty = self.check_expr(&s.expr);
        if ty == Type::Never {
            self.flow_unreachable();
        }
        // Inspect the already computed outer type, without traversing or
        // cloning its result type. Value-consuming contexts never enter
        // this statement branch.
        // Generic prechecking revisits these bodies in the final pass;
        // emit this advisory only with the final resolved types.
        // `scope.add(task)` hands the task to the scope, whose
        // `finish()` joins it; its returned handle is optional.
        let scope_owned = matches!(&s.expr, Expr { kind: ExprKind::MethodCall { data: call },  id: _call_id, .. }
            if self.builtin_calls.get(&_call_id.to_owned()) == Some(&Intrinsic::ScopeAdd));
        // `spawn f();` is the explicit way to detach a task.
        let detached = s.expr.spawn_keyword().is_some();
        if !self.template_precheck
            && self.error_generation == errors_before
            && !scope_owned
            && !detached
            && (is_task_handle_type(&ty) || builtin_types::is(&ty, B::TaskResult))
        {
            self.push(
                Diagnostic::new(
                    Severity::Warning,
                    ErrorCode::W0802,
                    "task value discarded without joining",
                )
                .with_label(Label::primary(s.expr.span(), "unused task value"))
                .with_help("use `.join()` to wait for completion, or explicitly bind the value with `let task = ...;` (or `let _ = ...;`) to discard it intentionally"),
            );
        }
    }
}
