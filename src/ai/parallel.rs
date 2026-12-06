//! Revision-local dependence queries and suggestions over checked compiler bodies.
//! Queries never execute user code; edits require explicit transaction preparation.
mod capture;
mod checked;
mod contracts;
pub mod extended;
mod graph;
mod model;
mod regions;
pub mod suggest;
#[cfg(test)]
mod suggest_tests;
#[cfg(test)]
mod tests;
use super::Snapshot;
pub use model::*;
use std::collections::HashMap;

/// Facts belong to exactly one immutable checked revision. A new source,
/// configuration, contract, dispatch set or native assumption gets a new input
/// set; no proof cache is reused across compiler invocations.
pub struct Inputs {
    revision: String,
    names: HashMap<String, String>,
    scopes: HashMap<String, Vec<capture::Scope>>,
    extension: Option<Box<Inputs>>,
    bodies: HashMap<String, capture::Body>,
    cache: HashMap<String, Report>,
    summaries: HashMap<String, graph::Summary>,
    work: Work,
    restrictions: HashMap<String, Vec<Reason>>,
}
impl Inputs {
    pub(crate) fn capture(frontend: &crate::Frontend, snapshot: &Snapshot) -> anyhow::Result<Self> {
        let capture::Captured {
            bodies,
            work,
            scoped,
            scopes,
        } = capture::capture(frontend, snapshot)?;
        let (summaries, mut work) = graph::summaries(&bodies, work);
        let restrictions = contracts::capture(snapshot, &bodies, scoped, &mut work);
        Ok(Self {
            revision: snapshot.revision.clone(),
            names: snapshot
                .semantic
                .symbols
                .iter()
                .map(|s| (s.id.clone(), s.name.clone()))
                .collect(),
            scopes,
            extension: None,
            bodies,
            cache: HashMap::new(),
            summaries,
            work,
            restrictions,
        })
    }
    pub(crate) fn capture_suggestions(
        frontend: &crate::Frontend,
        snapshot: &Snapshot,
    ) -> anyhow::Result<Self> {
        let facts = checked::capture(frontend, snapshot)?;
        let capture::Captured {
            bodies,
            work,
            scoped,
            scopes,
        } = capture::capture_mode(frontend, snapshot, Some(&facts), true)?;
        let (summaries, mut work) = graph::summaries_checked(&bodies, work, &facts);
        let restrictions = contracts::capture(snapshot, &bodies, scoped, &mut work);
        Ok(Self {
            revision: snapshot.revision.clone(),
            names: snapshot
                .semantic
                .symbols
                .iter()
                .map(|s| (s.id.clone(), s.name.clone()))
                .collect(),
            scopes,
            extension: None,
            bodies,
            cache: HashMap::new(),
            summaries,
            work,
            restrictions,
        })
    }
    pub(crate) fn capture_extended(
        frontend: &crate::Frontend,
        snapshot: &Snapshot,
    ) -> anyhow::Result<Self> {
        let capture::Captured {
            bodies,
            work,
            scoped,
            scopes,
        } = capture::capture_mode(frontend, snapshot, None, true)?;
        let (summaries, mut work) = graph::summaries(&bodies, work);
        let restrictions = contracts::capture(snapshot, &bodies, scoped, &mut work);
        Ok(Self {
            revision: snapshot.revision.clone(),
            names: snapshot
                .semantic
                .symbols
                .iter()
                .map(|s| (s.id.clone(), s.name.clone()))
                .collect(),
            bodies,
            cache: HashMap::new(),
            summaries,
            work,
            restrictions,
            scopes,
            extension: Some(Box::new(Self::capture_suggestions(frontend, snapshot)?)),
        })
    }
    /// Revision-bound batch over resolved callable IDs. Indexed lookup and the
    /// same per-body report cache avoid rescanning declarations per request.
    pub fn report_batch(
        &mut self,
        snapshot: &Snapshot,
        revision: &str,
        functions: &[String],
        all: bool,
    ) -> anyhow::Result<Vec<Option<Report>>> {
        anyhow::ensure!(
            revision == snapshot.revision && self.revision == snapshot.revision,
            "stale parallel batch revision"
        );
        anyhow::ensure!(
            !functions.is_empty() && functions.len() <= 256,
            "parallel batch requires 1..=256 resolved callable IDs"
        );
        Ok(functions
            .iter()
            .map(|function| self.report(snapshot, function, all))
            .collect())
    }
    pub fn report(&mut self, snapshot: &Snapshot, function: &str, all: bool) -> Option<Report> {
        if self.revision != snapshot.revision {
            return None;
        }
        if !self.cache.contains_key(function) {
            let body = self.bodies.get(function)?;
            if !body.selectable {
                return None;
            }
            let mut report = graph::report(body, &self.summaries, self.work.clone());
            contracts::apply(&mut report, self.restrictions.get(function));
            if let Some(inputs) = &mut self.extension {
                report.proof_policy = "extended-v1";
                report.extended = Some(extended::report(
                    snapshot,
                    inputs,
                    &self.scopes,
                    &self.summaries,
                    &report.segments,
                    function,
                )?);
            }
            self.cache.insert(function.to_owned(), report);
        }
        let mut report = self.cache.get(function)?.clone();
        report.present(all);
        Some(report)
    }
}
