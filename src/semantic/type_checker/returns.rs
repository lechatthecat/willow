//! Every path out of a value-returning body must be a `return`.
//!
//! Callable tail expressions are lowered to returns by the parser. Explicit
//! semicolons discard values; a declared result still needs a return on every path.
//!
//! The analysis here asks the opposite question of a data-flow one: not "is a
//! value assigned" but "can control reach the closing brace at all". A body is
//! accepted when every path leaves the function first, which happens three ways:
//!
//! * a `return`;
//! * a call that never comes back — only `panic` today, recognized by its
//!   declared `Never` return type rather than by its name, so a user
//!   declaration that took the name would not be mistaken for it. Note that
//!   [`TypeChecker::expr_diverges`] looks for this shape under `Expr::Call`
//!   ONLY. That is complete while `Never` stays unspellable in source and
//!   `panic` is the sole function that carries it, since a method or a function
//!   value can never be declared `!`. The day `Never` becomes reachable any
//!   other way — a `!`-returning method, a `fn(...) -> !` value — the
//!   corresponding arms have to be added here, or every body ending in such a
//!   call starts getting a false E0205;
//! * a loop that never finishes: `while true` whose body holds no `break` for
//!   it. Rejecting those would be gratuitous — the shape is how a worker or an
//!   event loop is written, and the function genuinely never returns.
//!
//! Nonconstant `if` needs both arms; a statement `match` needs every arm. The match case
//! is sound because a non-exhaustive `match` is already E1202, so the arms it
//! lists are the only ways through. `for` never counts however its body ends: an
//! empty range runs zero iterations. `defer` never counts either — its body runs
//! on the way out of a scope control has to reach some other way first.
//!
//! An imprecise answer is not symmetric here. Missing a divergence rejects a
//! correct program, so the rules only ever accept a body they can prove leaves;
//! the `break` scan is the one place that tips the other way, and it is written
//! to find MORE breaks rather than fewer so an infinite loop is only claimed
//! when nothing can escape it.

use super::TypeChecker;
use crate::diagnostics::{Diagnostic, ErrorCode, Label, Severity, Span};
use crate::parser::ast::ExprKind;
use crate::parser::ast::*;

/// What a body belongs to, for the diagnostic's wording.
pub(crate) enum ReturnSite<'a> {
    /// The program's entry point, and ONLY that: the top-level `main` of the
    /// file being compiled as the entry program. A `main` in an imported module
    /// is an ordinary function that happens to share the name — it is called
    /// like any other (`foo::main()`), compiled like any other (mangled
    /// `module__main`, no entry-point handling anywhere in the backend), and so
    /// must be held to the ordinary rule. Deciding this by name would hand it
    /// the exemption and let it fall through, returning the zero of a
    /// `Result<void, E>` to a caller that then reads a tag out of it.
    EntryMain,
    Function(&'a str),
    Method {
        class: &'a str,
        name: &'a str,
    },
    /// `inferred` marks a lambda with no `->` annotation, whose return type is
    /// the one the body's `return`s produced. Nothing was declared there, so
    /// the diagnostic must not claim it was.
    Lambda {
        inferred: bool,
    },
}

impl ReturnSite<'_> {
    fn describe(&self) -> String {
        match self {
            ReturnSite::EntryMain => "`main`".to_string(),
            ReturnSite::Function(name) => format!("`{name}`"),
            ReturnSite::Method { class, name } => format!("`{class}::{name}`"),
            ReturnSite::Lambda { .. } => "this lambda".to_string(),
        }
    }
}

#[willow_continuations::checker]
impl TypeChecker {
    /// Report E0205 when control can reach the end of a body that owes its
    /// caller a value.
    ///
    /// `declared_span` is the declaration the return type was written on; the
    /// primary label goes on the last statement instead, which is where control
    /// actually falls out.
    pub(crate) fn check_all_paths_return(
        &mut self,
        body: &Block,
        return_type: &Type,
        declared_span: Span,
        site: ReturnSite<'_>,
    ) {
        // `void` owes nothing, and `Never` is unspellable in source — it only
        // ever arrives here through inference, which already means the body
        // diverges.
        if matches!(return_type, Type::Void | Type::Never) {
            return;
        }
        // The entry point is the one body where running off the end MEANS
        // something: `fn main() -> Result<void, E>` exits 0 on the implicit end
        // exactly as it does on `return Ok()`. The caller decides
        // what is the entry point; this must never be re-derived from the name,
        // because an imported module's `main` is an ordinary function with an
        // ordinary caller reading its `Result`.
        if matches!(site, ReturnSite::EntryMain) && is_result_void(return_type) {
            return;
        }
        if self.block_diverges(body) {
            return;
        }
        let fall_through = body
            .stmts
            .last()
            .map(|stmt| stmt.span())
            .unwrap_or(body.span);
        let what = site.describe();
        self.push(
            Diagnostic::new(
                Severity::Error,
                ErrorCode::E0205,
                format!("not all paths through {what} return a value"),
            )
            .with_label(Label::primary(
                fall_through,
                "control can reach the end of the body without returning",
            ))
            .with_label(Label::secondary(
                declared_span,
                match site {
                    ReturnSite::Lambda { inferred: true } => format!(
                        "`{}` inferred from a `return` in this body",
                        self.diagnostic_type_name(return_type)
                    ),
                    _ => format!("`{}` declared here", self.diagnostic_type_name(return_type)),
                },
            ))
            .with_help(
                "end every path with `return <value>;` or a tail expression without `;`; remove the final `;` to return its value",
            ),
        );
    }

    /// Whether every path through `block` leaves the enclosing function.
    fn block_diverges(&self, block: &Block) -> bool {
        // A registered recovery-capable defer can resume AFTER this scope,
        // including when an exit or its cleanup panics. As with the outermost
        // recovery restriction, that scope cannot prove a value is returned.
        // A handler after an already-diverging statement is never registered.
        let mut recovers = false;
        for stmt in &block.stmts {
            if let Stmt::Defer(defer) = stmt {
                recovers |= super::check::defer_body_contains_direct_recover(
                    &defer.body,
                    &self.builtin_calls,
                );
            }
            if self.stmt_diverges(stmt) {
                return !recovers;
            }
        }
        false
    }

    fn stmt_diverges(&self, stmt: &Stmt) -> bool {
        match stmt {
            Stmt::Return(_) => true,
            // Standalone scopes use the same constant-branch representation.
            Stmt::If(s) if matches!(s.cond.kind, ExprKind::Bool { value: true }) => {
                self.block_diverges(&s.then_block)
            }
            Stmt::If(s) if matches!(s.cond.kind, ExprKind::Bool { value: false }) => s
                .else_block
                .as_ref()
                .is_some_and(|block| self.block_diverges(block)),
            Stmt::If(s)
                if matches!(&s.cond.kind,
                ExprKind::Call { data } if data.callee == "$local_executor_enter") =>
            {
                self.block_diverges(&s.then_block)
            }
            Stmt::If(s) => match &s.else_block {
                Some(else_block) => {
                    self.block_diverges(&s.then_block) && self.block_diverges(else_block)
                }
                // Without an `else` the condition may be false, and then the
                // block after the `if` is what runs.
                None => false,
            },
            // A critical section runs unconditionally, so a `return` inside it
            // returns from the enclosing function once the compiler-inserted
            // release has run.
            Stmt::Lock(s) => self.block_diverges(&s.body),
            // `while true` with no way out is the idiomatic never-returning
            // loop. Any other condition may be false on the first test.
            Stmt::While(s) => {
                matches!(
                    s.cond,
                    Expr {
                        kind: ExprKind::Bool { value: true },
                        ..
                    }
                ) && !block_breaks_enclosing_loop(&s.body)
            }
            Stmt::Let(s) => self.expr_diverges(&s.init),
            Stmt::Assign(s) => self.expr_diverges(&s.value),
            Stmt::Expr(s) => self.expr_diverges(&s.expr),
            // `break`/`continue` leave the block but not the function. Whether
            // the loop they leave can fall out of its own bottom is the loop's
            // question, answered by `block_breaks_enclosing_loop` above.
            Stmt::Break(_) | Stmt::Continue(_) => false,
            // A `for` head may iterate zero times, and a `defer` body runs on
            // the way out of a scope that control has to reach some other way.
            Stmt::Defer(_) | Stmt::For(_) => false,
            Stmt::FieldAssign(_)
            | Stmt::SuperInit(_)
            | Stmt::StaticFieldAssign(_)
            | Stmt::IndexAssign(_) => false,
        }
    }

    fn expr_diverges(&self, expr: &Expr) -> bool {
        match expr {
            // Only a callee DECLARED to return `Never` counts, so the rule
            // follows the symbol table rather than the spelling `panic`.
            //
            // No `Expr::MethodCall` arm on purpose: `Never` is unspellable in
            // source, so `panic` — a plain function — is the only thing that
            // can hold it, and a diverging method cannot exist to be missed.
            // Whatever makes `Never` reachable elsewhere must add the arm with
            // it; see this module's rule list.
            Expr {
                kind: ExprKind::Call { data: call },
                ..
            } => self
                .symbols
                .lookup_func(&call.callee)
                .is_some_and(|info| info.return_type == Type::Never),
            // A non-exhaustive `match` is E1202, so the arms listed here are
            // the only ways through it.
            Expr {
                kind: ExprKind::Match { data: m },
                ..
            } => {
                if m.arms.is_empty() {
                    return false;
                }
                for (index, arm) in m.arms.iter().enumerate() {
                    // A `let ... else` block must diverge; one that does not
                    // is E1212 already, so it never adds a second error here.
                    let diverges = (m.source == MatchSource::LetElse && index == 1)
                        || match &arm.body {
                            MatchBody::Block(block) => self.block_diverges(block),
                            MatchBody::Expr(expr) => self.expr_diverges(expr),
                        };
                    if !diverges {
                        return false;
                    }
                }
                true
            }
            Expr {
                kind: ExprKind::Select { data: sel },
                ..
            } => {
                if sel.cases.is_empty() {
                    return false;
                }
                for case in &sel.cases {
                    if !self.block_diverges(&case.body) {
                        return false;
                    }
                }
                true
            }
            _ => false,
        }
    }
}

/// Whether `ty` is the `Result<void, E>` an entry point may end implicitly.
fn is_result_void(ty: &Type) -> bool {
    crate::semantic::builtin_types::binary_args(
        ty,
        crate::semantic::builtin_types::BuiltinTypeId::Result,
    )
    .is_some_and(|(ok, _)| *ok == Type::Void)
}

/// Whether `block` can `break` out of the loop it is the body of.
///
/// A `break` inside a nested loop belongs to that loop, and one inside a lambda
/// belongs to a loop in the lambda — neither escapes to here. Everything else is
/// searched, because a `break` this scan misses would let the caller claim a
/// loop runs forever when it does not.
fn block_breaks_enclosing_loop(block: &Block) -> bool {
    enum Node<'a> {
        Stmt(&'a Stmt),
        Expr(&'a Expr),
    }
    let mut work: Vec<_> = block.stmts.iter().map(Node::Stmt).collect();
    while let Some(node) = work.pop() {
        match node {
            Node::Stmt(stmt) => match stmt {
                Stmt::Break(_) => return true,
                Stmt::If(stmt) => {
                    work.extend(stmt.then_block.stmts.iter().map(Node::Stmt));
                    if let Some(block) = &stmt.else_block {
                        work.extend(block.stmts.iter().map(Node::Stmt));
                    }
                }
                Stmt::Lock(stmt) => work.extend(stmt.body.stmts.iter().map(Node::Stmt)),
                Stmt::Let(stmt) => work.push(Node::Expr(&stmt.init)),
                Stmt::Assign(stmt) => work.push(Node::Expr(&stmt.value)),
                Stmt::Expr(stmt) => work.push(Node::Expr(&stmt.expr)),
                Stmt::While(_)
                | Stmt::For(_)
                | Stmt::Defer(_)
                | Stmt::Return(_)
                | Stmt::Continue(_)
                | Stmt::FieldAssign(_)
                | Stmt::SuperInit(_)
                | Stmt::StaticFieldAssign(_)
                | Stmt::IndexAssign(_) => {}
            },
            Node::Expr(expr) => match expr {
                Expr {
                    kind: ExprKind::Match { data: expr },
                    ..
                } => {
                    for arm in &expr.arms {
                        match &arm.body {
                            MatchBody::Block(block) => {
                                work.extend(block.stmts.iter().map(Node::Stmt))
                            }
                            MatchBody::Expr(expr) => work.push(Node::Expr(expr)),
                        }
                    }
                }
                Expr {
                    kind: ExprKind::Select { data: expr },
                    ..
                } => {
                    for case in &expr.cases {
                        work.extend(case.body.stmts.iter().map(Node::Stmt));
                    }
                }
                _ => {}
            },
        }
    }
    false
}
