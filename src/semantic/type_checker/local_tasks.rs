//! Local task handles are lexical capabilities, not transferable values.
//! One traversal per callable validates every use, including arguments whose
//! declared signature would erase the concrete handle or callable capture type.
use super::*;
use crate::parser::iter::{AstEvent, AstWalk};
use crate::semantic::builtin_types::{self, BuiltinTypeId as B};

pub(super) fn contains_local_task(ty: &Type) -> bool {
    let mut pending = vec![ty];
    while let Some(ty) = pending.pop() {
        match ty {
            Type::Generic(name, _) if B::from_name(name) == Some(B::LocalTask) => return true,
            Type::Generic(_, args) => pending.extend(args),
            Type::Array(item) | Type::FixedArray(item, _) | Type::Reference(item, _) => {
                pending.push(item)
            }
            Type::Fn(params, output, _) | Type::Closure(params, output, _) => {
                pending.extend(params);
                pending.push(output);
            }
            _ => {}
        }
    }
    false
}

impl TypeChecker {
    pub(super) fn local_task_escape(&mut self, span: Span) {
        self.push(Diagnostic::new(Severity::Error, ErrorCode::E2408,
            "LocalTask handles must remain in their lexical local executor")
            .with_label(Label::primary(span, "this use can escape the owner scope"))
            .with_help("bind and join, join_result, cancel or query is_cancelled inside `local { ... }`; do not return, store, capture or pass the handle"));
    }

    pub(super) fn check_local_task_uses(&mut self, root: AstEvent<'_>) {
        let mut walk = AstWalk::new(root);
        let mut allowed = HashSet::new();
        let mut depth = 0usize;
        while let Some(event) = walk.next() {
            match event {
                AstEvent::Stmt(Stmt::If(stmt)) if local_scope(stmt) => depth += 1,
                AstEvent::ExitStmt(Stmt::If(stmt)) if local_scope(stmt) => depth -= 1,
                AstEvent::Stmt(Stmt::Let(stmt)) if depth != 0 => {
                    // Only direct handles can be aliased; wrapping a handle in
                    // an aggregate or callable would hide its scope lifetime.
                    if self
                        .expr_types
                        .get(&stmt.init.id())
                        .is_some_and(|ty| builtin_types::unary_arg(ty, B::LocalTask).is_some())
                    {
                        allowed.insert(stmt.init.id());
                    }
                }
                AstEvent::Stmt(Stmt::Expr(stmt))
                    if depth != 0 && stmt.expr.spawn_keyword().is_some() =>
                {
                    allowed.insert(stmt.expr.id());
                }
                AstEvent::Lambda(_) => walk.skip_children(),
                AstEvent::Expr(expr) => {
                    // A select join observes readiness inside the same
                    // executor and consumes no handle outside that scope.
                    if depth != 0
                        && let ExprKind::Select { data } = &expr.kind
                    {
                        for case in &data.cases {
                            if let SelectCaseKind::Join { task, .. } = &case.kind {
                                allowed.insert(task.id());
                            }
                        }
                    }
                    if depth != 0
                        && let ExprKind::MethodCall { data } = &expr.kind
                        && data.spawn.is_none()
                        && matches!(
                            self.builtin_calls.candidate(&expr.id()),
                            Some(
                                Intrinsic::TaskJoin
                                    | Intrinsic::TaskJoinResult
                                    | Intrinsic::TaskCancel
                                    | Intrinsic::TaskIsCancelled
                            )
                        )
                    {
                        allowed.insert(data.object.id());
                    }
                    if let Some(ty) = self.expr_types.get(&expr.id())
                        && contains_local_task(ty)
                        && (!allowed.contains(&expr.id())
                            || builtin_types::unary_arg(ty, B::LocalTask).is_none())
                    {
                        self.local_task_escape(expr.span());
                    }
                }
                _ => {}
            }
        }
    }
}

fn local_scope(stmt: &IfStmt) -> bool {
    matches!(&stmt.cond.kind, ExprKind::Call { data } if data.callee == "$local_executor_enter")
}
