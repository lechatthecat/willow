//! Explicit, revision-bound measurements. This module never changes safety facts.
use super::Suggestions;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Trial {
    pub wall_ns: u64,
    pub cpu_ns: u64,
    pub peak_bytes: u64,
}
#[derive(Clone, Deserialize, Serialize)]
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
    pub fn with_profile(&mut self, profile: Profile) -> Result<()> {
        ensure!(
            profile.schema == "willow.parallel.profile.v1",
            "unsupported profile schema"
        );
        ensure!(
            profile.revision == self.revision
                && profile.compiler == self.compiler
                && profile.configuration == self.configuration,
            "stale or incompatible profile"
        );
        let indices: std::collections::HashMap<_, _> = self
            .candidates
            .iter()
            .enumerate()
            .map(|(i, c)| (c.id.clone(), i))
            .collect();
        let mut seen = HashSet::new();
        // Validate all input before mutating even the performance fields.
        for evidence in &profile.measurements {
            ensure!(
                indices.contains_key(&evidence.candidate_id),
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
        for evidence in profile.measurements {
            let candidate = &mut self.candidates[indices[&evidence.candidate_id]];
            let range = |trials: &[Trial]| {
                trials.iter().fold((u64::MAX, 0), |(lo, hi), t| {
                    (lo.min(t.wall_ns), hi.max(t.wall_ns))
                })
            };
            let original = range(&evidence.original);
            let measured = range(&evidence.candidate);
            candidate.profitability = if measured.1 < original.0 {
                "MEASURED_BENEFICIAL"
            } else if measured.0 >= original.1 {
                "MEASURED_NOT_BENEFICIAL"
            } else {
                "UNKNOWN"
            };
            candidate.profile = Some(evidence);
        }
        Ok(())
    }
}
