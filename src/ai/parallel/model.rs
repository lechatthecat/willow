use crate::ai::Location;
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Proof {
    Proven,
    Blocked,
    Unknown,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Certainty {
    Known,
    MayConflict,
    Policy,
    Unknown,
}
#[derive(Debug, Clone, Serialize)]
pub struct Reason {
    pub code: &'static str,
    pub certainty: Certainty,
    pub location: Location,
    pub origin: Option<Location>,
    pub memory: Option<String>,
    pub evidence_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}
impl Reason {
    pub(super) fn new(code: &'static str, certainty: Certainty, location: Location) -> Self {
        Self {
            code,
            certainty,
            location,
            origin: None,
            memory: None,
            evidence_truncated: false,
            detail: None,
        }
    }
}
#[derive(Debug, Clone, Serialize)]
pub struct Access {
    pub memory: String,
    pub kind: &'static str,
    pub location: Location,
}
#[derive(Debug, Clone, Serialize)]
pub struct Footprint {
    pub complete: bool,
    pub reads: Vec<Access>,
    pub writes: Vec<Access>,
    pub escape: Proof,
    pub retention: Proof,
    pub ownership: Proof,
}
#[derive(Debug, Clone, Serialize)]
pub struct CallExecution {
    /// Source immediate join, or the proposed task form of an ordinary call.
    pub model: &'static str,
    pub arguments: String,
    pub start: String,
    pub join: String,
    pub start_location: Location,
    pub join_location: Location,
}
#[derive(Debug, Clone, Serialize)]
pub struct Operation {
    pub id: String,
    pub kind: &'static str,
    pub location: Location,
    pub cfg_node: Option<usize>,
    pub cfg_flow: Option<usize>,
    pub binding: Option<String>,
    pub result_type: Option<crate::parser::ast::Type>,
    pub operands: Vec<Location>,
    pub footprint: Footprint,
    pub reasons: Vec<Reason>,
    pub complete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution: Option<CallExecution>,
    #[serde(skip)]
    pub(super) call: bool,
}
#[derive(Debug, Clone, Serialize)]
pub struct Dependency {
    pub from: String,
    pub to: String,
    pub reason: Reason,
    pub from_location: Location,
    pub to_location: Location,
}
#[derive(Debug, Clone, Serialize)]
pub struct Group {
    pub id: String,
    pub operations: Vec<String>,
    pub bindings: Vec<String>,
    pub requires: Vec<String>,
    pub independence: Proof,
    pub rewrite_safety: Proof,
    pub benefit: &'static str,
    pub benefit_reason: &'static str,
    pub transformation: &'static str,
    pub reasons: Vec<Reason>,
    pub recommendation: &'static str,
    pub complete: bool,
    pub truncated: bool,
}
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Segment {
    Region {
        id: String,
        location: Location,
        operations: Vec<Operation>,
        dependencies: Vec<Dependency>,
        /// Phase edges describe only the indicated, proof-gated task model.
        event_dependencies: Vec<Dependency>,
        /// Applies only to distinct operations with no dependency path in
        /// either direction, including pairs in different topological levels.
        /// This proves data independence, never a task rewrite.
        unordered_pairs: Proof,
        groups: Vec<Group>,
        complete: bool,
        total: usize,
        shown: usize,
        truncated: bool,
    },
    Barrier {
        id: String,
        location: Location,
        operation: Box<Operation>,
        reasons: Vec<Reason>,
    },
}
#[derive(Debug, Clone, Serialize)]
pub struct Coverage {
    pub complete: bool,
    pub truncated: bool,
    pub total: usize,
    pub shown: usize,
}
#[derive(Debug, Clone, Default, Serialize)]
pub struct Work {
    pub scoped_statements: usize,
    pub scoped_expressions: usize,
    pub footprint_instantiations: usize,
    pub region_access_visits: usize,
    pub candidate_pairs: usize,
    pub bodies: usize,
    pub statements: usize,
    pub expressions: usize,
    pub summary_edges: usize,
    pub call_resolutions: usize,
    pub contract_nodes: usize,
    pub contract_scope_events: usize,
    pub contract_edges: usize,
    pub access_visits: usize,
    pub dependency_edges: usize,
    pub event_edges: usize,
}
#[derive(Debug, Clone, Serialize)]
pub struct Budget {
    pub exhausted: bool,
    pub total_statements: usize,
    pub analyzed_statements: usize,
    pub operation_limit: usize,
    pub expression_limit: usize,
    pub work: Work,
}
pub(super) const OP_LIMIT: usize = 2_048;
pub(super) const EXPR_LIMIT: usize = 16_384;

/// Shared by command help and reports; explanatory text is never proof evidence.
pub const PARALLEL_GUIDANCE: &str = "Use --extended for explicit extended-v1 lexical scopes, checked private-region/indexed loans, bounded maps and ordered-join protocol evidence; optional --profile FILE changes benefit only. See protocol/ai_toolchain/PARALLEL_EXTENDED.md.\nScope: whole-function dependency graph with strict-v1 scalar-oriented proofs; no adjacent-call private-region rewrite proof.\nunknown means a required fact is unproven in this scope; blocked means a dependency, hazard or policy prevents the proposed overlap. Neither permits a rewrite.\nindependence: proven means no modeled dependency; rewrite_safety: proven additionally establishes the reported transformation's safety under its assumptions. Independence alone is insufficient, and this query creates no edit.\nFor adjacent calls, try willow suggest parallel SELECTOR --source FILE --all --include-unknown --explain (or --project-dir DIR). Its checked private-region proofs can yield ELIGIBLE where parallel reports unknown; this is not a contradiction or an override of a blocked result.";

pub const SUGGEST_PARALLEL_GUIDANCE: &str = "Scope: adjacent-call source rewrites and ordered collection maps with checked immutable/private-region and loan proofs, plus effects, progress and caller-context checks. External I/O remains review-only; profiling never proves safety.\nUNKNOWN means a required fact is unproven; BLOCKED means a dependency, hazard or policy prevents this rewrite. Neither permits preparation. ELIGIBLE with edit_available=true means rewrite-safe under the reported assumptions, not a promised speedup.\nwillow parallel SELECTOR explains the whole-function graph using strict-v1 scalar-oriented proofs. Its unknown can coexist with ELIGIBLE here because the proof scopes differ; independence alone does not establish rewrite safety.\nNext: prepare an eligible ID with willow suggest parallel --source FILE --prepare ID --revision REV (or --project-dir DIR), then willow edit preview/validate/apply with the returned transaction. Queries never apply edits.";

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extended: Option<super::extended::Extended>,
    pub symbol: String,
    pub proof_policy: &'static str,
    pub guidance: &'static str,
    pub coverage: Coverage,
    pub assumptions: Vec<&'static str>,
    pub cancellation_policy: &'static str,
    pub segments: Vec<Segment>,
    pub budget: Budget,
}
impl Report {
    pub fn present(&mut self, all: bool) {
        if let Some(extended) = &mut self.extended {
            extended.present(all);
        }
        if all {
            return;
        }
        // Presentation is a prefix of complete segments: no dangling group or
        // dependency references, and no partial group advertised as a proof.
        let mut remaining = 50usize;
        self.segments.retain(|segment| {
            let size = match segment {
                Segment::Region { operations, .. } => operations.len(),
                Segment::Barrier { .. } => 1,
            };
            if size <= remaining {
                remaining -= size;
                true
            } else {
                remaining = 0;
                false
            }
        });
        self.coverage.shown = self
            .segments
            .iter()
            .map(|s| match s {
                Segment::Region { operations, .. } => operations.len(),
                Segment::Barrier { .. } => 1,
            })
            .sum();
        self.coverage.truncated = self.coverage.shown < self.coverage.total;
    }
    pub fn locations(
        &mut self,
        mut map: impl FnMut(&mut Location) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        segment_locations(&mut self.segments, &mut map)?;
        if let Some(extended) = &mut self.extended {
            extended.locations(&mut map)?;
        }
        Ok(())
    }
    pub fn human(&self, explain: bool, show_id: bool) -> Vec<String> {
        let mut lines = vec![
            format!("Proof policy: {}", self.proof_policy),
            self.guidance.to_owned(),
            format!("Assumptions: {}", self.assumptions.join(", ")),
            format!("Cancellation policy: {}", self.cancellation_policy),
        ];
        if let Some(extended) = &self.extended {
            lines.push("Extended opportunities: each proof applies only to its listed spans and transformation; lexical scopes never cross arms or iterations.".into());
            for candidate in &extended.opportunities {
                lines.push(format!(
                    "  {} [{}] independence={:?} rewrite_safety={:?} benefit={} at {}",
                    candidate.kind,
                    candidate.id,
                    candidate.independence,
                    candidate.rewrite_safety,
                    candidate.profitability,
                    candidate
                        .spans
                        .iter()
                        .map(at)
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
                for obligation in &candidate.obligations {
                    lines.push(format!(
                        "    {} {} at {}: {}",
                        obligation.reason_code,
                        obligation.status,
                        at(&obligation.witness),
                        obligation.detail
                    ));
                }
            }
            for scope in &extended.scopes {
                lines.push(format!(
                    "  {} scope {} ({} segments)",
                    scope.kind,
                    at(&scope.location),
                    scope.segments.len()
                ));
                lines.extend(segment_human(&scope.segments, explain, show_id));
            }
            for protocol in &extended.protocols {
                lines.push(format!(
                    "  protocol {} {:?}: {}",
                    protocol.kind,
                    protocol.status,
                    reason_text(&protocol.reason)
                ));
            }
            lines.push(format!(
                "extended.coverage.complete={} total={} shown={} truncated={}",
                extended.coverage.complete,
                extended.coverage.total,
                extended.coverage.shown,
                extended.coverage.truncated
            ));
        }
        lines.extend(segment_human(&self.segments, explain, show_id));
        lines.push(format!(
            "coverage.complete={} total={} shown={} truncated={} budget.exhausted={}",
            self.coverage.complete,
            self.coverage.total,
            self.coverage.shown,
            self.coverage.truncated,
            self.budget.exhausted
        ));
        if self.coverage.truncated {
            lines.push("Details omitted; use --all to show complete segments.".into());
        }
        lines
    }
}
fn at(location: &Location) -> String {
    match &location.display {
        Some(p) => format!("{}:{}:{}", location.path, p.line, p.column),
        None => format!("{}:{}..{}", location.path, location.start, location.end),
    }
}

fn reason_text(reason: &Reason) -> String {
    let certainty = match reason.certainty {
        Certainty::Known => "known",
        Certainty::MayConflict => "may_conflict",
        Certainty::Policy => "policy",
        Certainty::Unknown => "unknown",
    };
    let mut text = format!(
        "{} at {} (certainty={}, evidence_truncated={})",
        reason.code,
        at(&reason.location),
        certainty,
        reason.evidence_truncated
    );
    if let Some(origin) = &reason.origin {
        text.push_str(&format!("; origin {}", at(origin)));
    }
    if let Some(detail) = &reason.detail {
        text.push_str(&format!("; {detail}"));
    }
    text
}

pub(super) fn segment_locations(
    segments: &mut [Segment],
    mut map: impl FnMut(&mut Location) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    fn reason(
        r: &mut Reason,
        map: &mut impl FnMut(&mut Location) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        map(&mut r.location)?;
        if let Some(at) = &mut r.origin {
            map(at)?;
        }
        Ok(())
    }
    fn op(
        o: &mut Operation,
        map: &mut impl FnMut(&mut Location) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        map(&mut o.location)?;
        for at in &mut o.operands {
            map(at)?;
        }
        for a in o.footprint.reads.iter_mut().chain(&mut o.footprint.writes) {
            map(&mut a.location)?;
        }
        for r in &mut o.reasons {
            reason(r, map)?;
        }
        if let Some(execution) = &mut o.execution {
            map(&mut execution.start_location)?;
            map(&mut execution.join_location)?;
        }
        Ok(())
    }
    for segment in segments {
        match segment {
            Segment::Region {
                location,
                operations,
                dependencies,
                event_dependencies,
                groups,
                ..
            } => {
                map(location)?;
                for o in operations {
                    op(o, &mut map)?;
                }
                for e in dependencies.iter_mut().chain(event_dependencies) {
                    map(&mut e.from_location)?;
                    map(&mut e.to_location)?;
                    reason(&mut e.reason, &mut map)?;
                }
                for g in groups {
                    for r in &mut g.reasons {
                        reason(r, &mut map)?;
                    }
                }
            }
            Segment::Barrier {
                location,
                operation,
                reasons,
                ..
            } => {
                map(location)?;
                op(operation, &mut map)?;
                for r in reasons {
                    reason(r, &mut map)?;
                }
            }
        }
    }
    Ok(())
}

fn segment_human(segments: &[Segment], explain: bool, show_id: bool) -> Vec<String> {
    let mut lines = Vec::new();
    for s in segments {
        match s {
            Segment::Region {
                id,
                location,
                operations,
                dependencies,
                groups,
                unordered_pairs,
                event_dependencies,
                ..
            } => {
                lines.push(format!(
                    "  region {} ({} operations){}",
                    at(location),
                    operations.len(),
                    if show_id {
                        format!(" [{id}]")
                    } else {
                        String::new()
                    }
                ));
                lines.push(format!(
                        "    unordered_pairs (no dependency path in either direction): {}; no rewrite implied",
                        format!("{unordered_pairs:?}").to_lowercase()
                    ));
                let locations: std::collections::HashMap<_, _> = operations
                    .iter()
                    .map(|o| (o.id.as_str(), &o.location))
                    .collect();
                let labels = |ids: &[String]| {
                    ids.iter()
                        .map(|id| {
                            if show_id {
                                id.clone()
                            } else {
                                locations
                                    .get(id.as_str())
                                    .map(|location| at(location))
                                    .unwrap_or_else(|| "unavailable prerequisite".into())
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                for g in groups {
                    lines.push(format!("    candidate: {}", labels(&g.operations)));
                    lines.push(
                        format!(
                            "    independence: {:?}; rewrite_safety: {:?}; benefit: {}",
                            g.independence, g.rewrite_safety, g.benefit
                        )
                        .to_lowercase(),
                    );
                    lines.push(format!(
                        "    transformation: {}; recommendation: {}",
                        g.transformation, g.recommendation
                    ));
                    if !g.requires.is_empty() {
                        lines.push(format!("    requires: {}", labels(&g.requires)));
                    }
                    for r in &g.reasons {
                        lines.push(format!("    {}", reason_text(r)));
                    }
                }
                if explain || groups.is_empty() {
                    for o in operations {
                        if explain || !o.reasons.is_empty() {
                            lines.push(format!("    {}: {} at {}", o.id, o.kind, at(&o.location)));
                            for r in &o.reasons {
                                lines.push(format!("      {}", reason_text(r)));
                            }
                        }
                    }
                }
                if explain {
                    for e in event_dependencies {
                        lines.push(format!(
                            "    phase {} -> {}: {}",
                            e.from,
                            e.to,
                            reason_text(&e.reason)
                        ));
                    }
                    for e in dependencies {
                        lines.push(format!(
                            "    {} -> {}: {} ({} -> {})",
                            e.from,
                            e.to,
                            reason_text(&e.reason),
                            at(&e.from_location),
                            at(&e.to_location)
                        ));
                    }
                }
            }
            Segment::Barrier {
                location, reasons, ..
            } => {
                lines.push(format!(
                    "  barrier {}: {}",
                    at(location),
                    reasons
                        .iter()
                        .map(|r| r.code)
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
                for r in reasons {
                    lines.push(format!("    {}", reason_text(r)));
                }
            }
        }
    }
    lines
}
