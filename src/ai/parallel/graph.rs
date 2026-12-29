use super::capture::{Body, RawOperation};
use super::*;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

#[derive(Clone)]
pub(super) struct Summary {
    pub pure: bool,
    pub regions: regions::Footprint,
    pub nonretaining: bool,
    pub cost: Option<usize>,
    pub(super) complete: bool,
    pub(super) finite: bool,
    pub(super) scalar_result: bool,
    pub(super) reasons: BTreeMap<&'static str, Reason>,
}
fn merge_reason(reasons: &mut BTreeMap<&'static str, Reason>, reason: Reason) {
    match reasons.entry(reason.code) {
        std::collections::btree_map::Entry::Vacant(entry) => {
            entry.insert(reason);
        }
        std::collections::btree_map::Entry::Occupied(mut entry) => {
            let old = entry.get_mut();
            let truncated = old.evidence_truncated
                || reason.evidence_truncated
                || old.location != reason.location
                || old.origin != reason.origin;
            // An incomplete enclosing summary must not hide a concrete local
            // or transitive cause. Certainty and source-origin upgrades are bounded per category.
            if (old.certainty == Certainty::Unknown && reason.certainty != Certainty::Unknown)
                || (old.certainty == reason.certainty
                    && old.location == reason.location
                    && old.origin.is_none()
                    && reason.origin.is_some())
            {
                *old = reason;
            }
            old.evidence_truncated = truncated;
        }
    }
}
pub(super) fn summaries_checked(
    bodies: &HashMap<String, Body>,
    work: Work,
    facts: &HashMap<String, super::checked::Checked>,
) -> (HashMap<String, Summary>, Work) {
    summaries_with_facts(bodies, work, Some(facts))
}

/// Apply compiler proofs before callers consume a summary, and after each
/// propagation step. Otherwise raw branch/dispatch placeholders survive in
/// callers even though the checked callee discharges them.
fn apply_checked(summary: &mut Summary, body: &Body, fact: Option<&super::checked::Checked>) {
    let Some(fact) = fact.filter(|fact| fact.pure) else {
        return;
    };
    summary.pure = true;
    summary.complete = !body.exhausted;
    summary.finite = fact.finite;
    summary.scalar_result = fact.immutable_result;
    let previous = std::mem::take(&mut summary.reasons);
    for (needed, code) in [
        (!fact.no_panic, "effect.panic"),
        (!fact.finite, "progress.unknown"),
        (body.exhausted, "analysis.budget"),
    ] {
        if needed {
            summary.reasons.insert(
                code,
                previous.get(code).cloned().unwrap_or_else(|| {
                    Reason::new(code, Certainty::Unknown, body.location.clone())
                }),
            );
        }
    }
}

fn summaries_with_facts(
    bodies: &HashMap<String, Body>,
    mut work: Work,
    facts: Option<&HashMap<String, super::checked::Checked>>,
) -> (HashMap<String, Summary>, Work) {
    let mut summaries = HashMap::new();
    let mut reverse: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut remaining = HashMap::new();
    // Stable traversal selects the same representative witness in cold/warm runs.
    let mut names: Vec<_> = bodies.keys().map(String::as_str).collect();
    names.sort_unstable();
    for &name in &names {
        let body = &bodies[name];
        let mut summary = Summary {
            pure: false,
            regions: Default::default(),
            nonretaining: body.nonretaining,
            cost: None,
            complete: !body.exhausted,
            finite: !body.exhausted,
            scalar_result: body.scalar_result,
            reasons: body.effects.iter().map(|r| (r.code, r.clone())).collect(),
        };
        let mut targets = HashSet::new();
        for op in &body.operations {
            summary.complete &= op.value.footprint.complete;
            summary.finite &= op.finite;
            for r in &op.value.reasons {
                // These describe the enclosing rewrite shape, not an effect of
                // executing a callee normally in its own lexical scope.
                if !(matches!(
                    r.code,
                    "control.exit" | "ownership.capture" | "rewrite.loan-loop"
                ) || matches!(r.code, "control.branch" | "control.loop")
                    && matches!(op.value.kind, "conditional" | "loop"))
                {
                    merge_reason(&mut summary.reasons, r.clone());
                }
            }
            for call in &op.calls {
                targets.insert(call.target.as_str());
            }
        }
        for target in &targets {
            reverse.entry(target).or_default().push(name);
            work.summary_edges += 1;
        }
        remaining.insert(name, targets.len());
        apply_checked(&mut summary, body, facts.and_then(|facts| facts.get(name)));
        summaries.insert(name.to_owned(), summary);
    }
    // First isolate unresolved/recursive progress using a linear DAG peel.
    let mut ready: VecDeque<_> = names
        .iter()
        .copied()
        .filter(|name| remaining[name] == 0)
        .collect();
    let mut completed = HashSet::new();
    let mut order = Vec::new();
    while let Some(name) = ready.pop_front() {
        completed.insert(name);
        order.push(name);
        if let Some(callers) = reverse.get(name) {
            for &caller in callers {
                let count = remaining.get_mut(caller).expect("indexed caller");
                *count -= 1;
                if *count == 0 {
                    ready.push_back(caller);
                }
            }
        }
    }
    for &name in &names {
        if !completed.contains(name)
            && !facts
                .and_then(|facts| facts.get(name))
                .is_some_and(|fact| fact.pure && fact.finite)
        {
            let summary = summaries.get_mut(name).expect("summary");
            summary.finite = false;
            summary.reasons.insert(
                "progress.unknown",
                Reason::new(
                    "progress.unknown",
                    Certainty::Unknown,
                    bodies[name]
                        .operations
                        .iter()
                        .flat_map(|op| &op.calls)
                        .find(|call| !completed.contains(call.target.as_str()))
                        .map_or_else(
                            || bodies[name].location.clone(),
                            |call| call.location.clone(),
                        ),
                ),
            );
        }
    }
    // Bounded monotone fixed point: each body can lose completeness/finite at
    // most once and gain/upgrade at most one witness per finite reason category.
    // Recursive pure scalar reads can stay independent while progress is unknown.
    let mut queued: HashSet<_> = names.iter().copied().collect();
    let mut queue: VecDeque<_> = names.into_iter().collect();
    while let Some(name) = queue.pop_front() {
        queued.remove(name);
        let mut value = summaries[name].clone();
        let before = (
            value.complete,
            value.finite,
            value.scalar_result,
            (
                value.reasons.len(),
                value
                    .reasons
                    .values()
                    .filter(|r| r.evidence_truncated)
                    .count(),
                value
                    .reasons
                    .values()
                    .filter(|r| r.certainty != Certainty::Unknown)
                    .count(),
                value
                    .reasons
                    .values()
                    .filter(|r| r.origin.is_some())
                    .count(),
            ),
        );
        for op in &bodies[name].operations {
            for call in &op.calls {
                work.summary_edges += 1;
                if let Some(callee) = summaries.get(&call.target) {
                    value.complete &= callee.complete;
                    value.finite &= callee.finite;
                    value.scalar_result &= callee.scalar_result;
                    for cause in callee.reasons.values() {
                        merge_reason(&mut value.reasons, transitive(cause, &call.location));
                    }
                } else {
                    value.complete = false;
                    value.finite = false;
                    value
                        .reasons
                        .entry("dispatch.incomplete")
                        .or_insert_with(|| {
                            Reason::new(
                                "dispatch.incomplete",
                                Certainty::Unknown,
                                call.location.clone(),
                            )
                        });
                }
            }
        }
        apply_checked(
            &mut value,
            &bodies[name],
            facts.and_then(|facts| facts.get(name)),
        );
        let changed = before
            != (
                value.complete,
                value.finite,
                value.scalar_result,
                (
                    value.reasons.len(),
                    value
                        .reasons
                        .values()
                        .filter(|r| r.evidence_truncated)
                        .count(),
                    value
                        .reasons
                        .values()
                        .filter(|r| r.certainty != Certainty::Unknown)
                        .count(),
                    value
                        .reasons
                        .values()
                        .filter(|r| r.origin.is_some())
                        .count(),
                ),
            );
        summaries.insert(name.to_owned(), value);
        if changed && let Some(callers) = reverse.get(name) {
            for &caller in callers {
                if queued.insert(caller) {
                    queue.push_back(caller);
                }
            }
        }
    }
    if let Some(facts) = facts {
        finish_regions(bodies, &mut summaries, &completed, order, facts, &mut work);
    }
    (summaries, work)
}

fn finish_regions(
    bodies: &HashMap<String, Body>,
    summaries: &mut HashMap<String, Summary>,
    completed: &HashSet<&str>,
    order: Vec<&str>,
    facts: &HashMap<String, super::checked::Checked>,
    work: &mut Work,
) {
    // Acyclic summaries are instantiated once in callee-first order.
    // Recursive/unresolved components retain UNKNOWN unless the compiler has
    // independently proved purity over immutable inputs. That proof establishes
    // no shared mutable access, but never establishes termination or panic order.
    for (name, value) in summaries.iter_mut() {
        if !completed.contains(name.as_str())
            && (!facts.get(name).is_some_and(|fact| fact.pure) || bodies[name].exhausted)
        {
            value
                .regions
                .reads
                .insert(regions::Root::Unknown, bodies[name].location.clone());
        }
    }
    for name in order {
        let mut footprint = regions::Footprint::default();
        let mut cost = Some(0usize);
        for op in &bodies[name].operations {
            // Local parameter roots are already relative to this body.
            for (dst, src) in [
                (&mut footprint.reads, &op.regions.reads),
                (&mut footprint.writes, &op.regions.writes),
            ] {
                for (root, at) in src {
                    work.footprint_instantiations += 1;
                    dst.entry(root.clone()).or_insert_with(|| at.clone());
                }
            }
            cost = cost.map(|n| n.saturating_add(op.cost));
            if !op.finite || op.repeated {
                cost = None;
            }
            for call in &op.calls {
                if let Some(callee) = summaries.get(&call.target) {
                    if op.value.kind == "dispatch_union" {
                        for (dst, src) in [
                            (&mut footprint.reads, &callee.regions.reads),
                            (&mut footprint.writes, &callee.regions.writes),
                        ] {
                            for (root, at) in src {
                                work.footprint_instantiations += 1;
                                dst.entry(root.clone()).or_insert_with(|| at.clone());
                            }
                        }
                        cost = cost.zip(callee.cost).map(|(a, b)| a.max(b));
                    } else {
                        footprint.instantiate(&callee.regions, &call.arguments, work);
                        cost = cost.zip(callee.cost).map(|(a, b)| a.saturating_add(b));
                    }
                } else {
                    cost = None;
                }
            }
        }
        footprint.parameters();
        let union_retention = bodies[name]
            .operations
            .first()
            .filter(|op| op.value.kind == "dispatch_union")
            .map(|op| {
                !op.calls.is_empty()
                    && op
                        .calls
                        .iter()
                        .all(|call| summaries.get(&call.target).is_some_and(|s| s.nonretaining))
            });
        let summary = summaries.get_mut(name).expect("indexed summary");
        if let Some(nonretaining) = union_retention {
            summary.nonretaining = nonretaining;
        }
        // Read-only array capabilities admit the same ordered-panic observation
        // as pure values. Caller-region checks still reject mutable provenance;
        // generated shared-loan cleanup discharges readers on every exit.
        summary.pure |= summary.complete
            && summary.nonretaining
            && footprint.writes.is_empty()
            && footprint.reads.keys().all(|root| {
                matches!(
                    root.owner(),
                    regions::Root::ReadOnlyParameter(_) | regions::Root::Immutable
                )
            })
            && summary
                .reasons
                .keys()
                .all(|code| matches!(*code, "effect.panic" | "progress.unknown"));
        summary.regions = footprint;
        summary.cost = cost;
    }
}
fn transitive(cause: &Reason, site: &crate::ai::Location) -> Reason {
    Reason {
        location: site.clone(),
        origin: Some(cause.origin.as_ref().unwrap_or(&cause.location).clone()),
        evidence_truncated: cause.evidence_truncated || cause.origin.is_some(),
        ..cause.clone()
    }
}
pub(super) fn resolved(
    raw: &RawOperation,
    summaries: &HashMap<String, Summary>,
    work: &mut Work,
) -> (Operation, bool) {
    resolve(raw, summaries, work, false)
}

/// Adjacent call pairs have a concrete source-order join transformation.
/// General graph groups may cross intervening dependencies, so they retain
/// their stricter ordering evidence until such a schedule is established.
pub(super) fn resolved_joined(
    raw: &RawOperation,
    summaries: &HashMap<String, Summary>,
    work: &mut Work,
) -> Operation {
    resolve(raw, summaries, work, true).0
}

fn resolve(
    raw: &RawOperation,
    summaries: &HashMap<String, Summary>,
    work: &mut Work,
    ordered_joins: bool,
) -> (Operation, bool) {
    let mut op = raw.value.clone();
    // Exclusive task loans have no shared-reader cleanup guarantee. Their
    // private work must still terminate before source-order failure can exit.
    let ordered_joins =
        ordered_joins && raw.regions.object_loans.is_empty() && raw.regions.loans.is_empty();
    let joined_sites: HashSet<_> = raw
        .calls
        .iter()
        .filter(|call| {
            ordered_joins
                && raw.rewrite.is_some()
                && call.task_body
                && summaries
                    .get(&call.target)
                    .is_some_and(|s| s.pure && s.complete)
        })
        .map(|call| &call.location)
        .collect();
    let mut reasons = BTreeMap::new();
    for reason in std::mem::take(&mut op.reasons) {
        let joined_body = matches!(reason.code, "effect.panic" | "progress.unknown")
            && joined_sites.contains(&reason.location);
        if !joined_body {
            merge_reason(&mut reasons, reason);
        }
    }
    let mut barrier = raw.barrier;
    for call in &raw.calls {
        work.call_resolutions += 1;
        if let Some(summary) = summaries.get(&call.target) {
            op.footprint.complete &= summary.complete;
            op.complete &= summary.complete;
            barrier |= !summary.complete;
            // Only the outer invocation moves into a task. Arguments still
            // execute in the parent and retain their panic/progress obligations.
            let joined_pure = ordered_joins
                && raw.rewrite.is_some()
                && call.task_body
                && summary.pure
                && summary.complete;
            for reason in summary.reasons.values() {
                if !(joined_pure && matches!(reason.code, "effect.panic" | "progress.unknown")) {
                    merge_reason(&mut reasons, transitive(reason, &call.location));
                }
            }
            if !summary.finite && !joined_pure {
                merge_reason(
                    &mut reasons,
                    Reason::new(
                        "progress.unknown",
                        Certainty::Unknown,
                        call.location.clone(),
                    ),
                );
            }
            if !summary.scalar_result && !call.immutable_result {
                merge_reason(
                    &mut reasons,
                    Reason::new(
                        "ownership.capture",
                        Certainty::Unknown,
                        call.location.clone(),
                    ),
                );
            }
        } else {
            op.footprint.complete = false;
            op.complete = false;
            barrier = true;
            merge_reason(
                &mut reasons,
                Reason::new(
                    "dispatch.incomplete",
                    Certainty::Unknown,
                    call.location.clone(),
                ),
            );
        }
    }
    op.reasons = reasons.into_values().collect();
    if !op.footprint.complete {
        op.footprint.escape = Proof::Unknown;
        op.footprint.retention = Proof::Unknown;
        op.footprint.ownership = Proof::Unknown;
    } else {
        for reason in &op.reasons {
            if matches!(reason.code, "ownership.capture" | "ownership.loan") {
                op.footprint.ownership = if reason.certainty == Certainty::Unknown {
                    Proof::Unknown
                } else {
                    Proof::Blocked
                };
            }
        }
    }
    if op.reasons.iter().any(|r| {
        matches!(
            r.code,
            "effect.io"
                | "sync.lock"
                | "sync.channel"
                | "sync.atomic"
                | "task.spawn"
                | "task.join"
                | "task.identity"
                | "task.select"
                | "task.lifetime"
                | "cleanup.defer"
                | "native.boundary"
        )
    }) {
        barrier = true;
    }
    (op, barrier)
}

#[derive(Default)]
struct Frontier {
    writer: Option<(usize, Access)>,
    readers: Vec<(usize, Access)>,
}
fn edge(
    operations: &[Operation],
    edges: &mut Vec<Dependency>,
    source: usize,
    target: usize,
    before: &Access,
    after: &Access,
    code: &'static str,
) {
    if source == target {
        return;
    }
    let mut reason = Reason::new(code, Certainty::Known, after.location.clone());
    reason.origin = Some(before.location.clone());
    reason.memory = Some(after.memory.clone());
    edges.push(Dependency {
        from: operations[source].id.clone(),
        to: operations[target].id.clone(),
        reason,
        from_location: before.location.clone(),
        to_location: after.location.clone(),
    });
}
fn region(operations: Vec<Operation>, ordinal: usize, work: &mut Work) -> Segment {
    let mut frontiers: HashMap<&str, Frontier> = HashMap::new();
    let mut dependencies = Vec::new();
    let mut levels = vec![0; operations.len()];
    let mut candidate_levels = vec![0; operations.len()];
    let mut prerequisites = vec![BTreeSet::new(); operations.len()];
    let mut ordered_evaluations = Vec::new();
    let mut previous_observable: Option<usize> = None;
    for (index, op) in operations.iter().enumerate() {
        let begin = dependencies.len();
        for read in &op.footprint.reads {
            work.access_visits += 1;
            let frontier = frontiers.entry(&read.memory).or_default();
            if let Some((writer, at)) = &frontier.writer {
                edge(
                    &operations,
                    &mut dependencies,
                    *writer,
                    index,
                    at,
                    read,
                    "data.raw",
                );
                levels[index] = levels[index].max(levels[*writer] + 1);
            }
            if frontier
                .readers
                .last()
                .is_none_or(|(reader, _)| *reader != index)
            {
                frontier.readers.push((index, read.clone()));
            }
        }
        for write in &op.footprint.writes {
            work.access_visits += 1;
            let frontier = frontiers.entry(&write.memory).or_default();
            if let Some((writer, at)) = &frontier.writer {
                edge(
                    &operations,
                    &mut dependencies,
                    *writer,
                    index,
                    at,
                    write,
                    "data.waw",
                );
                levels[index] = levels[index].max(levels[*writer] + 1);
            }
            for (reader, at) in std::mem::take(&mut frontier.readers) {
                if reader != index {
                    edge(
                        &operations,
                        &mut dependencies,
                        reader,
                        index,
                        &at,
                        write,
                        "data.war",
                    );
                    levels[index] = levels[index].max(levels[reader] + 1);
                }
            }
            frontier.writer = Some((index, write.clone()));
        }
        for e in &dependencies[begin..] {
            prerequisites[index].insert(e.from.clone());
        }
        // Preserve independence-only candidates for unsafe computations; their
        // own uncertainty/failure reasons prohibit an overlap proof. Proven
        // members have no such reasons, so their candidate/execution levels
        // are identical, including ordering inherited from prerequisites.
        candidate_levels[index] = levels[index];
        // Pure finite operations may commute subject to their data edges.
        // Potential failure, divergence or incomplete evidence must retain
        // source execution order, including between different data levels.
        if !op.complete || !op.reasons.is_empty() {
            if let Some(previous) = previous_observable {
                ordered_evaluations.push((previous, index));
                levels[index] = levels[index].max(levels[previous] + 1);
                prerequisites[index].insert(operations[previous].id.clone());
            }
            previous_observable = Some(index);
        }
    }
    work.dependency_edges += dependencies.len();
    let mut by_level = vec![Vec::new(); operations.len()];
    for index in 0..operations.len() {
        by_level[candidate_levels[index]].push(index);
    }
    let mut groups = Vec::new();
    // Each level is an independence proof, including plain scalar operations.
    // Preserve task-result bindings as a subgroup of mixed levels.
    // At most two groups per level: never enumerate pairs or arbitrary subsets.
    let candidates = by_level.iter().flat_map(|indices| {
        let calls: Vec<_> = indices
            .iter()
            .copied()
            .filter(|&index| operations[index].execution.is_some())
            .collect();
        let mixed = calls.len() != indices.len();
        [
            (calls.len() > 1).then_some(calls),
            (mixed && indices.len() > 1).then(|| indices.clone()),
        ]
        .into_iter()
        .flatten()
    });
    for indices in candidates {
        let mut reasons = BTreeMap::new();
        let mut requires = BTreeSet::new();
        for &index in &indices {
            for r in &operations[index].reasons {
                merge_reason(&mut reasons, r.clone());
            }
            requires.extend(prerequisites[index].iter().cloned());
        }
        let noncall = indices
            .iter()
            .find(|&&index| operations[index].execution.is_none());
        if let Some(&index) = noncall {
            let mut reason = Reason::new(
                "rewrite.unsupported",
                Certainty::Unknown,
                operations[index].location.clone(),
            );
            reason.detail = Some(
                "Independence is established, but the task proof supports only scalar result bindings; no transformation is specified for assignments or this group.".into(),
            );
            merge_reason(&mut reasons, reason);
        }
        let unknown = reasons.values().any(|r| r.certainty == Certainty::Unknown);
        let blocked = reasons.values().any(|r| r.certainty != Certainty::Unknown);
        let safety = if blocked {
            Proof::Blocked
        } else if unknown {
            Proof::Unknown
        } else {
            Proof::Proven
        };
        groups.push(Group {
            id: format!("r{ordinal}g{}", groups.len()),
            operations: indices.iter().map(|&i| operations[i].id.clone()).collect(),
            bindings: indices
                .iter()
                .filter_map(|&i| operations[i].binding.clone())
                .collect(),
            requires: requires.into_iter().collect(),
            independence: Proof::Proven,
            rewrite_safety: safety,
            benefit: "unknown",
            benefit_reason: "No workload or scheduling cost estimate was measured.",
            transformation: if noncall.is_some() {
                "none"
            } else if indices
                .iter()
                .any(|&i| operations[i].kind == "scalar_binding")
            {
                "snapshot_spawn_join"
            } else {
                "spawn_join"
            },
            reasons: reasons.into_values().collect(),
            recommendation: if safety == Proof::Proven {
                "consider_spawn_join"
            } else {
                "sequential"
            },
            complete: !unknown,
            truncated: false,
        });
    }
    let mut location = operations[0].location.clone();
    location.end = operations.last().expect("nonempty").location.end;
    let total = operations.len();
    let complete = operations.iter().all(|o| o.complete);
    let event_dependencies = phase_edges(&operations, &dependencies, &levels, &ordered_evaluations);
    work.event_edges += event_dependencies.len();
    Segment::Region {
        id: format!("r{ordinal}"),
        location,
        operations,
        dependencies,
        event_dependencies,
        unordered_pairs: if complete {
            Proof::Proven
        } else {
            Proof::Unknown
        },
        groups,
        complete,
        total,
        shown: total,
        truncated: false,
    }
}

/// Linear expansion of the statement DAG. No pair enumeration or closure.
/// Keep argument order within each candidate level, not across intervening
/// dependent statements: a proven finite/pure group may evaluate its inputs
/// before those statements. Intra-expression order and all data edges remain.
/// Data/observable-order edges increase the level; argument edges keep it unchanged and leave
/// input events, never joins. Thus no member's join can reach another member's
/// start in the same level. This is the same layering used to select groups.
fn phase_edges(
    operations: &[Operation],
    dependencies: &[Dependency],
    levels: &[usize],
    ordered_evaluations: &[(usize, usize)],
) -> Vec<Dependency> {
    let mut edges = Vec::new();
    let by_id: HashMap<_, _> = operations.iter().map(|op| (op.id.as_str(), op)).collect();
    let mut previous = vec![None::<(&str, &crate::ai::Location)>; operations.len()];
    for (index, op) in operations.iter().enumerate() {
        let (entry, at) = op
            .execution
            .as_ref()
            .map_or((op.id.as_str(), &op.location), |execution| {
                (execution.arguments.as_str(), &execution.start_location)
            });
        if let Some((before, location)) = previous[levels[index]] {
            edges.push(phase_edge(before, entry, location, at, "evaluation.order"));
        }
        previous[levels[index]] = Some((entry, at));
        if let Some(execution) = &op.execution {
            edges.push(phase_edge(
                &execution.arguments,
                &execution.start,
                at,
                at,
                "task.arguments",
            ));
            edges.push(phase_edge(
                &execution.start,
                &execution.join,
                at,
                &execution.join_location,
                "task.completion",
            ));
        }
    }
    for dependency in dependencies {
        let mut edge = dependency.clone();
        if let Some(execution) = &by_id[dependency.from.as_str()].execution {
            edge.from.clone_from(&execution.join);
        }
        if let Some(execution) = &by_id[dependency.to.as_str()].execution {
            edge.to.clone_from(&execution.arguments);
        }
        edges.push(edge);
    }
    for &(before, after) in ordered_evaluations {
        let source = &operations[before];
        let target = &operations[after];
        let mut edge = phase_edge(
            source.execution.as_ref().map_or(&source.id, |e| &e.join),
            target
                .execution
                .as_ref()
                .map_or(&target.id, |e| &e.arguments),
            &source.location,
            &target.location,
            "evaluation.order",
        );
        edge.reason.detail = Some("Potential failure, nontermination or incomplete evidence requires source execution order.".into());
        edges.push(edge);
    }
    edges
}
fn phase_edge(
    from: &str,
    to: &str,
    before: &crate::ai::Location,
    after: &crate::ai::Location,
    code: &'static str,
) -> Dependency {
    let mut reason = Reason::new(code, Certainty::Known, after.clone());
    reason.origin = Some(before.clone());
    Dependency {
        from: from.into(),
        to: to.into(),
        reason,
        from_location: before.clone(),
        to_location: after.clone(),
    }
}
pub(super) fn report(body: &Body, summaries: &HashMap<String, Summary>, mut work: Work) -> Report {
    let mut segments = Vec::new();
    let mut pending = Vec::new();
    let mut complete = !body.exhausted;
    let mut exhausted = body.exhausted;
    let mut cleanup: Option<Reason> = None;
    for raw in &body.operations {
        let (mut op, barrier) = resolved(raw, summaries, &mut work);
        if let Some(reason) = &cleanup {
            op.reasons.push(reason.clone());
        }
        if let Some(reason) = op
            .reasons
            .iter()
            .find(|reason| reason.code == "cleanup.defer")
        {
            cleanup = Some(reason.clone());
        }
        // The binding DAG cannot encode owner/field overlap or live task loans.
        // Keep those operations as explicit boundaries; their overlap verdicts
        // come from the shared checked pair engine in the report opportunities.
        let regions = regions::resolve(raw, summaries, &mut work);
        let region_boundary = !regions.reads.is_empty()
            || !regions.writes.is_empty()
            || !regions.loans.is_empty()
            || !regions.shared_loans.is_empty()
            || !regions.object_loans.is_empty()
            || !regions.evaluation_loans.is_empty()
            || !regions.evaluation_shared_loans.is_empty()
            || regions
                .evaluation_reads
                .keys()
                .chain(regions.evaluation_writes.keys())
                .any(|root| !matches!(root, regions::Root::Stack(_) | regions::Root::Immutable));
        if regions.unknown_owner(&mut work) {
            op.complete = false;
            op.footprint.complete = false;
            op.footprint.ownership = Proof::Unknown;
            op.footprint.escape = Proof::Unknown;
            op.footprint.retention = Proof::Unknown;
            if !op
                .reasons
                .iter()
                .any(|reason| reason.code == "memory.alias-unknown")
            {
                op.reasons.push(Reason::new(
                    "memory.alias-unknown",
                    Certainty::Unknown,
                    op.location.clone(),
                ));
            }
        }
        complete &= op.complete;
        exhausted |= op.reasons.iter().any(|r| r.code == "analysis.budget");
        if barrier || region_boundary {
            if !pending.is_empty() {
                segments.push(region(
                    std::mem::take(&mut pending),
                    segments.len(),
                    &mut work,
                ));
            }
            segments.push(Segment::Barrier {
                id: format!("b{}", segments.len()),
                location: op.location.clone(),
                reasons: op.reasons.clone(),
                operation: Box::new(op),
            });
        } else {
            pending.push(op);
        }
    }
    if !pending.is_empty() {
        segments.push(region(pending, segments.len(), &mut work));
    }
    if body.exhausted {
        for segment in &mut segments {
            if let Segment::Region {
                groups,
                complete,
                unordered_pairs,
                ..
            } = segment
            {
                *complete = false;
                *unordered_pairs = Proof::Unknown;
                for group in groups {
                    group.independence = Proof::Unknown;
                    // Missing facts cannot erase a known blocker.
                    if group.rewrite_safety == Proof::Proven {
                        group.rewrite_safety = Proof::Unknown;
                    }
                    group.complete = false;
                    group.recommendation = "sequential";
                    group.reasons.push(Reason::new(
                        "analysis.budget",
                        Certainty::Unknown,
                        body.location.clone(),
                    ));
                }
            }
        }
    }
    let total = body.operations.len();
    Report {
        extended: None,
        symbol: String::new(),
        proof_policy: "checked-v1",
        guidance: PARALLEL_GUIDANCE,
        coverage: Coverage {
            complete,
            truncated: false,
            total,
            shown: total,
        },
        assumptions: vec![
            "resource_exhaustion_excluded",
            "unobservable_scheduler_gc_bookkeeping_excluded",
        ],
        cancellation_policy: "Proven graph groups contain finite computations on checked immutable values with no external effects, retained references, task observation or cleanup. Adjacent call opportunities additionally allow pure child panics and unknown termination through source-order joins. Detached completion after parent cancellation has no observable result; cancellation cannot release borrowed group storage. Other cases remain blocked or unknown.",
        segments,
        budget: Budget {
            exhausted,
            total_statements: body.total_statements,
            analyzed_statements: body.total_statements.min(OP_LIMIT),
            operation_limit: OP_LIMIT,
            expression_limit: EXPR_LIMIT,
            work,
        },
    }
}

/// Project concrete adjacent-pair proofs into contiguous graph groups.
/// Noncontiguous groups retain their schedule obligations. Each group and edge is
/// visited once; candidate lookup does not rescan the function.
pub(super) fn apply_joined_opportunities(report: &mut Report, extended: &mut extended::Extended) {
    let proven: HashSet<_> = extended
        .opportunities
        .iter()
        .filter(|p| p.rewrite_safety == Proof::Proven && p.spans.len() == 2)
        .map(|p| (p.spans[0].start, p.spans[1].start))
        .collect();
    if proven.is_empty() {
        return;
    }
    project_joined_groups(
        report.segments.iter_mut().chain(
            extended
                .scopes
                .iter_mut()
                .flat_map(|scope| &mut scope.segments),
        ),
        &proven,
    );
}

pub(super) fn project_joined_groups<'a>(
    segments: impl Iterator<Item = &'a mut Segment>,
    proven: &HashSet<(usize, usize)>,
) {
    for segment in segments {
        let Segment::Region {
            operations,
            groups,
            event_dependencies,
            ..
        } = segment
        else {
            continue;
        };
        let by_id: HashMap<_, _> = operations
            .iter()
            .enumerate()
            .map(|(index, op)| (op.id.as_str(), (index, op)))
            .collect();
        let mut joins = HashMap::new();
        for group in groups {
            if group.operations.len() < 2 {
                continue;
            }
            // A contiguous run uses the same checked pair policy at every
            // boundary. The graph independently proves all-member data
            // independence; no intervening parent operation may be crossed.
            let members: Vec<_> = group
                .operations
                .iter()
                .map(|id| by_id[id.as_str()])
                .collect();
            if !members.windows(2).all(|pair| {
                pair[0].0 + 1 == pair[1].0
                    && proven.contains(&(pair[0].1.location.start, pair[1].1.location.start))
                    && pair[0].1.execution.is_some()
                    && pair[1].1.execution.is_some()
            }) {
                continue;
            }
            group.rewrite_safety = Proof::Proven;
            group.recommendation = "consider_spawn_join";
            group.reasons.clear();
            group.complete = true;
            let member_ids: HashSet<_> = group.operations.iter().collect();
            group.requires.retain(|id| !member_ids.contains(id));
            for pair in members.windows(2) {
                let a = pair[0].1.execution.as_ref().expect("checked execution");
                let b = pair[1].1.execution.as_ref().expect("checked execution");
                joins.insert((a.join.as_str(), b.arguments.as_str()), b.join.as_str());
            }
        }
        for edge in event_dependencies {
            if edge.reason.code == "evaluation.order"
                && let Some(join) = joins.get(&(edge.from.as_str(), edge.to.as_str()))
            {
                edge.to = (*join).to_owned();
                edge.reason.code = "join.order";
                edge.reason.detail = Some("Observe child failures at source-order joins.".into());
            }
        }
    }
}
