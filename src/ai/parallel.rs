//! Read-only, revision-local dependence queries over checked compiler bodies.
//! No parser, native execution, or source-editing facility is used here.
mod capture;
mod contracts;
mod graph;
mod model;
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
