//! Definite initialization on successful constructor exits.
//!
//! Build a control-flow DAG, then union *possibly uninitialized* fields at
//! joins. A normal return and fallthrough share one exit; an unrecovered panic
//! has no edge to it. Only a defer whose body lexically calls `recover()`
//! (outside lambdas) can end a panic; recovery is not inherited by helpers, so
//! other defers merely clean up and leave panics on their outer target.
//! Calls consult a caller-supplied may-panic oracle keyed by the checked
//! call expression; the type checker first runs with an all-panicking oracle
//! and refines only reported constructors with unit effect facts. Loop backedges are omitted:
//! assignments only add initialization, and
//! each abstract branch is already possible on the first iteration. Later
//! iterations cannot weaken that first-iteration state. `break` reaches the
//! loop's successor; `continue` and the body tail end this abstract iteration.
//! Nonliteral loop conditions also have a zero-iteration edge. This is a must
//! analysis, not value/range inference or interprocedural initialization.
//!
//! Both construction and evaluation use explicit worklists, including deeply
//! nested expressions. States share storage until a field actually changes;
//! identity and uniform-state joins avoid scanning unchanged field sets.
//!
//! The same must-state also decides every use of `self`,
//! checked against the state *before* the using node:
//!
//! * `self.f` reads require `f` to be assigned; an inherited field read
//!   requires the body's `super.init(...)` to have run;
//! * any other use of `self` (a method call on it, `super.m(...)`, passing,
//!   binding, matching or returning it) requires every own field and the
//!   base initializer, so no code can observe a partially built object;
//! * a lambda or deferred body is checked where it is created/registered:
//!   it can only run later, when the state has at most gained fields;
//! * `super.init(...)` records whether own fields are still unassigned, so a
//!   subclass whose base constructor lets `self` escape (it may dispatch to
//!   an override reading subclass fields) can require them first.
//!
//! Every node is visited once, so a body's uses cost O(log F) each.

use crate::id_collections::IdMap;
use crate::parser::ast::ExprKind;
use std::collections::HashMap;
use std::rc::Rc;

use crate::diagnostics::Span;
use crate::parser::ast::*;
use crate::parser::iter::{AstEvent, AstWalk};

const EXIT: usize = 0;
const DEAD: usize = 1;

#[derive(Clone, Copy)]
struct Flow {
    break_to: usize,
    panic_to: usize,
    loop_cleanup_panic_to: usize,
}

impl Flow {
    const ROOT: Self = Self {
        break_to: DEAD,
        panic_to: DEAD,
        loop_cleanup_panic_to: DEAD,
    };
}

/// May-panic oracle for one call expression (`Call`, `MethodCall`,
/// `StaticCall` or `New`). Returning `true` is always sound.
pub(super) type CallMayPanic<'a> = &'a dyn Fn(&Expr) -> bool;

/// Treat every call as possibly panicking.
pub(super) fn every_call_may_panic(_: &Expr) -> bool {
    true
}

/// What may be observed before it is initialized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Missing {
    /// The own instance field at this declaration index.
    Field(usize),
    /// The base part, before `super.init(...)`.
    Base,
}

/// One use of `self` that may observe an uninitialized part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Violation<'a> {
    /// `self.field` read while `missing` may be unassigned.
    Read {
        field: &'a str,
        missing: Missing,
        span: Span,
    },
    /// `self` itself used while `missing` may be unassigned.
    Escape { missing: Missing, span: Span },
}

impl Violation<'_> {
    pub(super) fn span(&self) -> Span {
        match self {
            Self::Read { span, .. } | Self::Escape { span, .. } => *span,
        }
    }
}

/// Result of one constructor body analysis.
#[derive(Debug, Default)]
pub(super) struct ConstructorFlow<'a> {
    /// Own fields possibly unassigned on a normal exit.
    pub(super) missing: Vec<bool>,
    /// The body's `super.init(...)` may be skipped on a normal exit.
    pub(super) base_missing: bool,
    /// Uses of `self` that may observe uninitialized state, in source order.
    pub(super) violations: Vec<Violation<'a>>,
    /// `super.init(...)` and the first own field possibly unassigned there.
    pub(super) before_base_init: Option<(Span, usize)>,
}

impl ConstructorFlow<'_> {
    /// Base-independent cache summary: one entry per own field, then the
    /// base-exit, violation and before-base-init flags.
    pub(super) fn summary(&self) -> Vec<bool> {
        let mut summary = self.missing.clone();
        summary.extend([
            self.base_missing,
            !self.violations.is_empty(),
            self.before_base_init.is_some(),
        ]);
        summary
    }

    /// Whether a cached [`Self::summary`] needs diagnostics; the last flag
    /// matters only when the base initializer lets `self` escape.
    pub(super) fn summary_needs_report(summary: &[bool], base_init_escapes: bool) -> bool {
        match summary.split_last() {
            Some((&before_base_init, rest)) => {
                rest.contains(&true) || (before_base_init && base_init_escapes)
            }
            None => false,
        }
    }
}

/// Analyze one constructor body. `fields` are the class's own instance
/// fields in declaration order.
pub(super) fn analyze<'a>(
    body: &'a Block,
    fields: impl Iterator<Item = &'a str>,
    types: &IdMap<ExprId, Type>,
    call_may_panic: CallMayPanic<'_>,
    builtins: &crate::semantic::intrinsics::BuiltinCalls,
) -> ConstructorFlow<'a> {
    let fields: HashMap<_, _> = fields.enumerate().map(|(i, name)| (name, i)).collect();
    let own = fields.len();
    // Only a top-level `super.init(...)` is valid (E0848); it is the base
    // pseudo-field, numbered after the own fields.
    let base = body
        .stmts
        .iter()
        .any(|stmt| matches!(stmt, Stmt::SuperInit(_)))
        .then_some(own);
    let mut graph = Graph::new(&fields, base, types, call_may_panic, builtins);
    let entry = graph.schedule(Input::Block(&body.stmts), EXIT, Flow::ROOT);
    graph.build();
    let solution = graph.solve(entry);
    let mut missing = vec![false; graph.width];
    if let Some(state) = &solution.exit {
        state.write_missing(&mut missing);
    }
    let base_missing = base.is_some() && missing.pop() == Some(true);
    let mut violations = solution.violations;
    violations.sort_by_key(|v| (v.span().file_id.0, v.span().start, v.span().end));
    ConstructorFlow {
        missing,
        base_missing,
        violations,
        before_base_init: solution.before_base_init,
    }
}

/// Own fields possibly unassigned on a normal exit.
#[cfg(test)]
pub(super) fn uninitialized_fields<'a>(
    body: &'a Block,
    fields: impl Iterator<Item = &'a str>,
    types: &IdMap<ExprId, Type>,
    call_may_panic: CallMayPanic<'_>,
) -> Vec<bool> {
    let mut builtins = crate::semantic::intrinsics::BuiltinCalls::default();
    for event in crate::parser::iter::AstWalk::new(crate::parser::iter::AstEvent::Block(body)) {
        if let crate::parser::iter::AstEvent::Expr(Expr {
            kind: ExprKind::Call { data: call },

            id: _call_id,
            ..
        }) = event
            && call.callee == "recover"
        {
            builtins.record_free(
                _call_id.to_owned(),
                crate::semantic::intrinsics::FreeBuiltin::Recover,
            );
        }
    }
    analyze(body, fields, types, call_may_panic, &builtins).missing
}

/// A use of `self` checked against the state before its node.
#[derive(Clone, Copy)]
enum Event<'a> {
    /// `self.name`, own or inherited.
    Read(&'a str, Span),
    /// Any other use of `self` (or the `super` receiver).
    Escape(Span),
    /// `super.init(...)`: records own fields still unassigned.
    BaseInit(Span),
}

#[derive(Default)]
struct Node<'a> {
    assignment: Option<usize>,
    event: Option<Event<'a>>,
    edges: Vec<usize>,
}

struct Solution<'a> {
    exit: Option<State>,
    violations: Vec<Violation<'a>>,
    before_base_init: Option<(Span, usize)>,
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "Retain analysis metadata inspected by focused tests"
        )
    )]
    counts: Counts,
}

fn is_self(expr: &Expr) -> bool {
    matches!(expr, Expr { kind: ExprKind::Var { name }, .. } if name == "self")
}

fn is_self_or_super(expr: &Expr) -> bool {
    matches!(expr, Expr { kind: ExprKind::Var { name }, .. } if name == "self" || name == "super")
}

#[derive(Clone, Copy)]
enum Input<'a> {
    Block(&'a [Stmt]),
    Stmt(&'a Stmt),
    Expr(&'a Expr),
}

struct Work<'a> {
    input: Input<'a>,
    node: usize,
    next: usize,
    flow: Flow,
}

struct Graph<'a, 'f> {
    nodes: Vec<Node<'a>>,
    work: Vec<Work<'a>>,
    fields: &'f HashMap<&'a str, usize>,
    /// The base pseudo-field, when the body calls `super.init(...)`.
    base: Option<usize>,
    /// Own fields plus the base pseudo-field.
    width: usize,
    types: &'f IdMap<ExprId, Type>,
    call_may_panic: CallMayPanic<'f>,
    builtins: &'f crate::semantic::intrinsics::BuiltinCalls,
}

impl<'a, 'f> Graph<'a, 'f> {
    fn new(
        fields: &'f HashMap<&'a str, usize>,
        base: Option<usize>,
        types: &'f IdMap<ExprId, Type>,
        call_may_panic: CallMayPanic<'f>,
        builtins: &'f crate::semantic::intrinsics::BuiltinCalls,
    ) -> Self {
        Self {
            nodes: vec![Node::default(), Node::default()],
            work: Vec::new(),
            fields,
            base,
            width: fields.len() + usize::from(base.is_some()),
            types,
            call_may_panic,
            builtins,
        }
    }

    fn event(&mut self, event: Event<'a>, next: usize) -> usize {
        let node = self.nodes.len();
        self.nodes.push(Node {
            assignment: None,
            event: Some(event),
            edges: vec![next],
        });
        node
    }

    /// Uses of `self` in a body that runs later (a lambda or a deferred
    /// body), all checked where it is created. One linear walk.
    fn later_uses(&mut self, root: AstEvent<'a>, mut next: usize) -> usize {
        let mut walk = AstWalk::new(root);
        while let Some(event) = walk.next() {
            match event {
                AstEvent::Stmt(Stmt::FieldAssign(assign)) if is_self(&assign.object) => {
                    walk.skip_children();
                    walk.push(AstEvent::Expr(&assign.value));
                }
                AstEvent::Expr(Expr {
                    kind:
                        ExprKind::FieldAccess {
                            object,
                            field: name,
                        },
                    span,
                    ..
                }) if is_self(object) => {
                    walk.skip_children();
                    next = self.event(Event::Read(name, *span), next);
                }
                AstEvent::Expr(expr) if is_self_or_super(expr) => {
                    next = self.event(Event::Escape(expr.span()), next);
                }
                _ => {}
            }
        }
        next
    }

    fn schedule(&mut self, input: Input<'a>, next: usize, flow: Flow) -> usize {
        let node = self.nodes.len();
        self.nodes.push(Node::default());
        self.work.push(Work {
            input,
            node,
            next,
            flow,
        });
        node
    }

    fn expr(&mut self, expr: &'a Expr, next: usize, flow: Flow) -> usize {
        self.schedule(Input::Expr(expr), next, flow)
    }

    fn block(&mut self, block: &'a Block, next: usize, flow: Flow) -> usize {
        self.schedule(Input::Block(&block.stmts), next, flow)
    }

    fn args(&mut self, args: &'a [CallArg], mut next: usize, flow: Flow) -> usize {
        for arg in args.iter().rev() {
            next = self.expr(&arg.expr, next, flow);
        }
        next
    }

    fn fork(&mut self, edges: Vec<usize>) -> usize {
        let node = self.nodes.len();
        self.nodes.push(Node {
            assignment: None,
            event: None,
            edges,
        });
        node
    }

    fn condition(&mut self, cond: &'a Expr, yes: usize, no: usize, flow: Flow) -> usize {
        let target = match cond {
            Expr {
                kind: ExprKind::Bool { value: true },
                ..
            } => yes,
            Expr {
                kind: ExprKind::Bool { value: false },
                ..
            } => no,
            _ => self.fork(vec![yes, no]),
        };
        self.expr(cond, target, flow)
    }

    fn exit(&mut self, target: usize, flow: Flow) -> usize {
        if flow.panic_to == DEAD {
            target
        } else {
            self.fork(vec![target, flow.panic_to])
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one explicit worklist dispatch models statement and expression evaluation order with shared normal, panic and loop continuations, without recursive AST traversal"
    )]
    fn build(&mut self) {
        while let Some(Work {
            input,
            node,
            next,
            flow,
        }) = self.work.pop()
        {
            let target = match input {
                Input::Block(stmts) => {
                    let mut active = flow;
                    let mut statements = Vec::with_capacity(stmts.len());
                    let mut recovers = false;
                    let mut cleanup_may_panic = false;
                    for stmt in stmts {
                        statements.push((stmt, active));
                        let Stmt::Defer(defer) = stmt else { continue };
                        let cleanup = self.cleanup(&defer.body);
                        if cleanup.recovers && !recovers {
                            // Recovery resumes after this lexical scope. Only
                            // a direct recover() can end a panic: a helper's
                            // recover() is not eligible.
                            active.panic_to = if flow.panic_to == DEAD {
                                next
                            } else {
                                self.fork(vec![next, flow.panic_to])
                            };
                            active.loop_cleanup_panic_to = active.panic_to;
                            recovers = true;
                        }
                        if cleanup.may_panic {
                            // break/continue run this cleanup on the way out.
                            active.loop_cleanup_panic_to = active.panic_to;
                            cleanup_may_panic = true;
                        }
                    }
                    // Cleanup itself may panic into an enclosing recovery scope.
                    let mut target = if cleanup_may_panic && flow.panic_to != DEAD {
                        self.fork(vec![next, flow.panic_to])
                    } else {
                        next
                    };
                    for (stmt, active) in statements.into_iter().rev() {
                        target = self.schedule(Input::Stmt(stmt), target, active);
                    }
                    target
                }
                Input::Stmt(stmt) => match stmt {
                    Stmt::Let(s) => self.expr(&s.init, next, flow),
                    Stmt::Assign(s) => self.expr(&s.value, next, flow),
                    Stmt::FieldAssign(s) => {
                        let own = is_self(&s.object);
                        let assignment = self.nodes.len();
                        self.nodes.push(Node {
                            assignment: if own {
                                self.fields.get(s.field.as_str()).copied()
                            } else {
                                None
                            },
                            event: None,
                            edges: vec![next],
                        });
                        if own {
                            // A store into `self` is not a use of it.
                            self.expr(&s.value, assignment, flow)
                        } else {
                            let store = self.exit(assignment, flow);
                            let value = self.expr(&s.value, store, flow);
                            self.expr(&s.object, value, flow)
                        }
                    }
                    Stmt::StaticFieldAssign(s) => self.expr(&s.value, next, flow),
                    Stmt::IndexAssign(s) => {
                        let store = self.exit(next, flow);
                        let value = self.expr(&s.value, store, flow);
                        let index = self.expr(&s.index, value, flow);
                        self.expr(&s.array, index, flow)
                    }
                    Stmt::SuperInit(s) => {
                        let after = self.exit(next, flow);
                        let call = self.nodes.len();
                        self.nodes.push(Node {
                            assignment: self.base,
                            event: Some(Event::BaseInit(s.span)),
                            edges: vec![after],
                        });
                        self.args(&s.args, call, flow)
                    }
                    Stmt::Expr(s) => self.expr(&s.expr, next, flow),
                    Stmt::Return(s) => {
                        let exit = self.exit(EXIT, flow);
                        s.value.as_ref().map_or(exit, |e| self.expr(e, exit, flow))
                    }
                    Stmt::If(s) => {
                        let yes = self.block(&s.then_block, next, flow);
                        let no = s
                            .else_block
                            .as_ref()
                            .map_or(next, |b| self.block(b, next, flow));
                        if matches!(&s.cond.kind, ExprKind::Call { data } if data.callee == "$local_executor_enter")
                        {
                            // The synthetic executor guard always enters its body.
                            self.expr(&s.cond, yes, flow)
                        } else {
                            self.condition(&s.cond, yes, no, flow)
                        }
                    }
                    Stmt::While(s) => {
                        let body = self.block(
                            &s.body,
                            DEAD,
                            Flow {
                                break_to: next,
                                loop_cleanup_panic_to: DEAD,
                                ..flow
                            },
                        );
                        self.condition(&s.cond, body, next, flow)
                    }
                    Stmt::For(s) => {
                        let body = self.block(
                            &s.body,
                            DEAD,
                            Flow {
                                break_to: next,
                                loop_cleanup_panic_to: DEAD,
                                ..flow
                            },
                        );
                        let fork = self.fork(vec![body, next]);
                        self.expr(&s.iterable, fork, flow)
                    }
                    Stmt::Break(_) => self.exit(
                        flow.break_to,
                        Flow {
                            panic_to: flow.loop_cleanup_panic_to,
                            ..flow
                        },
                    ),
                    Stmt::Continue(_) => self.exit(
                        DEAD,
                        Flow {
                            panic_to: flow.loop_cleanup_panic_to,
                            ..flow
                        },
                    ),
                    Stmt::Lock(s) => {
                        let body = self.block(&s.body, next, flow);
                        let acquire = self.exit(body, flow);
                        self.expr(&s.target, acquire, flow)
                    }
                    Stmt::Defer(s) => {
                        // Only direct-call receivers/arguments run at registration.
                        // Deferred matches/blocks and the call itself run later;
                        // their uses of `self` are checked at registration.
                        match &s.body {
                            DeferBody::Expr(Expr {
                                kind: ExprKind::Call { data: c },
                                ..
                            }) => self.args(&c.args, next, flow),
                            DeferBody::Expr(Expr {
                                kind: ExprKind::StaticCall { data: c },
                                ..
                            }) => self.args(&c.args, next, flow),
                            DeferBody::Expr(Expr {
                                kind: ExprKind::MethodCall { data: c },
                                ..
                            }) => {
                                let args = self.args(&c.args, next, flow);
                                self.expr(&c.object, args, flow)
                            }
                            DeferBody::Expr(Expr {
                                kind: ExprKind::Print { expr: e, .. },
                                ..
                            }) => self.expr(e, next, flow),
                            DeferBody::Expr(expr) => self.later_uses(AstEvent::Expr(expr), next),
                            DeferBody::Block(block) => {
                                self.later_uses(AstEvent::Block(block), next)
                            }
                        }
                    }
                },
                Input::Expr(expr) => {
                    // Use checked expression identities, never the spelling of a
                    // call: a shadowed/user function named panic may return.
                    let next = if self.types.get(&expr.id()) == Some(&Type::Never) {
                        flow.panic_to
                    } else if flow.panic_to != DEAD && self.may_panic(expr) {
                        self.fork(vec![next, flow.panic_to])
                    } else {
                        next
                    };
                    match expr {
                        Expr {
                            kind:
                                ExprKind::FieldAccess {
                                    object,
                                    field: name,
                                },
                            span,
                            ..
                        } if is_self(object) => self.event(Event::Read(name, *span), next),
                        _ if is_self_or_super(expr) => self.event(Event::Escape(expr.span()), next),
                        // A lambda's body runs later; it is checked here.
                        Expr {
                            kind: ExprKind::Lambda { .. },
                            ..
                        } => self.later_uses(AstEvent::Expr(expr), next),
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
                        } => next,
                        Expr {
                            kind: ExprKind::Call { data: c },
                            ..
                        } => self.args(&c.args, next, flow),
                        Expr {
                            kind: ExprKind::StaticCall { data: c },
                            ..
                        } => self.args(&c.args, next, flow),
                        Expr {
                            kind: ExprKind::New { data: c },
                            ..
                        } => self.args(&c.args, next, flow),
                        Expr {
                            kind: ExprKind::MethodCall { data: c },
                            ..
                        } => {
                            let args = self.args(&c.args, next, flow);
                            self.expr(&c.object, args, flow)
                        }
                        Expr {
                            kind: ExprKind::Binary { data: b },
                            ..
                        } if matches!(b.op, BinOp::And | BinOp::Or) => {
                            let rhs = self.expr(&b.rhs, next, flow);
                            let (yes, no) = if b.op == BinOp::And {
                                (rhs, next)
                            } else {
                                (next, rhs)
                            };
                            self.condition(&b.lhs, yes, no, flow)
                        }
                        Expr {
                            kind: ExprKind::Binary { data: b },
                            ..
                        } => {
                            let rhs = self.expr(&b.rhs, next, flow);
                            self.expr(&b.lhs, rhs, flow)
                        }
                        Expr {
                            kind: ExprKind::Unary { data: u },
                            ..
                        } => self.expr(&u.expr, next, flow),
                        Expr {
                            kind: ExprKind::FieldAccess { object: e, .. },
                            ..
                        }
                        | Expr {
                            kind: ExprKind::Print { expr: e, .. },
                            ..
                        }
                        | Expr {
                            kind: ExprKind::TryPropagate { expr: e },
                            ..
                        } => self.expr(e, next, flow),
                        // Constructors return void, so ? is already rejected by
                        // E1807. Retain its success path for useful E0842s;
                        // a failed propagation never constructs an object.
                        Expr {
                            kind: ExprKind::Ternary { data: t },
                            ..
                        } => {
                            let yes = self.expr(&t.then_expr, next, flow);
                            let no = self.expr(&t.else_expr, next, flow);
                            self.condition(&t.condition, yes, no, flow)
                        }
                        Expr {
                            kind: ExprKind::Range { data: r },
                            ..
                        } => {
                            let end = self.expr(&r.end, next, flow);
                            self.expr(&r.start, end, flow)
                        }
                        Expr {
                            kind: ExprKind::Index { array: a, index: i },
                            ..
                        } => {
                            let index = self.expr(i, next, flow);
                            self.expr(a, index, flow)
                        }
                        Expr {
                            kind: ExprKind::ArrayLiteral { elements: items },
                            ..
                        } => {
                            let mut target = next;
                            for item in items.iter().rev() {
                                target = self.expr(item, target, flow);
                            }
                            target
                        }
                        Expr {
                            kind: ExprKind::ObjectLiteral { data: o },
                            ..
                        } => {
                            let mut target = next;
                            for field in o.fields.iter().rev() {
                                target = self.expr(&field.value, target, flow);
                            }
                            target
                        }
                        Expr {
                            kind: ExprKind::Match { data: m },
                            ..
                        } => {
                            let mut arms = Vec::with_capacity(m.arms.len());
                            for arm in &m.arms {
                                let body = match &arm.body {
                                    MatchBody::Block(b) => self.block(b, next, flow),
                                    MatchBody::Expr(e) => self.expr(e, next, flow),
                                };
                                // A failed guard falls through to a later
                                // arm, which the fork already reaches.
                                let mut target = body;
                                for guard in arm.guard.iter().rev() {
                                    target = self.expr(guard.expr(), target, flow);
                                }
                                arms.push(target);
                            }
                            // Exhaustiveness is checked separately (E1206).
                            let fork = self.fork(arms);
                            self.expr(&m.scrutinee, fork, flow)
                        }
                        // Constructor waiting and select arms participate in the same
                        // initialization flow as ordinary calls and branches.
                        Expr {
                            kind: ExprKind::Select { data: s },
                            ..
                        } => {
                            let mut arms = Vec::with_capacity(s.cases.len());
                            for case in &s.cases {
                                arms.push(self.block(&case.body, next, flow));
                            }
                            let mut target = self.fork(arms);
                            for case in s.cases.iter().rev() {
                                target = match &case.kind {
                                    SelectCaseKind::Recv { channel, .. } => {
                                        self.expr(channel, target, flow)
                                    }
                                    SelectCaseKind::Send { channel, value } => {
                                        let value = self.expr(value, target, flow);
                                        self.expr(channel, value, flow)
                                    }
                                    SelectCaseKind::Timeout { millis } => {
                                        self.expr(millis, target, flow)
                                    }
                                    SelectCaseKind::Join { task, .. } => {
                                        self.expr(task, target, flow)
                                    }
                                    SelectCaseKind::Default => target,
                                };
                            }
                            target
                        }
                    }
                }
            };
            self.nodes[node].edges.push(target);
        }
    }

    fn solve(&self, entry: usize) -> Solution<'a> {
        let mut solution = Solution {
            exit: None,
            violations: Vec::new(),
            before_base_init: None,
            counts: Counts::default(),
        };
        let counts = &mut solution.counts;
        let mut reachable = vec![false; self.nodes.len()];
        let mut incoming = vec![0; self.nodes.len()];
        let mut pending = vec![entry];
        while let Some(id) = pending.pop() {
            if std::mem::replace(&mut reachable[id], true) {
                continue;
            }
            counts.nodes += 1;
            for &to in &self.nodes[id].edges {
                if to == DEAD {
                    continue;
                }
                incoming[to] += 1;
                counts.edges += 1;
                pending.push(to);
            }
        }
        let mut states: Vec<Option<State>> = vec![None; self.nodes.len()];
        states[entry] = Some(State::Missing);
        pending.push(entry);
        // Every reachable node is visited: uses on paths that never return
        // (panics, loop iterations) are still checked.
        while let Some(id) = pending.pop() {
            let Some(mut state) = states[id].take() else {
                continue;
            };
            if let Some(event) = self.nodes[id].event {
                self.check(
                    event,
                    &state,
                    &mut solution.violations,
                    &mut solution.before_base_init,
                    counts,
                );
            }
            if let Some(field) = self.nodes[id].assignment {
                state.assign(field, self.width, counts);
            }
            if id == EXIT {
                solution.exit = Some(state);
                continue;
            }
            let edges = &self.nodes[id].edges;
            for &to in edges {
                // No successful exit can observe this state.
                if to == DEAD {
                    continue;
                }
                // Clone only the root. This local state is dropped before the
                // next node runs, leaving linear successors uniquely owned.
                let outgoing = state.clone();
                match &mut states[to] {
                    Some(existing) => existing.join(outgoing, counts),
                    slot @ None => *slot = Some(outgoing),
                }
                incoming[to] -= 1;
                if incoming[to] == 0 {
                    pending.push(to);
                }
            }
        }
        solution
    }

    /// Decide one use against the must-state before it: O(log F).
    fn check(
        &self,
        event: Event<'a>,
        state: &State,
        violations: &mut Vec<Violation<'a>>,
        before_base_init: &mut Option<(Span, usize)>,
        counts: &mut Counts,
    ) {
        let missing = |index: usize| {
            if Some(index) == self.base {
                Missing::Base
            } else {
                Missing::Field(index)
            }
        };
        match event {
            Event::Read(field, span) => {
                // The checker already resolved the name to a field; one that
                // is not declared here is inherited and needs the base.
                let Some(index) = self.fields.get(field).copied().or(self.base) else {
                    return;
                };
                if !state.initialized(index, self.width, counts) {
                    violations.push(Violation::Read {
                        field,
                        missing: missing(index),
                        span,
                    });
                }
            }
            Event::Escape(span) => {
                if let Some(index) = state.first_missing(self.width, counts) {
                    violations.push(Violation::Escape {
                        missing: missing(index),
                        span,
                    });
                }
            }
            Event::BaseInit(span) => {
                if let Some(index) = state.first_missing(self.width, counts)
                    && index < self.fields.len()
                {
                    before_base_init.get_or_insert((span, index));
                }
            }
        }
    }
}

/// What running one deferred body can do: end a panic, or raise one.
struct Cleanup {
    recovers: bool,
    may_panic: bool,
}

impl Graph<'_, '_> {
    /// Local hazard classification. Calls ask the oracle, which is backed by
    /// checker-owned effect facts. Child operands are evaluated separately, so
    /// literals and mere variable references do not introduce spurious
    /// recovery edges.
    fn may_panic(&self, expr: &Expr) -> bool {
        match expr {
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
            }
            | Expr {
                kind: ExprKind::New { .. },
                ..
            } => (self.call_may_panic)(expr),
            // Scalar display uses the runtime print rows directly; only
            // object/interface display can run user `to_string` code.
            Expr {
                kind: ExprKind::Print { expr: value, .. },
                ..
            } => !matches!(
                self.types.get(&value.id()),
                Some(
                    Type::I8
                        | Type::I16
                        | Type::I32
                        | Type::U16
                        | Type::U32
                        | Type::U64
                        | Type::Char
                        | Type::U8
                        | Type::I64
                        | Type::F64
                        | Type::Bool
                        | Type::String
                )
            ),
            Expr {
                kind: ExprKind::Index { .. },
                ..
            }
            | Expr {
                kind: ExprKind::Binary { .. },
                ..
            }
            | Expr {
                kind: ExprKind::Unary { .. },
                ..
            }
            | Expr {
                kind: ExprKind::FieldAccess { .. },
                ..
            }
            | Expr {
                kind: ExprKind::ArrayLiteral { .. },
                ..
            }
            | Expr {
                kind: ExprKind::ObjectLiteral { .. },
                ..
            }
            | Expr {
                kind: ExprKind::Select { .. },
                ..
            } => true,
            _ => false,
        }
    }

    /// One linear walk over a deferred body. Lambdas only run when called,
    /// and calling one is an unresolved (panicking) call. Nested defers are
    /// included, which can only over-approximate both answers.
    fn cleanup(&self, body: &DeferBody) -> Cleanup {
        use crate::parser::iter::{AstEvent, AstWalk};
        let mut cleanup = Cleanup {
            recovers: false,
            may_panic: false,
        };
        let mut walk = AstWalk::new(match body {
            DeferBody::Expr(expr) => AstEvent::Expr(expr),
            DeferBody::Block(block) => AstEvent::Block(block),
        });
        while let Some(event) = walk.next() {
            match event {
                AstEvent::Stmt(stmt) => {
                    cleanup.may_panic |= match stmt {
                        Stmt::IndexAssign(_) | Stmt::Lock(_) | Stmt::SuperInit(_) => true,
                        Stmt::FieldAssign(s) => {
                            !matches!(&s.object, Expr { kind: ExprKind::Var { name }, .. } if name == "self")
                        }
                        _ => false,
                    };
                }
                AstEvent::Expr(expr) => {
                    if matches!(
                        expr,
                        Expr {
                            kind: ExprKind::Lambda { .. },
                            ..
                        }
                    ) {
                        walk.skip_children();
                        continue;
                    }
                    cleanup.recovers |= self.builtins.free(&expr.id())
                        == Some(crate::semantic::intrinsics::FreeBuiltin::Recover);
                    cleanup.may_panic |=
                        self.types.get(&expr.id()) == Some(&Type::Never) || self.may_panic(expr);
                }
                _ => {}
            }
        }
        cleanup
    }
}

/// Persistent binary field set. Uniform subtrees take no allocation. Splitting
/// a shared set for one assignment copies O(log F) nodes, never all F fields.
/// Recursion is bounded by the bit width of usize, independently of AST depth.
#[derive(Clone)]
enum State {
    Missing,
    Initialized,
    Split(Rc<[State; 2]>),
}

impl State {
    fn assign(&mut self, field: usize, width: usize, counts: &mut Counts) {
        // Test before copy-on-write so repeated assignments never allocate.
        if !self.initialized(field, width, counts) {
            self.write_assignment(field, width, counts);
        }
    }

    fn initialized(&self, field: usize, width: usize, counts: &mut Counts) -> bool {
        counts.assignment_nodes += 1;
        match self {
            Self::Missing => false,
            Self::Initialized => true,
            Self::Split(children) => {
                let middle = width / 2;
                if field < middle {
                    children[0].initialized(field, middle, counts)
                } else {
                    children[1].initialized(field - middle, width - middle, counts)
                }
            }
        }
    }

    /// The lowest index that may be unassigned. Only `Split` nodes with a
    /// non-`Initialized` child exist, so this is one root-to-leaf walk.
    fn first_missing(&self, width: usize, counts: &mut Counts) -> Option<usize> {
        let mut state = self;
        let (mut offset, mut width) = (0, width);
        loop {
            counts.assignment_nodes += 1;
            match state {
                Self::Initialized => return None,
                Self::Missing => return (width > 0).then_some(offset),
                Self::Split(children) => {
                    let middle = width / 2;
                    if matches!(children[0], Self::Initialized) {
                        state = &children[1];
                        offset += middle;
                        width -= middle;
                    } else {
                        state = &children[0];
                        width = middle;
                    }
                }
            }
        }
    }

    fn write_assignment(&mut self, field: usize, width: usize, counts: &mut Counts) {
        counts.assignment_nodes += 1;
        if matches!(self, Self::Initialized) {
            return;
        }
        if width == 1 {
            *self = Self::Initialized;
            return;
        }
        if matches!(self, Self::Missing) {
            *self = Self::Split(Rc::new([Self::Missing, Self::Missing]));
            counts.allocated_nodes += 1;
        }
        let Self::Split(children) = self else {
            unreachable!()
        };
        if Rc::strong_count(children) > 1 {
            counts.allocated_nodes += 1;
        }
        let children = Rc::make_mut(children);
        let middle = width / 2;
        if field < middle {
            children[0].write_assignment(field, middle, counts);
        } else {
            children[1].write_assignment(field - middle, width - middle, counts);
        }
        if children.iter().all(|s| matches!(s, Self::Initialized)) {
            *self = Self::Initialized;
        }
    }

    fn join(&mut self, other: Self, counts: &mut Counts) {
        counts.join_nodes += 1;
        match (&mut *self, other) {
            (Self::Missing, _) | (_, Self::Initialized) => {}
            (_, Self::Missing) => *self = Self::Missing,
            (Self::Initialized, other) => *self = other,
            (Self::Split(left), Self::Split(right)) => {
                if Rc::ptr_eq(left, &right) {
                    return;
                }
                if Rc::strong_count(left) > 1 {
                    counts.allocated_nodes += 1;
                }
                let left = Rc::make_mut(left);
                // Cloning roots is constant work; unchanged descendants stay shared.
                left[0].join(right[0].clone(), counts);
                left[1].join(right[1].clone(), counts);
                if left.iter().all(|s| matches!(s, Self::Missing)) {
                    *self = Self::Missing;
                }
            }
        }
    }

    fn write_missing(&self, out: &mut [bool]) {
        match self {
            Self::Missing => out.fill(true),
            Self::Initialized => {}
            Self::Split(children) => {
                let middle = out.len() / 2;
                children[0].write_missing(&mut out[..middle]);
                children[1].write_missing(&mut out[middle..]);
            }
        }
    }
}

#[derive(Default, Debug)]
struct Counts {
    nodes: usize,
    edges: usize,
    assignment_nodes: usize,
    join_nodes: usize,
    allocated_nodes: usize,
}

#[cfg(test)]
mod self_use_tests;
#[cfg(test)]
mod tests;
