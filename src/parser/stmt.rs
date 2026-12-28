use super::Parser;
use super::ast::*;
use crate::diagnostics::{Diagnostic, ErrorCode, FixSuggestion, Label, Severity, Span};
use crate::lexer::token::TokenKind;
use crate::parser::ast::ExprKind;

#[willow_continuations::parser]
impl Parser<'_> {
    /// Callable tails lower to the existing return/cleanup path. Only terminal
    /// conditionals propagate tail position; loop/defer bodies cannot return it.
    pub(super) fn parse_callable_block(&mut self) -> Result<Block, Diagnostic> {
        let saved = self.tail_expressions.replace(Default::default());
        let mut result = self.parse_block();
        let mut tails = self
            .tail_expressions
            .take()
            .expect("callable parsing installs and preserves its tail-expression set");
        self.tail_expressions = saved;
        if let Ok(body) = &mut result {
            let mut pending = vec![body];
            while let Some(block) = pending.pop() {
                let Some(last) = block.stmts.last_mut() else {
                    continue;
                };
                match last {
                    Stmt::Expr(stmt) if tails.remove(&stmt.expr.id()).is_some() => {
                        *last = Stmt::Return(ReturnStmt {
                            value: Some(stmt.expr.take()),
                            span: stmt.span,
                        });
                    }
                    Stmt::If(stmt) => {
                        pending.push(&mut stmt.then_block);
                        if let Some(other) = &mut stmt.else_block {
                            pending.push(other);
                        }
                    }
                    Stmt::Expr(ExprStmt {
                        expr:
                            Expr {
                                kind: ExprKind::Match { data: m },
                                ..
                            },
                        ..
                    }) if matches!(
                        m.source,
                        MatchSource::TupleLet | MatchSource::LetElse | MatchSource::IfLet
                    ) =>
                    {
                        for arm in &mut m.arms {
                            if let MatchBody::Block(block) = &mut arm.body {
                                pending.push(block);
                            }
                        }
                    }
                    _ => {}
                }
            }
            for (_, span) in tails {
                let Some(span) = span else { continue };
                self.recovered_errors.push(
                    Self::err_at(
                        ErrorCode::E0102,
                        "a value without `;` must be in the callable's tail position",
                        span,
                    )
                    .with_help(
                        "add `;` to discard the value, or write `return value;` to return early",
                    ),
                );
            }
        }
        result
    }

    pub(super) fn parse_block(&mut self) -> Result<Block, Diagnostic> {
        let scope = self.default_import_usage.scope();
        let result = self.parse_block_inner();
        self.default_import_usage.restore(scope);
        result
    }

    fn parse_block_inner(&mut self) -> Result<Block, Diagnostic> {
        let start = self.current_span();
        self.expect(TokenKind::LBrace)?;
        let mut stmts = Vec::new();
        let mut tuple_scopes = Vec::new();
        while !self.check(TokenKind::RBrace) && !self.at_eof() {
            if matches!(
                self.peek_kind(),
                TokenKind::Fn | TokenKind::Pub | TokenKind::Class
            ) || (self.check(TokenKind::Async) && matches!(self.peek_kind_at(1), TokenKind::Fn))
            {
                return Err(Self::err_at(
                    ErrorCode::E0102,
                    "expected `}` to close block",
                    self.current_span(),
                )
                .with_label(Label::secondary(start, "block opened here")));
            }
            if self.check(TokenKind::Semicolon) {
                // A `;` with no statement before it, as in `f();;`. One error
                // covers the whole run, and parsing goes on after it.
                let first = self.current_span();
                let mut last = first;
                while self.check(TokenKind::Semicolon) {
                    last = self.current_span();
                    self.advance();
                }
                let span = first.to(last);
                self.recovered_errors.push(
                    Diagnostic::new(Severity::Error, ErrorCode::E0102, "unnecessary `;`")
                        .with_label(Label::primary(span, "no statement ends here"))
                        .with_help("remove the extra `;`")
                        .with_fix(FixSuggestion::new(span, "", "remove the extra `;`")),
                );
                continue;
            }
            // Bind once, then put the remaining lexical scope in the first
            // arm. Folding these segments after parsing moves each statement
            // once instead of repeatedly copying the block tail.
            if self.at_pattern_binding() {
                let depth = self.brace_depth;
                let PatternBinding {
                    pattern,
                    ty,
                    mut init,
                    else_block,
                    span,
                } = match self.parse_pattern_binding() {
                    Ok(binding) => binding,
                    Err(error) => {
                        self.recovered_errors.push(error);
                        self.recover_to_next_stmt(depth);
                        continue;
                    }
                };
                if let Some(ty) = ty {
                    let name = format!("$tuple_binding{}", tuple_scopes.len());
                    stmts.push(Stmt::Let(LetStmt {
                        synthetic_kind: crate::qualified_name::SyntheticKind::Source,
                        type_span: Some(span),
                        name: name.clone(),
                        mutable: false,
                        ty: Some(ty),
                        init,
                        span,
                    }));
                    init = Expr {
                        kind: ExprKind::Var { name },
                        span,
                        id: ExprId::fresh(),
                    };
                }
                self.default_import_usage.bind_pattern(&pattern);
                tuple_scopes.push((std::mem::take(&mut stmts), pattern, init, else_block, span));
                continue;
            }
            // Contextual keyword: existing `use(...)` and `let use = ...`
            // remain valid. Resource bindings share defer registration/cleanup.
            if matches!(self.peek_kind(), TokenKind::Ident(name) if name == "use")
                && matches!(
                    self.tokens.get(self.pos + 1).map(|t| &t.kind),
                    Some(TokenKind::Ident(_))
                )
            {
                self.tokens[self.pos].kind = TokenKind::Let;
                let statement = self.parse_let()?;
                let Stmt::Let(binding) = &statement else {
                    unreachable!()
                };
                let span = binding.span;
                let object = Expr {
                    kind: ExprKind::Var {
                        name: binding.name.clone(),
                    },
                    span,
                    id: ExprId::fresh(),
                };
                stmts.push(statement);
                stmts.push(Stmt::Defer(DeferStmt {
                    body: DeferBody::Expr(Expr {
                        kind: ExprKind::MethodCall {
                            data: Box::new(MethodCallExpr {
                                spawn: None,
                                chain_start: None,
                                object,
                                method: "$use_close".into(),
                                type_args: Vec::new(),
                                args: vec![],
                            }),
                        },
                        span,
                        id: ExprId::fresh(),
                    }),
                    span,
                }));
                continue;
            }
            let statement_depth = self.brace_depth;
            match self.parse_stmt() {
                Ok(stmt) => stmts.push(stmt),
                Err(e) => {
                    // Record and resume at the next statement so one bad
                    // statement cannot swallow the rest of the item.
                    //
                    self.recovered_errors.push(e);
                    self.recover_to_next_stmt(statement_depth);
                }
            }
        }
        let end = self.current_span();
        self.expect(TokenKind::RBrace)
            .map_err(|error| error.with_label(Label::secondary(start, "block opened here")))?;
        while let Some((mut prefix, pattern, init, else_block, span)) = tuple_scopes.pop() {
            prefix.push(Self::pattern_binding_stmt(
                pattern,
                init,
                else_block,
                Block {
                    id: BodyId::fresh(),
                    stmts,
                    span: span.to(end),
                },
                span,
            ));
            stmts = prefix;
        }
        Ok(Block {
            id: crate::parser::ast::BodyId::fresh(),
            stmts,
            span: start.to(end),
        })
    }

    /// Shared lexical binding scope for pattern lets and loop elements.
    /// Move the body once; all subsequent phases see the ordinary let form.
    fn pattern_binding_stmt(
        pattern: Pattern,
        init: Expr,
        else_block: Option<Block>,
        body: Block,
        span: Span,
    ) -> Stmt {
        let end = body.span;
        let mut arms = vec![MatchArm {
            pattern,
            guard: Vec::new(),
            span: span.to(end),
            body: MatchBody::Block(body),
        }];
        let source = match else_block {
            Some(else_block) => {
                arms.push(MatchArm {
                    pattern: Pattern::Wildcard(else_block.span, PatternId::fresh()),
                    guard: Vec::new(),
                    span: else_block.span,
                    body: MatchBody::Block(else_block),
                });
                MatchSource::LetElse
            }
            None => MatchSource::TupleLet,
        };
        Stmt::Expr(ExprStmt {
            span: span.to(end),
            expr: Expr {
                kind: ExprKind::Match {
                    data: Box::new(MatchExpr {
                        block_arm_tail: false,
                        scrutinee: Box::new(init),
                        source,
                        arms,
                    }),
                },
                span: span.to(end),
                id: ExprId::fresh(),
            },
        })
    }

    /// `let (a, b) = e;`, `let Some(x) = e else { ... };` or
    /// `let Shape::Circle(r) = e else { ... };`: a `let` whose left side is a
    /// pattern rather than one name. A bare `let None = e` still declares a
    /// variable, so a payload-free variant must be qualified there.
    fn at_pattern_binding(&self) -> bool {
        self.check(TokenKind::Let)
            && match self.peek_kind_at(1) {
                TokenKind::LParen => true,
                TokenKind::Ident(name) => {
                    name != "_"
                        && matches!(
                            self.peek_kind_at(2),
                            TokenKind::LParen | TokenKind::ColonColon
                        )
                }
                _ => false,
            }
    }

    /// The pattern, optional annotation, initializer and optional `else`
    /// block of a pattern `let`. The else block is parsed before the
    /// pattern's names are bound, so it cannot see them.
    fn parse_pattern_binding(&mut self) -> Result<PatternBinding, Diagnostic> {
        let span = self.current_span();
        self.expect(TokenKind::Let)?;
        let pattern = self.parse_pattern()?;
        let pattern = self.reject_or_pattern(pattern, false)?;
        let ty = if self.eat(TokenKind::Colon) {
            Some(self.parse_type()?)
        } else {
            None
        };
        self.expect(TokenKind::Eq)?;
        let init = self.parse_expr()?;
        let else_block = if self.eat(TokenKind::Else) {
            Some(self.parse_block()?)
        } else {
            None
        };
        self.expect(TokenKind::Semicolon)?;
        Ok(PatternBinding {
            pattern,
            ty,
            init,
            else_block,
            span: span.to(self.previous_span()),
        })
    }

    /// Skip to the start of the next statement after a statement-level parse
    /// error: past the next `;` (consumed), or stop before `}`/EOF. Nested
    /// braces are skipped wholesale so a malformed statement containing a block
    /// does not desynchronize the enclosing block.
    fn recover_to_next_stmt(&mut self, statement_depth: usize) {
        // Include blocks opened before the error without rescanning prefixes
        // when recovery propagates through nested statements.
        let mut brace_depth = self.brace_depth.saturating_sub(statement_depth);
        while !self.at_eof() {
            match self.peek_kind() {
                TokenKind::Semicolon if brace_depth == 0 => {
                    self.advance();
                    return;
                }
                TokenKind::Fn | TokenKind::Pub if brace_depth == 0 => return,
                TokenKind::Async
                    if brace_depth == 0 && matches!(self.peek_kind_at(1), TokenKind::Fn) =>
                {
                    return;
                }
                TokenKind::LBrace => {
                    brace_depth += 1;
                    self.advance();
                }
                TokenKind::RBrace => {
                    if brace_depth == 0 {
                        return; // enclosing block's close — let parse_block see it
                    }
                    brace_depth -= 1;
                    self.advance();
                }
                _ => self.advance(),
            }
        }
    }

    pub(super) fn parse_stmt(&mut self) -> Result<Stmt, Diagnostic> {
        let mut statement = self.parse_stmt_inner()?;
        let end = self.previous_span();
        let span = match &mut statement {
            Stmt::Let(s) => &mut s.span,
            Stmt::Assign(s) => &mut s.span,
            Stmt::FieldAssign(s) => &mut s.span,
            Stmt::SuperInit(s) => &mut s.span,
            Stmt::StaticFieldAssign(s) => &mut s.span,
            Stmt::IndexAssign(s) => &mut s.span,
            Stmt::If(s) => &mut s.span,
            Stmt::While(s) => &mut s.span,
            Stmt::Break(s) | Stmt::Continue(s) => s,
            Stmt::Defer(s) => &mut s.span,
            Stmt::Lock(s) => &mut s.span,
            Stmt::For(s) => &mut s.span,
            Stmt::Return(s) => &mut s.span,
            Stmt::Expr(s) => &mut s.span,
        };
        *span = span.to(end);
        Ok(statement)
    }

    fn parse_stmt_inner(&mut self) -> Result<Stmt, Diagnostic> {
        // `local` is contextual: existing calls and bindings retain their spelling.
        // Desugar to the ordinary lexical cleanup protocol. The `$` names cannot
        // be written by source and survive AST serialization and module loading.
        if matches!(self.peek_kind(), TokenKind::Ident(name) if name == "local")
            && matches!(self.peek_kind_at(1), TokenKind::LBrace)
        {
            let start = self.current_span();
            self.advance();
            let mut body = self.parse_block()?;
            let call = |name: &str| Expr {
                kind: ExprKind::Call {
                    data: Box::new(CallExpr {
                        callee: name.into(),
                        type_args: Vec::new(),
                        args: Vec::new(),
                        spawn: None,
                    }),
                },
                span: start,
                id: ExprId::fresh(),
            };
            body.stmts.insert(
                0,
                Stmt::Defer(DeferStmt {
                    body: DeferBody::Expr(call("$local_executor_exit")),
                    span: start,
                }),
            );
            let span = start.to(body.span);
            return Ok(Stmt::If(IfStmt {
                cond: call("$local_executor_enter"),
                then_block: body,
                else_block: None,
                span,
            }));
        }
        match self.peek_kind().clone() {
            TokenKind::LBrace => {
                // Reuse lexical scope, capture and cleanup handling. Constant
                // branches lower directly into their body, without a runtime
                // condition or jump. Callable tails follow statement `if`s;
                // match-arm block restrictions follow them too.
                let body = self.parse_if_statement_block()?;
                let span = body.span;
                Ok(Stmt::If(IfStmt {
                    cond: Expr {
                        kind: ExprKind::Bool { value: true },
                        span,
                        id: ExprId::fresh(),
                    },
                    then_block: body,
                    else_block: None,
                    span,
                }))
            }
            TokenKind::Let => self.parse_let(),
            TokenKind::Const => Err(self
                .err(
                    ErrorCode::E0102,
                    "`const` declarations are only allowed at module level",
                )
                .with_help("move it outside the function, or use `let` for a local value")),
            TokenKind::If => self.parse_if(),
            TokenKind::While => self.parse_while(),
            TokenKind::Ident(name)
                if name == "loop" && self.peek_kind_at(1) == &TokenKind::LBrace =>
            {
                let span = self.current_span();
                self.advance();
                let body = self.parse_block()?;
                // Share all loop flow, loan, cleanup and lowering paths with
                // `while true`; keep `loop` usable as an identifier elsewhere.
                Ok(Stmt::While(WhileStmt {
                    cond: Expr {
                        kind: ExprKind::Bool { value: true },
                        span,
                        id: ExprId::fresh(),
                    },
                    invariants: Vec::new(),
                    variant: None,
                    body,
                    span,
                }))
            }
            TokenKind::Break => {
                let span = self.current_span();
                self.advance();
                self.expect(TokenKind::Semicolon)?;
                Ok(Stmt::Break(span))
            }
            TokenKind::Continue => {
                let span = self.current_span();
                self.advance();
                self.expect(TokenKind::Semicolon)?;
                Ok(Stmt::Continue(span))
            }
            TokenKind::Defer => {
                let span = self.current_span();
                self.advance();
                let body = match self.peek_kind() {
                    TokenKind::Return | TokenKind::Break | TokenKind::Continue => {
                        let keyword = match self.peek_kind() {
                            TokenKind::Return => "return",
                            TokenKind::Break => "break",
                            TokenKind::Continue => "continue",
                            _ => unreachable!(),
                        };
                        return Err(self.err(
                            ErrorCode::E0905,
                            format!("`{keyword}` is not allowed inside a `defer`"),
                        ));
                    }
                    TokenKind::LBrace => DeferBody::Block(self.parse_block()?),
                    _ => DeferBody::Expr(self.parse_expr()?),
                };
                // Calls remain ordinary semicolon-terminated statements.
                // Match and block bodies are block-like and accept an optional
                // trailing semicolon.
                match &body {
                    DeferBody::Expr(Expr {
                        kind: ExprKind::Match { .. },
                        ..
                    })
                    | DeferBody::Block(_) => {
                        if self.check(TokenKind::Semicolon) {
                            self.advance();
                        }
                    }
                    DeferBody::Expr(_) => {
                        self.expect(TokenKind::Semicolon)?;
                    }
                }
                Ok(Stmt::Defer(DeferStmt { body, span }))
            }
            TokenKind::For => self.parse_for(),
            TokenKind::Return => self.parse_return(),
            // `match s { ... }` is block-like as a statement (arms may use
            // `return`/blocks); tolerate an optional trailing `;`.
            TokenKind::Match => {
                let span = self.current_span();
                let mut expr = self.parse_match_expr()?;
                if self.match_arm_block_depth == Some(self.brace_depth)
                    && self.check(TokenKind::RBrace)
                    && let Expr {
                        kind: ExprKind::Match { data: m },
                        ..
                    } = &mut expr
                {
                    m.block_arm_tail = true;
                }
                if self.check(TokenKind::RBrace)
                    && let Expr {
                        kind: ExprKind::Match { data: m },
                        ..
                    } = &expr
                    && m.arms
                        .iter()
                        .any(|arm| matches!(arm.body, MatchBody::Expr(_)))
                    && let Some(tails) = &mut self.tail_expressions
                {
                    tails.insert(expr.id(), None);
                }
                if self.check(TokenKind::Semicolon) {
                    self.advance();
                }
                Ok(Stmt::Expr(ExprStmt { expr, span }))
            }
            // `select { ... }` is block-like as a statement; tolerate an optional
            // trailing `;`.
            TokenKind::Select => {
                let span = self.current_span();
                let expr = self.parse_select()?;
                if self.check(TokenKind::Semicolon) {
                    self.advance();
                }
                Ok(Stmt::Expr(ExprStmt { expr, span }))
            }
            _ if self.is_lock_stmt_ahead() => self.parse_lock(),
            _ if self.is_super_init_ahead() => self.parse_super_init(),
            _ if self.is_field_assign_ahead() => self.parse_field_assign(),
            TokenKind::Ident(name) if self.is_assign_ahead() => self.parse_assign(name),
            // `self = expr` — parse as assignment for the type checker to reject.
            TokenKind::SelfKw if self.is_assign_ahead() => {
                self.parse_receiver_direct_assign("self")
            }
            _ => self.parse_expr_stmt(),
        }
    }

    /// Detects `lock <target> as ...` at statement position.
    ///
    /// `lock` is a CONTEXTUAL keyword, not a reserved word: it starts a lock
    /// statement only when the next token can begin the lock target and cannot
    /// continue an expression that starts with a variable named `lock`. So
    /// `lock.field = x;`, `lock = x;`, `lock(1);`, `lock[0] = 1;` and `lock;`
    /// all keep parsing as ordinary statements, and `m.lock()` is untouched
    /// because it is never at statement start with `lock` as the first token.
    ///
    /// `Ident Ident` and `Ident self` are not valid statement starts in Willow
    /// today, so this lookahead has no false positives. A parenthesized target
    /// (`lock (m) as v { ... }`) is deliberately NOT recognized, because
    /// `lock(1);` must stay a call to a function named `lock`.
    pub(super) fn is_lock_stmt_ahead(&self) -> bool {
        matches!(
            self.tokens.get(self.pos).map(|t| &t.kind),
            Some(TokenKind::Ident(name)) if name == "lock"
        ) && matches!(
            self.tokens.get(self.pos + 1).map(|t| &t.kind),
            Some(TokenKind::Ident(_) | TokenKind::SelfKw)
        )
    }

    /// `lock <expr> as [mut] <ident> { ... }`
    /// `lock read <expr> as <ident> { ... }`
    /// `lock write <expr> as [mut] <ident> { ... }`
    pub(super) fn parse_lock(&mut self) -> Result<Stmt, Diagnostic> {
        let keyword_span = self.current_span();
        self.advance(); // `lock`

        let walk = matches!(self.peek_kind(), TokenKind::Ident(word) if word == "walk")
            && matches!(
                self.peek_kind_at(1),
                TokenKind::Ident(_) | TokenKind::SelfKw
            );
        if walk {
            self.advance();
        }
        let first = self.parse_lock_target()?;
        let mut additional = Vec::new();
        while self.eat(TokenKind::Comma) {
            additional.push(self.parse_lock_target()?);
        }
        let LockTarget {
            mode,
            target,
            target_span,
            binding,
            binding_span,
            mutable,
        } = first;
        let scope = self.default_import_usage.scope();
        self.default_import_usage.bind(&binding);
        for member in &additional {
            self.default_import_usage.bind(&member.binding);
        }
        let (invariants, variant) = match self.parse_loop_annotations() {
            Ok(annotations) => annotations,
            Err(error) => {
                self.default_import_usage.restore(scope);
                return Err(error);
            }
        };
        if variant.is_some() {
            self.default_import_usage.restore(scope);
            return Err(self.err_structural("lock accepts invariants, not a variant"));
        }
        let result = self.parse_block();
        self.default_import_usage.restore(scope);
        let body = result?;
        let span = keyword_span.to(body.span);

        let lock = Stmt::Lock(LockStmt {
            invariants,
            walk,
            additional,
            mode,
            target,
            target_span,
            binding,
            binding_span,
            mutable,
            body,
            span,
        });
        if walk {
            Ok(Stmt::While(WhileStmt {
                cond: Expr {
                    kind: ExprKind::Bool { value: true },
                    span: keyword_span,
                    id: ExprId::fresh(),
                },
                invariants: Vec::new(),
                variant: None,
                body: Block {
                    id: BodyId::fresh(),
                    stmts: vec![lock],
                    span,
                },
                span,
            }))
        } else {
            Ok(lock)
        }
    }

    fn parse_lock_target(&mut self) -> Result<LockTarget, Diagnostic> {
        // `read` / `write` are contextual keywords, and only in this one
        // position. `lock read as v { ... }` therefore still locks a variable
        // NAMED `read`: a following `as` means the word was the target.
        let mode = match self.peek_kind().clone() {
            TokenKind::Ident(word)
                if (word == "read" || word == "write")
                    && !matches!(
                        self.tokens.get(self.pos + 1).map(|t| &t.kind),
                        Some(TokenKind::As)
                    ) =>
            {
                self.advance();
                if word == "read" {
                    LockMode::Read
                } else {
                    LockMode::Write
                }
            }
            _ => LockMode::Mutex,
        };

        let target_start = self.current_span();
        let target = self.parse_expr_before_as()?;
        let target_span = target_start.to(self.previous_span());
        self.expect(TokenKind::As)?;

        let mut_span = self.current_span();
        let mutable = self.eat(TokenKind::Mut);
        if mutable && !mode.allows_mut_binding() {
            return Err(Self::err_at(
                ErrorCode::E0102,
                "a `lock read` binding cannot be `mut`",
                mut_span,
            )
            .with_help("use `lock write` to mutate the protected value"));
        }

        let binding_span = self.current_span();
        let binding = self.expect_ident()?;
        Ok(LockTarget {
            mode,
            target,
            target_span,
            binding,
            binding_span,
            mutable,
        })
    }

    pub(super) fn is_super_init_ahead(&self) -> bool {
        matches!(
            self.tokens.get(self.pos).map(|t| &t.kind),
            Some(TokenKind::Ident(name)) if name == "super"
        ) && matches!(
            self.tokens.get(self.pos + 1).map(|t| &t.kind),
            Some(TokenKind::Dot)
        ) && matches!(
            self.tokens.get(self.pos + 2).map(|t| &t.kind),
            Some(TokenKind::Ident(name)) if name == "init"
        ) && matches!(
            self.tokens.get(self.pos + 3).map(|t| &t.kind),
            Some(TokenKind::LParen)
        )
    }

    pub(super) fn is_assign_ahead(&self) -> bool {
        matches!(self.tokens.get(self.pos + 1).map(|t| &t.kind), Some(TokenKind::Eq))
        // not ==
        && !matches!(self.tokens.get(self.pos + 2).map(|t| &t.kind), Some(TokenKind::Eq))
    }

    /// Detects `(self|ident).field = value` — one-level field assignment.
    pub(super) fn is_field_assign_ahead(&self) -> bool {
        let t0_ok = matches!(
            self.tokens.get(self.pos).map(|t| &t.kind),
            Some(TokenKind::SelfKw) | Some(TokenKind::Ident(_))
        );
        t0_ok
            && matches!(
                self.tokens.get(self.pos + 1).map(|t| &t.kind),
                Some(TokenKind::Dot)
            )
            && matches!(
                self.tokens.get(self.pos + 2).map(|t| &t.kind),
                Some(TokenKind::Ident(_))
            )
            && matches!(
                self.tokens.get(self.pos + 3).map(|t| &t.kind),
                Some(TokenKind::Eq)
            )
            && !matches!(
                self.tokens.get(self.pos + 4).map(|t| &t.kind),
                Some(TokenKind::Eq)
            )
    }

    pub(super) fn parse_field_assign(&mut self) -> Result<Stmt, Diagnostic> {
        let span = self.current_span();
        let object = match self.peek_kind().clone() {
            TokenKind::SelfKw => {
                let s = self.current_span();
                self.advance();
                Expr {
                    kind: ExprKind::Var {
                        name: "self".to_string(),
                    },
                    span: s,
                    id: ExprId::fresh(),
                }
            }
            TokenKind::Ident(name) => {
                let s = self.current_span();
                self.advance();
                Expr {
                    kind: ExprKind::Var { name },
                    span: s,
                    id: ExprId::fresh(),
                }
            }
            _ => unreachable!("is_field_assign_ahead checked"),
        };
        self.expect(TokenKind::Dot)?;
        let target_span = self.current_span();
        let field = self.expect_ident()?;
        self.expect(TokenKind::Eq)?;
        let value = self.parse_expr()?;
        self.expect(TokenKind::Semicolon)?;
        let end = self.previous_span();
        let stmt_span = span.to(end);
        Ok(Stmt::FieldAssign(FieldAssignStmt {
            target_span,
            object,
            field,
            value,
            span: stmt_span,
        }))
    }

    pub(super) fn parse_super_init(&mut self) -> Result<Stmt, Diagnostic> {
        let span = self.current_span();
        let super_name = self.expect_ident()?;
        debug_assert_eq!(super_name, "super");
        self.expect(TokenKind::Dot)?;
        let init_name = self.expect_ident()?;
        debug_assert_eq!(init_name, "init");
        self.expect(TokenKind::LParen)?;
        let args = self.parse_call_args_after_lparen()?;
        self.expect(TokenKind::Semicolon)?;
        let end = self.previous_span();
        Ok(Stmt::SuperInit(SuperInitStmt {
            args,
            span: span.to(end),
        }))
    }

    pub(super) fn parse_let(&mut self) -> Result<Stmt, Diagnostic> {
        let span = self.current_span();
        self.expect(TokenKind::Let)?;
        let mutable = self.eat(TokenKind::Mut);
        let name = self.expect_ident()?;
        let mut type_span = None;
        let ty = if self.eat(TokenKind::Colon) {
            let start = self.current_span();
            let ty = self.parse_type()?;
            type_span = Some(start.to(self.previous_span()));
            Some(ty)
        } else {
            None
        };
        self.expect(TokenKind::Eq)?;
        let init = self.parse_expr()?;
        let span = span.to(self.current_span());
        if self.check(TokenKind::Else) {
            return Err(self
                .err(
                    ErrorCode::E0102,
                    format!("`let {name} = ... else` never runs its `else` block: a name always matches"),
                )
                .with_help("remove the `else` block; to require a payload-free variant, qualify it, for example `let Option::None = value else { ... };`"));
        }
        self.expect(TokenKind::Semicolon)?;
        self.default_import_usage.bind(&name);
        Ok(Stmt::Let(LetStmt {
            synthetic_kind: crate::qualified_name::SyntheticKind::Source,
            name,
            mutable,
            type_span,
            ty,
            init,
            span,
        }))
    }

    pub(super) fn parse_assign(&mut self, name: String) -> Result<Stmt, Diagnostic> {
        let span = self.current_span();
        self.advance(); // consume ident
        self.expect(TokenKind::Eq)?;
        let value = self.parse_expr()?;
        self.expect(TokenKind::Semicolon)?;
        Ok(Stmt::Assign(AssignStmt { name, value, span }))
    }

    /// Parse `self = expr;` as an AssignStmt so the type checker
    /// can emit "cannot assign to receiver" with a good diagnostic.
    pub(super) fn parse_receiver_direct_assign(&mut self, name: &str) -> Result<Stmt, Diagnostic> {
        let span = self.current_span();
        self.advance(); // consume SelfKw
        self.expect(TokenKind::Eq)?;
        let value = self.parse_expr()?;
        self.expect(TokenKind::Semicolon)?;
        Ok(Stmt::Assign(AssignStmt {
            name: name.to_string(),
            value,
            span,
        }))
    }

    // Conditional branch values inside a match-arm block need the same
    // actionable diagnostic. Restore the context even if parsing fails.
    fn parse_if_statement_block(&mut self) -> Result<Block, Diagnostic> {
        let saved = self.match_arm_conditional_depth;
        if saved == Some(self.brace_depth) || self.match_arm_block_depth == Some(self.brace_depth) {
            self.match_arm_conditional_depth = Some(self.brace_depth + 1);
        }
        let result = self.parse_block();
        self.match_arm_conditional_depth = saved;
        result
    }

    /// Parse `if c { } [else if c { }]* [else { }]`. `else if` is sugar for
    /// `else { if ... }`: each later rung becomes the only statement of a
    /// synthetic else block, so later phases see ordinary nested `IfStmt`s.
    /// Rungs are collected in a loop and folded from the last one, so a long
    /// ladder costs no parser recursion.
    ///
    /// Any rung may be `if let P = e { }`. It folds into
    /// `match e { P => { then }, _ => { else } }`, so pattern checking,
    /// exhaustiveness, binding scopes and GC roots are the `match` ones.
    pub(super) fn parse_if(&mut self) -> Result<Stmt, Diagnostic> {
        let mut rungs = Vec::new();
        let mut else_block = loop {
            let span = self.current_span();
            self.expect(TokenKind::If)?;
            let scope = self.default_import_usage.scope();
            let head = match self.parse_condition_head(false) {
                Ok(head) => head,
                Err(error) => {
                    self.default_import_usage.restore(scope);
                    return Err(error);
                }
            };
            let result = self.parse_if_statement_block();
            self.default_import_usage.restore(scope);
            let then_block = result?;
            rungs.push((span, head, then_block));
            if !self.eat(TokenKind::Else) {
                break None;
            }
            if !self.check(TokenKind::If) {
                break Some(self.parse_if_statement_block()?);
            }
        };
        loop {
            let (span, head, then_block) = rungs.pop().expect("parse_if pushes a rung");
            let end = else_block
                .as_ref()
                .map_or(then_block.span, |b: &Block| b.span);
            let stmt = match Self::plain_condition(head) {
                Ok(cond) => Stmt::If(IfStmt {
                    cond,
                    then_block,
                    else_block,
                    span,
                }),
                Err(links) => {
                    let fallback = else_block.unwrap_or_else(|| Block {
                        id: crate::parser::ast::BodyId::fresh(),
                        stmts: Vec::new(),
                        span: then_block.span,
                    });
                    Self::let_match(
                        MatchSource::IfLet,
                        span.to(end),
                        links,
                        then_block,
                        fallback,
                    )
                }
            };
            if rungs.is_empty() {
                return Ok(stmt);
            }
            else_block = Some(Block {
                id: crate::parser::ast::BodyId::fresh(),
                stmts: vec![stmt],
                span: span.to(end),
            });
        }
    }

    /// `while c { }`, or `while let P = e { }`, which becomes
    /// `while true { match e { P => { body }, _ => { break; } } }`: the
    /// scrutinee is re-evaluated before every iteration, `continue` re-tests
    /// it, and `break` leaves the loop.
    pub(super) fn parse_while(&mut self) -> Result<Stmt, Diagnostic> {
        let span = self.current_span();
        self.expect(TokenKind::While)?;
        let scope = self.default_import_usage.scope();
        let head = self.parse_condition_head(false);
        let head = match head.map(Self::plain_condition) {
            Ok(Err(links)) => links,
            Ok(Ok(cond)) => {
                self.default_import_usage.restore(scope);
                let (invariants, variant) = self.parse_loop_annotations()?;
                let body = self.parse_block()?;
                return Ok(Stmt::While(WhileStmt {
                    cond,
                    invariants,
                    variant,
                    body,
                    span,
                }));
            }
            Err(error) => {
                self.default_import_usage.restore(scope);
                return Err(error);
            }
        };
        let result = self.parse_block();
        self.default_import_usage.restore(scope);
        let body = result?;
        let whole = span.to(body.span);
        let exit = Block {
            id: crate::parser::ast::BodyId::fresh(),
            stmts: vec![Stmt::Break(span)],
            span: body.span,
        };
        let matched = Self::let_match(MatchSource::WhileLet, whole, head, body, exit);
        Ok(Stmt::While(WhileStmt {
            cond: Expr {
                kind: ExprKind::Bool { value: true },
                span,
                id: ExprId::fresh(),
            },
            invariants: Vec::new(),
            variant: None,
            body: Block {
                id: crate::parser::ast::BodyId::fresh(),
                stmts: vec![matched],
                span: whole,
            },
            span,
        }))
    }

    /// The condition after `if`, `while`, or a match arm's `if`: one boolean,
    /// or a chain `c && let P = e && ...` whose `let` links each bind names
    /// visible to later links and to the body. Every `let` scrutinee and
    /// later condition is one `&&` operand, so `if let P = e && c` tests `c`
    /// after matching. Bindings are recorded in the caller's open scope.
    pub(super) fn parse_condition_head(&mut self, guard: bool) -> Result<Vec<Guard>, Diagnostic> {
        let mut links = Vec::new();
        if !self.check(TokenKind::Let) {
            let cond = if guard {
                self.parse_expr()?
            } else {
                self.parse_control_head()?
            };
            links.push(Guard::If(cond));
            if !self.at_chain_link() {
                return Ok(links);
            }
            self.advance();
        }
        loop {
            if self.check(TokenKind::Let) {
                let start = self.current_span();
                self.advance();
                let pattern = self.parse_pattern()?;
                let pattern = self.reject_or_pattern(pattern, false)?;
                self.expect(TokenKind::Eq)?;
                let scrutinee = self.parse_chain_operand()?;
                self.default_import_usage.bind_pattern(&pattern);
                links.push(Guard::Let(LetGuard {
                    pattern,
                    span: start.to(self.previous_span()),
                    scrutinee,
                }));
            } else {
                links.push(Guard::If(self.parse_chain_operand()?));
            }
            if !self.eat(TokenKind::And) {
                return Ok(links);
            }
        }
    }

    /// A chain without any `let` is an ordinary condition.
    fn plain_condition(mut links: Vec<Guard>) -> Result<Expr, Vec<Guard>> {
        match links.as_slice() {
            [Guard::If(_)] => match links.pop() {
                Some(Guard::If(cond)) => Ok(cond),
                _ => unreachable!("single condition link"),
            },
            _ => Err(links),
        }
    }

    /// The two-arm `match` an `if let` / `while let` chain stands for:
    /// `match first { P if rest => { then }, _ => { fallback } }`, where a
    /// leading boolean `c` becomes `match true { _ if c && rest => .. }`. The fallback
    /// block exists once however many links can fail.
    fn let_match(
        source: MatchSource,
        span: Span,
        links: Vec<Guard>,
        then_block: Block,
        fallback: Block,
    ) -> Stmt {
        let mut links = links.into_iter();
        let (pattern, scrutinee, guard) = match links.next() {
            Some(Guard::Let(LetGuard {
                pattern, scrutinee, ..
            })) => (pattern, scrutinee, links.collect()),
            // A leading condition stays a condition step, checked like every
            // later one (E0201 for a non-`bool`), on a constant scrutinee.
            Some(Guard::If(cond)) => {
                let span = cond.span();
                (
                    Pattern::Wildcard(span, PatternId::fresh()),
                    Expr {
                        kind: ExprKind::Bool { value: true },
                        span,
                        id: ExprId::fresh(),
                    },
                    std::iter::once(Guard::If(cond)).chain(links).collect(),
                )
            }
            None => unreachable!("a let chain has a first link"),
        };
        let guard: Vec<Guard> = guard;
        let then_span = pattern.span().to(then_block.span);
        let fallback_span = fallback.span;
        Stmt::Expr(ExprStmt {
            expr: Expr {
                kind: ExprKind::Match {
                    data: Box::new(MatchExpr {
                        block_arm_tail: false,
                        scrutinee: Box::new(scrutinee),
                        arms: vec![
                            MatchArm {
                                pattern,
                                guard,
                                body: MatchBody::Block(then_block),
                                span: then_span,
                            },
                            MatchArm {
                                pattern: Pattern::Wildcard(fallback_span, PatternId::fresh()),
                                guard: Vec::new(),
                                body: MatchBody::Block(fallback),
                                span: fallback_span,
                            },
                        ],
                        source,
                    }),
                },
                span,
                id: ExprId::fresh(),
            },
            span,
        })
    }

    fn parse_loop_annotations(&mut self) -> Result<(Vec<Expr>, Option<Expr>), Diagnostic> {
        let mut invariants = Vec::new();
        let mut variant = None;
        while let TokenKind::Ident(keyword) = self.peek_kind() {
            let rank = match keyword.as_str() {
                "invariant" => false,
                "variant" => true,
                _ => break,
            };
            if rank && variant.is_some() {
                return Err(Self::err_at(
                    ErrorCode::E0102,
                    "a loop may have only one variant",
                    self.current_span(),
                ));
            }
            self.advance();
            let expression = self.parse_control_head()?;
            if rank {
                variant = Some(expression);
            } else {
                invariants.push(expression);
            }
        }
        Ok((invariants, variant))
    }

    pub(super) fn parse_for(&mut self) -> Result<Stmt, Diagnostic> {
        // Map iteration yields a pair even when the body discards the entry.
        self.tuple_arities.insert(2);
        let span = self.current_span();
        self.expect(TokenKind::For)?;
        let name_span = self.current_span();
        let pattern = self.parse_pattern()?;
        let pattern = self.reject_or_pattern(pattern, false)?;
        let (name, pattern) = match pattern {
            Pattern::Binding { name, .. } => (name, None),
            // Preserve the existing discard fast path.
            Pattern::Wildcard(..) => ("_".into(), None),
            pattern => (format!("$for_binding{}", name_span.start), Some(pattern)),
        };
        self.expect(TokenKind::In)?;
        let iterable = self.parse_control_head()?;
        let scope = self.default_import_usage.scope();
        self.default_import_usage.bind(&name);
        let result = match self.parse_loop_annotations() {
            Ok((invariants, variant)) => {
                if let Some(pattern) = &pattern {
                    self.default_import_usage.bind_pattern(pattern);
                }
                self.parse_block().map(|body| (invariants, variant, body))
            }
            Err(error) => Err(error),
        };
        self.default_import_usage.restore(scope);
        let (invariants, variant, mut body) = result?;
        if let Some(pattern) = pattern {
            let body_span = body.span;
            let init = Expr {
                kind: ExprKind::Var { name: name.clone() },
                span: name_span,
                id: ExprId::fresh(),
            };
            let binding = Self::pattern_binding_stmt(pattern, init, None, body, name_span);
            body = Block {
                id: BodyId::fresh(),
                stmts: vec![binding],
                span: body_span,
            };
        }
        Ok(Stmt::For(ForStmt {
            invariants,
            variant,
            name,
            name_span,
            iterable,
            body,
            span,
        }))
    }

    pub(super) fn parse_return(&mut self) -> Result<Stmt, Diagnostic> {
        let span = self.current_span();
        self.expect(TokenKind::Return)?;
        let value = if !self.check(TokenKind::Semicolon) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        self.expect(TokenKind::Semicolon)?;
        Ok(Stmt::Return(ReturnStmt { value, span }))
    }

    pub(super) fn parse_expr_stmt(&mut self) -> Result<Stmt, Diagnostic> {
        let span = self.current_span();
        let mut expr = self.parse_expr()?;
        if let Some(op) = self.shift_assign_op() {
            self.advance();
            self.advance();
            let rhs = self.parse_expr()?;
            self.expect(TokenKind::Semicolon)?;
            return Self::make_compound_assignment(expr, op, rhs, span);
        }
        if let Some(op) = compound_assignment_op(self.peek_kind()) {
            self.advance();
            let rhs = self.parse_expr()?;
            self.expect(TokenKind::Semicolon)?;
            return Self::make_compound_assignment(expr, op, rhs, span);
        }
        // `array[index] = value;` — element assignment. Detected after parsing
        // the lvalue expression because the index can be an arbitrary expression
        // (fixed lookahead cannot find the `=`).
        if matches!(
            expr,
            Expr {
                kind: ExprKind::Index { .. },
                ..
            }
        ) && matches!(self.peek_kind(), TokenKind::Eq)
            && !matches!(
                self.tokens.get(self.pos + 1).map(|t| &t.kind),
                Some(TokenKind::Eq)
            )
        {
            self.advance(); // consume `=`
            let value = self.parse_expr()?;
            self.expect(TokenKind::Semicolon)?;
            let Expr {
                kind: ExprKind::Index { array, index },
                span: idx_span,
                ..
            } = &mut expr
            else {
                unreachable!("checked Expr::Index above");
            };
            return Ok(Stmt::IndexAssign(IndexAssignStmt {
                array: array.take(),
                index: index.take(),
                value,
                span: *idx_span,
            }));
        }
        // `ClassName::property = value;` — static property assignment. Detected
        // after parsing the lvalue (StaticField, or a bare uppercase StaticCall).
        // The type checker enforces
        // mutability (immutable → E0301); codegen stores into global storage.
        if (matches!(
            expr,
            Expr {
                kind: ExprKind::StaticField { .. },
                ..
            }
        ) || matches!(&expr, Expr { kind: ExprKind::StaticCall { data: call }, span: _call_span, id: _call_id, .. } if call.is_bare_member(_call_span.to_owned())))
            && matches!(self.peek_kind(), TokenKind::Eq)
            && !matches!(
                self.tokens.get(self.pos + 1).map(|t| &t.kind),
                Some(TokenKind::Eq)
            )
        {
            self.advance(); // consume `=`
            let value = self.parse_expr()?;
            self.expect(TokenKind::Semicolon)?;
            let (class, field, span) = match &mut expr {
                Expr {
                    kind: ExprKind::StaticField { data: sf },
                    span: _sf_span,
                    ..
                } => (&mut sf.class, &mut sf.field, _sf_span.to_owned()),
                Expr {
                    kind: ExprKind::StaticCall { data: call },
                    span: _call_span,
                    ..
                } => (&mut call.class, &mut call.method, _call_span.to_owned()),
                _ => unreachable!("checked static member above"),
            };
            return Ok(Stmt::StaticFieldAssign(StaticFieldAssignStmt {
                class: std::mem::take(class),
                field: std::mem::take(field),
                value,
                span,
            }));
        }
        // `obj.field = value;` where `obj` is an arbitrary place expression
        // (`a.b.v`, `ps[0].x`, `make().x`). The one-level `x.f = v` fast path is
        // caught by lookahead in `parse_stmt`; this handles the general case
        // after the lvalue has been parsed.
        if matches!(
            expr,
            Expr {
                kind: ExprKind::FieldAccess { .. },
                ..
            }
        ) && matches!(self.peek_kind(), TokenKind::Eq)
            && !matches!(
                self.tokens.get(self.pos + 1).map(|t| &t.kind),
                Some(TokenKind::Eq)
            )
        {
            self.advance(); // consume `=`
            let value = self.parse_expr()?;
            self.expect(TokenKind::Semicolon)?;
            let Expr {
                kind: ExprKind::FieldAccess { object, field },
                span: fa_span,
                ..
            } = &mut expr
            else {
                unreachable!("checked Expr::FieldAccess above");
            };
            return Ok(Stmt::FieldAssign(FieldAssignStmt {
                target_span: *fa_span,
                object: object.take(),
                field: std::mem::take(field),
                value,
                span: *fa_span,
            }));
        }
        // Any other expression followed by `=` is an invalid assignment target;
        // report it as such instead of a misleading `expected ;`.
        if matches!(self.peek_kind(), TokenKind::Eq)
            && !matches!(
                self.tokens.get(self.pos + 1).map(|t| &t.kind),
                Some(TokenKind::Eq)
            )
        {
            let eq_span = self.current_span();
            return Err(Diagnostic::new(
                Severity::Error,
                ErrorCode::E1704,
                "invalid assignment target",
            )
            .with_label(Label::primary(
                eq_span,
                "cannot assign to this expression",
            ))
            .with_help(
                "assignable targets are variables, fields (`obj.field`), indexes (`arr[i]`), and static properties (`Class::prop`)",
            ));
        }
        if (self.match_arm_block_depth == Some(self.brace_depth)
            || self.match_arm_conditional_depth == Some(self.brace_depth))
            && self.check(TokenKind::RBrace)
        {
            return Err(Self::err_at(ErrorCode::E0102, "block arms cannot yield a value", span.to(self.previous_span()))
                .with_help("move the block arm logic into a helper function and call it as an expression arm; add `;` if this is only a statement"));
        }
        if self.check(TokenKind::RBrace)
            && let Some(tails) = &mut self.tail_expressions
        {
            tails.insert(expr.id(), Some(span));
        } else {
            self.expect(TokenKind::Semicolon)?;
        }
        Ok(Stmt::Expr(ExprStmt { expr, span }))
    }

    fn make_compound_assignment(
        mut lhs: Expr,
        op: BinOp,
        rhs: Expr,
        span: crate::diagnostics::Span,
    ) -> Result<Stmt, Diagnostic> {
        let binary = |left: Expr| Expr {
            kind: ExprKind::Binary {
                data: Box::new(BinaryExpr { op, lhs: left, rhs }),
            },
            span,
            id: ExprId::fresh(),
        };
        let temp_var = |name: &str| Expr {
            kind: ExprKind::Var {
                name: name.to_owned(),
            },
            span,
            id: ExprId::fresh(),
        };
        let temp_let = |name: &str, init, synthetic_kind| {
            Stmt::Let(LetStmt {
                synthetic_kind,
                name: name.to_owned(),
                mutable: false,
                type_span: None,
                ty: None,
                init,
                span,
            })
        };
        let scoped = |stmts| {
            Stmt::If(IfStmt {
                cond: Expr {
                    kind: ExprKind::Bool { value: true },
                    span,
                    id: ExprId::fresh(),
                },
                then_block: Block {
                    id: BodyId::fresh(),
                    stmts,
                    span,
                },
                else_block: None,
                span,
            })
        };
        match &mut lhs {
            Expr {
                kind: ExprKind::Var { name },
                ..
            } => Ok(Stmt::Assign(AssignStmt {
                value: binary(temp_var(name)),
                name: std::mem::take(name),
                span,
            })),
            Expr {
                kind: ExprKind::FieldAccess { object, field },
                span: target_span,
                ..
            } => {
                // The receiver is captured before the read and the RHS. `self`
                // is a stable binding; keep constructor field initialization
                // visible to definite-assignment analysis.
                let is_self = matches!(&**object, Expr { kind: ExprKind::Var { name }, .. } if name == "self");
                let receiver = format!("$compound_receiver_{}", span.start);
                let read_object = temp_var(if is_self { "self" } else { &receiver });
                let store_object = temp_var(if is_self { "self" } else { &receiver });
                let read = Expr {
                    kind: ExprKind::FieldAccess {
                        object: Box::new(read_object),
                        field: field.clone(),
                    },
                    span: *target_span,
                    id: ExprId::fresh(),
                };
                let assignment = Stmt::FieldAssign(FieldAssignStmt {
                    target_span: *target_span,
                    object: store_object,
                    field: std::mem::take(field),
                    value: binary(read),
                    span,
                });
                if is_self {
                    Ok(assignment)
                } else {
                    Ok(scoped(vec![
                        temp_let(
                            &receiver,
                            object.take(),
                            crate::qualified_name::SyntheticKind::Source,
                        ),
                        assignment,
                    ]))
                }
            }
            Expr {
                kind: ExprKind::Index { array, index },
                span: target_span,
                ..
            } => {
                let receiver = format!("$compound_array_{}", span.start);
                let subscript = format!("$compound_index_{}", span.start);
                let read = Expr {
                    kind: ExprKind::Index {
                        array: Box::new(temp_var(&receiver)),
                        index: Box::new(temp_var(&subscript)),
                    },
                    span: *target_span,
                    id: ExprId::fresh(),
                };
                let assignment = Stmt::IndexAssign(IndexAssignStmt {
                    array: temp_var(&receiver),
                    index: temp_var(&subscript),
                    value: binary(read),
                    span,
                });
                Ok(scoped(vec![
                    temp_let(
                        &receiver,
                        array.take(),
                        crate::qualified_name::SyntheticKind::CompoundArray,
                    ),
                    temp_let(
                        &subscript,
                        index.take(),
                        crate::qualified_name::SyntheticKind::Source,
                    ),
                    assignment,
                ]))
            }
            _ => Err(Diagnostic::new(
                Severity::Error,
                ErrorCode::E1704,
                "invalid compound assignment target",
            )
            .with_label(Label::primary(span, "cannot assign to this expression"))),
        }
    }
}

pub(super) fn compound_assignment_op(token: &TokenKind) -> Option<BinOp> {
    Some(match token {
        TokenKind::PlusEq => BinOp::Add,
        TokenKind::MinusEq => BinOp::Sub,
        TokenKind::StarEq => BinOp::Mul,
        TokenKind::SlashEq => BinOp::Div,
        TokenKind::PercentEq => BinOp::Rem,
        TokenKind::AmpersandEq => BinOp::BitAnd,
        TokenKind::PipeEq => BinOp::BitOr,
        TokenKind::CaretEq => BinOp::BitXor,
        _ => return None,
    })
}

/// A parsed pattern `let`: `let P[: T] = init [else { ... }];`.
struct PatternBinding {
    pattern: Pattern,
    ty: Option<Type>,
    init: Expr,
    else_block: Option<Block>,
    span: Span,
}

#[cfg(test)]
mod tail_tests {
    use super::*;
    use crate::parser::iter::{AstEvent, AstWalk};

    #[test]
    fn standalone_blocks_parse_in_linear_work() {
        for nested in [false, true] {
            let mut previous = None;
            for count in [16, 32, 64, 128] {
                let body = if nested {
                    format!("{}println(1);{}", "{ ".repeat(count), " }".repeat(count))
                } else {
                    "{ println(1); }".repeat(count)
                };
                let source = format!("fn main() {{ {body} }}");
                super::super::PARSER_TOKEN_READS.with(|n| n.set(0));
                let (program, errors) =
                    Parser::new(crate::lexer::Lexer::new(&source).tokenize().unwrap()).parse();
                assert!(errors.is_empty(), "{errors:?}");
                let reads = super::super::PARSER_TOKEN_READS.with(|n| n.get());
                let Item::Function(f) = &program.items[0] else {
                    panic!()
                };
                let scopes = AstWalk::new(AstEvent::Block(&f.body))
                    .filter(|event| matches!(event, AstEvent::Stmt(Stmt::If(_))))
                    .count();
                assert_eq!(scopes, count);
                if let Some((old_count, old_reads)) = previous {
                    assert!(reads <= old_reads * count / old_count);
                }
                eprintln!("standalone blocks: nested={nested} scopes={count} token_reads={reads}");
                previous = Some((count, reads));
            }
        }
    }

    #[test]
    fn callable_tail_token_and_node_work_is_linear() {
        for nested in [false, true] {
            let mut previous = None;
            for count in [16, 32, 64, 128] {
                let body = if nested {
                    format!(
                        "{}0{}",
                        "if true { ".repeat(count),
                        " } else { 1 }".repeat(count)
                    )
                } else {
                    format!("{}{{ 0 }}", "if true { 1 } else ".repeat(count))
                };
                let source = format!("fn f() -> i64 {{ {body} }}");
                super::super::PARSER_TOKEN_READS.with(|n| n.set(0));
                let (program, errors) =
                    Parser::new(crate::lexer::Lexer::new(&source).tokenize().unwrap()).parse();
                assert!(errors.is_empty(), "{errors:?}");
                let reads = super::super::PARSER_TOKEN_READS.with(|n| n.get());
                let Item::Function(f) = &program.items[0] else {
                    panic!()
                };
                let returns = AstWalk::new(AstEvent::Block(&f.body))
                    .filter(|event| matches!(event, AstEvent::Stmt(Stmt::Return(_))))
                    .count();
                assert_eq!(returns, count + 1);
                if let Some((old_count, old_reads)) = previous {
                    assert!(reads <= old_reads * count / old_count);
                }
                eprintln!("nested={nested} branches={count} reads={reads} returns={returns}");
                previous = Some((count, reads));
            }
        }
    }
}
