use super::Parser;
use super::ast::*;
use super::import_usage::ReferenceKind;
use crate::diagnostics::{Diagnostic, ErrorCode, FixSuggestion, Label, Severity, Span};
use crate::lexer::token::TokenKind;
use crate::parser::ast::ExprKind;
use crate::semantic::intrinsics::MethodName;

#[derive(Clone, Copy)]
enum TaskPrefix {
    Spawn,
    Await,
    Async,
}

#[willow_continuations::parser]
impl Parser<'_> {
    pub(super) fn parse_expr(&mut self) -> Result<Expr, Diagnostic> {
        // Keep this wrapper direct: an extra continuation per expression would
        // allocate two more boxes for every ordinary expression.
        let saved = std::mem::replace(&mut self.allow_object_literals, true);
        let chain = std::mem::replace(&mut self.in_let_chain, false);
        let result = self.parse_range();
        self.allow_object_literals = saved;
        self.in_let_chain = chain;
        let expr = result?;
        self.reject_as_cast()?;
        Ok(expr)
    }

    /// A lock target ends at its binding `as`; nested expressions still reject casts.
    pub(super) fn parse_expr_before_as(&mut self) -> Result<Expr, Diagnostic> {
        let saved = std::mem::replace(&mut self.allow_object_literals, true);
        let chain = std::mem::replace(&mut self.in_let_chain, false);
        let result = self.parse_range();
        self.allow_object_literals = saved;
        self.in_let_chain = chain;
        result
    }

    /// At a control-flow head, an unparenthesized `{` starts the body.
    /// Nested expression delimiters re-enable object literals via `parse_expr`.
    pub(super) fn parse_control_head(&mut self) -> Result<Expr, Diagnostic> {
        let saved = std::mem::replace(&mut self.allow_object_literals, false);
        let chain = std::mem::replace(&mut self.in_let_chain, false);
        let result = self.parse_range();
        self.allow_object_literals = saved;
        self.in_let_chain = chain;
        let expr = result?;
        self.reject_as_cast()?;
        Ok(expr)
    }

    /// One `&&` operand of a let chain, in control-head position.
    pub(super) fn parse_chain_operand(&mut self) -> Result<Expr, Diagnostic> {
        let saved = std::mem::replace(&mut self.allow_object_literals, false);
        let chain = std::mem::replace(&mut self.in_let_chain, true);
        let result = self.parse_range();
        self.allow_object_literals = saved;
        self.in_let_chain = chain;
        let expr = result?;
        self.reject_as_cast()?;
        Ok(expr)
    }

    /// Whether the next `&&` links a let chain rather than combining two
    /// booleans: inside a chain operand, or directly before `let`.
    pub(super) fn at_chain_link(&self) -> bool {
        self.check(TokenKind::And)
            && (self.in_let_chain || matches!(self.peek_kind_at(1), TokenKind::Let))
    }

    /// `a || b && let ...`, `let P = e && a || b` and similar would
    /// silently regroup; require parentheses for any operator weaker than
    /// `&&` formed before a chain link or inside any chain operand.
    fn reject_unparenthesized_in_chain(&self, operator: &str) -> Result<(), Diagnostic> {
        if self.in_let_chain || self.at_chain_link() {
            return Err(self
                .err(
                    ErrorCode::E0102,
                    format!("`{operator}` cannot appear unparenthesized next to a `let` chain"),
                )
                .with_help("wrap that operand in parentheses"));
        }
        Ok(())
    }

    fn reject_as_cast(&self) -> Result<(), Diagnostic> {
        if matches!(self.peek_kind(), TokenKind::As) {
            return Err(Self::err_at(ErrorCode::E0102, "`as` casts are not supported", self.current_span())
                .with_help("for a numeric constant, write an f64 literal such as `5.0`; runtime i64/f64 conversion is not yet available"));
        }
        Ok(())
    }

    pub(super) fn parse_range(&mut self) -> Result<Expr, Diagnostic> {
        let lhs = self.parse_ternary()?;
        if !self.eat(TokenKind::DotDot) {
            return Ok(lhs);
        }
        let rhs = self.parse_ternary()?;
        self.reject_unparenthesized_in_chain("..")?;
        let start = lhs.span();
        let end = rhs.span();
        let span = start.to(end);
        Ok(Expr {
            kind: ExprKind::Range {
                data: Box::new(RangeExpr {
                    start: lhs,
                    end: rhs,
                }),
            },
            span,
            id: ExprId::fresh(),
        })
    }

    // condition ? then_expr : else_expr  (right-associative, lower than ||)
    pub(super) fn parse_ternary(&mut self) -> Result<Expr, Diagnostic> {
        enum Frame {
            Then {
                condition: Expr,
                span: Span,
            },
            Else {
                condition: Expr,
                then_expr: Expr,
                span: Span,
            },
        }
        let mut frames = Vec::new();
        let mut formed = false;
        loop {
            let span = self.current_span();
            let mut value = self.parse_or()?;
            if self.eat(TokenKind::Question) {
                formed = true;
                frames.push(Frame::Then {
                    condition: value,
                    span,
                });
                continue;
            }
            loop {
                match frames.pop() {
                    None => {
                        if formed {
                            self.reject_unparenthesized_in_chain("? :")?;
                        }
                        return Ok(value);
                    }
                    Some(Frame::Then { condition, span }) => {
                        self.reject_as_cast()?;
                        if !self.eat(TokenKind::Colon) {
                            return Err(self
                                .err(ErrorCode::E0102, "expected `:` in ternary expression")
                                .with_help(
                                    "write the ternary as `condition ? then_value : else_value`",
                                ));
                        }
                        frames.push(Frame::Else {
                            condition,
                            then_expr: value,
                            span,
                        });
                        break;
                    }
                    Some(Frame::Else {
                        condition,
                        then_expr,
                        span,
                    }) => {
                        let span = span.to(value.span());
                        value = Expr {
                            kind: ExprKind::Ternary {
                                data: Box::new(TernaryExpr {
                                    condition,
                                    then_expr,
                                    else_expr: value,
                                }),
                            },
                            span,
                            id: ExprId::fresh(),
                        };
                    }
                }
            }
        }
    }

    /// Expression-form conditionals share the ternary AST and all its typing,
    /// short-circuit lowering and contextual conversions. Braces delimit one
    /// branch expression; statement-form `if` continues to use `parse_if`.
    /// Collect and fold else-if rungs once, without recursive ladder parsing.
    pub(super) fn parse_if_expr(&mut self) -> Result<Expr, Diagnostic> {
        let mut rungs = Vec::new();
        let mut value = loop {
            let start = self.current_span();
            self.expect(TokenKind::If)?;
            let condition = self.parse_control_head()?;
            let then_expr = self.parse_if_value()?;
            rungs.push((start, condition, then_expr));
            if !self.eat(TokenKind::Else) {
                return Err(self
                    .err(
                        ErrorCode::E0102,
                        "an `if` expression requires an `else` branch",
                    )
                    .with_help("write `if condition { value } else { other_value }`"));
            }
            if !self.check(TokenKind::If) {
                break self.parse_if_value()?;
            }
        };
        let end = self.previous_span();
        while let Some((start, condition, then_expr)) = rungs.pop() {
            value = Expr {
                kind: ExprKind::Ternary {
                    data: Box::new(TernaryExpr {
                        condition,
                        then_expr,
                        else_expr: value,
                    }),
                },
                span: start.to(end),
                id: ExprId::fresh(),
            };
        }
        Ok(value)
    }

    pub(super) fn parse_if_value(&mut self) -> Result<Expr, Diagnostic> {
        self.expect(TokenKind::LBrace)?;
        // Statement-only prefixes cannot start a branch value. Diagnose them
        // here before primary-expression parsing suggests renaming a keyword.
        if matches!(
            self.peek_kind(),
            TokenKind::Let
                | TokenKind::Const
                | TokenKind::Return
                | TokenKind::While
                | TokenKind::For
                | TokenKind::Break
                | TokenKind::Continue
                | TokenKind::Defer
        ) || self.is_lock_stmt_ahead()
        {
            return Err(self.if_branch_statement_error());
        }
        let value = self.parse_expr()?;
        if !self.check(TokenKind::RBrace) && !self.at_eof() {
            return Err(self.if_branch_statement_error());
        }
        self.expect(TokenKind::RBrace)?;
        Ok(value)
    }

    fn if_branch_statement_error(&self) -> Diagnostic {
        Self::err_at(
            ErrorCode::E0102,
            "if-expression branches must be a single expression",
            self.current_span(),
        )
        .with_help(
            "use the statement form `if condition { statements; } else { statements; }` \
             for branches containing statements; assign the result to a mutable variable \
             declared before the `if`",
        )
    }

    pub(super) fn parse_or(&mut self) -> Result<Expr, Diagnostic> {
        let mut lhs = self.parse_and()?;
        let mut formed = false;
        while self.check(TokenKind::Or) {
            let span = self.current_span();
            self.advance();
            let rhs = self.parse_and()?;
            formed = true;
            lhs = Expr {
                kind: ExprKind::Binary {
                    data: Box::new(BinaryExpr {
                        op: BinOp::Or,
                        lhs,
                        rhs,
                    }),
                },
                span,
                id: ExprId::fresh(),
            };
        }
        if formed {
            self.reject_unparenthesized_in_chain("||")?;
        }
        Ok(lhs)
    }

    pub(super) fn parse_and(&mut self) -> Result<Expr, Diagnostic> {
        let mut lhs = self.parse_cmp()?;
        // `&&` before `let` links a chain; inside a chain operand every `&&`
        // does. The enclosing `if`/`while`/guard consumes those.
        while self.check(TokenKind::And) && !self.at_chain_link() {
            let span = self.current_span();
            self.advance();
            let rhs = self.parse_cmp()?;
            lhs = Expr {
                kind: ExprKind::Binary {
                    data: Box::new(BinaryExpr {
                        op: BinOp::And,
                        lhs,
                        rhs,
                    }),
                },
                span,
                id: ExprId::fresh(),
            };
        }
        Ok(lhs)
    }

    pub(super) fn parse_cmp(&mut self) -> Result<Expr, Diagnostic> {
        let mut lhs = self.parse_bitwise()?;
        loop {
            // `<<=` / `>>=` end the expression: the statement parser reads
            // them as compound assignments.
            if self.shift_assign_op().is_some() {
                break;
            }
            let op = match self.peek_kind() {
                TokenKind::EqEq => BinOp::Eq,
                TokenKind::BangEq => BinOp::Ne,
                TokenKind::Lt => BinOp::Lt,
                TokenKind::LtEq => BinOp::Le,
                TokenKind::Gt => BinOp::Gt,
                TokenKind::GtEq => BinOp::Ge,
                _ => break,
            };
            let span = self.current_span();
            self.advance();
            let rhs = self.parse_bitwise()?;
            lhs = Expr {
                kind: ExprKind::Binary {
                    data: Box::new(BinaryExpr { op, lhs, rhs }),
                },
                span,
                id: ExprId::fresh(),
            };
        }
        Ok(lhs)
    }

    /// `|`, `^`, `&`, `<<` and `>>`, all left-associative. They bind tighter
    /// than comparisons and looser than arithmetic, from loosest to tightest
    /// `|`, `^`, `&`, then the shifts (Rust's order), so `x & mask == 0` is
    /// `(x & mask) == 0` and `1 << n - 1` is `1 << (n - 1)`.
    ///
    /// One operator-precedence loop covers all four levels: a function per
    /// level would add three continuations to every expression parse.
    pub(super) fn parse_bitwise(&mut self) -> Result<Expr, Diagnostic> {
        fn reduce(operands: &mut Vec<Expr>, (op, span, _): (BinOp, Span, u8)) {
            let rhs = operands.pop().expect("bitwise right operand");
            let lhs = operands.pop().expect("bitwise left operand");
            operands.push(Expr {
                kind: ExprKind::Binary {
                    data: Box::new(BinaryExpr { op, lhs, rhs }),
                },
                span,
                id: ExprId::fresh(),
            });
        }
        let mut operands = vec![self.parse_add()?];
        let mut operators: Vec<(BinOp, Span, u8)> = Vec::new();
        loop {
            let (op, precedence, width) = match self.peek_kind() {
                TokenKind::Pipe => (BinOp::BitOr, 0, 1),
                TokenKind::Caret => (BinOp::BitXor, 1, 1),
                TokenKind::Ampersand => (BinOp::BitAnd, 2, 1),
                _ => match self.shift_op() {
                    Some(op) => (op, 3, 2),
                    None => break,
                },
            };
            while operators
                .last()
                .is_some_and(|&(_, _, top)| top >= precedence)
            {
                reduce(&mut operands, operators.pop().expect("checked operator"));
            }
            let mut span = self.current_span();
            for _ in 0..width {
                span = span.to(self.current_span());
                self.advance();
            }
            operators.push((op, span, precedence));
            operands.push(self.parse_add()?);
        }
        while let Some(operator) = operators.pop() {
            reduce(&mut operands, operator);
        }
        Ok(operands.pop().expect("bitwise operand"))
    }

    pub(super) fn parse_add(&mut self) -> Result<Expr, Diagnostic> {
        let mut lhs = self.parse_mul()?;
        loop {
            let op = match self.peek_kind() {
                TokenKind::Plus => BinOp::Add,
                TokenKind::Minus => BinOp::Sub,
                _ => break,
            };
            let span = self.current_span();
            self.advance();
            let rhs = self.parse_mul()?;
            lhs = Expr {
                kind: ExprKind::Binary {
                    data: Box::new(BinaryExpr { op, lhs, rhs }),
                },
                span,
                id: ExprId::fresh(),
            };
        }
        Ok(lhs)
    }

    pub(super) fn parse_mul(&mut self) -> Result<Expr, Diagnostic> {
        let mut lhs = self.parse_unary()?;
        loop {
            let op = match self.peek_kind() {
                TokenKind::Star => BinOp::Mul,
                TokenKind::Slash => BinOp::Div,
                TokenKind::Percent => BinOp::Rem,
                _ => break,
            };
            let span = self.current_span();
            self.advance();
            let rhs = self.parse_unary()?;
            lhs = Expr {
                kind: ExprKind::Binary {
                    data: Box::new(BinaryExpr { op, lhs, rhs }),
                },
                span,
                id: ExprId::fresh(),
            };
        }
        Ok(lhs)
    }

    /// Prefix `-` / `!`, then exponentiation.
    ///
    /// `**` binds tighter than a prefix sign, so the operand of `-` is a whole
    /// power expression: `-2 ** 2` parses as `-(2 ** 2)`, and `(-2) ** 2` needs
    /// the parentheses. The operand is [`Self::parse_pow`] rather than
    /// `parse_unary`, which keeps `- -x` a parse error exactly as before this
    /// operator existed.
    pub(super) fn parse_unary(&mut self) -> Result<Expr, Diagnostic> {
        match self.peek_kind().clone() {
            TokenKind::Minus => {
                let span = self.current_span();
                self.advance();
                let expr = self.parse_pow()?;
                Ok(Expr {
                    kind: ExprKind::Unary {
                        data: Box::new(UnaryExpr {
                            op: UnaryOp::Neg,
                            expr,
                        }),
                    },
                    span,
                    id: ExprId::fresh(),
                })
            }
            TokenKind::Bang => {
                let span = self.current_span();
                self.advance();
                let expr = self.parse_pow()?;
                Ok(Expr {
                    kind: ExprKind::Unary {
                        data: Box::new(UnaryExpr {
                            op: UnaryOp::Not,
                            expr,
                        }),
                    },
                    span,
                    id: ExprId::fresh(),
                })
            }
            _ => self.parse_pow(),
        }
    }

    /// `**`, right-associative.
    ///
    /// The left operand is [`Self::parse_spawn`], not `parse_unary`: prefix
    /// `spawn` binds tighter than `**`, so task creation is parsed before
    /// the exponent operator; task arithmetic is then rejected by typing. The
    /// right operand is `parse_unary`, which both gives right associativity
    /// (`2 ** 3 ** 2` == `2 ** (3 ** 2)`) and lets the exponent carry a sign
    /// (`2.0 ** -3.0`).
    pub(super) fn parse_pow(&mut self) -> Result<Expr, Diagnostic> {
        let mut operands = Vec::new();
        let mut lhs = self.parse_spawn()?;
        while self.check(TokenKind::StarStar) {
            let span = self.current_span();
            self.advance();
            let prefix = match self.peek_kind() {
                TokenKind::Minus => Some(UnaryOp::Neg),
                TokenKind::Bang => Some(UnaryOp::Not),
                _ => None,
            };
            let prefix_span = self.current_span();
            if prefix.is_some() {
                self.advance();
            }
            operands.push((lhs, span, prefix, prefix_span));
            lhs = self.parse_spawn()?;
        }
        while let Some((base, span, prefix, prefix_span)) = operands.pop() {
            if let Some(op) = prefix {
                lhs = Expr {
                    kind: ExprKind::Unary {
                        data: Box::new(UnaryExpr { op, expr: lhs }),
                    },
                    span: prefix_span,
                    id: ExprId::fresh(),
                };
            }
            lhs = Expr {
                kind: ExprKind::Binary {
                    data: Box::new(BinaryExpr {
                        op: BinOp::Pow,
                        lhs: base,
                        rhs: lhs,
                    }),
                },
                span,
                id: ExprId::fresh(),
            };
        }
        Ok(lhs)
    }

    /// Prefix `spawn`, which binds tighter than `**` and looser than
    /// postfix. `spawn` starts the call it prefixes as a task and accepts only
    /// a call, so `spawn x` is reported here and parsing continues with the
    /// operand. The removed `await` and call-site `async` prefixes get their
    /// migration diagnostics here too; the operand is kept unchanged.
    pub(super) fn parse_spawn(&mut self) -> Result<Expr, Diagnostic> {
        let mut prefixes = Vec::new();
        loop {
            let prefix = match self.peek_kind() {
                TokenKind::Spawn => TaskPrefix::Spawn,
                TokenKind::Await => TaskPrefix::Await,
                TokenKind::Async => TaskPrefix::Async,
                _ => break,
            };
            let keyword = self.current_span();
            self.advance();
            prefixes.push((prefix, keyword, self.current_span()));
        }
        let mut expr = self.parse_postfix()?;
        let operand_end = self.previous_span();
        for (prefix, span, next) in prefixes.into_iter().rev() {
            match prefix {
                TaskPrefix::Spawn => self.mark_spawn(&mut expr, span),
                TaskPrefix::Await => self.removed_await(&expr, span, next, operand_end),
                TaskPrefix::Async => self.removed_call_async(&expr, span),
            }
        }
        Ok(expr)
    }

    /// `await` was removed: a call already runs to completion in the current
    /// task, and a started task is waited for with `.join()`.
    fn removed_await(&mut self, operand: &Expr, keyword: Span, next: Span, operand_end: Span) {
        let remove_keyword = Span {
            end: next.start,
            ..keyword
        };
        let after_operand = Span {
            start: operand_end.end,
            ..operand_end
        };
        let mut diagnostic = Diagnostic::new(
            Severity::Error,
            ErrorCode::E0102,
            "`await` has been removed",
        )
        .with_label(Label::primary(keyword, "removed keyword"));
        let call_spawn = match operand {
            Expr {
                kind: ExprKind::Call { data: call },
                ..
            } => Some(call.spawn),
            Expr {
                kind: ExprKind::MethodCall { data: call },
                ..
            } => Some(call.spawn),
            Expr {
                kind: ExprKind::StaticCall { data: call },
                span: _call_span,
                ..
            } if !call.is_bare_member(_call_span.to_owned()) => Some(call.spawn),
            _ => None,
        };
        diagnostic = match (operand, call_spawn) {
            (Expr { kind: ExprKind::MethodCall { data: call }, span: _call_span,  .. }, Some(None))
                if call.method.kind() == MethodName::Result && call.args.is_empty() =>
            {
                diagnostic
                    .with_help("wait for a task's result or cancellation with `t.join_result()`")
                    .with_fix(FixSuggestion::new(
                        remove_keyword,
                        "",
                        "remove `await`",
                    ))
                    .with_fix(FixSuggestion::new(
                        _call_span.to_owned(),
                        "join_result",
                        "use `join_result()`",
                    ))
            }
            (_, Some(Some(_))) => diagnostic
                .with_help("wait for a spawned task with `.join()`: `(spawn f(args)).join()`, or call `f(args)` directly")
                .with_fix(FixSuggestion::new(
                    remove_keyword,
                    "(",
                    "parenthesize the spawn",
                ))
                .with_fix(FixSuggestion::insertion(
                    after_operand,
                    ").join()",
                    "wait for the task with `.join()`",
                )),
            (_, Some(None)) => diagnostic
                .with_note("an ordinary call runs in the current task and returns its result; it may wait without a keyword")
                .with_help("if the call returns a `Task<T>`, wait for the task with `.join()`")
                .with_fix(FixSuggestion::new(
                    remove_keyword,
                    "",
                    "remove `await`",
                )),
            (_, None) => diagnostic
                .with_help("wait for a started `Task<T>` with `.join()`, or for all of several tasks with `join(a, b)`")
                .with_fix(FixSuggestion::new(
                    remove_keyword,
                    "",
                    "remove `await`",
                ))
                .with_fix(FixSuggestion::insertion(
                    after_operand,
                    ".join()",
                    "wait for the task with `.join()`",
                )),
        };
        self.recovered_errors.push(diagnostic);
    }

    /// Call-site `async f()` is not Willow syntax: a call runs in the current
    /// task, and `spawn f()` starts a new one.
    fn removed_call_async(&mut self, operand: &Expr, keyword: Span) {
        self.recovered_errors.push(
            Diagnostic::new(
                Severity::Error,
                ErrorCode::E0102,
                "`async` has been removed",
            )
            .with_label(Label::primary(keyword, "removed keyword"))
            .with_label(Label::secondary(operand.span(), "this expression"))
            .with_help(
                "call `f(args)` to run it in the current task, or write `spawn f(args)` to start a task",
            ),
        );
    }

    /// Attach a `spawn` keyword to the call it prefixes.
    fn mark_spawn(&mut self, expr: &mut Expr, keyword: Span) {
        let slot = match expr {
            Expr {
                kind: ExprKind::Match { data: capture },
                ..
            } if capture.arms.len() == 1
                && matches!(&capture.arms[0].pattern, Pattern::Binding { name, .. } if name == "$field_callable") =>
            {
                if let MatchBody::Expr(body) = &mut capture.arms[0].body {
                    self.mark_spawn(body, keyword);
                    return;
                }
                unreachable!("computed callable binding has an expression body")
            }
            Expr {
                kind: ExprKind::Call { data: call },
                ..
            } => &mut call.spawn,
            Expr {
                kind: ExprKind::MethodCall { data: call },
                ..
            } => &mut call.spawn,
            Expr {
                kind: ExprKind::StaticCall { data: call },
                span: _call_span,
                ..
            } if !call.is_bare_member(_call_span.to_owned()) => &mut call.spawn,
            _ => {
                let operand = expr.span();
                self.recovered_errors.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E0102,
                        "`spawn` must be followed by a call",
                    )
                    .with_label(Label::primary(keyword, "`spawn` needs a call"))
                    .with_label(Label::secondary(operand, "this is not a call"))
                    .with_help(
                        "write `spawn f(args)`, `spawn obj.method(args)` or `spawn value(args)`",
                    ),
                );
                return;
            }
        };
        if let Some(inner) = *slot {
            self.recovered_errors.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0102,
                    "this call is already started with `spawn`",
                )
                .with_label(Label::primary(keyword, "repeated `spawn`"))
                .with_fix(FixSuggestion::new(
                    Span {
                        end: inner.start,
                        ..keyword
                    },
                    "",
                    "remove the repeated `spawn`",
                )),
            );
            return;
        }
        *slot = Some(keyword);
    }

    /// Parse a primary expression then consume any postfix `.field` / `.method(args)` chains.
    pub(super) fn parse_postfix(&mut self) -> Result<Expr, Diagnostic> {
        let chain_start = self.current_span();
        let mut lhs = self.parse_primary()?;
        loop {
            if self.eat(TokenKind::Dot) {
                let span = self.current_span();
                let member = self.expect_ident()?;
                let type_args = self.try_parse_method_type_args();
                if self.eat(TokenKind::LParen) {
                    let args = self.parse_call_args_after_lparen()?;
                    let member = MethodSpelling::from(member);
                    if member.kind() == crate::semantic::intrinsics::MethodName::Entries {
                        self.tuple_arities.insert(2);
                    }
                    lhs = Expr {
                        kind: ExprKind::MethodCall {
                            data: Box::new(MethodCallExpr {
                                spawn: None,
                                chain_start: Some(chain_start),
                                object: lhs,
                                method: member,
                                type_args,
                                args,
                            }),
                        },
                        span,
                        id: ExprId::fresh(),
                    };
                } else {
                    lhs = Expr {
                        kind: ExprKind::FieldAccess {
                            object: Box::new(lhs),
                            field: member,
                        },
                        span,
                        id: ExprId::fresh(),
                    };
                }
            } else if matches!(self.peek_kind(), TokenKind::Question)
                && self.is_try_propagate_question()
            {
                let span = self.current_span();
                self.advance();
                lhs = Expr {
                    kind: ExprKind::TryPropagate {
                        expr: Box::new(lhs),
                    },
                    span,
                    id: ExprId::fresh(),
                };
            } else if matches!(self.peek_kind(), TokenKind::LBracket) {
                let span = self.current_span(); // the `[`
                self.advance();
                let index = self.parse_expr()?;
                self.expect(TokenKind::RBracket)?;
                lhs = Expr {
                    kind: ExprKind::Index {
                        array: Box::new(lhs),
                        index: Box::new(index),
                    },
                    span,
                    id: ExprId::fresh(),
                };
            } else if matches!(self.peek_kind(), TokenKind::LParen)
                && matches!(
                    lhs,
                    Expr {
                        kind: ExprKind::Var { .. },
                        ..
                    } | Expr {
                        kind: ExprKind::FieldAccess { .. },
                        ..
                    } | Expr {
                        kind: ExprKind::Ternary { .. },
                        ..
                    } | Expr {
                        kind: ExprKind::Index { .. },
                        ..
                    } | Expr {
                        kind: ExprKind::Lambda { .. },
                        ..
                    } | Expr {
                        kind: ExprKind::Match { .. },
                        ..
                    }
                )
            {
                // A field reaching this branch was separated from its arguments
                // by parentheses; direct `.method(args)` is handled above.
                self.advance();
                let args = self.parse_call_args_after_lparen()?;
                lhs = match &mut lhs {
                    Expr {
                        kind: ExprKind::Var { name: callee },
                        span,
                        ..
                    } => Expr {
                        kind: ExprKind::Call {
                            data: Box::new(CallExpr {
                                spawn: None,
                                type_args: vec![],
                                callee: self.call_callee(std::mem::take(callee), args.len()),
                                args,
                            }),
                        },
                        span: *span,
                        id: ExprId::fresh(),
                    },
                    _ => {
                        // Reuse the existing scoped binding/call lowering. The
                        // receiver is moved once, and `$` cannot occur in a
                        // source identifier, so arguments cannot capture this
                        // compiler-owned binding.
                        let span = lhs.span();
                        let name = "$field_callable".to_owned();
                        Expr {
                            kind: ExprKind::Match {
                                data: Box::new(MatchExpr {
                                    block_arm_tail: false,
                                    scrutinee: Box::new(lhs.take()),
                                    arms: vec![MatchArm {
                                        pattern: Pattern::Binding {
                                            name: name.clone(),
                                            span,
                                            id: PatternId::fresh(),
                                        },
                                        guard: Vec::new(),
                                        body: MatchBody::Expr(Box::new(Expr {
                                            kind: ExprKind::Call {
                                                data: Box::new(CallExpr {
                                                    spawn: None,
                                                    type_args: vec![],
                                                    callee: name,
                                                    args,
                                                }),
                                            },
                                            span,
                                            id: ExprId::fresh(),
                                        })),
                                        span,
                                    }],
                                    source: MatchSource::Match,
                                }),
                            },
                            span,
                            id: ExprId::fresh(),
                        }
                    }
                };
            } else if matches!(self.peek_kind(), TokenKind::LParen)
                && matches!(
                    lhs,
                    Expr {
                        kind: ExprKind::Call { .. },
                        ..
                    } | Expr {
                        kind: ExprKind::MethodCall { .. },
                        ..
                    } | Expr {
                        kind: ExprKind::StaticCall { .. },
                        ..
                    }
                )
            {
                return Err(self
                    .err(ErrorCode::E0102, "calling a call result is not supported")
                    .with_help(self.call_result_help(chain_start)));
            } else {
                break;
            }
        }
        Ok(lhs)
    }

    pub(super) fn parse_primary(&mut self) -> Result<Expr, Diagnostic> {
        match self.peek_kind().clone() {
            TokenKind::Integer(n) => {
                let span = self.current_span();
                self.advance();
                Ok(Expr {
                    kind: ExprKind::Integer { value: n },
                    span,
                    id: ExprId::fresh(),
                })
            }
            TokenKind::CharLiteral(n) => {
                let span = self.current_span();
                self.advance();
                Ok(Expr {
                    kind: ExprKind::Char { value: n },
                    span,
                    id: ExprId::fresh(),
                })
            }
            TokenKind::Float(f) => {
                let span = self.current_span();
                self.advance();
                Ok(Expr {
                    kind: ExprKind::Float { value: f },
                    span,
                    id: ExprId::fresh(),
                })
            }
            TokenKind::True => {
                let span = self.current_span();
                self.advance();
                Ok(Expr {
                    kind: ExprKind::Bool { value: true },
                    span,
                    id: ExprId::fresh(),
                })
            }
            TokenKind::False => {
                let span = self.current_span();
                self.advance();
                Ok(Expr {
                    kind: ExprKind::Bool { value: false },
                    span,
                    id: ExprId::fresh(),
                })
            }
            TokenKind::Nil => {
                let span = self.current_span();
                self.advance();
                self.recovered_errors.push(
                    Diagnostic::new(Severity::Error, ErrorCode::E0102, "`nil` has been removed")
                        .with_label(Label::primary(span, "removed absence literal"))
                        .with_help("replace `nil` with `None`"),
                );
                // Keep parsing and type checking deterministic after the hard
                // removal error. The recovery expression is the replacement
                // spelling, not a hidden nil value or type; the accumulated
                // parser diagnostic still makes compilation fail.
                Ok(Expr {
                    kind: ExprKind::Var {
                        name: "None".to_string(),
                    },
                    span,
                    id: ExprId::fresh(),
                })
            }
            TokenKind::StringLiteral(value) => {
                let span = self.current_span();
                self.advance();
                Ok(Expr {
                    kind: ExprKind::String { value },
                    span,
                    id: ExprId::fresh(),
                })
            }
            TokenKind::SelfKw => {
                let span = self.current_span();
                self.advance();
                if self.eat(TokenKind::ColonColon) {
                    self.parse_static_call("Self".to_string(), span)
                } else {
                    Ok(Expr {
                        kind: ExprKind::Var {
                            name: "self".to_string(),
                        },
                        span,
                        id: ExprId::fresh(),
                    })
                }
            }
            TokenKind::LBracket => {
                let span = self.current_span();
                self.advance();
                let mut elements = Vec::new();
                while !matches!(self.peek_kind(), TokenKind::RBracket | TokenKind::Eof) {
                    elements.push(self.parse_expr()?);
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(TokenKind::RBracket)?;
                Ok(Expr {
                    kind: ExprKind::ArrayLiteral { elements },
                    span,
                    id: ExprId::fresh(),
                })
            }
            TokenKind::New => self.parse_new(),
            TokenKind::Select => self.parse_select(),
            TokenKind::If => self.parse_if_expr(),
            TokenKind::Match => self.parse_match_expr(),
            TokenKind::I8
            | TokenKind::I16
            | TokenKind::I32
            | TokenKind::I64
            | TokenKind::U8
            | TokenKind::U16
            | TokenKind::U32
            | TokenKind::U64
            | TokenKind::Char
            | TokenKind::F64 => {
                let name = self
                    .peek_kind()
                    .keyword_name()
                    .expect("primitive type tokens have keyword spellings");
                let span = self.current_span();
                self.advance();
                if self.eat(TokenKind::ColonColon) {
                    self.parse_static_call(name.to_string(), span)
                } else {
                    Err(self.err(
                        ErrorCode::E0102,
                        "expected `::` after type name in expression",
                    ))
                }
            }
            TokenKind::Ident(name) if name == "std" => self.parse_std_qualified_expr(),
            TokenKind::Ident(name) => {
                let span = self.current_span();
                self.advance();
                if let Some(expr) = self.try_parse_generic_static_call(name.clone(), span)? {
                    Ok(expr)
                } else if self.eat(TokenKind::ColonColon) {
                    self.default_import_usage
                        .reference(&name, ReferenceKind::Type);
                    let member_span = self.current_span();
                    let member = self.expect_ident()?;
                    if let Some(expr) =
                        self.try_parse_generic_static_call(format!("{name}::{member}"), span)?
                    {
                        return Ok(expr);
                    }
                    if self.eat(TokenKind::ColonColon) {
                        let method_span = self.current_span();
                        let method = self.expect_ident()?;
                        let class = format!("{name}::{member}");
                        let method_type_args = self.try_parse_method_type_args();
                        if super::is_type_constructor_name(&method)
                            && !matches!(self.peek_kind(), TokenKind::LParen)
                        {
                            // Module-qualified enum variant used as a value:
                            // e.g. `geom::Color::Red`.
                            Ok(Expr {
                                kind: ExprKind::StaticCall {
                                    data: Box::new(StaticCallExpr {
                                        spawn: None,
                                        class,
                                        type_args: vec![],
                                        method,
                                        method_type_args: Vec::new(),
                                        args: vec![],
                                        method_span,
                                    }),
                                },
                                span: span.to(self.previous_span()),
                                id: ExprId::fresh(),
                            })
                        } else if !matches!(self.peek_kind(), TokenKind::LParen) {
                            // `mod::Class::property` — static property read.
                            Ok(Expr {
                                kind: ExprKind::StaticField {
                                    data: StaticFieldExpr {
                                        class,
                                        field: method,
                                    },
                                },
                                span: span.to(self.previous_span()),
                                id: ExprId::fresh(),
                            })
                        } else {
                            self.expect(TokenKind::LParen)?;
                            let args = self.parse_call_args_after_lparen()?;
                            Ok(Expr {
                                kind: ExprKind::StaticCall {
                                    data: Box::new(StaticCallExpr {
                                        spawn: None,
                                        class,
                                        type_args: vec![],
                                        method,
                                        method_type_args,
                                        args,
                                        method_span,
                                    }),
                                },
                                span: span.to(self.previous_span()),
                                id: ExprId::fresh(),
                            })
                        }
                    } else if self.allow_object_literals
                        && super::is_type_constructor_name(&member)
                        && self.eat(TokenKind::LBrace)
                    {
                        self.parse_object_literal_fields(format!("{name}::{member}"), span)
                    } else if super::is_type_constructor_name(&member)
                        && !matches!(self.peek_kind(), TokenKind::LParen)
                    {
                        // Enum variant used as a value (no args): e.g. `Color::Red`
                        Ok(Expr {
                            kind: ExprKind::StaticCall {
                                data: Box::new(StaticCallExpr {
                                    spawn: None,
                                    class: name,
                                    type_args: vec![],
                                    method: member,
                                    method_type_args: Vec::new(),
                                    args: vec![],
                                    method_span: member_span,
                                }),
                            },
                            span: span.to(self.previous_span()),
                            id: ExprId::fresh(),
                        })
                    } else if !matches!(self.peek_kind(), TokenKind::LParen) {
                        // `Class::property` — static property read (no parens).
                        Ok(Expr {
                            kind: ExprKind::StaticField {
                                data: StaticFieldExpr {
                                    class: name,
                                    field: member,
                                },
                            },
                            span: span.to(self.previous_span()),
                            id: ExprId::fresh(),
                        })
                    } else {
                        self.expect(TokenKind::LParen)?;
                        let args = self.parse_call_args_after_lparen()?;
                        Ok(Expr {
                            kind: ExprKind::StaticCall {
                                data: Box::new(StaticCallExpr {
                                    spawn: None,
                                    class: name,
                                    type_args: vec![],
                                    method: member,
                                    method_type_args: Vec::new(),
                                    args,
                                    method_span: member_span,
                                }),
                            },
                            span: span.to(self.previous_span()),
                            id: ExprId::fresh(),
                        })
                    }
                } else if self.eat(TokenKind::LParen) {
                    self.default_import_usage
                        .reference(&name, ReferenceKind::Value);
                    let args = self.parse_call_args_after_lparen()?;
                    Ok(Expr {
                        kind: ExprKind::Call {
                            data: Box::new(CallExpr {
                                spawn: None,
                                type_args: Vec::new(),
                                callee: self.call_callee(name, args.len()),
                                args,
                            }),
                        },
                        span,
                        id: ExprId::fresh(),
                    })
                } else if self.allow_object_literals
                    && super::is_type_constructor_name(&name)
                    && self.eat(TokenKind::LBrace)
                {
                    self.parse_object_literal_fields(name, span)
                } else {
                    self.default_import_usage
                        .reference(&name, ReferenceKind::Value);
                    Ok(Expr {
                        kind: ExprKind::Var { name },
                        span,
                        id: ExprId::fresh(),
                    })
                }
            }
            TokenKind::LParen => {
                let span = self.current_span();
                self.advance();
                if matches!(self.peek_kind(), TokenKind::RParen) {
                    return Err(self.err(
                        ErrorCode::E0102,
                        "`()` is not a unit value; use `Result<void, E>` with `Result::Ok()` for payload-free success",
                    ));
                }
                let expr = self.parse_expr()?;
                if !self.eat(TokenKind::Comma) {
                    self.expect(TokenKind::RParen)?;
                    return Ok(expr);
                }
                let mut args = vec![CallArg::value(expr)];
                while !matches!(self.peek_kind(), TokenKind::RParen | TokenKind::Eof) {
                    args.push(CallArg::value(self.parse_expr()?));
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(TokenKind::RParen)?;
                self.tuple_arities.insert(args.len());
                Ok(Expr {
                    kind: ExprKind::StaticCall {
                        data: Box::new(StaticCallExpr {
                            spawn: None,
                            class: super::tuples::name(args.len()),
                            type_args: vec![],
                            method: super::tuples::VARIANT.into(),
                            method_type_args: Vec::new(),
                            args,
                            method_span: span,
                        }),
                    },
                    span: span.to(self.previous_span()),
                    id: ExprId::fresh(),
                })
            }
            // Lambda: `|params| expr` or `|params| { block }`
            TokenKind::Pipe => self.parse_lambda(),
            // Zero-param lambda: `|| expr` or `|| { block }`
            TokenKind::Or => self.parse_lambda(),
            TokenKind::Ampersand => {
                Err(self.err(ErrorCode::E0102, "`&` is only valid before a call argument"))
            }
            _ => Err(self.err(ErrorCode::E0102, "expected expression")),
        }
    }

    pub(super) fn parse_static_call(
        &mut self,
        class: String,
        span: Span,
    ) -> Result<Expr, Diagnostic> {
        let method_span = self.current_span();
        let method = self.expect_ident()?;
        self.expect(TokenKind::LParen)?;
        let args = self.parse_call_args_after_lparen()?;
        Ok(Expr {
            kind: ExprKind::StaticCall {
                data: Box::new(StaticCallExpr {
                    spawn: None,
                    class,
                    type_args: vec![],
                    method,
                    method_type_args: Vec::new(),
                    args,
                    method_span,
                }),
            },
            span: span.to(self.previous_span()),
            id: ExprId::fresh(),
        })
    }

    pub(super) fn parse_std_qualified_expr(&mut self) -> Result<Expr, Diagnostic> {
        let span = self.current_span();
        self.advance(); // std
        let mut parts = vec!["std".to_string()];
        while self.eat(TokenKind::ColonColon) {
            parts.push(self.expect_path_segment()?);
        }

        let method_span = self.previous_span();
        if self.eat(TokenKind::LParen) {
            let args = self.parse_call_args_after_lparen()?;
            let Some(method) = parts.pop() else {
                return Err(self.err(ErrorCode::E0102, "expected std item path"));
            };
            if parts.is_empty() {
                return Err(self.err(ErrorCode::E0102, "expected std item path"));
            }
            return Ok(Expr {
                kind: ExprKind::StaticCall {
                    data: Box::new(StaticCallExpr {
                        spawn: None,
                        class: parts.join("::"),
                        type_args: vec![],
                        method,
                        method_type_args: Vec::new(),
                        args,
                        method_span,
                    }),
                },
                span: span.to(self.previous_span()),
                id: ExprId::fresh(),
            });
        }

        if parts.len() >= 4 {
            let method = parts
                .pop()
                .expect("a qualified static call has at least four name parts");
            return Ok(Expr {
                kind: ExprKind::StaticCall {
                    data: Box::new(StaticCallExpr {
                        spawn: None,
                        class: parts.join("::"),
                        type_args: vec![],
                        method,
                        method_type_args: Vec::new(),
                        args: vec![],
                        method_span,
                    }),
                },
                span: span.to(self.previous_span()),
                id: ExprId::fresh(),
            });
        }

        if parts.len() == 3 {
            let field = parts.pop().expect("std module member has three name parts");
            return Ok(Expr {
                kind: ExprKind::StaticField {
                    data: StaticFieldExpr {
                        class: parts.join("::"),
                        field,
                    },
                },
                span: span.to(self.previous_span()),
                id: ExprId::fresh(),
            });
        }

        Err(self.err(ErrorCode::E0102, "expected fully qualified std item call"))
    }

    pub(super) fn try_parse_generic_static_call(
        &mut self,
        class: String,
        span: Span,
    ) -> Result<Option<Expr>, Diagnostic> {
        if !self.check(TokenKind::Lt) {
            return Ok(None);
        }

        let saved = self.pos;
        let saved_brace_depth = self.brace_depth;
        let saved_pending_type_eq = self.pending_type_eq;
        let saved_last_span = self.last_span;
        let saved_type_uses = self.type_uses.len();
        self.advance();
        let mut type_args = Vec::new();
        while !self.check(TokenKind::Gt) && !self.at_eof() {
            match self.parse_type() {
                Ok(ty) => type_args.push(ty),
                Err(_) => {
                    self.pos = saved;
                    self.brace_depth = saved_brace_depth;
                    self.pending_type_eq = saved_pending_type_eq;
                    self.last_span = saved_last_span;
                    self.type_uses.truncate(saved_type_uses);
                    return Ok(None);
                }
            }
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }

        let closed = self.eat(TokenKind::Gt);
        if closed && type_args.is_empty() {
            return Err(self.err(ErrorCode::E0102, "type argument list must not be empty"));
        }
        if closed && self.eat(TokenKind::LParen) {
            self.default_import_usage
                .reference(&class, ReferenceKind::Value);
            let args = self.parse_call_args_after_lparen()?;
            return Ok(Some(Expr {
                kind: ExprKind::Call {
                    data: Box::new(CallExpr {
                        spawn: None,
                        callee: class,
                        type_args,
                        args,
                    }),
                },
                span: span.to(self.previous_span()),
                id: ExprId::fresh(),
            }));
        }
        if closed && self.allow_object_literals && self.eat(TokenKind::LBrace) {
            let mut expr = self.parse_object_literal_fields(class, span)?;
            if let Expr {
                kind: ExprKind::ObjectLiteral { data: object },
                ..
            } = &mut expr
            {
                object.type_args = type_args;
            }
            return Ok(Some(expr));
        }
        if !closed || !self.eat(TokenKind::ColonColon) {
            self.pos = saved;
            self.brace_depth = saved_brace_depth;
            self.pending_type_eq = saved_pending_type_eq;
            self.last_span = saved_last_span;
            self.type_uses.truncate(saved_type_uses);
            return Ok(None);
        }

        self.default_import_usage
            .reference(&class, ReferenceKind::Type);
        let method_span = self.current_span();
        let method = self.expect_ident()?;
        let method_type_args = self.try_parse_method_type_args();
        self.expect(TokenKind::LParen)?;
        let args = self.parse_call_args_after_lparen()?;
        Ok(Some(Expr {
            kind: ExprKind::StaticCall {
                data: Box::new(StaticCallExpr {
                    spawn: None,
                    class,
                    type_args,
                    method,
                    method_type_args,
                    args,
                    method_span,
                }),
            },
            span: span.to(self.previous_span()),
            id: ExprId::fresh(),
        }))
    }

    /// Explicit method type arguments: `<T, U>` directly followed by `(`.
    /// Anything else (`a.len < b`) restores the position and yields no
    /// arguments, so the `<` is read as a comparison.
    fn try_parse_method_type_args(&mut self) -> Vec<Type> {
        if !self.check(TokenKind::Lt) {
            return Vec::new();
        }
        let saved = self.pos;
        let saved_brace_depth = self.brace_depth;
        let saved_pending_type_eq = self.pending_type_eq;
        let saved_last_span = self.last_span;
        let saved_type_uses = self.type_uses.len();
        self.advance();
        let mut type_args = Vec::new();
        let mut parsed = true;
        while !self.check(TokenKind::Gt) && !self.at_eof() {
            match self.parse_type() {
                Ok(ty) => type_args.push(ty),
                Err(_) => {
                    parsed = false;
                    break;
                }
            }
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        if parsed
            && !type_args.is_empty()
            && self.eat(TokenKind::Gt)
            && self.check(TokenKind::LParen)
        {
            return type_args;
        }
        self.pos = saved;
        self.brace_depth = saved_brace_depth;
        self.pending_type_eq = saved_pending_type_eq;
        self.last_span = saved_last_span;
        self.type_uses.truncate(saved_type_uses);
        Vec::new()
    }

    pub(super) fn parse_call_args_after_lparen(&mut self) -> Result<Vec<CallArg>, Diagnostic> {
        let mut args = Vec::new();
        while !self.check(TokenKind::RParen) && !self.at_eof() {
            args.push(self.parse_call_arg()?);
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        self.expect(TokenKind::RParen)?;
        Ok(args)
    }

    pub(super) fn parse_call_arg(&mut self) -> Result<CallArg, Diagnostic> {
        if self.check(TokenKind::Ampersand) {
            let ampersand_span = self.current_span();
            self.advance();
            let mut_span = if self.check(TokenKind::Mut) {
                let span = self.current_span();
                self.advance();
                Some(span)
            } else {
                None
            };
            let expr = self.parse_expr()?;
            let expr_span = expr.span();
            return Ok(CallArg {
                expr,
                mode: CallArgMode::Reference {
                    ampersand_span,
                    mut_span,
                },
                span: ampersand_span.to(expr_span),
            });
        }

        let start = self.current_span();
        let mut argument = CallArg::value(self.parse_expr()?);
        argument.span = start.to(self.previous_span());
        Ok(argument)
    }

    pub(super) fn parse_object_literal_fields(
        &mut self,
        class: String,
        span: Span,
    ) -> Result<Expr, Diagnostic> {
        self.default_import_usage
            .reference(&class, ReferenceKind::Type);
        let mut fields = Vec::new();
        while !self.check(TokenKind::RBrace) && !self.at_eof() {
            let field_span = self.current_span();
            let name = self.expect_ident()?;
            self.expect(TokenKind::Colon)?;
            let value = self.parse_expr()?;
            fields.push(ObjectLiteralField {
                name,
                value,
                span: field_span,
            });
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        self.expect(TokenKind::RBrace)?;
        Ok(Expr {
            kind: ExprKind::ObjectLiteral {
                data: Box::new(ObjectLiteralExpr {
                    type_args: Vec::new(),
                    class,
                    fields,
                }),
            },
            span,
            id: ExprId::fresh(),
        })
    }

    pub(super) fn parse_new(&mut self) -> Result<Expr, Diagnostic> {
        let span = self.current_span();
        self.expect(TokenKind::New)?;
        // Class path: `Class` or module-qualified `mod::Class`.
        let mut class_name = self.expect_ident()?;
        while self.eat(TokenKind::ColonColon) {
            class_name.push_str("::");
            class_name.push_str(&self.expect_ident()?);
        }
        self.default_import_usage
            .reference(&class_name, ReferenceKind::Type);
        // Optional generic type args: `new Box<i64>(...)`.
        let mut type_args = Vec::new();
        if self.eat(TokenKind::Lt) {
            while !self.at_type_gt() && !self.at_eof() {
                type_args.push(self.parse_type()?);
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.expect_type_gt()?;
        }
        self.expect(TokenKind::LParen)?;
        let args = self.parse_call_args_after_lparen()?;
        Ok(Expr {
            kind: ExprKind::New {
                data: Box::new(NewExpr {
                    class_name,
                    type_args,
                    args,
                }),
            },
            span: span.to(self.previous_span()),
            id: ExprId::fresh(),
        })
    }

    pub(super) fn parse_select(&mut self) -> Result<Expr, Diagnostic> {
        let start = self.current_span();
        self.expect(TokenKind::Select)?;
        self.expect(TokenKind::LBrace)?;

        let mut cases = Vec::new();
        while !self.check(TokenKind::RBrace) && !self.at_eof() {
            let mut case_span = self.current_span();
            let kind = if self.check(TokenKind::Let) {
                // `let v = ch.recv() => { ... }`
                self.advance();
                // Declaration lookup must include the binding token, not just `let`.
                // Stop before the operand/body so repeated names cannot be selected.
                case_span = case_span.to(self.current_span());
                let binding = self.expect_ident()?;
                self.expect(TokenKind::Eq)?;
                match &mut self.parse_expr()? {
                    // `recv` takes no arguments. Matching on the method name
                    // alone would silently discard `ch.recv(f())` — both the
                    // arity error and the argument's side effects.
                    Expr {
                        kind: ExprKind::MethodCall { data: m },
                        ..
                    } if matches!(m.method.kind(), MethodName::Recv | MethodName::RecvOpt)
                        && m.args.is_empty() =>
                    {
                        SelectCaseKind::Recv {
                            binding,
                            channel: m.object.take(),
                            closed_aware: m.method.kind() == MethodName::RecvOpt,
                        }
                    }
                    Expr {
                        kind: ExprKind::MethodCall { data: m },
                        ..
                    } if Self::is_select_join(m) => Self::select_join_case(binding, m),
                    other => return Err(self.select_let_case_error(other)),
                }
            } else if matches!(self.peek_kind(), TokenKind::Ident(name) if name == "default") {
                self.advance();
                SelectCaseKind::Default
            } else {
                // `ch.recv() => ...` (discarded value) or `ch.send(x) => ...`
                match &mut self.parse_expr()? {
                    Expr {
                        kind: ExprKind::MethodCall { data: m },
                        ..
                    } if matches!(m.method.kind(), MethodName::Recv | MethodName::RecvOpt)
                        && m.args.is_empty() =>
                    {
                        SelectCaseKind::Recv {
                            binding: "_".to_string(),
                            channel: m.object.take(),
                            closed_aware: m.method.kind() == MethodName::RecvOpt,
                        }
                    }
                    Expr {
                        kind: ExprKind::MethodCall { data: m },
                        ..
                    } if Self::is_select_join(m) => Self::select_join_case("_".to_string(), m),
                    // The select case forms drop the `CallArgMode`, so a
                    // reference argument would be silently downgraded to a value
                    // one — rejected here with the same code a plain
                    // `ch.send(&v)` / `sleep(&ms)` gets from the checker.
                    Expr {
                        kind: ExprKind::MethodCall { data: m },
                        ..
                    } if m.method.kind() == MethodName::Send && m.args.len() == 1 => {
                        let arg = m.args.remove(0);
                        if let CallArgMode::Reference { ampersand_span, .. } = arg.mode {
                            return Err(Self::err_at(
                                ErrorCode::E1702,
                                "unexpected reference argument: `send` takes its value by value",
                                ampersand_span,
                            ));
                        }
                        SelectCaseKind::Send {
                            channel: m.object.take(),
                            value: arg.expr,
                        }
                    }
                    Expr {
                        kind: ExprKind::Call { data: c },
                        ..
                    } if c.spawn.is_none() && c.callee == "sleep" && c.args.len() == 1 => {
                        let arg = c.args.remove(0);
                        if let CallArgMode::Reference { ampersand_span, .. } = arg.mode {
                            return Err(Self::err_at(
                                ErrorCode::E1702,
                                "unexpected reference argument: `sleep` takes `i64` by value",
                                ampersand_span,
                            ));
                        }
                        SelectCaseKind::Timeout { millis: arg.expr }
                    }
                    other => return Err(self.select_case_error(other)),
                }
            };
            self.expect(TokenKind::FatArrow)?;
            if !self.check(TokenKind::LBrace) {
                return Err(Self::err_at(
                    ErrorCode::E0102,
                    "select arm body must be a block",
                    self.current_span(),
                )
                .with_help("wrap the arm body in braces, for example `=> { println(v); }`"));
            }
            let scope = self.default_import_usage.scope();
            match &kind {
                SelectCaseKind::Recv { binding, .. } | SelectCaseKind::Join { binding, .. } => {
                    self.default_import_usage.bind(binding)
                }
                _ => {}
            }
            let result = self.parse_block();
            self.default_import_usage.restore(scope);
            let body = result?;
            cases.push(SelectCase {
                kind,
                body,
                span: case_span,
            });
        }

        let end = self.current_span();
        self.expect(TokenKind::RBrace)?;
        Ok(Expr {
            kind: ExprKind::Select {
                data: SelectExpr { cases },
            },
            span: start.to(end),
            id: ExprId::fresh(),
        })
    }

    /// `t.join()` / `t.join_result()` written as a select case. The parser
    /// only records the shape; the checker requires `t` to be a task, so a
    /// user method named `join` is never mistaken for a task wait.
    fn is_select_join(call: &MethodCallExpr) -> bool {
        call.args.is_empty()
            && call.spawn.is_none()
            && matches!(
                call.method.kind(),
                MethodName::Join | MethodName::JoinResult
            )
    }

    /// Build the task-completion case behind `t.join()` / `t.join_result()`
    /// in a `select`: the case waits for the task and binds its result only
    /// when it wins; it is not an eager call.
    fn select_join_case(binding: String, call: &mut MethodCallExpr) -> SelectCaseKind {
        SelectCaseKind::Join {
            binding,
            cancel_aware: call.method.kind() == MethodName::JoinResult,
            task: call.object.take(),
        }
    }

    /// Error for a `select` `let` case that binds something unsupported.
    fn select_let_case_error(&self, _bound: &Expr) -> Diagnostic {
        self.err_structural("select `let` case must bind a `ch.recv()`, a `ch.recv_opt()`, a `t.join()` or a `t.join_result()`",
        )
    }

    /// Error for a `select` case that is not a recognised wait condition.
    fn select_case_error(&self, _case: &Expr) -> Diagnostic {
        self.err_structural("select case must be `let v = ch.recv()`, `let v = ch.recv_opt()`, `ch.recv()`, `ch.send(x)`, `let v = t.join()`, `let r = t.join_result()`, `sleep(ms)`, or `default`",
        )
    }

    pub(super) fn parse_lambda(&mut self) -> Result<Expr, Diagnostic> {
        let scope = self.default_import_usage.scope();
        let result = self.parse_lambda_inner();
        self.default_import_usage.restore(scope);
        result
    }

    fn parse_lambda_inner(&mut self) -> Result<Expr, Diagnostic> {
        let span = self.current_span();

        // Consume opening delimiter. `||` = zero-param lambda, `|` = params follow.
        let params = if self.eat(TokenKind::Or) {
            // `||` — zero params
            vec![]
        } else {
            // `|` — parse params until closing `|`
            self.expect(TokenKind::Pipe)?;
            let mut params = Vec::new();
            while !self.check(TokenKind::Pipe) && !self.at_eof() {
                let p_span = self.current_span();
                let name = self.expect_ident()?;
                let ty = if self.eat(TokenKind::Colon) {
                    if self.eat(TokenKind::Ampersand) {
                        let mutable = self.eat(TokenKind::Mut);
                        Some(Type::Reference(Box::new(self.parse_type()?), mutable))
                    } else {
                        Some(self.parse_type()?)
                    }
                } else {
                    None
                };
                params.push(LambdaParam {
                    name,
                    ty,
                    span: p_span,
                });
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.expect(TokenKind::Pipe)?;
            params
        };

        // Optional return type annotation: `-> R`
        let return_type = if self.eat(TokenKind::Arrow) {
            Some(self.parse_type()?)
        } else {
            None
        };

        for param in &params {
            self.default_import_usage.bind(&param.name);
        }
        // Body: `{ block }` or expression
        let body = if self.check(TokenKind::LBrace) {
            LambdaBody::Block(self.parse_callable_block()?)
        } else {
            LambdaBody::Expr(Box::new(self.parse_expr()?))
        };

        Ok(Expr {
            kind: ExprKind::Lambda {
                data: Box::new(LambdaExpr {
                    params,
                    return_type,
                    body,
                }),
            },
            span: span.to(self.previous_span()),
            id: ExprId::fresh(),
        })
    }

    pub(super) fn parse_match_expr(&mut self) -> Result<Expr, Diagnostic> {
        let start = self.current_span();
        self.expect(TokenKind::Match)?;
        let scrutinee = self.parse_control_head()?;
        self.expect(TokenKind::LBrace)?;
        let mut arms = Vec::new();
        while !matches!(self.peek_kind(), TokenKind::RBrace | TokenKind::Eof) {
            let arm_start = self.current_span();
            let pattern = self.parse_pattern()?;
            let pattern = self.reject_or_pattern(pattern, true)?;
            let scope = self.default_import_usage.scope();
            self.default_import_usage.bind_pattern(&pattern);
            // `pattern if guard => body`, where the guard may be a let chain.
            let guard = if self.eat(TokenKind::If) {
                self.parse_condition_head(true)?
            } else {
                Vec::new()
            };
            self.expect(TokenKind::FatArrow)?;
            let body = if matches!(self.peek_kind(), TokenKind::LBrace) {
                let saved = self.match_arm_block_depth.replace(self.brace_depth + 1);
                let result = self.parse_block();
                self.match_arm_block_depth = saved;
                MatchBody::Block(result?)
            } else if matches!(self.peek_kind(), TokenKind::Return) {
                // `Pattern => return [expr]` — sugar for a single-statement
                // block arm, so match works in statement position with early
                // returns. No trailing `;` inside an arm.
                let ret_span = self.current_span();
                self.advance(); // consume `return`
                let value = if matches!(self.peek_kind(), TokenKind::Comma | TokenKind::RBrace) {
                    None
                } else {
                    Some(self.parse_expr()?)
                };
                let end = self.previous_span();
                let block_span = ret_span.to(end);
                MatchBody::Block(Block {
                    id: crate::parser::ast::BodyId::fresh(),
                    stmts: vec![Stmt::Return(ReturnStmt {
                        value,
                        span: ret_span,
                    })],
                    span: block_span,
                })
            } else if matches!(self.peek_kind(), TokenKind::Break | TokenKind::Continue) {
                let keyword = self
                    .peek_kind()
                    .keyword_name()
                    .expect("break and continue tokens have keyword spellings");
                let error = Self::err_at(
                    ErrorCode::E0102,
                    format!("`{keyword}` in a match arm requires a block"),
                    self.current_span(),
                )
                .with_help(format!("use a block: `{{ {keyword}; }}`"));
                self.recovered_errors.push(error);
                self.advance();
                self.default_import_usage.restore(scope);
                self.eat(TokenKind::Comma);
                continue;
            } else {
                let mut open = self.current_span();
                let expr = self.parse_expr()?;
                if matches!(self.peek_kind(), TokenKind::Eq)
                    || super::stmt::compound_assignment_op(self.peek_kind()).is_some()
                    || self.shift_assign_op().is_some()
                {
                    let error = Self::err_at(
                        ErrorCode::E0102,
                        "assignment in a match arm requires a block",
                        self.current_span(),
                    );
                    // Parse the RHS once so nested commas and matches retain
                    // their normal boundaries and diagnostics. Omit the invalid
                    // arm from the partial AST; parsing still fails overall.
                    if self.shift_assign_op().is_some() {
                        self.advance();
                    }
                    self.advance();
                    let result = self.parse_expr();
                    self.default_import_usage.restore(scope);
                    // Wrap the statement the user wrote: `{ ` before its
                    // target and `; }` after its value.
                    open.end = open.start;
                    let mut close = self.previous_span();
                    close.col += close.end - close.start;
                    close.start = close.end;
                    let error = if result.is_ok() {
                        error
                            .with_help("wrap the assignment in a block")
                            .with_fix(FixSuggestion::insertion(open, "{ ", "open a block"))
                            .with_fix(FixSuggestion::insertion(close, "; }", "close the block"))
                    } else {
                        error.with_help("wrap the assignment in a block: `{ target = value; }`")
                    };
                    self.recovered_errors.push(error);
                    result?;
                    self.eat(TokenKind::Comma);
                    continue;
                }
                MatchBody::Expr(Box::new(expr))
            };
            self.default_import_usage.restore(scope);
            let arm_end = self.current_span();
            let arm_span = arm_start.to(arm_end);
            arms.push(MatchArm {
                pattern,
                guard,
                body,
                span: arm_span,
            });
            if matches!(self.peek_kind(), TokenKind::Comma) {
                self.advance();
            }
        }
        let end_span = self.current_span();
        self.expect(TokenKind::RBrace)?;
        let span = start.to(end_span);
        Ok(Expr {
            kind: ExprKind::Match {
                data: Box::new(MatchExpr {
                    block_arm_tail: false,
                    scrutinee: Box::new(scrutinee),
                    arms,
                    source: MatchSource::Match,
                }),
            },
            span,
            id: ExprId::fresh(),
        })
    }
}

impl super::Parser<'_> {
    // Reserve only the aggregate shape. Binding and builtin identity are
    // resolved by the checker, independently at every call site.
    fn call_callee(&mut self, callee: String, arity: usize) -> String {
        if callee == "join" && arity > 1 {
            self.tuple_arities.insert(arity);
        }
        callee
    }
}

impl Parser<'_> {
    /// Inspect only the rejected suffix; never advance the recovery cursor.
    fn call_result_help(&self, start: Span) -> String {
        let fallback =
            "store the returned function in a local variable first, then call that variable";
        let Some(source) = self.source else {
            return fallback.to_owned();
        };
        let mut depth = 0usize;
        let mut braces = 0usize;
        for token in &self.tokens[self.pos..] {
            #[cfg(test)]
            super::unsupported_postfix_tests::HELP_TOKEN_READS.with(|n| n.set(n.get() + 1));
            match token.kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => {
                    depth -= 1;
                    if depth == 0 {
                        let end = self.tokens[self.pos - 1].span.end;
                        if let (Some(call), Some(args)) = (
                            source.get(start.start..end),
                            source.get(self.tokens[self.pos].span.start..token.span.end),
                        ) {
                            return format!(
                                "store the function first; illustrative example for this call pair: `let f = {call}; f{args}`. Choose a fresh local name and adapt the surrounding expression; repeat for each further call"
                            );
                        }
                        break;
                    }
                }
                TokenKind::LBrace => braces += 1,
                TokenKind::RBrace if braces > 0 => braces -= 1,
                TokenKind::RBrace | TokenKind::Eof => break,
                TokenKind::Semicolon if braces == 0 => break,
                _ => {}
            }
        }
        fallback.to_owned()
    }
}
