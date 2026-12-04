//! Revision-local dependence queries and suggestions over checked compiler bodies.
//! Queries never execute user code; edits require explicit transaction preparation.
mod capture;
mod checked;
mod contracts;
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
        } = capture::capture(frontend, snapshot)?;
        let (summaries, mut work) = graph::summaries(&bodies, work);
        let restrictions = contracts::capture(snapshot, &bodies, scoped, &mut work);
        Ok(Self {
            revision: snapshot.revision.clone(),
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
        } = capture::capture_mode(frontend, snapshot, Some(&facts))?;
        let (summaries, mut work) = graph::summaries_checked(&bodies, work, &facts);
        let restrictions = contracts::capture(snapshot, &bodies, scoped, &mut work);
        Ok(Self {
            revision: snapshot.revision.clone(),
            bodies,
            cache: HashMap::new(),
            summaries,
            work,
            restrictions,
        })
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
            self.cache.insert(function.to_owned(), report);
        }
        let mut report = self.cache.get(function)?.clone();
        report.present(all);
        Some(report)
    }
}
