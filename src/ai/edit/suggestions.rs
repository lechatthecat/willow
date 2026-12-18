//! Compiler-generated suggestions retain their proof identity through every
//! transaction stage. Generic edits keep their existing validation policy.
use super::*;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Provenance {
    revision: String,
    candidate_ids: Vec<String>,
}

impl Workspace {
    /// Explicitly prepare proven parallel candidates. Analysis and rendering
    /// share the same immutable original snapshot; sources remain unchanged.
    pub fn prepare_parallel(
        &self,
        entry: &Path,
        project: bool,
        revision: String,
        candidate_ids: Vec<String>,
        format: ChangeFormat,
        emitter: &mut dyn DiagnosticEmitter,
    ) -> Result<serde_json::Value> {
        self.ensure_recovered()?;
        let entry = fs::canonicalize(entry)?;
        let (snapshot, mut inputs) = self.parallel_original(&entry, project, emitter)?;
        let request = super::super::parallel::suggest::prepare_request(
            &snapshot,
            &mut inputs,
            &candidate_ids,
            &revision,
        )?;
        // The caller may name the workspace revision; the plan records the
        // snapshot's own revision, which later reproofs compare against.
        let revision = snapshot.revision.clone();
        let preview = self.prepare_input(
            &entry,
            project,
            (request, snapshot),
            format,
            Some(Provenance {
                revision,
                candidate_ids,
            }),
        )?;
        Ok(serde_json::to_value(preview)?)
    }

    fn parallel_original(
        &self,
        entry: &Path,
        project: bool,
        emitter: &mut dyn DiagnosticEmitter,
    ) -> Result<(Snapshot, super::super::parallel::Inputs)> {
        let relative = entry
            .strip_prefix(&self.root)
            .context("entry outside workspace")?
            .to_str()
            .context("non UTF-8 entry")?;
        self.file(relative)?;
        CompilerSession::new(
            entry.to_str().context("non UTF-8 entry")?,
            "",
            &CompilerOptions::debug(),
            project.then(|| self.root.clone()),
        )
        .suggest_parallel_with_emitter(emitter)
    }

    /// Run before cold validation and again before any apply write. A validated
    /// flag or a matching serialized digest alone never substitutes for proof.
    pub(super) fn reprove_parallel(
        &self,
        plan: &Plan,
        emitter: &mut dyn DiagnosticEmitter,
    ) -> Result<()> {
        let Some(provenance) = &plan.parallel_suggestion else {
            return Ok(());
        };
        ensure!(
            provenance.revision == plan.revision,
            "parallel suggestion revision mismatch"
        );
        let entry = self.root.join(&plan.entry);
        let (snapshot, mut inputs) = self.parallel_original(&entry, plan.project, emitter)?;
        let request = super::super::parallel::suggest::prepare_request(
            &snapshot,
            &mut inputs,
            &provenance.candidate_ids,
            &provenance.revision,
        )?;
        let context = snapshot
            .edit_context
            .as_ref()
            .context("parallel reproof requires live analysis inputs")?;
        context.verify_edit(&entry, &self.root, plan.project)?;
        ensure!(snapshot.revision == plan.revision, "stale parallel proof");
        let mut sources = BTreeMap::new();
        for (path, digest) in &snapshot.sources {
            if verified_bundled_source(path, digest)? {
                continue;
            }
            let relative = Path::new(path)
                .strip_prefix(&self.root)
                .context("parallel proof imported an external source")?
                .to_str()
                .context("non UTF-8 source")?;
            ensure!(
                plan.inputs.get(relative) == Some(digest),
                "parallel proof input changed: {relative}"
            );
            let source = fs::read_to_string(self.file(relative)?)?;
            ensure!(hash(&source) == *digest, "source changed during reproof");
            sources.insert(relative.to_owned(), source);
        }
        let (changes, _) = structured_changes(&snapshot, &self.root, &sources, request.operations)?;
        ensure!(
            changes.len() == plan.changes.len()
                && changes.iter().zip(&plan.changes).all(|(actual, expected)| {
                    actual.path == expected.path
                        && actual.before == expected.before
                        && actual.after == expected.after
                        && actual.offsets == expected.offsets
                }),
            "parallel suggestion transformation no longer matches prepared edit"
        );
        context.verify_files()?;
        self.current(plan)
    }

    /// Preserve original physical identities while compiling exactly the
    /// sandbox bytes. This is the same bounded overlay used by edit.verify;
    /// relocating a project changes its compatibility identity even when all
    /// source text is equal. A fresh CompilerSession still performs cold checks.
    pub(super) fn parallel_overlay(
        &self,
        plan: &Plan,
    ) -> Result<Option<crate::compiler_db::captured::SourceOverlay>> {
        if plan.parallel_suggestion.is_none() {
            return Ok(None);
        }
        let modules = plan
            .verification_modules
            .as_ref()
            .context("parallel edit is missing its source inventory")?;
        Ok(Some(
            crate::compiler_db::captured::SourceOverlay::with_inventory(
                plan.changes
                    .iter()
                    .map(|change| (self.root.join(&change.path), change.after.clone()))
                    .collect(),
                Some(crate::compiler_db::captured::OverlayInventory {
                    root: self.root.clone(),
                    files: plan
                        .inputs
                        .keys()
                        .map(|path| self.root.join(path))
                        .collect(),
                    modules: modules
                        .iter()
                        .map(|(name, path)| (name.clone(), self.root.join(path)))
                        .collect(),
                }),
            ),
        ))
    }

    pub(super) fn validate_parallel_result(
        &self,
        id: &str,
        plan: &Plan,
        checked: &Snapshot,
    ) -> Result<Option<super::super::verify::Report>> {
        if plan.parallel_suggestion.is_none() {
            return Ok(None);
        }
        let expected = plan
            .verification_baseline
            .as_deref()
            .context("parallel edit is missing its verification baseline")?;
        let before = super::super::verify::Baseline::load(
            &self.directory.join(format!("{id}.baseline.json")),
        )?;
        ensure!(
            before.revision() == expected,
            "transaction baseline mismatch"
        );
        let context = checked
            .edit_context
            .as_ref()
            .context("parallel validation requires live analysis inputs")?;
        let after =
            super::super::verify::Baseline::from_snapshot(checked, context.diagnostics.clone())?;
        reject_added_warnings(before.diagnostics(), after.diagnostics())?;
        let report = before.compare(&after)?;
        ensure!(
            report.complete,
            "parallel validation evidence is incomplete"
        );
        ensure!(
            report.signatures.is_empty(),
            "parallel edit changed a declaration or protected contract"
        );
        ensure!(
            report.effects.new_e2604.is_empty() && report.effects.newly_invalid_joins.is_empty(),
            "parallel edit introduced an invalid wait or task join"
        );
        // Task creation/join legitimately changes inferred allocation/wait
        // bounds. The exact rewrite proof and compiler contract checks govern
        // compatibility; expose the complete effect/caller delta for review.
        Ok(Some(report))
    }
}

fn reject_added_warnings(
    before: &[super::super::verify::DiagnosticFact],
    after: &[super::super::verify::DiagnosticFact],
) -> Result<()> {
    // Baseline projection normalizes paths. Source anchors survive offset
    // changes; a multiset preserves duplicate warnings rather than letting one
    // existing warning excuse arbitrarily many new occurrences.
    fn key(fact: &super::super::verify::DiagnosticFact) -> (&str, &str, Vec<(&str, &str)>) {
        (
            &fact.code,
            &fact.message,
            fact.locations
                .iter()
                .map(|site| (site.path.as_str(), site.anchor.as_str()))
                .collect(),
        )
    }
    let mut counts = std::collections::HashMap::new();
    for fact in before.iter().filter(|fact| fact.severity == "warning") {
        *counts.entry(key(fact)).or_insert(0usize) += 1;
    }
    for fact in after.iter().filter(|fact| fact.severity == "warning") {
        let remaining = counts.get_mut(&key(fact));
        ensure!(
            remaining.as_ref().is_some_and(|count| **count > 0),
            "parallel edit introduced warning {}: {}",
            fact.code,
            fact.message
        );
        *remaining.expect("checked warning count") -= 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::verify::{DiagnosticFact, Site};

    fn warning(start: usize, anchor: &str) -> DiagnosticFact {
        DiagnosticFact {
            code: "W0001".into(),
            severity: "warning".into(),
            message: "unused binding".into(),
            locations: vec![Site {
                path: "main.wi".into(),
                owner: None,
                anchor: anchor.into(),
                start,
                end: start + 1,
            }],
            undetermined: false,
            invalid_join: false,
            purity_obligation: false,
        }
    }

    #[test]
    fn parallel_warning_gate_preserves_offsets_and_counts_occurrences() {
        let old = warning(10, "binding");
        let moved = warning(100, "binding");
        assert!(
            reject_added_warnings(std::slice::from_ref(&old), std::slice::from_ref(&moved)).is_ok()
        );
        assert!(
            reject_added_warnings(std::slice::from_ref(&old), &[moved.clone(), moved]).is_err()
        );
        assert!(reject_added_warnings(&[old], &[warning(100, "new binding")]).is_err());
        assert!(reject_added_warnings(&[warning(10, "binding")], &[]).is_ok());
    }

    #[test]
    fn parallel_provenance_is_bound_without_changing_legacy_plan_hashes() {
        let mut plan = Plan {
            version: 1,
            compiler: "compiler".into(),
            configuration: "options".into(),
            entry: "main.wi".into(),
            project: false,
            revision: "base".into(),
            inputs: BTreeMap::new(),
            changes: Vec::new(),
            state: PlanState::Prepared,
            candidate: String::new(),
            verification_baseline: None,
            verification_modules: None,
            parallel_suggestion: None,
            absent: Vec::new(),
            work: EditWork::default(),
        };
        let legacy = candidate(&plan).unwrap();
        let serialized = serde_json::to_value(&plan).unwrap();
        assert!(serialized.get("parallel_suggestion").is_none());
        assert_eq!(
            candidate(&serde_json::from_value(serialized).unwrap()).unwrap(),
            legacy
        );
        plan.parallel_suggestion = Some(Provenance {
            revision: "base".into(),
            candidate_ids: vec!["first".into()],
        });
        let first = candidate(&plan).unwrap();
        assert_ne!(first, legacy);
        plan.parallel_suggestion.as_mut().unwrap().candidate_ids[0] = "second".into();
        assert_ne!(candidate(&plan).unwrap(), first);
        plan.parallel_suggestion.as_mut().unwrap().revision = "changed".into();
        assert_ne!(candidate(&plan).unwrap(), first);
    }

    #[test]
    fn parallel_edit_reproof_rejects_rehashed_provenance_and_transform_changes() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        const SOURCE: &str = "fn id(x:i64)->i64{return x;} fn main(){let a=id(1);let b=id(2);println(a);println(b);}";
        for attack in ["ids", "transform", "apply"] {
            let root = std::env::temp_dir().join(format!(
                "willow-parallel-reproof-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            let fixture = Fixture(fs::canonicalize(root).unwrap());
            let entry = fixture.0.join("main.wi");
            fs::write(&entry, SOURCE).unwrap();
            let workspace = Workspace::open(&fixture.0).unwrap();
            let mut emitter = crate::diagnostics::HumanEmitter;
            let (snapshot, mut inputs) = workspace
                .parallel_original(&entry, false, &mut emitter)
                .unwrap();
            let report = crate::ai::parallel::suggest::query(&snapshot, &mut inputs, None).unwrap();
            let ids = report
                .candidates
                .iter()
                .filter(|candidate| candidate.edit_available)
                .map(|candidate| candidate.id.clone())
                .collect();
            let preview = workspace
                .prepare_parallel(
                    &entry,
                    false,
                    report.revision,
                    ids,
                    ChangeFormat::Full,
                    &mut emitter,
                )
                .unwrap();
            let transaction = preview["transaction"].as_str().unwrap();
            if attack == "apply" {
                workspace.validate(transaction, &mut emitter).unwrap();
            }
            let mut plan = workspace.load(transaction).unwrap();
            if attack == "transform" {
                plan.changes[0].after.push_str("\n// altered transform");
                fs::write(
                    workspace
                        .directory
                        .join(transaction)
                        .join(&plan.changes[0].path),
                    &plan.changes[0].after,
                )
                .unwrap();
            } else {
                plan.parallel_suggestion.as_mut().unwrap().candidate_ids =
                    vec!["not-proven".into()];
            }
            // Deliberately recompute the ordinary integrity digest: this must
            // still fail compiler proof, not merely the serialization guard.
            plan.candidate = candidate(&plan).unwrap();
            workspace.store(transaction, &plan).unwrap();
            let error = if attack == "apply" {
                workspace.apply(transaction, &mut emitter)
            } else {
                workspace.validate(transaction, &mut emitter)
            }
            .unwrap_err()
            .to_string();
            assert!(
                error.contains(if attack == "transform" {
                    "transformation no longer matches"
                } else {
                    "unknown or stale candidate"
                }),
                "{attack}: {error}"
            );
            assert_eq!(fs::read_to_string(&entry).unwrap(), SOURCE);
            assert!(!workspace.directory.join("active").exists());
        }
    }
}
