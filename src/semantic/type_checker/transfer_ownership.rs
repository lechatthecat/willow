//! Conservative, body-local ownership at synchronization boundaries.
//!
//! A union/find graph connects aliases and containing values. Each syntax node
//! contributes a bounded number of edges; facts are reduced once per component.
//! Straight-line local assignments version the binding without merging old and
//! new values. Conditional assignments and mutable captures still join identities.
use crate::id_collections::{IdMap, IdSet};
use std::collections::{HashMap, HashSet};

use crate::diagnostics::{Diagnostic, ErrorCode, Label, Severity, Span};
use crate::parser::ast::*;
use crate::parser::iter::{AstEvent, AstWalk};
use crate::semantic::builtin_types::{self, BuiltinTypeId as B};

use super::{Intrinsic, TypeChecker};
use crate::compiler_db::effects::{ConditionalOwnership, LoanRetention, TaskMethodCall};
use crate::semantic::ids::FunctionId;

/// Semantic identity for ownership findings, independent of diagnostic prose.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum OwnershipReason {
    ReturnBorrowed,
    ReturnEscaped,
    TransferBorrowed,
    TransferEscaped,
    TransferLoop,
    TransferRepeated,
    LoanConditionalJoin,
    LoanUnjoined,
    AccessTransferred,
    TransferBorrowedByCall,
    UseTransferred,
    ProtectedUse,
    ProtectedStore,
    ProtectedEscape,
    LoanUnknownCallee,
    LoanDefer,
    LoanUnknownIdentity,
    LoanTransferred,
    LoanProtected,
    LoanBorrowed,
    LoanEscaped,
    LoanLoop,
    LoanUnsupported,
    LoanOutstanding,
}

impl OwnershipReason {
    fn message(self) -> &'static str {
        match self {
            Self::ReturnBorrowed => "`@sending` function cannot return a borrowed non-Sync value",
            Self::ReturnEscaped => {
                "`@sending` function cannot return a non-Sync value whose alias may have escaped"
            }
            Self::TransferBorrowed => "cannot transfer a borrowed non-Sync value",
            Self::TransferEscaped => {
                "cannot transfer a non-Sync value whose alias may have escaped"
            }
            Self::TransferLoop => "cannot transfer an outer non-Sync value in a repeated loop",
            Self::TransferRepeated => "non-Sync value is transferred more than once",
            Self::LoanConditionalJoin => {
                "non-Sync value stays lent: its task is not joined unconditionally in the block that lent it"
            }
            Self::LoanUnjoined => "non-Sync value is unavailable until its task has been joined",
            Self::AccessTransferred => {
                "cannot access or lend a non-Sync value after permanent transfer"
            }
            Self::TransferBorrowedByCall => {
                "cannot transfer a non-Sync value that the same call also borrows"
            }
            Self::UseTransferred => "use of a non-Sync value after ownership transfer",
            Self::ProtectedUse => "protected non-Sync value escapes its lock scope",
            Self::ProtectedStore => "protected non-Sync value is stored outside its lock scope",
            Self::ProtectedEscape => "protected non-Sync value may escape through this operation",
            Self::LoanUnknownCallee => "non-Sync task loans require a statically known callee",
            Self::LoanDefer => "non-Sync task loans cannot start inside `defer`",
            Self::LoanUnknownIdentity => "cannot establish the task loan identity",
            Self::LoanTransferred => "cannot lend a non-Sync value after permanent transfer",
            Self::LoanProtected => "cannot lend a protected non-Sync value to a task",
            Self::LoanBorrowed => "cannot lend a borrowed non-Sync value to a task",
            Self::LoanEscaped => "cannot lend a non-Sync value whose alias may have escaped",
            Self::LoanLoop => "cannot lend a non-Sync value created outside this loop iteration",
            Self::LoanUnsupported => "cannot lend this non-Sync type to a task",
            Self::LoanOutstanding => "non-Sync value already has an outstanding task loan",
        }
    }

    fn is_protected_escape(self) -> bool {
        matches!(
            self,
            Self::ProtectedUse | Self::ProtectedStore | Self::ProtectedEscape
        )
    }
}

#[derive(Default)]
struct Graph {
    parents: Vec<usize>,
    scope_identity: Vec<ScopeIdentity>,
    /// Scope nodes carry identity only: TaskScope itself is Sync. This is an
    /// expression property, not a component flag, so containers keep ownership.
    scope_value: Vec<bool>,
    ranks: Vec<u8>,
    borrowed: Vec<bool>,
    /// A reference call replaced this value without a checked points-to identity.
    reference_unknown: Vec<bool>,
    escaped: Vec<bool>,
    unconditional_escaped: Vec<bool>,
    origins: Vec<usize>,
    loan_unsupported: Vec<bool>,
    loan_payload: Vec<bool>,
    loan_borrowed: Vec<bool>,
    external: Vec<bool>,
    locks: Vec<Option<(usize, usize)>>,
    values: IdMap<ExprId, usize>,
    names: HashMap<String, Vec<usize>>,
    scopes: Vec<Vec<String>>,
    uses: Vec<(usize, usize, Span)>,
    transfers: Vec<(usize, usize, usize, Span)>,
    /// `(value, tick, span, callee)`: `callee` is the statically known
    /// function the value was passed to, which retains it only if that
    /// function retains its arguments.
    escapes: Vec<(usize, usize, Span, Option<FunctionId>)>,
    declarations: HashMap<usize, usize>,
    stores: Vec<(usize, usize, Span)>,
    ticks: usize,
    #[cfg(test)]
    root_steps: usize,
    loop_id: usize,
    loop_stack: Vec<usize>,
    lock_ends: HashMap<usize, usize>,
}

#[derive(Clone, Copy, Default)]
enum ScopeIdentity {
    #[default]
    Unknown,
    Local(usize),
    Ambiguous,
}

struct LoanScope {
    value: usize,
    parent: Option<usize>,
    region: Option<usize>,
    start: usize,
    close: usize,
    finishes: Vec<usize>,
    members: Vec<(usize, usize, Option<usize>)>,
}

/// Per-body state shared by the iterative ownership walk and final reduction.
#[derive(Default)]
struct OwnershipState {
    graph: Graph,
    pending_bindings: HashMap<usize, ExprId>,
    /// Captured mutable slots cannot be replaced by a new local value version.
    captured_bindings: HashSet<usize>,
    /// Possible sources of object-slot replacement values, retained for escape checks.
    reference_inputs: Vec<usize>,
    /// Per-body checked containment proof, shared by all allocations of a type.
    constructor_contents: HashMap<String, bool>,
    lock_bindings: HashMap<usize, usize>,
    sync: super::send_sync::MarkerCache,
    select_sends: IdSet<ExprId>,
    select_receives: HashSet<usize>,
    deferred: i32,
    conditional: usize,
    loans: Vec<Loan>,
    loan_exprs: HashMap<Span, ExprId>,
    /// Whether a method is open, per receiver class and name.
    task_methods: HashMap<(String, String), bool>,
    /// `(task, tick, region)` for each join of a tracked task.
    waits: Vec<(usize, usize, Option<usize>)>,
    task_scopes: Vec<LoanScope>,
    /// Open blocks as `(region id, conditional depth at entry)`. Code runs
    /// straight through a block unless it leaves it entirely, so a join
    /// unconditional in the same block instance ends a loan started there.
    regions: Vec<(usize, usize)>,
    loan_errors: Vec<(Span, OwnershipReason)>,
    /// One source location per boundary and one causal edge per reported use.
    /// Index once; never search all loans/transfers while formatting an error.
    boundary_spans: HashMap<(usize, usize), Span>,
    witnesses: HashMap<Span, Span>,
    /// This body is a `@sending fn`: each returned value must be fresh.
    sending_return: bool,
    sending_returns: Vec<(usize, Span)>,
    // Conditional ownership facts share a target set per alias component.
    // Diagnostics are replayed only after transitive retention is solved.
    conditional_roots: HashMap<usize, Vec<FunctionId>>,
    conditional_sites: HashMap<(Span, OwnershipReason), EscapeCondition>,
    pending_escapes: Vec<ConditionalOwnership>,
    pending_index: HashMap<EscapeCondition, usize>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum EscapeCondition {
    Component(usize),
    Call(FunctionId),
}

/// A task loan: `value` is unavailable from `start` until `task` is joined.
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
    fn expose_reference_inputs(&mut self) {
        // Capturing an uncertain replacement can retain any input of a reference
        // call. Collapse that uncertainty once per body; never rescan every
        // input for every capture. Earlier copied values without such an escape
        // keep their distinct components.
        let replacement_escaped = (0..self.graph.parents.len()).any(|id| {
            self.graph.parents[id] == id
                && self.graph.reference_unknown[id]
                && self.graph.unconditional_escaped[id]
        });
        if replacement_escaped {
            for id in std::mem::take(&mut self.reference_inputs) {
                let root = self.graph.root(id);
                self.graph.escaped[root] = true;
                self.graph.unconditional_escaped[root] = true;
            }
        }
    }

    fn assign(&mut self, assign: &AssignStmt) {
        let target = self.graph.lookup(&assign.name);
        let declaration = self.graph.declarations.get(&target).copied().unwrap_or(0);
        if let Some(value) = self.graph.values.get(&assign.value.id()).copied() {
            // Keep the original binding's scope for lock-escape checks, even
            // though subsequent uses select a different owned value.
            self.graph
                .stores
                .push((value, declaration, assign.value.span()));
            if self.conditional == 0
                && self.deferred == 0
                && !self.graph.external[target]
                && !self.captured_bindings.contains(&target)
                && !self.graph.scope_value[target]
                && !self.graph.scope_value[value]
            {
                *self
                    .graph
                    .names
                    .get_mut(&assign.name)
                    .unwrap()
                    .last_mut()
                    .unwrap() = value;
                self.graph.declarations.insert(value, declaration);
                return;
            }
        }
        self.graph.alias(Some(target), &assign.value);
    }
    fn local_scope(&mut self, expr: &Expr) -> Option<usize> {
        let value = *self.graph.values.get(&expr.id())?;
        let root = self.graph.root(value);
        match self.graph.scope_identity[root] {
            ScopeIdentity::Local(scope)
                if !self.graph.borrowed[root] && !self.graph.escaped[root] =>
            {
                Some(scope)
            }
            _ => None,
        }
    }

    fn create_scope(&mut self, value: usize, parent: Option<usize>) {
        let scope = self.task_scopes.len();
        self.graph.scope_identity[value] = ScopeIdentity::Local(scope);
        self.task_scopes.push(LoanScope {
            value,
            parent,
            region: self.region(),
            start: self.graph.ticks,
            close: usize::MAX,
            finishes: Vec::new(),
            members: Vec::new(),
        });
    }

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
        self.scope_identity.push(ScopeIdentity::Unknown);
        self.scope_value.push(false);
        self.borrowed.push(borrowed);
        self.reference_unknown.push(false);
        self.escaped.push(false);
        self.unconditional_escaped.push(false);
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
        self.scope_identity[a] = match (self.scope_identity[a], self.scope_identity[b]) {
            (ScopeIdentity::Unknown, other) | (other, ScopeIdentity::Unknown) => other,
            (ScopeIdentity::Local(a), ScopeIdentity::Local(b)) if a == b => ScopeIdentity::Local(a),
            _ => ScopeIdentity::Ambiguous,
        };
        self.borrowed[a] |= self.borrowed[b];
        self.reference_unknown[a] |= self.reference_unknown[b];
        self.escaped[a] |= self.escaped[b];
        self.unconditional_escaped[a] |= self.unconditional_escaped[b];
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
            if self.scope_value[a] != self.scope_value[b] {
                if self.scope_value[b] {
                    self.escape(value);
                }
                return;
            }
            self.join(a, b);
        }
    }

    fn use_value(&mut self, value: &Expr) {
        if let Some(id) = self.values.get(&value.id()).copied()
            && !self.scope_value[id]
        {
            self.uses.push((id, self.ticks, value.span()));
        }
    }

    fn escape(&mut self, value: &Expr) {
        self.escape_via(value, None);
    }

    /// An escape into a call: `callee` is its statically known target.
    fn escape_via(&mut self, value: &Expr, callee: Option<FunctionId>) {
        if let Some(id) = self.values.get(&value.id()).copied() {
            let root = self.root(id);
            self.escaped[root] = true;
            self.unconditional_escaped[root] |= callee.is_none();
            self.escapes.push((id, self.ticks, value.span(), callee));
        }
    }

    fn transfer(&mut self, value: &Expr) {
        if let Some(id) = self.values.get(&value.id()).copied() {
            if self.scope_value[id] {
                self.escape(value);
                return;
            }
            self.transfers
                .push((id, self.ticks, self.loop_id, value.span()));
        }
    }
}

#[cfg(test)]
thread_local! {
    static CONSTRUCTOR_FIELDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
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
                AstEvent::ExitStmt(Stmt::Assign(assign)) => state.assign(assign),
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
                                state.graph.escapes.push((id, tick, value.span(), None));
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
            if state.graph.scope_value[id] {
                continue;
            }
            let root = state.graph.root(id);
            let reason = if state.graph.locks[root].is_some() {
                // Reported as a protected-value escape.
                continue;
            } else if state.graph.borrowed[root] {
                OwnershipReason::ReturnBorrowed
            } else if state.graph.escaped[root] {
                OwnershipReason::ReturnEscaped
            } else {
                continue;
            };
            if !state.graph.borrowed[root] && !state.graph.unconditional_escaped[root] {
                state
                    .conditional_sites
                    .insert((span, reason), EscapeCondition::Component(root));
            }
            self.push_ownership_diagnostic(state, span, reason,
                Diagnostic::new(Severity::Error, ErrorCode::E2408, reason.message())
                    .with_label(Label::primary(span, "the caller cannot own this value exclusively"))
                    .with_note("parameters, fields, globals and results of calls to functions without `@sending` are borrowed")
                    .with_help("return a fresh local value (a literal, `new`, or a `@sending` call result) whose aliases are not stored, or declare the source parameter `@sending`"),
            );
        }
    }

    fn finish_transfer_ownership(&mut self, state: &mut OwnershipState) {
        state.expose_reference_inputs();
        // Reduce permanent transfers first: a payload can be read as an early
        // argument, then moved by a later argument before its task is scheduled.
        // Reuse this component index for both loan starts and later value uses.
        let mut diagnostics = Vec::new();
        let mut lock_escapes = LockEscapes::default();
        let mut moved = HashMap::new();
        let mut seen_targets = HashSet::new();
        for index in 0..state.graph.escapes.len() {
            let (id, _, _, callee) = state.graph.escapes[index];
            let root = state.graph.root(id);
            if !state.graph.unconditional_escaped[root]
                && let Some(callee) = callee
                && seen_targets.insert((root, callee))
            {
                state
                    .conditional_roots
                    .entry(root)
                    .or_default()
                    .push(callee);
            }
        }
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
        let mut retention = LoanRetention::default();
        for (id, tick, loop_id, span) in std::mem::take(&mut state.graph.transfers) {
            let root = state.graph.root(id);
            if state.graph.loan_borrowed[root] {
                retention.retain_at(span);
            }
            let reason = if state.graph.borrowed[root] {
                Some(OwnershipReason::TransferBorrowed)
            } else if state.graph.unconditional_escaped[root] {
                Some(OwnershipReason::TransferEscaped)
            } else if state.graph.origins[root] != loop_id {
                Some(OwnershipReason::TransferLoop)
            } else if let Some(tick) = moved.get(&root) {
                state
                    .witnesses
                    .insert(span, state.boundary_spans[&(root, *tick)]);
                Some(OwnershipReason::TransferRepeated)
            } else if state.graph.escaped[root] {
                let reason = OwnershipReason::TransferEscaped;
                state
                    .conditional_sites
                    .insert((span, reason), EscapeCondition::Component(root));
                Some(reason)
            } else {
                None
            };
            if let Some(reason) = reason {
                diagnostics.push((span, reason));
            }
            moved.entry(root).or_insert(tick);
        }
        let intervals = loan_intervals(state, &moved);
        // Unknown replacements may point into any outstanding ownership region.
        // Build one indexed timeline, rather than compare every use with every loan.
        let uncertain_boundaries = reference_boundary_intervals(state, &intervals, &moved);
        let mut uncertain_position = 0;
        let mut positions = HashMap::<usize, usize>::new();
        for (id, tick, span) in std::mem::take(&mut state.graph.uses) {
            let root = state.graph.root(id);
            if state.graph.reference_unknown[root] {
                while uncertain_position < uncertain_boundaries.len()
                    && uncertain_boundaries[uncertain_position].0 < tick
                {
                    uncertain_position += 1;
                }
                if let Some(&(_, end, witness)) = uncertain_position
                    .checked_sub(1)
                    .and_then(|index| uncertain_boundaries.get(index))
                    && tick < end
                {
                    state.witnesses.entry(span).or_insert(witness);
                    state
                        .loan_errors
                        .push((span, OwnershipReason::LoanUnknownIdentity));
                }
            }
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
                            OwnershipReason::LoanConditionalJoin
                        } else {
                            OwnershipReason::LoanUnjoined
                        },
                    ));
                }
            }
            if let Some(moved) = moved.get(&root).filter(|moved| {
                tick > **moved
                    || (tick == **moved && span != state.boundary_spans[&(root, **moved)])
            }) {
                state
                    .witnesses
                    .entry(span)
                    .or_insert(state.boundary_spans[&(root, *moved)]);
                if intervals.contains_key(&root) {
                    state
                        .loan_errors
                        .push((span, OwnershipReason::AccessTransferred));
                }
                diagnostics.push((
                    span,
                    if tick == *moved {
                        OwnershipReason::TransferBorrowedByCall
                    } else {
                        OwnershipReason::UseTransferred
                    },
                ));
            }
            if let Some((_, end_key)) = state.graph.locks[root]
                && tick > state.graph.lock_ends[&end_key]
            {
                lock_escapes.add(root, span, false, OwnershipReason::ProtectedUse);
            }
        }
        for (id, declared, span) in std::mem::take(&mut state.graph.stores) {
            if state.graph.scope_value[id] {
                continue;
            }
            let root = state.graph.root(id);
            if state.graph.locks[root].is_some_and(|(start, _)| declared < start) {
                lock_escapes.add(root, span, true, OwnershipReason::ProtectedStore);
            }
        }
        self.report_sending_returns(state);
        for (id, tick, span, callee) in std::mem::take(&mut state.graph.escapes) {
            if state.graph.scope_value[id] {
                continue;
            }
            let root = state.graph.root(id);
            if state.graph.loan_borrowed[root] {
                match callee {
                    Some(callee) => retention.via(callee, span),
                    None => retention.retain_at(span),
                }
            }
            if let Some((start, end_key)) = state.graph.locks[root] {
                // An escape inside the lock lets the value out; one after it
                // uses a value that already left.
                let inside = start <= tick && tick <= state.graph.lock_ends[&end_key];
                let reason = OwnershipReason::ProtectedEscape;
                if let Some(callee) = callee {
                    state
                        .conditional_sites
                        .insert((span, reason), EscapeCondition::Call(callee));
                }
                lock_escapes.add(root, span, inside, reason);
            }
        }
        self.report_loan_errors(state);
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
        self.report_transfer_errors(state, diagnostics, lock_escapes);
        retention.pending_escapes = std::mem::take(&mut state.pending_escapes);
        if let Some(callable) = self.local.current_effect_callable
            && (retention.span.is_some()
                || !retention.via.is_empty()
                || !retention.pending_escapes.is_empty())
        {
            retention.dedup();
            self.loan_retention.insert(callable, retention);
        }
    }

    fn report_loan_errors(&mut self, state: &mut OwnershipState) {
        // One primary diagnostic per lent value or use: the first reason wins.
        let mut lent = HashSet::new();
        let loan_errors = std::mem::take(&mut state.loan_errors);
        // A conditional escape cannot hide a definite overlapping loan or
        // transfer at the same source argument. Two linear scans preserve the
        // first primary within each category without sorting or copying targets.
        let deferred =
            |entry: &(Span, OwnershipReason)| state.conditional_sites.contains_key(entry);
        let ordered: Vec<_> = loan_errors
            .iter()
            .copied()
            .filter(|entry| !deferred(entry))
            .chain(loan_errors.iter().copied().filter(deferred))
            .collect();
        for (span, reason) in ordered {
            if !lent.insert(span) {
                continue;
            }
            if let Some(ty @ Type::Named(_)) = state
                .loan_exprs
                .get(&span)
                .and_then(|id| self.expr_types.get(id))
            {
                let diagnostic = self
                    .task_loan_failure(ty, span, reason.message())
                    .with_help(loan_help(reason));
                self.push_ownership_diagnostic(
                    state,
                    span,
                    reason,
                    with_boundary_witness(diagnostic, &state.witnesses),
                );
                continue;
            }
            self.push_ownership_diagnostic(state, span, reason, with_boundary_witness(Diagnostic::new(Severity::Error, ErrorCode::E2402, reason.message())
                .with_label(Label::primary(span, "exclusive task access cannot be established"))
                .with_note("this value is not `Sync`; sharing it with a spawned task requires proof of exclusive access")
                .with_help(loan_help(reason)), &state.witnesses));
        }
    }

    fn report_transfer_errors(
        &mut self,
        state: &mut OwnershipState,
        diagnostics: Vec<(Span, OwnershipReason)>,
        lock_escapes: LockEscapes,
    ) {
        let mut reported = HashSet::new();
        let mut emitted: Vec<_> = diagnostics
            .into_iter()
            .filter(|(span, _)| reported.insert(*span))
            .map(|(span, reason)| (span, reason, 0))
            .collect();
        emitted.extend(lock_escapes.primaries(&mut reported));
        emitted.sort_by_key(|(span, _, _)| (span.start, span.end));
        for (span, reason, dependent) in emitted {
            let help = if reason.is_protected_escape() {
                "keep protected references inside the lock, or copy Sync data out of it"
            } else {
                "transfer a fresh, unescaped local value and stop using its aliases; a call result is borrowed unless its function is declared `@sending`, or copy Sync data"
            };
            let mut diagnostic =
                Diagnostic::new(Severity::Error, ErrorCode::E2408, reason.message())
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
            self.push_ownership_diagnostic(
                state,
                span,
                reason,
                with_boundary_witness(diagnostic, &state.witnesses),
            );
        }
    }

    fn push_ownership_diagnostic(
        &mut self,
        state: &mut OwnershipState,
        span: Span,
        reason: OwnershipReason,
        diagnostic: Diagnostic,
    ) {
        let Some(condition) = state
            .conditional_sites
            .get(&(span, reason))
            .copied()
            .filter(|_| self.local.current_effect_callable.is_some())
        else {
            self.push(diagnostic);
            return;
        };
        let index = *state.pending_index.entry(condition).or_insert_with(|| {
            let callees = match condition {
                EscapeCondition::Component(root) => state
                    .conditional_roots
                    .remove(&root)
                    .expect("conditional component has retaining candidates"),
                EscapeCondition::Call(callee) => vec![callee],
            };
            let index = state.pending_escapes.len();
            state.pending_escapes.push(ConditionalOwnership {
                callees,
                diagnostics: Vec::new(),
            });
            index
        });
        state.pending_escapes[index].diagnostics.push(diagnostic);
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
        if builtin == Some(B::TaskScope)
            && call.method == "new"
            && call.args.is_empty()
            && call.spawn.is_none()
        {
            if let Some(result) = result {
                state.create_scope(result, None);
            }
            return;
        }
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
        let callee = self.known_callee(state, expr);
        for arg in &call.args {
            if self.local.sending_args.contains(&arg.expr.id()) {
                continue;
            }
            if sending {
                state.graph.escape_via(&arg.expr, callee);
            } else if transfers {
                state.graph.transfer(&arg.expr);
            } else {
                state.graph.alias(result, &arg.expr);
                if !aggregate {
                    state.graph.escape_via(&arg.expr, callee);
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
        expr: &Expr,
        call: &MethodCallExpr,
        result: Option<usize>,
    ) {
        state.graph.use_value(&call.object);
        let id = self.builtin_calls.candidate(&call.id).copied();
        if matches!(
            id,
            Some(
                Intrinsic::ScopeAdd
                    | Intrinsic::ScopeChild
                    | Intrinsic::ScopeFinish
                    | Intrinsic::ScopeCancel
                    | Intrinsic::ScopeIsCancelled
            )
        ) && call.spawn.is_none()
            && let Some(scope) = state.local_scope(&call.object)
        {
            match id {
                Some(Intrinsic::ScopeAdd) => {
                    if let Some(arg) = call.args.first() {
                        state.graph.alias(result, &arg.expr);
                        if let Some(task) = state.graph.values.get(&arg.expr.id()).copied() {
                            let region = state.region();
                            state.task_scopes[scope].members.push((
                                task,
                                state.graph.ticks,
                                region,
                            ));
                        }
                    }
                }
                Some(Intrinsic::ScopeChild) => {
                    if let Some(result) = result {
                        state.create_scope(result, Some(scope));
                    }
                }
                Some(Intrinsic::ScopeFinish) => {
                    state.task_scopes[scope].close =
                        state.task_scopes[scope].close.min(state.graph.ticks);
                    if let Some(result) = result {
                        state.task_scopes[scope].finishes.push(result);
                    }
                }
                // Cancellation is a request, not completion evidence.
                Some(Intrinsic::ScopeCancel | Intrinsic::ScopeIsCancelled) => {}
                _ => unreachable!(),
            }
            return;
        }
        if call.spawn.is_none()
            && matches!(id, Some(Intrinsic::TaskJoin | Intrinsic::TaskJoinResult))
        {
            // Joining waits for the task: it ends the task's loans. The
            // result is the task's own, not an alias of the handle.
            if let Some(task) = state.graph.values.get(&call.object.id()).copied() {
                let region = state.region().filter(|_| state.deferred == 0);
                state.waits.push((task, state.graph.ticks, region));
            }
            if let Some(id) = result {
                let root = state.graph.root(id);
                state.graph.borrowed[root] = true;
            }
            return;
        }
        let builtin = self
            .expr_types
            .get(&call.object.id())
            .and_then(builtin_types::resolve)
            .map(|b| b.id);
        let send = matches!(
            id,
            Some(Intrinsic::ChannelSend | Intrinsic::CellSet | Intrinsic::RwCellWrite)
        );
        // A spawned read's outer Task is not the protected payload. Inspect
        // the cell element itself, and never classify a write as extraction.
        if matches!(id, Some(Intrinsic::CellGet | Intrinsic::RwCellRead))
            && self
                .expr_types
                .get(&call.object.id())
                .and_then(builtin_types::resolve)
                .and_then(|cell| cell.args.first())
                .is_some_and(|item| !self.is_sync_cached(item, &mut state.sync))
        {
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
        let callee = self.known_callee(state, expr);
        if !send && !receive {
            state.graph.alias(result, &call.object);
            if !local_builtin && !self.isolated_method(call, &mut state.sync) {
                state.graph.escape_via(&call.object, callee);
            }
        }
        for arg in &call.args {
            if send {
                state.graph.transfer(&arg.expr);
            } else {
                state.graph.alias(result, &arg.expr);
                state.graph.escape_via(&arg.expr, callee);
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

    /// The single statically known target of a call, or `None` when it is
    /// dynamic: a callable value, an open method or an unresolved call.
    fn known_callee(&self, state: &mut OwnershipState, expr: &Expr) -> Option<FunctionId> {
        let [callee] = self.local.call_targets.get(&expr.id())?.as_slice() else {
            return None;
        };
        if let Expr::MethodCall(call) = expr
            && let Some(Type::Named(class)) = self.expr_types.get(&call.object.id())
        {
            let open = *state
                .task_methods
                .entry((class.clone(), call.method.as_str().to_owned()))
                .or_insert_with(|| {
                    self.lookup_method_in_hierarchy(class, &call.method)
                        .is_none_or(|(_, method)| method.is_open)
                });
            if open {
                return None;
            }
        }
        Some(*callee)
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
            && (!self.is_sync_cached(ty, &mut state.sync)
                || builtin_types::resolve(ty).is_some_and(|resolved| resolved.id == B::TaskScope))
        {
            let borrowed = match expr {
                Expr::StaticField(_) => true,
                // Prelude variant construction wraps its payload like
                // `Result::Ok(..)`; a `@sending` result is owned.
                Expr::Call(call) => {
                    !self.enum_variant_resolutions.contains_key(&call.id)
                        && !self.local.sending_results.contains(&call.id)
                }
                _ => false,
            };
            let id = state.graph.node(borrowed);
            state.graph.scope_value[id] =
                builtin_types::resolve(ty).is_some_and(|resolved| resolved.id == B::TaskScope);
            state.graph.loan_payload[id] = self.task_loan_type(ty, &mut state.sync);
            state.graph.loan_unsupported[id] = !state.graph.loan_payload[id];
            state.graph.values.insert(expr.id(), id);
        }
        if let Expr::Lambda(lambda) = expr {
            // Captures retain aliases even if the closure is never invoked.
            let result = state.graph.values.get(&expr.id()).copied();
            let stored = self.lambda_captures.get(&lambda.id);
            let projected = stored
                .is_none()
                .then(|| self.local.ownership_captures.get(&lambda.id))
                .flatten();
            let captures = stored
                .into_iter()
                .flatten()
                .map(|capture| (&capture.name, &capture.ty, capture.mutable))
                .chain(
                    projected
                        .into_iter()
                        .flatten()
                        .map(|(name, ty, mutable)| (name, ty, *mutable)),
                );
            for (name, ty, mutable) in captures {
                let id = state.graph.lookup(name);
                if mutable {
                    state.captured_bindings.insert(id);
                }
                let root = state.graph.root(id);
                let payload = self.task_loan_type(ty, &mut state.sync);
                state.graph.loan_payload[root] |= payload;
                state.graph.loan_borrowed[root] |= state.graph.external[id] && payload;
                let scope =
                    builtin_types::resolve(ty).is_some_and(|resolved| resolved.id == B::TaskScope);
                state.graph.scope_value[id] |= scope;
                if !scope && let Some(result) = result {
                    state.graph.join(result, id);
                }
                let root = state.graph.root(id);
                state.graph.escaped[root] = true;
                state.graph.unconditional_escaped[root] = true;
                let tick = state.graph.ticks;
                state.graph.escapes.push((id, tick, lambda.span, None));
            }
            return true;
        }
        false
    }

    fn transfer_constructor(
        &self,
        state: &mut OwnershipState,
        expr: &Expr,
        call: &NewExpr,
        result: Option<usize>,
    ) {
        let class = match self.expr_types.get(&expr.id()) {
            Some(Type::Named(class)) => class.as_str(),
            _ => call.class_name.as_str(),
        };
        let isolated = self.symbols.lookup_class(class).is_some_and(|class| {
            class
                .constructor
                .as_ref()
                .is_none_or(|ctor| ctor.isolated_body)
        });
        let disjoint_contents = *state
            .constructor_contents
            .entry(class.to_owned())
            .or_insert_with(|| {
                self.symbols.lookup_class(class).is_some_and(|class| {
                    class.base_class.is_none()
                        && class.fields.values().all(|field| {
                            #[cfg(test)]
                            CONSTRUCTOR_FIELDS.with(|n| n.set(n.get() + 1));
                            self.is_sync_cached(&field.ty, &mut state.sync)
                        })
                })
            });
        // Allocation itself is fresh. Resolve receiver/argument escapes using
        // the same transitive retention facts as ordinary calls. Unknown
        // targets remain unconditional escapes.
        let callee = self.known_callee(state, expr);
        if !isolated {
            state.graph.escape_via(expr, callee);
        }
        for arg in &call.args {
            // A class containing only Sync fields cannot contain a borrowed
            // non-Sync argument. Preserve argument uses and escape checks, but
            // do not fabricate containment between two such allocations.
            if !disjoint_contents {
                state.graph.alias(result, &arg.expr);
            }
            if !isolated {
                state.graph.escape_via(&arg.expr, callee);
            }
        }
    }

    /// Mutable object reference calls may replace a binding's pointee. Keep
    /// earlier evaluated value nodes intact; only later reads use an unknown
    /// replacement. Preserve possible protected-input provenance for stores.
    fn invalidate_reference_values(
        &self,
        state: &mut OwnershipState,
        args: &[CallArg],
        expr: &Expr,
    ) {
        let references: Vec<_> = args
            .iter()
            .filter(|arg| {
                self.reference_arg_modes
                    .get(&arg.expr.id())
                    .is_some_and(|mode| mode.mutable)
                    && self
                        .expr_types
                        .get(&arg.expr.id())
                        .is_some_and(|ty| !self.is_sync_cached(ty, &mut state.sync))
            })
            .collect();
        if references.is_empty() {
            return;
        }
        let mut locks: Option<(usize, usize)> = None;
        let mut borrowed_input = false;
        let mut inputs = Vec::new();
        let receiver = match expr {
            Expr::MethodCall(call) => Some(&call.object),
            _ => None,
        };
        for input in receiver.into_iter().chain(args.iter().map(|a| &a.expr)) {
            if let Some(id) = state.graph.values.get(&input.id()).copied() {
                inputs.push(id);
                let root = state.graph.root(id);
                borrowed_input |= state.graph.loan_borrowed[root];
                if let Some(lock) = state.graph.locks[root] {
                    locks = Some(locks.map_or(lock, |old| (old.0.max(lock.0), old.1.max(lock.1))));
                }
            }
        }
        let mut exposed_storage = false;
        for arg in references {
            if let Expr::Var(name, ..) = &arg.expr {
                let old = state.graph.lookup(name);
                let declaration = state.graph.declarations.get(&old).copied().unwrap_or(0);
                let replacement = state.graph.node(true);
                state.graph.reference_unknown[replacement] = true;
                state.graph.external[replacement] = state.graph.external[old];
                state.graph.loan_payload[replacement] = self
                    .expr_types
                    .get(&arg.expr.id())
                    .is_some_and(|ty| self.task_loan_type(ty, &mut state.sync));
                state.graph.loan_borrowed[replacement] = borrowed_input;
                state.graph.locks[replacement] = locks;
                state.graph.declarations.insert(replacement, declaration);
                state
                    .graph
                    .stores
                    .push((replacement, declaration, expr.span()));
                if state.captured_bindings.contains(&old) || state.graph.external[old] {
                    exposed_storage |= state.captured_bindings.contains(&old);
                    state.graph.join(old, replacement);
                    state.captured_bindings.insert(replacement);
                }
                *state.graph.names.get_mut(name).unwrap().last_mut().unwrap() = replacement;
            } else if let Some(value) = state.graph.values.get(&arg.expr.id()).copied() {
                // Projected storage is part of its owning object; mutation can
                // change that owner's reachable graph, unlike a copied value.
                exposed_storage = true;
                let root = state.graph.root(value);
                state.graph.borrowed[root] = true;
                state.graph.reference_unknown[root] = true;
                state.graph.loan_borrowed[root] |= borrowed_input;
                state.graph.locks[root] = locks;
            }
        }
        state.reference_inputs.extend(inputs);
        if exposed_storage {
            // Inputs may now be reachable through a mutable capture or an
            // object field. Scan once even for several exposed slots.
            for input in receiver.into_iter().chain(args.iter().map(|a| &a.expr)) {
                state.graph.escape(input);
            }
        }
    }

    fn exit_transfer_expr(&mut self, state: &mut OwnershipState, expr: &Expr) {
        let result = state.graph.values.get(&expr.id()).copied();
        let args = match expr {
            Expr::Call(call) => Some(&call.args),
            Expr::MethodCall(call) => Some(&call.args),
            Expr::StaticCall(call) => Some(&call.args),
            Expr::New(call) => Some(&call.args),
            _ => None,
        };
        for arg in args.into_iter().flatten() {
            // Operands stay in use until invocation, after every argument has
            // finished evaluating. A later argument cannot transfer an earlier
            // borrowed operand away before the callee receives it.
            state.graph.use_value(&arg.expr);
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
        if let Expr::MethodCall(call) = expr
            && self.local.task_loan_args.contains(&call.object.id())
            && state.graph.values.contains_key(&call.object.id())
        {
            loan_values.push(&call.object);
        }
        if !loan_values.is_empty() {
            // Only a spawned call lends: the callee must be statically known
            // so its argument retention can be checked once the unit's
            // bodies are all summarized.
            let callee = self.known_callee(state, expr);
            if callee.is_none() {
                state
                    .loan_errors
                    .push((expr.span(), OwnershipReason::LoanUnknownCallee));
            }
            for value in loan_values {
                state.loan_exprs.insert(value.span(), value.id());
                if let (Some(callee), Some(ty)) = (callee, self.expr_types.get(&value.id())) {
                    let site = TaskMethodCall {
                        callee,
                        span: value.span(),
                        diagnostic_index: self.errors.len(),
                        loan: Some(ty.clone()),
                    };
                    self.task_method_calls.push(site);
                }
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
                        state
                            .loan_errors
                            .push((value.span(), OwnershipReason::LoanDefer));
                    }
                } else {
                    state
                        .loan_errors
                        .push((value.span(), OwnershipReason::LoanUnknownIdentity));
                }
            }
            if let Some(task) = result {
                state.graph.borrowed[task] = false;
            }
            if let Some(args) = args {
                self.invalidate_reference_values(state, args, expr);
            }
            // The Task handle is not an alias of its captured payload.
            return;
        }
        match expr {
            Expr::Var(name, span, _) => {
                if let Some(result) = result {
                    let binding = state.graph.lookup(name);
                    state.graph.loan_borrowed[result] |=
                        state.graph.external[binding] && state.graph.loan_payload[result];
                    state.graph.join(result, binding);
                    if !state.graph.scope_value[result] {
                        state.graph.uses.push((result, state.graph.ticks, *span));
                    }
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
            Expr::New(c) => self.transfer_constructor(state, expr, c, result),
            Expr::StaticCall(call) => self.transfer_static_call(state, expr, call, result),
            Expr::MethodCall(call) => self.transfer_method_call(state, expr, call, result),
            Expr::Call(call)
                if call.spawn.is_none()
                    && self.builtin_calls.candidate(&call.id) == Some(&Intrinsic::TaskJoin) =>
            {
                // All arguments were evaluated in the parent before this wait.
                // A spawned join must instead retain its operands and cannot
                // discharge the parent's loans. Join results do not alias handles.
                let region = state.region().filter(|_| state.deferred == 0);
                for arg in &call.args {
                    if let Some(task) = state.graph.values.get(&arg.expr.id()).copied() {
                        state.waits.push((task, state.graph.ticks, region));
                    }
                }
                if let Some(id) = result {
                    let root = state.graph.root(id);
                    state.graph.borrowed[root] = true;
                }
            }
            Expr::Call(call) => {
                let variant = self.enum_variant_resolutions.contains_key(&call.id);
                let sending = self.local.sending_results.contains(&call.id);
                let callee = self.known_callee(state, expr);
                for arg in &call.args {
                    if self.local.sending_args.contains(&arg.expr.id()) {
                        continue;
                    }
                    if !variant {
                        state.graph.escape_via(&arg.expr, callee);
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
        if let Some(args) = args {
            self.invalidate_reference_values(state, args, expr);
        }
        if state.select_sends.contains(&expr.id()) {
            state.graph.transfer(expr);
        }
    }
}

/// Orders each lent value's loan intervals `(start, end, joined_elsewhere)`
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
    // block instance; any other path may skip the join.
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
    complete_scope_loans(state, &mut completed);
    let mut intervals: HashMap<usize, Vec<(usize, usize, bool)>> = HashMap::new();
    for loan in std::mem::take(&mut state.loans) {
        let (start, span) = (loan.start, loan.span);
        let value = state.graph.root(loan.value);
        let task = state.graph.root(loan.task);
        if moved.get(&value).is_some_and(|tick| *tick <= start) {
            state
                .loan_errors
                .push((span, OwnershipReason::LoanTransferred));
        }
        let end = loan
            .region
            .and_then(|region| completed.get(&(task, region)).copied())
            .filter(|end| *end > start && task_counts[&task] == 1)
            .unwrap_or(usize::MAX);
        let reason = if state.graph.locks[value].is_some() {
            Some(OwnershipReason::LoanProtected)
        } else if state.graph.borrowed[value] {
            Some(OwnershipReason::LoanBorrowed)
        } else if state.graph.unconditional_escaped[value] {
            Some(OwnershipReason::LoanEscaped)
        } else if state.graph.loan_unsupported[value] {
            Some(OwnershipReason::LoanUnsupported)
        } else if state.graph.origins[value] != loan.loop_id {
            // Each iteration would lend the same value again.
            Some(OwnershipReason::LoanLoop)
        } else if state.graph.escaped[value] {
            let reason = OwnershipReason::LoanEscaped;
            state
                .conditional_sites
                .insert((span, reason), EscapeCondition::Component(value));
            Some(reason)
        } else {
            None
        };
        if let Some(reason) = reason {
            state.loan_errors.push((span, reason));
        }
        // The task is joined, but on a path that may not follow the loan.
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
                .push((span, OwnershipReason::LoanOutstanding));
        }
        ranges.push((start, end, elsewhere));
    }
    intervals
}

/// A single ownership timeline for values whose pointee changed through a
/// reference call. Value snapshots with a known identity still use their own
/// component intervals, so already-evaluated operands remain independent.
fn reference_boundary_intervals(
    state: &OwnershipState,
    intervals: &HashMap<usize, Vec<(usize, usize, bool)>>,
    moved: &HashMap<usize, usize>,
) -> Vec<(usize, usize, Span)> {
    if !state.graph.reference_unknown.iter().any(|unknown| *unknown) {
        return Vec::new();
    }
    let mut ranges: Vec<_> = intervals
        .iter()
        .flat_map(|(root, ranges)| {
            ranges
                .iter()
                .map(|&(start, end, _)| (start, end, state.boundary_spans[&(*root, start)]))
        })
        .chain(
            moved
                .iter()
                .map(|(&root, &start)| (start, usize::MAX, state.boundary_spans[&(root, start)])),
        )
        .collect();
    ranges.sort_unstable_by_key(|&(start, end, span)| (start, end, span.start));
    // Prefix maxima keep a witness whose loan is actually live at the
    // queried tick. One witness for a merged union could name a loan that
    // already joined while another overlapping loan remains outstanding.
    let mut farthest = None;
    for (_, end, span) in &mut ranges {
        if let Some((previous_end, previous_span)) = farthest
            && previous_end > *end
        {
            *end = previous_end;
            *span = previous_span;
        } else {
            farthest = Some((*end, *span));
        }
    }
    ranges
}

/// Fold scope completion into the existing task completion index. Parent scopes
/// precede children, so each scope, finish handle and registration is visited
/// once. A local same-block proof is required; ambiguous/escaped scope identities
/// and registrations after the earliest close do not discharge any loan.
fn complete_scope_loans(
    state: &mut OwnershipState,
    completed: &mut HashMap<(usize, usize), usize>,
) {
    let mut resolved: Vec<(bool, usize, Option<usize>)> =
        Vec::with_capacity(state.task_scopes.len());
    for (index, scope) in state.task_scopes.iter().enumerate() {
        let root = state.graph.root(scope.value);
        let valid = matches!(state.graph.scope_identity[root], ScopeIdentity::Local(id) if id == index)
            && !state.graph.borrowed[root]
            && !state.graph.escaped[root]
            && scope.parent.is_none_or(|parent| resolved[parent].0);
        let mut close = scope.close;
        let mut joined = None;
        if valid && let Some(region) = scope.region {
            for &finish in &scope.finishes {
                let finish = state.graph.root(finish);
                if let Some(&tick) = completed.get(&(finish, region)) {
                    joined = Some(joined.map_or(tick, |old: usize| old.min(tick)));
                }
            }
            if let Some(parent) = scope.parent {
                let (parent_valid, parent_close, parent_joined) = resolved[parent];
                close = close.min(parent_close);
                if parent_valid
                    && scope.start < parent_close
                    && state.task_scopes[parent].region == scope.region
                    && let Some(tick) = parent_joined
                {
                    joined = Some(joined.map_or(tick, |old| old.min(tick)));
                }
            }
            if let Some(joined) = joined {
                for &(task, registered, member_region) in &scope.members {
                    let task = state.graph.root(task);
                    if registered < close
                        && registered < joined
                        && member_region == scope.region
                        && !state.graph.borrowed[task]
                        && !state.graph.escaped[task]
                    {
                        completed
                            .entry((task, region))
                            .and_modify(|tick| *tick = (*tick).min(joined))
                            .or_insert(joined);
                    }
                }
            }
        }
        resolved.push((valid, close, joined));
    }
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
fn loan_help(reason: OwnershipReason) -> &'static str {
    if matches!(reason, OwnershipReason::LoanBorrowed) {
        "parameters, fields, globals and results of calls to functions without `@sending` are borrowed; lend a local literal, a `new` value or a `@sending` call result instead, or use FrozenArray/FrozenMap for snapshots or Mutex<Array<T>>/Mutex<Map<K, V>> for shared mutation"
    } else if matches!(reason, OwnershipReason::LoanLoop) {
        "create the value inside the loop body so each iteration lends its own value, or share it through Mutex"
    } else if matches!(reason, OwnershipReason::LoanConditionalJoin) {
        "write the join in the same block as the call that lent the value, outside any branch, or stop using the value after the call"
    } else if matches!(reason, OwnershipReason::LoanDefer) {
        "start the task outside `defer`"
    } else if matches!(reason, OwnershipReason::LoanProtected) {
        "keep protected references inside the lock, or copy Sync data out of it"
    } else {
        "join the task before using the value or its aliases again; use FrozenArray/FrozenMap for snapshots or Mutex<Array<T>>/Mutex<Map<K, V>> for shared mutation"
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
    by_root: HashMap<usize, Vec<(Span, bool, OwnershipReason)>>,
}

impl LockEscapes {
    fn add(&mut self, root: usize, span: Span, cause: bool, reason: OwnershipReason) {
        let found = self.by_root.entry(root).or_insert_with(|| {
            self.order.push(root);
            Vec::new()
        });
        found.push((span, cause, reason));
    }

    /// `(span, reason, dependent uses)` per reported error, skipping spans in
    /// `reported`.
    fn primaries(mut self, reported: &mut HashSet<Span>) -> Vec<(Span, OwnershipReason, usize)> {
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
            "import std::collections::Array; class Box {{ pub n: i64; pub fn set(self, n: i64) {{ self.n = n; }} }} {extra} fn main() {{ {body} }}"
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
    fn structured_ownership_reasons_preserve_help_categories() {
        for (reason, help) in [
            (
                OwnershipReason::LoanBorrowed,
                "parameters, fields, globals and results of calls to functions without `@sending` are borrowed; lend a local literal, a `new` value or a `@sending` call result instead, or use FrozenArray/FrozenMap for snapshots or Mutex<Array<T>>/Mutex<Map<K, V>> for shared mutation",
            ),
            (
                OwnershipReason::LoanLoop,
                "create the value inside the loop body so each iteration lends its own value, or share it through Mutex",
            ),
            (
                OwnershipReason::LoanConditionalJoin,
                "write the join in the same block as the call that lent the value, outside any branch, or stop using the value after the call",
            ),
            (OwnershipReason::LoanDefer, "start the task outside `defer`"),
            (
                OwnershipReason::LoanProtected,
                "keep protected references inside the lock, or copy Sync data out of it",
            ),
        ] {
            assert_eq!(loan_help(reason), help);
        }
        for reason in [
            OwnershipReason::LoanUnjoined,
            OwnershipReason::AccessTransferred,
            OwnershipReason::LoanUnknownCallee,
            OwnershipReason::LoanUnknownIdentity,
            OwnershipReason::LoanTransferred,
            OwnershipReason::LoanEscaped,
            OwnershipReason::LoanUnsupported,
            OwnershipReason::LoanOutstanding,
        ] {
            assert_eq!(
                loan_help(reason),
                "join the task before using the value or its aliases again; use FrozenArray/FrozenMap for snapshots or Mutex<Array<T>>/Mutex<Map<K, V>> for shared mutation"
            );
        }
        for (reason, protected) in [
            (OwnershipReason::ProtectedUse, true),
            (OwnershipReason::ProtectedStore, true),
            (OwnershipReason::ProtectedEscape, true),
            (OwnershipReason::TransferBorrowed, false),
            (OwnershipReason::TransferEscaped, false),
        ] {
            assert_eq!(reason.is_protected_escape(), protected);
        }
    }

    #[test]
    fn task_loans_accept_owned_and_reject_alias_hazards() {
        let extra = "fn take(a: Array<i64>) { a[0] = 7; sleep(0); } fn pair(a: Array<i64>, b: Array<i64>) { a[0] = b[0]; } fn opaque(a: Array<i64>) { let retained = || a[0]; } class Holder { pub a: Array<i64>; }";
        for (name, body, bad) in [
            (
                "immediate",
                "let a = [1]; (spawn take(a)).join(); println(a[0]);",
                false,
            ),
            ("temporary", "(spawn take([1])).join();", false),
            (
                "multiple arguments",
                "let a = [1]; let b = [2]; pair(a, b); println(a[0]); println(b[0]);",
                false,
            ),
            (
                "same task aliases",
                "let a = [1]; pair(a, a); println(a[0]);",
                false,
            ),
            (
                "parallel",
                "let a = [1]; let b = [2]; let t = spawn take(a); let u = spawn take(b); t.join(); println(a[0]); u.join(); println(b[0]);",
                false,
            ),
            (
                "alias restored",
                "let a = [1]; let b = a; let t = spawn take(a); t.join(); println(b[0]);",
                false,
            ),
            (
                "task alias",
                "let a = [1]; let t = spawn take(a); let u = t; u.join(); println(a[0]);",
                false,
            ),
            (
                "repeat",
                "let a = [1]; (spawn take(a)).join(); (spawn take(a)).join(); println(a[0]);",
                false,
            ),
            (
                "detached move",
                "let a = [1]; let t = spawn take(a);",
                false,
            ),
            (
                "early read",
                "let a = [1]; let t = spawn take(a); println(a[0]); t.join();",
                true,
            ),
            (
                "early write",
                "let a = [1]; let t = spawn take(a); a[0] = 2; t.join();",
                true,
            ),
            (
                "early alias",
                "let a = [1]; let b = a; let t = spawn take(a); println(b[0]); t.join();",
                true,
            ),
            (
                "second task",
                "let a = [1]; let t = spawn take(a); let u = spawn take(a); t.join(); u.join();",
                true,
            ),
            (
                "wrong join",
                "let a = [1]; let b = [2]; let t = spawn take(a); let u = spawn take(b); u.join(); println(a[0]); t.join();",
                true,
            ),
            (
                "escaped before",
                "let a = [1]; opaque(a); (spawn take(a)).join();",
                true,
            ),
            (
                "opaque during",
                "let a = [1]; let t = spawn take(a); opaque(a); t.join();",
                true,
            ),
            (
                "mutex before",
                "let a = [1]; let m = Mutex::new(a); (spawn take(a)).join();",
                true,
            ),
            (
                "mutex during",
                "let a = [1]; let t = spawn take(a); let m = Mutex::new(a); t.join();",
                true,
            ),
            (
                "field",
                "let h = new Holder([1]); (spawn take(h.a)).join();",
                false,
            ),
            (
                "contained alias",
                "let a = [1]; let h = new Holder(a); (spawn take(a)).join();",
                false,
            ),
            (
                "conditional join",
                "let a = [1]; let t = spawn take(a); if true { t.join(); } println(a[0]);",
                true,
            ),
            (
                "conditional loan",
                "let a = [1]; if true { (spawn take(a)).join(); }",
                false,
            ),
            (
                "loop loan",
                "let a = [1]; while false { (spawn take(a)).join(); }",
                true,
            ),
            (
                "deferred alias",
                "let a = [1]; defer { println(a[0]); } let t = spawn take(a); t.join();",
                true,
            ),
            (
                "captured alias",
                "let a = [1]; let f: fn() -> i64 = || a[0]; (spawn take(a)).join();",
                true,
            ),
            (
                "task reassigned",
                "let a = [1]; let mut t = spawn take(a); t = spawn take([2]); t.join(); println(a[0]);",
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
            "let t = spawn take(a); t.join();",
            "let m = Mutex::new(a);",
            "let c: Channel<Array<i64>> = Channel::new(); c.send(a);",
            "let c = BlockingCell::new(a);",
            "opaque(a);",
            "let h = new Holder(a); opaque(h.a);",
            "let f: fn() -> i64 = || a[0];",
            "return a;",
        ] {
            let extra = format!(
                "class Holder {{ pub a: Array<i64>; }} fn opaque(a: Array<i64>) {{ let retained = || a[0]; }} fn take(a: Array<i64>) {{}} fn leak(a: Array<i64>) -> Array<i64> {{ {body} return [1]; }}"
            );
            let errors = check("let task = spawn leak([1]); task.join();", &extra);
            assert!(
                errors
                    .iter()
                    .any(|e| matches!(e.code, ErrorCode::E2402 | ErrorCode::E2408)
                        && !e.message.starts_with("the result of a spawned task")),
                "{body}: {errors:?}"
            );
        }
    }

    #[test]
    fn task_loans_later_argument_permanent_transfer() {
        let extra = "fn take(a: Array<i64>, m: Mutex<Array<i64>>) {} fn one(a: Array<i64>) {}";
        for body in [
            "let a = [1]; let t = spawn take(a, Mutex::new(a)); t.join();",
            "let a = [1]; let alias = a; (spawn take(alias, Mutex::new(a))).join();",
            "let a = [1]; let alias = a; (spawn take(a, Mutex::new(alias))).join();",
        ] {
            let errors = check(body, extra);
            assert!(
                errors.iter().any(|e| e.code == ErrorCode::E2402
                    && e.message.contains("after permanent transfer")),
                "{body}: {errors:?}"
            );
        }
        // An ordinary call runs `take` in the current task: no task loan, but
        // the permanent transfer into the mutex still rejects the alias.
        for body in [
            "let a = [1]; let alias = a; take(alias, Mutex::new(a));",
            "let a = [1]; let alias = a; take(a, Mutex::new(alias));",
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
            "let a = [1]; let b = [2]; (spawn take(a, Mutex::new(b))).join(); println(a[0]);",
            "let a = [1]; (spawn one(a)).join(); let m = Mutex::new(a);",
            "let a = [1]; let b = [2]; take(a, Mutex::new(b)); println(a[0]);",
            "let a = [1]; one(a); let m = Mutex::new(a);",
        ] {
            let errors = check(body, extra);
            assert!(errors.is_empty(), "{body}: {errors:?}");
        }
    }

    #[test]
    fn ordinary_nonretaining_calls_are_uses_not_loans_or_escapes() {
        // `one(x)` runs in the current task and its body retains nothing.
        // The value is free again when the call returns. Borrowed and escaped
        // values need no cross-task loan proof for an ordinary call.
        let extra = "class Bin { pub a: Array<i64>; pub fn bump(self) { self.a[0] = 2; } } fn one(a: Array<i64>) {} fn fwd(a: Array<i64>) { one(a); one(a); } fn sone(a: Array<i64>) { let retained = || a[0]; } fn plain() -> Array<i64> { return [1]; }";
        for body in [
            "let a = [1]; one(a); println(a[0]); one(a);",
            "let a = [1]; one(a); let m = Mutex::new(a);",
            "let a = [1]; one(a); let t = spawn one(a); t.join();",
            "let a = [1]; for i in 0..2 { one(a); }",
            "let d = plain(); one(d);",
            "let a = [1]; let h: Array<Array<i64>> = []; h.push(a); one(a);",
            "let a = [1]; let alias = a; one(a); println(alias[0]);",
            "let b = new Bin([1]); b.bump(); let t = spawn b.bump(); t.join();",
            "fwd([1]);",
        ] {
            let errors = check(body, extra);
            assert!(errors.is_empty(), "{body}: {errors:?}");
        }
        // Spawn checks and genuinely retaining calls still reject unsafe aliases.
        for body in [
            "let a = [1]; sone(a); let t = spawn one(a); t.join();",
            "let d = plain(); let t = spawn one(d); t.join();",
            "let a = [1]; let t = spawn one(a); one(a); t.join();",
            "let a = [1]; for i in 0..2 { let t = spawn one(a); t.join(); }",
        ] {
            let errors = check(body, extra);
            assert!(
                errors.iter().any(|e| e.code == ErrorCode::E2402),
                "{body}: {errors:?}"
            );
        }
    }

    #[test]
    fn ordinary_call_escape_proofs_are_order_independent_and_transitive() {
        for retain in [false, true] {
            let leaf = if retain {
                "fn leaf(a: Array<i64>) { let saved = || a[0]; }"
            } else {
                "fn leaf(a: Array<i64>) { println(a.len()); }"
            };
            for reversed in [false, true] {
                let relay = "fn relay(a: Array<i64>) { leaf(a); }";
                let extra = if reversed {
                    format!("{relay} {leaf}")
                } else {
                    format!("{leaf} {relay}")
                };
                for boundary in [
                    "let m = Mutex::new(a);",
                    "let task = spawn take(a); task.join();",
                ] {
                    let body = format!("let a = [1]; relay(a); {boundary}");
                    let errors = check(
                        &body,
                        &format!("{extra} fn take(a: Array<i64>) {{ println(a[0]); }}"),
                    );
                    assert_eq!(
                        !errors.is_empty(),
                        retain,
                        "retain={retain}, reverse={reversed}, {boundary}: {errors:?}"
                    );
                    assert!(
                        errors
                            .iter()
                            .all(|error| matches!(error.code, ErrorCode::E2402 | ErrorCode::E2408)),
                        "{errors:?}"
                    );
                }
            }
        }
        // A function value without a resolved target must remain conservative.
        let errors = check(
            "let a = [1]; relay(a, keep); let task = spawn take(a); task.join();",
            "fn keep(a: Array<i64>) { let saved = || a[0]; } fn relay(a: Array<i64>, f: fn(Array<i64>) -> void) { f(a); } fn take(a: Array<i64>) {}",
        );
        assert!(
            errors.iter().any(|error| error.code == ErrorCode::E2402),
            "{errors:?}"
        );
    }

    #[test]
    fn ordinary_call_escape_components_scale_linearly() {
        let mut measured = Vec::new();
        for size in [16usize, 64, 256] {
            let mut body = String::from("let a = [1];");
            for i in 0..size {
                body.push_str(&format!("one(a); let t{i} = spawn one(a); t{i}.join();"));
            }
            body.push_str("let m = Mutex::new(a);");
            TOTAL_COUNTS.with(|counts| counts.set((0, 0, 0)));
            let errors = check(&body, "fn one(a: Array<i64>) { println(a[0]); }");
            assert!(errors.is_empty(), "{errors:?}");
            let counts = TOTAL_COUNTS.with(|counts| counts.get());
            eprintln!(
                "conditional ownership n={size}: events={} nodes={} root_steps={}",
                counts.0, counts.1, counts.2
            );
            measured.push((size, counts));
        }
        // Compare marginal work per added element: a union-find root omits one
        // parent traversal, so total-count ratios alone can reject linear work
        // with a negative constant term.
        let [(n0, c0), (n1, c1), (n2, c2)] = measured.as_slice() else {
            unreachable!();
        };
        for (v0, v1, v2) in [(c0.0, c1.0, c2.0), (c0.1, c1.1, c2.1), (c0.2, c1.2, c2.2)] {
            assert!(
                (v2 - v1) * (n1 - n0) <= (v1 - v0) * (n2 - n1),
                "conditional ownership is superlinear: {measured:?}"
            );
        }
    }

    #[test]
    fn task_loans_owned_classes_and_field_aliases() {
        let extra = "class Buffer { pub a: Array<i64>; pub fn change(self) { self.a[0] = 2; sleep(0); } } class Outer { pub b: Buffer; } fn change(b: Buffer) { b.a[0] = 2; sleep(0); } fn array(a: Array<i64>) { a[0] = 3; } fn opaque(b: Buffer) { let retained = || b.a[0]; }";
        for (body, bad) in [
            (
                "let b = new Buffer([1]); (spawn change(b)).join(); println(b.a[0]);",
                false,
            ),
            ("(spawn change(new Buffer([1]))).join();", false),
            (
                "let b = new Buffer([1]); let a = b.a; (spawn change(b)).join(); println(a[0]);",
                false,
            ),
            (
                "let b = new Buffer([1]); (spawn array(b.a)).join(); println(b.a[0]);",
                false,
            ),
            (
                "let b = new Buffer([1]); (spawn b.change()).join(); println(b.a[0]);",
                false,
            ),
            (
                "let b = new Buffer([1]); let c = new Buffer([2]); let t = spawn b.change(); let u = spawn change(c); t.join(); println(b.a[0]); u.join(); println(c.a[0]);",
                false,
            ),
            (
                "let o = new Outer(new Buffer([1])); (spawn array(o.b.a)).join(); println(o.b.a[0]);",
                false,
            ),
            (
                "let b = new Buffer([1]); let a = b.a; let t = spawn change(b); println(a[0]); t.join();",
                true,
            ),
            (
                "let b = new Buffer([1]); let t = spawn array(b.a); println(b.a[0]); t.join();",
                true,
            ),
            (
                "let b = new Buffer([1]); let t = spawn b.change(); println(b.a[0]); t.join();",
                true,
            ),
            (
                "let b = new Buffer([1]); let c = b; let t = spawn change(b); let u = spawn change(c); t.join(); u.join();",
                true,
            ),
            (
                "let a = [1]; let b = new Buffer(a); let c = new Buffer(a); let t = spawn change(b); let u = spawn change(c); t.join(); u.join();",
                true,
            ),
            (
                "let b = new Buffer([1]); opaque(b); (spawn change(b)).join();",
                true,
            ),
            (
                "let b = new Buffer([1]); let m = Mutex::new(b); (spawn change(b)).join();",
                true,
            ),
            (
                "let b = new Buffer([1]); let t = spawn change(b); let m = Mutex::new(b.a); t.join();",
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
            "(spawn change(b)).join();",
            "(spawn b.change()).join();",
            "(spawn array(b.a)).join();",
            "let m = Mutex::new(b);",
            "let m = Mutex::new(b.a);",
            "opaque(b);",
            "let c: Channel<Buffer> = Channel::new(); c.send(b);",
            "let f: fn() -> i64 = || b.a[0];",
        ] {
            let errors = check(
                "let task = spawn borrowed(new Buffer([1])); task.join();",
                &format!("{extra} fn borrowed(b: Buffer) {{ {body} }}"),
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
            "let b = new Generic<i64>(1); change_generic(b); println(b.v); let arrays = [[1]]; nested(arrays); println(arrays[0][0]);",
            "class Generic<T> { pub v: T; pub fn set(self, v: T) { self.v = v; } } fn change_generic(b: Generic<i64>) { b.v = 3; } fn nested(a: Array<Array<i64>>) { a[0][0] = 2; }",
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn ownership_reassignment_versions_and_guards() {
        let extra = "fn change(b:Box){b.n=7;}";
        for body in [
            "let mut a=new Box(1);let b=a;a=new Box(2);let x=spawn change(a);let y=spawn change(b);x.join();y.join();",
            "let a=new Box(1);let mut b=a;b=new Box(2);let x=spawn change(a);let y=spawn change(b);x.join();y.join();",
            "let mut a=new Box(1);let b=new Box(2);a=b;a=new Box(3);let x=spawn change(a);let y=spawn change(b);x.join();y.join();",
            "let mut a=new Box(1);let x=spawn change(a);a=new Box(2);let y=spawn change(a);x.join();y.join();",
            "let mut a=new Box(1);let f=||a.n;a=new Box(2);let x=spawn change(a);x.join();",
        ] {
            assert!(
                check(body, extra).is_empty(),
                "{body}: {:?}",
                check(body, extra)
            );
        }
        for body in [
            "let mut a=new Box(1);let b=new Box(2);a=b;let x=spawn change(a);let y=spawn change(b);x.join();y.join();",
            "let mut a=new Box(1);let b=new Box(2);if true{a=b;}let x=spawn change(a);let y=spawn change(b);x.join();y.join();",
            "let mut a=new Box(1);let f=||{a=new Box(2);};a=new Box(3);let x=spawn change(a);x.join();",
            "let mut a=new Box(1);let b=new Box(2);let m=Mutex::new(b);a=b;let x=spawn change(a);x.join();",
            "let mut a=new Box(1);let m=Mutex::new(new Box(2));lock m as b{a=b;}let x=spawn change(a);x.join();",
            "let mut a=new Box(1);let m=Mutex::new(new Box(2));lock m as b{a=b;a=new Box(3);}let x=spawn change(a);x.join();",
        ] {
            assert!(!check(body, extra).is_empty(), "{body}");
        }
    }

    #[test]
    fn ownership_reference_replacement_versions_and_guards() {
        let extra = "class Holder{pub item:Box;pub fn replace(self,x:&mut Box){x=self.item;}} fn replace(x:&mut Box,y:Box)->i64{x=y;return 0;} fn early(x:Box,n:i64){x.n=8;} fn late(n:i64,x:Box){x.n=8;} fn change(x:Box){x.n=7;}";
        for body in [
            "let mut a=new Box(1);let b=new Box(2);let t=spawn early(a,replace(&a,b));let u=spawn change(b);t.join();u.join();",
            "let mut a=new Box(1);let b=new Box(2);let old=a;let t=spawn early(old,replace(&a,b));let u=spawn change(b);t.join();u.join();",
            "let mut a=new Box(1);let b=new Box(2);replace(&a,b);a=new Box(3);let t=spawn change(a);let u=spawn change(b);t.join();u.join();",
            "let mut a=new Box(1);let b=new Box(2);replace(&a,b);let t=spawn change(b);t.join();println(a.n);",
            "let mut a=new Box(1);let b=new Box(2);let t=spawn early(a,true?replace(&a,b):0);let u=spawn change(b);t.join();u.join();",
        ] {
            let errors = check(body, extra);
            assert!(errors.is_empty(), "{body}: {errors:?}");
        }
        for body in [
            "let mut a=new Box(1);let b=new Box(2);let t=spawn late(replace(&a,b),a);let u=spawn change(b);t.join();u.join();",
            "let mut a=new Box(1);let b=new Box(2);replace(&a,b);let t=spawn change(b);println(a.n);t.join();",
            "let mut a=new Box(1);let b=new Box(2);if true{replace(&a,b);}let t=spawn change(a);t.join();",
            "let mut a=new Box(1);let f=||{a=new Box(2);};replace(&a,new Box(3));a=new Box(4);let t=spawn change(a);t.join();",
            "let mut a=new Box(1);let m=Mutex::new(new Box(2));lock m as b{replace(&a,b);}println(a.n);",
            "let mut a=new Box(1);let b=new Box(2);let f=||{a.n=9;a=new Box(3);};replace(&a,b);let t=spawn change(b);f();t.join();",
            "let mut a=new Box(1);let b=new Box(2);replace(&a,b);let m=Mutex::new(b);println(a.n);",
            "let mut a=new Box(1);let b=new Box(2);replace(&a,b);let alias=a;let f=||{alias.n=9;};let t=spawn change(b);f();t.join();",
            "let h=new Holder(new Box(1));let b=new Box(2);replace(&h.item,b);let t=spawn change(b);println(h.item.n);t.join();",
            "let mut a=new Box(1);let m=Mutex::new(new Holder(new Box(2)));lock m as h{h.replace(&a);}println(a.n);",
        ] {
            let errors = check(body, extra);
            assert!(!errors.is_empty(), "{body}");
            assert!(
                errors
                    .iter()
                    .any(|e| matches!(e.code, ErrorCode::E2402 | ErrorCode::E2408)),
                "{errors:?}"
            );
        }
    }

    #[test]
    fn ownership_reference_replacement_witness_tracks_live_loan() {
        let source = "class Cell{pub value:i64;} fn replace(x:&mut Cell,y:Cell){x=y;} fn put(c:Cell){c.value=7;} fn main(){let mut a=new Cell(1);let b=new Cell(2);let c=new Cell(3);replace(&a,b);let first=spawn put(c);let second=spawn put(b);first.join();println(a.value);second.join();}";
        let (program, errors) = Parser::new(Lexer::new(source).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let mut checker = TypeChecker::new();
        checker.set_enforce_send_sync(true);
        checker.check_program(&program);
        let expected = source.find("spawn put(b)").unwrap() + "spawn put(".len();
        let errors: Vec<_> = checker
            .errors
            .iter()
            .filter(|e| e.severity == Severity::Error)
            .collect();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].code, ErrorCode::E2402);
        assert!(
            errors[0]
                .labels
                .iter()
                .any(|label| label.span.start == expected
                    && label.message.contains("earlier ownership boundary")),
            "{errors:?}"
        );
    }

    #[test]
    fn ownership_reference_replacement_operation_counts() {
        for n in [8, 32, 128] {
            let mut body = String::new();
            for i in 0..n {
                body.push_str(&format!("let mut a{i}=new Box(0);let b{i}=new Box(1);let t{i}=spawn early(a{i},replace(&a{i},b{i}));let task_b{i}=spawn change(b{i});t{i}.join();task_b{i}.join();"));
            }
            let errors = check(
                &body,
                "fn replace(x:&mut Box,y:Box)->i64{x=y;return 0;} fn early(x:Box,n:i64){x.n=8;} fn change(x:Box){x.n=7;}",
            );
            assert!(errors.is_empty(), "{errors:?}");
            let (events, nodes, steps) = COUNTS.with(std::cell::Cell::get);
            assert!(events <= 120 * n + 32, "{events}");
            assert!(nodes <= 24 * n + 8, "{nodes}");
            assert!(steps <= 180 * n + 32, "{steps}");
            eprintln!("reference-ownership n={n} events={events} nodes={nodes} root_steps={steps}");
        }
    }

    #[test]
    fn ownership_constructor_contents_work_scales() {
        for n in [8, 32, 128] {
            let fields = (0..n)
                .map(|i| format!("pub field{i}:i64;"))
                .collect::<String>();
            let stores = (0..n)
                .map(|i| format!("self.field{i}=s.n;"))
                .collect::<String>();
            let extra = format!(
                "class Cell{{{fields}pub init(self,s:Box){{{stores}s.set(2);}}}} fn put(c:Cell){{c.field0=7;}}"
            );
            let mut body = String::from("let s=new Box(1);");
            for i in 0..n {
                body.push_str(&format!("let c{i}=new Cell(s);let t{i}=spawn put(c{i});"));
            }
            for i in 0..n {
                body.push_str(&format!("t{i}.join();"));
            }
            CONSTRUCTOR_FIELDS.with(|count| count.set(0));
            let errors = check(&body, &extra);
            assert!(errors.is_empty(), "{errors:?}");
            let fields = CONSTRUCTOR_FIELDS.with(std::cell::Cell::get);
            let (events, nodes, roots) = COUNTS.with(std::cell::Cell::get);
            assert!(fields <= n + 1, "{fields}");
            assert!(events <= 80 * n + 32, "{events}");
            assert!(nodes <= 16 * n + 8, "{nodes}");
            assert!(roots <= 60 * n + 16, "{roots}");
            eprintln!(
                "constructor-ownership n={n} field_visits={fields} events={events} nodes={nodes} root_steps={roots}"
            );
        }
    }

    #[test]
    fn ownership_reassignment_operation_counts() {
        for n in [8, 32, 128] {
            let mut body = String::from("let mut a=new Box(0);");
            for i in 0..n {
                body.push_str(&format!(
                    "let old{i}=a;a=new Box(0);let t{i}=spawn change(old{i});t{i}.join();"
                ));
            }
            assert!(check(&body, "fn change(b:Box){b.n=7;}").is_empty());
            let (events, nodes, steps) = COUNTS.with(|counts| counts.get());
            assert!(events <= 70 * n + 32, "{events}");
            assert!(nodes <= 12 * n + 8, "{nodes}");
            assert!(steps <= 50 * n + 16, "{steps}");
            eprintln!("reassignment n={n} events={events} nodes={nodes} root_steps={steps}");
        }
    }

    #[test]
    fn task_loans_linear_operation_counts() {
        for shape in [
            "functions",
            "aliases",
            "tasks",
            "free_join",
            "class_tasks",
            "field_aliases",
        ] {
            for size in [16, 64, 256] {
                let mut body = String::new();
                let mut extra = String::from("fn take(a: Array<i64>) { println(a[0]); }");
                if matches!(shape, "class_tasks" | "field_aliases") {
                    extra.push_str("class LoanBuffer { pub a: Array<i64>; pub fn change(self) { self.a[0] = 2; } }");
                }
                match shape {
                    "class_tasks" => {
                        for i in 0..size {
                            body.push_str(&format!(
                                "let b{i} = new LoanBuffer([1]); let t{i} = spawn b{i}.change();"
                            ));
                        }
                        for i in 0..size {
                            body.push_str(&format!("t{i}.join(); println(b{i}.a[0]);"));
                        }
                    }
                    "field_aliases" => {
                        body.push_str("let b = new LoanBuffer([1]); let a0 = b.a;");
                        for i in 1..size {
                            body.push_str(&format!("let a{i} = a{};", i - 1));
                        }
                        body.push_str("let t = spawn b.change(); t.join();");
                        for i in 0..size {
                            body.push_str(&format!("println(a{i}[0]);"));
                        }
                    }
                    "functions" => {
                        for i in 0..size {
                            extra.push_str(&format!("fn work{i}() {{ let a = [1]; (spawn take(a)).join(); println(a[0]); }}"));
                        }
                    }
                    "aliases" => {
                        body.push_str("let a = [1]; let b0 = a;");
                        for i in 1..size {
                            body.push_str(&format!("let b{i} = b{};", i - 1));
                        }
                        body.push_str("let t = spawn take(a); t.join();");
                        for i in 0..size {
                            body.push_str(&format!("println(b{i}[0]);"));
                        }
                    }
                    _ => {
                        for i in 0..size {
                            body.push_str(&format!("let a{i} = [1]; let t{i} = spawn take(a{i});"));
                        }
                        if shape == "free_join" {
                            body.push_str("join(");
                            for i in 0..size {
                                if i != 0 {
                                    body.push(',');
                                }
                                body.push_str(&format!("t{i}"));
                            }
                            body.push_str(");");
                        }
                        for i in 0..size {
                            if shape != "free_join" {
                                body.push_str(&format!("t{i}.join();"));
                            }
                            body.push_str(&format!("println(a{i}[0]);"));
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
                "fn bad(m: Mutex<Box>) -> Box { lock m as b { return b; } }",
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
                "fn keep(b: Box) { let retained = || b.n; }",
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
                "fn keep(b: Box) { let retained = || b.n; }",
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
                "fn bad(m: Mutex<Box>) -> Array<Box> { lock m as b { return [b]; } }",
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
