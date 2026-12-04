use super::capture::{Body, RawOperation};
use super::*;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

#[derive(Clone)]
pub(super) struct Summary {
    complete: bool,
    finite: bool,
    scalar_result: bool,
    reasons: BTreeMap<&'static str, Reason>,
}
fn merge_reason(reasons: &mut BTreeMap<&'static str, Reason>, reason: Reason) {
    match reasons.entry(reason.code) {
        std::collections::btree_map::Entry::Vacant(entry) => {
            entry.insert(reason);
        }
        std::collections::btree_map::Entry::Occupied(mut entry) => {
            let old = entry.get_mut();
            old.evidence_truncated |= reason.evidence_truncated
                || old.location != reason.location
                || old.origin != reason.origin;
        }
    }
}
pub(super) fn summaries(
    bodies: &HashMap<String, Body>,
    mut work: Work,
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
                if !matches!(r.code, "control.exit" | "ownership.capture") {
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
        summaries.insert(name.to_owned(), summary);
    }
    // First isolate unresolved/recursive progress using a linear DAG peel.
    let mut ready: VecDeque<_> = names
        .iter()
        .copied()
        .filter(|name| remaining[name] == 0)
        .collect();
    let mut completed = HashSet::new();
    while let Some(name) = ready.pop_front() {
        completed.insert(name);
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
        if !completed.contains(name) {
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
    // most once and gain at most one witness per finite reason category.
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
    (summaries, work)
}
fn transitive(cause: &Reason, site: &crate::ai::Location) -> Reason {
    Reason {
        location: site.clone(),
        origin: Some(cause.origin.as_ref().unwrap_or(&cause.location).clone()),
        evidence_truncated: cause.evidence_truncated || cause.origin.is_some(),
        ..cause.clone()
    }
}
fn resolved(
    raw: &RawOperation,
    summaries: &HashMap<String, Summary>,
    work: &mut Work,
) -> (Operation, bool) {
    let mut op = raw.value.clone();
    let mut reasons = BTreeMap::new();
    for reason in std::mem::take(&mut op.reasons) {
        merge_reason(&mut reasons, reason);
    }
    let mut barrier = raw.barrier;
    for call in &raw.calls {
        work.call_resolutions += 1;
        if let Some(summary) = summaries.get(&call.target) {
            op.footprint.complete &= summary.complete;
            op.complete &= summary.complete;
            barrier |= !summary.complete;
            for reason in summary.reasons.values() {
                merge_reason(&mut reasons, transitive(reason, &call.location));
            }
            if !summary.finite {
                merge_reason(
                    &mut reasons,
                    Reason::new(
                        "progress.unknown",
                        Certainty::Unknown,
                        call.location.clone(),
                    ),
                );
            }
            if !summary.scalar_result {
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
    let mut prerequisites = vec![BTreeSet::new(); operations.len()];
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
    }
    work.dependency_edges += dependencies.len();
    let mut by_level = vec![Vec::new(); operations.len()];
    for index in 0..operations.len() {
        by_level[levels[index]].push(index);
    }
    let mut groups = Vec::new();
    // Each level is an independence proof, including plain scalar operations.
    // Preserve the supported call-only rewrite as a subgroup of mixed levels.
    // At most two groups per level: never enumerate pairs or arbitrary subsets.
    let candidates = by_level.iter().flat_map(|indices| {
        let calls: Vec<_> = indices
            .iter()
            .copied()
            .filter(|&index| operations[index].call)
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
        let noncall = indices.iter().find(|&&index| !operations[index].call);
        if let Some(&index) = noncall {
            let mut reason = Reason::new(
                "rewrite.unsupported",
                Certainty::Unknown,
                operations[index].location.clone(),
            );
            reason.detail = Some(
                "Independence is established, but the spawn/join proof supports only call-result bindings; no transformation is specified for this group.".into(),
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
    Segment::Region {
        id: format!("r{ordinal}"),
        location,
        operations,
        dependencies,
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
pub(super) fn report(body: &Body, summaries: &HashMap<String, Summary>, mut work: Work) -> Report {
    let mut segments = Vec::new();
    let mut pending = Vec::new();
    let mut complete = !body.exhausted;
    let mut exhausted = body.exhausted;
    for raw in &body.operations {
        let (op, barrier) = resolved(raw, summaries, &mut work);
        complete &= op.complete;
        exhausted |= op.reasons.iter().any(|r| r.code == "analysis.budget");
        if barrier {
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
                    group.rewrite_safety = Proof::Unknown;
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
        symbol: String::new(),
        proof_policy: "strict-v1",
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
        cancellation_policy: "Proven groups contain only finite scalar computations with no external effects, retained references, task observation or cleanup. Detached completion after parent cancellation has no observable result; cancellation cannot release borrowed group storage. Other cases remain blocked or unknown.",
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
