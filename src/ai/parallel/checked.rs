//! Query-only projections of already checked purity, data and proof facts.
//! No annotation is inferred from spelling and no solver is started here.
use crate::parser::ast::ExprKind;
use crate::{
    Frontend,
    ai::Snapshot,
    module::UnitId,
    parser::{
        ast::*,
        iter::{AstEvent, AstWalk},
    },
    semantic::{
        ids::{FunctionId, TypeId},
        type_checker::purity,
    },
};
use anyhow::{Context, Result};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
};
use willow_abi::RuntimeEffects as Effects;

/// Query values include the compiler's shareable callable kind. This proves
/// ownership of the value, never purity or progress of invoking it; invocation
/// still requires complete resolved targets and their independent summaries.
pub(super) fn immutable_value(ty: &Type, types: &HashMap<Type, bool>) -> bool {
    super::capture::scalar(ty)
        // Checked arithmetic/conversions and string find return inline optional
        // scalars. Their discriminant/payload have no mutable storage or cleanup.
        || crate::semantic::builtin_types::unary_arg(
            ty,
            crate::semantic::builtin_types::BuiltinTypeId::Option,
        ).is_some_and(super::capture::scalar)
        || matches!(ty, Type::Fn(..) | Type::String)
        || crate::semantic::builtin_types::unary_arg(
            ty,
            crate::semantic::builtin_types::BuiltinTypeId::Range,
        ) == Some(&Type::I64)
        || types.get(ty) == Some(&true)
}

#[derive(Debug, Clone)]
pub(super) struct Checked {
    pub pure: bool,
    pub adt_calls: Arc<crate::id_collections::IdMap<ExprId, bool>>,
    pub fresh_storage_calls: Arc<crate::id_collections::IdSet<ExprId>>,
    pub nonretaining: bool,
    pub loan_types: Arc<HashSet<Type>>,
    /// Proven fresh allocation types; the value records an explicit initializer.
    pub fresh_types: Arc<HashMap<Type, bool>>,
    pub shareable_callable: bool,
    pub noncapturing_callable: bool,
    dispatch: bool,
    /// Unconditional absence of panic, never a proof conditional on requires.
    pub no_panic: bool,
    pub immutable_result: bool,
    /// All callees terminate, or an unconditional checked verification proves it.
    pub finite: bool,
    pub local_finite: bool,
    local_no_panic: bool,
    pub verified_total: bool,
    /// Shared per checked module, including false entries. Scalar F64/Void are
    /// handled by the query's scalar predicate, outside the proof-data subset.
    pub immutable_types: Arc<HashMap<Type, bool>>,
    pub builtin_calls:
        Arc<crate::id_collections::IdMap<ExprId, crate::semantic::intrinsics::Intrinsic>>,
    /// Calls to std builtins whose runtime catalog entry performs external I/O.
    pub io_calls: Arc<crate::id_collections::IdSet<ExprId>>,
    pub expression_types: Arc<crate::id_collections::IdMap<ExprId, Type>>,
    /// None means proven provenance; Some(span) identifies a whole-body blocker.
    pub array_loans: Arc<crate::id_collections::IdMap<ExprId, Option<crate::diagnostics::Span>>>,
    pub reference_arg_modes:
        Arc<crate::id_collections::IdMap<ExprId, crate::semantic::async_borrows::ReferenceArgMode>>,
    pub lambda_captures: Arc<
        crate::id_collections::IdMap<ExprId, Vec<crate::semantic::type_checker::LambdaCapture>>,
    >,
}

/// Compiler-owned unions contain no executable body of their own.
pub(super) fn target_union(kind: crate::qualified_name::SyntheticKind) -> bool {
    matches!(
        kind,
        crate::qualified_name::SyntheticKind::Dispatch
            | crate::qualified_name::SyntheticKind::Indirect { .. }
    )
}

/// Enumerate nested callables using the compiler's contextual body identities.
/// Each AST subtree is walked once; children become independent queue entries.
pub(super) fn lambda_bodies<'a>(
    program: &'a Program,
    index: &crate::compiler_db::ids::BodyIndex,
) -> Vec<(BodyId, BodyId, Expr<&'a LambdaExpr>)> {
    let mut pending: Vec<_> = crate::ai::capture_body_roots(program, Some(index))
        .into_iter()
        .map(|root| (root.body_id, root.body))
        .collect();
    let mut found = Vec::new();
    while let Some((parent, event)) = pending.pop() {
        let mut walk = AstWalk::new(event);
        while let Some(event) = walk.next() {
            if let AstEvent::Lambda(lambda) = event {
                if let Some(child) = index.lambda_in(parent, lambda.id) {
                    found.push((parent, child, lambda));
                    pending.push((
                        child,
                        match &lambda.body {
                            LambdaBody::Block(body) => AstEvent::Block(body),
                            LambdaBody::Expr(expr) => AstEvent::Expr(expr),
                        },
                    ));
                }
                walk.skip_children();
            }
        }
    }
    found
}

/// Finite iteration is independent of body effects and callee progress. Range
/// bounds are evaluated once and frozen lengths cannot change; no mutable
/// iterator is trusted.
pub(super) fn bounded_for(loop_: &ForStmt, ty: Option<&Type>) -> bool {
    matches!(loop_.iterable.kind, ExprKind::Range { .. })
        || ty.is_some_and(|ty| {
            crate::semantic::builtin_types::unary_arg(
                ty,
                crate::semantic::builtin_types::BuiltinTypeId::FrozenArray,
            )
            .is_some()
                || crate::semantic::builtin_types::unary_arg(
                    ty,
                    crate::semantic::builtin_types::BuiltinTypeId::Range,
                ) == Some(&Type::I64)
        })
}

fn local_body_facts(
    body: AstEvent<'_>,
    types: &crate::id_collections::IdMap<ExprId, Type>,
    builtins: &crate::semantic::intrinsics::BuiltinCalls,
) -> (bool, bool) {
    let mut bounded = true;
    let mut explicit_panic = false;
    let mut walk = AstWalk::new(body);
    while let Some(event) = walk.next() {
        match event {
            AstEvent::Expr(Expr {
                kind: ExprKind::Lambda { .. },
                ..
            }) => walk.skip_children(),
            AstEvent::Stmt(Stmt::While(_)) => bounded = false,
            AstEvent::Stmt(Stmt::For(loop_))
                if !bounded_for(loop_, types.get(&loop_.iterable.id)) =>
            {
                bounded = false;
            }
            AstEvent::Expr(expr) => {
                explicit_panic |= builtins.free(&expr.id)
                    == Some(crate::semantic::intrinsics::FreeBuiltin::Panic);
            }
            _ => {}
        }
    }
    (bounded, explicit_panic)
}

fn visit_return_types(program: &Program, mut visit: impl FnMut(&Type)) {
    for item in &program.items {
        match item {
            Item::Function(f) => visit(&f.return_type),
            Item::Class(c) => {
                for m in &c.methods {
                    visit(&m.return_type);
                }
            }
            Item::Interface(i) => {
                for m in &i.methods {
                    visit(&m.return_type);
                }
            }
            _ => {}
        }
    }
}

/// Named callable bodies use normalized signatures; only free functions with
/// no precondition can seed an unconditional verification proof here.
fn visit_named_bodies(
    program: &Program,
    mut visit: impl FnMut(FunctionId, &Block, &Type, Option<crate::diagnostics::Span>),
) {
    for item in &program.items {
        match item {
            Item::Function(f) => visit(
                FunctionId::free(&f.name),
                &f.body,
                &f.return_type,
                f.requires.is_empty().then_some(f.span),
            ),
            Item::Class(c) => {
                for ctor in &c.constructors {
                    visit(
                        FunctionId::method(TypeId::local(&c.name), "init"),
                        &ctor.body,
                        &Type::Void,
                        None,
                    );
                }
                for method in &c.methods {
                    visit(
                        FunctionId::method(TypeId::local(&c.name), &method.name),
                        &method.body,
                        &method.return_type,
                        None,
                    );
                }
            }
            Item::Interface(i) => {
                for method in &i.methods {
                    if let Some(body) = &method.default_body {
                        visit(
                            crate::semantic::type_checker::interface_default_effect_id(
                                &i.name,
                                &method.name,
                            ),
                            body,
                            &method.return_type,
                            None,
                        );
                    }
                }
            }
            _ => {}
        }
    }
}

fn result_types(snapshot: &Snapshot) -> HashMap<&str, &Type> {
    snapshot
        .semantic
        .symbols
        .iter()
        .filter_map(|symbol| {
            if !matches!(
                symbol.kind,
                crate::ai::SymbolKind::Function | crate::ai::SymbolKind::Method
            ) {
                return None;
            }
            let Type::Fn(_, result, _) = symbol.ty.as_ref()? else {
                return None;
            };
            Some((symbol.id.as_str(), result.as_ref()))
        })
        .collect()
}

type RegionTypes = (Arc<HashSet<Type>>, Arc<HashMap<Type, bool>>);
fn region_types(
    symbols: &crate::semantic::symbols::SymbolTable,
    immutable: &mut purity::Immutable,
    nonretaining_constructor: impl Fn(&str) -> bool,
) -> RegionTypes {
    let loan_types = Arc::new(crate::semantic::type_checker::suggestion_loan_types(
        symbols.fork_body_scope(),
        immutable.keys().cloned(),
    ));
    let fresh_types = Arc::new(
        loan_types
            .iter()
            .filter_map(|ty| {
                let Type::Named(name) = ty else {
                    return None;
                };
                let class = symbols.lookup_class(name)?;
                let private = class
                    .constructor
                    .as_ref()
                    .is_none_or(|ctor| ctor.isolated_body || nonretaining_constructor(name))
                    && class.base_class.is_none()
                    && class.fields.values().all(|field| {
                        purity::immutable_type(symbols, &field.ty, immutable);
                        immutable_value(&field.ty, immutable)
                    });
                private.then(|| (ty.clone(), class.constructor.is_some()))
            })
            .collect(),
    );
    (loan_types, fresh_types)
}

fn constructor_nonretaining(
    frontend: &Frontend,
    retention: &HashMap<
        UnitId,
        crate::semantic::effects::FactMap<FunctionId, Option<crate::diagnostics::Span>>,
    >,
    unit: UnitId,
    name: &str,
) -> bool {
    target_nonretaining(
        frontend,
        retention,
        unit,
        FunctionId::method(TypeId::from_source_name(name), "init"),
    )
}

fn target_nonretaining(
    frontend: &Frontend,
    retention: &HashMap<
        UnitId,
        crate::semantic::effects::FactMap<FunctionId, Option<crate::diagnostics::Span>>,
    >,
    unit: UnitId,
    id: FunctionId,
) -> bool {
    let local = retention.get(&unit).and_then(|facts| facts.get(&id));
    let fact = local.or_else(|| {
        let (provider, target) = frontend
            .db
            .effects
            .external_target(unit, &id, &HashMap::new())?;
        retention.get(&provider)?.get(&target)
    });
    fact.is_some_and(Option::is_none)
}

/// Resolve each shared ownership component once, then index its expressions.
/// This uses the checker's whole-body alias/escape graph, not query source order.
fn array_loan_facts(
    frontend: &Frontend,
    retention: &HashMap<
        UnitId,
        crate::semantic::effects::FactMap<FunctionId, Option<crate::diagnostics::Span>>,
    >,
    unit: UnitId,
    declarations: &crate::compiler_db::CheckedUnit,
) -> crate::id_collections::IdMap<ExprId, Option<crate::diagnostics::Span>> {
    let mut targets = HashMap::new();
    let mut facts = crate::id_collections::IdMap::default();
    for group in &declarations.array_loan_provenance {
        let retained = group
            .retainers
            .iter()
            .find(|(callee, _)| {
                !*targets
                    .entry(*callee)
                    .or_insert_with(|| target_nonretaining(frontend, retention, unit, *callee))
            })
            .map(|(_, at)| *at);
        for &(expr, at) in &group.expressions {
            facts.insert(
                expr,
                if group.blocked {
                    Some(group.witness.unwrap_or(at))
                } else {
                    retained
                },
            );
        }
    }
    facts
}

/// Reuse the type-cache walk to project resolved builtin identities once per
/// module. Bodies share the map; equivalent calls share one leaf summary.
fn capture_expression_facts(
    declarations: &crate::compiler_db::CheckedUnit,
    path: &str,
    immutable: &mut purity::Immutable,
    leaves: &mut HashMap<String, super::builtins::Summary>,
) -> Arc<crate::id_collections::IdMap<ExprId, crate::semantic::intrinsics::Intrinsic>> {
    let mut calls = crate::id_collections::IdMap::default();
    let mut identities = HashSet::new();
    for (id, ty) in &declarations.expr_types {
        purity::immutable_type(&declarations.symbols, ty, immutable);
        if let Some(&intrinsic) = declarations.builtin_calls.get(id) {
            calls.insert(*id, intrinsic);
            if identities.insert(intrinsic)
                && let Some(summary) = super::builtins::summary(intrinsic)
            {
                leaves.insert(
                    crate::ai::node_id(path, &intrinsic.function_id().to_string()),
                    summary,
                );
            }
        }
    }
    Arc::new(calls)
}

/// One pass over the module's resolved calls. Std I/O functions are not value
/// intrinsics, so their catalog effects classify them as external I/O.
fn io_calls(
    declarations: &crate::compiler_db::CheckedUnit,
) -> crate::id_collections::IdSet<ExprId> {
    declarations
        .analysis_calls
        .iter()
        .filter(|(_, target)| {
            target
                .as_ref()
                .and_then(crate::semantic::intrinsics::builtin_target_effects)
                .is_some_and(|effects| effects.intersects(Effects::MAY_IO))
        })
        .map(|(id, _)| *id)
        .collect()
}

fn checked_adt_calls(
    declarations: &crate::compiler_db::CheckedUnit,
) -> Arc<crate::id_collections::IdMap<ExprId, bool>> {
    Arc::new(
        declarations
            .expr_types
            .keys()
            .filter_map(|id| match declarations.builtin_calls.checked(id) {
                Some(crate::semantic::intrinsics::BuiltinMethod::Adt(method)) => {
                    Some((*id, method.can_panic()))
                }
                _ => None,
            })
            .collect(),
    )
}

fn checked_fresh_storage_calls(
    declarations: &crate::compiler_db::CheckedUnit,
    immutable: &purity::Immutable,
) -> Arc<crate::id_collections::IdSet<ExprId>> {
    Arc::new(
        declarations
            .analysis_calls
            .iter()
            .filter_map(|(id, target)| {
                let target = target.as_ref()?;
                let owner = target.owner().filter(|_| target.namespace().is_none())?;
                if declarations.symbols.lookup_class(owner.as_ref()).is_some() {
                    return None;
                }
                let constructor =
                    crate::semantic::builtin_constructors::BuiltinConstructor::resolve(
                        &owner.to_string(),
                        target.name().as_ref(),
                    )?;
                if constructor != crate::semantic::builtin_constructors::BuiltinConstructor::Map {
                    return None;
                }
                let Type::Generic(_, args) = declarations.expr_types.get(id)? else {
                    return None;
                };
                (args.len() == 2 && args.iter().all(|ty| immutable_value(ty, &immutable.values)))
                    .then_some(*id)
            })
            .collect(),
    )
}

fn snapshot_bodies(snapshot: &Snapshot) -> HashMap<BodyId, &crate::ai::Function> {
    let bodies: HashMap<_, _> = snapshot
        .functions
        .iter()
        .filter_map(|f| Some((f.body_id?, f)))
        .collect();
    bodies
}

pub(super) fn capture(
    frontend: &Frontend,
    snapshot: &Snapshot,
) -> Result<HashMap<String, Checked>> {
    let _symbols = frontend.db.enter_symbols();
    let artifacts = frontend
        .module_graph
        .artifacts
        .as_ref()
        .context("checked query artifacts unavailable")?;
    let bodies = snapshot_bodies(snapshot);
    let result_types = result_types(snapshot);
    let purity = frontend.db.effects.purity_facts.borrow();
    let proofs = frontend.db.effects.proofs.borrow();
    let retention = frontend.db.effects.loan_retention_facts.borrow();
    let proven: HashSet<_> = proofs
        .reports
        .iter()
        .filter(|r| r.status == crate::semantic::verification::Status::Proven)
        .map(|r| (r.location.file_id, r.location.start, r.location.end))
        .collect();
    let mut types_by_path: HashMap<&str, HashSet<Type>> = HashMap::new();
    let expression_types: HashMap<_, _> = snapshot
        .semantic
        .expressions
        .iter()
        .filter_map(|e| {
            Some((
                (e.function.as_str(), e.location.start, e.location.end),
                e.ty.as_ref()?,
            ))
        })
        .collect();
    for expression in &snapshot.semantic.expressions {
        if let Some(ty) = &expression.ty {
            types_by_path
                .entry(&expression.location.path)
                .or_default()
                .insert(ty.clone());
        }
    }
    let mut checked = HashMap::new();
    let mut finite_intrinsics = HashMap::new();
    for (unit, summary, path) in std::iter::once((
        UnitId::ENTRY,
        &frontend.program,
        frontend
            .module_graph
            .entry_path
            .as_deref()
            .context("checked query entry unavailable")?,
    ))
    .chain(
        frontend
            .module_graph
            .files
            .iter()
            .map(|m| (m.id, &m.program, m.path.as_path())),
    ) {
        let program = artifacts.hydrate(summary, unit.file_id())?;
        let declarations = frontend.db.checked_unit(unit, artifacts)?;
        let lambdas = lambda_bodies(&program, &artifacts.bodies);
        let captures = Arc::new(declarations.lambda_captures.clone());
        let array_loans = Arc::new(array_loan_facts(frontend, &retention, unit, &declarations));
        let reference_arg_modes = Arc::new(declarations.reference_arg_modes.clone());
        let checked_types = Arc::new(declarations.expr_types.clone());
        let mut immutable = purity::Immutable::default();
        let path = crate::ai::source_path(path)?;
        if let Some(types) = types_by_path.get(path.to_string_lossy().as_ref()) {
            for ty in types {
                purity::immutable_type(&declarations.symbols, ty, &mut immutable);
            }
        }
        let builtin_calls = capture_expression_facts(
            &declarations,
            path.to_string_lossy().as_ref(),
            &mut immutable,
            &mut finite_intrinsics,
        );
        let io_calls = Arc::new(io_calls(&declarations));
        let adt_calls = checked_adt_calls(&declarations);
        visit_return_types(&program, |ty| {
            purity::immutable_type(&declarations.symbols, ty, &mut immutable);
        });
        let (loan_types, fresh_types) =
            region_types(&declarations.symbols, &mut immutable, |name| {
                constructor_nonretaining(frontend, &retention, unit, name)
            });
        let fresh_storage_calls = checked_fresh_storage_calls(&declarations, &immutable);
        let immutable = Arc::new(immutable.values);
        let mut add = |id: FunctionId,
                       body_id: BodyId,
                       body: AstEvent<'_>,
                       result: &Type,
                       verified_total: bool,
                       shareable_callable: bool,
                       noncapturing_callable: bool| {
            let Some(function) = bodies.get(&body_id) else {
                return;
            };
            // Use the checked, normalized signature, including callable-kind
            // refinement. Written fn annotations alone can be task-local.
            let result = result_types
                .get(function.id.as_str())
                .copied()
                .unwrap_or(result);
            let pure = purity
                .get(&unit)
                .and_then(|p| p.get(&id))
                .is_some_and(|p| *p == Default::default());
            let no_panic = function.runtime_effects
                & Effects::MAY_PANIC.union(Effects::MAY_CHECKED_PANIC).bits()
                == 0
                || verified_total;
            let (bounded, explicit_panic) =
                local_body_facts(body, &checked_types, &declarations.builtin_calls);
            let local_no_panic = pure
                && !explicit_panic
                && !function.unknown
                && frontend
                    .db
                    .effects
                    .effect_seed(unit, id)
                    .is_some_and(|seed| {
                        !seed.intersects(Effects::MAY_PANIC.union(Effects::MAY_CHECKED_PANIC))
                    });
            let no_wait = function.runtime_effects
                & Effects::MAY_BLOCK.union(Effects::MAY_SUSPEND).bits()
                == 0;
            checked.insert(
                function.id.clone(),
                Checked {
                    pure,
                    adt_calls: Arc::clone(&adt_calls),
                    fresh_storage_calls: Arc::clone(&fresh_storage_calls),
                    nonretaining: retention
                        .get(&unit)
                        .and_then(|m| m.get(&id))
                        .is_some_and(Option::is_none),
                    loan_types: Arc::clone(&loan_types),
                    fresh_types: Arc::clone(&fresh_types),
                    shareable_callable,
                    noncapturing_callable,
                    dispatch: false,
                    no_panic,
                    immutable_result: immutable_value(result, &immutable),
                    finite: verified_total && pure,
                    local_finite: pure && no_wait && bounded && !function.unknown,
                    local_no_panic,
                    verified_total,
                    immutable_types: Arc::clone(&immutable),
                    lambda_captures: Arc::clone(&captures),
                    array_loans: Arc::clone(&array_loans),
                    reference_arg_modes: Arc::clone(&reference_arg_modes),
                    expression_types: Arc::clone(&checked_types),
                    builtin_calls: Arc::clone(&builtin_calls),
                    io_calls: Arc::clone(&io_calls),
                },
            );
        };
        visit_named_bodies(&program, |id, body, result, verification_span| {
            let verified_total = verification_span
                .is_some_and(|span| proven.contains(&(span.file_id, span.start, span.end)));
            add(
                id,
                body.id,
                AstEvent::Block(body),
                result,
                verified_total,
                true,
                true,
            );
        });
        for (parent, child, lambda) in lambdas {
            let Some(parent) = bodies.get(&parent) else {
                continue;
            };
            let Some(callable @ (Type::Fn(_, result, _) | Type::Closure(_, result, _))) =
                expression_types
                    .get(&(parent.id.as_str(), lambda.span.start, lambda.span.end))
                    .copied()
            else {
                continue;
            };
            let event = match &lambda.body {
                LambdaBody::Block(body) => AstEvent::Block(body),
                LambdaBody::Expr(expr) => AstEvent::Expr(expr),
            };
            add(
                FunctionId::lambda(child),
                child,
                event,
                result,
                false,
                matches!(callable, Type::Fn(..)),
                captures.get(&lambda.id).is_some_and(Vec::is_empty),
            );
        }
    }
    let _visits = finish_facts(snapshot, &mut checked, &finite_intrinsics);
    #[cfg(test)]
    assert_fact_work(snapshot, _visits);
    Ok(checked)
}

#[cfg(test)]
fn assert_fact_work(snapshot: &Snapshot, visits: usize) {
    let edges: usize = snapshot.functions.iter().map(|f| f.callees.len()).sum();
    // Each of the seven peels visits every function once and every call edge
    // at most twice: once when indexing targets, once when releasing a caller.
    assert!(visits <= 7 * snapshot.functions.len() + 14 * edges);
    eprintln!(
        "checked functions={} edges={edges} graph_visits={visits}",
        snapshot.functions.len()
    );
}

#[derive(Clone, Copy)]
enum Property {
    Nonretaining,
    ShareableCallable,
    NoncapturingCallable,
    Pure,
    ImmutableResult,
    Finite,
    NoPanic,
}
impl Property {
    fn known(self, fact: &Checked) -> bool {
        match self {
            Self::Nonretaining => fact.nonretaining,
            Self::ShareableCallable => fact.shareable_callable,
            Self::NoncapturingCallable => fact.noncapturing_callable,
            Self::Pure => fact.pure,
            Self::ImmutableResult => fact.immutable_result,
            Self::Finite => fact.verified_total && fact.pure,
            Self::NoPanic => fact.no_panic,
        }
    }
    fn local(self, fact: &Checked) -> bool {
        match self {
            Self::Nonretaining
            | Self::ShareableCallable
            | Self::NoncapturingCallable
            | Self::Pure
            | Self::ImmutableResult => fact.dispatch,
            Self::Finite => fact.local_finite,
            Self::NoPanic => fact.local_no_panic,
        }
    }
    fn prove(self, fact: &mut Checked) {
        match self {
            Self::Nonretaining => fact.nonretaining = true,
            Self::ShareableCallable => fact.shareable_callable = true,
            Self::NoncapturingCallable => fact.noncapturing_callable = true,
            Self::Pure => fact.pure = true,
            Self::ImmutableResult => fact.immutable_result = true,
            Self::Finite => fact.finite = true,
            Self::NoPanic => fact.no_panic = true,
        }
    }
}
fn finish_facts(
    snapshot: &Snapshot,
    checked: &mut HashMap<String, Checked>,
    typed_leaves: &HashMap<String, super::builtins::Summary>,
) -> usize {
    // A resolved dispatch union performs no work of its own. Prove each
    // property only when every compiler-resolved target proves it; never infer
    // purity from a zero effect mask or treat an empty/unknown bucket as safe.
    let empty_types = Arc::new(HashMap::new());
    for function in &snapshot.functions {
        if target_union(function.synthetic_kind)
            && !function.unknown
            && !function.callees.is_empty()
            && !checked.contains_key(&function.id)
        {
            checked.insert(
                function.id.clone(),
                Checked {
                    pure: false,
                    adt_calls: Default::default(),
                    fresh_storage_calls: Default::default(),
                    nonretaining: false,
                    loan_types: Default::default(),
                    fresh_types: Default::default(),
                    shareable_callable: false,
                    noncapturing_callable: false,
                    dispatch: true,
                    no_panic: false,
                    immutable_result: false,
                    finite: false,
                    local_finite: true,
                    local_no_panic: true,
                    verified_total: false,
                    immutable_types: Arc::clone(&empty_types),
                    lambda_captures: Default::default(),
                    array_loans: Default::default(),
                    reference_arg_modes: Default::default(),
                    expression_types: Default::default(),
                    builtin_calls: Default::default(),
                    io_calls: Default::default(),
                },
            );
        }
    }
    // Finite builtin leaves discharge only progress. Panic freedom separately
    // requires their typed ABI summary; neither proves purity or result ownership.
    // Seven monotone DAG peels visit each node/edge a constant number of times.
    let mut visits = 0;
    for property in [
        Property::Nonretaining,
        Property::ShareableCallable,
        Property::NoncapturingCallable,
        Property::Pure,
        Property::ImmutableResult,
        Property::Finite,
        Property::NoPanic,
    ] {
        let mut reverse: HashMap<&str, Vec<&str>> = HashMap::new();
        let mut remaining = HashMap::new();
        let mut queue = VecDeque::new();
        for function in &snapshot.functions {
            visits += 1;
            let Some(fact) = checked.get(&function.id) else {
                continue;
            };
            let targets: Vec<_> = function
                .callees
                .iter()
                .filter(|id| {
                    visits += 1;
                    !typed_leaves.get(*id).is_some_and(|summary| match property {
                        Property::Finite => summary.finite(),
                        Property::NoPanic => summary.no_panic(),
                        _ => false,
                    })
                })
                .collect();
            if property.known(fact) || (property.local(fact) && targets.is_empty()) {
                queue.push_back(function.id.as_str());
            }
            remaining.insert(function.id.as_str(), targets.len());
            if property.local(fact) {
                for target in targets {
                    reverse
                        .entry(target.as_str())
                        .or_default()
                        .push(function.id.as_str());
                }
            }
        }
        let mut completed = HashSet::new();
        while let Some(id) = queue.pop_front() {
            if !completed.insert(id) {
                continue;
            }
            property.prove(checked.get_mut(id).expect("indexed checked body"));
            for caller in reverse.get(id).into_iter().flatten() {
                visits += 1;
                let count = remaining.get_mut(caller).expect("indexed caller");
                *count -= 1;
                if *count == 0 {
                    queue.push_back(caller);
                }
            }
        }
    }
    visits
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};
    struct Fixture(PathBuf);
    impl Fixture {
        fn new(source: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "willow-checked-parallel-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("main.wi"), source).unwrap();
            Self(path)
        }
        fn facts(&self) -> HashMap<String, Checked> {
            let path = fs::canonicalize(self.0.join("main.wi")).unwrap();
            let source = fs::read_to_string(&path).unwrap();
            let map = crate::diagnostics::SourceMap::new(path.to_str().unwrap(), &source);
            let mut inputs = crate::compiler_db::inputs::CompilerInputs::native(
                crate::CompilerOptions::debug(),
                self.0.clone(),
            );
            inputs.capture_analysis = true;
            let frontend = crate::run_frontend_with_inputs(
                &source,
                &self.0,
                &map,
                inputs,
                &mut crate::diagnostics::HumanEmitter,
            )
            .unwrap();
            let snapshot = crate::ai::snapshot(&frontend, &path, &source, None).unwrap();
            let mut captured = capture(&frontend, &snapshot).unwrap();
            snapshot
                .functions
                .iter()
                .filter_map(|f| Some((f.name.clone(), captured.remove(&f.id)?)))
                .collect()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn everyday_parallel_reads_and_writes() {
        let facts = Fixture::new("import std::collections::Map; import std::collections::FrozenMap; import std::collections::FrozenArray; fn integer(s:String)->Option<i64>{return s.parse_int();} fn float(s:String)->Option<f64>{return s.parse_f64();} fn integer_alias(s:String)->Option<i64>{return s.parse_i64();} fn empty(s:String)->bool{return s.is_empty();} fn empty_map(m:FrozenMap<i64,i64>)->bool{return m.is_empty();} fn empty_array(a:FrozenArray<i64>)->bool{return a.is_empty();} fn read(m:FrozenMap<i64,i64>)->i64{return m.get_or(0,0);} fn mutable_read(m:Map<i64,i64>)->i64{return m.get_or(0,0);} fn write(m:&mut Map<i64,i64>)->i64{return m.increment(0,1);} fn main(){}").facts();
        for name in [
            "integer",
            "integer_alias",
            "float",
            "empty",
            "empty_map",
            "empty_array",
            "read",
        ] {
            assert!(facts[name].pure, "{name}: {:?}", facts[name]);
            assert!(facts[name].finite, "{name}: {:?}", facts[name]);
            assert!(facts[name].immutable_result, "{name}: {:?}", facts[name]);
        }
        assert!(!facts["mutable_read"].pure);
        assert!(!facts["write"].pure);
        assert!(!facts["write"].finite);
    }

    #[test]
    fn parallel_std_builtin_checked_tables_are_shared_and_typed() {
        let facts = Fixture::new("fn first(x:i64)->i64{return x.wrapping_mul(3);} fn second(x:i64)->i64{return x.wrapping_add(1);} class User{pub fn wrapping_mul(self, x:i64)->i64{return x;}} fn lookalike(x:User)->i64{return x.wrapping_mul(3);} fn main(){}").facts();
        assert!(Arc::ptr_eq(
            &facts["first"].builtin_calls,
            &facts["second"].builtin_calls
        ));
        let calls = &facts["first"].builtin_calls;
        assert_eq!(calls.len(), 2);
        assert!(
            calls
                .values()
                .any(|id| *id == crate::semantic::intrinsics::Intrinsic::I64WrappingMul)
        );
        assert!(
            calls
                .values()
                .any(|id| *id == crate::semantic::intrinsics::Intrinsic::I64WrappingAdd)
        );
        assert!(!immutable_value(
            &Type::Generic("Option".into(), vec![Type::Array(Box::new(Type::I64))]),
            &HashMap::new()
        ));
    }

    #[test]
    fn checked_parallel_callable_capture_tables() {
        let facts = Fixture::new("fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(mask:i64){let a=run(|x:i64| x & mask,1);let b=run(|x:i64| x,2);} fn main(){}").facts();
        assert_eq!(facts["subject"].lambda_captures.len(), 2);
        assert!(Arc::ptr_eq(
            &facts["subject"].lambda_captures,
            &facts["run"].lambda_captures
        ));
        let lambdas: Vec<_> = facts
            .iter()
            .filter(|(name, _)| name.starts_with("<lambda "))
            .collect();
        assert_eq!(lambdas.len(), 2);
        assert!(lambdas.iter().all(|(_, fact)| fact.shareable_callable));
        let local = Fixture::new("fn subject(){let mut value=0;let f=|x:i64|->i64{value=x;return x;};let a=f(1);} fn main(){}").facts();
        let lambdas: Vec<_> = local
            .iter()
            .filter(|(name, _)| name.starts_with("<lambda "))
            .collect();
        assert_eq!(lambdas.len(), 1);
        assert!(lambdas.iter().all(|(_, fact)| !fact.shareable_callable));
    }

    #[test]
    fn checked_parallel_reuses_inferred_purity_and_finite_branches() {
        let facts = Fixture::new("class Record {pub value:i64;} fn read(r:Record)->i64 {return r.value;} fn choose(x:i64)->i64 {if x>0 {return x;} return 0;} fn outer(x:i64)->i64 {return choose(x);} fn recursive(x:i64)->i64 {return recursive(x);} fn indirect(f:&mut fn()->i64)->i64{return f();} fn output(){println(1);} fn main(){}").facts();
        for name in ["read", "choose", "outer"] {
            assert!(facts[name].pure, "{name}: {:?}", facts[name]);
            assert!(facts[name].no_panic, "{name}: {:?}", facts[name]);
            assert!(facts[name].finite, "{name}: {:?}", facts[name]);
        }
        assert_eq!(
            facts["read"]
                .immutable_types
                .get(&Type::Named("Record".into())),
            Some(&true)
        );
        assert!(facts["recursive"].pure);
        assert!(!facts["recursive"].finite);
        assert!(!facts["indirect"].pure);
        assert!(!facts["output"].pure);
    }

    #[test]
    fn checked_parallel_rejects_shared_mutation_and_conditional_proofs() {
        let facts = Fixture::new("class Record {pub value:i64;} fn change(r:&mut Record){r.value=1;} fn read(r:Record)->i64{return r.value;} @pure @verified fn bounded(n:i64)->i64 requires n>=0 ensures result==0 {let mut x=n;while x>0 invariant x>=0 variant x {x=x-1;}return x;} @pure @verified fn total()->i64 ensures result==0 {let mut x=3;while x>0 invariant x>=0 variant x {x=x-1;}return x;} fn main(){}").facts();
        assert!(!facts["read"].pure);
        assert_eq!(
            facts["read"]
                .immutable_types
                .get(&Type::Named("Record".into())),
            Some(&false)
        );
        assert!(!facts["bounded"].verified_total);
        assert!(!facts["bounded"].no_panic);
        assert!(!facts["bounded"].finite);
        assert!(facts["total"].pure);
        assert!(facts["total"].verified_total);
        assert!(facts["total"].no_panic);
        assert!(facts["total"].finite);
    }

    #[test]
    fn checked_parallel_unused_object_parameters_keep_loan_types() {
        for operation in ["fn hold(c:Cell){}", "fn hold(c:Cell){let n=c.value;}"] {
            let facts = Fixture::new(&format!("class Cell{{pub value:i64;pub fn put(&mut self){{self.value=7;}}}} {operation} fn id(n:i64)->i64{{n}} fn main(){{let a=new Cell(1);hold(a);id(a.value);}}" )).facts();
            let ty = Type::Named("Cell".into());
            assert_eq!(
                facts["main"].immutable_types.get(&ty),
                Some(&false),
                "{facts:?}"
            );
            assert!(facts["main"].loan_types.contains(&ty), "{facts:?}");
        }
    }

    #[test]
    fn checked_parallel_finite_dag_scaling() {
        for size in [8, 32, 128] {
            let mut source = String::from("fn leaf(x:i64)->i64{return x;} fn main(){}");
            for index in 0..size {
                let callee = if index == 0 {
                    "leaf".into()
                } else {
                    format!("chain{}", index - 1)
                };
                source.push_str(&format!(
                    "fn chain{index}(x:i64)->i64{{if x>0{{return {callee}(x);}}return 0;}}"
                ));
            }
            let facts = Fixture::new(&source).facts();
            assert_eq!(facts.len(), size + 2);
            assert!(facts.values().all(|f| f.pure && f.finite && f.no_panic));
        }
    }

    #[test]
    fn checked_parallel_imported_static_tables_are_pure() {
        for import in ["import flat::Tables;", "import flat::Tables as Alias;"] {
            let name = if import.contains("Alias") {
                "Alias"
            } else {
                "Tables"
            };
            let fixture = Fixture::new(&format!(
                "{import} @pure fn get()->i64{{return {name}::T[0];}} fn main(){{}}"
            ));
            fs::write(
                fixture.0.join("flat.wi"),
                "module flat; pub class Tables {pub const T:FrozenArray<i64>=[3];}",
            )
            .unwrap();
            assert!(fixture.facts()["get"].pure);
        }
    }

    #[test]
    fn checked_parallel_static_tables_are_pure() {
        let facts = Fixture::new("const TABLE: FrozenArray<i64> = [1,2]; class Tables {pub const A:FrozenArray<i64>=[3];} fn read(i:i64)->i64{return TABLE[i];} fn len()->i64{return TABLE.len();} fn associated(i:i64)->i64{return Tables::A[i];} fn main(){}").facts();
        assert!(facts["read"].pure);
        assert!(facts["len"].pure);
        assert!(facts["len"].no_panic);
        assert!(facts["associated"].pure);
    }

    #[test]
    fn checked_parallel_shares_immutable_type_results() {
        let facts = Fixture::new("class A {pub x:i64;} class B {pub a:A;} fn first(b:B)->i64{return b.a.x;} fn second(b:B)->i64{return b.a.x;} fn frozen(a:FrozenArray<i64>)->i64{return a.len();} fn forward(a:FrozenArray<i64>)->i64{return frozen(a);} fn overflow(a:FrozenArray<i64>,x:i64)->i64{return a.len()+x;} fn contract(a:FrozenArray<i64>)->i64 requires a.len()>0 {return a.len();} fn main(){}").facts();
        assert!(Arc::ptr_eq(
            &facts["first"].immutable_types,
            &facts["second"].immutable_types
        ));
        assert_eq!(
            facts["first"].immutable_types.get(&Type::Named("B".into())),
            Some(&true)
        );
        assert_eq!(
            facts["first"]
                .immutable_types
                .get(&Type::Generic("FrozenArray".into(), vec![Type::I64])),
            Some(&true)
        );
        assert!(facts["frozen"].pure);
        assert!(facts["frozen"].no_panic);
        assert!(facts["frozen"].finite);
        assert!(facts["forward"].no_panic);
        assert!(facts["forward"].finite);
        assert!(!facts["overflow"].no_panic);
        assert!(!facts["contract"].no_panic);
    }
    #[test]
    fn checked_parallel_instance_dispatch_chain_scaling() {
        for size in [8, 32, 128] {
            let mut source =
                String::from("class Value {pub x:i64; pub fn leaf(self)->i64{return self.x;}");
            for index in 0..size {
                let callee = if index == 0 {
                    "leaf".into()
                } else {
                    format!("step{}", index - 1)
                };
                source.push_str(&format!(
                    "pub fn step{index}(self)->i64{{return self.{callee}();}}"
                ));
            }
            source.push_str(&format!(
                "}} fn read(v:Value)->i64{{return v.step{}();}} fn main(){{}}",
                size - 1
            ));
            let facts = Fixture::new(&source).facts();
            assert!(facts["read"].pure && facts["read"].finite && facts["read"].no_panic);
            assert_eq!(
                facts.values().filter(|fact| fact.dispatch).count(),
                size + 1
            );
            assert!(
                facts
                    .values()
                    .all(|fact| fact.pure && fact.finite && fact.no_panic && fact.immutable_result)
            );
            eprintln!(
                "instance chain={size} dispatch_unions={} all_finite=true",
                size + 1
            );
        }
    }
}
