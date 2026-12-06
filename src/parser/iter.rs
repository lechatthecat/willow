//! Explicit-stack, source-order structural events for read-only AST passes.
//! [`AstEvent::Expr`] and [`AstEvent::Stmt`] precede their children. Their exit
//! events support postorder analyses. Scope and binding events mark when names
//! become visible, including after a let initializer. Consumers that analyze
//! callable bodies independently can prune [`AstEvent::Lambda`] with
//! [`AstWalk::skip_children`].
use super::ast::*;
use crate::parser::ast::ExprKind;

#[derive(Clone, Copy)]
pub enum AstEvent<'a> {
    Block(&'a Block),
    Stmt(&'a Stmt),
    Expr(&'a Expr),
    Lambda(Expr<&'a LambdaExpr>),
    ExitExpr(&'a Expr),
    ExitStmt(&'a Stmt),
    EnterScope,
    ExitScope,
    Bind(&'a str),
    Pattern(&'a Pattern),
    CallArguments(&'a Expr),
    SuperArguments(&'a SuperInitStmt),
}
pub struct AstWalk<'a> {
    stack: Vec<AstEvent<'a>>,
    pending: Vec<AstEvent<'a>>,
    parent_depth: usize,
}
impl<'a> AstWalk<'a> {
    pub fn new(root: AstEvent<'a>) -> Self {
        Self {
            stack: vec![root],
            pending: Vec::new(),
            parent_depth: 0,
        }
    }
    /// Omit the current node's children and its exit event.
    pub fn skip_children(&mut self) {
        self.stack.truncate(self.parent_depth);
    }

    /// Schedule a selected child after pruning a subtree.
    pub fn push(&mut self, event: AstEvent<'a>) {
        self.stack.push(event);
    }
}
impl<'a> Iterator for AstWalk<'a> {
    type Item = AstEvent<'a>;
    fn next(&mut self) -> Option<Self::Item> {
        let event = self.stack.pop()?;
        self.parent_depth = self.stack.len();
        match event {
            AstEvent::Block(block) => {
                self.pending.push(AstEvent::EnterScope);
                self.pending.extend(block.stmts.iter().map(AstEvent::Stmt));
                self.pending.push(AstEvent::ExitScope);
            }
            AstEvent::Stmt(stmt) => {
                self.stack.push(AstEvent::ExitStmt(stmt));
                push_stmt(&mut self.pending, stmt);
            }
            AstEvent::Expr(expr) => {
                self.stack.push(AstEvent::ExitExpr(expr));
                push_expr(&mut self.pending, expr);
            }
            AstEvent::Lambda(lambda) => push_lambda(&mut self.pending, lambda.kind),
            AstEvent::Pattern(pattern) => push_pattern(&mut self.pending, pattern),
            AstEvent::ExitExpr(_)
            | AstEvent::ExitStmt(_)
            | AstEvent::EnterScope
            | AstEvent::ExitScope
            | AstEvent::Bind(_)
            | AstEvent::CallArguments(_)
            | AstEvent::SuperArguments(_) => {}
        }
        self.stack.extend(self.pending.drain(..).rev());
        Some(event)
    }
}
fn push_args<'a>(pending: &mut Vec<AstEvent<'a>>, args: &'a [CallArg]) {
    pending.extend(args.iter().map(|arg| AstEvent::Expr(&arg.expr)));
}
fn push_stmt<'a>(pending: &mut Vec<AstEvent<'a>>, stmt: &'a Stmt) {
    match stmt {
        Stmt::Let(stmt) => {
            // The initializer is evaluated before the binding exists.
            pending.push(AstEvent::Expr(&stmt.init));
            pending.push(AstEvent::Bind(&stmt.name));
        }
        Stmt::Assign(stmt) => pending.push(AstEvent::Expr(&stmt.value)),
        Stmt::FieldAssign(stmt) => {
            pending.push(AstEvent::Expr(&stmt.object));
            pending.push(AstEvent::Expr(&stmt.value));
        }
        Stmt::SuperInit(stmt) => {
            pending.push(AstEvent::SuperArguments(stmt));
            push_args(pending, &stmt.args);
        }
        Stmt::StaticFieldAssign(stmt) => pending.push(AstEvent::Expr(&stmt.value)),
        Stmt::IndexAssign(stmt) => {
            pending.push(AstEvent::Expr(&stmt.array));
            pending.push(AstEvent::Expr(&stmt.index));
            pending.push(AstEvent::Expr(&stmt.value));
        }
        Stmt::If(stmt) => {
            pending.push(AstEvent::Expr(&stmt.cond));
            pending.push(AstEvent::Block(&stmt.then_block));
            if let Some(block) = &stmt.else_block {
                pending.push(AstEvent::Block(block));
            }
        }
        Stmt::While(stmt) => {
            pending.push(AstEvent::Expr(&stmt.cond));
            pending.extend(
                stmt.invariants
                    .iter()
                    .chain(stmt.variant.iter())
                    .map(AstEvent::Expr),
            );
            pending.push(AstEvent::Block(&stmt.body));
        }
        Stmt::Break(_) | Stmt::Continue(_) => {}
        Stmt::Defer(stmt) => match &stmt.body {
            DeferBody::Expr(expr) => pending.push(AstEvent::Expr(expr)),
            DeferBody::Block(block) => pending.push(AstEvent::Block(block)),
        },
        Stmt::Lock(stmt) => {
            pending.push(AstEvent::Expr(&stmt.target));
            pending.extend(
                stmt.additional
                    .iter()
                    .map(|member| AstEvent::Expr(&member.target)),
            );
            pending.push(AstEvent::EnterScope);
            pending.push(AstEvent::Bind(&stmt.binding));
            pending.extend(
                stmt.additional
                    .iter()
                    .map(|member| AstEvent::Bind(&member.binding)),
            );
            pending.extend(stmt.invariants.iter().map(AstEvent::Expr));
            pending.push(AstEvent::Block(&stmt.body));
            pending.push(AstEvent::ExitScope);
        }
        Stmt::For(stmt) => {
            pending.push(AstEvent::Expr(&stmt.iterable));
            pending.push(AstEvent::EnterScope);
            pending.push(AstEvent::Bind(&stmt.name));
            pending.extend(
                stmt.invariants
                    .iter()
                    .chain(stmt.variant.iter())
                    .map(AstEvent::Expr),
            );
            pending.push(AstEvent::Block(&stmt.body));
            pending.push(AstEvent::ExitScope);
        }
        Stmt::Return(stmt) => {
            if let Some(value) = &stmt.value {
                pending.push(AstEvent::Expr(value));
            }
        }
        Stmt::Expr(stmt) => pending.push(AstEvent::Expr(&stmt.expr)),
    }
}
#[expect(
    clippy::too_many_lines,
    reason = "Keep the exhaustive expression dispatch and its source-order behavior together; named AST fields expand the patterns"
)]
fn push_expr<'a>(pending: &mut Vec<AstEvent<'a>>, node: &'a Expr) {
    match node {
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
        } => {}
        Expr {
            kind: ExprKind::Binary { data: expr },
            ..
        } => {
            pending.push(AstEvent::Expr(&expr.lhs));
            pending.push(AstEvent::Expr(&expr.rhs));
        }
        Expr {
            kind: ExprKind::Unary { data: expr },
            ..
        } => pending.push(AstEvent::Expr(&expr.expr)),
        Expr {
            kind: ExprKind::Call { data: call },
            ..
        } if matches!(call.callee.as_str(), "forall" | "exists")
            && call.args.len() == 3
            && matches!(
                call.args[2].expr,
                Expr {
                    kind: ExprKind::Lambda { .. },
                    ..
                }
            ) =>
        {
            // A quantifier binder is a lexical expression scope, not a callable
            // body. All semantic inventories must agree on that distinction.
            pending.push(AstEvent::Expr(&call.args[0].expr));
            pending.push(AstEvent::Expr(&call.args[1].expr));
            let Expr {
                kind: ExprKind::Lambda { data: lambda },
                ..
            } = &call.args[2].expr
            else {
                unreachable!()
            };
            pending.push(AstEvent::EnterScope);
            pending.extend(lambda.params.iter().map(|p| AstEvent::Bind(&p.name)));
            match &lambda.body {
                LambdaBody::Expr(e) => pending.push(AstEvent::Expr(e)),
                LambdaBody::Block(b) => pending.push(AstEvent::Block(b)),
            }
            pending.push(AstEvent::ExitScope);
        }
        Expr {
            kind: ExprKind::Call { data: call },
            ..
        } => {
            pending.push(AstEvent::CallArguments(node));
            push_args(pending, &call.args);
        }
        Expr {
            kind: ExprKind::FieldAccess { object, .. },
            ..
        } => pending.push(AstEvent::Expr(object)),
        Expr {
            kind: ExprKind::MethodCall { data: call },
            ..
        } => {
            pending.push(AstEvent::Expr(&call.object));
            pending.push(AstEvent::CallArguments(node));
            push_args(pending, &call.args);
        }
        Expr {
            kind: ExprKind::StaticCall { data: call },
            ..
        } => {
            pending.push(AstEvent::CallArguments(node));
            push_args(pending, &call.args);
        }
        Expr {
            kind: ExprKind::New { data: new },
            ..
        } => {
            pending.push(AstEvent::CallArguments(node));
            push_args(pending, &new.args);
        }
        Expr {
            kind: ExprKind::ObjectLiteral { data: object },
            ..
        } => {
            for field in &object.fields {
                pending.push(AstEvent::Expr(&field.value));
            }
        }
        Expr {
            kind: ExprKind::Select { data: select },
            ..
        } => {
            for case in &select.cases {
                pending.push(AstEvent::EnterScope);
                match &case.kind {
                    SelectCaseKind::Recv {
                        channel, binding, ..
                    } => {
                        pending.push(AstEvent::Expr(channel));
                        pending.push(AstEvent::Bind(binding));
                    }
                    SelectCaseKind::Send { channel, value } => {
                        pending.push(AstEvent::Expr(channel));
                        pending.push(AstEvent::Expr(value));
                    }
                    SelectCaseKind::Timeout { millis } => pending.push(AstEvent::Expr(millis)),
                    SelectCaseKind::Join { task, binding, .. } => {
                        pending.push(AstEvent::Expr(task));
                        pending.push(AstEvent::Bind(binding));
                    }
                    SelectCaseKind::Default => {}
                }
                pending.push(AstEvent::Block(&case.body));
                pending.push(AstEvent::ExitScope);
            }
        }
        Expr {
            kind: ExprKind::Print { expr: value, .. },
            ..
        } => pending.push(AstEvent::Expr(value)),
        Expr {
            kind: ExprKind::Ternary { data: expr },
            ..
        } => {
            pending.push(AstEvent::Expr(&expr.condition));
            pending.push(AstEvent::Expr(&expr.then_expr));
            pending.push(AstEvent::Expr(&expr.else_expr));
        }
        Expr {
            kind: ExprKind::Range { data: expr },
            ..
        } => {
            pending.push(AstEvent::Expr(&expr.start));
            pending.push(AstEvent::Expr(&expr.end));
        }
        Expr {
            kind: ExprKind::Lambda { data: lambda },
            span: _lambda_span,
            id: _lambda_id,
            ..
        } => pending.push(AstEvent::Lambda(Expr {
            span: *_lambda_span,
            id: *_lambda_id,
            kind: &**lambda,
        })),
        Expr {
            kind: ExprKind::Match { data: expr },
            ..
        } => {
            pending.push(AstEvent::Expr(&expr.scrutinee));
            for arm in &expr.arms {
                pending.push(AstEvent::EnterScope);
                pending.push(AstEvent::Pattern(&arm.pattern));
                for guard in &arm.guard {
                    pending.push(AstEvent::Expr(guard.expr()));
                    if let Some(pattern) = guard.pattern() {
                        pending.push(AstEvent::Pattern(pattern));
                    }
                }
                match &arm.body {
                    MatchBody::Expr(body) => pending.push(AstEvent::Expr(body)),
                    MatchBody::Block(body) => pending.push(AstEvent::Block(body)),
                }
                pending.push(AstEvent::ExitScope);
            }
        }
        Expr {
            kind: ExprKind::TryPropagate { expr: inner },
            ..
        } => pending.push(AstEvent::Expr(inner)),
        Expr {
            kind: ExprKind::ArrayLiteral { elements },
            ..
        } => {
            for element in elements {
                pending.push(AstEvent::Expr(element));
            }
        }
        Expr {
            kind: ExprKind::Index { array, index },
            ..
        } => {
            pending.push(AstEvent::Expr(array));
            pending.push(AstEvent::Expr(index));
        }
    }
}
fn push_lambda<'a>(pending: &mut Vec<AstEvent<'a>>, lambda: &'a LambdaExpr) {
    pending.push(AstEvent::EnterScope);
    pending.extend(
        lambda
            .params
            .iter()
            .map(|param| AstEvent::Bind(&param.name)),
    );
    match &lambda.body {
        LambdaBody::Expr(body) => pending.push(AstEvent::Expr(body)),
        LambdaBody::Block(body) => pending.push(AstEvent::Block(body)),
    }
    pending.push(AstEvent::ExitScope);
}

fn push_pattern<'a>(pending: &mut Vec<AstEvent<'a>>, pattern: &'a Pattern) {
    match pattern {
        Pattern::Wildcard(..)
        | Pattern::LiteralBool(..)
        | Pattern::LiteralInt(..)
        | Pattern::LiteralString(..)
        | Pattern::LiteralChar(..)
        | Pattern::EnumVariant { .. } => {}
        Pattern::Binding { name, .. } => pending.push(AstEvent::Bind(name)),
        Pattern::EnumVariantTuple { fields, .. } => {
            pending.extend(fields.iter().map(AstEvent::Pattern));
        }
        Pattern::ClassDowncast { binding, .. } => {
            if binding != "_" {
                pending.push(AstEvent::Bind(binding));
            }
        }
    }
}

#[cfg(test)]
mod tests;
