//! Adjacent-call suggestions reuse checked parallel summaries and edit transactions.
use super::*;
pub mod profile;
use crate::ai::{Location, edit};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};

#[derive(Clone)]
pub(super) struct CallSite {
    pub expression: Location,
    pub call: Location,
    pub spawn: Option<Location>,
    pub immediate: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Eligibility {
    Eligible,
    Blocked,
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
pub struct Obligation {
    pub kind: &'static str,
    pub status: &'static str,
    pub reason_code: &'static str,
    pub witness: Location,
    pub origin: Option<Location>,
    pub detail: String,
}

#[derive(Clone, Serialize)]
pub struct Candidate {
    pub id: String,
    pub function: String,
    pub selector: String,
    pub kind: &'static str,
    pub eligibility: Eligibility,
    #[serde(skip)]
    pub(super) independence: Proof,
    pub estimated_work: Option<usize>,
    pub profitability: &'static str,
    pub spans: Vec<Location>,
    pub obligations: Vec<Obligation>,
    pub edit_available: bool,
    #[serde(skip)]
    sites: Vec<CallSite>,
    #[serde(skip)]
    map: Option<capture::MapSite>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<profile::Evidence>,
}

#[derive(Serialize)]
pub struct Suggestions {
    pub schema: &'static str,
    pub candidate_identity: &'static str,
    pub guidance: &'static str,
    pub compiler: String,
    pub configuration: String,
    pub revision: String,
    pub coverage: &'static str,
    pub total: usize,
    pub eligible: usize,
    pub shown: usize,
    pub truncated: bool,
    pub assumptions: Vec<&'static str>,
    pub candidates: Vec<Candidate>,
    pub work: Work,
}

pub(super) fn code(reason: &Reason) -> &'static str {
    match reason.code {
        "map.signature" => "MAP_SIGNATURE",
        "map.capture" => "MAPPER_CAPTURE_UNKNOWN",
        "external.review" => "EXTERNAL_IO_REVIEW",
        "data.raw" | "data.war" | "data.waw" => "DATA_DEPENDENCY",
        "effect.panic" => "PANIC_ORDER",
        "effect.io" => "IO_ORDER",
        "progress.unknown" => "MAY_NOT_TERMINATE",
        "analysis.budget" => "ANALYSIS_LIMIT",
        "memory.alias-unknown" => "ALIAS_UNKNOWN",
        "ownership.loan" => "LOAN_CONFLICT",
        "rewrite.loan-loop" => "LOOP_LOAN_ORIGIN",
        "ownership.capture" => "TASK_ESCAPE",
        "rewrite.contract" => "CONTRACT_CHANGE",
        "sync.lock" | "rewrite.lock" => "LOCK_CONTEXT",
        "cleanup.defer" | "cleanup.resource" | "cleanup.unwind" | "rewrite.cleanup" => {
            "LIFETIME_CHANGE"
        }
        "native.boundary" => "NATIVE_UNKNOWN",
        "sync.wait" | "task.join" | "sync.channel" | "sync.atomic" | "task.select"
        | "task.lifetime" => "WAIT_PROTOCOL",
        "control.branch" | "control.loop" | "control.exit" => "CONTROL_FLOW",
        _ => "UNSUPPORTED_PATTERN",
    }
}

fn resolve_operations(
    body: &capture::Body,
    summaries: &HashMap<String, graph::Summary>,
    work: &mut Work,
) -> Vec<Operation> {
    body.operations
        .iter()
        .map(|raw| graph::resolved_joined(raw, summaries, work))
        .collect()
}

// Dependency evidence is separate from schedule, progress and failure policy.
// Unknown reason categories cannot silently become dependency proofs.
fn dependency_proof(reasons: &[Reason]) -> Proof {
    if reasons.iter().any(|r| {
        matches!(
            r.code,
            "data.raw" | "data.war" | "data.waw" | "ownership.loan"
        )
    }) {
        return Proof::Blocked;
    }
    if reasons.iter().any(|r| {
        !matches!(
            r.code,
            "effect.panic"
                | "progress.unknown"
                | "rewrite.contract"
                | "rewrite.loan-loop"
                | "cleanup.defer"
                | "cleanup.resource"
                | "cleanup.unwind"
                | "rewrite.cleanup"
                | "rewrite.lock"
                | "task.lifetime"
        )
    }) {
        Proof::Unknown
    } else {
        Proof::Proven
    }
}

fn obligations(reasons: Vec<Reason>, ops: [&Operation; 2]) -> (Eligibility, Vec<Obligation>) {
    // Fixed reason categories keep evidence bounded; retain a concrete representative.
    let mut obligations = BTreeMap::new();
    for reason in reasons {
        let reason_code = code(&reason);
        let status = if reason.certainty == Certainty::Unknown {
            "UNKNOWN"
        } else {
            "FAILED"
        };
        let item = Obligation {
            kind: "safety",
            status,
            reason_code,
            witness: reason.location,
            origin: reason.origin,
            detail: reason.detail.unwrap_or_else(|| reason.code.to_owned()),
        };
        let entry = obligations
            .entry(reason_code)
            .or_insert_with(|| item.clone());
        if entry.status == "UNKNOWN" && status == "FAILED" {
            *entry = item;
        }
    }
    let eligibility = if obligations.values().any(|o| o.status == "FAILED") {
        Eligibility::Blocked
    } else if !obligations.is_empty() {
        Eligibility::Unknown
    } else {
        Eligibility::Eligible
    };
    let mut obligations: Vec<_> = obligations.into_values().collect();
    if eligibility == Eligibility::Eligible {
        for kind in [
            "independence",
            "effects",
            "panic_order",
            "progress",
            "lifetime",
            "contracts",
        ] {
            obligations.push(Obligation { kind, status: "DISCHARGED", reason_code: "PROVEN", witness: ops[1].location.clone(), origin: Some(ops[0].location.clone()), detail: "Checked disjoint private loans or immutable inputs, pure callees with panic observed at source-order joins, or finite nonpanicking private work and compatible caller context.".into() });
        }
    }
    (eligibility, obligations)
}

fn invalidate_previous(
    previous: &capture::RawOperation,
    summaries: &HashMap<String, graph::Summary>,
    escaped: &mut HashSet<regions::Root>,
) {
    for call in &previous.calls {
        if previous
            .rewrite
            .as_ref()
            .is_some_and(|s| s.spawn.is_some() && !s.immediate)
            || !summaries.get(&call.target).is_some_and(|s| s.nonretaining)
        {
            escaped.extend(
                call.arguments
                    .iter()
                    .filter(|r| r.private())
                    .map(|r| r.owner().clone()),
            );
        }
    }
}

fn selected_bodies<'a>(
    inputs: &'a Inputs,
    selected: Option<&HashSet<String>>,
) -> Vec<(&'a String, &'a capture::Body)> {
    let mut roots: Vec<_> = if let Some(selected) = selected {
        selected
            .iter()
            .filter_map(|id| inputs.bodies.get_key_value(id))
            .collect()
    } else {
        inputs.bodies.iter().collect()
    };
    roots.sort_by_key(|(id, body)| (&body.location.path, body.location.start, *id));
    let mut functions = Vec::new();
    for (id, body) in roots {
        if !body.selectable {
            continue;
        }
        functions.push((id, body));
        functions.extend(
            inputs
                .scopes
                .get(id)
                .into_iter()
                .flatten()
                .map(|scope| (id, &scope.body)),
        );
    }
    functions
}

fn module_identity(path: &str, snapshot: &Snapshot, inputs: &Inputs) -> Result<String> {
    if let Ok(relative) = std::path::Path::new(path).strip_prefix(&snapshot.workspace) {
        return Ok(format!(
            "workspace:{}",
            relative.to_string_lossy().replace('\\', "/")
        ));
    }
    inputs
        .module_identities
        .get(path)
        .map(|id| format!("module:{id}"))
        .context("missing logical identity for external module")
}

fn candidate_identity(snapshot: &Snapshot, inputs: &Inputs) -> Result<String> {
    // Preserve all content fingerprints, including equal logical module names.
    let mut modules = snapshot
        .sources
        .iter()
        .map(|(path, content)| Ok((module_identity(path, snapshot, inputs)?, content)))
        .collect::<Result<Vec<_>>>()?;
    modules.sort();
    crate::ai::hash_serialized(&(snapshot.version, modules))
}

/// Each adjacent statement pair is considered once. No pair/subset enumeration.
pub fn query(
    snapshot: &Snapshot,
    inputs: &mut Inputs,
    selected: Option<&HashSet<String>>,
) -> Result<Suggestions> {
    ensure!(
        inputs.revision == snapshot.revision,
        "stale suggestion inputs"
    );
    let identity = candidate_identity(snapshot, inputs)?;
    let mut candidates = Vec::new();
    let mut complete = true;
    let mut work = inputs.work.clone();
    let names = &inputs.names;
    for (function, body) in selected_bodies(inputs, selected) {
        let body_identity = body_identity(&identity, body, snapshot, inputs)?;
        complete &= !body.exhausted;
        let region_footprints: Vec<_> = body
            .operations
            .iter()
            .map(|op| regions::resolve(op, &inputs.summaries, &mut work))
            .collect();
        let operations = resolve_operations(body, &inputs.summaries, &mut work);
        let candidate_start = candidates.len();
        let mut cleanup = None;
        let mut escaped = HashSet::new();
        for (index, pair) in body.operations.windows(2).enumerate() {
            work.candidate_pairs += 1;
            // A prior retaining/opaque call or outstanding task invalidates
            // private ownership. Completed nonretaining calls preserve it.
            if index > 0 {
                let previous = &body.operations[index - 1];
                invalidate_previous(previous, &inputs.summaries, &mut escaped);
            }
            if pair[0]
                .value
                .reasons
                .iter()
                .any(|r| r.code == "cleanup.defer")
            {
                cleanup = Some(pair[0].value.location.clone());
            }
            let ops = [&operations[index], &operations[index + 1]];
            // Resource-valued calls have no automatic rewrite recipe. They
            // still need an external-I/O review, including the dependencies
            // and library causes that explain why no edit can be prepared.
            let external = ops
                .iter()
                .any(|op| op.reasons.iter().any(|r| r.code == "effect.io"));
            let review_site = |raw: &capture::RawOperation| {
                (external && raw.value.call).then(|| CallSite {
                    expression: raw.value.location.clone(),
                    call: raw.value.location.clone(),
                    spawn: None,
                    immediate: false,
                })
            };
            let left_review = review_site(&pair[0]);
            let right_review = review_site(&pair[1]);
            let (Some(left), Some(right)) = (
                pair[0].rewrite.as_ref().or(left_review.as_ref()),
                pair[1].rewrite.as_ref().or(right_review.as_ref()),
            ) else {
                continue;
            };
            let has_recipe = pair.iter().all(|raw| raw.rewrite.is_some());
            let mut reasons = regions::reasons(
                &region_footprints[index],
                &region_footprints[index + 1],
                &escaped,
                &mut work,
            );
            for raw in pair {
                if (!raw.regions.loans.is_empty() || !raw.regions.shared_loans.is_empty())
                    && raw.calls.iter().any(|call| {
                        !inputs
                            .summaries
                            .get(&call.target)
                            .is_some_and(|s| s.nonretaining)
                    })
                {
                    reasons.push(Reason::new(
                        "ownership.capture",
                        Certainty::Unknown,
                        raw.value.location.clone(),
                    ));
                }
            }
            for op in ops {
                reasons.extend(op.reasons.iter().cloned());
            }
            if let Some(restrictions) = inputs.restrictions.get(function) {
                reasons.extend(restrictions.iter().cloned());
            }
            if let Some(at) = &cleanup {
                reasons.push(Reason::new("cleanup.defer", Certainty::Policy, at.clone()));
            }
            if body.exhausted {
                reasons.push(Reason::new(
                    "analysis.budget",
                    Certainty::Unknown,
                    body.location.clone(),
                ));
            }
            for (i, site) in [left, right].iter().enumerate() {
                // A bare spawn returns a task, rather than the original call's value.
                if site.spawn.is_some() && !site.immediate {
                    reasons.push(Reason::new(
                        "task.lifetime",
                        Certainty::Policy,
                        ops[i].location.clone(),
                    ));
                }
                if !ops[i].footprint.complete && ops[i].reasons.is_empty() {
                    reasons.push(Reason::new(
                        "memory.alias-unknown",
                        Certainty::Unknown,
                        ops[i].location.clone(),
                    ));
                }
            }
            work.access_visits += ops
                .iter()
                .map(|op| op.footprint.reads.len() + op.footprint.writes.len())
                .sum::<usize>();
            let writes: HashMap<_, _> = ops[0]
                .footprint
                .writes
                .iter()
                .map(|a| (a.memory.as_str(), &a.location))
                .collect();
            // Binding writes complete at the first join. Any use of that result
            // in the second call (including taking its address) still depends on
            // completion. Memory conflicts are checked with execution phases above.
            for access in &ops[1].footprint.reads {
                if let Some(origin) = writes.get(access.memory.as_str()) {
                    let mut r = Reason::new("data.raw", Certainty::Known, access.location.clone());
                    r.origin = Some((*origin).clone());
                    reasons.push(r);
                } else if let Some(origin) = pair[0].reference_writes.get(&access.memory) {
                    let mut r =
                        Reason::new("data.raw", Certainty::MayConflict, access.location.clone());
                    r.origin = Some(origin.clone());
                    r.detail = Some("data.mutable-reference".into());
                    reasons.push(r);
                }
            }
            let external_io = external_review(&mut reasons, &ops[0].location);
            let independence = dependency_proof(&reasons);
            let (eligibility, obligations) = obligations(reasons, ops);
            let (estimated_work, profitability) = estimate_work(inputs, function, pair.iter());
            candidates.push(Candidate {
                id: crate::ai::hash(format!(
                    "{body_identity}:calls:{}:{}",
                    left.expression.start, right.expression.end
                )),
                function: function.clone(),
                selector: names
                    .get(function.as_str())
                    .map(String::as_str)
                    .unwrap_or(function)
                    .to_owned(),
                kind: if external_io {
                    "review_external_io"
                } else {
                    "overlap_adjacent_calls"
                },
                eligibility,
                independence,
                estimated_work,
                profitability,
                spans: ops.iter().map(|op| op.location.clone()).collect(),
                obligations,
                edit_available: has_recipe && eligibility == Eligibility::Eligible,
                sites: if has_recipe {
                    vec![left.clone(), right.clone()]
                } else {
                    Vec::new()
                },
                map: None,
                profile: None,
            });
        }
        group_candidates(
            &body_identity,
            inputs,
            function,
            body,
            &mut candidates,
            candidate_start,
            &mut work,
        );
        for site in &body.maps {
            candidates.push(map_candidate(
                &body_identity,
                inputs,
                function,
                body,
                site,
                names
                    .get(function.as_str())
                    .map_or(function.as_str(), String::as_str),
                &mut work,
            ));
        }
    }
    Ok(ranked_suggestions(snapshot, candidates, complete, work))
}

fn ranked_suggestions(
    snapshot: &Snapshot,
    mut candidates: Vec<Candidate>,
    complete: bool,
    work: Work,
) -> Suggestions {
    // Rank only by static work; safety is never affected. Source order breaks ties.
    candidates.sort_by(|left, right| {
        cost_rank(right).cmp(&cost_rank(left)).then_with(|| {
            (&left.spans[0].path, left.spans[0].start)
                .cmp(&(&right.spans[0].path, right.spans[0].start))
        })
    });
    let total = candidates.len();
    Suggestions {
        schema: "willow.suggest.parallel.v1",
        candidate_identity: "project-relative-content-v1",
        guidance: SUGGEST_PARALLEL_GUIDANCE,
        compiler: snapshot.compiler.clone(),
        configuration: snapshot.compatibility.clone(),
        revision: snapshot.revision.clone(),
        coverage: if complete { "complete" } else { "incomplete" },
        total,
        eligible: candidates.iter().filter(|c| c.edit_available).count(),
        shown: total,
        truncated: false,
        assumptions: vec![
            "wall_clock_and_scheduler_bookkeeping_excluded",
            "static_expression_work_heuristic_not_measured_speedup",
            "runtime_exhaustion_and_external_faults_excluded",
            "pure_children_observe_panics_at_source_order_joins_private_effects_require_finite_work",
            "compiler_body_proofs_only_no_trusted_native",
        ],
        candidates,
        work,
    }
}

fn body_identity(
    identity: &str,
    body: &capture::Body,
    snapshot: &Snapshot,
    inputs: &Inputs,
) -> Result<String> {
    let module = module_identity(&body.location.path, snapshot, inputs)?;
    crate::ai::hash_serialized(&(identity, module, body.location.start))
}

fn group_candidates(
    body_identity: &str,
    inputs: &Inputs,
    function: &str,
    body: &capture::Body,
    candidates: &mut Vec<Candidate>,
    candidate_start: usize,
    work: &mut Work,
) {
    let names = &inputs.names;
    let proven: HashSet<_> = candidates[candidate_start..]
        .iter()
        .filter(|c| c.edit_available && c.spans.len() == 2)
        .map(|c| (c.spans[0].start, c.spans[1].start))
        .collect();
    if proven.len() >= 2 {
        let mut report = graph::report(body, &inputs.summaries, work.clone());
        *work = report.budget.work.clone();
        contracts::apply(&mut report, inputs.restrictions.get(function));
        graph::project_joined_groups(report.segments.iter_mut(), &proven);
        let raw: HashMap<_, _> = body
            .operations
            .iter()
            .map(|op| (op.value.id.as_str(), op))
            .collect();
        for segment in &report.segments {
            let Segment::Region { groups, .. } = segment else {
                continue;
            };
            for group in groups
                .iter()
                .filter(|g| g.operations.len() > 2 && g.rewrite_safety == Proof::Proven)
            {
                let members: Vec<_> = group.operations.iter().map(|id| raw[id.as_str()]).collect();
                let Some(sites) = members
                    .iter()
                    .map(|op| op.rewrite.clone())
                    .collect::<Option<Vec<_>>>()
                else {
                    continue;
                };
                // Only groups proved by every adjacent boundary use this edit.
                if !members.windows(2).all(|p| {
                    proven.contains(&(p[0].value.location.start, p[1].value.location.start))
                }) {
                    continue;
                }
                let (estimated_work, profitability) =
                    estimate_work(inputs, function, members.iter().copied());
                candidates.push(Candidate {
                    id: crate::ai::hash(format!(
                        "{body_identity}:group:{}:{}",
                        sites[0].expression.start,
                        sites.last().expect("nonempty checked group").expression.end
                    )),
                    function: function.to_owned(),
                    selector: names
                        .get(function)
                        .map_or(function, String::as_str)
                        .to_owned(),
                    kind: "overlap_call_group",
                    eligibility: Eligibility::Eligible,
                    independence: Proof::Proven,
                    estimated_work,
                    profitability,
                    spans: members.iter().map(|op| op.value.location.clone()).collect(),
                    obligations: Vec::new(),
                    edit_available: true,
                    sites,
                    map: None,
                    profile: None,
                });
            }
        }
    }
}

fn estimate_work<'a>(
    inputs: &Inputs,
    function: &str,
    operations: impl Iterator<Item = &'a capture::RawOperation>,
) -> (Option<usize>, &'static str) {
    let task_costs: Vec<_> = operations
        .map(|op| {
            // Literal/immutable argument specialization is shared by both
            // commands. Unknown specialized control must stay unknown.
            inputs
                .costs
                .sites
                .get(function)
                .and_then(|sites| sites.get(&op.value.location.start))
                .copied()
                .unwrap_or_else(|| {
                    op.calls
                        .iter()
                        .filter(|c| c.task_body)
                        .try_fold(0usize, |n, call| {
                            Some(n.saturating_add(inputs.summaries.get(&call.target)?.cost?))
                        })
                })
        })
        .collect();
    let estimated_work = task_costs
        .iter()
        .try_fold(0usize, |n, cost| Some(n.saturating_add((*cost)?)));
    // Only work actually moved into BOTH tasks can hide scheduling cost.
    // Large argument evaluation or one heavy child cannot justify overlap.
    let overlap_work = task_costs
        .iter()
        .try_fold(usize::MAX, |n, cost| Some(n.min((*cost)?)));
    let profitability = match estimated_work {
        Some(0..=32) => "LIKELY_NOT_BENEFICIAL",
        Some(256..) if overlap_work.is_some_and(|n| n >= 128) => "LIKELY_BENEFICIAL",
        _ => "UNKNOWN",
    };
    (estimated_work, profitability)
}

fn cost_rank(candidate: &Candidate) -> (usize, usize) {
    match candidate.estimated_work {
        Some(n @ 0..=32) => (0, n),
        None => (1, 0),
        Some(n) => (2, n),
    }
}

fn external_review(reasons: &mut Vec<Reason>, at: &Location) -> bool {
    let external_io = reasons.iter().any(|r| r.code == "effect.io");
    if external_io {
        let mut reason = Reason::new("external.review", Certainty::Unknown, at.clone());
        reason.detail = Some("Review external resource independence, error order, cancellation, retries and rate limits; distinct resource names do not prove independence. No edit is available.".into());
        reasons.push(reason);
    }
    external_io
}

fn map_candidate(
    identity: &str,
    inputs: &Inputs,
    function: &str,
    body: &capture::Body,
    site: &capture::MapSite,
    selector: &str,
    work: &mut Work,
) -> Candidate {
    work.candidate_pairs += 1;
    let operation = graph::resolved(&site.operation, &inputs.summaries, work).0;
    let mut reasons = operation.reasons.clone();
    if let Some(restrictions) = inputs.restrictions.get(function) {
        reasons.extend(restrictions.iter().cloned());
    }
    if body.exhausted {
        reasons.push(Reason::new(
            "analysis.budget",
            Certainty::Unknown,
            body.location.clone(),
        ));
    }
    if !operation.footprint.complete && reasons.is_empty() {
        reasons.push(Reason::new(
            "memory.alias-unknown",
            Certainty::Unknown,
            site.loop_location.clone(),
        ));
    }
    let independence = dependency_proof(&reasons);
    let (eligibility, mut proof) = obligations(reasons, [&operation, &operation]);
    if eligibility == Eligibility::Eligible {
        proof.push(Obligation { kind: "map_semantics", status: "DISCHARGED", reason_code: "PROVEN", witness: site.loop_location.clone(), origin: None, detail: "Frozen i64 input, noncapturing finite nonpanicking mapper, fresh unaliased destination; source-order results, bounded worker chunks, immediate join. No freeze/copy inserted.".into() });
    }
    Candidate {
        id: crate::ai::hash(format!(
            "{}:map:{}:{}",
            identity, site.declaration.start, site.loop_location.end
        )),
        function: function.to_owned(),
        selector: selector.to_owned(),
        kind: "parallel_map",
        eligibility,
        independence,
        estimated_work: None,
        profitability: "UNKNOWN",
        spans: vec![site.declaration.clone(), site.loop_location.clone()],
        obligations: proof,
        edit_available: eligibility == Eligibility::Eligible,
        sites: Vec::new(),
        map: Some(site.clone()),
        profile: None,
    }
}

impl Suggestions {
    /// Return only switches that reveal candidates hidden by this presentation.
    pub fn present(
        &mut self,
        all: bool,
        include_unknown: bool,
        explain: bool,
    ) -> Vec<&'static str> {
        let mut hidden_unknown = false;
        let mut hidden_blocked = false;
        self.candidates.retain(|c| {
            let keep = c.edit_available
                || explain
                || include_unknown && c.eligibility == Eligibility::Unknown;
            if !keep {
                hidden_unknown |= c.eligibility == Eligibility::Unknown;
                hidden_blocked |= c.eligibility == Eligibility::Blocked;
            }
            keep
        });
        let mut flags = Vec::new();
        if !all && self.candidates.len() > 50 {
            flags.push("--all");
            self.candidates.truncate(50);
        }
        if hidden_blocked {
            flags.push("--explain");
        } else if hidden_unknown {
            flags.push("--include-unknown");
        }
        self.shown = self.candidates.len();
        self.truncated = self.shown < self.total;
        flags
    }
}

struct PreparedFile {
    source: String,
    names: HashSet<String>,
    ordinal: usize,
    task_suffixes: std::collections::HashMap<String, usize>,
    ranges: SourceRanges,
    map_alias: Option<String>,
}
/// Generate one body replacement per function from exact compiler-owned ranges.
/// Every identifier and input hash is checked before creating a transaction.
pub fn prepare_request(
    snapshot: &Snapshot,
    inputs: &mut Inputs,
    candidate_ids: &[String],
    revision: &str,
) -> Result<edit::Request> {
    // The command output reports the workspace revision; accept the
    // snapshot's own revision too, as edit requests do.
    ensure!(
        snapshot.matches_revision(revision)?,
        "stale suggestion revision"
    );
    ensure!(!candidate_ids.is_empty(), "no candidates selected");
    let wanted: HashSet<_> = candidate_ids.iter().collect();
    ensure!(
        wanted.len() == candidate_ids.len(),
        "duplicate candidate selection"
    );
    let report = query(snapshot, inputs, None)?;
    let selected: Vec<_> = report
        .candidates
        .into_iter()
        .filter(|c| wanted.contains(&c.id))
        .collect();
    ensure!(selected.len() == wanted.len(), "unknown or stale candidate");
    ensure!(
        selected.iter().all(|c| c.edit_available),
        "only ELIGIBLE candidates may be prepared"
    );
    let mut by_function: BTreeMap<String, Vec<Candidate>> = BTreeMap::new();
    for candidate in selected {
        by_function
            .entry(candidate.function.clone())
            .or_default()
            .push(candidate);
    }
    let mut files = HashMap::new();
    let mut operations = Vec::new();
    for (function, mut candidates) in by_function {
        candidates.sort_by_key(|c| c.spans[0].start);
        let body = &inputs.bodies[&function].location;
        if !files.contains_key(&body.path) {
            let source = std::fs::read_to_string(&body.path)?;
            ensure!(
                snapshot.sources.get(&body.path) == Some(&crate::ai::hash(&source)),
                "source changed during preparation"
            );
            let names: HashSet<String> = source
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            let ranges = SourceRanges::new(&source)?;
            files.insert(
                body.path.clone(),
                PreparedFile {
                    source,
                    names,
                    ordinal: 0,
                    task_suffixes: Default::default(),
                    ranges,
                    map_alias: None,
                },
            );
        }
        let PreparedFile {
            source,
            names,
            ordinal,
            task_suffixes,
            ranges,
            map_alias,
        } = files
            .get_mut(&body.path)
            .expect("the source file cache was populated before preparing its edits");
        // query emits each body in source order; filtering and grouping retain it.
        ensure!(
            candidates
                .windows(2)
                .all(|p| p[0].spans[1].end <= p[1].spans[0].start),
            "overlapping candidates"
        );
        let mut edits = Vec::new();
        for candidate in candidates {
            if let Some(site) = candidate.map {
                if map_alias.is_none() {
                    let alias = loop {
                        let name = format!("__willow_parallel_map_{}", *ordinal);
                        *ordinal += 1;
                        if names.insert(name.clone()) {
                            break name;
                        }
                    };
                    operations.push(edit::Operation::ParallelImport {
                        function: function.clone(),
                        alias: alias.clone(),
                    });
                    *map_alias = Some(alias);
                }
                let alias = map_alias.as_ref().expect("map import initialized");
                let input = ranges.map_input(source, &site)?;
                let (start, end) = ranges.map_initializer(&site)?;
                let mapper = if site.adapter {
                    let expression = ranges.map_expression(source, &site)?;
                    format!("|{}: i64| {expression}", site.element)
                } else {
                    ranges.map_callable(source, &site.mapper)?.to_owned()
                };
                edits.push((
                    start,
                    end,
                    format!("{alias}::map({input}, {mapper}).join()"),
                ));
                edits.push((
                    site.loop_location.start,
                    site.loop_location.end,
                    String::new(),
                ));
                continue;
            }
            let (indent, newline) = ranges.line_layout(source, candidate.spans[0].start)?;
            let mut starts = String::new();
            let mut joins = Vec::with_capacity(2);
            for (site, statement) in candidate.sites.into_iter().zip(&candidate.spans) {
                let base = ranges.task_name(statement);
                let suffix = task_suffixes.entry(base.clone()).or_default();
                let name = loop {
                    let name = if *suffix == 0 {
                        base.clone()
                    } else {
                        format!("{base}_{suffix}")
                    };
                    *suffix += 1;
                    if names.insert(name.clone()) {
                        break name;
                    }
                };
                let (expression, call_range) = ranges.call(statement, &site)?;
                let call = source
                    .get(call_range.0..call_range.1)
                    .context("invalid call range")?;
                // The original prefix already indents the first spawn. Each
                // inserted newline needs the same prefix, including the one
                // before the first original statement becomes a join.
                starts.push_str(&format!(
                    "let {name} = spawn {};{newline}{indent}",
                    call.trim()
                ));
                joins.push((expression.0, expression.1, format!("{name}.join()")));
            }
            edits.push((candidate.spans[0].start, candidate.spans[0].start, starts));
            edits.extend(joins);
        }
        // Insertion then the two source-order joins, for source-ordered disjoint pairs.
        let mut text = String::new();
        let mut cursor = body.start;
        for (start, end, replacement) in edits {
            ensure!(
                start >= cursor && end <= body.end,
                "overlapping or invalid transformation ranges"
            );
            text.push_str(
                source
                    .get(cursor..start)
                    .context("invalid statement range")?,
            );
            text.push_str(&replacement);
            cursor = end;
        }
        text.push_str(source.get(cursor..body.end).context("invalid body range")?);
        operations.push(edit::Operation::ReplaceBody {
            function,
            body: text,
        });
    }
    Ok(edit::Request {
        revision: revision.into(),
        operations,
    })
}

/// Lexer ranges supply exact edit boundaries for already resolved AST calls.
/// This never decides eligibility or resolves a name. Delimiters are indexed once.
struct SourceRanges {
    tokens: Vec<crate::lexer::token::Token>,
    closes: Vec<usize>,
    line_starts: Vec<usize>,
}
impl SourceRanges {
    fn new(source: &str) -> Result<Self> {
        use crate::lexer::token::TokenKind as K;
        let tokens = crate::lexer::Lexer::new(source)
            .tokenize()
            .map_err(|_| anyhow::anyhow!("source no longer lexes"))?;
        let mut closes = vec![usize::MAX; tokens.len()];
        let mut stack = Vec::new();
        for (i, token) in tokens.iter().enumerate() {
            match token.kind {
                K::LParen => stack.push(i),
                K::RParen => {
                    let open = stack.pop().context("unmatched call delimiter")?;
                    closes[open] = i;
                }
                _ => {}
            }
        }
        ensure!(stack.is_empty(), "unmatched call delimiter");
        // Index once per source, rather than scanning back over an arbitrarily
        // long line for every selected pair (including compact single-line code).
        let line_starts = std::iter::once(0)
            .chain(source.match_indices('\n').map(|(offset, _)| offset + 1))
            .collect();
        Ok(Self {
            tokens,
            closes,
            line_starts,
        })
    }
    fn line_layout<'a>(&self, source: &'a str, offset: usize) -> Result<(&'a str, &'static str)> {
        let line = self.line_starts.partition_point(|&start| start <= offset) - 1;
        let prefix = source
            .get(self.line_starts[line]..offset)
            .context("invalid statement line range")?;
        let indent_len = prefix
            .bytes()
            .take_while(|b| matches!(b, b' ' | b'\t'))
            .count();
        // Use this line's terminator, falling back to the previous one for an
        // unterminated last line, and LF for a file with no line terminators.
        let next_line = self
            .line_starts
            .get(line + 1)
            .copied()
            .unwrap_or(self.line_starts[line]);
        let newline = if next_line >= 2 && source.as_bytes()[next_line - 2] == b'\r' {
            "\r\n"
        } else {
            "\n"
        };
        Ok((&prefix[..indent_len], newline))
    }
    fn map_expression<'a>(&self, source: &'a str, site: &capture::MapSite) -> Result<&'a str> {
        use crate::lexer::token::TokenKind as K;
        let method = self
            .tokens
            .partition_point(|t| t.span.start < site.push_method.start);
        let end = self
            .tokens
            .partition_point(|t| t.span.end <= site.loop_location.end);
        let open = method + 1;
        ensure!(
            open < end
                && self.tokens[method].span.start == site.push_method.start
                && matches!(&self.tokens[method].kind, K::Ident(name) if name == "push")
                && self.tokens[open].kind == K::LParen,
            "missing checked push argument"
        );
        let close = self.closes[open];
        ensure!(close < end, "invalid checked push range");
        source
            .get(self.tokens[open].span.end..self.tokens[close].span.start)
            // A trailing newline can terminate a line comment. Keep it before
            // generated punctuation; only horizontal padding is disposable.
            .map(|text| text.trim_start().trim_end_matches([' ', '\t']))
            .context("invalid mapper expression")
    }
    fn map_input<'a>(&self, source: &'a str, site: &capture::MapSite) -> Result<&'a str> {
        use crate::lexer::token::TokenKind as K;
        let start = self
            .tokens
            .partition_point(|t| t.span.start < site.loop_location.start);
        let end = self
            .tokens
            .partition_point(|t| t.span.start < site.input.end);
        let keyword = (start..end)
            .find(|&i| self.tokens[i].kind == K::In)
            .context("invalid map iterable")?;
        ensure!(keyword + 1 < end, "missing map iterable");
        source
            .get(self.tokens[keyword + 1].span.start..site.input.end)
            .map(|text| text.trim_start().trim_end_matches([' ', '\t']))
            .context("invalid map input range")
    }
    fn map_callable<'a>(&self, source: &'a str, call: &Location) -> Result<&'a str> {
        use crate::lexer::token::TokenKind as K;
        let mut start = self.tokens.partition_point(|t| t.span.start < call.start);
        let end = self.tokens.partition_point(|t| t.span.end <= call.end);
        let open = (start..end)
            .find(|&i| {
                self.tokens[i].kind == K::LParen
                    && self.closes[i] >= end
                    && self.closes[i] != usize::MAX
            })
            .context("invalid map callable range")?;
        // The checked call starts at the callee token, omitting grouping opens.
        // Recover only groups closed before the invocation's argument list;
        // groups around the whole invocation belong to the mapped expression.
        while start > 0 && self.tokens[start - 1].kind == K::LParen && self.closes[start - 1] < open
        {
            start -= 1;
        }
        source
            .get(self.tokens[start].span.start..self.tokens[open].span.start)
            .context("invalid map callable")
    }
    fn map_initializer(&self, site: &capture::MapSite) -> Result<(usize, usize)> {
        use crate::lexer::token::TokenKind as K;
        let start = self
            .tokens
            .partition_point(|t| t.span.start < site.declaration.start);
        let mut end = self
            .tokens
            .partition_point(|t| t.span.end <= site.declaration.end);
        ensure!(
            start < end && self.tokens[start].kind == K::Let,
            "invalid map declaration"
        );
        let first = start
            + self.tokens[start..end]
                .iter()
                .position(|t| matches!(t.kind, K::Eq | K::GtEq))
                .context("missing map initializer")?
            + 1;
        if self.tokens[end - 1].kind == K::Semicolon {
            end -= 1;
        }
        ensure!(
            first < end
                && self.tokens[first].span.start <= site.initializer.start
                && self.tokens[end - 1].span.end >= site.initializer.end,
            "map initializer identity mismatch"
        );
        Ok((self.tokens[first].span.start, self.tokens[end - 1].span.end))
    }
    fn ungroup(&self, mut start: usize, mut end: usize) -> (usize, usize) {
        while start < end && self.closes[start] == end - 1 {
            start += 1;
            end -= 1;
        }
        (start, end)
    }
    fn task_name(&self, statement: &Location) -> String {
        use crate::lexer::token::TokenKind as K;
        let start = self
            .tokens
            .partition_point(|t| t.span.start < statement.start);
        if self.tokens.get(start).is_some_and(|t| t.kind == K::Let) {
            let mut binding = start + 1;
            if self.tokens.get(binding).is_some_and(|t| t.kind == K::Mut) {
                binding += 1;
            }
            if let Some(crate::lexer::token::Token {
                kind: K::Ident(name),
                ..
            }) = self.tokens.get(binding)
            {
                return format!("{name}_task");
            }
        }
        "parallel_task".into()
    }
    fn call(
        &self,
        statement: &Location,
        site: &CallSite,
    ) -> Result<((usize, usize), (usize, usize))> {
        use crate::lexer::token::TokenKind as K;
        let mut start = self
            .tokens
            .partition_point(|t| t.span.start < statement.start);
        let mut end = self.tokens.partition_point(|t| t.span.end <= statement.end);
        ensure!(start < end, "empty statement range");
        if self.tokens[start].kind == K::Let {
            start += self.tokens[start..end]
                .iter()
                .position(|t| matches!(t.kind, K::Eq | K::GtEq))
                .context("missing checked initializer")?
                + 1;
        }
        if self.tokens[end - 1].kind == K::Semicolon {
            end -= 1;
        }
        ensure!(start < end, "empty expression range");
        let expression = (self.tokens[start].span.start, self.tokens[end - 1].span.end);
        (start, end) = self.ungroup(start, end);
        if site.immediate {
            ensure!(
                end >= start + 4
                    && self.tokens[end - 2].kind == K::LParen
                    && self.tokens[end - 1].kind == K::RParen
                    && self.tokens[end - 4].kind == K::Dot,
                "checked join range mismatch"
            );
            end -= 4;
            (start, end) = self.ungroup(start, end);
            ensure!(
                self.tokens[start].kind == K::Spawn
                    && site
                        .spawn
                        .as_ref()
                        .is_some_and(|s| s.start == self.tokens[start].span.start),
                "checked spawn range mismatch"
            );
            start += 1;
        }
        (start, end) = self.ungroup(start, end);
        ensure!(
            start < end
                && self.tokens[start].span.start <= site.call.start
                && site.call.end <= self.tokens[end - 1].span.end,
            "call identity outside edit range"
        );
        Ok((
            expression,
            (self.tokens[start].span.start, self.tokens[end - 1].span.end),
        ))
    }
}

#[cfg(test)]
mod layout_tests {
    use super::SourceRanges;

    #[test]
    fn source_line_layout_uses_local_terminators_and_only_leading_whitespace() {
        for (source, marker, indent, newline) in [
            ("call();", "call", "", "\n"),
            ("  call();", "call", "  ", "\n"),
            ("\tcall();\r\n", "call", "\t", "\r\n"),
            ("\t  call();\n", "call", "\t  ", "\n"),
            ("// first\r\n    call();", "call", "    ", "\r\n"),
            ("// first\n    call();", "call", "    ", "\n"),
            ("// first\r\n  call();\n", "call", "  ", "\n"),
            ("// first\n  call();\r\n", "call", "  ", "\r\n"),
            ("  /* 日本語 */ call();\r\n", "call", "  ", "\r\n"),
            ("  { earlier(); call(); }", "call", "  ", "\n"),
            ("\n\r\ncall();", "call", "", "\r\n"),
        ] {
            let ranges = SourceRanges::new(source).unwrap();
            assert_eq!(
                ranges
                    .line_layout(source, source.find(marker).unwrap())
                    .unwrap(),
                (indent, newline),
                "{source:?}"
            );
        }
    }

    #[test]
    fn source_line_layout_indexes_each_line_once() {
        for count in [8, 32, 128] {
            for separator in ["", "\r\n\t"] {
                let source = format!("\t{}", format!("call();{separator}").repeat(count));
                let ranges = SourceRanges::new(&source).unwrap();
                let lines = if separator.is_empty() { 1 } else { count + 1 };
                assert_eq!(ranges.line_starts.len(), lines);
                for (offset, _) in source.match_indices("call") {
                    assert_eq!(ranges.line_layout(&source, offset).unwrap().0, "\t");
                }
                eprintln!("layout calls={count} indexed_lines={lines} lookups={count}");
            }
        }
    }
}
