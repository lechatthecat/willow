//! Cold whole-unit effect solving.

use super::*;

impl<'a> ColdUnitSolve<'a> {
    pub(super) fn new(
        origins: Option<(&'a super::super::ids::BodyIndex, &'a EffectQueries)>,
        ambiguous: bool,
        pending: &[(FunctionId, BodyId, &Block)],
    ) -> Self {
        let index = origins.map(|(index, _)| index);
        let consumer = index.and_then(|index| {
            pending
                .iter()
                .find_map(|(_, body, _)| index.owner(*body).map(|(unit, _)| unit))
        });
        Self {
            origins,
            index,
            consumer,
            overflow_checks: origins.map_or(true.into(), |(_, queries)| queries.overflow_checks),
            plan: {
                thread_local! { static EMPTY:EffectPlan=EffectPlan::default(); }
                let mut plan = EMPTY.with(Clone::clone);
                plan.ambiguous = ambiguous;
                plan
            },
            problem: EffectProblem::new()
                .external_callee(PANIC)
                .unknown_callee(PANIC)
                .missing_body(PANIC)
                .default_transmit(
                    ANY_PANIC
                        .union(LOCK_EFFECT_WAIT)
                        .union(RuntimeEffects::MAY_ALLOCATE),
                ),
            own: HashSet::new(),
            loops: HashSet::new(),
            preemption_loops: HashSet::new(),
            loop_spans: HashMap::new(),
            loop_body_spans: HashMap::new(),
            loop_bodies: HashSet::new(),
            copies: Vec::new(),
            preemption_copies: Vec::new(),
            may_io: HashSet::new(),
            edge_visits: 0,
        }
    }

    pub(super) fn seed(
        &mut self,
        id: FunctionId,
        effects: RuntimeEffects,
        witness: Option<EffectWitness>,
    ) {
        self.problem = std::mem::take(&mut self.problem).seed(id, effects, witness);
    }

    pub(super) fn body(&mut self, id: FunctionId) {
        self.own.insert(id);
        self.problem = std::mem::take(&mut self.problem).body(id);
    }

    /// Seeds bodiless value constructors and foreign bridges. Returns the
    /// inventory visits they cost.
    pub(super) fn seed_declarations(
        &mut self,
        value_constructors: Vec<FunctionId>,
        foreign: Vec<ForeignDeclaration>,
    ) -> usize {
        // Memberwise and enum initialization only store already-evaluated arguments.
        // Publish its empty summary even when no body in this unit constructs the
        // class: imported callers must not mistake an unused constructor for an
        // unavailable implementation. Allocation belongs to the construction site.
        let visits = value_constructors.len();
        for id in value_constructors {
            self.own.insert(id);
            self.seed(id, RuntimeEffects::NONE, None);
        }
        for ForeignDeclaration {
            id,
            span,
            nonblocking,
            no_io,
        } in foreign
        {
            self.seed(
                id,
                PANIC.union(RuntimeEffects::MAY_ALLOCATE),
                Some(EffectWitness::External(id)),
            );
            if !nonblocking {
                self.seed(
                    id,
                    RuntimeEffects::MAY_SUSPEND,
                    Some(EffectWitness::Lock(LockEffectWitness {
                        owner: id,
                        cause: LockEffectCause {
                            is_conservative: true,
                            span,
                            operation: "extern rust".into(),
                            kind: LockEffectKind::Suspend,
                            lock: None,
                        },
                    })),
                );
            }
            if !no_io {
                self.seed(
                    id,
                    RuntimeEffects::MAY_IO,
                    Some(EffectWitness::External(id)),
                );
                self.may_io.insert(id);
            }
        }
        visits
    }

    /// Scans every pending body once, in reverse source order. Returns the
    /// number of bodies visited.
    pub(super) fn scan_bodies<N: std::fmt::Display>(
        &mut self,
        mut pending: Vec<(FunctionId, BodyId, &Block)>,
        types: &IdMap<ExprId, Type<N>>,
        contract_spans: &HashMap<BodyId, ContractRuntimeEffects>,
        reused: &HashSet<BodyId>,
    ) -> usize {
        let canonical_bodies: HashSet<_> = pending.iter().map(|(_, body, _)| *body).collect();
        let mut visits = 0;
        while let Some((id, body_id, body)) = pending.pop() {
            visits += 1;
            self.body(id);
            if self.inherit_source_facts(id, body_id, &canonical_bodies, reused) {
                continue;
            }
            self.scan_direct_body(
                id,
                body_id,
                body,
                types,
                contract_spans.get(&body_id).copied(),
            );
        }
        visits
    }

    /// A copied body inherits canonical facts. Independently checked
    /// cross-unit copies must also retain destination-scope hazards. Returns
    /// whether the copy is complete without a destination body scan.
    pub(super) fn inherit_source_facts(
        &mut self,
        id: FunctionId,
        body_id: BodyId,
        canonical_bodies: &HashSet<BodyId>,
        reused: &HashSet<BodyId>,
    ) -> bool {
        let Some((index, queries)) = self.origins else {
            return false;
        };
        let source = index.source_body(body_id);
        if source == body_id {
            return false;
        }
        let known = index.owner(source).and_then(|(unit, _)| {
            self.consumer.and_then(|consumer| {
                queries.source_effects(consumer, unit, source, source_callable(index, source))
            })
        });
        if let Some((summary, has_loop, source_io)) = &known {
            if *source_io {
                self.may_io.insert(id);
            }
            self.seed(id, summary.effects().intersection(ANY_PANIC), None);
            // Reused defaults execute the declaring body's waits too.
            self.seed(
                id,
                summary.effects().intersection(LOCK_EFFECT_WAIT),
                summary.witness(LOCK_EFFECT_WAIT).cloned(),
            );
            if *has_loop {
                self.loops.insert(id);
                self.loop_bodies.insert(body_id);
            }
        }
        if canonical_bodies.contains(&source) || reused.contains(&body_id) {
            if let Some((unit, _)) = index.owner(source) {
                let source_id = source_callable(index, source);
                self.preemption_copies.push((id, unit, source_id));
                self.plan.copies.insert(
                    id,
                    CopyContribution {
                        body: body_id,
                        source_body: source,
                        provider: unit,
                        source: source_id,
                    },
                );
                self.plan
                    .copy_targets
                    .entry((unit, source_id))
                    .or_default()
                    .insert(id);
                self.plan.bodies.insert(id, body_id);
                self.plan.roots.insert(body_id, Arc::new(vec![id]));
            }
            // Defaults are checked only under the canonical interface
            // identity, in the declaring unit. Do not repeat their
            // source walk; a copy has no typed body of its own.
            if known.is_none() && !canonical_bodies.contains(&source) {
                // Without the declaring unit's facts, assume the
                // unscanned body may panic, perform I/O and loop.
                self.seed(id, PANIC.union(LOCK_EFFECT_WAIT), None);
                self.may_io.insert(id);
                self.loops.insert(id);
            }
            self.copies.push((id, source));
            return true;
        }
        if let Some((provider, _)) = index.owner(source) {
            let source_id = source_callable(index, source);
            self.plan.inherited.insert(
                body_id,
                CopyContribution {
                    body: body_id,
                    source_body: source,
                    provider,
                    source: source_id,
                },
            );
            self.plan
                .inherited_targets
                .entry((provider, source_id))
                .or_default()
                .insert(id);
        }
        if known.is_none() {
            // Generic instantiations have no canonical checked proof.
            self.seed(id, PANIC, None);
        }
        // Cross-unit copies are checked in their destination scope.
        // Union the canonical fact with this copy's direct guards and
        // resolved edges: rebinding a free name can change both a call
        // effect and the inferred type of a subsequent addition.
        false
    }

    /// Scans one declaration body and its nested lambdas, then records and
    /// seeds each scanned part.
    pub(super) fn scan_direct_body<N: std::fmt::Display>(
        &mut self,
        id: FunctionId,
        body_id: BodyId,
        body: &Block,
        types: &IdMap<ExprId, Type<N>>,
        contract_span: Option<ContractRuntimeEffects>,
    ) {
        let (origins, index, overflow_checks) = (self.origins, self.index, self.overflow_checks);
        let scan = || {
            if let Some((_, queries)) = origins {
                queries.scanned.set(queries.scanned.get() + 1);
            }
            Ok(with_contract_effects(
                scan_direct_effects(id, body_id, body, types, index, overflow_checks),
                contract_span,
            ))
        };
        let queries = origins.and_then(|(_, effects)| effects.body_queries.borrow().upgrade());
        let direct_bodies = match queries {
            Some(queries) if !self.plan.ambiguous => queries
                .derived(
                    body_id,
                    super::super::tracked::QueryNode::DirectEffects(body_id),
                    None,
                    scan,
                )
                .expect("direct effect dependencies have completed"),
            _ => scan().expect("direct effect scan is infallible"),
        };
        if !origins.is_some_and(|(_, queries)| queries.retains_regions()) {
            self.plan.roots.insert(
                body_id,
                Arc::new(direct_bodies.iter().map(|d| d.id).collect()),
            );
        }
        if let Some((_, queries)) = origins
            && let Some(tracking) = queries.tracking.borrow().upgrade()
            && let Some(owner) = tracking.borrow().body_source_owner(body_id)
        {
            self.plan
                .source_roots
                .entry(owner)
                .or_default()
                .insert(body_id);
        }
        for direct in direct_bodies {
            self.record_direct_part(body_id, direct);
        }
    }

    pub(super) fn record_direct_part(&mut self, root: BodyId, direct: DirectBodyEffects) {
        let direct = Arc::new(direct);
        // Live checks re-evaluate an edited body and retain its final equation.
        // Only the structural delta evaluator needs the decomposed direct parts.
        if !self
            .origins
            .is_some_and(|(_, queries)| queries.retains_regions())
        {
            self.plan
                .direct
                .entry(direct.id)
                .or_default()
                .insert(root, Arc::clone(&direct));
        }
        self.plan.bodies.insert(direct.id, direct.body);
        if direct.preemption_loop {
            self.preemption_loops.insert(direct.id);
        }
        self.body(direct.id);
        if let Some(span) = direct.loop_span {
            self.loop_spans.insert(direct.id, span);
            self.loop_body_spans.insert(direct.body, span);
            self.loops.insert(direct.id);
            self.loop_bodies.insert(direct.body);
        }
        if direct.may_io {
            self.may_io.insert(direct.id);
        }
        if let Some(span) = direct.lock_span {
            // Acquisition parks a contended task before entering the
            // critical section. Seed it before the checker's other waits
            // so this precise acquisition witness survives same-owner ties.
            self.seed(
                direct.id,
                RuntimeEffects::MAY_SUSPEND,
                Some(lock_acquisition_witness(
                    direct.id,
                    span,
                    direct.lock_target.as_ref(),
                )),
            );
        }
        if let Some((panic, witness)) = direct_panic(direct.id, &direct) {
            self.seed(direct.id, panic, witness);
        }
    }

    /// A canonical copy loops wherever its source body loops.
    pub(super) fn inherit_copy_loops(&mut self) {
        for &(id, source) in &self.copies {
            if self.loop_bodies.contains(&source) {
                self.loops.insert(id);
                if let Some(&span) = self.loop_body_spans.get(&source) {
                    self.loop_spans.insert(id, span);
                }
            }
        }
    }

    /// Seeds helpers that loop or recurse through other helpers.
    pub(super) fn seed_helper_preemption(
        &mut self,
        graph: &CallGraph,
        helpers: &HashMap<FunctionId, crate::diagnostics::Span>,
    ) {
        let mut helper_graph = CallGraph::default();
        for &id in helpers.keys() {
            let targets = graph
                .get(&id)
                .map(|sites| {
                    sites
                        .targets
                        .iter()
                        .filter(|id| {
                            self.edge_visits += 1;
                            helpers.contains_key(id) && !sites.spawned_only.contains(id)
                        })
                        .copied()
                        .collect()
                })
                .unwrap_or_default();
            helper_graph.merge(id, target_sites(targets));
        }
        let cycles = crate::semantic::effects::cycle_members(&helper_graph, std::iter::empty());
        for &id in helpers.keys() {
            let reason = if self.loops.contains(&id) {
                Some(NonpreemptibleReason::Loop)
            } else if cycles.contains(&id) {
                Some(NonpreemptibleReason::Recursion)
            } else {
                None
            };
            if let Some(reason) = reason {
                let span = self.loop_spans.get(&id).unwrap_or(&helpers[&id]);
                let witness = EffectWitness::Helper {
                    reason,
                    owner: id,
                    source: (span.file_id.0, span.start, span.end),
                };
                if let Some((_, queries)) = self.origins
                    && let Some(unit) = self.consumer
                    && let Some(units) = queries.resident_helpers.borrow_mut().as_mut()
                {
                    units
                        .entry(unit)
                        .or_default()
                        .seeds
                        .insert(id, witness.clone());
                }
                self.seed(id, NO_PREEMPT, Some(witness));
            }
            if cycles.contains(&id)
                && let Some((_, queries)) = self.origins
                && let Some(unit) = self.consumer
                && let Some(units) = queries.resident_helpers.borrow_mut().as_mut()
            {
                units.entry(unit).or_default().cycles.insert(id);
            }
        }
    }

    pub(super) fn seed_direct_locks(&mut self, direct: &HashMap<FunctionId, DirectLockEffects>) {
        for (&id, causes) in direct {
            for cause in &causes.causes {
                // Each wait bit retains its first deterministic source witness.
                self.seed(id, cause.kind.effects(), lock_cause_witness(id, cause));
            }
        }
    }

    pub(super) fn set_transmit_masks(
        &mut self,
        graph: &CallGraph,
        callables: &HashSet<FunctionId>,
        helpers: &HashMap<FunctionId, crate::diagnostics::Span>,
    ) {
        for id in graph.ids().chain(callables).chain(helpers.keys()) {
            let mut mask = ANY_PANIC
                .union(LOCK_EFFECT_WAIT)
                .union(RuntimeEffects::MAY_ALLOCATE);
            if helpers.contains_key(id) {
                mask = mask.union(NO_PREEMPT);
            }
            self.problem = std::mem::take(&mut self.problem).transmit(*id, mask);
        }
        if let Some(previous) = self.origins.and_then(|(_, q)| q.fallback.as_ref())
            && let Some(unit) = self.consumer
            && let Some(accepted) = previous.completed.borrow().get(&unit)
        {
            for (_, sites) in graph.iter() {
                for &target in &sites.targets {
                    if accepted.plan.helpers.contains_key(&target) && !helpers.contains_key(&target)
                    {
                        self.problem = std::mem::take(&mut self.problem).transmit(
                            target,
                            ANY_PANIC
                                .union(LOCK_EFFECT_WAIT)
                                .union(RuntimeEffects::MAY_ALLOCATE)
                                .union(NO_PREEMPT),
                        );
                    }
                }
            }
        }
    }

    pub(super) fn incremental(&self) -> bool {
        self.origins.is_some() && self.consumer.is_some()
    }

    /// Connects each canonical copy to its source callable.
    pub(super) fn connect_copies<'g>(&mut self, graph: &'g CallGraph) -> ColdGraphs<'g> {
        let mut graphs = ColdGraphs {
            lock_graph: std::borrow::Cow::Borrowed(graph),
            io_graph: std::borrow::Cow::Borrowed(graph),
            io_callers: HashMap::new(),
        };
        let Some(index) = self.index else {
            return graphs;
        };
        let incremental = self.incremental();
        for (id, source) in std::mem::take(&mut self.copies) {
            if index.owner(source).map(|(unit, _)| unit) == self.consumer {
                self.edge_visits += 1;
                graphs.lock_graph.to_mut().merge(
                    id,
                    target_sites(std::iter::once(source_callable(index, source)).collect()),
                );
            }
            let source = source_callable(index, source);
            if incremental {
                graphs
                    .io_graph
                    .to_mut()
                    .merge(id, target_sites(std::iter::once(source).collect()));
            } else {
                graphs.io_callers.entry(source).or_default().push(id);
            }
            self.edge_visits += 1;
        }
        graphs
    }

    /// Classifies every call target outside this unit's bodies once.
    pub(super) fn classify_external_targets(
        &mut self,
        graph: &CallGraph,
        callables: &HashSet<FunctionId>,
        imports: &HashMap<String, String>,
        external: &impl Fn(&FunctionId) -> RuntimeEffects,
        io_callers: &mut HashMap<FunctionId, Vec<FunctionId>>,
    ) {
        let incremental = self.incremental();
        let resolved = self
            .origins
            .zip(self.consumer)
            .map(|((_, queries), unit)| (queries, unit));
        let mut classified = HashSet::new();
        for (&caller, sites) in graph.iter() {
            if sites.has_unknown {
                self.may_io.insert(caller);
            }
            for target in &sites.targets {
                self.edge_visits += 1;
                if !incremental {
                    io_callers.entry(*target).or_default().push(caller);
                }
                if self.own.contains(target) || !classified.insert(*target) {
                    continue;
                }
                if complete_dispatch_target(graph, callables, target) {
                    self.body(*target);
                    continue;
                }
                if let Some((queries, unit)) = resolved
                    && let Some(origin) = queries.external_target(unit, target, imports)
                {
                    self.plan
                        .external
                        .entry(origin)
                        .or_default()
                        .insert(*target);
                    // Qualified enum constructors can resolve to this unit.
                    // Their conservative external facts do not make the unit
                    // inventory depend on itself.
                    if origin.0 != unit {
                        self.plan.providers.insert(origin.0);
                    }
                }
                // Every unproved external call is conservatively IO-capable.
                // Known runtime/stat/math intrinsics are the only pure leaves;
                // filesystem, networking, printing and foreign calls fail closed.
                let external_io = match resolved {
                    Some((queries, unit)) => {
                        queries.external_capabilities(unit, target, imports).may_io
                    }
                    None => intrinsic_may_io(target),
                };
                if external_io {
                    self.may_io.insert(*target);
                }
                if let Some((queries, unit)) = resolved
                    && let Some((declaring, id)) =
                        queries.external_lock_callable(unit, target, imports)
                {
                    let evidence = queries.effect_evidence(declaring, id);
                    let waiting = evidence.as_ref().map_or(LOCK_EFFECT_WAIT, |summary| {
                        summary.effects().intersection(LOCK_EFFECT_WAIT)
                    });
                    let witness = evidence
                        .as_ref()
                        .and_then(|summary| summary.witness(LOCK_EFFECT_WAIT))
                        .cloned();
                    self.seed(*target, waiting, witness);
                    if declaring == unit
                        && queries.fallback.is_some()
                        && let Some(summary) = evidence.as_ref()
                    {
                        for bit in [NO_PREEMPT, RuntimeEffects::MAY_ALLOCATE] {
                            self.seed(
                                *target,
                                summary.effects().intersection(bit),
                                summary.witness(bit).cloned(),
                            );
                        }
                    }
                }
                self.seed(
                    *target,
                    external(target).intersection(ANY_PANIC),
                    Some(EffectWitness::External(*target)),
                );
            }
        }
    }

    /// The IO lattice has one bit: each vertex enters the queue once and each
    /// existing call edge is visited once, including mutually recursive bodies.
    pub(super) fn propagate_io(
        &mut self,
        io_graph: &CallGraph,
        io_callers: &HashMap<FunctionId, Vec<FunctionId>>,
    ) {
        if let (Some((_, queries)), Some(unit)) = (self.origins, self.consumer) {
            // The IO lattice uses a private carrier bit; it is never exposed as an
            // ABI capability. Reuse the same masked fixed-point implementation.
            let io_bit = RuntimeEffects::MAY_ALLOCATE;
            let mut io_problem = EffectProblem::<u8>::new()
                .external_callee(RuntimeEffects::NONE)
                .unknown_callee(RuntimeEffects::NONE)
                .missing_body(RuntimeEffects::NONE)
                .default_transmit(io_bit);
            for &id in &self.own {
                io_problem = io_problem.body(id);
            }
            for &id in &self.may_io {
                io_problem = io_problem.seed(id, io_bit, None);
            }
            if let Some(previous) = &queries.fallback {
                for (_, sites) in io_graph.iter() {
                    for &target in &sites.targets {
                        if previous
                            .completed
                            .borrow()
                            .get(&unit)
                            .is_some_and(|accepted| accepted.preemption_bodies.contains(&target))
                        {
                            io_problem = io_problem.seed(target, RuntimeEffects::NONE, None);
                        }
                    }
                }
            }
            let mut previous = queries.io_solutions.borrow_mut();
            crate::query_stats::add(crate::query_stats::Counter::EffectIoSolve, 1);
            let solution =
                io_problem.solve_incremental(io_graph, previous.get(&unit).map(Arc::as_ref));
            queries
                .compared
                .set(queries.compared.get() + solution.compared);
            queries
                .recomputed
                .set(queries.recomputed.get() + solution.recomputed);
            self.may_io = solution
                .facts
                .iter()
                .filter(|(_, fact)| fact.intersects(io_bit))
                .map(|(&id, _)| id)
                .collect();
            previous.insert(unit, Arc::new(solution));
        } else {
            let mut pending_io: VecDeque<_> = self.may_io.iter().copied().collect();
            while let Some(callee) = pending_io.pop_front() {
                for &caller in io_callers.get(&callee).into_iter().flatten() {
                    self.edge_visits += 1;
                    if self.may_io.insert(caller) {
                        pending_io.push_back(caller);
                    }
                }
            }
        }
    }

    /// Solves the helper/lock/panic fixpoint, retaining it for later deltas.
    pub(super) fn solve_facts(
        &mut self,
        lock_graph: &CallGraph,
        helpers: &HashMap<FunctionId, crate::diagnostics::Span>,
    ) -> EffectFacts<EffectWitness> {
        let problem = std::mem::take(&mut self.problem);
        match (self.origins, self.consumer) {
            (Some((_, queries)), Some(unit)) => {
                let mut solutions = queries.solutions.borrow_mut();
                let mut solution = problem.solve_incremental_by(
                    lock_graph,
                    solutions.get(&unit).map(Arc::as_ref),
                    same_seed,
                );
                delta::suppress_stackless_helper_seeds(&mut solution, helpers.keys().copied());
                queries
                    .compared
                    .set(queries.compared.get() + solution.compared);
                queries
                    .recomputed
                    .set(queries.recomputed.get() + solution.recomputed);
                let facts = solution.published();
                solutions.insert(unit, Arc::new(solution));
                facts
            }
            _ => {
                // A unit without bodies (for example only value constructors) has
                // no retained fixpoint; drop an earlier one so it cannot override
                // these facts when the unit completes.
                if let Some((_, queries)) = self.origins
                    && let Some(unit) = queries.active_unit.get()
                {
                    queries.solutions.borrow_mut().remove(&unit);
                    queries.io_solutions.borrow_mut().remove(&unit);
                }
                let mut solution = problem.solve_incremental(lock_graph, None);
                delta::suppress_stackless_helper_seeds(&mut solution, helpers.keys().copied());
                solution.published()
            }
        }
    }

    pub(super) fn finish(
        mut self,
        facts: EffectFacts<EffectWitness>,
        helpers: HashMap<FunctionId, crate::diagnostics::Span>,
        callables: &HashSet<FunctionId>,
    ) -> UnitEffects {
        for &(_, provider, source) in &self.preemption_copies {
            self.plan
                .copy_sources
                .entry(provider)
                .or_default()
                .insert(source);
        }
        if !helpers.is_empty() {
            self.plan.helpers = helpers.iter().map(|(&id, &span)| (id, span)).collect();
        }
        if !self.loop_spans.is_empty() {
            self.plan.loops = self.loop_spans.into_iter().collect();
        }
        let helpers: super::super::HelperSummary = helpers
            .into_iter()
            .filter_map(|(id, span)| match facts.get(&id)?.witness(NO_PREEMPT)? {
                EffectWitness::Helper { reason, .. } => Some((
                    id,
                    NonpreemptibleHelper {
                        span,
                        reason: *reason,
                    },
                )),
                _ => None,
            })
            .collect();
        // Each empty persistent collection owns a fixed-capacity node. Share
        // these roots across small units until the first copy-on-write update.
        thread_local! {
            static NO_HELPERS: Arc<super::super::HelperSummary> = Arc::default();
            static NO_BODIES: im::HashSet<BodyId> = im::HashSet::new();
            static NO_FUNCTIONS: im::HashSet<FunctionId> = im::HashSet::new();
            static NO_COPIES: im::OrdSet<(FunctionId, UnitId, FunctionId)> = im::OrdSet::new();
        }
        let functions = |set: HashSet<_>| {
            if set.is_empty() {
                NO_FUNCTIONS.with(Clone::clone)
            } else {
                set.into_iter().collect()
            }
        };
        UnitEffects {
            facts,
            helpers: if helpers.is_empty() {
                NO_HELPERS.with(Clone::clone)
            } else {
                Arc::new(helpers)
            },
            loop_bodies: if self.loop_bodies.is_empty() {
                NO_BODIES.with(Clone::clone)
            } else {
                self.loop_bodies.into_iter().collect()
            },
            callables: callables.iter().copied().collect(),
            may_io: functions(self.may_io),
            preemption_bodies: self.own.into_iter().collect(),
            preemption_loops: functions(self.preemption_loops),
            preemption_copies: if self.preemption_copies.is_empty() {
                NO_COPIES.with(Clone::clone)
            } else {
                self.preemption_copies.into_iter().collect()
            },
            plan: self.plan,
        }
    }
}
