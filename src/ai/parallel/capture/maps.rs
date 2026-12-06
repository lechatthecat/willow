//! Capture collection rewrites from checked AST identities, never source regexes.
use super::*;
use crate::parser::ast::ExprKind;
use crate::semantic::builtin_types::{BuiltinTypeId, unary_arg};

#[derive(Clone)]
pub(crate) struct MapSite {
    pub declaration: Location,
    pub initializer: Location,
    pub loop_location: Location,
    pub input: Location,
    pub mapper: Location,
    /// The checked method token, not the start of a possibly grouped receiver.
    pub push_method: Location,
    pub element: String,
    pub adapter: bool,
    pub operation: RawOperation,
}

impl Builder<'_, '_> {
    pub(super) fn map_sites(&mut self, block: &Block) -> Vec<MapSite> {
        if self.checked.is_none() {
            return Vec::new();
        }
        let mut sites = Vec::new();
        let mut cleanup = false;
        for (ordinal, pair) in block.stmts.windows(2).take(OP_LIMIT).enumerate() {
            cleanup |= matches!(pair[0], Stmt::Defer(_));
            let (Stmt::Let(binding), Stmt::For(loop_)) = (&pair[0], &pair[1]) else {
                continue;
            };
            // An adjacent, empty destination has no aliases or earlier observations.
            // Reject reductions, early exits and extra statements as a different shape.
            let [Stmt::Expr(statement)] = loop_.body.stmts.as_slice() else {
                continue;
            };
            let Expr {
                kind: ExprKind::MethodCall { data: push },
                span: _push_span,
                ..
            } = &statement.expr
            else {
                continue;
            };
            if push.method.as_str() != "push" || push.args.len() != 1 || push.spawn.is_some() {
                continue;
            }
            let Expr {
                kind: ExprKind::Var { name: destination },
                ..
            } = &push.object
            else {
                continue;
            };
            if destination != &binding.name {
                continue;
            }
            let mapped = &push.args[0].expr;
            let (args, direct_call): (&[CallArg], bool) = match mapped {
                Expr {
                    kind: ExprKind::Call { data: call },
                    ..
                } => (&call.args, true),
                Expr {
                    kind: ExprKind::StaticCall { data: call },
                    span: _call_span,
                    ..
                } if !call.is_bare_member(_call_span.to_owned()) => (&call.args, true),
                _ => (&[], false),
            };
            let mut op = self.empty(loop_.span, ordinal);
            self.expression(&mut op, mapped);
            let direct_element = args.len() == 1
                && matches!(&args[0].expr, Expr { kind: ExprKind::Var { name }, .. } if name == &loop_.name);
            let closed_arguments = args
                .iter()
                .map(|arg| &arg.expr)
                .chain((!direct_call).then_some(mapped))
                .all(|expression| {
                    crate::parser::iter::AstWalk::new(crate::parser::iter::AstEvent::Expr(
                        expression,
                    ))
                    .all(|event| {
                        let crate::parser::iter::AstEvent::Expr(expr) = event else {
                            return true;
                        };
                        self.symbol(expr).is_none_or(|symbol| {
                            matches!(
                                symbol.kind,
                                SymbolKind::Function
                                    | SymbolKind::BuiltinFunction
                                    | SymbolKind::Const
                            ) || symbol.name == loop_.name
                                && symbol
                                    .location
                                    .as_ref()
                                    .is_some_and(|at| at.start == loop_.name_span.start)
                        })
                    })
                });
            let compatible = matches!(&binding.init, Expr { kind: ExprKind::ArrayLiteral { elements: values }, .. } if values.is_empty())
                && self
                    .ty(&binding.init)
                    .is_some_and(|ty| unary_arg(ty, BuiltinTypeId::Array) == Some(&Type::I64))
                && self.ty(&loop_.iterable).is_some_and(|ty| {
                    unary_arg(ty, BuiltinTypeId::FrozenArray) == Some(&Type::I64)
                })
                && self.ty(mapped) == Some(&Type::I64)
                && mapped.spawn_keyword().is_none()
                && (direct_element || closed_arguments)
                && args
                    .iter()
                    .all(|arg| matches!(arg.mode, CallArgMode::Value))
                && matches!(push.args[0].mode, CallArgMode::Value)
                && loop_.invariants.is_empty()
                && loop_.variant.is_none();
            let uses_destination = self.symbol(&push.object).is_none_or(|destination| {
                let mut walk = crate::parser::iter::AstWalk::new(
                    crate::parser::iter::AstEvent::Expr(&loop_.iterable),
                );
                walk.any(|event| {
                    matches!(event, crate::parser::iter::AstEvent::Expr(expr)
                    if self.symbol(expr).is_some_and(|symbol| symbol.id == destination.id))
                })
            });
            if uses_destination {
                self.reason(
                    &mut op,
                    "map.signature",
                    Certainty::Policy,
                    loop_.iterable.span(),
                );
            }
            if !compatible {
                let mut reason = Reason::new(
                    "map.signature",
                    Certainty::Policy,
                    location(self.path, loop_.span),
                );
                reason.detail = Some(format!(
                    "Requires an empty Array<i64> destination, FrozenArray<i64> input, i64 mapper result and closed value arguments (constants or the loop element) without loop contracts; checked input={:?}, result={:?}, destination={:?}.",
                    self.ty(&loop_.iterable),
                    self.ty(mapped),
                    self.ty(&binding.init)
                ));
                op.value.reasons.push(reason);
            }
            // Capture freedom is a separate checked property, propagated through
            // complete indirect target sets. Purity alone does not prove it.
            let named = if direct_call {
                self.index
                    .calls
                    .get(&(self.owner, mapped.span().start, mapped.span().end))
                    .is_some_and(|calls| {
                        !calls.is_empty()
                            && calls.iter().all(|c| {
                                self.index.noncapturing_targets.contains(c.target.as_str())
                                    && c.fallback.is_empty()
                                    && (direct_element || c.indirect.is_none())
                            })
                    })
            } else {
                op.calls.iter().all(|call| {
                    self.index
                        .noncapturing_targets
                        .contains(call.target.as_str())
                })
            };
            if !named {
                let mut reason = Reason::new(
                    "map.capture",
                    Certainty::Unknown,
                    location(self.path, mapped.span()),
                );
                reason.detail = Some("Every resolved mapper target needs a proven empty capture environment; purity or shareability alone is insufficient.".into());
                op.value.reasons.push(reason);
            }
            if cleanup {
                self.reason(&mut op, "cleanup.defer", Certainty::Policy, loop_.span);
            }
            sites.push(MapSite {
                declaration: location(self.path, binding.span),
                initializer: location(self.path, binding.init.span()),
                loop_location: location(self.path, loop_.span),
                input: Location {
                    path: self.path.into(),
                    start: loop_.iterable.span().start,
                    end: loop_.body.span.start,
                    display: None,
                },
                mapper: Location {
                    path: self.path.into(),
                    start: mapped.span().start,
                    end: args
                        .first()
                        .map_or(mapped.span().end, |a| a.expr.span().start),
                    display: None,
                },
                push_method: location(self.path, _push_span.to_owned()),
                element: loop_.name.clone(),
                adapter: !direct_element || self.generic_map_call(mapped),
                operation: op,
            });
        }
        sites
    }

    fn generic_map_call(&self, expression: &Expr) -> bool {
        let start = match expression {
            Expr {
                kind: ExprKind::Call { data: _call },
                span: _call_span,
                ..
            } => _call_span.to_owned().start,
            Expr {
                kind: ExprKind::StaticCall { data: call },
                ..
            } => call.method_span.start,
            _ => return false,
        };
        // Hydrated calls have already been specialized and may have no type_args.
        // Use the checked reference to the source declaration's retained binders,
        // including calls whose type arguments were inferred rather than written.
        self.index
            .references
            .get(&(self.path, start))
            .into_iter()
            .flatten()
            .filter_map(|reference| self.index.symbols.get(reference.target.as_str()))
            .any(|symbol| {
                !symbol.details.type_params.is_empty()
                    || !symbol.details.owner_type_params.is_empty()
            })
    }
}
