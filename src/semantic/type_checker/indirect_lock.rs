//! E2604 for waits reached through function values; see
//! [`crate::semantic::indirect_lock`] for the address-taken model.

use crate::parser::ast::ExprKind;
use std::cell::RefCell;
use std::collections::HashMap;

use crate::compiler_db::effects::EffectWitness;
use crate::compiler_db::effects::waiting::{
    ArgumentWait, FUNCTION_VALUE_HELP, FUNCTION_VALUE_WAIT,
};
use crate::diagnostics::{Diagnostic, ErrorCode, Label, Severity, Span};
use crate::parser::ast::{CallArg, Expr, Type};
use crate::semantic::call_graph::CallGraph;
use crate::semantic::effects::EffectFacts;
use crate::semantic::ids::{FunctionId, TypeId};
use crate::semantic::indirect_lock::{
    FunctionValue, IndirectCall, ValueMasks, arity_bit, close_reach,
};

use super::TypeChecker;
use crate::semantic::wait_summary::{Control, Evaluator, Scalar, Summary, Term};
type WaitAdviceDomains = HashMap<Span, Vec<Vec<(Scalar, String)>>>;

#[derive(Default)]
struct CapturedWaitSites {
    sites: Vec<(FunctionId, Span, usize)>,
    advice_domains: WaitAdviceDomains,
    anchors: HashMap<FunctionId, (FunctionId, Span)>,
    independently_safe: HashMap<Span, Vec<FunctionId>>,
    dispatch: crate::semantic::wait_summary::dispatch::Controls,
}

type WaitBody<'a> = (
    FunctionId,
    crate::parser::ast::BodyId,
    Vec<(&'a str, bool)>,
    crate::parser::iter::AstEvent<'a>,
    Span,
    (FunctionId, Span),
    std::sync::Arc<crate::semantic::param_effects::ScalarWrites<'a>>,
);

fn annotate_wait_operations(
    summary: &mut Summary,
    constructors: &HashMap<Span, FunctionId>,
    operations: &HashMap<Span, (String, bool)>,
    dispatch: &mut HashMap<usize, crate::semantic::wait_summary::dispatch::Kind>,
) {
    for (node, location) in summary.locations.iter().enumerate() {
        if matches!(summary.controls[node], Control::Dispatch { .. })
            && location.is_some_and(|span| constructors.contains_key(&span))
        {
            dispatch.insert(node, crate::semantic::wait_summary::dispatch::Kind::Static);
        }
        if matches!(summary.controls[node], Control::Wait)
            && let Some(operation) = location.and_then(|span| operations.get(&span))
        {
            summary.operations.insert(node, operation.0.clone());
            if operation.1 {
                summary.blocking_controls.insert(node);
            }
        }
    }
}

/// Bridges have no Willow body, and a contract adds checks around the body.
fn has_captured_wait_body(function: &crate::parser::ast::FunctionDecl) -> bool {
    function.rust_bridge.is_none() && function.requires.is_empty() && function.ensures.is_empty()
}

fn uncaptured_functions(
    program: &crate::parser::ast::Program,
) -> impl Iterator<Item = FunctionId> + '_ {
    program.items.iter().filter_map(|item| match item {
        crate::parser::ast::Item::Function(function) if !has_captured_wait_body(function) => {
            Some(FunctionId::free_from_source_name(&function.name))
        }
        _ => None,
    })
}

fn scalar_wait_bodies<'a>(program: &'a crate::parser::ast::Program) -> Vec<WaitBody<'a>> {
    use crate::parser::ast::{Item, ParamMode};
    use crate::parser::iter::AstEvent;
    let mut bodies = Vec::new();
    let mut add = |owner,
                   params: &'a [crate::parser::ast::Param],
                   body: &'a crate::parser::ast::Block,
                   anchor: Span| {
        bodies.push((
            owner,
            body.id,
            params
                .iter()
                .map(|p| {
                    (
                        p.name.as_str(),
                        matches!(p.mode, ParamMode::Reference { .. }),
                    )
                })
                .collect(),
            AstEvent::Block(body),
            body.span,
            (owner, anchor),
            std::sync::Arc::new(crate::semantic::param_effects::ScalarWrites::new(body)),
        ));
    };
    for item in &program.items {
        match item {
            Item::Function(function) if has_captured_wait_body(function) => {
                add(
                    FunctionId::free_from_source_name(&function.name),
                    &function.params,
                    &function.body,
                    function.span,
                );
            }
            Item::Class(class) => {
                let class_id = crate::semantic::ids::TypeId::local(&class.name);
                for constructor in &class.constructors {
                    add(
                        FunctionId::method(class_id, "init"),
                        &constructor.params,
                        &constructor.body,
                        constructor.span,
                    );
                }
                for method in &class.methods {
                    if method.constraint.is_none() && !method.is_default_injected {
                        add(
                            FunctionId::method(class_id, &method.name),
                            &method.params,
                            &method.body,
                            method.span,
                        );
                    }
                }
            }
            Item::Interface(interface) => {
                for method in &interface.methods {
                    if let Some(body) = &method.default_body {
                        add(
                            super::interface_default_effect_id(&interface.name, &method.name),
                            &method.params,
                            body,
                            method.span,
                        );
                    }
                }
            }
            _ => {}
        }
    }
    bodies
}

struct WaitCaptureIndex<'a> {
    super_methods: std::collections::HashSet<Span>,
    std_aliases: HashMap<String, String>,
    memberwise: HashMap<Span, std::sync::Arc<Vec<String>>>,
    capture_slots: HashMap<crate::parser::ast::ExprId, Vec<(&'a str, bool)>>,
    lock_spans: std::collections::HashSet<Span>,
    indirect_spans: std::collections::HashSet<Span>,
    indirect_targets: HashMap<(FunctionId, Span), Scalar>,
    open_targets: HashMap<(FunctionId, Span), (u64, Option<String>)>,
    callable_values: HashMap<(Option<FunctionId>, Span), FunctionId>,
}
impl<'a> WaitCaptureIndex<'a> {
    fn new(checker: &'a TypeChecker) -> Self {
        let memberwise: HashMap<_, _> = checker
            .indirect_lock
            .memberwise
            .iter()
            .map(|(span, fields)| (*span, std::sync::Arc::new(fields.clone())))
            .collect();
        let capture_slots: HashMap<_, _> = checker
            .lambda_captures
            .iter()
            .map(|(id, captures)| {
                (
                    *id,
                    captures
                        .iter()
                        .map(|capture| (capture.name.as_str(), capture.mutable))
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        let lock_spans: std::collections::HashSet<_> = checker
            .effect_inputs
            .sites
            .iter()
            .map(|site| site.span)
            .chain(checker.indirect_lock.lock_sites.iter().map(|site| site.0))
            .collect();
        let indirect_spans: std::collections::HashSet<_> = checker
            .indirect_lock
            .calls
            .iter()
            .map(|call| call.span)
            .collect();
        let indirect_targets: HashMap<_, _> = checker
            .indirect_lock
            .calls
            .iter()
            .filter_map(|call| {
                let mut targets = call.targets.clone()?;
                targets.sort_unstable();
                targets.dedup();
                let value = match targets.as_slice() {
                    [target] => Scalar::callable(*target),
                    [] => return None,
                    targets if targets.len() <= 64 => Scalar::callable_set(targets),
                    _ => return None,
                };
                Some(((call.caller, call.span), value))
            })
            .collect();
        let open_targets: HashMap<_, _> = checker
            .indirect_lock
            .calls
            .iter()
            .filter(|call| call.targets.is_none())
            .map(|call| ((call.caller, call.span), (call.bit, call.key.clone())))
            .collect();
        let callable_values: HashMap<_, _> = checker
            .indirect_lock
            .values
            .iter()
            .filter_map(|value| Some(((value.creator, value.span), value.target?)))
            .collect();
        let std_aliases = checker
            .imported_std_modules
            .iter()
            .map(|(alias, module)| (alias.clone(), module.module.clone()))
            .collect();
        Self {
            super_methods: checker
                .analysis_symbols
                .super_calls
                .iter()
                .copied()
                .collect(),
            std_aliases,
            memberwise,
            capture_slots,
            lock_spans,
            indirect_spans,
            indirect_targets,
            open_targets,
            callable_values,
        }
    }
}

impl TypeChecker {
    fn wait_scalar_constant(
        &self,
        expression: &Expr,
    ) -> Option<crate::semantic::wait_summary::Scalar> {
        let ty = self.expr_types.get(&expression.id())?;
        let (Type::Named(name) | Type::Generic(name, _)) = ty else {
            return None;
        };
        let info = self.symbols.lookup_enum(name)?;
        let variant = match &expression.kind {
            ExprKind::StaticCall { data }
                if self
                    .symbols
                    .lookup_enum(&data.class)
                    .is_some_and(|owner| owner.name == info.name) =>
            {
                data.method.as_str()
            }
            ExprKind::Call { data }
                if self.enum_variant_resolutions.contains_key(&expression.id()) =>
            {
                data.callee.as_str()
            }
            ExprKind::Var { name }
                if self.enum_variant_resolutions.contains_key(&expression.id()) =>
            {
                name.as_str()
            }
            _ => return None,
        };
        let ordinal = info
            .variants
            .iter()
            .position(|candidate| candidate.name == variant)?;
        // A tag alone cannot decide equality of payload-bearing values.
        // Preserve unknown rather than treating distinct payloads as equal.
        if !info.variants[ordinal].payload_types.is_empty() {
            return None;
        }
        Some(crate::semantic::wait_summary::Scalar::Variant(
            crate::semantic::ids::TypeId::from_source_name(&info.name),
            u32::try_from(ordinal).ok()?,
        ))
    }

    /// Capture checked bodies once and share argument applications across lock
    /// sites. Missing bodies and unresolved operations remain conservative.
    pub(super) fn refine_scalar_lock_sites(
        &mut self,
        program: &crate::parser::ast::Program,
        retain: bool,
        coarse: &EffectFacts<EffectWitness>,
    ) {
        use crate::parser::ast::LambdaBody;
        use crate::parser::iter::{AstEvent, AstWalk};
        let mut summaries = HashMap::new();
        let mut captured_sites = CapturedWaitSites::default();
        if retain {
            self.capture_wait_declarations(program);
        }
        let index = WaitCaptureIndex::new(self);
        let constructors: HashMap<_, _> = self.indirect_lock.super_calls.iter().copied().collect();
        let mut bodies = scalar_wait_bodies(program);
        // Several lexical bodies can share one checked callable identity (for
        // example constructors). Capture each once, then union through a shared
        // dispatch summary instead of replacing an earlier body.
        let mut multiplicity = HashMap::new();
        for (owner, ..) in &bodies {
            *multiplicity.entry(*owner).or_insert(0usize) += 1;
        }
        let mut alternatives: HashMap<FunctionId, (usize, Vec<FunctionId>)> = HashMap::new();
        while let Some((owner, body_id, parameters, root, mutation_root, anchor, writes)) =
            bodies.pop()
        {
            let storage_owner = if multiplicity.get(&owner).copied().unwrap_or(1) > 1 {
                let identity =
                    FunctionId::free_from_source_name(&format!("$wait_body::{owner}::{body_id:?}"));
                let (width, targets) = alternatives.entry(owner).or_default();
                *width = (*width).max(parameters.len());
                targets.push(identity);
                identity
            } else {
                owner
            };
            captured_sites.anchors.insert(storage_owner, anchor);
            let mut nested = AstWalk::new(root);
            while let Some(event) = nested.next() {
                if let AstEvent::Lambda(lambda) = event {
                    nested.skip_children();
                    let id = self
                        .body_queries
                        .as_ref()
                        .and_then(|queries| queries.index().lambda_in(body_id, lambda.id))
                        .or(match &lambda.kind.body {
                            LambdaBody::Block(block) => Some(block.id),
                            LambdaBody::Expr(_) => None,
                        });
                    if let Some(id) = id {
                        bodies.push((
                            FunctionId::lambda(id),
                            id,
                            lambda
                                .kind
                                .params
                                .iter()
                                .map(|p| (p.name.as_str(), false))
                                .chain(
                                    index
                                        .capture_slots
                                        .get(&lambda.id)
                                        .into_iter()
                                        .flatten()
                                        .copied(),
                                )
                                .collect(),
                            match &lambda.kind.body {
                                LambdaBody::Block(block) => AstEvent::Block(block),
                                LambdaBody::Expr(expr) => AstEvent::Expr(expr),
                            },
                            lambda.span,
                            anchor,
                            std::sync::Arc::clone(&writes),
                        ));
                    }
                }
            }
            let mut captured = crate::semantic::wait_summary::capture::capture_body(
                root,
                crate::semantic::wait_summary::capture::BodyBindings {
                    parameters: &parameters,
                    captures: &index.capture_slots,
                    constructors: &constructors,
                },
                |name| {
                    (
                        writes.invalidates(mutation_root, name),
                        writes.sealed(mutation_root, name),
                    )
                },
                |expression| {
                    self.wait_scalar_constant(expression).or_else(|| {
                        index
                            .callable_values
                            .get(&(Some(owner), expression.span()))
                            .map(|target| Scalar::callable(*target))
                    })
                },
                |scrutinee, pattern| self.wait_pattern_constant(scrutinee, pattern),
                |expression, terms| {
                    self.capture_wait_indexed_operation(owner, expression, terms, &index)
                },
            );
            let mut operations = HashMap::new();
            let mut site_walk = AstWalk::new(root);
            while let Some(event) = site_walk.next() {
                if matches!(event, AstEvent::Lambda(_)) {
                    site_walk.skip_children();
                    continue;
                }
                let AstEvent::Expr(expression) = event else {
                    continue;
                };
                if let Some(operation) = self.scalar_wait_operation(expression) {
                    operations.insert(expression.span(), operation);
                }
                if let Some(&(_, operation)) = captured.expression_effects.get(&expression.id())
                    && matches!(
                        captured.summary.controls[operation],
                        Control::Dispatch { .. }
                    )
                    && let Some(kind) = self.wait_dispatch_kind(
                        expression,
                        index.super_methods.contains(&expression.span()),
                    )
                {
                    captured_sites
                        .dispatch
                        .entry(storage_owner)
                        .or_default()
                        .insert(operation, kind);
                }
                if index.lock_spans.contains(&expression.span())
                    && matches!(
                        expression.kind,
                        ExprKind::Call { .. }
                            | ExprKind::MethodCall { .. }
                            | ExprKind::StaticCall { .. }
                            | ExprKind::New { .. }
                    )
                    && let Some(&(node, operation)) =
                        captured.expression_effects.get(&expression.id())
                {
                    captured_sites
                        .sites
                        .push((storage_owner, expression.span(), node));
                    let targets = if let Control::Dispatch { targets, .. } =
                        &captured.summary.controls[operation]
                    {
                        Some(targets.clone())
                    } else {
                        self.analysis_calls
                            .get(&expression.id())
                            .and_then(|target| {
                                target.map(|target| vec![self.effect_index.local_target(target)])
                            })
                    };
                    if let Some(targets) = targets.filter(|targets| {
                        self.independent_lock_targets(expression.span(), targets, coarse)
                    }) {
                        captured_sites
                            .independently_safe
                            .insert(expression.span(), targets);
                    }
                    let args = match &expression.kind {
                        ExprKind::Call { data } => &data.args,
                        ExprKind::MethodCall { data } => &data.args,
                        ExprKind::StaticCall { data } => &data.args,
                        ExprKind::New { data } => &data.args,
                        _ => unreachable!("call site filter"),
                    };
                    // Builtin callback invocations use the callback's argument
                    // slots, which need not correspond to the builtin's slots.
                    let domains = if self.builtin_calls.checked(&expression.id()).is_none()
                        && self.builtin_calls.free(&expression.id()).is_none()
                    {
                        self.wait_advice_domains(args)
                    } else {
                        Vec::new()
                    };
                    captured_sites
                        .advice_domains
                        .insert(expression.span(), domains);
                }
            }
            annotate_wait_operations(
                &mut captured.summary,
                &constructors,
                &operations,
                captured_sites.dispatch.entry(storage_owner).or_default(),
            );
            summaries.insert(storage_owner, captured.summary);
        }
        self.finish_scalar_lock_capture(
            program,
            coarse,
            summaries,
            captured_sites,
            alternatives,
            retain,
        );
    }

    fn finish_scalar_lock_capture(
        &mut self,
        program: &crate::parser::ast::Program,
        coarse: &EffectFacts<EffectWitness>,
        mut summaries: HashMap<FunctionId, Summary>,
        mut captured_sites: CapturedWaitSites,
        alternatives: HashMap<FunctionId, (usize, Vec<FunctionId>)>,
        retain: bool,
    ) {
        for (owner, (width, targets)) in alternatives {
            let mut summary = Summary::new(width);
            let arguments = (0..width)
                .map(|slot| summary.terms.push(Term::Formal(slot)))
                .collect();
            summary.entry = summary.control(Control::Dispatch { targets, arguments });
            captured_sites.dispatch.entry(owner).or_default().insert(
                summary.entry,
                crate::semantic::wait_summary::dispatch::Kind::Static,
            );
            summaries.insert(owner, summary);
        }
        self.add_declaration_wait_unions(program, &mut summaries, &mut captured_sites.dispatch);
        self.add_uncaptured_wait_proofs(program, coarse, &mut summaries);
        crate::query_stats::query_cache(|| {
            serde_json::json!({"argument_wait_capture": {
                "bodies": captured_sites.anchors.len(),
                "nodes": summaries.values().map(Summary::node_count).sum::<usize>(),
            }})
            .to_string()
        });
        // Keep captured summaries intact for cross-unit dependency tracking.
        // Final assembly invalidates independent proofs with open callees.
        for &span in captured_sites.independently_safe.keys() {
            self.judged_locks.insert(span, None);
        }
        self.judge_scalar_lock_sites(summaries, captured_sites, retain);
    }

    fn independent_lock_targets(
        &self,
        span: Span,
        targets: &[FunctionId],
        coarse: &EffectFacts<EffectWitness>,
    ) -> bool {
        // Runtime facts omit parameterized callback effects. They cannot erase
        // a waiting or unresolved judgment from the contract solver.
        !targets.is_empty()
            && !matches!(self.judged_locks.get(&span), Some(Some(_)))
            && targets.iter().all(|target| {
                coarse.get(target).is_some_and(|facts| {
                    !facts.intersects(crate::compiler_db::effects::LOCK_EFFECT_WAIT)
                }) && self.lock_wait_cause(target, span, coarse).is_none()
            })
    }

    fn add_uncaptured_wait_proofs(
        &self,
        program: &crate::parser::ast::Program,
        coarse: &EffectFacts<EffectWitness>,
        summaries: &mut HashMap<FunctionId, Summary>,
    ) {
        // Callables without a captured body (function values, Rust bridges and
        // functions with contracts) keep the independent proof of the coarse
        // solver. Unproven ones stay absent, which the evaluator reads as waiting.
        for target in self
            .indirect_lock
            .values
            .iter()
            .filter_map(|value| value.target)
            .chain(uncaptured_functions(program))
        {
            if !summaries.contains_key(&target)
                // Imported function values must resolve to their owning unit's
                // parameterized body. A coarse empty placeholder would shadow
                // that body and discard callbacks supplied by this call site.
                && !self.effect_queries.as_ref().is_some_and(|(queries, unit)| {
                    queries
                        .external_target(*unit, &target, &self.effect_index.imports)
                        .is_some_and(|(provider, _)| provider != *unit)
                })
                && coarse.get(&target).is_some_and(|facts| {
                    !facts.intersects(crate::compiler_db::effects::LOCK_EFFECT_WAIT)
                })
                && self
                    .lock_wait_cause(&target, Span::dummy(), coarse)
                    .is_none()
            {
                summaries.insert(target, Summary::new(0));
            }
        }
    }

    fn scalar_wait_operation(&self, expression: &Expr) -> Option<(String, bool)> {
        use crate::semantic::{effects::RuntimeEffects, intrinsics::builtin_target_effects};
        if let Some(intrinsic) = self.builtin_calls.candidate(&expression.id())
            && let Some(name) = intrinsic.wait_name()
        {
            Some((
                name.to_owned(),
                intrinsic
                    .runtime_effects()
                    .intersects(RuntimeEffects::MAY_BLOCK),
            ))
        } else {
            self.builtin_calls.free(&expression.id()).map(|builtin| {
                let target = builtin.function_id();
                (
                    target.to_string(),
                    builtin_target_effects(&target)
                        .is_some_and(|effects| effects.intersects(RuntimeEffects::MAY_BLOCK)),
                )
            })
        }
    }

    fn add_declaration_wait_unions(
        &self,
        program: &crate::parser::ast::Program,
        summaries: &mut HashMap<FunctionId, Summary>,
        dispatch: &mut crate::semantic::wait_summary::dispatch::Controls,
    ) {
        // Declaration-built unions share one dispatch summary across all
        // call sites. This covers injected defaults and interface dispatch
        // without copying every implementation edge into every call.
        let mut add_union = |owner, width, kind| {
            if let Some(targets) = self
                .effect_inputs
                .edges
                .get(&owner)
                .filter(|targets| !targets.is_empty())
            {
                let mut summary = Summary::new(width);
                let arguments = (0..width)
                    .map(|slot| summary.terms.push(Term::Formal(slot)))
                    .collect();
                let mut targets: Vec<_> = targets.iter().copied().collect();
                targets.sort_unstable();
                summary.entry = summary.control(Control::Dispatch { targets, arguments });
                dispatch
                    .entry(owner)
                    .or_default()
                    .insert(summary.entry, kind);
                summaries.insert(owner, summary);
            }
        };
        for item in &program.items {
            if let crate::parser::ast::Item::Class(class) = item {
                for method in class
                    .methods
                    .iter()
                    .filter(|method| method.is_default_injected)
                {
                    add_union(
                        FunctionId::method(
                            crate::semantic::ids::TypeId::local(&class.name),
                            &method.name,
                        ),
                        method.params.len(),
                        crate::semantic::wait_summary::dispatch::Kind::Static,
                    );
                }
            }
        }
        for interface in self.symbols.interfaces.values() {
            for (name, method) in &interface.methods {
                add_union(
                    FunctionId::method(
                        crate::semantic::ids::TypeId::from_source_name(&interface.name),
                        name,
                    ),
                    method.params.len(),
                    crate::semantic::wait_summary::dispatch::Kind::Interface {
                        method: FunctionId::method(TypeId::from_source_name(&interface.name), name),
                        key: None,
                    },
                );
            }
        }
    }

    fn wait_pattern_constant(
        &self,
        scrutinee: &Expr,
        pattern: &crate::parser::ast::Pattern,
    ) -> Option<Scalar> {
        use crate::parser::ast::Pattern;
        let pattern = self
            .pattern_resolutions
            .get(&pattern.id())
            .unwrap_or(pattern);
        if let Pattern::LiteralBool(value, ..) = pattern {
            return Some(Scalar::Bool(*value));
        }
        let Pattern::EnumVariant { variant, .. } = pattern else {
            return None;
        };
        let Some(Type::Named(name) | Type::Generic(name, _)) = self.expr_types.get(&scrutinee.id())
        else {
            return None;
        };
        let info = self.symbols.lookup_enum(name)?;
        let ordinal = info
            .variants
            .iter()
            .position(|item| item.name == *variant)?;
        Some(Scalar::Variant(
            crate::semantic::ids::TypeId::from_source_name(&info.name),
            u32::try_from(ordinal).ok()?,
        ))
    }

    fn capture_wait_indexed_operation(
        &self,
        owner: FunctionId,
        expression: &Expr,
        terms: &mut crate::semantic::wait_summary::capture::CapturedTerms,
        index: &WaitCaptureIndex<'_>,
    ) -> (Control, bool) {
        if let ExprKind::New { data } = &expression.kind
            && let Some(fields) = index.memberwise.get(&expression.span())
            && fields.len() == data.args.len()
        {
            let arguments = data
                .args
                .iter()
                .map(|arg| terms.expressions[&arg.expr.id()])
                .collect();
            let value = terms
                .terms
                .push(Term::Fields(std::sync::Arc::clone(fields), arguments));
            terms.expressions.insert(expression.id(), value);
            return (Control::Safe, false);
        }
        let mut operation = self.capture_wait_operation(
            expression,
            terms,
            &index.indirect_spans,
            index.indirect_targets.get(&(owner, expression.span())),
            &index.std_aliases,
        );
        if index.super_methods.contains(&expression.span())
            && let Control::Dispatch { targets, .. } = &mut operation
        {
            *targets = self
                .analysis_calls
                .get(&expression.id())
                .and_then(|target| *target)
                .map(|target| vec![self.effect_index.local_target(target)])
                .unwrap_or_default();
        }
        if let Control::Call { target, .. } = &mut operation
            && let Some((bit, key)) = index.open_targets.get(&(owner, expression.span()))
        {
            *target = terms.terms.open_callable(*target, *bit, key.clone());
        }
        (
            operation,
            matches!(
                self.expr_types.get(&expression.id()),
                Some(Type::Fn(..) | Type::Closure(..))
            ) && (self.builtin_calls.checked(&expression.id()).is_none()
                && self.builtin_calls.free(&expression.id()).is_none()),
        )
    }

    fn wait_advice_domains(&self, args: &[CallArg]) -> Vec<Vec<(Scalar, String)>> {
        args.iter()
            .take(8)
            .map(|arg| match self.expr_types.get(&arg.expr.id()) {
                Some(Type::Bool) => vec![
                    (Scalar::Bool(false), "false".into()),
                    (Scalar::Bool(true), "true".into()),
                ],
                Some(Type::Named(name) | Type::Generic(name, _)) => self
                    .symbols
                    .lookup_enum(name)
                    .map(|info| {
                        info.variants
                            .iter()
                            .enumerate()
                            .take(8)
                            .filter(|(_, variant)| variant.payload_types.is_empty())
                            .map(|(index, variant)| {
                                (
                                    Scalar::Variant(
                                        crate::semantic::ids::TypeId::from_source_name(&info.name),
                                        index as u32,
                                    ),
                                    format!("{}::{}", info.name, variant.name),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                _ => Vec::new(),
            })
            .collect()
    }

    fn capture_wait_operation(
        &self,
        expression: &Expr,
        terms: &mut crate::semantic::wait_summary::capture::CapturedTerms,
        indirect_spans: &std::collections::HashSet<Span>,
        resolved_targets: Option<&Scalar>,
        std_aliases: &HashMap<String, String>,
    ) -> Control {
        // Operand evaluation stays in the parent; the invoked body executes
        // in the new task, matching the checked call graph's spawn mask.
        if expression.spawn_keyword().is_some() {
            // Shared readers are drained by the parent at block exit. Their
            // cleanup can wait even when the spawned body itself never waits.
            return if self.shared_array_spawns.contains(&expression.id()) {
                Control::Wait
            } else {
                Control::Safe
            };
        }
        if self.enum_variant_resolutions.contains_key(&expression.id())
            || matches!(&expression.kind, ExprKind::StaticCall { data }
                            if self.is_static_enum_variant(&data.class, &data.method))
        {
            return Control::Safe;
        }
        let args = match &expression.kind {
            ExprKind::Call { data } => &data.args,
            ExprKind::MethodCall { data } => &data.args,
            ExprKind::StaticCall { data } => &data.args,
            ExprKind::New { data } => &data.args,
            ExprKind::Bool { .. }
            | ExprKind::Integer { .. }
            | ExprKind::Float { .. }
            | ExprKind::Char { .. }
            | ExprKind::String { .. }
            | ExprKind::Var { .. }
            | ExprKind::Binary { .. }
            | ExprKind::Unary { .. }
            | ExprKind::Ternary { .. }
            | ExprKind::FieldAccess { .. }
            | ExprKind::Index { .. }
            | ExprKind::ArrayLiteral { .. }
            | ExprKind::Range { .. }
            | ExprKind::Lambda { .. }
            | ExprKind::Match { .. }
            // `Class::field` and `module::function` values only read storage.
            // The other three run nothing beyond operands captured on their own.
            | ExprKind::StaticField { .. }
            | ExprKind::ObjectLiteral { .. }
            | ExprKind::Print { .. }
            | ExprKind::TryPropagate { .. } => return Control::Safe,
            ExprKind::Select { .. } => return Control::Wait,
        };
        use crate::semantic::intrinsics::{
            BuiltinMethod, blocking_std_operation, builtin_static_effects, builtin_target_effects,
            std_function_module,
        };
        let builtin = self
            .builtin_calls
            .checked(&expression.id())
            .map(|method| match method {
                BuiltinMethod::Intrinsic(intrinsic) => (
                    intrinsic
                        .runtime_effects()
                        .intersects(crate::compiler_db::effects::LOCK_EFFECT_WAIT),
                    false,
                ),
                BuiltinMethod::Adt(method) => (false, method.callback()),
            })
            .or_else(|| {
                self.builtin_calls.free(&expression.id()).map(|builtin| {
                    (
                        builtin_target_effects(&builtin.function_id()).is_none_or(|effects| {
                            effects.intersects(crate::compiler_db::effects::LOCK_EFFECT_WAIT)
                        }),
                        false,
                    )
                })
            })
            .or_else(|| {
                // Console output and standard library functions resolve to a
                // known target without a builtin method or free-builtin entry.
                // They follow the rule of a direct call in the lock body: only
                // operations declared as blocking wait; console output does not.
                let target = (*self.analysis_calls.get(&expression.id())?)?;
                let waits = if target.output().is_some() {
                    false
                } else if std_function_module(target).is_some() {
                    blocking_std_operation(target).is_some()
                } else {
                    builtin_static_effects(&target, std_aliases)?
                        .intersects(crate::compiler_db::effects::LOCK_EFFECT_WAIT)
                };
                Some((waits, false))
            });
        if let Some((waits, invokes_callback)) = builtin {
            let invokes = invokes_callback
                || indirect_spans.contains(&expression.span())
                || args.iter().any(|arg| {
                    indirect_spans.contains(&arg.span) || indirect_spans.contains(&arg.expr.span())
                });
            if waits {
                return Control::Wait;
            }
            if !invokes {
                return Control::Safe;
            }
            let unknown = terms.terms.push(Term::Constant(Scalar::Unknown));
            let mut callbacks = Vec::new();
            let mut arity = 0;
            for arg in args {
                if (indirect_spans.contains(&arg.span) || indirect_spans.contains(&arg.expr.span()))
                    && let Some(Type::Fn(parameters, _, _) | Type::Closure(parameters, _, _)) =
                        self.expr_types.get(&arg.expr.id())
                {
                    callbacks.push(
                        terms
                            .expressions
                            .get(&arg.expr.id())
                            .copied()
                            .unwrap_or(unknown),
                    );
                    arity = arity.max(parameters.len());
                }
            }
            if callbacks.is_empty() {
                return Control::Wait;
            }
            let target = terms.terms.push(Term::Union(callbacks));
            return Control::Call {
                target,
                arguments: vec![unknown; arity],
            };
        }
        let unknown = terms.terms.push(Term::Constant(Scalar::Unknown));
        let arguments: Vec<_> = args
            .iter()
            .map(|arg| {
                terms
                    .expressions
                    .get(&arg.expr.id())
                    .copied()
                    .unwrap_or(unknown)
            })
            .collect();
        if let ExprKind::MethodCall { data } = &expression.kind {
            let Some(receiver) = self.expr_types.get(&data.object.id()) else {
                return Control::Wait;
            };
            let mut targets =
                self.method_effect_ids(receiver, data.method.as_str(), data.method.kind());
            // Default-interface bodies retain opaque Self after their local
            // scope closes. The checked call identity still names the shared
            // interface dispatch union, including all implementations.
            if targets.is_empty()
                && let Some(Some(target)) = self.analysis_calls.get(&expression.id())
            {
                targets.push(self.effect_index.local_target(*target));
            }
            return Control::Dispatch { targets, arguments };
        }
        let target = if let Some(&target) = terms.callees.get(&expression.id()) {
            target
        } else if let Some(Some(target)) = self.analysis_calls.get(&expression.id()) {
            terms.terms.push(Term::Constant(Scalar::callable(
                self.effect_index.local_target(*target),
            )))
        } else if resolved_targets.is_some() {
            unknown
        } else {
            return Control::Wait;
        };
        let target = if let Some(bound) = resolved_targets {
            let bound = terms.terms.push(Term::Constant(bound.clone()));
            terms.terms.push(Term::CallableFallback(target, bound))
        } else {
            target
        };
        Control::Call { target, arguments }
    }

    fn judge_scalar_lock_sites(
        &mut self,
        mut summaries: HashMap<FunctionId, Summary>,
        captured: CapturedWaitSites,
        retain: bool,
    ) {
        let CapturedWaitSites {
            mut sites,
            advice_domains,
            anchors,
            independently_safe,
            dispatch,
        } = captured;
        let mut display_owners: HashMap<_, _> = summaries
            .keys()
            .map(|&owner| {
                let source = anchors.get(&owner).map(|&(origin, _)| origin);
                (
                    owner,
                    crate::compiler_db::effects::waiting::callable_name(owner, source),
                )
            })
            .collect();
        if let Some((queries, unit)) = &self.effect_queries {
            use std::sync::Arc;
            let bundle = Arc::new(crate::semantic::wait_summary::Bundle {
                dispatch,
                anchors,
                summaries: summaries.clone(),
                imports: self.effect_index.imports.clone(),
                sites: sites
                    .iter()
                    .fold(HashMap::new(), |mut index, &(owner, span, node)| {
                        index.entry(owner).or_insert_with(Vec::new).push(
                            crate::semantic::wait_summary::LockSite {
                                owner,
                                span,
                                node,
                                independently_safe: independently_safe.contains_key(&span),
                                independent_targets: independently_safe
                                    .get(&span)
                                    .cloned()
                                    .unwrap_or_default(),
                                advice_domains: advice_domains
                                    .get(&span)
                                    .cloned()
                                    .unwrap_or_default(),
                            },
                        );
                        index
                    }),
            });
            if retain {
                let facts = queries.contract_facts.borrow();
                let mut contracts = queries.contract_params.borrow_mut();
                let contracts = Arc::make_mut(contracts.entry(*unit).or_default());
                for &owner in summaries.keys() {
                    let contract = contracts.entry(owner).or_insert_with(|| {
                        Arc::new(crate::compiler_db::effects::ParamContract {
                            waits: None,
                            own: facts
                                .get(unit)
                                .and_then(|facts| facts.get(&owner))
                                .cloned()
                                .unwrap_or_default(),
                            shape: Arc::new(Default::default()),
                            returned: Box::new([]),
                        })
                    });
                    Arc::make_mut(contract).waits = Some(bundle.export(owner));
                }
            }
            let program = queries.wait_program(*unit, bundle);
            for (owner, _, _) in &mut sites {
                *owner = crate::compiler_db::effects::waiting::qualified(*unit, *owner);
            }
            display_owners = program.names;
            summaries = program.summaries;
        }
        let mut evaluator = Evaluator::new(&summaries);
        self.scalar_lock_waits.clear();
        for (owner, span, node) in sites {
            // The parameter-effect solver can independently prove the whole
            // call safe, including callable unions not represented by a scalar
            // singleton. Preserve that proof; this is not subtraction of a
            // callback effect from an otherwise waiting scalar path.
            if matches!(self.judged_locks.get(&span), Some(None)) {
                continue;
            }
            let wait = ArgumentWait::judge(&mut evaluator, owner, node, &display_owners);
            self.judged_locks
                .insert(span, wait.as_ref().map(|wait| wait.certainty));
            if let Some(mut wait) = wait {
                let domains = advice_domains.get(&span).map(Vec::as_slice);
                wait.advise(&mut evaluator, owner, node, domains.unwrap_or_default());
                self.scalar_lock_waits.insert(span, wait);
            }
        }
        crate::query_stats::query_cache(|| {
            serde_json::json!({
            "argument_wait_provisional": {"functions": summaries.len(), "evaluation": evaluator.statistics()}
        }).to_string()
        });
    }

    pub(super) fn report_scalar_lock_waits(&mut self) {
        let reported: std::collections::HashSet<_> = self
            .errors
            .iter()
            .filter(|error| error.code == ErrorCode::E2604)
            .flat_map(|error| error.labels.iter().map(|label| label.span))
            .collect();
        let mut pending: Vec<_> = self
            .scalar_lock_waits
            .keys()
            .copied()
            .filter(|span| !reported.contains(span))
            .collect();
        pending.sort_by_key(|span| (span.start, span.end));
        for span in pending {
            self.push(crate::compiler_db::effects::waiting::argument_wait(
                span,
                &self.scalar_lock_waits[&span],
            ));
        }
    }

    /// Whether this unit is the entry program: its callers are all in it,
    /// so a `pub` callable's parameters only receive values the unit passes.
    /// An imported module's `pub` callables have callers it cannot see.
    pub(super) fn closed_world_unit(&self) -> bool {
        self.closed_world.unwrap_or_else(|| {
            self.effect_queries
                .as_ref()
                .map_or(self.module_path.is_none(), |(_, unit)| {
                    unit.role() == crate::module::UnitRole::Entry
                })
        })
    }

    /// Resolve function values and judge parameterized effects. `retain`
    /// records the flow in the unit's resident queries; an abstract template
    /// checker judges its bodies without touching that shared state.
    pub(super) fn refine_function_flow(
        &mut self,
        program: &crate::parser::ast::Program,
        graph: &mut CallGraph,
        retain: bool,
    ) {
        let mut buckets = crate::semantic::param_effects::ParamBuckets::new();
        let closed_world = self.closed_world_unit();
        let cross_owner = crate::semantic::function_flow::resolve(
            program,
            &self.expr_types,
            &self.analysis_calls,
            &self.builtin_calls,
            &mut self.indirect_lock,
            self.effect_queries
                .as_ref()
                .filter(|(q, _)| retain && q.observes_fields())
                .map(|(q, u)| (q.as_ref(), *u)),
            Some(&mut buckets),
            closed_world,
        );
        if retain && let Some((queries, unit)) = &self.effect_queries {
            queries.bind_values(*unit, graph, &mut self.indirect_lock);
        }
        let mut declared = graph.clone();
        self.restore_dispatch(&mut declared);
        let mut complete: HashMap<FunctionId, bool> = HashMap::new();
        for call in &self.indirect_lock.calls {
            *complete.entry(call.caller).or_insert(true) &= call.targets.is_some();
        }
        let mut refined = CallGraph::default();
        refined.flow_sensitive = cross_owner;
        for (&id, sites) in graph.iter() {
            let mut sites = sites.clone();
            if complete.get(&id) == Some(&true) {
                sites.indirect_spans.clear();
                sites
                    .unsupported_initialization
                    .remove(&crate::semantic::call_graph::UnsupportedInitialization::IndirectCall);
                sites.has_unknown =
                    sites.unknown_span.is_some() || !sites.unsupported_initialization.is_empty();
                if let Some(projection) = &mut sites.projection {
                    projection.boundary_unknown_only &= sites.unknown_span.is_none()
                        && sites.unsupported_initialization.iter().all(|reason| {
                            *reason == crate::semantic::call_graph::UnsupportedInitialization::UnresolvedVirtualCall
                        });
                }
            }
            refined.merge(id, sites);
        }
        for call in &self.indirect_lock.calls {
            refined.value_calls.insert(
                call.span,
                call.targets.clone().unwrap_or_else(|| vec![call.bound()]),
            );
            if let Some(targets) = &call.targets {
                let mut sites = crate::semantic::call_graph::CallSites {
                    call_spans: targets.iter().map(|&t| (t, call.span)).collect(),
                    ..Default::default()
                };
                for &target in targets {
                    sites.record_target(target, call.spawned);
                }
                refined.merge(call.caller, sites);
            }
        }
        for (id, span) in crate::semantic::function_flow::attach(&self.indirect_lock, &mut refined)
        {
            self.effect_inputs.direct.entry(id).or_default().insert(
                crate::compiler_db::effects::LockEffectCause {
                    is_conservative: true,
                    span,
                    operation: "opaque function value".into(),
                    kind: crate::compiler_db::effects::LockEffectKind::SuspendOrBlock,
                    lock: None,
                },
            );
        }
        self.judged_locks.clear();
        self.param_judgment = self.judge_param_effects(program, &declared, &refined, &buckets);
        *graph = refined;
    }

    /// Lock-held calls judged with their actual arguments state how certain
    /// the wait is.
    pub(super) fn with_lock_certainty(&self, mut diagnostic: Diagnostic, span: Span) -> Diagnostic {
        if let Some(wait) = self.scalar_lock_waits.get(&span) {
            crate::compiler_db::effects::waiting::describe_argument_wait(&mut diagnostic, wait);
            return diagnostic;
        }
        match self.judged_locks.get(&span) {
            Some(Some(certainty)) => {
                diagnostic.with_note(format!("certainty: {}", certainty.label()))
            }
            _ => diagnostic,
        }
    }

    /// An edited body reads the summary of an unchanged dispatch node. The
    /// judgment follows the node's candidates instead: it narrows a generic
    /// interface call to its receiver's instantiation, and an interface of
    /// another unit is closed over the implementations this unit accepted.
    fn restore_dispatch(&self, graph: &mut CallGraph) {
        let Some((queries, unit)) = self
            .effect_queries
            .as_ref()
            .filter(|(queries, _)| queries.is_fragment())
        else {
            return;
        };
        let called: std::collections::BTreeSet<_> = graph
            .iter()
            .flat_map(|(_, sites)| &sites.targets)
            .copied()
            .collect();
        for method in called {
            if graph
                .get(&method)
                .is_none_or(|sites| sites.targets.is_empty())
                && let Some(targets) = queries.dispatch_targets(*unit, method)
            {
                graph.merge(
                    method,
                    crate::semantic::call_graph::CallSites {
                        targets: targets.into_iter().collect(),
                        ..Default::default()
                    },
                );
            }
        }
    }

    /// Build the shared parameterized-effect judgment from the checked call
    /// identities, the function values and their closed-world buckets.
    fn judge_param_effects(
        &mut self,
        program: &crate::parser::ast::Program,
        declared: &CallGraph,
        refined: &CallGraph,
        buckets: &crate::semantic::param_effects::ParamBuckets,
    ) -> Option<crate::semantic::param_effects::Judgment> {
        let inputs = &self.indirect_lock;
        let index = &self.effect_index;
        let local_target = |id| index.local_target(id);
        // Callables of other units this session already checked.
        let foreign = |id: FunctionId| {
            let (queries, unit) = self.effect_queries.as_ref()?;
            let (owner, target) = queries.external_target(*unit, &id, &index.imports)?;
            queries
                .contract_params(owner, target)
                .filter(|params| params.shape.publishes())
                .map(|params| std::sync::Arc::clone(&params.shape))
        };
        // One pass over the checked graph; the instantiation index itself is
        // built only when a call selects one of these nodes.
        let instances =
            crate::semantic::interface_instances::InterfaceInstances::new(&self.symbols);
        let generic_unions = declared
            .iter()
            .filter(|(id, sites)| sites.targets.len() >= 2 && instances.interface(**id).is_some())
            .map(|(&id, _)| id)
            .collect();
        let partial = self
            .effect_queries
            .as_ref()
            .is_some_and(|(queries, _)| queries.is_fragment());
        let unanswered = std::cell::Cell::new(false);
        let narrowed = RefCell::new(HashMap::<
            FunctionId,
            crate::semantic::interface_instances::ImplementationIndex,
        >::new());
        let instance = |method: FunctionId, receiver: &Type| {
            let interface = instances.interface(method)?;
            let key = instances.key(interface, receiver)?;
            let targets = &declared.get(&method)?.targets;
            let mut narrowed = narrowed.borrow_mut();
            let selected = narrowed
                .entry(method)
                .or_insert_with(|| instances.implementation_index(interface, targets));
            Some(selected.select(&key))
        };
        let judged = crate::semantic::param_effects::Inputs {
            program,
            calls: &self.analysis_calls,
            types: &self.expr_types,
            origins: inputs
                .values
                .iter()
                .map(|v| ((v.creator, v.span), v.target))
                .collect(),
            super_calls: inputs.super_calls.iter().copied().collect(),
            memberwise: inputs
                .memberwise
                .iter()
                .map(|(span, fields)| (*span, fields.as_slice()))
                .collect(),
            indirect: inputs.calls.iter().map(|c| c.span).collect(),
            local_target: &local_target,
            hierarchy: &index.hierarchy,
            foreign: &foreign,
            generic_unions,
            instance: &instance,
            partial: partial.then_some(&unanswered),
        };
        let locks = self
            .effect_inputs
            .sites
            .iter()
            .map(|s| s.span)
            .chain(inputs.lock_sites.iter().map(|s| s.0))
            .collect();
        let mut cache = self
            .effect_queries
            .as_ref()
            .and_then(|(queries, unit)| queries.param_evaluation(*unit));
        let result = crate::semantic::param_effects::judge(
            &judged,
            declared,
            refined,
            &inputs.calls,
            buckets,
            &locks,
            &mut cache,
        );
        if let Some((queries, unit)) = &self.effect_queries {
            let mut evaluations = queries.param_evaluations.borrow_mut();
            if let Some(cache) = cache {
                evaluations.insert(*unit, cache);
            } else {
                evaluations.remove(unit);
            }
        }
        self.unanswered_dispatch |= unanswered.get();
        result
    }
    /// A named function or a lambda of type `ty` became a value that
    /// indirect calls can reach.
    pub(super) fn record_function_value(
        &mut self,
        target: Option<FunctionId>,
        arity: usize,
        span: Span,
        ty: &Type,
    ) {
        let key = self.symbols.function_type_key(ty);
        self.indirect_lock.values.push(FunctionValue {
            creator: self.local.current_effect_callable,
            target,
            bit: arity_bit(arity),
            span,
            key,
        });
    }

    /// A call through a function value of type `ty` with `arity` arguments.
    fn record_indirect_call(&mut self, arity: usize, span: Span, ty: Option<&Type>, spawned: bool) {
        let bit = arity_bit(arity);
        if let Some(caller) = self.local.current_effect_callable {
            let key = ty.and_then(|ty| self.symbols.function_type_key(ty));
            self.indirect_lock.calls.push(IndirectCall {
                interaction: ty
                    .and_then(Type::effect_bound)
                    .filter(|bound| bound.inferred.is_none())
                    .cloned(),
                caller,
                spawned,
                bit,
                key,
                span,
                targets: None,
                unknown_reasons: Vec::new(),
            });
            self.resolved_calls
                .entry(caller)
                .or_default()
                .indirect_spans
                .entry(bit)
                .or_insert(span);
        }
        if self.local.lock_depth > 0 && !spawned {
            self.indirect_lock.lock_sites.push((span, bit));
        }
    }

    /// Record the indirect calls of one call expression whose resolved
    /// targets are `targets`: a call through a local function value, and each
    /// function value handed to a callee without a Willow body (a builtin such
    /// as `map`), which may call it before returning. A Willow callee's own
    /// indirect calls are reached through the call graph instead.
    pub(super) fn record_indirect_uses(&mut self, expr: &Expr, targets: &[FunctionId]) {
        // Constructing a container or object stores its callback; it does not
        // invoke it. Explicit constructors still reach their checked bodies.
        if self.enum_variant_resolutions.contains_key(&expr.id())
            || self.builtin_calls.storage_flow(&expr.id()).is_some()
        {
            return;
        }
        if matches!(
            expr,
            Expr {
                kind: ExprKind::New { .. },
                ..
            }
        ) && self
            .expr_types
            .get(&expr.id())
            .and_then(|ty| match ty {
                Type::Named(name) => self.symbols.lookup_class(name),
                _ => None,
            })
            .is_some_and(|class| class.constructor.is_none())
        {
            return;
        }
        let args: &[CallArg] = match expr {
            Expr {
                kind: ExprKind::Call { data: call },
                span: _call_span,
                ..
            } => {
                if let Some(var) = self.symbols.lookup_var(&call.callee) {
                    let ty = var.ty.clone();
                    self.record_indirect_call(
                        call.args.len(),
                        _call_span.to_owned(),
                        Some(&ty),
                        call.spawn.is_some(),
                    );
                }
                &call.args
            }
            Expr {
                kind: ExprKind::MethodCall { data: call },
                ..
            } => &call.args,
            Expr {
                kind: ExprKind::StaticCall { data: call },
                ..
            } => &call.args,
            Expr {
                kind: ExprKind::New { data: call },
                ..
            } => &call.args,
            _ => return,
        };
        let opaque = targets.iter().all(|target| !self.lock_callee_known(target));
        if !opaque {
            return;
        }
        for arg in args {
            if let Some(ty @ (Type::Fn(params, _, _) | Type::Closure(params, _, _))) =
                self.expr_types.get(&arg.expr.id())
            {
                let (arity, ty) = (params.len(), ty.clone());
                self.record_indirect_call(
                    arity,
                    arg.span,
                    Some(&ty),
                    expr.spawn_keyword().is_some(),
                );
            }
        }
    }

    /// Whether the function value `value` may wait before returning, given
    /// the unit's facts. `None` means it waits exactly when one of the arities
    /// it reaches indirectly does, which the caller decides with the session
    /// closure. Ordinary calls include the callee's waits; explicit spawn
    /// masks child suspension while preserving parent operand effects.
    fn value_waits(
        &self,
        value: &FunctionValue,
        facts: &EffectFacts<EffectWitness>,
    ) -> Option<bool> {
        let Some(target) = &value.target else {
            return Some(true);
        };
        let local_lambda =
            !self.effect_index.callables.contains(target) && facts.get(target).is_some();
        if !local_lambda && !self.lock_callee_known(target) {
            // A name without a Willow body: its waits are diagnosed at its
            // direct call sites only.
            return Some(false);
        }
        self.lock_wait_cause(target, value.span, facts)
            .is_some()
            .then_some(true)
    }

    /// Report lock-held calls that may run a waiting function value, after the
    /// unit's effects are solved. Runs in O(values + calls + lock sites +
    /// 64 * graph edges): reach is a bitmask fixpoint and the waiting set is
    /// closed over at most 64 arity bits.
    #[allow(
        clippy::too_many_lines,
        reason = "one session snapshot joins bounded arity/type reach, local witnesses and earlier-unit locks before publishing the result"
    )]
    pub(super) fn report_indirect_lock_effects(
        &mut self,
        graph: &CallGraph,
        facts: &EffectFacts<EffectWitness>,
    ) {
        let mut inputs = std::mem::take(&mut self.indirect_lock);
        let locks: std::collections::HashSet<_> = inputs.lock_sites.iter().map(|s| s.0).collect();
        let mut exact = std::collections::HashSet::new();
        let witnesses: HashMap<_, _> = inputs
            .values
            .iter()
            .filter_map(|v| v.target.map(|t| (t, v.span)))
            .collect();
        for call in &inputs.calls {
            let fallback;
            let targets = match &call.targets {
                Some(targets) => targets,
                None => {
                    fallback = vec![call.bound()];
                    &fallback
                }
            };
            if call.targets.is_some() {
                exact.insert(call.span);
            }
            if !locks.contains(&call.span) || self.judged_locks.get(&call.span) == Some(&None) {
                continue;
            }
            for target in targets {
                let Some((cause, owner)) = self.lock_wait_cause(target, call.span, facts) else {
                    continue;
                };
                let (witness, owner) = witnesses
                    .get(target)
                    .map_or((cause.span, owner), |&span| (span, None));
                let diagnostic = Diagnostic::new(Severity::Error,ErrorCode::E2604,
                    FUNCTION_VALUE_WAIT)
                    .with_label(Label::primary(call.span,"this function value can suspend the task or block the scheduler worker before returning"))
                    .with_wait_cause(Label::secondary(witness,"this function value may wait and has a matching parameter count"), owner)
                    .with_help(FUNCTION_VALUE_HELP);
                let diagnostic = self.with_lock_certainty(diagnostic, call.span);
                self.push(diagnostic);
                break;
            }
        }
        inputs.calls.retain(|call| call.targets.is_none());
        let unresolved_sites: std::collections::HashSet<_> = inputs
            .calls
            .iter()
            .filter(|call| call.targets.is_none())
            .map(|call| call.span)
            .collect();
        let deferred_locks: Vec<_> = inputs
            .lock_sites
            .iter()
            .filter(|(span, _)| unresolved_sites.contains(span))
            .copied()
            .collect();
        inputs.lock_sites.retain(|(span, _)| !exact.contains(span));
        let session = self.effect_queries.clone();
        let imports = std::sync::Arc::clone(&self.effect_index.imports);
        let external_reach = |target: &FunctionId| match &session {
            Some((queries, unit)) => queries.indirect_reach(*unit, target, &imports),
            None => 0,
        };

        use crate::semantic::indirect_lock::{TypeReach, TypeValues, close_types};
        let external_types = |target: &FunctionId| {
            session
                .as_ref()
                .and_then(|(queries, consumer)| {
                    let (unit, id) = queries.external_target(*consumer, target, &imports)?;
                    queries
                        .indirect_lock
                        .borrow()
                        .types
                        .get(&unit)?
                        .get(&id)
                        .cloned()
                })
                .unwrap_or_default()
        };
        let mut type_seed: HashMap<FunctionId, TypeReach> = HashMap::new();
        for call in inputs.calls.iter().filter(|call| !call.spawned) {
            type_seed
                .entry(call.caller)
                .or_default()
                .add(call.bit, call.key.as_deref());
        }
        // Each callable's own indirect calls, plus those its synchronous
        // callees in earlier units can make.
        let mut seed: HashMap<FunctionId, u64> = HashMap::new();
        for call in inputs.calls.iter().filter(|call| !call.spawned) {
            *seed.entry(call.caller).or_default() |= call.bit;
        }
        let mut edges = Vec::new();
        for (caller, sites) in graph.iter() {
            for target in &sites.targets {
                if sites.spawned_only.contains(target) {
                    continue;
                }
                if graph.get(target).is_some() {
                    edges.push((*caller, *target));
                } else if self.lock_callee_known(target) {
                    let bits = external_reach(target);
                    if bits != 0 {
                        *seed.entry(*caller).or_default() |= bits;
                        type_seed
                            .entry(*caller)
                            .or_default()
                            .merge(&external_types(target));
                    }
                }
            }
        }
        let types = close_types(type_seed, edges.iter().copied());
        let types_of = |target: &FunctionId| {
            types
                .get(target)
                .cloned()
                .unwrap_or_else(|| external_types(target))
        };
        let reach = close_reach(seed, edges.into_iter());
        let reach_of = |target: &FunctionId| {
            reach
                .get(target)
                .copied()
                .unwrap_or_else(|| external_reach(target))
        };

        let mut lock_types: HashMap<Span, TypeReach> = HashMap::new();
        for call in &inputs.calls {
            if locks.contains(&call.span) {
                lock_types
                    .entry(call.span)
                    .or_default()
                    .add(call.bit, call.key.as_deref());
            }
        }
        for site in &self.effect_inputs.sites {
            lock_types
                .entry(site.span)
                .or_default()
                .merge(&types_of(&site.callee));
        }
        let mut own_type_locks = TypeReach::default();
        for keys in lock_types.values() {
            own_type_locks.merge(keys);
        }

        // This unit's function values: waiting ones and conditional ones.
        let mut own = ValueMasks::default();
        let mut own_types = TypeValues::default();
        let mut waiting_values = Vec::new();
        for value in &inputs.values {
            match self.value_waits(value, facts) {
                Some(true) => {
                    own.waiting |= value.bit;
                    own_types.waiting.add(value.bit, value.key.as_deref());
                    waiting_values.push((value, u64::MAX));
                }
                Some(false) => {}
                None => {
                    let target_reach = value.target.as_ref().map_or(0, &reach_of);
                    own.add_conditional(value.bit, target_reach);
                    if let Some(target) = &value.target {
                        own_types.conditional(value.bit, value.key.as_deref(), &types_of(target));
                    }
                    if target_reach != 0 {
                        waiting_values.push((value, target_reach));
                    }
                }
            }
        }

        // Lock-held indirect calls: direct ones, and lock-held calls to
        // helpers that reach indirect calls.
        let mut lock_sites = inputs.lock_sites.clone();
        let mut deferred_locks = deferred_locks;
        for site in &self.effect_inputs.sites {
            deferred_locks.push((site.span, reach_of(&site.callee)));
            // A local helper can itself reach an unresolved storage read whose
            // waiting candidates originate in an earlier module.
            let bits = reach_of(&site.callee);
            if bits != 0 {
                lock_sites.push((site.span, bits));
            }
        }
        let own_locks = lock_sites
            .iter()
            .chain(&deferred_locks)
            .fold(0, |locks, (_, bits)| locks | bits);

        let (before, earlier_locks, earlier_types, mut value_types) = match &session {
            Some((queries, _)) => {
                let session = queries.indirect_lock.borrow();
                (
                    session.values.clone(),
                    session.locks,
                    session.type_locks.clone(),
                    session.type_values.clone(),
                )
            }
            None => (
                ValueMasks::default(),
                0,
                TypeReach::default(),
                TypeValues::default(),
            ),
        };
        value_types.merge(&own_types);
        let value_types = value_types.closure();
        let mut after = before;
        after.merge(&own);
        let waiting = after.closure();
        let mut own_witnesses = crate::semantic::indirect_lock::TypeWitnesses::default();
        for (value, reaches) in &waiting_values {
            if *reaches == u64::MAX
                || value.target.is_some_and(|target| {
                    types_of(&target).intersects(&value_types, reaches & waiting)
                })
            {
                own_witnesses.add(value.bit, value.key.as_deref(), value.span);
            }
        }

        let mut reported: std::collections::HashSet<Span> = self
            .errors
            .iter()
            .filter(|diagnostic| diagnostic.code == ErrorCode::E2604)
            .flat_map(|diagnostic| diagnostic.labels.first().map(|label| label.span))
            .collect();
        lock_sites.sort_by_key(|(span, _)| (span.file_id, span.start, span.end));
        for (span, bits) in lock_sites {
            let hit = bits & waiting;
            if hit == 0
                || self.judged_locks.get(&span) == Some(&None)
                || !lock_types
                    .get(&span)
                    .is_some_and(|keys| keys.intersects(&value_types, hit))
                || !reported.insert(span)
            {
                continue;
            }
            let mut diagnostic = Diagnostic::new(
                Severity::Error,
                ErrorCode::E2604,
                FUNCTION_VALUE_WAIT,
            )
            .with_label(Label::primary(
                span,
                "this may call a function value that can suspend the task or block the scheduler worker before returning",
            ))
            .with_help(FUNCTION_VALUE_HELP);
            let witness = lock_types.get(&span).and_then(|keys| {
                own_witnesses.matching(keys, hit).or_else(|| {
                    session.as_ref().and_then(|(queries, _)| {
                        queries
                            .indirect_lock
                            .borrow()
                            .value_witnesses
                            .matching(keys, hit)
                    })
                })
            });
            if let Some(witness) = witness {
                diagnostic = diagnostic.with_label(Label::secondary(
                    witness,
                    "this function value may wait and has a matching parameter count",
                ));
            }
            let diagnostic = self.with_lock_certainty(diagnostic, span);
            self.push(diagnostic);
        }

        // A critical section of an earlier unit can call the function values
        // this unit makes waiting: report each such value where it is made.
        if waiting & earlier_locks != 0 {
            for (value, reaches) in waiting_values {
                let mut keys = TypeReach::default();
                keys.add(value.bit, value.key.as_deref());
                if !keys.intersects(&earlier_types, value.bit & waiting)
                    || !keys.intersects(&value_types, value.bit)
                    || reaches & waiting == 0
                    || !reported.insert(value.span)
                {
                    continue;
                }
                let name = value
                    .target
                    .map_or_else(|| "lambda".to_string(), |target| target.to_string());
                if let Some((queries, _)) = &session {
                    let mut session = queries.indirect_lock.borrow_mut();
                    let sites = session.sites.matching(value.bit, value.key.as_deref());
                    session
                        .value_sites
                        .entry(value.span)
                        .or_default()
                        .extend(sites);
                }
                self.push(
                    Diagnostic::new(
                        Severity::Error,
                        ErrorCode::E2604,
                        "a waiting function value can be called while holding a Willow lock",
                    )
                    .with_label(Label::primary(
                        value.span,
                        format!(
                            "`{name}` may suspend the task or block the scheduler worker, and a critical section in an imported module calls function values with this parameter count"
                        ),
                    ))
                    .with_help("pass a function value that does not wait, or move the call outside the critical section"),
                );
            }
        }

        if let Some((queries, unit)) = &session {
            let mut session = queries.indirect_lock.borrow_mut();
            for (span, keys) in &lock_types {
                session.sites.insert(*span, keys);
            }
            session.types.insert(*unit, types);
            session.type_locks.merge(&own_type_locks);
            session.type_values.merge(&own_types);
            session.value_witnesses.merge(own_witnesses);
            session.values.merge(&own);
            session.locks |= own_locks;
            session.reach.insert(*unit, reach);
        }
    }
}
