//! Postorder capture of scalar terms from checked bodies. The caller supplies
//! semantic identities; this layer only owns lexical binding and term sharing.

use super::{Control, Scalar, Summary, Term, TermId, Terms};
use crate::diagnostics::Span;
use crate::parser::ast::{Block, Expr, ExprId, ExprKind, Stmt};
use crate::parser::iter::{AstEvent, AstWalk};
use std::collections::HashMap;

pub(crate) struct CapturedTerms {
    pub(crate) terms: Terms,
    pub(crate) expressions: HashMap<ExprId, TermId>,
    pub(crate) callees: HashMap<ExprId, TermId>,
    operations: HashMap<ExprId, Control>,
}

pub(crate) struct CapturedBody {
    pub(crate) summary: Summary,
    pub(crate) expression_effects: HashMap<ExprId, (usize, usize)>,
}

struct EffectFrame {
    children: Vec<usize>,
    unguarded: Vec<usize>,
    falls: TermId,
}

impl EffectFrame {
    fn new(falls: TermId) -> Self {
        Self {
            children: Vec::new(),
            unguarded: Vec::new(),
            falls,
        }
    }

    fn append(&mut self, effect: usize, falls: TermId, summary: &mut Summary, terms: &mut Terms) {
        self.unguarded.push(effect);
        self.children.push(summary.control(Control::Branch {
            condition: self.falls,
            yes: effect,
            no: 0,
        }));
        self.falls = terms.push(Term::And(self.falls, falls));
    }
}

/// Capture control effects once using checked operation identities. `operation`
/// supplies only an expression's own operation; receiver and argument effects
/// are collected here. An unavailable checked bound must return `Wait`.
pub(crate) struct BodyBindings<'a> {
    pub(crate) parameters: &'a [(&'a str, bool)],
    pub(crate) captures: &'a HashMap<ExprId, Vec<(&'a str, bool)>>,
    pub(crate) constructors: &'a HashMap<Span, crate::semantic::ids::FunctionId>,
}

pub(crate) fn capture_body(
    root: AstEvent<'_>,
    bindings: BodyBindings<'_>,
    binding_policy: impl Fn(&str) -> (bool, bool),
    resolved_constant: impl Fn(&Expr) -> Option<Scalar>,
    pattern_constant: impl Fn(&Expr, &crate::parser::ast::Pattern) -> Option<Scalar>,
    operation: impl FnMut(&Expr, &mut CapturedTerms) -> (Control, bool),
) -> CapturedBody {
    let mut captured = capture_terms(
        root,
        bindings.parameters,
        bindings.captures,
        binding_policy,
        resolved_constant,
        &pattern_constant,
        operation,
    );
    let yes_term = captured.terms.push(Term::Constant(Scalar::Bool(true)));
    let no_term = captured.terms.push(Term::Constant(Scalar::Bool(false)));
    let mut effects = ControlCapture {
        summary: Summary::new(bindings.parameters.len()),
        captured,
        expressions: HashMap::new(),
        statements: HashMap::new(),
        fallthrough: HashMap::new(),
        expression_fallthrough: HashMap::new(),
        operations: HashMap::new(),
        yes_term,
        no_term,
        frames: vec![EffectFrame::new(yes_term)],
    };
    let mut walk = AstWalk::new(root);
    while let Some(event) = walk.next() {
        match event {
            AstEvent::Stmt(_) | AstEvent::Expr(_) => {
                effects.frames.push(EffectFrame::new(yes_term))
            }
            AstEvent::Lambda(_) => walk.skip_children(),
            AstEvent::ExitExpr(expression) => effects.expression(expression, &pattern_constant),
            AstEvent::ExitStmt(statement) => effects.statement(statement, bindings.constructors),
            _ => {}
        }
    }
    effects.finish(root)
}

struct ControlCapture {
    summary: Summary,
    captured: CapturedTerms,
    expressions: HashMap<ExprId, usize>,
    statements: HashMap<Span, usize>,
    fallthrough: HashMap<Span, TermId>,
    expression_fallthrough: HashMap<ExprId, TermId>,
    operations: HashMap<ExprId, usize>,
    yes_term: TermId,
    no_term: TermId,
    frames: Vec<EffectFrame>,
}

impl ControlCapture {
    fn expression(
        &mut self,
        expression: &Expr,
        pattern_constant: &impl Fn(&Expr, &crate::parser::ast::Pattern) -> Option<Scalar>,
    ) {
        let frame = self.frames.pop().expect("expression frame");
        let mut children = frame.children;
        let mut falls = frame.falls;
        let own = self.summary.control(
            self.captured
                .operations
                .remove(&expression.id())
                .expect("captured operation"),
        );
        self.summary.locations[own] = Some(expression.span());
        self.operations.insert(expression.id(), own);
        // Scalar evaluation and effect evaluation use the same branch
        // selection. In particular a short-circuited operand is not an
        // unconditional effect of the enclosing expression.
        match &expression.kind {
            ExprKind::Match { data } if data.arms.iter().all(|arm| arm.guard.is_empty()) => {
                use crate::parser::ast::{MatchBody, Pattern};
                let scrutinee = self.captured.expressions[&data.scrutinee.id()];
                let mut next = self.summary.control(Control::Wait);
                let mut next_fall = self.yes_term;
                for arm in data.arms.iter().rev() {
                    let (arm_body, arm_fall) = match &arm.body {
                        MatchBody::Expr(expr) => (
                            self.expressions[&expr.id()],
                            self.expression_fallthrough[&expr.id()],
                        ),
                        MatchBody::Block(block) => sequence_block(
                            block,
                            &self.statements,
                            &self.fallthrough,
                            &mut self.summary,
                            &mut self.captured.terms,
                            self.yes_term,
                        ),
                    };
                    let constant = pattern_constant(&data.scrutinee, &arm.pattern);
                    // Unqualified variants initially parse as bindings.
                    // Checked variant identity takes precedence over
                    // that syntactic spelling when selecting an arm.
                    if constant.is_none()
                        && matches!(arm.pattern, Pattern::Wildcard(..) | Pattern::Binding { .. })
                    {
                        next = arm_body;
                        next_fall = arm_fall;
                    } else {
                        let value = constant.unwrap_or(Scalar::Unknown);
                        let value = self.captured.terms.push(Term::Constant(value));
                        let condition = self.captured.terms.push(Term::Equal(scrutinee, value));
                        next = self.summary.control(Control::Branch {
                            condition,
                            yes: arm_body,
                            no: next,
                        });
                        next_fall = self
                            .captured
                            .terms
                            .push(Term::Select(condition, arm_fall, next_fall));
                    }
                }
                next = self.summary.control(Control::Branch {
                    condition: self.expression_fallthrough[&data.scrutinee.id()],
                    yes: next,
                    no: 0,
                });
                children = vec![self.expressions[&data.scrutinee.id()], next];
                falls = self.captured.terms.push(Term::And(
                    self.expression_fallthrough[&data.scrutinee.id()],
                    next_fall,
                ));
            }
            ExprKind::Binary { data }
                if matches!(
                    data.op,
                    crate::parser::ast::BinOp::And | crate::parser::ast::BinOp::Or
                ) =>
            {
                let left = self.expressions[&data.lhs.id()];
                let right = self.expressions[&data.rhs.id()];
                let condition = self.captured.expressions[&data.lhs.id()];
                let (yes, no, yes_fall, no_fall) = if data.op == crate::parser::ast::BinOp::And {
                    (
                        right,
                        0,
                        self.expression_fallthrough[&data.rhs.id()],
                        self.yes_term,
                    )
                } else {
                    (
                        0,
                        right,
                        self.yes_term,
                        self.expression_fallthrough[&data.rhs.id()],
                    )
                };
                let branch = self.summary.control(Control::Branch { condition, yes, no });
                let branch = self.summary.control(Control::Branch {
                    condition: self.expression_fallthrough[&data.lhs.id()],
                    yes: branch,
                    no: 0,
                });
                children = vec![left, branch];
                let selected = self
                    .captured
                    .terms
                    .push(Term::Select(condition, yes_fall, no_fall));
                falls = self.captured.terms.push(Term::And(
                    self.expression_fallthrough[&data.lhs.id()],
                    selected,
                ));
            }
            ExprKind::Ternary { data } => {
                let condition = self.captured.expressions[&data.condition.id()];
                let branch = self.summary.control(Control::Branch {
                    condition,
                    yes: self.expressions[&data.then_expr.id()],
                    no: self.expressions[&data.else_expr.id()],
                });
                let branch = self.summary.control(Control::Branch {
                    condition: self.expression_fallthrough[&data.condition.id()],
                    yes: branch,
                    no: 0,
                });
                children = vec![self.expressions[&data.condition.id()], branch];
                let selected = self.captured.terms.push(Term::Select(
                    condition,
                    self.expression_fallthrough[&data.then_expr.id()],
                    self.expression_fallthrough[&data.else_expr.id()],
                ));
                falls = self.captured.terms.push(Term::And(
                    self.expression_fallthrough[&data.condition.id()],
                    selected,
                ));
            }
            ExprKind::Match { .. } => {
                // Unsupported guards union all arms. A return in one
                // possible arm must not suppress another arm's wait.
                children = frame.unguarded;
                falls = self.yes_term;
            }
            _ => {}
        }
        children.push(self.summary.control(Control::Branch {
            condition: falls,
            yes: own,
            no: 0,
        }));
        let effects = self.summary.control(Control::Sequence(children));
        self.expressions.insert(expression.id(), effects);
        self.expression_fallthrough.insert(expression.id(), falls);
        self.frames.last_mut().expect("parent frame").append(
            effects,
            falls,
            &mut self.summary,
            &mut self.captured.terms,
        );
    }

    fn statement(
        &mut self,
        statement: &Stmt,
        constructors: &HashMap<Span, crate::semantic::ids::FunctionId>,
    ) {
        let frame = self.frames.pop().expect("statement frame");
        let mut children = frame.children;
        let effects = match statement {
            Stmt::If(branch) => {
                let mut block = |body: &Block| {
                    sequence_block(
                        body,
                        &self.statements,
                        &self.fallthrough,
                        &mut self.summary,
                        &mut self.captured.terms,
                        self.yes_term,
                    )
                };
                let (yes, yes_fall) = block(&branch.then_block);
                let (no, no_fall) = branch
                    .else_block
                    .as_ref()
                    .map_or((0, self.yes_term), &mut block);
                let condition = self.captured.expressions[&branch.cond.id()];
                let condition_effects = self.expressions[&branch.cond.id()];
                let selected = self
                    .captured
                    .terms
                    .push(Term::Select(condition, yes_fall, no_fall));
                let falls = self.captured.terms.push(Term::And(
                    self.expression_fallthrough[&branch.cond.id()],
                    selected,
                ));
                self.fallthrough.insert(statement.span(), falls);
                let selected = self.summary.control(Control::Branch { condition, yes, no });
                let selected = self.summary.control(Control::Branch {
                    condition: self.expression_fallthrough[&branch.cond.id()],
                    yes: selected,
                    no: 0,
                });
                self.summary
                    .control(Control::Sequence(vec![condition_effects, selected]))
            }
            Stmt::Return(statement) => {
                let value = statement
                    .value
                    .as_ref()
                    .map(|value| self.captured.expressions[&value.id()])
                    .unwrap_or_else(|| self.captured.terms.push(Term::Constant(Scalar::Unknown)));
                let returned = self.summary.control(Control::Return(value));
                children.push(self.summary.control(Control::Branch {
                    condition: frame.falls,
                    yes: returned,
                    no: 0,
                }));
                self.summary.control(Control::Sequence(children))
            }
            Stmt::Lock(_) | Stmt::SuperInit(_) => {
                // Constructor dispatch uses the same checked identity and
                // argument terms as ordinary calls. Missing metadata remains
                // conservative, as does implicit lock acquisition.
                let operation = if let Stmt::SuperInit(init) = statement
                    && let Some(&target) = constructors.get(&init.span)
                {
                    Control::Dispatch {
                        targets: vec![target],
                        arguments: init
                            .args
                            .iter()
                            .map(|arg| self.captured.expressions[&arg.expr.id()])
                            .collect(),
                    }
                } else {
                    Control::Wait
                };
                let waiting = self.summary.control(operation);
                self.summary.locations[waiting] = Some(statement.span());
                children.push(waiting);
                self.summary.control(Control::Sequence(children))
            }
            _ => self.summary.control(Control::Sequence(children)),
        };
        self.fallthrough
            .entry(statement.span())
            .or_insert(match statement {
                Stmt::Return(_) => self.no_term,
                Stmt::Expr(stmt) => self.expression_fallthrough[&stmt.expr.id()],
                Stmt::Let(stmt) => self.expression_fallthrough[&stmt.init.id()],
                // Loops may execute zero times; deferred bodies do
                // not determine whether this statement falls through.
                _ => self.yes_term,
            });
        self.statements.insert(statement.span(), effects);
        self.frames.last_mut().expect("parent frame").append(
            effects,
            self.fallthrough[&statement.span()],
            &mut self.summary,
            &mut self.captured.terms,
        );
    }

    fn finish(mut self, root: AstEvent<'_>) -> CapturedBody {
        assert_eq!(self.frames.len(), 1, "balanced body capture");
        self.summary.entry = if let AstEvent::Block(body) = root {
            sequence_block(
                body,
                &self.statements,
                &self.fallthrough,
                &mut self.summary,
                &mut self.captured.terms,
                self.yes_term,
            )
            .0
        } else {
            let mut children = self.frames.pop().expect("root frame").children;
            if let AstEvent::Expr(expression) = root {
                children.push(
                    self.summary
                        .control(Control::Return(self.captured.expressions[&expression.id()])),
                );
            }
            self.summary.control(Control::Sequence(children))
        };
        self.summary.terms = self.captured.terms;
        CapturedBody {
            summary: self.summary,
            expression_effects: self
                .expressions
                .into_iter()
                .map(|(id, effects)| (id, (effects, self.operations[&id])))
                .collect(),
        }
    }
}

/// Each statement contributes one gate and one fallthrough conjunction. This
/// preserves shared control nodes rather than copying the suffix into exits.
fn sequence_block(
    body: &Block,
    statements: &HashMap<Span, usize>,
    fallthrough: &HashMap<Span, TermId>,
    summary: &mut Summary,
    terms: &mut Terms,
    initial: TermId,
) -> (usize, TermId) {
    let mut alive = initial;
    let mut effects = Vec::with_capacity(body.stmts.len());
    for statement in &body.stmts {
        let own = statements[&statement.span()];
        effects.push(summary.control(Control::Branch {
            condition: alive,
            yes: own,
            no: 0,
        }));
        alive = terms.push(Term::And(alive, fallthrough[&statement.span()]));
    }
    (summary.control(Control::Sequence(effects)), alive)
}

/// Capture a body once. Assignments anywhere in the root conservatively erase
/// a binding's value, including assignments in nested closures and loops.
/// Shadowed names have separate lexical stacks; conservative write erasure may
/// lose precision but cannot restore a value after a possible mutation.
pub(crate) fn capture_terms(
    root: AstEvent<'_>,
    parameters: &[(&str, bool)],
    capture_slots: &HashMap<ExprId, Vec<(&str, bool)>>,
    binding_policy: impl Fn(&str) -> (bool, bool),
    resolved_constant: impl Fn(&Expr) -> Option<Scalar>,
    pattern_constant: &impl Fn(&Expr, &crate::parser::ast::Pattern) -> Option<Scalar>,
    mut operation: impl FnMut(&Expr, &mut CapturedTerms) -> (Control, bool),
) -> CapturedTerms {
    let mut captured = CapturedTerms {
        terms: Terms::default(),
        expressions: HashMap::new(),
        callees: HashMap::new(),
        operations: HashMap::new(),
    };
    let unknown = captured.terms.push(Term::Constant(Scalar::Unknown));
    let mut names: HashMap<&str, Vec<TermId>> = HashMap::new();
    for (index, &(name, reference)) in parameters.iter().enumerate() {
        let term = if binding_policy(name).0 || reference {
            unknown
        } else {
            let value = captured.terms.push(Term::Formal(index));
            captured
                .terms
                .push(Term::Local(value, binding_policy(name).1))
        };
        names.entry(name).or_default().push(term);
    }
    let mut scopes: Vec<Vec<&str>> = Vec::new();
    let mut bindings = HashMap::new();
    let mut walk = AstWalk::new(root);
    while let Some(event) = walk.next() {
        match event {
            AstEvent::EnterScope => scopes.push(Vec::new()),
            AstEvent::ExitScope => {
                for name in scopes.pop().expect("balanced lexical scopes") {
                    names.get_mut(name).expect("bound local").pop();
                }
            }
            AstEvent::Stmt(Stmt::Let(local)) => {
                bindings.insert(local.name.as_ptr() as usize, local.init.id());
            }
            AstEvent::Bind(name) => {
                let value = bindings
                    .remove(&(name.as_ptr() as usize))
                    .and_then(|id| captured.expressions.get(&id).copied())
                    .filter(|_| !binding_policy(name).0)
                    .unwrap_or(unknown);
                let value = captured
                    .terms
                    .push(Term::Local(value, binding_policy(name).1));
                names.entry(name).or_default().push(value);
                scopes.last_mut().expect("binding scope").push(name);
            }
            AstEvent::Lambda(_) => {
                // Lambda bodies are captured with their own formal/capture
                // environment, never with the enclosing function's slots.
                walk.skip_children();
            }
            AstEvent::ExitExpr(expression) => {
                if let ExprKind::Call { data } = &expression.kind
                    && let Some(&target) = names
                        .get(data.callee.as_str())
                        .and_then(|stack| stack.last())
                {
                    captured.callees.insert(expression.id(), target);
                }
                let resolved = match &expression.kind {
                    ExprKind::Var { name } => names
                        .get(name.as_str())
                        .and_then(|values| values.last())
                        .copied(),
                    _ => None,
                }
                .or_else(|| {
                    resolved_constant(expression)
                        .map(|value| captured.terms.push(Term::Constant(value)))
                });
                let mut value =
                    captured
                        .terms
                        .capture_expression(expression, &captured.expressions, resolved);
                if let ExprKind::Match { data } = &expression.kind
                    && data.arms.iter().all(|arm| arm.guard.is_empty())
                {
                    use crate::parser::ast::{MatchBody, Pattern};
                    let scrutinee = captured.expressions[&data.scrutinee.id()];
                    let mut selected = unknown;
                    for arm in data.arms.iter().rev() {
                        let result = match &arm.body {
                            MatchBody::Expr(expr) => captured.expressions[&expr.id()],
                            MatchBody::Block(_) => unknown,
                        };
                        let constant = pattern_constant(&data.scrutinee, &arm.pattern);
                        if constant.is_none()
                            && matches!(
                                arm.pattern,
                                Pattern::Wildcard(..) | Pattern::Binding { .. }
                            )
                        {
                            selected = result;
                        } else {
                            let constant = captured
                                .terms
                                .push(Term::Constant(constant.unwrap_or(Scalar::Unknown)));
                            let condition = captured.terms.push(Term::Equal(scrutinee, constant));
                            selected = captured
                                .terms
                                .push(Term::Select(condition, result, selected));
                        }
                    }
                    value = selected;
                }
                if matches!(expression.kind, ExprKind::Lambda { .. })
                    && let Some(slots) = capture_slots.get(&expression.id())
                    && !slots.is_empty()
                {
                    let captures = slots
                        .iter()
                        .map(|&(name, mutable)| {
                            if mutable || binding_policy(name).0 {
                                unknown
                            } else {
                                names
                                    .get(name)
                                    .and_then(|stack| stack.last())
                                    .copied()
                                    .unwrap_or(unknown)
                            }
                        })
                        .collect();
                    value = captured.terms.push(Term::BindCaptures(value, captures));
                }
                captured.expressions.insert(expression.id(), value);
                let (own, callable_result) = operation(expression, &mut captured);
                if callable_result {
                    let invocation = match &own {
                        Control::Call { target, arguments } => Some((*target, arguments.clone())),
                        Control::Dispatch { targets, arguments } => {
                            let target = captured
                                .terms
                                .push(Term::Constant(Scalar::callable_set(targets)));
                            Some((target, arguments.clone()))
                        }
                        _ => None,
                    };
                    if let Some((target, arguments)) = invocation {
                        let returned = captured.terms.push(Term::CallResult(target, arguments));
                        captured.expressions.insert(expression.id(), returned);
                    }
                }
                captured.operations.insert(expression.id(), own);
            }
            _ => {}
        }
    }
    captured
}
