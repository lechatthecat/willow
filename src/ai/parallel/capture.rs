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
    pub rewrite: Option<super::suggest::CallSite>,
    typed_no_panic_sites: Vec<Location>,
    immediate_join_sites: Vec<Location>,
}
impl RawOperation {
    fn intrinsic_join_bound(&self, reason: &Reason) -> bool {
        matches!(reason.code, "effect.panic" | "progress.unknown")
            && self.immediate_join_sites.contains(&reason.location)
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
    complete_indirect: std::collections::HashSet<&'a str>,
    shareable_targets: std::collections::HashSet<&'a str>,
    symbols: HashMap<&'a str, &'a crate::ai::symbols::Symbol>,
    declarations: HashMap<&'a str, BTreeMap<usize, Vec<&'a crate::ai::symbols::Symbol>>>,
    capture_bindings: HashMap<(&'a str, Span, &'a str), &'a crate::ai::symbols::Symbol>,
    references: HashMap<(&'a str, usize), Vec<&'a crate::ai::symbols::Reference>>,
    references_by_end: HashMap<(&'a str, usize), Vec<&'a crate::ai::symbols::Reference>>,
    calls: HashMap<(&'a str, usize, usize), Vec<&'a crate::ai::semantic::EffectCall>>,
    expressions: HashMap<(&'a str, usize, usize), &'a crate::ai::semantic::Expression>,
}
impl<'a> Index<'a> {
    fn new(
        snapshot: &'a Snapshot,
        checked: Option<&'a HashMap<String, super::checked::Checked>>,
    ) -> Self {
        let mut this = Self {
            shareable_targets: checked
                .into_iter()
                .flatten()
                .filter_map(|(id, fact)| fact.shareable_callable.then_some(id.as_str()))
                .collect(),
            complete_indirect: snapshot
                .functions
                .iter()
                .filter(|f| {
                    matches!(
                        f.synthetic_kind,
                        crate::qualified_name::SyntheticKind::Indirect { .. }
                    ) && !f.unknown
                        && !f.callees.is_empty()
                })
                .map(|f| f.id.as_str())
                .collect(),
            symbols: HashMap::new(),
            declarations: HashMap::new(),
            capture_bindings: HashMap::new(),
            references: HashMap::new(),
            references_by_end: HashMap::new(),
            calls: HashMap::new(),
            expressions: HashMap::new(),
        };
        let mut named_declarations: HashMap<(&str, &str), BTreeMap<usize, _>> = HashMap::new();
        for symbol in &snapshot.semantic.symbols {
            this.symbols.insert(&symbol.id, symbol);
            if let Some(at) = &symbol.location {
                if matches!(symbol.kind, SymbolKind::Binding | SymbolKind::Parameter) {
                    named_declarations
                        .entry((&at.path, &symbol.name))
                        .or_default()
                        .insert(at.start, symbol);
                }
                this.declarations
                    .entry(&at.path)
                    .or_default()
                    .entry(at.start)
                    .or_default()
                    .push(symbol);
            }
        }
        // Captures use compiler declaration spans (a let span can include its
        // initializer); symbols expose binder spans. Resolve each distinct
        // declaration once, then retain exact symbol IDs for environment reads.
        let mut capture_tables = std::collections::HashSet::new();
        for function in &snapshot.functions {
            let Some(fact) = checked.and_then(|facts| facts.get(&function.id)) else {
                continue;
            };
            if !capture_tables.insert(std::sync::Arc::as_ptr(&fact.lambda_captures)) {
                continue;
            }
            for capture in fact.lambda_captures.values().flatten() {
                if let std::collections::hash_map::Entry::Vacant(entry) =
                    this.capture_bindings.entry((
                        function.module.as_str(),
                        capture.declaration_span,
                        capture.name.as_str(),
                    ))
                    && let Some((_, symbol)) = named_declarations
                        .get(&(function.module.as_str(), capture.name.as_str()))
                        .and_then(|declarations| {
                            declarations
                                .range(
                                    capture.declaration_span.start..=capture.declaration_span.end,
                                )
                                .next()
                        })
                {
                    entry.insert(symbol);
                }
            }
        }
        for reference in &snapshot.semantic.references {
            this.references_by_end
                .entry((&reference.location.path, reference.location.end))
                .or_default()
                .push(reference);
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

/// StaticCall also represents bare qualified values; only invocation syntax
/// can supply a call execution or a source transformation to spawn/join.
fn invocation(expression: &Expr) -> bool {
    match expression {
        Expr::Call(_) | Expr::MethodCall(_) => true,
        Expr::StaticCall(call) => !call.is_bare_member(),
        _ => false,
    }
}
pub(super) struct Captured {
    pub bodies: HashMap<String, Body>,
    pub work: Work,
    pub scoped: super::contracts::ScopedRestrictions,
}
pub(super) fn capture(frontend: &crate::Frontend, snapshot: &Snapshot) -> Result<Captured> {
    capture_mode(frontend, snapshot, None)
}
pub(super) fn capture_mode(
    frontend: &crate::Frontend,
    snapshot: &Snapshot,
    checked: Option<&HashMap<String, super::checked::Checked>>,
) -> Result<Captured> {
    let artifacts = frontend
        .module_graph
        .artifacts
        .as_ref()
        .context("parallel source artifacts unavailable")?;
    let index = Index::new(snapshot, checked);
    let inherited_obligations = inherited_methods(snapshot, &index);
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
        let mut add = |block: &Block, result: &Type, params: &[Param]| {
            let Some(function) = ids.get(&block.id) else {
                return;
            };
            if bodies.contains_key(&function.id) {
                return;
            }
            let mut builder = Builder {
                checked: checked.and_then(|facts| facts.get(&function.id)),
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
            let mut effects = effect_reasons(snapshot, function);
            attach_effect_reasons(
                &mut operations,
                &mut effects,
                &function.module,
                checked.is_some(),
            );
            builder.work.bodies += 1;
            bodies.insert(
                function.id.clone(),
                Body {
                    operations,
                    location: location(&function.module, block.span),
                    scalar_result: builder
                        .checked
                        .map_or_else(|| scalar(result), |fact| fact.immutable_result),
                    exhausted,
                    total_statements: block.stmts.len(),
                    selectable: true,
                    effects,
                    inherited_contracts: inherited_obligations.contains(function.id.as_str()),
                },
            );
        };
        for item in &program.items {
            match item {
                Item::Function(f) => add(&f.body, &f.return_type, &f.params),
                Item::Class(c) => {
                    for m in &c.methods {
                        add(&m.body, &m.return_type, &m.params);
                    }
                }
                Item::Interface(i) => {
                    for m in &i.methods {
                        if let Some(body) = &m.default_body {
                            add(body, &m.return_type, &m.params);
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(facts) = checked {
            for (_, child, lambda) in super::checked::lambda_bodies(&program, &artifacts.bodies) {
                let Some(function) = ids.get(&child) else {
                    continue;
                };
                let Some(fact) = facts.get(&function.id) else {
                    continue;
                };
                let mut builder = Builder {
                    checked: Some(fact),
                    index: &index,
                    owner: &function.id,
                    path: &function.module,
                    reference_params: Default::default(),
                    expressions: 0,
                    work: &mut work,
                };
                let (mut operations, span, total) = builder.lambda_operations(lambda);
                let mut effects = effect_reasons(snapshot, function);
                attach_effect_reasons(&mut operations, &mut effects, &function.module, true);
                let exhausted = total > OP_LIMIT || builder.expressions >= EXPR_LIMIT;
                builder.work.bodies += 1;
                bodies.insert(
                    function.id.clone(),
                    Body {
                        operations,
                        location: location(&function.module, span),
                        scalar_result: fact.immutable_result,
                        exhausted,
                        total_statements: total,
                        selectable: false,
                        effects,
                        inherited_contracts: false,
                    },
                );
            }
        }
    }
    let dispatch_sites = if checked.is_some() {
        dispatch_sites(snapshot)
    } else {
        HashMap::new()
    };
    // Dispatch buckets use the compiler's complete target set; missing or
    // externally supplied target sets retain explicit uncertainty.
    for f in &snapshot.functions {
        if f.synthetic && !bodies.contains_key(&f.id) && !f.callees.is_empty() {
            let Some(at) = f
                .locations
                .first()
                .or_else(|| dispatch_sites.get(f.id.as_str()))
                .cloned()
            else {
                continue;
            };
            bodies.insert(f.id.clone(), union_body(snapshot, f, at));
        }
    }
    let scoped = scopes.finish(&mut work);
    Ok(Captured {
        bodies,
        work,
        scoped,
    })
}

fn union_body(snapshot: &Snapshot, f: &crate::ai::Function, at: Location) -> Body {
    let complete = !f.unknown;
    let reasons = effect_reasons(snapshot, f);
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
            complete,
            reads: vec![],
            writes: vec![],
            escape: Proof::Unknown,
            retention: Proof::Unknown,
            ownership: Proof::Unknown,
        },
        reasons,
        complete,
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

    Body {
        operations: vec![RawOperation {
            value,
            calls,
            barrier: f.unknown,
            finite: true,
            rewrite: None,
            typed_no_panic_sites: Vec::new(),
            immediate_join_sites: Vec::new(),
        }],
        location: at,
        scalar_result: true,
        exhausted: false,
        total_statements: 1,
        selectable: false,
        effects: vec![],
        inherited_contracts: false,
    }
}
/// Live compiler links connect actual override/conformance declarations,
/// including base implementations satisfying a descendant's interface. Seed
/// only distinct declarations, then include compiled copies of those methods.
/// Same-declaration copies alone and unrelated hierarchies add no restriction.
fn inherited_methods<'a>(
    snapshot: &'a Snapshot,
    index: &Index<'a>,
) -> std::collections::HashSet<&'a str> {
    #[cfg(test)]
    INHERITED_LINK_VISITS.with(|visits| visits.set(0));
    let mut edges: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut inherited = std::collections::HashSet::new();
    let mut queue = std::collections::VecDeque::new();
    for (a, b) in &snapshot.semantic.rename_links {
        #[cfg(test)]
        INHERITED_LINK_VISITS.with(|visits| visits.set(visits.get() + 1));
        edges.entry(a).or_default().push(b);
        edges.entry(b).or_default().push(a);
        if let (Some(left), Some(right)) =
            (index.symbols.get(a.as_str()), index.symbols.get(b.as_str()))
            && left.kind == SymbolKind::Method
            && right.kind == SymbolKind::Method
            && left.location != right.location
        {
            for id in [a.as_str(), b.as_str()] {
                if inherited.insert(id) {
                    queue.push_back(id);
                }
            }
        }
    }
    while let Some(id) = queue.pop_front() {
        for &related in edges.get(id).into_iter().flatten() {
            #[cfg(test)]
            INHERITED_LINK_VISITS.with(|visits| visits.set(visits.get() + 1));
            if inherited.insert(related) {
                queue.push_back(related);
            }
        }
    }
    inherited
}

#[cfg(test)]
thread_local! {
    pub(super) static INHERITED_LINK_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Synthetic dispatch nodes have no declaration span. Anchor their evidence at
/// a checked incoming call, forwarding that site through nested target unions.
/// Each node is queued once and each outgoing edge is visited once.
fn dispatch_sites(snapshot: &Snapshot) -> HashMap<&str, Location> {
    let functions: HashMap<_, _> = snapshot
        .functions
        .iter()
        .map(|f| (f.id.as_str(), f))
        .collect();
    let mut sites = HashMap::new();
    let mut queue = std::collections::VecDeque::new();
    for call in snapshot.semantic.effect_calls.values().flatten() {
        if let Some(f) = functions.get(call.target.as_str())
            && super::checked::target_union(f.synthetic_kind)
            && !sites.contains_key(f.id.as_str())
        {
            sites.insert(f.id.as_str(), call.location.clone());
            queue.push_back(f.id.as_str());
        }
    }
    while let Some(id) = queue.pop_front() {
        for target in &functions[id].callees {
            if let Some(f) = functions.get(target.as_str())
                && super::checked::target_union(f.synthetic_kind)
                && !sites.contains_key(f.id.as_str())
            {
                sites.insert(f.id.as_str(), sites[id].clone());
                queue.push_back(f.id.as_str());
            }
        }
    }
    sites
}

fn attach_effect_reasons(
    operations: &mut [RawOperation],
    effects: &mut Vec<Reason>,
    module: &str,
    checked: bool,
) {
    effects.retain(|reason| {
        if reason.location.path != module {
            return true;
        }
        let index =
            operations.partition_point(|op| op.value.location.start <= reason.location.start);
        if let Some(op) = index.checked_sub(1).and_then(|i| operations.get_mut(i))
            && reason.location.end <= op.value.location.end
        {
            // The intrinsic join's failure/suspension bound is
            // discharged by the child proof below. Keep every
            // argument/child cause, and all other effect categories.
            if op.intrinsic_join_bound(reason)
                || (reason.code == "effect.panic"
                    && op.typed_no_panic_sites.contains(&reason.location))
            {
                // A callee summary must retain the same child evidence as its
                // local operations, without reintroducing the discharged ABI
                // bound. Child calls/arguments still propagate every hazard.
                return !checked;
            }
            if !op.value.reasons.iter().any(|old| old.code == reason.code) {
                op.value.reasons.push(reason.clone());
            }
        }
        true
    });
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
    checked: Option<&'a super::checked::Checked>,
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
            rewrite: None,
            typed_no_panic_sites: Vec::new(),
            immediate_join_sites: Vec::new(),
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
            if !write
                && (matches!(
                    symbol.kind,
                    SymbolKind::Function | SymbolKind::BuiltinFunction
                ) || (self.checked.is_some()
                    && symbol.kind == SymbolKind::Const
                    && symbol.ty.as_ref().is_some_and(|ty| self.immutable(ty))))
            {
                return;
            }
        }
        self.unknown_memory(op, span);
    }
    fn resolved_static_value(&self, expression: &Expr) -> bool {
        let span = expression.span();
        self.checked.is_some()
            && self.ty(expression).is_some_and(|ty| self.immutable(ty))
            && self
                .index
                .references_by_end
                .get(&(self.path, span.end))
                .into_iter()
                .flatten()
                .any(|reference| {
                    reference.location.start >= span.start
                        && self
                            .index
                            .symbols
                            .get(reference.target.as_str())
                            .is_some_and(|symbol| {
                                matches!(
                                    symbol.kind,
                                    SymbolKind::Const
                                        | SymbolKind::Function
                                        | SymbolKind::BuiltinFunction
                                        | SymbolKind::Method
                                )
                            })
                })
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
    fn immutable(&self, ty: &Type) -> bool {
        self.checked.map_or_else(
            || scalar(ty),
            |facts| super::checked::immutable_value(ty, &facts.immutable_types),
        )
    }
    fn lambda_operations(&mut self, lambda: &LambdaExpr) -> (Vec<RawOperation>, Span, usize) {
        match &lambda.body {
            LambdaBody::Block(block) => (
                block
                    .stmts
                    .iter()
                    .take(OP_LIMIT)
                    .enumerate()
                    .map(|(i, s)| self.statement(s, i))
                    .collect::<Vec<_>>(),
                block.span,
                block.stmts.len(),
            ),
            LambdaBody::Expr(expr) => {
                let mut op = self.empty(expr.span(), 0);
                self.expression(&mut op, expr);
                (vec![op], expr.span(), 1)
            }
        }
    }
    fn statement(&mut self, stmt: &Stmt, ordinal: usize) -> RawOperation {
        self.work.statements += 1;
        let mut op = self.empty(stmt.span(), ordinal);
        match stmt {
            Stmt::Let(s) => {
                self.value_expression(&mut op, &s.init, ordinal);
                self.binding(&mut op, s);
            }
            Stmt::Assign(s) => {
                self.expression(&mut op, &s.value);
                self.access(&mut op, s.span, true);
            }
            Stmt::Expr(s) => {
                if self.checked.is_some() {
                    self.value_expression(&mut op, &s.expr, ordinal);
                } else {
                    self.expression(&mut op, &s.expr);
                }
            }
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
                if self.checked.is_some() {
                    self.reason(&mut op, "progress.unknown", Certainty::Unknown, stmt.span());
                }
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
    /// Binding and discarded values have identical execution evidence. Only
    /// binding writes differ; neither result use nor statement syntax proves safety.
    fn value_expression(&mut self, op: &mut RawOperation, expression: &Expr, ordinal: usize) {
        let immediate = self.immediate_join(expression);
        let computation = immediate.unwrap_or(expression);
        if immediate.is_some() {
            op.value.kind = "immediate_join";
        }
        if self.checked.is_some() {
            self.expression(op, expression);
        } else {
            // Preserve the ordinary dependency-report model.
            self.expression(op, computation);
            if immediate.is_some() {
                op.immediate_join_sites
                    .push(location(self.path, expression.span()));
            }
        }
        op.value.result_type = self.ty(expression).cloned();
        let immutable_result = op
            .value
            .result_type
            .as_ref()
            .is_some_and(|ty| self.immutable(ty));
        if !immutable_result {
            self.unknown_memory(op, expression.span());
            self.reason(op, "cleanup.resource", Certainty::Policy, expression.span());
        }
        op.value.call = invocation(computation)
            && (immediate.is_some() || computation.spawn_keyword().is_none());
        let scalar_expression = !op.value.call
            && op
                .value
                .result_type
                .as_ref()
                .is_some_and(|ty| self.immutable(ty))
            && !op.barrier;
        if scalar_expression {
            op.value.kind = "scalar_binding";
        }
        if op.value.call || scalar_expression {
            op.value.execution = Some(CallExecution {
                model: if immediate.is_some() {
                    "immediate_join"
                } else if scalar_expression {
                    "scalar_expression"
                } else {
                    "call_result"
                },
                arguments: format!("o{ordinal}.arguments"),
                start: format!("o{ordinal}.start"),
                join: format!("o{ordinal}.join"),
                start_location: location(self.path, computation.span()),
                join_location: location(self.path, expression.span()),
            });
        }
        if self.checked.is_some() && invocation(computation) {
            op.rewrite = Some(super::suggest::CallSite {
                expression: location(self.path, expression.span()),
                call: location(self.path, computation.span()),
                spawn: computation
                    .spawn_keyword()
                    .map(|span| location(self.path, span)),
                immediate: immediate.is_some(),
            });
        }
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
        if self.checked.is_some()
            && let (Expr::MethodCall(method), Some(receiver)) = (expr, receiver)
            && self.ty(receiver).is_some_and(|ty| self.immutable(ty))
            && matches!(
                self.ty(receiver)
                    .and_then(|ty| crate::semantic::intrinsics::resolve_intrinsic(
                        ty,
                        &method.method,
                        args.len()
                    )),
                Some(
                    crate::semantic::intrinsics::Intrinsic::StringLen
                        | crate::semantic::intrinsics::Intrinsic::FrozenArrayLen
                )
            )
        {
            op.typed_no_panic_sites.push(location(self.path, span));
            return;
        }
        if matches!(expr, Expr::Call(_)) {
            let binding = self
                .index
                .references
                .get(&(self.path, span.start))
                .into_iter()
                .flatten()
                .find_map(|r| {
                    self.index
                        .symbols
                        .get(r.target.as_str())
                        .copied()
                        .filter(|s| matches!(s.kind, SymbolKind::Binding | SymbolKind::Parameter))
                });
            if let Some(binding) = binding {
                // Keep the binding read for dependency analysis. A shareable
                // callable with a complete target set needs no unknown capture;
                // target purity, panic and progress are checked by the graph.
                self.access(op, span, false);
                let complete = self.checked.is_some()
                    && self
                        .index
                        .calls
                        .get(&(self.owner, span.start, span.end))
                        .is_some_and(|calls| {
                            !calls.is_empty()
                                && calls.iter().all(|call| {
                                    call.fallback.is_empty()
                                        && (matches!(binding.ty, Some(Type::Fn(..)))
                                            || self
                                                .index
                                                .shareable_targets
                                                .contains(call.target.as_str()))
                                        && self
                                            .index
                                            .complete_indirect
                                            .contains(call.target.as_str())
                                })
                        });
                if complete {
                    // The opaque ABI bound is replaced by every resolved target's
                    // summary, including genuine target panic and progress hazards.
                    // Arguments are independently traversed; this is not a claim
                    // that the child itself cannot panic.
                    op.typed_no_panic_sites.push(location(self.path, span));
                }
                if !complete {
                    self.reason(op, "ownership.capture", Certainty::Unknown, span);
                    self.unknown_memory(op, span);
                }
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
            let certainty = if self.checked.is_some() && boundary == "effect.io" {
                Certainty::Known
            } else {
                Certainty::Unknown
            };
            self.reason(op, boundary, certainty, span);
            self.unknown_memory(op, span);
        }
        for argument in receiver.into_iter().chain(args.iter().map(|a| &a.expr)) {
            op.value.operands.push(location(self.path, argument.span()));
            match self.ty(argument) {
                Some(Type::Closure(..)) => {
                    self.reason(op, "ownership.capture", Certainty::Policy, argument.span())
                }
                Some(ty) if self.immutable(ty) => {}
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
        if self.checked.is_some()
            && self
                .index
                .references
                .get(&(self.path, span.start))
                .into_iter()
                .flatten()
                .filter_map(|reference| self.index.symbols.get(reference.target.as_str()))
                .any(|symbol| {
                    symbol.is_builtin()
                        && matches!(
                            crate::semantic::intrinsics::FreeBuiltin::from_name(&symbol.name),
                            Some(
                                crate::semantic::intrinsics::FreeBuiltin::Sleep
                                    | crate::semantic::intrinsics::FreeBuiltin::Yield
                            )
                        )
                })
        {
            return "sync.wait";
        }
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
            Some(O::Wait(_)) | Some(O::Timeout) => {
                if self.checked.is_some() {
                    "sync.wait"
                } else {
                    "progress.unknown"
                }
            }
            Some(O::IndirectCall) => "dispatch.incomplete",
            _ => "native.boundary",
        }
    }
    fn operator_effect(&self, op: &mut RawOperation, expression: &Expr) {
        let effect =
            crate::compiler_db::effects::operator_panic_effect(expression, self.ty(expression));
        if !effect.is_empty() {
            self.reason(
                op,
                "effect.panic",
                Certainty::MayConflict,
                expression.span(),
            );
        }
    }
    fn lambda_value(&self, op: &mut RawOperation, lambda: &LambdaExpr, expression: &Expr) {
        // Creation reads the compiler-resolved environment, not the invocation
        // body. Capture reads must remain visible to pair dependency analysis.
        if matches!(self.ty(expression), Some(Type::Fn(..)))
            && let Some(captures) = self
                .checked
                .and_then(|fact| fact.lambda_captures.get(&lambda.id))
        {
            for capture in captures {
                let symbol = self
                    .index
                    .capture_bindings
                    .get(&(self.path, capture.declaration_span, capture.name.as_str()))
                    .copied();
                if let Some(symbol) =
                    symbol.filter(|_| !capture.mutable && self.immutable(&capture.ty))
                {
                    if self.reference_params.contains(capture.name.as_str()) {
                        self.unknown_memory(op, lambda.span);
                        self.reason(op, "ownership.loan", Certainty::Policy, lambda.span);
                    }
                    op.value.footprint.reads.push(Access {
                        memory: symbol.id.clone(),
                        kind: if symbol.kind == SymbolKind::Parameter {
                            "parameter"
                        } else {
                            "local"
                        },
                        location: location(self.path, lambda.span),
                    });
                } else {
                    self.unknown_memory(op, lambda.span);
                    self.reason(op, "ownership.capture", Certainty::Unknown, lambda.span);
                }
            }
        } else {
            op.barrier = true;
            self.reason(op, "ownership.capture", Certainty::Policy, lambda.span);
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
            let immediate = self
                .checked
                .is_some()
                .then(|| self.immediate_join(e))
                .flatten();
            if immediate.is_some() {
                op.immediate_join_sites.push(location(self.path, e.span()));
            }
            let e = immediate.unwrap_or(e);
            let immediate = immediate.is_some()
                || (self.checked.is_none()
                    && op.value.kind == "immediate_join"
                    && e.span() == root.span());
            match e {
                Expr::String(..) if self.checked.is_some() => {}
                Expr::Integer(..) | Expr::Char(..) | Expr::Float(..) | Expr::Bool(..) => {}
                Expr::Var(_, s, _) => self.access(op, *s, false),
                Expr::Binary(b) => {
                    // The rewrite preserves an argument's complete expression.
                    // Its short-circuit edges stay inside that argument; the
                    // outer adjacent calls remain unconditional. Visit both
                    // operands below so hazards never disappear with this rule.
                    if matches!(b.op, BinOp::And | BinOp::Or)
                        && !(self.checked.is_some()
                            && matches!(self.ty(&b.lhs), Some(Type::Bool))
                            && matches!(self.ty(&b.rhs), Some(Type::Bool)))
                    {
                        op.barrier = true;
                        self.reason(op, "control.branch", Certainty::Policy, b.span);
                    }
                    let immutable_comparison = self.checked.is_some()
                        && matches!(
                            b.op,
                            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
                        )
                        && matches!(self.ty(e), Some(Type::Bool))
                        && self.ty(&b.lhs).is_some_and(|ty| self.immutable(ty))
                        && self.ty(&b.rhs).is_some_and(|ty| self.immutable(ty));
                    if !immutable_comparison
                        && (!self.ty(&b.lhs).is_some_and(scalar)
                            || !self.ty(&b.rhs).is_some_and(scalar))
                    {
                        self.unknown_memory(op, b.span);
                    }
                    if self.checked.is_some() {
                        self.operator_effect(op, e);
                    } else {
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
                    }
                    stack.push(&b.rhs);
                    stack.push(&b.lhs);
                }
                Expr::Unary(u) => {
                    if self.checked.is_some() {
                        self.operator_effect(op, e);
                    } else if !matches!(u.op, UnaryOp::Not) {
                        self.reason(op, "effect.panic", Certainty::MayConflict, u.span);
                    }
                    stack.push(&u.expr);
                }
                Expr::Call(c) => {
                    self.call(op, e, &c.args, None, immediate);
                    stack.extend(c.args.iter().rev().map(|a| &a.expr));
                }
                Expr::StaticCall(c)
                    if c.is_bare_member() && c.spawn.is_none() && self.resolved_static_value(e) => {
                }
                Expr::StaticField(_) if self.resolved_static_value(e) => {}
                Expr::StaticCall(c) => {
                    self.call(op, e, &c.args, None, immediate);
                    stack.extend(c.args.iter().rev().map(|a| &a.expr));
                }
                Expr::MethodCall(c) => {
                    self.call(op, e, &c.args, Some(&c.object), immediate);
                    stack.extend(c.args.iter().rev().map(|a| &a.expr));
                    stack.push(&c.object);
                }
                Expr::Print(v, _, s, _) => {
                    op.barrier = true;
                    self.reason(op, "effect.io", Certainty::Known, *s);
                    stack.push(v);
                }
                Expr::FieldAccess(object, ..)
                    if self.checked.is_some()
                        && self.ty(object).is_some_and(|ty| self.immutable(ty)) =>
                {
                    stack.push(object);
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
                Expr::Lambda(lambda) => self.lambda_value(op, lambda, e),
                // These branches are inside the preserved argument, not around
                // the candidate call. Inspect every path, including guards.
                Expr::Ternary(t) if self.checked.is_some() => {
                    stack.push(&t.else_expr);
                    stack.push(&t.then_expr);
                    stack.push(&t.condition);
                }
                Expr::Match(m) if self.checked.is_some() => {
                    if !self.ty(&m.scrutinee).is_some_and(|ty| self.immutable(ty)) {
                        self.unknown_memory(op, m.scrutinee.span());
                    }
                    for arm in m.arms.iter().rev() {
                        match &arm.body {
                            MatchBody::Expr(body) => stack.push(body),
                            MatchBody::Block(_) => {
                                op.barrier = true;
                                self.reason(op, "control.branch", Certainty::Policy, arm.span);
                                self.unknown_memory(op, arm.span);
                            }
                        }
                        stack.extend(arm.guard.iter().rev().map(Guard::expr));
                    }
                    stack.push(&m.scrutinee);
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
