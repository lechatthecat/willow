use super::*;

impl<'a> EffectWalk<'a> {
    pub(super) fn new(session: &'a QuerySession, root: usize) -> Self {
        let f = &session.snapshot.functions[root];
        Self {
            session,
            root: f,
            seen: std::collections::HashSet::from([root]),
            queue: std::collections::VecDeque::from([(root, None)]),
            foreign: Default::default(),
            unlocated_foreign: Default::default(),
            origins: HashMap::new(),
            call_sites: HashMap::new(),
            task_routes: HashMap::new(),
            tasks: Default::default(),
            unlocated_tasks: Default::default(),
            witness: vec![Traversal {
                function: f.id.clone(),
                via: None,
                reason: f.unknown_reason().map(str::to_owned),
                unresolved: f
                    .unresolved
                    .iter()
                    .map(|reason| reason.as_str().to_owned())
                    .collect(),
                runtime_effects: None,
            }],
            evidence: BTreeMap::new(),
            unknown_causes: Vec::new(),
            suspension_sites: Vec::new(),
            child_suspension_sites: Vec::new(),
            builtin_sites: Vec::new(),
            edge_visits: 0,
        }
    }

    pub(super) fn run(&mut self) {
        while let Some((j, via)) = self.next() {
            let origin = self.origins.get(&j).copied();
            self.record_unknown_cause(j, via);
            self.record_witness_facts(j, origin);
            self.enqueue_callees(j, via, origin);
        }
    }

    /// The witness line of `k` reached from `j`.
    pub(super) fn reached(&self, k: usize, j: usize) -> Traversal {
        let functions = &self.session.snapshot.functions;
        Traversal {
            function: functions[k].id.clone(),
            via: Some(functions[j].id.clone()),
            runtime_effects: Some(functions[k].runtime_effects),
            reason: functions[k].unknown_reason().map(str::to_owned),
            unresolved: functions[k]
                .unresolved
                .iter()
                .map(|reason| reason.as_str().to_owned())
                .collect(),
        }
    }

    /// Visit ordinary paths, including foreign function values, before tasks.
    /// A body reached in both tasks must keep its ordinary suspension evidence.
    pub(super) fn next(&mut self) -> Option<(usize, Option<usize>)> {
        let session = self.session;
        loop {
            if let Some(next) = self.queue.pop_front() {
                return Some(next);
            } else if let Some(ForeignEdge {
                target: k,
                via: j,
                origin,
                call,
            }) = self
                .foreign
                .pop_front()
                .or_else(|| self.unlocated_foreign.pop_front())
            {
                if !self.seen.insert(k) {
                    continue;
                }
                self.origins.insert(k, origin);
                if let Some(route) = self.task_routes.get(&j) {
                    let mut route = route.clone();
                    if session.snapshot.functions[j].synthetic {
                        route.target = Some(session.snapshot.functions[k].id.clone());
                    }
                    self.task_routes.insert(k, route);
                } else if let Some(mut route) = call {
                    route.target = Some(session.snapshot.functions[k].id.clone());
                    self.task_routes.insert(k, route);
                }
                self.witness.push(self.reached(k, j));
                return Some((k, Some(j)));
            } else if let Some((k, j, route)) = self.tasks.pop_front() {
                if !self.seen.insert(k) {
                    continue;
                }
                self.task_routes.insert(k, route);
                self.witness.push(self.reached(k, j));
                return Some((k, Some(j)));
            } else if let Some((k, j)) = self.unlocated_tasks.pop_front() {
                if !self.seen.insert(k) {
                    continue;
                }
                self.task_routes.insert(
                    k,
                    TaskRelationship {
                        kind: TaskKind::Spawn,
                        function: session.snapshot.functions[j].id.clone(),
                        target: Some(session.snapshot.functions[k].id.clone()),
                        location: None,
                        reason: Some(
                            "No source call site is available for this spawn graph edge.".into(),
                        ),
                    },
                );
                self.witness.push(self.reached(k, j));
                return Some((k, Some(j)));
            } else {
                return None;
            }
        }
    }

    pub(super) fn record_unknown_cause(&mut self, j: usize, via: Option<usize>) {
        let session = self.session;
        let cause = &session.snapshot.functions[j];
        if cause.unknown
            && (!cause.unresolved.is_empty() || (cause.synthetic && session.callees[j].is_empty()))
        {
            let mut call_sites = session
                .snapshot
                .semantic
                .unresolved_calls
                .get(&cause.id)
                .cloned()
                .unwrap_or_default();
            call_sites.extend(
                session
                    .snapshot
                    .semantic
                    .effect_calls
                    .get(&cause.id)
                    .into_iter()
                    .flatten()
                    .filter_map(|site| {
                        let callee = site.indirect.as_ref()?;
                        if session
                            .functions
                            .get(&site.target)
                            .is_some_and(|&target| !session.snapshot.functions[target].unknown)
                        {
                            return None;
                        }
                        Some(UnresolvedCall {
                            operation: callee.clone().into(),
                            location: site.location.clone(),
                            target: Some(site.target.clone()),
                            task_site: site.task_site.clone(),
                        })
                    }),
            );
            self.unknown_causes.push(UnknownCause {
                function: cause.id.clone(),
                name: cause.name.clone(),
                module: cause.module.clone(),
                locations: cause.locations.clone(),
                unresolved: cause
                    .unresolved
                    .iter()
                    .map(|reason| reason.as_str().to_owned())
                    .collect(),
                call_sites: (!call_sites.is_empty()).then_some(call_sites),
                caller_location: if cause.locations.is_empty() {
                    via.and_then(|v| session.snapshot.functions[v].locations.first())
                        .cloned()
                } else {
                    None
                },
                reason: cause.unknown_reason().map(str::to_owned),
            });
        }
    }

    /// Folds the operation witnesses of body `j` into the evidence of the
    /// root's runtime effects, citing the indirect call of `origin` for a
    /// foreign body.
    pub(super) fn record_witness_facts(&mut self, j: usize, origin: Option<usize>) {
        let session = self.session;
        let f = self.root;
        let Some(facts) = session
            .snapshot
            .semantic
            .witnesses
            .get(&session.snapshot.functions[j].id)
        else {
            return;
        };
        for fact in facts {
            let effect = fact.effect;
            if effect == 0 && fact.witness.kind == WitnessKind::BuiltinEffectPaths {
                let mut explained = ExplainedEffect::new(
                    0,
                    fact.witness.clone(),
                    session.snapshot.functions[j].id.clone(),
                );
                explained.paths = fact.paths.clone().map(|mut paths| {
                    paths.operation = fact.witness.operation().cloned();
                    paths.location = Some(fact.witness.location().cloned());
                    paths
                });
                self.builtin_sites.push(explained);
                continue;
            }
            let (witness, via_function) = match origin {
                None => (&fact.witness, j),
                Some(origin) => {
                    let site = self.call_sites.entry(origin).or_insert_with(|| {
                        session.snapshot.semantic.witnesses.get(&session.snapshot.functions[origin].id)?
                            .iter().find(|fact| fact.witness.operation() == Some(&CapabilityOperation::IndirectCall))
                            .map(|fact| {
                                let mut witness = fact.witness.clone();
                                witness.reason = Some("Bound from function values reaching this indirect call; their bodies belong to the code that supplies them.".into());
                                witness
                            })
                    });
                    match site {
                        Some(site) => (&*site, origin),
                        None => (&fact.witness, j),
                    }
                }
            };
            let suspension = effect == RuntimeEffects::MAY_SUSPEND.bits();
            let child_suspension =
                suspension && (witness.spawned == Some(true) || self.task_routes.contains_key(&j));
            if (f.runtime_effects & effect == 0 && !child_suspension)
                || witness.kind == WitnessKind::Unavailable
            {
                continue;
            }
            if !suspension
                && self.evidence.get(&effect).is_some_and(|entry| {
                    entry
                        .witness
                        .as_ref()
                        .is_none_or(|existing| !prefer_witness(effect, witness, existing))
                })
            {
                continue;
            }
            let mut explained = ExplainedEffect::new(
                effect,
                witness.clone(),
                session.snapshot.functions[via_function].id.clone(),
            );
            if let Some(route) = self.task_routes.get(&j) {
                explained.task_relationship = Some(route.clone());
            } else if witness.operation() == Some(&CapabilityOperation::Await)
                || witness.awaited_type.is_some()
                || witness.spawned == Some(true)
            {
                explained.task_relationship = Some(TaskRelationship {
                    kind: if witness.spawned == Some(true) {
                        TaskKind::Spawn
                    } else {
                        TaskKind::Await
                    },
                    function: session.snapshot.functions[via_function].id.clone(),
                    location: witness.location().cloned(),
                    target: None,
                    reason: None,
                });
            }
            if child_suspension {
                self.child_suspension_sites.push(explained);
            } else if suspension {
                self.suspension_sites.push(explained);
            } else {
                self.evidence.insert(effect, explained);
            }
        }
    }

    /// Whether body `k` lies inside one of the root's source ranges.
    pub(super) fn nested(&self, k: usize) -> bool {
        self.session.snapshot.functions[k]
            .locations
            .iter()
            .any(|inner| {
                self.root.locations.iter().any(|outer| {
                    inner.path == outer.path && outer.start <= inner.start && inner.end <= outer.end
                })
            })
    }

    /// Queues each unseen callee of `j` by its task and provenance class.
    pub(super) fn enqueue_callees(&mut self, j: usize, via: Option<usize>, origin: Option<usize>) {
        let session = self.session;
        let cause = &session.snapshot.functions[j];
        let sites: HashMap<_, _> = session
            .snapshot
            .semantic
            .effect_calls
            .get(&cause.id)
            .into_iter()
            .flatten()
            .filter(|site| site.task_site.is_some())
            .map(|site| (site.target.as_str(), site))
            .collect();
        let bucket = matches!(
            cause.synthetic_kind,
            crate::qualified_name::SyntheticKind::Indirect { .. }
        );
        for &k in &session.callees[j] {
            self.edge_visits += 1;
            let origin = origin.or(via.filter(|_| bucket && !self.nested(k)));
            if self.seen.contains(&k) {
                continue;
            }
            let target = &session.snapshot.functions[k];
            let spawned = session.spawn_only_edges.contains(&(j, k));
            let call = if spawned {
                sites.get(target.id.as_str()).map(|site| TaskRelationship {
                    kind: TaskKind::Spawn,
                    function: cause.id.clone(),
                    target: Some(target.id.clone()),
                    location: Some(site.task_site.as_ref().unwrap_or(&site.location).clone()),
                    reason: None,
                })
            } else {
                None
            };
            if let Some(origin) = origin {
                let pending = ForeignEdge {
                    target: k,
                    via: j,
                    origin,
                    call,
                };
                if spawned && pending.call.is_none() && !self.task_routes.contains_key(&j) {
                    self.unlocated_foreign.push_back(pending);
                } else {
                    self.foreign.push_back(pending);
                }
            } else {
                if spawned {
                    if let Some(mut route) = self.task_routes.get(&j).cloned().or(call) {
                        if !self.task_routes.contains_key(&j) {
                            route.target = Some(target.id.clone());
                        }
                        self.tasks.push_back((k, j, route));
                    } else {
                        self.unlocated_tasks.push_back((k, j));
                    }
                    continue;
                }
                self.seen.insert(k);
                if let Some(route) = self.task_routes.get(&j) {
                    let mut route = route.clone();
                    if cause.synthetic {
                        route.target = Some(target.id.clone());
                    }
                    self.task_routes.insert(k, route);
                }
                self.queue.push_back((k, Some(j)));
                self.witness.push(self.reached(k, j));
            }
        }
    }

    /// Adds a missing-witness entry for each root effect without evidence and
    /// reports whether any evidence is incomplete. The effect states exclude
    /// the `absent` bits, which need no evidence.
    pub(super) fn complete_missing_witnesses(&mut self, absent: u16) -> bool {
        let f = self.root;
        let mut missing = self
            .evidence
            .values()
            .chain(&self.suspension_sites)
            .any(|e| e.status == Some(EvidenceStatus::MissingSource) && e.describes(absent));
        for bit in 0..RuntimeEffects::BIT_COUNT {
            let effect = RuntimeEffects::from_bit(bit).bits();
            if f.runtime_effects & !absent & effect == 0
                || (effect == RuntimeEffects::MAY_SUSPEND.bits()
                    && !self.suspension_sites.is_empty())
            {
                continue;
            }
            self.evidence.entry(effect).or_insert_with(|| {
                missing = true;
                ExplainedEffect { effect, status: Some(EvidenceStatus::MissingWitness), witness: None,
                    via_function: None, paths: None, task_relationship: None, call_chain: None,
                    reason: Some(if f.unknown {
                        "Retained as a conservative capability of an unresolved call or dispatch candidate; no operation witness is available. This does not prove that this function suspends or blocks, including when its declaration is synchronous."
                    } else {
                        "Retained from the compiler/runtime capability summary, but no operation witness is available. This is an upper bound, not proof that this function performs the effect."
                    }.into()) }

            });
        }
        missing
    }
}
