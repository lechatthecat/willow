//! Explicit, revision-bound measurements. This module never changes safety facts.
use super::Suggestions;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Trial {
    pub wall_ns: u64,
    pub cpu_ns: u64,
    pub peak_bytes: u64,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    pub candidate_id: String,
    pub workload: String,
    pub provenance: String,
    pub workers: u32,
    pub settings: BTreeMap<String, String>,
    pub original: Vec<Trial>,
    pub candidate: Vec<Trial>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub schema: String,
    pub revision: String,
    pub compiler: String,
    pub configuration: String,
    pub measurements: Vec<Evidence>,
}
impl Suggestions {
    /// `workspace_revision` is the revision the command output reports; a
    /// profile may name it or the snapshot's own revision.
    pub fn with_profile(&mut self, profile: Profile, workspace_revision: &str) -> Result<()> {
        let indices: std::collections::HashMap<_, _> = self
            .candidates
            .iter()
            .enumerate()
            .map(|(i, c)| (c.id.clone(), i))
            .collect();
        profile.validate(
            [&self.revision, workspace_revision],
            &self.compiler,
            &self.configuration,
            indices.keys().map(String::as_str).collect(),
        )?;
        for evidence in profile.measurements {
            let candidate = &mut self.candidates[indices[&evidence.candidate_id]];
            candidate.profitability = evidence.profitability();
            candidate.profile = Some(evidence);
        }
        Ok(())
    }
}

impl Profile {
    pub(crate) fn validate(
        &self,
        revisions: [&str; 2],
        compiler: &str,
        configuration: &str,
        known: HashSet<&str>,
    ) -> Result<()> {
        ensure!(
            self.schema == "willow.parallel.profile.v1",
            "unsupported profile schema"
        );
        ensure!(
            revisions.contains(&self.revision.as_str())
                && self.compiler == compiler
                && self.configuration == configuration,
            "stale or incompatible profile"
        );
        let mut seen = HashSet::new();
        // Validate all input before mutating even the performance fields.
        for evidence in &self.measurements {
            ensure!(
                known.contains(evidence.candidate_id.as_str()),
                "unknown profile candidate"
            );
            ensure!(
                seen.insert(&evidence.candidate_id),
                "duplicate profile candidate"
            );
            ensure!(
                evidence.workers > 0
                    && !evidence.workload.trim().is_empty()
                    && !evidence.provenance.trim().is_empty()
                    && !evidence.settings.is_empty(),
                "profile provenance/settings missing"
            );
            ensure!(
                evidence.original.len() >= 3 && evidence.original.len() == evidence.candidate.len(),
                "profile requires at least three paired trials with identical settings"
            );
            ensure!(
                evidence
                    .original
                    .iter()
                    .chain(&evidence.candidate)
                    .all(|t| t.wall_ns > 0 && t.cpu_ns > 0 && t.peak_bytes > 0),
                "profile costs must be positive"
            );
        }
        Ok(())
    }
}
impl Evidence {
    pub(crate) fn profitability(&self) -> &'static str {
        let range = |trials: &[Trial]| {
            trials.iter().fold((u64::MAX, 0), |(lo, hi), t| {
                (lo.min(t.wall_ns), hi.max(t.wall_ns))
            })
        };
        let original = range(&self.original);
        let measured = range(&self.candidate);
        if measured.1 < original.0 {
            "MEASURED_BENEFICIAL"
        } else if measured.0 >= original.1 {
            "MEASURED_NOT_BENEFICIAL"
        } else {
            "UNKNOWN"
        }
    }
}
