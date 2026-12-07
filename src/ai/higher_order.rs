//! Contextual effect graphs, built from checked symbolic operands without
//! rechecking bodies. A HOF's residual body is shared by every substitution;
//! only its parameter-dependent call frontier is instantiated and memoized.
use super::*;
use std::collections::HashSet;
pub(super) mod capture;
mod presentation;
pub(super) use presentation::canonical as canonical_id;
pub(super) use presentation::canonicalize;

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum Value<T> {
    Known(T),
    Parameter(usize),
    #[default]
    Unknown,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Call {
    pub location: Location,
    pub target: Value<String>,
    pub args: Vec<Value<String>>,
    /// Auxiliary callback-argument obligations owned by this invocation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forwarded: Vec<String>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Body {
    pub params: Vec<usize>,
    pub calls: Vec<Call>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unrepresented_indirect: bool,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct Base {
    bits: u8,
    unknown: bool,
}

pub(super) fn finish(
    captures: &HashMap<UnitId, CapturedUnit>,
    functions: &HashMap<(UnitId, FunctionId), Function>,
    resolve: &impl Fn(UnitId, FunctionId) -> (UnitId, FunctionId),
    location: &impl Fn(Span) -> Result<Location>,
    indirect_sites: &indirect::Sites,
) -> Result<BTreeMap<String, Body>> {
    let mut result = BTreeMap::new();
    for (&unit, capture) in captures {
        let mut represented: HashSet<_> = capture
            .semantic
            .call_sites
            .iter()
            .map(|s| (s.caller, s.span))
            .collect();
        for (id, body) in &capture.semantic.higher_order {
            for call in &body.calls {
                if represented.contains(&(*id, call.span)) {
                    represented.extend(call.argument_spans.iter().map(|span| (*id, *span)));
                }
            }
        }
        let unrepresented: HashSet<_> = capture
            .indirect
            .calls
            .iter()
            .filter(|c| {
                indirect_sites.contains_key(&(unit, c.caller, c.span))
                    && !represented.contains(&(c.caller, c.span))
            })
            .map(|c| c.caller)
            .collect();
        let value = |v: &Value<FunctionId>| match v {
            Value::Known(id) => functions
                .get(&resolve(unit, *id))
                .map(|f| Value::Known(f.id.clone()))
                .unwrap_or_default(),
            Value::Parameter(i) => Value::Parameter(*i),
            Value::Unknown => Value::Unknown,
        };
        for (id, body) in &capture.semantic.higher_order {
            if let Some(function) = functions.get(&resolve(unit, *id)) {
                result.insert(
                    function.id.clone(),
                    Body {
                        params: body.params.clone(),
                        unrepresented_indirect: unrepresented.contains(id),
                        calls: body
                            .calls
                            .iter()
                            .map(|call| {
                                Ok(Call {
                                    location: location(call.span)?,
                                    target: value(&call.target),
                                    args: call.args.iter().map(value).collect(),
                                    forwarded: call
                                        .argument_spans
                                        .iter()
                                        .filter_map(|span| {
                                            indirect_sites
                                                .get(&(unit, *id, *span))
                                                .map(|(bucket, _)| bucket.clone())
                                        })
                                        .collect(),
                                })
                            })
                            .collect::<Result<_>>()?,
                    },
                );
            }
        }
    }
    Ok(result)
}

pub(super) fn remap(bodies: &mut BTreeMap<String, Body>, remap: &impl Fn(&mut String)) {
    let mut result = BTreeMap::<String, Body>::new();
    for (mut id, mut body) in std::mem::take(bodies) {
        remap(&mut id);
        for call in &mut body.calls {
            for bucket in &mut call.forwarded {
                remap(bucket);
            }
            call.forwarded.sort();
            call.forwarded.dedup();
            for v in std::iter::once(&mut call.target).chain(&mut call.args) {
                if let Value::Known(id) = v {
                    remap(id);
                }
            }
        }
        let entry = result.entry(id).or_default();
        entry.unrepresented_indirect |= body.unrepresented_indirect;
        entry.params.extend(body.params);
        entry.calls.extend(body.calls);
    }
    for body in result.values_mut() {
        body.params.sort_unstable();
        body.params.dedup();
        body.calls
            .sort_by_key(|c| (c.location.path.clone(), c.location.start, c.location.end));
        // A source call with disagreeing generic instances cannot be narrowed.
        body.calls.dedup_by(|b, a| {
            if a.location != b.location {
                return false;
            }
            a.forwarded.append(&mut b.forwarded);
            a.forwarded.sort();
            a.forwarded.dedup();
            if a.target != b.target {
                a.target = Value::Unknown;
            }
            if a.args != b.args {
                a.args.fill(Value::Unknown);
            }
            true
        });
    }
    *bodies = result;
}

pub(super) fn save_bases(snapshot: &mut Snapshot) {
    if snapshot.semantic.higher_order.is_empty() {
        return;
    }
    for f in &snapshot.functions {
        snapshot.semantic.effect_bases.insert(
            f.id.clone(),
            Base {
                bits: f.runtime_effects,
                unknown: f.unknown,
            },
        );
    }
}

pub(super) fn validate(snapshot: &Snapshot, ids: &HashSet<&String>) -> Result<()> {
    for (id, body) in &snapshot.semantic.higher_order {
        ensure!(ids.contains(id), "invalid higher-order owner");
        let params: HashSet<_> = body.params.iter().collect();
        for call in &body.calls {
            ensure!(
                call.forwarded.iter().all(|id| ids.contains(id)),
                "invalid higher-order argument obligation"
            );
            ensure!(
                call.location.start <= call.location.end
                    && snapshot.sources.contains_key(&call.location.path),
                "invalid higher-order call location"
            );
            for value in std::iter::once(&call.target).chain(&call.args) {
                ensure!(
                    match value {
                        Value::Known(id) => ids.contains(id),
                        Value::Parameter(i) => params.contains(i),
                        Value::Unknown => true,
                    },
                    "invalid higher-order operand"
                );
            }
        }
    }
    for (id, base) in &snapshot.semantic.effect_bases {
        ensure!(
            ids.contains(id) && base.bits & !RuntimeEffects::ALL.bits() == 0,
            "invalid local effect base"
        );
    }
    Ok(())
}

type SiteKey = (String, usize, usize);
type SiteUpdates = HashMap<SiteKey, (String, Vec<String>)>;

#[derive(Clone)]
struct Frontier {
    call: Call,
    site: semantic::EffectCall,
}
struct Template {
    residual: String,
    params: Vec<usize>,
    frontier: Vec<Frontier>,
}
#[derive(Default, Debug)]
struct Work {
    sites: usize,
    template_sites: usize,
    residuals: usize,
    contexts: usize,
    substitutions: usize,
    candidate_index_visits: usize,
    candidate_membership_checks: usize,
}
struct Projector {
    snapshot: Snapshot,
    originals: HashMap<String, usize>,
    templates: HashMap<String, Template>,
    complete: HashMap<String, bool>,
    memo: HashMap<(String, Vec<String>), String>,
    pending: Vec<(String, String, Vec<String>)>,
    work: Work,
    candidate_buckets: HashMap<String, HashSet<String>>,
}

pub(super) fn project(snapshot: &Snapshot) -> Snapshot {
    project_counted(snapshot).0
}

fn project_counted(snapshot: &Snapshot) -> (Snapshot, Work) {
    let mut p = Projector {
        snapshot: snapshot.clone(),
        originals: snapshot
            .functions
            .iter()
            .enumerate()
            .map(|(i, f)| (f.id.clone(), i))
            .collect(),
        templates: HashMap::new(),
        complete: HashMap::new(),
        memo: HashMap::new(),
        pending: Vec::new(),
        work: Work::default(),
        candidate_buckets: HashMap::new(),
    };
    p.index_candidates();
    for flow in &snapshot.semantic.flows {
        *p.complete.entry(flow.function.clone()).or_insert(true) &= flow.complete;
    }
    for f in &mut p.snapshot.functions {
        if let Some(base) = snapshot.semantic.effect_bases.get(&f.id) {
            f.runtime_effects = base.bits;
            f.unknown = base.unknown;
        }
    }
    // Build each residual once, before resolving any substitutions. Recursive
    // templates therefore refer to memoized graph nodes, never recursive ASTs.
    for (id, body) in &snapshot.semantic.higher_order {
        if body.params.is_empty() {
            continue;
        }
        p.template(id, body);
    }
    let mut updates = Vec::new();
    for (id, body) in &snapshot.semantic.higher_order {
        if body.unrepresented_indirect {
            continue;
        }
        let sites: HashMap<_, _> = snapshot
            .semantic
            .effect_calls
            .get(id)
            .into_iter()
            .flatten()
            .map(|s| {
                (
                    (s.location.path.as_str(), s.location.start, s.location.end),
                    s,
                )
            })
            .collect();
        for call in &body.calls {
            p.work.sites += 1;
            if let Some(site) = sites.get(&(
                call.location.path.as_str(),
                call.location.start,
                call.location.end,
            )) && let Value::Known(target) = &call.target
                && p.same_target(&site.target, target)
                && let Some(target) = p.instantiate(target, &call.args, &[])
            {
                updates.push((
                    id.clone(),
                    site.location.clone(),
                    (target, call.forwarded.clone()),
                ));
            }
        }
    }
    p.expand();
    // Batch edge replacement, so N calls in one body never rescan that body N times.
    let mut by_owner = HashMap::<String, SiteUpdates>::new();
    for (id, location, target) in updates {
        by_owner.entry(id.clone()).or_default().insert(
            (location.path.clone(), location.start, location.end),
            target.clone(),
        );
        if let Some(t) = p.templates.get(&id) {
            by_owner
                .entry(t.residual.clone())
                .or_default()
                .insert((location.path, location.start, location.end), target);
        }
    }
    for (id, updates) in by_owner {
        p.replace_sites(&id, &updates);
    }
    p.snapshot.semantic.higher_order.clear();
    p.snapshot.semantic.effect_bases.clear();
    p.snapshot.semantic.instances = graph::Instances::default();
    let masks = semantic::spawn_only_edges(&p.snapshot);
    graph::propagate(&mut p.snapshot.functions, &masks);
    p.snapshot.revision = p.snapshot.digest().expect("effect projection serializes");
    (p.snapshot, p.work)
}

impl Projector {
    fn index_candidates(&mut self) {
        // Index shared bucket membership once. Edge removal visits the owner's
        // actual edges, never expands the bucket at each call site (or owner).
        let buckets: HashSet<_> = self
            .snapshot
            .semantic
            .effect_calls
            .values()
            .flatten()
            .filter(|s| s.indirect.is_some())
            .map(|s| &s.target)
            .chain(
                self.snapshot
                    .semantic
                    .higher_order
                    .values()
                    .flat_map(|b| &b.calls)
                    .flat_map(|c| &c.forwarded),
            )
            .collect();
        for bucket in buckets {
            if let Some(&i) = self.originals.get(bucket) {
                for candidate in &self.snapshot.functions[i].callees {
                    self.work.candidate_index_visits += 1;
                    self.candidate_buckets
                        .entry(candidate.clone())
                        .or_default()
                        .insert(bucket.clone());
                }
            }
        }
    }
    fn same_target(&self, site: &str, checked: &str) -> bool {
        site == checked
            || self.originals.get(site).is_some_and(|&i| {
                let f = &self.snapshot.functions[i];
                matches!(
                    f.synthetic_kind,
                    crate::qualified_name::SyntheticKind::Dispatch
                        | crate::qualified_name::SyntheticKind::Indirect { .. }
                ) && !f.unknown
                    && f.callees.as_slice() == [checked]
            })
    }
    fn template(&mut self, id: &str, body: &Body) {
        // A bodyless callback boundary can share a candidate bucket with a
        // parameter invocation without sharing its source call record. Never
        // remove that bucket unless every obligation is represented.
        if body.unrepresented_indirect {
            return;
        }
        let Some(&index) = self.originals.get(id) else {
            return;
        };
        if self.snapshot.functions[index].locations.is_empty() {
            return;
        }
        let sites = self
            .snapshot
            .semantic
            .effect_calls
            .get(id)
            .cloned()
            .unwrap_or_default();
        let calls: HashMap<_, _> = body
            .calls
            .iter()
            .map(|c| {
                (
                    (c.location.path.as_str(), c.location.start, c.location.end),
                    c,
                )
            })
            .collect();
        let mut frontier = Vec::new();
        let mut removed = HashSet::new();
        let mut buckets = HashSet::new();
        let mut retained = Vec::new();
        let mut seen = HashSet::new();
        for site in sites {
            self.work.template_sites += 1;
            let call = calls.get(&(
                site.location.path.as_str(),
                site.location.start,
                site.location.end,
            ));
            let dependent = call.is_some_and(|c| {
                matches!(c.target, Value::Parameter(_))
                    || (matches!(&c.target, Value::Known(target) if self.same_target(&site.target, target))
                        && c.args.iter().any(|a| matches!(a, Value::Parameter(_))))
            });
            if dependent {
                let call = call.expect("dependent call");
                removed.insert(site.target.clone());
                if site.indirect.is_some() {
                    buckets.insert(site.target.clone());
                }
                removed.extend(call.forwarded.iter().cloned());
                buckets.extend(call.forwarded.iter().cloned());
                if seen.insert((
                    call.target.clone(),
                    call.args.clone(),
                    call.forwarded.clone(),
                    site.task_site.is_some(),
                )) {
                    frontier.push(Frontier {
                        call: (*call).clone(),
                        site,
                    });
                }
            } else {
                retained.push(site);
            }
        }
        if frontier.is_empty() {
            return;
        }
        let mut residual = self.snapshot.functions[index].clone();
        residual.id = format!("$hof-body:{id}");
        residual.synthetic = true;
        let mut kept: HashSet<_> = retained.iter().map(|s| s.target.clone()).collect();
        for site in &retained {
            if let Some(call) = calls.get(&(
                site.location.path.as_str(),
                site.location.start,
                site.location.end,
            )) {
                kept.extend(call.forwarded.iter().cloned());
            }
        }
        self.filter_edges(&mut residual.callees, &removed, &buckets, &kept);
        let all_indirect_removed = !retained.iter().any(|s| s.indirect.is_some())
            && body.calls.iter().all(|c| {
                c.forwarded
                    .iter()
                    .all(|b| removed.contains(b) && !kept.contains(b))
            });
        let mut facts = self
            .snapshot
            .semantic
            .witnesses
            .get(id)
            .cloned()
            .unwrap_or_default();
        if all_indirect_removed {
            let indirect_bits = facts
                .iter()
                .filter(|f| {
                    f.witness.operation() == Some(&evidence::CapabilityOperation::IndirectCall)
                })
                .fold(0, |bits, f| bits | f.effect);
            facts.retain(|f| {
                f.witness.operation() != Some(&evidence::CapabilityOperation::IndirectCall)
            });
            let own_bits = facts
                .iter()
                .filter(|f| f.witness.owner.as_deref().is_none_or(|o| o == id))
                .fold(0, |bits, f| bits | f.effect);
            residual.runtime_effects = (residual.runtime_effects & !indirect_bits) | own_bits;
            residual
                .unresolved
                .retain(|r| !matches!(r, unresolved::UnresolvedReason::FunctionFlow(_)));
        }
        for fact in &mut facts {
            if fact.witness.owner.as_deref() == Some(id) {
                fact.witness.owner = Some(residual.id.clone());
            }
        }
        let residual_id = residual.id.clone();
        if let Some(&complete) = self.complete.get(id) {
            self.snapshot.semantic.flows.push(semantic::Flow {
                function: residual_id.clone(),
                nodes: vec![semantic::FlowNode {
                    location: residual.locations[0].clone(),
                    successors: vec![],
                    loop_header: false,
                }],
                entry: 0,
                complete,
            });
        }
        if self.snapshot.semantic.async_functions.contains(id) {
            self.snapshot
                .semantic
                .async_functions
                .insert(residual_id.clone());
        }
        self.snapshot
            .semantic
            .witnesses
            .insert(residual_id.clone(), facts);
        self.snapshot
            .semantic
            .effect_calls
            .insert(residual_id.clone(), retained);
        if let Some(calls) = self.snapshot.semantic.unresolved_calls.get(id).cloned() {
            self.snapshot
                .semantic
                .unresolved_calls
                .insert(residual_id.clone(), calls);
        }
        self.originals
            .insert(residual_id.clone(), self.snapshot.functions.len());
        self.snapshot.functions.push(residual);
        let mut params: Vec<_> = frontier
            .iter()
            .flat_map(|entry| std::iter::once(&entry.call.target).chain(&entry.call.args))
            .filter_map(|value| match value {
                Value::Parameter(i) => Some(*i),
                _ => None,
            })
            .collect();
        params.sort_unstable();
        params.dedup();
        self.templates.insert(
            id.into(),
            Template {
                residual: residual_id,
                params,
                frontier,
            },
        );
        self.work.residuals += 1;
    }

    fn instantiate(
        &mut self,
        target: &str,
        args: &[Value<String>],
        env: &[String],
    ) -> Option<String> {
        let template = self.templates.get(target)?;
        let resolve = |v: &Value<String>| match v {
            Value::Known(id) => Some(id.clone()),
            Value::Parameter(i) => env.get(*i).filter(|v| !v.is_empty()).cloned(),
            Value::Unknown => None,
        };
        if template.params.last().is_some_and(|&p| p >= args.len()) {
            return None;
        }
        let mut bindings = vec![String::new(); args.len()];
        for &param in &template.params {
            bindings[param] = resolve(args.get(param)?)?;
        }
        let key = (target.to_owned(), bindings.clone());
        if let Some(id) = self.memo.get(&key) {
            return Some(id.clone());
        }
        let id = format!("$hof:{target}:{}", hash(format!("{key:?}")));
        self.memo.insert(key, id.clone());
        let residual = template.residual.clone();
        let source = &self.snapshot.functions[self.originals[target]];
        let f = Function {
            id: id.clone(),
            name: source.name.clone(),
            module: source.module.clone(),
            identity: source.identity.clone(),
            source_name: source.source_name.clone(),
            body_id: None,
            body_location: None,
            rename_calls: vec![],
            rename_imports: vec![],
            locations: source.locations.first().cloned().into_iter().collect(),
            synthetic: false,
            synthetic_kind: source.synthetic_kind,
            fingerprint: String::new(),
            body_fingerprint: String::new(),
            callees: vec![residual],
            runtime_effects: 0,
            unknown: false,
            unresolved: vec![],
        };
        // A context has no separate executable body; its shared residual owns
        // local evidence. Preserve the source HOF hop in evidence call chains.
        if self.snapshot.semantic.async_functions.contains(target) {
            self.snapshot.semantic.async_functions.insert(id.clone());
        }
        self.snapshot.semantic.flows.push(semantic::Flow {
            function: id.clone(),
            nodes: vec![semantic::FlowNode {
                location: f.locations[0].clone(),
                successors: vec![],
                loop_header: false,
            }],
            entry: 0,
            complete: true,
        });
        self.originals
            .insert(f.id.clone(), self.snapshot.functions.len());
        self.snapshot.functions.push(f);
        self.pending.push((id.clone(), target.to_owned(), bindings));
        self.work.contexts += 1;
        Some(id)
    }

    /// Intern before expanding, so recursive and deep HOF chains use a worklist
    /// and each substitution tuple is processed once without a depth cutoff.
    fn expand(&mut self) {
        while let Some((id, target, bindings)) = self.pending.pop() {
            let frontier = self.templates[&target].frontier.clone();
            let mut sites = Vec::new();
            let mut callees = Vec::new();
            for entry in frontier {
                self.work.substitutions += 1;
                let resolved = match &entry.call.target {
                    Value::Known(target) => Some(target.clone()),
                    Value::Parameter(i) => bindings.get(*i).filter(|v| !v.is_empty()).cloned(),
                    Value::Unknown => None,
                };
                let mut site = entry.site;
                if let Some(target) = resolved {
                    let contextual = self.instantiate(&target, &entry.call.args, &bindings);
                    // Only checked bodies can discharge callback forwarding.
                    // An opaque/bodyless boundary retains its argument buckets.
                    if contextual.is_none() && !self.complete.contains_key(&target) {
                        callees.extend(entry.call.forwarded);
                    }
                    site.target = contextual.unwrap_or(target);
                    // Keep the fallback provenance: the source call's
                    // indirect witness still names why flow lost the value.
                    site.indirect = None;
                }
                callees.push(site.target.clone());
                sites.push(site);
            }
            let f = &mut self.snapshot.functions[self.originals[&id]];
            f.callees.extend(callees);
            f.callees.sort();
            f.callees.dedup();
            self.snapshot.semantic.effect_calls.insert(id, sites);
        }
    }

    fn filter_edges(
        &mut self,
        edges: &mut Vec<String>,
        removed: &HashSet<String>,
        buckets: &HashSet<String>,
        kept: &HashSet<String>,
    ) {
        edges.retain(|edge| {
            if kept.contains(edge) {
                return true;
            }
            if removed.contains(edge) {
                return false;
            }
            !self.candidate_buckets.get(edge).is_some_and(|owners| {
                let (small, large) = if owners.len() < buckets.len() {
                    (owners, buckets)
                } else {
                    (buckets, owners)
                };
                small.iter().any(|bucket| {
                    self.work.candidate_membership_checks += 1;
                    large.contains(bucket)
                })
            })
        });
    }

    fn replace_sites(&mut self, id: &str, updates: &SiteUpdates) {
        let Some(sites) = self.snapshot.semantic.effect_calls.get_mut(id) else {
            return;
        };
        let mut removed = HashSet::new();
        let mut buckets = HashSet::new();
        for site in sites.iter_mut() {
            if let Some((target, forwarded)) = updates.get(&(
                site.location.path.clone(),
                site.location.start,
                site.location.end,
            )) {
                if site.indirect.is_some() {
                    buckets.insert(site.target.clone());
                }
                buckets.extend(forwarded.iter().cloned());
                removed.extend(forwarded.iter().cloned());
                removed.insert(std::mem::replace(&mut site.target, target.clone()));
                site.indirect = None;
            }
        }
        let mut kept: HashSet<_> = sites.iter().map(|s| s.target.clone()).collect();
        let retained: HashSet<_> = sites
            .iter()
            .map(|s| (s.location.path.clone(), s.location.start, s.location.end))
            .filter(|key| !updates.contains_key(key))
            .collect();
        // A retained auxiliary obligation may share a bucket with a rewritten
        // invocation. Keep that edge even though it has no EffectCall of its own.
        if let Some(body) = self
            .snapshot
            .semantic
            .higher_order
            .get(id.strip_prefix("$hof-body:").unwrap_or(id))
        {
            for call in &body.calls {
                if retained.contains(&(
                    call.location.path.clone(),
                    call.location.start,
                    call.location.end,
                )) {
                    kept.extend(call.forwarded.iter().cloned());
                }
            }
        }
        if let Some(&i) = self.originals.get(id) {
            let mut edges = std::mem::take(&mut self.snapshot.functions[i].callees);
            self.filter_edges(&mut edges, &removed, &buckets, &kept);
            edges.extend(kept);
            edges.sort();
            edges.dedup();
            self.snapshot.functions[i].callees = edges;
        }
    }
}

#[cfg(test)]
mod tests;
