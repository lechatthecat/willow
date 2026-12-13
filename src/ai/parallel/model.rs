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
    pub cost_nodes: usize,
    pub cost_states: usize,
    pub cost_steps: usize,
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

/// Shared by command help and JSON reports; never included in human result rows.
pub const PARALLEL_GUIDANCE: &str = "Scope: whole-function dependency graph and checked call-pair verdicts. Both commands use the same checked immutable/private-region and loan proofs, effects, progress and caller-context checks.\nunknown means a required fact is unproven; blocked means a dependency, hazard or policy prevents the proposed overlap. Neither permits a rewrite.\nindependence: proven means no modeled dependency; rewrite_safety: proven additionally establishes the reported transformation's safety under its assumptions. Call-pair verdicts and their witnesses appear in opportunities.\nUse willow suggest parallel SELECTOR --source FILE --all --include-unknown --explain (or --project-dir DIR) for candidates and --prepare edits. This query creates no edit. Human output shows eligible edit IDs and revisions. GRAPH GROUP rows are analysis only and have no prepared edit; --show-id labels their diagnostic IDs as graph IDs. --explain adds facts and assumptions. --format json retains the full graph, witnesses, assumptions and limits. Use --extended --profile FILE for explicit benefit evidence; profiles never prove safety.";

pub const SUGGEST_PARALLEL_GUIDANCE: &str = "Scope: adjacent-call source rewrites and ordered collection maps. Both commands use the same checked immutable/private-region and loan proofs, effects, progress and caller-context checks. External I/O remains review-only; profiling never proves safety.\nUNKNOWN means a required fact is unproven; BLOCKED means a dependency, hazard or policy prevents this rewrite. Neither permits preparation. ELIGIBLE with edit_available=true means rewrite-safe under the reported assumptions, not a promised speedup.\nwillow parallel SELECTOR explains the whole-function graph and the same call-pair verdicts; independence alone does not establish rewrite safety.\nNext: prepare an eligible ID with willow suggest parallel --source FILE --prepare ID --revision REV (or --project-dir DIR), then willow edit preview/validate/apply with the returned transaction. Queries never apply edits. Human output shows eligible IDs and revisions; --explain adds facts and assumptions per candidate and includes blocked candidates. Use --format json for the full report; --include-unknown includes unproven candidates. --all removes the display limit.";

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
        super::human::report(self, explain, show_id)
    }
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
