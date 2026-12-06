//! Direct panic classification from typed operators and body events.
//! Callable resolution, propagation and query caching remain in the effect solver.

use super::{CHECKED_PANIC, PANIC};
use crate::driver::OverflowChecks;
use crate::id_collections::IdMap;
use crate::parser::ast::ExprKind;
use crate::parser::ast::*;
#[cfg(test)]
use crate::parser::iter::{AstEvent, AstWalk};
use crate::semantic::effects::RuntimeEffects;

/// Direct hazards a body performs itself, independent of what it calls.
///
/// Direct hazards accumulate independently of traversal order. The explicit
/// worklist keeps this read-only analysis independent of expression depth.
pub(super) struct HazardVisitor<'a, N> {
    pub(super) panics: bool,
    /// Overflow fault paths disabled by the resolved policy.
    pub(super) checked_panics: bool,
    pub(super) checked_span: Option<crate::diagnostics::Span>,
    pub(super) panic_span: Option<crate::diagnostics::Span>,
    pub(super) expr_types: &'a IdMap<ExprId, Type<N>>,
    pub(super) overflow_checks: OverflowChecks,
}

impl<N> HazardVisitor<'_, N> {
    fn mark_direct(&mut self, span: crate::diagnostics::Span) {
        self.panics = true;
        earliest(&mut self.panic_span, span);
    }
    /// Checked arithmetic panics only with overflow checks. Without them it
    /// still feeds the profile-independent [`CHECKED_PANIC`] summary.
    fn mark_checked(&mut self, span: crate::diagnostics::Span, enabled: bool) {
        if enabled {
            self.mark_direct(span);
        } else {
            self.checked_panics = true;
            earliest(&mut self.checked_span, span);
        }
    }
}

/// Keep the first hazard in source order, independent of traversal order.
fn earliest(slot: &mut Option<crate::diagnostics::Span>, span: crate::diagnostics::Span) {
    if slot.is_none_or(|old| {
        (span.file_id.0, span.start, span.end) < (old.file_id.0, old.start, old.end)
    }) {
        *slot = Some(span);
    }
}

/// Profile-independent hazard of one typed operator, excluding its operands.
/// Shared by compiler body effects and read-only query argument analysis.
/// Callers visit children independently; missing types remain conservative.
pub(crate) fn operator_panic_effect<N>(expression: &Expr, ty: Option<&Type<N>>) -> RuntimeEffects {
    match expression {
        Expr {
            kind: ExprKind::Binary { data: expr },
            ..
        } => {
            // Reuse checked expression types; unknown additions remain
            // conservative for direct backend users without artifacts.
            let concat = expr.op == BinOp::Add
                && !matches!(
                    ty,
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
                );
            // Only integer division keeps a zero/overflow guard, and a
            // literal divisor other than 0 and -1 can trip neither.
            let guarded_division = matches!(expr.op, BinOp::Div | BinOp::Rem)
                && !matches!(ty, Some(Type::F64))
                && !matches!(expr.rhs, Expr { kind: ExprKind::Integer { value: divisor }, .. } if divisor != 0 && divisor != -1);
            // `f64 **` lowers to a plain float power with no guard. Integer
            // `**` guards a runtime exponent's sign; a literal exponent
            // unrolls into a multiplication chain, which only debug builds
            // check, and `0`/`1` multiply nothing (see `emit_pow`).
            let float_pow = matches!(ty, Some(Type::F64));
            let pow_literal = match expr.rhs {
                Expr {
                    kind: ExprKind::Integer { value: exponent },
                    ..
                } if exponent >= 0 => Some(exponent),
                _ => None,
            };
            let integer = ty.and_then(Type::integer_layout);
            let guarded_pow = expr.op == BinOp::Pow
                && !float_pow
                && integer.is_none_or(|layout| layout.signed)
                && pow_literal.is_none();
            // Checked builds test integer `+ - *` for overflow and a shift
            // amount outside `0..64` unless it is an in-range literal.
            let checked = matches!(expr.op, BinOp::Add | BinOp::Sub | BinOp::Mul)
                && !matches!(ty, Some(Type::F64))
                || matches!(expr.op, BinOp::Shl | BinOp::Shr)
                    && !matches!(expr.rhs, Expr { kind: ExprKind::Integer { value: amount }, .. } if (0..i128::from(integer.map_or(64, |layout| layout.bits))).contains(&amount))
                || expr.op == BinOp::Pow
                    && !float_pow
                    && (pow_literal.is_some_and(|exponent| exponent >= 2)
                        || integer.is_some_and(|layout| !layout.signed) && pow_literal.is_none());
            if concat || guarded_division || guarded_pow {
                PANIC
            } else if checked {
                CHECKED_PANIC
            } else {
                RuntimeEffects::NONE
            }
        }
        Expr {
            kind: ExprKind::Unary { data: unary },
            ..
        } if unary.op == UnaryOp::Neg
            && !matches!(
                unary.expr,
                Expr {
                    kind: ExprKind::Integer { .. },
                    ..
                }
            )
            && !matches!(ty, Some(Type::F64)) =>
        {
            CHECKED_PANIC
        }
        _ => RuntimeEffects::NONE,
    }
}

impl<N> HazardVisitor<'_, N> {
    #[cfg(test)]
    pub(super) fn visit_block(&mut self, block: &Block) {
        let mut walk = AstWalk::new(AstEvent::Block(block));
        while let Some(event) = walk.next() {
            match event {
                // A lambda is analyzed as its own callable.
                AstEvent::Lambda(_) => walk.skip_children(),
                AstEvent::Stmt(stmt) => self.visit_stmt(stmt),
                AstEvent::Expr(expr) => self.visit_expr(expr),
                _ => {}
            }
        }
    }

    pub(super) fn visit_stmt(&mut self, statement: &Stmt) {
        match statement {
            // Bounds guard.
            // Recursive acquisition and a lost ownership token are recoverable
            // language faults.
            Stmt::IndexAssign(_) | Stmt::Lock(_) => self.mark_direct(statement.span()),
            // `super.init` is an unresolved edge in the shared graph, which
            // already makes the body conservative.
            Stmt::Let(_)
            | Stmt::SuperInit(_)
            | Stmt::Assign(_)
            | Stmt::FieldAssign(_)
            | Stmt::StaticFieldAssign(_)
            | Stmt::If(_)
            | Stmt::While(_)
            | Stmt::Break(_)
            | Stmt::Continue(_)
            | Stmt::Defer(_)
            | Stmt::For(_)
            | Stmt::Return(_)
            | Stmt::Expr(_) => {}
        }
    }

    pub(super) fn visit_expr(&mut self, expression: &Expr) {
        match expression {
            Expr {
                kind: ExprKind::Binary { .. },
                ..
            }
            | Expr {
                kind: ExprKind::Unary { .. },
                ..
            } => {
                let ty = self.expr_types.get(&expression.id());
                let effect = operator_panic_effect(expression, ty);
                if effect.intersects(PANIC) {
                    self.mark_direct(expression.span());
                } else if effect.intersects(CHECKED_PANIC) {
                    let enabled = if matches!(expression, Expr { kind: ExprKind::Binary { data: b },   .. } if matches!(b.op, BinOp::Shl | BinOp::Shr))
                    {
                        self.overflow_checks.other
                    } else {
                        ty.and_then(Type::integer_layout)
                            .map_or(self.overflow_checks.i64_arithmetic, |layout| {
                                self.overflow_checks.arithmetic(layout)
                            })
                    };
                    self.mark_checked(expression.span(), enabled);
                }
            }
            Expr {
                kind: ExprKind::Select { .. },
                ..
            }
            | Expr {
                kind: ExprKind::Print { .. },
                ..
            }
            | Expr {
                kind: ExprKind::Index { .. },
                ..
            } => self.mark_direct(expression.span()),
            // Object/interface display may invoke user `to_string` code.
            // Bounds guard.
            // Every call form is an edge in the shared graph, classified by
            // `classify_edge` rather than here. A field access lowers to a
            // plain load of a checked layout offset with no language-level
            // guard; its receiver is visited on its own.
            Expr {
                kind: ExprKind::FieldAccess { .. },
                ..
            }
            | Expr {
                kind: ExprKind::Call { .. },
                ..
            }
            | Expr {
                kind: ExprKind::MethodCall { .. },
                ..
            }
            | Expr {
                kind: ExprKind::StaticCall { .. },
                ..
            }
            | Expr {
                kind: ExprKind::New { .. },
                ..
            }
            | Expr {
                kind: ExprKind::Integer { .. },
                ..
            }
            | Expr {
                kind: ExprKind::Char { .. },
                ..
            }
            | Expr {
                kind: ExprKind::Float { .. },
                ..
            }
            | Expr {
                kind: ExprKind::Bool { .. },
                ..
            }
            | Expr {
                kind: ExprKind::String { .. },
                ..
            }
            | Expr {
                kind: ExprKind::Var { .. },
                ..
            }
            | Expr {
                kind: ExprKind::StaticField { .. },
                ..
            }
            | Expr {
                kind: ExprKind::ObjectLiteral { .. },
                ..
            }
            | Expr {
                kind: ExprKind::Ternary { .. },
                ..
            }
            | Expr {
                kind: ExprKind::Range { .. },
                ..
            }
            | Expr {
                kind: ExprKind::Lambda { .. },
                ..
            }
            | Expr {
                kind: ExprKind::Match { .. },
                ..
            }
            | Expr {
                kind: ExprKind::TryPropagate { .. },
                ..
            }
            | Expr {
                kind: ExprKind::ArrayLiteral { .. },
                ..
            } => {}
        }
    }
}
