use crate::diagnostics::{Diagnostic, ErrorCode, Label, Severity, Span};
use crate::id_collections::IdMap;
use crate::parser::ast::ExprKind;
use crate::parser::ast::*;
use crate::parser::iter::{AstEvent, AstWalk};
use crate::semantic::builtin_types::{self, BuiltinTypeId as B};
use crate::semantic::symbols::*;
use std::collections::HashMap;

use super::*;

/// One name a checked pattern binds: the source spelling (whose address
/// keys async retention), its type, and the binding sub-pattern's span.
pub(super) struct PatternBinding<'p> {
    pub(super) name: &'p str,
    pub(super) ty: Type,
    pub(super) span: Span,
}

#[cfg(test)]
thread_local! {
    pub(super) static INVALID_PATTERN_BINDINGS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[willow_continuations::checker]
impl TypeChecker {
    pub(super) fn check_try_propagate(&mut self, inner: &Expr, span: Span) -> Type {
        let operand_ty = self.check_branch_value(inner);

        if let Some(some_ty) = builtin_types::unary_arg(&operand_ty, B::Option).cloned() {
            let return_ty = self.local.current_return_type.clone();
            if builtin_types::unary_arg(&return_ty, B::Option).is_some() {
                return some_ty;
            } else {
                let other = &return_ty;
                self.push(
                            Diagnostic::new(
                                Severity::Error,
                                ErrorCode::E1807,
                                format!(
                                    "`?` on `Option<T>` can only be used inside a function returning `Option<U>`, found `{}`",
                                    self.diagnostic_type_name(other)
                                ),
                            )
                            .with_label(Label::primary(span, "invalid context for Option `?`"))
                            .with_help("change the function return type to `Option<U>`"),
                        );
                return some_ty;
            }
        }

        // Otherwise the operand must be Result<T,E>.
        let (ok_ty, err_ty) = match builtin_types::binary_args(&operand_ty, B::Result) {
            Some((ok, err)) => (ok.clone(), err.clone()),
            None => {
                // Recognized Option/Result shapes still owe their context and
                // error-type checks even when a payload is unresolved.
                if Self::contains_error_type(&operand_ty) {
                    return Self::error_type();
                }
                let other = &operand_ty;
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E1806,
                        format!(
                            "the `?` operator requires `Result<T,E>` or `Option<T>`, found `{}`",
                            self.diagnostic_type_name(other)
                        ),
                    )
                    .with_label(Label::primary(span, "not a Result or Option"))
                    .with_help(
                        "wrap the value in `Result::Ok(...)`, `Result::Err(...)`, or `Option::Some(...)`",
                    ),
                );
                return Type::Void;
            }
        };

        // The enclosing function must return Result<U,E> with matching error type
        let return_ty = self.local.current_return_type.clone();
        match builtin_types::binary_args(&return_ty, B::Result) {
            Some((_, return_err)) => {
                // Imported aliases name the same declaration, without implying subtyping.
                if self.same_type_identity(return_err, &err_ty)
                    || *return_err == Type::Void
                    || err_ty == Type::Void
                {
                    // ok_ty is the success value type
                    ok_ty
                } else if self.err_converts_via_into(&err_ty, return_err) {
                    // Automatic error conversion: the operand error
                    // `E1` implements `Into<E2>`, so `?` converts `E1 -> E2` on
                    // the Err early-return path. Codegen emits `e1.into()`.
                    ok_ty
                } else {
                    self.push(
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E1805,
                            format!(
                                "error type mismatch: function returns `Result<_, {}>` but `?` propagates `{}`",
                                self.diagnostic_type_name(return_err),
                                self.diagnostic_type_name(&err_ty)
                            ),
                        )
                        .with_label(Label::primary(span, "error type mismatch"))
                        .with_help(format!(
                            "implement `Into<{}>` on `{}` to allow `?` to convert the error",
                            self.diagnostic_type_name(return_err),
                            self.diagnostic_type_name(&err_ty)
                        )),
                    );
                    ok_ty
                }
            }
            None => {
                let other = &return_ty;
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E1807,
                        format!(
                            "`?` can only be used inside a function returning `Result<T,E>`, found `{}`",
                            self.diagnostic_type_name(other)
                        ),
                    )
                    .with_label(Label::primary(span, "invalid context for `?`"))
                    .with_help("change the function return type to `Result<T, E>`"),
                );
                ok_ty
            }
        }
    }

    pub(super) fn check_lambda(&mut self, l: Expr<&LambdaExpr>) -> Type {
        self.check_lambda_with_context(l, None, None, false)
    }

    /// Check a lambda against the callable type its context asks for. Both
    /// callable types supply the same context — parameter types and a return
    /// type — and differ only in what the lambda ends up being.
    pub(super) fn check_lambda_expecting(&mut self, l: Expr<&LambdaExpr>, expected: &Type) -> Type {
        let (Type::Fn(params, ret) | Type::Closure(params, ret)) = expected else {
            return self.check_lambda(l);
        };
        if params.len() != l.params.len() {
            return self.check_lambda(l);
        }
        let (actual, rejected) =
            self.check_lambda_for_callable(l, expected, Some(params), Some(ret));
        // Answering with the EXPECTED type after the E2402 report keeps the
        // rest of the expression free of a second, derived mismatch.
        if rejected { expected.clone() } else { actual }
    }

    /// Check a lambda written where `signature` (a `fn` or `closure` type) is
    /// wanted, with whatever of its parameter and return types the context
    /// already knows. A generic call knows only what earlier arguments bound,
    /// so either part may be absent; `signature` itself is used for the
    /// callable kind and, unresolved names included, for the E2402 help.
    ///
    /// Returns the lambda's type and whether it was rejected as a capturing
    /// lambda where a `fn` is required. A rejected lambda is answered as the
    /// `fn` type of the same shape, so a caller inferring from it continues
    /// with the lambda's own parameter and result types.
    pub(super) fn check_lambda_for_callable(
        &mut self,
        l: Expr<&LambdaExpr>,
        signature: &Type,
        params: Option<&[Type]>,
        ret: Option<&Type>,
    ) -> (Type, bool) {
        let (actual, captured) =
            self.check_lambda_in_context(l, params, ret, matches!(signature, Type::Closure(..)));
        // A shareable `fn` slot (an async signature, a Send-only builtin's
        // argument) cannot hold a lambda whose environment is task-local.
        // Reporting it here keeps the message about the offending captures
        // rather than about a type mismatch between two `fn(...)` spellings.
        let (Type::Fn(..), Type::Closure(actual_params, actual_ret)) = (signature, &actual) else {
            return (actual, false);
        };
        let captured = captured
            .iter()
            .map(|name| format!("`{name}`"))
            .collect::<Vec<_>>()
            .join(", ");
        self.push(
            Diagnostic::new(
                Severity::Error,
                ErrorCode::E2402,
                "lambda capturing task-local state cannot be shared across tasks".to_string(),
            )
            .with_label(Label::primary(l.span, format!("captures {captured}")))
            .with_help(
                "this `fn` value may run on another task, so every capture must be an immutable binding of a Send + Sync type: pass that state as a parameter, or share it through a `Mutex` or `Channel`",
            ),
        );
        (Type::Fn(actual_params.clone(), actual_ret.clone()), true)
    }

    /// Work out what a lambda takes from its enclosing function. Names bound INSIDE the lambda
    /// — params, `let`s,
    /// loop/match/select bindings — are tracked with proper scoping; any other
    /// variable that resolves to a visible local is a capture.
    ///
    /// A NESTED lambda is walked too, under a scope of its own. Its free
    /// variables are captures of this lambda as well, because the environment
    /// it reads them from is the one this lambda has to carry: an inner lambda
    /// cannot reach a frame two levels up any more than it can reach one.
    ///
    /// Runs while the enclosing function's locals are still the visible
    /// variable scope, so `lookup_var` answers for exactly the names a capture
    /// could name.
    fn collect_lambda_captures(&mut self, l: Expr<&LambdaExpr>) -> Vec<LambdaCapture> {
        if !self.local.capture_syntax.contains_key(&l.id) {
            let mut scan = CaptureScan::new(self);
            scan.walk(AstEvent::Lambda(Expr {
                span: l.span,
                id: l.id,
                kind: l.kind,
            }));
            self.local.capture_syntax.extend(scan.finished);
        }
        let syntax = self
            .local
            .capture_syntax
            .remove(&l.id)
            .expect("scanned lambda");
        let mut captures = Vec::with_capacity(syntax.names.len());
        for (name, written) in syntax.names {
            let Some(info) = self.symbols.lookup_var(&name).cloned() else {
                continue;
            };
            if let Some(pending) = self.local.inferred_arrays.get_mut(&info.declaration_span) {
                pending.reported = true;
                self.push(
                    Self::error_at(
                        ErrorCode::E1801,
                        "cannot capture an array before its element type is known",
                        l.span,
                        "array element type is still ambiguous",
                    )
                    .with_label(Label::secondary(
                        info.declaration_span,
                        "unresolved array declared here",
                    ))
                    .with_help(
                        "annotate the array or supply a typed use before creating the lambda",
                    ),
                );
            }
            if self
                .local
                .inferred_maps
                .contains_key(&info.declaration_span)
            {
                self.push(
                    Self::error_at(
                        ErrorCode::E0201,
                        "cannot capture a map before its key and value types are known",
                        l.span,
                        "map types are still ambiguous",
                    )
                    .with_label(Label::secondary(
                        info.declaration_span,
                        "unresolved map declared here",
                    ))
                    .with_help(
                        "annotate the map or insert a typed entry before creating the lambda",
                    ),
                );
            }
            captures.push(LambdaCapture {
                mutable: written && info.mutable && !info.is_param,
                name,
                ty: info.ty,
                declaration_span: info.declaration_span,
            });
        }
        // Each write is diagnosed by its own lambda, not again by every
        // enclosing environment that forwards the same capture.
        for (name, span) in syntax.writes {
            if let Some(info) = self.symbols.lookup_var(&name).cloned()
                && (!info.mutable || info.is_param)
            {
                self.local.capture_writes.insert(span);
                self.push_capture_write(&name, span, info.declaration_span);
            }
        }
        captures
    }

    fn push_capture_write(&mut self, name: &str, span: Span, declaration: Span) {
        let diagnostic = Diagnostic::new(
            Severity::Error,
            ErrorCode::E1009,
            format!("cannot assign to captured variable `{name}`"),
        )
        .with_label(Label::primary(span, "cannot assign to a capture"))
        .with_help(
            "declare the outer binding with `let mut` to share a mutable capture cell".to_string(),
        )
        .with_label(Label::secondary(
            declaration,
            format!("`{name}` must be a mutable local, declared here"),
        ));
        self.push(diagnostic);
    }

    pub(super) fn check_lambda_with_param_context(
        &mut self,
        l: Expr<&LambdaExpr>,
        expected_params: &[Type],
        expected_closure: bool,
    ) -> Type {
        if expected_params.len() != l.params.len() {
            return self.check_lambda(l);
        }
        self.check_lambda_with_context(l, Some(expected_params), None, expected_closure)
    }

    /// A lambda body is a new function, and every piece of state that describes
    /// "where in the current function am I" has to stop at that boundary.
    ///
    /// * `loop_depth`: an enclosing loop is NOT breakable from inside the body.
    ///
    /// * `lock_depth`: the lambda is only CONSTRUCTED inside a critical
    ///   section. Its body runs whenever it is called, holding nothing, so a
    ///   `lock` there is not a nested acquisition.
    /// * Effect evidence belongs to the lambda's callable. Creating a lambda
    ///   does not execute its body; invocation propagates its effects.
    ///
    /// Restoring rather than clearing matters: the lambda is an expression of
    /// the enclosing body, which continues after it.

    pub(super) fn check_lambda_with_context(
        &mut self,
        l: Expr<&LambdaExpr>,
        expected_params: Option<&[Type]>,
        expected_return: Option<&Type>,
        expected_closure: bool,
    ) -> Type {
        self.check_lambda_in_context(l, expected_params, expected_return, expected_closure)
            .0
    }

    /// Check a lambda and return its type with the names it captures.
    fn check_lambda_in_context(
        &mut self,
        l: Expr<&LambdaExpr>,
        expected_params: Option<&[Type]>,
        expected_return: Option<&Type>,
        expected_closure: bool,
    ) -> (Type, Vec<String>) {
        // A lambda is a separate callable value. Do not attribute waits or
        // named-call edges in its body to the enclosing function (or to a lock
        // that merely constructs the lambda). Under body queries the lambda
        // has its own contextual identity, so its edges join the resolved
        // graph under the same id the backend's effect inventory uses, and its
        // checked tables are its own `typed_body`.
        let lambda_body = self
            .local
            .current_body
            .zip(self.body_queries.as_ref())
            .and_then(|(parent, queries)| queries.index().lambda_in(parent, l.id));
        // The lambda's callable identity. Without body queries an expression
        // body has no BodyId, so it gets a fresh one: its waits and calls must
        // still be attributed to it, as under body queries, or a function
        // value made from it could not be classified.
        let callable = lambda_body
            .or(match &l.body {
                LambdaBody::Block(body) => Some(body.id),
                LambdaBody::Expr(_) => self.body_queries.is_none().then(BodyId::fresh),
            })
            .map(FunctionId::lambda);
        let capture_bindings = self.local.capture_bindings.clone();
        let result = self.check_lambda_body(
            l,
            lambda_body,
            callable,
            expected_params,
            expected_return,
            expected_closure,
        );
        self.local.capture_bindings = capture_bindings;
        self.record_function_value(callable, l.params.len(), l.span, &result.0);
        result
    }

    pub(super) fn check_lambda_scoped(
        &mut self,
        l: Expr<&LambdaExpr>,
        lambda_body: Option<BodyId>,
        lambda_callable: Option<FunctionId>,
        expected_params: Option<&[Type]>,
        expected_return: Option<&Type>,
        expected_closure: bool,
    ) -> (Type, Vec<String>) {
        let capture_errors_start = self.errors.len();
        let previous_body = std::mem::replace(&mut self.local.current_body, lambda_body);
        if let Some(callable) = lambda_callable {
            // A lambda without call sites still owns a graph node; a missing
            // node would read as an unchecked body and pessimize its facts.
            self.resolved_calls.entry(callable).or_default();
        }
        let previous_effect_callable =
            std::mem::replace(&mut self.local.current_effect_callable, lambda_callable);
        let saved_lexical = std::mem::take(&mut self.local.lexical_block_depth);
        let saved_loop = std::mem::take(&mut self.local.loop_depth);
        let saved_lock = std::mem::take(&mut self.local.lock_depth);
        // A lambda written in a constructor is not the constructor: its own
        // `return value` is legal and `super.init` inside it is not.
        let saved_constructor = std::mem::take(&mut self.local.in_constructor);
        let result = self.check_lambda_with_context_inner(
            l,
            expected_params,
            expected_return,
            expected_closure,
        );
        // Block lambdas check statements directly for return inference, so
        // they do not pass through check_block_scope's root ownership audit.
        self.check_transfer_ownership(match &l.body {
            LambdaBody::Expr(expr) => crate::parser::iter::AstEvent::Expr(expr),
            LambdaBody::Block(block) => crate::parser::iter::AstEvent::Block(block),
        });
        let capture_declarations = std::mem::replace(
            &mut self.local.current_capture_declarations,
            self.lambda_captures
                .get(&l.id)
                .into_iter()
                .flatten()
                .map(|capture| capture.declaration_span)
                .collect(),
        );
        self.refine_capture_flow(
            match &l.body {
                LambdaBody::Expr(expr) => crate::parser::iter::AstEvent::Expr(expr),
                LambdaBody::Block(block) => crate::parser::iter::AstEvent::Block(block),
            },
            capture_errors_start,
        );
        self.local.current_capture_declarations = capture_declarations;
        self.local.lexical_block_depth = saved_lexical;
        self.local.loop_depth = saved_loop;
        self.local.lock_depth = saved_lock;
        self.local.in_constructor = saved_constructor;
        self.local.current_effect_callable = previous_effect_callable;
        self.local.current_body = previous_body;
        result
    }

    fn check_lambda_with_context_inner(
        &mut self,
        l: Expr<&LambdaExpr>,
        expected_params: Option<&[Type]>,
        expected_return: Option<&Type>,
        expected_closure: bool,
    ) -> (Type, Vec<String>) {
        // What the lambda takes from the enclosing function decides which of
        // the two callable types it has, so this runs first — and it must run
        // while the enclosing function's locals are still the visible variable
        // scope.
        let captures = self.collect_lambda_captures(l);
        let saved_capture_declarations = std::mem::replace(
            &mut self.local.current_capture_declarations,
            captures
                .iter()
                .map(|capture| capture.declaration_span)
                .collect(),
        );

        // Params may be annotated directly or inferred from an expected fn type.
        // An annotation is normalized the way a named function's is: it may
        // spell an item-imported enum by the local name (`Rank`, under
        // `import signal::Level as Rank;`), and only the identity is comparable
        // to what the rest of the program produces.
        let mut param_types = Vec::new();
        for (idx, p) in l.params.iter().enumerate() {
            match &p.ty {
                Some(ty) => {
                    // Instantiate generic classes before validating their nominal identity.
                    let ty = self.normalize_type(ty, p.span);
                    self.validate_type(&ty, p.span);
                    param_types.push(ty);
                }
                None => {
                    if let Some(expected_ty) = expected_params.and_then(|params| params.get(idx)) {
                        self.validate_type(expected_ty, p.span);
                        param_types.push(expected_ty.clone());
                    } else {
                        self.push(
                            Diagnostic::new(
                                Severity::Error,
                                ErrorCode::E1001,
                                format!("cannot infer type for lambda parameter `{}`", p.name),
                            )
                            .with_label(Label::primary(p.span, "type annotation required"))
                            .with_help("add a parameter type, e.g. `|x: i64|`"),
                        );
                        param_types.push(Type::I64); // recover
                    }
                }
            }
        }

        // Determine expected return type from annotation or call-site context.
        let annotated_return = match &l.return_type {
            Some(ty) => Some(self.normalize_type(ty, l.span)),
            None => None,
        };
        let expected_ret = annotated_return.as_ref().or(expected_return);
        if let Some(ret) = expected_ret {
            self.validate_type(ret, l.span);
        }

        // Type-check the body with params in scope.
        self.symbols.push_scope();
        for (p, ty) in l.params.iter().zip(&param_types) {
            self.define_var(
                p.name.clone(),
                crate::semantic::symbols::VarInfo {
                    ty: ty.clone(),
                    mutable: false,
                    is_param: true,
                    declaration_span: p.span,
                },
            );
        }

        // Save/restore outer return type so `return` stmts in the lambda body
        // are checked against the lambda's return type, not the enclosing function's.
        let saved_ret_ty = std::mem::replace(
            &mut self.local.current_return_type,
            expected_ret.cloned().unwrap_or(Type::Void),
        );
        // Inference belongs to this callable too: an explicitly typed inner
        // lambda must not feed its returns into an inferred outer lambda.
        let saved_return_stack = std::mem::take(&mut self.local.lambda_return_stack);
        let saved_block_depth = self.local.lexical_block_depth;
        // Keep nested blocks from auditing fragments independently. The whole
        // callable is audited once by check_lambda_scoped after inference.
        self.local.lexical_block_depth = 1;
        // Only a call argument has a signature left to complete its returns;
        // anywhere else an omitted parameter is reported at the constructor.
        let saved_holes_deferred = std::mem::replace(
            &mut self.local.lambda_holes_deferred,
            expected_params.is_some(),
        );

        let body_ty = match &l.body {
            LambdaBody::Expr(e) => match expected_ret {
                // Constructors need the complete return type before their
                // expression type is recorded for lowering, just like `return`.
                Some(expected) => self.check_expr_expecting(e, expected),
                None => self.check_lambda_return_value(e),
            },
            LambdaBody::Block(b) => {
                if let Some(ann) = expected_ret {
                    // Annotation provided: validate return stmts against it.
                    for stmt in &b.stmts {
                        self.check_stmt(stmt);
                    }
                    self.finish_empty_array_bindings(b);
                    // A block-bodied lambda returns only through `return`, so
                    // one that owes a value has the same obligation a named
                    // function has.
                    let annotation = ann.clone();
                    self.check_all_paths_return(
                        b,
                        &annotation,
                        l.span,
                        ReturnSite::Lambda { inferred: false },
                    );
                    annotation
                } else {
                    // No annotation: collect the return type via the lambda stack.
                    self.local.lambda_return_stack.push(None);
                    for stmt in &b.stmts {
                        self.check_stmt(stmt);
                    }

                    self.finish_empty_array_bindings(b);
                    let inferred = self
                        .local
                        .lambda_return_stack
                        .pop()
                        .flatten()
                        .unwrap_or(Type::Void);
                    // The obligation is the same one an annotated lambda has;
                    // only the moment differs. The type is the RESULT of the
                    // walk above, so the check has to run here rather than
                    // before the body, and it is skipped for the inferred
                    // `void` that a lambda returning nothing lands on.
                    //
                    self.check_all_paths_return(
                        b,
                        &inferred,
                        l.span,
                        ReturnSite::Lambda { inferred: true },
                    );
                    inferred
                }
            }
        };
        self.local.current_capture_declarations = saved_capture_declarations;
        self.local.lexical_block_depth = saved_block_depth;
        self.local.current_return_type = saved_ret_ty;
        self.local.lambda_return_stack = saved_return_stack;
        self.local.lambda_holes_deferred = saved_holes_deferred;
        self.symbols.pop_scope();

        let ret_ty = match &annotated_return {
            Some(ann) => {
                if !self.types_compatible(ann, &body_ty) {
                    self.push(
                        self.with_callable_kind_help(
                            Diagnostic::new(
                                Severity::Error,
                                self.type_mismatch_error_code(ann, &body_ty),
                                format!(
                                    "lambda return type mismatch: expected `{}`, found `{}`",
                                    self.diagnostic_type_name(ann),
                                    self.diagnostic_type_name(&body_ty)
                                ),
                            )
                            .with_label(Label::primary(l.span, "return type mismatch")),
                            ann,
                            &body_ty,
                        ),
                    );
                }
                ann.clone()
            }
            None => {
                if let Some(expected) = expected_return {
                    if !self.types_compatible(expected, &body_ty) {
                        self.push(
                            self.with_callable_kind_help(
                                Diagnostic::new(
                                    Severity::Error,
                                    self.type_mismatch_error_code(expected, &body_ty),
                                    format!(
                                        "lambda return type mismatch: expected `{}`, found `{}`",
                                        self.diagnostic_type_name(expected),
                                        self.diagnostic_type_name(&body_ty)
                                    ),
                                )
                                .with_label(Label::primary(l.span, "return type mismatch")),
                                expected,
                                &body_ty,
                            ),
                        );
                    }
                    expected.clone()
                } else {
                    body_ty
                }
            }
        };

        // Every function value is one representation (code word plus the
        // captured environment), so the kind only records what the checker
        // knows about that environment. A lambda whose captures are all
        // immutable and Send + Sync is the shareable kind and may cross task
        // boundaries; one that captures a mutable binding (shared with the
        // enclosing frame) or task-local state is the task-local kind. The
        // context's expected kind does not change this: a shareable value
        // serves a task-local slot by subsumption.
        let _ = expected_closure;
        let mut task_local = Vec::new();
        let mut markers = super::send_sync::MarkerCache::default();
        self.local.capture_flow.captures.remove(&l.span);
        for capture in &captures {
            // A sibling lambda can promote this binding to a shared cell,
            // even if this lambda only reads it and is checked first.
            let mutable = capture.mutable
                || self
                    .symbols
                    .lookup_var(&capture.name)
                    .is_some_and(|v| v.mutable);
            if matches!(capture.ty, Type::Fn(..) | Type::Closure(..)) {
                self.local
                    .capture_flow
                    .captures
                    .entry(l.span)
                    .or_default()
                    .push((capture.declaration_span, mutable));
            }
            if mutable || !self.capture_is_shareable(&capture.ty, &mut markers) {
                task_local.push(capture.name.clone());
                self.local.capture_flow.origins.entry(l.span).or_insert_with(|| super::capture_flow::Origin {
                    binding: (!mutable && matches!(capture.ty, Type::Closure(..))).then_some(capture.declaration_span),
                    label: std::rc::Rc::new(Label::secondary(capture.declaration_span, if mutable {
                        format!("captured variable `{}` is mutable and may share a capture cell", capture.name)
                    } else {
                        format!("captured variable `{}` has non-Sync or non-Send type", capture.name)
                    })),
                });
                if !self.local.callable_causes.contains_key(&l.span) {
                    let cause = self.local.capture_bindings.get(&capture.declaration_span)
                        .and_then(Option::as_ref)
                        .cloned().unwrap_or_else(|| std::rc::Rc::new(Label::secondary(
                            capture.declaration_span,
                            if mutable {
                                format!("captured variable `{}` is mutable and may share a capture cell", capture.name)
                            } else {
                                format!("captured variable `{}` has non-Sync or non-Send type `{}`", capture.name, self.diagnostic_type_name(&capture.ty))
                            },
                        )));
                    self.local.callable_causes.insert(l.span, cause);
                }
            }
        }
        let fn_ty = if task_local.is_empty() {
            Type::Fn(param_types, Box::new(ret_ty))
        } else {
            Type::Closure(param_types, Box::new(ret_ty))
        };
        let captured = task_local;
        self.local.native_captures.insert(
            l.id,
            captures
                .iter()
                .map(|capture| capture.name.clone())
                .collect(),
        );
        self.lambda_captures.insert(l.id, captures);
        // Record the lambda's type here rather than leaving it to `check_expr`:
        // a lambda passed as a call argument is checked through
        // `check_fn_arg_with_param_context`, which never goes through
        // `check_expr`, and that is exactly the case whose parameter types come
        // from the call site rather than from annotations. Without this the
        // backend and the HIR lowering would have no type for it at all
        // (the lowered-IR cutover, replacing the `lambda_fn_types` side table).
        self.expr_types.insert(l.id, fn_ty.clone());
        (fn_ty, captured)
    }

    /// Reinterpret an unqualified match pattern as an enum-variant pattern when
    /// the scrutinee is an enum with that variant: `Ok(v)` parses
    /// as `ClassDowncast` → `EnumVariantTuple`; a bare `Closed` parses as
    /// `Binding` → `EnumVariant` (only for a fieldless variant; otherwise it is a
    /// genuine catch-all binding). Returns `None` when no reinterpretation
    /// applies. Only this node is rewritten: a reinterpreted `E::V(..)`
    /// comes back with no fields, for the caller to fill with its checked
    /// payload patterns.
    pub(super) fn normalize_match_pattern(
        &self,
        pattern: &Pattern,
        scrutinee_ty: &Type,
    ) -> Option<Pattern> {
        let enum_name = match scrutinee_ty {
            Type::Named(n) | Type::Generic(n, _) => n,
            _ => return None,
        };
        let info = self.symbols.lookup_enum(enum_name)?;
        // A bare `Boxy(v)` / `Round` is only the enum's variant for a unit that
        // can name the enum bare; an importer of `kinds` writes
        // `kinds::Kind::Boxy(v)`. The qualified arms below stay
        // open to every spelling the unit can actually resolve.
        let bare = self.enum_nameable_bare(&info.name);
        match pattern {
            Pattern::ClassDowncast {
                class_name,
                binding,
                span,
                ..
            } => {
                let variant = info.variants.iter().find(|v| v.name == *class_name)?;
                if !bare || variant.payload_types.is_empty() {
                    return None;
                }
                let field = if binding == "_" {
                    Pattern::Wildcard(*span, PatternId::fresh())
                } else {
                    Pattern::Binding {
                        name: binding.clone(),
                        span: *span,
                        id: PatternId::fresh(),
                    }
                };
                Some(Pattern::EnumVariantTuple {
                    enum_name: enum_name.clone(),
                    variant: class_name.clone(),
                    variant_span: Span {
                        end: span.start + class_name.len(),
                        ..*span
                    },
                    fields: vec![field],
                    span: *span,
                    id: PatternId::fresh(),
                })
            }
            Pattern::Binding { name, span, .. } => {
                let variant = info.variants.iter().find(|v| v.name == *name)?;
                if !bare || !variant.payload_types.is_empty() {
                    return None;
                }
                Some(Pattern::EnumVariant {
                    enum_name: enum_name.clone(),
                    variant: name.clone(),
                    variant_span: *span,
                    span: *span,
                    id: PatternId::fresh(),
                })
            }
            // The same enum under another of its spellings: a module matching
            // on its own `Level` against a scrutinee typed `signal::Level`, or
            // an importer matching `Level::On` on one it imported by item name.
            // Rewriting to the scrutinee's spelling is what makes one enum one
            // type however the unit reached it, and the resolution
            // is recorded, so the back end reads the canonical name too.
            Pattern::EnumVariant {
                enum_name: written,
                variant,
                variant_span,
                span,
                ..
            } if written != enum_name
                && self.static_call_enum_key(written).as_deref() == Some(info.name.as_str()) =>
            {
                Some(Pattern::EnumVariant {
                    enum_name: enum_name.clone(),
                    variant: variant.clone(),
                    variant_span: *variant_span,
                    span: *span,
                    id: PatternId::fresh(),
                })
            }
            Pattern::EnumVariantTuple {
                enum_name: written,
                variant,
                variant_span,
                span,
                ..
            } if (written.is_empty()
                && bare
                && info.variants.iter().any(|v| v.name == *variant))
                || (written != enum_name
                    && self.static_call_enum_key(written).as_deref()
                        == Some(info.name.as_str())) =>
            {
                Some(Pattern::EnumVariantTuple {
                    enum_name: enum_name.clone(),
                    variant: variant.clone(),
                    variant_span: *variant_span,
                    // The caller fills in the checked payload patterns.
                    fields: Vec::new(),
                    span: *span,
                    id: PatternId::fresh(),
                })
            }
            _ => None,
        }
    }

    /// A match guard is a `bool` condition checked with the arm's pattern
    /// bindings in scope.
    fn check_match_guard(&mut self, guard: &Expr, checked: bool) {
        let part = super::body::FailedCheck::Condition(guard.id());
        if checked {
            self.reuse_check_failure(part);
            return;
        }
        let errors_before = self.error_generation;
        let guard_ty = self.check_expr(guard);
        if guard_ty != Type::Bool
            && !Self::contains_error_type(&guard_ty)
            && self.error_generation == errors_before
        {
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E0203,
                    format!(
                        "match guard must be `bool`, found `{}`",
                        self.diagnostic_type_name(&guard_ty)
                    ),
                )
                .with_label(Label::primary(
                    guard.span(),
                    format!(
                        "expected `bool`, found `{}`",
                        self.diagnostic_type_name(&guard_ty)
                    ),
                ))
                .with_help("use an explicit comparison, e.g. `!= 0`"),
            );
        }
        if self.error_generation != 0 {
            self.record_check_failure(part, self.error_generation != errors_before);
        }
    }

    /// Bind every name of a failed pattern once, poisoned, so body
    /// diagnostics stay local.
    fn bind_invalid_pattern(&mut self, pattern: &Pattern) {
        for (name, span) in pattern.bindings() {
            #[cfg(test)]
            INVALID_PATTERN_BINDINGS.with(|count| count.set(count.get() + 1));
            self.define_var(
                name.to_owned(),
                VarInfo {
                    ty: Self::error_type(),
                    mutable: false,
                    is_param: false,
                    declaration_span: span,
                },
            );
        }
    }

    /// Bring a checked pattern's names into the current scope with their
    /// types, poisoned when the pattern is invalid.
    fn bind_checked_pattern(&mut self, bindings: Vec<PatternBinding<'_>>, invalid: bool) {
        for binding in bindings {
            let ty = if invalid {
                Self::error_type()
            } else {
                binding.ty
            };
            self.define_var(
                binding.name.to_owned(),
                VarInfo {
                    ty,
                    mutable: false,
                    is_param: false,
                    declaration_span: binding.span,
                },
            );
        }
    }

    /// Run an arm's guard steps in order: `if` conditions must be `bool`;
    /// each `let P = e` link checks `e` with the names bound so far, then
    /// binds `P`'s names for the steps after it and the arm body.
    fn check_match_guards(&mut self, guards: &[Guard], checked: bool) {
        for guard in guards {
            match guard {
                Guard::If(condition) => {
                    self.check_match_guard(condition, checked);
                }
                Guard::Let(step) => {
                    let ty = if checked {
                        self.reuse_checked_type(step.scrutinee.id())
                    } else {
                        self.check_expr(&step.scrutinee)
                    };
                    let errors_before = self.error_generation;
                    let bindings = if Self::contains_error_type(&ty) {
                        self.bind_invalid_pattern(&step.pattern);
                        continue;
                    } else {
                        self.check_pattern(Some(&step.scrutinee), &step.pattern, &ty)
                    };
                    let invalid = self.error_generation != errors_before;
                    self.bind_checked_pattern(bindings, invalid);
                }
            }
        }
    }

    pub(super) fn check_match_expr(
        &mut self,
        m: Expr<&MatchExpr>,
        expected: Option<&Type>,
        checked: bool,
    ) -> Type {
        // A successful independent match of the exact contextual type has
        // already checked its patterns, scopes, values, and coverage.
        if checked
            && let Some(expected) = expected
            && self.checked_as(m.id, expected)
        {
            return expected.clone();
        }
        let partial_enum_context =
            expected.is_some_and(crate::semantic::generic_inference::has_enum_hole);
        let errors_before_match = self.error_generation;
        let scrutinee_ty = if checked {
            self.reuse_checked_type(m.scrutinee.id())
        } else {
            self.check_expr(&m.scrutinee)
        };
        if Self::contains_error_type(&scrutinee_ty) {
            return self.check_match_arms_without_scrutinee(m.kind, expected, checked);
        }

        if m.arms.is_empty() {
            self.push_error(
                ErrorCode::E1202,
                "match expression has no arms",
                m.span,
                "no arms in match",
            );
            return Type::Void;
        }

        let mut result_type: Option<Type> = None;
        let mut pending_array_arms = Vec::new();
        self.mark_contextual_array_values(&m.arms);
        let mut invalid_patterns = false;

        for (index, arm) in m.arms.iter().enumerate() {
            let errors_before_pattern = self.error_generation;
            let bindings = self.check_pattern(Some(&m.scrutinee), &arm.pattern, &scrutinee_ty);
            let invalid_pattern = self.error_generation != errors_before_pattern;
            invalid_patterns |= invalid_pattern;

            // Check invalid arms too, but their bindings cannot constrain types.
            self.symbols.push_scope();
            self.bind_checked_pattern(bindings, invalid_pattern);
            self.check_match_guards(&arm.guard, checked);
            let errors_before_body = self.error_generation;
            let arm_ty = self.check_match_body(
                &arm.body,
                expected.or(result_type
                    .as_ref()
                    .filter(|ty| matches!(ty, Type::Array(_)) && !has_array_placeholder(ty))),
                m.source,
                checked,
            );
            self.symbols.pop_scope();
            if m.source == MatchSource::LetElse && index == 1 && arm_ty != Type::Never {
                self.push_let_else_must_diverge(arm);
            }

            // Invalid bodies already have a diagnostic; do not turn their
            // recovery type (often void) into a misleading arm mismatch.
            // Never arms likewise do not constrain the result type.
            if invalid_pattern
                || self.error_generation != errors_before_body
                || arm_ty == Type::Never
            {
                continue;
            }
            if has_array_placeholder(&arm_ty) {
                pending_array_arms.push(index);
                continue;
            }
            self.merge_match_arm_type(
                arm,
                arm_ty,
                &mut result_type,
                expected,
                partial_enum_context,
            );
        }

        // Reconcile each unresolved arm once, after all sibling constraints.
        for index in pending_array_arms {
            #[cfg(test)]
            super::empty_arrays::RECONCILED_VALUES.with(|count| count.set(count.get() + 1));
            let arm = &m.arms[index];
            if let MatchBody::Expr(expr) = &arm.body {
                let ty = self.expr_types[&expr.id()].clone();
                self.merge_match_arm_type(
                    arm,
                    ty,
                    &mut result_type,
                    expected,
                    partial_enum_context,
                );
            }
        }

        // Reachability and exhaustiveness need every pattern well typed.
        let exhaustive = !invalid_patterns
            && ((checked && self.local.exhaustive_matches.contains(&m.id))
                || self.check_match_coverage(m, &scrutinee_ty));
        self.finish_match_expr(m, exhaustive, result_type, errors_before_match)
    }

    /// The failed scrutinee cannot constrain patterns. Keep checking arm
    /// bodies for independent errors with poisoned payload bindings.
    fn check_match_arms_without_scrutinee(
        &mut self,
        m: &MatchExpr,
        expected: Option<&Type>,
        checked: bool,
    ) -> Type {
        for arm in &m.arms {
            self.symbols.push_scope();
            self.bind_invalid_pattern(&arm.pattern);
            self.check_match_guards(&arm.guard, checked);
            self.check_match_body(&arm.body, expected, m.source, checked);
            self.symbols.pop_scope();
        }
        Self::error_type()
    }

    fn push_let_else_must_diverge(&mut self, arm: &MatchArm) {
        self.push(
            Self::error_at(
                ErrorCode::E1212,
                "the `else` block of `let ... else` must not fall through",
                arm.span,
                "this block can finish normally",
            )
            .with_help("end it with `return`, `break` or `continue`"),
        );
    }

    pub(super) fn unreachable_arm_diagnostic(m: &MatchExpr, arm: &MatchArm) -> Diagnostic {
        let form = match m.source {
            MatchSource::Match | MatchSource::TupleLet => {
                return Diagnostic::new(
                    Severity::Warning,
                    ErrorCode::W1201,
                    "unreachable match arm",
                )
                .with_label(Label::primary(arm.span, "this arm is unreachable"));
            }
            MatchSource::IfLet => "if let",
            MatchSource::WhileLet => "while let",
            MatchSource::LetElse => "let ... else",
        };
        // The unreachable arm is the synthetic `_`:
        // point at the pattern that made it so.
        let diagnostic = Diagnostic::new(
            Severity::Warning,
            ErrorCode::W1201,
            format!("irrefutable `{form}` pattern"),
        )
        .with_label(Label::primary(
            m.arms[0].pattern.span(),
            "this pattern always matches",
        ));
        diagnostic.with_help(match m.source {
            MatchSource::IfLet => "use `let` instead; the `else` branch never runs",
            MatchSource::WhileLet => "the loop only ends through `break` or `return`",
            _ => "use a plain `let`; the `else` block never runs",
        })
    }

    /// Check `pattern` against a value of type `ty`, record its resolution
    /// (the whole tree, keyed by the root pattern's id, only when some node
    /// was reinterpreted) and return the names it binds in source order.
    /// Names bound twice by one pattern are rejected.
    pub(super) fn check_pattern<'p>(
        &mut self,
        scrutinee: Option<&Expr>,
        pattern: &'p Pattern,
        ty: &Type,
    ) -> Vec<PatternBinding<'p>> {
        let mut bindings = Vec::new();
        if let Some(resolved) = self.check_sub_pattern(scrutinee, pattern, ty, &mut bindings) {
            self.pattern_resolutions.insert(pattern.id(), resolved);
        }
        if bindings.len() > 1 {
            let mut seen: HashMap<&str, Span> = HashMap::with_capacity(bindings.len());
            for binding in &bindings {
                if let Some(first) = seen.insert(binding.name, binding.span) {
                    self.push(
                        Self::error_at(
                            ErrorCode::E1210,
                            format!(
                                "`{}` is bound more than once in the same pattern",
                                binding.name
                            ),
                            binding.span,
                            "bound again here",
                        )
                        .with_label(Label::secondary(first, "first bound here"))
                        .with_help("rename one of the bindings, or use `_` for a value you ignore"),
                    );
                }
            }
        }
        bindings
    }

    /// Check one node and its payloads. Returns the node's resolved form when
    /// it or a descendant was reinterpreted (`Some(x)` read as the
    /// scrutinee's `Option::Some`, a bare `None` as the variant), else
    /// `None`, so an unchanged subtree is cloned at most once, by the
    /// nearest rebuilt ancestor. The parser bounds nesting depth, which
    /// bounds this recursion.
    fn check_sub_pattern<'p>(
        &mut self,
        scrutinee: Option<&Expr>,
        source: &'p Pattern,
        ty: &Type,
        out: &mut Vec<PatternBinding<'p>>,
    ) -> Option<Pattern> {
        if Self::contains_error_type(ty) {
            Self::poison_bindings(source, out);
            return None;
        }
        if !self.pattern_type_in_scope(source, ty) {
            // The E0350 is the one root cause: matching a type the file
            // cannot name would only cascade.
            Self::poison_bindings(source, out);
            return None;
        }
        let head = self.normalize_match_pattern(source, ty);
        let node: &Pattern = head.as_ref().unwrap_or(source);
        match node {
            Pattern::EnumVariant {
                enum_name,
                variant,
                variant_span,
                ..
            }
            | Pattern::EnumVariantTuple {
                enum_name,
                variant,
                variant_span,
                ..
            } if !enum_name.is_empty() => {
                self.record_variant_pattern(enum_name, variant, *variant_span);
            }
            Pattern::ClassDowncast {
                class_name, span, ..
            } => {
                self.record_type_use(
                    class_name,
                    &Type::Named(self.canonical_type_name(class_name)),
                    *span,
                );
            }
            _ => {}
        }
        if self.is_option_spelling_pattern(node)
            && builtin_types::unary_arg(ty, B::Option).is_none()
        {
            self.push_option_pattern_mismatch(scrutinee, node, ty);
            Self::poison_bindings(source, out);
            return None;
        }
        match node {
            Pattern::Wildcard(..) => {}
            // Normalization never produces names or downcasts, so these two
            // nodes are the source's own and their names borrow from it.
            Pattern::Binding { .. } => {
                let Pattern::Binding { name, span, .. } = source else {
                    unreachable!("normalized patterns bind no names");
                };
                self.check_binding_pattern(name, *span);
                out.push(PatternBinding {
                    name,
                    ty: ty.clone(),
                    span: *span,
                });
            }
            Pattern::LiteralBool(_, span, _) => self.check_bool_pattern(*span, ty),
            Pattern::LiteralString(_, span, _) => {
                if *ty != Type::String {
                    self.push_pattern_type_mismatch(
                        "string pattern requires String scrutinee".into(),
                        *span,
                    );
                }
            }
            Pattern::LiteralChar(_, span, _) => {
                if *ty != Type::Char {
                    self.push_pattern_type_mismatch(
                        "char pattern requires char scrutinee".into(),
                        *span,
                    );
                }
            }
            Pattern::LiteralInt(value, span, _) => self.check_int_pattern(*value, *span, ty),
            Pattern::EnumVariant {
                enum_name,
                variant,
                span,
                ..
            } => self.check_enum_variant_pattern(enum_name, variant, *span, ty),
            Pattern::EnumVariantTuple {
                enum_name,
                variant,
                span,
                ..
            } if enum_name.is_empty() => {
                self.push_unresolved_bare_variant(variant, *span, ty);
                Self::poison_bindings(source, out);
            }
            Pattern::EnumVariantTuple {
                enum_name,
                variant,
                fields,
                span,
                ..
            } => {
                let written = if matches!(source, Pattern::ClassDowncast { .. }) {
                    fields.len()
                } else {
                    source.fields().len()
                };
                let Some(payload) =
                    self.check_enum_variant_tuple_pattern(enum_name, variant, written, *span, ty)
                else {
                    Self::poison_bindings(source, out);
                    return head;
                };
                if let Pattern::ClassDowncast { binding, span, .. } = source {
                    // `Some(x)` read as a variant: the one payload binds the
                    // downcast spelling's name; its node is already in `head`.
                    // A name that is a fieldless variant of the payload's
                    // enum (`Some(None)`) is that variant, exactly as a bare
                    // `None` is at the top level.
                    let field = Pattern::Binding {
                        name: binding.clone(),
                        span: *span,
                        id: PatternId::fresh(),
                    };
                    if binding != "_"
                        && let Some(variant_node) =
                            self.normalize_match_pattern(&field, &payload[0])
                    {
                        if let Pattern::EnumVariant {
                            enum_name,
                            variant,
                            variant_span,
                            span,
                            ..
                        } = &variant_node
                        {
                            self.record_variant_pattern(enum_name, variant, *variant_span);
                            self.check_enum_variant_pattern(enum_name, variant, *span, &payload[0]);
                        }
                        let mut head = head;
                        if let Some(Pattern::EnumVariantTuple { fields, .. }) = &mut head {
                            fields[0] = variant_node;
                        }
                        return head;
                    }
                    if binding != "_" {
                        out.push(PatternBinding {
                            name: binding,
                            ty: payload[0].clone(),
                            span: *span,
                        });
                    }
                    return head;
                }
                let children: Vec<Option<Pattern>> = source
                    .fields()
                    .iter()
                    .zip(&payload)
                    .map(|(field, field_ty)| self.check_sub_pattern(None, field, field_ty, out))
                    .collect();
                if head.is_none() && children.iter().all(Option::is_none) {
                    return None;
                }
                let mut rebuilt = head.unwrap_or_else(|| source.without_fields());
                if let Pattern::EnumVariantTuple { fields, .. } = &mut rebuilt {
                    *fields = source
                        .fields()
                        .iter()
                        .zip(children)
                        .map(|(field, child)| child.unwrap_or_else(|| field.clone()))
                        .collect();
                }
                return Some(rebuilt);
            }
            Pattern::ClassDowncast { .. } => {
                let Pattern::ClassDowncast {
                    class_name,
                    binding,
                    span,
                    ..
                } = source
                else {
                    unreachable!("normalized patterns bind no names");
                };
                if self.push_misused_variant_downcast(class_name, *span, ty) {
                    Self::poison_bindings(source, out);
                    return None;
                }
                self.check_class_downcast_pattern(class_name, *span, ty);
                if binding != "_" {
                    out.push(PatternBinding {
                        name: binding,
                        ty: Type::Named(class_name.clone()),
                        span: *span,
                    });
                }
            }
        }
        head
    }

    /// Whether the type a qualified pattern names is in this file's import
    /// scope (E0350 otherwise), recording the written enum spelling.
    fn pattern_type_in_scope(&mut self, source: &Pattern, ty: &Type) -> bool {
        match source {
            Pattern::EnumVariant {
                enum_name,
                variant,
                span,
                ..
            }
            | Pattern::EnumVariantTuple {
                enum_name,
                variant,
                span,
                ..
            } if !enum_name.is_empty() => {
                // `module::Class(c)` names no enum; its module must still be
                // in scope before anything else is said about it.
                let named =
                    if self.symbols.lookup_enum(enum_name).is_none() && !enum_name.contains("::") {
                        self.check_source_type_name(&format!("{enum_name}::{variant}"), *span)
                    } else {
                        self.check_source_type_name(enum_name, *span)
                    };
                if named {
                    // Preserve the source alias before normalization canonicalizes it.
                    self.record_type_use(enum_name, ty, *span);
                }
                named
            }
            Pattern::ClassDowncast {
                class_name, span, ..
            } => self.check_source_type_name(class_name, *span),
            _ => true,
        }
    }

    /// Every name under a pattern that cannot be typed, bound as the error
    /// type so later uses stay quiet.
    fn poison_bindings<'p>(source: &'p Pattern, out: &mut Vec<PatternBinding<'p>>) {
        out.extend(source.bindings().into_iter().map(|(name, span)| {
            #[cfg(test)]
            INVALID_PATTERN_BINDINGS.with(|count| count.set(count.get() + 1));
            PatternBinding {
                name,
                ty: Self::error_type(),
                span,
            }
        }));
    }

    /// A bare `V(..)` with several or nested payloads that the scrutinee
    /// type does not name: say whether the variant exists but must be
    /// qualified here, is missing from the enum, or has no enum to come from.
    fn push_unresolved_bare_variant(&mut self, variant: &str, span: Span, ty: &Type) {
        let enum_name = match ty {
            Type::Named(name) | Type::Generic(name, _) => {
                self.symbols.lookup_enum(name).map(|info| info.name.clone())
            }
            _ => None,
        };
        let diagnostic = match enum_name {
            Some(enum_name)
                if self
                    .symbols
                    .lookup_enum(&enum_name)
                    .is_some_and(|info| info.variants.iter().any(|v| v.name == variant)) =>
            {
                Self::bare_variant_not_nameable(&enum_name, variant, span)
            }
            Some(enum_name) => Self::error_at(
                ErrorCode::E1208,
                format!("no variant `{variant}` in enum `{enum_name}`"),
                span,
                "unknown enum variant",
            ),
            None => Self::error_at(
                ErrorCode::E1205,
                format!(
                    "variant pattern `{variant}(..)` cannot match a value of type `{}`",
                    self.diagnostic_type_name(ty)
                ),
                span,
                "no enum decides this variant",
            )
            .with_help("a variant name without its enum needs an enum-typed value; write `Enum::Variant(..)`"),
        };
        self.push(diagnostic);
    }

    fn bare_variant_not_nameable(enum_name: &str, variant: &str, span: Span) -> Diagnostic {
        Self::error_at(
            ErrorCode::E1211,
            format!("variant `{variant}` of `{enum_name}` cannot be named without its enum here"),
            span,
            "ambiguous bare variant",
        )
        .with_help(format!(
            "write `{enum_name}::{variant}`, or import `{enum_name}` by name"
        ))
    }

    /// `V(x)` on an enum value whose variant `V` is not readable as the
    /// payload pattern it spells: the enum is not bare-nameable here, or `V`
    /// carries no payload. Returns whether it reported.
    fn push_misused_variant_downcast(&mut self, name: &str, span: Span, ty: &Type) -> bool {
        let (Type::Named(enum_name) | Type::Generic(enum_name, _)) = ty else {
            return false;
        };
        let Some(info) = self.symbols.lookup_enum(enum_name) else {
            return false;
        };
        let Some(variant) = info.variants.iter().find(|v| v.name == name) else {
            return false;
        };
        let diagnostic = if !self.enum_nameable_bare(&info.name) {
            Self::bare_variant_not_nameable(&info.name, name, span)
        } else {
            debug_assert!(variant.payload_types.is_empty());
            Self::error_at(
                ErrorCode::E1209,
                format!(
                    "variant `{}::{name}` has no payload; remove `(..)`",
                    info.name
                ),
                span,
                "fieldless variant used with payload pattern",
            )
        };
        self.push(diagnostic);
        true
    }

    fn check_bool_pattern(&mut self, span: Span, scrutinee_ty: &Type) {
        if *scrutinee_ty != Type::Bool {
            self.push_pattern_type_mismatch(
                format!(
                    "bool pattern cannot match scrutinee of type `{}`",
                    self.diagnostic_type_name(scrutinee_ty)
                ),
                span,
            );
        }
    }

    fn check_int_pattern(&mut self, value: i128, span: Span, scrutinee_ty: &Type) {
        if let Some(layout) = scrutinee_ty.integer_layout() {
            if !layout.contains(value) {
                self.push_pattern_type_mismatch("integer pattern out of range".to_string(), span);
            }
        } else {
            self.push_pattern_type_mismatch(
                format!(
                    "integer pattern cannot match scrutinee of type `{}`",
                    self.diagnostic_type_name(scrutinee_ty)
                ),
                span,
            );
        }
    }

    /// Resolve real enum variants and classes before diagnosing the common
    /// Option spelling on a non-Option value. Do not steal user variants.
    fn is_option_spelling_pattern(&self, pattern: &Pattern) -> bool {
        match pattern {
            Pattern::ClassDowncast { class_name, .. } => {
                class_name == "Some" && self.symbols.lookup_class(class_name).is_none()
            }
            Pattern::EnumVariant {
                enum_name, variant, ..
            }
            | Pattern::EnumVariantTuple {
                enum_name, variant, ..
            } => {
                (B::from_name(enum_name) == Some(B::Option) || enum_name.is_empty())
                    && matches!(variant.as_str(), "Some" | "None")
            }
            _ => false,
        }
    }

    fn push_option_pattern_mismatch(
        &mut self,
        scrutinee: Option<&Expr>,
        pattern: &Pattern,
        scrutinee_ty: &Type,
    ) {
        let mut diagnostic = Diagnostic::new(
            Severity::Error,
            ErrorCode::E1205,
            format!(
                "pattern type mismatch: expected `Option`, found `{}`",
                self.diagnostic_type_name(scrutinee_ty)
            ),
        )
        .with_label(Label::primary(
            pattern.span(),
            "expected an Option scrutinee",
        ));
        if let Some(Expr {
            kind: ExprKind::MethodCall { data: _call },

            id: _call_id,
            ..
        }) = scrutinee
            && self.builtin_calls.candidate(&_call_id.to_owned()) == Some(&Intrinsic::ChannelRecv)
        {
            diagnostic = diagnostic
                .with_help("Channel::recv() returns T; use `recv_opt()` to receive an Option<T>");
        }
        self.push(diagnostic);
    }

    /// Patterns do not compare against constants: the name would silently
    /// bind a new variable instead.
    fn check_binding_pattern(&mut self, name: &str, span: Span) {
        if self.symbols.lookup_var(name).is_none()
            && let Some(info) = self.symbols.lookup_func(name)
            && info.constant.is_some()
        {
            self.push(
                Self::error_at(
                    ErrorCode::E1205,
                    format!("constant `{name}` cannot be used as a match pattern"),
                    span,
                    "would bind a new variable",
                )
                .with_label(Label::secondary(
                    info.declaration_span,
                    "constant declared here",
                ))
                .with_help("write the literal value, or compare with `if`"),
            );
        }
    }

    fn check_enum_variant_pattern(
        &mut self,
        enum_name: &str,
        variant: &str,
        span: Span,
        scrutinee_ty: &Type,
    ) {
        // Generic enum variant patterns: the scrutinee may be
        // Generic(enum_name, type_args) rather than Named(enum_name).
        let is_builtin_match = matches!(scrutinee_ty,
            Type::Generic(n, _) if n == enum_name
        );
        // Verify enum_name matches scrutinee type
        if !is_builtin_match {
            match scrutinee_ty {
                Type::Named(sname) if sname == enum_name => {}
                _ if self.push_qualified_class_pattern(enum_name, variant, "", span) => return,
                _ => {
                    let (pattern, found, note) =
                        self.enum_pattern_mismatch_names(enum_name, scrutinee_ty);
                    self.push_pattern_type_mismatch(
                        format!(
                            "enum pattern `{pattern}::{variant}` cannot match scrutinee of type `{found}`{note}"
                        ),
                        span,
                    );
                    // A pattern enum that does not resolve has no variants to
                    // check; the mismatch already names it as the cause.
                    if self.symbols.lookup_enum(enum_name).is_none() {
                        return;
                    }
                }
            }
            // Verify variant exists
            let variant_valid = self
                .symbols
                .lookup_enum(enum_name)
                .and_then(|e| e.variants.iter().find(|v| v.name == *variant))
                .is_some();
            if !variant_valid {
                self.push_unknown_variant_pattern(enum_name, variant, span);
            }
        }
    }

    fn check_enum_variant_tuple_pattern(
        &mut self,
        enum_name: &str,
        variant: &str,
        binding_count: usize,
        span: Span,
        scrutinee_ty: &Type,
    ) -> Option<Vec<Type>> {
        // Generic enum variant: resolve concrete payload types from scrutinee.
        let builtin_payload: Option<Vec<Type>> =
            self.resolve_generic_variant_payload(enum_name, variant, scrutinee_ty);

        if let Some(pts) = builtin_payload {
            // Built-in generic variant — validate binding count
            if binding_count != pts.len() {
                self.push_variant_binding_count(enum_name, variant, pts.len(), binding_count, span);
                return None;
            }
            Some(pts)
        } else {
            // User-defined enum variant
            match scrutinee_ty {
                Type::Named(sname) if sname == enum_name => {}
                _ if self.push_qualified_class_pattern(enum_name, variant, "(..)", span) => {
                    return None;
                }
                _ => {
                    let (pattern, found, note) =
                        self.enum_pattern_mismatch_names(enum_name, scrutinee_ty);
                    self.push_pattern_type_mismatch(
                        format!(
                            "enum pattern `{pattern}::{variant}(..)` cannot match scrutinee of type `{found}`{note}"
                        ),
                        span,
                    );
                    self.symbols.lookup_enum(enum_name)?;
                }
            }
            let payload_types = self
                .symbols
                .lookup_enum(enum_name)
                .and_then(|e| e.variants.iter().find(|v| v.name == *variant))
                .map(|v| v.payload_types.clone());
            match payload_types {
                None => {
                    self.push_unknown_variant_pattern(enum_name, variant, span);
                }
                Some(ref pts) => {
                    if pts.is_empty() {
                        self.push_error(
                            ErrorCode::E1209,
                            format!(
                                "variant `{}::{}` has no payload; remove `(..)`",
                                enum_name, variant
                            ),
                            span,
                            "fieldless variant used with payload pattern",
                        );
                    } else if binding_count != pts.len() {
                        self.push_variant_binding_count(
                            enum_name,
                            variant,
                            pts.len(),
                            binding_count,
                            span,
                        );
                    }
                }
            }
            // The scrutinee does not have this enum's type: always reported.
            None
        }
    }

    fn check_class_downcast_pattern(&mut self, class_name: &str, span: Span, scrutinee_ty: &Type) {
        // `Dog(d)` downcasts an interface scrutinee to a concrete
        // class. The scrutinee must be an interface, and the class
        // must implement it (else the arm can never match).
        // Class patterns do not contribute to exhaustiveness, so a
        // wildcard arm is still required.
        let scrut_is_interface = matches!(scrutinee_ty,
            Type::Named(n) | Type::Generic(n, _)
                if self.symbols.lookup_interface(n).is_some());
        if !scrut_is_interface {
            self.push(
                Self::error_at(
                    ErrorCode::E1205,
                    format!(
                        "class pattern `{}(..)` requires an interface scrutinee, found `{}`",
                        class_name,
                        self.diagnostic_type_name(scrutinee_ty)
                    ),
                    span,
                    "scrutinee is not an interface",
                )
                .with_help("match on a value of interface type to downcast to a class"),
            );
        } else if self.symbols.lookup_class(class_name).is_none() {
            self.push_error(
                ErrorCode::E0350,
                format!("cannot find class `{class_name}`"),
                span,
                "unknown class in pattern",
            );
        } else if !self.class_implements_interface(class_name, scrutinee_ty) {
            self.push_error(
                ErrorCode::E0415,
                format!(
                    "class `{}` does not implement `{}`, so this pattern can never match",
                    class_name,
                    self.diagnostic_type_name(scrutinee_ty)
                ),
                span,
                "unrelated class",
            );
        }
    }

    /// `module::Class(c)` is not an enum pattern: a class pattern names its
    /// class bare. Say so instead of reporting `module` as a missing enum.
    fn push_qualified_class_pattern(
        &mut self,
        module: &str,
        class: &str,
        payload: &str,
        span: Span,
    ) -> bool {
        if self.symbols.lookup_enum(module).is_some()
            || self.symbols.lookup_module(module).is_none()
            || self
                .symbols
                .lookup_class(&format!("{module}::{class}"))
                .is_none()
        {
            return false;
        }
        self.push(
            Diagnostic::new(
                Severity::Error,
                ErrorCode::E1205,
                format!("class pattern `{module}::{class}{payload}` cannot be module-qualified"),
            )
            .with_label(Label::primary(span, "module-qualified class pattern"))
            .with_help(format!(
                "import the class (`import {module}::{class};`) and match `{class}{payload}`"
            )),
        );
        true
    }

    /// Display names for an enum pattern and a scrutinee of another type,
    /// plus a clause telling them apart when both print alike (an alias and
    /// the type it shadows, or two modules' enums with one spelling), so the
    /// message never seems to contrast a type with itself.
    pub(super) fn enum_pattern_mismatch_names(
        &self,
        enum_name: &str,
        scrutinee_ty: &Type,
    ) -> (String, String, String) {
        let pattern_ty = Type::Named(enum_name.to_string());
        let pattern = self.diagnostic_type_name(&pattern_ty);
        let found = self.diagnostic_type_name(scrutinee_ty);
        // Compare the spellings the user will read: rendering drops internal
        // namespaces such as `$local::`.
        let no_packages = std::collections::HashMap::new();
        let rendered = |name: &str| {
            crate::diagnostics::diagnostic::source_names(name.to_string(), &no_packages)
        };
        if rendered(&pattern) != rendered(&found) {
            return (pattern, found, String::new());
        }
        let identity = |ty: &Type| match ty {
            Type::Named(name) | Type::Generic(name, _) => match self.symbols.lookup_enum(name) {
                Some(info) => format!("enum `{}`", info.name),
                None => format!("`{name}`, which does not resolve to an enum in this file"),
            },
            other => format!("`{}`", self.diagnostic_type_name(other)),
        };
        let note = format!(
            ": they are different types with the same name (the pattern names {}, the scrutinee is {})",
            identity(&pattern_ty),
            identity(scrutinee_ty)
        );
        (pattern, found, note)
    }

    fn push_pattern_type_mismatch(&mut self, message: String, span: Span) {
        self.push_error(ErrorCode::E1205, message, span, "pattern type mismatch");
    }

    fn push_unknown_variant_pattern(&mut self, enum_name: &str, variant: &str, span: Span) {
        self.push_error(
            ErrorCode::E1208,
            format!("no variant `{}` in enum `{}`", variant, enum_name),
            span,
            "unknown enum variant",
        );
    }

    fn push_variant_binding_count(
        &mut self,
        enum_name: &str,
        variant: &str,
        expected: usize,
        found: usize,
        span: Span,
    ) {
        self.push_error(
            ErrorCode::E1209,
            format!("variant `{enum_name}::{variant}` expects {expected} field(s), found {found}"),
            span,
            "wrong number of bindings",
        );
    }

    /// Fold one valid arm's type into the match result type.
    fn merge_match_arm_type(
        &mut self,
        arm: &MatchArm,
        arm_ty: Type,
        result_type: &mut Option<Type>,
        expected: Option<&Type>,
        partial_enum_context: bool,
    ) {
        // Each arm contributes constraints, including complementary
        // Result<T, void> and Result<void, E> constructors.
        let arm_ty = if let Some(merged) = result_type.as_ref().and_then(|existing| {
            if partial_enum_context {
                crate::semantic::generic_inference::merge_enum_holes(existing, &arm_ty)
            } else {
                self.merge_inferred_enum_types(existing, &arm_ty)
            }
        }) {
            *result_type = Some(merged.clone());
            merged
        } else {
            arm_ty
        };

        // An empty array arm contributes no element constraint, in either
        // arm order. Keep the concrete sibling type for the whole match.
        if let Some(existing) = &*result_type
            && array_placeholder_matches(existing, &arm_ty)
        {
            *result_type = Some(arm_ty.clone());
        }
        if result_type
            .as_ref()
            .is_some_and(|existing| array_placeholder_matches(&arm_ty, existing))
        {
            return;
        }
        match &*result_type {
            None => *result_type = Some(arm_ty),
            // Same type, or a subtype of the arms so far: no change.
            Some(existing)
                if existing == &arm_ty
                    || (!partial_enum_context && self.types_compatible(existing, &arm_ty)) => {}
            Some(existing) => {
                if !partial_enum_context
                    && let Some(unified) = self.unify_to_expected(expected, existing, &arm_ty)
                {
                    // Distinct arm types the destination accepts, e.g. two
                    // classes implementing the returned interface.
                    *result_type = Some(unified);
                } else if !partial_enum_context && self.types_compatible(&arm_ty, existing) {
                    // A later arm of a supertype widens the result, as a
                    // ternary's branches do.
                    *result_type = Some(arm_ty);
                } else {
                    let help = self.common_supertype_help(existing, &arm_ty);
                    self.push(
                        Self::error_at(
                            ErrorCode::E1201,
                            format!(
                                "match arms have incompatible types: `{}` and `{}`",
                                self.diagnostic_type_name(existing),
                                self.diagnostic_type_name(&arm_ty)
                            ),
                            arm.span,
                            format!("found `{}`", self.diagnostic_type_name(&arm_ty)),
                        )
                        .with_help(help),
                    );
                }
            }
        }
    }

    fn finish_match_expr(
        &mut self,
        m: Expr<&MatchExpr>,
        exhaustive: bool,
        result_type: Option<Type>,
        errors_before_match: usize,
    ) -> Type {
        // A surviving arm cannot supply the missing constraints of an invalid
        // sibling (e.g. Err alone leaves Result's success payload unresolved).
        // All arms have been checked, so independent diagnostics are retained.
        if self.error_generation != errors_before_match {
            return Self::error_type();
        }
        // Every value reaches an arm whose pattern and guards accept it.
        if exhaustive {
            self.local.exhaustive_matches.insert(m.id);
        }
        // With no errors, a nonempty exhaustive match with no surviving
        // value arms consists entirely of diverging arms. Preserve Never
        // when the match flows into a return value (including a callable tail).
        let result = result_type.unwrap_or(if exhaustive { Type::Never } else { Type::Void });
        if matches!(&result, Type::Array(element) if has_array_placeholder(element))
            && !self.local.contextual_array_values.contains(&m.id)
        {
            self.push(Self::error_at(
                ErrorCode::E1801,
                "cannot infer nested array element type; annotate the containing array",
                m.span,
                "no match arm supplies a concrete element type",
            ));
            return Self::error_type();
        }
        self.resolve_empty_array_values(&m.arms, &result);
        self.resolve_generic_values(
            m.arms.iter().filter_map(|arm| match &arm.body {
                MatchBody::Expr(expr) => Some(expr.as_ref()),
                _ => None,
            }),
            &result,
        );
        if m.block_arm_tail && !matches!(result, Type::Void | Type::Never) {
            self.push(
                Self::error_at(
                    ErrorCode::E0101,
                    "block arms cannot yield a value",
                    m.span,
                    "value in a block arm",
                )
                .with_help("move the block arm logic into a helper function and call it as an expression arm; add `;` if this is only a statement"),
            );
        }
        result
    }

    /// Complete inferred enum constructors after sibling arms supplied the
    /// missing type arguments. Reuse checked payloads; never recheck an arm.
    pub(super) fn resolve_generic_values<'a>(
        &mut self,
        values: impl IntoIterator<Item = &'a Expr>,
        expected: &'a Type,
    ) {
        if !matches!(expected, Type::Generic(..)) {
            return;
        }
        let mut pending: Vec<(&Expr, &Type)> =
            values.into_iter().map(|expr| (expr, expected)).collect();
        while let Some((expr, expected)) = pending.pop() {
            #[cfg(test)]
            GENERIC_VALUE_VISITS.with(|count| count.set(count.get() + 1));
            let Some(actual) = self.expr_types.get(&expr.id()) else {
                continue;
            };
            if actual == expected || !self.generic_partially_matches(expected, actual) {
                continue;
            }
            match expr {
                Expr {
                    kind: ExprKind::Call { .. },
                    ..
                } if self.enum_variant_resolutions.contains_key(&expr.id()) => {}
                Expr {
                    kind: ExprKind::StaticCall { data: call },
                    ..
                } if call.type_args.is_empty()
                    && self.static_call_enum_key(&call.class).is_some() => {}
                Expr {
                    kind: ExprKind::Match { data: m },
                    ..
                } => pending.extend(m.arms.iter().filter_map(|arm| match &arm.body {
                    MatchBody::Expr(expr) => Some((expr.as_ref(), expected)),
                    _ => None,
                })),
                Expr {
                    kind: ExprKind::Ternary { data: t },
                    ..
                } => {
                    pending.push((&t.then_expr, expected));
                    pending.push((&t.else_expr, expected));
                }
                _ => continue,
            }
            self.expr_types.insert(expr.id(), expected.clone());
        }
    }

    pub(super) fn check_match_body(
        &mut self,
        body: &MatchBody,
        expected: Option<&Type>,
        source: MatchSource,
        checked: bool,
    ) -> Type {
        match body {
            MatchBody::Expr(expr) => {
                // An arm VALUE is checked against the type the whole `match`
                // flows into, so `return match x { Some(v) => Result::Ok(v),
                // None => Result::Err("none") }` types both arms as the
                // function's `Result<i64, String>` instead of leaving the first
                // one an `Ok` with no error type. This is what
                // a ternary in the same position already does.
                match expected {
                    Some(expected) => self.check_argument_expecting(expr, expected, checked),
                    None if checked => self.reuse_checked_type(expr.id()),
                    None => self.check_branch_value(expr),
                }
            }
            MatchBody::Block(block) => {
                // A tuple-let tail has a binding scope but no new source-level
                // recovery boundary. Real arm blocks still add lexical depth.
                let part = super::body::FailedCheck::ArmBlock(block.id);
                if checked {
                    self.reuse_check_failure(part);
                } else {
                    let before = self.error_generation;
                    self.check_block_scope(block, source != MatchSource::TupleLet);
                    if self.error_generation != 0 {
                        self.record_check_failure(part, self.error_generation != before);
                    }
                }
                // An arm that always leaves — by `return`, or by `break` /
                // `continue` of an enclosing loop — diverges:
                // type it `Never` so it unifies with value arms
                // (`Ok(v) => v, Err(_) => { continue; }`) and with
                // statement-position matches.
                if crate::semantic::type_checker::analysis::cached_arm_leaves(
                    block,
                    &mut self.arm_leaves,
                ) {
                    Type::Never
                } else {
                    Type::Void
                }
            }
        }
    }
}

/// One value a lambda takes from its enclosing function.
///
/// The name is the enclosing function's spelling, which is also the name the
/// lifted body binds the environment slot under, so the body's own references
/// resolve to it without renaming.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LambdaCapture {
    /// This lambda or a nested lambda assigns to the outer binding.
    #[serde(default)]
    pub mutable: bool,
    pub name: String,
    pub ty: Type,
    /// Where it was declared, for the diagnostic that points at it.
    pub declaration_span: Span,
}

/// Symbolic captures, resolved to types when that lambda is checked. The
/// insertion order is the environment's first-mention layout order.
#[derive(Default)]
pub(super) struct CaptureSyntax {
    names: indexmap::IndexMap<String, bool>,
    /// Only this lambda's own writes; descendants propagate the boolean above.
    writes: Vec<(String, Span)>,
}

/// Walk a nested lambda tree once. A use is propagated towards its binding
/// only until it reaches an already recorded capture. Each read/write fact
/// crosses each environment edge at most once: O(AST + capture output), with
/// indexed lexical lookup independent of nesting depth.
struct CaptureScan<'a> {
    checker: &'a TypeChecker,
    scopes: crate::semantic::scopes::Scopes<usize>,
    active: Vec<(ExprId, CaptureSyntax)>,
    finished: IdMap<ExprId, CaptureSyntax>,
}

impl<'a> CaptureScan<'a> {
    fn new(checker: &'a TypeChecker) -> Self {
        Self {
            checker,
            scopes: crate::semantic::scopes::Scopes::with_frame([]),
            active: Vec::new(),
            finished: Default::default(),
        }
    }

    fn note_use(&mut self, name: &str, write: Option<Span>) {
        let name = if name == "super"
            && self.scopes.get("super").is_none()
            && self.checker.symbols.lookup_var("super").is_none()
        {
            "self"
        } else {
            name
        };
        let owner = match self.scopes.get(name).copied() {
            Some(depth) => depth,
            None if self.checker.symbols.lookup_var(name).is_some() => 0,
            None => return, // a named function, class or constant
        };
        if owner == self.active.len() {
            return;
        }
        for (_, captures) in self.active[owner..].iter_mut().rev() {
            #[cfg(test)]
            CAPTURE_SCAN_STEPS.with(|steps| steps.set(steps.get() + 1));
            if let Some(written) = captures.names.get_mut(name) {
                if write.is_none() || *written {
                    break;
                }
                *written = true;
            } else {
                captures.names.insert(name.to_owned(), write.is_some());
            }
        }
        if let Some(span) = write {
            self.active
                .last_mut()
                .expect("active lambda")
                .1
                .writes
                .push((name.into(), span));
        }
    }

    fn finish_lambda(&mut self) {
        let (id, captures) = self.active.pop().expect("active lambda");
        self.finished.insert(id, captures);
    }

    fn walk(&mut self, root: AstEvent<'_>) {
        for event in AstWalk::new(root) {
            #[cfg(test)]
            CAPTURE_SCAN_STEPS.with(|steps| steps.set(steps.get() + 1));
            match event {
                AstEvent::Lambda(lambda) => self.active.push((lambda.id, CaptureSyntax::default())),
                AstEvent::EnterScope => self.scopes.push(),
                AstEvent::ExitScope => self.scopes.pop(),
                AstEvent::Bind(name) => self.scopes.insert(name.into(), self.active.len()),
                AstEvent::Expr(Expr {
                    kind: ExprKind::Var { name },
                    ..
                }) => self.note_use(name, None),
                AstEvent::Expr(Expr {
                    kind: ExprKind::Call { data: call },
                    ..
                }) => self.note_use(&call.callee, None),
                AstEvent::ExitStmt(Stmt::Assign(assign)) => {
                    self.note_use(&assign.name, Some(assign.span))
                }
                AstEvent::ExitExpr(Expr {
                    kind: ExprKind::Lambda { .. },
                    ..
                }) => self.finish_lambda(),
                _ => {}
            }
        }
        // The root Lambda event has no enclosing Expr exit event.
        self.finish_lambda();
    }
}

#[cfg(test)]
thread_local! {
    static CAPTURE_SCAN_STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
thread_local! {
    static GENERIC_VALUE_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static EMPTY_ARRAY_REFINEMENTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn array_placeholder_matches(mut actual: &Type, mut expected: &Type) -> bool {
    while let (Type::Array(a), Type::Array(b)) = (actual, expected) {
        if **a == Type::Void && **b != Type::Void {
            return true;
        }
        actual = a;
        expected = b;
    }
    false
}

pub(super) fn has_array_placeholder(mut ty: &Type) -> bool {
    while let Type::Array(element) = ty {
        if **element == Type::Void {
            return true;
        }
        ty = element;
    }
    false
}

#[cfg(test)]
mod lambda_capture_tests {
    //! What a lambda takes from its enclosing function, and what that makes it.
    //!
    //! These regression tests were first written when a capture was an error
    //! (it used to silently read 0). Closure conversion gave lambdas a real
    //! environment, so the same 30 shapes now pin the OPPOSITE answer: the
    //! capture is accepted, recorded in slot order, and turns the lambda into a
    //! `closure` value. The scan itself is the same code, so a container the
    //! shared walk misses is still a silent wrong answer —
    //! now a capture the environment never carries rather than a missed error.
    //!
    //! 1 read capture, 2 param use, 3 own `let`, 4 shadowing param, 5 block-
    //! scoped `let`, 6 sibling-scope leak, 7 nested `if`, 8 loop body, 9 match
    //! arm, 10 match binding, 11 `for` variable, 12 nested-lambda inner param,
    //! 13 nested lambda captures the outer lambda's param, 14 free fn call,
    //! 15 call argument, 16 ternary, 17 block body, 18 enclosing param,
    //! 19 index expression, 20 range bound, 21 `defer` body, 22 `new`
    //! argument, 23 array-literal element, 24 index-assignment target,
    //! 25 `for` iterable, 26 `while` condition, 27 a `let` initializer is not
    //! excused by its own binding, 28 match payload binding.
    //!
    //! Then the rules the environment brought with it:
    //! 29 `self` is a reference capture, 30 immutable capture writes are E1009, 31 `let mut`
    //! permits sharing, 32 the write is reported once, 33 a capturing lambda
    //! is not a `fn` value (E1011), 34 but is a `closure` one, 35 a
    //! non-capturing lambda stays a `fn` value, 36 calling a captured function
    //! value captures it, 37 repeated mentions share one slot, 38 slots follow
    //! first-mention order, 39 a field write THROUGH a capture is not a write
    //! to it, 40 a capture two frames up rides both environments.
    use crate::diagnostics::Diagnostic;
    use crate::parser::ast::Item;
    use crate::parser::iter::{AstEvent, AstWalk};

    #[test]
    fn deep_capture_scan_uses_a_one_megabyte_stack() {
        use super::*;
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(|| {
                let mut checker = TypeChecker::new();
                let span = Span::new(0, 0, 1, 1);
                checker.symbols.push_scope();
                checker.symbols.define_var(
                    "outer".into(),
                    crate::semantic::symbols::VarInfo {
                        ty: Type::I64,
                        mutable: false,
                        is_param: false,
                        declaration_span: span,
                    },
                );
                let mut expr = Expr {
                    kind: ExprKind::Var {
                        name: "outer".into(),
                    },
                    span,
                    id: ExprId::fresh(),
                };
                for _ in 0..50_000 {
                    expr = Expr {
                        kind: ExprKind::TryPropagate {
                            expr: Box::new(expr),
                        },
                        span,
                        id: ExprId::fresh(),
                    };
                }
                let lambda = Expr {
                    id: ExprId::fresh(),
                    span,
                    kind: LambdaExpr {
                        params: Vec::new(),
                        return_type: None,
                        body: LambdaBody::Expr(Box::new(expr)),
                    },
                };
                let mut scan = CaptureScan::new(&checker);
                scan.walk(AstEvent::Lambda(lambda.with_kind(&lambda.kind)));
                let captured = &scan.finished[&lambda.id];
                assert_eq!(
                    captured
                        .names
                        .keys()
                        .map(String::as_str)
                        .collect::<Vec<_>>(),
                    ["outer"]
                );
                assert!(captured.writes.is_empty());
                assert_eq!(scan.scopes.len(), 1);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn nested_capture_scan_is_linear_in_syntax_and_environment_slots() {
        use super::CAPTURE_SCAN_STEPS;
        for depth in [16, 32, 64, 128] {
            let source = format!(
                "fn main() {{ let x = 1; {}{} }}",
                "let f = || { ".repeat(depth),
                "return x + x; }; ".repeat(depth),
            );
            CAPTURE_SCAN_STEPS.with(|steps| steps.set(0));
            let (errors, captures) = scan(&source);
            assert!(errors.is_empty(), "{errors:?}");
            assert_eq!(captures.len(), depth);
            assert!(captures.iter().all(|names| names == &["x"]));
            let steps = CAPTURE_SCAN_STEPS.with(|steps| steps.get());
            assert!((depth..=32 * depth).contains(&steps), "{depth}: {steps}");
            eprintln!(
                "capture syntax: depth={depth}, slots={}, steps={steps}",
                captures.len()
            );
        }
    }

    #[test]
    fn nested_capture_writes_report_each_assignment_once() {
        let errors = check(
            "fn main() { let n = 0; let outer = || { let inner = || { n = 1; n = 2; }; inner(); }; outer(); }",
        );
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(
            errors
                .iter()
                .all(|error| error.code == crate::diagnostics::ErrorCode::E1009),
            "{errors:?}"
        );
        assert_ne!(errors[0].primary_span(), errors[1].primary_span());
    }

    /// Check `src`, and report both its diagnostics and what each lambda
    /// captures — outer lambdas first, and within one lambda in the order the
    /// closure environment lays its slots out.
    fn scan(src: &str) -> (Vec<Diagnostic>, Vec<Vec<String>>) {
        let tokens = crate::lexer::Lexer::new(src).tokenize().expect("lex");
        let (program, parse_errors) = crate::parser::Parser::new(tokens).parse();
        assert!(parse_errors.is_empty(), "parse errors: {parse_errors:?}");
        let mut checker = crate::semantic::TypeChecker::new();
        checker.set_enforce_send_sync(true);
        crate::register_prelude(&mut checker).expect("prelude");
        checker.check_program(&program);
        let mut captures = Vec::new();
        let mut collect_captures = |body| {
            for event in AstWalk::new(AstEvent::Block(body)) {
                if let AstEvent::Lambda(lambda) = event
                    && let Some(slots) = checker.lambda_captures.get(&lambda.id)
                {
                    captures.push(slots.iter().map(|slot| slot.name.clone()).collect());
                }
            }
        };
        for item in &program.items {
            match item {
                Item::Function(f) => collect_captures(&f.body),
                Item::Class(c) => {
                    for method in &c.methods {
                        collect_captures(&method.body);
                    }
                }
                _ => {}
            }
        }
        (checker.errors, captures)
    }

    fn check(src: &str) -> Vec<Diagnostic> {
        scan(src).0
    }

    fn ok(src: &str) {
        let d = check(src);
        assert!(d.is_empty(), "expected clean, got {d:?}");
    }

    /// `src` checks clean and its lambdas capture exactly `expected`, one row
    /// per lambda in source order.
    fn captures(src: &str, expected: &[&[&str]]) {
        let (diagnostics, actual) = scan(src);
        assert!(
            diagnostics.is_empty(),
            "expected clean, got {diagnostics:?}"
        );
        let expected: Vec<Vec<String>> = expected
            .iter()
            .map(|l| l.iter().map(|n| (*n).to_string()).collect())
            .collect();
        assert_eq!(actual, expected, "capture slots differ");
    }

    /// The one lambda in `src` captures exactly `names`.
    fn captures_one(src: &str, names: &[&str]) {
        captures(src, &[names]);
    }

    fn no_capture(src: &str) {
        captures(src, &[&[]]);
    }

    fn err(src: &str, code: &str) {
        let d = check(src);
        assert!(
            d.iter().any(|d| format!("{:?}", d.code) == code),
            "expected {code}, got {d:?}"
        );
    }

    /// `src` reports exactly one diagnostic, with code `code`. Captures reach
    /// the checker twice — once in the scan, once in the body check — so a rule
    /// written in the wrong place reads as a duplicate rather than a miss.
    fn only_err(src: &str, code: &str) {
        let d = check(src);
        assert_eq!(d.len(), 1, "expected exactly one diagnostic, got {d:?}");
        assert_eq!(format!("{:?}", d[0].code), code, "got {d:?}");
    }

    #[test]
    fn c01_read_capture_is_recorded() {
        captures_one(
            "fn main() { let y = 10; let f = |x: i64| x + y; println(f(1)); }",
            &["y"],
        );
    }

    #[test]
    fn c02_param_use_is_not_a_capture() {
        no_capture("fn main() { let f = |x: i64| x * 2; println(f(3)); }");
    }

    #[test]
    fn c03_own_let_is_not_a_capture() {
        no_capture(
            "fn main() { let f = |x: i64| { let d = x + 1; return d * 2; }; println(f(3)); }",
        );
    }

    #[test]
    fn c04_shadowing_param_is_not_a_capture() {
        // The lambda param shadows the outer local of the same name.
        no_capture("fn main() { let y = 10; let f = |y: i64| y * 2; println(f(3)); }");
    }

    #[test]
    fn c05_block_scoped_let_is_not_a_capture() {
        no_capture(
            "fn main() { let f = |c: bool| { if c { let t = 1; return t; } return 0; }; println(f(true)); }",
        );
    }

    #[test]
    fn c06_sibling_scope_leak_is_a_capture() {
        // `t` bound in the if-block is OUT of scope afterwards; the later use
        // reads the enclosing fn's `t`, so the environment must carry it.
        captures_one(
            "fn main() { let t = 9; let f = |c: bool| { if c { let t = 1; println(t); } return t; }; println(f(true)); }",
            &["t"],
        );
    }

    #[test]
    fn c07_capture_in_nested_if() {
        captures_one(
            "fn main() { let y = 1; let f = |c: bool| { if c { return y; } return 0; }; println(f(true)); }",
            &["y"],
        );
    }

    #[test]
    fn c08_capture_in_loop_body() {
        captures_one(
            "fn main() { let y = 1; let f = |n: i64| { let mut t = 0; for i in 0..n { t = t + y; } return t; }; println(f(3)); }",
            &["y"],
        );
    }

    #[test]
    fn c09_capture_in_match_arm() {
        captures_one(
            "fn main() { let y = 1; let f = |o: Option<i64>| match o { Some(v) => v + y, None => 0, }; println(f(Some(1))); }",
            &["y"],
        );
    }

    #[test]
    fn c10_match_binding_is_not_a_capture() {
        no_capture(
            "fn main() { let f = |o: Option<i64>| match o { Some(v) => v, None => 0, }; println(f(Some(1))); }",
        );
    }

    #[test]
    fn c11_for_var_is_not_a_capture() {
        no_capture(
            "fn main() { let f = |n: i64| { let mut t = 0; for i in 0..n { t = t + i; } return t; }; println(f(3)); }",
        );
    }

    #[test]
    fn c12_nested_lambda_inner_param_is_not_a_capture() {
        no_capture(
            "fn apply(g: fn(i64) -> i64, v: i64) -> i64 { return g(v); } \
            fn main() { let f = |x: i64| x + 1; println(apply(f, 2)); }",
        );
    }

    #[test]
    fn c13_nested_lambda_capturing_outer_lambda_param() {
        // The inner lambda reads `a`, a local (param) of the OUTER lambda, so
        // the outer one has nothing to capture and the inner one has `a`.
        captures(
            "fn main() { let f = |a: i64| { let g = |b: i64| a + b; return g(1); }; println(f(2)); }",
            &[&[], &["a"]],
        );
    }

    #[test]
    fn c14_free_fn_call_is_not_a_capture() {
        // A free function's name resolves to no variable, so there is nothing
        // to put in an environment.
        no_capture(
            "fn double(n: i64) -> i64 { return n * 2; } \
            fn main() { let f = |x: i64| double(x); println(f(3)); }",
        );
    }

    #[test]
    fn c15_capture_in_call_args() {
        captures_one(
            "fn double(n: i64) -> i64 { return n * 2; } \
             fn main() { let y = 1; let f = |x: i64| double(x + y); println(f(3)); }",
            &["y"],
        );
    }

    #[test]
    fn c16_capture_in_ternary() {
        captures_one(
            "fn main() { let y = 1; let f = |c: bool| c ? y : 0; println(f(true)); }",
            &["y"],
        );
    }

    #[test]
    fn c17_block_bodied_capture() {
        captures_one(
            "fn main() { let y = 2; let f = |x: i64| { let t = x * y; return t; }; println(f(3)); }",
            &["y"],
        );
    }

    #[test]
    fn c18_enclosing_param_capture() {
        captures_one(
            "fn g(y: i64) -> i64 { let f = |x: i64| x + y; return f(1); } fn main() { println(g(5)); }",
            &["y"],
        );
    }

    // --- Shared structural AST walk ---
    //
    // The scan reads the shared walk in `parser::iter`, so a slot the walk
    // misses is a value the environment never carries — the body would read an
    // empty slot at runtime — and a binding the walk forgets is a capture of a
    // name the enclosing frame does not even have. These perspectives pin the
    // containers the original hand-written scan had to remember.

    #[test]
    fn c19_capture_in_an_index_expression() {
        captures_one(
            "import std::collections::Array; \
             fn main() { let i = 1; let f = |xs: Array<i64>| xs[i]; println(f([1, 2])); }",
            &["i"],
        );
    }

    #[test]
    fn c20_capture_in_a_range_bound() {
        captures_one(
            "fn main() { let hi = 3; let f = |lo: i64| { let mut t = 0; for k in lo..hi { t = t + k; } return t; }; println(f(0)); }",
            &["hi"],
        );
    }

    #[test]
    fn c21_capture_in_a_defer_body() {
        captures_one(
            "fn main() { let y = 1; let f = |x: i64| { defer { println(y); } return x; }; println(f(1)); }",
            &["y"],
        );
    }

    #[test]
    fn c22_capture_in_a_new_argument() {
        captures_one(
            "class Cell { pub value: i64; } \
             fn main() { let y = 1; let f = |x: i64| { let c = new Cell(y); return x; }; println(f(1)); }",
            &["y"],
        );
    }

    #[test]
    fn c23_capture_in_an_array_literal_element() {
        captures_one(
            "import std::collections::Array; \
             fn main() { let y = 1; let f = |x: i64| { let xs: Array<i64> = [y]; return x; }; println(f(1)); }",
            &["y"],
        );
    }

    #[test]
    fn c24_capture_as_an_index_assignment_target() {
        // Writing an ELEMENT of a captured array is a read of the array: the
        // capture is the reference, and the write lands on the same object the
        // enclosing function holds.
        captures_one(
            "import std::collections::Array; \
             fn main() { let xs: Array<i64> = [0]; let f = |x: i64| { xs[0] = x; return x; }; println(f(1)); }",
            &["xs"],
        );
    }

    /// The iterable of a `for` inside the lambda is evaluated in the lambda,
    /// so naming an enclosing local there is a capture.
    #[test]
    fn c25_capture_in_a_for_iterable() {
        captures_one(
            "import std::collections::Array; \
             fn main() { let xs: Array<i64> = [1]; let f = |x: i64| { for k in xs { println(k); } return x; }; println(f(1)); }",
            &["xs"],
        );
    }

    #[test]
    fn c26_capture_in_a_while_condition() {
        captures_one(
            "fn main() { let limit = 3; let f = |x: i64| { let mut i = 0; while i < limit { i = i + 1; } return x; }; println(f(1)); }",
            &["limit"],
        );
    }

    /// A `let` binds after its own initializer, so the initializer still names
    /// the enclosing local — the shadowing does not retroactively excuse it.
    #[test]
    fn c27_let_initializer_capture_is_not_excused_by_the_binding() {
        captures_one(
            "fn main() { let y = 1; let f = |x: i64| { let y = y + x; return y; }; println(f(1)); }",
            &["y"],
        );
    }

    /// The enum payload binding of a match arm is bound by the arm, so using
    /// it is not a capture (the walk binds pattern names).
    #[test]
    fn c28_match_payload_binding_is_not_a_capture() {
        no_capture(
            "fn main() { let f = |o: Option<i64>| match o { Some(v) => v, None => 0 }; println(f(Some(1))); }",
        );
    }

    // --- What an environment does and does not allow ---

    /// The receiver is a normal reference capture, just like an alias.
    #[test]
    fn c29_self_capture_in_a_method_is_allowed() {
        captures_one(
            "class C { pub v: i64; pub fn m(self) -> i64 { let f = |x: i64| x + self.v; return f(1); } } \
             fn main() { }",
            &["self"],
        );
    }

    #[test]
    fn receiver_capture_forms_and_scopes() {
        // Each row asserts the actual environment slots, not just acceptance.
        for (body, expected) in [
            ("let f = || self.v;", vec![vec!["self"]]),
            ("let me = self; let f = || me.v;", vec![vec!["me"]]),
            (
                "let me = self; let other = me; let f = || other.v;",
                vec![vec!["other"]],
            ),
            ("let f = || self.v + self.v;", vec![vec!["self"]]),
            ("let n = 2; let f = || n + self.v;", vec![vec!["n", "self"]]),
            ("let n = 2; let f = || self.v + n;", vec![vec!["self", "n"]]),
            ("let f = || self;", vec![vec!["self"]]),
            ("let f = || self.get();", vec![vec!["self"]]),
            (
                "let f = || { self.v = 4; return self.v; };",
                vec![vec!["self"]],
            ),
            (
                "let f = || { let me = self; return me.v; };",
                vec![vec!["self"]],
            ),
            (
                "let f = || { let g = || self.v; return g(); };",
                vec![vec!["self"], vec!["self"]],
            ),
            (
                "let me = self; let f = || { let g = || me.v; return g(); };",
                vec![vec!["me"], vec!["me"]],
            ),
            (
                "let f = || { let me = self; let g = || me.v; return g(); };",
                vec![vec!["self"], vec!["me"]],
            ),
            ("let me = self; let f = |me: i64| me + 1;", vec![vec![]]),
            (
                "let me = self; let f = || { let me = 2; return me; };",
                vec![vec![]],
            ),
            (
                "let me = self; let f = || { let me = me.v; return me; };",
                vec![vec!["me"]],
            ),
            ("let f: fn() -> i64 = || self.v;", vec![vec!["self"]]),
            (
                "let f = || { if true { return self.v; } return 0; };",
                vec![vec!["self"]],
            ),
            ("let f = || true ? self.v : self.v;", vec![vec!["self"]]),
            ("let f = || 1;", vec![vec![]]),
        ] {
            let src = format!(
                "class C {{ pub v: i64; pub fn get(self) -> i64 {{ return self.v; }} pub fn m(self) {{ {body} }} }} fn main() {{}}"
            );
            let refs: Vec<&[&str]> = expected.iter().map(Vec::as_slice).collect();
            captures(&src, &refs);
        }
        captures_one(
            "class C { pub v: i64; pub fn m() { let f = || self.v; } } fn main() {}",
            &["self"],
        );
    }

    #[test]
    fn receiver_capture_fn_diagnostic_explains_supported_pattern() {
        for receiver in ["self", "me"] {
            // Any function value may capture the receiver ...
            ok(&format!(
                "class C {{ pub v: i64; pub fn m(self) {{ let me = self; let f: fn() -> i64 = || {receiver}.v; }} }} fn main() {{}}"
            ));
            // ... but one that may run on another task may not capture a
            // receiver that is not Sync.
            let diagnostics = check(&format!(
                "import std::collections::Array; fn run(f: fn() -> i64) -> i64 {{ return f(); }} class C {{ pub v: i64; pub items: Array<i64>; pub fn m(self) {{ let me = self; let _t = spawn run(|| {receiver}.v); }} }} fn main() {{}}"
            ));
            assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
            assert_eq!(diagnostics[0].code, crate::diagnostics::ErrorCode::E2402);
            let rendered = format!("{:?}", diagnostics[0]);
            assert!(
                rendered.contains(&format!("captured variable `{receiver}`")),
                "{rendered}"
            );
            assert!(rendered.contains("Send + Sync"), "{rendered}");
        }
        err(
            "class C { pub v: i64; pub fn m(self) { let f = || { self = new C(2); }; } } fn main() {}",
            "E1009",
        );
    }

    #[test]
    fn receiver_capture_super_uses_one_receiver_slot() {
        captures_one(
            "open class A { pub fn value(self) -> i64 { return 1; } } class B extends A { pub fn m(self) { let f = || super.value() + self.value() + super.value(); } } fn main() {}",
            &["self"],
        );
        captures_one("fn main() { let super = 3; let f = || super; }", &["super"]);
    }

    #[test]
    fn receiver_capture_slot_count_is_constant_for_repeated_uses() {
        for uses in [1, 8, 64, 256] {
            let expression = std::iter::repeat_n("self.v", uses)
                .collect::<Vec<_>>()
                .join(" + ");
            captures_one(
                &format!(
                    "class C {{ pub v: i64; pub fn m(self) {{ let f = || {expression}; }} }} fn main() {{}}"
                ),
                &["self"],
            );
        }
    }

    #[test]
    fn receiver_capture_nested_and_sibling_slot_counts() {
        for count in [1, 4, 16, 32] {
            let mut nested = "|| self.v".to_string();
            for _ in 1..count {
                nested = format!("|| {{ let inner = {nested}; return inner(); }}");
            }
            let siblings = (0..count)
                .map(|i| format!("let f{i} = || self.v;"))
                .collect::<String>();
            for body in [format!("let f = {nested};"), siblings] {
                let src =
                    format!("class C {{ pub v: i64; pub fn m(self) {{ {body} }} }} fn main() {{}}");
                let expected: Vec<&[&str]> = vec![&["self"]; count];
                captures(&src, &expected);
            }
        }
    }

    /// An immutable outer binding cannot be assigned through a closure.
    #[test]
    fn c30_write_to_an_immutable_capture_is_rejected() {
        err(
            "fn main() { let y = 0; let f = |x: i64| { y = x; return x; }; println(f(1)); }",
            "E1009",
        );
    }

    /// A mutable local assigned by the closure is shared through a GC cell.
    #[test]
    fn c31_let_mut_allows_a_capture_write() {
        captures_one(
            "fn main() { let mut n = 1; let f = |x: i64| { n = n + x; return n; }; println(f(2)); }",
            &["n"],
        );
    }

    /// The body is checked again after the scan, where the target still
    /// resolves to the enclosing function's immutable local. Only the capture
    /// error should come out: the mutability one points at the wrong fix.
    #[test]
    fn c32_a_capture_write_is_reported_once() {
        only_err(
            "fn main() { let y = 0; let f = |x: i64| { y = x; return x; }; println(f(1)); }",
            "E1009",
        );
    }

    /// A function value that may run on another task cannot carry a
    /// mutable capture.
    #[test]
    fn c33_a_task_local_lambda_is_not_a_shareable_value() {
        err(
            "fn apply(g: fn(i64) -> i64, v: i64) -> i64 { return g(v); } fn main() { let mut y = 1; let t = spawn apply(|x: i64| { y = y + x; return y; }, 2); }",
            "E2402",
        );
    }

    /// The same parameter type on a synchronous function takes a capturing
    /// lambda: carrying the captures is what the environment is for.
    #[test]
    fn c34_a_capturing_lambda_is_a_closure_value() {
        captures_one(
            "fn apply(g: fn(i64) -> i64, v: i64) -> i64 { return g(v); } \
             fn main() { let y = 1; println(apply(|x: i64| x + y, 2)); }",
            &["y"],
        );
    }

    /// Nothing captured means nothing to carry, so the lambda stays a plain
    /// `fn` value and a `fn` parameter still takes it.
    #[test]
    fn c35_a_non_capturing_lambda_stays_a_fn_value() {
        no_capture(
            "fn apply(g: fn(i64) -> i64, v: i64) -> i64 { return g(v); } \
             fn main() { println(apply(|x: i64| x + 1, 2)); }",
        );
    }

    /// The callee of a call is a name on the call node rather than a `Var` the
    /// walk reaches, so calling a captured function value has to be noted by
    /// hand — otherwise the environment would not carry the thing being called.
    #[test]
    fn c36_calling_a_captured_function_value_captures_it() {
        captures(
            "fn main() { let g = |x: i64| x * 2; let f = |x: i64| g(x) + 1; println(f(3)); }",
            &[&[], &["g"]],
        );
    }

    /// One slot per captured variable, however many times the body mentions it.
    #[test]
    fn c37_repeated_mentions_share_one_slot() {
        captures_one(
            "fn main() { let y = 2; let f = |x: i64| x + y * y + y; println(f(1)); }",
            &["y"],
        );
    }

    /// Slot order is first-mention order, which is what the environment layout
    /// and the lifted body's parameter binding both read.
    #[test]
    fn c38_slots_follow_first_mention_order() {
        captures_one(
            "fn main() { let a = 1; let b = 2; let f = |x: i64| b + a + x + b; println(f(0)); }",
            &["b", "a"],
        );
    }

    /// A capture holds the same reference the enclosing function holds, so
    /// writing a FIELD through it is an ordinary mutation, not a rebinding of
    /// the capture.
    #[test]
    fn c39_a_field_write_through_a_capture_is_allowed() {
        captures_one(
            "class Cell { pub value: i64; } \
             fn main() { let c = new Cell(1); let f = |x: i64| { c.value = x; return x; }; println(f(2)); println(c.value); }",
            &["c"],
        );
    }

    /// An inner lambda cannot reach a frame two levels up, so the value rides
    /// BOTH environments: the outer lambda captures it to hand it on.
    #[test]
    fn c40_a_capture_two_frames_up_rides_both_environments() {
        captures(
            "fn main() { let n = 5; let f = |x: i64| { let g = |y: i64| y + n; return g(x); }; println(f(1)); }",
            &[&["n"], &["n"]],
        );
    }

    #[test]
    fn c41_a_capture_free_lambda_reports_no_slots() {
        ok("fn main() { let f = |x: i64| x; println(f(1)); }");
    }
}

#[cfg(test)]
mod inferred_enum_scaling_tests {
    use super::*;

    #[test]
    fn inferred_enum_refinement_visits_are_linear() {
        for count in [8, 32, 128] {
            for deep in [false, true] {
                let value = if deep {
                    let mut value = "Ok(42)".to_string();
                    for _ in 0..count {
                        value = format!("(match true {{ true => {value}, false => Ok(1) }})");
                    }
                    format!("match true {{ true => {value}, false => Err(\"bad\") }}")
                } else {
                    let arms = (0..count)
                        .map(|i| format!("{i} => Ok({i}),"))
                        .collect::<String>();
                    format!("match 0 {{ {arms} _ => Err(\"bad\") }}")
                };
                let source = format!(
                    "fn main() {{ let r = {value}; println(match r {{ Ok(n) => n, Err(e) => e.len() }}); }}"
                );
                let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
                let (program, errors) = crate::parser::Parser::new(tokens).parse();
                assert!(errors.is_empty(), "{errors:?}");
                let mut checker = TypeChecker::new();
                crate::register_prelude(&mut checker).unwrap();
                GENERIC_VALUE_VISITS.with(|c| c.set(0));
                checker.check_program(&program);
                assert!(checker.errors.is_empty(), "{:?}", checker.errors);
                let visits = GENERIC_VALUE_VISITS.with(|c| c.get());
                assert_eq!(visits, if deep { 4 * count + 2 } else { count + 1 });
                eprintln!("generic refinement deep={deep} n={count} visits={visits}");
            }
        }
    }
}
