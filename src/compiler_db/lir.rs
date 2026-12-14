//! Body-addressed executable IR. Unit preparation preserves cross-function
//! optimization; only artifact offsets and symbol bindings remain resident.
use super::{ids::BodyIndex, lir_artifact::FlatLir, query::QueryTable};
use crate::driver::OverflowChecks;
use crate::id_collections::IdMap;
use crate::parser::ast::ExprKind;
use crate::{
    diagnostics::{Diagnostic, Span},
    ir::{
        lower::{self, SemanticFacts},
        lowered::{self, LirFunction},
    },
    module::{UnitId, artifacts::ArtifactStore},
    parser::{
        ast::*,
        iter::{AstEvent, AstWalk},
    },
    semantic::ids::{FunctionId, TypeId},
};
use anyhow::{Context, Result};
use std::{
    collections::{HashMap, VecDeque},
    rc::Rc,
    sync::Arc,
};

/// A lowered lambda: its expression, source span and the body it was stored under.
pub(crate) type LambdaSite = (ExprId, Span, BodyId);

/// A compiler-generated callable uses source coordinates, not a fresh semantic
/// body: cached artifacts can relocate both its parent and its originating call.
pub(crate) type GeneratedCallableSite = (BodyId, ExprId, Span);

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
enum LoweredLambdaSite {
    Source(LambdaSite),
    Generated(GeneratedCallableSite),
}

#[derive(Default)]
struct GeneratedUnit {
    sites: Vec<GeneratedCallableSite>,
    by_parent: HashMap<BodyId, Vec<(ExprId, Span)>>,
    bodies: HashMap<(BodyId, ExprId), usize>,
}

/// Diagnostics and lambda sites produced by [`LirQueries::lower_foreign`].
pub(crate) type ForeignLowering = (Vec<Diagnostic>, Vec<LambdaSite>);

/// One unit's body inventory: which semantic body each lowered function was
/// stored under. The bodies themselves live in the artifact store; nothing
/// here retains IR.
#[derive(Default)]
struct LirUnit {
    functions: Vec<(FunctionId, BodyId)>,
    lambdas: Vec<LoweredLambdaSite>,
    diagnostics: Arc<[Diagnostic]>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct LirInventory {
    functions: Vec<(FunctionId, BodyId)>,
    lambdas: Vec<LoweredLambdaSite>,
    diagnostics: Vec<Diagnostic>,
    bodies: Vec<(BodyId, FlatLir)>,
    generated: Vec<(GeneratedCallableSite, FlatLir)>,
}

struct Tracking {
    queries: Rc<std::cell::RefCell<super::incremental::SyntaxQueries>>,
    bodies: Rc<super::body::BodyQueries>,
}

pub(crate) struct LirQueries {
    tracking: std::cell::RefCell<Option<Tracking>>,
    store: Rc<ArtifactStore>,
    units: QueryTable<UnitId, LirUnit>,
    bodies: QueryTable<BodyId, usize>,
    generated: std::cell::RefCell<HashMap<UnitId, GeneratedUnit>>,
    /// Resolved arithmetic and shift checking policy.
    overflow_checks: OverflowChecks,
    call_trace: bool,
}

/// Whole-unit optimization runs once before dispatch. CFG finishing owns only
/// one body at a time and uses existing symbol IDs. Ordering of ordinary,
/// lifted, generated and foreign bodies is preserved by the ordered executor.
fn finish_source(source: lowered::SourceProgram) -> lowered::LirProgram {
    let function_count = source.functions.len();
    let mut sites = Vec::with_capacity(source.lambdas.len());
    let mut bodies = source.functions;
    for lambda in source.lambdas {
        sites.push((lambda.id, lambda.span));
        bodies.push(lambda.function);
    }
    let mut finished = super::parallel::map(bodies, lowered::finish_body);
    let lambdas = finished
        .split_off(function_count)
        .into_iter()
        .zip(sites)
        .map(|(function, (id, span))| lowered::LirLambda { id, span, function })
        .collect();
    lowered::LirProgram {
        functions: finished,
        lambdas,
    }
}

/// Preserve invariant diagnostics at the compiler boundary, including unused
/// functions. A missing fact must not degrade into a later "no lowered body".
fn require_complete_facts(diagnostics: &[Diagnostic]) -> Result<()> {
    if let Some(error) = diagnostics.iter().find(|d| {
        d.code == crate::diagnostics::ErrorCode::E0800
            && d.message.starts_with(crate::ir::lower::MISSING_FACT_PREFIX)
    }) {
        anyhow::bail!("{}", error.message);
    }
    Ok(())
}

impl LirQueries {
    pub(crate) fn with_query_context(mut self, context: &super::query::QueryContext) -> Self {
        self.units.set_context(context);
        self.bodies.set_context(context);
        self
    }

    pub(crate) fn new(store: Rc<ArtifactStore>, overflow_checks: OverflowChecks) -> Self {
        {
            let context = super::query::QueryContext::default();
            Self {
                overflow_checks,
                call_trace: true,
                tracking: Default::default(),
                store,
                units: QueryTable::in_context("lir_unit", &context),
                bodies: QueryTable::in_context("lir_body", &context),
                generated: Default::default(),
            }
        }
    }

    pub(crate) fn with_call_trace(mut self, call_trace: bool) -> Self {
        self.call_trace = call_trace;
        self
    }

    pub(crate) fn set_tracking(
        &self,
        queries: Rc<std::cell::RefCell<super::incremental::SyntaxQueries>>,
        bodies: Rc<super::body::BodyQueries>,
    ) {
        *self.tracking.borrow_mut() = Some(Tracking { queries, bodies });
    }

    fn derived<V: serde::Serialize + serde::de::DeserializeOwned>(
        &self,
        node: super::tracked::QueryNode,
        deps: Vec<super::tracked::QueryNode>,
        compute: impl FnOnce() -> Result<V>,
    ) -> Result<V> {
        let tracking = self.tracking.borrow();
        let Some(tracking) = tracking.as_ref() else {
            return compute();
        };
        let cached = tracking
            .queries
            .borrow_mut()
            .validate_derived_typed::<V>(node.clone(), deps.clone())?;
        if let Some(value) = cached {
            use super::incremental::DerivedCoordinates;
            let coordinates = tracking.queries.borrow().derived_coordinates(&node);
            let result = match coordinates {
                DerivedCoordinates::Current => return Ok(value),
                DerivedCoordinates::Previous => tracking.bodies.remap_cached(&value)?,
                DerivedCoordinates::Stale => compute()?,
            };
            tracking
                .queries
                .borrow_mut()
                .refresh_derived(node, &result)?;
            return Ok(result);
        }
        let result = compute()?;
        let wire = &result;
        tracking
            .queries
            .borrow_mut()
            .publish_derived(node, wire, deps)?;
        Ok(result)
    }

    /// Lower one unit and store every body it produces, returning the
    /// constructs HIR lowering could not express.
    ///
    /// The unit evaluator runs once and owns the lowering itself: call lowering
    /// and scalar-leaf inlining require all of a unit's functions together, so
    /// this is the lower bound for the analysis, not a driver convenience.
    /// Final CFG conversion and storage are memoized separately for each
    /// semantic body, including lifted lambdas, and emission addresses those
    /// bodies one at a time through [`LirQueries::body`].
    pub(crate) fn lower_unit(
        &self,
        unit: UnitId,
        program: &Program,
        index: &BodyIndex,
        tables: &SemanticFacts,
    ) -> Result<Arc<[Diagnostic]>> {
        Ok(Arc::clone(
            &self.evaluate(unit, program, index, tables)?.diagnostics,
        ))
    }

    fn evaluate(
        &self,
        unit: UnitId,
        program: &Program,
        index: &BodyIndex,
        tables: &SemanticFacts,
    ) -> Result<Arc<LirUnit>> {
        self.units.query(unit, || {
            let deps = self
                .tracking
                .borrow()
                .as_ref()
                .map(|tracking| tracking.bodies.lowering_dependencies(unit))
                .unwrap_or_default();
            let inventory = self.derived(super::tracked::QueryNode::LirUnit(unit), deps, || {
                let mut names = HashMap::new();
                let mut roots = Vec::new();
                let mut methods = Vec::new();
                for item in &program.items {
                    match item {
                        Item::Function(f) => {
                            if f.rust_bridge.is_some() {
                                continue;
                            }
                            names.insert(FunctionId::free(&f.name), f.body.id);
                            roots.push((f.body.id, AstEvent::Block(&f.body)));
                        }
                        Item::Class(c) => {
                            let owner = TypeId::from_source_name(&c.name);
                            for ctor in &c.constructors {
                                names.insert(FunctionId::method(owner, "init"), ctor.body.id);
                                methods.push((ctor.body.id, AstEvent::Block(&ctor.body)));
                            }
                            for m in c
                                .methods
                                .iter()
                                .filter(|m| index.foreign_default(unit, m).is_none())
                            {
                                names.insert(FunctionId::method(owner, &m.name), m.body.id);
                                methods.push((m.body.id, AstEvent::Block(&m.body)));
                            }
                            for field in c.fields.iter().filter(|field| field.is_static()) {
                                if let Some(expr) = &field.initializer {
                                    let static_id = index
                                        .static_id(expr.id())
                                        .context("missing static identity")?;
                                    let body = index
                                        .body(
                                            unit,
                                            super::ids::BodyOwner::StaticInitializer(static_id),
                                        )
                                        .context("missing static body identity")?;
                                    names.insert(
                                        FunctionId::method(
                                            owner,
                                            format!("$static_init.{}", field.name),
                                        ),
                                        body,
                                    );
                                    roots.push((body, AstEvent::Expr(expr)));
                                }
                            }
                        }
                        _ => {}
                    }
                }
                // Source lowering visits free/static functions, then class bodies.
                // Keep contextual lambda identities when injected defaults share
                // source ExprIds. No scan over every body for each lookup.
                roots.extend(methods);
                let mut lambdas = IdMap::default();
                let mut spawned = IdMap::default();
                for (root, event) in roots {
                    collect_callable_sites(index, root, event, &mut lambdas, &mut spawned)?;
                }
                let (hir, diagnostics) = lower::lower_program_except(program, tables, &|m| {
                    index.foreign_default(unit, m).is_some()
                });
                require_complete_facts(&diagnostics)?;
                let source = lowered::lower_source_program_with_diagnostics(
                    &hir,
                    self.overflow_checks,
                    self.call_trace,
                    // Native debug metadata accompanies every traced build.
                    self.call_trace,
                );
                let mut result = LirInventory {
                    diagnostics,
                    functions: Vec::new(),
                    lambdas: Vec::new(),
                    bodies: Vec::new(),
                    generated: Vec::new(),
                };
                let source = finish_source(source);
                for function in source.functions {
                    let name = function.name;
                    let body = *names
                        .get(&name)
                        .with_context(|| format!("missing body identity for {name}"))?;
                    result.bodies.push((body, FlatLir::from_function(function)));
                    result.functions.push((name, body));
                }
                for lambda in source.lambdas {
                    let function = FlatLir::from_function(lambda.function);
                    if let Some(body) = lambdas.get_mut(&lambda.id).and_then(VecDeque::pop_front) {
                        result.bodies.push((body, function));
                        result.lambdas.push(LoweredLambdaSite::Source((
                            lambda.id,
                            lambda.span,
                            body,
                        )));
                    } else {
                        let parent = spawned
                            .get_mut(&lambda.id)
                            .and_then(VecDeque::pop_front)
                            .context("missing lifted lambda or generated spawn identity")?;
                        let site = (parent, lambda.id, lambda.span);
                        result.generated.push((site, function));
                        result.lambdas.push(LoweredLambdaSite::Generated(site));
                    }
                }
                Ok(result)
            })?;
            for (body, function) in inventory.bodies {
                let function = self.derived(
                    super::tracked::QueryNode::LirBody(body),
                    vec![super::tracked::QueryNode::LirUnit(unit)],
                    || Ok(function),
                )?;
                self.bodies.query(body, || self.store.write(&function))?;
            }
            for (site, function) in inventory.generated {
                self.store_generated(unit, site, &function)?;
            }
            Ok(LirUnit {
                functions: inventory.functions,
                lambdas: inventory.lambdas,
                diagnostics: inventory.diagnostics.into(),
            })
        })
    }

    /// Lower and store the interface defaults that classes of other units
    /// copied from `scope`'s interfaces, in that declaring unit's
    /// scope: `scope` and `scope_tables` are its program and checked tables,
    /// and `classes` holds each receiver's class chain from its own unit. These
    /// bodies are left out of [`Self::lower_unit`], so each is lowered exactly
    /// once, by this call.
    pub(crate) fn lower_foreign(
        &self,
        scope: &Program,
        scope_tables: &SemanticFacts,
        receivers: &[lower::ForeignClass<'_>],
        classes: &HashMap<TypeId, crate::ir::typed_ast::HirClassInfo>,
        index: &BodyIndex,
    ) -> Result<ForeignLowering> {
        let (hir, diagnostics) =
            lower::lower_foreign_methods(scope, scope_tables, receivers, classes);
        require_complete_facts(&diagnostics)?;
        let mut names = HashMap::new();
        let mut lambdas = IdMap::default();
        let mut spawned = IdMap::default();
        for receiver in receivers {
            let owner = TypeId::from_source_name(receiver.key);
            for &(body, method) in &receiver.methods {
                names.insert(FunctionId::method(owner, &method.name), body);
                collect_callable_sites(
                    index,
                    body,
                    AstEvent::Block(&method.body),
                    &mut lambdas,
                    &mut spawned,
                )?;
            }
        }
        let source = lowered::lower_source_program_with_diagnostics(
            &hir,
            self.overflow_checks,
            self.call_trace,
            self.call_trace,
        );
        let source = finish_source(source);
        let functions = source.functions.into_iter().map(|function| {
            let body = names
                .get(&function.name)
                .copied()
                .with_context(|| format!("missing body identity for {}", function.name));
            (body, function)
        });
        for (body, function) in functions {
            let function = FlatLir::from_function(function);
            self.bodies.query(body?, || self.store.write(&function))?;
        }
        let mut lifted = Vec::with_capacity(source.lambdas.len());
        for lambda in source.lambdas {
            let function = FlatLir::from_function(lambda.function);
            if let Some(body) = lambdas.get_mut(&lambda.id).and_then(VecDeque::pop_front) {
                lifted.push((lambda.id, lambda.span, body));
                self.bodies.query(body, || self.store.write(&function))?;
            } else {
                let parent = spawned
                    .get_mut(&lambda.id)
                    .and_then(VecDeque::pop_front)
                    .context("missing lifted lambda or generated spawn identity")?;
                let unit = index
                    .owner(parent)
                    .context("generated callable parent has no unit")?
                    .0;
                self.store_generated(unit, (parent, lambda.id, lambda.span), &function)?;
            }
        }
        Ok((diagnostics, lifted))
    }

    /// Materialize a unit only for consumers that need a whole-program view,
    /// such as the textual dump. Native emission reads individual bodies.
    pub(crate) fn unit_program(&self, unit: UnitId) -> Result<lowered::LirProgram> {
        let inventory = self.units.query(unit, || {
            anyhow::bail!("LIR unit requested before lowering: {unit:?}")
        })?;
        Ok(lowered::LirProgram {
            functions: inventory
                .functions
                .iter()
                .map(|&(_, id)| self.body(id))
                .collect::<Result<_>>()?,
            lambdas: inventory
                .lambdas
                .iter()
                .map(|site| {
                    let (id, span, function) = match *site {
                        LoweredLambdaSite::Source((id, span, body)) => (id, span, self.body(body)?),
                        LoweredLambdaSite::Generated((parent, id, span)) => {
                            (id, span, self.generated_body(unit, parent, id)?)
                        }
                    };
                    Ok(lowered::LirLambda { id, span, function })
                })
                .collect::<Result<_>>()?,
        })
    }

    fn store_generated(
        &self,
        unit: UnitId,
        site: GeneratedCallableSite,
        function: &FlatLir,
    ) -> Result<()> {
        let mut units = self.generated.borrow_mut();
        let generated = units.entry(unit).or_default();
        if let std::collections::hash_map::Entry::Vacant(entry) =
            generated.bodies.entry((site.0, site.1))
        {
            entry.insert(self.store.write(function)?);
            generated.sites.push(site);
            generated
                .by_parent
                .entry(site.0)
                .or_default()
                .push((site.1, site.2));
        }
        Ok(())
    }

    /// Source-addressed inventory, including helpers inside copied defaults.
    /// Artifact offsets stay in this session and never enter serialized plans.
    pub(crate) fn generated_callables(&self, unit: UnitId) -> Vec<GeneratedCallableSite> {
        self.generated
            .borrow()
            .get(&unit)
            .map_or_else(Vec::new, |u| u.sites.clone())
    }

    /// Helpers for one contextual body, without rescanning the unit inventory.
    /// Foreign-default emission queries only its receiver copies, under the
    /// declaring provider's scope. Work is O(1 + helpers in this body).
    pub(crate) fn generated_in_body(&self, unit: UnitId, parent: BodyId) -> Vec<(ExprId, Span)> {
        self.generated
            .borrow()
            .get(&unit)
            .and_then(|unit| unit.by_parent.get(&parent))
            .cloned()
            .unwrap_or_default()
    }

    pub(crate) fn generated_body(
        &self,
        unit: UnitId,
        parent: BodyId,
        id: ExprId,
    ) -> Result<LirFunction> {
        let artifact = self
            .generated
            .borrow()
            .get(&unit)
            .and_then(|unit| unit.bodies.get(&(parent, id)))
            .copied()
            .context("generated callable requested before lowering")?;
        self.store.read::<FlatLir>(artifact)?.into_function()
    }

    pub(crate) fn body(&self, body: BodyId) -> Result<LirFunction> {
        let artifact = self.bodies.query(body, || {
            anyhow::bail!("LIR body requested before preparation: {body:?}")
        })?;
        self.store.read::<FlatLir>(*artifact)?.into_function()
    }
}

/// One postorder pass records source lambdas and compiler-generated spawn
/// bodies under the current lexical body, including contextual default copies.
fn collect_callable_sites(
    index: &BodyIndex,
    root: BodyId,
    event: AstEvent<'_>,
    lambdas: &mut IdMap<ExprId, VecDeque<BodyId>>,
    spawned: &mut IdMap<ExprId, VecDeque<BodyId>>,
) -> Result<()> {
    let mut parents = vec![root];
    for event in AstWalk::new(event) {
        match event {
            AstEvent::Expr(Expr {
                kind: ExprKind::Lambda { data: _lambda },

                id: _lambda_id,
                ..
            }) => {
                let body = index
                    .lambda_in(
                        *parents
                            .last()
                            .expect("AST traversal retains the enclosing callable identity"),
                        _lambda_id.to_owned(),
                    )
                    .context("missing contextual lambda body identity")?;
                parents.push(body);
            }
            AstEvent::ExitExpr(Expr {
                kind: ExprKind::Lambda { data: _lambda },

                id: _lambda_id,
                ..
            }) => {
                lambdas.entry(_lambda_id.to_owned()).or_default().push_back(
                    parents
                        .pop()
                        .expect("lambda exit matches a pushed callable identity"),
                );
            }
            AstEvent::ExitExpr(expr) if expr.spawn_keyword().is_some() => {
                spawned.entry(expr.id()).or_default().push_back(
                    *parents
                        .last()
                        .expect("AST traversal retains the enclosing callable identity"),
                );
            }
            _ => {}
        }
    }
    Ok(())
}

/// The lambdas nested in `block`, the body of the copy `copy`, with the
/// contextual body identity each has in that copy, innermost first: the
/// order lowering lifts them in.
pub(crate) fn copied_lambdas<'b>(
    index: &BodyIndex,
    copy: BodyId,
    block: &'b crate::parser::ast::Block,
) -> Result<
    Vec<(
        BodyId,
        crate::parser::ast::Expr<&'b crate::parser::ast::LambdaExpr>,
    )>,
> {
    let mut parents = vec![copy];
    let mut lambdas = Vec::new();
    for event in AstWalk::new(AstEvent::Block(block)) {
        match event {
            AstEvent::Expr(Expr {
                kind: ExprKind::Lambda { data: _lambda },

                id: _lambda_id,
                ..
            }) => {
                let body = index
                    .lambda_in(
                        *parents
                            .last()
                            .expect("AST traversal retains the enclosing callable identity"),
                        _lambda_id.to_owned(),
                    )
                    .context("missing contextual lambda body identity")?;
                parents.push(body);
            }
            AstEvent::ExitExpr(Expr {
                kind: ExprKind::Lambda { data: lambda },
                span: _lambda_span,
                id: _lambda_id,
                ..
            }) => {
                lambdas.push((
                    parents
                        .pop()
                        .expect("lambda exit matches a pushed callable identity"),
                    Expr {
                        kind: &**lambda,
                        span: *_lambda_span,
                        id: *_lambda_id,
                    },
                ));
            }
            _ => {}
        }
    }
    Ok(lambdas)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{module::artifacts::UnitArtifacts, semantic::TypeChecker};

    fn check(source: &str) -> (Program, BodyIndex, TypeChecker) {
        let (mut program, errors) =
            crate::parser::Parser::new(crate::lexer::Lexer::new(source).tokenize().unwrap())
                .parse();
        assert!(errors.is_empty(), "{errors:?}");
        let mut index = BodyIndex::default();
        index.register_program(&program);
        index.register_unit(&mut program, UnitId::ENTRY);
        let mut checker = TypeChecker::new();
        checker.check_program(&program);
        assert!(checker.errors.is_empty(), "{:?}", checker.errors);
        (program, index, checker)
    }

    #[test]
    fn generated_spawn_inventory_preserves_source_keys_and_linear_storage() {
        for width in [1, 8, 64, 256] {
            let calls: String = (0..width)
                .map(|i| format!("let task_{i} = spawn sleep({i}); task_{i}.join();"))
                .collect();
            let source = format!("fn main() {{ {calls} }}");
            let (program, index, checker) = check(&source);
            let Item::Function(main) = &program.items[0] else {
                panic!("main");
            };
            let tables = SemanticFacts::from_checker(&checker);
            let (hir, gaps) = lower::lower_program_with(&program, &tables);
            assert!(gaps.is_empty(), "{gaps:?}");
            let expected = lowered::lower_debug_program(&hir);
            assert_eq!(expected.lambdas.len(), width);
            let artifacts = UnitArtifacts::new().unwrap();
            let queries = LirQueries::new(Rc::clone(&artifacts.store), true.into());
            queries
                .lower_unit(UnitId::ENTRY, &program, &index, &tables)
                .unwrap();
            let sites = queries.generated_callables(UnitId::ENTRY);
            assert_eq!(sites.len(), width);
            assert_eq!(
                queries.generated_in_body(UnitId::ENTRY, main.body.id),
                sites
                    .iter()
                    .map(|&(_, id, span)| (id, span))
                    .collect::<Vec<_>>()
            );
            assert!(
                queries
                    .generated_in_body(UnitId::ENTRY, BodyId::fresh())
                    .is_empty()
            );
            let originals: std::collections::HashSet<_> = AstWalk::new(AstEvent::Block(&main.body))
                .filter_map(|event| match event {
                    AstEvent::Expr(expr) if expr.spawn_keyword().is_some() => Some(expr.id()),
                    _ => None,
                })
                .collect();
            for &(parent, id, span) in &sites {
                assert_eq!(parent, main.body.id);
                assert!(originals.contains(&id));
                assert!(span.start < span.end);
                let function = queries.generated_body(UnitId::ENTRY, parent, id).unwrap();
                assert_eq!(function.params.len(), 1);
                assert_eq!(
                    function.return_type,
                    crate::semantic::ids::SemanticType::Void
                );
                assert!(function.captures.is_empty());
            }
            for _ in 0..4 {
                queries
                    .lower_unit(UnitId::ENTRY, &program, &index, &tables)
                    .unwrap();
                assert_eq!(queries.unit_program(UnitId::ENTRY).unwrap(), expected);
                assert_eq!(queries.generated_callables(UnitId::ENTRY).len(), width);
            }
            assert_eq!(queries.units.stats().computations, 1);
            assert_eq!(queries.bodies.stats().computations, 1);
            assert_eq!(
                queries.generated.borrow()[&UnitId::ENTRY].bodies.len(),
                width
            );
            assert!(
                queries
                    .generated_body(UnitId::ENTRY, BodyId::fresh(), sites[0].1)
                    .is_err()
            );
        }
    }

    #[test]
    fn generated_spawn_inventory_keeps_nested_source_lambda_parent() {
        let (program, index, checker) =
            check("fn main() { let f = || { let task = spawn yield(); task.join(); }; f(); }");
        let artifacts = UnitArtifacts::new().unwrap();
        let queries = LirQueries::new(Rc::clone(&artifacts.store), true.into());
        queries
            .lower_unit(
                UnitId::ENTRY,
                &program,
                &index,
                &SemanticFacts::from_checker(&checker),
            )
            .unwrap();
        let sites = queries.generated_callables(UnitId::ENTRY);
        assert_eq!(sites.len(), 1);
        let (parent, _, _) = sites[0];
        assert!(matches!(
            index.owner(parent),
            Some((UnitId::ENTRY, super::super::ids::BodyOwner::Lambda { .. }))
        ));
        let dump = queries.unit_program(UnitId::ENTRY).unwrap();
        assert_eq!(dump.lambdas.len(), 2);
        assert_eq!(dump.lambdas[0].id, sites[0].1);
        assert!(dump.lambdas[0].function.params.is_empty());
    }

    #[test]
    fn generated_callable_artifacts_never_serialize_session_offsets() {
        let source = "fn main() { let task = spawn yield(); task.join(); }";
        let (program, index, checker) = check(source);
        let artifacts = UnitArtifacts::new().unwrap();
        let queries = LirQueries::new(Rc::clone(&artifacts.store), true.into());
        queries
            .lower_unit(
                UnitId::ENTRY,
                &program,
                &index,
                &SemanticFacts::from_checker(&checker),
            )
            .unwrap();
        let site = queries.generated_callables(UnitId::ENTRY)[0];
        let body = queries
            .generated_body(UnitId::ENTRY, site.0, site.1)
            .unwrap();
        let inventory = LirInventory {
            functions: Vec::new(),
            lambdas: vec![LoweredLambdaSite::Generated(site)],
            diagnostics: Vec::new(),
            bodies: Vec::new(),
            generated: vec![(site, FlatLir::from_function(body.clone()))],
        };
        let wire = serde_json::to_vec(&inventory).unwrap();
        let restored: LirInventory = serde_json::from_slice(&wire).unwrap();
        assert_eq!(restored.generated.len(), 1);
        let (key, function) = restored.generated.into_iter().next().unwrap();
        assert_eq!(key, site);
        assert_eq!(function.into_function().unwrap(), body);
        // Loading into a different artifact store reconstructs its own offset.
        let next_artifacts = UnitArtifacts::new().unwrap();
        let next = LirQueries::new(Rc::clone(&next_artifacts.store), true.into());
        next_artifacts
            .store
            .write(&"unrelated artifact shifts the offset")
            .unwrap();
        let flat = FlatLir::from_function(body.clone());
        next.store_generated(UnitId::ENTRY, key, &flat).unwrap();
        next.store_generated(UnitId::ENTRY, key, &flat).unwrap();
        assert_eq!(
            next.generated_in_body(UnitId::ENTRY, key.0),
            [(key.1, key.2)]
        );
        // A copied default can retain the source expression id, but its
        // contextual parent owns a different helper and artifact.
        let copy = (BodyId::fresh(), key.1, key.2);
        next.store_generated(UnitId::ENTRY, copy, &flat).unwrap();
        assert_eq!(next.generated_callables(UnitId::ENTRY).len(), 2);
        assert_eq!(
            next.generated_in_body(UnitId::ENTRY, copy.0),
            [(copy.1, copy.2)]
        );
        assert_eq!(
            next.generated_in_body(UnitId::ENTRY, key.0),
            [(key.1, key.2)]
        );
        assert_eq!(
            next.generated_body(UnitId::ENTRY, key.0, key.1).unwrap(),
            body
        );
    }

    #[test]
    fn semantic_facts_error_does_not_promote_ordinary_lowering_gaps() {
        let gap = Diagnostic::new(
            crate::diagnostics::Severity::Error,
            crate::diagnostics::ErrorCode::E0800,
            "unsupported standalone construct",
        );
        assert!(require_complete_facts(&[gap]).is_ok());
    }

    #[test]
    fn semantic_facts_missing_entry_reaches_compiler_error() {
        let (program, index, mut checker) = check("fn unused() -> i64 { return 1; } fn main() {}");
        checker.expr_types.clear();
        let artifacts = UnitArtifacts::new().unwrap();
        let queries = LirQueries::new(Rc::clone(&artifacts.store), true.into());
        let error = queries
            .lower_unit(
                UnitId::ENTRY,
                &program,
                &index,
                &SemanticFacts::from_checker(&checker),
            )
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("missing required semantic fact: expression type"),
            "{error:#}"
        );
        assert_eq!(queries.bodies.stats().computations, 0);
    }

    fn compare(source: &str) -> (usize, usize) {
        let (program, index, checker) = check(source);
        let tables = SemanticFacts::from_checker(&checker);
        let (hir, gaps) = lower::lower_program_with(&program, &tables);
        assert!(gaps.is_empty(), "{gaps:?}");
        let expected = lowered::lower_debug_program(&hir);
        let count = expected.functions.len() + expected.lambdas.len();
        let artifacts = UnitArtifacts::new().unwrap();
        let queries = LirQueries::new(Rc::clone(&artifacts.store), true.into());
        let diagnostics = queries
            .lower_unit(UnitId::ENTRY, &program, &index, &tables)
            .unwrap();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        for _ in 0..4 {
            let again = queries
                .lower_unit(UnitId::ENTRY, &program, &index, &tables)
                .unwrap();
            assert!(Arc::ptr_eq(&diagnostics, &again));
            assert_eq!(queries.unit_program(UnitId::ENTRY).unwrap(), expected);
        }
        assert_eq!(queries.units.stats().computations, 1);
        assert_eq!(queries.bodies.stats().computations, count);
        assert_eq!(queries.bodies.stats().hits, count * 4);
        (expected.functions.len(), expected.lambdas.len())
    }

    #[test]
    fn body_queries_preserve_cross_function_optimization_and_nested_closures() {
        assert_eq!(
            compare(
                r#"
            fn twice(n: i64) -> i64 { return n * 2; }
            fn apply(f: fn(i64) -> i64) -> i64 { return f(2); }
            fn main() {
                let extra = 38;
                println(apply(|x: i64| { let nested = |y: i64| twice(y) + extra; return nested(x); }));
            }
        "#
            ),
            (3, 2)
        );
    }

    #[test]
    fn body_queries_preserve_methods_constructor_static_async_and_cleanup() {
        assert_eq!(
            compare(
                r#"
            class Box {
                pub static seed: i64 = 7;
                pub value: i64;
                pub init(self, value: i64) { self.value = value; }
                pub fn get(self) -> i64 { defer { println(1); } return self.value; }
            }
            fn fetch() -> i64 { sleep(1); return 42; }
            fn main() { let b = new Box(fetch()); println(b.get()); }
        "#
            ),
            (5, 0)
        );
    }

    #[test]
    fn body_query_counts_scale_with_distinct_bodies_not_requests() {
        for count in [16, 64, 256] {
            let source: String = (0..count)
                .map(|i| {
                    format!(
                        "fn body_{i}(n: i64) -> i64 {{ let f = |x: i64| x + n; return f(2); }}\n"
                    )
                })
                .collect();
            assert_eq!(compare(&source), (count, count));
        }
    }
}
