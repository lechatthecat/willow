//! A local control-flow proof, deliberately not an interprocedural termination
//! analysis. Calls use checked identities; mutual recursion and indirect calls
//! are not expanded. Unknown callees may return, as in ordinary return analysis.
//! Each syntax node is summarized once with a fixed-size set of possible exits.
//! The explicit AST stack avoids host-stack growth on deep expression trees.
use super::TypeChecker;
use crate::diagnostics::{Diagnostic, ErrorCode, Label, Severity, Span};
use crate::id_collections::IdMap;
use crate::parser::ast::ExprKind;
use crate::parser::ast::*;
use crate::parser::iter::{AstEvent, AstWalk};
use crate::qualified_name::SyntheticKind;
use crate::semantic::ids::synthetic_name_kind;
use std::collections::HashMap;

// RECURSE and loop cycles never reach cleanup. Explicit panic is treated as
// a conservative escape, even if a cleanup could recover or recurse.
const NEXT: u8 = 1;
const RETURN: u8 = 2;
const BREAK: u8 = 4;
const CONTINUE: u8 = 8;
const RECURSE: u8 = 16;
const STOP: u8 = 32;
const UNWIND: u8 = NEXT | RETURN | BREAK | CONTINUE;

fn then(first: u8, second: u8) -> u8 {
    (first & !NEXT) | if first & NEXT != 0 { second } else { 0 }
}

struct Flow<'a> {
    checker: &'a TypeChecker,
    expressions: IdMap<ExprId, u8>,
    statements: HashMap<*const Stmt, u8>,
    blocks: IdMap<BodyId, u8>,
    visits: usize,
}

impl TypeChecker {
    pub(super) fn record_recursive_call(
        &mut self,
        expr: &Expr,
        targets: &[crate::semantic::ids::FunctionId],
    ) {
        let [target] = targets else { return };
        if self.local.spawned_calls.contains(&expr.id()) {
            return;
        }
        let recursive = self.local.current_effect_callable.is_some_and(|caller| {
            if caller == *target {
                return true;
            }
            // Abstract method effects are keyed by the source class, while
            // `self` has a normalized symbolic instantiation (C<T>). Compare
            // that exact receiver identity, not erased generic source names:
            // a call on C<i64> need not re-enter the body checked for C<T>.
            self.generics.abstract_check
                && caller.owner().is_some()
                && self
                    .local
                    .current_class
                    .as_ref()
                    .and_then(|owner| self.symbols.lookup_class(owner))
                    .is_some_and(|class| {
                        // The local receiver spelling can alias an imported
                        // class; declaration metadata retains its namespace.
                        *target
                            == crate::semantic::ids::FunctionId::method(
                                crate::semantic::ids::TypeId::from_source_name(&class.name),
                                caller.name(),
                            )
                    })
        });
        if recursive {
            self.local.recursive_calls.insert(expr.id());
        }
    }

    pub(super) fn warn_unconditional_recursion(&mut self, body: &Block, span: Span) {
        // The expansion pass checks ordinary source bodies again in the final
        // typed-body query. Emit there so module warnings appear only once.
        if self.template_precheck
            || self.effect_graph_only.is_some()
            || self.local.recursive_calls.is_empty()
        {
            return;
        }
        // Generic source bodies are checked abstractly, even when unused.
        // Their concrete copies must not repeat the same source warning.
        if self.local.current_effect_callable.is_some_and(|id| {
            synthetic_name_kind(&id.name()) == SyntheticKind::Monomorph
                || id
                    .owner()
                    .is_some_and(|owner| synthetic_name_kind(&owner) == SyntheticKind::Monomorph)
        }) {
            return;
        }
        let (flow, _) = analyze(self, body);
        if flow == RECURSE {
            let mut diagnostic = Diagnostic::new(
                Severity::Warning,
                ErrorCode::W0206,
                "function cannot return without recursing",
            )
            .with_label(Label::primary(span, "unconditional recursion"))
            .with_help("add a reachable base case that returns without recursing")
            .with_note("tail-call optimization may turn this recursion into an infinite loop");
            diagnostic.production.final_only = true;
            self.push(diagnostic);
        }
    }
}

fn analyze(checker: &TypeChecker, body: &Block) -> (u8, usize) {
    let mut flow = Flow {
        checker,
        expressions: IdMap::default(),
        statements: HashMap::new(),
        blocks: IdMap::default(),
        visits: 0,
    };
    let mut walk = AstWalk::new(AstEvent::Block(body));
    let mut pending_block = None;
    let mut scopes = Vec::new();
    while let Some(event) = walk.next() {
        match event {
            AstEvent::Block(block) => pending_block = Some(block),
            AstEvent::EnterScope => scopes.push(pending_block.take()),
            AstEvent::ExitScope => {
                if let Some(block) = scopes.pop().flatten() {
                    let summary = flow.summarize_block(block);
                    flow.blocks.insert(block.id, summary);
                }
            }
            AstEvent::Lambda(_) => walk.skip_children(),
            AstEvent::ExitExpr(expr) => {
                flow.visits += 1;
                let summary = flow.expression(expr);
                flow.expressions.insert(expr.id(), summary);
            }
            AstEvent::ExitStmt(stmt) => {
                flow.visits += 1;
                let summary = flow.statement(stmt);
                flow.statements.insert(stmt, summary);
            }
            _ => {}
        }
    }
    (flow.block(body), flow.visits)
}

impl Flow<'_> {
    fn expr(&self, expr: &Expr) -> u8 {
        // Quantifier binder lambdas are expanded by AstWalk, but creation of
        // an ordinary lambda never executes its body.
        self.expressions.get(&expr.id()).copied().unwrap_or(NEXT)
    }

    fn args(&self, args: &[CallArg]) -> u8 {
        args.iter().fold(NEXT, |f, a| then(f, self.expr(&a.expr)))
    }

    fn invoke(&self, expr: &Expr) -> u8 {
        if self.checker.local.recursive_calls.contains(&expr.id()) {
            RECURSE
        } else if self.checker.expr_types.get(&expr.id()) == Some(&Type::Never) {
            STOP
        } else {
            NEXT
        }
    }

    fn operands(&self, expr: &Expr) -> u8 {
        match expr {
            Expr {
                kind: ExprKind::Call { data: c },
                ..
            } => self.args(&c.args),
            Expr {
                kind: ExprKind::StaticCall { data: c },
                ..
            } => self.args(&c.args),
            Expr {
                kind: ExprKind::MethodCall { data: c },
                ..
            } => then(self.expr(&c.object), self.args(&c.args)),
            Expr {
                kind: ExprKind::Print { expr: value, .. },
                ..
            } => self.expr(value),
            _ => NEXT,
        }
    }

    fn block(&self, block: &Block) -> u8 {
        self.blocks[&block.id]
    }

    fn summarize_block(&self, block: &Block) -> u8 {
        // Work backwards so each defer transforms the already summarized tail
        // once, even with many exits and many cleanup registrations.
        block.stmts.iter().rev().fold(NEXT, |mut tail, stmt| {
            if let Stmt::Defer(defer) = stmt {
                let cleanup = match &defer.body {
                    DeferBody::Block(b) => self.block(b),
                    DeferBody::Expr(
                        e @ (Expr {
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
                            kind: ExprKind::Print { .. },
                            ..
                        }),
                    ) => self.invoke(e),
                    DeferBody::Expr(e) => self.expr(e),
                };
                let exits = tail & UNWIND;
                if exits != 0 {
                    tail = (tail & !UNWIND)
                        | (cleanup & !NEXT)
                        | if cleanup & NEXT != 0 { exits } else { 0 };
                }
            }
            then(self.statements[&(stmt as *const Stmt)], tail)
        })
    }

    fn statement(&self, stmt: &Stmt) -> u8 {
        match stmt {
            Stmt::Let(s) => self.expr(&s.init),
            Stmt::Assign(s) => self.expr(&s.value),
            Stmt::FieldAssign(s) => then(self.expr(&s.object), self.expr(&s.value)),
            Stmt::StaticFieldAssign(s) => self.expr(&s.value),
            Stmt::IndexAssign(s) => then(
                then(self.expr(&s.array), self.expr(&s.index)),
                self.expr(&s.value),
            ),
            Stmt::SuperInit(s) => self.args(&s.args),
            Stmt::Expr(s) => self.expr(&s.expr),
            Stmt::Return(s) => then(s.value.as_ref().map_or(NEXT, |e| self.expr(e)), RETURN),
            Stmt::Break(_) => BREAK,
            Stmt::Continue(_) => CONTINUE,
            Stmt::If(s) => {
                let exits = match s.cond.kind {
                    ExprKind::Bool { value: true } => self.block(&s.then_block),
                    ExprKind::Bool { value: false } => {
                        s.else_block.as_ref().map_or(NEXT, |b| self.block(b))
                    }
                    _ => {
                        self.block(&s.then_block)
                            | s.else_block.as_ref().map_or(NEXT, |b| self.block(b))
                    }
                };
                then(self.expr(&s.cond), exits)
            }
            Stmt::While(s) => {
                let body = self.block(&s.body);
                let mut exits = body & (RETURN | RECURSE | STOP);
                if body & BREAK != 0
                    || !matches!(
                        s.cond,
                        Expr {
                            kind: ExprKind::Bool { value: true },
                            ..
                        }
                    )
                {
                    exits |= NEXT;
                }
                if body & (NEXT | CONTINUE) != 0 {
                    exits |= STOP;
                }
                if matches!(
                    s.cond,
                    Expr {
                        kind: ExprKind::Bool { value: false },
                        ..
                    }
                ) {
                    exits = NEXT;
                }
                then(self.expr(&s.cond), exits)
            }
            Stmt::For(s) => {
                let body = self.block(&s.body);
                let cycle = if body & (NEXT | CONTINUE) != 0 {
                    STOP
                } else {
                    0
                };
                then(
                    self.expr(&s.iterable),
                    NEXT | cycle | (body & (RETURN | RECURSE | STOP)),
                )
            }
            Stmt::Lock(s) => {
                let targets = s
                    .additional
                    .iter()
                    .fold(self.expr(&s.target), |f, t| then(f, self.expr(&t.target)));
                then(targets, self.block(&s.body))
            }
            Stmt::Defer(s) => match &s.body {
                DeferBody::Expr(
                    e @ (Expr {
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
                        kind: ExprKind::Print { .. },
                        ..
                    }),
                ) => self.operands(e),
                _ => NEXT,
            },
        }
    }

    fn expression(&self, expr: &Expr) -> u8 {
        match expr {
            Expr {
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
                kind: ExprKind::Lambda { .. },
                ..
            } => NEXT,
            Expr {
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
            } => then(self.operands(expr), self.invoke(expr)),
            Expr {
                kind: ExprKind::New { data: c },
                ..
            } => self.args(&c.args),
            Expr {
                kind: ExprKind::Print { expr: value, .. },
                ..
            }
            | Expr {
                kind: ExprKind::FieldAccess { object: value, .. },
                ..
            } => self.expr(value),
            Expr {
                kind: ExprKind::Unary { data: e },
                ..
            } => self.expr(&e.expr),
            Expr {
                kind: ExprKind::Binary { data: e },
                ..
            } => {
                let rhs = self.expr(&e.rhs);
                then(
                    self.expr(&e.lhs),
                    if matches!(e.op, BinOp::And | BinOp::Or) {
                        NEXT | rhs
                    } else {
                        rhs
                    },
                )
            }
            Expr {
                kind: ExprKind::Ternary { data: e },
                ..
            } => then(
                self.expr(&e.condition),
                self.expr(&e.then_expr) | self.expr(&e.else_expr),
            ),
            Expr {
                kind: ExprKind::TryPropagate { expr: e },
                ..
            } => then(self.expr(e), NEXT | RETURN),
            Expr {
                kind: ExprKind::Index { array: a, index: i },
                ..
            } => then(self.expr(a), self.expr(i)),
            Expr {
                kind: ExprKind::Range { data: e },
                ..
            } => then(self.expr(&e.start), self.expr(&e.end)),
            Expr {
                kind: ExprKind::ArrayLiteral { elements: es },
                ..
            } => es.iter().fold(NEXT, |f, e| then(f, self.expr(e))),
            Expr {
                kind: ExprKind::ObjectLiteral { data: o },
                ..
            } => o
                .fields
                .iter()
                .fold(NEXT, |f, e| then(f, self.expr(&e.value))),
            Expr {
                kind: ExprKind::Match { data: m },
                ..
            } => {
                // Type checking has established exhaustiveness. A guard may
                // fail and try the remaining arms; its own exits still count.
                let mut arms = 0;
                for arm in m.arms.iter().rev() {
                    let body = match &arm.body {
                        MatchBody::Expr(e) => self.expr(e),
                        MatchBody::Block(b) => self.block(b),
                    };
                    let guarded = arm
                        .guard
                        .iter()
                        .rev()
                        .fold(body, |f, g| then(self.expr(g.expr()), f | arms));
                    if matches!(
                        arm.pattern,
                        Pattern::Wildcard { .. } | Pattern::Binding { .. }
                    ) {
                        arms = guarded;
                    } else {
                        arms |= guarded;
                    }
                }
                then(self.expr(&m.scrutinee), arms)
            }
            Expr {
                kind: ExprKind::Select { data: s },
                ..
            } => {
                let mut operands = NEXT;
                let mut arms = 0;
                for case in &s.cases {
                    let input = match &case.kind {
                        SelectCaseKind::Recv { channel, .. } => self.expr(channel),
                        SelectCaseKind::Send { channel, value } => {
                            then(self.expr(channel), self.expr(value))
                        }
                        SelectCaseKind::Timeout { millis } => self.expr(millis),
                        SelectCaseKind::Join { task, .. } => self.expr(task),
                        SelectCaseKind::Default => NEXT,
                    };
                    operands = then(operands, input);
                    arms |= self.block(&case.body);
                }
                then(operands, if arms == 0 { STOP } else { arms })
            }
        }
    }
}

#[cfg(test)]
mod tests;
