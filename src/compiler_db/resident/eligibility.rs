//! A candidate owns its touched evidence until publication. Availability and
//! semantic rejection are different outcomes, including for producer reuse.
use super::*;
type Key = (UnitId, FunctionId);

#[derive(Debug)]
pub(super) enum Outcome {
    Accepted(Evidence),
    Rejected,
    Recompute { reason: String, scope: &'static str },
}

pub(super) fn unavailable(reason: &'static str) -> anyhow::Error {
    anyhow::anyhow!("semantic evidence unavailable: {reason}")
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Evidence {
    revision: u64,
    owners: usize,
    declarations: usize,
}
#[derive(Default)]
pub(super) struct Candidate {
    revision: u64,
    ready: Option<Evidence>,
    owners: HashMap<Key, (BodyId, bool)>,
    templates: std::collections::HashSet<Key>,
    declarations: usize,
    unchanged: bool,
}
impl Candidate {
    pub(super) fn begin(&mut self, revision: u64) {
        *self = Self {
            revision,
            ..Self::default()
        };
    }
    pub(super) fn require(&mut self, unit: UnitId, id: FunctionId, body: BodyId) {
        self.ready = None;
        self.owners.insert((unit, id), (body, false));
    }
    pub(super) fn checked(&mut self, unit: UnitId, id: FunctionId, body: BodyId) -> Result<()> {
        let entry = self
            .owners
            .get_mut(&(unit, id))
            .context("unrequested semantic evidence")?;
        anyhow::ensure!(entry.0 == body, "candidate owner changed during checking");
        entry.1 = true;
        Ok(())
    }
    pub(super) fn unchanged(&mut self) {
        self.unchanged = true;
    }
    pub(super) fn declaration(&mut self) {
        self.declarations += 1;
    }
    pub(super) fn template(&mut self, unit: UnitId, id: FunctionId) {
        self.templates.insert((unit, id));
    }
    pub(super) fn require_rechecked(
        &self,
        pending: &HashMap<UnitId, Vec<FunctionId>>,
    ) -> Result<()> {
        for (&unit, group) in pending {
            for &id in group {
                anyhow::ensure!(
                    matches!(self.owners.get(&(unit, id)), Some((_, true)))
                        || self.templates.contains(&(unit, id)),
                    "unresolved provisional body"
                );
            }
        }
        Ok(())
    }

    pub(super) fn eligible(
        &mut self,
        revision: u64,
        concrete: Option<(&EffectQueries, &ProofPatch)>,
    ) -> Result<()> {
        anyhow::ensure!(revision == self.revision, "candidate revision is stale");
        anyhow::ensure!(
            !self.owners.is_empty() || self.declarations != 0 || self.unchanged,
            "candidate has no checked semantic evidence"
        );
        anyhow::ensure!(
            self.owners.values().all(|(_, ready)| *ready),
            "incomplete candidate body evidence"
        );
        if let Some((effects, _safety)) = concrete {
            effects.proofs.borrow().validate(&effects.fields)?;
        } else {
            anyhow::ensure!(
                self.owners.is_empty(),
                "candidate safety proof is unavailable"
            );
        }
        self.ready = Some(Evidence {
            revision,
            owners: self.owners.len(),
            declarations: self.declarations,
        });
        crate::query_stats::query_cache(|| {
            serde_json::json!({"candidate_evidence":{"revision":revision,"owners":self.owners.len(),"proof":concrete.is_some()}}).to_string()
        });
        Ok(())
    }
    pub(super) fn outcome(&self, result: Result<bool>, rejected: bool) -> Outcome {
        match result {
            Ok(true) => match self.ready {
                Some(evidence) => Outcome::Accepted(evidence),
                None => Outcome::Recompute {
                    reason: "candidate was not certified for publication".into(),
                    scope: "whole project",
                },
            },
            Ok(false) if rejected => Outcome::Rejected,
            Ok(false) => Outcome::Recompute {
                reason: "candidate dependency or declaration evidence unavailable".into(),
                scope: "whole project",
            },
            Err(error) => Outcome::Recompute {
                reason: format!("{error:#}"),
                scope: "whole project",
            },
        }
    }
}

impl Evidence {
    pub(super) fn published(self) {
        crate::query_stats::query_cache(|| {
            serde_json::json!({"candidate_published":{
                "revision":self.revision,"owners":self.owners,"declarations":self.declarations
            }})
            .to_string()
        });
    }
}

impl RetainedFrontend {
    pub(super) fn require_region_owners(
        &self,
        unit: UnitId,
        identities: &[(FunctionId, BodyId)],
        forwarders: &std::collections::HashSet<FunctionId>,
        previous: &EffectQueries,
    ) -> Result<()> {
        for &(id, body) in identities {
            if forwarders.contains(&id) {
                self.forwarder_source(unit, id, previous)?;
                self.eligibility.borrow_mut().declaration();
                continue;
            }
            if self.frontend.db.effects.has_retained_body(unit, id) {
                let base = &self.frontend.db.effects;
                base.require_retained_proofs(unit)?;
                base.require_evidence(
                    unit,
                    id,
                    base.evidence_body(unit, id)
                        .context("missing accepted body identity")?,
                )?;
            }
            self.eligibility.borrow_mut().require(unit, id, body);
        }
        Ok(())
    }
}
