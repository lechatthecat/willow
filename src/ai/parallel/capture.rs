use super::*;
use crate::{
    ai::{Location, Snapshot, SymbolKind},
    diagnostics::Span,
    parser::ast::*,
};
use anyhow::{Context, Result};
use std::collections::{BTreeMap, HashMap};

#[derive(Clone)]
pub(super) struct Call {
    pub target: String,
    pub location: Location,
}
#[derive(Clone)]
pub(super) struct RawOperation {
    pub value: Operation,
    pub calls: Vec<Call>,
    pub barrier: bool,
    pub finite: bool,
}
impl RawOperation {
    fn intrinsic_join_bound(&self, reason: &Reason) -> bool {
        self.value.execution.as_ref().is_some_and(|execution| {
            execution.model == "immediate_join"
                && matches!(reason.code, "effect.panic" | "progress.unknown")
                && reason.location == execution.join_location
        })
    }
}
pub(super) struct Body {
    pub operations: Vec<RawOperation>,
    pub location: Location,
    pub scalar_result: bool,
    pub exhausted: bool,
    pub total_statements: usize,
    pub selectable: bool,
    pub effects: Vec<Reason>,
    pub inherited_contracts: bool,
}
struct Index<'a> {
    symbols: HashMap<&'a str, &'a crate::ai::symbols::Symbol>,
    declarations: HashMap<&'a str, BTreeMap<usize, Vec<&'a crate::ai::symbols::Symbol>>>,
    references: HashMap<(&'a str, usize), Vec<&'a crate::ai::symbols::Reference>>,
    calls: HashMap<(&'a str, usize, usize), Vec<&'a crate::ai::semantic::EffectCall>>,
    expressions: HashMap<(&'a str, usize, usize), &'a crate::ai::semantic::Expression>,
}
impl<'a> Index<'a> {
    fn new(snapshot: &'a Snapshot) -> Self {
        let mut this = Self {
            symbols: HashMap::new(),
            declarations: HashMap::new(),
            references: HashMap::new(),
            calls: HashMap::new(),
            expressions: HashMap::new(),
        };
        for symbol in &snapshot.semantic.symbols {
            this.symbols.insert(&symbol.id, symbol);
            if let Some(at) = &symbol.location {
                this.declarations
                    .entry(&at.path)
                    .or_default()
                    .entry(at.start)
                    .or_default()
                    .push(symbol);
            }
        }
        for reference in &snapshot.semantic.references {
            this.references
                .entry((&reference.location.path, reference.location.start))
                .or_default()
                .push(reference);
        }
        for (owner, calls) in &snapshot.semantic.effect_calls {
            for call in calls {
                this.calls
                    .entry((owner, call.location.start, call.location.end))
                    .or_default()
                    .push(call);
            }
        }
        for expression in &snapshot.semantic.expressions {
            this.expressions.insert(
                (
                    &expression.function,
                    expression.location.start,
                    expression.location.end,
                ),
                expression,
            );
        }
        this
    }
}
fn location(path: &str, span: Span) -> Location {
    Location {
        path: path.into(),
        start: span.start,
        end: span.end,
        display: None,
    }
}
pub(super) fn scalar(ty: &Type) -> bool {
    matches!(
        ty,
        Type::I64
            | Type::I8
            | Type::I16
            | Type::I32
            | Type::U8
            | Type::U16
            | Type::U32
            | Type::U64
            | Type::Char
            | Type::F64
            | Type::Bool
            | Type::Void
    )
}
pub(super) struct Captured {
    pub bodies: HashMap<String, Body>,
    pub work: Work,
    pub scoped: super::contracts::ScopedRestrictions,
}
pub(super) fn capture(frontend: &crate::Frontend, snapshot: &Snapshot) -> Result<Captured> {
    let artifacts = frontend
        .module_graph
        .artifacts
        .as_ref()
        .context("parallel source artifacts unavailable")?;
    let index = Index::new(snapshot);
    // A derived conformance can constrain a base implementation without a new
    // body. Until effective inherited obligations are exported, do not infer
    // their absence from a method's own declaration, even on a base class.
    let inherited_obligations = snapshot.semantic.symbols.iter().any(|symbol| {
        matches!(symbol.kind, SymbolKind::Class | SymbolKind::Interface)
            && (!symbol.details.extends.is_empty() || !symbol.details.implements.is_empty())
    });
    let ids: HashMap<_, _> = snapshot
        .functions
        .iter()
        .filter_map(|f| Some((f.body_id?, f)))
        .collect();
    let mut bodies = HashMap::new();
    let mut work = Work::default();
    let mut scopes = super::contracts::ScopeCalls::new(snapshot);
    for (unit, summary, path) in std::iter::once((
        crate::module::UnitId::ENTRY,
        &frontend.program,
        frontend
            .module_graph
            .entry_path
            .as_deref()
            .context("parallel entry path unavailable")?,
    ))
    .chain(
        frontend
            .module_graph
            .files
            .iter()
            .map(|m| (m.id, &m.program, m.path.as_path())),
    ) {
        let program = artifacts.hydrate(summary, unit.file_id())?;
        let path = crate::ai::source_path(path)?;
        scopes.program(&program, &path.to_string_lossy(), &mut work);
        let mut add =
            |block: &Block, result: &Type, params: &[Param], inherited_contracts: bool| {
                let Some(function) = ids.get(&block.id) else {
                    return;
                };
                if bodies.contains_key(&function.id) {
                    return;
                }
                let mut builder = Builder {
                    index: &index,
                    owner: &function.id,
                    path: &function.module,
                    reference_params: params
                        .iter()
                        .filter(|p| !matches!(p.mode, ParamMode::Value))
                        .map(|p| p.name.as_str())
                        .collect(),
                    expressions: 0,
                    work: &mut work,
                };
                let mut operations = Vec::new();
                let mut terminated = false;
                for statement in block.stmts.iter().take(OP_LIMIT) {
                    let mut operation = builder.statement(statement, operations.len());
                    if terminated {
                        operation.barrier = true;
                        operation.value.call = false;
                        operation.value.kind = "unreachable";
                        builder.reason(
                            &mut operation,
                            "control.exit",
                            Certainty::Policy,
                            statement.span(),
                        );
                    }
                    terminated |= matches!(
                        statement,
                        Stmt::Return(_) | Stmt::Break(_) | Stmt::Continue(_)
                    );
                    operations.push(operation);
                }
                let exhausted = block.stmts.len() > OP_LIMIT || builder.expressions >= EXPR_LIMIT;
                if exhausted {
                    let mut op = builder.empty(block.span, operations.len());
                    op.barrier = true;
                    builder.reason(&mut op, "analysis.budget", Certainty::Unknown, block.span);
                    builder.unknown_memory(&mut op, block.span);
                    operations.push(op);
                }
                let effects = effect_reasons(snapshot, function);
                for reason in &effects {
                    if reason.location.path != function.module {
                        continue;
                    }
                    let index = operations
                        .partition_point(|op| op.value.location.start <= reason.location.start);
                    if let Some(op) = index.checked_sub(1).and_then(|i| operations.get_mut(i))
                        && reason.location.end <= op.value.location.end
                        && !op.value.reasons.iter().any(|old| old.code == reason.code)
                    {
                        // The intrinsic join's failure/suspension bound is
                        // discharged by the child proof below. Keep every
                        // argument/child cause, and all other effect categories.
                        if op.intrinsic_join_bound(reason) {
                            continue;
                        }
                        op.value.reasons.push(reason.clone());
                    }
                }
                builder.work.bodies += 1;
                bodies.insert(
                    function.id.clone(),
                    Body {
                        operations,
                        location: location(&function.module, block.span),
                        scalar_result: scalar(result),
                        exhausted,
                        total_statements: block.stmts.len(),
                        selectable: true,
                        effects,
                        inherited_contracts,
                    },
                );
            };
        for item in &program.items {
            match item {
                Item::Function(f) => add(&f.body, &f.return_type, &f.params, false),
                Item::Class(c) => {
                    for m in &c.methods {
                        add(&m.body, &m.return_type, &m.params, inherited_obligations);
                    }
                }
                Item::Interface(i) => {
                    for m in &i.methods {
                        if let Some(body) = &m.default_body {
                            add(body, &m.return_type, &m.params, inherited_obligations);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    // Dispatch buckets use the compiler's complete target set; missing or
    // externally supplied target sets retain explicit uncertainty.
    for f in &snapshot.functions {
        if f.synthetic && !bodies.contains_key(&f.id) && !f.callees.is_empty() {
            let Some(at) = f.locations.first().cloned() else {
                continue;
            };
            let value = Operation {
                id: "dispatch".into(),
                kind: "dispatch_union",
                location: at.clone(),
                cfg_node: None,
                cfg_flow: None,
                binding: None,
                result_type: None,
                operands: vec![],
                footprint: Footprint {
                    complete: !f.unknown,
                    reads: vec![],
                    writes: vec![],
                    escape: Proof::Unknown,
                    retention: Proof::Unknown,
                    ownership: Proof::Unknown,
                },
                reasons: effect_reasons(snapshot, f),
                complete: !f.unknown,
                execution: None,
                call: false,
            };
            let calls = f
                .callees
                .iter()
                .map(|target| Call {
                    target: target.clone(),
                    location: at.clone(),
                })
                .collect();
            bodies.insert(
                f.id.clone(),
                Body {
                    operations: vec![RawOperation {
                        value,
                        calls,
                        barrier: f.unknown,
                        finite: true,
                    }],
                    location: at,
                    scalar_result: true,
                    exhausted: false,
                    total_statements: 1,
                    selectable: false,
                    effects: vec![],
                    inherited_contracts: false,
                },
            );
        }
    }
    let scoped = scopes.finish(&mut work);
    Ok(Captured {
        bodies,
        work,
        scoped,
    })
}
fn effect_reasons(snapshot: &Snapshot, function: &crate::ai::Function) -> Vec<Reason> {
    use willow_abi::RuntimeEffects as E;
    let mut reasons = Vec::new();
    let fallback = function
        .body_location
        .as_ref()
        .or_else(|| function.locations.first());
    let Some(fallback) = fallback else {
        return reasons;
    };
    for (bits, code) in [
        (
            E::MAY_PANIC.union(E::MAY_CHECKED_PANIC).bits(),
            "effect.panic",
        ),
        (E::MAY_IO.bits(), "effect.io"),
        (
            E::MAY_SUSPEND.union(E::MAY_BLOCK).bits(),
            "progress.unknown",
        ),
    ] {
        if function.runtime_effects & bits == 0 {
            continue;
        }
        let at = snapshot
            .semantic
            .witnesses
            .get(&function.id)
            .into_iter()
            .flatten()
            .filter(|f| f.effect & bits != 0)
            .find_map(|f| f.witness.cause.as_ref()?.location())
            .cloned();
        let mut reason = Reason::new(
            code,
            if at.is_some() {
                Certainty::MayConflict
            } else {
                Certainty::Unknown
            },
            at.unwrap_or_else(|| fallback.clone()),
        );
        if function.unknown {
            reason.certainty = Certainty::Unknown;
        }
        reasons.push(reason);
    }
    if function.unknown {
        reasons.push(Reason::new(
            "effect.unknown",
            Certainty::Unknown,
            fallback.clone(),
        ));
    }
    reasons
}
struct Builder<'a, 'b> {
    index: &'a Index<'b>,
    owner: &'a str,
    path: &'a str,
    reference_params: std::collections::HashSet<&'a str>,
    expressions: usize,
    work: &'a mut Work,
}
impl Builder<'_, '_> {
    fn empty(&self, span: Span, ordinal: usize) -> RawOperation {
        RawOperation {
            value: Operation {
                id: format!("o{ordinal}"),
                kind: "computation",
                location: location(self.path, span),
                cfg_node: None,
                cfg_flow: None,
                binding: None,
                result_type: None,
                operands: Vec::new(),
                footprint: Footprint {
                    complete: true,
                    reads: vec![],
                    writes: vec![],
                    escape: Proof::Proven,
                    retention: Proof::Proven,
                    ownership: Proof::Proven,
                },
                reasons: vec![],
                complete: true,
                execution: None,
                call: false,
            },
            calls: vec![],
            barrier: false,
            finite: true,
        }
    }
    fn reason(&self, op: &mut RawOperation, code: &'static str, certainty: Certainty, span: Span) {
        if let Some(existing) = op.value.reasons.iter_mut().find(|r| r.code == code) {
            existing.evidence_truncated |= existing.location != location(self.path, span);
        } else {
            op.value
                .reasons
                .push(Reason::new(code, certainty, location(self.path, span)));
        }
        if matches!(code, "ownership.capture" | "ownership.loan") {
            op.value.footprint.ownership = if certainty == Certainty::Unknown {
                Proof::Unknown
            } else {
                Proof::Blocked
            };
        }
        if certainty == Certainty::Unknown {
            op.value.complete = false;
        }
    }
    fn unknown_memory(&self, op: &mut RawOperation, span: Span) {
        op.value.footprint.complete = false;
        op.value.footprint.escape = Proof::Unknown;
        op.value.footprint.retention = Proof::Unknown;
        op.value.footprint.ownership = Proof::Unknown;
        op.barrier = true;
        self.reason(op, "memory.alias-unknown", Certainty::Unknown, span);
    }
    fn access(&self, op: &mut RawOperation, span: Span, write: bool) {
        let reference = self
            .index
            .references
            .get(&(self.path, span.start))
            .and_then(|refs| refs.iter().find(|r| r.location.end <= span.end));
        let symbol = reference.and_then(|r| self.index.symbols.get(r.target.as_str()).copied());
        if let (Some(reference), Some(symbol)) = (reference, symbol) {
            if matches!(symbol.kind, SymbolKind::Binding | SymbolKind::Parameter) {
                if symbol.kind == SymbolKind::Parameter
                    && self.reference_params.contains(symbol.name.as_str())
                {
                    self.unknown_memory(op, span);
                    self.reason(op, "ownership.loan", Certainty::Policy, span);
                }
                let access = Access {
                    memory: symbol.id.clone(),
                    kind: if symbol.kind == SymbolKind::Parameter {
                        "parameter"
                    } else {
                        "local"
                    },
                    location: reference.location.clone(),
                };
                if write {
                    op.value.footprint.writes.push(access);
                } else {
                    op.value.footprint.reads.push(access);
                }
                return;
            }
            if matches!(
                symbol.kind,
                SymbolKind::Function | SymbolKind::BuiltinFunction
            ) && !write
            {
                return;
            }
        }
        self.unknown_memory(op, span);
    }
    fn binding(&self, op: &mut RawOperation, stmt: &LetStmt) {
        let found = self.index.declarations.get(self.path).and_then(|ds| {
            ds.range(stmt.span.start..=stmt.init.span().start)
                .flat_map(|(_, values)| values)
                .find(|s| s.name == stmt.name && s.kind == SymbolKind::Binding)
        });
        if let Some(symbol) = found {
            op.value.binding = Some(symbol.id.clone());
            op.value.footprint.writes.push(Access {
                memory: symbol.id.clone(),
                kind: "local",
                location: symbol.location.clone().expect("indexed location"),
            });
        } else {
            self.unknown_memory(op, stmt.span);
        }
    }
    fn statement(&mut self, stmt: &Stmt, ordinal: usize) -> RawOperation {
        self.work.statements += 1;
        let mut op = self.empty(stmt.span(), ordinal);
        match stmt {
            Stmt::Let(s) => {
                let immediate = self.immediate_join(&s.init);
                let computation = immediate.unwrap_or(&s.init);
                if immediate.is_some() {
                    op.value.kind = "immediate_join";
                }
                self.expression(&mut op, computation);
                self.binding(&mut op, s);
                op.value.result_type = self.ty(&s.init).cloned();
                if !op.value.result_type.as_ref().is_some_and(scalar) {
                    self.unknown_memory(&mut op, s.init.span());
                    self.reason(&mut op, "cleanup.resource", Certainty::Policy, s.span);
                }
                op.value.call = matches!(
                    computation,
                    Expr::Call(_) | Expr::StaticCall(_) | Expr::MethodCall(_)
                ) && (immediate.is_some() || computation.spawn_keyword().is_none());
                let scalar_binding = !op.value.call
                    && op.value.result_type.as_ref().is_some_and(scalar)
                    && !op.barrier;
                if scalar_binding {
                    op.value.kind = "scalar_binding";
                }
                if op.value.call || scalar_binding {
                    op.value.execution = Some(CallExecution {
                        model: if immediate.is_some() {
                            "immediate_join"
                        } else if scalar_binding {
                            "scalar_expression"
                        } else {
                            "call_result"
                        },
                        arguments: format!("o{ordinal}.arguments"),
                        start: format!("o{ordinal}.start"),
                        join: format!("o{ordinal}.join"),
                        start_location: location(self.path, computation.span()),
                        join_location: location(self.path, s.init.span()),
                    });
                }
            }
            Stmt::Assign(s) => {
                self.expression(&mut op, &s.value);
                self.access(&mut op, s.span, true);
            }
            Stmt::Expr(s) => self.expression(&mut op, &s.expr),
            Stmt::Return(s) => {
                if let Some(e) = &s.value {
                    self.expression(&mut op, e);
                }
                op.barrier = true;
                self.reason(&mut op, "control.exit", Certainty::Policy, s.span);
            }
            Stmt::If(_) => {
                op.barrier = true;
                op.finite = false;
                self.reason(&mut op, "control.branch", Certainty::Policy, stmt.span());
                self.unknown_memory(&mut op, stmt.span());
            }
            Stmt::While(_) | Stmt::For(_) => {
                op.barrier = true;
                op.finite = false;
                self.reason(&mut op, "control.loop", Certainty::Policy, stmt.span());
                if let Stmt::While(loop_) = stmt
                    && let Some(Stmt::Lock(lock)) = loop_.body.stmts.first()
                    && lock.walk
                {
                    self.reason(&mut op, "sync.lock", Certainty::Policy, lock.span);
                }
                self.unknown_memory(&mut op, stmt.span());
            }
            Stmt::Break(_) | Stmt::Continue(_) => {
                op.barrier = true;
                self.reason(&mut op, "control.exit", Certainty::Policy, stmt.span());
            }
            Stmt::Defer(_) => {
                op.barrier = true;
                self.reason(&mut op, "cleanup.defer", Certainty::Policy, stmt.span());
                self.unknown_memory(&mut op, stmt.span());
            }
            Stmt::Lock(_) => {
                op.barrier = true;
                self.reason(&mut op, "sync.lock", Certainty::Policy, stmt.span());
                self.unknown_memory(&mut op, stmt.span());
            }
            _ => {
                self.unknown_memory(&mut op, stmt.span());
            }
        }
        if op.value.call && op.value.kind == "computation" {
            op.value.kind = "ordinary_call";
        }
        op
    }
    fn ty(&self, e: &Expr) -> Option<&Type> {
        let s = e.span();
        self.index
            .expressions
            .get(&(self.owner, s.start, s.end))
            .and_then(|e| e.ty.as_ref())
    }
    fn immediate_join<'e>(&self, expression: &'e Expr) -> Option<&'e Expr> {
        use crate::semantic::intrinsics::{Intrinsic, resolve_intrinsic};
        let Expr::MethodCall(join) = expression else {
            return None;
        };
        if !join.args.is_empty() || join.object.spawn_keyword().is_none() {
            return None;
        }
        matches!(
            resolve_intrinsic(self.ty(&join.object)?, &join.method, 0),
            Some(Intrinsic::TaskJoin)
        )
        .then_some(&join.object)
    }
    fn call(
        &self,
        op: &mut RawOperation,
        expr: &Expr,
        args: &[CallArg],
        receiver: Option<&Expr>,
        immediate: bool,
    ) {
        let span = expr.span();
        if matches!(expr, Expr::Call(_)) {
            let binding = self
                .index
                .references
                .get(&(self.path, span.start))
                .into_iter()
                .flatten()
                .any(|r| {
                    self.index.symbols.get(r.target.as_str()).is_some_and(|s| {
                        matches!(s.kind, SymbolKind::Binding | SymbolKind::Parameter)
                    })
                });
            if binding {
                self.access(op, span, false);
                self.reason(op, "ownership.capture", Certainty::Unknown, span);
                self.unknown_memory(op, span);
            }
        }
        if let Some(spawn) = expr.spawn_keyword()
            && !immediate
        {
            op.value.kind = "task_start";
            op.barrier = true;
            self.reason(op, "task.spawn", Certainty::Policy, spawn);
        }
        if let Some(calls) = self.index.calls.get(&(self.owner, span.start, span.end)) {
            for call in calls {
                if !call.fallback.is_empty() {
                    self.reason(op, "dispatch.incomplete", Certainty::Unknown, span);
                    op.barrier = true;
                }
                op.calls.push(Call {
                    target: call.target.clone(),
                    location: call.location.clone(),
                });
            }
        } else {
            // A missing body/dispatch summary is never an empty footprint.
            op.barrier = true;
            let boundary = self.boundary(expr, receiver);
            op.value.kind = match boundary {
                "task.join" => "task_completion",
                "task.lifetime" => "task_lifetime",
                "sync.lock" | "sync.channel" | "sync.atomic" => "synchronization",
                _ => op.value.kind,
            };
            self.reason(op, boundary, Certainty::Unknown, span);
            self.unknown_memory(op, span);
        }
        for argument in receiver.into_iter().chain(args.iter().map(|a| &a.expr)) {
            op.value.operands.push(location(self.path, argument.span()));
            match self.ty(argument) {
                Some(Type::Closure(..)) => {
                    self.reason(op, "ownership.capture", Certainty::Policy, argument.span())
                }
                Some(ty) if scalar(ty) => {}
                _ => self.reason(op, "ownership.capture", Certainty::Unknown, argument.span()),
            }
        }
        if args.iter().any(|a| !matches!(a.mode, CallArgMode::Value)) {
            self.reason(op, "ownership.loan", Certainty::Policy, span);
        }
    }
    fn boundary(&self, expr: &Expr, receiver: Option<&Expr>) -> &'static str {
        use crate::ai::operation::Operation as O;
        let span = expr.span();
        let operation = self
            .index
            .expressions
            .get(&(self.owner, span.start, span.end))
            .and_then(|e| e.operation.as_ref());
        if let Some(ty) = receiver.and_then(|e| self.ty(e)) {
            if let Expr::MethodCall(call) = expr {
                use crate::semantic::intrinsics::{Intrinsic, resolve_intrinsic};
                if let Some(Intrinsic::TaskCancel | Intrinsic::TaskIsCancelled) =
                    resolve_intrinsic(ty, &call.method, call.args.len())
                {
                    return "task.lifetime";
                }
            }
            let name = match ty {
                Type::Generic(n, _) | Type::Named(n) => n.as_str(),
                _ => "",
            };
            // These are compiler-normalized builtin receiver types, not member spellings.
            match crate::semantic::builtin_types::BuiltinTypeId::from_name(name) {
                Some(crate::semantic::builtin_types::BuiltinTypeId::Task) => return "task.join",
                Some(crate::semantic::builtin_types::BuiltinTypeId::Channel) => {
                    return "sync.channel";
                }
                Some(
                    crate::semantic::builtin_types::BuiltinTypeId::AtomicI64
                    | crate::semantic::builtin_types::BuiltinTypeId::AtomicBool,
                ) => return "sync.atomic",
                Some(
                    crate::semantic::builtin_types::BuiltinTypeId::Mutex
                    | crate::semantic::builtin_types::BuiltinTypeId::RwLock,
                ) => return "sync.lock",
                Some(
                    crate::semantic::builtin_types::BuiltinTypeId::TaskScope
                    | crate::semantic::builtin_types::BuiltinTypeId::CancellationToken,
                ) => return "task.lifetime",
                _ => {}
            }
        }
        match operation {
            Some(O::Io(_)) => "effect.io",
            Some(O::Channel(_)) => "sync.channel",
            Some(O::Wait(_)) | Some(O::Timeout) => "progress.unknown",
            Some(O::IndirectCall) => "dispatch.incomplete",
            _ => "native.boundary",
        }
    }
    fn expression(&mut self, op: &mut RawOperation, root: &Expr) {
        let at = root.span();
        if op.value.cfg_node.is_none() {
            if let Some(expression) = self.index.expressions.get(&(self.owner, at.start, at.end)) {
                op.value.cfg_node = Some(expression.node);
                op.value.cfg_flow = Some(expression.flow);
            } else {
                self.reason(op, "effect.unknown", Certainty::Unknown, at);
            }
        }
        let mut stack = vec![root];
        while let Some(e) = stack.pop() {
            if self.expressions >= EXPR_LIMIT {
                op.barrier = true;
                self.reason(op, "analysis.budget", Certainty::Unknown, e.span());
                self.unknown_memory(op, e.span());
                break;
            }
            self.expressions += 1;
            self.work.expressions += 1;
            match e {
                Expr::Integer(..) | Expr::Char(..) | Expr::Float(..) | Expr::Bool(..) => {}
                Expr::Var(_, s, _) => self.access(op, *s, false),
                Expr::Binary(b) => {
                    if matches!(b.op, BinOp::And | BinOp::Or) {
                        op.barrier = true;
                        self.reason(op, "control.branch", Certainty::Policy, b.span);
                    }
                    if !self.ty(&b.lhs).is_some_and(scalar) || !self.ty(&b.rhs).is_some_and(scalar)
                    {
                        self.unknown_memory(op, b.span);
                    }
                    if !matches!(
                        b.op,
                        BinOp::Eq
                            | BinOp::Ne
                            | BinOp::Lt
                            | BinOp::Le
                            | BinOp::Gt
                            | BinOp::Ge
                            | BinOp::BitAnd
                            | BinOp::BitOr
                            | BinOp::BitXor
                            | BinOp::And
                            | BinOp::Or
                    ) {
                        self.reason(op, "effect.panic", Certainty::MayConflict, b.span);
                    }
                    stack.push(&b.rhs);
                    stack.push(&b.lhs);
                }
                Expr::Unary(u) => {
                    if !matches!(u.op, UnaryOp::Not) {
                        self.reason(op, "effect.panic", Certainty::MayConflict, u.span);
                    }
                    stack.push(&u.expr);
                }
                Expr::Call(c) => {
                    self.call(
                        op,
                        e,
                        &c.args,
                        None,
                        op.value.kind == "immediate_join" && e.span() == root.span(),
                    );
                    stack.extend(c.args.iter().rev().map(|a| &a.expr));
                }
                Expr::StaticCall(c) => {
                    self.call(
                        op,
                        e,
                        &c.args,
                        None,
                        op.value.kind == "immediate_join" && e.span() == root.span(),
                    );
                    stack.extend(c.args.iter().rev().map(|a| &a.expr));
                }
                Expr::MethodCall(c) => {
                    self.call(
                        op,
                        e,
                        &c.args,
                        Some(&c.object),
                        op.value.kind == "immediate_join" && e.span() == root.span(),
                    );
                    stack.extend(c.args.iter().rev().map(|a| &a.expr));
                    stack.push(&c.object);
                }
                Expr::Print(v, _, s, _) => {
                    op.barrier = true;
                    self.reason(op, "effect.io", Certainty::Known, *s);
                    stack.push(v);
                }
                Expr::Index(object, index, span, _) => {
                    self.unknown_memory(op, *span);
                    self.reason(op, "effect.panic", Certainty::MayConflict, *span);
                    stack.push(index);
                    stack.push(object);
                }
                Expr::Select(s) => {
                    op.value.kind = "select_readiness_commit";
                    op.barrier = true;
                    self.reason(op, "task.select", Certainty::Policy, s.span);
                    self.reason(op, "task.lifetime", Certainty::Policy, s.span);
                    self.unknown_memory(op, s.span);
                }
                Expr::Lambda(_) => {
                    op.barrier = true;
                    self.reason(op, "ownership.capture", Certainty::Policy, e.span()); /* Declaration does not execute its body. */
                }
                Expr::Ternary(_) | Expr::Match(_) | Expr::TryPropagate(..) => {
                    op.barrier = true;
                    self.reason(op, "control.branch", Certainty::Policy, e.span());
                    self.unknown_memory(op, e.span());
                }
                _ => {
                    self.unknown_memory(op, e.span());
                    self.reason(op, "cleanup.resource", Certainty::Policy, e.span());
                }
            }
        }
    }
}
