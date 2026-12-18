//! The verifier owns both the public definition and the private reads that
//! justified it. Readers of an opaque verified function see only its contract.
use super::*;
use crate::compiler_db::evidence::Readers;
use crate::compiler_db::ids::BodyId;
use crate::module::UnitId;
use crate::semantic::ids::FunctionId;
use anyhow::{Context, Result, ensure};

pub(crate) type Owner = (UnitId, FunctionId);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Definition,
    Contract,
}

struct Receipt {
    name: String,
    body: BodyId,
    kind: Kind,
    output: Arc<Export>,
    reads: Vec<(String, Option<String>)>,
    models: Box<[(Type, String)]>,
    status: Status,
    proof_bytes: usize,
}

// The byte limit belongs to the unit, even when its proofs were solved
// in independent fragments. Track the full logical session for admission
// and just this candidate's work for bounding speculative solver traffic.
#[derive(Default, Clone)]
pub(super) struct Charges {
    owners: im::HashSet<FunctionId>,
    total: usize,
}

impl Charges {
    fn replace(&mut self, id: FunctionId, old: usize, new: usize) {
        if self.owners.insert(id).is_some() {
            self.total -= old;
        }
        self.total += new;
    }
}

#[derive(Default, Clone)]
pub(super) struct Index {
    sessions: im::HashMap<UnitId, Charges>,
    records: im::HashMap<Owner, Arc<Receipt>>,
    names: im::HashMap<String, Owner>,
    readers: Readers<String, Owner>,
}

fn kind(f: &FunctionDecl) -> Option<Kind> {
    if has(f, EffectContractKind::Verified) {
        Some(Kind::Contract)
    } else if has(f, EffectContractKind::Pure) {
        Some(Kind::Definition)
    } else {
        None
    }
}

impl Index {
    pub(super) fn owner(&self, name: &str) -> Option<Owner> {
        self.names.get(name).copied()
    }
    pub(super) fn current(&self, name: &str, export: &Arc<Export>) -> bool {
        self.owner(name)
            .and_then(|key| self.records.get(&key))
            .is_some_and(|r| Arc::ptr_eq(&r.output, export))
    }
    fn replace(&mut self, key: Owner, receipt: Arc<Receipt>) {
        self.names.insert(receipt.name.clone(), key);
        let old = self.records.insert(key, receipt.clone());
        if receipt.kind == Kind::Contract {
            self.sessions.entry(key.0).or_default().replace(
                key.1,
                old.as_ref().map_or(0, |r| r.proof_bytes),
                receipt.proof_bytes,
            );
        }
        if let Some(old) = old {
            for (name, _) in &old.reads {
                self.readers.remove(name, &key);
            }
        }
        for (name, _) in &receipt.reads {
            self.readers.add(name.clone(), key);
        }
    }
}

impl World {
    pub(crate) fn retained(&self) -> bool {
        self.retained
    }

    pub(crate) fn fork(&self) -> Self {
        Self {
            namespaces: self.namespaces.clone(),
            catalogs: self.catalogs.clone(),
            catalog: self.catalog.clone(),
            retained: true,
            request: service::Scope::current(),
            exports: self.exports.clone(),
            dependencies: self.dependencies.clone(),
            staged_costs: self.staged_costs.clone(),
            ..Self::default()
        }
    }

    pub(crate) fn freeze(&mut self) {
        self.request = None;
        self.issued = Default::default();
        self.staged_costs = Default::default();
        self.reports = Vec::new();
        self.cache = Default::default();
        if self.dependencies.records.is_empty() {
            self.namespaces = Default::default();
        }
    }

    pub(in crate::semantic::verification) fn discharge(
        &mut self,
        f: &FunctionDecl,
        report: &Report,
        data: &DataTypes,
    ) {
        let Some(unit) = self.unit else {
            self.invalid = Some("missing verification unit".into());
            return;
        };
        let key = (
            unit,
            FunctionId::free(f.name.strip_prefix(&self.name(unit, "")).unwrap_or(&f.name)),
        );
        let Some(output) = self.exports.get(&f.name).cloned() else {
            self.invalid = Some(format!("missing verification output for {}", f.name));
            return;
        };
        let mut reads: Vec<_> = report
            .dependencies
            .iter()
            .map(|name| {
                (
                    name.clone(),
                    self.exports.get(name).map(|export| export.digest.clone()),
                )
            })
            .collect();
        if self.retained && output.error.is_some() {
            // Failed local calls also consume declaration absence. A definition
            // with no public proof must be reconstructed for the diagnostic.
            let missing: BTreeSet<_> = encode::call_names(f, data.targets)
                .filter(|name| !self.exports.contains_key(*name))
                .filter(|name| {
                    report
                        .dependencies
                        .binary_search_by(|dep| dep.as_str().cmp(name))
                        .is_err()
                })
                .collect();
            reads.extend(missing.into_iter().map(|name| (name.to_owned(), None)));
        }
        let models = data
            .roots
            .get(&f.name)
            .into_iter()
            .flatten()
            .map(|t| {
                (
                    t.clone(),
                    data.models
                        .version(t)
                        .expect("registered verification root")
                        .to_owned(),
                )
            })
            .collect();
        let receipt = Receipt {
            models,
            name: f.name.clone(),
            body: f.body.id,
            kind: kind(f).expect("verification root"),
            output,
            reads,
            status: report.status.clone(),
            proof_bytes: report.proof_bytes,
        };
        self.dependencies.replace(key, Arc::new(receipt));
        self.issued.insert(key);
    }

    /// Compare the issued set to the input declarations, independently of
    /// which proof producers happened to finish. Called before stripping ASTs.
    pub(crate) fn require_program(&self, unit: UnitId, program: &Program) -> Result<()> {
        self.require_inputs()?;

        for item in &program.items {
            let Item::Function(f) = item else { continue };
            let Some(kind) = kind(f) else { continue };
            let key = (unit, FunctionId::free(&f.name));
            ensure!(
                self.issued.contains(&key),
                "undischarged verification owner {}",
                f.name
            );
            let receipt = self
                .dependencies
                .records
                .get(&key)
                .context("missing verification producer")?;
            ensure!(
                receipt.kind == kind
                    && receipt.body == f.body.id
                    && receipt.name == self.name(unit, &f.name)
                    && self.dependencies.owner(&receipt.name) == Some(key)
                    && self
                        .exports
                        .get(&receipt.name)
                        .is_some_and(|e| Arc::ptr_eq(e, &receipt.output)),
                "mismatched verification producer for {}",
                f.name
            );
        }
        Ok(())
    }

    pub(crate) fn require_inputs(&self) -> Result<()> {
        if let Some(reason) = &self.invalid {
            anyhow::bail!("verification unavailable: {reason}");
        }
        Ok(())
    }

    pub(crate) fn issued(&self) -> bool {
        !self.issued.is_empty()
    }

    pub(crate) fn has_obligation(&self, key: Owner) -> bool {
        self.dependencies.records.contains_key(&key)
    }

    /// Apply only this solve's contributions. A changed proof with the same
    /// public digest replaces its private edges without waking public readers.
    pub(crate) fn stage(&mut self, next: &Self) -> Result<Vec<Owner>> {
        next.require_inputs()?;
        let mut dirty = std::collections::BTreeSet::new();
        let mut edges = 0;
        let mut proofs = 0;
        for key in &next.issued {
            let record = next
                .dependencies
                .records
                .get(key)
                .context("missing issued proof")?;
            proofs += usize::from(record.kind == Kind::Contract);
            let old = self
                .dependencies
                .records
                .get(key)
                .context("verification ownership changed")?;
            ensure!(
                self.dependencies.current(&old.name, &old.output)
                    && self
                        .exports
                        .get(&old.name)
                        .is_some_and(|e| Arc::ptr_eq(e, &old.output))
                    && old.body == record.body
                    && old.kind == record.kind
                    && old.name == record.name,
                "verification identity changed"
            );
            if record.kind == Kind::Contract {
                self.staged_costs.entry(key.0).or_default().replace(
                    key.1,
                    old.proof_bytes,
                    record.proof_bytes,
                );
            }
            // The version includes failure kind, cause and blocker. Even
            // at cutoff replace the producer and its private read edges.
            let changed = old.output.digest != record.output.digest;
            if changed {
                for reader in self.dependencies.readers.get(&record.name)? {
                    edges += 1;
                    dirty.insert(*reader);
                }
            }
            self.exports
                .insert(record.name.clone(), record.output.clone());
            self.dependencies.replace(*key, record.clone());
            self.issued.insert(*key);
        }
        for key in &next.issued {
            dirty.remove(key);
        }
        if !next.issued.is_empty() {
            crate::query_stats::query_cache(|| {
                serde_json::json!({"verification_delta":{
                    "definitions":next.issued.len()-proofs,"proofs":proofs,"reader_edges":edges,
                    "readers":dirty.len()
                }})
                .to_string()
            });
        }
        Ok(dirty.into_iter().collect())
    }

    /// A failed local proof can depend on the reason a helper failed,
    /// including helpers without an export. Replay only that input closure
    /// with the same verifier. Successful imports keep their modular summary.
    pub(crate) fn witness_inputs(
        &self,
        unit: UnitId,
        f: &FunctionDecl,
        mut add: impl FnMut(FunctionId),
    ) {
        let prefix = self.name(unit, "");
        let mut visit = |name: &str| {
            let local = name.strip_prefix(&prefix).unwrap_or(name);
            if !local.contains("::") {
                let key = (unit, FunctionId::free(local));
                if self
                    .dependencies
                    .records
                    .get(&key)
                    .is_none_or(|r| r.output.error.is_some())
                {
                    add(key.1);
                }
            }
        };
        if let Some(record) = self
            .dependencies
            .records
            .get(&(unit, FunctionId::free(&f.name)))
        {
            if record.output.error.is_some() {
                for (name, _) in &record.reads {
                    visit(name);
                }
            }
        } else {
            // Unannotated helpers are diagnostic inputs, never proof roots.
            for name in encode::call_names(f, None) {
                visit(name);
            }
        }
    }

    // A replay replaces the cost of every included owner. Unchanged charges
    // are checked at convergence so simultaneous edits may also release bytes.
    pub(in crate::semantic::verification) fn reserved_bytes(&self, program: &Program) -> usize {
        let Some(unit) = self.unit else { return 0 };
        let Some(staged) = self.staged_costs.get(&unit) else {
            return 0;
        };
        let prefix = self.name(unit, "");
        let mut reserved = staged.total;
        for item in &program.items {
            if let Item::Function(f) = item
                && has(f, EffectContractKind::Verified)
            {
                let id = FunctionId::free(f.name.strip_prefix(&prefix).unwrap_or(&f.name));
                if staged.owners.contains(&id) {
                    reserved -= self.dependencies.records[&(unit, id)].proof_bytes;
                }
            }
        }
        reserved
    }

    /// Exhaustion affects the remaining proof schedule, including consumers
    /// which did not read a changed export. Only then reconstruct that unit's
    /// proof roots in source order. Include local pure ancestors which can
    /// move a verified callee earlier in the verifier's postorder.
    pub(crate) fn budget_witnesses(&self) -> Result<HashMap<UnitId, Vec<FunctionId>>> {
        let mut groups = HashMap::new();
        for (unit, staged) in &self.staged_costs {
            let session = &self.dependencies.sessions[unit];
            let exhausted = solver::exceeds_limit(session.total);
            crate::query_stats::query_cache(|| {
                serde_json::json!({"verification_budget":{
                    "owners": session.owners.len(), "updated": staged.owners.len(),
                    "bytes": solver::session_bytes(session.total), "exhausted": exhausted
                }})
                .to_string()
            });
            if !exhausted {
                continue;
            }
            let mut pending: Vec<_> = session.owners.iter().copied().collect();
            let mut seen = std::collections::HashSet::new();
            let mut edges = 0;
            while let Some(id) = pending.pop() {
                if !seen.insert(id) {
                    continue;
                }
                let name = &self.dependencies.records[&(*unit, id)].name;
                for &(reader_unit, reader) in self.dependencies.readers.get(name)? {
                    edges += 1;
                    if reader_unit == *unit {
                        pending.push(reader);
                    }
                }
            }
            crate::query_stats::query_cache(|| {
                serde_json::json!({"verification_budget_replay":{
                    "roots": seen.len(), "edges": edges
                }})
                .to_string()
            });
            groups.insert(*unit, seen.into_iter().collect());
        }
        Ok(groups)
    }

    pub(crate) fn is_contract(&self, unit: UnitId, id: FunctionId) -> bool {
        self.dependencies
            .sessions
            .get(&unit)
            .is_some_and(|s| s.owners.contains(&id))
    }

    pub(crate) fn contract_owners(&self) -> HashMap<UnitId, Vec<FunctionId>> {
        self.dependencies
            .sessions
            .iter()
            .filter_map(|(&unit, session)| {
                let owners: Vec<_> = session.owners.iter().copied().collect();
                (!owners.is_empty()).then_some((unit, owners))
            })
            .collect()
    }
    pub(crate) fn require_reissued(
        &self,
        required: &HashMap<UnitId, Vec<FunctionId>>,
    ) -> Result<()> {
        for (&unit, owners) in required {
            for &id in owners {
                ensure!(self.issued.contains(&(unit, id)), "missing retried proof");
            }
        }
        Ok(())
    }
    pub(crate) fn validate_pending(
        &self,
        fields: &crate::compiler_db::resident::fields::Query,
    ) -> Result<()> {
        self.validate_records(fields, true)
    }
    pub(crate) fn validate(
        &self,
        fields: &crate::compiler_db::resident::fields::Query,
    ) -> Result<()> {
        self.validate_records(fields, false)
    }
    fn validate_records(
        &self,
        fields: &crate::compiler_db::resident::fields::Query,
        pending: bool,
    ) -> Result<()> {
        let mut reads = 0;
        for key in &self.issued {
            let record = self
                .dependencies
                .records
                .get(key)
                .context("missing verification receipt")?;
            for (ty, version) in &record.models {
                reads += 1;
                ensure!(
                    fields.valid_model(ty, version),
                    "stale verification datatype for {}",
                    record.name
                );
            }
            if record.kind == Kind::Contract {
                let session = self
                    .dependencies
                    .sessions
                    .get(&key.0)
                    .context("missing proof session")?;
                ensure!(
                    session.owners.contains(&key.1)
                        && (pending || record.proof_bytes > 0)
                        && !solver::exceeds_limit(session.total),
                    "incomplete or exhausted proof budget"
                );
                ensure!(
                    pending || record.status == Status::Proven && record.output.error.is_none(),
                    "verification did not establish the obligation"
                );
            }
            for (name, version) in &record.reads {
                reads += 1;
                ensure!(
                    self.exports.get(name).map(|e| &e.digest) == version.as_ref(),
                    "stale verification input {name}"
                );
            }
        }
        if !self.issued.is_empty() {
            crate::query_stats::query_cache(|| {
                serde_json::json!({"verification_complete":{
                    "owners":self.issued.len(),"reads":reads
                }})
                .to_string()
            });
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn lose_catalog(&mut self, unit: UnitId) {
        self.catalogs.remove(&unit);
    }

    #[cfg(test)]
    pub(crate) fn lose_reader(&mut self, name: &str, reader: Owner) {
        self.dependencies
            .readers
            .lose_reader(&name.to_owned(), &reader);
    }
}
