//! Revision-local dependence queries and suggestions over checked compiler bodies.
//! Queries never execute user code; edits require explicit transaction preparation.
mod builtins;
mod capture;
mod checked;
mod contracts;
mod cost;
pub mod extended;
mod graph;
pub mod human;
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
    module_identities: HashMap<String, String>,
    names: HashMap<String, String>,
    scopes: HashMap<String, Vec<capture::Scope>>,
    extended: bool,
    bodies: HashMap<String, capture::Body>,
    cache: HashMap<String, Report>,
    summaries: HashMap<String, graph::Summary>,
    work: Work,
    costs: cost::Estimates,
    restrictions: HashMap<String, Vec<Reason>>,
}
impl Inputs {
    pub(crate) fn capture(frontend: &crate::Frontend, snapshot: &Snapshot) -> anyhow::Result<Self> {
        let facts = checked::capture(frontend, snapshot)?;
        let capture::Captured {
            bodies,
            work,
            scoped,
            scopes,
            costs,
        } = capture::capture_mode(frontend, snapshot, Some(&facts), true)?;
        let (summaries, mut work) = graph::summaries_checked(&bodies, work, &facts);
        work.cost_nodes = costs.nodes;
        work.cost_states = costs.states;
        work.cost_steps = costs.steps;
        let restrictions = contracts::capture(snapshot, &bodies, scoped, &mut work);
        let mut module_identities = HashMap::new();
        for file in &frontend.module_graph.files {
            let path = super::source_path(&file.path)?
                .to_string_lossy()
                .into_owned();
            let package = file.symbol_module.map(|module| module.package());
            let identity = super::hash_serialized(&(
                package.as_ref().map(|p| (&p.name, &p.version, &p.revision)),
                file.module_path(),
            ))?;
            module_identities.insert(path, identity);
        }
        Ok(Self {
            module_identities,
            revision: snapshot.revision.clone(),
            names: snapshot
                .semantic
                .symbols
                .iter()
                .map(|s| (s.id.clone(), s.name.clone()))
                .collect(),
            scopes,
            extended: false,
            bodies,
            cache: HashMap::new(),
            summaries,
            costs,
            work,
            restrictions,
        })
    }
    pub(crate) fn capture_extended(
        frontend: &crate::Frontend,
        snapshot: &Snapshot,
    ) -> anyhow::Result<Self> {
        let mut inputs = Self::capture(frontend, snapshot)?;
        inputs.extended = true;
        Ok(inputs)
    }
    pub(crate) fn capture_suggestions(
        frontend: &crate::Frontend,
        snapshot: &Snapshot,
    ) -> anyhow::Result<Self> {
        Self::capture(frontend, snapshot)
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
            snapshot.matches_revision(revision)? && self.revision == snapshot.revision,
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
            report.proof_policy = if self.extended {
                "extended-v1"
            } else {
                "checked-v1"
            };
            let mut extended = extended::report(snapshot, self, function)?;
            graph::apply_joined_opportunities(&mut report, &mut extended);
            report.extended = Some(extended);
            self.cache.insert(function.to_owned(), report);
        }
        let mut report = self.cache.get(function)?.clone();
        report.present(all);
        Some(report)
    }
}
