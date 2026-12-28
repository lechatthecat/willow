//! Effect classification of captured expressions.

use super::*;

impl CaptureExpressionContext<'_> {
    pub(super) fn effects(&self, e: &Expr) -> u16 {
        let Self {
            id: _,
            types,
            calls,
            symbols,
            builtin_aliases,
        } = *self;
        match e {
            Expr {
                kind: ExprKind::String { .. },
                ..
            }
            | Expr {
                kind: ExprKind::New { .. },
                ..
            }
            | Expr {
                kind: ExprKind::ArrayLiteral { .. },
                ..
            }
            | Expr {
                kind: ExprKind::ObjectLiteral { .. },
                ..
            } => RuntimeEffects::MAY_ALLOCATE.bits(),
            // Select parks the task. Its case expressions/bodies are
            // visited independently below.
            Expr {
                kind: ExprKind::Select { .. },
                ..
            } => RuntimeEffects::MAY_ALLOCATE
                .union(RuntimeEffects::MAY_SUSPEND)
                .union(RuntimeEffects::MAY_PREEMPT)
                .union(RuntimeEffects::MAY_PANIC)
                .bits(),
            Expr {
                kind: ExprKind::Binary { data: b },

                id: _b_id,
                ..
            } if b.op == BinOp::Add
                && matches!(types.get(&_b_id.to_owned()), Some(Type::String)) =>
            {
                willow_abi::runtime_symbol("willow_string_concat")
                    .expect("string concat ABI")
                    .effects()
                    .bits()
            }
            Expr {
                kind: ExprKind::Print { .. },
                ..
            } => RuntimeEffects::ALL.bits(),
            Expr {
                kind: ExprKind::Binary { data: b },

                id: _b_id,
                ..
            } if b.op == BinOp::Add
                && !matches!(
                    types.get(&_b_id.to_owned()),
                    Some(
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
                    )
                ) =>
            {
                RuntimeEffects::ALL.bits()
            }
            Expr {
                kind: ExprKind::MethodCall { .. },
                ..
            } => calls
                .get(&e.id())
                .and_then(|target| target.as_ref())
                .and_then(crate::semantic::intrinsics::builtin_target_effects)
                .map_or(0, |effects| effects.bits()),
            // Both bare/imported calls and qualified static-call syntax resolve
            // to the same output identity. Capture before namespace handling,
            // which cannot classify the synthetic output owner.
            Expr {
                kind: ExprKind::Call { .. },
                ..
            }
            | Expr {
                kind: ExprKind::StaticCall { .. },
                ..
            } if is_output_call(calls, e.id()) => calls
                .get(&e.id())
                .and_then(Option::as_ref)
                .and_then(crate::semantic::intrinsics::builtin_target_effects)
                .map_or(0, |effects| {
                    effects.intersection(RuntimeEffects::ALL).bits()
                }),
            Expr {
                kind: ExprKind::StaticCall { .. },
                ..
            } => calls
                .get(&e.id())
                .and_then(|target| target.as_ref())
                .filter(|target| {
                    target
                        .owner()
                        .is_some_and(|owner| symbols.lookup_class(&owner).is_none())
                })
                .and_then(|target| {
                    crate::semantic::intrinsics::builtin_static_effects(target, builtin_aliases)
                })
                .map_or(0, |effects| effects.bits()),
            Expr {
                kind: ExprKind::Call { data: c },

                id: _c_id,
                ..
            } if symbols
                .lookup_func(&c.callee)
                .is_none_or(|f| f.declaration_span.end == 0) =>
            {
                // Source panic lowers to the recoverable raising helper, not
                // the fatal legacy entry point. Include its payload allocation.
                // The language wait operations lower to poll states, not the
                // foreign/native adapters whose ABI also permits blocking.
                let builtin = calls
                    .get(&_c_id.to_owned())
                    .and_then(Option::as_ref)
                    .and_then(|id| id.builtin());
                if builtin.is_some_and(crate::semantic::intrinsics::FreeBuiltin::suspends) {
                    return RuntimeEffects::MAY_SUSPEND.bits();
                }
                let runtime = if builtin == Some(crate::semantic::intrinsics::FreeBuiltin::Panic) {
                    Some("willow_panic_raise")
                } else {
                    builtin.and_then(crate::semantic::intrinsics::FreeBuiltin::runtime)
                };
                runtime
                    .and_then(willow_abi::runtime_symbol)
                    .map_or(0, |s| s.effects().intersection(RuntimeEffects::ALL).bits())
            }
            _ => 0,
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Keep the exhaustive expression dispatch and its source-order behavior together; named AST fields expand the patterns"
    )]
    pub(super) fn capture(
        &self,
        e: &Expr,
        result: &mut CapturedUnit,
        bits: &mut u16,
    ) -> (u16, Span, &'static str) {
        let Self {
            id,
            types,
            calls,
            symbols,
            builtin_aliases,
        } = *self;
        if let Expr {
            kind: ExprKind::Match { data: m },
            ..
        } = e
            && let Expr {
                kind: ExprKind::FieldAccess { field: name, .. },
                ..
            } = m.scrutinee.as_ref()
        {
            let label = crate::semantic::type_checker::expr_text::simple_expr_text(&m.scrutinee)
                .unwrap_or_else(|| format!("(...).{name}"));
            result
                .semantic
                .field_call_names
                .insert(m.scrutinee.span(), label);
        }
        if let Some(target) = calls.get(&e.id()) {
            let operation = match e {
                Expr { kind: ExprKind::Call { data: c }, span: _c_span,  .. } => Some(if c.callee == "$field_callable" {
                    result
                        .semantic
                        .field_call_names
                        .get(&_c_span.to_owned())
                        .cloned()
                        .unwrap_or_else(|| c.callee.clone())
                } else {
                    c.callee.clone()
                }),
                Expr { kind: ExprKind::MethodCall { data: c },   .. } => Some(c.method.as_str().to_owned()),
                Expr { kind: ExprKind::StaticCall { data: c },   .. } => Some(QualifiedName::join(&c.class, &c.method)),
                Expr { kind: ExprKind::New { data: c },  id: _c_id, .. } if types.get(&_c_id.to_owned()).is_some_and(|ty| {
                    matches!(ty, Type::Named(name) if symbols.lookup_class(name).is_some_and(|class| class.constructor.is_some()))
                }) => Some(QualifiedName::join(&c.class_name, "init")),
                _ => None,
            };
            let source_function = matches!(e, Expr { kind: ExprKind::Call { data: call },   .. }
                if symbols.lookup_func(&call.callee).is_some_and(|f| f.declaration_span.end != 0));
            let builtin = !source_function
                && target.as_ref().is_some_and(|target| {
                    crate::semantic::intrinsics::builtin_target_effects(target)
                        .or_else(|| {
                            crate::semantic::intrinsics::builtin_static_effects(
                                target,
                                builtin_aliases,
                            )
                        })
                        .is_some()
                });
            if builtin && let Some(target) = target {
                result.semantic.builtin_calls.push((id, e.span(), *target));
                if let Some(operation) = &operation {
                    let operation = match &e.kind {
                        ExprKind::MethodCall { data: call }
                            if matches!(types.get(&call.object.id()), Some(Type::String)) =>
                        {
                            format!("String.{}", call.method)
                        }
                        _ => operation.clone(),
                    };
                    let runtime = crate::semantic::intrinsics::builtin_target_effects(target)
                        .or_else(|| {
                            crate::semantic::intrinsics::builtin_static_effects(
                                target,
                                builtin_aliases,
                            )
                        })
                        .expect("resolved builtin effects");
                    if let Some(operation) =
                        io_effects::builtin(*target, builtin_aliases, e, runtime)
                    {
                        result
                            .semantic
                            .io_operations
                            .entry(id)
                            .or_default()
                            .insert(operation);
                    }
                    let normal = crate::semantic::intrinsics::builtin_contract_effects(
                        target,
                        builtin_aliases,
                    )
                    .expect("resolved builtin contract");
                    let categories = normal.intersection(RuntimeEffects::IO_CATEGORIES);
                    if !categories.is_empty() {
                        result
                            .semantic
                            .capability(id, categories.bits(), e.span(), &operation);
                    }
                    let panic =
                        target.builtin() == Some(crate::semantic::intrinsics::FreeBuiltin::Panic);
                    result.semantic.builtin_effect_paths(
                        id,
                        e.span(),
                        &operation,
                        normal.contains(RuntimeEffects::MAY_ALLOCATE),
                        panic
                            || (runtime.contains(RuntimeEffects::MAY_ALLOCATE)
                                && runtime.contains(RuntimeEffects::MAY_PANIC)),
                    );
                }
            }
            if !builtin && let Some(operation) = operation {
                if let Some(keyword) = e.spawn_keyword() {
                    result.semantic.spawn_sites.insert(e.span(), keyword);
                }
                result.semantic.call_sites.push(semantic::CapturedCallSite {
                    caller: id,
                    span: e.span(),
                    target: *target,
                    operation,
                });
            }
        }
        if let Expr {
            kind: ExprKind::Binary { data: binary },
            ..
        } = e
            && binary.op == BinOp::Add
            && matches!(types.get(&e.id()), Some(Type::String))
        {
            let effects = self.effects(e);
            result.semantic.builtin_effect_paths(
                id,
                e.span(),
                "String.concat",
                true,
                effects & RuntimeEffects::MAY_PANIC.bits() != 0,
            );
        }
        // A resolved enum variant has no callable body. Keep its
        // allocation bound tied to the construction site rather
        // than exposing a propagated bit without any witness.
        if matches!(
            e,
            Expr {
                kind: ExprKind::StaticCall { .. },
                ..
            }
        ) && calls
            .get(&e.id())
            .and_then(|target| *target)
            .and_then(|target| target.owner_type())
            .is_some_and(|owner| symbols.lookup_enum(&owner.to_string()).is_some())
        {
            *bits |= RuntimeEffects::MAY_ALLOCATE.bits();
            result.semantic.capability(
                id,
                RuntimeEffects::MAY_ALLOCATE.bits(),
                e.span(),
                "enum-allocation",
            );
        }
        let spawned = e.spawn_keyword().is_some();
        let effects = if spawned {
            (self.effects(e) & !RuntimeEffects::MAY_SUSPEND.bits())
                | RuntimeEffects::MAY_ALLOCATE.bits()
        } else {
            self.effects(e)
        };
        if let Some(intrinsic) = calls
            .get(&e.id())
            .and_then(|target| target.as_ref())
            .and_then(Intrinsic::from_function_id)
        {
            let operation = match intrinsic {
                Intrinsic::ChannelSend => Some("channel-send"),
                Intrinsic::ChannelRecv => Some("channel-recv"),
                Intrinsic::ChannelRecvOpt => Some("channel-recv-opt"),
                _ => None,
            };
            if let Some(operation) = operation {
                result
                    .semantic
                    .channel_site(id, e.span(), operation, spawned);
            }
        }
        let operation = match e {
            Expr {
                kind: ExprKind::String { .. },
                ..
            } => "string-literal-allocation",
            Expr {
                kind: ExprKind::New { .. },
                ..
            } => "object-allocation",
            Expr {
                kind: ExprKind::ArrayLiteral { .. },
                ..
            } => "array-allocation",
            Expr {
                kind: ExprKind::ObjectLiteral { .. },
                ..
            } => "object-literal-allocation",
            Expr {
                kind: ExprKind::Select { .. },
                ..
            } => "select",
            Expr {
                kind: ExprKind::Print { .. },
                ..
            } => "print",
            Expr {
                kind: ExprKind::Call { .. },
                ..
            }
            | Expr {
                kind: ExprKind::StaticCall { .. },
                ..
            } if is_output_call(calls, e.id()) => "print",
            Expr {
                kind: ExprKind::Binary { data: b },

                id: _b_id,
                ..
            } if matches!(types.get(&_b_id.to_owned()), Some(Type::String)) => {
                "string-concatenation"
            }
            Expr {
                kind: ExprKind::Binary { .. },
                ..
            } => "non-scalar-addition",
            Expr {
                kind: ExprKind::MethodCall { .. },
                ..
            } => "builtin-method-call",
            Expr {
                kind: ExprKind::Call { .. },
                ..
            }
            | Expr {
                kind: ExprKind::StaticCall { .. },
                ..
            } => "builtin-call",
            _ => "expression",
        };
        if effects != 0 {
            result.semantic.capability(id, effects, e.span(), operation);
        }
        // Retain each resolved wait site, even when another operation already
        // owns the summary's suspension bit. The wire field `awaited_type`
        // describes the join receiver; it does not enable removed syntax.
        if let Some(target) = calls.get(&e.id()).and_then(Option::as_ref) {
            match (e, Intrinsic::from_function_id(target)) {
                (
                    Expr {
                        kind: ExprKind::MethodCall { data: call },
                        ..
                    },
                    Some(Intrinsic::TaskJoin | Intrinsic::TaskJoinResult),
                ) => {
                    result.semantic.await_type(
                        id,
                        e.span(),
                        types.get(&call.object.id()),
                        true,
                        spawned,
                    );
                }
                (
                    Expr {
                        kind: ExprKind::Call { .. },
                        ..
                    },
                    _,
                ) if matches!(
                    target.builtin(),
                    Some(
                        crate::semantic::intrinsics::FreeBuiltin::Sleep
                            | crate::semantic::intrinsics::FreeBuiltin::Yield
                    )
                ) =>
                {
                    result
                        .semantic
                        .await_type(id, e.span(), Some(&Type::Void), true, spawned);
                }
                _ => {}
            }
        }
        (effects, e.span(), operation)
    }
}
