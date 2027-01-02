use super::array_access::AccessReason;
use crate::diagnostics::{Diagnostic, ErrorCode, FixSuggestion, Label, Severity, Span};
use crate::parser::ast::ExprKind;
use crate::parser::ast::*;
use crate::semantic::symbols::*;

use super::*;

#[derive(Default)]
struct ReferencePlaceUses {
    mutable: Vec<Span>,
    other: Vec<Span>,
}

#[cfg(test)]
thread_local! {
    static RETENTION_ORIGIN_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ALIAS_WORK: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

struct ResolvedLoanRetention {
    sites: HashMap<FunctionId, Span>,
    origins: HashMap<FunctionId, Span>,
}

/// Preserve a deterministic originating witness through chains and recursion.
/// SCCs are safe here: every retention edge transmits the same property.
/// Tarjan emits callee components first, so each edge is reduced only once.
fn retention_origins(edges: &[Vec<usize>], seeds: &[Option<Span>]) -> Vec<Option<Span>> {
    let component = crate::semantic::effects::strongly_connected_components(edges);
    let mut members = vec![Vec::new(); edges.len()];
    let mut origins: Vec<Option<Span>> = vec![None; edges.len()];
    #[cfg(test)]
    RETENTION_ORIGIN_WORK.with(|work| work.set(0));
    for (node, &group) in component.iter().enumerate() {
        #[cfg(test)]
        RETENTION_ORIGIN_WORK.with(|work| work.set(work.get() + 1));
        members[group].push(node);
        if let Some(seed) = seeds[node] {
            origins[group] = Some(origins[group].map_or(seed, |old| old.min(seed)));
        }
    }
    for (group, nodes) in members.iter().enumerate() {
        for &node in nodes {
            #[cfg(test)]
            RETENTION_ORIGIN_WORK.with(|work| work.set(work.get() + 1));
            for &callee in &edges[node] {
                #[cfg(test)]
                RETENTION_ORIGIN_WORK.with(|work| work.set(work.get() + 1));
                if let Some(origin) = origins[component[callee]] {
                    origins[group] = Some(origins[group].map_or(origin, |old| old.min(origin)));
                }
            }
        }
    }
    component.into_iter().map(|group| origins[group]).collect()
}

#[willow_continuations::checker]
impl TypeChecker {
    pub(super) fn check_call_argument_count(
        &mut self,
        callee: &str,
        expected: usize,
        supplied: usize,
        span: Span,
    ) {
        self.check_builtin_arity(
            BuiltinArity::new(expected, ArityText::ValueCall),
            "",
            callee,
            supplied,
            span,
        );
    }

    /// Reject `&arg` on a builtin whose parameters are all by value. Builtin
    /// static constructors have no `ParamInfo` to run
    /// `check_call_arg_against_param` against, so without this the argument mode
    /// is dropped and `Channel::with_capacity(&n)` compiles as if the `&` were
    /// not written.
    pub(super) fn reject_reference_args(&mut self, callee: &str, args: &[CallArg]) {
        for arg in args {
            if let CallArgMode::Reference { ampersand_span, .. } = arg.mode {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E1702,
                        "unexpected reference argument",
                    )
                    .with_label(Label::primary(
                        ampersand_span,
                        format!("`{callee}` takes its arguments by value"),
                    )),
                );
            }
        }
    }

    pub(super) fn check_value_call_args(&mut self, params: &[Type], args: &[CallArg]) {
        let param_infos = value_param_infos(params);
        self.check_call_args_against_param_infos(&param_infos, args, false);
    }

    /// Check the arguments of a call written with `spawn`: each one is
    /// handed to a task that may run on another worker, and a reference
    /// argument stays borrowed for the task's lifetime. Any other call runs
    /// in the current task and is an ordinary call.
    pub(super) fn check_spawn_captures(
        &mut self,
        call: ExprId,
        params: &[ParamInfo],
        args: &[CallArg],
    ) {
        if !self.local.spawned_calls.contains(&call) {
            return;
        }
        self.local.checked_spawn_captures.insert(call);
        if !self.local.local_spawned_calls.contains(&call) {
            self.check_async_capture(params, args);
        }
        for (param, arg) in params.iter().zip(args) {
            if matches!(param.mode, ParamMode::Reference { .. })
                && matches!(arg.mode, CallArgMode::Reference { .. })
            {
                // Keep the existing cross-task borrow representation boundary;
                // ordinary same-task calls have no such restriction.
                let supported = matches!(
                    param.ty,
                    Type::I64
                        | Type::F64
                        | Type::Bool
                        | Type::String
                        | Type::Array(_)
                        | Type::FixedArray(..)
                ) || matches!(&param.ty, Type::Named(name) if self.symbols.lookup_class(name).is_some())
                    || matches!(&param.ty, Type::Generic(name, _) if builtin_types::BuiltinTypeId::from_name(name) == Some(builtin_types::BuiltinTypeId::Array) || self.symbols.lookup_class(name).is_some());
                if !supported {
                    let mutable = matches!(param.mode, ParamMode::Reference { mutable: true, .. });
                    let mode = if mutable { "&mut" } else { "&" };
                    self.push(Diagnostic::new(Severity::Error, ErrorCode::E1707,
                        "reference argument has an unsupported type for a spawned call")
                        .with_label(Label::primary(arg.span, format!("`{mode}` parameter type has no supported task borrow representation")))
                        .with_help("call the function in the current task, or pass a supported scalar, String, array slot or class slot and join before its storage expires"));
                }
                // Place checking already records mutability for every call.
                if let Some(mode) = self.reference_arg_modes.get_mut(&arg.expr.id()) {
                    mode.retained = true;
                }
            }
        }
    }

    /// Record the ownership contract of a resolved free-function call for
    /// the body-local transfer analysis.
    pub(super) fn record_sending_call(&mut self, call: ExprId, info: &FuncInfo, args: &[CallArg]) {
        if info.sending {
            self.local.sending_results.insert(call);
        }
        for (param, arg) in info.param_infos.iter().zip(args) {
            if param.sending {
                self.local.sending_args.insert(arg.expr.id());
            }
        }
    }

    pub(super) fn check_call_args_against_param_infos(
        &mut self,
        params: &[ParamInfo],
        args: &[CallArg],
        checked: bool,
    ) {
        for (param, arg) in params.iter().zip(args) {
            self.check_call_arg_against_param(param, arg, checked);
        }
        self.check_mut_reference_aliases(params, args);
    }

    pub(super) fn check_call_arg_against_param(
        &mut self,
        param: &ParamInfo,
        arg: &CallArg,
        checked: bool,
    ) {
        let checked = checked && self.expr_types.contains_key(&arg.expr.id());
        // Imported parameter signatures, like expression results, may still
        // contain a generic class application during the discovery pass.
        let normalized;
        let param = if let Type::Generic(name, _) = &param.ty
            && self.generics.classes.contains_key(name)
        {
            normalized = ParamInfo {
                ty: self.normalize_type(&param.ty, arg.span),
                ..param.clone()
            };
            &normalized
        } else {
            param
        };
        match (&param.mode, &arg.mode) {
            (ParamMode::Value, CallArgMode::Value) => {
                self.check_value_arg_type(&param.ty, arg, checked);
            }
            (ParamMode::Value, CallArgMode::Reference { .. }) => {
                let arg_ty = if checked {
                    self.reuse_checked_type(arg.expr.id())
                } else {
                    self.check_expr(&arg.expr)
                };
                self.push_unexpected_reference_arg(&param.ty, &arg_ty, arg.span);
            }
            (ParamMode::Reference { .. }, CallArgMode::Value) => {
                if !checked {
                    self.check_expr(&arg.expr);
                }
                self.push_missing_reference_arg(param, arg);
            }
            (ParamMode::Reference { mutable, .. }, CallArgMode::Reference { .. }) => {
                self.check_reference_argument(param, arg, *mutable, checked);
            }
        }
    }

    /// `&place` written for a by-value parameter. Shared by the ordinary call
    /// path and by `new`, which checks argument modes without
    /// re-checking the argument expression.
    pub(super) fn push_unexpected_reference_arg(
        &mut self,
        param_ty: &Type,
        arg_ty: &Type,
        span: Span,
    ) {
        self.push(
            Diagnostic::new(
                Severity::Error,
                ErrorCode::E1702,
                "unexpected reference argument",
            )
            .with_label(Label::primary(
                span,
                format!(
                    "parameter expects `{}`, not `& {}`",
                    self.diagnostic_type_name(param_ty),
                    self.diagnostic_type_name(arg_ty)
                ),
            )),
        );
    }

    /// A `&`/`&mut` parameter given a plain value argument.
    pub(super) fn push_missing_reference_arg(&mut self, param: &ParamInfo, arg: &CallArg) {
        let marker = if matches!(param.mode, ParamMode::Reference { mutable: true, .. }) {
            "&mut "
        } else {
            "&"
        };
        let expr_span = arg.expr.span();
        let mut diagnostic = Diagnostic::new(
            Severity::Error,
            ErrorCode::E1702,
            "expected reference argument for reference parameter",
        )
        .with_label(Label::primary(
            expr_span,
            format!("expected `{}` before this argument", marker.trim()),
        ))
        .with_help("`&mut` parameters require `&mut place`; `&` parameters accept `&place` or `&mut place`");

        if let Expr {
            kind: ExprKind::Var { name },
            ..
        } = &arg.expr
        {
            diagnostic = diagnostic.with_help(format!("write `{marker}{name}`"));
            diagnostic = diagnostic.with_fix(FixSuggestion::insertion(
                Span::in_file(
                    expr_span.file_id,
                    expr_span.start,
                    expr_span.start,
                    expr_span.line,
                    expr_span.col,
                ),
                marker,
                "pass the variable by reference",
            ));
        }

        self.push(diagnostic);
    }

    pub(super) fn check_value_arg_type(&mut self, param_ty: &Type, arg: &CallArg, checked: bool) {
        // Route through `check_expr_expecting` so an unqualified enum-variant
        // construction in argument position (`unwrap_or_zero(Ok(42))`) resolves
        // against the parameter type, just like a contextually-typed lambda.
        //
        let arg_ty = if let Some(ty) = self.prechecked_array_args.remove(&arg.expr.id()) {
            ty
        } else {
            self.check_argument_expecting(&arg.expr, param_ty, checked)
        };
        if !self.types_compatible(param_ty, &arg_ty) {
            let diagnostic = Diagnostic::new(
                Severity::Error,
                ErrorCode::E0201,
                format!(
                    "mismatched types: expected `{}`, found `{}`",
                    self.diagnostic_type_name(param_ty),
                    self.diagnostic_type_name(&arg_ty)
                ),
            )
            .with_label(Label::primary(
                arg.expr.span(),
                format!("expected `{}`", self.diagnostic_type_name(param_ty)),
            ));
            let diagnostic = self.with_callable_kind_help(diagnostic, param_ty, &arg_ty);
            self.push(self.with_task_join_help(diagnostic, param_ty, &arg_ty, &arg.expr));
        }
    }

    /// Both callable kinds print as `fn(...)`, so a mismatch between them
    /// would read "expected `fn(i64) -> i64`, found `fn(i64) -> i64`". Say
    /// what actually differs: either the value's environment is task-local,
    /// or a mutable container of shareable function values is used where
    /// one that may hold any function value is expected.
    pub(super) fn with_callable_kind_help(
        &self,
        diagnostic: Diagnostic,
        expected: &Type,
        actual: &Type,
    ) -> Diagnostic {
        if crate::semantic::builtin_types::unary_arg(
            expected,
            crate::semantic::builtin_types::BuiltinTypeId::Array,
        ) == Some(&Type::U8)
            && crate::semantic::builtin_types::unary_arg(
                actual,
                crate::semantic::builtin_types::BuiltinTypeId::Array,
            ) == Some(&Type::I64)
        {
            return diagnostic.with_help("byte APIs now use `Array<u8>`; annotate byte literals as `Array<u8>`, or convert each integer with `checked_to_u8()` and handle `None` before pushing into an `Array<u8>`");
        }
        if expected == actual || !expected.same_modulo_callable_kind(actual) {
            return diagnostic;
        }
        if actual.callable_kinds_refine(expected) {
            return diagnostic.with_help(format!(
                "this value holds only function values that can be shared across tasks, and a mutable container cannot widen in place (a store through `{}` could add a task-local one); build it with that type, or pass an immutable snapshot such as a `FrozenArray`",
                self.diagnostic_type_name(expected)
            ));
        }
        // The shapes agree, so the only problem is crossing a task boundary:
        // report it as one, with a message that names the actual difference.
        let mut diagnostic = diagnostic.with_help(
            "this function value may capture task-local state (a mutable binding or a value that is not Send + Sync), but this position requires one that can be shared across tasks; a task-local callable position accepts any function value, and a declared field, constructor parameter or enum payload becomes task-local once the program stores a task-local value into it, so pass the shareable value itself (a named function, or a lambda capturing only immutable Send + Sync bindings)",
        );
        diagnostic.code = ErrorCode::E2402;
        diagnostic.message = format!(
            "cannot share a task-local function value: `{}` here must be shareable across tasks",
            self.diagnostic_type_name(expected)
        );
        diagnostic
    }

    pub(super) fn check_fn_arg_with_param_context(
        &mut self,
        expr: &Expr,
        expected_params: &[Type],
        expected_closure: bool,
    ) -> Type {
        match expr {
            Expr {
                kind: ExprKind::Lambda { data: lambda },
                span: _lambda_span,
                id: _lambda_id,
                ..
            } => self.check_lambda_with_param_context(
                Expr {
                    span: _lambda_span.to_owned(),
                    id: _lambda_id.to_owned(),
                    kind: lambda,
                },
                expected_params,
                expected_closure,
            ),
            _ => self.check_expr(expr),
        }
    }

    pub(super) fn check_expr_expecting(&mut self, expr: &Expr, expected: &Type) -> Type {
        let generation = self.error_generation;
        let ty = self.check_expr_expecting_inner(expr, expected, false);
        self.record_interaction_transfer(&ty, expected, expr.span);
        self.record_contextual_type(expr, ty, generation)
    }

    /// With an independently checked argument, apply only the contextual rules.
    /// The ordinary expression result is already recorded for this visit.
    pub(super) fn check_argument_expecting(
        &mut self,
        expr: &Expr,
        expected: &Type,
        checked: bool,
    ) -> Type {
        let generation = self.error_generation;
        // Arity and name recovery can skip a child during the independent pass.
        let checked = checked && self.expr_types.contains_key(&expr.id());
        let ty = self.check_expr_expecting_inner(expr, expected, checked);
        self.record_interaction_transfer(&ty, expected, expr.span);
        self.record_contextual_type(expr, ty, generation)
    }

    fn record_contextual_type(&mut self, expr: &Expr, ty: Type, generation: usize) -> Type {
        let ty = self.reject_noninferable_array_value(expr, ty);
        self.record_callable_join(expr, &ty);
        if self.error_generation != 0 {
            self.record_check_failure(
                super::body::FailedCheck::Value(expr.id()),
                self.error_generation != generation,
            );
        }
        self.finalize_builtin_static_call(expr, &ty);
        self.record_static_target(expr);
        self.expr_types.insert(expr.id(), ty.clone());
        self.register_empty_array_value(expr, &ty);
        self.record_array_access(expr, &ty);
        self.flow_observe_expr(expr);
        ty
    }

    fn check_expr_expecting_inner(&mut self, expr: &Expr, expected: &Type, checked: bool) -> Type {
        self.resolve_empty_array_value(expr.id(), expected);
        if let Expr {
            kind: ExprKind::Var { name },
            ..
        } = expr
            && self.resolve_empty_array_binding(name, expected)
        {
            // Reference-place checking can cache this use without going
            // through the ordinary variable-read path.
            self.expr_types.insert(expr.id(), expected.clone());
        }
        if let Some(layout) = expected.integer_layout() {
            if let Expr {
                kind: ExprKind::Integer { value },
                span,
                ..
            } = expr
            {
                if !layout.contains(*value) {
                    self.push_error(
                        ErrorCode::E0052,
                        format!(
                            "integer literal `{value}` is outside {}..={} for `{}`",
                            layout.min(),
                            layout.max(),
                            self.diagnostic_type_name(expected)
                        ),
                        *span,
                        "integer literal out of range",
                    );
                }
                return expected.clone();
            }
            if matches!(
                expr,
                Expr {
                    kind: ExprKind::Binary { .. },
                    ..
                } | Expr {
                    kind: ExprKind::Unary { .. },
                    ..
                }
            ) {
                return self.check_operator_tree_expecting(expr, Some(expected), checked);
            }
        }
        if crate::semantic::generic_inference::has_enum_hole(expected) {
            return self.check_generic_enum_argument(
                expr,
                expected,
                &HashSet::from([crate::semantic::generic_inference::ENUM_HOLE]),
                checked,
            );
        }
        if let Some((name, type_args, args)) = self.call_form_class(expr) {
            let generation = self.error_generation;
            let ty = self.reject_call_form_construction(expr, &name, type_args, args);
            return self.finish_checked_expr(expr, ty, generation);
        }
        if let Some(n) = Self::construction(expr) {
            let generation = self.error_generation;
            if let Some(ty) = self.contextual_new_type(&n, expected) {
                let ty = if let Type::Named(name) = &ty {
                    self.generics.objects.insert(n.id, name.clone());
                    self.check_new_with_effects(&n, name, checked)
                } else {
                    ty
                };
                return self.finish_checked_expr(expr, ty, generation);
            }
        }
        // Frozen literals are accepted only in the compile-time literal domain.
        if matches!(expr.kind, ExprKind::ArrayLiteral { .. })
            && crate::semantic::builtin_types::unary_arg(
                expected,
                crate::semantic::builtin_types::BuiltinTypeId::FrozenArray,
            )
            .is_some()
        {
            let generation = self.error_generation;
            let ExprKind::ArrayLiteral { elements } = &expr.kind else {
                unreachable!()
            };
            let Type::Generic(_, args) = expected else {
                unreachable!()
            };
            for element in elements {
                // Validate each literal once. Recursively validating the whole subtree
                // at every contextual level makes a deep table quadratic in its leaves.
                let nested = matches!(element.kind, ExprKind::ArrayLiteral { .. })
                    && crate::semantic::builtin_types::unary_arg(
                        &args[0],
                        crate::semantic::builtin_types::BuiltinTypeId::FrozenArray,
                    )
                    .is_some();
                if !nested
                    && let Err(mut error) =
                        crate::parser::decl::const_value("array", &args[0], element.span(), element)
                {
                    if error.code == ErrorCode::E0109 {
                        error.code = ErrorCode::E0201;
                        error.message =
                            "a FrozenArray literal initializer requires constant elements".into();
                        error.helps = vec!["for runtime elements, build an Array and call `.freeze()`, e.g. `[value].freeze()`; element types must match".into()];
                    }
                    error.message = error
                        .message
                        .replace("`const array`", "FrozenArray initializer element");
                    self.push(error);
                    continue;
                }
                self.check_expr_expecting(element, &args[0]);
            }
            return self.finish_checked_expr(expr, expected.clone(), generation);
        }
        // Every array element receives the contextual element type, including
        // nested literals and class values stored through an interface.
        if let (
            Expr {
                kind: ExprKind::ArrayLiteral { elements },
                ..
            },
            Type::Array(elem),
        ) = (expr, expected)
        {
            return self.check_array_literal_expecting(elements, Some(elem), checked, false);
        }
        if let (
            Expr {
                kind: ExprKind::ArrayLiteral { elements },
                ..
            },
            Type::FixedArray(elem, n),
        ) = (expr, expected)
        {
            let checked_array =
                self.check_array_literal_expecting(elements, Some(elem), checked, false);
            if elements.len() as u64 != *n {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0201,
                        format!("fixed array expects {n} elements, found {}", elements.len()),
                    )
                    .with_label(Label::primary(expr.span(), "array length mismatch")),
                );
            }
            return if let Type::Array(element) = &checked_array {
                Type::FixedArray(element.clone(), *n)
            } else {
                checked_array
            };
        }
        // Freeze preserves type arguments while changing collection mutability.
        // Check the receiver once with that context; ordinary values and explicit
        // constructor arguments retain their actual types in the normal checker.
        if let Expr {
            kind: ExprKind::MethodCall { data: call },
            span: _call_span,
            id: _call_id,
            ..
        } = expr
            && call.method.kind() == MethodName::Freeze
        {
            use crate::semantic::builtin_types::{self, BuiltinTypeId as B};
            if checked && self.expr_types.get(&_call_id.to_owned()) == Some(expected) {
                return self.reuse_checked_type(expr.id());
            }
            let receiver = if let Some(element) = builtin_types::unary_arg(expected, B::FrozenArray)
            {
                Some(Type::Array(Box::new(element.clone())))
            } else {
                builtin_types::binary_args(expected, B::FrozenMap)
                    .map(|(key, value)| B::Map.apply(vec![key.clone(), value.clone()]))
            };
            if let Some(receiver) = receiver {
                let generation = self.error_generation;
                let ty = self.check_method_call_expecting(
                    Expr {
                        span: _call_span.to_owned(),
                        id: _call_id.to_owned(),
                        kind: call,
                    },
                    Some(&receiver),
                    checked,
                );
                return self.record_checked_expr(expr, ty, generation);
            }
        }
        // Contextually-typed lambda.
        if let (
            Expr {
                kind: ExprKind::Lambda { data: lambda },
                span: _lambda_span,
                id: _lambda_id,
                ..
            },
            Type::Fn(..) | Type::Closure(..),
        ) = (expr, expected)
        {
            // A successfully checked callable with this signature already owns
            // its body facts. A different parameter or return type needs inference.
            if checked
                && let Some(actual) = self.expr_types.get(&_lambda_id.to_owned())
                && (actual == expected
                    || matches!((actual, expected),
                    (Type::Fn(args, ret, _), Type::Closure(params, result, _)) if args == params && ret == result))
                && !self
                    .local
                    .failed_checks
                    .contains(&super::body::FailedCheck::Value(_lambda_id.to_owned()))
            {
                return actual.clone();
            }
            return self.check_lambda_expecting(
                Expr {
                    span: _lambda_span.to_owned(),
                    id: _lambda_id.to_owned(),
                    kind: lambda,
                },
                expected,
            );
        }
        // A ternary propagates the expected type into BOTH branches, so
        // `ok ? Ok(10) : Err("bad")` resolves its unqualified variants against
        // the expected enum exactly like a direct `return` does.
        if let Expr {
            id: _t_id,
            kind: ExprKind::Ternary { data: t },
            span: _t_span,
            ..
        } = expr
        {
            return self.check_ternary_expr(
                Expr {
                    span: _t_span.to_owned(),
                    id: _t_id.to_owned(),
                    kind: t,
                },
                Some(expected),
                checked,
            );
        }
        // A `match` in value position is the same story one arm wider: the
        // expected type reaches every arm VALUE.
        if let Expr {
            kind: ExprKind::Match { data: m },
            span: _m_span,
            id: _m_id,
            ..
        } = expr
        {
            return self.check_match_expr(
                Expr {
                    span: _m_span.to_owned(),
                    id: _m_id.to_owned(),
                    kind: m,
                },
                Some(expected),
                checked,
            );
        }
        // Unqualified enum-variant construction resolved by the expected type: `Ok(42)`
        // (payload) and `Closed`/`None` (fieldless), for
        // both non-generic enums and generic ones (`Result<i64, String>`, ...).
        let enum_context = if expr.spawn_keyword().is_some() {
            builtin_types::unary_arg(expected, B::Task).unwrap_or(expected)
        } else {
            expected
        };
        if let Expr {
            kind: ExprKind::Call { data: c },
            span: _c_span,
            id: _c_id,
            ..
        } = expr
            && self.prelude_variant_name_is_unshadowed(&c.callee)
            && let Some((enum_name, payloads, result)) =
                self.expected_variant(&c.callee, enum_context)
        {
            let generation = self.error_generation;
            self.note_spawned_call(_c_id.to_owned(), c.spawn);
            let ty = self.construct_variant_call(
                Expr {
                    span: _c_span.to_owned(),
                    id: _c_id.to_owned(),
                    kind: c,
                },
                &enum_name,
                &payloads,
                result,
                checked,
            );
            return if c.spawn.is_some() {
                self.finish_checked_expr(expr, ty, generation)
            } else {
                ty
            };
        }
        // Qualified construction uses the same payload context. In
        // `Option::Some(Option::None)` expected as
        // `Option<Option<i64>>`, the inner fieldless variant must see
        // `Option<i64>` instead of independently inferring `Option<Void>`.
        if let Expr {
            kind: ExprKind::StaticCall { data: call },
            span: _call_span,
            id: _call_id,
            ..
        } = expr
            && let Some((enum_name, payloads, result)) =
                self.expected_qualified_variant(&call.method, enum_context)
            && self.static_variant_matches_expected_enum(call, &enum_name, enum_context)
        {
            let generation = self.error_generation;
            self.note_spawned_call(_call_id.to_owned(), call.spawn);
            let ty = self.construct_static_variant_call(
                Expr {
                    span: _call_span.to_owned(),
                    id: _call_id.to_owned(),
                    kind: call,
                },
                &enum_name,
                &payloads,
                result,
                checked,
            );
            return if call.spawn.is_some() {
                self.finish_checked_expr(expr, ty, generation)
            } else {
                ty
            };
        }
        if let Expr {
            kind: ExprKind::Var { name },
            span: _span,
            ..
        } = expr
        {
            // A bare identifier resolves to a fieldless variant only when no
            // ordinary declaration shadows the prelude shorthand.
            if self.prelude_variant_name_is_unshadowed(name)
                && let Some((enum_name, payloads, result)) = self.expected_variant(name, expected)
                && payloads.is_empty()
            {
                self.record_variant_use(&enum_name, name, expr.span());
                self.enum_variant_resolutions.insert(expr.id(), enum_name);
                return result;
            }
        }
        // Generic calls and lock constructors pass the expected result into
        // their arguments' context. A local callable binding
        // shadows a generic function of the same name, as in `check_expr`, and
        // a static call on a generic class template keeps `check_expr`, which
        // instantiates the class and checks the call against the instance.
        let contextual_call = match expr {
            Expr {
                id: _call_id,
                kind: ExprKind::StaticCall { data: call },
                span: _call_span,
                ..
            } => {
                !self.is_static_field_call(Expr {
                    span: _call_span.to_owned(),
                    id: _call_id.to_owned(),
                    kind: call,
                }) && !self
                    .generic_class_site(expr)
                    .is_some_and(|(name, _)| self.generics.classes.contains_key(name))
            }
            Expr {
                kind: ExprKind::Call { data: call },
                ..
            } => {
                self.symbols.lookup_var(&call.callee).is_none()
                    && self.generics.functions.contains_key(&call.callee)
            }
            _ => false,
        };
        let actual = if contextual_call {
            let generation = self.error_generation;
            let context = CallContext {
                expected: Some(expected),
                checked,
            };
            let ty = match expr {
                Expr {
                    kind: ExprKind::StaticCall { data: call },
                    span: _call_span,
                    id: _call_id,
                    ..
                } => self.check_static_call(
                    Expr {
                        span: _call_span.to_owned(),
                        id: _call_id.to_owned(),
                        kind: call,
                    },
                    context,
                ),
                Expr {
                    kind: ExprKind::Call { data: call },
                    span: _call_span,
                    id: _call_id,
                    ..
                } => self
                    .check_generic_call(
                        Expr {
                            span: _call_span.to_owned(),
                            id: _call_id.to_owned(),
                            kind: call,
                        },
                        context,
                    )
                    .expect("a registered generic function is checked"),
                _ => unreachable!("contextual calls are calls"),
            };
            self.finish_checked_expr(expr, ty, generation)
        } else if checked {
            self.reuse_checked_type(expr.id())
        } else if let Expr {
            kind: ExprKind::MethodCall { .. } | ExprKind::StaticCall { .. },
            id: call_id,
            ..
        } = expr
        {
            // A generic method takes the expected result as its inference
            // context, as a generic function call does; the entry is keyed
            // by this call, so nested calls never see it. A static call
            // reaches here only on a generic class template (`Box<i64>::of`),
            // which `check_expr` instantiates before resolving the method.
            let call_id = call_id.to_owned();
            self.local
                .expected_method_results
                .insert(call_id, expected.clone());
            let ty = self.check_expr(expr);
            self.local.expected_method_results.remove(&call_id);
            ty
        } else {
            self.check_expr(expr)
        };
        if matches!(&actual, Type::Array(element) if **element == Type::Void)
            && matches!(expected, Type::Array(_))
            && self.is_contextual_empty_array_constructor(expr)
        {
            return expected.clone();
        }
        // Builtin combinators lower their selected and bypassed arms into the
        // result's contextual representation. Fill only uninhabited/inferred
        // payloads here; ordinary method results keep their declared ABI.
        if let Expr {
            kind: ExprKind::MethodCall { data: call },
            ..
        } = expr
            && matches!(
                call.method.as_str(),
                "map" | "map_err" | "and_then" | "or_else"
            )
            && let Some(receiver) = self.expr_types.get(&call.object.id())
            && let Some(receiver) = builtin_types::resolve(receiver)
            && matches!(receiver.id, B::Option | B::Result)
            && let Some(actual_adt) = builtin_types::resolve(&actual)
            && let Some(expected_adt) = builtin_types::resolve(expected)
            && actual_adt.id == receiver.id
            && expected_adt.id == receiver.id
            && actual_adt.args.len() == expected_adt.args.len()
            && actual_adt
                .args
                .iter()
                .any(|arg| matches!(arg, Type::Void | Type::Never))
            && actual_adt
                .args
                .iter()
                .zip(expected_adt.args)
                .all(|(actual, expected)| {
                    matches!(actual, Type::Void | Type::Never)
                        || self.same_type_identity(actual, expected)
                })
        {
            return expected.clone();
        }
        // Resolve only constructors whose omitted arguments are placeholders.
        // Ordinary values and explicitly typed calls must keep their own type.
        if let Expr {
            kind: ExprKind::StaticCall { data: call },
            ..
        } = expr
            && call.type_args.is_empty()
            && let Type::Generic(name, args) = &actual
            && let Type::Generic(expected_name, expected_args) = expected
            && name == expected_name
            && args.len() == expected_args.len()
            && args.iter().all(|arg| *arg == Type::Void)
            && BuiltinConstructor::lookup(B::from_name(name), &call.method)
                .is_some_and(BuiltinConstructor::contextual_placeholders)
        {
            return expected.clone();
        }
        actual
    }

    pub(super) fn report_contextless_variant(&mut self, name: &str, span: Span) -> bool {
        let enum_name = match name {
            "Some" | "None" => B::Option.source_name(),
            "Ok" | "Err" => B::Result.source_name(),
            _ => return false,
        };
        if !self.prelude_variant_name_is_unshadowed(name) {
            return false;
        }
        self.push(
            Diagnostic::new(
                Severity::Error,
                ErrorCode::E1001,
                if name == "None" {
                    "cannot infer type parameter `T` for `Option::None`".to_string()
                } else {
                    format!("shorthand `{name}` needs an expected `{enum_name}` type")
                },
            )
            .with_label(Label::primary(span, "expected enum type required"))
            .with_help(if name == "None" {
                "add a type annotation, e.g. `let x: Option<i64> = None;`".to_string()
            } else {
                format!("add a type annotation or use `{enum_name}::{name}(..)`")
            }),
        );
        true
    }

    /// Bare enum variants are contextual prelude shorthands, not privileged
    /// identifiers. Ordinary declarations keep normal lexical precedence.
    pub(super) fn prelude_variant_name_is_unshadowed(&self, name: &str) -> bool {
        self.symbols.lookup_var(name).is_none()
            && self.symbols.lookup_func(name).is_none()
            && self.symbols.lookup_class(name).is_none()
            && self.symbols.lookup_interface(name).is_none()
            && self.symbols.lookup_enum(name).is_none()
            && self.symbols.lookup_module(name).is_none()
    }

    /// If `expected` is an enum type with a variant `name`, return the enum's
    /// name, the variant's payload types (instantiated for a generic enum's type
    /// arguments), and the enum type to yield.
    pub(super) fn expected_variant(
        &self,
        name: &str,
        expected: &Type,
    ) -> Option<(String, Vec<Type>, Type)> {
        let nameable = match expected {
            Type::Named(name) | Type::Generic(name, _) => self
                .symbols
                .lookup_enum(name)
                .is_some_and(|info| self.enum_nameable_bare(&info.name)),
            _ => false,
        };
        if !nameable {
            return None;
        }
        self.expected_qualified_variant(name, expected)
    }

    pub(super) fn expected_qualified_variant(
        &self,
        name: &str,
        expected: &Type,
    ) -> Option<(String, Vec<Type>, Type)> {
        match expected {
            Type::Named(enum_name) => {
                let info = self.symbols.lookup_enum(enum_name)?;
                if !info.type_params.is_empty() {
                    return None;
                }
                let variant = info.variants.iter().find(|v| v.name == name)?;
                Some((
                    enum_name.clone(),
                    variant.payload_types.clone(),
                    Type::Named(enum_name.clone()),
                ))
            }
            Type::Generic(enum_name, type_args) => {
                let info = self.symbols.lookup_enum(enum_name)?;
                if info.type_params.is_empty() {
                    return None;
                }
                let variant = info.variants.iter().find(|v| v.name == name)?;
                let bindings: HashMap<_, _> = info.type_params.iter().zip(type_args).collect();
                let payloads = variant
                    .payload_types
                    .iter()
                    .map(|ty| {
                        ty.substitute_names(|name| bindings.get(name).map(|ty| (*ty).clone()))
                    })
                    .collect();
                Some((enum_name.clone(), payloads, expected.clone()))
            }
            _ => None,
        }
    }

    /// Validate an unqualified variant construction `name(args)` against the
    /// (possibly instantiated) payload types, record the resolution for the
    /// backend, and yield `result` (the enum type).
    pub(super) fn construct_variant_call(
        &mut self,
        c: Expr<&CallExpr>,
        enum_name: &str,
        payload_types: &[Type],
        result: Type,
        checked: bool,
    ) -> Type {
        let mut result = result;
        // `void` carries no runtime value, so a single `void` payload may be
        // omitted (`Ok()` for `Result<void, E>`). This is the unqualified
        // counterpart of the already-supported `Result::Ok()` form.
        let omitted_void_payload = c.args.is_empty() && matches!(payload_types, [Type::Void]);
        if c.args.len() != payload_types.len() && !omitted_void_payload {
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0201,
                    format!(
                        "enum variant `{}::{}` takes {} argument(s), got {}",
                        enum_name,
                        c.callee,
                        payload_types.len(),
                        c.args.len()
                    ),
                )
                .with_label(Label::primary(c.span, "wrong number of arguments")),
            );
        }
        let mut actual_payloads = self.symbols.interactions_enabled.then(Vec::new);
        for (param_ty, arg) in payload_types.iter().zip(c.args.iter()) {
            let arg_ty = self.check_argument_expecting(&arg.expr, param_ty, checked);
            if let Some(payloads) = &mut actual_payloads {
                payloads.push(arg_ty.clone());
            }
            if !self.types_compatible(param_ty, &arg_ty) {
                let diagnostic = Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0201,
                    format!(
                        "mismatched types: expected `{}`, found `{}`",
                        self.diagnostic_type_name(param_ty),
                        self.diagnostic_type_name(&arg_ty)
                    ),
                )
                .with_label(Label::primary(arg.expr.span(), "wrong argument type"));
                let diagnostic = self.with_callable_kind_help(diagnostic, param_ty, &arg_ty);
                self.push(self.with_task_join_help(diagnostic, param_ty, &arg_ty, &arg.expr));
            }
        }
        self.record_variant_use(enum_name, &c.callee, c.span);
        self.enum_variant_resolutions
            .insert(c.id, enum_name.to_string());
        if let Some(payloads) = actual_payloads {
            self.retain_variant_provenance(enum_name, &c.callee, &mut result, &payloads);
        }
        result
    }

    /// The symbol-table key a written static-call class stands for, when that
    /// class is an enum's. A qualified variant may be spelled with any path the
    /// unit can resolve -- `std::result::Result::Ok`, `res::Result::Ok` under
    /// `import std::result as res`, or the bare `Result::Ok` -- and contextual
    /// construction has to see through all of them.
    /// The build-wide identity of the enum a written static-call class names,
    /// or `None` if it names no enum. An item-imported enum answers to the
    /// local spelling (`Level`, or `Rank` under an alias) and to its identity
    /// (`signal::Level`); the identity is what the enum tables are keyed by, so
    /// that is what a call site records.
    pub(super) fn static_call_enum_key(&self, class: &str) -> Option<String> {
        if let Some(info) = self.symbols.lookup_enum(class) {
            return Some(info.name.clone());
        }
        let resolved = self.resolve_static_call_class_quiet(class)?;
        self.symbols
            .lookup_enum(&resolved)
            .map(|info| info.name.clone())
    }

    /// `Enum::Variant(..)`/`Enum::Variant`: the qualifier names an enum AND the
    /// member is one of its variants. Any other member stays an ordinary call.
    pub(super) fn is_static_enum_variant(&self, class: &str, member: &str) -> bool {
        self.static_call_enum_key(class).is_some_and(|key| {
            self.symbols
                .lookup_enum(&key)
                .is_some_and(|info| info.variants.iter().any(|v| v.name == member))
        })
    }

    /// A qualified variant participates in contextual construction only when
    /// its enum identity and any explicit type arguments agree with the
    /// expected enum. Mismatches fall through to ordinary static-call checking
    /// so its existing diagnostics remain authoritative.
    fn static_variant_matches_expected_enum(
        &self,
        call: &StaticCallExpr,
        expected_enum: &str,
        expected: &Type,
    ) -> bool {
        let Some(actual_key) = self.static_call_enum_key(&call.class) else {
            return false;
        };
        let Some(actual_info) = self.symbols.lookup_enum(&actual_key) else {
            return false;
        };
        let Some(expected_info) = self.symbols.lookup_enum(expected_enum) else {
            return false;
        };
        if actual_info.name != expected_info.name {
            return false;
        }
        if call.type_args.is_empty() {
            return true;
        }
        matches!(
            expected,
            Type::Generic(name, args)
                if self
                    .symbols
                    .lookup_enum(name)
                    .is_some_and(|info| info.name == actual_info.name)
                    && args == &call.type_args
        )
    }

    /// Qualified counterpart of [`Self::construct_variant_call`]. Static enum
    /// constructors already carry their identity in the AST, so no unqualified
    /// resolution table entry is needed; only arity and context-driven payload
    /// checking differ from the ordinary static-call path.
    fn construct_static_variant_call(
        &mut self,
        call: Expr<&StaticCallExpr>,
        enum_name: &str,
        payload_types: &[Type],
        result: Type,
        checked: bool,
    ) -> Type {
        let mut result = result;
        self.record_variant_use(enum_name, &call.method, call.method_span);
        // This contextual path bypasses check_expr/record_symbol_use.
        self.record_type_use(&call.class, &result, call.span);
        self.check_source_type_name(&call.class, call.span);
        for ty in &call.type_args {
            self.check_source_type_access(ty, call.span);
        }
        // Contextual construction returns before the ordinary static-call path
        // runs, so it owes lowering that path's record of what the written class
        // resolved to.
        if let Some(key) = self.static_call_enum_key(&call.class)
            && key != call.class
        {
            self.static_call_classes.insert(
                call.id,
                crate::semantic::ids::TypeId::from_source_name(&key),
            );
        }
        let omitted_void_payload = call.args.is_empty() && matches!(payload_types, [Type::Void]);
        if call.args.len() != payload_types.len() && !omitted_void_payload {
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0201,
                    format!(
                        "`{}::{}` expects {} argument(s), got {}",
                        enum_name,
                        call.method,
                        payload_types.len(),
                        call.args.len()
                    ),
                )
                .with_label(Label::primary(call.span, "wrong number of arguments")),
            );
        }
        let mut actual_payloads = self.symbols.interactions_enabled.then(Vec::new);
        for (param_ty, arg) in payload_types.iter().zip(call.args.iter()) {
            let arg_ty = self.check_argument_expecting(&arg.expr, param_ty, checked);
            if let Some(payloads) = &mut actual_payloads {
                payloads.push(arg_ty.clone());
            }
            if !self.types_compatible(param_ty, &arg_ty) {
                if crate::parser::tuples::is_tuple(enum_name) {
                    self.push(
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E0201,
                            format!(
                                "tuple element expects `{}`, found `{}`",
                                self.diagnostic_type_name(param_ty),
                                self.diagnostic_type_name(&arg_ty)
                            ),
                        )
                        .with_label(Label::primary(arg.expr.span(), "wrong tuple element type")),
                    );
                    continue;
                }
                let actual_result = self.contextual_variant_actual_result(
                    enum_name,
                    &call.method,
                    &result,
                    &arg_ty,
                );
                let diagnostic = Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0201,
                    format!(
                        "mismatched types: expected `{}`, found `{}`",
                        self.diagnostic_type_name(&result),
                        self.diagnostic_type_name(&actual_result)
                    ),
                )
                .with_label(Label::primary(arg.expr.span(), "wrong argument type"));
                self.push(self.with_callable_kind_help(diagnostic, &result, &actual_result));
            }
        }
        if let Some(payloads) = actual_payloads {
            self.retain_variant_provenance(enum_name, &call.method, &mut result, &payloads);
        }
        result
    }

    /// Context supplies payload shape, but inferred origins in that context
    /// describe the actual constructed values, not a prior destination value. Follow the variant's generic
    /// templates once, for both qualified and unqualified constructors.
    fn retain_variant_provenance(
        &self,
        enum_name: &str,
        variant_name: &str,
        result: &mut Type,
        payloads: &[Type],
    ) {
        let Type::Generic(_, args) = result else {
            return;
        };
        let Some(info) = self.symbols.lookup_enum(enum_name) else {
            return;
        };
        let Some(variant) = info.variants.iter().find(|v| v.name == variant_name) else {
            return;
        };
        let indices: HashMap<_, _> = info
            .type_params
            .iter()
            .enumerate()
            .filter(|(i, _)| args.get(*i).is_some_and(Self::has_inferred_interactions))
            .map(|(i, n)| (n, i))
            .collect();
        if indices.is_empty() {
            return;
        }
        let mut seen = HashSet::new();
        let mut pending: Vec<_> = variant.payload_types.iter().zip(payloads).collect();
        while let Some((template, actual)) = pending.pop() {
            match (template, actual) {
                (Type::Named(name), actual) if indices.contains_key(name) => {
                    if let Some(arg) = args.get_mut(indices[name]) {
                        if seen.insert(indices[name]) {
                            *arg = Self::replace_inferred_values(arg, actual);
                        } else if let Some(joined) = self.join_interaction_types(arg, actual) {
                            *arg = joined;
                        }
                    }
                }
                (
                    Type::Fn(tp, tr, _) | Type::Closure(tp, tr, _),
                    Type::Fn(ap, ar, _) | Type::Closure(ap, ar, _),
                ) => {
                    pending.push((tr, ar));
                    pending.extend(tp.iter().zip(ap));
                }
                (Type::Generic(_, t), Type::Generic(_, a)) => pending.extend(t.iter().zip(a)),
                (Type::Array(t), Type::Array(a))
                | (Type::FixedArray(t, _), Type::FixedArray(a, _))
                | (Type::Reference(t, _), Type::Reference(a, _)) => pending.push((t, a)),
                _ => {}
            }
        }
    }

    /// Reconstruct the qualified variant's inferred enum type for its legacy
    /// outer-type mismatch diagnostic. Context is still propagated into the
    /// payload first; this helper only preserves the established
    /// `Option<i64>` versus `Option<bool>` presentation when that payload is
    /// incompatible.
    fn contextual_variant_actual_result(
        &self,
        enum_name: &str,
        variant_name: &str,
        expected_result: &Type,
        actual_payload: &Type,
    ) -> Type {
        let Type::Generic(result_name, expected_args) = expected_result else {
            return expected_result.clone();
        };
        let Some(info) = self.symbols.lookup_enum(enum_name) else {
            return expected_result.clone();
        };
        let Some(variant) = info.variants.iter().find(|v| v.name == variant_name) else {
            return expected_result.clone();
        };
        let Some(payload_template) = variant.payload_types.first() else {
            return expected_result.clone();
        };
        let Type::Named(param) = payload_template else {
            return expected_result.clone();
        };
        let Some(index) = info.type_params.iter().position(|name| name == param) else {
            return expected_result.clone();
        };
        let mut actual_args = expected_args.clone();
        if let Some(slot) = actual_args.get_mut(index) {
            *slot = actual_payload.clone();
        }
        Type::Generic(result_name.clone(), actual_args)
    }

    /// The class in `class_name`'s hierarchy (itself first, then ancestors) that
    /// declares `method` — i.e. the body a call resolves to. `None` if no class
    /// in the chain declares it.
    pub(super) fn resolved_method_class(&self, class_name: &str, method: &str) -> Option<String> {
        self.symbols.resolved_method_class(class_name, method)
    }

    /// E0810 for a spawned looping method reached through a typed NON-`self`
    /// receiver (`spawn obj.heavy()` where `obj: Work` and `Work::heavy` loops).
    /// `self.heavy()`, free-function, and static-method calls are handled by the
    /// AST-level `ConcurrencyAnalyzer`; this covers the typed-receiver case it
    /// cannot resolve, so the two never overlap.
    pub(super) fn check_task_method_call(
        &mut self,
        obj_ty: &Type,
        m: Expr<&MethodCallExpr>,
        spelling: &str,
    ) {
        if self.task_sync_preemption || m.spawn.is_none() {
            return;
        }
        if matches!(&m.object, Expr { kind: ExprKind::Var { name }, .. } if name == "self") {
            return;
        }
        let Type::Named(class) = obj_ty else {
            return;
        };
        // Resolve to the class that actually DECLARES the method (walking the
        // base chain), so an override on a subclass is judged on its own body —
        // a loop-free override must not inherit the base's E0810, and an
        // inherited looping method is attributed to the base that defines it.
        let Some(declaring) = self.resolved_method_class(class, spelling) else {
            return;
        };
        let key = crate::semantic::ids::FunctionId::method(
            crate::semantic::ids::TypeId::from_source_name(&declaring),
            spelling,
        );
        self.task_method_calls
            .push(crate::compiler_db::effects::TaskMethodCall {
                callee: key,
                span: m.span,
                diagnostic_index: self.errors.len(),
                loan: None,
            });
    }

    /// Resolve which of this unit's callables may retain a non-Sync argument
    /// and publish the result for importing units. A callable retains if its
    /// body does, or if it passes such an argument to a callee that retains
    /// one; unknown and dynamic callees retain. One reverse-edge propagation:
    /// linear in callables plus retention edges, recursion included.
    fn resolve_loan_retention(&mut self) -> ResolvedLoanRetention {
        let facts = std::mem::take(&mut self.loan_retention);
        let mut retained: HashMap<FunctionId, Span> = HashMap::new();
        let mut callers: HashMap<FunctionId, Vec<(FunctionId, Span)>> = HashMap::new();
        let mut external = HashMap::new();
        let mut queue = Vec::new();
        for (callable, fact) in &facts {
            let callable = self.effect_index.local_target(*callable);
            let mut first = fact.span;
            for (callee, span) in &fact.via {
                let target = self.effect_index.local_target(*callee);
                if self.effect_index.callables.contains(&target) {
                    callers.entry(target).or_default().push((callable, *span));
                    continue;
                }
                let retains = external
                    .entry(target)
                    .or_insert_with(|| self.external_loan_retention(&target))
                    .is_none_or(|r| r.is_some());
                if retains && first.is_none_or(|old: Span| span.start < old.start) {
                    first = Some(*span);
                }
            }
            if let Some(span) = first
                && retained.insert(callable, span).is_none()
            {
                queue.push(callable);
            }
        }
        while let Some(callee) = queue.pop() {
            for (caller, span) in callers.remove(&callee).into_iter().flatten() {
                if let std::collections::hash_map::Entry::Vacant(entry) = retained.entry(caller) {
                    entry.insert(span);
                    queue.push(caller);
                }
            }
        }
        // Reachability is independent of traversal order; its first witness
        // is not. Select the earliest local retaining operation once all
        // callees are solved, without sorting or revisiting the worklist.
        for (callable, fact) in &facts {
            let callable = self.effect_index.local_target(*callable);
            if !retained.contains_key(&callable) {
                continue;
            }
            let witness = fact
                .span
                .into_iter()
                .chain(fact.via.iter().filter_map(|(callee, span)| {
                    let target = self.effect_index.local_target(*callee);
                    let retains = if self.effect_index.callables.contains(&target) {
                        retained.contains_key(&target)
                    } else {
                        external
                            .get(&target)
                            .copied()
                            .flatten()
                            .is_none_or(|r| r.is_some())
                    };
                    retains.then_some(*span)
                }))
                .min();
            if let Some(witness) = witness {
                let current = retained.get_mut(&callable).expect("retaining callable");
                *current = (*current).min(witness);
            }
        }
        // Keep the local call-site witness above, and separately carry the
        // originating operation. Rewalking a helper chain per diagnostic would
        // be quadratic; one SCC reduction shares results for all callers.
        let nodes: Vec<_> = retained.keys().copied().collect();
        let indexes: HashMap<_, _> = nodes.iter().enumerate().map(|(i, id)| (*id, i)).collect();
        let mut edges = vec![Vec::new(); nodes.len()];
        let mut seeds: Vec<Option<Span>> = vec![None; nodes.len()];
        for (callable, fact) in &facts {
            let callable = self.effect_index.local_target(*callable);
            let Some(&index) = indexes.get(&callable) else {
                continue;
            };
            let mut seed = fact.span;
            for (callee, span) in &fact.via {
                let target = self.effect_index.local_target(*callee);
                if let Some(&callee) = indexes.get(&target) {
                    edges[index].push(callee);
                } else if !self.effect_index.callables.contains(&target) {
                    let origin = match external.get(&target).copied().flatten() {
                        Some(None) => continue,
                        Some(Some(origin)) => origin,
                        None => *span,
                    };
                    seed = Some(seed.map_or(origin, |old| old.min(origin)));
                }
            }
            if let Some(seed) = seed {
                seeds[index] = Some(seeds[index].map_or(seed, |old| old.min(seed)));
            }
        }
        let origins: HashMap<_, _> = nodes
            .into_iter()
            .zip(retention_origins(&edges, &seeds))
            .filter_map(|(id, origin)| origin.map(|origin| (id, origin)))
            .collect();
        if let Some((queries, unit)) = &self.effect_queries {
            let published = self
                .effect_index
                .callables
                .iter()
                .map(|id| (*id, origins.get(id).copied()))
                .collect();
            queries
                .loan_retention_facts
                .borrow_mut()
                .insert(*unit, published);
        }
        // One target-set query per alias component; diagnostics reuse that
        // result rather than rescanning callees for each ownership operation.
        let mut diagnostics = Vec::new();
        for (callable, fact) in facts {
            for (component, pending) in fact.pending_escapes.into_iter().enumerate() {
                let escapes = pending.callees.into_iter().any(|callee| {
                    let target = self.effect_index.local_target(callee);
                    if self.effect_index.callables.contains(&target) {
                        retained.contains_key(&target)
                    } else {
                        external
                            .entry(target)
                            .or_insert_with(|| self.external_loan_retention(&target))
                            .is_none_or(|r| r.is_some())
                    }
                });
                if escapes {
                    for (index, diagnostic) in pending.diagnostics.into_iter().enumerate() {
                        diagnostics.push((
                            (diagnostic.primary_span(), callable, component, index),
                            diagnostic,
                        ));
                    }
                }
            }
        }
        // Bodies and alias components need not arrive in source order,
        // particularly after cache replay. Sort only emitted diagnostics;
        // component/index retain their original order at equal source sites.
        diagnostics.sort_unstable_by_key(|(left, _)| *left);
        for (_, diagnostic) in diagnostics {
            self.push(diagnostic);
        }
        ResolvedLoanRetention {
            sites: retained,
            origins,
        }
    }

    /// An imported callable's retention: `Some(span)` retains, `None` is
    /// proven not to retain, and an outer `None` is unknown.
    fn external_loan_retention(&self, target: &FunctionId) -> Option<Option<Span>> {
        let (queries, unit) = self.effect_queries.as_ref()?;
        let (provider, id) = queries.external_target(*unit, target, &self.effect_index.imports)?;
        queries.loan_retention(provider, id)
    }

    pub(super) fn report_task_method_calls(&mut self) {
        use crate::diagnostics::checking::Stage;
        // Deferred calls are inserted among body diagnostics, and loan
        // coalescing can even reduce the total count. Mark only new items
        // while their positions are known, keeping the surviving producer.
        let start = self.errors.len();
        let retained = self.resolve_loan_retention();
        Stage::Task.stamp(&mut self.errors[start..], None);
        let sites = std::mem::take(&mut self.task_method_calls);
        let original = std::mem::take(&mut self.errors);
        let mut sites = sites.into_iter().peekable();
        for (index, diagnostic) in original
            .into_iter()
            .map(Some)
            .chain(std::iter::once(None))
            .enumerate()
        {
            while sites
                .peek()
                .is_some_and(|site| site.diagnostic_index == index)
            {
                let site = sites
                    .next()
                    .expect("peek verified the next deferred task-call site");
                let start = self.errors.len();
                match site.loan {
                    Some(ty) => self.report_task_loan(&retained, site.callee, &ty, site.span),
                    None => self.report_task_method_call(site.callee, site.span),
                }
                Stage::Task.stamp(&mut self.errors[start..], None);
            }
            if let Some(diagnostic) = diagnostic {
                self.errors.push(diagnostic);
            }
        }
        super::task_loan_diagnostics::coalesce(&mut self.errors);
    }

    /// A value lent to a spawned callee stays the caller's: the callee must
    /// not keep it past the task's completion.
    fn report_task_loan(
        &mut self,
        retained: &ResolvedLoanRetention,
        callee: FunctionId,
        ty: &Type,
        span: Span,
    ) {
        let target = self.effect_index.local_target(callee);
        let witness = if self.effect_index.callables.contains(&target) {
            match retained.sites.get(&target) {
                Some(witness) => Some(*witness),
                None => return,
            }
        } else {
            match self.external_loan_retention(&target) {
                Some(None) => return,
                Some(Some(witness)) => Some(witness),
                None => None,
            }
        };
        let reason = "the spawned function may keep this value after its task ends";
        let mut diagnostic = self
            .task_loan_failure(ty, span, reason)
            .with_help("lend only to a function that does not store, return, transfer or capture the value, or pass a fresh `@sending` value, a FrozenArray/FrozenMap snapshot or a Mutex instead");
        match witness {
            Some(witness) if witness.file_id == span.file_id => {
                diagnostic = diagnostic.with_label(Label::secondary(
                    witness,
                    format!("`{callee}` can keep its argument here"),
                ));
            }
            Some(_) => {
                diagnostic = diagnostic.with_note(format!(
                    "`{callee}` is defined in another module and can keep its argument"
                ));
            }
            None => {
                diagnostic = diagnostic.with_note(format!(
                    "`{callee}` has no body this checker can prove does not keep its argument"
                ));
            }
        }
        if let Some(origin) = retained.origins.get(&target).copied()
            && Some(origin) != witness
        {
            if origin.file_id == span.file_id {
                diagnostic = diagnostic.with_label(Label::secondary(
                    origin,
                    "the argument can be retained by this operation through a helper call",
                ));
            } else {
                diagnostic = diagnostic.with_note(format!(
                    "retention originates in another module at line {}, column {}",
                    origin.line, origin.col
                ));
            }
        }
        diagnostic.production.origin = crate::diagnostics::checking::Origin::TaskLoan(target);
        self.push(diagnostic);
    }

    fn report_task_method_call(&mut self, key: FunctionId, span: Span) {
        // Resolve the reason before building the headline: recursion and loops
        // are reported differently so the message never claims a source loop
        // that is not there.
        let same_program = self.nonpreemptible_methods.get(&key).copied();
        let imported = self.nonpreemptible_module_methods.get(&key).cloned();
        let Some(reason) = same_program
            .map(|helper| helper.reason)
            .or(imported.as_ref().map(|(_, reason)| *reason))
        else {
            return;
        };
        let diagnostic =
            Diagnostic::new(Severity::Error, ErrorCode::E0810, reason.message(&key)).with_label(
                Label::primary(span, "this call can monopolize the scheduler worker"),
            );
        let diagnostic = match (same_program, &imported) {
            (Some(helper), _) => {
                diagnostic.with_label(Label::secondary(helper.span, reason.helper_label()))
            }
            // Defined in another file the entry map cannot render — use a note.
            (None, Some((module, _))) => diagnostic.with_note(reason.module_note(&key, module)),
            (None, None) => unreachable!("reason came from one of the two maps"),
        };
        self.push(
            diagnostic
                .with_note(crate::semantic::concurrency::NONPREEMPTIBLE_NOTE)
                .with_help(crate::semantic::concurrency::NONPREEMPTIBLE_HELP),
        );
    }

    pub(super) fn check_reference_argument(
        &mut self,
        param: &ParamInfo,
        arg: &CallArg,
        require_mutable: bool,
        checked: bool,
    ) {
        let Some(place) = self.reference_place_info(&arg.expr, arg.span, checked) else {
            return;
        };
        self.check_reference_argument_place(param, arg, require_mutable, place);
    }

    /// Validate a place already checked during generic argument inference.
    /// Reusing it avoids rechecking index expressions and their nested calls.
    pub(super) fn check_reference_argument_place(
        &mut self,
        param: &ParamInfo,
        arg: &CallArg,
        require_mutable: bool,
        place: ReferencePlaceInfo,
    ) {
        if require_mutable
            && let CallArgMode::Reference {
                ampersand_span,
                mut_span: None,
            } = arg.mode
        {
            self.push(
                Diagnostic::new(Severity::Error, ErrorCode::E1702,
                    "mutable reference parameter requires `&mut` at the call site")
                    .with_label(Label::primary(ampersand_span, "`&` is a read-only argument marker"))
                    .with_label(Label::secondary(param.span, "mutable reference parameter"))
                    .with_help("write `&mut place` to pass a mutable reference; `&place` only permits a read-only reference")
                    .with_fix(FixSuggestion::insertion(
                        Span::in_file(ampersand_span.file_id, ampersand_span.end, ampersand_span.end,
                            ampersand_span.line, ampersand_span.col + 1),
                        "mut ", "mark the mutable reference explicitly")),
            );
        }
        let mut place = place;
        self.record_array_access(&arg.expr, &place.ty);
        if require_mutable {
            // Place permission and reachable-storage permission are distinct.
            // Ordered effects check nested writes and escapes; opaque calls
            // retain conservative deep checks in the shared argument path.
            self.local.array_access.require_access(
                arg.expr.id(),
                arg.span,
                AccessReason::MutableReference,
            );
            match &arg.expr.kind {
                ExprKind::Index { array, .. } => self.local.array_access.require_access(
                    array.id(),
                    arg.span,
                    AccessReason::MutableReference,
                ),
                ExprKind::FieldAccess { object, .. } => self.local.array_access.require_access(
                    object.id(),
                    arg.span,
                    AccessReason::MutableReference,
                ),
                _ => {}
            }
        }
        if let Expr {
            kind: ExprKind::Var { name },
            ..
        } = &arg.expr
        {
            self.resolve_empty_array_binding(name, &param.ty);
            if let Some(info) = self.symbols.lookup_var(name) {
                place.ty = info.ty.clone();
                self.expr_types.insert(arg.expr.id(), place.ty.clone());
            }
        }
        if matches!(
            arg.expr,
            Expr {
                kind: ExprKind::Var { .. },
                ..
            }
        ) && matches!(place.ty, Type::Fn(..) | Type::Closure(..))
        {
            self.local
                .capture_flow
                .reads
                .insert(arg.expr.span(), place.declaration_span);
            if require_mutable {
                self.local
                    .capture_flow
                    .reference_writes
                    .insert(arg.expr.span(), place.declaration_span);
            }
        }
        // Reference places bypass ordinary expression checking. Retain the
        // callable type as well as its binding so capture-flow analysis knows
        // that an opaque callee can invoke a supplied callback.
        self.record_callable_join(&arg.expr, &place.ty);
        self.reference_arg_modes.insert(
            arg.expr.id(),
            ReferenceArgMode {
                mutable: require_mutable,
                retained: false,
            },
        );
        if let Some((name, declaration)) = self.local.capture_reference_writes.remove(&arg.span)
            && require_mutable
        {
            self.local.capture_writes.insert(arg.span);
            self.push_capture_write(&name, arg.span, declaration);
        }
        if require_mutable && let Some(reason) = place.immutable_reason {
            self.push(
                Diagnostic::new(Severity::Error, ErrorCode::E0301, reason)
                    .with_label(Label::primary(
                        arg.span,
                        "runtime panic metadata cannot be modified",
                    ))
                    .with_help("copy the field into a local variable and pass that instead"),
            );
        } else if require_mutable
            && !place.mutable
            && !self.local.capture_writes.contains(&arg.span)
        {
            let mut diagnostic = Diagnostic::new(
                Severity::Error,
                ErrorCode::E0301,
                format!("cannot pass immutable variable `{}` as `&mut`", place.name),
            )
            .with_label(Label::primary(
                arg.span,
                "cannot pass immutable variable by mutable reference",
            ))
            .with_label(Label::secondary(
                place.declaration_span,
                "declared immutable here",
            ))
            .with_help("declare the variable as mutable");

            if !place.is_param {
                let decl = place.declaration_span;
                let insert_span = Span::in_file(
                    decl.file_id,
                    decl.start + 4,
                    decl.start + 4,
                    decl.line,
                    decl.col + 4,
                );
                diagnostic = diagnostic.with_fix(FixSuggestion::insertion(
                    insert_span,
                    "mut ",
                    "add `mut` here",
                ));
            }

            self.push(diagnostic);
        }

        // References are invariant, but import aliases still name the same type.
        if !self.same_storage_identity(&param.ty, &place.ty) {
            let mut diagnostic = Diagnostic::new(
                Severity::Error,
                ErrorCode::E0201,
                "reference argument type mismatch",
            )
            .with_label(Label::primary(
                arg.span,
                format!("found `{}`", self.diagnostic_type_name(&place.ty)),
            ));

            if param.type_span != Span::dummy() {
                diagnostic = diagnostic.with_label(Label::secondary(
                    param.type_span,
                    format!("expected `{}`", self.diagnostic_type_name(&param.ty)),
                ));
            } else {
                diagnostic = diagnostic.with_label(Label::secondary(
                    param.span,
                    format!("expected `{}`", self.diagnostic_type_name(&param.ty)),
                ));
            }

            self.push(diagnostic);
        }
    }

    pub(super) fn check_mut_reference_aliases(&mut self, params: &[ParamInfo], args: &[CallArg]) {
        let mut places: std::collections::HashMap<String, ReferencePlaceUses> =
            std::collections::HashMap::new();

        for (param, arg) in params.iter().zip(args) {
            let Some(name) = reference_place_key(&arg.expr) else {
                continue;
            };
            let is_mut_reference = matches!(
                (&param.mode, &arg.mode),
                (
                    ParamMode::Reference { mutable: true, .. },
                    CallArgMode::Reference { .. }
                )
            );
            // The entry owns the place key; only matching prior spans are visited.
            let mut occupied = match places.entry(name) {
                std::collections::hash_map::Entry::Occupied(entry) => entry,
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert_entry(ReferencePlaceUses::default())
                }
            };
            let name = occupied.key();
            let entry = occupied.get();
            #[cfg(test)]
            ALIAS_WORK.with(|work| {
                let (lookups, pairs) = work.get();
                work.set((lookups + 1, pairs));
            });
            let mutable_label = if is_mut_reference {
                "same mutable place passed here"
            } else {
                "mutable reference passed here"
            };
            // Keep the original diagnostic order: mutable uses before other uses.
            let conflicts = entry
                .mutable
                .iter()
                .map(|span| (span, mutable_label))
                .chain(
                    entry
                        .other
                        .iter()
                        .take(if is_mut_reference {
                            entry.other.len()
                        } else {
                            0
                        })
                        .map(|span| (span, "same place used by another argument")),
                );
            for (previous_span, label) in conflicts {
                #[cfg(test)]
                ALIAS_WORK.with(|work| {
                    let (lookups, pairs) = work.get();
                    work.set((lookups, pairs + 1));
                });
                // Reuse the argument's key without another place-tree traversal.
                self.push_mut_reference_alias_diagnostic(name, arg.span, *previous_span, label);
            }
            let entry = occupied.get_mut();
            if is_mut_reference {
                entry.mutable.push(arg.span);
            } else {
                entry.other.push(arg.span);
            }
        }
    }

    /// Shared spec validation for `format`/`panic`: the spec must
    /// be a string literal; each `{}` consumes one printable argument
    /// (i64/f64/bool/String); the f64 precision placeholders require `f64`.
    pub(super) fn check_interpolation(&mut self, c: Expr<&CallExpr>, fn_name: &str) {
        let Some(first) = c.args.first() else {
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0201,
                    format!("{fn_name} expects at least a format string"),
                )
                .with_label(Label::primary(c.span, "missing format string")),
            );
            return;
        };
        let Expr {
            kind: ExprKind::String { value: spec },
            span: spec_span,
            ..
        } = &first.expr
        else {
            self.check_expr(&first.expr);
            for arg in &c.args[1..] {
                self.check_expr(&arg.expr);
            }
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E1401,
                    "format specifier must be a string literal",
                )
                .with_label(Label::primary(first.expr.span(), "expected string literal"))
                .with_help(format!(
                    "write the format as a literal, e.g. `{fn_name}(\"x = {{}}\", value)`"
                )),
            );
            return;
        };
        // Lowering requires a checked type for every argument, the literal too.
        self.check_expr(&first.expr);

        let placeholders =
            match crate::semantic::intrinsics::FreeBuiltin::interpolation_parameters(spec) {
                Ok(segments) => segments,
                Err(message) => {
                    for arg in &c.args[1..] {
                        self.check_expr(&arg.expr);
                    }
                    self.push(
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E1401,
                            format!("invalid format specifier `{spec}`: {message}"),
                        )
                        .with_label(Label::primary(*spec_span, "unsupported format specifier")),
                    );
                    return;
                }
            };

        let args = &c.args[1..];
        if placeholders.len() != args.len() {
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E1401,
                    format!(
                        "{fn_name} format string has {} placeholder(s) but {} argument(s) \
                         were supplied",
                        placeholders.len(),
                        args.len()
                    ),
                )
                .with_label(Label::primary(*spec_span, "placeholder/argument mismatch")),
            );
        }
        for (i, arg) in args.iter().enumerate() {
            let ty = self.check_expr(&arg.expr);
            if Self::contains_error_type(&ty) {
                continue;
            }
            match placeholders.get(i) {
                Some(Some(expected)) => {
                    if &ty != *expected {
                        self.push_type_mismatch(expected, &ty, arg.expr.span());
                    }
                }
                _ => {
                    if !matches!(
                        ty,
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
                    ) {
                        self.push(
                            Diagnostic::new(
                                Severity::Error,
                                ErrorCode::E1402,
                                format!(
                                    "`{{}}` cannot format a value of type `{}`",
                                    self.diagnostic_type_name(&ty)
                                ),
                            )
                            .with_label(Label::primary(
                                arg.expr.span(),
                                "printable types are i64, f64, bool, and String",
                            )),
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod ternary_expecting_tests {
    //! the expected type propagates into ternary branches.
    //! 20 perspectives: 1 return Result, 2 return Option, 3 annotated let,
    //! 4 bare fieldless variants (non-generic), 5 payload variants
    //! (non-generic), 6 mixed qualified/unqualified, 7 nested ternary chain,
    //! 8 call-argument position, 9 contextually-typed lambda branches,
    //! 10 unknown variant still errors, 11 payload type mismatch errors,
    //! 12 non-bool condition still E0201, 13 variant vs non-enum branch
    //! errors, 14 no expected context still errors (pins behavior),
    //! 15 variant + variable branch mix, 16 generic payload (Array),
    //! 17 Option<String>, 18 parenthesized nested ternaries, 19 wrong enum
    //! family still errors, 20 deep nesting in both branches.
    /// Lex + parse + type-check with the prelude registered (the `Option`/
    /// `Result` enums live there), returning the diagnostics.
    fn check_with_prelude(src: &str) -> Vec<crate::diagnostics::Diagnostic> {
        let tokens = crate::lexer::Lexer::new(src).tokenize().expect("lex");
        let (program, parse_errors) = crate::parser::Parser::new(tokens).parse();
        assert!(parse_errors.is_empty(), "parse errors: {parse_errors:?}");
        let mut checker = crate::semantic::TypeChecker::new();
        crate::register_prelude(&mut checker).expect("prelude registers");
        checker.check_program(&program);
        checker.errors
    }

    fn ok(src: &str) {
        let diags = check_with_prelude(src);
        assert!(diags.is_empty(), "expected clean check, got {diags:?}");
    }

    fn errs(src: &str) -> Vec<String> {
        check_with_prelude(src)
            .into_iter()
            .map(|d| format!("{:?} {}", d.code, d.message))
            .collect()
    }

    #[test]
    fn ternary_diagnostics_preserve_branch_labels_and_contextual_help() {
        use crate::diagnostics::{ErrorCode, Label, Span};

        for annotation in ["", ": i64"] {
            let source = format!("fn main() {{ let x{annotation} = 3 ? 41 : false; }}");
            let errors = check_with_prelude(&source);
            let span = |text: &str| {
                let at = source.find(text).unwrap();
                Span::new(at, at + text.len(), 1, at + 1)
            };
            let condition = &errors[0];
            assert_eq!(condition.code, ErrorCode::E0201);
            assert_eq!(
                condition.message,
                "if-expression condition must be `bool`, found `i64`"
            );
            assert_eq!(
                condition.labels,
                [Label::primary(span("3"), "expected `bool`, found `i64`")]
            );
            assert!(condition.helps.is_empty());

            let branches = &errors[1];
            assert_eq!(branches.code, ErrorCode::E0201);
            assert_eq!(
                branches.message,
                "ternary branches have incompatible types: `i64` and `bool`"
            );
            assert_eq!(
                branches.labels,
                [
                    Label::primary(span("false"), "expected `i64`, found `bool`"),
                    Label::secondary(span("41"), "this branch has type `i64`"),
                ]
            );
            if annotation.is_empty() {
                assert_eq!(errors.len(), 2);
                assert_eq!(
                    branches.helps,
                    [
                        "every value must have one type; annotate the destination (`let value: T = ...;`) with a type all values convert to"
                    ]
                );
            } else {
                assert_eq!(errors.len(), 3);
                assert_eq!(errors[2].code, ErrorCode::E0201);
                assert!(branches.helps.is_empty());
            }
        }
    }

    // 1
    #[test]
    fn t01_return_result_branches() {
        ok("fn f(c: bool) -> Result<i64, String> { return c ? Ok(10) : Err(\"bad\"); }");
    }

    // 2
    #[test]
    fn t02_return_option_branches() {
        ok("fn f(c: bool) -> Option<i64> { return c ? Some(7) : None; }");
    }

    // 3
    #[test]
    fn t03_annotated_let() {
        ok("fn f(c: bool) { let r: Result<i64, String> = c ? Ok(1) : Err(\"e\"); }");
    }

    // 4
    #[test]
    fn t04_bare_fieldless_variants() {
        ok("enum Sig { Go, Stop, } fn f(c: bool) -> Sig { return c ? Go : Stop; }");
    }

    // 5
    #[test]
    fn t05_payload_variants_non_generic() {
        ok("enum Msg { Num(i64), Halt, } fn f(c: bool) -> Msg { return c ? Num(1) : Halt; }");
    }

    // 6
    #[test]
    fn t06_mixed_qualified_unqualified() {
        ok("fn f(c: bool) -> Result<i64, String> { return c ? Result::Ok(1) : Err(\"e\"); }");
    }

    // 7
    #[test]
    fn t07_nested_ternary_chain() {
        ok(
            "fn f(a: bool, b: bool) -> Result<i64, String> { return a ? Ok(1) : b ? Ok(2) : Err(\"e\"); }",
        );
    }

    // 8
    #[test]
    fn t08_call_argument_position() {
        ok("fn take(r: Result<i64, String>) -> i64 { return 0; } \
            fn f(c: bool) -> i64 { return take(c ? Ok(1) : Err(\"e\")); }");
    }

    // 9
    #[test]
    fn t09_lambda_branches_contextually_typed() {
        ok("fn f(c: bool) { let g: fn(i64) -> i64 = c ? |x| x : |x| x * 2; }");
    }

    // 10
    #[test]
    fn t10_unknown_variant_errors() {
        let e = errs("fn f(c: bool) -> Result<i64, String> { return c ? Okk(1) : Err(\"e\"); }");
        assert!(!e.is_empty(), "unknown variant must error");
    }

    // 11
    #[test]
    fn t11_payload_type_mismatch_errors() {
        let e = errs("fn f(c: bool) -> Result<i64, String> { return c ? Ok(\"s\") : Err(\"e\"); }");
        assert!(!e.is_empty(), "payload mismatch must error");
    }

    // 12
    #[test]
    fn t12_non_bool_condition_errors() {
        let e = errs("fn f() -> Result<i64, String> { return 1 ? Ok(1) : Err(\"e\"); }");
        assert!(e.iter().any(|m| m.contains("E0201")), "{e:?}");
    }

    // 13
    #[test]
    fn t13_variant_vs_non_enum_branch_errors() {
        let e = errs("fn f(c: bool) -> Result<i64, String> { return c ? Ok(1) : 5; }");
        assert!(!e.is_empty(), "incompatible branches must error");
    }

    // 14
    #[test]
    fn t14_prelude_variants_infer_without_expected_context() {
        // Prelude constructors infer complementary payload constraints.
        let e = errs("fn f(c: bool) { let x = c ? Ok(1) : Err(\"e\"); }");
        assert!(e.is_empty(), "{e:?}");
    }

    // 15
    #[test]
    fn t15_variant_and_variable_branch_mix() {
        ok(
            "fn f(c: bool, fallback: Result<i64, String>) -> Result<i64, String> { \
            return c ? Ok(1) : fallback; }",
        );
    }

    // 16
    #[test]
    fn t16_generic_array_payload() {
        ok("import std::collections::Array; \
            fn f(c: bool) -> Result<Array<i64>, String> { \
            let xs: Array<i64> = [1, 2]; return c ? Ok(xs) : Err(\"e\"); }");
    }

    // 17
    #[test]
    fn t17_option_string() {
        ok("fn f(c: bool) -> Option<String> { return c ? Some(\"x\") : None; }");
    }

    // 18
    #[test]
    fn t18_parenthesized_nested() {
        ok("fn f(a: bool, b: bool) -> Result<i64, String> { \
            return a ? (b ? Ok(1) : Err(\"x\")) : Err(\"y\"); }");
    }

    // 19
    #[test]
    fn t19_wrong_enum_family_errors() {
        let e = errs("fn f(c: bool) -> Result<i64, String> { return c ? Some(1) : None; }");
        assert!(!e.is_empty(), "Option variants against Result must error");
    }

    // 20
    #[test]
    fn t20_deep_nesting_both_branches() {
        ok("fn f(a: bool, b: bool, c: bool) -> Option<i64> { \
            return a ? (b ? Some(1) : None) : (c ? Some(2) : None); }");
    }
}

#[cfg(test)]
mod printable_tests {
    //! print/println of a non-printable type is a compile error
    //! (it used to compile and silently print nothing). 20 perspectives:
    //! 1-8 positives (i64, f64, bool, String, expressions, opened Option payload,
    //! panicking Never argument, print vs println), 13-14 displayable Array/Map,
    //! 9-12 and 15-20 negatives (Result, Option, class/enum without display, fn value, Range, Task,
    //! void call, nested println, interface value).
    use crate::diagnostics::Diagnostic;

    fn check(src: &str) -> Vec<Diagnostic> {
        let tokens = crate::lexer::Lexer::new(src).tokenize().expect("lex");
        let (program, parse_errors) = crate::parser::Parser::new(tokens).parse();
        assert!(parse_errors.is_empty(), "parse errors: {parse_errors:?}");
        let mut checker = crate::semantic::TypeChecker::new();
        crate::register_prelude(&mut checker).expect("prelude");
        checker.check_program(&program);
        checker.errors
    }

    fn ok(src: &str) {
        let d = check(src);
        assert!(d.is_empty(), "expected clean, got {d:?}");
    }

    fn print_err(src: &str) {
        let d = check(src);
        assert!(
            d.iter().any(|d| format!("{:?}", d.code) == "E1402"),
            "expected E1402, got {d:?}"
        );
    }

    #[test]
    fn pr01_i64_ok() {
        ok("fn main() { println(42); print(1); }");
    }

    #[test]
    fn pr02_f64_ok() {
        ok("fn main() { println(2.5); }");
    }

    #[test]
    fn pr03_bool_ok() {
        ok("fn main() { println(true); }");
    }

    #[test]
    fn pr04_string_ok() {
        ok("fn main() { println(\"hi\"); }");
    }

    #[test]
    fn pr05_expression_ok() {
        ok("fn main() { println(1 + 2 * 3); println(\"a\" + \"b\"); }");
    }

    #[test]
    fn pr06_option_payload_printable_ok() {
        ok(
            "fn f(s: Option<String>) { match s { Some(value) => println(value), None => {} } } fn main() { f(Some(\"x\")); }",
        );
    }

    #[test]
    fn pr07_never_argument_ok() {
        // A panicking argument never reaches the print — allowed.
        ok("fn main() { println(panic(\"x\")); }");
    }

    #[test]
    fn pr08_print_and_println_same_rule() {
        print_err("fn main() { print(f64::parse(\"1\")); }");
        print_err("fn main() { println(f64::parse(\"1\")); }");
    }

    #[test]
    fn pr09_result_rejected() {
        print_err("fn main() { println(f64::parse(\"2.5\")); }");
    }

    #[test]
    fn pr10_option_display_supported() {
        ok("fn f(o: Option<i64>) { println(o); } fn main() { f(Some(1)); }");
    }

    #[test]
    fn pr11_class_rejected() {
        print_err("class P { pub x: i64; } fn main() { let p = new P(1); println(p); }");
    }

    #[test]
    fn pr12_enum_rejected() {
        print_err("enum Sig { Go, Stop, } fn main() { println(Sig::Go); }");
    }

    #[test]
    fn pr13_displayable_array_ok() {
        ok("import std::collections::Array; fn main() { let xs: Array<i64> = [1]; println(xs); }");
    }

    #[test]
    fn pr14_displayable_map_ok() {
        ok(
            "import std::collections::Map; fn main() { let m: Map<String, i64> = Map::new(); println(m); }",
        );
    }

    #[test]
    fn pr15_fn_value_rejected() {
        print_err("fn main() { let f = |x: i64| x; println(f); }");
    }

    #[test]
    fn pr16_range_rejected() {
        print_err("fn main() { let r = 0..3; println(r); }");
    }

    #[test]
    fn pr17_task_rejected() {
        print_err("fn g() -> i64 { return 1; } fn main() { let t = spawn g(); println(t); }");
    }

    #[test]
    fn pr18_void_call_rejected() {
        print_err("fn f() { } fn main() { println(f()); }");
    }

    #[test]
    fn pr19_nested_println_rejected() {
        print_err("fn main() { println(println(1)); }");
    }

    #[test]
    fn pr20_interface_value_rejected() {
        print_err(
            "interface Animal { fn speak(self) -> i64; } \
             class Dog implements Animal { pub fn speak(self) -> i64 { return 1; } } \
             fn main() { let a: Animal = new Dog(); println(a); }",
        );
    }
}

#[cfg(test)]
mod reference_alias_index_tests {
    use super::*;

    fn run(keys: &[usize], modes: &[u8], shape: u8) -> (Vec<Diagnostic>, (usize, usize)) {
        let mut params = Vec::new();
        let mut args = Vec::new();
        for (i, (&key, &mode)) in keys.iter().zip(modes).enumerate() {
            let span = Span::new(i, i + 1, 1, i + 1);
            let mut expr = Expr {
                kind: ExprKind::Var {
                    name: format!("x{key}"),
                },
                span,
                id: ExprId::fresh(),
            };
            if shape >= 1 {
                expr = Expr {
                    kind: ExprKind::FieldAccess {
                        object: Box::new(expr),
                        field: "field".into(),
                    },
                    span,
                    id: ExprId::fresh(),
                };
            }
            if shape >= 2 {
                expr = Expr {
                    kind: ExprKind::Index {
                        array: Box::new(expr),
                        index: Box::new(Expr {
                            kind: ExprKind::Integer { value: 0 },
                            span,
                            id: ExprId::fresh(),
                        }),
                    },
                    span,
                    id: ExprId::fresh(),
                };
            }
            params.push(ParamInfo {
                ty: Type::I64,
                mode: if mode == 0 {
                    ParamMode::Value
                } else {
                    ParamMode::Reference {
                        mutable: mode == 2,
                        ampersand_span: span,
                        mut_span: None,
                    }
                },
                sending: false,
                span,
                type_span: span,
            });
            args.push(CallArg {
                expr,
                mode: if mode == 0 {
                    CallArgMode::Value
                } else {
                    CallArgMode::Reference {
                        ampersand_span: span,
                        mut_span: (mode == 2).then_some(span),
                    }
                },
                span,
            });
        }
        let mut checker = TypeChecker::new();
        ALIAS_WORK.with(|work| work.set((0, 0)));
        checker.check_mut_reference_aliases(&params, &args);
        (checker.errors, ALIAS_WORK.with(|work| work.get()))
    }

    #[test]
    fn distinct_places_visit_no_prior_candidates() {
        for n in [128, 256, 512, 1024] {
            let (errors, work) = run(&(0..n).collect::<Vec<_>>(), &vec![2; n], 2);
            assert!(errors.is_empty());
            assert_eq!(work, (n, 0));
            println!(
                "distinct n={n} indexed_lookups={} candidate_visits={}",
                work.0, work.1
            );
        }
    }

    #[test]
    fn same_place_reports_every_required_pair() {
        for n in [16, 32, 64] {
            let (errors, work) = run(&vec![0; n], &vec![2; n], 0);
            let pairs = n * (n - 1) / 2;
            assert_eq!(work, (n, pairs));
            assert_eq!(errors.len(), pairs);
            println!(
                "repeated n={n} indexed_lookups={} candidate_visits={}",
                work.0, work.1
            );
        }
    }

    #[test]
    fn mixed_modes_keep_all_diagnostic_spans_and_order() {
        // Exhaust all value/shared/mutable mode combinations, including both orders
        // and multiple prior conflicts. Keep one unrelated place in the sequence.
        let keys = [0, 0, 1, 0, 0];
        for shape in 0..3 {
            for encoded in 0..243 {
                let mut remaining = encoded;
                let modes: Vec<_> = (0..5)
                    .map(|_| {
                        let mode = remaining % 3;
                        remaining /= 3;
                        mode as u8
                    })
                    .collect();
                let (errors, _) = run(&keys, &modes, shape);
                let mut expected = Vec::new();
                for i in 0..keys.len() {
                    for prior_mutable in [true, false] {
                        for j in 0..i {
                            if keys[i] != keys[j]
                                || (modes[j] == 2) != prior_mutable
                                || (modes[i] != 2 && !prior_mutable)
                            {
                                continue;
                            }
                            let label = if modes[i] != 2 {
                                "mutable reference passed here"
                            } else if prior_mutable {
                                "same mutable place passed here"
                            } else {
                                "same place used by another argument"
                            };
                            expected.push((i, j, label));
                        }
                    }
                }
                let actual: Vec<_> = errors
                    .iter()
                    .map(|error| {
                        assert_eq!(error.code, ErrorCode::E1706);
                        (
                            error.labels[0].span.start,
                            error.labels[1].span.start,
                            error.labels[1].message.as_str(),
                        )
                    })
                    .collect();
                assert_eq!(actual, expected, "shape={shape} modes={modes:?}");
            }
        }
    }
}

impl TypeChecker {
    /// Remember a call written with `spawn` before its arguments are checked.
    pub(super) fn note_spawned_call(&mut self, call: ExprId, spawn: Option<Span>) {
        if spawn.is_some() {
            self.local.spawned_calls.insert(call);
            if self.local.local_executor_depth > 0 {
                self.local.local_spawned_calls.insert(call);
            }
        }
    }

    /// A call written with `spawn` starts one task running it and has type
    /// `Task<T>` for the call's own result `T`; a `Task` result is not
    /// flattened. The receiver or callee value crosses the task boundary like
    /// an argument. Constant work per call node.
    pub(super) fn finish_spawn_site(&mut self, expr: &Expr, ty: Type, generation: usize) -> Type {
        let id = match expr {
            Expr {
                kind: ExprKind::Call { data: _c },

                id: _c_id,
                ..
            } => _c_id.to_owned(),
            Expr {
                kind: ExprKind::MethodCall { data: _m },

                id: _m_id,
                ..
            } => _m_id.to_owned(),
            Expr {
                kind: ExprKind::StaticCall { data: _s },

                id: _s_id,
                ..
            } => _s_id.to_owned(),
            _ => return ty,
        };
        if !self.local.spawned_calls.contains(&id) {
            return ty;
        }
        if self.error_generation != generation {
            // The call itself failed; its own error says why.
            return Self::error_type();
        }
        if self.local.local_spawned_calls.contains(&id) {
            return crate::semantic::builtin_types::BuiltinTypeId::LocalTask.apply(vec![ty]);
        }
        if !self.local.checked_spawn_captures.contains(&id) {
            use crate::semantic::builtin_types::BuiltinTypeId as B;
            let (args, transfers) = match expr {
                Expr {
                    kind: ExprKind::Call { data: c },
                    ..
                } => (c.args.as_slice(), false),
                Expr {
                    kind: ExprKind::MethodCall { data: m },

                    id: _m_id,
                    ..
                } => (
                    m.args.as_slice(),
                    matches!(
                        self.builtin_calls.candidate(&_m_id.to_owned()),
                        Some(Intrinsic::ChannelSend | Intrinsic::CellSet | Intrinsic::RwCellWrite)
                    ),
                ),
                Expr {
                    kind: ExprKind::StaticCall { data: s },
                    ..
                } => (
                    s.args.as_slice(),
                    self.resolve_static_call_class_quiet(&s.class)
                        .as_deref()
                        .and_then(B::from_name)
                        .and_then(|class| BuiltinConstructor::lookup(Some(class), &s.method))
                        .is_some_and(BuiltinConstructor::transfers),
                ),
                _ => unreachable!(),
            };
            // Dedicated builtin/constructor checkers can bypass ParamInfo.
            // Every such argument still crosses the task boundary. Transfer
            // operations need Send plus the ownership walk's exclusive proof;
            // all other shared captures need Sync, without an unproven loan.
            self.check_spawn_special_args(args, transfers);
        }
        match expr {
            Expr {
                kind: ExprKind::MethodCall { data: m },
                ..
            } => {
                if let Some(receiver) = self.expr_types.get(&m.object.id()).cloned() {
                    // Only a statically known method body is checked not to
                    // retain a lent receiver.
                    let loanable = matches!(&receiver, Type::Named(class)
                        if self
                            .lookup_method_in_hierarchy(class, &m.method)
                            .is_some_and(|(_, method)| !method.is_open));
                    self.check_spawn_operand(&receiver, &m.object, loanable);
                }
            }
            Expr {
                kind: ExprKind::Call { data: c },
                span: _c_span,
                id: _c_id,
                ..
            } => {
                if let Some(info) = self.symbols.lookup_var(&c.callee) {
                    let callee = info.ty.clone();
                    let value = Expr {
                        kind: ExprKind::Var {
                            name: c.callee.clone(),
                        },
                        span: _c_span.to_owned(),
                        id: _c_id.to_owned(),
                    };
                    self.check_spawn_operand(&callee, &value, false);
                }
            }
            _ => {}
        }
        if ty != Type::Void {
            self.check_spawn_result(&ty, expr.span());
        }
        crate::semantic::builtin_types::BuiltinTypeId::Task.apply(vec![ty])
    }
}

impl TypeChecker {
    /// W0802: a task started with `spawn` and bound to a local that nothing
    /// reads. One walk of the body; each binding and each variable read is
    /// one hash-map operation, so the pass is linear in the body size.
    pub(super) fn warn_unused_spawned_tasks(&mut self, body: &Block) {
        use crate::parser::iter::{AstEvent, AstWalk};
        if self.template_precheck {
            return;
        }
        struct Binding<'a> {
            name: &'a str,
            spawned: Option<&'a LetStmt>,
            used: bool,
        }
        let mut bindings: Vec<Binding<'_>> = Vec::new();
        let mut visible: HashMap<&str, Vec<usize>> = HashMap::new();
        let mut scopes: Vec<usize> = Vec::new();
        let mut lets: Vec<&LetStmt> = Vec::new();
        let mut armed: Option<&LetStmt> = None;
        let mut unused: Vec<&LetStmt> = Vec::new();
        for event in AstWalk::new(AstEvent::Block(body)) {
            match event {
                AstEvent::EnterScope => scopes.push(bindings.len()),
                AstEvent::ExitScope => {
                    let start = scopes.pop().unwrap_or(0);
                    for binding in bindings.drain(start..).rev() {
                        if let Some(shadows) = visible.get_mut(binding.name) {
                            shadows.pop();
                        }
                        if let Some(stmt) = binding.spawned
                            && !binding.used
                        {
                            unused.push(stmt);
                        }
                    }
                }
                AstEvent::Stmt(Stmt::Let(stmt)) => lets.push(stmt),
                AstEvent::ExitStmt(Stmt::Let(_)) => {
                    lets.pop();
                }
                AstEvent::ExitExpr(expr) => {
                    // The initializer just finished: the next binding is the
                    // `let` name, not a lambda parameter inside the value.
                    if let Some(stmt) = lets.last()
                        && std::ptr::eq(expr, &stmt.init)
                    {
                        armed = Some(stmt);
                    }
                }
                AstEvent::Bind(name) => {
                    let spawned = armed.take().filter(|stmt| {
                        stmt.init.spawn_keyword().is_some()
                            && !name.starts_with('_')
                            && !self
                                .local
                                .failed_checks
                                .contains(&super::body::FailedCheck::Value(stmt.init.id()))
                    });
                    visible.entry(name).or_default().push(bindings.len());
                    bindings.push(Binding {
                        name,
                        spawned,
                        used: false,
                    });
                }
                AstEvent::Expr(Expr {
                    kind: ExprKind::Var { name },
                    ..
                }) => {
                    if let Some(&index) = visible.get(name.as_str()).and_then(|v| v.last()) {
                        bindings[index].used = true;
                    }
                }
                _ => {}
            }
        }
        // A binding the walk never closed lives in the body's own scope.
        unused.extend(
            bindings
                .iter()
                .filter(|b| !b.used)
                .filter_map(|b| b.spawned),
        );
        unused.sort_by_key(|stmt| stmt.span.start);
        for stmt in unused {
            let mut diagnostic = Diagnostic::new(
                    Severity::Warning,
                    ErrorCode::W0802,
                    format!("spawned task `{}` is never used", stmt.name),
                )
                .with_label(Label::primary(stmt.span, "task bound here and never read"))
                .with_help(if self.local.local_spawned_calls.contains(&stmt.init.id()) {
                    format!("join it with `{}.join()` to await its result; unfinished local tasks are cancelled and drained at block exit", stmt.name)
                } else if self.shared_array_spawns.contains(&stmt.init.id()) {
                    format!("join it with `{}.join()` to await its result; unfinished array readers are cancelled and drained at block exit", stmt.name)
                } else {
                    format!("join it with `{}.join()`, or write `spawn f(args);` without `let` to detach it on purpose", stmt.name)
                });
            diagnostic.production.final_only = true;
            self.push(diagnostic);
        }
    }
}

#[cfg(test)]
mod loan_retention_order_tests {
    use super::*;
    use crate::compiler_db::effects::{ConditionalOwnership, LoanRetention};

    fn span(start: usize) -> Span {
        Span::new(start, start + 1, 1, start + 1)
    }

    #[test]
    fn loan_retention_witness_uses_earliest_solved_local_edge() {
        let mut checker = TypeChecker::new();
        let caller = FunctionId::free("caller");
        let helper = FunctionId::free("helper");
        let unknown = FunctionId::free("external");
        checker.effect_index.callables.extend([caller, helper]);
        checker.loan_retention.insert(
            caller,
            LoanRetention {
                via: vec![(unknown, span(90)), (helper, span(20))],
                ..Default::default()
            },
        );
        checker.loan_retention.insert(
            helper,
            LoanRetention {
                span: Some(span(100)),
                ..Default::default()
            },
        );
        // The unknown external edge seeds caller before helper propagation.
        // Once helper is solved, its earlier call site must be the witness.
        let retained = checker.resolve_loan_retention();
        assert_eq!(retained.sites.get(&caller), Some(&span(20)));
        assert_eq!(retained.sites.get(&helper), Some(&span(100)));
    }

    #[test]
    fn loan_retention_origins_match_reachability_oracle() {
        for graph in 0usize..512 {
            let mut edges = vec![Vec::new(); 3];
            for (caller, calls) in edges.iter_mut().enumerate() {
                for callee in 0..3 {
                    if graph & (1 << (caller * 3 + callee)) != 0 {
                        calls.push(callee);
                    }
                }
            }
            for mask in 0..8 {
                let seeds: Vec<_> = (0..3)
                    .map(|i| (mask & (1 << i) != 0).then(|| span(i + 1)))
                    .collect();
                let found = retention_origins(&edges, &seeds);
                for (root, origin) in found.iter().enumerate() {
                    let mut seen = [false; 3];
                    let mut pending = vec![root];
                    let mut expected = None;
                    while let Some(node) = pending.pop() {
                        if std::mem::replace(&mut seen[node], true) {
                            continue;
                        }
                        if let Some(seed) = seeds[node] {
                            expected = Some(expected.map_or(seed, |old: Span| old.min(seed)));
                        }
                        pending.extend(&edges[node]);
                    }
                    assert_eq!(*origin, expected, "graph={graph}, mask={mask}, root={root}");
                }
            }
        }
    }

    #[test]
    fn loan_retention_origins_scale_linearly() {
        for shape in ["chain", "cycle", "fanout"] {
            for size in [8, 32, 128] {
                let mut edges = vec![Vec::new(); size];
                for (i, calls) in edges.iter_mut().enumerate().take(size - 1) {
                    calls.push(if shape == "fanout" { size - 1 } else { i + 1 });
                }
                if shape == "cycle" {
                    edges[size - 1].push(0);
                }
                let mut seeds = vec![None; size];
                seeds[size - 1] = Some(span(10));
                assert_eq!(
                    retention_origins(&edges, &seeds),
                    vec![Some(span(10)); size]
                );
                let work = RETENTION_ORIGIN_WORK.with(|work| work.get());
                let edge_count = edges.iter().map(Vec::len).sum::<usize>();
                assert_eq!(work, 2 * size + edge_count);
                eprintln!(
                    "retention origins {shape} n={size} edges={edge_count} reduction_visits={work}"
                );
            }
        }
    }

    #[test]
    fn loan_retention_pending_diagnostics_follow_source_order() {
        let mut checker = TypeChecker::new();
        let retaining = FunctionId::free("retaining");
        let harmless = FunctionId::free("harmless");
        checker.effect_index.callables.extend([retaining, harmless]);
        checker.loan_retention.insert(
            retaining,
            LoanRetention {
                span: Some(span(200)),
                ..Default::default()
            },
        );
        for (name, starts, callee) in [
            ("last", vec![90, 70], retaining),
            ("first", vec![30, 10], retaining),
            ("safe", vec![40], harmless),
        ] {
            let callable = FunctionId::free(name);
            checker.effect_index.callables.insert(callable);
            checker.loan_retention.insert(
                callable,
                LoanRetention {
                    pending_escapes: starts
                        .into_iter()
                        .map(|start| ConditionalOwnership {
                            callees: vec![callee],
                            diagnostics: vec![
                                Diagnostic::new(
                                    Severity::Error,
                                    ErrorCode::E2408,
                                    "conditional ownership",
                                )
                                .with_label(Label::primary(span(start), "escape")),
                            ],
                        })
                        .collect(),
                    ..Default::default()
                },
            );
        }
        checker.resolve_loan_retention();
        assert_eq!(
            checker
                .errors
                .iter()
                .map(|d| d.primary_span().unwrap().start)
                .collect::<Vec<_>>(),
            vec![10, 30, 70, 90]
        );
        assert!(checker.errors.iter().all(|d| d.code == ErrorCode::E2408));
    }
}
