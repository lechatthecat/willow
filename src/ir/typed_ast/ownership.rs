//! Heap continuations for owned HIR trees. Keep both expression and statement
//! edges here: lambda, match and select bodies cross between the two kinds.
use super::*;

fn empty_expr() -> HirExpr {
    HirExpr {
        kind: HirExprKind::Int(0),
        ty: Type::Void,
        span: Span::dummy(),
    }
}
fn empty_stmt() -> HirStmt {
    HirStmt::Break {
        span: Span::dummy(),
    }
}
fn expr_slots(len: usize) -> Vec<HirExpr> {
    (0..len).map(|_| empty_expr()).collect()
}
fn stmt_slots(len: usize) -> Vec<HirStmt> {
    (0..len).map(|_| empty_stmt()).collect()
}

pub(crate) enum NodeRef<'a> {
    Expr(&'a HirExpr),
    Stmt(&'a HirStmt),
}
impl<'a> NodeRef<'a> {
    pub(crate) fn children(&self) -> Vec<Self> {
        match self {
            Self::Expr(expr) => expr_children(expr),
            Self::Stmt(stmt) => stmt_children(stmt),
        }
    }
}
enum NodeMut<'a> {
    Expr(&'a mut HirExpr),
    Stmt(&'a mut HirStmt),
}
#[expect(
    clippy::large_enum_variant,
    reason = "The iterative ownership walk moves expressions inline without allocating a box per expression"
)]
enum Owned {
    Expr(HirExpr),
    Stmt(Box<HirStmt>),
}

impl Clone for HirExpr {
    fn clone(&self) -> Self {
        let mut out = empty_expr();
        copy_tree(NodeRef::Expr(self), NodeMut::Expr(&mut out));
        out
    }
}
impl Clone for HirStmt {
    fn clone(&self) -> Self {
        let mut out = empty_stmt();
        copy_tree(NodeRef::Stmt(self), NodeMut::Stmt(&mut out));
        out
    }
}
fn copy_tree(source: NodeRef<'_>, target: NodeMut<'_>) {
    let mut pending = vec![(source, target)];
    while let Some((source, target)) = pending.pop() {
        match (source, target) {
            (NodeRef::Expr(source), NodeMut::Expr(target)) => {
                *target = shallow_expr(source);
                pending.extend(
                    expr_children(source)
                        .into_iter()
                        .zip(expr_children_mut(target)),
                );
            }
            (NodeRef::Stmt(source), NodeMut::Stmt(target)) => {
                *target = shallow_stmt(source);
                pending.extend(
                    stmt_children(source)
                        .into_iter()
                        .zip(stmt_children_mut(target)),
                );
            }
            _ => unreachable!("HIR child inventory preserves node kinds"),
        }
    }
}
impl Drop for HirExpr {
    fn drop(&mut self) {
        let mut pending = Vec::new();
        detach(expr_children_mut(self), &mut pending);
        drain(pending);
    }
}
impl Drop for HirStmt {
    fn drop(&mut self) {
        let mut pending = Vec::new();
        detach(stmt_children_mut(self), &mut pending);
        drain(pending);
    }
}
fn detach(children: Vec<NodeMut<'_>>, pending: &mut Vec<Owned>) {
    for child in children {
        pending.push(match child {
            NodeMut::Expr(expr) => Owned::Expr(std::mem::replace(expr, empty_expr())),
            NodeMut::Stmt(stmt) => Owned::Stmt(Box::new(std::mem::replace(stmt, empty_stmt()))),
        });
    }
}
fn drain(mut pending: Vec<Owned>) {
    while let Some(mut node) = pending.pop() {
        match &mut node {
            Owned::Expr(expr) => detach(expr_children_mut(expr), &mut pending),
            Owned::Stmt(stmt) => detach(stmt_children_mut(stmt), &mut pending),
        }
        // Every outgoing edge is now a leaf. Destruction of the shell cannot
        // recurse beyond its immediate children, regardless of source depth.
    }
}

fn shallow_expr(source: &HirExpr) -> HirExpr {
    let kind = match &source.kind {
        HirExprKind::Int(value) => HirExprKind::Int(*value),
        HirExprKind::Float(value) => HirExprKind::Float(*value),
        HirExprKind::Bool(value) => HirExprKind::Bool(*value),
        HirExprKind::Str(value) => HirExprKind::Str(value.clone()),
        HirExprKind::StaticArray(value) => HirExprKind::StaticArray(value.clone()),
        HirExprKind::Var(value) => HirExprKind::Var(*value),
        HirExprKind::Storage(value) => HirExprKind::Storage(*value),
        HirExprKind::FnRef(value) => HirExprKind::FnRef(*value),
        HirExprKind::Binary { op, lhs: _, rhs: _ } => HirExprKind::Binary {
            op: op.clone(),
            lhs: Box::new(empty_expr()),
            rhs: Box::new(empty_expr()),
        },
        HirExprKind::Unary { op, operand: _ } => HirExprKind::Unary {
            op: op.clone(),
            operand: Box::new(empty_expr()),
        },
        HirExprKind::Invoke { name, args, .. } => HirExprKind::Invoke {
            name: *name,
            callee: Box::new(empty_expr()),
            args: expr_slots(args.len()),
        },
        HirExprKind::Call {
            callee,
            binding,
            args,
        } => HirExprKind::Call {
            binding: *binding,
            callee: *callee,
            args: expr_slots(args.len()),
        },
        HirExprKind::Print {
            values,
            newline,
            stderr,
        } => HirExprKind::Print {
            values: expr_slots(values.len()),
            newline: *newline,
            stderr: *stderr,
        },
        HirExprKind::Array { elements } => HirExprKind::Array {
            elements: expr_slots(elements.len()),
        },
        HirExprKind::Index { array: _, index: _ } => HirExprKind::Index {
            array: Box::new(empty_expr()),
            index: Box::new(empty_expr()),
        },
        HirExprKind::Ternary {
            condition: _,
            then_expr: _,
            else_expr: _,
        } => HirExprKind::Ternary {
            condition: Box::new(empty_expr()),
            then_expr: Box::new(empty_expr()),
            else_expr: Box::new(empty_expr()),
        },
        HirExprKind::New { class, args } => HirExprKind::New {
            class: *class,
            args: expr_slots(args.len()),
        },
        HirExprKind::FieldAccess { object: _, field } => HirExprKind::FieldAccess {
            object: Box::new(empty_expr()),
            field: field.clone(),
        },
        HirExprKind::MethodCall {
            object: _,
            method,
            args,
            super_class,
            builtin,
        } => HirExprKind::MethodCall {
            builtin: *builtin,
            object: Box::new(empty_expr()),
            method: method.clone(),
            args: expr_slots(args.len()),
            super_class: *super_class,
        },
        HirExprKind::ObjectLiteral { class, fields } => HirExprKind::ObjectLiteral {
            class: *class,
            fields: fields
                .iter()
                .map(|(name, _)| (name.clone(), empty_expr()))
                .collect(),
        },
        HirExprKind::StaticField { class, field } => HirExprKind::StaticField {
            class: *class,
            field: field.clone(),
        },
        HirExprKind::StaticCall {
            class,
            method,
            args,
        } => HirExprKind::StaticCall {
            class: *class,
            method: method.clone(),
            args: expr_slots(args.len()),
        },
        HirExprKind::ReferenceArg { place: _ } => HirExprKind::ReferenceArg {
            place: Box::new(empty_expr()),
        },
        HirExprKind::Range { start: _, end: _ } => HirExprKind::Range {
            start: Box::new(empty_expr()),
            end: Box::new(empty_expr()),
        },
        HirExprKind::Spawn { call: _ } => HirExprKind::Spawn {
            call: Box::new(empty_expr()),
        },
        HirExprKind::TryPropagate { inner: _ } => HirExprKind::TryPropagate {
            inner: Box::new(empty_expr()),
        },
        HirExprKind::Lambda {
            locals,
            id,
            params,
            captures,
            body,
        } => HirExprKind::Lambda {
            locals: locals.clone(),
            id: *id,
            params: params.clone(),
            captures: captures.clone(),
            body: stmt_slots(body.len()),
        },
        HirExprKind::Match { scrutinee: _, arms } => HirExprKind::Match {
            scrutinee: Box::new(empty_expr()),
            arms: arms
                .iter()
                .map(|arm| HirMatchArm {
                    pattern: arm.pattern.clone(),
                    guard: arm
                        .guard
                        .iter()
                        .map(|step| step.with_expr(empty_expr()))
                        .collect(),
                    body: stmt_slots(arm.body.len()),
                    ty: arm.ty.clone(),
                    span: arm.span,
                })
                .collect(),
        },
        HirExprKind::Select { cases } => HirExprKind::Select {
            cases: cases
                .iter()
                .map(|case| HirSelectCase {
                    kind: shallow_case(&case.kind),
                    body: stmt_slots(case.body.len()),
                    span: case.span,
                })
                .collect(),
        },
    };
    HirExpr {
        kind,
        ty: source.ty.clone(),
        span: source.span,
    }
}

fn shallow_case(source: &HirSelectCaseKind) -> HirSelectCaseKind {
    match source {
        HirSelectCaseKind::Recv {
            binding,
            closed_aware,
            ..
        } => HirSelectCaseKind::Recv {
            binding: *binding,
            channel: empty_expr(),
            closed_aware: *closed_aware,
        },
        HirSelectCaseKind::Send { .. } => HirSelectCaseKind::Send {
            channel: empty_expr(),
            value: empty_expr(),
        },
        HirSelectCaseKind::Timeout { .. } => HirSelectCaseKind::Timeout {
            millis: empty_expr(),
        },
        HirSelectCaseKind::Join {
            binding,
            cancel_aware,
            ..
        } => HirSelectCaseKind::Join {
            binding: *binding,
            task: empty_expr(),
            cancel_aware: *cancel_aware,
        },
        HirSelectCaseKind::Default => HirSelectCaseKind::Default,
    }
}

fn shallow_stmt(source: &HirStmt) -> HirStmt {
    match source {
        HirStmt::Expr(_) => HirStmt::Expr(empty_expr()),
        HirStmt::Let {
            name,
            mutable,
            ty,
            value: _,
            span,
        } => HirStmt::Let {
            name: *name,
            mutable: *mutable,
            ty: ty.clone(),
            value: empty_expr(),
            span: *span,
        },
        HirStmt::Assign {
            name,
            value: _,
            span,
        } => HirStmt::Assign {
            name: *name,
            value: empty_expr(),
            span: *span,
        },
        HirStmt::If {
            exits,
            cond: _,
            then_branch,
            else_branch,
            span,
        } => HirStmt::If {
            exits: *exits,
            cond: empty_expr(),
            then_branch: stmt_slots(then_branch.len()),
            else_branch: else_branch.as_ref().map(|body| stmt_slots(body.len())),
            span: *span,
        },
        HirStmt::While {
            cond: _,
            body,
            span,
        } => HirStmt::While {
            cond: empty_expr(),
            body: stmt_slots(body.len()),
            span: *span,
        },
        HirStmt::Return { value, span } => HirStmt::Return {
            value: value.as_ref().map(|_| empty_expr()),
            span: *span,
        },
        HirStmt::Break { span } => HirStmt::Break { span: *span },
        HirStmt::Continue { span } => HirStmt::Continue { span: *span },
        HirStmt::Defer { id, body, span } => HirStmt::Defer {
            id: *id,
            body: match body {
                HirDeferBody::Expr(_) => HirDeferBody::Expr(empty_expr()),
                HirDeferBody::Block(body) => HirDeferBody::Block(stmt_slots(body.len())),
            },
            span: *span,
        },
        HirStmt::Lock {
            walk,
            additional,
            mode,
            target: _,
            binding,
            mutable,
            body,
            span,
        } => HirStmt::Lock {
            walk: *walk,
            additional: additional
                .iter()
                .map(|m| HirLockTarget {
                    mode: m.mode,
                    target: empty_expr(),
                    binding: m.binding,
                    mutable: m.mutable,
                })
                .collect(),
            mode: *mode,
            target: empty_expr(),
            binding: *binding,
            mutable: *mutable,
            body: stmt_slots(body.len()),
            span: *span,
        },
        HirStmt::For {
            name,
            iterable: _,
            body,
            span,
        } => HirStmt::For {
            name: *name,
            iterable: empty_expr(),
            body: stmt_slots(body.len()),
            span: *span,
        },
        HirStmt::FieldAssign {
            object: _,
            field,
            value: _,
            span,
        } => HirStmt::FieldAssign {
            object: empty_expr(),
            field: field.clone(),
            value: empty_expr(),
            span: *span,
        },
        HirStmt::IndexAssign {
            array: _,
            index: _,
            value: _,
            span,
        } => HirStmt::IndexAssign {
            array: empty_expr(),
            index: empty_expr(),
            value: empty_expr(),
            span: *span,
        },
        HirStmt::StaticFieldAssign {
            class,
            field,
            value: _,
            span,
        } => HirStmt::StaticFieldAssign {
            class: *class,
            field: field.clone(),
            value: empty_expr(),
            span: *span,
        },
        HirStmt::SuperInit { args, span } => HirStmt::SuperInit {
            args: expr_slots(args.len()),
            span: *span,
        },
    }
}

/// Mutable child edges of HIR nodes. Ownership walks flatten statement lists,
/// while analyses that care about cleanup boundaries can enter them as scopes.
pub(crate) enum Siblings<'a> {
    Exprs(&'a mut [HirExpr]),
    Fields(&'a mut [(String, HirExpr)]),
    Guards(&'a mut [HirGuard]),
    Locks(&'a mut [HirLockTarget]),
    Arms(&'a mut [HirMatchArm]),
    Cases(&'a mut [HirSelectCase]),
}

pub(crate) trait ChildrenMut<'a> {
    fn expr(&mut self, child: &'a mut HirExpr);
    fn siblings(&mut self, siblings: Siblings<'a>);
    fn arm(&mut self, arm: &'a mut HirMatchArm) {
        self.siblings(Siblings::Guards(&mut arm.guard));
        self.block(&mut arm.body);
    }
    fn case(&mut self, case: &'a mut HirSelectCase) {
        match &mut case.kind {
            HirSelectCaseKind::Recv { channel, .. } => self.expr(channel),
            HirSelectCaseKind::Send { channel, value } => {
                self.expr(channel);
                self.expr(value);
            }
            HirSelectCaseKind::Timeout { millis } => self.expr(millis),
            HirSelectCaseKind::Join { task, .. } => self.expr(task),
            HirSelectCaseKind::Default => {}
        }
        self.block(&mut case.body);
    }
    fn block(&mut self, children: &'a mut [HirStmt]);
}

impl<'a> ChildrenMut<'a> for Vec<NodeMut<'a>> {
    fn expr(&mut self, child: &'a mut HirExpr) {
        self.push(NodeMut::Expr(child));
    }
    fn siblings(&mut self, siblings: Siblings<'a>) {
        match siblings {
            Siblings::Exprs(items) => self.extend(items.iter_mut().map(NodeMut::Expr)),
            Siblings::Fields(items) => self.extend(items.iter_mut().map(|(_, e)| NodeMut::Expr(e))),
            Siblings::Guards(items) => {
                self.extend(items.iter_mut().map(|g| NodeMut::Expr(g.expr_mut())))
            }
            Siblings::Locks(items) => {
                self.extend(items.iter_mut().map(|l| NodeMut::Expr(&mut l.target)))
            }
            Siblings::Arms(items) => items.iter_mut().for_each(|arm| self.arm(arm)),
            Siblings::Cases(items) => items.iter_mut().for_each(|case| self.case(case)),
        }
    }
    fn block(&mut self, children: &'a mut [HirStmt]) {
        self.extend(children.iter_mut().map(NodeMut::Stmt));
    }
}

fn expr_children_mut(source: &mut HirExpr) -> Vec<NodeMut<'_>> {
    let mut out = Vec::new();
    visit_expr_children_mut(&mut source.kind, &mut out);
    out
}

pub(crate) fn visit_expr_children_mut<'a>(
    source: &'a mut HirExprKind,
    out: &mut impl ChildrenMut<'a>,
) {
    match source {
        HirExprKind::Binary { lhs, rhs, .. } => {
            out.expr(lhs);
            out.expr(rhs);
        }
        HirExprKind::Unary { operand, .. } => {
            out.expr(operand);
        }
        HirExprKind::Invoke { callee, args, .. } => {
            out.expr(callee);
            out.siblings(Siblings::Exprs(args));
        }
        HirExprKind::Call { args, .. }
        | HirExprKind::New { args, .. }
        | HirExprKind::StaticCall { args, .. } => {
            out.siblings(Siblings::Exprs(args));
        }
        HirExprKind::Print { values, .. } => {
            out.siblings(Siblings::Exprs(values));
        }
        HirExprKind::Array { elements } => {
            out.siblings(Siblings::Exprs(elements));
        }
        HirExprKind::Index { array, index } => {
            out.expr(array);
            out.expr(index);
        }
        HirExprKind::Ternary {
            condition,
            then_expr,
            else_expr,
        } => {
            out.expr(condition);
            out.expr(then_expr);
            out.expr(else_expr);
        }
        HirExprKind::FieldAccess { object, .. } => {
            out.expr(object);
        }
        HirExprKind::MethodCall { object, args, .. } => {
            out.expr(object);
            out.siblings(Siblings::Exprs(args));
        }
        HirExprKind::ObjectLiteral { fields, .. } => {
            out.siblings(Siblings::Fields(fields));
        }
        HirExprKind::Int(..)
        | HirExprKind::Float(..)
        | HirExprKind::Bool(..)
        | HirExprKind::StaticArray(_)
        | HirExprKind::Str(..)
        | HirExprKind::Var(..)
        | HirExprKind::Storage(..)
        | HirExprKind::FnRef(..)
        | HirExprKind::StaticField { .. } => {}
        HirExprKind::ReferenceArg { place } => {
            out.expr(place);
        }
        HirExprKind::Range { start, end } => {
            out.expr(start);
            out.expr(end);
        }
        HirExprKind::Spawn { call } => {
            out.expr(call);
        }
        HirExprKind::TryPropagate { inner } => {
            out.expr(inner);
        }
        HirExprKind::Lambda { body, .. } => {
            out.block(body);
        }
        HirExprKind::Match { scrutinee, arms } => {
            out.expr(scrutinee);
            out.siblings(Siblings::Arms(arms));
        }
        HirExprKind::Select { cases } => {
            out.siblings(Siblings::Cases(cases));
        }
    }
}

fn expr_children(source: &HirExpr) -> Vec<NodeRef<'_>> {
    let mut out = Vec::new();
    match &source.kind {
        HirExprKind::Binary { lhs, rhs, .. } => {
            out.push(NodeRef::Expr(lhs));
            out.push(NodeRef::Expr(rhs));
        }
        HirExprKind::Unary { operand, .. } => {
            out.push(NodeRef::Expr(operand));
        }
        HirExprKind::Invoke { callee, args, .. } => {
            out.push(NodeRef::Expr(callee));
            out.extend(args.iter().map(NodeRef::Expr));
        }
        HirExprKind::Call { args, .. }
        | HirExprKind::New { args, .. }
        | HirExprKind::StaticCall { args, .. } => {
            out.extend(args.iter().map(NodeRef::Expr));
        }
        HirExprKind::Print { values, .. } => {
            out.extend(values.iter().map(NodeRef::Expr));
        }
        HirExprKind::Array { elements } => {
            out.extend(elements.iter().map(NodeRef::Expr));
        }
        HirExprKind::Index { array, index } => {
            out.push(NodeRef::Expr(array));
            out.push(NodeRef::Expr(index));
        }
        HirExprKind::Ternary {
            condition,
            then_expr,
            else_expr,
        } => {
            out.push(NodeRef::Expr(condition));
            out.push(NodeRef::Expr(then_expr));
            out.push(NodeRef::Expr(else_expr));
        }
        HirExprKind::FieldAccess { object, .. } => {
            out.push(NodeRef::Expr(object));
        }
        HirExprKind::MethodCall { object, args, .. } => {
            out.push(NodeRef::Expr(object));
            out.extend(args.iter().map(NodeRef::Expr));
        }
        HirExprKind::ObjectLiteral { fields, .. } => {
            out.extend(fields.iter().map(|(_, e)| NodeRef::Expr(e)));
        }
        HirExprKind::Int(..)
        | HirExprKind::Float(..)
        | HirExprKind::Bool(..)
        | HirExprKind::StaticArray(_)
        | HirExprKind::Str(..)
        | HirExprKind::Var(..)
        | HirExprKind::Storage(..)
        | HirExprKind::FnRef(..)
        | HirExprKind::StaticField { .. } => {}
        HirExprKind::ReferenceArg { place } => {
            out.push(NodeRef::Expr(place));
        }
        HirExprKind::Range { start, end } => {
            out.push(NodeRef::Expr(start));
            out.push(NodeRef::Expr(end));
        }
        HirExprKind::Spawn { call } => {
            out.push(NodeRef::Expr(call));
        }
        HirExprKind::TryPropagate { inner } => {
            out.push(NodeRef::Expr(inner));
        }
        HirExprKind::Lambda { body, .. } => {
            out.extend(body.iter().map(NodeRef::Stmt));
        }
        HirExprKind::Match { scrutinee, arms } => {
            out.push(NodeRef::Expr(scrutinee));
            for arm in arms {
                out.extend(arm.guard.iter().map(|step| NodeRef::Expr(step.expr())));
                out.extend(arm.body.iter().map(NodeRef::Stmt));
            }
        }
        HirExprKind::Select { cases } => {
            for case in cases {
                match &case.kind {
                    HirSelectCaseKind::Recv { channel, .. } => out.push(NodeRef::Expr(channel)),
                    HirSelectCaseKind::Send { channel, value } => {
                        out.push(NodeRef::Expr(channel));
                        out.push(NodeRef::Expr(value));
                    }
                    HirSelectCaseKind::Timeout { millis } => out.push(NodeRef::Expr(millis)),
                    HirSelectCaseKind::Join { task, .. } => out.push(NodeRef::Expr(task)),
                    HirSelectCaseKind::Default => {}
                }
                out.extend(case.body.iter().map(NodeRef::Stmt));
            }
        }
    }
    out
}

fn stmt_children_mut(source: &mut HirStmt) -> Vec<NodeMut<'_>> {
    let mut out = Vec::new();
    visit_stmt_children_mut(source, &mut out);
    out
}

pub(crate) fn visit_stmt_children_mut<'a>(source: &'a mut HirStmt, out: &mut impl ChildrenMut<'a>) {
    match source {
        HirStmt::Expr(expr) => out.expr(expr),
        HirStmt::Let { value, .. }
        | HirStmt::Assign { value, .. }
        | HirStmt::StaticFieldAssign { value, .. } => {
            out.expr(value);
        }
        HirStmt::If {
            cond,
            then_branch,
            else_branch,
            ..
        } => {
            out.expr(cond);
            out.block(then_branch);
            if let Some(body) = else_branch {
                out.block(body);
            }
        }
        HirStmt::While { cond, body, .. } => {
            out.expr(cond);
            out.block(body);
        }
        HirStmt::Return { value, .. } => {
            if let Some(value) = value {
                out.expr(value);
            }
        }
        HirStmt::Break { .. } | HirStmt::Continue { .. } => {}
        HirStmt::Defer { body, .. } => match body {
            HirDeferBody::Expr(e) => out.expr(e),
            HirDeferBody::Block(body) => out.block(body),
        },
        HirStmt::Lock {
            target,
            additional,
            body,
            ..
        } => {
            out.expr(target);
            out.siblings(Siblings::Locks(additional));
            out.block(body);
        }
        HirStmt::For { iterable, body, .. } => {
            out.expr(iterable);
            out.block(body);
        }
        HirStmt::FieldAssign { object, value, .. } => {
            out.expr(object);
            out.expr(value);
        }
        HirStmt::IndexAssign {
            array,
            index,
            value,
            ..
        } => {
            out.expr(array);
            out.expr(index);
            out.expr(value);
        }
        HirStmt::SuperInit { args, .. } => {
            out.siblings(Siblings::Exprs(args));
        }
    }
}

fn stmt_children(source: &HirStmt) -> Vec<NodeRef<'_>> {
    let mut out = Vec::new();
    match source {
        HirStmt::Expr(expr) => out.push(NodeRef::Expr(expr)),
        HirStmt::Let { value, .. }
        | HirStmt::Assign { value, .. }
        | HirStmt::StaticFieldAssign { value, .. } => {
            out.push(NodeRef::Expr(value));
        }
        HirStmt::If {
            cond,
            then_branch,
            else_branch,
            ..
        } => {
            out.push(NodeRef::Expr(cond));
            out.extend(then_branch.iter().map(NodeRef::Stmt));
            if let Some(body) = else_branch {
                out.extend(body.iter().map(NodeRef::Stmt));
            }
        }
        HirStmt::While { cond, body, .. } => {
            out.push(NodeRef::Expr(cond));
            out.extend(body.iter().map(NodeRef::Stmt));
        }
        HirStmt::Return { value, .. } => {
            out.extend(value.iter().map(NodeRef::Expr));
        }
        HirStmt::Break { .. } | HirStmt::Continue { .. } => {}
        HirStmt::Defer { body, .. } => match body {
            HirDeferBody::Expr(e) => out.push(NodeRef::Expr(e)),
            HirDeferBody::Block(body) => out.extend(body.iter().map(NodeRef::Stmt)),
        },
        HirStmt::Lock {
            target,
            additional,
            body,
            ..
        } => {
            out.push(NodeRef::Expr(target));
            out.extend(
                additional
                    .iter()
                    .map(|member| NodeRef::Expr(&member.target)),
            );
            out.extend(body.iter().map(NodeRef::Stmt));
        }
        HirStmt::For { iterable, body, .. } => {
            out.push(NodeRef::Expr(iterable));
            out.extend(body.iter().map(NodeRef::Stmt));
        }
        HirStmt::FieldAssign { object, value, .. } => {
            out.push(NodeRef::Expr(object));
            out.push(NodeRef::Expr(value));
        }
        HirStmt::IndexAssign {
            array,
            index,
            value,
            ..
        } => {
            out.push(NodeRef::Expr(array));
            out.push(NodeRef::Expr(index));
            out.push(NodeRef::Expr(value));
        }
        HirStmt::SuperInit { args, .. } => {
            out.extend(args.iter().map(NodeRef::Expr));
        }
    }
    out
}

impl HirExpr {
    /// Rebuild an eager expression from already evaluated direct operands.
    /// Scoped expression bodies are lowered separately and cannot use this API.
    pub(crate) fn with_eager_operands(&self, operands: Vec<HirExpr>) -> HirExpr {
        assert!(!matches!(
            self.kind,
            HirExprKind::Lambda { .. } | HirExprKind::Match { .. } | HirExprKind::Select { .. }
        ));
        let mut result = shallow_expr(self);
        let slots = expr_children_mut(&mut result);
        assert_eq!(slots.len(), operands.len());
        for (slot, value) in slots.into_iter().zip(operands) {
            match slot {
                NodeMut::Expr(slot) => *slot = value,
                NodeMut::Stmt(_) => unreachable!("eager expressions have no statement operands"),
            }
        }
        result
    }

    /// Rewrite a tree before its children with heap-owned continuation slots.
    /// Returning false prunes the replaced subtree. When scoped bodies are
    /// excluded, match scrutinees remain visible but their arm guards and
    /// statements do not: both see the arm's pattern bindings.
    pub(crate) fn visit_mut_preorder(
        &mut self,
        include_scoped_bodies: bool,
        mut visit: impl FnMut(&mut HirExpr) -> bool,
    ) {
        let mut pending = vec![NodeMut::Expr(self)];
        while let Some(node) = pending.pop() {
            let children = match node {
                NodeMut::Expr(expr) => {
                    if !visit(expr) {
                        continue;
                    }
                    if !include_scoped_bodies && matches!(expr.kind, HirExprKind::Match { .. }) {
                        let HirExprKind::Match { scrutinee, .. } = &mut expr.kind else {
                            unreachable!()
                        };
                        vec![NodeMut::Expr(scrutinee)]
                    } else {
                        expr_children_mut(expr)
                    }
                }
                NodeMut::Stmt(stmt) if include_scoped_bodies => stmt_children_mut(stmt),
                NodeMut::Stmt(_) => continue,
            };
            pending.extend(children.into_iter().rev());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf() -> HirExpr {
        HirExpr {
            kind: HirExprKind::Int(17),
            ty: Type::I64,
            span: Span::dummy(),
        }
    }
    fn wrap(child: HirExpr, perspective: usize) -> HirExpr {
        let span = Span::dummy();
        let kind = match perspective {
            0 => HirExprKind::Binary {
                op: BinOp::Add,
                lhs: Box::new(child),
                rhs: Box::new(leaf()),
            },
            1 => HirExprKind::Binary {
                op: BinOp::Add,
                lhs: Box::new(leaf()),
                rhs: Box::new(child),
            },
            2 => HirExprKind::Unary {
                op: UnaryOp::Neg,
                operand: Box::new(child),
            },
            3 => HirExprKind::Call {
                binding: HirCallBinding::Function,
                callee: "f".into(),
                args: vec![leaf(), child],
            },
            4 => HirExprKind::Print {
                values: vec![child],
                newline: true,
                stderr: false,
            },
            5 => HirExprKind::Array {
                elements: vec![child, leaf()],
            },
            6 => HirExprKind::Index {
                array: Box::new(child),
                index: Box::new(leaf()),
            },
            7 => HirExprKind::Ternary {
                condition: Box::new(leaf()),
                then_expr: Box::new(child),
                else_expr: Box::new(leaf()),
            },
            8 => HirExprKind::New {
                class: "C".into(),
                args: vec![child],
            },
            9 => HirExprKind::FieldAccess {
                object: Box::new(child),
                field: "field".into(),
            },
            10 => HirExprKind::MethodCall {
                builtin: None,
                object: Box::new(child),
                method: "method".into(),
                args: vec![leaf()],
                super_class: None,
            },
            11 => HirExprKind::ObjectLiteral {
                class: "C".into(),
                fields: vec![("field".into(), child)],
            },
            12 => HirExprKind::StaticCall {
                class: "C".into(),
                method: "method".into(),
                args: vec![child],
            },
            13 => HirExprKind::ReferenceArg {
                place: Box::new(child),
            },
            14 => HirExprKind::Range {
                start: Box::new(leaf()),
                end: Box::new(child),
            },
            15 => HirExprKind::Spawn {
                call: Box::new(child),
            },
            16 => HirExprKind::TryPropagate {
                inner: Box::new(child),
            },
            17 => HirExprKind::Lambda {
                locals: Default::default(),
                id: ExprId::fresh(),
                params: vec![],
                captures: vec![],
                body: vec![HirStmt::Return {
                    value: Some(child),
                    span,
                }],
            },
            18 => HirExprKind::Match {
                scrutinee: Box::new(leaf()),
                arms: vec![HirMatchArm {
                    pattern: HirPattern::Wildcard,
                    guard: Vec::new(),
                    body: vec![HirStmt::Expr(child)],
                    ty: Type::I64,
                    span,
                }],
            },
            19 => HirExprKind::Select {
                cases: vec![HirSelectCase {
                    kind: HirSelectCaseKind::Recv {
                        binding: Some(LocalId(0)),
                        channel: child,
                        closed_aware: false,
                    },
                    body: vec![HirStmt::Expr(leaf())],
                    span,
                }],
            },
            20 => HirExprKind::Select {
                cases: vec![HirSelectCase {
                    kind: HirSelectCaseKind::Send {
                        channel: leaf(),
                        value: child,
                    },
                    body: vec![],
                    span,
                }],
            },
            21 => HirExprKind::Select {
                cases: vec![HirSelectCase {
                    kind: HirSelectCaseKind::Timeout { millis: child },
                    body: vec![],
                    span,
                }],
            },
            22 => HirExprKind::Select {
                cases: vec![HirSelectCase {
                    kind: HirSelectCaseKind::Join {
                        binding: Some(LocalId(0)),
                        task: child,
                        cancel_aware: false,
                    },
                    body: vec![],
                    span,
                }],
            },
            23 => HirExprKind::Select {
                cases: vec![HirSelectCase {
                    kind: HirSelectCaseKind::Default,
                    body: vec![HirStmt::Defer {
                        id: HirDeferId(7),
                        body: HirDeferBody::Block(vec![HirStmt::Expr(child)]),
                        span,
                    }],
                    span,
                }],
            },
            24 => HirExprKind::Invoke {
                name: "f".into(),
                callee: Box::new(child),
                args: vec![leaf()],
            },
            25 => HirExprKind::Invoke {
                name: "f".into(),
                callee: Box::new(leaf()),
                args: vec![child],
            },
            _ => unreachable!(),
        };
        HirExpr {
            kind,
            ty: Type::I64,
            span,
        }
    }

    #[test]
    fn clone_preserves_expression_and_scope_perspectives() {
        let perspectives = [
            "binary lhs",
            "binary rhs",
            "unary",
            "call arguments",
            "print",
            "array elements",
            "index receiver",
            "ternary branch",
            "constructor arguments",
            "field receiver",
            "method receiver",
            "object field",
            "static call arguments",
            "reference place",
            "range end",
            "await",
            "try propagation",
            "lambda return",
            "match arm",
            "select receive",
            "select send",
            "select timeout",
            "select join",
            "select deferred body",
            "computed callee",
            "computed call argument",
        ];
        for (index, perspective) in perspectives.into_iter().enumerate() {
            let original = wrap(wrap(leaf(), (index + 1) % 24), index);
            assert_eq!(original, original.clone(), "{perspective}");
        }
    }

    #[test]
    fn deep_mixed_clone_rewrite_and_drop_use_one_megabyte_stack() {
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(|| {
                let mut original = leaf();
                for index in 0..50_000 {
                    original = wrap(original, index % 24);
                }
                let expected = original.walk_postorder(true).count();
                let mut copy = original.clone();
                assert_eq!(copy.walk_postorder(true).count(), expected);
                let mut visits = 0;
                copy.visit_mut_preorder(true, |expr| {
                    visits += 1;
                    if let HirExprKind::Int(value) = &mut expr.kind {
                        *value += 1;
                    }
                    true
                });
                assert_eq!(visits, expected);
                assert!(
                    copy.walk_postorder(true)
                        .filter_map(|e| match e.kind {
                            HirExprKind::Int(v) => Some(v),
                            _ => None,
                        })
                        .all(|v| v == 18)
                );
                drop(copy);
                drop(original);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn deep_statement_only_clone_and_drop_use_one_megabyte_stack() {
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(|| {
                let mut stmt = HirStmt::Return {
                    value: Some(leaf()),
                    span: Span::dummy(),
                };
                for _ in 0..50_000 {
                    stmt = HirStmt::conditional(leaf(), vec![stmt], None, Span::dummy());
                }
                let copied = stmt.clone();
                assert_eq!(stmt.child_exprs().len(), 50_001);
                assert_eq!(copied.child_exprs().len(), 50_001);
                drop(stmt);
                drop(copied);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn rewriting_can_prune_replaced_subtrees_and_scoped_bodies() {
        let mut tree = wrap(wrap(leaf(), 18), 0);
        let mut visits = 0;
        tree.visit_mut_preorder(false, |_| {
            visits += 1;
            true
        });
        assert_eq!(visits, 4); // Binary, match, scrutinee, sibling; arm body excluded.
        tree.visit_mut_preorder(true, |expr| {
            if matches!(expr.kind, HirExprKind::Match { .. }) {
                *expr = leaf();
                return false;
            }
            true
        });
        assert_eq!(tree.walk_postorder(true).count(), 3);
    }
}
