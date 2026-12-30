//! Scalar terms shared by argument-sensitive waiting summaries.
//!
//! Terms are stored in dependency order. Evaluating an environment visits
//! each term once, regardless of how often a guard or argument refers to it.

use crate::semantic::ids::{FunctionId, TypeId};
use crate::semantic::param_effects::Certainty;
use std::collections::{HashMap, HashSet};

pub(crate) mod capture;
pub(crate) mod dispatch;
pub(crate) mod nonwaiting;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Bundle {
    pub(crate) dispatch: dispatch::Controls,
    pub(crate) anchors: HashMap<FunctionId, (FunctionId, crate::diagnostics::Span)>,
    pub(crate) summaries: HashMap<FunctionId, Summary>,
    pub(crate) imports: std::sync::Arc<HashMap<String, String>>,
    pub(crate) sites: HashMap<FunctionId, Vec<LockSite>>,
}

impl Bundle {
    /// Retaining one updated owner must not retain unrelated bodies from an
    /// older unit generation. Import bindings remain shared across fragments.
    pub(crate) fn export(&self, owner: FunctionId) -> Export {
        Export {
            bundle: std::sync::Arc::new(Self {
                dispatch: self
                    .dispatch
                    .get(&owner)
                    .map(|controls| (owner, controls.clone()))
                    .into_iter()
                    .collect(),
                anchors: self
                    .anchors
                    .get(&owner)
                    .map(|&anchor| (owner, anchor))
                    .into_iter()
                    .collect(),
                summaries: self
                    .summaries
                    .get(&owner)
                    .map(|summary| (owner, summary.clone()))
                    .into_iter()
                    .collect(),
                imports: std::sync::Arc::clone(&self.imports),
                sites: self
                    .sites
                    .get(&owner)
                    .map(|sites| (owner, sites.clone()))
                    .into_iter()
                    .collect(),
            }),
        }
    }
}

/// One owner's contribution to its unit's bundle.
#[derive(Clone, Debug)]
pub(crate) struct Export {
    pub(crate) bundle: std::sync::Arc<Bundle>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LockSite {
    pub(crate) owner: FunctionId,
    pub(crate) span: crate::diagnostics::Span,
    pub(crate) node: usize,
    pub(crate) independently_safe: bool,
    /// Callees whose current evidence supports the independent proof.
    pub(crate) independent_targets: Vec<FunctionId>,
    pub(crate) advice_domains: Vec<Vec<(Scalar, String)>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Scalar {
    Unknown,
    Bool(bool),
    Variant(TypeId, u32),
    Callable(Callable),
    Callables(std::sync::Arc<[Callable]>),
    Aggregate(Aggregate),
    Aggregates(std::sync::Arc<[Aggregate]>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Aggregate {
    Fields { layout: usize, values: usize },
    Elements(usize),
}

/// Capture IDs refer to the evaluator's interned environment arena, keeping
/// hashing and copying callable values independent of lexical nesting depth.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Callable {
    owner: FunctionId,
    captures: Option<usize>,
}

#[derive(Default)]
struct Environments {
    index: HashMap<Vec<Scalar>, usize>,
    values: Vec<std::sync::Arc<[Scalar]>>,
    requests: usize,
    slots: usize,
    layout_ids: HashMap<usize, usize>,
    layouts: Vec<HashMap<String, usize>>,
}

impl Environments {
    fn layout(&mut self, names: &std::sync::Arc<Vec<String>>) -> usize {
        let identity = std::sync::Arc::as_ptr(names) as usize;
        *self.layout_ids.entry(identity).or_insert_with(|| {
            let id = self.layouts.len();
            self.layouts.push(
                names
                    .iter()
                    .enumerate()
                    .map(|(index, name)| (name.clone(), index))
                    .collect(),
            );
            id
        })
    }
    fn intern(&mut self, values: Vec<Scalar>) -> usize {
        self.requests += 1;
        self.slots += values.len();
        if let Some(&id) = self.index.get(&values) {
            return id;
        }
        let id = self.values.len();
        self.values.push(values.clone().into());
        self.index.insert(values, id);
        id
    }

    fn arguments(&self, target: Callable, mut arguments: Vec<Scalar>) -> Vec<Scalar> {
        if let Some(captures) = target.captures {
            arguments.extend(self.values[captures].iter().cloned());
        }
        arguments
    }
}

impl Scalar {
    pub(crate) fn callable(owner: FunctionId) -> Self {
        Self::Callable(Callable {
            owner,
            captures: None,
        })
    }

    pub(crate) fn callable_set(owners: &[FunctionId]) -> Self {
        let mut targets: Vec<_> = owners
            .iter()
            .map(|&owner| Callable {
                owner,
                captures: None,
            })
            .collect();
        targets.sort_unstable();
        targets.dedup();
        match targets.len() {
            1 => Self::Callable(targets[0]),
            2..=64 => Self::Callables(targets.into()),
            _ => Self::Unknown,
        }
    }
    pub(crate) fn join(self, other: Self) -> Self {
        if self == other {
            return self;
        }
        if let (Some(left), Some(right)) = (self.aggregates(), other.aggregates()) {
            let mut values = Vec::with_capacity(left.len() + right.len());
            values.extend_from_slice(left);
            values.extend_from_slice(right);
            values.sort_unstable();
            values.dedup();
            return if values.len() <= 64 {
                Self::Aggregates(values.into())
            } else {
                Self::Unknown
            };
        }
        let (Some(left), Some(right)) = (self.callables(), other.callables()) else {
            return Self::Unknown;
        };
        let mut targets = Vec::with_capacity(left.len() + right.len());
        targets.extend_from_slice(left);
        targets.extend_from_slice(right);
        targets.sort_unstable();
        targets.dedup();
        if targets.len() > 64 {
            Self::Unknown
        } else {
            Self::Callables(targets.into())
        }
    }

    fn aggregates(&self) -> Option<&[Aggregate]> {
        match self {
            Self::Aggregate(value) => Some(std::slice::from_ref(value)),
            Self::Aggregates(values) => Some(values),
            _ => None,
        }
    }

    fn callables(&self) -> Option<&[Callable]> {
        match self {
            Self::Callable(target) => Some(std::slice::from_ref(target)),
            Self::Callables(targets) => Some(targets.as_ref()),
            _ => None,
        }
    }

    fn boolean(self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(value),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct TermId(usize);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Term {
    Constant(Scalar),
    Formal(usize),
    Not(TermId),
    Equal(TermId, TermId),
    And(TermId, TermId),
    Or(TermId, TermId),
    Select(TermId, TermId, TermId),
    /// A complete checked function-flow bound, used only when scalar capture
    /// does not know the callable value (for example a returned callback).
    CallableFallback(TermId, TermId),
    BindCaptures(TermId, Vec<TermId>),
    CallResult(TermId, Vec<TermId>),
    Fields(std::sync::Arc<Vec<String>>, Vec<TermId>),
    Elements(Vec<TermId>),
    Field(TermId, String),
    Element(TermId, Option<usize>),
    Local(TermId, bool),
    Union(Vec<TermId>),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Terms {
    nodes: Vec<Term>,
    open_targets: HashMap<TermId, (u64, Option<String>)>,
}

impl Terms {
    /// Typed open-call bounds are filled from the current checking region's
    /// address-taken inventory. Exact lexical values retain their captures.
    pub(crate) fn open_callable(&mut self, value: TermId, bit: u64, key: Option<String>) -> TermId {
        let bound = self.push(Term::Constant(Scalar::Unknown));
        self.open_targets.insert(bound, (bit, key));
        self.push(Term::CallableFallback(value, bound))
    }

    pub(crate) fn resolve_open_targets(
        &mut self,
        mut resolve: impl FnMut(u64, &Option<String>) -> Scalar,
    ) {
        for (&term, (bit, key)) in &self.open_targets {
            self.nodes[term.0] = Term::Constant(resolve(*bit, key));
        }
    }

    /// Capture a checked expression after its children. Binding and enum
    /// identities are supplied by the caller's lexical/semantic tables; this
    /// method never resolves a name by spelling or walks a callee body.
    pub(crate) fn capture_expression(
        &mut self,
        expression: &crate::parser::ast::Expr,
        children: &HashMap<crate::parser::ast::ExprId, TermId>,
        resolved: Option<TermId>,
    ) -> TermId {
        use crate::parser::ast::{BinOp, ExprKind, UnaryOp};
        if let Some(term) = resolved {
            return term;
        }
        let unknown = self.push(Term::Constant(Scalar::Unknown));
        let child =
            |expr: &crate::parser::ast::Expr| children.get(&expr.id()).copied().unwrap_or(unknown);
        let term = match &expression.kind {
            ExprKind::ArrayLiteral { elements } => {
                Term::Elements(elements.iter().map(child).collect())
            }
            ExprKind::FieldAccess { object, field } => Term::Field(child(object), field.clone()),
            ExprKind::Index { array, index } => Term::Element(
                child(array),
                match &index.kind {
                    ExprKind::Integer { value } => usize::try_from(*value).ok(),
                    _ => None,
                },
            ),
            ExprKind::Bool { value } => Term::Constant(Scalar::Bool(*value)),
            ExprKind::Unary { data } if data.op == UnaryOp::Not => Term::Not(child(&data.expr)),
            ExprKind::Binary { data } => {
                let left = child(&data.lhs);
                let right = child(&data.rhs);
                match data.op {
                    BinOp::Eq => Term::Equal(left, right),
                    BinOp::Ne => {
                        let equality = self.push(Term::Equal(left, right));
                        Term::Not(equality)
                    }
                    BinOp::And => Term::And(left, right),
                    BinOp::Or => Term::Or(left, right),
                    _ => return unknown,
                }
            }
            ExprKind::Ternary { data } => Term::Select(
                child(&data.condition),
                child(&data.then_expr),
                child(&data.else_expr),
            ),
            _ => return unknown,
        };
        self.push(term)
    }

    pub(crate) fn push(&mut self, term: Term) -> TermId {
        let id = TermId(self.nodes.len());
        let prior = |operand: TermId| assert!(operand.0 < id.0);
        match term {
            Term::BindCaptures(target, ref captures) | Term::CallResult(target, ref captures) => {
                prior(target);
                for &capture in captures {
                    prior(capture);
                }
            }
            Term::Not(value)
            | Term::Field(value, _)
            | Term::Element(value, _)
            | Term::Local(value, _) => prior(value),
            Term::Fields(_, ref values) | Term::Elements(ref values) | Term::Union(ref values) => {
                for &value in values {
                    prior(value);
                }
            }
            Term::Select(condition, yes, no) => {
                prior(condition);
                prior(yes);
                prior(no);
            }
            Term::Equal(a, b) | Term::And(a, b) | Term::Or(a, b) | Term::CallableFallback(a, b) => {
                prior(a);
                prior(b);
            }
            Term::Constant(_) | Term::Formal(_) => {}
        }
        self.nodes.push(term);
        id
    }

    #[cfg(test)]
    pub(crate) fn evaluate(&self, arguments: &[Scalar]) -> Values {
        let mut environments = Environments::default();
        let mut values = Vec::with_capacity(self.nodes.len());
        for term in &self.nodes {
            values.push(Self::evaluate_term(
                term,
                &values,
                arguments,
                &mut environments,
            ));
        }
        Values(values)
    }

    fn evaluate_term(
        term: &Term,
        values: &[Scalar],
        arguments: &[Scalar],
        environments: &mut Environments,
    ) -> Scalar {
        let get = |id: &TermId| values[id.0].clone();
        match term {
            Term::Union(values) => values
                .iter()
                .map(get)
                .reduce(Scalar::join)
                .unwrap_or(Scalar::Unknown),
            Term::Local(value, sealed) => match get(value) {
                Scalar::Aggregate(_) | Scalar::Aggregates(_) if !sealed => Scalar::Unknown,
                value => value,
            },
            Term::Fields(names, fields) => {
                let layout = environments.layout(names);
                if environments.layouts[layout].len() != names.len() || fields.len() != names.len()
                {
                    Scalar::Unknown
                } else {
                    Scalar::Aggregate(Aggregate::Fields {
                        layout,
                        values: environments.intern(fields.iter().map(get).collect()),
                    })
                }
            }
            Term::Elements(elements) => Scalar::Aggregate(Aggregate::Elements(
                environments.intern(elements.iter().map(get).collect()),
            )),
            Term::Field(object, name) => get(object)
                .aggregates()
                .map(|objects| {
                    objects
                        .iter()
                        .map(|object| match object {
                            Aggregate::Fields { layout, values } => environments.layouts[*layout]
                                .get(name)
                                .and_then(|&index| environments.values[*values].get(index))
                                .cloned()
                                .unwrap_or(Scalar::Unknown),
                            _ => Scalar::Unknown,
                        })
                        .reduce(Scalar::join)
                        .unwrap_or(Scalar::Unknown)
                })
                .unwrap_or(Scalar::Unknown),
            Term::Element(array, index) => get(array)
                .aggregates()
                .map(|arrays| {
                    arrays
                        .iter()
                        .map(|array| match array {
                            Aggregate::Elements(values) => match index {
                                Some(index) => environments.values[*values]
                                    .get(*index)
                                    .cloned()
                                    .unwrap_or(Scalar::Unknown),
                                None => environments.values[*values]
                                    .iter()
                                    .cloned()
                                    .reduce(Scalar::join)
                                    .unwrap_or(Scalar::Unknown),
                            },
                            _ => Scalar::Unknown,
                        })
                        .reduce(Scalar::join)
                        .unwrap_or(Scalar::Unknown)
                })
                .unwrap_or(Scalar::Unknown),
            Term::CallResult(..) => Scalar::Unknown,
            Term::Constant(value) => value.clone(),
            Term::Formal(index) => arguments.get(*index).cloned().unwrap_or(Scalar::Unknown),
            Term::Not(value) => match get(value).boolean() {
                Some(value) => Scalar::Bool(!value),
                None => Scalar::Unknown,
            },
            Term::Equal(a, b) => match (get(a), get(b)) {
                (Scalar::Bool(a), Scalar::Bool(b)) => Scalar::Bool(a == b),
                (Scalar::Variant(a, x), Scalar::Variant(b, y)) if a == b => Scalar::Bool(x == y),
                _ => Scalar::Unknown,
            },
            Term::And(a, b) => match (get(a).boolean(), get(b).boolean()) {
                (Some(false), _) | (_, Some(false)) => Scalar::Bool(false),
                (Some(true), Some(true)) => Scalar::Bool(true),
                _ => Scalar::Unknown,
            },
            Term::Or(a, b) => match (get(a).boolean(), get(b).boolean()) {
                (Some(true), _) | (_, Some(true)) => Scalar::Bool(true),
                (Some(false), Some(false)) => Scalar::Bool(false),
                _ => Scalar::Unknown,
            },
            Term::Select(condition, yes, no) => match get(condition).boolean() {
                Some(true) => get(yes),
                Some(false) => get(no),
                None => get(yes).join(get(no)),
            },
            Term::CallableFallback(value, bound) => {
                let value = get(value);
                if value.callables().is_some() {
                    value
                } else {
                    get(bound)
                }
            }
            Term::BindCaptures(target, captures) => match get(target) {
                Scalar::Callable(mut callable) if callable.captures.is_none() => {
                    callable.captures =
                        Some(environments.intern(captures.iter().map(get).collect()));
                    Scalar::Callable(callable)
                }
                _ => Scalar::Unknown,
            },
        }
    }
}

pub(crate) struct Values(Vec<Scalar>);

impl Values {
    pub(crate) fn get(&self, term: TermId) -> Scalar {
        self.0[term.0].clone()
    }
}

/// Control nodes carry effects separately from scalar terms. In particular,
/// a known boolean result never erases effects of evaluating its operands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Control {
    Safe,
    Wait,
    Return(TermId),
    Sequence(Vec<usize>),
    Branch {
        condition: TermId,
        yes: usize,
        no: usize,
    },
    Call {
        target: TermId,
        arguments: Vec<TermId>,
    },
    Dispatch {
        targets: Vec<FunctionId>,
        arguments: Vec<TermId>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Summary {
    pub(crate) terms: Terms,
    pub(crate) controls: Vec<Control>,
    pub(crate) entry: usize,
    pub(crate) parameters: usize,
    pub(crate) locations: Vec<Option<crate::diagnostics::Span>>,
    pub(crate) operations: HashMap<usize, String>,
    pub(crate) blocking_controls: HashSet<usize>,
}

impl Summary {
    pub(crate) fn is_declaration_dispatch(&self, expected: &[FunctionId]) -> bool {
        let Some(Control::Dispatch { targets, arguments }) = self.controls.get(self.entry) else {
            return false;
        };
        targets == expected && arguments.len() == self.parameters
            && arguments.iter().enumerate().all(|(slot, argument)|
                matches!(self.terms.nodes.get(argument.0), Some(Term::Formal(index)) if *index == slot))
    }

    pub(crate) fn has_open_targets(&self) -> bool {
        !self.terms.open_targets.is_empty()
    }

    pub(crate) fn callable_dependencies(&self) -> Vec<FunctionId> {
        let mut targets = Vec::new();
        for term in &self.terms.nodes {
            if let Term::Constant(value) = term {
                targets.extend(
                    value
                        .callables()
                        .into_iter()
                        .flatten()
                        .map(|callable| callable.owner),
                );
            }
        }
        for control in &self.controls {
            if let Control::Dispatch {
                targets: dispatch, ..
            } = control
            {
                targets.extend(dispatch.iter().copied());
            }
        }
        targets
    }

    pub(crate) fn node_count(&self) -> usize {
        self.terms.nodes.len() + self.controls.len()
    }
    pub(crate) fn map_callables(&mut self, mut map: impl FnMut(FunctionId) -> FunctionId) {
        for term in &mut self.terms.nodes {
            match term {
                Term::Constant(Scalar::Callable(target)) => target.owner = map(target.owner),
                Term::Constant(Scalar::Callables(targets)) => {
                    let mut mapped: Vec<_> = targets
                        .iter()
                        .map(|target| Callable {
                            owner: map(target.owner),
                            captures: target.captures,
                        })
                        .collect();
                    mapped.sort_unstable();
                    mapped.dedup();
                    *term = Term::Constant(if mapped.len() == 1 {
                        Scalar::Callable(mapped[0])
                    } else {
                        Scalar::Callables(mapped.into())
                    });
                }
                _ => {}
            }
        }
        for control in &mut self.controls {
            if let Control::Dispatch { targets, .. } = control {
                for target in targets {
                    *target = map(*target);
                }
            }
        }
    }
    pub(crate) fn new(parameters: usize) -> Self {
        Self {
            terms: Terms::default(),
            controls: vec![Control::Safe],
            entry: 0,
            parameters,
            locations: vec![None],
            operations: HashMap::new(),
            blocking_controls: HashSet::new(),
        }
    }

    pub(crate) fn control(&mut self, control: Control) -> usize {
        let index = self.controls.len();
        self.controls.push(control);
        self.locations.push(None);
        index
    }

    /// Condition evaluation is unconditional even when its scalar result is
    /// known. Both syntactic branches refer to shared captured control nodes.
    #[cfg(test)]
    pub(crate) fn branch(
        &mut self,
        condition: TermId,
        condition_effects: usize,
        yes: usize,
        no: usize,
    ) -> usize {
        let branch = self.control(Control::Branch { condition, yes, no });
        self.control(Control::Sequence(vec![condition_effects, branch]))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Application {
    owner: FunctionId,
    arguments: Vec<Scalar>,
}

#[derive(Clone, Copy)]
enum State {
    Active,
    Complete(bool),
}

struct Context {
    owner: FunctionId,
    values: Values,
    arguments: Vec<Scalar>,
    values_state: ValueState,
    returned: Scalar,
    states: Vec<Option<State>>,
    witnesses: Vec<Witness>,
    witness_users: Vec<Vec<WitnessUser>>,
}

/// The waiting control a verdict cites. `union` marks a path that selects
/// one of several possible callees, which bounds the wait without proving it.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Witness {
    owner: FunctionId,
    node: usize,
    union: bool,
    path: Option<usize>,
}

/// Immutable shared prefixes. A tail always names an older entry.
struct WitnessPath {
    owner: FunctionId,
    tail: Option<usize>,
}

/// A control depending on another one, through a union of callees or not.
#[derive(Clone, Copy)]
struct WitnessUser {
    context: usize,
    node: usize,
    union: bool,
}

impl Witness {
    fn through(self, union: bool) -> Self {
        Self {
            union: self.union || union,
            ..self
        }
    }
}

pub(crate) struct WaitCause<'a> {
    pub(crate) location: Option<crate::diagnostics::Span>,
    pub(crate) operation: Option<&'a str>,
    pub(crate) certainty: Certainty,
    pub(crate) path: Vec<FunctionId>,
    pub(crate) blocking: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ValueState {
    New,
    Active,
    Complete,
}

enum ValueWork {
    Next(usize),
    Returned(usize, Vec<usize>, bool),
}

enum Work {
    Enter(usize, usize),
    /// Context, control, dependencies, and whether they are a callee union.
    Finish(usize, usize, Vec<(usize, usize)>, bool),
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct AdviceKey {
    owner: FunctionId,
    node: usize,
    domains: Vec<Vec<(Scalar, String)>>,
}

/// One evaluator belongs to one immutable summary inventory. Discard it when
/// that inventory or any candidate-target generation changes.
pub(crate) struct Evaluator<'a> {
    summaries: &'a HashMap<FunctionId, Summary>,
    dispatch_unions: Option<&'a HashSet<FunctionId>>,
    cache: HashMap<Application, usize>,
    contexts: Vec<Context>,
    admitted: HashMap<FunctionId, HashSet<Vec<Scalar>>>,
    environments: Environments,
    advice: HashMap<AdviceKey, Option<(usize, String)>>,
    witness_paths: Vec<WitnessPath>,
    pub(crate) control_visits: usize,
    pub(crate) term_visits: usize,
    pub(crate) application_requests: usize,
    pub(crate) argument_visits: usize,
    pub(crate) return_visits: usize,
    pub(crate) advice_trials: usize,
}

impl<'a> Evaluator<'a> {
    /// Deterministic work and retained-slot counts. Allocator overhead and
    /// compiler-wide peak RSS are measured separately by the audit harness.
    pub(crate) fn statistics(&self) -> serde_json::Value {
        serde_json::json!({
            "applications": self.contexts.len(),
            "application_requests": self.application_requests,
            "argument_visits": self.argument_visits,
            "term_visits": self.term_visits,
            "control_visits": self.control_visits,
            "witness_path_nodes": self.witness_paths.len(),
            "return_visits": self.return_visits,
            "advice_trials": self.advice_trials,
            "advice_entries": self.advice.len(),
            "term_value_slots": self.contexts.iter().map(|context| context.values.0.len()).sum::<usize>(),
            "control_state_slots": self.contexts.iter().map(|context| context.states.len()).sum::<usize>(),
            "argument_slots": self.contexts.iter().map(|context| context.arguments.len()).sum::<usize>(),
            "application_key_slots": self.cache.keys().map(|key| key.arguments.len()).sum::<usize>(),
            "admitted_key_slots": self.admitted.values().flat_map(|keys| keys.iter()).map(Vec::len).sum::<usize>(),
            "value_environments": self.environments.values.len(),
            "environment_slots": self.environments.values.iter().map(|values| values.len()).sum::<usize>(),
            "environment_key_slots": self.environments.index.keys().map(Vec::len).sum::<usize>(),
            "layout_slots": self.environments.layouts.iter().map(HashMap::len).sum::<usize>(),
            "environment_requests": self.environments.requests,
            "environment_slot_visits": self.environments.slots,
        })
    }

    pub(crate) fn new(summaries: &'a HashMap<FunctionId, Summary>) -> Self {
        Self {
            summaries,
            dispatch_unions: None,
            cache: HashMap::new(),
            contexts: Vec::new(),
            admitted: HashMap::new(),
            environments: Environments::default(),
            advice: HashMap::new(),
            witness_paths: Vec::new(),
            control_visits: 0,
            term_visits: 0,
            application_requests: 0,
            argument_visits: 0,
            return_visits: 0,
            advice_trials: 0,
        }
    }

    pub(crate) fn with_dispatch_unions(mut self, owners: &'a HashSet<FunctionId>) -> Self {
        self.dispatch_unions = Some(owners);
        self
    }

    fn key(&mut self, owner: FunctionId, mut arguments: Vec<Scalar>) -> Application {
        if let Some(summary) = self.summaries.get(&owner) {
            arguments.resize(summary.parameters, Scalar::Unknown);
            arguments.truncate(summary.parameters);
            let admitted = self.admitted.entry(owner).or_default();
            if !admitted.contains(&arguments) {
                if admitted.len() >= 63 {
                    arguments.fill(Scalar::Unknown);
                } else {
                    admitted.insert(arguments.clone());
                }
            }
        }
        Application { owner, arguments }
    }

    fn allocate_context(&mut self, owner: FunctionId, arguments: Vec<Scalar>) -> Option<usize> {
        self.application_requests += 1;
        self.argument_visits += arguments.len();
        if !self.summaries.contains_key(&owner) {
            return None;
        }
        let key = self.key(owner, arguments);
        if let Some(&context) = self.cache.get(&key) {
            return Some(context);
        }
        let summary = &self.summaries[&owner];
        let context = self.contexts.len();
        self.term_visits += summary.terms.nodes.len();
        self.contexts.push(Context {
            owner,
            values: Values(Vec::with_capacity(summary.terms.nodes.len())),
            arguments: key.arguments.clone(),
            values_state: ValueState::New,
            returned: Scalar::Unknown,
            states: vec![None; summary.controls.len()],
            witness_users: vec![Vec::new(); summary.controls.len()],
            witnesses: (0..summary.controls.len())
                .map(|node| Witness {
                    owner,
                    node,
                    union: false,
                    path: None,
                })
                .collect(),
        });
        self.cache.insert(key, context);
        Some(context)
    }

    fn context(&mut self, owner: FunctionId, arguments: Vec<Scalar>) -> Option<usize> {
        let root = self.allocate_context(owner, arguments)?;
        self.evaluate_values(root);
        Some(root)
    }

    /// Return stages share application keys with effect queries. The explicit
    /// stack closes returned captures without recursively evaluating bodies.
    fn evaluate_values(&mut self, root: usize) {
        if self.contexts[root].values_state == ValueState::Complete {
            return;
        }
        let mut work = vec![ValueWork::Next(root)];
        while let Some(task) = work.pop() {
            match task {
                ValueWork::Returned(context, dependencies, unknown) => {
                    let value = if unknown {
                        Scalar::Unknown
                    } else {
                        dependencies
                            .into_iter()
                            .map(|index| self.contexts[index].returned.clone())
                            .reduce(Scalar::join)
                            .unwrap_or(Scalar::Unknown)
                    };
                    self.contexts[context].values.0.push(value);
                    work.push(ValueWork::Next(context));
                }
                ValueWork::Next(context) => {
                    if self.contexts[context].values_state == ValueState::Complete {
                        continue;
                    }
                    self.contexts[context].values_state = ValueState::Active;
                    let owner = self.contexts[context].owner;
                    let next = self.contexts[context].values.0.len();
                    let Some(term) = self.summaries[&owner].terms.nodes.get(next) else {
                        self.contexts[context].returned = self.collect_returned(context);
                        self.contexts[context].values_state = ValueState::Complete;
                        continue;
                    };
                    if let Term::CallResult(target, arguments) = term {
                        let targets = self.contexts[context].values.get(*target);
                        let arguments: Vec<_> = arguments
                            .iter()
                            .map(|&term| self.contexts[context].values.get(term))
                            .collect();
                        let mut unknown = targets.callables().is_none();
                        let mut dependencies = Vec::new();
                        for &target in targets.callables().unwrap_or_default() {
                            let arguments = self.environments.arguments(target, arguments.clone());
                            if let Some(callee) = self.allocate_context(target.owner, arguments) {
                                if self.contexts[callee].values_state == ValueState::Active {
                                    unknown = true;
                                } else {
                                    dependencies.push(callee);
                                }
                            } else {
                                unknown = true;
                            }
                        }
                        dependencies.sort_unstable();
                        dependencies.dedup();
                        work.push(ValueWork::Returned(context, dependencies.clone(), unknown));
                        work.extend(dependencies.into_iter().rev().map(ValueWork::Next));
                    } else {
                        let state = &self.contexts[context];
                        let value = Terms::evaluate_term(
                            term,
                            &state.values.0,
                            &state.arguments,
                            &mut self.environments,
                        );
                        self.contexts[context].values.0.push(value);
                        work.push(ValueWork::Next(context));
                    }
                }
            }
        }
    }

    fn collect_returned(&mut self, context: usize) -> Scalar {
        let state = &self.contexts[context];
        let summary = &self.summaries[&state.owner];
        let mut pending = vec![summary.entry];
        let mut seen = vec![false; summary.controls.len()];
        let mut result: Option<Scalar> = None;
        while let Some(node) = pending.pop() {
            if std::mem::replace(&mut seen[node], true) {
                continue;
            }
            self.return_visits += 1;
            match &summary.controls[node] {
                Control::Return(value) => {
                    let value = state.values.get(*value);
                    let value = if value.callables().is_some() {
                        value
                    } else {
                        Scalar::Unknown
                    };
                    result = Some(
                        result
                            .map_or_else(|| value.clone(), |previous| previous.join(value.clone())),
                    );
                }
                Control::Sequence(nodes) => pending.extend(nodes.iter().copied()),
                Control::Branch { condition, yes, no } => {
                    match state.values.get(*condition).boolean() {
                        Some(true) => pending.push(*yes),
                        Some(false) => pending.push(*no),
                        None => pending.extend([*yes, *no]),
                    }
                }
                Control::Safe | Control::Wait | Control::Call { .. } | Control::Dispatch { .. } => {
                }
            }
        }
        result.unwrap_or(Scalar::Unknown)
    }

    pub(crate) fn may_wait(&mut self, owner: FunctionId, arguments: Vec<Scalar>) -> bool {
        let Some(summary) = self.summaries.get(&owner) else {
            return true;
        };
        self.may_wait_at(owner, arguments, summary.entry)
    }

    /// The operation or unresolved call a waiting control reaches.
    pub(crate) fn waiting_at(
        &mut self,
        owner: FunctionId,
        arguments: Vec<Scalar>,
        node: usize,
    ) -> Option<WaitCause<'_>> {
        if !self.may_wait_at(owner, arguments.clone(), node) {
            return None;
        }
        let context = self.context(owner, arguments)?;
        let &witness = self.contexts[context].witnesses.get(node)?;
        let summary = self.summaries.get(&witness.owner)?;
        let operation = summary.operations.get(&witness.node);
        let mut path = Vec::new();
        let mut cursor = witness.path;
        while let Some(index) = cursor {
            let node = &self.witness_paths[index];
            path.push(node.owner);
            cursor = node.tail;
        }
        path.push(witness.owner);
        Some(WaitCause {
            path,
            blocking: summary.blocking_controls.contains(&witness.node),
            location: summary.locations.get(witness.node).copied().flatten(),
            operation: operation.map(String::as_str),
            certainty: match operation {
                Some(_) if witness.union => Certainty::Bound,
                Some(_) => Certainty::Proven,
                None => Certainty::Unknown,
            },
        })
    }

    pub(crate) fn nonwaiting_argument(
        &mut self,
        owner: FunctionId,
        node: usize,
        domains: &[Vec<(Scalar, String)>],
    ) -> Option<(usize, String)> {
        let key = AdviceKey {
            owner,
            node,
            domains: domains
                .iter()
                .take(8)
                .map(|domain| domain.iter().take(8).cloned().collect())
                .collect(),
        };
        if let Some(advice) = self.advice.get(&key) {
            return advice.clone();
        }
        let advice = self.compute_nonwaiting_argument(owner, node, &key.domains);
        self.advice.insert(key, advice.clone());
        advice
    }

    fn compute_nonwaiting_argument(
        &mut self,
        owner: FunctionId,
        node: usize,
        domains: &[Vec<(Scalar, String)>],
    ) -> Option<(usize, String)> {
        let summary = self.summaries.get(&owner)?;
        let Control::Sequence(sequence) = summary.controls.get(node)? else {
            return None;
        };
        let (&operation, operands) = sequence.split_last()?;
        let operands = operands.to_vec();
        let context = self.context(owner, Vec::new())?;
        // Capture gates operations on operand fallthrough. The skipped arm
        // has no effect; proving the invocation safe covers either outcome.
        let operation = match self.summaries[&owner].controls[operation] {
            Control::Branch { yes, no: 0, .. } => yes,
            _ => operation,
        };
        let (targets, arguments) = match &self.summaries[&owner].controls[operation] {
            Control::Call { target, arguments } => {
                let targets = self.contexts[context]
                    .values
                    .get(*target)
                    .callables()?
                    .to_vec();
                (targets, arguments.clone())
            }
            Control::Dispatch { targets, arguments } => (
                targets
                    .iter()
                    .map(|&owner| Callable {
                        owner,
                        captures: None,
                    })
                    .collect(),
                arguments.clone(),
            ),
            _ => return None,
        };
        if targets.is_empty()
            || operands
                .iter()
                .any(|&operand| self.may_wait_at(owner, Vec::new(), operand))
        {
            return None;
        }
        let mut values: Vec<_> = arguments
            .iter()
            .map(|&term| self.contexts[context].values.get(term))
            .collect();
        for position in 0..values.len().min(8) {
            let original = values[position].clone();
            for (candidate, label) in domains.get(position).into_iter().flatten().take(8) {
                if *candidate == original {
                    continue;
                }
                self.advice_trials += 1;
                values[position] = candidate.clone();
                if targets.iter().all(|&target| {
                    !self.may_wait(
                        target.owner,
                        self.environments.arguments(target, values.clone()),
                    )
                }) {
                    return Some((position, label.clone()));
                }
            }
            values[position] = original;
        }
        None
    }

    /// Multiple lock sites share the term values and solved controls of one
    /// argument environment. No root query reparses or recaptures its body.
    pub(crate) fn may_wait_at(
        &mut self,
        owner: FunctionId,
        arguments: Vec<Scalar>,
        node: usize,
    ) -> bool {
        let Some(context) = self.context(owner, arguments) else {
            return true;
        };
        if let Some(Some(State::Complete(wait))) = self.contexts[context].states.get(node) {
            return *wait;
        }
        let mut work = vec![Work::Enter(context, node)];
        while let Some(task) = work.pop() {
            match task {
                Work::Finish(context, node, dependencies, union) => {
                    // Prefer an observed waiting operation to a conservative
                    // recursive back edge, without changing the waiting verdict.
                    let waiting: Vec<_> = dependencies
                        .into_iter()
                        .filter(|&(source, source_node)| self.result(source, source_node))
                        .collect();
                    for &(source, source_node) in &waiting {
                        self.contexts[source].witness_users[source_node].push(WitnessUser {
                            context,
                            node,
                            union,
                        });
                    }
                    // The last maximum wins, so visiting in reverse execution
                    // order reports the first executed of equal witnesses.
                    if let Some(witness) = waiting
                        .iter()
                        .rev()
                        .map(|&(source, source_node)| {
                            self.contexts[source].witnesses[source_node].through(union)
                        })
                        .max_by_key(|&witness| self.witness_priority(witness))
                    {
                        self.contexts[context].witnesses[node] =
                            self.prefix_witness(context, witness);
                        self.propagate_wait_witness(context, node);
                    }
                    self.contexts[context].states[node] =
                        Some(State::Complete(!waiting.is_empty()));
                }
                Work::Enter(context, node) => {
                    let Some(state) = self.contexts[context].states.get(node) else {
                        continue;
                    };
                    if state.is_some() {
                        continue;
                    }
                    self.control_visits += 1;
                    self.contexts[context].states[node] = Some(State::Active);
                    let owner = self.contexts[context].owner;
                    let control = &self.summaries[&owner].controls[node];
                    let mut dependencies = Vec::new();
                    // A dispatched call can select each of its targets; an
                    // unnarrowed function value only bounds what it runs.
                    let value_call = matches!(control, Control::Call { .. })
                        || self
                            .dispatch_unions
                            .is_some_and(|owners| owners.contains(&owner));
                    match control {
                        Control::Safe | Control::Return(_) => {}
                        Control::Wait => {
                            self.contexts[context].states[node] = Some(State::Complete(true));
                            continue;
                        }
                        Control::Sequence(nodes) => {
                            dependencies.extend(nodes.iter().map(|&node| (context, node)))
                        }
                        Control::Branch { condition, yes, no } => {
                            match self.contexts[context].values.get(*condition).boolean() {
                                Some(true) => dependencies.push((context, *yes)),
                                Some(false) => dependencies.push((context, *no)),
                                None => {
                                    dependencies.push((context, *yes));
                                    dependencies.push((context, *no));
                                }
                            }
                        }
                        Control::Call { target, arguments } => {
                            let Some(targets) = self.contexts[context]
                                .values
                                .get(*target)
                                .callables()
                                .map(<[_]>::to_vec)
                            else {
                                self.contexts[context].states[node] = Some(State::Complete(true));
                                continue;
                            };
                            let arguments: Vec<_> = arguments
                                .iter()
                                .map(|&term| self.contexts[context].values.get(term))
                                .collect();
                            let mut unknown = false;
                            for target in targets {
                                if let Some(callee) = self.context(
                                    target.owner,
                                    self.environments.arguments(target, arguments.clone()),
                                ) {
                                    dependencies
                                        .push((callee, self.summaries[&target.owner].entry));
                                } else {
                                    unknown = true;
                                }
                            }
                            if unknown {
                                self.contexts[context].states[node] = Some(State::Complete(true));
                                continue;
                            }
                        }
                        Control::Dispatch { targets, arguments } => {
                            let targets = targets.clone();
                            let arguments: Vec<_> = arguments
                                .iter()
                                .map(|&term| self.contexts[context].values.get(term))
                                .collect();
                            let mut unknown = targets.is_empty();
                            for target in targets {
                                if let Some(callee) = self.context(target, arguments.clone()) {
                                    dependencies.push((callee, self.summaries[&target].entry));
                                } else {
                                    unknown = true;
                                }
                            }
                            if unknown {
                                self.contexts[context].states[node] = Some(State::Complete(true));
                                continue;
                            }
                        }
                    }
                    if value_call {
                        dependencies.sort_unstable();
                        dependencies.dedup();
                    }
                    let union = value_call && dependencies.len() > 1;
                    work.push(Work::Finish(context, node, dependencies.clone(), union));
                    work.extend(
                        dependencies
                            .into_iter()
                            .rev()
                            .map(|(context, node)| Work::Enter(context, node)),
                    );
                }
            }
        }
        self.result(context, node)
    }

    // A recursive dependency may finish before its waiting leaf is visited.
    // Improve that diagnostic through the evaluated dependency graph when the
    // concrete witness arrives. A proven path outranks a union of callees.
    // Certainty, then blocking severity, gives four concrete priorities.
    // Each control improves at most four times, so propagation is linear in
    // evaluated controls and edges.
    fn witness_priority(&self, witness: Witness) -> u8 {
        self.summaries[&witness.owner]
            .operations
            .get(&witness.node)
            .map_or(0, |_| {
                1 + 2 * u8::from(!witness.union)
                    + u8::from(
                        self.summaries[&witness.owner]
                            .blocking_controls
                            .contains(&witness.node),
                    )
            })
    }

    fn prefix_witness(&mut self, context: usize, mut witness: Witness) -> Witness {
        let owner = self.contexts[context].owner;
        let head = witness
            .path
            .map_or(witness.owner, |index| self.witness_paths[index].owner);
        if owner != head {
            let index = self.witness_paths.len();
            self.witness_paths.push(WitnessPath {
                owner,
                tail: witness.path,
            });
            witness.path = Some(index);
        }
        witness
    }

    fn propagate_wait_witness(&mut self, context: usize, node: usize) {
        let mut work = vec![(context, node)];
        while let Some((source, source_node)) = work.pop() {
            let witness = self.contexts[source].witnesses[source_node];
            for user in self.contexts[source].witness_users[source_node].clone() {
                let witness = witness.through(user.union);
                let previous = self.contexts[user.context].witnesses[user.node];
                if self.witness_priority(previous) < self.witness_priority(witness) {
                    self.contexts[user.context].witnesses[user.node] =
                        self.prefix_witness(user.context, witness);
                    work.push((user.context, user.node));
                }
            }
        }
    }

    fn result(&self, context: usize, node: usize) -> bool {
        match self.contexts[context].states.get(node) {
            Some(Some(State::Complete(wait))) => *wait,
            _ => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_witness_paths_preserve_priority_and_share_recursive_prefixes() {
        for depth in [2, 8, 32, 128] {
            for fanout in [1, 4, 16] {
                for reverse in [false, true] {
                    let owners: Vec<_> = (0..depth)
                        .map(|i| FunctionId::free_from_source_name(&format!("path_owner_{i}")))
                        .collect();
                    let suspend = FunctionId::free_from_source_name("suspend_leaf");
                    let block = FunctionId::free_from_source_name("block_leaf");
                    let mut summaries = HashMap::new();
                    for (owner, operation, blocking) in [
                        (suspend, "Channel.recv", false),
                        (block, "BlockingCell.get", true),
                    ] {
                        let mut summary = Summary::new(0);
                        let node = summary.control(Control::Wait);
                        summary.entry = node;
                        summary.operations.insert(node, operation.into());
                        if blocking {
                            summary.blocking_controls.insert(node);
                        }
                        summaries.insert(owner, summary);
                    }
                    for (index, &owner) in owners.iter().enumerate() {
                        let mut summary = Summary::new(0);
                        let mut calls = vec![];
                        for target in [owners[(index + 1) % depth], suspend, block]
                            .into_iter()
                            .cycle()
                            .take(3 * fanout)
                        {
                            calls.push(summary.control(Control::Dispatch {
                                targets: vec![target],
                                arguments: vec![],
                            }));
                        }
                        if reverse {
                            calls.reverse();
                        }
                        summary.entry = summary.control(Control::Sequence(calls));
                        summaries.insert(owner, summary);
                    }
                    let mut evaluator = Evaluator::new(&summaries);
                    for &owner in &owners {
                        let cause = evaluator
                            .waiting_at(owner, vec![], summaries[&owner].entry)
                            .unwrap();
                        assert_eq!(cause.operation, Some("BlockingCell.get"));
                        assert!(cause.blocking);
                        assert_eq!(cause.certainty, Certainty::Proven);
                        assert_eq!(cause.path.first(), Some(&owner));
                        assert_eq!(cause.path.last(), Some(&block));
                    }
                    let nodes: usize = evaluator.contexts.iter().map(|c| c.states.len()).sum();
                    assert!(evaluator.witness_paths.len() <= 5 * nodes);
                    for (index, path) in evaluator.witness_paths.iter().enumerate() {
                        assert!(path.tail.is_none_or(|tail| tail < index));
                    }
                    let retained = evaluator.witness_paths.len();
                    for &owner in &owners {
                        assert!(evaluator.may_wait(owner, vec![]));
                    }
                    assert_eq!(evaluator.witness_paths.len(), retained);
                }
            }
        }
    }

    #[test]
    fn recursive_wait_witness_reaches_cached_dependents() {
        for depth in [2, 8, 32, 128] {
            for reverse in [false, true] {
                let owners: Vec<_> = (0..depth)
                    .map(|n| FunctionId::free_from_source_name(&format!("wait_cycle_{n}")))
                    .collect();
                let leaf = FunctionId::free_from_source_name("wait_leaf");
                let mut summary = Summary::new(0);
                let wait = summary.control(Control::Wait);
                summary.operations.insert(wait, "Channel.recv".into());
                summary.entry = wait;
                let mut summaries = HashMap::from([(leaf, summary)]);
                for (i, &owner) in owners.iter().enumerate() {
                    let mut summary = Summary::new(0);
                    let next = summary.control(Control::Dispatch {
                        targets: vec![owners[(i + 1) % depth]],
                        arguments: vec![],
                    });
                    let tail = summary.control(Control::Dispatch {
                        targets: vec![leaf],
                        arguments: vec![],
                    });
                    let order = if reverse {
                        vec![tail, next]
                    } else {
                        vec![next, tail]
                    };
                    summary.entry = summary.control(Control::Sequence(order));
                    summaries.insert(owner, summary);
                }
                let mut evaluator = Evaluator::new(&summaries);
                for &owner in &owners {
                    assert!(evaluator.may_wait(owner, vec![]));
                    let entry = summaries[&owner].entry;
                    assert_eq!(
                        evaluator
                            .waiting_at(owner, vec![], entry)
                            .and_then(|cause| cause.operation),
                        Some("Channel.recv")
                    );
                }
                assert!(evaluator.control_visits <= depth * 4 + 2);
            }
        }
    }

    #[test]
    fn partial_revision_exports_retain_only_current_owner_nodes() {
        for count in [16, 64, 256] {
            let owners: Vec<_> = (0..count)
                .map(|n| FunctionId::free_from_source_name(&format!("retained_owner_{n}")))
                .collect();
            let mut bundle = Bundle {
                dispatch: Default::default(),
                anchors: HashMap::new(),
                summaries: owners
                    .iter()
                    .map(|&owner| (owner, Summary::new(0)))
                    .collect(),
                sites: HashMap::new(),
                imports: Default::default(),
            };
            let mut exports: Vec<_> = owners.iter().map(|&owner| bundle.export(owner)).collect();
            for (&owner, export) in owners.iter().zip(&mut exports) {
                let summary = bundle.summaries.get_mut(&owner).unwrap();
                summary.entry = summary.control(Control::Wait);
                *export = bundle.export(owner);
            }
            assert_eq!(
                exports
                    .iter()
                    .map(|export| export.bundle.summaries.len())
                    .sum::<usize>(),
                count
            );
            assert_eq!(
                exports
                    .iter()
                    .flat_map(|export| export.bundle.summaries.values())
                    .map(Summary::node_count)
                    .sum::<usize>(),
                2 * count
            );
            assert!(
                exports
                    .iter()
                    .all(|export| std::sync::Arc::ptr_eq(&bundle.imports, &export.bundle.imports))
            );
            println!(
                "retained_owners={count} summary_nodes={} export_fragments={count}",
                2 * count
            );
        }
    }

    #[test]
    fn parameter_width_and_overflow_bound_work_and_retention() {
        for width in [8, 32, 128] {
            for requests in [62, 63, 64, 65, 128] {
                let owner = FunctionId::free_from_source_name("wide_application");
                let mut summary = Summary::new(width);
                let condition = summary.terms.push(Term::Formal(0));
                let wait = summary.control(Control::Wait);
                summary.entry = summary.control(Control::Branch {
                    condition,
                    yes: wait,
                    no: 0,
                });
                let summaries = HashMap::from([(owner, summary)]);
                let mut evaluator = Evaluator::new(&summaries);
                for value in 0..requests {
                    let mut arguments = vec![Scalar::Bool(false); width];
                    for (bit, argument) in arguments.iter_mut().skip(1).take(7).enumerate() {
                        *argument = Scalar::Bool(value & (1 << bit) != 0);
                    }
                    assert_eq!(evaluator.may_wait(owner, arguments), value >= 63);
                }
                assert!(evaluator.contexts.len() <= 64);
                assert_eq!(evaluator.argument_visits, width * requests);
                assert!(
                    evaluator
                        .contexts
                        .iter()
                        .map(|c| c.arguments.len())
                        .sum::<usize>()
                        <= 64 * width
                );
                println!(
                    "width={width} requests={requests} statistics={}",
                    evaluator.statistics()
                );
            }
        }
    }

    #[test]
    fn aggregate_depth_retains_shallow_interned_slots() {
        let owner = FunctionId::free_from_source_name("aggregate_inventory");
        for depth in [16, 64, 256, 1024] {
            let mut summary = Summary::new(0);
            let mut value = summary.terms.push(Term::Constant(Scalar::Bool(false)));
            for _ in 0..depth {
                value = summary.terms.push(Term::Elements(vec![value]));
            }
            let summaries = HashMap::from([(owner, summary)]);
            let mut evaluator = Evaluator::new(&summaries);
            assert!(!evaluator.may_wait(owner, vec![]));
            assert_eq!(evaluator.environments.values.len(), depth);
            assert_eq!(evaluator.environments.slots, depth);
            assert_eq!(evaluator.term_visits, depth + 1);
            println!(
                "aggregate_depth={depth} statistics={}",
                evaluator.statistics()
            );
        }
    }

    #[test]
    fn advice_trials_are_bounded_and_shared_within_a_generation() {
        let owner = FunctionId::free_from_source_name("advice_site");
        let target = FunctionId::free_from_source_name("advice_target");
        let mut caller = Summary::new(0);
        let callee = caller.terms.push(Term::Constant(Scalar::callable(target)));
        let unknown = caller.terms.push(Term::Constant(Scalar::Unknown));
        let call = caller.control(Control::Call {
            target: callee,
            arguments: vec![unknown; 9],
        });
        let yes = caller.terms.push(Term::Constant(Scalar::Bool(true)));
        let gated = caller.control(Control::Branch {
            condition: yes,
            yes: call,
            no: 0,
        });
        let site = caller.control(Control::Sequence(vec![gated]));
        caller.entry = site;
        let mut waiting = Summary::new(9);
        waiting.entry = waiting.control(Control::Wait);
        let summaries = HashMap::from([(owner, caller), (target, waiting)]);
        let domain = TypeId::local("AdviceDomain");
        let domains = vec![
            (0..9)
                .map(|value| (Scalar::Variant(domain, value), value.to_string()))
                .collect::<Vec<_>>();
            9
        ];
        let mut evaluator = Evaluator::new(&summaries);
        assert_eq!(evaluator.nonwaiting_argument(owner, site, &domains), None);
        assert_eq!(evaluator.advice_trials, 64);
        let work = (
            evaluator.application_requests,
            evaluator.term_visits,
            evaluator.control_visits,
        );
        for _ in 0..32 {
            assert_eq!(evaluator.nonwaiting_argument(owner, site, &domains), None);
        }
        assert_eq!(evaluator.advice_trials, 64);
        assert_eq!(
            work,
            (
                evaluator.application_requests,
                evaluator.term_visits,
                evaluator.control_visits
            )
        );
        assert_eq!(evaluator.advice.len(), 1);
        assert!(evaluator.contexts.len() <= 65);
    }

    #[test]
    fn returned_capture_stages_share_applications_across_depth() {
        let leaf = FunctionId::free_from_source_name("returned_guard");
        let root = FunctionId::free_from_source_name("returned_root");
        for depth in [16, 64, 256] {
            let owners: Vec<_> = (0..depth)
                .map(|i| FunctionId::free_from_source_name(&format!("returned_stage_{i}")))
                .collect();
            let mut summaries = HashMap::from([(leaf, conditional())]);
            for (index, &owner) in owners.iter().enumerate() {
                let mut summary = Summary::new(1);
                let flag = summary.terms.push(Term::Formal(0));
                let target = summary.terms.push(Term::Constant(Scalar::callable(
                    owners.get(index + 1).copied().unwrap_or(leaf),
                )));
                let returned = if index + 1 == depth {
                    summary.terms.push(Term::BindCaptures(target, vec![flag]))
                } else {
                    summary.terms.push(Term::CallResult(target, vec![flag]))
                };
                let returned = summary.control(Control::Return(returned));
                summary.entry = if index + 1 == depth {
                    returned
                } else {
                    let call = summary.control(Control::Call {
                        target,
                        arguments: vec![flag],
                    });
                    summary.control(Control::Sequence(vec![call, returned]))
                };
                summaries.insert(owner, summary);
            }
            let mut caller = Summary::new(1);
            let flag = caller.terms.push(Term::Formal(0));
            let factory = caller
                .terms
                .push(Term::Constant(Scalar::callable(owners[0])));
            let returned = caller.terms.push(Term::CallResult(factory, vec![flag]));
            let make = caller.control(Control::Call {
                target: factory,
                arguments: vec![flag],
            });
            let invoke = caller.control(Control::Call {
                target: returned,
                arguments: vec![],
            });
            caller.entry = caller.control(Control::Sequence(vec![make, invoke]));
            summaries.insert(root, caller);
            let mut evaluator = Evaluator::new(&summaries);
            assert!(!evaluator.may_wait(root, vec![Scalar::Bool(false)]));
            assert_eq!(evaluator.contexts.len(), depth + 2);
            assert_eq!(evaluator.environments.values.len(), 1);
            assert!(
                evaluator.return_visits
                    <= summaries
                        .values()
                        .map(|summary| summary.controls.len())
                        .sum()
            );
            let visits = (
                evaluator.term_visits,
                evaluator.return_visits,
                evaluator.control_visits,
            );
            assert!(!evaluator.may_wait(root, vec![Scalar::Bool(false)]));
            assert_eq!(
                visits,
                (
                    evaluator.term_visits,
                    evaluator.return_visits,
                    evaluator.control_visits
                )
            );
            assert!(evaluator.may_wait(root, vec![Scalar::Bool(true)]));
        }
    }

    #[test]
    fn capture_overflow_forgets_every_captured_slot() {
        let factory = FunctionId::free_from_source_name("captured_overflow");
        let target = FunctionId::free_from_source_name("captured_overflow_target");
        let mut caller = Summary::new(2);
        let flag = caller.terms.push(Term::Formal(0));
        let tag = caller.terms.push(Term::Formal(1));
        let target_value = caller.terms.push(Term::Constant(Scalar::callable(target)));
        let closure = caller
            .terms
            .push(Term::BindCaptures(target_value, vec![flag, tag]));
        caller.entry = caller.control(Control::Call {
            target: closure,
            arguments: vec![],
        });
        let mut callee = conditional();
        callee.parameters = 2;
        let summaries = HashMap::from([(factory, caller), (target, callee)]);
        let mut evaluator = Evaluator::new(&summaries);
        let domain = TypeId::local("CaptureDomain");
        for index in 0..63 {
            assert!(!evaluator.may_wait(
                factory,
                vec![Scalar::Bool(false), Scalar::Variant(domain, index)]
            ));
        }
        assert!(evaluator.may_wait(
            factory,
            vec![Scalar::Bool(false), Scalar::Variant(domain, 63)]
        ));
        assert!(evaluator.may_wait(
            factory,
            vec![Scalar::Bool(true), Scalar::Variant(domain, 64)]
        ));
        assert_eq!(evaluator.environments.values.len(), 64);
        assert_eq!(evaluator.contexts.len(), 128);
    }

    #[test]
    fn nested_capture_environments_have_linear_retention() {
        let owner = FunctionId::free_from_source_name("capture_inventory");
        let target = FunctionId::free_from_source_name("capture_target");
        for depth in [16, 64, 256, 1024] {
            let mut summary = Summary::new(0);
            let plain = summary.terms.push(Term::Constant(Scalar::callable(target)));
            let mut captured = summary.terms.push(Term::Constant(Scalar::Bool(false)));
            for _ in 0..depth {
                captured = summary
                    .terms
                    .push(Term::BindCaptures(plain, vec![captured]));
            }
            let summaries = HashMap::from([(owner, summary)]);
            let mut evaluator = Evaluator::new(&summaries);
            assert!(!evaluator.may_wait(owner, vec![]));
            assert_eq!(evaluator.environments.values.len(), depth);
            assert_eq!(evaluator.environments.requests, depth);
            assert_eq!(evaluator.environments.slots, depth);
            assert_eq!(evaluator.term_visits, depth + 2);
            assert!(!evaluator.may_wait(owner, vec![]));
            assert_eq!(evaluator.environments.requests, depth);
            println!(
                "capture_depth={depth} retained_environments={depth} capture_slots={depth} terms={}",
                evaluator.term_visits
            );
        }
    }

    #[test]
    fn complete_callable_bounds_preserve_actual_arguments_and_unknown_targets() {
        let owner = FunctionId::free_from_source_name("bounded_invocation");
        let safe = FunctionId::free_from_source_name("bounded_safe");
        let waiting = FunctionId::free_from_source_name("bounded_waiting");
        let mut caller = Summary::new(1);
        let actual = caller.terms.push(Term::Formal(0));
        let bound = caller.terms.push(Term::Constant(
            Scalar::callable(safe).join(Scalar::callable(waiting)),
        ));
        let target = caller.terms.push(Term::CallableFallback(actual, bound));
        caller.entry = caller.control(Control::Call {
            target,
            arguments: vec![],
        });
        let mut wait = Summary::new(0);
        wait.entry = wait.control(Control::Wait);
        let summaries = HashMap::from([(owner, caller), (safe, Summary::new(0)), (waiting, wait)]);
        let mut evaluator = Evaluator::new(&summaries);
        assert!(!evaluator.may_wait(owner, vec![Scalar::callable(safe)]));
        assert!(evaluator.may_wait(owner, vec![Scalar::callable(waiting)]));
        assert!(evaluator.may_wait(owner, vec![Scalar::Unknown]));
    }

    #[test]
    fn depth_and_repeated_fanout_share_applications() {
        for depth in [16, 64, 256] {
            for fanout in [1, 8, 32] {
                let owners: Vec<_> = (0..depth)
                    .map(|index| FunctionId::free_from_source_name(&format!("depth_{index}")))
                    .collect();
                let mut summaries = HashMap::new();
                for (index, &owner) in owners.iter().enumerate() {
                    let mut summary = Summary::new(1);
                    if let Some(&next) = owners.get(index + 1) {
                        let target = summary.terms.push(Term::Constant(Scalar::callable(next)));
                        let argument = summary.terms.push(Term::Formal(0));
                        let mut calls = Vec::new();
                        for _ in 0..fanout {
                            calls.push(summary.control(Control::Call {
                                target,
                                arguments: vec![argument],
                            }));
                        }
                        summary.entry = summary.control(Control::Sequence(calls));
                    }
                    summaries.insert(owner, summary);
                }
                let mut evaluator = Evaluator::new(&summaries);
                assert!(!evaluator.may_wait(owners[0], vec![Scalar::Bool(false)]));
                assert_eq!(evaluator.contexts.len(), depth);
                assert_eq!(evaluator.application_requests, 1 + (depth - 1) * fanout);
                assert_eq!(evaluator.argument_visits, evaluator.application_requests);
                assert_eq!(evaluator.term_visits, 2 * (depth - 1));
                println!(
                    "depth={depth} fanout={fanout} applications={} requests={} controls={} terms={}",
                    evaluator.contexts.len(),
                    evaluator.application_requests,
                    evaluator.control_visits,
                    evaluator.term_visits
                );
            }
        }
    }

    #[test]
    fn callable_unions_are_canonical_and_overflow_is_unknown() {
        let owners: Vec<_> = (0..65)
            .map(|i| FunctionId::free_from_source_name(&format!("union_{i}")))
            .collect();
        let pair = Scalar::callable(owners[0]).join(Scalar::callable(owners[1]));
        assert_eq!(
            pair,
            Scalar::callable(owners[1]).join(Scalar::callable(owners[0]))
        );
        assert_eq!(pair.clone().join(Scalar::callable(owners[0])), pair);
        assert_eq!(pair.join(Scalar::Unknown), Scalar::Unknown);
        let mut value = Scalar::callable(owners[0]);
        for &owner in &owners[1..64] {
            value = value.join(Scalar::callable(owner));
        }
        assert_eq!(value.callables().unwrap().len(), 64);
        assert_eq!(value.join(Scalar::callable(owners[64])), Scalar::Unknown);
    }

    #[test]
    fn recursive_union_keeps_conservative_wait_and_cached_work() {
        let owner = FunctionId::free_from_source_name("recursive_union");
        let safe = FunctionId::free_from_source_name("safe_union_member");
        let mut summary = Summary::new(0);
        let targets = summary.terms.push(Term::Constant(
            Scalar::callable(owner).join(Scalar::callable(safe)),
        ));
        summary.entry = summary.control(Control::Call {
            target: targets,
            arguments: vec![],
        });
        let summaries = HashMap::from([(owner, summary), (safe, Summary::new(0))]);
        let mut evaluator = Evaluator::new(&summaries);
        assert!(evaluator.may_wait(owner, vec![]));
        let visits = (evaluator.control_visits, evaluator.term_visits);
        for _ in 0..100 {
            assert!(evaluator.may_wait(owner, vec![]));
        }
        assert_eq!(visits, (evaluator.control_visits, evaluator.term_visits));
    }

    #[test]
    fn lock_site_queries_share_control_and_term_results() {
        let owner = FunctionId::free_from_source_name("many_sites");
        for depth in [8, 32, 128, 512] {
            let mut summary = Summary::new(0);
            summary.terms.push(Term::Constant(Scalar::Bool(false)));
            for previous in 0..depth {
                summary.control(Control::Sequence(vec![previous, previous]));
            }
            let summaries = HashMap::from([(owner, summary)]);
            let mut evaluator = Evaluator::new(&summaries);
            for node in (0..=depth).rev() {
                assert!(!evaluator.may_wait_at(owner, vec![], node));
            }
            assert_eq!(evaluator.control_visits, depth + 1);
            assert_eq!(evaluator.term_visits, 1);
        }
    }

    #[test]
    fn checked_condition_and_argument_effects_survive_known_values() {
        let owner = FunctionId::free_from_source_name("effectful_operand");
        let mut summary = Summary::new(0);
        let condition = summary.terms.push(Term::Constant(Scalar::Bool(false)));
        let wait = summary.control(Control::Wait);
        summary.entry = summary.branch(condition, wait, 0, 0);
        let summaries = HashMap::from([(owner, summary)]);
        assert!(Evaluator::new(&summaries).may_wait(owner, vec![]));

        let mut summary = Summary::new(0);
        let wait = summary.control(Control::Wait);
        summary.entry = summary.control(Control::Sequence(vec![wait, 0]));
        let summaries = HashMap::from([(owner, summary)]);
        assert!(Evaluator::new(&summaries).may_wait(owner, vec![]));
    }

    fn conditional() -> Summary {
        let mut terms = Terms::default();
        let condition = terms.push(Term::Formal(0));
        Summary {
            terms,
            controls: vec![
                Control::Safe,
                Control::Wait,
                Control::Branch {
                    condition,
                    yes: 1,
                    no: 0,
                },
            ],
            entry: 2,
            parameters: 1,
            locations: vec![None; 3],
            operations: HashMap::new(),
            blocking_controls: HashSet::new(),
        }
    }

    #[test]
    fn callback_and_scalar_arguments_share_the_application() {
        let callee = FunctionId::free_from_source_name("conditional");
        let helper = FunctionId::free_from_source_name("apply");
        let mut terms = Terms::default();
        let target = terms.push(Term::Formal(0));
        let flag = terms.push(Term::Formal(1));
        let summaries = HashMap::from([
            (callee, conditional()),
            (
                helper,
                Summary {
                    terms,
                    controls: vec![Control::Call {
                        target,
                        arguments: vec![flag],
                    }],
                    entry: 0,
                    parameters: 2,
                    locations: vec![None],
                    operations: HashMap::new(),
                    blocking_controls: HashSet::new(),
                },
            ),
        ]);
        let mut evaluator = Evaluator::new(&summaries);
        assert!(!evaluator.may_wait(helper, vec![Scalar::callable(callee), Scalar::Bool(false)]));
        assert!(evaluator.may_wait(helper, vec![Scalar::callable(callee), Scalar::Bool(true)]));
        assert!(evaluator.may_wait(helper, vec![Scalar::callable(callee), Scalar::Unknown]));
        assert!(evaluator.may_wait(helper, vec![Scalar::Unknown, Scalar::Bool(false)]));
        let visits = evaluator.control_visits;
        assert!(!evaluator.may_wait(helper, vec![Scalar::callable(callee), Scalar::Bool(false)]));
        assert_eq!(evaluator.control_visits, visits);
    }

    #[test]
    fn safe_call_does_not_remove_unrelated_waits() {
        let callee = FunctionId::free_from_source_name("conditional");
        let caller = FunctionId::free_from_source_name("caller");
        for sequence in [vec![0, 1], vec![1, 0]] {
            let mut terms = Terms::default();
            let target = terms.push(Term::Constant(Scalar::callable(callee)));
            let flag = terms.push(Term::Constant(Scalar::Bool(false)));
            let summaries = HashMap::from([
                (callee, conditional()),
                (
                    caller,
                    Summary {
                        terms,
                        controls: vec![
                            Control::Call {
                                target,
                                arguments: vec![flag],
                            },
                            Control::Wait,
                            Control::Sequence(sequence),
                        ],
                        entry: 2,
                        parameters: 0,
                        locations: vec![None; 3],
                        operations: HashMap::new(),
                        blocking_controls: HashSet::new(),
                    },
                ),
            ]);
            assert!(Evaluator::new(&summaries).may_wait(caller, vec![]));
        }
    }

    #[test]
    fn overflow_forgets_callback_identity_and_keeps_waiting_targets() {
        let helper = FunctionId::free_from_source_name("apply_many");
        let mut terms = Terms::default();
        let target = terms.push(Term::Formal(0));
        let mut summaries = HashMap::from([(
            helper,
            Summary {
                terms,
                controls: vec![Control::Call {
                    target,
                    arguments: vec![],
                }],
                entry: 0,
                parameters: 1,
                locations: vec![None],
                operations: HashMap::new(),
                blocking_controls: HashSet::new(),
            },
        )]);
        let mut callbacks = Vec::new();
        for index in 0..65 {
            let callback = FunctionId::free_from_source_name(&format!("callback_{index}"));
            callbacks.push(callback);
            summaries.insert(
                callback,
                Summary {
                    terms: Terms::default(),
                    controls: vec![if index == 64 {
                        Control::Wait
                    } else {
                        Control::Safe
                    }],
                    entry: 0,
                    parameters: 0,
                    locations: vec![None],
                    operations: HashMap::new(),
                    blocking_controls: HashSet::new(),
                },
            );
        }
        let mut evaluator = Evaluator::new(&summaries);
        for callback in &callbacks[..63] {
            assert!(!evaluator.may_wait(helper, vec![Scalar::callable(*callback)]));
        }
        assert!(evaluator.may_wait(helper, vec![Scalar::callable(callbacks[63])]));
        assert!(evaluator.may_wait(helper, vec![Scalar::callable(callbacks[64])]));
        assert_eq!(
            evaluator
                .cache
                .keys()
                .filter(|key| key.owner == helper)
                .count(),
            64
        );
    }

    #[test]
    fn unknown_equality_never_proves_a_branch_unreachable() {
        let mut terms = Terms::default();
        let value = terms.push(Term::Formal(0));
        let equal = terms.push(Term::Equal(value, value));
        assert_eq!(terms.evaluate(&[]).get(equal), Scalar::Unknown);
        assert_eq!(
            terms.evaluate(&[Scalar::Bool(false)]).get(equal),
            Scalar::Bool(true)
        );
    }

    #[test]
    fn enum_identity_is_part_of_the_constant() {
        let mut terms = Terms::default();
        let a = terms.push(Term::Constant(Scalar::Variant(
            TypeId::from_source_name("A"),
            0,
        )));
        let b = terms.push(Term::Constant(Scalar::Variant(
            TypeId::from_source_name("B"),
            0,
        )));
        let equal = terms.push(Term::Equal(a, b));
        assert_eq!(terms.evaluate(&[]).get(equal), Scalar::Unknown);
    }

    #[test]
    fn repeated_guard_references_do_not_expand_terms() {
        for depth in [8, 32, 128, 512] {
            let mut terms = Terms::default();
            let mut value = terms.push(Term::Formal(0));
            for _ in 0..depth {
                value = terms.push(Term::And(value, value));
            }
            let values = terms.evaluate(&[Scalar::Bool(false)]);
            assert_eq!(values.0.len(), depth + 1);
            assert_eq!(values.get(value), Scalar::Bool(false));
        }
    }
}
