//! Source-order recovery exits for lexical task-loan proofs.
pub(crate) use super::check::defer_body_contains_direct_recover as defer_recovers;
use crate::id_collections::{IdMap, IdSet};
use crate::parser::ast::{BodyId, DeferBody, Expr, ExprId, ExprKind, Stmt, Type};
use crate::parser::iter::AstEvent;
use crate::semantic::intrinsics::{BuiltinCalls, FreeBuiltin};

struct Scope<T> {
    callable: usize,
    callable_base: usize,
    recovery: Option<usize>,
    last_recovering_cleanup: Option<usize>,
    cleanup_panics: bool,
    pending: Vec<T>,
    previous_pending: Option<usize>,
}
struct Deferred {
    callable: usize,
    panics: bool,
    captured_call: Option<ExprId>,
    registration_panics: bool,
}

/// Nonempty pending scopes form a linked stack. An escape drains only loan
/// entries, never scans empty ancestors, and visits each entry at most once.
/// Completed loans may remain here: consumers ignore them or compare exit ticks.
pub(crate) struct RecoveryLoans<T> {
    scopes: Vec<Scope<T>>,
    last_pending: Option<usize>,
    lock_bodies: IdSet<BodyId>,
    deferred: Vec<Deferred>,
    loops: Vec<(usize, usize)>,
    #[cfg(test)]
    drain_steps: usize,
}
impl<T> Default for RecoveryLoans<T> {
    fn default() -> Self {
        Self {
            scopes: Vec::new(),
            last_pending: None,
            lock_bodies: IdSet::default(),
            deferred: Vec::new(),
            loops: Vec::new(),
            #[cfg(test)]
            drain_steps: 0,
        }
    }
}
impl<T> RecoveryLoans<T> {
    /// Stores and constructor calls can panic without a call-expression node.
    /// Lock acquisition follows its target operands but precedes the body.
    pub(crate) fn statement_event(&mut self, event: AstEvent<'_>, callable: usize) -> Vec<T> {
        let hazard = match event {
            AstEvent::Stmt(Stmt::While(_) | Stmt::For(_)) => {
                self.loops.push((callable, self.scopes.len()));
                false
            }
            AstEvent::ExitStmt(Stmt::While(_) | Stmt::For(_)) => {
                self.loops.pop().expect("paired loop events");
                false
            }
            AstEvent::ExitStmt(Stmt::Return(_))
            | AstEvent::ExitExpr(Expr {
                kind: ExprKind::TryPropagate { .. },
                ..
            }) => {
                let base = self.scopes.last().map_or(0, |scope| scope.callable_base);
                return self.early_cleanup_exit(callable, base);
            }
            AstEvent::ExitStmt(Stmt::Break(_) | Stmt::Continue(_)) => {
                return self
                    .loops
                    .last()
                    .copied()
                    .filter(|(owner, _)| *owner == callable)
                    .map_or_else(Vec::new, |(_, base)| {
                        self.early_cleanup_exit(callable, base)
                    });
            }
            AstEvent::Stmt(Stmt::Lock(lock)) => {
                self.lock_bodies.insert(lock.body.id);
                false
            }
            AstEvent::Block(block) => self.lock_bodies.remove(&block.id),
            AstEvent::ExitStmt(Stmt::IndexAssign(_) | Stmt::SuperInit(_)) => true,
            AstEvent::ExitStmt(Stmt::FieldAssign(assign)) => {
                !matches!(&assign.object.kind, ExprKind::Var { name } if name == "self")
            }
            _ => false,
        };
        if hazard {
            self.panic_exit(callable)
        } else {
            Vec::new()
        }
    }
    pub(crate) fn enter_scope(&mut self, callable: usize) {
        let parent = self.scopes.last().filter(|s| s.callable == callable);
        let recovery = parent.and_then(|s| s.recovery);
        let callable_base = parent.map_or(self.scopes.len(), |s| s.callable_base);
        let last_recovering_cleanup = parent.and_then(|s| s.last_recovering_cleanup);
        self.scopes.push(Scope {
            callable,
            callable_base,
            recovery,
            last_recovering_cleanup,
            cleanup_panics: false,
            pending: Vec::new(),
            previous_pending: None,
        });
    }
    pub(crate) fn insert(&mut self, loan: T) {
        let depth = self.scopes.len() - 1;
        let scope = &mut self.scopes[depth];
        if scope.pending.is_empty() {
            scope.previous_pending = self.last_pending;
            self.last_pending = Some(depth);
        }
        scope.pending.push(loan);
    }
    pub(crate) fn enter_defer(&mut self, callable: usize, captured_call: Option<ExprId>) {
        self.deferred.push(Deferred {
            callable,
            panics: false,
            captured_call,
            registration_panics: false,
        });
    }
    pub(crate) fn exit_defer(&mut self, recovers: bool, callable: usize) -> Vec<T> {
        let deferred = self.deferred.pop().expect("paired defer events");
        // Direct-call operands execute before registration, unlike a block,
        // match or select body. Apply their escape before installing a handler.
        let escaped = if deferred.registration_panics {
            self.panic_exit(callable)
        } else {
            Vec::new()
        };
        if let Some(parent) = self.deferred.last_mut().filter(|d| d.callable == callable) {
            parent.panics |= deferred.panics;
            return escaped;
        }
        let depth = self.scopes.len() - 1;
        let scope = &mut self.scopes[depth];
        scope.cleanup_panics |= deferred.panics;
        if recovers {
            // An inner handler may decline to recover. Conservatively include
            // the outermost registered handler in this callable's escape path.
            scope.recovery.get_or_insert(depth);
        }
        if scope.cleanup_panics && scope.recovery.is_some() {
            scope.last_recovering_cleanup = Some(depth);
        }
        escaped
    }
    /// Check the cleanup path at the exit, not after later source statements.
    /// The deepest recoverable cleanup is cached on each scope. All active
    /// recoverable cleanups in one callable share its outermost handler, so
    /// finding one in the exited range determines the complete escape range.
    fn early_cleanup_exit(&mut self, callable: usize, base: usize) -> Vec<T> {
        let hazard = self.scopes.last().is_some_and(|scope| {
            scope.callable == callable
                && scope
                    .last_recovering_cleanup
                    .is_some_and(|depth| depth >= base)
        });
        if hazard {
            self.panic_exit(callable)
        } else {
            Vec::new()
        }
    }

    pub(crate) fn expression_panic(&mut self, expr: ExprId, callable: usize) -> Vec<T> {
        if let Some(deferred) = self.deferred.last_mut().filter(|d| d.callable == callable) {
            if deferred.captured_call.is_some_and(|root| root != expr) {
                deferred.registration_panics = true;
            } else {
                deferred.panics = true;
            }
            Vec::new()
        } else {
            self.panic_exit(callable)
        }
    }
    pub(crate) fn panic_exit(&mut self, callable: usize) -> Vec<T> {
        if let Some(deferred) = self.deferred.last_mut().filter(|d| d.callable == callable) {
            deferred.panics = true;
            return Vec::new();
        }
        let Some(target) = self
            .scopes
            .last()
            .filter(|s| s.callable == callable)
            .and_then(|s| s.recovery)
        else {
            return Vec::new();
        };
        let mut escaped = Vec::new();
        #[cfg(test)]
        {
            self.drain_steps += 1;
        }
        while let Some(depth) = self.last_pending.filter(|depth| *depth >= target) {
            #[cfg(test)]
            {
                self.drain_steps += 1;
            }
            let scope = &mut self.scopes[depth];
            self.last_pending = scope.previous_pending.take();
            escaped.append(&mut scope.pending);
        }
        escaped
    }
    pub(crate) fn exit_scope(&mut self, callable: usize) -> Vec<T> {
        let escaped = if self.scopes.last().is_some_and(|s| s.cleanup_panics) {
            self.panic_exit(callable)
        } else {
            Vec::new()
        };
        let depth = self.scopes.len() - 1;
        let scope = self.scopes.pop().expect("paired scope events");
        if self.last_pending == Some(depth) {
            self.last_pending = scope.previous_pending;
        }
        escaped
    }
}

/// Only a direct deferred call stashes its receiver/arguments at registration.
pub(crate) fn captured_call(body: &DeferBody) -> Option<ExprId> {
    match body {
        DeferBody::Expr(expr)
            if matches!(
                expr.kind,
                ExprKind::Call { .. }
                    | ExprKind::MethodCall { .. }
                    | ExprKind::StaticCall { .. }
                    | ExprKind::Print { .. }
            ) =>
        {
            Some(expr.id())
        }
        _ => None,
    }
}

/// Conservative local hazards. Operands are visited separately and spawned
/// bodies execute in another task. Resolved ABI effects exempt known nonpanic
/// builtins; ordinary calls may unwind. Joins are recorded before their failure
/// is propagated, so a completed task's own loan remains discharged.
pub(crate) fn may_panic(
    expr: &Expr,
    types: &IdMap<crate::parser::ast::ExprId, Type>,
    calls: &BuiltinCalls,
) -> bool {
    match &expr.kind {
        ExprKind::Call { data } if data.spawn.is_some() => return false,
        ExprKind::MethodCall { data } if data.spawn.is_some() => return false,
        ExprKind::StaticCall { data } if data.spawn.is_some() => return false,
        _ => {}
    }
    if let ExprKind::StaticCall { data } = &expr.kind
        && let Some(runtime) =
            crate::semantic::intrinsics::builtin_static_constructor(&data.class, &data.method)
    {
        return willow_abi::runtime_symbol(runtime).is_none_or(|symbol| {
            symbol
                .effects()
                .contains(willow_abi::RuntimeEffects::MAY_PANIC)
        });
    }
    if let Some(intrinsic) = calls.get(&expr.id()) {
        return intrinsic
            .runtime_effects()
            .contains(willow_abi::RuntimeEffects::MAY_PANIC);
    }
    if let Some(free) = calls.free(&expr.id()) {
        return match free {
            FreeBuiltin::Recover | FreeBuiltin::Pow | FreeBuiltin::Powf => false,
            other => other
                .runtime()
                .and_then(willow_abi::runtime_symbol)
                .is_none_or(|symbol| {
                    symbol
                        .effects()
                        .contains(willow_abi::RuntimeEffects::MAY_PANIC)
                }),
        };
    }
    potential_failure(expr, Some(types))
}

pub(crate) fn unresolved_may_panic(expr: &Expr) -> bool {
    expr.spawn_keyword().is_none() && potential_failure(expr, None)
}

fn potential_failure(expr: &Expr, types: Option<&IdMap<ExprId, Type>>) -> bool {
    match &expr.kind {
        ExprKind::Call { .. }
        | ExprKind::MethodCall { .. }
        | ExprKind::StaticCall { .. }
        | ExprKind::New { .. }
        | ExprKind::Index { .. }
        | ExprKind::Binary { .. }
        | ExprKind::Unary { .. }
        | ExprKind::FieldAccess { .. }
        | ExprKind::ArrayLiteral { .. }
        | ExprKind::ObjectLiteral { .. }
        | ExprKind::Select { .. }
        | ExprKind::TryPropagate { .. } => true,
        ExprKind::Print { expr: value, .. } => !matches!(
            types.and_then(|t| t.get(&value.id())),
            Some(
                Type::I8
                    | Type::I16
                    | Type::I32
                    | Type::I64
                    | Type::U8
                    | Type::U16
                    | Type::U32
                    | Type::U64
                    | Type::F64
                    | Type::Bool
                    | Type::Char
                    | Type::String
            )
        ),
        _ => false,
    }
}

pub(crate) fn potential_recovery(body: &crate::parser::ast::DeferBody) -> bool {
    let mut found = false;
    super::check::walk_defer_body(body, &mut |_| {}, &mut |e| {
        found |= matches!(&e.kind, ExprKind::Call {data} if data.callee=="recover");
    });
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_loans_drain_once_without_scanning_empty_depths() {
        for depth in [1, 16, 128, 1024] {
            for tasks in [1, 8, 64] {
                let mut flow = RecoveryLoans::default();
                flow.enter_scope(0);
                flow.insert(usize::MAX); // Outside the recovering block.
                flow.enter_scope(0);
                flow.enter_defer(1, None);
                assert!(flow.exit_defer(true, 0).is_empty());
                for task in 0..tasks {
                    flow.insert(task);
                }
                for _ in 0..depth {
                    flow.enter_scope(0);
                }
                assert_eq!(flow.panic_exit(0), (0..tasks).collect::<Vec<_>>());
                for _ in 0..128 {
                    assert!(flow.panic_exit(0).is_empty());
                }
                assert_eq!(flow.drain_steps, 130);
                for _ in 0..depth {
                    assert!(flow.exit_scope(0).is_empty());
                }
                assert!(flow.exit_scope(0).is_empty());
                // Outer task survives the inner recovery and can still be joined.
                assert_eq!(flow.scopes[0].pending, [usize::MAX]);
                eprintln!(
                    "recovery depth={depth} tasks={tasks} panic_points=129 drain_steps={}",
                    flow.drain_steps
                );
            }
        }
    }

    #[test]
    fn recovery_loans_registration_cleanup_and_callable_boundaries() {
        let mut flow = RecoveryLoans::default();
        flow.enter_scope(0);
        flow.insert(0);
        assert!(flow.panic_exit(0).is_empty()); // No registered recovery yet.
        flow.enter_defer(1, None);
        assert!(flow.exit_defer(true, 0).is_empty());
        flow.enter_scope(2); // A closure cannot unwind its creator while constructed.
        assert!(flow.panic_exit(2).is_empty());
        assert!(flow.exit_scope(2).is_empty());
        flow.enter_scope(0);
        flow.enter_defer(1, None);
        assert!(flow.panic_exit(1).is_empty()); // Deferred execution, not registration.
        assert!(flow.exit_defer(false, 0).is_empty());
        assert_eq!(flow.exit_scope(0), [0]); // Cleanup can resume after the outer scope.
        flow.insert(1); // A later task gets its own first-exit proof.
        assert_eq!(flow.panic_exit(0), [1]);
        assert!(flow.exit_scope(0).is_empty());
    }
    #[test]
    fn recovery_loans_early_cleanup_queries_are_independent_of_depth() {
        for depth in [1, 16, 128, 1024] {
            for exits in [1, 16, 128] {
                for tasks in [1, 8, 64] {
                    let mut flow = RecoveryLoans::default();
                    flow.enter_scope(0);
                    flow.enter_defer(1, None);
                    assert!(flow.panic_exit(1).is_empty());
                    assert!(flow.exit_defer(false, 0).is_empty());
                    flow.enter_defer(1, None);
                    assert!(flow.exit_defer(true, 0).is_empty());
                    for task in 0..tasks {
                        flow.insert(task);
                    }
                    for _ in 0..depth {
                        flow.enter_scope(0);
                    }
                    // An inner-loop exit does not run the outer cleanup.
                    assert!(flow.early_cleanup_exit(0, 1).is_empty());
                    assert_eq!(flow.drain_steps, 0);
                    assert_eq!(
                        flow.early_cleanup_exit(0, 0),
                        (0..tasks).collect::<Vec<_>>()
                    );
                    for _ in 1..exits {
                        assert!(flow.early_cleanup_exit(0, 0).is_empty());
                    }
                    assert_eq!(flow.drain_steps, exits + 1);
                    eprintln!(
                        "early cleanup depth={depth} exits={exits} tasks={tasks} drain_steps={}",
                        flow.drain_steps
                    );
                }
            }
        }
    }

    #[test]
    fn recovery_loans_early_cleanup_respects_callable_and_handler_lifetimes() {
        let mut flow = RecoveryLoans::default();
        flow.enter_scope(0);
        flow.enter_defer(1, None);
        assert!(flow.panic_exit(1).is_empty());
        assert!(flow.exit_defer(false, 0).is_empty());
        flow.insert(0);
        flow.enter_scope(0);
        flow.enter_defer(1, None);
        assert!(flow.exit_defer(true, 0).is_empty());
        // The inner handler has gone by the time the outer cleanup executes.
        assert!(flow.early_cleanup_exit(0, 0).is_empty());
        assert!(flow.exit_scope(0).is_empty());
        flow.enter_defer(1, None);
        assert!(flow.exit_defer(true, 0).is_empty());
        flow.enter_scope(2);
        assert!(flow.early_cleanup_exit(2, flow.scopes.len() - 1).is_empty());
        assert!(flow.exit_scope(2).is_empty());
        assert_eq!(flow.early_cleanup_exit(0, 0), [0]);
    }
}
