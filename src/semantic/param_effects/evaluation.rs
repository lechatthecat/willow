use super::*;

impl<'a> Evaluator<'a> {
    pub(super) fn for_revision(
        bodies: &'a [Body],
        mut foreign: HashMap<FunctionId, Arc<ForeignSummary>>,
        indirect: &'a HashSet<Span>,
        previous: Option<&EvaluationCache>,
    ) -> (Self, bool) {
        let index: HashMap<_, _> = bodies.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
        // A body of this unit is evaluated, never its previous revision's summary.
        foreign.retain(|t, _| !index.contains_key(t));
        let previous_index: HashMap<_, _> = previous
            .into_iter()
            .flat_map(|p| p.bodies.iter().enumerate().map(|(i, body)| (body.id, i)))
            .collect();
        let changed: BTreeSet<_> = previous
            .into_iter()
            .flat_map(|p| {
                bodies
                    .iter()
                    .filter(|body| {
                        previous_index.get(&body.id).is_none_or(|&i| {
                            !p.bodies[i].same_evaluation(body, &p.indirect, indirect)
                        })
                    })
                    .map(|body| body.id)
            })
            .collect();
        let retired: BTreeMap<_, _> = previous
            .into_iter()
            .flat_map(|p| {
                p.bodies
                    .iter()
                    .enumerate()
                    .filter(|(_, body)| !index.contains_key(&body.id))
                    .map(|(i, body)| (body.id, Some(p.summaries[i].clone())))
            })
            .collect();
        let reused = previous.is_some();
        let edited = !changed.is_empty()
            || !retired.is_empty()
            || previous.is_some_and(|p| p.foreign != foreign);
        let stages = if let Some(previous) = previous {
            let mut stages = previous.stages.clone();
            stages.update_body_inventory(bodies.iter().map(|body| body.id));
            if previous.foreign != foreign {
                let old = previous
                    .foreign
                    .values()
                    .flat_map(|summary| summary.symbolic.keys().copied())
                    .collect();
                let records = foreign
                    .values()
                    .flat_map(|summary| {
                        summary
                            .symbolic
                            .iter()
                            .map(|(&id, summary)| (id, summary.clone()))
                    })
                    .collect();
                stages.replace_import(&old, records);
                for owner in previous.foreign.keys().chain(foreign.keys()) {
                    if previous.foreign.get(owner) != foreign.get(owner) {
                        stages.invalidate_owner(*owner);
                    }
                }
            }
            stages
        } else {
            let mut stages = owner_stages::summaries::Store::default();
            stages.import_shared(foreign.values().map(|summary| summary.symbolic.as_ref()));
            stages
        };
        let mut eval = Evaluator {
            summaries: previous.map_or_else(
                || {
                    (0..bodies.len())
                        .map(|_| Arc::new(Summary::default()))
                        .collect()
                },
                |p| {
                    bodies
                        .iter()
                        .map(|body| {
                            previous_index
                                .get(&body.id)
                                .map_or_else(Arc::default, |&i| p.summaries[i].clone())
                        })
                        .collect()
                },
            ),
            bodies,
            index,
            foreign,
            indirect,
            work: 0,
            reads: std::cell::RefCell::new(
                previous.map_or_else(BodyReads::default, |p| p.reads.clone()),
            ),
            stages: std::cell::RefCell::new(stages),
            capture_indexes: std::cell::RefCell::new(
                previous.map_or_else(im::OrdMap::new, |p| p.captures.clone()),
            ),
        };
        if !reused {
            eval.solve();
        } else if edited {
            eval.solve_edits(changed, retired);
        }
        (eval, !reused || edited)
    }
}

impl Evaluator<'_> {
    pub(super) fn prune_capture_indexes(&mut self) {
        let mut indexes = self.capture_indexes.borrow_mut();
        let owners: Vec<_> = indexes.keys().copied().collect();
        for owner in owners {
            let live = &self.summaries[self.index[&owner]].free;
            let index = indexes.get_mut(&owner).expect("capture owner");
            self.work += index.slots.len();
            if index.slots.keys().any(|hole| !live.contains(hole)) {
                Arc::make_mut(index).retain(live);
            }
            if index.slots.is_empty() {
                indexes.remove(&owner);
            }
        }
    }

    pub(super) fn capture_slot(&self, owner: FunctionId, hole: Hole) -> u32 {
        let mut indexes = self.capture_indexes.borrow_mut();
        if let Some(slot) = indexes.get(&owner).and_then(|index| index.slots.get(&hole)) {
            return *slot;
        }
        Arc::make_mut(indexes.entry(owner).or_default()).slot(hole)
    }

    pub(super) fn lexical(pass: &Pass<'_>, owner: FunctionId) -> bool {
        pass.body.scope.contains(&owner)
    }

    pub(super) fn value(&self, pass: &mut Pass<'_>, op: &Operand, rets: &[Values]) -> Values {
        let mut out = Values::default();
        visit_operand_leaves(op, |leaf, cap| {
            out.join(&self.value_leaf(pass, leaf, rets), cap);
        });
        out
    }

    pub(super) fn value_leaf(&self, pass: &mut Pass<'_>, op: &Operand, rets: &[Values]) -> Values {
        match op {
            Operand::Known(f) => {
                // A closure made here captures the enclosing parameters it
                // needs, so later calls bind them to this body's values.
                let mut env = im::OrdMap::new();
                if let Some(&i) = self.index.get(f) {
                    pass.deps.insert(i);
                    for &h in &self.summaries[i].free {
                        let atom = if Self::lexical(pass, h.0) {
                            Atom::Hole(h)
                        } else {
                            Atom::Close(h)
                        };
                        env.insert(h, Values::single(atom, Cert::Proven));
                    }
                }
                Values::single(Atom::Fn(*f, Arc::new(env)), Cert::Proven)
            }
            Operand::Hole(h) if Self::lexical(pass, h.0) => {
                Values::single(Atom::Hole(*h), Cert::Proven)
            }
            Operand::Hole(h) => Values::single(Atom::Close(*h), Cert::Proven),
            Operand::Ret(owner, i) if *owner == pass.body.id && *i < rets.len() => rets[*i].clone(),
            Operand::Ret(owner, site) => {
                if let Some(&i) = self.index.get(owner) {
                    pass.deps.insert(i);
                    self.summaries[i]
                        .site_rets
                        .get(*site)
                        .cloned()
                        .unwrap_or_default()
                } else {
                    Values::unknown()
                }
            }
            Operand::Data => Values::default(),
            Operand::Unknown | Operand::Fields(_) | Operand::Elements(_) => Values::unknown(),
            Operand::Union(_) => unreachable!("union traversal yields leaves"),
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one invocation carries its site, certainty and argument context"
    )]
    pub(super) fn invoke(
        &self,
        pass: &mut Pass<'_>,
        fx: &mut Effects,
        values: &Values,
        args: Option<&[Values]>,
        cert: Cert,
        span: Span,
        spawned: bool,
    ) {
        for (atom, c) in values.atoms.values() {
            let c = *c;
            let c = c.min(cert);
            match atom {
                Atom::Fn(target, env) => {
                    self.call(pass, fx, *target, env, args, c, span, spawned);
                }
                Atom::Stage(_) | Atom::Closed(_) => {
                    let arguments: Vec<_> = args
                        .unwrap_or_default()
                        .iter()
                        .map(|arg| self.stage_values(pass, arg))
                        .collect();
                    let callee = self.stage_values(pass, &Values::single(atom.clone(), c));
                    let answer =
                        self.stages
                            .borrow_mut()
                            .invoke_by(pass.body.id, &callee, &arguments);
                    if answer.bits.may() != 0 {
                        fx.unknown(span, answer.bits.may());
                    }
                    for (target, mask) in answer.calls {
                        if mask.unknown != 0 {
                            fx.unknown(span, mask.unknown);
                        }
                        if mask.proven | mask.bound != 0 {
                            let active = fx.active_mask;
                            fx.active_mask = intersect_mask(active, mask.proven | mask.bound);
                            fx.edge(target, c.min(Self::stage_cert(mask)), span, spawned, false);
                            fx.active_mask = active;
                        }
                    }
                    for (hole, mask) in answer.holes {
                        if mask.unknown != 0 {
                            fx.unknown(span, mask.unknown);
                        }
                        if mask.proven | mask.bound == 0 {
                            continue;
                        }
                        let active = fx.active_mask;
                        fx.active_mask = intersect_mask(active, mask.proven | mask.bound);
                        if let owner_stages::Hole::External(owner, argument) = hole {
                            let hole = (owner, argument);
                            if Self::lexical(pass, owner) {
                                fx.hole(hole, c.min(Self::stage_cert(mask)), span);
                            } else {
                                fx.close(hole, span);
                            }
                        } else {
                            fx.unknown(span, Judged::BITS);
                        }
                        fx.active_mask = active;
                    }
                }
                Atom::Hole(h) => {
                    fx.hole(*h, c, span);
                    self.forward(pass, fx, args, span, spawned);
                }
                Atom::Close(h) => {
                    fx.close(*h, span);
                    self.forward(pass, fx, args, span, spawned);
                }
            }
        }
    }

    /// Arguments handed to an unknown callee may be invoked by it.
    pub(super) fn forward(
        &self,
        pass: &mut Pass<'_>,
        fx: &mut Effects,
        args: Option<&[Values]>,
        span: Span,
        spawned: bool,
    ) {
        for arg in args.unwrap_or_default() {
            self.invoke(pass, fx, arg, None, Cert::Bound, span, spawned);
            for atom in arg.atoms.values().map(|(atom, _)| atom) {
                if let Atom::Fn(target, _) = atom
                    && let Some(&i) = self.index.get(target)
                {
                    for &h in self.summaries[i].calls.keys() {
                        if h.0 == *target {
                            fx.close(h, span);
                        }
                    }
                }
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one invocation carries its site, certainty and argument context"
    )]
    pub(super) fn call(
        &self,
        pass: &mut Pass<'_>,
        fx: &mut Effects,
        target: FunctionId,
        env: &Env,
        args: Option<&[Values]>,
        cert: Cert,
        span: Span,
        spawned: bool,
    ) {
        fx.edge(
            target,
            cert,
            span,
            spawned,
            fx.projection_virtual && fx.callback_via.is_none(),
        );
        // A callee of another unit invokes its own parameters; a closure it
        // returned invokes parameters of that returning call.
        let local = self.index.get(&target).copied();
        if let Some(i) = local {
            pass.deps.insert(i);
        } else {
            self.stages.borrow_mut().observe_owner(pass.body.id, target);
            if !self.foreign.contains_key(&target) {
                return;
            }
        }
        let holes = self.stage_call_holes(pass, target);
        for (h, hc, mask) in holes {
            let active = fx.active_mask;
            fx.active_mask = intersect_mask(active, mask);
            let c = cert.min(hc);
            let bound = if h.0 == target {
                args.and_then(|a| a.get(h.1 as usize))
            } else {
                env.get(&h)
            };
            match bound {
                Some(v) => {
                    let previous = fx.callback_via.replace(target);
                    self.invoke(pass, fx, v, None, c, span, spawned);
                    fx.callback_via = previous;
                    if v.unknown {
                        fx.close(h, span);
                    }
                }
                None if h.0 != target && Self::lexical(pass, h.0) => fx.hole(h, c, span),
                None => {
                    fx.close(h, span);
                }
            }
            fx.active_mask = active;
        }
    }

    /// Read the callable's shared owner table. The argument/environment
    /// substitution below remains common to local and imported invocations.
    pub(super) fn stage_call_holes(
        &self,
        pass: &mut Pass<'_>,
        owner: FunctionId,
    ) -> Vec<(Hole, Cert, u16)> {
        use owner_stages::{Hole as StageHole, Key, Read, Renaming};
        let table_owner = self
            .foreign
            .get(&owner)
            .and_then(|summary| summary.symbolic_owner)
            .unwrap_or(owner);
        let read = Read {
            table: Key {
                owner: table_owner,
                level: 0,
                residual: false,
            },
            assignment: BTreeMap::new(),
            frame: None,
            rename: Renaming::default(),
            cap: Certainty::Proven,
        };
        let answer = self.stages.borrow_mut().read_by(pass.body.id, &read);
        answer
            .holes
            .into_iter()
            .map(|(hole, mask)| {
                let hole = match hole {
                    StageHole::Param(argument) => (owner, argument),
                    StageHole::Capture(index) => {
                        let indexes = self.capture_indexes.borrow();
                        indexes.get(&owner).expect("local capture owner").holes[&index]
                    }
                    StageHole::Slot { .. } | StageHole::External(..) => {
                        unreachable!("call stage has only owner coordinates")
                    }
                };
                (
                    hole,
                    if mask.proven != 0 {
                        Cert::Proven
                    } else {
                        Cert::Bound
                    },
                    mask.proven | mask.bound,
                )
            })
            .collect()
    }

    pub(super) fn install_call_stage(&self, index: usize) {
        use owner_stages::Hole as StageHole;
        let owner = self.bodies[index].id;
        let summary = &self.summaries[index];
        let call = summary.public_call(&self.bodies[index], |hole| {
            if hole.0 == owner {
                StageHole::Param(hole.1)
            } else {
                StageHole::Capture(self.capture_slot(owner, hole))
            }
        });
        self.stages.borrow_mut().update_call(owner, call);
    }

    pub(super) fn stage_cert(mask: Judged) -> Cert {
        if mask.proven != 0 {
            Cert::Proven
        } else {
            Cert::Bound
        }
    }

    /// Convert a callable to a shared root. Captures are closed once; no
    /// returned closure or future invocation is expanded here.
    pub(super) fn stage_values(
        &self,
        pass: &mut Pass<'_>,
        values: &Values,
    ) -> owner_stages::summaries::Returns {
        use owner_stages::summaries::Returns;
        use owner_stages::values::Value;
        use owner_stages::{Expr, Hole as StageHole};
        let mut result = Returns {
            unknown: values.unknown,
            ..Returns::default()
        };
        for (atom, cert) in values.atoms.values() {
            result.bound |= *cert == Cert::Bound;
            match atom {
                Atom::Stage(value) => {
                    result.insert(value.clone());
                }
                Atom::Closed(expr) => {
                    result.closed.get_or_insert_with(Expr::default).join(expr);
                }
                Atom::Hole((owner, argument)) => {
                    result
                        .parameters
                        .insert(StageHole::External(*owner, *argument));
                }
                Atom::Close(_) => result.unknown = true,
                Atom::Fn(target, env) => {
                    let owner = self
                        .foreign
                        .get(target)
                        .and_then(|s| s.symbolic_owner)
                        .unwrap_or(*target);
                    let mut captures = im::OrdMap::new();
                    if !self.index.contains_key(target) {
                        self.stages
                            .borrow_mut()
                            .observe_owner(pass.body.id, *target);
                    }
                    if let Some(&index) = self.index.get(target) {
                        pass.deps.insert(index);
                        for hole in &self.summaries[index].free {
                            let expr = if let Some(value) = env.get(hole) {
                                let value = self.stage_values(pass, value);
                                self.stages.borrow_mut().close_by(pass.body.id, &value)
                            } else {
                                Expr::parameter(StageHole::External(hole.0, hole.1))
                            };
                            captures.insert(
                                StageHole::Capture(self.capture_slot(*target, *hole)),
                                expr,
                            );
                        }
                    }
                    result.insert(Value::Head {
                        owner,
                        captures,
                        bound: *cert == Cert::Bound,
                    });
                }
            }
        }
        result
    }

    pub(super) fn stage_result(
        &self,
        pass: &mut Pass<'_>,
        callee: &Values,
        args: &[Values],
    ) -> Values {
        let callee = self.stage_values(pass, callee);
        let args: Vec<_> = args
            .iter()
            .map(|value| self.stage_values(pass, value))
            .collect();
        let returned = self
            .stages
            .borrow_mut()
            .result_union_by(pass.body.id, &callee, &args);
        let cert = if returned.bound {
            Cert::Bound
        } else {
            Cert::Proven
        };
        let mut result = Values {
            unknown: returned.unknown,
            ..Values::default()
        };
        for value in returned.values.into_values() {
            result.add(Atom::Stage(value), cert);
        }
        for hole in returned.parameters {
            if let owner_stages::Hole::External(owner, argument) = hole {
                result.add(Atom::Hole((owner, argument)), cert);
            } else {
                result.unknown = true;
            }
        }
        if let Some(closed) = returned.closed {
            result.add(Atom::Closed(closed), cert);
        }
        result
    }

    /// The function values a call can return, with the callee's parameters
    /// replaced by this call's arguments.
    pub(super) fn result(&self, pass: &mut Pass<'_>, callee: &Values, args: &[Values]) -> Values {
        self.stage_result(pass, callee, args)
    }

    /// Evaluate one site, returning its result and whether every function
    /// value it invokes is known.
    pub(super) fn site(
        &self,
        pass: &mut Pass<'_>,
        fx: &mut Effects,
        site: &Site,
        rets: &[Values],
        covered: &mut Vec<Span>,
    ) -> Values {
        let args: Vec<Values> = site
            .args
            .iter()
            .map(|op| self.value(pass, op, rets))
            .collect();
        let mut callbacks = true;
        let active = fx.active_mask;
        if site.interaction_bound {
            fx.active_mask = intersect_mask(active, HAZARD_MASK);
        }
        fx.projection_virtual = site.projection_virtual;
        let result = match &site.callee {
            Callee::Value(op) => {
                let v = self.value(pass, op, rets);
                // Arguments of a call through a function value are handed to
                // that value: `invoke` substitutes them into a known callee
                // and forwards them as a bound to a hole. Only an unknown
                // value leaves them to the value-flow fallback.
                callbacks = false;
                if !v.unknown {
                    for span in &site.arg_spans {
                        if self.indirect.contains(span) {
                            covered.push(*span);
                        }
                    }
                }
                self.invoke(
                    pass,
                    fx,
                    &v,
                    Some(&args),
                    Cert::Proven,
                    site.span,
                    site.spawned,
                );
                if !v.unknown {
                    covered.push(site.span);
                }
                self.result(pass, &v, &args)
            }
            Callee::Target(t) => {
                // A callee of another unit with a parameterized summary
                // receives its arguments here, as a local callee does.
                if self.foreign.contains_key(t) {
                    callbacks = false;
                    for span in &site.arg_spans {
                        if self.indirect.contains(span) {
                            covered.push(*span);
                        }
                    }
                }
                let v = Values::single(Atom::Fn(*t, Env::default()), Cert::Proven);
                self.invoke(
                    pass,
                    fx,
                    &v,
                    Some(&args),
                    Cert::Proven,
                    site.span,
                    site.spawned,
                );
                self.result(pass, &v, &args)
            }
            Callee::Dispatch { targets, .. } => {
                // The dispatch can select every one of these bodies.
                let mut v = Values::default();
                for &t in targets {
                    v.add(Atom::Fn(t, Env::default()), Cert::Proven);
                }
                self.invoke(
                    pass,
                    fx,
                    &v,
                    Some(&args),
                    Cert::Proven,
                    site.span,
                    site.spawned,
                );
                let mut result = self.result(pass, &v, &args);
                // Which body answered is unknown, so a function value they
                // return is not narrowed to one.
                if targets.len() >= 2 {
                    result.cap(Cert::Bound);
                }
                result
            }
            Callee::Opaque { .. } => Values::unknown(),
        };
        fx.projection_virtual = false;
        fx.active_mask = active;
        // Callbacks handed to a callee without a Willow body run at its call.
        for (arg, span) in args.iter().zip(&site.arg_spans) {
            if callbacks && self.indirect.contains(span) {
                self.invoke(pass, fx, arg, None, Cert::Proven, *span, site.spawned);
                if !arg.unknown {
                    covered.push(*span);
                }
            }
        }
        result
    }

    pub(super) fn body(
        &self,
        i: usize,
        mut detail: Option<&mut BodyResult>,
        locks: &HashSet<Span>,
    ) -> (Summary, HashSet<usize>) {
        let body = &self.bodies[i];
        let previous_reads = self.stages.borrow_mut().begin_reader(body.id);
        let mut pass = Pass {
            body,
            deps: HashSet::new(),
        };
        let mut fx = Effects::default();
        let mut rets = Vec::with_capacity(body.sites.len());
        let mut covered = Vec::new();
        for site in &body.sites {
            let result = if detail.is_some() && locks.contains(&site.span) {
                let mut local = Effects::default();
                let mut local_covered = Vec::new();
                let result = self.site(&mut pass, &mut local, site, &rets, &mut local_covered);
                if let Some(detail) = detail.as_deref_mut()
                    && local_covered.contains(&site.span)
                        | matches!(site.callee, Callee::Target(_) | Callee::Dispatch { .. })
                {
                    detail.locks.insert(site.span, local.clone());
                }
                covered.extend(local_covered);
                fx.merge(local);
                result
            } else {
                self.site(&mut pass, &mut fx, site, &rets, &mut covered)
            };
            rets.push(result);
        }
        let mut summary = Summary {
            site_rets: Vec::new(),
            calls: std::mem::take(&mut fx.holes),
            call_masks: std::mem::take(&mut fx.hole_masks),
            rets: Values::default(),
            free: BTreeSet::new(),
        };
        let cap = if body.returns.len() >= 2 {
            Cert::Bound
        } else {
            Cert::Proven
        };
        for op in &body.returns {
            let v = self.value(&mut pass, op, &rets);
            summary.rets.join(&v, cap);
        }
        // Missing site slots already read as bottom. Canonicalize trailing
        // bottom slots so adding an unused scalar call does not change the
        // summary observed by every caller.
        while rets.last().is_some_and(|value| value == &Values::default()) {
            rets.pop();
        }
        summary.site_rets = rets;
        summary.rets.cap(cap);
        let own = body.id;
        summary.free = summary
            .calls
            .keys()
            .copied()
            .filter(|h| h.0 != own)
            .collect();
        summary.rets.free_holes(own, &mut summary.free);
        if let Some(detail) = detail {
            detail.locations = fx.locations;
            detail.unknown = fx.unknown;
            detail.unknown_mask = fx.unknown_mask;
            detail.close_masks = fx.close_masks;
            detail.edges = fx.edges;
            detail.closes = fx.closes;
            detail.covered = covered;
            for site in &body.sites {
                match &site.callee {
                    Callee::Target(t) => {
                        detail.targets.insert(*t);
                    }
                    Callee::Dispatch { superseded, .. } => {
                        detail.resolved.extend(superseded.iter().copied());
                    }
                    Callee::Opaque {
                        method: Some(method),
                    } => {
                        detail.poly.insert(method.clone());
                    }
                    _ => {}
                }
            }
        }
        self.stages
            .borrow_mut()
            .finish_reader(body.id, previous_reads);
        self.stages
            .borrow_mut()
            .replace_body_dependencies(body.id, pass.deps.iter().map(|&i| self.bodies[i].id));
        self.reads.borrow_mut().replace(
            body.id,
            pass.deps.iter().map(|&i| self.bodies[i].id).collect(),
        );
        (summary, pass.deps)
    }

    pub(super) fn solve(&mut self) {
        let n = self.bodies.len();
        for i in 0..n {
            self.install_call_stage(i);
        }
        let mut queued = vec![true; n];
        let none = HashSet::new();
        // Discover reads at bottom, then visit dependencies before readers.
        // Source declaration order must not turn a forwarding chain into
        // repeated whole-chain propagation. Later reads still register below.
        let mut dependencies = Vec::with_capacity(n);
        for i in 0..n {
            self.work += self.bodies[i].sites.len() + 1;
            let (_, deps) = self.body(i, None, &none);
            let mut deps: Vec<_> = deps.into_iter().collect();
            deps.sort_unstable();
            dependencies.push(deps);
        }
        let body_ids: Vec<_> = self.bodies.iter().map(|body| body.id).collect();
        let order = self
            .stages
            .borrow_mut()
            .body_order(&body_ids, &dependencies);
        let mut queue: VecDeque<_> = order.into();
        while let Some(i) = queue.pop_front() {
            queued[i] = false;
            self.work += self.bodies[i].sites.len() + 1;
            let (summary, _) = self.body(i, None, &none);
            if Arc::make_mut(&mut self.summaries[i]).join(&summary) {
                publish_symbolic_stage(self, i);
                let reads = self.reads.borrow();
                for reader in reads.readers.get(&self.bodies[i].id).into_iter().flatten() {
                    let r = self.index[reader];
                    if !queued[r] {
                        queued[r] = true;
                        queue.push_back(r);
                    }
                }
            }
            // Table readers are independent of direct body-summary readers:
            // a nested stage can change while its owner's return shape does not.
            let invalidated = self.stages.borrow_mut().take_invalidated();
            for reader in invalidated {
                if let Some(&r) = self.index.get(&reader)
                    && !queued[r]
                {
                    queued[r] = true;
                    queue.push_back(r);
                }
            }
        }
    }
}

impl Evaluator<'_> {
    /// Parameters a callee invokes; an edge that does not instantiate them
    /// closes them over their buckets (another unit's are unknown here).
    pub(super) fn holes(&self, id: &FunctionId) -> Vec<Hole> {
        match self.index.get(id) {
            Some(&i) => self.summaries[i].calls.keys().copied().collect(),
            None => self
                .foreign
                .get(id)
                .map(|f| f.holes.iter().map(|&(j, _)| (*id, j)).collect())
                .unwrap_or_default(),
        }
    }
}
