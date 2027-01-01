//! Opt-in v2 policy layer; all v1 callers retain their original report and codes.
#[path = "semantic_diff_modular.rs"]
mod modular_capture;
use super::*;
use crate::semantic::verification::{self, ProofCache, comparison};
use std::path::PathBuf;
#[derive(Default)]
pub struct Policy {
    pub protected_base: Option<String>,
    pub approval_evidence: Option<PathBuf>,
    pub approval_verifier: Option<PathBuf>,
    pub write_lock: bool,
}
#[derive(Debug, Clone, Serialize)]
pub struct ApprovalBinding {
    pub base_tree: String,
    pub normalization: String,
    pub protected_commit: String,
    pub protected_contracts: String,
    pub protected_lock_present: bool,
    pub target_contracts: String,
    pub target_lock_present: bool,
    pub target_tree: String,
}
#[derive(Debug, Clone, Copy, Serialize)]
pub enum ContractStatus {
    #[serde(rename = "contract_changed")]
    Changed,
    #[serde(rename = "contract_digest_unchanged")]
    DigestUnchanged,
}
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    ApprovalVerified,
    ApprovalRequired,
    NotRequired,
}
impl ApprovalStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ApprovalVerified => "approval_verified",
            Self::ApprovalRequired => "approval_required",
            Self::NotRequired => "not_required",
        }
    }
}
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SpecificationProvenance {
    ApprovedByPolicy,
    Unverified,
}
impl SpecificationProvenance {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ApprovedByPolicy => "APPROVED_BY_POLICY",
            Self::Unverified => "UNVERIFIED",
        }
    }
}
#[derive(Debug, Clone, Serialize)]
pub struct ApprovalEvidence {
    pub approval_status: ApprovalStatus,
    pub binding: Option<ApprovalBinding>,
    pub contract_status: ContractStatus,
    pub semantic_dependencies_changed: bool,
    pub specification_provenance: SpecificationProvenance,
}
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ManifestChange {
    Removed,
    Added,
    Unchanged,
    Unknown,
}
#[derive(Debug, Clone, Serialize)]
pub struct LockManifest {
    pub change: ManifestChange,
    pub protected_present: Option<bool>,
    pub target_present: bool,
}
#[derive(Debug, Clone, Serialize)]
pub struct CacheWork {
    pub hits: usize,
    pub misses: usize,
    pub scope: &'static str,
}
#[derive(Debug, Serialize)]
pub struct VerificationEvidence {
    pub base: Vec<verification::Report>,
    pub source_path: PathBuf,
    pub target: Vec<verification::Report>,
}
#[derive(Debug, Clone, Serialize)]
pub struct EffectEvidence {
    pub changes: Vec<SymbolChange>,
    pub summary: ReportSummary,
}
#[derive(Debug, Default, Serialize)]
pub struct ContractSummary {
    #[serde(flatten)]
    pub semantic: ReportSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval: Option<ApprovalEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comparison_work: Option<comparison::ComparisonWork>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contracts_lock: Option<comparison::Lock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effects: Option<EffectEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock_manifest: Option<LockManifest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proof_cache: Option<CacheWork>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification: Option<VerificationEvidence>,
}
impl SummaryCounts for ContractSummary {
    fn contract_violations(&self) -> usize {
        self.semantic.contract_violations()
    }
    fn policy_violations(&self) -> usize {
        self.semantic.policy_violations()
    }
}
pub type Report = SemanticDiff<comparison::ComparisonChange, ContractSummary>;

impl Report {
    /// Human summary does not serialize proof trees or duplicate effect evidence.
    /// --explain retains the complete pretty-printed v4 report in the CLI.
    pub fn human_summary(&self) -> String {
        let changes = self
            .summary
            .effects
            .as_ref()
            .map_or(&[][..], |effects| effects.changes.as_slice());
        let mut names = text::Names::new(
            changes,
            self.changes.iter().map(|c| c.symbol.as_str()),
            &self.display_names,
            &self.summary.semantic.human_names,
        );
        names.resolve(changes, &self.summary.semantic, &self.display_names);
        let mut text = format!(
            "Semantic verification: {}\nContract comparisons: {}; effect changes: {}\n",
            self.status,
            self.changes.len(),
            changes.len()
        );
        text.push_str(&text::changes(changes, &names, &self.human_locations));
        if let Some(approval) = &self.summary.approval {
            text.push_str(&format!(
                "Approval: {}; specification provenance: {}\n",
                approval.approval_status.as_str(),
                approval.specification_provenance.as_str()
            ));
        }
        for change in &self.changes {
            text.push_str(&format!(
                "{}: contract {}; implementation verified={}\n",
                names.get(&change.symbol),
                change.contract_preserved.as_str(),
                change.implementation_verified
            ));
            for reason in &change.unknown_reasons {
                text.push_str(&format!("  Unknown: {reason}\n"));
            }
        }
        text::summary(
            &mut text,
            &self.summary.semantic,
            &names,
            &self.display_names,
        );
        text
    }
}

pub fn incomplete(reason: String) -> Report {
    let original = SemanticDiff::incomplete(reason);
    SemanticDiff {
        display_names: original.display_names,
        human_locations: Default::default(),
        schema: "willow.semantic-diff.v4",
        status: original.status,
        base: original.base,
        target: original.target,
        changes: vec![],
        summary: ContractSummary {
            semantic: original.summary,
            ..Default::default()
        },
    }
}

fn verification_options() -> verification::Options {
    verification::Options {
        artifacts: None,
        ..Default::default()
    }
}

pub(super) fn capture(
    inputs: &tree::Tree,
    entry: &Path,
    cache: &mut ProofCache,
) -> Result<comparison::Snapshot> {
    let source = std::str::from_utf8(
        inputs
            .get(entry.to_str().context("UTF-8 entry")?)
            .context("entry missing")?,
    )?;
    let tokens = crate::lexer::Lexer::new(source)
        .tokenize()
        .map_err(|e| anyhow::anyhow!("lex failed: {e:?}"))?;
    let (program, errors) = crate::parser::Parser::new(tokens).parse();
    ensure!(errors.is_empty(), "contract input parsing failed");
    if !program.imports.is_empty() || inputs.contains_key("project.toml") {
        return modular_capture::capture(inputs, entry, cache);
    }
    let mut snapshot = comparison::capture(program, &verification_options(), cache);
    for item in &snapshot.program.items {
        if let crate::parser::ast::Item::Function(f) = item {
            snapshot.source_symbols.insert(
                format!(
                    "{}::function::{}",
                    entry.to_string_lossy().replace('\\', "/"),
                    f.name
                ),
                f.name.clone(),
            );
        }
    }
    Ok(snapshot)
}
fn consistent(inputs: &tree::Tree, actual: &comparison::Lock) -> Result<bool> {
    inputs
        .get("contracts.lock")
        .map(|bytes| serde_json::from_slice::<comparison::Lock>(bytes).map(|l| l == *actual))
        .transpose()
        .map(|v| v.unwrap_or(true))
        .map_err(Into::into)
}
/// The caller supplies a trusted verifier executable, never project config.
/// Trust comes from that verifier authenticating the evidence and protected
/// revision, not from environment variables or the executable's location alone.
/// Its exact JSON response must bind the complete request and approve it.
fn approval(policy: &Policy, root: &Path, binding: &impl Serialize) -> Result<bool> {
    let (Some(verifier), Some(evidence)) = (&policy.approval_verifier, &policy.approval_evidence)
    else {
        return Ok(false);
    };
    let verifier = std::fs::canonicalize(verifier)?;
    ensure!(
        !verifier.starts_with(root),
        "approval verifier must be outside the editable workspace"
    );
    let evidence = std::fs::canonicalize(evidence)?;
    ensure!(
        std::fs::metadata(&evidence)?.len() <= 65536,
        "approval evidence exceeds limit"
    );
    let child = shared_child::SharedChild::spawn(
        std::process::Command::new(verifier)
            .arg(&evidence)
            .arg(serde_json::to_string(binding)?)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null()),
    )?;
    let output = child.take_stdout().context("approval verifier output")?;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        use std::io::Read;
        let mut bytes = Vec::new();
        let result = output.take(65537).read_to_end(&mut bytes).map(|_| bytes);
        let _ = tx.send(result);
    });
    let status = wait_for_approval(&child)?;
    ensure!(status.success(), "approval verifier rejected evidence");
    let bytes = rx
        .recv_timeout(std::time::Duration::from_secs(1))
        .context("approval verifier output unavailable")??;
    ensure!(
        bytes.len() <= 65536,
        "approval verifier output exceeds limit"
    );
    let response: Value = serde_json::from_slice(&bytes)?;
    Ok(response
        == json!({"schema":"willow.contract-approval.v1","approved":true,"binding":binding}))
}
// SharedChild permits a blocking wait and timeout kill concurrently without PID
// reuse races. Disable its optional SIGCHLD timeout machinery: a scoped waiter
// needs no process-wide signal handler and is joined on every return path.
fn wait_for_approval(child: &shared_child::SharedChild) -> Result<std::process::ExitStatus> {
    std::thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let waiter = std::thread::Builder::new().spawn_scoped(scope, move || {
            let _ = tx.send(child.wait());
        });
        if let Err(error) = waiter {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error.into());
        }
        match rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(status) => Ok(status?),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                anyhow::bail!("approval verifier timed out");
            }
        }
    })
}

fn dependencies_changed(base: &comparison::Lock, target: &comparison::Lock) -> bool {
    base.functions.len() != target.functions.len()
        || base.functions.iter().zip(&target.functions).any(
            |((name, digest), (other_name, other_digest))| {
                name != other_name || digest.semantics != other_digest.semantics
            },
        )
}

pub fn verify(options: &Options, policy: &Policy) -> Result<Report> {
    Ok(transaction(options, policy, None)?.0)
}
fn render(report: &Report, format: Option<Format>) -> Result<Option<String>> {
    format
        .map(|f| {
            Ok(match f {
                Format::Json => format!("{}\n", serde_json::to_string(report)?),
                Format::Explain => format!("{}\n", serde_json::to_string_pretty(report)?),
                Format::Text => report.human_summary(),
            })
        })
        .transpose()
}
pub(super) fn rendered(
    options: &Options,
    policy: &Policy,
    format: Format,
) -> Result<(String, i32)> {
    let (report, output) = transaction(options, policy, Some(format))?;
    Ok((output.expect("rendered contracts"), report.exit_code()))
}
fn aborted(format: Option<Format>) -> Result<(Report, Option<String>)> {
    let report = incomplete("verification evidence changed before publication".into());
    let bytes = render(&report, format)?;
    Ok((report, bytes))
}
#[derive(Debug)]
struct Stale;
impl std::fmt::Display for Stale {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("unstable verification inputs")
    }
}
impl std::error::Error for Stale {}

fn without_lock(tree: &tree::Tree) -> tree::Tree {
    let mut tree = tree.clone();
    tree.remove("contracts.lock");
    tree
}

fn protected_effects_lost(
    options: &Options,
    protected: &tree::Tree,
    before: &tree::Tree,
    target: &tree::Tree,
    report: &super::SemanticDiff,
    uncertainty: &mut Vec<String>,
) -> Result<bool> {
    if protected == before {
        return Ok(super::lost_effect_contracts(report) != 0);
    }
    let effects =
        super::verify_effects_in(options, &without_lock(protected), &without_lock(target))?;
    uncertainty.extend(effects.summary.contract_uncertainty());
    Ok(super::lost_effect_contracts(&effects) != 0)
}

fn capture_distinct(
    protected: &tree::Tree,
    before: &tree::Tree,
    entry: &Path,
    cache: &mut ProofCache,
) -> Result<Option<comparison::Snapshot>> {
    if protected == before {
        Ok(None)
    } else {
        capture(protected, entry, cache).map(Some)
    }
}

fn transaction(
    options: &Options,
    policy: &Policy,
    format: Option<Format>,
) -> Result<(Report, Option<String>)> {
    let request = verification::service::Scope::begin();
    let root = std::fs::canonicalize(&options.root)?;
    let object = tree::resolve_base(&root, &options.base)?;
    let before = tree::base_inputs(&root, &object, true)?;
    let original = tree::lock_identity(&root)?;
    let target = tree::target_inputs(&root, true)?;
    let before_digest = hash_serialized(&before)?;
    let target_digest = hash_serialized(&target)?;
    let entry = resolve_entry(options, &before)?;
    ensure!(
        entry == resolve_entry(options, &target)?,
        "contract analysis scope changed"
    );
    let mut cache = ProofCache::default();
    let a = capture(&before, &entry, &mut cache)?;
    let b = capture(&target, &entry, &mut cache)?;
    let compared = comparison::compare_typed(&a, &b, &verification_options());
    // Preserve effect policy coverage in v2 as well as the unchanged v1 entry point.
    let mut report =
        super::verify_effects_in(options, &without_lock(&before), &without_lock(&target))?;
    super::behavior::apply_comparison(options, &a, &compared, &mut report);
    ensure!(
        report
            .base
            .as_ref()
            .map(|revision| revision.digest.as_str())
            == Some(hash_serialized(&without_lock(&before))?.as_str())
            && report
                .target
                .as_ref()
                .map(|revision| revision.digest.as_str())
                == Some(hash_serialized(&without_lock(&target))?.as_str()),
        "effect and contract snapshots differ"
    );
    let mut uncertainty = report.summary.contract_uncertainty();
    uncertainty.extend(compared.uncertainty);
    let mut approved = false;
    let mut changed = true;
    let mut contract_changed = true;
    let mut semantic_dependencies_changed = true;
    let mut protected_lock_present = None;
    let target_lock_present = target.contains_key("contracts.lock");
    let mut binding = None;
    if let Some(commit) = &policy.protected_base {
        let commit = tree::protected_commit(&root, commit)?;
        let protected_inputs = tree::base_inputs(&root, &commit, true)?;
        ensure!(
            entry == resolve_entry(options, &protected_inputs)?,
            "protected analysis scope changed"
        );
        let protected_capture = capture_distinct(&protected_inputs, &before, &entry, &mut cache)?;
        let protected = protected_capture.as_ref().unwrap_or(&a);
        if !consistent(&protected_inputs, &protected.lock)? {
            uncertainty.push("protected contracts.lock does not match analyzed contracts".into());
        }
        uncertainty.extend(protected.errors.iter().cloned());
        let manifest_present = protected_inputs.contains_key("contracts.lock");
        protected_lock_present = Some(manifest_present);
        let effects_lost = protected_effects_lost(
            options,
            &protected_inputs,
            &before,
            &target,
            &report,
            &mut uncertainty,
        )?;
        contract_changed = protected.lock != b.lock || effects_lost;
        semantic_dependencies_changed =
            dependencies_changed(&protected.approval_lock, &b.approval_lock);
        // Optional bootstrapping does not authorize removal of a protected manifest.
        changed = effects_lost
            || protected.approval_lock != b.approval_lock
            || (manifest_present && !target_lock_present);
        let request = ApprovalBinding {
            protected_commit: commit,
            base_tree: before_digest.clone(),
            target_tree: target_digest.clone(),
            protected_contracts: protected.lock.digest(),
            target_contracts: b.lock.digest(),
            normalization: b.lock.normalization.clone(),
            protected_lock_present: manifest_present,
            target_lock_present,
        };
        if !verification::service::Scope::current()
            .expect("contract transaction")
            .receipt()
            .usable()
        {
            return aborted(format);
        }
        match approval(policy, &root, &request) {
            Ok(v) => approved = v && protected.errors.is_empty() && b.errors.is_empty(),
            Err(e) => uncertainty.push(format!("approval evidence: {e:#}")),
        }
        binding = Some(request);
    } else {
        uncertainty.push("protected baseline unavailable".into());
    }
    if !consistent(&target, &b.lock)? {
        uncertainty.push("local contracts.lock does not match analyzed contracts".into());
    }
    if !consistent(&before, &a.lock)? {
        uncertainty.push("base contracts.lock does not match analyzed contracts".into());
    }
    let violations = report.summary.contract_violations() + compared.contract_violations;
    let policy_violations = report.summary.policy_violations() + usize::from(changed && !approved);
    let status = if uncertainty.is_empty() {
        ReportStatus::Complete
    } else {
        ReportStatus::Incomplete
    };
    let lock = if policy.write_lock {
        ensure!(
            b.errors.is_empty(),
            "cannot write a lock for invalid inputs"
        );
        Some(format!("{}\n", serde_json::to_string_pretty(&b.lock)?))
    } else {
        None
    };
    let mut summary = report.summary.clone();
    summary.contract_violations = Some(violations);
    summary.policy_violations = Some(policy_violations);
    summary.uncertainty = uncertainty;
    summary.contract_diagnostic_positions.clear();
    comparison_display_names(&mut report.display_names, &a, &b, &compared.changes);
    let report = SemanticDiff {
        display_names: report.display_names,
        human_locations: report.human_locations,
        schema: "willow.semantic-diff.v4",
        status,
        base: Some(RevisionDescription {
            revision: options.base.clone(),
            digest: before_digest,
        }),
        target: Some(RevisionDescription {
            revision: "working-tree".into(),
            digest: target_digest,
        }),
        changes: compared.changes,
        summary: ContractSummary {
            semantic: summary,
            effects: Some(EffectEvidence {
                changes: report.changes,
                summary: report.summary,
            }),
            contracts_lock: Some(b.lock),
            approval: Some(ApprovalEvidence {
                contract_status: if contract_changed {
                    ContractStatus::Changed
                } else {
                    ContractStatus::DigestUnchanged
                },
                approval_status: if approved {
                    ApprovalStatus::ApprovalVerified
                } else if changed {
                    ApprovalStatus::ApprovalRequired
                } else {
                    ApprovalStatus::NotRequired
                },
                specification_provenance: if approved {
                    SpecificationProvenance::ApprovedByPolicy
                } else {
                    SpecificationProvenance::Unverified
                },
                binding,
                semantic_dependencies_changed,
            }),
            lock_manifest: Some(LockManifest {
                protected_present: protected_lock_present,
                target_present: target_lock_present,
                change: match (protected_lock_present, target_lock_present) {
                    (Some(true), false) => ManifestChange::Removed,
                    (Some(false), true) => ManifestChange::Added,
                    (Some(_), _) => ManifestChange::Unchanged,
                    (None, _) => ManifestChange::Unknown,
                },
            }),
            verification: Some(VerificationEvidence {
                source_path: entry,
                base: a.verification.reports,
                target: b.verification.reports,
            }),
            comparison_work: Some(compared.work),
            proof_cache: Some(CacheWork {
                hits: cache.hits,
                misses: cache.misses,
                scope: "invocation-local, disk artifacts are untrusted",
            }),
        },
    };
    let stable = || -> Result<bool> {
        Ok(std::fs::canonicalize(&options.root)? == root
            && tree::lock_identity(&root)? == original
            && tree::target_inputs(&root, true)? == target)
    };
    finalize(&root, report, format, lock, request.scope.receipt(), stable)
}

// Reuse the captured source-to-comparison mapping. Module proof names are not
// display names; guessing their namespace loses collisions with the entry file.
fn comparison_display_names(
    names: &mut DisplayNames,
    before: &comparison::Snapshot,
    after: &comparison::Snapshot,
    changes: &[comparison::ComparisonChange],
) {
    let wanted: std::collections::HashSet<_> = changes.iter().map(|c| c.symbol.as_str()).collect();
    for (names, snapshot) in [(&mut names.0, before), (&mut names.1, after)] {
        for (source, symbol) in &snapshot.source_symbols {
            if wanted.contains(symbol.as_str()) {
                names.insert(symbol.clone(), source.clone());
            }
        }
    }
}

fn finalize(
    root: &std::path::Path,
    report: Report,
    format: Option<Format>,
    lock: Option<String>,
    receipt: verification::service::Receipt,
    stable: impl Fn() -> Result<bool>,
) -> Result<(Report, Option<String>)> {
    let output = render(&report, format)?;
    let guard = || -> Result<_> {
        let permit = lock
            .as_ref()
            .map(|_| tree::writer_guard(root))
            .transpose()?;
        if !stable()? || !receipt.current() || !stable()? {
            return Err(Stale.into());
        }
        Ok(permit)
    };
    let result = match &lock {
        Some(bytes) => crate::project::init::guarded_write(
            &root.join("contracts.lock"),
            bytes.as_bytes(),
            true,
            guard,
        ),
        None => guard().map(drop),
    };
    if let Err(e) = result {
        if e.is::<Stale>() {
            return aborted(format);
        }
        return Err(e);
    }
    Ok((report, output))
}

#[cfg(test)]
#[path = "semantic_diff_contracts_tests.rs"]
mod tests;
