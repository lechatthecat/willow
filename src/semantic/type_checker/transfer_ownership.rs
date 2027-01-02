//! Conservative, body-local ownership at synchronization boundaries.
//!
//! A union/find graph connects aliases and containing values. Each syntax node
//! contributes a bounded number of edges; facts are reduced once per component.
//! Straight-line local assignments version the binding without merging old and
//! new values. Conditional assignments and mutable captures still join identities.
use crate::id_collections::{IdMap, IdSet};
use crate::parser::ast::ExprKind;
use std::collections::{HashMap, HashSet};

use crate::diagnostics::{Diagnostic, ErrorCode, Label, Severity, Span};
use crate::parser::ast::*;
use crate::parser::iter::{AstEvent, AstWalk};
use crate::semantic::builtin_types::{self, BuiltinTypeId as B};

use super::{Intrinsic, TypeChecker};
use crate::compiler_db::effects::{ConditionalOwnership, LoanRetention, TaskMethodCall};
use crate::semantic::builtin_constructors::BuiltinConstructor;
use crate::semantic::ids::FunctionId;

mod projected;

/// Whole-body provenance for prospective shared-array task arguments. Queries
/// resolve conditional retention with the same interprocedural facts as loans.
/// Expressions share a component record instead of copying its callee set.
#[derive(Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ArrayLoanProvenance {
    pub expressions: Vec<(ExprId, Span)>,
    pub blocked: bool,
    pub witness: Option<Span>,
    pub retainers: Vec<(FunctionId, Span)>,
}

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

#[derive(Clone, Copy)]
struct Transfer {
    value: usize,
    tick: usize,
    loop_id: usize,
    span: Span,
}

#[derive(Clone, Copy)]
struct Escape {
    value: usize,
    tick: usize,
    span: Span,
    /// A known callee retains this value only if it retains its arguments.
    callee: Option<FunctionId>,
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
    /// Borrowed storage that is not a checked read-only array parameter.
    unshareable_borrow: Vec<bool>,
    /// A reference call replaced this value without a checked points-to identity.
    reference_unknown: Vec<bool>,
    escaped: Vec<bool>,
    unconditional_escaped: Vec<bool>,
    origins: Vec<usize>,
    /// Earliest creation point in each alias component.
    created: Vec<usize>,
    loan_unsupported: Vec<bool>,
    loan_payload: Vec<bool>,
    loan_borrowed: Vec<bool>,
    external: Vec<bool>,
    locks: Vec<Option<(usize, usize)>>,
    values: IdMap<ExprId, usize>,
    names: HashMap<String, Vec<usize>>,
    scopes: Vec<Vec<String>>,
    uses: Vec<(usize, usize, Span)>,
    transfers: Vec<Transfer>,
    escapes: Vec<Escape>,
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
    array_loan_values: Vec<(ExprId, usize, Span)>,
    pending_bindings: HashMap<usize, ExprId>,
    shared_spawn_bindings: IdSet<ExprId>,
    lock_depth: u32,
    match_scrutinees: IdSet<ExprId>,
    shared_reads: HashSet<Span>,
    field_projections: Vec<(usize, usize)>,
    region_ends: HashMap<usize, usize>,
    recovery: super::recovery_loans::RecoveryLoans<usize>,
    /// Straight-line nested scopes share completion proofs, but retain their
    /// own lexical end ticks so an inner loan cannot be discharged too late.
    completion_regions: HashMap<usize, usize>,
    /// Captured mutable slots cannot be replaced by a new local value version.
    captured_bindings: HashSet<usize>,
    /// Possible sources of object-slot replacement values, retained for escape checks.
    reference_inputs: Vec<usize>,
    /// Per-body checked containment proof, shared by all allocations of a type.
    constructor_contents: HashMap<String, bool>,
    lock_starts: Vec<usize>,
    protected_slots: HashSet<usize>,
    sync: super::send_sync::MarkerCache,
    select_sends: IdSet<ExprId>,
    select_receives: HashSet<usize>,
    deferred: i32,
    conditional: usize,
    loans: Vec<Loan>,
    projected: projected::Projections,
    loan_exprs: HashMap<Span, ExprId>,
    /// Whether a method is open, per receiver class and name.
    task_methods: HashMap<(String, String), bool>,
    /// `(task, tick, region)` for each join of a tracked task.
    waits: Vec<(usize, usize, Option<usize>)>,
    task_scopes: Vec<LoanScope>,
    /// Open blocks as `(region id, conditional depth at entry)`. Code runs
    /// straight through a block unless it leaves it entirely, so a join
    /// unconditional in the same completion region ends a loan before its lexical exit.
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
    shared: bool,
    recovery_exit: usize,
    projection: Option<projected::Access>,
}

impl OwnershipState {
    fn array_loan_provenance(&mut self) -> Vec<ArrayLoanProvenance> {
        if self.array_loan_values.is_empty() {
            return Vec::new();
        }
        #[cfg(test)]
        ARRAY_PROVENANCE_VISITS.with(|count| {
            count.set(
                count.get()
                    + self.graph.parents.len()
                    + self.graph.values.len()
                    + self.graph.uses.len()
                    + self.graph.escapes.len()
                    + self.array_loan_values.len()
                    + self.field_projections.len(),
            )
        });
        // A future borrowed shared loan consolidates all expression-backed
        // borrowed components, including inputs used after the proposed pair.
        // Project this without changing ordinary-call ownership or diagnostics.
        let roots: Vec<_> = (0..self.graph.parents.len())
            .map(|id| self.graph.root(id))
            .collect();
        // Suggestions must still reject field-derived inputs even though actual
        // loan diagnostics use the projection's time relative to the loan.
        let projected: HashSet<_> = self
            .field_projections
            .iter()
            .map(|(value, _)| roots[*value])
            .collect();
        let key = |value: usize| {
            let root = roots[value];
            if self.graph.borrowed[root] {
                usize::MAX
            } else {
                root
            }
        };
        let mut indices = HashMap::new();
        let mut result = Vec::<ArrayLoanProvenance>::new();
        for &(expr, value, span) in &self.array_loan_values {
            let index = *indices.entry(key(value)).or_insert_with(|| {
                result.push(ArrayLoanProvenance::default());
                result.len() - 1
            });
            result[index].expressions.push((expr, span));
        }
        for &value in self.graph.values.values() {
            let Some(&index) = indices.get(&key(value)) else {
                continue;
            };
            let root = roots[value];
            result[index].blocked |= self.graph.unshareable_borrow[root]
                || projected.contains(&root)
                || self.graph.unconditional_escaped[root]
                || self.graph.loan_unsupported[root]
                || self.graph.locks[root].is_some();
        }
        for &(value, _, span) in &self.graph.uses {
            let root = roots[value];
            if (self.graph.unshareable_borrow[root]
                || projected.contains(&root)
                || self.graph.locks[root].is_some())
                && let Some(&index) = indices.get(&key(value))
            {
                result[index].witness.get_or_insert(span);
            }
        }
        let mut retained = HashSet::new();
        for escape in &self.graph.escapes {
            let Some(&index) = indices.get(&key(escape.value)) else {
                continue;
            };
            if let Some(callee) = escape.callee {
                if retained.insert((index, callee)) {
                    result[index].retainers.push((callee, escape.span));
                }
            } else {
                result[index].witness = Some(escape.span);
            }
        }
        result
    }

    /// A match scrutinee runs unconditionally; its arms do not.
    fn leave_scrutinee(&mut self, expr: &Expr) {
        if self.match_scrutinees.contains(&expr.id()) {
            self.conditional += 1;
        }
    }

    fn enter_control(&mut self, event: AstEvent<'_>, straight_scope: bool) {
        if let AstEvent::Expr(Expr {
            kind: ExprKind::Match { data },
            ..
        }) = event
        {
            self.match_scrutinees.insert(data.scrutinee.id());
        }
        match event {
            AstEvent::Expr(expr) if self.match_scrutinees.contains(&expr.id()) => {
                self.conditional -= 1
            }
            _ => {}
        }
        match event {
            // A standalone scope is a literal-true branch without an else.
            // Replacing a local there is unconditional, just as outside the
            // scope; do not merge the fresh value with its discarded alias.
            // Keep branches with an else conservative: this source walk also
            // visits their unreachable arm.
            AstEvent::Stmt(Stmt::If(_)) | AstEvent::ExitStmt(Stmt::If(_)) if straight_scope => {}
            AstEvent::Stmt(Stmt::If(_) | Stmt::While(_) | Stmt::For(_))
            | AstEvent::Expr(
                Expr {
                    kind: ExprKind::Match { .. },
                    ..
                }
                | Expr {
                    kind: ExprKind::Select { .. },
                    ..
                }
                | Expr {
                    kind: ExprKind::Ternary { .. },
                    ..
                }
                | Expr {
                    kind: ExprKind::Binary { .. },
                    ..
                },
            ) => self.conditional += 1,
            AstEvent::ExitStmt(Stmt::If(_) | Stmt::While(_) | Stmt::For(_))
            | AstEvent::ExitExpr(
                Expr {
                    kind: ExprKind::Match { .. },
                    ..
                }
                | Expr {
                    kind: ExprKind::Select { .. },
                    ..
                }
                | Expr {
                    kind: ExprKind::Ternary { .. },
                    ..
                }
                | Expr {
                    kind: ExprKind::Binary { .. },
                    ..
                },
            ) => self.conditional -= 1,
            _ => {}
        }
    }

    #[cfg(test)]
    fn record_counts(&self) {
        COUNTS.with(|counts| {
            counts.set((
                self.graph.ticks,
                self.graph.parents.len(),
                self.graph.root_steps,
            ))
        });
        TOTAL_COUNTS.with(|counts| {
            let (ticks, nodes, roots) = counts.get();
            counts.set((
                ticks + self.graph.ticks,
                nodes + self.graph.parents.len(),
                roots + self.graph.root_steps,
            ));
        });
    }

    fn merge_borrowed_inputs(&mut self) {
        // Borrowed inputs can name the same externally owned storage. A
        // read-only parameter is safe to share only if every possibly aliased
        // capability used by this body is also read-only. Resolve this once,
        // rather than compare each access with every external loan.
        if self.loans.iter().any(|loan| {
            (loan.shared || loan.projection.is_some()) && {
                let root = self.graph.root(loan.value);
                self.graph.borrowed[root]
            }
        }) {
            let mut external = None;
            // Scalar bindings also have bookkeeping nodes, but cannot alias
            // array storage. Only expression-backed ownership values qualify.
            // Temporarily move the index to avoid copying it during reduction.
            let values = std::mem::take(&mut self.graph.values);
            for &value in values.values() {
                let root = self.graph.root(value);
                if self.graph.borrowed[root] {
                    if let Some(previous) = external {
                        self.graph.join(previous, root);
                    } else {
                        external = Some(root);
                    }
                }
            }
            self.graph.values = values;
        }
    }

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
                && !self.protected_slots.contains(&target)
                && !self.graph.external[target]
                && !self.captured_bindings.contains(&target)
                && !self.graph.scope_value[target]
                && !self.graph.scope_value[value]
            {
                *self
                    .graph
                    .names
                    .get_mut(&assign.name)
                    .expect("a local assignment target retains its active binding stack")
                    .last_mut()
                    .expect("a local assignment target retains its active binding stack") = value;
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

    fn completion_region(&self, region: usize) -> usize {
        self.completion_regions
            .get(&region)
            .copied()
            .unwrap_or(region)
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
        self.unshareable_borrow.push(borrowed);
        self.reference_unknown.push(false);
        self.escaped.push(false);
        self.unconditional_escaped.push(false);
        self.origins.push(self.loop_id);
        self.created.push(self.ticks);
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
        self.created[a] = self.created[a].min(self.created[b]);
        self.borrowed[a] |= self.borrowed[b];
        self.unshareable_borrow[a] |= self.unshareable_borrow[b];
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
        self.scopes
            .last_mut()
            .expect("binding occurs inside an active ownership scope")
            .push(name.into());
    }

    // Installing an independent value in protected storage does not
    // export the protected receiver. Keep the alias for later escapes.
    fn install(&mut self, object: &Expr, value: &Expr) {
        let target = self.values.get(&object.id()).copied();
        let lock = target
            .map(|id| self.root(id))
            .filter(|&id| self.locks[id].is_some());
        if lock.is_none()
            || self.values.get(&value.id()).copied().is_some_and(|id| {
                let root = self.root(id);
                self.locks[root].is_some() && Some(root) != lock
            })
        {
            self.escape(value);
        }
        self.alias(target, value);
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
            self.escapes.push(Escape {
                value: id,
                tick: self.ticks,
                span: value.span(),
                callee,
            });
        }
    }

    fn transfer(&mut self, value: &Expr) {
        if let Some(id) = self.values.get(&value.id()).copied() {
            if self.scope_value[id] {
                self.escape(value);
                return;
            }
            self.transfers.push(Transfer {
                value: id,
                tick: self.ticks,
                loop_id: self.loop_id,
                span: value.span(),
            });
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
        AstEvent::Stmt(Stmt::FieldAssign(assign)) => {
            matches!(&assign.object, Expr { kind: ExprKind::Var { name }, .. } if name == "self")
        }
        AstEvent::Expr(
            Expr { kind: ExprKind::Call { .. }, .. }
            | Expr { kind: ExprKind::MethodCall { .. }, .. }
            | Expr { kind: ExprKind::StaticCall { .. }, .. }
            | Expr { kind: ExprKind::StaticField { .. }, .. }
            | Expr { kind: ExprKind::New { .. }, .. }
            | Expr { kind: ExprKind::Lambda { .. }, .. }
            | Expr { kind: ExprKind::Select { .. }, .. }
            // `?` can invoke Into::into on its implicit return path.
            | Expr { kind: ExprKind::TryPropagate { .. }, .. },
        ) | AstEvent::Stmt(Stmt::StaticFieldAssign(_) | Stmt::IndexAssign(_) | Stmt::SuperInit(_)) | AstEvent::Bind("self") => false,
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
        state.recovery.enter_scope(0);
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
        let mut straight_block = None;
        let mut straight_scope = false;
        while let Some(event) = walk.next() {
            state.graph.ticks += 1;
            for loan in state.recovery.statement_event(event, 0) {
                state.loans[loan].recovery_exit = state.graph.ticks;
            }
            let straight = match event {
                AstEvent::Stmt(Stmt::If(branch)) | AstEvent::ExitStmt(Stmt::If(branch)) => {
                    branch.is_unconditional_scope()
                        && !super::analysis::block_may_recover(
                            &branch.then_block,
                            &self.builtin_calls,
                        )
                }
                _ => false,
            };
            state.enter_control(event, straight);
            self.enter_projected_access(&mut state, event);
            match event {
                AstEvent::Stmt(Stmt::If(branch)) if straight => {
                    straight_block = Some(branch.then_block.id);
                }
                AstEvent::Block(block) => {
                    straight_scope = straight_block.take() == Some(block.id);
                }
                AstEvent::EnterScope => {
                    state.recovery.enter_scope(0);
                    let completion = if std::mem::take(&mut straight_scope) {
                        state
                            .regions
                            .last()
                            .map_or(state.graph.ticks, |&(region, _)| {
                                state.completion_region(region)
                            })
                    } else {
                        state.graph.ticks
                    };
                    state
                        .completion_regions
                        .insert(state.graph.ticks, completion);
                    state.graph.scopes.push(Vec::new());
                    state.regions.push((state.graph.ticks, state.conditional));
                }
                AstEvent::ExitScope => {
                    for loan in state.recovery.exit_scope(0) {
                        state.loans[loan].recovery_exit = state.graph.ticks;
                    }
                    if let Some((region, _)) = state.regions.pop() {
                        state.region_ends.insert(region, state.graph.ticks);
                    }
                    for name in state
                        .graph
                        .scopes
                        .pop()
                        .expect("AST scope exit matches an entered ownership scope")
                    {
                        state
                            .graph
                            .names
                            .get_mut(&name)
                            .expect("scope bindings retain their name stacks until exit")
                            .pop();
                    }
                }
                AstEvent::Stmt(Stmt::Defer(defer)) => {
                    state.deferred += 1;
                    state
                        .recovery
                        .enter_defer(0, super::recovery_loans::captured_call(&defer.body));
                }
                AstEvent::ExitStmt(Stmt::Defer(defer)) => self.finish_loan_defer(&mut state, defer),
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
                    state.graph.loop_id = state
                        .graph
                        .loop_stack
                        .pop()
                        .expect("loop exit matches an entered ownership loop");
                }
                AstEvent::Stmt(Stmt::Lock(_)) => {
                    state.lock_depth += 1;
                    state.lock_starts.push(state.graph.ticks);
                }
                AstEvent::LockBinding(binding) => {
                    let id = state.graph.lookup(binding.name);
                    let start = *state.lock_starts.last().expect("entered lock");
                    state.graph.locks[id] = Some((start, start));
                    state.protected_slots.insert(id);
                }
                AstEvent::ExitStmt(Stmt::Lock(_)) => {
                    state.lock_depth -= 1;
                    let start = state.lock_starts.pop().expect("entered lock");
                    state.graph.lock_ends.insert(start, state.graph.ticks);
                }
                AstEvent::Stmt(Stmt::Let(binding)) => {
                    if binding.init.spawn_keyword().is_some() {
                        state.shared_spawn_bindings.insert(binding.init.id());
                    }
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
                    state.graph.declarations.insert(id, state.graph.ticks);
                    state.graph.bind(name, id);
                }
                AstEvent::Expr(expr) => {
                    if self.enter_transfer_expr(&mut state, expr) {
                        walk.skip_children();
                        // A pruned subtree has no exit event, so a pruned
                        // match scrutinee leaves its unconditional span here.
                        state.leave_scrutinee(expr);
                    }
                }
                AstEvent::ExitExpr(expr) => self.exit_transfer_expr_with_recovery(&mut state, expr),
                AstEvent::ExitStmt(Stmt::Assign(assign)) => state.assign(assign),
                AstEvent::ExitStmt(Stmt::FieldAssign(assign)) => {
                    state.graph.use_value(&assign.object);
                    state.graph.install(&assign.object, &assign.value);
                }
                AstEvent::ExitStmt(Stmt::IndexAssign(assign)) => {
                    state.graph.use_value(&assign.array);
                    state.graph.install(&assign.array, &assign.value);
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
                                state.graph.escapes.push(Escape {
                                    value: id,
                                    tick,
                                    span: value.span(),
                                    callee: None,
                                });
                                state.sending_returns.push((id, value.span()));
                            }
                            _ => state.graph.escape(value),
                        }
                    }
                }
                _ => {}
            }
            if let AstEvent::ExitExpr(expr) = event {
                state.leave_scrutinee(expr);
            }
        }
        state.merge_borrowed_inputs();
        self.finish_transfer_ownership(&mut state);
    }

    fn finish_loan_defer(&self, state: &mut OwnershipState, defer: &DeferStmt) {
        state.deferred -= 1;
        for loan in state.recovery.exit_defer(
            super::recovery_loans::defer_recovers(&defer.body, &self.builtin_calls),
            0,
        ) {
            state.loans[loan].recovery_exit = state.graph.ticks;
        }
    }

    /// Record completion before a join can propagate failure to recovery.
    fn exit_transfer_expr_with_recovery(&mut self, state: &mut OwnershipState, expr: &Expr) {
        self.exit_transfer_expr(state, expr);
        self.exit_projected_access(state, expr);
        if super::recovery_loans::may_panic(expr, &self.expr_types, &self.builtin_calls) {
            for loan in state.recovery.expression_panic(expr.id(), 0) {
                state.loans[loan].recovery_exit = state.graph.ticks;
            }
        }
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
        self.array_loan_provenance
            .extend(state.array_loan_provenance());
        // Reduce permanent transfers first: a payload can be read as an early
        // argument, then moved by a later argument before its task is scheduled.
        // Reuse this component index for both loan starts and later value uses.
        let mut diagnostics = Vec::new();
        let mut lock_escapes = LockEscapes::default();
        let mut moved = HashMap::new();
        let mut seen_targets = HashSet::new();
        for index in 0..state.graph.escapes.len() {
            let escape = state.graph.escapes[index];
            let root = state.graph.root(escape.value);
            if !state.graph.unconditional_escaped[root]
                && let Some(callee) = escape.callee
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
            let transfer = state.graph.transfers[index];
            let root = state.graph.root(transfer.value);
            state
                .boundary_spans
                .entry((root, transfer.tick))
                .or_insert(transfer.span);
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
        for transfer in std::mem::take(&mut state.graph.transfers) {
            let root = state.graph.root(transfer.value);
            if state.graph.loan_borrowed[root] {
                retention.retain_at(transfer.span);
            }
            let reason = if state.graph.borrowed[root] {
                Some(OwnershipReason::TransferBorrowed)
            } else if state.graph.unconditional_escaped[root] {
                Some(OwnershipReason::TransferEscaped)
            } else if state.graph.origins[root] != transfer.loop_id {
                Some(OwnershipReason::TransferLoop)
            } else if let Some(moved_at) = moved.get(&root) {
                state
                    .witnesses
                    .insert(transfer.span, state.boundary_spans[&(root, *moved_at)]);
                Some(OwnershipReason::TransferRepeated)
            } else if state.graph.escaped[root] {
                let reason = OwnershipReason::TransferEscaped;
                state
                    .conditional_sites
                    .insert((transfer.span, reason), EscapeCondition::Component(root));
                Some(reason)
            } else {
                None
            };
            if let Some(reason) = reason {
                diagnostics.push((transfer.span, reason));
            }
            moved.entry(root).or_insert(transfer.tick);
        }
        let intervals = loan_intervals(state, &moved);
        projected::check(state);
        // Unknown replacements may point into any outstanding ownership region.
        // Build one indexed timeline, rather than compare every use with every loan.
        let uncertain_boundaries = reference_boundary_intervals(state, &moved);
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
                if let Some((start, end, elsewhere, shared)) = ranges.get(*pos)
                    && *start < tick
                    && tick < *end
                    && !(*shared && state.shared_reads.contains(&span))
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
                let use_span = state
                    .projected
                    .use_spans
                    .get(&span)
                    .copied()
                    .unwrap_or(span);
                lock_escapes.add(root, use_span, false, OwnershipReason::ProtectedUse);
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
        for escape in std::mem::take(&mut state.graph.escapes) {
            if state.graph.scope_value[escape.value] {
                continue;
            }
            let root = state.graph.root(escape.value);
            if state.graph.loan_borrowed[root] {
                match escape.callee {
                    Some(callee) => retention.via(callee, escape.span),
                    None => retention.retain_at(escape.span),
                }
            }
            if let Some((start, end_key)) = state.graph.locks[root] {
                // An escape inside the lock lets the value out; one after it
                // uses a value that already left.
                let inside = start <= escape.tick && escape.tick <= state.graph.lock_ends[&end_key];
                let reason = OwnershipReason::ProtectedEscape;
                if let Some(callee) = escape.callee {
                    state
                        .conditional_sites
                        .insert((escape.span, reason), EscapeCondition::Call(callee));
                }
                lock_escapes.add(root, escape.span, inside, reason);
            }
        }
        self.report_loan_errors(state);
        #[cfg(test)]
        state.record_counts();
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
        // Retention and conditional escapes are resolved later. Keep every
        // reason until then so a definite error cannot hide another true reason.
        let overlap_edges: Vec<_> = state
            .loan_errors
            .iter()
            .filter_map(|&(span, reason)| {
                (reason == OwnershipReason::LoanOutstanding)
                    .then(|| state.witnesses.get(&span).map(|&origin| (span, origin)))
                    .flatten()
            })
            .collect();
        let origins = super::task_loan_diagnostics::canonical_origins(&overlap_edges);
        for (span, reason) in std::mem::take(&mut state.loan_errors) {
            let loan_origin = if matches!(
                reason,
                OwnershipReason::LoanConditionalJoin
                    | OwnershipReason::LoanUnjoined
                    | OwnershipReason::LoanOutstanding
            ) {
                let witness = state.witnesses.get(&span).copied().unwrap_or(span);
                origins.get(&witness).copied().unwrap_or(witness)
            } else if reason == OwnershipReason::LoanUnknownIdentity
                && !state.loan_exprs.contains_key(&span)
                && let Some(witness) = state.witnesses.get(&span)
                && state.loan_exprs.contains_key(witness)
            {
                // A reference replacement can obscure the receiver identity.
                // Its later uses still share the actual live loan boundary;
                // do not report address navigation and the scalar load twice.
                // New loans and permanent transfers keep independent origins.
                origins.get(witness).copied().unwrap_or(*witness)
            } else {
                span
            };
            if let Some(ty) = state
                .loan_exprs
                .get(&loan_origin)
                .and_then(|id| self.expr_types.get(id))
                .filter(|ty| {
                    matches!(ty, Type::Named(_))
                        || matches!(
                            reason,
                            OwnershipReason::LoanUnjoined
                                | OwnershipReason::LoanConditionalJoin
                                | OwnershipReason::LoanOutstanding
                        )
                })
            {
                let mut diagnostic = if matches!(
                    reason,
                    OwnershipReason::LoanUnjoined
                        | OwnershipReason::LoanConditionalJoin
                        | OwnershipReason::LoanOutstanding
                ) {
                    Diagnostic::new(Severity::Error, ErrorCode::E2408, reason.message())
                        .with_label(Label::primary(span, "this use conflicts with an outstanding task loan"))
                        .with_note("tasks may access this value concurrently, including mutation; exclusive access is required")
                        .with_help(format!(
                            "wrap the value in `Mutex<{}>` and access it inside `lock` so tasks cannot mutate it concurrently",
                            self.diagnostic_type_name(ty)
                        ))
                        .with_help(if reason == OwnershipReason::LoanConditionalJoin {
                            "alternatively, join before the lending block exits, directly or in a nested straight-line block"
                        } else {
                            "alternatively, join the task before using the value or its aliases again"
                        })
                } else {
                    self.task_loan_failure(ty, span, reason.message())
                        .with_help(loan_help(reason))
                };
                diagnostic.task_loan_origin = Some(loan_origin);
                self.push_ownership_diagnostic(
                    state,
                    span,
                    reason,
                    with_boundary_witness(diagnostic, &state.witnesses),
                );
                continue;
            }
            let mut diagnostic = Diagnostic::new(Severity::Error, ErrorCode::E2408, reason.message())
                .with_label(Label::primary(span, "exclusive task access cannot be established"))
                .with_note("this value is not `Sync`; sharing it with a spawned task requires proof of exclusive access")
                .with_help(loan_help(reason));
            diagnostic.task_loan_origin = Some(loan_origin);
            self.push_ownership_diagnostic(
                state,
                span,
                reason,
                with_boundary_witness(diagnostic, &state.witnesses),
            );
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
            if reason == OwnershipReason::TransferBorrowed {
                self.local.array_access.reported_transfers.insert(span);
            }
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

    fn reads_output(&self, expr: &Expr, value: &Expr) -> bool {
        expr.spawn_keyword().is_none()
            && self.output_conversions.contains_key(&value.id())
            && self.expr_types.get(&value.id()).is_some_and(|ty| {
                super::super::array_method_effects::builtin_reader(ty, "to_string")
            })
    }

    fn transfer_static_call(
        &self,
        state: &mut OwnershipState,
        expr: &Expr,
        call: Expr<&StaticCallExpr>,
        result: Option<usize>,
    ) {
        // Classify the resolved callee, never its return type:
        // a user helper returning Result may retain its inputs.
        let owner = self.resolve_static_call_class_quiet(&call.class);
        let builtin = owner.as_deref().and_then(B::from_name);
        let constructor = BuiltinConstructor::lookup(builtin, &call.method);
        if constructor == Some(BuiltinConstructor::TaskScope)
            && call.args.is_empty()
            && call.spawn.is_none()
        {
            if let Some(result) = result {
                state.create_scope(result, None);
            }
            return;
        }
        let transfers = constructor.is_some_and(BuiltinConstructor::transfers);
        // Source Array constructors dispatch to a specialized
        // provider class. Match its recorded target identity,
        // rather than accepting every method returning Array.
        let array_constructor = crate::stdlib_schema::collection_allocation("Array", &call.method)
            .is_some()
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
            || constructor == Some(BuiltinConstructor::Map);
        // A checked `@sending` result never aliases the call's arguments.
        let sending = self.local.sending_results.contains(&call.id);
        let callee = self.known_callee(state, expr);
        for arg in &call.args {
            if self.local.sending_args.contains(&arg.expr.id()) {
                continue;
            }
            if self.reads_output(expr, &arg.expr) {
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
            state.graph.unshareable_borrow[root] = true;
        }
    }

    fn transfer_method_call(
        &mut self,
        state: &mut OwnershipState,
        expr: &Expr,
        call: Expr<&MethodCallExpr>,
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
                state.graph.unshareable_borrow[root] = true;
            }
            return;
        }
        if call.spawn.is_none()
            && matches!(id, Some(Intrinsic::TaskCancel | Intrinsic::TaskIsCancelled))
        {
            // Control operations retain no handle and do not complete a loan.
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
            if let Some(Type::Fn(_, output, _) | Type::Closure(_, output, _)) = call
                .args
                .first()
                .and_then(|arg| self.expr_types.get(&arg.expr.id()))
                && !self.is_sync_cached(output, &mut state.sync)
                && let Some(id) = result
            {
                let root = state.graph.root(id);
                state.graph.borrowed[root] = true;
                state.graph.unshareable_borrow[root] = true;
            }
        }
        let local_builtin = matches!(builtin, Some(B::Array | B::Map)) || option_action.is_some();
        let callee = self.known_callee(state, expr);
        if !send && !receive {
            state.graph.alias(result, &call.object);
            if !local_builtin && !self.isolated_method(call.kind, &mut state.sync) {
                state.graph.escape_via(&call.object, callee);
            }
        }
        let stored_argument = match self.builtin_calls.storage_flow(&call.id) {
            Some(crate::semantic::intrinsics::StorageFlow::StoreArgument(index)) => Some(index),
            _ => None,
        };
        for (index, arg) in call.args.iter().enumerate() {
            if send {
                state.graph.transfer(&arg.expr);
            } else {
                // A store into borrowed storage retains its payload outside
                // this callable. Two fresh locals do not escape, except when
                // the receiver predates a protected payload's lock.
                // Record the insertion before joining their components.
                if stored_argument == Some(index)
                    && let Some(&receiver) = state.graph.values.get(&call.object.id())
                    && let Some(&value) = state.graph.values.get(&arg.expr.id())
                {
                    let receiver = state.graph.root(receiver);
                    let value = state.graph.root(value);
                    if state.graph.borrowed[receiver]
                        || state.graph.external[receiver]
                        || state.graph.locks[value]
                            .is_some_and(|(start, _)| state.graph.created[receiver] < start)
                    {
                        state.graph.escape(&arg.expr);
                    }
                }
                state.graph.alias(result, &arg.expr);
                // A resolved storage operation retains this argument only in
                // its receiver. Joining their components propagates escapes
                // from borrowed/external receivers without inventing an escape
                // when both the receiver and inserted value are local.
                if stored_argument != Some(index) {
                    state.graph.escape_via(&arg.expr, callee);
                }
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
            state.graph.unshareable_borrow[root] = true;
        }
    }

    /// The single statically known target of a call, or `None` when it is
    /// dynamic: a callable value, an open method or an unresolved call.
    fn known_callee(&self, state: &mut OwnershipState, expr: &Expr) -> Option<FunctionId> {
        let [callee] = self.local.call_targets.get(&expr.id())?.as_slice() else {
            return None;
        };
        if let Expr {
            kind: ExprKind::MethodCall { data: call },
            ..
        } = expr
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

    fn enter_transfer_expr(&self, state: &mut OwnershipState, expr: &Expr) -> bool {
        if let Expr {
            kind: ExprKind::Match { data: m },
            ..
        } = expr
        {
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
        if let Expr {
            kind: ExprKind::Select { data: select },
            ..
        } = expr
        {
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
                Expr {
                    kind: ExprKind::StaticField { .. },
                    ..
                } => true,
                // Prelude variant construction wraps its payload like
                // `Result::Ok(..)`; a `@sending` result is owned.
                Expr {
                    kind: ExprKind::Call { data: _call },

                    id: _call_id,
                    ..
                } => {
                    !self
                        .enum_variant_resolutions
                        .contains_key(&_call_id.to_owned())
                        && !self.local.sending_results.contains(&_call_id.to_owned())
                }
                _ => false,
            };
            let id = state.graph.node(borrowed);
            state.graph.scope_value[id] =
                builtin_types::resolve(ty).is_some_and(|resolved| resolved.id == B::TaskScope);
            state.graph.loan_payload[id] = self.task_loan_type(ty, &mut state.sync);
            state.graph.loan_unsupported[id] = !state.graph.loan_payload[id];
            state.graph.values.insert(expr.id(), id);
            if self.readonly_task_loan_type(ty, &mut state.sync) {
                state.array_loan_values.push((expr.id(), id, expr.span()));
            }
        }
        if let Expr {
            kind: ExprKind::Lambda { data: _lambda },
            span: _lambda_span,
            id: _lambda_id,
            ..
        } = expr
        {
            // Captures retain aliases even if the closure is never invoked.
            let result = state.graph.values.get(&expr.id()).copied();
            let stored = self.lambda_captures.get(&_lambda_id.to_owned());
            let projected = stored
                .is_none()
                .then(|| self.local.ownership_captures.get(&_lambda_id.to_owned()))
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
                state.graph.escapes.push(Escape {
                    value: id,
                    tick,
                    span: _lambda_span.to_owned(),
                    callee: None,
                });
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
            Expr {
                kind: ExprKind::MethodCall { data: call },
                ..
            } => Some(&call.object),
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
            if let Expr {
                kind: ExprKind::Var { name },
                ..
            } = &arg.expr
            {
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
                *state
                    .graph
                    .names
                    .get_mut(name)
                    .expect("the local assignment target has an active name binding")
                    .last_mut()
                    .expect("the local assignment target has an active name binding") = replacement;
            } else if let Some(value) = state.graph.values.get(&arg.expr.id()).copied() {
                // Projected storage is part of its owning object; mutation can
                // change that owner's reachable graph, unlike a copied value.
                exposed_storage = true;
                let root = state.graph.root(value);
                state.graph.borrowed[root] = true;
                state.graph.unshareable_borrow[root] = true;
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

    #[expect(
        clippy::too_many_lines,
        reason = "Keep the exhaustive expression dispatch and its source-order behavior together; named AST fields expand the patterns"
    )]
    fn exit_transfer_expr(&mut self, state: &mut OwnershipState, expr: &Expr) {
        let result = state.graph.values.get(&expr.id()).copied();
        let args = match expr {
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
        let mut loan_values: Vec<(&Expr, bool)> = args
            .into_iter()
            .flatten()
            .filter(|arg| self.local.task_loan_args.contains(&arg.expr.id()))
            .map(|arg| (&arg.expr, true))
            .collect();
        if let Expr {
            kind: ExprKind::MethodCall { data: call },
            ..
        } = expr
            && self.local.task_loan_args.contains(&call.object.id())
            && state.graph.values.contains_key(&call.object.id())
        {
            loan_values.push((&call.object, false));
        }
        let projected_loans = self.lend_projected_arguments(state, args.map(Vec::as_slice), result);
        if !loan_values.is_empty() || projected_loans {
            // Only a spawned call lends: the callee must be statically known
            // so its argument retention can be checked once the unit's
            // bodies are all summarized.
            let callee = self.known_callee(state, expr);
            for (value, is_argument) in loan_values {
                let shared = state.shared_spawn_bindings.contains(&expr.id())
                    && is_argument
                    && matches!(value.kind, ExprKind::Var { .. })
                    && !self.reference_arg_modes.contains_key(&value.id())
                    && !self.local.sending_args.contains(&value.id())
                    && self
                        .expr_types
                        .get(&value.id())
                        .is_some_and(|ty| self.readonly_task_loan_type(ty, &mut state.sync));
                if shared {
                    state.shared_reads.insert(value.span());
                    if self.shared_array_spawns.insert(expr.id()) {
                        let depth = self.local.lock_depth;
                        self.local.lock_depth = state.lock_depth;
                        self.record_direct_lock_effect(
                            expr.span(),
                            "shared array task cleanup",
                            super::LockEffectKind::Suspend,
                        );
                        self.local.lock_depth = depth;
                    }
                }
                state.loan_exprs.insert(value.span(), value.id());
                // Each operand has its own loan origin, even when the whole
                // call is indirect. Later alias uses refer to these origins.
                if callee.is_none() {
                    state
                        .loan_errors
                        .push((value.span(), OwnershipReason::LoanUnknownCallee));
                }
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
                    state.recovery.insert(state.loans.len());
                    state.loans.push(Loan {
                        value: value_id,
                        task,
                        start: state.graph.ticks,
                        span: value.span(),
                        loop_id: state.graph.loop_id,
                        region: state.region(),
                        shared,
                        recovery_exit: usize::MAX,
                        projection: None,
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
            Expr {
                kind: ExprKind::Var { name },
                span,
                ..
            } => {
                if let Some(result) = result {
                    // Parameters are read-only capabilities, not fresh ownership.
                    // Keep the ordinary transfer prohibition while allowing readers.
                    if state
                        .graph
                        .names
                        .get(name)
                        .is_none_or(|values| values.is_empty())
                        && self
                            .symbols
                            .lookup_var(name)
                            .is_some_and(|info| info.is_param && !info.mutable)
                        && self
                            .expr_types
                            .get(&expr.id())
                            .is_some_and(|ty| self.readonly_task_loan_type(ty, &mut state.sync))
                    {
                        let id = state.graph.lookup(name);
                        state.graph.unshareable_borrow[id] = false;
                    }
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
            Expr {
                kind: ExprKind::ArrayLiteral { elements: values },
                ..
            } => {
                for value in values {
                    state.graph.alias(result, value);
                }
            }
            Expr {
                kind: ExprKind::ObjectLiteral { data: object },
                ..
            } => {
                for field in &object.fields {
                    state.graph.alias(result, &field.value);
                }
            }
            Expr {
                kind: ExprKind::FieldAccess { object, .. },
                ..
            } => {
                state.graph.alias(result, object);
                if let Some(result) = result {
                    let root = state.graph.root(result);
                    // Preserve field-source restrictions without letting a later
                    // projection retroactively invalidate an earlier loan.
                    state.field_projections.push((root, state.graph.ticks));
                }
            }
            Expr {
                kind: ExprKind::TryPropagate { expr: operand },
                ..
            } => {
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
            Expr {
                kind: ExprKind::Index { array: object, .. },
                ..
            } => {
                state.graph.use_value(object);
                state.graph.alias(result, object);
            }
            Expr {
                kind: ExprKind::Ternary { data: ternary },
                ..
            } => {
                state.graph.alias(result, &ternary.then_expr);
                state.graph.alias(result, &ternary.else_expr);
            }
            Expr {
                kind: ExprKind::New { data: c },
                ..
            } => self.transfer_constructor(state, expr, c, result),
            Expr {
                span: _call_span,
                kind: ExprKind::StaticCall { data: call },

                id: _call_id,
                ..
            } => self.transfer_static_call(
                state,
                expr,
                Expr {
                    span: _call_span.to_owned(),
                    id: _call_id.to_owned(),
                    kind: call,
                },
                result,
            ),
            Expr {
                kind: ExprKind::MethodCall { data: call },
                span: _call_span,
                id: _call_id,
                ..
            } => self.transfer_method_call(
                state,
                expr,
                Expr {
                    span: _call_span.to_owned(),
                    id: _call_id.to_owned(),
                    kind: call,
                },
                result,
            ),
            Expr {
                kind: ExprKind::Call { data: call },

                id: _call_id,
                ..
            } if call.spawn.is_none()
                && self.builtin_calls.candidate(&_call_id.to_owned())
                    == Some(&Intrinsic::TaskJoin) =>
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
                    state.graph.unshareable_borrow[root] = true;
                }
            }
            Expr {
                kind: ExprKind::Call { data: call },

                id: _call_id,
                ..
            } => {
                let variant = self
                    .enum_variant_resolutions
                    .contains_key(&_call_id.to_owned());
                let sending = self.local.sending_results.contains(&_call_id.to_owned());
                let callee = self.known_callee(state, expr);
                for arg in &call.args {
                    if self.local.sending_args.contains(&arg.expr.id()) {
                        continue;
                    }
                    if !variant && !self.reads_output(expr, &arg.expr) {
                        state.graph.escape_via(&arg.expr, callee);
                    }
                    if !sending {
                        state.graph.alias(result, &arg.expr);
                    }
                }
            }

            Expr {
                kind: ExprKind::Match { data: m },
                ..
            } => {
                // Destructured payloads are conservatively borrowed.
                for arm in &m.arms {
                    if let MatchBody::Expr(value) = &arm.body {
                        state.graph.alias(result, value);
                    }
                }
                if let Some(id) = result {
                    let root = state.graph.root(id);
                    state.graph.borrowed[root] = true;
                    state.graph.unshareable_borrow[root] = true;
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
) -> HashMap<usize, Vec<(usize, usize, bool, bool)>> {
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
            completed
                .entry((task, state.completion_region(region)))
                .or_insert(tick);
        }
    }
    complete_scope_loans(state, &mut completed);
    let mut field_projections = HashMap::<usize, usize>::new();
    for (value, tick) in std::mem::take(&mut state.field_projections) {
        let root = state.graph.root(value);
        field_projections
            .entry(root)
            .and_modify(|first| *first = (*first).min(tick))
            .or_insert(tick);
    }
    let mut intervals: HashMap<usize, Vec<(usize, usize, bool, bool)>> = HashMap::new();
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
            .and_then(|region| {
                completed
                    .get(&(task, state.completion_region(region)))
                    .copied()
                    .filter(|end| {
                        state
                            .region_ends
                            .get(&region)
                            .is_none_or(|limit| end < limit)
                    })
            })
            .filter(|end| *end > start && task_counts[&task] == 1)
            // A recovered panic can skip an explicit join.
            .filter(|end| *end <= loan.recovery_exit)
            .or_else(|| {
                // Shared-array cleanup drains the task when its scope exits,
                // on every path, including a recovered panic.
                loan.shared
                    .then(|| {
                        loan.region
                            .and_then(|region| state.region_ends.get(&region).copied())
                    })
                    .flatten()
            })
            .unwrap_or(usize::MAX);
        let reason = if loan.projection.is_some() && state.graph.reference_unknown[value] {
            Some(OwnershipReason::LoanUnknownIdentity)
        } else if state.graph.locks[value].is_some() {
            Some(OwnershipReason::LoanProtected)
        } else if loan.projection.is_none()
            && ((state.graph.borrowed[value] && !loan.shared)
                || (loan.shared
                    && (state.graph.unshareable_borrow[value]
                        || field_projections
                            .get(&value)
                            .is_some_and(|tick| *tick <= start))))
        {
            Some(OwnershipReason::LoanBorrowed)
        } else if state.graph.unconditional_escaped[value] {
            Some(OwnershipReason::LoanEscaped)
        } else if loan.projection.is_none() && state.graph.loan_unsupported[value] {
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
        let elsewhere = awaited.contains(&task)
            && !loan
                .region
                .is_some_and(|region| completed.contains_key(&(task, region)));
        state.projected.ranges.push(projected::Range {
            root: value,
            task,
            start,
            end,
            span,
            elsewhere,
            access: loan
                .projection
                .unwrap_or(projected::Access::whole(loan.shared)),
        });
        if loan.projection.is_some() {
            continue;
        }
        let ranges = intervals.entry(value).or_default();
        // Multiple aliases captured by this one task share a single loan.
        if let Some(previous) = ranges.last_mut().filter(|r| (r.0, r.1) == (start, end)) {
            previous.3 &= loan.shared;
            continue;
        }
        if loan.shared
            && let Some(previous) = ranges.last_mut().filter(|r| r.3 && start < r.1)
        {
            previous.1 = previous.1.max(end);
            previous.2 |= elsewhere;
            continue;
        }
        if let Some((previous, _, _, _)) = ranges.last().filter(|(_, end, _, _)| start < *end) {
            state
                .witnesses
                .entry(span)
                .or_insert(state.boundary_spans[&(value, *previous)]);
            state
                .loan_errors
                .push((span, OwnershipReason::LoanOutstanding));
        }
        ranges.push((start, end, elsewhere, loan.shared));
    }
    intervals
}

/// A single ownership timeline for values whose pointee changed through a
/// reference call. Value snapshots with a known identity still use their own
/// component intervals, so already-evaluated operands remain independent.
fn reference_boundary_intervals(
    state: &OwnershipState,
    moved: &HashMap<usize, usize>,
) -> Vec<(usize, usize, Span)> {
    if !state.graph.reference_unknown.iter().any(|unknown| *unknown) {
        return Vec::new();
    }
    let mut ranges: Vec<_> = state
        .projected
        .ranges
        .iter()
        .map(|range| (range.start, range.end, range.span))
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
            let region = state.completion_region(region);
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
                    && state.task_scopes[parent]
                        .region
                        .map(|r| state.completion_region(r))
                        == scope.region.map(|r| state.completion_region(r))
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
                        && member_region.map(|r| state.completion_region(r)) == Some(region)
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
        "join before the lending block exits, directly or in a nested straight-line block, or stop using the value after the call"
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
thread_local! { static ARRAY_PROVENANCE_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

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
            // Navigation and its projected load can both report one use.
            // Keep every escape cause, but count an enclosing source use once.
            let mut uses: Vec<_> = found
                .iter()
                .filter(|(_, cause, _)| !cause)
                .map(|(span, _, _)| *span)
                .collect();
            uses.sort_by_key(|span| (span.file_id, span.start, std::cmp::Reverse(span.end)));
            let mut enclosing: Option<Span> = None;
            let mut dependent = 0usize;
            for usage in uses {
                if enclosing.is_some_and(|outer| {
                    outer.file_id == usage.file_id
                        && outer.start <= usage.start
                        && usage.end <= outer.end
                }) {
                    continue;
                }
                dependent += 1;
                enclosing = Some(usage);
            }
            // With no explicit cause the first use itself is the primary.
            if !found[0].1 {
                dependent = dependent.saturating_sub(1);
            }
            out.push((span, reason, dependent));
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
mod tests;
