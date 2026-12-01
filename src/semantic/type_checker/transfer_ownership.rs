//! Conservative, body-local ownership at synchronization boundaries.
//!
//! A union/find graph connects aliases and containing values. Each syntax node
//! contributes a bounded number of edges; facts are reduced once per component.
//! Assignments and branches deliberately join identities rather than assuming
//! that a particular path or rebinding removes an alias.
use std::collections::{HashMap, HashSet};

use crate::diagnostics::{Diagnostic, ErrorCode, Label, Severity, Span};
use crate::parser::ast::*;
use crate::parser::iter::{AstEvent, AstWalk};
use crate::semantic::builtin_types::{self, BuiltinTypeId as B};

use super::{Intrinsic, TypeChecker};

#[derive(Default)]
struct Graph {
    parents: Vec<usize>,
    ranks: Vec<u8>,
    borrowed: Vec<bool>,
    escaped: Vec<bool>,
    origins: Vec<usize>,
    loan_unsupported: Vec<bool>,
    loan_payload: Vec<bool>,
    loan_borrowed: Vec<bool>,
    external: Vec<bool>,
    locks: Vec<Option<(usize, usize)>>,
    values: HashMap<ExprId, usize>,
    names: HashMap<String, Vec<usize>>,
    scopes: Vec<Vec<String>>,
    uses: Vec<(usize, usize, Span)>,
    /// Arguments passed to a direct await: the callee holds them until the
    /// call returns, so a transfer in the same call is a conflict.
    direct_uses: Vec<(usize, usize, Span)>,
    transfers: Vec<(usize, usize, usize, Span)>,
    escapes: Vec<(usize, usize, Span)>,
    declarations: HashMap<usize, usize>,
    stores: Vec<(usize, usize, Span)>,
    ticks: usize,
    #[cfg(test)]
    root_steps: usize,
    loop_id: usize,
    loop_stack: Vec<usize>,
    lock_ends: HashMap<usize, usize>,
}

/// Per-body state shared by the iterative ownership walk and final reduction.
#[derive(Default)]
struct OwnershipState {
    graph: Graph,
    pending_bindings: HashMap<usize, ExprId>,
    lock_bindings: HashMap<usize, usize>,
    sync: super::send_sync::MarkerCache,
    select_sends: HashSet<ExprId>,
    select_receives: HashSet<usize>,
    deferred: i32,
    conditional: usize,
    loans: Vec<Loan>,
    loan_exprs: HashMap<Span, ExprId>,
    task_methods: HashMap<(String, String), (bool, bool)>,
    /// `(task, tick, region)` for each `await` of a tracked task.
    waits: Vec<(usize, usize, Option<usize>)>,
    /// Open blocks as `(region id, conditional depth at entry)`. Code runs
    /// straight through a block unless it leaves it entirely, so an `await`
    /// unconditional in the same block instance ends a loan started there.
    regions: Vec<(usize, usize)>,
    loan_errors: Vec<(Span, &'static str)>,
    /// One source location per boundary and one causal edge per reported use.
    /// Index once; never search all loans/transfers while formatting an error.
    boundary_spans: HashMap<(usize, usize), Span>,
    witnesses: HashMap<Span, Span>,
    /// This body is a `@sending fn`: each returned value must be fresh.
    sending_return: bool,
    sending_returns: Vec<(usize, Span)>,
}

/// A task loan: `value` is unavailable from `start` until `task` is awaited.
struct Loan {
    value: usize,
    task: usize,
    start: usize,
    span: Span,
    /// Innermost loop when the loan started; the value must belong to it.
    loop_id: usize,
    region: Option<usize>,
}

impl OwnershipState {
    /// The block in which the current position executes unconditionally.
    fn region(&self) -> Option<usize> {
        self.regions
            .last()
            .filter(|(_, depth)| *depth == self.conditional)
            .map(|(id, _)| *id)
    }
}

impl Graph {
    fn node(&mut self, borrowed: bool) -> usize {
        let id = self.parents.len();
        self.parents.push(id);
        self.ranks.push(0);
        self.borrowed.push(borrowed);
        self.escaped.push(false);
        self.origins.push(self.loop_id);
        self.loan_unsupported.push(false);
        self.loan_payload.push(false);
        self.loan_borrowed.push(false);
        self.external.push(false);
        self.locks.push(None);
        id
    }

    fn root(&mut self, mut id: usize) -> usize {
        while self.parents[id] != id {
            #[cfg(test)]
            {
                self.root_steps += 1;
            }
            self.parents[id] = self.parents[self.parents[id]];
            id = self.parents[id];
        }
        id
    }

    fn join(&mut self, a: usize, b: usize) {
        let (mut a, mut b) = (self.root(a), self.root(b));
        if a == b {
            return;
        }
        if self.ranks[a] < self.ranks[b] {
            std::mem::swap(&mut a, &mut b);
        }
        self.parents[b] = a;
        self.ranks[a] += u8::from(self.ranks[a] == self.ranks[b]);
        self.borrowed[a] |= self.borrowed[b];
        self.escaped[a] |= self.escaped[b];
        self.loan_unsupported[a] |= self.loan_unsupported[b];
        self.loan_payload[a] |= self.loan_payload[b];
        self.loan_borrowed[a] |= self.loan_borrowed[b];
        if self.origins[a] != self.origins[b] {
            self.origins[a] = 0;
        }
        self.locks[a] = match (self.locks[a], self.locks[b]) {
            (Some(a), Some(b)) => Some((a.0.max(b.0), a.1.max(b.1))),
            (a, b) => a.or(b),
        };
    }

    fn lookup(&mut self, name: &str) -> usize {
        if let Some(id) = self.names.get(name).and_then(|s| s.last()) {
            return *id;
        }
        // Parameters, captures and globals are borrowed, never fresh locals.
        let id = self.node(true);
        self.external[id] = true;
        self.names.entry(name.into()).or_default().push(id);
        id
    }

    fn bind(&mut self, name: &str, id: usize) {
        self.names.entry(name.into()).or_default().push(id);
        self.scopes.last_mut().unwrap().push(name.into());
    }

    fn alias(&mut self, result: Option<usize>, value: &Expr) {
        if let (Some(a), Some(b)) = (result, self.values.get(&value.id()).copied()) {
            self.join(a, b);
        }
    }

    fn use_value(&mut self, value: &Expr) {
        if let Some(id) = self.values.get(&value.id()).copied() {
            self.uses.push((id, self.ticks, value.span()));
        }
    }

    /// A direct-await argument: the callee runs in this task and its body may
    /// not retain a loan payload, so passing one is a plain use. Any other
    /// value may be retained and escapes. Returns whether it was a use.
    fn lend_to_direct_await(&mut self, value: &Expr) -> bool {
        let Some(id) = self.values.get(&value.id()).copied() else {
            return true;
        };
        if !self.loan_payload[id] {
            return false;
        }
        self.uses.push((id, self.ticks, value.span()));
        self.direct_uses.push((id, self.ticks, value.span()));
        true
    }

    fn escape(&mut self, value: &Expr) {
        if let Some(id) = self.values.get(&value.id()).copied() {
            let root = self.root(id);
            self.escaped[root] = true;
            self.escapes.push((id, self.ticks, value.span()));
        }
    }

    fn transfer(&mut self, value: &Expr) {
        if let Some(id) = self.values.get(&value.id()).copied() {
            self.transfers
                .push((id, self.ticks, self.loop_id, value.span()));
        }
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static ISOLATION_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A deliberately small proof: stores target only the receiver and no call,
/// closure, static storage, indexed store or superclass initializer can retain
/// its identity. Call sites additionally require Sync parameters and results
/// for methods. Constructors join their arguments into the new aggregate.
pub(super) fn isolated_body(body: &Block) -> bool {
    #[cfg(test)]
    ISOLATION_WALKS.with(|n| n.set(n.get() + 1));
    AstWalk::new(AstEvent::Block(body)).all(|event| match event {
        AstEvent::Expr(
            Expr::Call(_)
            | Expr::MethodCall(_)
            | Expr::StaticCall(_)
            | Expr::StaticField(_)
            | Expr::New(_)
            | Expr::Lambda(_)
            | Expr::Await(_)
            | Expr::Select(_)
            // `?` can invoke Into::into on its implicit return path.
            | Expr::TryPropagate(..),
        ) => false,
        AstEvent::Stmt(Stmt::StaticFieldAssign(_) | Stmt::IndexAssign(_) | Stmt::SuperInit(_)) => {
            false
        }
        AstEvent::Stmt(Stmt::FieldAssign(assign)) => {
            matches!(&assign.object, Expr::Var(name, ..) if name == "self")
        }
        AstEvent::Bind("self") => false,
        AstEvent::Stmt(Stmt::Assign(assign)) => assign.name != "self",
        _ => true,
    })
}

impl TypeChecker {
    fn isolated_method(
        &self,
        call: &MethodCallExpr,
        cache: &mut super::send_sync::MarkerCache,
    ) -> bool {
        let Some(Type::Named(class)) = self.expr_types.get(&call.object.id()) else {
            return false;
        };
        let Some((_, method)) = self.lookup_method_in_hierarchy(class, &call.method) else {
            return false;
        };
        method.isolated_body
            && !method.is_open
            && !method.is_async
            && self.is_sync_cached(&method.return_type, cache)
            && method
                .params
                .iter()
                .all(|ty| self.is_sync_cached(ty, cache))
    }

    pub(super) fn check_transfer_ownership(&mut self, root: AstEvent<'_>) {
        self.check_native_ownership(root);
        if !self.enforce_send_sync {
            return;
        }
        let mut state = OwnershipState::default();
        state.graph.scopes.push(Vec::new());
        state.regions.push((0, 0));
        if let AstEvent::Block(body) = root
            && let Some((id, returns, params)) = &self.local.sending_body
            && *id == body.id
        {
            state.sending_return = *returns;
            // A `@sending` parameter was transferred by every caller, so the
            // body owns it like a fresh local instead of borrowing it.
            for name in params {
                let id = state.graph.node(false);
                state.graph.declarations.insert(id, 0);
                state.graph.names.entry(name.clone()).or_default().push(id);
            }
        }
        let mut walk = AstWalk::new(root);
        while let Some(event) = walk.next() {
            state.graph.ticks += 1;
            match event {
                AstEvent::Stmt(Stmt::If(_) | Stmt::While(_) | Stmt::For(_))
                | AstEvent::Expr(
                    Expr::Match(_) | Expr::Select(_) | Expr::Ternary(_) | Expr::Binary(_),
                ) => state.conditional += 1,
                AstEvent::ExitStmt(Stmt::If(_) | Stmt::While(_) | Stmt::For(_))
                | AstEvent::ExitExpr(
                    Expr::Match(_) | Expr::Select(_) | Expr::Ternary(_) | Expr::Binary(_),
                ) => state.conditional -= 1,
                _ => {}
            }
            match event {
                AstEvent::EnterScope => {
                    state.graph.scopes.push(Vec::new());
                    state.regions.push((state.graph.ticks, state.conditional));
                }
                AstEvent::ExitScope => {
                    state.regions.pop();
                    for name in state.graph.scopes.pop().unwrap() {
                        state.graph.names.get_mut(&name).unwrap().pop();
                    }
                }
                AstEvent::Stmt(Stmt::Defer(_)) => state.deferred += 1,
                AstEvent::ExitStmt(Stmt::Defer(_)) => state.deferred -= 1,
                AstEvent::Stmt(stmt @ (Stmt::While(_) | Stmt::For(_))) => {
                    if let Stmt::For(for_loop) = stmt {
                        state
                            .pending_bindings
                            .insert(for_loop.name.as_ptr() as usize, for_loop.iterable.id());
                    }
                    state.graph.loop_stack.push(state.graph.loop_id);
                    state.graph.loop_id = state.graph.ticks;
                }
                AstEvent::ExitStmt(Stmt::While(_) | Stmt::For(_)) => {
                    state.graph.loop_id = state.graph.loop_stack.pop().unwrap();
                }
                AstEvent::Stmt(Stmt::Lock(lock)) => {
                    let start = state.graph.ticks;
                    state
                        .lock_bindings
                        .insert(lock.binding.as_ptr() as usize, start);
                    for member in &lock.additional {
                        state
                            .lock_bindings
                            .insert(member.binding.as_ptr() as usize, start);
                    }
                }
                AstEvent::ExitStmt(Stmt::Lock(lock)) => {
                    let start = state.lock_bindings[&(lock.binding.as_ptr() as usize)];
                    state.graph.lock_ends.insert(start, state.graph.ticks);
                }
                AstEvent::Stmt(Stmt::Let(binding)) => {
                    state
                        .pending_bindings
                        .insert(binding.name.as_ptr() as usize, binding.init.id());
                }
                AstEvent::Bind(name) => {
                    // Allocate at the binding event so a receive inside a loop
                    // owns a new value in that iteration, like ordinary recv.
                    let received = state.select_receives.remove(&(name.as_ptr() as usize));
                    let id = state
                        .pending_bindings
                        .get(&(name.as_ptr() as usize))
                        .and_then(|expr| state.graph.values.get(expr))
                        .copied()
                        .unwrap_or_else(|| state.graph.node(!received));
                    if let Some(start) = state.lock_bindings.get(&(name.as_ptr() as usize)) {
                        let root = state.graph.root(id);
                        state.graph.locks[root] = Some((*start, *start));
                    }
                    state.graph.declarations.insert(id, state.graph.ticks);
                    state.graph.bind(name, id);
                }
                AstEvent::Expr(expr) => {
                    if self.enter_transfer_expr(&mut state, expr) {
                        walk.skip_children();
                    }
                }
                AstEvent::ExitExpr(expr) => self.exit_transfer_expr(&mut state, expr),
                AstEvent::ExitStmt(Stmt::Assign(assign)) => {
                    let target = state.graph.lookup(&assign.name);
                    if let Some(value) = state.graph.values.get(&assign.value.id()).copied() {
                        state.graph.stores.push((
                            value,
                            state.graph.declarations.get(&target).copied().unwrap_or(0),
                            assign.value.span(),
                        ));
                    }
                    state.graph.alias(Some(target), &assign.value);
                }
                AstEvent::ExitStmt(Stmt::FieldAssign(assign)) => {
                    state.graph.use_value(&assign.object);
                    state.graph.escape(&assign.value);
                    let target = state.graph.values.get(&assign.object.id()).copied();
                    state.graph.alias(target, &assign.value);
                }
                AstEvent::ExitStmt(Stmt::IndexAssign(assign)) => {
                    state.graph.use_value(&assign.array);
                    state.graph.escape(&assign.value);
                    let target = state.graph.values.get(&assign.array.id()).copied();
                    state.graph.alias(target, &assign.value);
                }
                AstEvent::ExitStmt(Stmt::StaticFieldAssign(assign)) => {
                    state.graph.escape(&assign.value)
                }
                AstEvent::ExitStmt(Stmt::Return(ret)) => {
                    if let Some(value) = &ret.value {
                        match state.graph.values.get(&value.id()).copied() {
                            // The caller becomes the only owner: keep lock
                            // and borrowed-argument checks, but judge the
                            // component's own freshness after the walk.
                            Some(id) if state.sending_return => {
                                let tick = state.graph.ticks;
                                state.graph.escapes.push((id, tick, value.span()));
                                state.sending_returns.push((id, value.span()));
                            }
                            _ => state.graph.escape(value),
                        }
                    }
                }
                _ => {}
            }
        }
        self.finish_transfer_ownership(&mut state);
    }

    /// A `@sending` function's caller owns its result exclusively, so every
    /// returned root must be neither borrowed nor reachable through an escaped
    /// alias. Lock-protected roots are reported once, as lock escapes.
    fn report_sending_returns(&mut self, state: &mut OwnershipState) {
        for (id, span) in std::mem::take(&mut state.sending_returns) {
            let root = state.graph.root(id);
            let reason = if state.graph.locks[root].is_some() {
                // Reported as a protected-value escape.
                continue;
            } else if state.graph.borrowed[root] {
                "`@sending` function cannot return a borrowed non-Sync value"
            } else if state.graph.escaped[root] {
                "`@sending` function cannot return a non-Sync value whose alias may have escaped"
            } else {
                continue;
            };
            self.push(
                Diagnostic::new(Severity::Error, ErrorCode::E2408, reason)
                    .with_label(Label::primary(span, "the caller cannot own this value exclusively"))
                    .with_note("parameters, fields, globals and results of calls to functions without `@sending` are borrowed")
                    .with_help("return a fresh local value (a literal, `new`, or a `@sending` call result) whose aliases are not stored, or declare the source parameter `@sending`"),
            );
        }
    }

    fn finish_transfer_ownership(&mut self, state: &mut OwnershipState) {
        // Reduce permanent transfers first: a payload can be read as an early
        // argument, then moved by a later argument before its task is scheduled.
        // Reuse this component index for both loan starts and later value uses.
        let mut diagnostics = Vec::new();
        let mut lock_escapes = LockEscapes::default();
        let mut moved = HashMap::new();
        for index in 0..state.graph.transfers.len() {
            let (id, tick, _, span) = state.graph.transfers[index];
            let root = state.graph.root(id);
            state.boundary_spans.entry((root, tick)).or_insert(span);
        }
        for loan in &state.loans {
            let root = state.graph.root(loan.value);
            // Distinct payloads can cross in the same call at the same tick.
            state
                .boundary_spans
                .entry((root, loan.start))
                .or_insert(loan.span);
        }
        for (id, tick, loop_id, span) in std::mem::take(&mut state.graph.transfers) {
            let root = state.graph.root(id);
            if self.local.current_async_context && state.graph.loan_borrowed[root] {
                state.loan_errors.push((
                    span,
                    "borrowed non-Sync argument cannot transfer out of its async call",
                ));
            }
            let reason = if state.graph.borrowed[root] {
                Some("cannot transfer a borrowed non-Sync value")
            } else if state.graph.escaped[root] {
                Some("cannot transfer a non-Sync value whose alias may have escaped")
            } else if state.graph.origins[root] != loop_id {
                Some("cannot transfer an outer non-Sync value in a repeated loop")
            } else if let Some(tick) = moved.get(&root) {
                state
                    .witnesses
                    .insert(span, state.boundary_spans[&(root, *tick)]);
                Some("non-Sync value is transferred more than once")
            } else {
                None
            };
            if let Some(reason) = reason {
                diagnostics.push((span, reason));
            }
            moved.entry(root).or_insert(tick);
        }
        same_call_direct_borrows(state, &moved, &mut diagnostics);
        let intervals = loan_intervals(state, &moved);
        let mut positions = HashMap::<usize, usize>::new();
        for (id, tick, span) in std::mem::take(&mut state.graph.uses) {
            let root = state.graph.root(id);
            if let Some(ranges) = intervals.get(&root) {
                let pos = positions.entry(root).or_default();
                while *pos < ranges.len() && ranges[*pos].1 <= tick {
                    *pos += 1;
                }
                if let Some((start, end, elsewhere)) = ranges.get(*pos)
                    && *start < tick
                    && tick < *end
                {
                    state
                        .witnesses
                        .entry(span)
                        .or_insert(state.boundary_spans[&(root, *start)]);
                    state.loan_errors.push((
                        span,
                        if *elsewhere {
                            "non-Sync value stays lent: its task is not awaited unconditionally in the block that lent it"
                        } else {
                            "non-Sync value is unavailable until its task has been awaited"
                        },
                    ));
                }
            }
            if let Some(moved) = moved.get(&root).filter(|moved| tick > **moved) {
                state
                    .witnesses
                    .entry(span)
                    .or_insert(state.boundary_spans[&(root, *moved)]);
                if intervals.contains_key(&root) {
                    state.loan_errors.push((
                        span,
                        "cannot access or lend a non-Sync value after permanent transfer",
                    ));
                }
                diagnostics.push((span, "use of a non-Sync value after ownership transfer"));
            }
            if let Some((start, end_key)) = state.graph.locks[root]
                && (tick < start || tick > state.graph.lock_ends[&end_key])
            {
                lock_escapes.add(
                    root,
                    span,
                    false,
                    "protected non-Sync value escapes its lock scope",
                );
            }
        }
        for (id, declared, span) in std::mem::take(&mut state.graph.stores) {
            let root = state.graph.root(id);
            if state.graph.locks[root].is_some_and(|(start, _)| declared < start) {
                lock_escapes.add(
                    root,
                    span,
                    true,
                    "protected non-Sync value is stored outside its lock scope",
                );
            }
        }
        self.report_sending_returns(state);
        for (id, tick, span) in std::mem::take(&mut state.graph.escapes) {
            let root = state.graph.root(id);
            if self.local.current_async_context && state.graph.loan_borrowed[root] {
                state
                    .loan_errors
                    .push((span, "borrowed non-Sync argument may escape its async call"));
            }
            if let Some((start, end_key)) = state.graph.locks[root] {
                // An escape inside the lock lets the value out; one after it
                // uses a value that already left.
                let inside = start <= tick && tick <= state.graph.lock_ends[&end_key];
                lock_escapes.add(
                    root,
                    span,
                    inside,
                    "protected non-Sync value may escape through this operation",
                );
            }
        }
        // One primary diagnostic per lent value or use: the first reason wins.
        let mut lent = HashSet::new();
        for (span, reason) in std::mem::take(&mut state.loan_errors) {
            if !lent.insert(span) {
                continue;
            }
            if let Some(ty @ Type::Named(_)) = state
                .loan_exprs
                .get(&span)
                .and_then(|id| self.expr_types.get(id))
            {
                let diagnostic = self
                    .task_loan_failure(ty, span, reason)
                    .with_help(loan_help(reason));
                self.push(with_boundary_witness(diagnostic, &state.witnesses));
                continue;
            }
            self.push(with_boundary_witness(Diagnostic::new(Severity::Error, ErrorCode::E2402, reason)
                .with_label(Label::primary(span, "exclusive task access cannot be established"))
                .with_note("this value is not `Sync`; sharing it with a spawned task requires proof of exclusive access")
                .with_help(loan_help(reason)), &state.witnesses));
        }
        #[cfg(test)]
        {
            COUNTS.with(|counts| {
                counts.set((
                    state.graph.ticks,
                    state.graph.parents.len(),
                    state.graph.root_steps,
                ))
            });
            TOTAL_COUNTS.with(|counts| {
                let (ticks, nodes, roots) = counts.get();
                counts.set((
                    ticks + state.graph.ticks,
                    nodes + state.graph.parents.len(),
                    roots + state.graph.root_steps,
                ));
            });
        }
        let mut reported = HashSet::new();
        let mut emitted: Vec<_> = diagnostics
            .into_iter()
            .filter(|(span, _)| reported.insert(*span))
            .map(|(span, reason)| (span, reason, 0))
            .collect();
        emitted.extend(lock_escapes.primaries(&mut reported));
        emitted.sort_by_key(|(span, _, _)| (span.start, span.end));
        for (span, reason, dependent) in emitted {
            let help = if reason.starts_with("protected") {
                "keep protected references inside the lock, or copy Sync data out of it"
            } else {
                "transfer a fresh, unescaped local value and stop using its aliases; a call result is borrowed unless its function is declared `@sending`, or copy Sync data"
            };
            let mut diagnostic = Diagnostic::new(Severity::Error, ErrorCode::E2408, reason)
                .with_label(Label::primary(
                    span,
                    "exclusive ownership cannot be established",
                ))
                .with_help(help);
            if dependent > 0 {
                let uses = if dependent == 1 {
                    "use depends on this escape and is"
                } else {
                    "uses depend on this escape and are"
                };
                diagnostic = diagnostic
                    .with_note(format!("{dependent} later {uses} not reported separately"));
            }
            self.push(with_boundary_witness(diagnostic, &state.witnesses));
        }
    }

    fn transfer_static_call(
        &mut self,
        state: &mut OwnershipState,
        expr: &Expr,
        call: &StaticCallExpr,
        result: Option<usize>,
    ) {
        // Classify the resolved callee, never its return type:
        // a user helper returning Result may retain its inputs.
        let owner = self.resolve_static_call_class_quiet(&call.class);
        let builtin = owner.as_deref().and_then(B::from_name);
        let transfers = call.method == "new"
            && matches!(
                builtin,
                Some(B::Mutex | B::RwLock | B::BlockingCell | B::BlockingRwCell)
            );
        // Source Array constructors dispatch to a specialized
        // provider class. Match its recorded target identity,
        // rather than accepting every method returning Array.
        let array_constructor = call.method == "new"
            && self
                .expr_types
                .get(&expr.id())
                .and_then(|ty| self.array_class(ty))
                .is_some_and(|class| {
                    self.static_call_classes.get(&call.id)
                        == Some(&crate::semantic::ids::TypeId::from_source_name(class))
                });
        let aggregate = self.static_call_enum_key(&call.class).is_some()
            || array_constructor
            || (call.method == "new" && matches!(builtin, Some(B::Array | B::Map)));
        // A checked `@sending` result never aliases the call's arguments.
        let sending = self.local.sending_results.contains(&call.id);
        for arg in &call.args {
            if self.local.sending_args.contains(&arg.expr.id()) {
                continue;
            }
            if self.local.direct_await_args.contains(&arg.expr.id())
                && state.graph.lend_to_direct_await(&arg.expr)
            {
                continue;
            }
            if sending {
                state.graph.escape(&arg.expr);
            } else if transfers {
                state.graph.transfer(&arg.expr);
            } else {
                state.graph.alias(result, &arg.expr);
                if !aggregate {
                    state.graph.escape(&arg.expr);
                }
            }
        }
        if !transfers
            && !aggregate
            && !sending
            && let Some(id) = result
        {
            let root = state.graph.root(id);
            state.graph.borrowed[root] = true;
        }
    }

    fn transfer_method_call(
        &mut self,
        state: &mut OwnershipState,
        call: &MethodCallExpr,
        result: Option<usize>,
        direct_method: bool,
    ) {
        state.graph.use_value(&call.object);
        let builtin = self
            .expr_types
            .get(&call.object.id())
            .and_then(builtin_types::resolve)
            .map(|b| b.id);
        let id = self.builtin_calls.candidate(&call.id).copied();
        let cell = builtin.is_some_and(|b| matches!(b, B::BlockingCell | B::BlockingRwCell));
        let send = matches!(
            id,
            Some(Intrinsic::ChannelSend | Intrinsic::CellSet | Intrinsic::RwCellWrite)
        );
        if cell && result.is_some() {
            self.push(
                Diagnostic::new(
                    Severity::Error,
                    ErrorCode::E2408,
                    "cannot extract a non-Sync reference from a blocking cell",
                )
                .with_label(Label::primary(
                    call.span,
                    "the cell unlocks before the reference can be used",
                ))
                .with_help("use Mutex and access this value inside a lexical lock"),
            );
        }
        let receive = matches!(id, Some(Intrinsic::ChannelRecv | Intrinsic::ChannelRecvOpt));
        let option_action = self
            .builtin_calls
            .adt(&call.id)
            .zip(builtin)
            .map(|(method, owner)| super::builtin_methods::option_action(owner, method));
        if let Some(super::builtin_methods::OptionAction::Transform {
            error_input,
            no_input,
            ..
        }) = option_action
        {
            // A Sync function pointer may retain the non-Sync
            // payload passed implicitly by this builtin.
            // Use the same input contract as type checking;
            // Option::or_else receives no payload at all.
            if !no_input
                && let Some(input) = self
                    .expr_types
                    .get(&call.object.id())
                    .and_then(builtin_types::resolve)
                    .and_then(|ty| ty.args.get(usize::from(error_input)))
                && !self.is_sync_cached(input, &mut state.sync)
            {
                state.graph.escape(&call.object);
            }
            // The callback's returned references are opaque,
            // just like the result of an ordinary call.
            if let Some(Type::Fn(_, output) | Type::Closure(_, output)) = call
                .args
                .first()
                .and_then(|arg| self.expr_types.get(&arg.expr.id()))
                && !self.is_sync_cached(output, &mut state.sync)
                && let Some(id) = result
            {
                let root = state.graph.root(id);
                state.graph.borrowed[root] = true;
            }
        }
        let local_builtin = matches!(builtin, Some(B::Array | B::Map)) || option_action.is_some();
        // The receiver of a directly awaited, statically known async method
        // is `self` in a body checked not to retain it: a plain use (already
        // recorded above), like a loan that ends at once.
        let direct_receiver = direct_method
            && state
                .graph
                .values
                .get(&call.object.id())
                .is_some_and(|id| state.graph.loan_payload[*id]);
        if !send && !receive && !direct_receiver {
            state.graph.alias(result, &call.object);
            if !local_builtin && !self.isolated_method(call, &mut state.sync) {
                state.graph.escape(&call.object);
            }
        }
        for arg in &call.args {
            if send {
                state.graph.transfer(&arg.expr);
            } else if !(self.local.direct_await_args.contains(&arg.expr.id())
                && state.graph.lend_to_direct_await(&arg.expr))
            {
                state.graph.alias(result, &arg.expr);
                state.graph.escape(&arg.expr);
                // Collection insertion retains its argument even when
                // the return type is scalar or Void.
                let receiver = state.graph.values.get(&call.object.id()).copied();
                state.graph.alias(receiver, &arg.expr);
            }
        }
        if !receive
            && !local_builtin
            && let Some(id) = result
        {
            let root = state.graph.root(id);
            state.graph.borrowed[root] = true;
        }
    }

    fn enter_transfer_expr(&mut self, state: &mut OwnershipState, expr: &Expr) -> bool {
        if let Expr::Match(m) = expr {
            // Each name aliases the value its pattern destructures: the
            // arm pattern the scrutinee, a guard `let` step its own scrutinee.
            for arm in &m.arms {
                let steps = arm.guard.iter().filter_map(|step| match step {
                    Guard::Let(step) => Some((&step.pattern, step.scrutinee.id())),
                    Guard::If(_) => None,
                });
                for (pattern, source) in
                    std::iter::once((&arm.pattern, m.scrutinee.id())).chain(steps)
                {
                    for event in AstWalk::new(AstEvent::Pattern(pattern)) {
                        if let AstEvent::Bind(name) = event {
                            state
                                .pending_bindings
                                .insert(name.as_ptr() as usize, source);
                        }
                    }
                }
            }
        }
        if let Expr::Select(select) = expr {
            for case in &select.cases {
                match &case.kind {
                    SelectCaseKind::Send { value, .. } => {
                        state.select_sends.insert(value.id());
                    }
                    SelectCaseKind::Recv { binding, .. } => {
                        state.select_receives.insert(binding.as_ptr() as usize);
                    }
                    _ => {}
                }
            }
        }
        if let Some(ty) = self.expr_types.get(&expr.id())
            && !self.is_sync_cached(ty, &mut state.sync)
        {
            let borrowed = match expr {
                Expr::StaticField(_) => true,
                // Prelude variant construction wraps its payload like
                // `Result::Ok(..)`; a `@sending` result is owned.
                Expr::Call(call) => {
                    !self.enum_variant_resolutions.contains_key(&call.id)
                        && !self.local.sending_results.contains(&call.id)
                }
                Expr::Await(wait) => !self.local.sending_results.contains(&wait.expr.id()),
                _ => false,
            };
            let id = state.graph.node(borrowed);
            state.graph.loan_payload[id] = self.task_loan_type(ty, &mut state.sync);
            state.graph.loan_unsupported[id] = !state.graph.loan_payload[id];
            state.graph.values.insert(expr.id(), id);
        }
        if let Expr::Lambda(lambda) = expr {
            // Captures retain aliases even if the closure is never invoked.
            let result = state.graph.values.get(&expr.id()).copied();
            for capture in self.lambda_captures.get(&lambda.id).into_iter().flatten() {
                let id = state.graph.lookup(&capture.name);
                let root = state.graph.root(id);
                let payload = self.task_loan_type(&capture.ty, &mut state.sync);
                state.graph.loan_payload[root] |= payload;
                state.graph.loan_borrowed[root] |= state.graph.external[id] && payload;
                if let Some(result) = result {
                    state.graph.join(result, id);
                }
                let root = state.graph.root(id);
                state.graph.escaped[root] = true;
                let tick = state.graph.ticks;
                state.graph.escapes.push((id, tick, lambda.span));
            }
            return true;
        }
        false
    }

    fn exit_transfer_expr(&mut self, state: &mut OwnershipState, expr: &Expr) {
        let result = state.graph.values.get(&expr.id()).copied();
        let args = match expr {
            Expr::Call(call) => Some(&call.args),
            Expr::MethodCall(call) => Some(&call.args),
            Expr::StaticCall(call) => Some(&call.args),
            _ => None,
        };
        for arg in args.into_iter().flatten() {
            if self.local.sending_args.contains(&arg.expr.id()) {
                state.graph.transfer(&arg.expr);
            }
        }
        let mut loan_values: Vec<&Expr> = args
            .into_iter()
            .flatten()
            .filter(|arg| self.local.task_loan_args.contains(&arg.expr.id()))
            .map(|arg| &arg.expr)
            .collect();
        let mut direct_method = false;
        if let Expr::MethodCall(call) = expr {
            let (is_async, is_open) = match self.expr_types.get(&call.object.id()) {
                Some(Type::Named(class)) => *state
                    .task_methods
                    .entry((class.clone(), call.method.as_str().to_owned()))
                    .or_insert_with(|| {
                        self.lookup_method_in_hierarchy(class, &call.method)
                            .map_or((false, true), |(_, method)| {
                                (method.is_async, method.is_open)
                            })
                    }),
                _ => (false, true),
            };
            if is_async && state.graph.values.contains_key(&call.object.id()) {
                loan_values.push(&call.object);
            }
            direct_method = is_async && !is_open && !self.local.spawned_calls.contains(&call.id);
            if !loan_values.is_empty() && (!is_async || is_open) {
                state.loan_errors.push((
                    call.span,
                    "non-Sync task loans require a statically known async method",
                ));
            }
        }
        if !loan_values.is_empty() {
            for value in loan_values {
                state.loan_exprs.insert(value.span(), value.id());
                if let (Some(value_id), Some(task)) =
                    (state.graph.values.get(&value.id()).copied(), result)
                {
                    state.loans.push(Loan {
                        value: value_id,
                        task,
                        start: state.graph.ticks,
                        span: value.span(),
                        loop_id: state.graph.loop_id,
                        region: state.region(),
                    });
                    if state.deferred > 0 {
                        state.loan_errors.push((
                            value.span(),
                            "non-Sync task loans cannot start inside `defer`",
                        ));
                    }
                } else {
                    state
                        .loan_errors
                        .push((value.span(), "cannot establish the task loan identity"));
                }
            }
            if let Some(task) = result {
                state.graph.borrowed[task] = false;
            }
            // The Task handle is not an alias of its captured payload.
            return;
        }
        match expr {
            Expr::Await(wait) => {
                if let Some(task) = state.graph.values.get(&wait.expr.id()).copied() {
                    let region = state.region().filter(|_| state.deferred == 0);
                    state.waits.push((task, state.graph.ticks, region));
                }
            }
            Expr::Var(name, span, _) => {
                if let Some(result) = result {
                    let binding = state.graph.lookup(name);
                    state.graph.loan_borrowed[result] |=
                        state.graph.external[binding] && state.graph.loan_payload[result];
                    state.graph.join(result, binding);
                    state.graph.uses.push((result, state.graph.ticks, *span));
                    if state.deferred > 0 {
                        state.graph.escape(expr);
                    }
                }
            }
            Expr::ArrayLiteral(values, ..) => {
                for value in values {
                    state.graph.alias(result, value);
                }
            }
            Expr::ObjectLiteral(object) => {
                for field in &object.fields {
                    state.graph.alias(result, &field.value);
                }
            }
            Expr::FieldAccess(object, ..) => {
                state.graph.alias(result, object);
            }
            Expr::TryPropagate(operand, ..) => {
                state.graph.alias(result, operand);
                // The Err branch returns a payload even when Ok is
                // Sync and therefore has no ownership graph node.
                // Inspect the source error: an implicit Into::into
                // may retain it even if the destination error is Sync.
                // Option's None path carries no reference to escape.
                if let Some((_, error)) = self
                    .expr_types
                    .get(&operand.id())
                    .and_then(|ty| builtin_types::binary_args(ty, B::Result))
                    && !self.is_sync_cached(error, &mut state.sync)
                {
                    state.graph.escape(operand);
                }
            }
            Expr::Index(object, ..) => {
                state.graph.use_value(object);
                state.graph.alias(result, object);
            }
            Expr::Ternary(ternary) => {
                state.graph.alias(result, &ternary.then_expr);
                state.graph.alias(result, &ternary.else_expr);
            }
            Expr::New(c) => {
                let (written, args) = (c.class_name.as_str(), c.args.as_slice());
                let class = match self.expr_types.get(&expr.id()) {
                    Some(Type::Named(class)) => class.as_str(),
                    _ => written,
                };
                let implicit = self
                    .symbols
                    .lookup_class(class)
                    .is_some_and(|c| c.constructor.as_ref().is_none_or(|ctor| ctor.isolated_body));
                if !implicit && let Some(id) = result {
                    let root = state.graph.root(id);
                    state.graph.borrowed[root] = true;
                }
                for arg in args {
                    state.graph.alias(result, &arg.expr);
                    if !implicit {
                        state.graph.escape(&arg.expr);
                    }
                }
            }
            Expr::StaticCall(call) => self.transfer_static_call(state, expr, call, result),
            Expr::MethodCall(call) => self.transfer_method_call(state, call, result, direct_method),
            Expr::Call(call) => {
                let variant = self.enum_variant_resolutions.contains_key(&call.id);
                let sending = self.local.sending_results.contains(&call.id);
                for arg in &call.args {
                    if self.local.sending_args.contains(&arg.expr.id()) {
                        continue;
                    }
                    if self.local.direct_await_args.contains(&arg.expr.id())
                        && state.graph.lend_to_direct_await(&arg.expr)
                    {
                        continue;
                    }
                    if !variant {
                        state.graph.escape(&arg.expr);
                    }
                    if !sending {
                        state.graph.alias(result, &arg.expr);
                    }
                }
            }

            Expr::Match(m) => {
                // Destructured payloads are conservatively borrowed.
                for arm in &m.arms {
                    if let MatchBody::Expr(value) = &arm.body {
                        state.graph.alias(result, value);
                    }
                }
                if let Some(id) = result {
                    let root = state.graph.root(id);
                    state.graph.borrowed[root] = true;
                }
            }
            _ => {}
        }
        if state.select_sends.contains(&expr.id()) {
            state.graph.transfer(expr);
        }
    }
}

/// Reject a direct await that borrows a value and transfers the same value in
/// one call: the callee would see the payload both lent and moved.
fn same_call_direct_borrows(
    state: &mut OwnershipState,
    moved: &HashMap<usize, usize>,
    diagnostics: &mut Vec<(Span, &'static str)>,
) {
    for (id, tick, span) in std::mem::take(&mut state.graph.direct_uses) {
        let root = state.graph.root(id);
        if moved.get(&root) == Some(&tick) {
            diagnostics.push((
                span,
                "cannot transfer a non-Sync value that the same direct await also borrows",
            ));
        }
    }
}

/// Orders each lent value's loan intervals `(start, end, awaited_elsewhere)`
/// and records loan-start errors. Aliases are resolved once per loan and wait.
fn loan_intervals(
    state: &mut OwnershipState,
    moved: &HashMap<usize, usize>,
) -> HashMap<usize, Vec<(usize, usize, bool)>> {
    // Resolve aliases once, then scan each payload's ordered loan intervals.
    // No per-use scan over all tasks or all aliases is needed.
    let mut task_counts = HashMap::new();
    let mut task_origins = HashSet::new();
    for loan in &state.loans {
        if task_origins.insert(loan.task) {
            *task_counts
                .entry(state.graph.root(loan.task))
                .or_insert(0usize) += 1;
        }
    }
    // A wait ends a loan only when both run unconditionally in the same
    // block instance; any other path may skip the `await`.
    let mut completed = HashMap::new();
    let mut awaited = HashSet::new();
    for (task, tick, region) in std::mem::take(&mut state.waits) {
        let task = state.graph.root(task);
        awaited.insert(task);
        if let Some(region) = region
            && !state.graph.borrowed[task]
            && !state.graph.escaped[task]
        {
            completed.entry((task, region)).or_insert(tick);
        }
    }
    let mut intervals: HashMap<usize, Vec<(usize, usize, bool)>> = HashMap::new();
    for loan in std::mem::take(&mut state.loans) {
        let (start, span) = (loan.start, loan.span);
        let value = state.graph.root(loan.value);
        let task = state.graph.root(loan.task);
        if moved.get(&value).is_some_and(|tick| *tick <= start) {
            state.loan_errors.push((
                span,
                "cannot lend a non-Sync value after permanent transfer",
            ));
        }
        let end = loan
            .region
            .and_then(|region| completed.get(&(task, region)).copied())
            .filter(|end| *end > start && task_counts[&task] == 1)
            .unwrap_or(usize::MAX);
        let reason = if state.graph.locks[value].is_some() {
            Some("cannot lend a protected non-Sync value to a task")
        } else if state.graph.borrowed[value] {
            Some("cannot lend a borrowed non-Sync value to a task")
        } else if state.graph.escaped[value] {
            Some("cannot lend a non-Sync value whose alias may have escaped")
        } else if state.graph.loan_unsupported[value] {
            Some("cannot lend this non-Sync type to a task")
        } else if state.graph.origins[value] != loan.loop_id {
            // Each iteration would lend the same value again.
            Some("cannot lend a non-Sync value created outside this loop iteration")
        } else {
            None
        };
        if let Some(reason) = reason {
            state.loan_errors.push((span, reason));
        }
        // The task is awaited, but on a path that may not follow the loan.
        let elsewhere = end == usize::MAX && awaited.contains(&task);
        let ranges = intervals.entry(value).or_default();
        // Multiple aliases captured by this one task share a single loan.
        if ranges.last().map(|r| (r.0, r.1)) == Some((start, end)) {
            continue;
        }
        if let Some((previous, _, _)) = ranges.last().filter(|(_, end, _)| start < *end) {
            state
                .witnesses
                .entry(span)
                .or_insert(state.boundary_spans[&(value, *previous)]);
            state
                .loan_errors
                .push((span, "non-Sync value already has an outstanding task loan"));
        }
        ranges.push((start, end, elsewhere));
    }
    intervals
}

fn with_boundary_witness(
    mut diagnostic: Diagnostic,
    witnesses: &HashMap<Span, Span>,
) -> Diagnostic {
    if let Some(primary) = diagnostic.primary_span()
        && let Some(origin) = witnesses.get(&primary)
        && origin.file_id == primary.file_id
        && *origin != primary
    {
        diagnostic = diagnostic.with_label(Label::secondary(
            *origin,
            "earlier ownership boundary for this value or a connected alias",
        ));
    }
    diagnostic
}

/// Repair advice for a rejected task loan, specific to its reason.
fn loan_help(reason: &str) -> &'static str {
    if reason.contains("borrowed") {
        "parameters, fields, globals and results of calls to functions without `@sending` are borrowed; lend a local literal, a `new` value or a `@sending` call result instead, or use FrozenArray/FrozenMap for snapshots or Mutex<Array<T>>/Mutex<Map<K, V>> for shared mutation"
    } else if reason.contains("loop iteration") {
        "create the value inside the loop body so each iteration lends its own value, or share it through Mutex"
    } else if reason.contains("stays lent") {
        "write the `await` in the same block as the call that lent the value, outside any branch, or stop using the value after the call"
    } else if reason.contains("defer") {
        "start the task outside `defer`"
    } else if reason.contains("protected") {
        "keep protected references inside the lock, or copy Sync data out of it"
    } else {
        "await the task before using the value or its aliases again; use FrozenArray/FrozenMap for snapshots or Mutex<Array<T>>/Mutex<Map<K, V>> for shared mutation"
    }
}

#[cfg(test)]
thread_local! { pub(super) static TOTAL_COUNTS: std::cell::Cell<(usize, usize, usize)> = const { std::cell::Cell::new((0, 0, 0)) }; }

#[cfg(test)]
thread_local! { static COUNTS: std::cell::Cell<(usize, usize, usize)> = const { std::cell::Cell::new((0, 0, 0)) }; }

/// Lock-escape findings grouped by alias component. One protected value that
/// leaves its lock taints every later use of its aliases, so a component
/// reports each place that let a protected value out of its lock (a store to
/// an outer variable or an escaping operation inside the lock: each one is a
/// root cause), or its first use in source order when none did. The other
/// uses are counted on the first reported error.
#[derive(Default)]
struct LockEscapes {
    order: Vec<usize>,
    /// `(span, root cause, reason)` per finding.
    by_root: HashMap<usize, Vec<(Span, bool, &'static str)>>,
}

impl LockEscapes {
    fn add(&mut self, root: usize, span: Span, cause: bool, reason: &'static str) {
        let found = self.by_root.entry(root).or_insert_with(|| {
            self.order.push(root);
            Vec::new()
        });
        found.push((span, cause, reason));
    }

    /// `(span, reason, dependent uses)` per reported error, skipping spans in
    /// `reported`.
    fn primaries(mut self, reported: &mut HashSet<Span>) -> Vec<(Span, &'static str, usize)> {
        let mut out = Vec::with_capacity(self.order.len());
        for root in self.order {
            let mut found = self.by_root.remove(&root).unwrap_or_default();
            found.retain(|(span, _, _)| reported.insert(*span));
            found.sort_by_key(|(span, cause, _)| (!*cause, span.start, span.end));
            let causes = found
                .iter()
                .take_while(|(_, cause, _)| *cause)
                .count()
                .max(1);
            let Some(&(span, _, reason)) = found.first() else {
                continue;
            };
            out.push((span, reason, found.len() - causes));
            out.extend(
                found[1..causes]
                    .iter()
                    .map(|&(span, _, reason)| (span, reason, 0)),
            );
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{lexer::Lexer, parser::Parser};

    fn check(body: &str, extra: &str) -> Vec<Diagnostic> {
        let source = format!(
            "import std::collections::Array; class Box {{ pub n: i64; pub fn set(self, n: i64) {{ self.n = n; }} }} {extra} async fn main() {{ {body} }}"
        );
        let (program, errors) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{source}: {errors:?}");
        let mut checker = TypeChecker::new();
        checker.set_enforce_send_sync(true);
        checker.check_program(&program);
        checker
            .errors
            .into_iter()
            .filter(|d| d.severity == Severity::Error)
            .collect()
    }

    #[test]
    fn task_loans_accept_owned_and_reject_alias_hazards() {
        let extra = "async fn take(a: Array<i64>) { a[0] = 7; await sleep(0); } async fn pair(a: Array<i64>, b: Array<i64>) { a[0] = b[0]; } fn opaque(a: Array<i64>) {} class Holder { pub a: Array<i64>; }";
        for (name, body, bad) in [
            (
                "immediate",
                "let a = [1]; await spawn take(a); println(a[0]);",
                false,
            ),
            ("temporary", "await spawn take([1]);", false),
            (
                "multiple arguments",
                "let a = [1]; let b = [2]; await pair(a, b); println(a[0]); println(b[0]);",
                false,
            ),
            (
                "same task aliases",
                "let a = [1]; await pair(a, a); println(a[0]);",
                false,
            ),
            (
                "parallel",
                "let a = [1]; let b = [2]; let t = spawn take(a); let u = spawn take(b); await t; println(a[0]); await u; println(b[0]);",
                false,
            ),
            (
                "alias restored",
                "let a = [1]; let b = a; let t = spawn take(a); await t; println(b[0]);",
                false,
            ),
            (
                "task alias",
                "let a = [1]; let t = spawn take(a); let u = t; await u; println(a[0]);",
                false,
            ),
            (
                "repeat",
                "let a = [1]; await spawn take(a); await spawn take(a); println(a[0]);",
                false,
            ),
            (
                "detached move",
                "let a = [1]; let t = spawn take(a);",
                false,
            ),
            (
                "early read",
                "let a = [1]; let t = spawn take(a); println(a[0]); await t;",
                true,
            ),
            (
                "early write",
                "let a = [1]; let t = spawn take(a); a[0] = 2; await t;",
                true,
            ),
            (
                "early alias",
                "let a = [1]; let b = a; let t = spawn take(a); println(b[0]); await t;",
                true,
            ),
            (
                "second task",
                "let a = [1]; let t = spawn take(a); let u = spawn take(a); await t; await u;",
                true,
            ),
            (
                "wrong await",
                "let a = [1]; let b = [2]; let t = spawn take(a); let u = spawn take(b); await u; println(a[0]); await t;",
                true,
            ),
            (
                "escaped before",
                "let a = [1]; opaque(a); await spawn take(a);",
                true,
            ),
            (
                "opaque during",
                "let a = [1]; let t = spawn take(a); opaque(a); await t;",
                true,
            ),
            (
                "mutex before",
                "let a = [1]; let m = Mutex::new(a); await spawn take(a);",
                true,
            ),
            (
                "mutex during",
                "let a = [1]; let t = spawn take(a); let m = Mutex::new(a); await t;",
                true,
            ),
            (
                "field",
                "let h = new Holder([1]); await spawn take(h.a);",
                false,
            ),
            (
                "contained alias",
                "let a = [1]; let h = new Holder(a); await spawn take(a);",
                false,
            ),
            (
                "conditional await",
                "let a = [1]; let t = spawn take(a); if true { await t; } println(a[0]);",
                true,
            ),
            (
                "conditional loan",
                "let a = [1]; if true { await spawn take(a); }",
                false,
            ),
            (
                "loop loan",
                "let a = [1]; while false { await spawn take(a); }",
                true,
            ),
            (
                "deferred alias",
                "let a = [1]; defer { println(a[0]); } let t = spawn take(a); await t;",
                true,
            ),
            (
                "captured alias",
                "let a = [1]; let f: fn() -> i64 = || a[0]; await spawn take(a);",
                true,
            ),
            (
                "task reassigned",
                "let a = [1]; let mut t = spawn take(a); t = spawn take([2]); await t; println(a[0]);",
                true,
            ),
        ] {
            let errors = check(body, extra);
            assert_eq!(!errors.is_empty(), bad, "{name}: {errors:?}");
            if bad {
                assert!(
                    errors
                        .iter()
                        .any(|e| matches!(e.code, ErrorCode::E2402 | ErrorCode::E2408)),
                    "{name}: {errors:?}"
                );
            }
        }
    }

    #[test]
    fn task_loans_borrowed_arguments_cannot_escape() {
        for body in [
            "let t = spawn take(a); await t;",
            "let m = Mutex::new(a);",
            "let c: Channel<Array<i64>> = Channel::new(); c.send(a);",
            "let c = BlockingCell::new(a);",
            "opaque(a);",
            "let h = new Holder(a); opaque(h.a);",
            "let f: fn() -> i64 = || a[0];",
            "return a;",
        ] {
            let extra = format!(
                "class Holder {{ pub a: Array<i64>; }} fn opaque(a: Array<i64>) {{}} async fn take(a: Array<i64>) {{}} async fn leak(a: Array<i64>) -> Array<i64> {{ {body} return [1]; }}"
            );
            let errors = check("", &extra);
            assert!(
                errors
                    .iter()
                    .any(|e| matches!(e.code, ErrorCode::E2402 | ErrorCode::E2408)),
                "{body}: {errors:?}"
            );
        }
    }

    #[test]
    fn task_loans_later_argument_permanent_transfer() {
        let extra =
            "async fn take(a: Array<i64>, m: Mutex<Array<i64>>) {} async fn one(a: Array<i64>) {}";
        for body in [
            "let a = [1]; let t = spawn take(a, Mutex::new(a)); await t;",
            "let a = [1]; let alias = a; await spawn take(alias, Mutex::new(a));",
            "let a = [1]; let alias = a; await spawn take(a, Mutex::new(alias));",
        ] {
            let errors = check(body, extra);
            assert!(
                errors.iter().any(|e| e.code == ErrorCode::E2402
                    && e.message.contains("after permanent transfer")),
                "{body}: {errors:?}"
            );
        }
        // A direct await runs `take` in the current task: no task loan, but
        // the permanent transfer into the mutex still rejects the alias.
        for body in [
            "let a = [1]; let alias = a; await take(alias, Mutex::new(a));",
            "let a = [1]; let alias = a; await take(a, Mutex::new(alias));",
        ] {
            let errors = check(body, extra);
            assert!(
                errors
                    .iter()
                    .any(|e| matches!(e.code, ErrorCode::E2402 | ErrorCode::E2408)),
                "{body}: {errors:?}"
            );
        }
        for body in [
            "let a = [1]; let b = [2]; await spawn take(a, Mutex::new(b)); println(a[0]);",
            "let a = [1]; await spawn one(a); let m = Mutex::new(a);",
            "let a = [1]; let b = [2]; await take(a, Mutex::new(b)); println(a[0]);",
            "let a = [1]; await one(a); let m = Mutex::new(a);",
        ] {
            let errors = check(body, extra);
            assert!(errors.is_empty(), "{body}: {errors:?}");
        }
    }

    #[test]
    fn direct_await_arguments_are_uses_not_loans_or_escapes() {
        // `await one(x)` runs `one` in the current task, and an async body may
        // not retain a payload parameter, so the argument is free again once
        // the await returns. Borrowed and escaped values need no loan proof.
        let extra = "class Bin { pub a: Array<i64>; pub async fn bump(self) { self.a[0] = 2; } } async fn one(a: Array<i64>) {} async fn fwd(a: Array<i64>) { await one(a); await one(a); } fn sone(a: Array<i64>) {} fn plain() -> Array<i64> { return [1]; }";
        for body in [
            "let a = [1]; await one(a); println(a[0]); await one(a);",
            "let a = [1]; await one(a); let m = Mutex::new(a);",
            "let a = [1]; await one(a); let t = spawn one(a); await t;",
            "let a = [1]; for i in 0..2 { await one(a); }",
            "let d = plain(); await one(d);",
            "let a = [1]; let h: Array<Array<i64>> = []; h.push(a); await one(a);",
            "let a = [1]; let alias = a; await one(a); println(alias[0]);",
            "let b = new Bin([1]); await b.bump(); let t = spawn b.bump(); await t;",
            "await fwd([1]);",
        ] {
            let errors = check(body, extra);
            assert!(errors.is_empty(), "{body}: {errors:?}");
        }
        // Spawn checks and plain-call escapes are unchanged.
        for body in [
            "let a = [1]; sone(a); let t = spawn one(a); await t;",
            "let d = plain(); let t = spawn one(d); await t;",
            "let a = [1]; let t = spawn one(a); await one(a); await t;",
            "let a = [1]; for i in 0..2 { let t = spawn one(a); await t; }",
        ] {
            let errors = check(body, extra);
            assert!(
                errors.iter().any(|e| e.code == ErrorCode::E2402),
                "{body}: {errors:?}"
            );
        }
    }

    #[test]
    fn task_loans_owned_classes_and_field_aliases() {
        let extra = "class Buffer { pub a: Array<i64>; pub async fn change(self) { self.a[0] = 2; await sleep(0); } } class Outer { pub b: Buffer; } async fn change(b: Buffer) { b.a[0] = 2; await sleep(0); } async fn array(a: Array<i64>) { a[0] = 3; } fn opaque(b: Buffer) {}";
        for (body, bad) in [
            (
                "let b = new Buffer([1]); await spawn change(b); println(b.a[0]);",
                false,
            ),
            ("await spawn change(new Buffer([1]));", false),
            (
                "let b = new Buffer([1]); let a = b.a; await spawn change(b); println(a[0]);",
                false,
            ),
            (
                "let b = new Buffer([1]); await spawn array(b.a); println(b.a[0]);",
                false,
            ),
            (
                "let b = new Buffer([1]); await spawn b.change(); println(b.a[0]);",
                false,
            ),
            (
                "let b = new Buffer([1]); let c = new Buffer([2]); let t = spawn b.change(); let u = spawn change(c); await t; println(b.a[0]); await u; println(c.a[0]);",
                false,
            ),
            (
                "let o = new Outer(new Buffer([1])); await spawn array(o.b.a); println(o.b.a[0]);",
                false,
            ),
            (
                "let b = new Buffer([1]); let a = b.a; let t = spawn change(b); println(a[0]); await t;",
                true,
            ),
            (
                "let b = new Buffer([1]); let t = spawn array(b.a); println(b.a[0]); await t;",
                true,
            ),
            (
                "let b = new Buffer([1]); let t = spawn b.change(); println(b.a[0]); await t;",
                true,
            ),
            (
                "let b = new Buffer([1]); let c = b; let t = spawn change(b); let u = spawn change(c); await t; await u;",
                true,
            ),
            (
                "let a = [1]; let b = new Buffer(a); let c = new Buffer(a); let t = spawn change(b); let u = spawn change(c); await t; await u;",
                true,
            ),
            (
                "let b = new Buffer([1]); opaque(b); await spawn change(b);",
                true,
            ),
            (
                "let b = new Buffer([1]); let m = Mutex::new(b); await spawn change(b);",
                true,
            ),
            (
                "let b = new Buffer([1]); let t = spawn change(b); let m = Mutex::new(b.a); await t;",
                true,
            ),
        ] {
            let errors = check(body, extra);
            assert_eq!(!errors.is_empty(), bad, "{body}: {errors:?}");
            if bad {
                assert!(
                    errors.iter().any(|e| e.code == ErrorCode::E2402),
                    "{errors:?}"
                );
            }
        }
        for body in [
            "await spawn change(b);",
            "await spawn b.change();",
            "await spawn array(b.a);",
            "let m = Mutex::new(b);",
            "let m = Mutex::new(b.a);",
            "opaque(b);",
            "let c: Channel<Buffer> = Channel::new(); c.send(b);",
            "let f: fn() -> i64 = || b.a[0];",
        ] {
            let errors = check(
                "",
                &format!("{extra} async fn borrowed(b: Buffer) {{ {body} }}"),
            );
            assert!(
                errors.iter().any(|e| e.code == ErrorCode::E2402),
                "{body}: {errors:?}"
            );
        }
    }

    #[test]
    fn task_loans_generic_class_and_nested_collections() {
        let errors = check(
            "let b = new Generic<i64>(1); await change_generic(b); println(b.v); let arrays = [[1]]; await nested(arrays); println(arrays[0][0]);",
            "class Generic<T> { pub v: T; pub fn set(self, v: T) { self.v = v; } } async fn change_generic(b: Generic<i64>) { b.v = 3; } async fn nested(a: Array<Array<i64>>) { a[0][0] = 2; }",
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn task_loans_linear_operation_counts() {
        for shape in [
            "functions",
            "aliases",
            "tasks",
            "class_tasks",
            "field_aliases",
        ] {
            for size in [16, 64, 256] {
                let mut body = String::new();
                let mut extra = String::from("async fn take(a: Array<i64>) { println(a[0]); }");
                if matches!(shape, "class_tasks" | "field_aliases") {
                    extra.push_str("class LoanBuffer { pub a: Array<i64>; pub async fn change(self) { self.a[0] = 2; } }");
                }
                match shape {
                    "class_tasks" => {
                        for i in 0..size {
                            body.push_str(&format!(
                                "let b{i} = new LoanBuffer([1]); let t{i} = spawn b{i}.change();"
                            ));
                        }
                        for i in 0..size {
                            body.push_str(&format!("await t{i}; println(b{i}.a[0]);"));
                        }
                    }
                    "field_aliases" => {
                        body.push_str("let b = new LoanBuffer([1]); let a0 = b.a;");
                        for i in 1..size {
                            body.push_str(&format!("let a{i} = a{};", i - 1));
                        }
                        body.push_str("let t = spawn b.change(); await t;");
                        for i in 0..size {
                            body.push_str(&format!("println(a{i}[0]);"));
                        }
                    }
                    "functions" => {
                        for i in 0..size {
                            extra.push_str(&format!("async fn work{i}() {{ let a = [1]; await spawn take(a); println(a[0]); }}"));
                        }
                    }
                    "aliases" => {
                        body.push_str("let a = [1]; let b0 = a;");
                        for i in 1..size {
                            body.push_str(&format!("let b{i} = b{};", i - 1));
                        }
                        body.push_str("let t = spawn take(a); await t;");
                        for i in 0..size {
                            body.push_str(&format!("println(b{i}[0]);"));
                        }
                    }
                    _ => {
                        for i in 0..size {
                            body.push_str(&format!("let a{i} = [1]; let t{i} = spawn take(a{i});"));
                        }
                        for i in 0..size {
                            body.push_str(&format!("await t{i}; println(a{i}[0]);"));
                        }
                    }
                }
                TOTAL_COUNTS.with(|c| c.set((0, 0, 0)));
                let errors = check(&body, &extra);
                assert!(errors.is_empty(), "{errors:?}");
                let (ticks, nodes, roots) = TOTAL_COUNTS.with(|c| c.get());
                eprintln!(
                    "task loans {shape} n={size}: events={ticks} nodes={nodes} root_steps={roots}"
                );
                assert!(
                    ticks <= 80 * size + 100 && nodes <= 20 * size + 20 && roots <= 80 * size + 100
                );
            }
        }
    }

    #[test]
    fn ownership_transfer_twenty_four_perspectives() {
        let cases = [
            ("fresh mutex", "let m = Mutex::new(new Box(0));", "", false),
            (
                "owned local",
                "let b = new Box(0); let m = Mutex::new(b);",
                "",
                false,
            ),
            (
                "mutex source reuse",
                "let b = new Box(0); let m = Mutex::new(b); b.set(1);",
                "",
                true,
            ),
            (
                "mutex alias reuse",
                "let b = new Box(0); let a = b; let m = Mutex::new(b); a.set(1);",
                "",
                true,
            ),
            (
                "channel source reuse",
                "let c: Channel<Box> = Channel::new(); let b = new Box(0); c.send(b); b.set(1);",
                "",
                true,
            ),
            (
                "channel owned",
                "let c: Channel<Box> = Channel::new(); let b = new Box(0); c.send(b);",
                "",
                false,
            ),
            (
                "channel alias",
                "let c: Channel<Box> = Channel::new(); let b = new Box(0); let a = b; c.send(a); b.set(1);",
                "",
                true,
            ),
            (
                "double transfer",
                "let b = new Box(0); let m = Mutex::new(b); let n = Mutex::new(b);",
                "",
                true,
            ),
            (
                "borrowed parameter",
                "",
                "fn wrap(b: Box) -> Mutex<Box> { return Mutex::new(b); }",
                true,
            ),
            (
                "borrowed channel",
                "",
                "fn put(c: Channel<Box>, b: Box) { c.send(b); }",
                true,
            ),
            (
                "scalar copies",
                "let b = 1; let m = Mutex::new(b); let n = Mutex::new(b); println(b);",
                "",
                false,
            ),
            (
                "string copies",
                "let b = \"x\"; let m = Mutex::new(b); println(b);",
                "",
                false,
            ),
            (
                "lock scalar extraction",
                "let m = Mutex::new(1); let mut x = 0; lock m as b { x = b; } println(x);",
                "",
                false,
            ),
            (
                "lock escape",
                "let m = Mutex::new(new Box(0)); let mut x = new Box(1); lock m as b { x = b; } x.set(2);",
                "",
                true,
            ),
            (
                "lock return",
                "",
                "async fn bad(m: Mutex<Box>) -> Box { lock m as b { return b; } }",
                true,
            ),
            (
                "lock alias escape",
                "let m = Mutex::new(new Box(0)); let mut x = new Box(1); lock m as b { let a = b; x = a; }",
                "",
                true,
            ),
            (
                "lock field mutation",
                "let m = Mutex::new(new Box(0)); lock m as b { b.n = 2; println(b.n); }",
                "",
                false,
            ),
            (
                "lock call escape",
                "let m = Mutex::new(new Box(0)); lock m as b { keep(b); }",
                "fn keep(b: Box) {}",
                true,
            ),
            (
                "outer loop move",
                "let b = new Box(0); for i in 0..2 { let m = Mutex::new(b); }",
                "",
                true,
            ),
            (
                "fresh loop move",
                "for i in 0..2 { let b = new Box(0); let m = Mutex::new(b); }",
                "",
                false,
            ),
            (
                "branch reuse",
                "let b = new Box(0); if true { let m = Mutex::new(b); } b.set(1);",
                "",
                true,
            ),
            (
                "nested array alias",
                "let b = new Box(0); let a = [b]; let m = Mutex::new(a); b.set(1);",
                "",
                true,
            ),
            (
                "escaped local",
                "let b = new Box(0); keep(b); let m = Mutex::new(b);",
                "fn keep(b: Box) {}",
                true,
            ),
            (
                "shadowed local",
                "let b = new Box(0); let m = Mutex::new(b); if true { let b = new Box(2); b.n = 3; }",
                "",
                false,
            ),
        ];
        for (name, body, extra, reject) in cases {
            let errors = check(body, extra);
            if reject {
                assert!(
                    errors.iter().any(|d| d.code == ErrorCode::E2408),
                    "{name}: {errors:?}"
                );
                assert!(
                    errors.iter().all(|d| d.code == ErrorCode::E2408),
                    "{name}: {errors:?}"
                );
            } else {
                assert!(errors.is_empty(), "{name}: {errors:?}");
            }
        }
    }
    #[test]
    fn ownership_transfer_adverse_paths() {
        for (name, body, extra, reject) in [
            (
                "setter under lock",
                "let m = Mutex::new(new Box(0)); lock m as b { b.set(1); }",
                "",
                false,
            ),
            (
                "setter before transfer",
                "let b = new Box(0); b.set(1); let m = Mutex::new(b);",
                "",
                false,
            ),
            (
                "explicit isolated constructor",
                "let c = new C(0); let m = Mutex::new(c); lock m as c { c.n = 2; }",
                "class C { pub n: i64; pub init(self, n: i64) { self.n = n; } }",
                false,
            ),
            (
                "lock aggregate return",
                "",
                "async fn bad(m: Mutex<Box>) -> Array<Box> { lock m as b { return [b]; } }",
                true,
            ),
            (
                "lock iterator escape",
                "let m = Mutex::new([new Box(0)]); let mut x = new Box(1); lock m as bs { for b in bs { x = b; } }",
                "",
                true,
            ),
            (
                "lock closure",
                "let m = Mutex::new(new Box(0)); lock m as b { let f: fn() -> i64 = || b.n; }",
                "",
                true,
            ),
            (
                "captured source",
                "let b = new Box(0); let f: fn() -> i64 = || b.n; let m = Mutex::new(b);",
                "",
                true,
            ),
            (
                "deferred source",
                "let b = new Box(0); defer b.set(2); let m = Mutex::new(b);",
                "",
                true,
            ),
            (
                "transfer in lambda",
                "let f: fn(Box) -> Mutex<Box> = |b: Box| Mutex::new(b);",
                "",
                true,
            ),
            (
                "blocking reuse",
                "let b = new Box(0); let m = BlockingCell::new(b); b.set(1);",
                "",
                true,
            ),
            (
                "blocking extraction",
                "let m = BlockingCell::new(new Box(0)); let b = m.get(); b.set(1);",
                "",
                true,
            ),
            (
                "blocking replace",
                "let m = BlockingCell::new(new Box(0)); let b = new Box(1); m.set(b); b.set(2);",
                "",
                true,
            ),
            (
                "blocking scalar",
                "let m = BlockingCell::new(0); m.set(2); println(m.get());",
                "",
                false,
            ),
            (
                "receive owned",
                "let c: Channel<Box> = Channel::new(); c.send(new Box(0)); let b = c.recv(); let m = Mutex::new(b);",
                "",
                false,
            ),
            (
                "select reuse",
                "let c: Channel<Box> = Channel::new(); let b = new Box(0); select { c.send(b) => { b.set(1); } }",
                "",
                true,
            ),
            (
                "borrowed factory result",
                "let b = make(); let m = Mutex::new(b);",
                "fn make() -> Box { return new Box(0); }",
                true,
            ),
        ] {
            let errors = check(body, extra);
            if reject {
                assert!(
                    errors.iter().any(|d| d.code == ErrorCode::E2408),
                    "{name}: {errors:?}"
                );
            } else {
                assert!(errors.is_empty(), "{name}: {errors:?}");
            }
            assert!(
                errors.iter().all(|d| d.code == ErrorCode::E2408),
                "{name}: {errors:?}"
            );
        }
    }

    #[test]
    fn ownership_transfer_pattern_and_operand_order() {
        for (body, extra) in [
            (
                "let b = new C(0); b.touch(Mutex::new(b));",
                "class C { pub n: i64; pub fn touch(self, m: Mutex<C>) { self.n = 1; } }",
            ),
            (
                "let m = Mutex::new(Option::Some(new Box(0))); let mut out = new Box(1); lock m as opt { match opt { Option::Some(b) => { out = b; }, Option::None => {} } }",
                "",
            ),
            (
                "let b = new Box(0); let m = Mutex::new(Option::Some(b)); b.set(1);",
                "",
            ),
        ] {
            let extra = format!("enum Option<T> {{ Some(T), None }} {extra}");
            let errors = check(body, &extra);
            assert!(
                errors.iter().any(|d| d.code == ErrorCode::E2408),
                "{body}: {errors:?}"
            );
            assert!(
                errors.iter().all(|d| d.code == ErrorCode::E2408),
                "{body}: {errors:?}"
            );
        }
    }

    #[test]
    fn ownership_transfer_operation_counts() {
        for size in [16, 64, 256] {
            for shape in ["chain", "fanout", "independent"] {
                let mut body = String::from("let b = new Box(0);");
                for i in 0..size {
                    match shape {
                        "chain" => body.push_str(&format!(
                            "let a{i} = {};",
                            if i == 0 {
                                "b".into()
                            } else {
                                format!("a{}", i - 1)
                            }
                        )),
                        "fanout" => body.push_str(&format!("let a{i} = b;")),
                        _ => body.push_str(&format!(
                            "let b{i} = new Box(0); let m{i} = Mutex::new(b{i});"
                        )),
                    }
                }
                body.push_str("let m = Mutex::new(b);");
                assert!(check(&body, "").is_empty());
                let (events, nodes, steps) = COUNTS.with(|counts| counts.get());
                eprintln!(
                    "ownership {shape} n={size}: events={events} nodes={nodes} root_steps={steps}"
                );
                assert!(events <= 24 * size + 32, "{events}");
                assert!(nodes <= 5 * size + 8, "{nodes}");
                assert!(steps <= 12 * size + 16, "{steps}");
            }
        }
    }
    #[test]
    fn ownership_transfer_select_binding_identity_and_counts() {
        for size in [16, 64, 256] {
            let mut body = String::from("let c: Channel<Box> = Channel::new();");
            for _ in 0..size {
                body.push_str("select { let b = c.recv() => { let m = Mutex::new(b); } }");
            }
            assert!(check(&body, "").is_empty());
            let (events, nodes, steps) = COUNTS.with(|counts| counts.get());
            eprintln!(
                "ownership select receives n={size}: events={events} nodes={nodes} root_steps={steps}"
            );
            assert!(events <= 40 * size + 40, "{events}");
            assert!(nodes <= 5 * size + 8, "{nodes}");
            assert!(steps <= 6 * size + 16, "{steps}");
        }
    }
    #[test]
    fn ownership_transfer_callback_escape_counts() {
        for size in [16, 64, 256] {
            let mut body =
                String::from("let m = Mutex::new(Option::Some(new Box(0))); lock m as value {");
            for index in 0..size {
                body.push_str(&format!("let ignored{index} = value.map(keep);"));
            }
            body.push('}');
            let errors = check(
                &body,
                "enum Option<T> { Some(T), None } fn keep(b: Box) -> i64 { return 0; }",
            );
            assert_eq!(errors.len(), size);
            assert!(errors.iter().all(|d| d.code == ErrorCode::E2408));
            let (events, nodes, steps) = COUNTS.with(|counts| counts.get());
            eprintln!(
                "ownership callbacks n={size}: events={events} nodes={nodes} root_steps={steps}"
            );
            assert!(events <= 20 * size + 40, "{events}");
            assert!(nodes <= 3 * size + 8, "{nodes}");
            assert!(steps <= 6 * size + 16, "{steps}");
        }
    }
}
