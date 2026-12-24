//! Shared heap-backed ownership traversal for syntax trees.
use super::ast::*;
use crate::diagnostics::Span;
use crate::parser::ast::ExprKind;
pub(crate) fn placeholder_expr() -> Expr {
    Expr {
        kind: ExprKind::Integer { value: 0 },
        span: Span::dummy(),
        id: ExprId::placeholder(),
    }
}
#[derive(Clone, Copy)]
pub(crate) enum NodeRef<'a> {
    Expr(&'a Expr),
    Stmt(&'a Stmt),
}
pub(crate) enum NodeMut<'a> {
    Expr(&'a mut Expr),
    Stmt(&'a mut Stmt),
}
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) enum NodeOwned {
    Expr(Expr),
    Stmt(Box<Stmt>),
}
fn expr_children<'a>(node: &'a Expr, visit: &mut impl FnMut(NodeRef<'a>)) {
    match node {
        Expr {
            kind: ExprKind::Binary { data: v },
            ..
        } => {
            visit(NodeRef::Expr(&v.lhs));
            visit(NodeRef::Expr(&v.rhs));
        }
        Expr {
            kind: ExprKind::Unary { data: v },
            ..
        } => visit(NodeRef::Expr(&v.expr)),
        Expr {
            kind: ExprKind::Call { data: v },
            ..
        } => {
            for a in &v.args {
                visit(NodeRef::Expr(&a.expr));
            }
        }
        Expr {
            kind: ExprKind::FieldAccess { object: v, .. },
            ..
        }
        | Expr {
            kind: ExprKind::Print { expr: v, .. },
            ..
        }
        | Expr {
            kind: ExprKind::TryPropagate { expr: v },
            ..
        } => visit(NodeRef::Expr(v)),
        Expr {
            kind: ExprKind::MethodCall { data: v },
            ..
        } => {
            visit(NodeRef::Expr(&v.object));
            for a in &v.args {
                visit(NodeRef::Expr(&a.expr));
            }
        }
        Expr {
            kind: ExprKind::StaticCall { data: v },
            ..
        } => {
            for a in &v.args {
                visit(NodeRef::Expr(&a.expr));
            }
        }
        Expr {
            kind: ExprKind::New { data: v },
            ..
        } => {
            for a in &v.args {
                visit(NodeRef::Expr(&a.expr));
            }
        }
        Expr {
            kind: ExprKind::ObjectLiteral { data: v },
            ..
        } => {
            for f in &v.fields {
                visit(NodeRef::Expr(&f.value));
            }
        }
        Expr {
            kind: ExprKind::Select { data: v },
            ..
        } => {
            for c in &v.cases {
                match &c.kind {
                    SelectCaseKind::Recv { channel, .. } => visit(NodeRef::Expr(channel)),
                    SelectCaseKind::Send { channel, value } => {
                        visit(NodeRef::Expr(channel));
                        visit(NodeRef::Expr(value));
                    }
                    SelectCaseKind::Timeout { millis } => visit(NodeRef::Expr(millis)),
                    SelectCaseKind::Join { task, .. } => visit(NodeRef::Expr(task)),
                    SelectCaseKind::Default => {}
                }
                for st in &c.body.stmts {
                    visit(NodeRef::Stmt(st));
                }
            }
        }
        Expr {
            kind: ExprKind::Ternary { data: v },
            ..
        } => {
            visit(NodeRef::Expr(&v.condition));
            visit(NodeRef::Expr(&v.then_expr));
            visit(NodeRef::Expr(&v.else_expr));
        }
        Expr {
            kind: ExprKind::Range { data: v },
            ..
        } => {
            visit(NodeRef::Expr(&v.start));
            visit(NodeRef::Expr(&v.end));
        }
        Expr {
            kind: ExprKind::Lambda { data: v },
            ..
        } => match &v.body {
            LambdaBody::Expr(v) => visit(NodeRef::Expr(v)),
            LambdaBody::Block(b) => {
                for st in &b.stmts {
                    visit(NodeRef::Stmt(st));
                }
            }
        },
        Expr {
            kind: ExprKind::Match { data: v },
            ..
        } => {
            visit(NodeRef::Expr(&v.scrutinee));
            for arm in &v.arms {
                for guard in &arm.guard {
                    visit(NodeRef::Expr(guard.expr()));
                }
                match &arm.body {
                    MatchBody::Expr(v) => visit(NodeRef::Expr(v)),
                    MatchBody::Block(b) => {
                        for st in &b.stmts {
                            visit(NodeRef::Stmt(st));
                        }
                    }
                }
            }
        }
        Expr {
            kind: ExprKind::ArrayLiteral { elements: v },
            ..
        } => {
            for v in v {
                visit(NodeRef::Expr(v));
            }
        }
        Expr {
            kind: ExprKind::Index { array: a, index: b },
            ..
        } => {
            visit(NodeRef::Expr(a));
            visit(NodeRef::Expr(b));
        }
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
    }
}
fn stmt_children<'a>(node: &'a Stmt, visit: &mut impl FnMut(NodeRef<'a>)) {
    match node {
        Stmt::Let(v) => visit(NodeRef::Expr(&v.init)),
        Stmt::Assign(v) => visit(NodeRef::Expr(&v.value)),
        Stmt::FieldAssign(v) => {
            visit(NodeRef::Expr(&v.object));
            visit(NodeRef::Expr(&v.value));
        }
        Stmt::SuperInit(v) => {
            for a in &v.args {
                visit(NodeRef::Expr(&a.expr));
            }
        }
        Stmt::StaticFieldAssign(v) => visit(NodeRef::Expr(&v.value)),
        Stmt::IndexAssign(v) => {
            visit(NodeRef::Expr(&v.array));
            visit(NodeRef::Expr(&v.index));
            visit(NodeRef::Expr(&v.value));
        }
        Stmt::If(v) => {
            visit(NodeRef::Expr(&v.cond));
            for st in &v.then_block.stmts {
                visit(NodeRef::Stmt(st));
            }
            if let Some(b) = &v.else_block {
                for st in &b.stmts {
                    visit(NodeRef::Stmt(st));
                }
            }
        }
        Stmt::While(v) => {
            visit(NodeRef::Expr(&v.cond));
            for e in v.invariants.iter().chain(v.variant.iter()) {
                visit(NodeRef::Expr(e));
            }
            for st in &v.body.stmts {
                visit(NodeRef::Stmt(st));
            }
        }
        Stmt::Defer(v) => match &v.body {
            DeferBody::Expr(v) => visit(NodeRef::Expr(v)),
            DeferBody::Block(b) => {
                for st in &b.stmts {
                    visit(NodeRef::Stmt(st));
                }
            }
        },
        Stmt::Lock(v) => {
            visit(NodeRef::Expr(&v.target));
            for member in &v.additional {
                visit(NodeRef::Expr(&member.target));
            }
            for invariant in &v.invariants {
                visit(NodeRef::Expr(invariant));
            }
            for st in &v.body.stmts {
                visit(NodeRef::Stmt(st));
            }
        }
        Stmt::For(v) => {
            visit(NodeRef::Expr(&v.iterable));
            for e in v.invariants.iter().chain(v.variant.iter()) {
                visit(NodeRef::Expr(e));
            }
            for st in &v.body.stmts {
                visit(NodeRef::Stmt(st));
            }
        }
        Stmt::Return(v) => {
            if let Some(v) = &v.value {
                visit(NodeRef::Expr(v));
            }
        }
        Stmt::Expr(v) => visit(NodeRef::Expr(&v.expr)),
        Stmt::Break(..) | Stmt::Continue(..) => {}
    }
}
impl<'a> NodeRef<'a> {
    /// Visit direct children in field order without temporary allocation.
    /// Immutable and mutable visitors use the same order. The flat wire format
    /// separately groups expressions before statements for compatibility.
    pub(crate) fn for_each_child(self, mut visit: impl FnMut(Self)) {
        match self {
            Self::Expr(v) => expr_children(v, &mut visit),
            Self::Stmt(v) => stmt_children(v, &mut visit),
        }
    }
}
fn expr_children_mut<'a>(node: &'a mut Expr, visit: &mut impl FnMut(NodeMut<'a>)) {
    expr_kind_children_mut(&mut node.kind, visit);
}
fn expr_kind_children_mut<'a>(node: &'a mut ExprKind, visit: &mut impl FnMut(NodeMut<'a>)) {
    match node {
        ExprKind::Binary { data: v } => {
            visit(NodeMut::Expr(&mut v.lhs));
            visit(NodeMut::Expr(&mut v.rhs));
        }
        ExprKind::Unary { data: v } => visit(NodeMut::Expr(&mut v.expr)),
        ExprKind::Call { data: v } => {
            for a in &mut v.args {
                visit(NodeMut::Expr(&mut a.expr));
            }
        }
        ExprKind::FieldAccess { object: v, .. }
        | ExprKind::Print { expr: v, .. }
        | ExprKind::TryPropagate { expr: v } => visit(NodeMut::Expr(v)),
        ExprKind::MethodCall { data: v } => {
            visit(NodeMut::Expr(&mut v.object));
            for a in &mut v.args {
                visit(NodeMut::Expr(&mut a.expr));
            }
        }
        ExprKind::StaticCall { data: v } => {
            for a in &mut v.args {
                visit(NodeMut::Expr(&mut a.expr));
            }
        }
        ExprKind::New { data: v } => {
            for a in &mut v.args {
                visit(NodeMut::Expr(&mut a.expr));
            }
        }
        ExprKind::ObjectLiteral { data: v } => {
            for f in &mut v.fields {
                visit(NodeMut::Expr(&mut f.value));
            }
        }
        ExprKind::Select { data: v } => {
            for c in &mut v.cases {
                match &mut c.kind {
                    SelectCaseKind::Recv { channel, .. } => visit(NodeMut::Expr(channel)),
                    SelectCaseKind::Send { channel, value } => {
                        visit(NodeMut::Expr(channel));
                        visit(NodeMut::Expr(value));
                    }
                    SelectCaseKind::Timeout { millis } => visit(NodeMut::Expr(millis)),
                    SelectCaseKind::Join { task, .. } => visit(NodeMut::Expr(task)),
                    SelectCaseKind::Default => {}
                }
                for st in &mut c.body.stmts {
                    visit(NodeMut::Stmt(st));
                }
            }
        }
        ExprKind::Ternary { data: v } => {
            visit(NodeMut::Expr(&mut v.condition));
            visit(NodeMut::Expr(&mut v.then_expr));
            visit(NodeMut::Expr(&mut v.else_expr));
        }
        ExprKind::Range { data: v } => {
            visit(NodeMut::Expr(&mut v.start));
            visit(NodeMut::Expr(&mut v.end));
        }
        ExprKind::Lambda { data: v } => match &mut v.body {
            LambdaBody::Expr(v) => visit(NodeMut::Expr(v)),
            LambdaBody::Block(b) => {
                for st in &mut b.stmts {
                    visit(NodeMut::Stmt(st));
                }
            }
        },
        ExprKind::Match { data: v } => {
            visit(NodeMut::Expr(&mut v.scrutinee));
            for arm in &mut v.arms {
                for guard in &mut arm.guard {
                    visit(NodeMut::Expr(guard.expr_mut()));
                }
                match &mut arm.body {
                    MatchBody::Expr(v) => visit(NodeMut::Expr(v)),
                    MatchBody::Block(b) => {
                        for st in &mut b.stmts {
                            visit(NodeMut::Stmt(st));
                        }
                    }
                }
            }
        }
        ExprKind::ArrayLiteral { elements: v } => {
            for v in v {
                visit(NodeMut::Expr(v));
            }
        }
        ExprKind::Index { array: a, index: b } => {
            visit(NodeMut::Expr(a));
            visit(NodeMut::Expr(b));
        }
        ExprKind::Integer { .. }
        | ExprKind::Char { .. }
        | ExprKind::Float { .. }
        | ExprKind::Bool { .. }
        | ExprKind::String { .. }
        | ExprKind::Var { .. }
        | ExprKind::StaticField { .. } => {}
    }
}
fn stmt_children_mut<'a>(node: &'a mut Stmt, visit: &mut impl FnMut(NodeMut<'a>)) {
    match node {
        Stmt::Let(v) => visit(NodeMut::Expr(&mut v.init)),
        Stmt::Assign(v) => visit(NodeMut::Expr(&mut v.value)),
        Stmt::FieldAssign(v) => {
            visit(NodeMut::Expr(&mut v.object));
            visit(NodeMut::Expr(&mut v.value));
        }
        Stmt::SuperInit(v) => {
            for a in &mut v.args {
                visit(NodeMut::Expr(&mut a.expr));
            }
        }
        Stmt::StaticFieldAssign(v) => visit(NodeMut::Expr(&mut v.value)),
        Stmt::IndexAssign(v) => {
            visit(NodeMut::Expr(&mut v.array));
            visit(NodeMut::Expr(&mut v.index));
            visit(NodeMut::Expr(&mut v.value));
        }
        Stmt::If(v) => {
            visit(NodeMut::Expr(&mut v.cond));
            for st in &mut v.then_block.stmts {
                visit(NodeMut::Stmt(st));
            }
            if let Some(b) = &mut v.else_block {
                for st in &mut b.stmts {
                    visit(NodeMut::Stmt(st));
                }
            }
        }
        Stmt::While(v) => {
            visit(NodeMut::Expr(&mut v.cond));
            for e in v.invariants.iter_mut().chain(v.variant.iter_mut()) {
                visit(NodeMut::Expr(e));
            }
            for st in &mut v.body.stmts {
                visit(NodeMut::Stmt(st));
            }
        }
        Stmt::Defer(v) => match &mut v.body {
            DeferBody::Expr(v) => visit(NodeMut::Expr(v)),
            DeferBody::Block(b) => {
                for st in &mut b.stmts {
                    visit(NodeMut::Stmt(st));
                }
            }
        },
        Stmt::Lock(v) => {
            visit(NodeMut::Expr(&mut v.target));
            for member in &mut v.additional {
                visit(NodeMut::Expr(&mut member.target));
            }
            for invariant in &mut v.invariants {
                visit(NodeMut::Expr(invariant));
            }
            for st in &mut v.body.stmts {
                visit(NodeMut::Stmt(st));
            }
        }
        Stmt::For(v) => {
            visit(NodeMut::Expr(&mut v.iterable));
            for e in v.invariants.iter_mut().chain(v.variant.iter_mut()) {
                visit(NodeMut::Expr(e));
            }
            for st in &mut v.body.stmts {
                visit(NodeMut::Stmt(st));
            }
        }
        Stmt::Return(v) => {
            if let Some(v) = &mut v.value {
                visit(NodeMut::Expr(v));
            }
        }
        Stmt::Expr(v) => visit(NodeMut::Expr(&mut v.expr)),
        Stmt::Break(..) | Stmt::Continue(..) => {}
    }
}
impl<'a> NodeMut<'a> {
    /// Visit direct children in field order without temporary allocation.
    /// Immutable and mutable visitors use the same order. The flat wire format
    /// separately groups expressions before statements for compatibility.
    pub(crate) fn for_each_child(self, mut visit: impl FnMut(Self)) {
        match self {
            Self::Expr(v) => expr_children_mut(v, &mut visit),
            Self::Stmt(v) => stmt_children_mut(v, &mut visit),
        }
    }
}
// Shell construction is explicit: ordinary Clone always clones a complete tree.
// Container recursion stops at Expr/Stmt slots, so its depth depends only on
// the fixed AST schema, never on input nesting. Metadata keeps its normal Clone.
trait CloneShell: Sized {
    fn clone_shell(&self) -> Self;
}
impl CloneShell for Expr {
    fn clone_shell(&self) -> Self {
        placeholder_expr()
    }
}
impl CloneShell for Stmt {
    fn clone_shell(&self) -> Self {
        Stmt::Break(Span::dummy())
    }
}
impl<T: CloneShell> CloneShell for Box<T> {
    fn clone_shell(&self) -> Self {
        Box::new((**self).clone_shell())
    }
}
impl<T: CloneShell> CloneShell for Vec<T> {
    fn clone_shell(&self) -> Self {
        self.iter().map(CloneShell::clone_shell).collect()
    }
}
impl<T: CloneShell> CloneShell for Option<T> {
    fn clone_shell(&self) -> Self {
        self.as_ref().map(CloneShell::clone_shell)
    }
}
// Exhaustive destructuring forces every added field to be classified as
// metadata or syntax. No struct update syntax may hide a new recursive field.
macro_rules! clone_shell_struct {
    ($ty:ident { metadata: [$($meta:ident),*], syntax: [$($child:ident),*] }) => {
        impl CloneShell for $ty {
            fn clone_shell(&self) -> Self {
                let Self { $($meta,)* $($child,)* } = self;
                Self {
                    $($meta: $meta.clone(),)*
                    $($child: $child.clone_shell(),)*
                }
            }
        }
    };
}
clone_shell_struct!(CallArg {
    metadata: [mode, span],
    syntax: [expr]
});
clone_shell_struct!(Block {
    metadata: [id, span],
    syntax: [stmts]
});
clone_shell_struct!(BinaryExpr {
    metadata: [op],
    syntax: [lhs, rhs]
});
clone_shell_struct!(UnaryExpr {
    metadata: [op],
    syntax: [expr]
});
clone_shell_struct!(CallExpr {
    metadata: [callee, type_args, spawn],
    syntax: [args]
});
clone_shell_struct!(MethodCallExpr {
    metadata: [method, type_args, spawn, chain_start],
    syntax: [object, args]
});
clone_shell_struct!(StaticCallExpr {
    metadata: [
        class,
        type_args,
        method,
        method_type_args,
        method_span,
        spawn
    ],
    syntax: [args]
});
clone_shell_struct!(NewExpr {
    metadata: [class_name, type_args],
    syntax: [args]
});
clone_shell_struct!(ObjectLiteralExpr {
    metadata: [class, type_args],
    syntax: [fields]
});
clone_shell_struct!(ObjectLiteralField {
    metadata: [name, span],
    syntax: [value]
});
clone_shell_struct!(SelectExpr {
    metadata: [],
    syntax: [cases]
});
clone_shell_struct!(SelectCase {
    metadata: [span],
    syntax: [kind, body]
});
clone_shell_struct!(TernaryExpr {
    metadata: [],
    syntax: [condition, then_expr, else_expr]
});
clone_shell_struct!(RangeExpr {
    metadata: [],
    syntax: [start, end]
});
clone_shell_struct!(LambdaExpr {
    metadata: [params, return_type],
    syntax: [body]
});
clone_shell_struct!(MatchExpr {
    metadata: [source, block_arm_tail],
    syntax: [scrutinee, arms]
});
impl CloneShell for Guard {
    fn clone_shell(&self) -> Self {
        match self {
            Self::If(expr) => Self::If(expr.clone_shell()),
            Self::Let(step) => Self::Let(step.clone_shell()),
        }
    }
}
clone_shell_struct!(LetGuard {
    metadata: [pattern, span],
    syntax: [scrutinee]
});
clone_shell_struct!(MatchArm {
    metadata: [pattern, span],
    syntax: [guard, body]
});
clone_shell_struct!(LetStmt {
    metadata: [synthetic_kind, name, mutable, ty, type_span, span],
    syntax: [init]
});
clone_shell_struct!(AssignStmt {
    metadata: [name, span],
    syntax: [value]
});
clone_shell_struct!(FieldAssignStmt {
    metadata: [field, span, target_span],
    syntax: [object, value]
});
clone_shell_struct!(SuperInitStmt {
    metadata: [span],
    syntax: [args]
});
clone_shell_struct!(StaticFieldAssignStmt {
    metadata: [class, field, span],
    syntax: [value]
});
clone_shell_struct!(IndexAssignStmt {
    metadata: [span],
    syntax: [array, index, value]
});
clone_shell_struct!(IfStmt {
    metadata: [span],
    syntax: [cond, then_block, else_block]
});
clone_shell_struct!(WhileStmt {
    metadata: [span],
    syntax: [cond, invariants, variant, body]
});
clone_shell_struct!(DeferStmt {
    metadata: [span],
    syntax: [body]
});
clone_shell_struct!(LockTarget {
    metadata: [mode, target_span, binding, binding_span, mutable],
    syntax: [target]
});
clone_shell_struct!(LockStmt {
    metadata: [
        walk,
        mode,
        target_span,
        binding,
        binding_span,
        mutable,
        span
    ],
    syntax: [target, additional, invariants, body]
});
clone_shell_struct!(ForStmt {
    metadata: [name, name_span, span],
    syntax: [iterable, invariants, variant, body]
});
clone_shell_struct!(ReturnStmt {
    metadata: [span],
    syntax: [value]
});
clone_shell_struct!(ExprStmt {
    metadata: [span],
    syntax: [expr]
});
macro_rules! clone_shell_body {
    ($ty:ident) => {
        impl CloneShell for $ty {
            fn clone_shell(&self) -> Self {
                match self {
                    Self::Expr(expr) => Self::Expr(expr.clone_shell()),
                    Self::Block(block) => Self::Block(block.clone_shell()),
                }
            }
        }
    };
}
clone_shell_body!(LambdaBody);
clone_shell_body!(MatchBody);
clone_shell_body!(DeferBody);
impl CloneShell for SelectCaseKind {
    fn clone_shell(&self) -> Self {
        match self {
            Self::Recv {
                binding,
                channel,
                closed_aware,
            } => Self::Recv {
                binding: binding.clone(),
                channel: channel.clone_shell(),
                closed_aware: *closed_aware,
            },
            Self::Send { channel, value } => Self::Send {
                channel: channel.clone_shell(),
                value: value.clone_shell(),
            },
            Self::Timeout { millis } => Self::Timeout {
                millis: millis.clone_shell(),
            },
            Self::Join {
                binding,
                task,
                cancel_aware,
            } => Self::Join {
                binding: binding.clone(),
                task: task.clone_shell(),
                cancel_aware: *cancel_aware,
            },
            Self::Default => Self::Default,
        }
    }
}
#[cfg(test)]
thread_local! {
    pub(crate) static CLONED_EXPR_NODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
impl Expr {
    pub(super) fn shallow_clone(&self) -> Self {
        #[cfg(test)]
        CLONED_EXPR_NODES.with(|count| count.set(count.get() + 1));
        let kind = match &self.kind {
            ExprKind::Binary { data } => ExprKind::Binary {
                data: data.clone_shell(),
            },
            ExprKind::Unary { data } => ExprKind::Unary {
                data: data.clone_shell(),
            },
            ExprKind::Call { data } => ExprKind::Call {
                data: data.clone_shell(),
            },
            ExprKind::MethodCall { data } => ExprKind::MethodCall {
                data: data.clone_shell(),
            },
            ExprKind::StaticCall { data } => ExprKind::StaticCall {
                data: data.clone_shell(),
            },
            ExprKind::New { data } => ExprKind::New {
                data: data.clone_shell(),
            },
            ExprKind::ObjectLiteral { data } => ExprKind::ObjectLiteral {
                data: data.clone_shell(),
            },
            ExprKind::Ternary { data } => ExprKind::Ternary {
                data: data.clone_shell(),
            },
            ExprKind::Range { data } => ExprKind::Range {
                data: data.clone_shell(),
            },
            ExprKind::Lambda { data } => ExprKind::Lambda {
                data: data.clone_shell(),
            },
            ExprKind::Match { data } => ExprKind::Match {
                data: data.clone_shell(),
            },
            ExprKind::StaticField { data } => ExprKind::StaticField { data: data.clone() },
            ExprKind::Select { data } => ExprKind::Select {
                data: data.clone_shell(),
            },
            ExprKind::Integer { value } => ExprKind::Integer { value: *value },
            ExprKind::Char { value } => ExprKind::Char { value: *value },
            ExprKind::Float { value } => ExprKind::Float { value: *value },
            ExprKind::Bool { value } => ExprKind::Bool { value: *value },
            ExprKind::String { value } => ExprKind::String {
                value: value.clone(),
            },
            ExprKind::Var { name } => ExprKind::Var { name: name.clone() },
            ExprKind::FieldAccess { object, field } => ExprKind::FieldAccess {
                object: object.clone_shell(),
                field: field.clone(),
            },
            ExprKind::Print { expr, newline } => ExprKind::Print {
                expr: expr.clone_shell(),
                newline: *newline,
            },
            ExprKind::TryPropagate { expr } => ExprKind::TryPropagate {
                expr: expr.clone_shell(),
            },
            ExprKind::ArrayLiteral { elements } => ExprKind::ArrayLiteral {
                elements: elements.clone_shell(),
            },
            ExprKind::Index { array, index } => ExprKind::Index {
                array: array.clone_shell(),
                index: index.clone_shell(),
            },
        };
        Self {
            kind,
            span: self.span,
            id: self.id,
        }
    }
}
impl Clone for Expr {
    fn clone(&self) -> Self {
        let mut result = self.shallow_clone();
        clone_descendants(NodeRef::Expr(self), NodeMut::Expr(&mut result));
        result
    }
}
impl Stmt {
    pub(super) fn shallow_clone(&self) -> Self {
        match self {
            Self::Let(v) => Self::Let(v.clone_shell()),
            Self::Assign(v) => Self::Assign(v.clone_shell()),
            Self::FieldAssign(v) => Self::FieldAssign(v.clone_shell()),
            Self::SuperInit(v) => Self::SuperInit(v.clone_shell()),
            Self::StaticFieldAssign(v) => Self::StaticFieldAssign(v.clone_shell()),
            Self::IndexAssign(v) => Self::IndexAssign(v.clone_shell()),
            Self::If(v) => Self::If(v.clone_shell()),
            Self::While(v) => Self::While(v.clone_shell()),
            Self::Break(v) => Self::Break(*v),
            Self::Continue(v) => Self::Continue(*v),
            Self::Defer(v) => Self::Defer(v.clone_shell()),
            Self::Lock(v) => Self::Lock(v.clone_shell()),
            Self::For(v) => Self::For(v.clone_shell()),
            Self::Return(v) => Self::Return(v.clone_shell()),
            Self::Expr(v) => Self::Expr(v.clone_shell()),
        }
    }
}
impl Clone for Stmt {
    fn clone(&self) -> Self {
        let mut result = self.shallow_clone();
        clone_descendants(NodeRef::Stmt(self), NodeMut::Stmt(&mut result));
        result
    }
}
fn clone_descendants(source: NodeRef<'_>, target: NodeMut<'_>) {
    let mut work = vec![(source, target)];
    let mut source_children = Vec::new();
    while let Some((source, target)) = work.pop() {
        source.for_each_child(|child| source_children.push(child));
        let mut children = source_children.drain(..);
        target.for_each_child(|target| {
            let source = children.next().expect("syntax child count");
            match (source, target) {
                (NodeRef::Expr(a), NodeMut::Expr(b)) => {
                    *b = a.shallow_clone();
                    work.push((NodeRef::Expr(a), NodeMut::Expr(b)));
                }
                (NodeRef::Stmt(a), NodeMut::Stmt(b)) => {
                    *b = a.shallow_clone();
                    work.push((NodeRef::Stmt(a), NodeMut::Stmt(b)));
                }
                _ => unreachable!("syntax child kind"),
            }
        });
        assert!(children.next().is_none(), "syntax child count");
    }
}
impl NodeOwned {
    pub(crate) fn as_mut(&mut self) -> NodeMut<'_> {
        match self {
            Self::Expr(v) => NodeMut::Expr(v),
            Self::Stmt(v) => NodeMut::Stmt(v),
        }
    }
}
impl NodeMut<'_> {
    pub(crate) fn take(self) -> NodeOwned {
        match self {
            Self::Expr(v) => NodeOwned::Expr(std::mem::replace(v, placeholder_expr())),
            Self::Stmt(v) => {
                NodeOwned::Stmt(Box::new(std::mem::replace(v, Stmt::Break(Span::dummy()))))
            }
        }
    }
}
fn drain_child(child: NodeMut<'_>, work: &mut Vec<NodeOwned>) {
    // Leaves can drop in place. In particular, do not enqueue placeholders
    // left in detached shells: their normal Drop visits those leaves again.
    match child {
        NodeMut::Expr(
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
            },
        )
        | NodeMut::Stmt(Stmt::Break(..) | Stmt::Continue(..)) => {}
        child => work.push(child.take()),
    }
}
fn drain(root: NodeMut<'_>) {
    let mut work = Vec::new();
    root.for_each_child(|child| drain_child(child, &mut work));
    while let Some(mut node) = work.pop() {
        node.as_mut()
            .for_each_child(|child| drain_child(child, &mut work));
    }
}
impl Drop for ExprKind {
    fn drop(&mut self) {
        let mut work = Vec::new();
        expr_kind_children_mut(self, &mut |child| drain_child(child, &mut work));
        while let Some(mut node) = work.pop() {
            node.as_mut()
                .for_each_child(|child| drain_child(child, &mut work));
        }
    }
}
impl Drop for Stmt {
    fn drop(&mut self) {
        drain(NodeMut::Stmt(self));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::Lexer;
    use crate::parser::Parser;
    fn parse(source: &str) -> Program {
        let tokens = Lexer::new(source).tokenize().unwrap();
        let (program, errors) = Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{errors:?}");
        program
    }
    // Exhaustive matches make adding variants a compile-time coverage decision.
    fn expr_kind(expr: &Expr) -> &'static str {
        match expr {
            Expr {
                kind: ExprKind::Integer { .. },
                ..
            } => "Integer",
            Expr {
                kind: ExprKind::Char { .. },
                ..
            } => "Char",
            Expr {
                kind: ExprKind::Float { .. },
                ..
            } => "Float",
            Expr {
                kind: ExprKind::Bool { .. },
                ..
            } => "Bool",
            Expr {
                kind: ExprKind::String { .. },
                ..
            } => "String",
            Expr {
                kind: ExprKind::Var { .. },
                ..
            } => "Var",
            Expr {
                kind: ExprKind::Binary { .. },
                ..
            } => "Binary",
            Expr {
                kind: ExprKind::Unary { .. },
                ..
            } => "Unary",
            Expr {
                kind: ExprKind::Call { .. },
                ..
            } => "Call",
            Expr {
                kind: ExprKind::FieldAccess { .. },
                ..
            } => "FieldAccess",
            Expr {
                kind: ExprKind::MethodCall { .. },
                ..
            } => "MethodCall",
            Expr {
                kind: ExprKind::StaticCall { .. },
                ..
            } => "StaticCall",
            Expr {
                kind: ExprKind::StaticField { .. },
                ..
            } => "StaticField",
            Expr {
                kind: ExprKind::New { .. },
                ..
            } => "New",
            Expr {
                kind: ExprKind::ObjectLiteral { .. },
                ..
            } => "ObjectLiteral",
            Expr {
                kind: ExprKind::Select { .. },
                ..
            } => "Select",
            Expr {
                kind: ExprKind::Print { .. },
                ..
            } => "Print",
            Expr {
                kind: ExprKind::Ternary { .. },
                ..
            } => "Ternary",
            Expr {
                kind: ExprKind::Range { .. },
                ..
            } => "Range",
            Expr {
                kind: ExprKind::Lambda { .. },
                ..
            } => "Lambda",
            Expr {
                kind: ExprKind::Match { .. },
                ..
            } => "Match",
            Expr {
                kind: ExprKind::TryPropagate { .. },
                ..
            } => "TryPropagate",
            Expr {
                kind: ExprKind::ArrayLiteral { .. },
                ..
            } => "ArrayLiteral",
            Expr {
                kind: ExprKind::Index { .. },
                ..
            } => "Index",
        }
    }
    fn stmt_kind(stmt: &Stmt) -> &'static str {
        match stmt {
            Stmt::Let(..) => "Let",
            Stmt::Assign(..) => "Assign",
            Stmt::FieldAssign(..) => "FieldAssign",
            Stmt::SuperInit(..) => "SuperInit",
            Stmt::StaticFieldAssign(..) => "StaticFieldAssign",
            Stmt::IndexAssign(..) => "IndexAssign",
            Stmt::If(..) => "If",
            Stmt::While(..) => "While",
            Stmt::Break(..) => "Break",
            Stmt::Continue(..) => "Continue",
            Stmt::Defer(..) => "Defer",
            Stmt::Lock(..) => "Lock",
            Stmt::For(..) => "For",
            Stmt::Return(..) => "Return",
            Stmt::Expr(..) => "Expr",
        }
    }
    fn pattern_kind(pattern: &Pattern) -> &'static str {
        match pattern {
            Pattern::Wildcard(..) => "Wildcard",
            Pattern::Binding { .. } => "Binding",
            Pattern::LiteralBool(..) => "LiteralBool",
            Pattern::LiteralInt(..) => "LiteralInt",
            Pattern::LiteralChar(..) => "LiteralChar",
            Pattern::LiteralString(..) => "LiteralString",
            Pattern::EnumVariant { .. } => "EnumVariant",
            Pattern::EnumVariantTuple { .. } => "EnumVariantTuple",
            Pattern::ClassDowncast { .. } => "ClassDowncast",
        }
    }
    #[test]
    fn clone_preserves_every_syntax_variant_and_child_slot() {
        use std::collections::BTreeSet;
        let program = parse(include_str!(
            "../../tests/fixtures/ast_ownership_all_syntax.wi"
        ));
        let cloned = program.clone();
        // Debug derives visit fields independently of ownership and serialization;
        // a child omitted by BOTH ownership visitors must still fail this check.
        assert_eq!(format!("{program:?}"), format!("{cloned:?}"));
        assert_eq!(
            serde_json::to_string(&program).unwrap(),
            serde_json::to_string(&cloned).unwrap()
        );
        let mut exprs = BTreeSet::new();
        let mut stmts = BTreeSet::new();
        let mut patterns = BTreeSet::new();
        let Item::Function(function) = &program.items[0] else {
            panic!("fixture function")
        };
        let mut pending: Vec<_> = function.body.stmts.iter().map(NodeRef::Stmt).collect();
        while let Some(node) = pending.pop() {
            match &node {
                NodeRef::Expr(expr) => {
                    exprs.insert(expr_kind(expr));
                    if let Expr {
                        kind: ExprKind::Match { data: expr },
                        ..
                    } = expr
                    {
                        for arm in &expr.arms {
                            patterns.insert(pattern_kind(&arm.pattern));
                        }
                    }
                }
                NodeRef::Stmt(stmt) => {
                    stmts.insert(stmt_kind(stmt));
                }
            }
            node.for_each_child(|child| pending.push(child));
        }
        assert_eq!(
            exprs,
            BTreeSet::from([
                "Integer",
                "Float",
                "Bool",
                "String",
                "Var",
                "Binary",
                "Unary",
                "Call",
                "FieldAccess",
                "MethodCall",
                "StaticCall",
                "StaticField",
                "New",
                "ObjectLiteral",
                "Select",
                "Ternary",
                "Range",
                "Lambda",
                "Match",
                "TryPropagate",
                "ArrayLiteral",
                "Index"
            ])
        );
        assert_eq!(
            stmts,
            BTreeSet::from([
                "Let",
                "Assign",
                "FieldAssign",
                "SuperInit",
                "StaticFieldAssign",
                "IndexAssign",
                "If",
                "While",
                "Break",
                "Continue",
                "Defer",
                "Lock",
                "For",
                "Return",
                "Expr"
            ])
        );
        assert_eq!(
            patterns,
            BTreeSet::from([
                "Wildcard",
                "Binding",
                "LiteralBool",
                "LiteralInt",
                "LiteralString",
                "EnumVariant",
                "EnumVariantTuple",
                "ClassDowncast"
            ])
        );

        // Container Clone must retain full descendants outside shell construction.
        for stmt in &function.body.stmts {
            match stmt {
                Stmt::Let(value) => {
                    assert_eq!(format!("{value:?}"), format!("{:?}", value.clone()))
                }
                Stmt::Expr(value) => {
                    assert_eq!(format!("{value:?}"), format!("{:?}", value.clone()))
                }
                _ => {}
            }
        }
    }
    #[test]
    fn syntax_ownership_twenty_four_perspectives() {
        let cases = [
            "1",
            "1.5",
            "true",
            "\"text\"",
            "x",
            "1+2",
            "-1",
            "f(1)",
            "x.field",
            "x.method(1)",
            "C::make(1)",
            "C::field",
            "new C(1)",
            "C { field: 1 }",
            "spawn f(task.join())",
            "print(1)",
            "true ? 1 : 2",
            "1..2",
            "|x: i64| x",
            "match x { _ => 1 }",
            "x?",
            "[1,2]",
            "x[1]",
            "println(1)",
        ];
        for expression in cases {
            let program = parse(&format!("fn main() {{ let value = {expression}; }}"));
            let clone = program.clone();
            assert_eq!(
                serde_json::to_string(&program).unwrap(),
                serde_json::to_string(&clone).unwrap(),
                "{expression}"
            );
        }
    }
    #[test]
    fn clone_preserves_spawn_metadata_and_select_completion_modes() {
        let source = "fn main() { let a = spawn f(task.join()); let b = spawn object.method(argument()); let c = spawn Factory::make(argument()); select { let value = a.join() => {} let result = b.join_result() => {} } }";
        let program = parse(source);
        let cloned = program.clone();
        assert_eq!(format!("{program:?}"), format!("{cloned:?}"));
        let Item::Function(function) = &cloned.items[0] else {
            panic!("expected function")
        };
        let mut starts = Vec::new();
        let mut completion_modes = Vec::new();
        let mut pending = function
            .body
            .stmts
            .iter()
            .map(NodeRef::Stmt)
            .collect::<Vec<_>>();
        while let Some(node) = pending.pop() {
            if let NodeRef::Expr(expr) = &node {
                let spawn = match expr {
                    Expr {
                        kind: ExprKind::Call { data: call },
                        ..
                    } => call.spawn,
                    Expr {
                        kind: ExprKind::MethodCall { data: call },
                        ..
                    } => call.spawn,
                    Expr {
                        kind: ExprKind::StaticCall { data: call },
                        ..
                    } => call.spawn,
                    _ => None,
                };
                if let Some(span) = spawn {
                    assert_eq!(&source[span.start..span.end], "spawn");
                    starts.push(span.start);
                }
                if let Expr {
                    kind: ExprKind::Select { data: select },
                    ..
                } = expr
                {
                    for case in &select.cases {
                        if let SelectCaseKind::Join { cancel_aware, .. } = &case.kind {
                            completion_modes.push(*cancel_aware);
                        }
                    }
                }
            }
            node.for_each_child(|child| pending.push(child));
        }
        assert_eq!(starts.len(), 3, "each spawned call is visited exactly once");
        starts.sort_unstable();
        starts.dedup();
        assert_eq!(
            starts.len(),
            3,
            "each distinct call retains its own spawn span"
        );
        assert_eq!(completion_modes, [false, true]);
        assert_eq!(
            serde_json::to_string(&program).unwrap(),
            serde_json::to_string(&cloned).unwrap()
        );
    }

    #[test]
    fn syntax_clone_drop_fifty_thousand_mixed_nodes_on_one_mib() {
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(|| {
                let span = Span::dummy();
                let mut expr = placeholder_expr();
                for index in 0..50_000 {
                    expr = match index % 4 {
                        0 => Expr {
                            kind: ExprKind::Print {
                                expr: Box::new(expr),
                                newline: false,
                            },
                            span,
                            id: ExprId::fresh(),
                        },
                        1 => Expr {
                            kind: ExprKind::ArrayLiteral {
                                elements: vec![expr],
                            },
                            span,
                            id: ExprId::fresh(),
                        },
                        2 => Expr {
                            kind: ExprKind::Lambda {
                                data: Box::new(LambdaExpr {
                                    params: vec![],
                                    return_type: None,
                                    body: LambdaBody::Block(Block {
                                        id: crate::parser::ast::BodyId::fresh(),
                                        stmts: vec![Stmt::Return(ReturnStmt {
                                            value: Some(expr),
                                            span,
                                        })],
                                        span,
                                    }),
                                }),
                            },
                            span,
                            id: ExprId::fresh(),
                        },
                        _ => Expr {
                            kind: ExprKind::Index {
                                array: Box::new(expr),
                                index: Box::new(placeholder_expr()),
                            },
                            span,
                            id: ExprId::fresh(),
                        },
                    };
                }
                let clone = expr.clone();
                assert_eq!(expr.id(), clone.id());
                drop(expr);
                drop(clone);
                let mut stmt = Stmt::Break(span);
                for _ in 0..50_000 {
                    stmt = Stmt::While(WhileStmt {
                        invariants: Vec::new(),
                        variant: None,
                        cond: placeholder_expr(),
                        body: Block {
                            id: crate::parser::ast::BodyId::fresh(),
                            stmts: vec![stmt],
                            span,
                        },
                        span,
                    });
                }
                drop(stmt.clone());
                drop(stmt);
            })
            .unwrap()
            .join()
            .unwrap();
    }
    #[test]
    fn child_visits_scale_with_edges() {
        for size in [64, 256, 1024, 4096] {
            for fanout in [false, true] {
                let mut root = placeholder_expr();
                if fanout {
                    root = Expr {
                        kind: ExprKind::ArrayLiteral {
                            elements: (0..size).map(|_| placeholder_expr()).collect(),
                        },
                        span: Span::dummy(),
                        id: ExprId::fresh(),
                    };
                } else {
                    for _ in 0..size {
                        root = Expr {
                            kind: ExprKind::Print {
                                expr: Box::new(root),
                                newline: false,
                            },
                            span: Span::dummy(),
                            id: ExprId::fresh(),
                        };
                    }
                }
                for repetition in 0..3 {
                    let mut immutable_edges = 0;
                    let mut pending = vec![NodeRef::Expr(&root)];
                    while let Some(node) = pending.pop() {
                        node.for_each_child(|child| {
                            immutable_edges += 1;
                            pending.push(child);
                        });
                    }
                    let mut mutable_edges = 0;
                    let mut pending = vec![NodeMut::Expr(&mut root)];
                    while let Some(node) = pending.pop() {
                        node.for_each_child(|child| {
                            mutable_edges += 1;
                            pending.push(child);
                        });
                    }
                    assert_eq!((immutable_edges, mutable_edges), (size, size));
                    let clone = root.clone();
                    let mut cloned_edges = 0;
                    let mut pending = vec![NodeRef::Expr(&clone)];
                    while let Some(node) = pending.pop() {
                        node.for_each_child(|child| {
                            cloned_edges += 1;
                            pending.push(child);
                        });
                    }
                    assert_eq!(cloned_edges, size);
                    if repetition == 2 {
                        println!(
                            "size={size} fanout={fanout} repeats=3 source_edges={immutable_edges} mutable_edges={mutable_edges} clone_edges={cloned_edges}"
                        );
                    }
                }
            }
        }
    }

    /// Parse and drop one source on its own 1 MiB thread. The thread name
    /// carries the nesting shape, so a stack overflow names its grammar edge.
    fn parse_on_one_mib(shape: &str, source: String) {
        std::thread::Builder::new()
            .name(format!("nested grammar `{shape}`"))
            .stack_size(1024 * 1024)
            .spawn(move || drop(parse(&source)))
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn parser_nested_grammar_uses_one_mib_stack() {
        for (prefix, suffix) in [
            ("(", ")"),
            ("f(", ")"),
            ("[", "]"),
            ("new C(", ")"),
            ("x.m(", ")"),
            ("match x { _ => ", " }"),
            ("|| { return ", "; }"),
            ("true ? 1 : ", ""),
        ] {
            let expression = format!("{}1{}", prefix.repeat(5_000), suffix.repeat(5_000));
            parse_on_one_mib(prefix, format!("fn main() {{ let x = {expression}; }}"));
        }
        // Every statement block nesting shape, including `if let`
        // scrutinees that recurse through parse_let_head.
        for (prefix, suffix) in [
            ("if true {", "}"),
            ("if true {} else {", "}"),
            ("if let x = 1 {", "}"),
            ("while let x = 1 {", "}"),
            ("if let x = match 1 { _ => { ", "} } {}"),
        ] {
            let body = format!("{}return;{}", prefix.repeat(5_000), suffix.repeat(5_000));
            parse_on_one_mib(prefix, format!("fn main() {{{body}}}"));
        }
        for (prefix, suffix) in [("Array<", ">"), ("fn() -> ", ""), ("fn(", ") -> i64")] {
            let ty = format!("{}i64{}", prefix.repeat(10_000), suffix.repeat(10_000));
            parse_on_one_mib(prefix, format!("fn f(x: {ty}) {{}}"));
        }
    }
}
