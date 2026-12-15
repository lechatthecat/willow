//! Conservative lexical discharge proof for tasks holding reference arguments.
//! Resolved joins and locally tracked TaskScope joins discharge captured loans.
//! Shared and mutable scalar declarations are supported; this pass still rejects task
//! escape independently of the declaration restrictions for other references.
use crate::id_collections::{IdMap, IdSet};
use crate::parser::ast::ExprKind;
use crate::semantic::builtin_constructors::BuiltinConstructor;
use std::collections::{HashMap, HashSet};

use super::builtin_types::{self, BuiltinTypeId};
use super::intrinsics::{BuiltinCalls, Intrinsic};
use super::type_checker::recovery_loans::{self, RecoveryLoans};
use crate::diagnostics::{Diagnostic, ErrorCode, Label, Severity, Span};
use crate::parser::ast::*;
use crate::parser::iter::{AstEvent, AstWalk};

/// Resolved reference argument facts. Task return type alone does not imply
/// retention: a synchronous callee may return an independent task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReferenceArgMode {
    pub mutable: bool,
    pub retained: bool,
}

#[derive(Clone)]
struct BorrowedTask {
    call: ExprId,
    origin: Span,
    block: Span,
    references: Vec<(Span, Option<bool>)>,
    places: Vec<(String, bool, Span)>,
}

pub fn check(
    program: &Program,
    types: &IdMap<ExprId, Type>,
    modes: &IdMap<ExprId, ReferenceArgMode>,
    calls: &BuiltinCalls,
) -> Vec<Diagnostic> {
    check_with(program, types, modes, calls, |_, compute| Ok(compute()))
        .expect("standalone borrow analysis is infallible")
}

pub(crate) enum BorrowRoot {
    Block(BodyId),
    Initializer(ExprId),
}

/// Preserve the established initializer-first emission order while allowing
/// the session to memoize each root independently. One shared deduplication
/// set at aggregation retains injected defaults with shared source ExprIds.
pub(crate) fn check_with(
    program: &Program,
    types: &IdMap<ExprId, Type>,
    modes: &IdMap<ExprId, ReferenceArgMode>,
    calls: &BuiltinCalls,
    mut evaluate: impl FnMut(
        BorrowRoot,
        &mut dyn FnMut() -> BorrowReport,
    ) -> anyhow::Result<BorrowReport>,
) -> anyhow::Result<Vec<Diagnostic>> {
    let mut reports = Vec::new();
    for job in jobs(program, modes) {
        reports.extend(evaluate(job.root(), &mut || {
            job.check(types, modes, calls)
        })?);
    }
    Ok(collect_reports(reports))
}

pub(crate) struct BorrowJob<'a> {
    root: AstEvent<'a>,
    boundary: Span,
    initializer: Option<Span>,
}
impl BorrowJob<'_> {
    pub(crate) fn root(&self) -> BorrowRoot {
        match self.root {
            AstEvent::Block(block) => BorrowRoot::Block(block.id),
            AstEvent::Expr(expr) => BorrowRoot::Initializer(expr.id()),
            _ => unreachable!("borrow query root"),
        }
    }
    pub(crate) fn check(
        &self,
        types: &IdMap<ExprId, Type>,
        modes: &IdMap<ExprId, ReferenceArgMode>,
        calls: &BuiltinCalls,
    ) -> BorrowReport {
        let mut checker = Checker {
            types,
            modes,
            calls,
            errors: Vec::new(),
            reported: Default::default(),
        };
        checker.walk(self.root, self.boundary, self.initializer);
        checker.errors
    }
}
pub(crate) fn jobs<'a>(
    program: &'a Program,
    modes: &IdMap<ExprId, ReferenceArgMode>,
) -> Vec<BorrowJob<'a>> {
    if !modes.values().any(|mode| mode.retained) {
        return Vec::new();
    }
    let mut blocks = Vec::new();
    let mut initializers = Vec::new();
    for item in &program.items {
        match item {
            Item::Function(f) => blocks.push(&f.body),
            Item::Class(c) => {
                blocks.extend(c.methods.iter().map(|m| &m.body));
                blocks.extend(c.constructors.iter().map(|constructor| &constructor.body));
                initializers.extend(
                    c.fields.iter().filter_map(|field| {
                        field.initializer.as_ref().map(|init| (init, field.span))
                    }),
                );
            }
            Item::Interface(interface) => blocks.extend(
                interface
                    .methods
                    .iter()
                    .filter_map(|method| method.default_body.as_ref()),
            ),
            _ => {}
        }
    }
    initializers
        .into_iter()
        .map(|(expr, boundary)| BorrowJob {
            root: AstEvent::Expr(expr),
            boundary,
            initializer: Some(expr.span()),
        })
        .chain(blocks.into_iter().map(|block| BorrowJob {
            root: AstEvent::Block(block),
            boundary: block.span,
            initializer: None,
        }))
        .filter(|job| has_retained_argument(job.root, modes))
        .collect()
}
pub(crate) fn collect_reports(reports: BorrowReport) -> Vec<Diagnostic> {
    let mut reported = HashSet::new();
    reports
        .into_iter()
        .filter_map(|(id, diagnostic)| reported.insert(id).then_some(diagnostic))
        .collect()
}

/// Keep the query inventory local to roots containing an actual task loan.
/// Otherwise removing the last spawn drops every root's cached empty report,
/// and adding it back needlessly rechecks all unrelated functions. Walking
/// each top-level root once is linear in syntax size, including lambdas.
fn has_retained_argument(root: AstEvent<'_>, modes: &IdMap<ExprId, ReferenceArgMode>) -> bool {
    AstWalk::new(root).any(|event| {
        matches!(event, AstEvent::Expr(expr) if modes.get(&expr.id()).is_some_and(|mode| mode.retained))
    })
}

pub(crate) type BorrowReport = Vec<(ExprId, Diagnostic)>;

struct Checker<'a> {
    types: &'a IdMap<ExprId, Type>,
    modes: &'a IdMap<ExprId, ReferenceArgMode>,
    calls: &'a BuiltinCalls,
    errors: BorrowReport,
    reported: IdSet<ExprId>,
}

impl Checker<'_> {
    fn borrowed_call(&self, expr: &Expr, block: Span) -> Option<BorrowedTask> {
        let ty = self.types.get(&expr.id())?;
        builtin_types::unary_arg(ty, BuiltinTypeId::Task)?;
        let args = reference_call_args(expr)?;
        let references: Vec<_> = args
            .iter()
            .filter_map(|arg| match arg.mode {
                CallArgMode::Reference { ampersand_span, .. } => {
                    let mode = self.modes.get(&arg.expr.id())?;
                    mode.retained
                        .then_some((ampersand_span, Some(mode.mutable)))
                }
                CallArgMode::Value => None,
            })
            .collect();
        (!references.is_empty()).then(|| BorrowedTask {
            call: expr.id(),
            origin: expr.span(),
            block,
            references,
            places: reference_places(args, self.modes).collect(),
        })
    }

    /// The tasks a join waits for: `t.join()` and `t.join_result()` wait
    /// for `t`.
    fn joined_tasks<'e>(&self, expr: &'e Expr) -> Vec<&'e Expr> {
        match expr {
            Expr {
                kind: ExprKind::MethodCall { data: c },

                id: _c_id,
                ..
            } if matches!(
                self.calls.get(&_c_id.to_owned()),
                Some(Intrinsic::TaskJoin | Intrinsic::TaskJoinResult)
            ) && c.spawn.is_none()
                && self.types.get(&c.object.id()).is_some_and(|ty| {
                    builtin_types::unary_arg(ty, BuiltinTypeId::Task).is_some()
                }) =>
            {
                vec![&c.object]
            }
            Expr {
                kind: ExprKind::Call { data: c },

                id: _c_id,
                ..
            } if c.spawn.is_none()
                && self.calls.get(&_c_id.to_owned()) == Some(&Intrinsic::TaskJoin) =>
            {
                c.args.iter().map(|argument| &argument.expr).collect()
            }
            _ => Vec::new(),
        }
    }

    fn escape(&mut self, task: &BorrowedTask, span: Span) {
        if !self.reported.insert(task.call) {
            return;
        }
        let mut diagnostic = Diagnostic::new(
            Severity::Error, ErrorCode::E1708,
            "task reference borrow escapes its discharge block",
        ).with_label(Label::primary(span, "task must finish before its originating block exits"))
         .with_label(Label::secondary(task.origin, "task captures reference arguments here"))
         .with_label(Label::secondary(task.block, "borrow discharge block"))
         .with_help("join the task or its TaskScope.finish() result before any transfer or exit; a nested straight-line block is allowed, a conditional, loop, defer or callable is not");
        for &(reference, mutable) in &task.references {
            diagnostic = diagnostic.with_label(Label::secondary(
                reference,
                match mutable {
                    Some(true) => "mutable borrow captured by this task",
                    Some(false) => "shared borrow captured by this task",
                    None => "borrow captured by this task",
                },
            ));
        }
        self.errors.push((task.call, diagnostic));
    }

    /// One source-order walk handles both local discharge and ancestor uses.
    /// Names resolve through binding stacks; exits drain indexed active tasks,
    /// so already-reported tasks never multiply work at later exits.
    #[allow(
        clippy::too_many_lines,
        reason = "one source-order event dispatch pairs scope and statement entry/exit against the same binding and active-task stacks, including deferred and lambda boundaries"
    )]
    fn walk<'a>(&mut self, root: AstEvent<'a>, boundary: Span, escape_label: Option<Span>) {
        let mut state = WalkState::default();
        state.recovery.enter_scope(0);
        let mut next_block = None;
        let mut straight_block = None;
        let mut statements = Vec::new();
        let mut callable = 0usize;
        let mut loops = 0usize;
        let mut deferred = 0usize;
        let mut awaited = HashSet::new();
        let mut joined_pending = HashMap::new();
        let mut reference_arguments = HashMap::new();
        let mut conditional = HashSet::new();
        let mut conditional_depth = 0usize;
        for event in AstWalk::new(root) {
            count_event();
            for call in state.recovery.statement_event(event, callable) {
                state.escape(self, call, state.blocks.last().map_or(boundary, |b| b.span));
            }
            match event {
                AstEvent::Block(block) => {
                    let straight = straight_block.take() == Some(block.id)
                        && !super::type_checker::analysis::block_may_recover(block, self.calls);
                    next_block = Some((block.span, straight));
                }
                AstEvent::EnterScope => {
                    state.recovery.enter_scope(callable);
                    state.scopes.push(Vec::new());
                    if let Some((span, straight)) = next_block.take() {
                        let region = if straight {
                            state.blocks.last().map_or(state.blocks.len(), |b| b.region)
                        } else {
                            state.blocks.len()
                        };
                        state.blocks.push(BlockState {
                            span,
                            region,
                            scope: state.scopes.len(),
                            pending: HashMap::new(),
                            scoped: Vec::new(),
                            conditional_depth,
                            deferred,
                        });
                    }
                }
                AstEvent::ExitScope => {
                    for call in state.recovery.exit_scope(callable) {
                        state.escape(self, call, state.blocks.last().map_or(boundary, |b| b.span));
                    }
                    if let Some(block) = state
                        .blocks
                        .pop_if(|block| block.scope == state.scopes.len())
                    {
                        for call in block.pending.into_values().chain(block.scoped) {
                            state.escape(self, call, block.span);
                        }
                    }
                    for name in state
                        .scopes
                        .pop()
                        .expect("AST scope exit matches a pushed scope")
                        .into_iter()
                        .rev()
                    {
                        let bindings = state
                            .names
                            .get_mut(name)
                            .expect("scope bindings remain registered until scope exit");
                        bindings.pop();
                        if bindings.is_empty() {
                            state.names.remove(name);
                        }
                    }
                }
                AstEvent::Bind(name) => {
                    state.next_binding += 1;
                    state
                        .names
                        .entry(name)
                        .or_default()
                        .push((state.next_binding, None));
                    state
                        .scopes
                        .last_mut()
                        .expect("binding events occur inside an active scope")
                        .push(name);
                }
                AstEvent::Stmt(stmt) => {
                    if let Stmt::If(branch) = stmt
                        && branch.is_unconditional_scope()
                    {
                        straight_block = Some(branch.then_block.id);
                    }
                    let mut statement = StatementState {
                        allowed_call: None,
                        new_binding: None,
                        scope_binding: None,
                        scope_receiver: None,
                        transferred: None,
                        attach: None,
                    };
                    if let Stmt::Defer(defer) = stmt {
                        deferred += 1;
                        callable += 1;
                        state
                            .recovery
                            .enter_defer(callable, recovery_loans::captured_call(&defer.body));
                    }
                    let block_span = state.blocks.last().map_or(boundary, |b| b.span);
                    if let Stmt::Let(binding) = stmt
                        && let Some(task) = self.borrowed_call(&binding.init, block_span)
                    {
                        statement.allowed_call = Some(task.call);
                        let keys = task
                            .places
                            .iter()
                            .map(|(name, _, _)| state.place_key(name))
                            .collect();
                        statement.new_binding = Some(PendingBinding {
                            name: Some(binding.name.as_str()),
                            task,
                            keys,
                        });
                    }
                    let root = match stmt {
                        Stmt::Let(s) => Some(&s.init),
                        Stmt::Expr(s) => Some(&s.expr),
                        Stmt::Return(s) => s.value.as_ref(),
                        _ => None,
                    };
                    if deferred == 0 {
                        state.prepare_scope(
                            self,
                            stmt,
                            root,
                            &mut statement,
                            ScopePosition {
                                callable,
                                loops,
                                block: block_span,
                                conditional_depth,
                            },
                        );
                    }
                    statements.push(statement);
                    match stmt {
                        Stmt::While(_) | Stmt::For(_) => loops += 1,
                        Stmt::Assign(assign) => {
                            state.invalidate_scope(self, &assign.name, assign.span);
                            state.use_name(self, &assign.name, assign.span);
                        }
                        Stmt::Break(span) | Stmt::Continue(span) => {
                            state.exit(self, callable, Some(loops), *span)
                        }
                        _ => {}
                    }
                }
                AstEvent::ExitStmt(stmt) => {
                    if let Stmt::Let(binding) = stmt {
                        // Initializers see the previous binding. A join there
                        // may discharge it before the new name shadows it.
                        let old = state
                            .blocks
                            .last_mut()
                            .and_then(|block| block.pending.remove(binding.name.as_str()));
                        if let Some(call) = old
                            && statements
                                .last()
                                .and_then(|s| s.attach.map(|(_, call, _)| call))
                                != Some(call)
                        {
                            state.escape(self, call, binding.span);
                        }
                    }
                    if let Stmt::Return(ret) = stmt {
                        // The returned expression, including nested joins, runs
                        // before control leaves this callable.
                        state.exit(self, callable, None, ret.span);
                    }
                    if matches!(stmt, Stmt::While(_) | Stmt::For(_)) {
                        loops -= 1;
                    }
                    if let Stmt::Defer(defer) = stmt {
                        deferred -= 1;
                        callable -= 1;
                        for call in state.recovery.exit_defer(
                            recovery_loans::defer_recovers(&defer.body, self.calls),
                            callable,
                        ) {
                            state.escape(self, call, defer.span);
                        }
                    }
                    let statement = statements
                        .pop()
                        .expect("statement exit matches a pushed statement state");
                    if let Some((name, scope)) = statement.scope_binding {
                        let binding = state.names[name]
                            .last()
                            .expect("a newly bound name has an active binding stack")
                            .0;
                        state.scope_bindings.insert(binding, scope);
                    }
                    if let Some(PendingBinding { name, task, keys }) = statement.new_binding {
                        let call = task.call;
                        if let Some(name) = name {
                            state
                                .blocks
                                .last_mut()
                                .expect("pending tasks are registered inside an active block")
                                .pending
                                .insert(name, call);
                            state
                                .names
                                .get_mut(name)
                                .expect("a newly bound name has an active binding stack")
                                .last_mut()
                                .expect("a newly bound name has an active binding stack")
                                .1 = Some(call);
                        }
                        state.by_callable.entry(callable).or_default().insert(call);
                        state
                            .by_loop
                            .entry((callable, loops))
                            .or_default()
                            .insert(call);
                        state.retain_places(&task, keys);
                        state.active.insert(call, (task, callable, loops));
                    }
                    if let Some((scope, call, binding)) = statement.attach {
                        state.task_scopes[scope].tasks.push(call);
                        // Attachment does not shorten the original loan's
                        // lexical lifetime when it occurs in a nested scope.
                        let owner = state.origin_blocks[&call];
                        state
                            .blocks
                            .get_mut(owner)
                            .expect("an active task retains its originating block")
                            .scoped
                            .push(call);
                        if let Some(name) = binding {
                            state
                                .names
                                .get_mut(name)
                                .expect("a newly bound name has an active binding stack")
                                .last_mut()
                                .expect("a newly bound name has an active binding stack")
                                .1 = Some(call);
                        }
                    }
                }
                AstEvent::Expr(expr) => {
                    if conditional.contains(&expr.id()) {
                        conditional_depth += 1;
                    }
                    if let Some(args) = reference_call_args(expr) {
                        for argument in args {
                            if self.modes.contains_key(&argument.expr.id()) {
                                reference_arguments
                                    .insert(argument.expr.id(), (expr.id(), argument));
                            }
                        }
                    }
                    let joined_operand = awaited.remove(&expr.id());
                    match expr {
                        Expr {
                            kind: ExprKind::Lambda { .. },
                            ..
                        } => callable += 1,
                        // A joined task finishes before the enclosing
                        // expression continues, so its borrows end with it
                        // wherever the join is nested.
                        Expr {
                            kind: ExprKind::MethodCall { .. },
                            ..
                        }
                        | Expr {
                            kind: ExprKind::Call { .. },
                            ..
                        } => {
                            awaited.extend(self.joined_tasks(expr).into_iter().map(Expr::id));
                        }
                        Expr {
                            kind: ExprKind::Var { name },
                            span,
                            id,
                            ..
                        } => {
                            let statement = statements.last();
                            if statement.and_then(|s| s.scope_receiver) != Some(*id) {
                                state.invalidate_scope(self, name, *span);
                            }
                            // A join only reads its handle. Deferred/captured
                            // reads still escape the originating execution.
                            let local_join = joined_operand
                                && state.join_in_callable(name, callable)
                                && state
                                    .blocks
                                    .last()
                                    .is_some_and(|block| block.deferred == deferred);
                            if !local_join && statement.and_then(|s| s.transferred) != Some(*id) {
                                state.use_name(self, name, *span);
                            }
                        }
                        Expr {
                            kind: ExprKind::Binary { data: binary },
                            ..
                        } if matches!(binary.op, BinOp::And | BinOp::Or) => {
                            conditional.insert(binary.rhs.id());
                        }
                        Expr {
                            kind: ExprKind::Ternary { data: ternary },
                            ..
                        } => {
                            conditional.extend([ternary.then_expr.id(), ternary.else_expr.id()]);
                        }
                        Expr {
                            kind: ExprKind::Match { data: matched },
                            ..
                        } => {
                            for arm in &matched.arms {
                                conditional.extend(arm.guard.iter().map(|guard| guard.expr().id()));
                                if let MatchBody::Expr(body) = &arm.body {
                                    conditional.insert(body.id());
                                }
                            }
                        }
                        _ => {}
                    }
                    let span = state.blocks.last().map_or(boundary, |b| b.span);
                    if let Some(task) = self.borrowed_call(expr, span) {
                        if joined_operand {
                            // Publication occurs after its arguments. Keep an
                            // immediately joined task's loans until the join
                            // itself executes, including other join operands.
                            let keys = task
                                .places
                                .iter()
                                .map(|(name, _, _)| state.place_key(name))
                                .collect();
                            joined_pending.insert(expr.id(), (task, keys));
                        } else if Some(expr.id()) != statements.last().and_then(|s| s.allowed_call)
                        {
                            self.escape(&task, escape_label.unwrap_or_else(|| expr.span()));
                        }
                    }
                }
                AstEvent::ExitExpr(expr) => {
                    // Form the loan after this argument's place expression
                    // and all earlier arguments have been evaluated, before
                    // evaluating any later argument.
                    if let Some((call, argument)) = reference_arguments.remove(&expr.id()) {
                        state.check_overlap(self, call, std::slice::from_ref(argument));
                    }
                    if let Some((task, keys)) = joined_pending.remove(&expr.id()) {
                        let call = task.call;
                        state.by_callable.entry(callable).or_default().insert(call);
                        state
                            .by_loop
                            .entry((callable, loops))
                            .or_default()
                            .insert(call);
                        state.retain_places(&task, keys);
                        state.active.insert(call, (task, callable, loops));
                    }
                    // Only execution of the join ends a loan. A conditional
                    // expression does not establish discharge on the other
                    // path, and a nested callable cannot discharge its parent.
                    for operand in self.joined_tasks(expr) {
                        if let Expr {
                            kind: ExprKind::Var { name },
                            ..
                        } = operand
                        {
                            if state.join_in_callable(name, callable)
                                && let Some(call) = state.named_task(name)
                                && state.can_discharge(call, conditional_depth, deferred)
                            {
                                state.remove(call);
                            }
                        } else {
                            state.remove(operand.id());
                        }
                    }
                    if recovery_loans::may_panic(expr, self.types, self.calls) {
                        for call in state.recovery.expression_panic(expr.id(), callable) {
                            state.escape(self, call, expr.span());
                        }
                    }
                    match expr {
                        Expr {
                            kind: ExprKind::Lambda { .. },
                            ..
                        } => callable -= 1,
                        Expr {
                            kind: ExprKind::TryPropagate { .. },
                            span,
                            ..
                        } => state.exit(self, callable, None, *span),
                        _ => {}
                    }
                    if conditional.remove(&expr.id()) {
                        conditional_depth -= 1;
                    }
                }
                _ => {}
            }
        }
    }
}

fn reference_call_args(expr: &Expr) -> Option<&[CallArg]> {
    match expr {
        Expr {
            kind: ExprKind::Call { data: call },
            ..
        } => Some(&call.args),
        Expr {
            kind: ExprKind::MethodCall { data: call },
            ..
        } => Some(&call.args),
        Expr {
            kind: ExprKind::StaticCall { data: call },
            ..
        } => Some(&call.args),
        Expr {
            kind: ExprKind::New { data: call },
            ..
        } => Some(&call.args),
        _ => None,
    }
}

fn reference_places<'a>(
    args: &'a [CallArg],
    modes: &'a IdMap<ExprId, ReferenceArgMode>,
) -> impl Iterator<Item = (String, bool, Span)> + 'a {
    args.iter().filter_map(|arg| {
        let mode = modes.get(&arg.expr.id())?;
        let key = super::type_checker::analysis::reference_place_key(&arg.expr)?;
        Some((key, mode.mutable, arg.span))
    })
}

struct BlockState<'a> {
    span: Span,
    /// Shared by an outer block and its straight-line nested scopes. Lexical
    /// ownership still uses the actual block, so inner loans cannot escape.
    region: usize,
    scope: usize,
    pending: HashMap<&'a str, ExprId>,
    scoped: Vec<ExprId>,
    conditional_depth: usize,
    deferred: usize,
}
struct StatementState<'a> {
    allowed_call: Option<ExprId>,
    new_binding: Option<PendingBinding<'a>>,
    scope_binding: Option<(&'a str, usize)>,
    scope_receiver: Option<ExprId>,
    transferred: Option<ExprId>,
    attach: Option<(usize, ExprId, Option<&'a str>)>,
}
struct PendingBinding<'a> {
    name: Option<&'a str>,
    task: BorrowedTask,
    keys: Vec<(usize, String)>,
}
#[derive(Default)]
struct WalkState<'a> {
    scope_bindings: HashMap<usize, usize>,
    task_scopes: Vec<TaskScopeState>,
    scopes: Vec<Vec<&'a str>>,
    names: HashMap<&'a str, Vec<(usize, Option<ExprId>)>>,
    next_binding: usize,
    places: HashMap<(usize, String), PlaceLoans>,
    task_places: IdMap<ExprId, Vec<(usize, String)>>,
    origin_blocks: IdMap<ExprId, usize>,
    recovery: RecoveryLoans<ExprId>,
    blocks: Vec<BlockState<'a>>,
    active: IdMap<ExprId, (BorrowedTask, usize, usize)>,
    by_callable: HashMap<usize, IdSet<ExprId>>,
    by_loop: HashMap<(usize, usize), IdSet<ExprId>>,
}
struct TaskScopeState {
    children: Vec<usize>,
    tasks: Vec<ExprId>,
    open: bool,
    callable: usize,
    loops: usize,
}
#[derive(Default)]
struct PlaceLoans {
    mutable: LoanSet,
    shared: LoanSet,
}

// Dense witnesses avoid scanning a sparse hash table after partial discharge.
#[derive(Default)]
struct LoanSet {
    entries: Vec<(ExprId, Span)>,
    positions: IdMap<ExprId, usize>,
}
impl LoanSet {
    fn insert(&mut self, call: ExprId, span: Span) {
        if let std::collections::hash_map::Entry::Vacant(entry) = self.positions.entry(call) {
            entry.insert(self.entries.len());
            self.entries.push((call, span));
        }
    }
    fn remove(&mut self, call: &ExprId) {
        if let Some(index) = self.positions.remove(call) {
            self.entries.swap_remove(index);
            if let Some((moved, _)) = self.entries.get(index) {
                self.positions.insert(*moved, index);
            }
        }
    }
    fn first(&self) -> Option<&Span> {
        self.entries.first().map(|(_, span)| span)
    }
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

struct ScopePosition {
    callable: usize,
    loops: usize,
    block: Span,
    conditional_depth: usize,
}

impl<'a> WalkState<'a> {
    fn named_task(&self, name: &str) -> Option<ExprId> {
        self.names.get(name)?.last()?.1
    }

    fn can_discharge(&self, call: ExprId, conditional_depth: usize, deferred: usize) -> bool {
        #[cfg(test)]
        DISCHARGE_LOOKUPS.with(|count| count.set(count.get() + 1));
        let Some(&owner) = self.origin_blocks.get(&call) else {
            return false;
        };
        let origin = &self.blocks[owner];
        self.blocks.last().is_some_and(|current| {
            origin.region == current.region
                && origin.conditional_depth == conditional_depth
                && origin.deferred == deferred
        })
    }

    fn join_in_callable(&self, name: &str, callable: usize) -> bool {
        let Some((_, Some(call))) = self.names.get(name).and_then(|names| names.last()) else {
            return true;
        };
        self.active
            .get(call)
            .is_none_or(|(_, owner, _)| *owner == callable)
    }

    fn scope_named(&self, name: &str) -> Option<usize> {
        let binding = self.names.get(name)?.last()?.0;
        self.scope_bindings.get(&binding).copied()
    }

    fn scope_receiver(
        &self,
        checker: &Checker<'_>,
        expr: &Expr,
        callable: usize,
        loops: usize,
    ) -> Option<usize> {
        let Expr {
            kind: ExprKind::Var { name },
            ..
        } = expr
        else {
            return None;
        };
        if builtin_types::resolve(checker.types.get(&expr.id())?)?.id != BuiltinTypeId::TaskScope {
            return None;
        }
        let scope = self.scope_named(name)?;
        let node = &self.task_scopes[scope];
        (node.open && node.callable == callable && node.loops == loops).then_some(scope)
    }

    // Each scope edge and registration is drained at most once. Finishing a
    // parent includes descendants; a conditional finish cannot discharge a
    // task originating outside the current lexical block.
    fn drain_scope(
        &mut self,
        checker: &mut Checker<'_>,
        scope: usize,
        finish: Option<(usize, usize)>,
        span: Span,
    ) {
        let mut work = vec![scope];
        while let Some(scope) = work.pop() {
            count_scope_work();
            let node = &mut self.task_scopes[scope];
            node.open = false;
            work.append(&mut node.children);
            let tasks = std::mem::take(&mut node.tasks);
            for call in tasks {
                count_scope_work();
                if finish.is_some_and(|(conditional, deferred)| {
                    self.can_discharge(call, conditional, deferred)
                }) {
                    self.remove(call);
                } else {
                    self.escape(checker, call, span);
                }
            }
        }
    }

    fn invalidate_scope(&mut self, checker: &mut Checker<'_>, name: &str, span: Span) {
        if let Some(scope) = self.scope_named(name) {
            self.drain_scope(checker, scope, None, span);
        }
    }

    fn prepare_scope(
        &mut self,
        checker: &mut Checker<'_>,
        stmt: &'a Stmt,
        root: Option<&'a Expr>,
        statement: &mut StatementState<'a>,
        position: ScopePosition,
    ) {
        let ScopePosition {
            callable,
            loops,
            block,
            conditional_depth,
        } = position;
        let binding = match stmt {
            Stmt::Let(s) => Some(s.name.as_str()),
            _ => None,
        };
        let Some(root) = root else {
            return;
        };
        if let Some(name) = binding
            && matches!(root, Expr { kind: ExprKind::StaticCall { data: c },   .. } if c.spawn.is_none() && BuiltinConstructor::resolve(&c.class, &c.method) == Some(BuiltinConstructor::TaskScope) && c.args.is_empty())
        {
            let scope = self.task_scopes.len();
            self.task_scopes.push(TaskScopeState {
                children: Vec::new(),
                tasks: Vec::new(),
                open: true,
                callable,
                loops,
            });
            statement.scope_binding = Some((name, scope));
            return;
        }
        let finished = match root {
            Expr {
                kind: ExprKind::Match { data: m },
                ..
            } => &*m.scrutinee,
            root => root,
        };
        // Creating the finish task does not discharge scope loans. Only its
        // resolved join proves that every child and cleanup has completed.
        let joined = checker.joined_tasks(finished);
        if let [
            Expr {
                kind: ExprKind::MethodCall { data: call },
                span: _call_span,
                id: _call_id,
                ..
            },
        ] = joined.as_slice()
            && call.spawn.is_none()
            && checker.calls.get(&_call_id.to_owned()) == Some(&Intrinsic::ScopeFinish)
            && let Some(scope) = self.scope_receiver(checker, &call.object, callable, loops)
        {
            statement.scope_receiver = Some(call.object.id());
            self.drain_scope(
                checker,
                scope,
                Some((conditional_depth, 0)),
                _call_span.to_owned(),
            );
            return;
        }
        let Expr {
            kind: ExprKind::MethodCall { data: call },
            span: _call_span,
            id: _call_id,
            ..
        } = root
        else {
            return;
        };
        // Only operations executed here can register or complete this scope's
        // loans. The operands of a spawned operation are still walked normally.
        if call.spawn.is_some() {
            return;
        }
        let Some(scope) = self.scope_receiver(checker, &call.object, callable, loops) else {
            return;
        };
        let intrinsic = checker.calls.get(&_call_id.to_owned()).copied();
        if intrinsic == Some(Intrinsic::ScopeCancel) {
            // Requesting cancellation preserves membership and every loan.
            // Only joining finish proves that all observing defers have run.
            statement.scope_receiver = Some(call.object.id());
        } else if intrinsic == Some(Intrinsic::ScopeChild)
            && let Some(name) = binding
        {
            let child = self.task_scopes.len();
            self.task_scopes.push(TaskScopeState {
                children: Vec::new(),
                tasks: Vec::new(),
                open: true,
                callable,
                loops,
            });
            self.task_scopes[scope].children.push(child);
            statement.scope_binding = Some((name, child));
            statement.scope_receiver = Some(call.object.id());
        } else if intrinsic == Some(Intrinsic::ScopeAdd) {
            let arg = &call.args[0].expr;
            if let Some(task) = checker.borrowed_call(arg, block) {
                let keys = task
                    .places
                    .iter()
                    .map(|(name, _, _)| self.place_key(name))
                    .collect();
                statement.allowed_call = Some(task.call);
                statement.attach = Some((scope, task.call, binding));
                statement.new_binding = Some(PendingBinding {
                    name: None,
                    task,
                    keys,
                });
            } else if let Expr {
                kind: ExprKind::Var { name },
                ..
            } = arg
                && let Some(call) = self.named_task(name)
                && self.can_discharge(call, conditional_depth, 0)
                && self.active.contains_key(&call)
            {
                statement.transferred = Some(arg.id());
                statement.attach = Some((scope, call, binding));
            }
            statement.scope_receiver = Some(call.object.id());
        }
    }

    fn place_key(&self, name: &str) -> (usize, String) {
        let root = name
            .split(['.', '['])
            .next()
            .expect("splitting a string always produces a first segment");
        let binding = self
            .names
            .get(root)
            .and_then(|stack| stack.last())
            .map_or(0, |entry| entry.0);
        (binding, name.to_owned())
    }

    fn check_overlap(&self, checker: &mut Checker<'_>, call: ExprId, args: &[CallArg]) {
        for (name, mutable, span) in reference_places(args, checker.modes) {
            count_place_lookup();
            let Some(loans) = self.places.get(&self.place_key(&name)) else {
                continue;
            };
            // One witness is enough; do not enumerate all pairs of shared loans.
            let previous = loans
                .mutable
                .first()
                .or_else(|| if mutable { loans.shared.first() } else { None });
            if let Some(previous) = previous {
                checker.errors.push((
                    call,
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E1706,
                        format!("cannot pass `{name}` while it aliases a mutable reference"),
                    )
                    .with_label(Label::primary(
                        span,
                        "same place aliases an outstanding task borrow",
                    ))
                    .with_label(Label::secondary(
                        *previous,
                        "task borrowing this place has not been joined",
                    ))
                    .with_help("join the earlier task before borrowing this place again"),
                ));
                break;
            }
        }
    }

    fn retain_places(&mut self, task: &BorrowedTask, keys: Vec<(usize, String)>) {
        self.recovery.insert(task.call);
        if let Some(owner) = self.blocks.len().checked_sub(1) {
            self.origin_blocks.insert(task.call, owner);
        }
        for ((_, mutable, span), key) in task.places.iter().zip(&keys) {
            let loans = self.places.entry(key.clone()).or_default();
            if *mutable {
                loans.mutable.insert(task.call, *span);
            } else {
                loans.shared.insert(task.call, *span);
            }
        }
        self.task_places.insert(task.call, keys);
    }
    fn remove(&mut self, call: ExprId) -> Option<BorrowedTask> {
        let (task, callable, loops) = self.active.remove(&call)?;
        self.origin_blocks.remove(&call);
        for key in self.task_places.remove(&call).into_iter().flatten() {
            if let Some(loans) = self.places.get_mut(&key) {
                loans.mutable.remove(&call);
                loans.shared.remove(&call);
                if loans.mutable.is_empty() && loans.shared.is_empty() {
                    self.places.remove(&key);
                }
            }
        }
        remove_active_index(&mut self.by_callable, callable, call);
        remove_active_index(&mut self.by_loop, (callable, loops), call);
        Some(task)
    }
    fn escape(&mut self, checker: &mut Checker<'_>, call: ExprId, span: Span) {
        if let Some(task) = self.remove(call) {
            checker.escape(&task, span);
        }
    }
    fn use_name(&mut self, checker: &mut Checker<'_>, name: &str, span: Span) {
        if let Some((_, Some(call))) = self.names.get(name).and_then(|names| names.last()) {
            self.escape(checker, *call, span);
        }
    }
    fn exit(
        &mut self,
        checker: &mut Checker<'_>,
        callable: usize,
        loops: Option<usize>,
        span: Span,
    ) {
        let calls = match loops {
            Some(loops) => self.by_loop.remove(&(callable, loops)),
            None => self.by_callable.remove(&callable),
        };
        let Some(calls) = calls else {
            return;
        };
        let first_error = checker.errors.len();
        for call in calls {
            self.escape(checker, call, span);
        }
        // These errors share an exit span. Order their capture-origin labels,
        // not the pending-task set's buckets. Sort only emitted diagnostics;
        // successful discharge neither allocates nor sorts an index.
        checker.errors[first_error..].sort_unstable_by_key(|(_, diagnostic)| {
            let origin = diagnostic.labels[1].span;
            (origin.file_id, origin.start, origin.end)
        });
    }
}

fn remove_active_index<K: std::hash::Hash + Eq>(
    index: &mut HashMap<K, IdSet<ExprId>>,
    key: K,
    call: ExprId,
) {
    if let Some(calls) = index.get_mut(&key) {
        calls.remove(&call);
        if calls.is_empty() {
            index.remove(&key);
        } else if calls.len() <= calls.capacity() / 4 {
            calls.shrink_to_fit();
        }
    }
}

#[inline]
fn count_scope_work() {
    #[cfg(test)]
    SCOPE_WORK.with(|count| count.set(count.get() + 1));
}
#[cfg(test)]
thread_local! { static SCOPE_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

#[inline]
fn count_event() {
    #[cfg(test)]
    AST_EVENTS.with(|count| count.set(count.get() + 1));
}
#[inline]
fn count_place_lookup() {
    #[cfg(test)]
    PLACE_LOOKUPS.with(|count| count.set(count.get() + 1));
}
#[cfg(test)]
thread_local! { static PLACE_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
#[cfg(test)]
thread_local! { static DISCHARGE_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
#[cfg(test)]
thread_local! { static AST_EVENTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{lexer::Lexer, parser::Parser, semantic::TypeChecker};

    fn analyze(body: &str) -> (Vec<Diagnostic>, Vec<Diagnostic>) {
        let source = format!(
            "fn borrow(x: &i64) -> i64 {{ return x; }} fn other() -> i64 {{ return 0; }} fn consume(task: Task<i64>) {{}} fn test() {{ let x = 1; {body} }} fn main() {{}}"
        );
        analyze_source(&source)
    }

    fn analyze_source(source: &str) -> (Vec<Diagnostic>, Vec<Diagnostic>) {
        let tokens = Lexer::new(source).tokenize().unwrap();
        let (program, errors) = Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{source}: {errors:?}");
        let mut checker = TypeChecker::new();
        checker.check_module_program(&program);
        let borrows = check(
            &program,
            &checker.expr_types,
            &checker.reference_arg_modes,
            &checker.builtin_calls,
        );
        (borrows, checker.errors)
    }

    #[test]
    fn nested_join_borrow_work_is_linear() {
        for count in [1, 8, 64, 128] {
            for nested in [false, true] {
                let mut source = String::from(
                    "fn read(x: &i64) -> i64 { yield(); return x; } fn id(x: i64) -> i64 { return x; } fn main() { let x = 1;",
                );
                if nested {
                    source.push_str("let t = spawn read(&x); println(");
                    source.push_str(&"id(".repeat(count));
                    source.push_str("t.join()");
                    source.push_str(&")".repeat(count));
                    source.push_str(");");
                } else {
                    for i in 0..count {
                        source
                            .push_str(&format!("let t{i} = spawn read(&x); println(t{i}.join());"));
                    }
                }
                source.push('}');
                let (program, errors) =
                    Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
                assert!(errors.is_empty(), "{errors:?}");
                let mut checker = TypeChecker::new();
                checker.check_module_program(&program);
                assert!(checker.errors.is_empty(), "{:?}", checker.errors);
                let expected: usize = program
                    .items
                    .iter()
                    .filter_map(|item| match item {
                        Item::Function(function) if function.name == "main" => {
                            Some(AstWalk::new(AstEvent::Block(&function.body)).count())
                        }
                        _ => None,
                    })
                    .sum();
                AST_EVENTS.set(0);
                PLACE_LOOKUPS.set(0);
                let errors = check(
                    &program,
                    &checker.expr_types,
                    &checker.reference_arg_modes,
                    &checker.builtin_calls,
                );
                assert!(errors.is_empty(), "{errors:?}");
                let events = AST_EVENTS.get();
                let lookups = PLACE_LOOKUPS.get();
                assert_eq!(events, expected);
                assert!(events <= 40 * count + 100, "{events}");
                assert_eq!(lookups, if nested { 1 } else { count });
                println!(
                    "join_count_or_depth={count}, nested={nested}, events={events}, reference_lookups={lookups}"
                );
            }
        }
    }

    #[test]
    fn scoped_borrow_many_registrations_fragmented_and_repeated() {
        for n in [1, 8, 64, 128] {
            for repeated in [false, true] {
                let mut body = String::from("let s = TaskScope::new();");
                if repeated {
                    body.push_str("let t = spawn borrow(&mut x);");
                }
                for i in 0..n {
                    if repeated {
                        body.push_str("s.add(t);");
                    } else {
                        body.push_str(&format!("let t{i} = s.add(spawn borrow(&mut x));"));
                    }
                }
                if !repeated {
                    for i in (0..n).step_by(2) {
                        body.push_str(&format!("t{i}.join();"));
                    }
                }
                body.push_str("s.finish().join();");
                SCOPE_WORK.with(|count| count.set(0));
                let (borrows, errors) = analyze(&body);
                assert!(errors.is_empty(), "{errors:?}");
                assert!(borrows.is_empty(), "{borrows:?}");
                let work = SCOPE_WORK.with(|count| count.get());
                assert_eq!(work, n + 1);
                println!("registrations={n} repeated={repeated} scope_work={work}");
            }
        }
    }

    #[test]
    fn scoped_borrow_discharge_scales_with_scopes_and_registrations() {
        for n in [1, 8, 64, 128] {
            for chain in [false, true] {
                for separate in [false, true] {
                    let mut body =
                        String::from("let s0 = TaskScope::new(); s0.add(spawn borrow(&mut x));");
                    for i in 1..n {
                        let parent = if chain { i - 1 } else { 0 };
                        body.push_str(&format!(
                            "let s{i} = s{parent}.child(); s{i}.add(spawn borrow(&mut x));"
                        ));
                    }
                    if separate {
                        for i in (0..n).rev() {
                            body.push_str(&format!("s{i}.finish().join();"));
                        }
                    } else {
                        body.push_str("s0.finish().join();");
                    }
                    SCOPE_WORK.with(|count| count.set(0));
                    let (borrows, errors) = analyze(&body);
                    assert!(errors.is_empty(), "{errors:?}");
                    assert!(borrows.is_empty(), "{borrows:?}");
                    let work = SCOPE_WORK.with(|count| count.get());
                    assert_eq!(work, if separate { 3 * n - 1 } else { 2 * n });
                    println!(
                        "scopes={n} chain={chain} separate_finishes={separate} scope_work={work}"
                    );
                }
            }
        }
    }

    #[test]
    fn scoped_borrow_discharge_accepts_proven_paths() {
        for body in [
            "s.add(spawn borrow(&mut x)); s.finish().join();",
            "s.add(spawn borrow(&mut x)); join(s.finish());",
            "s.add(spawn borrow(&mut x)); s.finish().join_result();",
            "let t = s.add(spawn borrow(&mut x)); s.finish().join(); let y = t.join();",
            "let t = spawn borrow(&mut x); s.add(t); s.finish().join();",
            "let t = spawn borrow(&mut x); let h = s.add(t); s.finish().join(); let y = h.join();",
            "let t = s.add(spawn borrow(&mut x)); t.join();",
            "s.add(spawn borrow(&mut x)); let done = s.finish().join();",
            "s.add(spawn borrow(&mut x)); match s.finish().join() { _ => {} }",
            "let c = s.child(); c.add(spawn borrow(&mut x)); s.finish().join();",
            "let c = s.child(); c.add(spawn borrow(&mut x)); c.finish().join(); s.finish().join();",
            "let c = s.child(); let d = c.child(); d.add(spawn borrow(&mut x)); s.finish().join();",
            "let c = s.child(); s.add(spawn borrow(&mut x)); c.add(spawn borrow(&mut x)); s.finish().join();",
            "if true { let c = s.child(); let y = 2; c.add(spawn borrow(&mut y)); c.finish().join(); } s.finish().join();",
            "if true { let s = TaskScope::new(); s.add(spawn borrow(&mut x)); s.finish().join(); }",
            "while false { let c = TaskScope::new(); c.add(spawn borrow(&mut x)); c.finish().join(); }",
            "let t = s.add(spawn borrow(&mut x)); t.join_result();",
        ] {
            let (borrows, errors) = analyze(&format!("let s = TaskScope::new(); {body}"));
            assert!(errors.is_empty(), "{body}: {errors:?}");
            assert!(borrows.is_empty(), "{body}: {borrows:?}");
        }
    }

    #[test]
    fn scoped_borrow_discharge_rejects_unproven_paths() {
        for body in [
            "s.add(spawn borrow(&mut x));",
            "s.add(spawn borrow(&mut x)); s.finish();",
            "s.add(spawn borrow(&mut x)); let flag = true; if flag { s.finish().join(); }",
            "s.add(spawn borrow(&mut x)); while false { s.finish().join(); }",
            "s.add(spawn borrow(&mut x)); return; s.finish().join();",
            "s.add(spawn borrow(&mut x)); if true { return; } s.finish().join();",
            "let c = s.child(); c.add(spawn borrow(&mut x)); c.finish().join(); s.add(spawn borrow(&mut x));",
            "if true { let y = 2; s.add(spawn borrow(&mut y)); } s.finish().join();",
            "let c = s.child(); if true { let y = 2; c.add(spawn borrow(&mut y)); } s.finish().join();",
            "s.add(spawn borrow(&mut x)); let c = s.child(); c.finish().join();",
            "let alias = s; s.add(spawn borrow(&mut x)); s.finish().join();",
            "s.add(spawn borrow(&mut x)); let alias = s; s.finish().join();",
            "s.finish().join(); s.add(spawn borrow(&mut x)); s.finish().join();",
            "let c = s.child(); s.finish().join(); c.add(spawn borrow(&mut x)); c.finish().join();",
            "s.add(spawn borrow(&mut x)); let f = || { s.finish().join(); };",
            "s.add(spawn borrow(&mut x)); defer { s.finish().join(); }",
            "let t = s.add(spawn borrow(&mut x)); consume(t); s.finish().join();",
            "return s.add(spawn borrow(&mut x));",
            "let t = s.add(spawn borrow(&mut x)); return t;",
            "let t = spawn borrow(&mut x); let flag = true; if flag { s.add(t); } s.finish().join();",
            "while false { s.add(spawn borrow(&mut x)); s.finish().join(); }",
            "s.add(spawn borrow(&mut x)); let s = TaskScope::new(); s.finish().join();",
        ] {
            let (borrows, _) = analyze(&format!("let s = TaskScope::new(); {body}"));
            assert!(
                borrows.iter().any(|d| d.code == ErrorCode::E1708),
                "{body}: {borrows:?}"
            );
        }
    }

    #[test]
    fn standalone_discharge_work_is_independent_of_nesting_depth() {
        for scoped in [false, true] {
            for depth in [1, 16, 64, 128] {
                for tasks in [1, 8, 32] {
                    let mut body = String::from("let s = TaskScope::new();");
                    for i in 0..tasks {
                        if scoped {
                            body.push_str("s.add(spawn borrow(&x));");
                        } else {
                            body.push_str(&format!("let t{i} = spawn borrow(&x);"));
                        }
                    }
                    body.push_str(&"{ ".repeat(depth));
                    if scoped {
                        body.push_str("s.finish().join();");
                    } else {
                        for i in 0..tasks {
                            body.push_str(&format!("t{i}.join();"));
                        }
                    }
                    body.push_str(&" }".repeat(depth));
                    DISCHARGE_LOOKUPS.set(0);
                    let (borrows, errors) = analyze(&body);
                    assert!(errors.is_empty(), "{errors:?}");
                    assert!(borrows.is_empty(), "{borrows:?}");
                    let lookups = DISCHARGE_LOOKUPS.get();
                    assert_eq!(lookups, tasks);
                    eprintln!(
                        "scoped={scoped} depth={depth} tasks={tasks} discharge_lookups={lookups}"
                    );
                }
            }
        }
    }

    #[test]
    fn standalone_blocks_discharge_outer_reference_tasks() {
        for body in [
            "let t = spawn borrow(&mut x); { t.join(); }",
            "let t = spawn borrow(&mut x); { let r = t.join(); println(r); }",
            "let t = spawn borrow(&mut x); if true { t.join(); }",
            "let t = spawn borrow(&mut x); { { t.join_result(); } }",
            "let s = TaskScope::new(); s.add(spawn borrow(&mut x)); { s.finish().join(); }",
            "let s = TaskScope::new(); s.add(spawn borrow(&mut x)); if true { s.finish().join(); }",
            "let s = TaskScope::new(); let t = spawn borrow(&mut x); { s.add(t); } s.finish().join();",
            "let s = TaskScope::new(); let t = spawn borrow(&mut x); { let t = s.add(t); { t.join(); } }",
            "let s = TaskScope::new(); let t = spawn borrow(&mut x); { let h = s.add(t); } { s.finish().join(); }",
            "let s = TaskScope::new(); let t = spawn borrow(&mut x); { s.add(t); s.finish().join(); }",
            "let s = TaskScope::new(); { let c = s.child(); c.add(spawn borrow(&mut x)); { s.finish().join(); } }",
            "let t = spawn borrow(&mut x); { let t = t.join(); println(t); }",
            "let t = spawn borrow(&mut x); { defer { let info = recover(); } panic(\"stop\"); t.join(); } t.join();",
        ] {
            let (borrows, errors) = analyze(body);
            assert!(errors.is_empty(), "{body}: {errors:?}");
            assert!(borrows.is_empty(), "{body}: {borrows:?}");
        }
    }

    #[test]
    fn duplicate_scope_attachment_binding_reports_without_panicking() {
        let (_, errors) = analyze(
            "let s = TaskScope::new(); let t = spawn borrow(&mut x); let t = s.add(t); { t.join(); }",
        );
        assert!(
            errors.iter().any(|error| error.code == ErrorCode::E0351),
            "{errors:?}"
        );
    }

    #[test]
    fn standalone_blocks_do_not_discharge_conditional_or_escaping_loans() {
        for body in [
            "let t = spawn borrow(&mut x); let flag = true; if flag { { t.join(); } }",
            "let t = spawn borrow(&mut x); while false { { t.join(); } }",
            "let t = spawn borrow(&mut x); defer { { t.join(); } }",
            "let t = spawn borrow(&mut x); { let f = || { t.join(); }; }",
            "let t = spawn borrow(&mut x); { let t = spawn other(); t.join(); }",
            "let t = spawn borrow(&mut x); { return; t.join(); }",
            "let t = spawn borrow(&mut x); { defer { let info = recover(); } panic(\"stop\"); t.join(); }",
            "let s = TaskScope::new(); { let y = 2; s.add(spawn borrow(&mut y)); } s.finish().join();",
            "let s = TaskScope::new(); s.add(spawn borrow(&mut x)); let flag = true; if flag { { s.finish().join(); } }",
            "let s = TaskScope::new(); s.add(spawn borrow(&mut x)); while false { { s.finish().join(); } }",
            "let s = TaskScope::new(); s.add(spawn borrow(&mut x)); defer { { s.finish().join(); } }",
        ] {
            let (borrows, _) = analyze(body);
            assert!(
                borrows.iter().any(|d| d.code == ErrorCode::E1708),
                "{body}: {borrows:?}"
            );
        }
    }

    #[test]
    fn recovery_exits_reject_inner_reference_completion_after_panic() {
        for body in [
            "{ defer { let info = recover(); } let t = spawn borrow(&mut x); panic(\"stop\"); t.join(); }",
            "{ let t = spawn borrow(&mut x); defer { let info = recover(); } panic(\"stop\"); t.join(); }",
            "{ defer { let info = recover(); } let s = TaskScope::new(); s.add(spawn borrow(&mut x)); panic(\"stop\"); s.finish().join(); }",
            "{ defer { let info = recover(); } { let t = spawn borrow(&mut x); panic(\"stop\"); t.join(); } }",
            "{ defer { let info = recover(); } let t = spawn borrow(&mut x); { defer panic(\"cleanup\"); } t.join(); }",
            "{ defer { let info = recover(); } let t = spawn borrow(&mut x); let n = [1][9]; t.join(); }",
            "{ defer { let info = recover(); } let t = spawn borrow(&mut x); other(); t.join(); }",
            "{ defer { let info = recover(); } let t = spawn borrow(&mut x); defer println(other()); t.join(); }",
            "{ defer { let info = recover(); } let a = [1]; let t = spawn borrow(&mut x); a[9] = 2; t.join(); }",
        ] {
            let (borrows, errors) = analyze(body);
            assert!(errors.is_empty(), "{body}: {errors:?}");
            assert!(
                borrows.iter().any(|d| d.code == ErrorCode::E1708),
                "{body}: {borrows:?}"
            );
        }
    }

    #[test]
    fn recovery_exits_preserve_completed_and_outer_reference_loans() {
        for body in [
            "{ defer { let info = recover(); } let t = spawn borrow(&mut x); t.join(); panic(\"stop\"); }",
            "{ defer { let info = recover(); } let s = TaskScope::new(); s.add(spawn borrow(&mut x)); s.finish().join(); panic(\"stop\"); }",
            "let t = spawn borrow(&mut x); { defer { let info = recover(); } panic(\"stop\"); } t.join();",
            "let s = TaskScope::new(); s.add(spawn borrow(&mut x)); { defer { let info = recover(); } panic(\"stop\"); } s.finish().join();",
            "{ defer { let info = recover(); } let t = spawn borrow(&mut x); let f = || { panic(\"unused\"); }; t.join(); }",
            "{ defer { let info = recover(); } let t = spawn borrow(&mut x); defer panic(\"cleanup\"); t.join(); }",
            "{ defer { let info = recover(); } other(); let t = spawn borrow(&mut x); t.join(); }",
        ] {
            let (borrows, errors) = analyze(body);
            assert!(errors.is_empty(), "{body}: {errors:?}");
            assert!(borrows.is_empty(), "{body}: {borrows:?}");
        }
    }

    #[test]
    fn early_cleanup_recovery_preserves_reference_exit_rules() {
        for scoped in [false, true] {
            for exit in ["return;", "if leave { return; }", "break;", "continue;"] {
                let (start, join) = if scoped {
                    (
                        "let s = TaskScope::new(); s.add(spawn borrow(&mut x));",
                        "s.finish().join();",
                    )
                } else {
                    ("let t = spawn borrow(&mut x);", "t.join();")
                };
                for complete_first in [false, true] {
                    let work = if complete_first {
                        format!("{start} {join} {exit}")
                    } else {
                        format!("{start} {exit} {join}")
                    };
                    let body = format!(
                        "let leave = true; {{ defer {{ let info = recover(); }} defer panic(\"cleanup\"); {work} }}"
                    );
                    let body = if matches!(exit, "break;" | "continue;") {
                        format!("for i in 0..1 {{ {body} }}")
                    } else {
                        body
                    };
                    let (borrows, errors) = analyze(&body);
                    assert!(errors.is_empty(), "{body}: {errors:?}");
                    if complete_first {
                        assert!(borrows.is_empty(), "{body}: {borrows:?}");
                    } else {
                        assert!(
                            borrows.iter().any(|d| d.code == ErrorCode::E1708),
                            "{body}: {borrows:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn scoped_mutable_loans_last_until_finish() {
        for (middle, conflict) in [
            ("write(&mut x); s.finish().join();", true),
            ("s.finish().join(); write(&mut x);", false),
            (
                "let c = s.child(); c.finish().join(); write(&mut x); s.finish().join();",
                true,
            ),
        ] {
            let source = format!(
                "fn borrow(x: &mut i64) {{ sleep(1); }} fn write(x: &mut i64) {{}} fn main() {{ let mut x = 1; let s = TaskScope::new(); s.add(spawn borrow(&mut x)); {middle} }}"
            );
            let (borrows, errors) = analyze_source(&source);
            assert!(errors.is_empty(), "{errors:?}");
            assert_eq!(
                borrows.iter().any(|d| d.code == ErrorCode::E1706),
                conflict,
                "{middle}: {borrows:?}"
            );
            assert!(
                borrows.iter().all(|d| d.code == ErrorCode::E1706),
                "{borrows:?}"
            );
        }
    }

    #[test]
    fn synchronous_reference_calls_check_outstanding_async_loans() {
        for ty in ["i64", "f64", "bool"] {
            let initial = match ty {
                "f64" => "1.0",
                "bool" => "true",
                _ => "1",
            };
            for (async_mode, sync_mode, conflict) in [
                ("&mut", "&mut", true),
                ("&mut", "&", true),
                ("&", "&mut", true),
                ("&", "&", false),
            ] {
                for (body, outstanding_same_place) in [
                    (
                        "let t = spawn borrow(&mut x); use_ref(&mut x); t.join();",
                        true,
                    ),
                    (
                        "let t = spawn borrow(&mut x); t.join(); use_ref(&mut x);",
                        false,
                    ),
                    (
                        "let t = spawn borrow(&mut x); t.join_result(); use_ref(&mut x);",
                        false,
                    ),
                    (
                        "let t = spawn borrow(&mut x); use_ref(&mut y); t.join();",
                        false,
                    ),
                    (
                        "let t = spawn borrow(&mut x); if true { use_ref(&mut x); } t.join();",
                        true,
                    ),
                ] {
                    let source = format!(
                        "fn borrow(x: {async_mode} {ty}) {{ sleep(1); }} fn use_ref(x: {sync_mode} {ty}) {{}} fn main() {{ let mut x = {initial}; let mut y = {initial}; {body} }}"
                    );
                    let (borrows, errors) = analyze_source(&source);
                    assert!(errors.is_empty(), "{source}: {errors:?}");
                    let expected = conflict && outstanding_same_place;
                    assert_eq!(
                        borrows.iter().any(|d| d.code == ErrorCode::E1706),
                        expected,
                        "{source}: {borrows:?}"
                    );
                    assert!(
                        borrows.iter().all(|d| d.code == ErrorCode::E1706),
                        "{borrows:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn synchronous_reference_call_forms_preserve_retention() {
        for (declaration, call) in [
            ("fn use_ref<T>(x: &mut T) {}", "use_ref(&mut x);"),
            (
                "class C { pub fn use_ref(self, x: &mut i64) {} }",
                "let c = new C(); c.use_ref(&mut x);",
            ),
            (
                "class C { pub static fn use_ref(x: &mut i64) {} }",
                "C::use_ref(&mut x);",
            ),
            (
                "class C { pub init(self, x: &mut i64) {} }",
                "let c = new C(&mut x);",
            ),
            (
                "fn use_ref(x: &mut i64) -> Task<i64> { return spawn other(); }",
                "let independent = use_ref(&mut x);",
            ),
        ] {
            for pending in [true, false] {
                let body = if pending {
                    format!("let t = spawn borrow(&mut x); {call} t.join();")
                } else {
                    format!("let t = spawn borrow(&mut x); t.join(); {call}")
                };
                let source = format!(
                    "fn other() -> i64 {{ return 1; }} fn borrow(x: &mut i64) {{ sleep(1); }} {declaration} fn main() {{ let mut x = 1; {body} }}"
                );
                let (borrows, errors) = analyze_source(&source);
                assert!(errors.is_empty(), "{source}: {errors:?}");
                assert_eq!(
                    borrows.iter().any(|d| d.code == ErrorCode::E1706),
                    pending,
                    "{source}: {borrows:?}"
                );
                assert!(
                    borrows.iter().all(|d| d.code == ErrorCode::E1706),
                    "{source}: {borrows:?}"
                );
            }
        }
    }

    #[test]
    fn synchronous_overlap_lookups_scale_with_arguments() {
        for count in [1, 8, 64, 128] {
            let mut source = String::from(
                "fn read(x: &i64) {} fn sync_read(x: &i64) {} fn sync_write(x: &mut i64) {} fn main() { let mut x = 1;",
            );
            for i in 0..count {
                source.push_str(&format!("let t{i} = spawn read(&x);"));
            }
            for parity in 0..2 {
                for i in (parity..count).step_by(2) {
                    source.push_str(&format!("sync_read(&x); t{i}.join();"));
                }
            }
            source.push_str("sync_write(&mut x); }");
            PLACE_LOOKUPS.with(|n| n.set(0));
            let (borrows, errors) = analyze_source(&source);
            assert!(errors.is_empty(), "{errors:?}");
            assert!(borrows.is_empty(), "{borrows:?}");
            let lookups = PLACE_LOOKUPS.with(|n| n.get());
            assert_eq!(lookups, 2 * count + 1);
            println!(
                "async_tasks={count} synchronous_calls={} overlap_lookups={lookups}",
                count + 1
            );
        }
    }

    #[test]
    fn mutable_async_loans_conflict_until_discharge() {
        for body in [
            "let a = spawn write(&mut x); let b = spawn write(&mut x); a.join(); b.join();",
            "let a = spawn read(&x); let b = spawn write(&mut x); a.join(); b.join();",
            "let a = spawn write(&mut x); let b = spawn read(&x); a.join(); b.join();",
            "let a = spawn write(&mut x); write(&mut x); a.join();",
            "let a = spawn write(&mut x); if true { write(&mut x); } a.join();",
            "let a = spawn read(&x); let b = spawn read(&x); a.join(); write(&mut x); b.join();",
            "let a = spawn read(&x); let b = spawn read(&x); b.join(); write(&mut x); a.join();",
        ] {
            let source = format!(
                "fn write(x: &mut i64) {{ sleep(1); x = 2; }} fn read(x: &i64) {{ sleep(1); }} fn main() {{ let mut x = 1; {body} }}"
            );
            let (borrows, errors) = analyze_source(&source);
            assert!(errors.is_empty(), "{errors:?}");
            assert!(
                borrows.iter().any(|d| d.code == ErrorCode::E1706),
                "{body}: {borrows:?}"
            );
        }
        for body in [
            "let a = spawn write(&mut x); a.join(); write(&mut x);",
            "let a = spawn write(&mut x); a.join_result(); write(&mut x);",
            "let a = spawn read(&x); let b = spawn read(&x); a.join(); b.join(); write(&mut x);",
            "let a = spawn write(&mut x); if true { let mut x = 3; write(&mut x); } a.join();",
            "let a = spawn write(&mut x); let mut y = 3; write(&mut y); a.join();",
            // Borrow identity is captured before the task binding shadows x.
            "if true { let x = spawn write(&mut x); x.join(); }",
        ] {
            let source = format!(
                "fn write(x: &mut i64) {{ sleep(1); x = 2; }} fn read(x: &i64) {{ sleep(1); }} fn main() {{ let mut x = 1; {body} }}"
            );
            let (borrows, errors) = analyze_source(&source);
            assert!(errors.is_empty(), "{errors:?}");
            assert!(borrows.is_empty(), "{body}: {borrows:?}");
        }
    }

    #[test]
    fn async_loan_index_scales_with_arguments_not_live_tasks() {
        for count in [1, 8, 64, 128] {
            for shared in [false, true] {
                let mut source = String::from(
                    "fn write(x: &mut i64) {} fn read(x: &i64) {} fn main() { let mut x = 1;",
                );
                for i in 0..count {
                    if shared {
                        source.push_str(&format!("let t{i} = spawn read(&x);"));
                    } else {
                        source.push_str(&format!(
                            "let mut x{i} = 1; let t{i} = spawn write(&mut x{i});"
                        ));
                    }
                }
                // Fragment the active set, then discharge the remaining half.
                for parity in 0..2 {
                    for i in (parity..count).step_by(2) {
                        source.push_str(&format!("t{i}.join();"));
                    }
                }
                source.push_str("write(&mut x); }");
                PLACE_LOOKUPS.with(|n| n.set(0));
                let (borrows, errors) = analyze_source(&source);
                assert!(errors.is_empty(), "{errors:?}");
                assert!(borrows.is_empty(), "{borrows:?}");
                let lookups = PLACE_LOOKUPS.with(|n| n.get());
                assert_eq!(lookups, count + 1);
                println!("tasks={count} shared={shared} overlap_lookups={lookups}");
            }
        }
    }

    #[test]
    fn nested_walk_visits_each_event_once_in_mixed_programs() {
        for depth in [32, 64, 128] {
            for pending in [false, true] {
                let nested = format!(
                    "{}println(1);{}",
                    "if true {".repeat(depth),
                    "}".repeat(depth)
                );
                let body = if pending {
                    format!("let x = 1; let task = spawn borrow(&mut x); {nested} task.join();")
                } else {
                    nested
                };
                let source = format!(
                    "fn borrow(x: &i64) -> i64 {{ return x; }} fn other() {{ let x = 1; (spawn borrow(&x)).join(); }} fn main() {{ {body} }}"
                );
                let (program, errors) =
                    Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
                assert!(errors.is_empty());
                let mut checker = TypeChecker::new();
                checker.check_module_program(&program);
                assert!(checker.errors.is_empty(), "{:?}", checker.errors);
                let expected: usize = program
                    .items
                    .iter()
                    .filter_map(|item| match item {
                        Item::Function(f) if f.name == "other" || (pending && f.name == "main") => {
                            Some(AstWalk::new(AstEvent::Block(&f.body)).count())
                        }
                        _ => None,
                    })
                    .sum();
                AST_EVENTS.with(|count| count.set(0));
                assert!(
                    check(
                        &program,
                        &checker.expr_types,
                        &checker.reference_arg_modes,
                        &checker.builtin_calls
                    )
                    .is_empty()
                );
                let actual = AST_EVENTS.with(|count| count.get());
                assert_eq!(actual, expected, "depth={depth}, pending={pending}");
                println!("depth={depth} pending={pending} events={actual}");
                AST_EVENTS.with(|count| count.set(0));
                assert!(
                    check(
                        &program,
                        &IdMap::default(),
                        &IdMap::default(),
                        &Default::default()
                    )
                    .is_empty()
                );
                assert_eq!(AST_EVENTS.with(|count| count.get()), 0);
            }
        }
    }

    #[test]
    fn awaits_nested_in_expressions_discharge_their_borrows() {
        let source = |body: &str| {
            format!(
                "fn borrow(x: &i64) -> i64 {{ return x; }} fn consume(task: Task<i64>) {{}} fn take(v: i64) {{}} fn test() {{ let x = 1; {body} }} fn main() {{}}"
            )
        };
        for body in [
            "let n = 1 + borrow(&mut x);",
            "take(borrow(&mut x));",
            "if borrow(&mut x) == 1 { return; }",
            "let n = (borrow(&mut x)) + (borrow(&mut x));",
            "let n = 1 + (spawn borrow(&mut x)).join();",
            "take(borrow(&mut x) + (spawn borrow(&mut x)).join());",
        ] {
            let (borrows, errors) = analyze_source(&source(body));
            assert!(errors.is_empty(), "{body}: {errors:?}");
            assert!(borrows.is_empty(), "{body}: {borrows:?}");
        }
        // A spawned task nested in an expression without a join still escapes.
        for body in [
            "consume(spawn borrow(&mut x));",
            "take(1); consume(spawn borrow(&mut x));",
        ] {
            let (borrows, errors) = analyze_source(&source(body));
            assert!(errors.is_empty(), "{body}: {errors:?}");
            assert!(
                borrows.iter().any(|d| d.code == ErrorCode::E1708),
                "{body}: {borrows:?}"
            );
        }
    }

    #[test]
    fn nested_pending_tasks_and_repeated_exits_report_once_each() {
        let (borrows, errors) = analyze(
            "let outer = spawn borrow(&mut x); if true { let inner = spawn borrow(&mut x); if true { return; } inner.join(); } if true { return; } outer.join();",
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(borrows.len(), 2, "{borrows:?}");
        let (borrows, errors) = analyze(
            "let task = spawn borrow(&mut x); let f = || { let _inner = spawn borrow(&mut x); return; }; task.join();",
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(borrows.len(), 1, "{borrows:?}");
    }

    #[test]
    fn pending_task_diagnostics_follow_capture_source_order() {
        for count in [8, 32, 128] {
            let pending = (0..count)
                .map(|i| format!("let pending_{i} = spawn borrow(&mut x);"))
                .collect::<String>();
            for exit in ["return;", "if true { return; }"] {
                let (borrows, errors) = analyze(&format!("{pending}{exit}"));
                assert!(
                    errors.iter().all(|d| d.severity != Severity::Error),
                    "{errors:?}"
                );
                assert_eq!(borrows.len(), count);
                assert!(borrows.iter().all(|d| d.code == ErrorCode::E1708));
                let origins: Vec<_> = borrows.iter().map(|d| d.labels[1].span.start).collect();
                assert!(
                    origins.windows(2).all(|pair| pair[0] < pair[1]),
                    "{origins:?}"
                );
            }
        }
    }

    #[test]
    fn constructor_borrowed_task_escape_is_checked() {
        let (borrows, type_errors) = analyze_source(
            "fn borrow(x: &i64) -> i64 { return x; } class Owner { init(self) { let x = 1; let _task = spawn borrow(&x); } } fn main() {}",
        );
        assert!(type_errors.is_empty(), "{type_errors:?}");
        assert_eq!(borrows.len(), 1, "{borrows:?}");
        assert_eq!(borrows[0].code, ErrorCode::E1708);
    }

    #[test]
    fn interface_default_body_borrowed_task_escape_is_checked() {
        let (borrows, type_errors) = analyze_source(
            "fn borrow(x: &i64) -> i64 { return x; } interface Owner { fn run(self) { let x = 1; let _task = spawn borrow(&x); } } fn main() {}",
        );
        assert!(type_errors.is_empty(), "{type_errors:?}");
        assert_eq!(borrows.len(), 1, "{borrows:?}");
        assert_eq!(borrows[0].code, ErrorCode::E1708);
    }

    #[test]
    fn static_initializer_borrowed_task_escape_is_checked() {
        let (borrows, type_errors) = analyze_source(
            "import std::collections::Array; fn borrow(x: &i64) -> i64 { return x; } class Owner { static values: Array<i64> = [1]; static task: Task<i64> = spawn borrow(&Owner::values[0]); } fn main() {}",
        );
        assert!(type_errors.is_empty(), "{type_errors:?}");
        assert_eq!(borrows.len(), 1, "{borrows:?}");
        assert_eq!(borrows[0].code, ErrorCode::E1708);
    }

    #[test]
    fn synchronous_reference_calls_return_independent_tasks() {
        for (declaration, call) in [
            (
                "fn make(x: &i64) -> Task<i64> { return spawn other(); }",
                "make(&x)",
            ),
            (
                "class Factory { pub fn make(self, x: &i64) -> Task<i64> { return spawn other(); } }",
                "new Factory().make(&x)",
            ),
            (
                "class Factory { pub static fn make(x: &i64) -> Task<i64> { return spawn other(); } }",
                "Factory::make(&x)",
            ),
        ] {
            let source = format!(
                "fn other() -> i64 {{ return 42; }} {declaration} fn consume(task: Task<i64>) {{}} fn main() {{ let x = 1; let task = {call}; consume(task); }}"
            );
            let (borrows, type_errors) = analyze_source(&source);
            assert!(type_errors.is_empty(), "{source}: {type_errors:?}");
            assert!(borrows.is_empty(), "{source}: {borrows:?}");
        }
    }

    #[test]
    fn asynchronous_reference_call_variants_still_reject_escape() {
        for (declaration, call) in [
            ("fn make(x: &i64) -> i64 { return x; }", "spawn make(&x)"),
            (
                "class Factory { pub fn make(self, x: &i64) -> i64 { return x; } }",
                "spawn new Factory().make(&x)",
            ),
            (
                "class Factory { pub static fn make(x: &i64) -> i64 { return x; } }",
                "spawn Factory::make(&x)",
            ),
        ] {
            let source = format!(
                "{declaration} fn consume(task: Task<i64>) {{}} \
                 fn main() {{ let x = 1; let task = {call}; consume(task); }}"
            );
            let (borrows, type_errors) = analyze_source(&source);
            assert!(type_errors.is_empty(), "{source}: {type_errors:?}");
            assert_eq!(borrows.len(), 1, "{source}: {borrows:?}");
            assert_eq!(borrows[0].code, ErrorCode::E1708);
        }
    }

    #[test]
    fn scoped_borrow_repeated_cancel_does_not_scan_loans() {
        for n in [1, 8, 64, 128] {
            let mut body = String::from("let s = TaskScope::new();");
            for _ in 0..n {
                body.push_str("s.add(spawn borrow(&mut x)); s.cancel();");
            }
            body.push_str("s.finish().join();");
            SCOPE_WORK.with(|count| count.set(0));
            let (borrows, errors) = analyze(&body);
            assert!(errors.is_empty(), "{errors:?}");
            assert!(borrows.is_empty(), "{borrows:?}");
            let work = SCOPE_WORK.with(|count| count.get());
            assert_eq!(work, n + 1);
            println!("cancel_requests={n} registrations={n} scope_work={work}");
        }
    }

    #[test]
    fn scoped_borrow_cancel_requires_finish() {
        for (body, rejected) in [
            (
                "let s = TaskScope::new(); s.add(spawn borrow(&mut x)); s.cancel(); s.finish().join();",
                false,
            ),
            (
                "let s = TaskScope::new(); let c = s.child(); c.add(spawn borrow(&mut x)); s.cancel(); s.finish().join();",
                false,
            ),
            (
                "let s = TaskScope::new(); s.add(spawn borrow(&mut x)); s.cancel(); s.cancel(); s.finish().join();",
                false,
            ),
            (
                "let s = TaskScope::new(); s.add(spawn borrow(&mut x)); s.cancel();",
                true,
            ),
            (
                "let s = TaskScope::new(); s.add(spawn borrow(&mut x)); s.cancel(); return;",
                true,
            ),
            (
                "let s = TaskScope::new(); s.add(spawn borrow(&mut x)); s.cancel(); let flag = true; if flag { s.finish().join(); }",
                true,
            ),
        ] {
            let (borrows, errors) = analyze(body);
            assert!(errors.is_empty(), "{body}: {errors:?}");
            assert_eq!(!borrows.is_empty(), rejected, "{body}: {borrows:?}");
            assert!(borrows.iter().all(|d| d.code == ErrorCode::E1708));
        }
        let (borrows, errors) = analyze_source(
            "fn write(x: &mut i64) { sleep(1); } fn main() {\n                let mut x = 0; let s = TaskScope::new(); s.add(spawn write(&mut x));\n                s.cancel(); write(&mut x); s.finish().join(); }",
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert!(
            borrows.iter().any(|d| d.code == ErrorCode::E1706),
            "{borrows:?}"
        );
    }

    #[test]
    fn narrow_discharge_shapes_do_not_emit_e1708() {
        for body in [
            "borrow(&mut x);",
            "let value = borrow(&mut x);",
            "let task = spawn borrow(&mut x); task.join();",
            "let task = spawn borrow(&mut x); let value = task.join();",
            "let task = spawn borrow(&mut x); task.join_result();",
            "let task = spawn borrow(&mut x); let value = task.join_result();",
            "let first = spawn borrow(&mut x); let second = spawn borrow(&mut x); first.join(); second.join();",
            "let first = spawn borrow(&mut x); let second = spawn borrow(&mut x); second.join(); first.join();",
            "if true { let task = spawn borrow(&mut x); task.join(); }",
            "while false { let task = spawn borrow(&mut x); task.join(); }",
            "let task = spawn borrow(&mut x); task.join(); let alias = task;",
            "let task = spawn other(); let alias = task;",
            "let task = spawn borrow(&mut x); if true { let task = 1; println(task); } task.join();",
            "let task = spawn borrow(&mut x); if true { let mut task = 1; task = 2; } task.join();",
            "let task = spawn borrow(&mut x); let f = || { return 1; }; task.join();",
            "let task = spawn borrow(&mut x); let f = |task: i64| { return task; }; task.join();",
            "let task = spawn borrow(&mut x); while true { break; } task.join();",
            "let task = spawn borrow(&mut x); while false { continue; } task.join();",
        ] {
            let (borrows, type_errors) = analyze(body);
            assert!(type_errors.is_empty(), "{body}: {type_errors:?}");
            assert!(borrows.is_empty(), "{body}: {borrows:?}");
        }
    }

    #[test]
    fn unsupported_transfers_and_exits_emit_e1708() {
        for body in [
            "spawn borrow(&mut x);",
            "let task = spawn borrow(&mut x);",
            "return spawn borrow(&mut x);",
            "let task = spawn borrow(&mut x); return task;",
            "let task = spawn borrow(&mut x); let alias = task; task.join();",
            "let task = spawn borrow(&mut x); let tasks = [task]; task.join();",
            "let tasks = [spawn borrow(&mut x)];",
            "let task = spawn borrow(&mut x); consume(task); task.join();",
            "consume(spawn borrow(&mut x));",
            "let task = spawn borrow(&mut x); task.cancel(); task.join();",
            "let task = spawn borrow(&mut x); task = spawn other(); task.join();",
            "let task = spawn borrow(&mut x); if true { return; } task.join();",
            "let task = spawn borrow(&mut x); let flag = true; if flag { task.join(); }",
            "let task = spawn borrow(&mut x); while false { task.join(); }",
            "while true { let task = spawn borrow(&mut x); break; }",
            "while true { let task = spawn borrow(&mut x); continue; }",
            "let task = spawn borrow(&mut x); return; task.join();",
            "let task = spawn borrow(&mut x); object.field = task; task.join();",
            "let task = spawn borrow(&mut x); tasks[0] = task; task.join();",
            "let task = spawn borrow(&mut x); Holder::saved = task; task.join();",
            "while true { let task = spawn borrow(&mut x); if true { break; } task.join(); }",
            "while true { let task = spawn borrow(&mut x); if true { continue; } task.join(); }",
            "let mut task = spawn borrow(&mut x); if true { task = spawn other(); } task.join();",
            "let task = spawn borrow(&mut x); if true { let result: Result<i64, String> = Result::Err(\"stop\"); result?; } task.join();",
            "let task = spawn borrow(&mut x); let f = || { return task; }; task.join();",
            "let task = spawn borrow(&mut x); let f = || task; task.join();",
            "let task = spawn borrow(&mut x); if true { let alias = task; } task.join();",
        ] {
            assert!(
                analyze(body)
                    .0
                    .iter()
                    .any(|error| error.code == ErrorCode::E1708),
                "{body}"
            );
        }
    }
}
