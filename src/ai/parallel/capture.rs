use crate::parser::ast::ExprKind;
mod control;
mod maps;
mod scopes;
use super::regions::{Footprint as Regions, Root};
use super::*;
use crate::{
    ai::{Location, Snapshot, SymbolKind},
    diagnostics::Span,
    parser::ast::*,
};
use anyhow::{Context, Result};
pub(super) use maps::MapSite;
use std::collections::{BTreeMap, HashMap};

#[derive(Clone, Copy)]
struct Invocation<'a> {
    expr: &'a Expr,
    args: &'a [CallArg],
    receiver: Option<&'a Expr>,
    immediate: bool,
    retain_arguments: bool,
}
enum ExpressionStep<'a> {
    Visit(&'a Expr),
    Block(&'a Block),
    Argument(&'a Expr, bool),
    Invoke(Invocation<'a>),
}
impl<'a> Invocation<'a> {
    fn schedule(self, stack: &mut Vec<ExpressionStep<'a>>) {
        stack.push(ExpressionStep::Invoke(self));
        for arg in self.args.iter().rev() {
            stack.push(ExpressionStep::Argument(
                &arg.expr,
                !matches!(arg.mode, CallArgMode::Value),
            ));
            stack.push(ExpressionStep::Visit(&arg.expr));
        }
        if let Some(receiver) = self.receiver {
            stack.push(ExpressionStep::Argument(receiver, false));
            // A constructor receiver denotes its new allocation, not another
            // evaluation of the entire New expression.
            if !matches!(
                self.expr,
                Expr {
                    kind: ExprKind::New { .. },
                    ..
                }
            ) {
                stack.push(ExpressionStep::Visit(receiver));
            }
        }
    }
}
#[cfg(test)]
thread_local! {
    pub(super) static PRIVATE_ROOT_FINALIZATIONS: std::cell::RefCell<Vec<(usize, usize, usize)>> = const { std::cell::RefCell::new(Vec::new()) };
    pub(super) static ARGUMENT_SNAPSHOTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Invalidations and discarded logical entries (persistent nodes may be shared).
    pub(super) static ROOT_INVALIDATIONS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

#[derive(Clone)]
pub(super) struct Call {
    /// The outer invocation runs in the proposed task; nested calls evaluate in the parent.
    pub task_body: bool,
    /// Checked instantiated result type, including generic call substitutions.
    pub immutable_result: bool,
    pub target: String,
    pub arguments: Vec<Root>,
    pub location: Location,
}
#[derive(Clone)]
pub(super) struct RawOperation {
    pub joined_handle: Option<String>,
    pub starts_task: bool,
    pub value: Operation,
    pub regions: Regions,
    // Potential slot replacement is diagnostic evidence even when pointee identity is unknown.
    pub reference_writes: HashMap<String, Location>,
    pub cost: usize,
    pub calls: Vec<Call>,
    pub barrier: bool,
    pub finite: bool,
    pub repeated: bool,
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
    pub maps: Vec<MapSite>,
    pub operations: Vec<RawOperation>,
    pub nonretaining: bool,
    pub location: Location,
    pub scalar_result: bool,
    pub exhausted: bool,
    pub total_statements: usize,
    pub selectable: bool,
    pub effects: Vec<Reason>,
    pub inherited_contracts: bool,
}
struct Index<'a> {
    nonretaining_targets: std::collections::HashSet<&'a str>,
    mutable_captures: std::collections::HashSet<&'a str>,
    complete_indirect: std::collections::HashSet<&'a str>,
    shareable_targets: std::collections::HashSet<&'a str>,
    noncapturing_targets: std::collections::HashSet<&'a str>,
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
            nonretaining_targets: checked
                .into_iter()
                .flatten()
                .filter_map(|(id, fact)| fact.nonretaining.then_some(id.as_str()))
                .collect(),
            mutable_captures: Default::default(),
            noncapturing_targets: checked
                .into_iter()
                .flatten()
                .filter_map(|(id, fact)| fact.noncapturing_callable.then_some(id.as_str()))
                .collect(),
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
                if capture.mutable
                    && let Some(symbol) = this.capture_bindings.get(&(
                        function.module.as_str(),
                        capture.declaration_span,
                        capture.name.as_str(),
                    ))
                {
                    this.mutable_captures.insert(symbol.id.as_str());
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
        Expr {
            kind: ExprKind::Call { .. },
            ..
        }
        | Expr {
            kind: ExprKind::MethodCall { .. },
            ..
        } => true,
        Expr {
            kind: ExprKind::StaticCall { data: call },
            span: _call_span,
            ..
        } => !call.is_bare_member(_call_span.to_owned()),
        _ => false,
    }
}
pub(super) struct Scope {
    pub body: Body,
    pub kind: &'static str,
    pub restrictions: Vec<Reason>,
}

pub(super) struct Captured {
    pub costs: super::cost::Estimates,
    pub scopes: HashMap<String, Vec<Scope>>,
    pub bodies: HashMap<String, Body>,
    pub work: Work,
    pub scoped: super::contracts::ScopedRestrictions,
}
pub(super) fn capture_mode(
    frontend: &crate::Frontend,
    snapshot: &Snapshot,
    checked: Option<&HashMap<String, super::checked::Checked>>,
    nested: bool,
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
    let mut cost_program = super::cost::Program::default();
    let mut nested_scopes = HashMap::new();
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
        let mut add = |block: &Block, result: &Type, params: &[Param], receiver: bool| {
            let Some(function) = ids.get(&block.id) else {
                return;
            };
            if bodies.contains_key(&function.id) {
                return;
            }
            cost_program.add(&function.id, block, params, receiver, |span| {
                let calls = index
                    .calls
                    .get(&(function.id.as_str(), span.start, span.end))?;
                let [call] = calls.as_slice() else {
                    return None;
                };
                (call.fallback.is_empty() && call.indirect.is_none()).then(|| call.target.clone())
            });
            let mut builder = Builder::new(
                &index,
                function,
                checked.and_then(|facts| facts.get(&function.id)),
                &mut work,
            );
            builder.reference_params = params
                .iter()
                .filter(|p| !matches!(p.mode, ParamMode::Value))
                .map(|p| p.name.as_str())
                .collect();
            builder.readonly_loan_parameters = params
                .iter()
                .filter(|p| {
                    matches!(p.mode, ParamMode::Value) && !p.sending && builder.readonly_loan(&p.ty)
                })
                .map(|p| p.name.as_str())
                .collect();
            builder.parameters = params
                .iter()
                .enumerate()
                .map(|(i, p)| (p.name.as_str(), i + usize::from(receiver)))
                .chain(receiver.then_some(("self", 0)))
                .collect();
            let mut operations = builder.block_operations(block);
            builder.finalize_private_roots(&mut operations);
            let maps = builder.map_sites(block);
            let exhausted = block.stmts.len() > OP_LIMIT
                || builder.expressions >= EXPR_LIMIT
                || builder.budget_exhausted;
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
            if nested {
                nested_scopes.insert(function.id.clone(), builder.scopes(block));
            }
            builder.work.bodies += 1;
            bodies.insert(
                function.id.clone(),
                Body {
                    maps,
                    nonretaining: builder.checked.is_some_and(|f| f.nonretaining),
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
                Item::Function(f) => add(&f.body, &f.return_type, &f.params, false),
                Item::Class(c) => {
                    for ctor in &c.constructors {
                        add(&ctor.body, &Type::Void, &ctor.params, true);
                    }
                    for m in &c.methods {
                        add(&m.body, &m.return_type, &m.params, !m.is_static());
                    }
                }
                Item::Interface(i) => {
                    for m in &i.methods {
                        if let Some(body) = &m.default_body {
                            add(body, &m.return_type, &m.params, true);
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
                let mut builder = Builder::new(&index, function, Some(fact), &mut work);
                let (mut operations, span, total) = builder.lambda_operations(lambda.kind);
                builder.finalize_private_roots(&mut operations);
                let mut effects = effect_reasons(snapshot, function);
                attach_effect_reasons(&mut operations, &mut effects, &function.module, true);
                let exhausted = total > OP_LIMIT
                    || builder.expressions >= EXPR_LIMIT
                    || builder.budget_exhausted;
                builder.work.bodies += 1;
                bodies.insert(
                    function.id.clone(),
                    Body {
                        maps: Vec::new(),
                        nonretaining: fact.nonretaining,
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
        costs: cost_program.estimate(),
        scopes: nested_scopes,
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
            task_body: true,
            immutable_result: false,
            target: target.clone(),
            arguments: Vec::new(),
            location: at.clone(),
        })
        .collect();

    Body {
        maps: Vec::new(),
        nonretaining: false,
        operations: vec![RawOperation {
            joined_handle: None,
            starts_task: false,
            value,
            regions: Regions::default(),
            reference_writes: HashMap::new(),
            cost: 0,
            calls,
            barrier: f.unknown,
            finite: true,
            repeated: false,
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
    readonly_loan_parameters: std::collections::HashSet<&'a str>,
    roots: im::HashMap<String, Root>,
    array_lengths: im::HashMap<Root, usize>,
    escaped_roots: im::HashSet<Root>,
    captured_bindings: im::HashSet<String>,
    active_loops: im::Vector<Span>,
    loop_writes: HashMap<String, std::collections::BTreeSet<usize>>,
    array_mutations: std::collections::BTreeSet<usize>,
    loop_hazards: std::collections::BTreeSet<usize>,
    conditional: bool,
    scope_mode: bool,
    parameters: HashMap<&'a str, usize>,
    expressions: usize,
    statements: usize,
    budget_exhausted: bool,
    work: &'a mut Work,
}
impl<'a, 'b> Builder<'a, 'b> {
    fn new(
        index: &'a Index<'b>,
        function: &'a crate::ai::Function,
        checked: Option<&'a super::checked::Checked>,
        work: &'a mut Work,
    ) -> Self {
        Self {
            checked,
            index,
            owner: &function.id,
            path: &function.module,
            reference_params: Default::default(),
            readonly_loan_parameters: Default::default(),
            roots: im::HashMap::new(),
            array_lengths: im::HashMap::new(),
            escaped_roots: Default::default(),
            captured_bindings: Default::default(),
            conditional: false,
            scope_mode: false,
            active_loops: im::Vector::new(),
            loop_writes: HashMap::new(),
            array_mutations: Default::default(),
            loop_hazards: Default::default(),
            parameters: HashMap::new(),
            expressions: 0,
            statements: 0,
            budget_exhausted: false,
            work,
        }
    }
}
impl Builder<'_, '_> {
    fn empty(&self, span: Span, ordinal: usize) -> RawOperation {
        RawOperation {
            joined_handle: None,
            starts_task: false,
            regions: Regions::default(),
            reference_writes: HashMap::new(),
            cost: 0,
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
            repeated: false,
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
    fn access(&self, op: &mut RawOperation, span: Span, write: bool, address: bool) {
        let reference = self
            .index
            .references
            .get(&(self.path, span.start))
            .and_then(|refs| refs.iter().find(|r| r.location.end <= span.end));
        let symbol = reference.and_then(|r| self.index.symbols.get(r.target.as_str()).copied());
        if let (Some(reference), Some(symbol)) = (reference, symbol) {
            if matches!(symbol.kind, SymbolKind::Binding | SymbolKind::Parameter) {
                if !address
                    && symbol.kind == SymbolKind::Parameter
                    && self.reference_params.contains(symbol.name.as_str())
                {
                    if self.checked.is_some() {
                        let root = self
                            .parameters
                            .get(symbol.name.as_str())
                            .map_or(Root::Unknown, |i| Root::Parameter(*i));
                        let accesses = if write {
                            &mut op.regions.writes
                        } else {
                            &mut op.regions.reads
                        };
                        accesses
                            .entry(root)
                            .or_insert_with(|| reference.location.clone());
                    } else {
                        self.unknown_memory(op, span);
                        self.reason(op, "ownership.loan", Certainty::Policy, span);
                    }
                }
                let access = Access {
                    memory: symbol.id.clone(),
                    kind: if address {
                        "address"
                    } else if symbol.kind == SymbolKind::Parameter {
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
                                symbol.details.is_const
                                    || matches!(
                                        symbol.kind,
                                        SymbolKind::Const
                                            | SymbolKind::Function
                                            | SymbolKind::BuiltinFunction
                                            | SymbolKind::Method
                                    )
                            })
                })
    }
    fn symbol(&self, expression: &Expr) -> Option<&crate::ai::symbols::Symbol> {
        let Expr {
            kind: ExprKind::Var { .. },
            span,
            ..
        } = expression
        else {
            return None;
        };
        self.index
            .references
            .get(&(self.path, span.start))?
            .iter()
            .find_map(|r| self.index.symbols.get(r.target.as_str()).copied())
    }
    fn implicit_receiver(&self, expression: &Expr) -> bool {
        // `self` is a reserved, immutable receiver binding. Generated standard
        // method bodies retain checked types but need not export source symbols.
        // Lambda bodies have no receiver parameter and must prove their captures.
        self.checked.is_some()
            && self.parameters.get("self") == Some(&0)
            && matches!(&expression.kind, ExprKind::Var { name } if name == "self")
    }
    fn root(&self, expression: &Expr, reference: bool) -> Root {
        // Object-valued references can change pointees during later argument
        // evaluation. A pre-evaluation value root is not a reference-slot proof.
        if reference && !self.ty(expression).is_some_and(|ty| self.immutable(ty)) {
            return Root::Unknown;
        }
        if reference
            && let Expr {
                kind: ExprKind::FieldAccess { object, field },
                ..
            } = expression
            && self.ty(expression).is_some_and(|ty| self.immutable(ty))
        {
            return self.root(object, false).field(field);
        }
        if reference
            && let ExprKind::Index { array, index } = &expression.kind
            && self.ty(expression).is_some_and(|ty| self.immutable(ty))
        {
            return self.root(array, false).index(Self::constant_index(index));
        }
        // A copied immutable value has no mutable pointee identity. Reference
        // arguments above still identify their slots, and expression evaluation
        // independently records reads through reference parameters.
        if !reference && self.ty(expression).is_some_and(|ty| self.immutable(ty)) {
            return Root::Immutable;
        }
        if self.implicit_receiver(expression) {
            return Root::Parameter(0);
        }
        if !reference && self.fresh(expression) {
            return Root::Fresh(
                format!("{}:allocation:{}", self.owner, expression.span().start),
                self.active_loops.back().map(|span| span.start),
            );
        }
        if let Some(symbol) = self.symbol(expression) {
            if self.loop_rebound(symbol)
                || self.captured_bindings.contains(&symbol.id)
                || self.scope_mode && self.index.mutable_captures.contains(symbol.id.as_str())
            {
                return Root::Unknown;
            }
            // Immutable values can still occupy distinct mutable reference slots.
            // The slot is not the identity of the value currently stored in it.
            if reference
                && self.ty(expression).is_some_and(|ty| self.immutable(ty))
                && (symbol.kind == SymbolKind::Binding
                    || symbol.kind == SymbolKind::Parameter
                        && !self.reference_params.contains(symbol.name.as_str()))
            {
                return Root::Stack(symbol.id.clone());
            }
            if let Some(root) = self.roots.get(&symbol.id) {
                return if self.escaped_roots.contains(root) {
                    Root::Unknown
                } else {
                    root.clone()
                };
            }
            if symbol.kind == SymbolKind::Parameter {
                return self
                    .parameters
                    .get(symbol.name.as_str())
                    .map_or(Root::Unknown, |i| {
                        if self.readonly_loan_parameters.contains(symbol.name.as_str()) {
                            Root::ReadOnlyParameter(*i)
                        } else {
                            Root::Parameter(*i)
                        }
                    });
            }
        }
        if !reference && self.ty(expression).is_some_and(|ty| self.immutable(ty)) {
            Root::Immutable
        } else {
            Root::Unknown
        }
    }
    fn constant_index(index: &Expr) -> Option<i128> {
        if let ExprKind::Integer { value } = index.kind {
            Some(value)
        } else {
            None
        }
    }
    fn bounded_index(&self, array: &Expr, index: &Expr) -> bool {
        let root = self.root(array, false);
        Self::constant_index(index)
            .and_then(|i| usize::try_from(i).ok())
            .zip(self.array_lengths.get(&root))
            .is_some_and(|(i, len)| i < *len)
    }
    fn indexed_access(
        &self,
        op: &mut RawOperation,
        array: &Expr,
        index: &Expr,
        span: Span,
        write: bool,
    ) {
        self.indexed_root_access(op, self.root(array, false), index, span, write);
    }
    fn indexed_root_access(
        &self,
        op: &mut RawOperation,
        owner: Root,
        index: &Expr,
        span: Span,
        write: bool,
    ) {
        let constant = Self::constant_index(index);
        let bounded = constant
            .and_then(|i| usize::try_from(i).ok())
            .zip(self.array_lengths.get(&owner))
            .is_some_and(|(i, len)| i < *len);
        let accesses = if write {
            &mut op.regions.writes
        } else {
            &mut op.regions.reads
        };
        accesses
            .entry(owner.index(constant))
            .or_insert_with(|| location(self.path, span));
        if !bounded {
            self.reason(op, "effect.panic", Certainty::MayConflict, span);
        }
    }
    fn value_map(&self, ty: &Type) -> bool {
        let Type::Generic(name, args) = ty else {
            return false;
        };
        crate::semantic::builtin_types::resolve_name(name)
            == Some(crate::semantic::builtin_types::BuiltinTypeId::Map)
            && args.len() == 2
            && args.iter().all(|ty| self.immutable(ty))
    }
    fn finalize_private_roots(&mut self, operations: &mut [RawOperation]) {
        #[cfg(test)]
        PRIVATE_ROOT_FINALIZATIONS.with(|counts| {
            counts.borrow_mut().push((
                self.roots.len(),
                self.escaped_roots.len(),
                operations
                    .iter()
                    .map(|op| {
                        op.regions.reads.len()
                            + op.regions.writes.len()
                            + op.calls
                                .iter()
                                .map(|call| call.arguments.len())
                                .sum::<usize>()
                    })
                    .sum(),
            ))
        });
        // Escape is a whole-body property: earlier accesses must not disappear
        // when a later alias escapes. Bound the retained provenance frontier.
        let overflow = self.roots.len() > 256 || self.escaped_roots.len() > 256;
        if !overflow && self.escaped_roots.is_empty() {
            return;
        }
        for op in operations {
            let mut escaped = overflow;
            for accesses in [&mut op.regions.reads, &mut op.regions.writes] {
                let old = std::mem::take(accesses);
                for (root, at) in old {
                    self.work.region_access_visits += 1;
                    let external =
                        root.private() && (overflow || self.escaped_roots.contains(root.owner()));
                    escaped |= external;
                    accesses
                        .entry(if external { Root::Unknown } else { root })
                        .or_insert(at);
                }
            }
            for call in &mut op.calls {
                for root in &mut call.arguments {
                    self.work.region_access_visits += 1;
                    if root.private() && (overflow || self.escaped_roots.contains(root.owner())) {
                        *root = Root::Unknown;
                        escaped = true;
                    }
                }
            }
            if escaped {
                op.value.footprint.complete = false;
                op.value.reasons.push(Reason::new(
                    if overflow {
                        "analysis.budget"
                    } else {
                        "ownership.capture"
                    },
                    Certainty::Unknown,
                    op.value.location.clone(),
                ));
            }
        }
        self.budget_exhausted |= overflow;
    }
    fn fresh(&self, expression: &Expr) -> bool {
        if self
            .checked
            .is_some_and(|facts| facts.fresh_storage_calls.contains(&expression.id()))
        {
            return true;
        }
        if let ExprKind::MethodCall { data: method } = &expression.kind
            && let Some(intrinsic) = self
                .checked
                .and_then(|fact| fact.builtin_calls.get(&expression.id()))
            && super::builtins::summary(*intrinsic).is_some()
            && intrinsic.storage_effect().1
            && std::iter::once(&method.object)
                .chain(method.args.iter().map(|a| &a.expr))
                .all(|e| self.ty(e).is_some_and(|ty| self.immutable(ty)))
        {
            // Fresh aggregate storage may share its elements only with immutable
            // inputs (e.g. String.split). Mutable payloads keep unknown ownership.
            return true;
        }
        if self.checked.is_some()
            && let ExprKind::ArrayLiteral { elements } = &expression.kind
        {
            return elements
                .iter()
                .all(|e| self.ty(e).is_some_and(|ty| self.immutable(ty)));
        }
        matches!(
            expression,
            Expr {
                kind: ExprKind::New { .. },
                ..
            }
        ) && self
            .ty(expression)
            .is_some_and(|ty| self.checked.is_some_and(|f| f.fresh_types.contains_key(ty)))
    }
    fn region_access(&self, op: &mut RawOperation, object: &Expr, field: &str, write: bool) {
        let root = self.root(object, false).field(field);
        let at = location(self.path, object.span());
        let accesses = if write {
            &mut op.regions.writes
        } else {
            &mut op.regions.reads
        };
        accesses.entry(root).or_insert(at);
    }
    fn invalidate_roots(&mut self) {
        #[cfg(test)]
        ROOT_INVALIDATIONS.with(|counts| {
            let (invalidations, entries) = counts.get();
            counts.set((invalidations + 1, entries + self.roots.len()));
        });
        // Persistent snapshots share unchanged trie nodes. Dropping a snapshot
        // never scans retained sparse capacity. The test counter charges entries.
        self.roots = im::HashMap::new();
        self.array_lengths = im::HashMap::new();
    }
    fn invalidate_captures(
        &mut self,
        _lambda_id: crate::parser::ast::ExprId,
        _lambda: &LambdaExpr,
    ) -> bool {
        let Some(captures) = self
            .checked
            .and_then(|f| f.lambda_captures.get(&_lambda_id.to_owned()))
        else {
            return false;
        };
        let mut unknown_capture = false;
        for capture in captures {
            if let Some(symbol) = self.index.capture_bindings.get(&(
                self.path,
                capture.declaration_span,
                capture.name.as_str(),
            )) {
                if capture.mutable {
                    self.captured_bindings.insert(symbol.id.clone());
                }
                if let Some(root) = self.roots.get(&symbol.id) {
                    unknown_capture |= matches!(root, Root::Unknown);
                    self.escaped_roots.insert(root.clone());
                }
            }
        }
        if unknown_capture {
            // Capturing an unknown replacement can retain any of its aliases.
            // Drop the table once, avoiding repeated scans of retained capacity.
            self.invalidate_roots();
        }
        true
    }
    fn binding(&mut self, op: &mut RawOperation, stmt: &LetStmt) {
        let found = self.index.declarations.get(self.path).and_then(|ds| {
            ds.range(stmt.span.start..=stmt.init.span().start)
                .flat_map(|(_, values)| values)
                .find(|s| s.name == stmt.name && s.kind == SymbolKind::Binding)
        });
        if let Some(symbol) = found {
            let root = if self.fresh(&stmt.init) {
                Root::Fresh(
                    symbol.id.clone(),
                    self.active_loops.back().map(|span| span.start),
                )
            } else {
                self.root(&stmt.init, false)
            };
            if root.private()
                && let ExprKind::ArrayLiteral { elements } = &stmt.init.kind
            {
                self.array_lengths.insert(root.clone(), elements.len());
            }
            if root.private() || !symbol.ty.as_ref().is_some_and(|ty| self.immutable(ty)) {
                self.roots.insert(symbol.id.clone(), root);
            }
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
    fn assignment(&mut self, stmt: &AssignStmt) {
        let symbol = self
            .index
            .references
            .get(&(self.path, stmt.span.start))
            .into_iter()
            .flatten()
            .filter_map(|r| self.index.symbols.get(r.target.as_str()).copied())
            .find(|s| s.name == stmt.name);
        let Some(symbol) = symbol else {
            return;
        };
        self.loop_writes
            .entry(symbol.id.clone())
            .or_default()
            .insert(stmt.span.start);
        // A reference parameter names caller storage, not a local binding version.
        if symbol.kind != SymbolKind::Binding {
            return;
        }
        let root = if self.conditional {
            Root::Unknown
        } else {
            self.root(&stmt.value, false)
        };
        if self.captured_bindings.contains(&symbol.id) {
            self.escaped_roots.insert(root.owner().clone());
        }
        if root.private()
            && let ExprKind::ArrayLiteral { elements } = &stmt.value.kind
        {
            self.array_lengths.insert(root.clone(), elements.len());
        }
        self.roots.insert(symbol.id.clone(), root);
    }
    fn loop_loan_provenance(&self, op: &mut RawOperation, root: &Root, span: Span) {
        let current = self.active_loops.back().map(|span| span.start);
        let certainty = match root.owner() {
            Root::Fresh(_, origin) if *origin != current => Certainty::Policy,
            Root::Parameter(_) | Root::ReadOnlyParameter(_) if current.is_some() => {
                Certainty::Policy
            }
            Root::Unknown if current.is_some() => Certainty::Unknown,
            _ => return,
        };
        // This restricts a proposed spawn, not the ordinary callee's effects.
        // The root is the argument-evaluation snapshot, including its origin.
        self.reason(op, "rewrite.loan-loop", certainty, span);
    }

    fn shared_loan_provenance(&self, op: &mut RawOperation, argument: &Expr) {
        let fact = self.checked.and_then(|f| f.array_loans.get(&argument.id()));
        if fact == Some(&None) {
            return;
        }
        let witness = fact.copied().flatten().unwrap_or(argument.span());
        // This restricts a proposed task, not the effects of the ordinary call.
        self.reason(op, "ownership.capture", Certainty::Policy, witness);
        if let Some(reason) = op
            .value
            .reasons
            .iter_mut()
            .find(|reason| reason.code == "ownership.capture")
        {
            reason.detail = Some(
                "Shared task loan conflicts with borrowed or retained storage in this function."
                    .into(),
            );
            reason.origin = Some(location(self.path, argument.span()));
        }
    }

    fn readonly_loan(&self, ty: &Type) -> bool {
        // Reuse spawn's checked Send/loan eligibility for every collection and
        // object; the ordered ownership facts still decide overlap safety.
        self.checked
            .is_some_and(|facts| facts.loan_types.contains(ty))
    }
    fn immutable(&self, ty: &Type) -> bool {
        self.checked.map_or_else(
            || scalar(ty),
            |facts| super::checked::immutable_value(ty, &facts.immutable_types),
        )
    }
    fn block_operations(&mut self, block: &Block) -> Vec<RawOperation> {
        self.prepare_loops(block);
        let mut operations = Vec::new();
        let mut terminated = false;
        for statement in block.stmts.iter().take(OP_LIMIT) {
            let mut operation = self.statement(statement, operations.len());
            if terminated {
                operation.barrier = true;
                operation.value.call = false;
                operation.value.kind = "unreachable";
                self.reason(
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
        operations
    }
    fn lambda_operations(&mut self, lambda: &LambdaExpr) -> (Vec<RawOperation>, Span, usize) {
        match &lambda.body {
            LambdaBody::Block(block) => {
                (self.block_operations(block), block.span, block.stmts.len())
            }
            LambdaBody::Expr(expr) => {
                let mut op = self.empty(expr.span(), 0);
                self.expression(&mut op, expr);
                (vec![op], expr.span(), 1)
            }
        }
    }
    fn statement(&mut self, stmt: &Stmt, ordinal: usize) -> RawOperation {
        let mut op = self.empty(stmt.span(), ordinal);
        self.statement_into(&mut op, stmt, ordinal);
        if op.value.call && op.value.kind == "computation" {
            op.value.kind = "ordinary_call";
        }
        op
    }
    fn statement_into(&mut self, op: &mut RawOperation, stmt: &Stmt, ordinal: usize) {
        if self.statements >= OP_LIMIT {
            self.budget_exhausted = true;
            self.reason(op, "analysis.budget", Certainty::Unknown, stmt.span());
            self.unknown_memory(op, stmt.span());
            return;
        }
        self.statements += 1;
        self.work.statements += 1;
        let precise_capture = if let Stmt::Let(s) = stmt
            && let Expr {
                kind: ExprKind::Lambda { data: lambda },

                id: _lambda_id,
                ..
            } = &s.init
        {
            self.invalidate_captures(_lambda_id.to_owned(), lambda)
        } else {
            false
        };
        match stmt {
            Stmt::Let(s) => {
                self.value_expression(op, &s.init, ordinal);
                self.binding(op, s);
            }
            Stmt::Assign(s) => {
                self.expression(op, &s.value);
                self.access(op, s.span, true, false);
                if self.checked.is_some() {
                    self.assignment(s);
                }
            }
            Stmt::IndexAssign(s)
                if self.checked.is_some()
                    && self.ty(&s.value).is_some_and(|ty| self.immutable(ty)) =>
            {
                self.expression(op, &s.array);
                let owner = self.root(&s.array, false);
                self.expression(op, &s.index);
                self.expression(op, &s.value);
                self.indexed_root_access(op, owner, &s.index, s.span, true);
            }
            Stmt::FieldAssign(s)
                if self.checked.is_some()
                    && self.ty(&s.value).is_some_and(|ty| self.immutable(ty)) =>
            {
                // Lowering evaluates the receiver before the value. Preserve
                // that identity when the value rebinds the receiver's variable.
                self.expression(op, &s.object);
                let root = self.root(&s.object, false).field(&s.field);
                self.expression(op, &s.value);
                op.regions
                    .writes
                    .entry(root)
                    .or_insert_with(|| location(self.path, s.object.span()));
            }
            Stmt::Expr(s) => {
                if self.checked.is_some() {
                    self.value_expression(op, &s.expr, ordinal);
                } else {
                    self.expression(op, &s.expr);
                }
            }
            Stmt::Return(s) => {
                if let Some(e) = &s.value {
                    self.expression(op, e);
                }
                op.barrier = true;
                self.reason(op, "control.exit", Certainty::Policy, s.span);
            }
            Stmt::If(_) | Stmt::While(_) | Stmt::For(_)
                if self.checked.is_some() && !self.scope_mode =>
            {
                self.structured(op, stmt, ordinal);
            }
            Stmt::If(_) => {
                op.barrier = true;
                op.finite = false;
                self.reason(op, "control.branch", Certainty::Policy, stmt.span());
                self.unknown_memory(op, stmt.span());
            }
            Stmt::While(_) | Stmt::For(_) => {
                op.barrier = true;
                op.finite = false;
                self.reason(op, "control.loop", Certainty::Policy, stmt.span());
                if self.checked.is_some() {
                    self.reason(op, "progress.unknown", Certainty::Unknown, stmt.span());
                }
                if let Stmt::While(loop_) = stmt
                    && let Some(Stmt::Lock(lock)) = loop_.body.stmts.first()
                    && lock.walk
                {
                    self.reason(op, "sync.lock", Certainty::Policy, lock.span);
                }
                self.unknown_memory(op, stmt.span());
            }
            Stmt::Break(_) | Stmt::Continue(_) => {
                op.barrier = true;
                self.reason(op, "control.exit", Certainty::Policy, stmt.span());
            }
            Stmt::Defer(_) => {
                op.barrier = true;
                self.reason(op, "cleanup.defer", Certainty::Policy, stmt.span());
                self.unknown_memory(op, stmt.span());
            }
            Stmt::Lock(_) => {
                op.barrier = true;
                self.reason(op, "sync.lock", Certainty::Policy, stmt.span());
                self.unknown_memory(op, stmt.span());
            }
            _ => {
                self.unknown_memory(op, stmt.span());
            }
        }
        // Unsupported control/storage can hide alias escape or rebinding. Future
        // declarations may establish new freshness; prior identities cannot.
        if self.checked.is_some()
            && !op.value.footprint.complete
            && !precise_capture
            && !matches!(stmt, Stmt::Let(s) if self.fresh(&s.init) || matches!(s.init, Expr { kind: ExprKind::Var { .. }, .. }))
        {
            if self.scope_mode {
                self.loop_hazards.insert(stmt.span().start);
            }
            self.invalidate_roots();
        }
    }
    /// Binding and discarded values have identical execution evidence. Only
    /// binding writes differ; neither result use nor statement syntax proves safety.
    fn value_expression(&mut self, op: &mut RawOperation, expression: &Expr, ordinal: usize) {
        if let ExprKind::MethodCall { data: call } = &expression.kind
            && call.args.is_empty()
            && self.ty(&call.object).is_some_and(|ty| {
                matches!(
                    crate::semantic::intrinsics::resolve_intrinsic(ty, &call.method, 0),
                    Some(crate::semantic::intrinsics::Intrinsic::TaskJoin)
                )
            })
        {
            op.joined_handle = self.symbol(&call.object).map(|symbol| symbol.id.clone());
        }
        op.starts_task = self.checked.is_some() && expression.spawn_keyword().is_some();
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
        if !immutable_result
            && !(self.checked.is_some()
                && (self.fresh(expression)
                    || matches!(
                        expression,
                        Expr {
                            kind: ExprKind::Var { .. },
                            ..
                        }
                    )))
        {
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
        if (op.value.call && immutable_result) || scalar_expression {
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
        if self.checked.is_some() && invocation(computation) && immutable_result {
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
        if let Some(ty) = self.checked.and_then(|f| f.expression_types.get(&e.id())) {
            return Some(ty);
        }
        let s = e.span();
        self.index
            .expressions
            .get(&(self.owner, s.start, s.end))
            .and_then(|e| e.ty.as_ref())
    }
    fn immediate_join<'e>(&self, expression: &'e Expr) -> Option<&'e Expr> {
        use crate::semantic::intrinsics::{Intrinsic, resolve_intrinsic};
        let Expr {
            kind: ExprKind::MethodCall { data: join },
            ..
        } = expression
        else {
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
    #[expect(
        clippy::too_many_lines,
        reason = "Keep the exhaustive expression dispatch and its source-order behavior together; named AST fields expand the patterns"
    )]
    fn call(
        &mut self,
        op: &mut RawOperation,
        invocation: Invocation<'_>,
        values: &HashMap<ExprId, Root>,
    ) {
        let Invocation {
            expr,
            args,
            receiver,
            immediate,
            retain_arguments,
        } = invocation;
        let span = expr.span();
        // An array receiver/argument can resize its allocation even when raw
        // call capture is complete: transitive mutation is resolved later.
        // Discard size evidence at invocation, after ordered argument snapshots.
        for argument in receiver.into_iter().chain(args.iter().map(|a| &a.expr)) {
            if self.ty(argument).is_some_and(|ty| {
                crate::semantic::builtin_types::unary_arg(
                    ty,
                    crate::semantic::builtin_types::BuiltinTypeId::Array,
                )
                .is_some()
            }) {
                if self.scope_mode {
                    self.array_mutations.insert(span.start);
                }
                if let Some(root) = values.get(&argument.id()).filter(|root| root.private()) {
                    self.array_lengths.remove(root.owner());
                } else {
                    self.array_lengths = im::HashMap::new();
                }
            }
        }
        if self
            .checked
            .is_some_and(|facts| facts.fresh_storage_calls.contains(&expr.id()))
        {
            // Checked empty GC storage construction has no observable cleanup.
            op.typed_no_panic_sites.push(location(self.path, span));
            return;
        }
        if let Some(&may_panic) = self
            .checked
            .and_then(|facts| facts.adt_calls.get(&expr.id()))
            && receiver
                .and_then(|e| self.ty(e))
                .is_some_and(|ty| self.immutable(ty))
            && self.ty(expr).is_some_and(|ty| self.immutable(ty))
            && args
                .iter()
                .all(|a| self.ty(&a.expr).is_some_and(|ty| self.immutable(ty)))
        {
            if may_panic {
                self.reason(op, "effect.panic", Certainty::MayConflict, span);
            } else {
                op.typed_no_panic_sites.push(location(self.path, span));
            }
            return;
        }
        // Resolved unary panic has no mutable footprint. Its argument has
        // already been visited in the parent expression's evaluation order.
        if self.checked.is_some()
            && args.len() == 1
            && self
                .index
                .references
                .get(&(self.path, span.start))
                .into_iter()
                .flatten()
                .filter_map(|r| self.index.symbols.get(r.target.as_str()))
                .any(|symbol| {
                    symbol.is_builtin()
                        && crate::semantic::intrinsics::FreeBuiltin::from_name(&symbol.name)
                            == Some(crate::semantic::intrinsics::FreeBuiltin::Panic)
                })
        {
            self.reason(op, "effect.panic", Certainty::MayConflict, span);
            return;
        }
        if let Some(intrinsic) = self
            .checked
            .and_then(|fact| fact.builtin_calls.get(&expr.id()))
            .copied()
            && let Some(summary) = super::builtins::summary(intrinsic)
            && (!matches!(
                intrinsic,
                crate::semantic::intrinsics::Intrinsic::MapInsert
                    | crate::semantic::intrinsics::Intrinsic::MapGet
                    | crate::semantic::intrinsics::Intrinsic::MapContains
            ) || receiver
                .and_then(|e| self.ty(e))
                .is_some_and(|ty| self.value_map(ty)))
        {
            // Children have already been evaluated in source order. Record the
            // storage touched by this intrinsic using those captured identities.
            // Mutable array reads are not pure, even when the ABI has no effects.
            for argument in receiver.into_iter().chain(args.iter().map(|a| &a.expr)) {
                let root = values.get(&argument.id()).cloned().unwrap_or(Root::Unknown);
                if root != Root::Immutable {
                    op.regions
                        .reads
                        .entry(root)
                        .or_insert_with(|| location(self.path, span));
                }
            }
            if summary.writes == crate::semantic::intrinsics::IntrinsicWrite::Receiver {
                let root = receiver
                    .and_then(|e| values.get(&e.id()))
                    .cloned()
                    .unwrap_or(Root::Unknown);
                op.regions
                    .writes
                    .entry(root)
                    .or_insert_with(|| location(self.path, span));
            }
            if summary
                .effects
                .intersects(willow_abi::RuntimeEffects::MAY_IO)
            {
                self.reason(op, "effect.io", Certainty::Known, span);
            }
            if !summary.finite() {
                op.finite = false;
                self.reason(op, "progress.unknown", Certainty::MayConflict, span);
            }
            if summary.no_panic() {
                op.typed_no_panic_sites.push(location(self.path, span));
            } else {
                self.reason(op, "effect.panic", Certainty::MayConflict, span);
            }
            return;
        }
        if matches!(
            expr,
            Expr {
                kind: ExprKind::Call { .. },
                ..
            }
        ) {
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
                self.access(op, span, false, false);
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
                    task_body: retain_arguments,
                    immutable_result: matches!(
                        expr,
                        Expr {
                            kind: ExprKind::New { .. },
                            ..
                        }
                    ) || self.checked.is_some()
                        && self.ty(expr).is_some_and(|ty| {
                            // An immediate join exposes T, not the temporary Task<T>.
                            // Generic summaries retain T, so use this checked call's substitution.
                            let result = if immediate {
                                crate::semantic::builtin_types::unary_arg(
                                    ty,
                                    crate::semantic::builtin_types::BuiltinTypeId::Task,
                                )
                                .unwrap_or(ty)
                            } else {
                                ty
                            };
                            self.immutable(result)
                        }),
                    target: call.target.clone(),
                    arguments: receiver
                        .into_iter()
                        .chain(args.iter().map(|a| &a.expr))
                        .map(|e| values.get(&e.id()).cloned().unwrap_or(Root::Unknown))
                        .collect(),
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
        let mut exposed_reference = false;
        for argument in receiver.into_iter().chain(args.iter().map(|a| &a.expr)) {
            op.value.operands.push(location(self.path, argument.span()));
            if let Some(mode) = self
                .checked
                .and_then(|f| f.reference_arg_modes.get(&argument.id()))
            {
                let root = values.get(&argument.id()).cloned().unwrap_or(Root::Unknown);
                if retain_arguments {
                    self.loop_loan_provenance(op, &root, argument.span());
                }
                if self.ty(argument).is_some_and(|ty| {
                    crate::semantic::builtin_types::resolve(ty).is_some_and(|ty| {
                        matches!(
                            ty.id,
                            crate::semantic::builtin_types::BuiltinTypeId::Array
                                | crate::semantic::builtin_types::BuiltinTypeId::Map
                        )
                    })
                }) {
                    self.reason(op, "ownership.loan", Certainty::Policy, argument.span());
                    if let Some(reason) = op
                        .value
                        .reasons
                        .iter_mut()
                        .find(|r| r.code == "ownership.loan")
                    {
                        reason.detail = Some(
                            if mode.mutable {
                                "Conflicting &mut borrow at this argument."
                            } else {
                                "Reference argument needs a supported task representation."
                            }
                            .into(),
                        );
                    }
                }
                let loans = match (retain_arguments, mode.mutable) {
                    (true, true) => &mut op.regions.loans,
                    (true, false) => &mut op.regions.shared_loans,
                    (false, true) => &mut op.regions.evaluation_loans,
                    (false, false) => &mut op.regions.evaluation_shared_loans,
                };
                loans
                    .entry(root)
                    .or_insert_with(|| location(self.path, argument.span()));
                // A mutable reference to an object-valued slot can replace its
                // pointee. Do not reuse the caller's old object identity after
                // the call; immutable value slots retain their storage identity.
                if mode.mutable
                    && !self.ty(argument).is_some_and(|ty| self.immutable(ty))
                    // A mutable method receiver can change fields, but `self`
                    // cannot rebind the caller's object-valued variable slot.
                    // Escapes and collection resizes are handled separately.
                    && receiver.is_none_or(|object| object.id() != argument.id())
                    && let Some(symbol) = self.symbol(argument)
                {
                    let id = symbol.id.clone();
                    // Only the outer call overlaps the next operation. Nested
                    // argument calls have already completed in the parent.
                    if retain_arguments {
                        op.reference_writes
                            .entry(id.clone())
                            .or_insert_with(|| location(self.path, argument.span()));
                    }
                    exposed_reference |= self.captured_bindings.contains(&id);
                    self.loop_writes
                        .entry(id.clone())
                        .or_default()
                        .insert(span.start);
                    self.roots.insert(id, Root::Unknown);
                }
                continue;
            }
            match self.ty(argument) {
                Some(Type::Closure(..)) => {
                    self.reason(op, "ownership.capture", Certainty::Policy, argument.span())
                }
                Some(ty) if self.immutable(ty) => {}
                Some(ty)
                    if self.readonly_loan(ty)
                        && matches!(argument.kind, ExprKind::Var { .. })
                        && receiver.is_none_or(|object| object.id() != argument.id()) =>
                {
                    if retain_arguments {
                        self.shared_loan_provenance(op, argument);
                    }
                    let root = values.get(&argument.id()).cloned().unwrap_or(Root::Unknown);
                    if retain_arguments {
                        self.loop_loan_provenance(op, &root, argument.span());
                    }
                    if !root.private() && !matches!(root, Root::ReadOnlyParameter(_)) {
                        self.reason(op, "ownership.loan", Certainty::Policy, argument.span());
                        if let Some(reason) = op
                            .value
                            .reasons
                            .iter_mut()
                            .find(|r| r.code == "ownership.loan")
                        {
                            reason.detail = Some("This value may be reached through shared mutable or escaped storage at this site.".into());
                        }
                    }
                    let loans = if retain_arguments {
                        &mut op.regions.shared_loans
                    } else {
                        &mut op.regions.evaluation_shared_loans
                    };
                    loans
                        .entry(root)
                        .or_insert_with(|| location(self.path, argument.span()));
                }
                Some(ty)
                    if self.checked.is_some_and(|f| f.loan_types.contains(ty))
                        || self.value_map(ty) =>
                {
                    if self.readonly_loan(ty)
                        && retain_arguments
                        && receiver.is_none_or(|object| object.id() != argument.id())
                    {
                        // This is a task-rewrite restriction, not an effect of
                        // executing an ordinary callee's internal array reads.
                        self.reason(op, "ownership.capture", Certainty::Policy, argument.span());
                        if let Some(reason) = op
                            .value
                            .reasons
                            .iter_mut()
                            .find(|r| r.code == "ownership.capture")
                        {
                            reason.detail = Some("Shared task loans require a direct variable argument at this site.".into());
                        }
                    }
                    let root = values.get(&argument.id()).cloned().unwrap_or(Root::Unknown);
                    if retain_arguments {
                        self.loop_loan_provenance(op, &root, argument.span());
                    }
                    let loans = if retain_arguments {
                        &mut op.regions.loans
                    } else {
                        &mut op.regions.evaluation_loans
                    };
                    loans
                        .entry(root.clone())
                        .or_insert_with(|| location(self.path, argument.span()));
                    if retain_arguments {
                        op.regions
                            .object_loans
                            .entry(root)
                            .or_insert_with(|| location(self.path, argument.span()));
                    }
                }
                _ => self.reason(op, "ownership.capture", Certainty::Unknown, argument.span()),
            }
        }
        if exposed_reference {
            for argument in receiver.into_iter().chain(args.iter().map(|a| &a.expr)) {
                if let Some(root) = values.get(&argument.id()) {
                    self.escaped_roots.insert(root.owner().clone());
                }
            }
        }
        if self.checked.is_none() && args.iter().any(|a| !matches!(a.mode, CallArgMode::Value)) {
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
        if self
            .checked
            .is_some_and(|fact| fact.io_calls.contains(&expr.id()))
        {
            return "effect.io";
        }
        let operation = self
            .index
            .expressions
            .get(&(self.owner, span.start, span.end))
            .and_then(|e| e.operation.as_ref());
        if let Some(ty) = receiver.and_then(|e| self.ty(e)) {
            if let Expr {
                kind: ExprKind::MethodCall { data: call },
                ..
            } = expr
            {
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
    fn lambda_value(
        &self,
        op: &mut RawOperation,
        _lambda_span: crate::diagnostics::Span,
        _lambda_id: crate::parser::ast::ExprId,
        _lambda: &LambdaExpr,
        expression: &Expr,
    ) {
        // Creation reads the compiler-resolved environment, not the invocation
        // body. Capture reads must remain visible to pair dependency analysis.
        if matches!(self.ty(expression), Some(Type::Fn(..)))
            && let Some(captures) = self
                .checked
                .and_then(|fact| fact.lambda_captures.get(&_lambda_id.to_owned()))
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
                        self.unknown_memory(op, _lambda_span.to_owned());
                        self.reason(
                            op,
                            "ownership.loan",
                            Certainty::Policy,
                            _lambda_span.to_owned(),
                        );
                    }
                    op.value.footprint.reads.push(Access {
                        memory: symbol.id.clone(),
                        kind: if symbol.kind == SymbolKind::Parameter {
                            "parameter"
                        } else {
                            "local"
                        },
                        location: location(self.path, _lambda_span.to_owned()),
                    });
                } else {
                    self.unknown_memory(op, _lambda_span.to_owned());
                    self.reason(
                        op,
                        "ownership.capture",
                        Certainty::Unknown,
                        _lambda_span.to_owned(),
                    );
                }
            }
        } else {
            op.barrier = true;
            self.reason(
                op,
                "ownership.capture",
                Certainty::Policy,
                _lambda_span.to_owned(),
            );
        }
    }
    fn binary_expression(&self, op: &mut RawOperation, e: &Expr) {
        let Expr {
            kind: ExprKind::Binary { data: b },
            span: _b_span,
            ..
        } = e
        else {
            unreachable!("binary expression")
        };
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
            self.reason(op, "control.branch", Certainty::Policy, _b_span.to_owned());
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
            && (!self.ty(&b.lhs).is_some_and(scalar) || !self.ty(&b.rhs).is_some_and(scalar))
        {
            self.unknown_memory(op, _b_span.to_owned());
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
                self.reason(
                    op,
                    "effect.panic",
                    Certainty::MayConflict,
                    _b_span.to_owned(),
                );
            }
        }
    }
    #[expect(
        clippy::too_many_lines,
        reason = "Keep the exhaustive expression dispatch and its source-order behavior together; named AST fields expand the patterns"
    )]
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
        let task_call = self.immediate_join(root).unwrap_or(root).id();
        let mut stack = vec![ExpressionStep::Visit(root)];
        let mut values = HashMap::new();
        while let Some(step) = stack.pop() {
            let e = match step {
                ExpressionStep::Visit(e) => e,
                ExpressionStep::Block(block) => {
                    self.block_effects(op, block);
                    continue;
                }
                ExpressionStep::Argument(e, reference) => {
                    #[cfg(test)]
                    ARGUMENT_SNAPSHOTS.with(|n| n.set(n.get() + 1));
                    let reference = reference
                        || self
                            .checked
                            .is_some_and(|f| f.reference_arg_modes.contains_key(&e.id()));
                    values.insert(e.id(), self.root(e, reference));
                    continue;
                }
                ExpressionStep::Invoke(invocation) => {
                    self.call(op, invocation, &values);
                    continue;
                }
            };
            if self.expressions >= EXPR_LIMIT {
                op.barrier = true;
                self.reason(op, "analysis.budget", Certainty::Unknown, e.span());
                self.unknown_memory(op, e.span());
                break;
            }
            self.expressions += 1;
            self.work.expressions += 1;
            op.cost += 1;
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
                Expr {
                    kind: ExprKind::String { .. },
                    ..
                } if self.checked.is_some() => {}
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
                } => {}
                Expr {
                    kind: ExprKind::Var { .. },
                    ..
                } if self.implicit_receiver(e) => {}
                Expr {
                    kind: ExprKind::Var { .. },
                    span: s,
                    ..
                } => self.access(
                    op,
                    *s,
                    false,
                    self.checked
                        .is_some_and(|f| f.reference_arg_modes.contains_key(&e.id())),
                ),
                Expr {
                    kind: ExprKind::Range { data: range },
                    ..
                } if self.checked.is_some() => {
                    stack.push(ExpressionStep::Visit(&range.end));
                    stack.push(ExpressionStep::Visit(&range.start));
                }
                Expr {
                    kind: ExprKind::Binary { data: b },
                    ..
                } => {
                    self.binary_expression(op, e);
                    stack.push(ExpressionStep::Visit(&b.rhs));
                    stack.push(ExpressionStep::Visit(&b.lhs));
                }
                Expr {
                    kind: ExprKind::Unary { data: u },
                    span: _u_span,
                    ..
                } => {
                    if self.checked.is_some() {
                        self.operator_effect(op, e);
                    } else if !matches!(u.op, UnaryOp::Not) {
                        self.reason(
                            op,
                            "effect.panic",
                            Certainty::MayConflict,
                            _u_span.to_owned(),
                        );
                    }
                    stack.push(ExpressionStep::Visit(&u.expr));
                }
                Expr {
                    kind: ExprKind::Call { data: c },
                    ..
                } => {
                    Invocation {
                        expr: e,
                        args: &c.args,
                        receiver: None,
                        immediate,
                        retain_arguments: e.id() == task_call,
                    }
                    .schedule(&mut stack);
                }
                Expr {
                    kind: ExprKind::StaticCall { data: c },
                    span: _c_span,
                    ..
                } if c.is_bare_member(_c_span.to_owned())
                    && c.spawn.is_none()
                    && self.resolved_static_value(e) => {}
                Expr {
                    kind: ExprKind::StaticField { .. },
                    ..
                } if self.resolved_static_value(e) => {}
                Expr {
                    kind: ExprKind::StaticCall { data: c },
                    ..
                } => {
                    Invocation {
                        expr: e,
                        args: &c.args,
                        receiver: None,
                        immediate,
                        retain_arguments: e.id() == task_call,
                    }
                    .schedule(&mut stack);
                }
                Expr {
                    kind: ExprKind::MethodCall { data: c },
                    ..
                } => {
                    Invocation {
                        expr: e,
                        args: &c.args,
                        receiver: Some(&c.object),
                        immediate,
                        retain_arguments: e.id() == task_call,
                    }
                    .schedule(&mut stack);
                }
                Expr {
                    kind: ExprKind::Print { expr: v, .. },
                    span: s,
                    ..
                } => {
                    op.barrier = true;
                    self.reason(op, "effect.io", Certainty::Known, *s);
                    stack.push(ExpressionStep::Visit(v));
                }
                Expr {
                    kind: ExprKind::FieldAccess { object, field },
                    ..
                } if self.checked.is_some() && self.ty(e).is_some_and(|ty| self.immutable(ty)) => {
                    if !self.ty(object).is_some_and(|ty| self.immutable(ty))
                        && !self
                            .checked
                            .is_some_and(|f| f.reference_arg_modes.contains_key(&e.id()))
                    {
                        self.region_access(op, object, field, false);
                    }
                    stack.push(ExpressionStep::Visit(object));
                }
                Expr {
                    kind: ExprKind::New { data: n },
                    ..
                } if self.fresh(e) => {
                    // Explicit initializers execute in the parent. Preserve their
                    // checked effects and receiver-relative accesses even though
                    // their returned allocation has a private identity.
                    if self.ty(e).is_some_and(|ty| {
                        self.checked
                            .is_some_and(|f| f.fresh_types.get(ty) == Some(&true))
                    }) {
                        Invocation {
                            expr: e,
                            args: &n.args,
                            receiver: Some(e),
                            immediate: false,
                            retain_arguments: false,
                        }
                        .schedule(&mut stack);
                    } else {
                        stack.extend(n.args.iter().rev().map(|a| ExpressionStep::Visit(&a.expr)));
                    }
                }
                Expr {
                    kind: ExprKind::ArrayLiteral { elements },
                    ..
                } if self.fresh(e) => {
                    stack.extend(elements.iter().rev().map(ExpressionStep::Visit));
                }
                Expr {
                    kind: ExprKind::Index { array, index },
                    ..
                } if self.checked.is_some() && self.ty(e).is_some_and(|ty| self.immutable(ty)) => {
                    if self.bounded_index(array, index) {
                        op.typed_no_panic_sites.push(location(self.path, e.span()));
                    }
                    if !self
                        .checked
                        .is_some_and(|f| f.reference_arg_modes.contains_key(&e.id()))
                    {
                        self.indexed_access(op, array, index, e.span(), false);
                    } else if !self.bounded_index(array, index) {
                        self.reason(op, "effect.panic", Certainty::MayConflict, e.span());
                    }
                    stack.push(ExpressionStep::Visit(index));
                    stack.push(ExpressionStep::Visit(array));
                }
                Expr {
                    kind:
                        ExprKind::Index {
                            array: object,
                            index,
                        },
                    span,
                    ..
                } => {
                    self.unknown_memory(op, *span);
                    self.reason(op, "effect.panic", Certainty::MayConflict, *span);
                    stack.push(ExpressionStep::Visit(index));
                    stack.push(ExpressionStep::Visit(object));
                }
                Expr {
                    kind: ExprKind::Select { data: _s },
                    span: _s_span,
                    ..
                } => {
                    op.value.kind = "select_readiness_commit";
                    op.barrier = true;
                    self.reason(op, "task.select", Certainty::Policy, _s_span.to_owned());
                    self.reason(op, "task.lifetime", Certainty::Policy, _s_span.to_owned());
                    self.unknown_memory(op, _s_span.to_owned());
                }
                Expr {
                    kind: ExprKind::Lambda { data: lambda },
                    span: _lambda_span,
                    id: _lambda_id,
                    ..
                } => self.lambda_value(
                    op,
                    _lambda_span.to_owned(),
                    _lambda_id.to_owned(),
                    lambda,
                    e,
                ),
                // These branches are inside the preserved argument, not around
                // the candidate call. Inspect every path, including guards.
                Expr {
                    kind: ExprKind::Ternary { data: t },
                    ..
                } if self.checked.is_some() => {
                    stack.push(ExpressionStep::Visit(&t.else_expr));
                    stack.push(ExpressionStep::Visit(&t.then_expr));
                    stack.push(ExpressionStep::Visit(&t.condition));
                }
                Expr {
                    kind: ExprKind::Match { data: m },
                    ..
                } if self.checked.is_some() => {
                    if !self.ty(&m.scrutinee).is_some_and(|ty| self.immutable(ty)) {
                        self.unknown_memory(op, m.scrutinee.span());
                    }
                    for arm in m.arms.iter().rev() {
                        match &arm.body {
                            MatchBody::Expr(body) => stack.push(ExpressionStep::Visit(body)),
                            MatchBody::Block(block) => stack.push(ExpressionStep::Block(block)),
                        }
                        stack.extend(
                            arm.guard
                                .iter()
                                .rev()
                                .map(|g| ExpressionStep::Visit(g.expr())),
                        );
                    }
                    stack.push(ExpressionStep::Visit(&m.scrutinee));
                }
                Expr {
                    kind: ExprKind::Ternary { .. },
                    ..
                }
                | Expr {
                    kind: ExprKind::Match { .. },
                    ..
                }
                | Expr {
                    kind: ExprKind::TryPropagate { .. },
                    ..
                } => {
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
