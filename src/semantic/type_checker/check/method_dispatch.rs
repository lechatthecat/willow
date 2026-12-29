use super::*;

#[willow_continuations::checker]
impl TypeChecker {
    pub(in crate::semantic::type_checker) fn check_method_call_expecting(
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
    pub(super) fn explain_parameter_method(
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
    pub(in crate::semantic::type_checker) fn check_receiver_method_call(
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
                super::super::bounds::BoundMethod::Found(owner, method) => {
                    if method.receiver_mutable {
                        self.local.array_access.require_access(
                            m.object.id(),
                            m.span,
                            super::super::array_access::AccessReason::MutableReference,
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
                super::super::bounds::BoundMethod::Ambiguous(owners)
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
        for callee in self.method_effect_ids(obj_ty, spelling, name) {
            self.record_spawnable_lock_effect_call(callee, m.span, m.spawn.is_some());
        }
        self.resolve_method(obj_ty, m, spelling, Some((name, lookup.into_signature())))
    }

    pub(super) fn report_renamed_method(
        &mut self,
        obj_ty: &Type,
        m: Expr<&MethodCallExpr>,
        current: &str,
    ) {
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
