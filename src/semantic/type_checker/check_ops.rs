use crate::diagnostics::{Diagnostic, ErrorCode, Label, Severity, Span};
use crate::parser::ast::ExprKind;
use crate::parser::ast::*;
use crate::qualified_name::QualifiedName;
use crate::semantic::builtin_types::BuiltinTypeId as Builtin;

use super::*;

#[willow_continuations::checker]
impl TypeChecker {
    /// Whether `==`/`!=` is defined on `ty`: by value on
    /// scalars, strings, and payload-free enums (the value is its tag), and by
    /// reference identity on class and interface values. Containers, payload
    /// enums, `Result`, and callables have no equality, so they are rejected
    /// here rather than reaching lowering without an operand.
    fn supports_equality(&self, ty: &Type) -> bool {
        match ty {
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
            | Type::Never => true,
            Type::Named(name) => {
                self.symbols.lookup_class(name).is_some()
                    || self.symbols.lookup_interface(name).is_some()
                    || self.symbols.lookup_enum(name).is_some_and(|info| {
                        info.type_params.is_empty()
                            && info
                                .variants
                                .iter()
                                .all(|variant| variant.payload_types.is_empty())
                    })
            }
            Type::Generic(name, _) => self.symbols.lookup_interface(name).is_some(),
            _ => false,
        }
    }

    pub(super) fn check_object_literal(&mut self, literal: Expr<&ObjectLiteralExpr>) -> Type {
        for field in &literal.fields {
            self.check_expr(&field.value);
        }
        let mut diagnostic = Diagnostic::new(
            Severity::Error,
            ErrorCode::E0102,
            format!(
                "object literal construction for `{}` is no longer supported",
                literal.class
            ),
        )
        .with_label(Label::primary(literal.span, "object literal used here"))
        .with_help(format!(
            "use `new {}(...)` and pass fields in constructor order",
            literal.class
        ));
        if let Some(field) = literal.fields.first() {
            diagnostic = diagnostic.with_label(Label::secondary(
                field.span,
                "named field syntax is part of the old construction form",
            ));
        }
        self.push(diagnostic);
        Self::error_type()
    }

    /// Traverse contiguous unary/binary trees on the heap. Non-operator leaves
    /// still use normal checking so contextual and callable state is preserved.
    pub(super) fn check_operator_tree(&mut self, expr: &Expr) -> Type {
        self.check_operator_tree_expecting(expr, None, false)
    }

    pub(super) fn check_operator_tree_expecting(
        &mut self,
        expr: &Expr,
        expected: Option<&Type>,
        checked: bool,
    ) -> Type {
        use crate::semantic::array_parameters::is_integer_literal;
        enum Work<'a> {
            Enter(&'a Expr, Option<Type>),
            AfterRightForLiteral(Expr<&'a BinaryExpr>),
            AfterLeft(Expr<&'a BinaryExpr>),
            FinishBinary(Expr<&'a BinaryExpr>, Type),
            AfterRightForBareNoneLhs(Expr<&'a BinaryExpr>),
            FinishUnary(Expr<&'a UnaryExpr>),
        }
        let mut work = vec![Work::Enter(expr, expected.cloned())];
        let mut value = Type::Void;
        while let Some(next) = work.pop() {
            match next {
                Work::Enter(
                    node @ Expr {
                        kind: ExprKind::Binary { data: binary },
                        ..
                    },
                    context,
                ) => {
                    let binary = node.with_kind(&**binary);
                    if context.is_none()
                        && is_integer_literal(&binary.lhs)
                        && !is_integer_literal(&binary.rhs)
                    {
                        work.push(Work::AfterRightForLiteral(binary));
                        work.push(Work::Enter(&binary.rhs, None));
                        continue;
                    }
                    if matches!(binary.op, BinOp::Eq | BinOp::Ne)
                        && is_option_none_expr(self, &binary.lhs)
                    {
                        // A bare None on the left derives its Option context
                        // from the right, retaining the original evaluation order.
                        work.push(Work::AfterRightForBareNoneLhs(binary));
                        work.push(Work::Enter(&binary.rhs, None));
                    } else {
                        work.push(Work::AfterLeft(binary));
                        work.push(Work::Enter(&binary.lhs, context));
                    }
                }
                Work::Enter(
                    node @ Expr {
                        kind: ExprKind::Unary { data: unary },
                        span: _unary_span,
                        id: _unary_id,
                        ..
                    },
                    context,
                ) => {
                    let unary = node.with_kind(&**unary);
                    if unary.op == UnaryOp::Neg
                        && let Expr {
                            kind: ExprKind::Integer { value: n },
                            ..
                        } = &unary.expr
                    {
                        let ty = context.unwrap_or(Type::I64);
                        if let Some(layout) = ty.integer_layout() {
                            if !layout.contains(-*n) {
                                let message = self.negative_literal_message(*n, &ty, layout);
                                self.push_error(
                                    ErrorCode::E0052,
                                    message,
                                    _unary_span.to_owned(),
                                    "integer literal out of range",
                                );
                            }
                            self.expr_types.insert(unary.expr.id(), ty.clone());
                            self.expr_types.insert(_unary_id.to_owned(), ty.clone());
                            value = ty;
                            continue;
                        }
                        work.push(Work::FinishUnary(unary));
                        work.push(Work::Enter(&unary.expr, Some(ty)));
                        continue;
                    }
                    work.push(Work::FinishUnary(unary));
                    work.push(Work::Enter(&unary.expr, context));
                }
                Work::Enter(leaf, context) => {
                    value = if let Some(expected) = context {
                        self.check_argument_expecting(leaf, &expected, checked)
                    } else if checked {
                        self.reuse_checked_type(leaf.id())
                    } else {
                        self.check_expr(leaf)
                    }
                }
                Work::AfterRightForLiteral(binary) => {
                    let right = value;
                    let left = self.check_argument_expecting(&binary.lhs, &right, checked);
                    value = self.finish_binary(binary.span, binary.id, binary.kind, left, right);
                    self.expr_types.insert(binary.id, value.clone());
                }
                Work::AfterLeft(binary) => {
                    let left = value;
                    if matches!(binary.op, BinOp::Eq | BinOp::Ne)
                        && is_option_type(&left)
                        && is_option_none_expr(self, &binary.rhs)
                    {
                        let right = self.check_argument_expecting(&binary.rhs, &left, checked);
                        value =
                            self.finish_binary(binary.span, binary.id, binary.kind, left, right);
                        self.expr_types.insert(binary.id, value.clone());
                    } else {
                        let context = left.integer_layout().map(|_| left.clone());
                        if matches!(binary.op, BinOp::And | BinOp::Or) {
                            self.local.array_access.fork();
                            self.flow_fork();
                            if matches!(binary.lhs.kind, ExprKind::Bool { value } if value == (binary.op == BinOp::Or))
                            {
                                self.flow_unreachable();
                            }
                        }
                        work.push(Work::FinishBinary(binary, left));
                        work.push(Work::Enter(&binary.rhs, context));
                        value = Type::Void;
                    }
                }
                Work::FinishBinary(binary, left) => {
                    if matches!(binary.op, BinOp::And | BinOp::Or) {
                        self.local.array_access.join();
                        let include_entry = !matches!(binary.lhs.kind, ExprKind::Bool { value } if value != (binary.op == BinOp::Or));
                        self.flow_join_branch(include_entry);
                    }
                    value = self.finish_binary(binary.span, binary.id, binary.kind, left, value);
                    self.expr_types.insert(binary.id, value.clone());
                }
                Work::AfterRightForBareNoneLhs(binary) => {
                    let right = value;
                    let left = if is_option_type(&right) {
                        self.check_argument_expecting(&binary.lhs, &right, checked)
                    } else if checked {
                        self.reuse_checked_type(binary.lhs.id())
                    } else {
                        self.check_expr(&binary.lhs)
                    };
                    value = self.finish_binary(binary.span, binary.id, binary.kind, left, right);
                    self.expr_types.insert(binary.id, value.clone());
                }
                Work::FinishUnary(unary) => {
                    value = self.finish_unary(unary.span, unary.id, unary.kind, value);
                    self.expr_types.insert(unary.id, value.clone());
                }
            }
        }
        self.check_constant_arithmetic(expr);
        value
    }

    #[allow(
        clippy::too_many_lines,
        reason = "the binary-operator rule table keeps operand admissibility, result types and operator-specific recovery diagnostics together for each operator family"
    )]
    fn finish_binary(
        &mut self,
        _b_span: crate::diagnostics::Span,
        _b_id: crate::parser::ast::ExprId,
        b: &BinaryExpr,
        lty: Type,
        rty: Type,
    ) -> Type {
        if Self::contains_error_type(&lty) || Self::contains_error_type(&rty) {
            return Self::error_type();
        }
        match &b.op {
            // `**` is deliberately narrower than the other arithmetic operators:
            // only `i64 ** i64 -> i64` and `f64 ** f64 -> f64` are defined.  There is no
            // mixed-type form, so `2 ** 0.5` is an
            // error rather than an implicit widening, and `String ** String` gets
            // an exponent-specific message instead of the concatenation help text.
            BinOp::Pow => {
                if lty.integer_layout().is_some() && lty == rty {
                    // `i64 ** i64` is lowered natively. A
                    // literal negative exponent has no integer result, so it is
                    // a compile error rather than a guaranteed runtime panic.
                    if let Some(span) = negative_exponent_literal_span(&b.rhs) {
                        self.push(negative_exponent_literal(span));
                    }
                    return lty;
                }
                if lty == Type::F64 && rty == Type::F64 {
                    return Type::F64;
                }

                let mut diagnostic = Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0202,
                    format!(
                        "cannot raise `{}` to the power of `{}`",
                        self.diagnostic_type_name(&lty),
                        self.diagnostic_type_name(&rty)
                    ),
                )
                .with_label(Label::primary(
                    _b_span.to_owned(),
                    format!(
                        "`**` is defined for `i64 ** i64` and `f64 ** f64`, not `{} ** {}`",
                        self.diagnostic_type_name(&lty),
                        self.diagnostic_type_name(&rty)
                    ),
                ));
                if (lty == Type::I64 && rty == Type::F64) || (lty == Type::F64 && rty == Type::I64)
                {
                    diagnostic = diagnostic.with_help(
                        "`**` does not mix `i64` and `f64`; convert explicitly with `f64::from_i64(integer)` or `f64::trunc_to_i64(float)` (truncates and saturates; NaN becomes 0)",
                    );
                }
                self.push(diagnostic);
                // The result has no type: later uses must not report again.
                Self::error_type()
            }
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => {
                if b.op == BinOp::Add && lty == Type::String && rty == Type::String {
                    return Type::String;
                }

                // String concatenation is strongly typed: `String + non-String`
                // (or the reverse) is rejected with a `to_string()` suggestion
                // rather than an implicit stringify.
                if b.op == BinOp::Add && (lty == Type::String || rty == Type::String) {
                    let (non_str, side) = if lty == Type::String {
                        (&rty, "right")
                    } else {
                        (&lty, "left")
                    };
                    let diagnostic = Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0202,
                        format!(
                            "cannot concatenate `String` with `{}`",
                            self.diagnostic_type_name(non_str)
                        ),
                    )
                    .with_label(Label::primary(
                        _b_span.to_owned(),
                        format!(
                            "the {side} operand is `{}`, not `String`",
                            self.diagnostic_type_name(non_str)
                        ),
                    ));
                    self.push(if *non_str == Type::Void {
                        diagnostic.with_help("use an expression that produces a String value")
                    } else {
                        diagnostic.with_help(
                            "convert explicitly with `.to_string()`, e.g. `\"x = \" + value.to_string()`",
                        )
                    });
                    return Type::String;
                }

                if (lty.integer_layout().is_none() && lty != Type::F64) || lty != rty {
                    let mut diagnostic = Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0202,
                        format!(
                            "cannot apply operator `{}` to `{}` and `{}`",
                            b.op.symbol(),
                            self.diagnostic_type_name(&lty),
                            self.diagnostic_type_name(&rty)
                        ),
                    )
                    .with_label(Label::primary(
                        _b_span.to_owned(),
                        format!(
                            "`{}` not defined for `{}` and `{}`",
                            b.op.symbol(),
                            self.diagnostic_type_name(&lty),
                            self.diagnostic_type_name(&rty)
                        ),
                    ));
                    if matches!(
                        (&lty, &rty),
                        (Type::I64, Type::F64) | (Type::F64, Type::I64)
                    ) {
                        diagnostic = diagnostic.with_help(
                            "convert explicitly with `f64::from_i64(integer)` or `f64::trunc_to_i64(float)` (truncates and saturates; NaN becomes 0)",
                        );
                    }
                    self.push(diagnostic);
                    return Self::error_type();
                }
                lty
            }
            // Bitwise and shift operators are integer-only:
            // `bool` uses `&&`/`||`, and there is no `f64` bit pattern access.
            BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor | BinOp::Shl | BinOp::Shr => {
                if lty.integer_layout().is_none() || lty != rty {
                    let mut diagnostic = Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0202,
                        format!(
                            "cannot apply operator `{}` to `{}` and `{}`",
                            b.op.symbol(),
                            self.diagnostic_type_name(&lty),
                            self.diagnostic_type_name(&rty)
                        ),
                    )
                    .with_label(Label::primary(
                        _b_span.to_owned(),
                        format!(
                            "`{}` requires two operands of the same integer type",
                            b.op.symbol()
                        ),
                    ));
                    if lty == Type::Bool && rty == Type::Bool {
                        let logical = match b.op {
                            BinOp::BitAnd => Some("&&"),
                            BinOp::BitOr => Some("||"),
                            BinOp::BitXor => Some("!="),
                            _ => None,
                        };
                        if let Some(logical) = logical {
                            diagnostic = diagnostic
                                .with_help(format!("for `bool` operands, use `{logical}`"));
                        }
                    }
                    self.push(diagnostic);
                    return Self::error_type();
                }
                lty
            }
            BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                if !matches!(
                    lty,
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
                        | Type::String
                ) || lty != rty
                {
                    self.push(
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E0202,
                            format!(
                                "cannot compare `{}` and `{}`",
                                self.diagnostic_type_name(&lty),
                                self.diagnostic_type_name(&rty)
                            ),
                        )
                        .with_label(Label::primary(
                            _b_span.to_owned(),
                            format!(
                                "comparison not defined for `{}` and `{}`",
                                self.diagnostic_type_name(&lty),
                                self.diagnostic_type_name(&rty)
                            ),
                        )),
                    );
                }
                Type::Bool
            }
            BinOp::Eq | BinOp::Ne => {
                if is_option_type(&lty) || is_option_type(&rty) {
                    let operator = b.op.symbol();
                    let mut diagnostic = Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0202,
                        format!("`Option<T>` does not support `{operator}`"),
                    )
                    .with_label(Label::primary(
                        _b_span.to_owned(),
                        "Option values do not have structural equality",
                    ));
                    if let Some(receiver) = self.option_none_comparison_receiver(b, &lty, &rty) {
                        let predicate = if b.op == BinOp::Eq {
                            "is_none"
                        } else {
                            "is_some"
                        };
                        diagnostic =
                            diagnostic.with_help(format!("use `{receiver}.{predicate}()`"));
                    } else {
                        diagnostic =
                            diagnostic.with_help("use `is_none()`, `is_some()`, or `match`");
                    }
                    self.push(diagnostic);
                    return Type::Bool;
                }
                // Identity comparison is symmetric: `dog == animal` asks the
                // same question as `animal == dog`.
                if !self.types_compatible(&lty, &rty) && !self.types_compatible(&rty, &lty) {
                    self.push(
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E0201,
                            format!(
                                "mismatched types: `{}` and `{}`",
                                self.diagnostic_type_name(&lty),
                                self.diagnostic_type_name(&rty)
                            ),
                        )
                        .with_label(Label::primary(
                            _b_span.to_owned(),
                            format!(
                                "cannot compare `{}` and `{}`",
                                self.diagnostic_type_name(&lty),
                                self.diagnostic_type_name(&rty)
                            ),
                        )),
                    );
                } else if let Some(ty) = [&lty, &rty]
                    .into_iter()
                    .find(|ty| !self.supports_equality(ty))
                {
                    let operator = b.op.symbol();
                    self.push(
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E0202,
                            format!(
                                "`{}` does not support `{operator}`",
                                self.diagnostic_type_name(ty)
                            ),
                        )
                        .with_label(Label::primary(
                            _b_span.to_owned(),
                            format!(
                                "`{}` values have no defined equality",
                                self.diagnostic_type_name(ty)
                            ),
                        ))
                        .with_help(
                            "`==` and `!=` compare scalars, strings, payload-free enums, \
                             and class or interface values by reference identity",
                        ),
                    );
                }
                Type::Bool
            }
            BinOp::And | BinOp::Or => {
                if lty != Type::Bool || rty != Type::Bool {
                    self.push(
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E0202,
                            format!(
                                "logical operator requires `bool` operands, found `{}` and `{}`",
                                self.diagnostic_type_name(&lty),
                                self.diagnostic_type_name(&rty)
                            ),
                        )
                        .with_label(Label::primary(
                            _b_span.to_owned(),
                            "operands must be `bool`",
                        )),
                    );
                }
                Type::Bool
            }
        }
    }

    fn is_unshadowed_bare_none(&self, expr: &Expr) -> bool {
        matches!(expr, Expr { kind: ExprKind::Var { name }, .. } if name == "None" && self.prelude_variant_name_is_unshadowed(name))
    }

    fn option_none_comparison_receiver<'a>(
        &self,
        binary: &'a BinaryExpr,
        left_ty: &Type,
        right_ty: &Type,
    ) -> Option<&'a str> {
        if is_option_none_expr(self, &binary.rhs)
            && is_option_type(left_ty)
            && let Expr {
                kind: ExprKind::Var { name },
                ..
            } = &binary.lhs
        {
            return Some(name);
        }
        if is_option_none_expr(self, &binary.lhs)
            && is_option_type(right_ty)
            && let Expr {
                kind: ExprKind::Var { name },
                ..
            } = &binary.rhs
        {
            return Some(name);
        }
        None
    }

    fn negative_literal_message(&self, value: i128, ty: &Type, layout: IntegerLayout) -> String {
        format!(
            "integer literal `-{value}` is outside {}..={} for `{}`",
            layout.min(),
            layout.max(),
            self.diagnostic_type_name(ty)
        )
    }

    fn finish_unary(
        &mut self,
        _u_span: crate::diagnostics::Span,
        _u_id: crate::parser::ast::ExprId,
        u: &UnaryExpr,
        ty: Type,
    ) -> Type {
        if Self::contains_error_type(&ty) {
            return Self::error_type();
        }
        match &u.op {
            UnaryOp::Neg => {
                if let Some(layout) = ty.integer_layout()
                    && let Expr {
                        kind: ExprKind::Integer { value },
                        ..
                    } = u.expr
                    && !layout.contains(-value)
                {
                    let message = self.negative_literal_message(value, &ty, layout);
                    self.push_error(
                        ErrorCode::E0052,
                        message,
                        _u_span.to_owned(),
                        "integer literal out of range",
                    );
                }
                if ty.integer_layout().is_none() && ty != Type::F64 {
                    self.push(
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E0202,
                            format!(
                                "unary `-` cannot be applied to `{}`",
                                self.diagnostic_type_name(&ty)
                            ),
                        )
                        .with_label(Label::primary(
                            _u_span.to_owned(),
                            format!(
                                "requires `i64` or `f64`, found `{}`",
                                self.diagnostic_type_name(&ty)
                            ),
                        )),
                    );
                    return Self::error_type();
                }
                ty
            }
            // Bitwise complement preserves the integer type.
            UnaryOp::Not if ty.integer_layout().is_some() => ty,
            UnaryOp::Not => {
                if ty != Type::Bool {
                    self.push(
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E0202,
                            format!(
                                "unary `!` cannot be applied to `{}`",
                                self.diagnostic_type_name(&ty)
                            ),
                        )
                        .with_label(Label::primary(
                            _u_span.to_owned(),
                            format!(
                                "requires `bool` or an integer, found `{}`",
                                self.diagnostic_type_name(&ty)
                            ),
                        )),
                    );
                }
                Type::Bool
            }
        }
    }

    /// Type-check `ClassName::property = value` (static member support §5/§13.4): the
    /// property must be `static mut`, the value must match its type, and
    /// visibility must allow the write.
    pub(super) fn check_static_field_assign(&mut self, s: &StaticFieldAssignStmt) {
        let Some(resolved) = self.resolve_static_call_class_name(&s.class, s.span) else {
            self.check_expr(&s.value);
            return;
        };
        let Some((owner, info)) = self.lookup_static_prop_in_hierarchy(&resolved, &s.field) else {
            self.check_expr(&s.value);
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0350,
                    format!(
                        "no static property `{}::{}`",
                        self.diagnostic_class_name(&resolved),
                        s.field
                    ),
                )
                .with_label(Label::primary(s.span, "static property not found")),
            );
            return;
        };
        let target_span = s.span;
        self.record_type_use(&s.class, &Type::Named(resolved), target_span);
        self.record_member_use(
            &s.field,
            "static-field",
            target_span,
            info.declaration_span,
            info.ty.clone(),
            "write",
        );
        let val_ty = self.check_expr_expecting(&s.value, &info.ty);
        if !info.is_mut {
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0301,
                    format!(
                        "cannot assign to immutable static property `{}::{}`",
                        owner, s.field
                    ),
                )
                .with_label(Label::primary(s.span, "cannot assign to immutable static"))
                .with_help("declare it as `static mut` if shared mutation is intended"),
            );
            return;
        }
        // Visibility: a private/protected static can only be written from inside.
        if !info.public {
            let allowed = if info.protected {
                self.can_access_protected_member(&owner)
            } else {
                self.can_access_private_member(&owner)
            };
            if !allowed {
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0402,
                        format!(
                            "static property `{}::{}` is private",
                            self.diagnostic_class_name(&owner),
                            s.field
                        ),
                    )
                    .with_label(Label::primary(s.span, "private static property")),
                );
            }
        }
        self.local
            .array_access
            .write_static(s.value.id(), info.declaration_span, s.span);
        if info.ty != Type::Void && !self.types_compatible(&info.ty, &val_ty) {
            self.push_value_type_mismatch(&info.ty, &val_ty, s.span, &s.value);
        }
    }

    /// Reject a module-qualified reference to a non-`pub` type (class, interface,
    /// or enum) from another module. A module-qualified name
    /// contains `::`; same-module references are unqualified and never checked.
    pub(super) fn check_type_visibility(&mut self, name: &str, span: Span) {
        let Some((namespace, _)) = QualifiedName::new(&name).split_last() else {
            return;
        };
        // A module's own declarations carry its canonical identity now, so a private enum a
        // module uses in its OWN body reaches
        // here fully qualified. It is at home; only the units that had to import
        // it are asking about visibility.
        if self.module_path.as_deref() == Some(namespace) {
            return;
        }
        let (is_private, kind) = if let Some(c) = self.symbols.lookup_class(name) {
            (!c.public, "class")
        } else if let Some(i) = self.symbols.lookup_interface(name) {
            (!i.public, "interface")
        } else if let Some(e) = self.symbols.lookup_enum(name) {
            (!e.public, "enum")
        } else {
            return;
        };
        if is_private {
            let simple = QualifiedName::new(&name).last_segment();
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0402,
                    format!("{kind} `{name}` is private to its module"),
                )
                .with_label(Label::primary(
                    span,
                    "private type accessed from another module",
                ))
                .with_help(format!(
                    "mark it `pub {kind} {simple}` to use it outside its module"
                )),
            );
        }
    }
}

fn is_option_type(ty: &Type) -> bool {
    crate::semantic::builtin_types::unary_arg(
        ty,
        crate::semantic::builtin_types::BuiltinTypeId::Option,
    )
    .is_some()
}

fn is_option_none_expr(checker: &TypeChecker, expr: &Expr) -> bool {
    checker.is_unshadowed_bare_none(expr)
        || matches!(expr,
            Expr { kind: ExprKind::StaticCall { data: call },   .. }
                if Builtin::from_name(&call.class) == Some(Builtin::Option) && call.method == "None" && call.args.is_empty())
}

/// The span of a syntactically negative exponent literal (`x ** -3`), if that
/// is what `exponent` is.
fn negative_exponent_literal_span(exponent: &Expr) -> Option<Span> {
    let Expr {
        kind: ExprKind::Unary { data: unary },
        span: _unary_span,
        ..
    } = exponent
    else {
        return None;
    };
    if unary.op != UnaryOp::Neg {
        return None;
    }
    // `- 0` is still zero, and `x ** 0` is 1, so only a non-zero magnitude is
    // an error.
    match unary.expr {
        Expr {
            kind: ExprKind::Integer { value: 0 },
            ..
        } => None,
        Expr {
            kind: ExprKind::Integer { .. },
            ..
        } => Some(_unary_span.to_owned()),
        _ => None,
    }
}

/// `i64 ** i64` has no fractional result, so a negative exponent can only ever
/// panic. When the exponent is written as a literal the compiler can say so
/// before the program runs.
pub(crate) fn negative_exponent_literal(span: Span) -> Diagnostic {
    Diagnostic::new(
        Severity::Error,
        ErrorCode::E0202,
        "negative exponent in an integer `**`",
    )
    .with_label(Label::primary(
        span,
        "integer exponentiation has no fractional result",
    ))
    .with_help("use `f64` operands (`2.0 ** -3.0`), or compute `1 / (x ** 3)` explicitly")
}

#[cfg(test)]
mod operator_tree_tests {
    use super::*;

    #[test]
    fn operator_types_and_errors_cover_twenty_four_perspectives() {
        let cases = [
            ("1 + 2", Type::I64, 0),
            ("3 - 1", Type::I64, 0),
            ("2 * 4", Type::I64, 0),
            ("8 / 2", Type::I64, 0),
            ("9 % 2", Type::I64, 0),
            ("2 ** 3", Type::I64, 0),
            ("1.0 + 2.0", Type::F64, 0),
            ("2.0 ** 3.0", Type::F64, 0),
            ("1 < 2", Type::Bool, 0),
            ("1 <= 2", Type::Bool, 0),
            ("2 > 1", Type::Bool, 0),
            ("2 >= 1", Type::Bool, 0),
            ("1 == 2", Type::Bool, 0),
            ("1 != 2", Type::Bool, 0),
            ("true && false", Type::Bool, 0),
            ("true || false", Type::Bool, 0),
            ("-1", Type::I64, 0),
            ("-1.0", Type::F64, 0),
            ("!false", Type::Bool, 0),
            ("-(1 + 2) * -3", Type::I64, 0),
            ("1 + true", TypeChecker::error_type(), 1),
            ("-false", TypeChecker::error_type(), 1),
            ("!1", Type::I64, 0),
            ("!1.0", Type::Bool, 1),
            ("2 ** -1", Type::I64, 1),
            ("6 & 3 | 1 ^ 2 << 1 >> 1", Type::I64, 0),
            ("1 & 2 == 0", Type::Bool, 0),
            ("true & false", TypeChecker::error_type(), 1),
            ("1.0 << 1", TypeChecker::error_type(), 1),
        ];
        for (expression, expected, error_count) in cases {
            let source = format!("fn probe() {{ let value = {expression}; }}");
            let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
            let (program, errors) = crate::parser::Parser::new(tokens).parse();
            assert!(errors.is_empty(), "{expression}: {errors:?}");
            let Item::Function(function) = &program.items[0] else {
                unreachable!()
            };
            let Stmt::Let(binding) = &function.body.stmts[0] else {
                unreachable!()
            };
            let mut checker = TypeChecker::new();
            assert_eq!(checker.check_expr(&binding.init), expected, "{expression}");
            assert_eq!(
                checker.errors.len(),
                error_count,
                "{expression}: {:?}",
                checker.errors
            );
            for event in crate::parser::iter::AstWalk::new(crate::parser::iter::AstEvent::Expr(
                &binding.init,
            )) {
                if let crate::parser::iter::AstEvent::Expr(expr) = event {
                    assert!(checker.expr_types.contains_key(&expr.id()), "{expression}");
                }
            }
        }
    }

    #[test]
    fn mixed_operator_tree_uses_a_one_megabyte_stack() {
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(|| {
                let mut checker = TypeChecker::new();
                let span = Span::new(0, 0, 1, 1);
                let mut expr = Expr {
                    kind: ExprKind::Integer { value: 1 },
                    span,
                    id: ExprId::fresh(),
                };
                for index in 0..50_000 {
                    expr = if index % 2 == 0 {
                        Expr {
                            kind: ExprKind::Unary {
                                data: Box::new(UnaryExpr {
                                    op: UnaryOp::Neg,
                                    expr,
                                }),
                            },
                            span,
                            id: ExprId::fresh(),
                        }
                    } else {
                        Expr {
                            kind: ExprKind::Binary {
                                data: Box::new(BinaryExpr {
                                    op: BinOp::Add,
                                    lhs: expr,
                                    rhs: Expr {
                                        kind: ExprKind::Integer { value: 1 },
                                        span,
                                        id: ExprId::fresh(),
                                    },
                                }),
                            },
                            span,
                            id: ExprId::fresh(),
                        }
                    };
                }
                let result = checker.check_expr(&expr);
                let type_count = checker.expr_types.len();
                let errors = checker.errors;
                drop(expr);
                assert_eq!(result, Type::I64);
                assert_eq!(type_count, 75_001);
                assert!(errors.is_empty(), "{errors:?}");
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
