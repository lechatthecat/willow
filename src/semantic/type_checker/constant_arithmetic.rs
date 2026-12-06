//! Diagnose guaranteed integer division faults without changing runtime folding.
use super::*;
use crate::parser::ast::ExprKind;

impl TypeChecker {
    /// Each contiguous operator tree is visited once after its types are known.
    /// Non-operator children have already checked their own operator trees. Keep
    /// only the traversal frontier, not a cache of every expression in a body.
    pub(super) fn check_constant_arithmetic(&mut self, root: &Expr) {
        enum Work<'a> {
            Enter(&'a Expr),
            Unary(Expr<&'a UnaryExpr>),
            Left(Expr<&'a BinaryExpr>),
            Binary(Expr<&'a BinaryExpr>, Option<i128>),
        }
        let mut work = vec![Work::Enter(root)];
        let mut value = None;
        while let Some(next) = work.pop() {
            #[cfg(test)]
            VISITS.with(|visits| visits.set(visits.get() + 1));
            match next {
                Work::Enter(
                    node @ Expr {
                        kind: ExprKind::Binary { data: binary },
                        ..
                    },
                ) => {
                    let binary = node.with_kind(&**binary);
                    work.push(Work::Left(binary));
                    work.push(Work::Enter(&binary.lhs));
                }
                Work::Enter(
                    node @ Expr {
                        kind: ExprKind::Unary { data: unary },
                        ..
                    },
                ) => {
                    let unary = node.with_kind(&**unary);
                    work.push(Work::Unary(unary));
                    work.push(Work::Enter(&unary.expr));
                }
                Work::Enter(leaf) => value = self.constant_integer_leaf(leaf),
                Work::Left(binary) => {
                    work.push(Work::Binary(binary, value));
                    work.push(Work::Enter(&binary.rhs));
                }
                Work::Unary(unary) => {
                    value = self
                        .expr_types
                        .get(&unary.id)
                        .and_then(Type::integer_layout)
                        .and_then(|layout| {
                            let operand = value?;
                            let result = match unary.op {
                                UnaryOp::Neg => operand.checked_neg()?,
                                UnaryOp::Not => layout.value(layout.wrap(!operand)),
                            };
                            layout.contains(result).then_some(result)
                        });
                }
                Work::Binary(binary, left) => {
                    let layout = self
                        .expr_types
                        .get(&binary.id)
                        .and_then(Type::integer_layout);
                    value = layout.and_then(|layout| {
                        // Type errors must retain their own diagnostics. In
                        // particular, float division by zero remains IEEE 754.
                        if self.expr_types.get(&binary.lhs.id())
                            != self.expr_types.get(&binary.rhs.id())
                        {
                            return None;
                        }
                        if matches!(binary.op, BinOp::Div | BinOp::Rem) {
                            let operation = if binary.op == BinOp::Div {
                                "division"
                            } else {
                                "remainder"
                            };
                            if value == Some(0) {
                                self.push_error(
                                    ErrorCode::E0202,
                                    format!("{operation} by constant zero"),
                                    binary.rhs.span(),
                                    "this divisor evaluates to zero",
                                );
                                return None;
                            }
                            if layout.signed && left == Some(layout.min()) && value == Some(-1) {
                                self.push_error(
                                    ErrorCode::E0202,
                                    format!(
                                        "constant integer overflow: `i{}::MIN {} -1`",
                                        layout.bits,
                                        binary.op.symbol()
                                    ),
                                    binary.span,
                                    "this operation overflows",
                                );
                                return None;
                            }
                        }
                        constant_binary(&binary.op, left?, value?, layout)
                    });
                }
            }
        }
    }

    fn constant_integer_leaf(&self, expr: &Expr) -> Option<i128> {
        match expr {
            // The positive magnitude of a negative minimum literal can exceed
            // the type's maximum. The enclosing unary node validates the result.
            Expr {
                kind: ExprKind::Integer { value },
                ..
            } => Some(*value),
            Expr {
                kind: ExprKind::Var { name },
                ..
            } if self.symbols.lookup_var(name).is_none() => {
                match self.symbols.lookup_func(name)?.constant.as_ref()? {
                    ConstValue::Integer(value) => Some(*value),
                    _ => None,
                }
            }
            Expr {
                kind: ExprKind::StaticCall { data: call },
                span: _call_span,
                ..
            } if call.is_bare_member(_call_span.to_owned()) => {
                match self
                    .symbols
                    .lookup_module_func(&call.class, &call.method)?
                    .constant
                    .as_ref()?
                {
                    ConstValue::Integer(value) => Some(*value),
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

/// Only propagate results identical under checked and wrapping policies. An
/// earlier overflow remains a runtime matter; it cannot prove a later divisor.
fn constant_binary(op: &BinOp, left: i128, right: i128, layout: IntegerLayout) -> Option<i128> {
    let result = match op {
        BinOp::Add => left.checked_add(right)?,
        BinOp::Sub => left.checked_sub(right)?,
        BinOp::Mul => left.checked_mul(right)?,
        BinOp::Div => left.checked_div(right)?,
        BinOp::Rem => left.checked_rem(right)?,
        BinOp::Pow if right >= 0 => match left {
            // These bases remain representable for the entire exponent range,
            // including u64::MAX. Handle them before narrowing the exponent.
            0 => i128::from(right == 0),
            1 => 1,
            -1 => {
                if right & 1 == 0 {
                    1
                } else {
                    -1
                }
            }
            // For |base| >= 2, exponent >= bits implies |result| >= 2^bits,
            // outside every supported layout. Leave such policy-dependent
            // overflow to runtime; smaller exponents fit u32 without loss.
            _ if right < i128::from(layout.bits) => left.checked_pow(right as u32)?,
            _ => return None,
        },
        BinOp::BitAnd => left & right,
        BinOp::BitOr => left | right,
        BinOp::BitXor => left ^ right,
        BinOp::Shl | BinOp::Shr if (0..i128::from(layout.bits)).contains(&right) => {
            if *op == BinOp::Shl {
                layout.value(layout.wrap(left << right))
            } else {
                left >> right
            }
        }
        _ => return None,
    };
    layout.contains(result).then_some(result)
}

#[cfg(test)]
thread_local! {
    static VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests;
