//! Bounded static work estimates, separate from all safety/progress proofs.
//! Counts are heuristic expression units, never time or guaranteed speedup.
//! Counted ranges are multiplied, recursive specializations are memoized, and
//! unsupported/value-dependent control remains unknown. No user code is run.
use crate::diagnostics::Span;
use crate::parser::ast::{self, BinOp, Block, ExprKind, Param, Stmt};
use std::collections::HashMap;

type Env = im::HashMap<String, Option<i64>>;
type Cost = Option<usize>;
const DEPTH: usize = 64;
const NODES: usize = 16_384;
const STATES: usize = 4096;
const STEPS: usize = 262_144;

#[derive(Default)]
pub(super) struct Estimates {
    // Absent sites use summary costs; present None means a modeled call's
    // specialized cost is unknown and must not fall back to a summary.
    pub sites: HashMap<String, HashMap<usize, Cost>>,
    pub nodes: usize,
    pub states: usize,
    pub steps: usize,
}
#[derive(Default)]
pub(super) struct Program {
    functions: indexmap::IndexMap<String, Function>,
    nodes: usize,
}
struct Function {
    params: Vec<String>,
    body: Vec<Statement>,
}
struct Statement {
    start: usize,
    kind: StatementKind,
}
enum StatementKind {
    Bind(String, bool, Expression),
    Expr(Expression),
    Return(Option<Expression>),
    If(Expression, Vec<Statement>, Vec<Statement>),
    For(String, Expression, Expression, Vec<Statement>),
    Unknown,
}
enum Expression {
    Value(Option<i64>),
    Var(String),
    Binary(BinOp, Box<Expression>, Box<Expression>),
    Neg(Box<Expression>),
    Call(String, Vec<Expression>),
    Unknown,
}
struct Lower<F> {
    resolve: F,
    nodes: usize,
}
impl<F: Fn(Span) -> Option<String>> Lower<F> {
    fn enter(&mut self, depth: usize) -> bool {
        if depth >= DEPTH || self.nodes >= NODES {
            return false;
        }
        self.nodes += 1;
        true
    }
    fn expression(&mut self, e: &ast::Expr, depth: usize) -> Expression {
        if !self.enter(depth) {
            return Expression::Unknown;
        }
        match &e.kind {
            ExprKind::Integer { value } => Expression::Value(i64::try_from(*value).ok()),
            ExprKind::Bool { value } => Expression::Value(Some(i64::from(*value))),
            ExprKind::Float { .. } | ExprKind::Char { .. } => Expression::Value(None),
            ExprKind::Var { name } => Expression::Var(name.clone()),
            ExprKind::Binary { data } => Expression::Binary(
                data.op.clone(),
                Box::new(self.expression(&data.lhs, depth + 1)),
                Box::new(self.expression(&data.rhs, depth + 1)),
            ),
            ExprKind::Unary { data } if data.op == ast::UnaryOp::Neg => {
                Expression::Neg(Box::new(self.expression(&data.expr, depth + 1)))
            }
            ExprKind::Call { data } if data.spawn.is_none() => self.call(e, &data.args, depth),
            ExprKind::StaticCall { data }
                if data.spawn.is_none() && !data.is_bare_member(e.span()) =>
            {
                self.call(e, &data.args, depth)
            }
            _ => Expression::Unknown,
        }
    }
    fn call(&mut self, e: &ast::Expr, args: &[ast::CallArg], depth: usize) -> Expression {
        let Some(target) = (self.resolve)(e.span()) else {
            return Expression::Unknown;
        };
        if args.len() > NODES.saturating_sub(self.nodes) {
            return Expression::Unknown;
        }
        Expression::Call(
            target,
            args.iter()
                .map(|a| self.expression(&a.expr, depth + 1))
                .collect(),
        )
    }
    fn block(&mut self, block: &Block, depth: usize) -> Vec<Statement> {
        let mut statements = Vec::new();
        for stmt in &block.stmts {
            let kind = if !self.enter(depth) {
                StatementKind::Unknown
            } else {
                match stmt {
                    Stmt::Let(s) => StatementKind::Bind(
                        s.name.clone(),
                        s.mutable,
                        self.expression(&s.init, depth + 1),
                    ),
                    Stmt::Assign(s) => StatementKind::Bind(
                        s.name.clone(),
                        true,
                        self.expression(&s.value, depth + 1),
                    ),
                    Stmt::Expr(s) => StatementKind::Expr(self.expression(&s.expr, depth + 1)),
                    Stmt::Return(s) => StatementKind::Return(
                        s.value.as_ref().map(|e| self.expression(e, depth + 1)),
                    ),
                    Stmt::If(s) => StatementKind::If(
                        self.expression(&s.cond, depth + 1),
                        self.block(&s.then_block, depth + 1),
                        s.else_block
                            .as_ref()
                            .map(|b| self.block(b, depth + 1))
                            .unwrap_or_default(),
                    ),
                    Stmt::For(s) => {
                        if let ExprKind::Range { data } = &s.iterable.kind {
                            StatementKind::For(
                                s.name.clone(),
                                self.expression(&data.start, depth + 1),
                                self.expression(&data.end, depth + 1),
                                self.block(&s.body, depth + 1),
                            )
                        } else {
                            StatementKind::Unknown
                        }
                    }
                    _ => StatementKind::Unknown,
                }
            };
            let exhausted = self.nodes >= NODES || depth >= DEPTH;
            statements.push(Statement {
                start: stmt.span().start,
                kind,
            });
            if exhausted {
                break;
            }
        }
        statements
    }
}
impl Program {
    pub fn add(
        &mut self,
        id: &str,
        block: &Block,
        params: &[Param],
        receiver: bool,
        resolve: impl Fn(Span) -> Option<String>,
    ) {
        // Receiver/generic dispatch costs keep the existing summary fallback.
        if receiver {
            return;
        }
        let mut lower = Lower { resolve, nodes: 0 };
        let mut body = lower.block(block, 0);
        if lower.nodes >= NODES {
            body.push(Statement {
                start: block.span.end,
                kind: StatementKind::Unknown,
            });
        }
        self.nodes += lower.nodes;
        self.functions.insert(
            id.into(),
            Function {
                params: params.iter().map(|p| p.name.clone()).collect(),
                body,
            },
        );
    }
    pub fn estimate(self) -> Estimates {
        let mut evaluator = Evaluator {
            program: &self,
            cache: HashMap::new(),
            steps: 0,
            states: 0,
        };
        let mut estimates = Estimates {
            nodes: self.nodes,
            ..Estimates::default()
        };
        // Source insertion order is stable without a whole-program sort.
        for (id, function) in &self.functions {
            let mut sites = HashMap::new();
            let mut env = Env::new();
            // Bound work per root as well as recursive specialization. Memoized
            // states are shared across roots; unknown results are cached too.
            evaluator.steps = 0;
            for statement in &function.body {
                let (_, _, task) = evaluator.statement(statement, &mut env, 0);
                if let StatementKind::Bind(_, _, Expression::Call(target, _))
                | StatementKind::Expr(Expression::Call(target, _)) = &statement.kind
                    && self.functions.contains_key(target)
                {
                    sites.insert(statement.start, task);
                }
            }
            estimates.sites.insert(id.clone(), sites);
            estimates.steps += evaluator.steps;
        }
        estimates.states = evaluator.states;
        estimates
    }
}
struct Evaluator<'a> {
    program: &'a Program,
    cache: HashMap<(String, Vec<Option<i64>>), Cost>,
    steps: usize,
    states: usize,
}
#[derive(Clone, Copy)]
struct Value {
    cost: Cost,
    value: Option<i64>,
    task: Cost,
}
impl Value {
    fn unknown() -> Self {
        Self {
            cost: None,
            value: None,
            task: None,
        }
    }
}
fn add(a: Cost, b: Cost) -> Cost {
    Some(a?.saturating_add(b?))
}
impl Evaluator<'_> {
    fn enter(&mut self, depth: usize) -> bool {
        if depth >= 256 || self.steps >= STEPS {
            return false;
        }
        self.steps += 1;
        true
    }
    fn call(&mut self, target: &str, args: Vec<Option<i64>>, depth: usize) -> Cost {
        let key = (target.to_owned(), args);
        if let Some(cost) = self.cache.get(&key) {
            return *cost;
        }
        if self.states >= STATES || !self.enter(depth) {
            return None;
        }
        let function = self.program.functions.get(target)?;
        if function.params.len() != key.1.len() {
            return None;
        }
        self.states += 1;
        // Active cycles see unknown rather than recursing forever.
        self.cache.insert(key.clone(), None);
        let mut env: Env = function
            .params
            .iter()
            .cloned()
            .zip(key.1.iter().copied())
            .collect();
        let cost = self.block(&function.body, &mut env, depth + 1).0;
        self.cache.insert(key, cost);
        cost
    }
    fn expression(&mut self, e: &Expression, env: &Env, depth: usize) -> Value {
        if !self.enter(depth) {
            return Value::unknown();
        }
        let (cost, value, task) = match e {
            Expression::Value(v) => (Some(1), *v, None),
            Expression::Var(name) => (Some(1), env.get(name).copied().flatten(), None),
            Expression::Neg(e) => {
                let v = self.expression(e, env, depth + 1);
                (
                    add(Some(1), v.cost),
                    v.value.and_then(i64::checked_neg),
                    None,
                )
            }
            Expression::Binary(op, lhs, rhs) => {
                let a = self.expression(lhs, env, depth + 1);
                // Short-circuiting must not count an unexecuted expensive call.
                if matches!((op, a.value), (BinOp::And, Some(0)))
                    || matches!((op, a.value), (BinOp::Or, Some(1)))
                {
                    (add(Some(1), a.cost), a.value, None)
                } else if matches!(op, BinOp::And | BinOp::Or) && a.value.is_none() {
                    return Value::unknown();
                } else {
                    let b = self.expression(rhs, env, depth + 1);
                    (
                        add(Some(1), add(a.cost, b.cost)),
                        a.value.zip(b.value).and_then(|(a, b)| binary(op, a, b)),
                        None,
                    )
                }
            }
            Expression::Call(target, args) => {
                let mut cost = Some(1);
                let args = args
                    .iter()
                    .map(|e| {
                        let v = self.expression(e, env, depth + 1);
                        cost = add(cost, v.cost);
                        v.value
                    })
                    .collect();
                let task = self.call(target, args, depth + 1);
                (add(cost, task), None, task)
            }
            Expression::Unknown => return Value::unknown(),
        };
        Value { cost, value, task }
    }
    // The bool denotes an unconditional return. Unknown control stops a callee
    // estimate, but never prevents later independent root sites being estimated.
    fn block(&mut self, block: &[Statement], env: &mut Env, depth: usize) -> (Cost, bool) {
        let mut cost = Some(0);
        for statement in block {
            let (next, returned, _) = self.statement(statement, env, depth + 1);
            cost = add(cost, next);
            if returned || cost.is_none() {
                return (cost, returned);
            }
        }
        (cost, false)
    }
    fn statement(&mut self, s: &Statement, env: &mut Env, depth: usize) -> (Cost, bool, Cost) {
        if !self.enter(depth) {
            return (None, false, None);
        }
        match &s.kind {
            StatementKind::Bind(name, mutable, e) => {
                let v = self.expression(e, env, depth + 1);
                env.insert(name.clone(), if *mutable { None } else { v.value });
                (v.cost, false, v.task)
            }
            StatementKind::Expr(e) => {
                let v = self.expression(e, env, depth + 1);
                (v.cost, false, v.task)
            }
            StatementKind::Return(e) => (
                e.as_ref()
                    .map_or(Some(0), |e| self.expression(e, env, depth + 1).cost),
                true,
                None,
            ),
            StatementKind::If(cond, yes, no) => {
                let v = self.expression(cond, env, depth + 1);
                let Some(value) = v.value else {
                    return (None, false, None);
                };
                let (cost, returned) = self.block(
                    if value != 0 { yes } else { no },
                    &mut env.clone(),
                    depth + 1,
                );
                (add(v.cost, cost), returned, None)
            }
            StatementKind::For(name, start, end, body) => {
                let start = self.expression(start, env, depth + 1);
                let end = self.expression(end, env, depth + 1);
                let Some((a, b)) = start.value.zip(end.value) else {
                    return (None, false, None);
                };
                let Some(trips) = b
                    .checked_sub(a)
                    .and_then(|n| usize::try_from(n.max(0)).ok())
                else {
                    return (None, false, None);
                };
                let header = add(start.cost, end.cost);
                if trips == 0 {
                    return (header, false, None);
                }
                let mut nested = env.clone();
                nested.insert(name.clone(), None);
                let (cost, returned) = self.block(body, &mut nested, depth + 1);
                // Early exits and induction-dependent control are not multiplied.
                if returned {
                    return (None, false, None);
                }
                (
                    add(
                        header,
                        cost.map(|n| n.saturating_add(1).saturating_mul(trips)),
                    ),
                    false,
                    None,
                )
            }
            StatementKind::Unknown => {
                env.clear();
                (None, false, None)
            }
        }
    }
}
fn binary(op: &BinOp, a: i64, b: i64) -> Option<i64> {
    Some(match op {
        BinOp::Add => a.checked_add(b)?,
        BinOp::Sub => a.checked_sub(b)?,
        BinOp::Mul => a.checked_mul(b)?,
        BinOp::Div => a.checked_div(b)?,
        BinOp::Rem => a.checked_rem(b)?,
        BinOp::Eq => i64::from(a == b),
        BinOp::Ne => i64::from(a != b),
        BinOp::Lt => i64::from(a < b),
        BinOp::Le => i64::from(a <= b),
        BinOp::Gt => i64::from(a > b),
        BinOp::Ge => i64::from(a >= b),
        BinOp::BitAnd => a & b,
        BinOp::BitOr => a | b,
        BinOp::BitXor => a ^ b,
        BinOp::And => i64::from(a != 0 && b != 0),
        BinOp::Or => i64::from(a != 0 || b != 0),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_benefit_sites_distinguish_unmodeled_and_unknown() {
        for n in [8, 32, 128] {
            let mut program = Program::default();
            for (id, kind) in [
                (
                    "known",
                    StatementKind::Return(Some(Expression::Value(Some(1)))),
                ),
                ("unknown", StatementKind::Unknown),
            ] {
                program.functions.insert(
                    id.into(),
                    Function {
                        params: Vec::new(),
                        body: vec![Statement { start: 0, kind }],
                    },
                );
            }
            let mut body = Vec::new();
            for i in 0..n {
                for (offset, kind) in [
                    (0, StatementKind::Expr(Expression::Unknown)),
                    (
                        1,
                        StatementKind::Expr(Expression::Call("missing".into(), Vec::new())),
                    ),
                    (
                        2,
                        StatementKind::Bind(
                            "value".into(),
                            false,
                            Expression::Call("known".into(), Vec::new()),
                        ),
                    ),
                    (
                        3,
                        StatementKind::Expr(Expression::Call("unknown".into(), Vec::new())),
                    ),
                    (4, StatementKind::Expr(Expression::Value(Some(1)))),
                ] {
                    body.push(Statement {
                        start: 5 * i + offset,
                        kind,
                    });
                }
            }
            program.functions.insert(
                "root".into(),
                Function {
                    params: Vec::new(),
                    body,
                },
            );
            let estimates = program.estimate();
            let sites = &estimates.sites["root"];
            assert_eq!(sites.len(), 2 * n);
            for i in 0..n {
                assert!(!sites.contains_key(&(5 * i)));
                assert!(!sites.contains_key(&(5 * i + 1)));
                assert_eq!(sites.get(&(5 * i + 2)), Some(&Some(1)));
                assert_eq!(sites.get(&(5 * i + 3)), Some(&None));
                assert!(!sites.contains_key(&(5 * i + 4)));
            }
            assert!(estimates.sites["known"].is_empty());
            assert!(estimates.sites["unknown"].is_empty());
            assert_eq!(estimates.states, 2);
            assert!(estimates.steps <= 12 * n + 16);
            eprintln!(
                "groups={n} sites={} states={} steps={}",
                sites.len(),
                estimates.states,
                estimates.steps
            );
        }
    }
}
