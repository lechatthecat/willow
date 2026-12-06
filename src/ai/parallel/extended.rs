//! Explicit extended proof surface; strict graph facts keep their original meaning.
use super::*;
use crate::ai::Location;
use serde::Serialize;
use std::collections::HashSet;

#[derive(Debug, Clone, Serialize)]
pub struct Opportunity {
    pub id: String,
    pub kind: &'static str,
    pub spans: Vec<Location>,
    pub independence: Proof,
    pub rewrite_safety: Proof,
    pub obligations: Vec<suggest::Obligation>,
    pub edit_available: bool,
    pub profitability: &'static str,
    pub estimated_work: Option<usize>,
    pub profile: Option<suggest::profile::Evidence>,
}
#[derive(Debug, Clone, Serialize)]
pub struct Scope {
    pub kind: &'static str,
    pub location: Location,
    pub coverage: Coverage,
    pub segments: Vec<Segment>,
}
#[derive(Debug, Clone, Serialize)]
pub struct Protocol {
    pub kind: &'static str,
    pub location: Location,
    pub status: Proof,
    pub reason: Reason,
}
#[derive(Debug, Clone, Serialize)]
pub struct Extended {
    pub assumptions: Vec<&'static str>,
    pub revision: String,
    pub compiler: String,
    pub configuration: String,
    pub opportunities: Vec<Opportunity>,
    pub scopes: Vec<Scope>,
    pub protocols: Vec<Protocol>,
    pub coverage: Coverage,
    pub work: Work,
}

pub(super) fn report(
    snapshot: &Snapshot,
    inputs: &mut Inputs,
    strict_scopes: &HashMap<String, Vec<capture::Scope>>,
    strict_summaries: &HashMap<String, graph::Summary>,
    strict_segments: &[Segment],
    function: &str,
) -> Option<Extended> {
    let selected = HashSet::from([function.to_owned()]);
    let suggestions = suggest::query(snapshot, inputs, Some(&selected)).ok()?;
    let mut opportunities = suggestions
        .candidates
        .into_iter()
        .map(|candidate| {
            let safety = match candidate.eligibility {
                suggest::Eligibility::Eligible => Proof::Proven,
                suggest::Eligibility::Blocked => Proof::Blocked,
                suggest::Eligibility::Unknown => Proof::Unknown,
            };
            Opportunity {
                id: candidate.id,
                kind: candidate.kind,
                spans: candidate.spans,
                independence: candidate.independence,
                rewrite_safety: safety,
                obligations: candidate.obligations,
                edit_available: candidate.edit_available,
                profitability: candidate.profitability,
                estimated_work: candidate.estimated_work,
                profile: candidate.profile,
            }
        })
        .collect::<Vec<_>>();
    let mut scopes = Vec::new();
    for scope in strict_scopes.get(function).into_iter().flatten() {
        let mut report = graph::report(&scope.body, strict_summaries, Work::default());
        contracts::apply(&mut report, inputs.restrictions.get(function));
        contracts::apply(&mut report, Some(&scope.restrictions));
        scopes.push(Scope {
            kind: scope.kind,
            location: scope.body.location.clone(),
            coverage: report.coverage,
            segments: report.segments,
        });
    }
    // Reuse strict scalar dependency proofs even when the transformation's
    // heap summary is conservative (for example a pure recursive callee).
    let mut independent = HashSet::new();
    for segment in strict_segments
        .iter()
        .chain(scopes.iter().flat_map(|s| &s.segments))
    {
        strict_pairs(segment, &mut independent);
    }
    for candidate in &mut opportunities {
        if candidate.independence == Proof::Unknown && candidate.spans.len() == 2 {
            let [left, right] = [&candidate.spans[0], &candidate.spans[1]];
            if independent.contains(&[left.start, left.end, right.start, right.end]) {
                candidate.independence = Proof::Proven;
            }
        }
    }
    let proven_spans: HashSet<_> = opportunities
        .iter()
        .filter(|c| c.rewrite_safety == Proof::Proven)
        .flat_map(|c| &c.spans)
        .map(|s| (s.path.as_str(), s.start, s.end))
        .collect();
    let mut protocols = Vec::new();
    let body = inputs.bodies.get(function)?;
    for body in std::iter::once(body).chain(
        inputs
            .scopes
            .get(function)
            .into_iter()
            .flatten()
            .map(|s| &s.body),
    ) {
        let mut starts = HashMap::<&str, &Location>::new();
        for op in &body.operations {
            if let Some(handle) = &op.joined_handle
                && let Some(start) = starts.remove(handle.as_str())
            {
                let mut reason = Reason::new(
                    "protocol.handle-completion",
                    Certainty::Known,
                    op.value.location.clone(),
                );
                reason.origin = Some(start.clone());
                reason.memory = Some(handle.clone());
                reason.detail = Some("This single-use handle joins the indicated source spawn. Completion identity is known; moving named starts/joins still requires child, parent-access and cancellation proof and has no proposed edit.".into());
                protocols.push(Protocol {
                    kind: "handle_join",
                    location: op.value.location.clone(),
                    status: Proof::Unknown,
                    reason,
                });
            }
            for access in op
                .value
                .footprint
                .reads
                .iter()
                .chain(&op.value.footprint.writes)
            {
                starts.remove(access.memory.as_str());
            }
            // Source order and lexical lifetime are required for this limited
            // protocol relation. Do not correlate through opaque control/cleanup.
            let starts_task = op
                .rewrite
                .as_ref()
                .is_some_and(|site| site.spawn.is_some() && !site.immediate);
            if op.barrier && op.joined_handle.is_none() && !starts_task {
                starts = HashMap::new();
            }
            if starts_task && let Some(binding) = &op.value.binding {
                starts.insert(binding, &op.value.location);
            }
            if let Some(execution) = &op.value.execution
                && execution.model == "immediate_join"
            {
                let at = &op.value.location;
                let proven = proven_spans.contains(&(at.path.as_str(), at.start, at.end));
                let mut reason = Reason::new(
                    "protocol.ordered-join",
                    if proven {
                        Certainty::Known
                    } else {
                        Certainty::Unknown
                    },
                    execution.join_location.clone(),
                );
                reason.origin = Some(execution.start_location.clone());
                reason.detail = Some(if proven { "Finite nonpanicking child; argument-before-start, start-before-completion and ordered joins preserve the reported overlap." } else { "Child progress, capture and observable completion obligations must be discharged before overlapping this join." }.into());
                protocols.push(Protocol {
                    kind: "immediate_join",
                    location: op.value.location.clone(),
                    status: if proven {
                        Proof::Proven
                    } else {
                        Proof::Unknown
                    },
                    reason,
                });
            }
            for reason in &op.value.reasons {
                if matches!(
                    reason.code,
                    "sync.lock"
                        | "sync.channel"
                        | "sync.atomic"
                        | "task.join"
                        | "task.lifetime"
                        | "task.select"
                ) {
                    let mut reason = reason.clone();
                    reason.detail = Some("No complete peer/completion protocol is established for this synchronization boundary; preserve its source order.".into());
                    protocols.push(Protocol {
                        kind: "synchronization_boundary",
                        location: reason.location.clone(),
                        status: Proof::Unknown,
                        reason,
                    });
                }
            }
        }
    }
    let total = opportunities.len()
        + protocols.len()
        + scopes.iter().map(|s| s.coverage.total).sum::<usize>();
    Some(Extended {
        assumptions: suggestions.assumptions,
        revision: snapshot.revision.clone(),
        compiler: snapshot.compiler.clone(),
        configuration: snapshot.compatibility.clone(),
        coverage: Coverage {
            complete: suggestions.coverage == "complete",
            truncated: false,
            total,
            shown: total,
        },
        opportunities,
        scopes,
        protocols,
        work: suggestions.work,
    })
}

fn strict_pairs(segment: &Segment, result: &mut HashSet<[usize; 4]>) {
    let Segment::Region {
        operations, groups, ..
    } = segment
    else {
        return;
    };
    let locations: HashMap<_, _> = operations
        .iter()
        .map(|o| (o.id.as_str(), &o.location))
        .collect();
    for group in groups.iter().filter(|g| g.independence == Proof::Proven) {
        // Adjacent proposals need only adjacent members, not a quadratic set of
        // all pairs in the independent group. Groups retain source order.
        for pair in group.operations.windows(2) {
            let left = locations[pair[0].as_str()];
            let right = locations[pair[1].as_str()];
            result.insert([left.start, left.end, right.start, right.end]);
        }
    }
}

impl Extended {
    pub fn with_profile(&mut self, profile: suggest::profile::Profile) -> anyhow::Result<()> {
        let indices: HashMap<_, _> = self
            .opportunities
            .iter()
            .enumerate()
            .map(|(i, c)| (c.id.clone(), i))
            .collect();
        profile.validate(
            &self.revision,
            &self.compiler,
            &self.configuration,
            indices.keys().map(String::as_str).collect(),
        )?;
        for evidence in profile.measurements {
            let candidate = &mut self.opportunities[indices[&evidence.candidate_id]];
            candidate.profitability = evidence.profitability();
            candidate.profile = Some(evidence);
        }
        Ok(())
    }

    pub(super) fn present(&mut self, all: bool) {
        if all {
            return;
        }
        self.opportunities.truncate(50);
        let mut remaining = 50 - self.opportunities.len();
        self.scopes.retain(|scope| {
            let size = scope.coverage.total;
            if size <= remaining {
                remaining -= size;
                true
            } else {
                false
            }
        });
        self.protocols.truncate(remaining);
        self.coverage.shown = self.opportunities.len()
            + self.protocols.len()
            + self.scopes.iter().map(|s| s.coverage.shown).sum::<usize>();
        self.coverage.truncated = self.coverage.shown < self.coverage.total;
    }
    pub(super) fn locations(
        &mut self,
        map: &mut impl FnMut(&mut Location) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        for opportunity in &mut self.opportunities {
            for span in &mut opportunity.spans {
                map(span)?;
            }
            for obligation in &mut opportunity.obligations {
                map(&mut obligation.witness)?;
                if let Some(origin) = &mut obligation.origin {
                    map(origin)?;
                }
            }
        }
        for protocol in &mut self.protocols {
            map(&mut protocol.location)?;
            map(&mut protocol.reason.location)?;
            if let Some(origin) = &mut protocol.reason.origin {
                map(origin)?;
            }
        }
        for scope in &mut self.scopes {
            map(&mut scope.location)?;
            super::model::segment_locations(&mut scope.segments, &mut *map)?;
        }
        Ok(())
    }
}
