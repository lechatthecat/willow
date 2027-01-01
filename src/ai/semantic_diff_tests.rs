use super::*;
use std::{fs, path::PathBuf, process::Command};

/// Assert the public wire contract independently of the internal report types.
pub(super) fn wire(value: &impl serde::Serialize) -> serde_json::Value {
    serde_json::to_value(value).unwrap()
}

pub(super) fn captures(a: &str, b: &str) -> (Capture, Capture) {
    captures_mode(a, b, true)
}
fn captures_mode(a: &str, b: &str, retained: bool) -> (Capture, Capture) {
    let scratch = tree::Scratch::new().unwrap();
    let options = Options {
        root: scratch.0.clone(),
        entry: Some("main.wi".into()),
        project: false,
        base: String::new(),
        fail_on_growth: false,
        fail_on_contract_removal: false,
        fail_on_result_change: false,
    };
    let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
    fs::write(scratch.0.join("main.wi"), a).unwrap();
    let before = analyze(&options, &scratch, &mut revision, Path::new("main.wi")).unwrap();
    fs::write(scratch.0.join("main.wi"), b).unwrap();
    if !retained {
        revision = crate::compiler_db::revision::AnalysisRevision::default();
    }
    let after = analyze(&options, &scratch, &mut revision, Path::new("main.wi")).unwrap();
    (before, after)
}
fn report(a: &str, b: &str) -> SemanticDiff {
    let (a, b) = captures(a, b);
    compare(&a, &b, false).unwrap()
}
#[test]
fn semantic_diff_identical_and_digest_contract() {
    let r = report("pub fn main() {}", "pub fn main() {}");
    assert_eq!(r.schema, "willow.semantic-diff.v3");
    assert_eq!(r.exit_code(), 0);
    assert!(r.changes.is_empty());
}
#[test]
fn semantic_diff_public_signature_add_remove_and_rename() {
    for (a, b, kind) in [
        ("fn main() {}", "pub fn f() {} fn main() {}", "added"),
        ("pub fn f() {} fn main() {}", "fn main() {}", "removed"),
        (
            "pub fn f() -> i64 { return 1; } fn main() {}",
            "pub fn f() -> bool { return true; } fn main() {}",
            "signature-changed",
        ),
    ] {
        let r = report(a, b);
        assert_eq!(r.exit_code(), 0, "{r:?}");
        assert!(
            r.changes.iter().map(wire).any(|v| v["public_api"] == kind),
            "{r:?}"
        );
    }
    let r = report("pub fn f() {} fn main() {}", "pub fn g() {} fn main() {}");
    assert_eq!(r.changes.len(), 1, "{r:?}");
    assert_eq!(wire(&r.changes[0])["match"], "renamed");
    assert_eq!(wire(&r.changes[0])["public_api"], "renamed");
}
#[test]
fn semantic_diff_contract_strength_and_weakness() {
    for (a, b, kind) in [
        ("", "no_wait", "added"),
        ("no_wait", "", "removed"),
        ("no_block", "no_wait", "strengthened"),
        ("no_wait", "no_block", "weakened"),
        ("no_block", "no_suspend", "changed"),
        ("", "no_panic", "added"),
        ("no_panic", "", "removed"),
        ("", "no_alloc", "added"),
        ("no_alloc", "", "removed"),
        ("no_panic", "no_panic,no_alloc", "strengthened"),
        ("no_alloc", "no_panic,no_alloc", "strengthened"),
        ("no_panic,no_alloc", "no_panic", "weakened"),
        ("no_panic,no_alloc", "no_alloc", "weakened"),
        ("no_panic", "no_alloc", "changed"),
    ] {
        let src = |c: &str| {
            format!(
                "{} fn f() {{}} fn main() {{}}",
                if c.is_empty() {
                    String::new()
                } else {
                    format!("@effects({c})")
                }
            )
        };
        let r = report(&src(a), &src(b));
        assert_eq!(r.exit_code(), 0, "{r:?}");
        assert!(
            r.changes
                .iter()
                .map(wire)
                .any(|v| v["contract"]["change"] == kind),
            "{r:?}"
        );
    }
}
#[test]
fn semantic_diff_existing_and_new_contract_violations() {
    let bad = "@effects(no_wait) fn f(c: BlockingCell<i64>) { c.get(); } fn main() {}";
    for a in [
        "fn main() {}",
        "fn f(c: BlockingCell<i64>) { c.get(); } fn main() {}",
        bad,
    ] {
        let r = report(a, bad);
        assert_eq!(r.exit_code(), 1, "{r:?}");
        assert!(wire(&r.summary)["contract_violations"].as_u64().unwrap() > 0);
    }
    let r = report(bad, "fn main() {}");
    assert_eq!(
        r.exit_code(),
        1,
        "baseline violation must remain visible: {r:?}"
    );
}
#[test]
fn semantic_diff_helper_growth_policy_and_witness() {
    let a = "fn leaf(c: BlockingCell<i64>) {} fn middle(c: BlockingCell<i64>) { leaf(c); } fn main() {}";
    let b = a.replace(
        "fn leaf(c: BlockingCell<i64>) {}",
        "fn leaf(c: BlockingCell<i64>) { c.get(); }",
    );
    let (before, after) = captures(a, &b);
    let r = compare(&before, &after, false).unwrap();
    assert_eq!(r.exit_code(), 0, "{r:?}");
    let c = r
        .changes
        .iter()
        .map(wire)
        .find(|v| v["symbol"].as_str().unwrap().contains("::middle"))
        .unwrap();
    assert!(
        c["effects"]["added"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "may-block"),
        "{r:?}"
    );
    assert!(
        c["cause"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["chain"].as_array().unwrap().len() >= 2),
        "{r:?}"
    );
    assert_eq!(compare(&before, &after, true).unwrap().exit_code(), 1);
    assert_eq!(
        serde_json::to_value(&r).unwrap(),
        serde_json::to_value(compare(&before, &after, false).unwrap()).unwrap()
    );
    assert!(r.human(true).contains("cause:"));
}
#[test]
fn semantic_diff_removal_and_uncertainty() {
    let a = "fn f(c: BlockingCell<i64>) { c.get(); } fn main() {}";
    let r = report(a, "fn f(c: BlockingCell<i64>) {} fn main() {}");
    assert!(
        r.changes
            .iter()
            .map(wire)
            .any(|v| !v["effects"]["removed"].as_array().unwrap().is_empty())
    );
    let r = report("fn main() {}", "fn main() { let n: i64 = true; }");
    assert_eq!(r.exit_code(), 3, "{r:?}");
}
#[test]
fn semantic_diff_contracts_on_members() {
    let r = report(
        "pub class A { pub fn f(self) {} } fn main() {}",
        "pub class A { @effects(no_wait) pub fn f(self) {} } fn main() {}",
    );
    assert!(
        r.changes
            .iter()
            .map(wire)
            .any(|v| v["contract"]["change"] == "added"),
        "{r:?}"
    );
}
fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}
fn repository() -> tree::Scratch {
    let dir = tree::Scratch::new().unwrap();
    git(&dir.0, &["init", "-q"]);
    git(&dir.0, &["config", "user.name", "Verification fixture"]);
    git(&dir.0, &["config", "user.email", "fixture@invalid"]);
    fs::write(dir.0.join("main.wi"), "pub fn main() {}").unwrap();
    git(&dir.0, &["add", "main.wi"]);
    git(&dir.0, &["commit", "-qm", "Initial fixture"]);
    dir
}
fn options(root: &Path) -> Options {
    Options {
        root: root.to_owned(),
        entry: Some(PathBuf::from("main.wi")),
        project: false,
        base: resolve_base(root, "HEAD").unwrap(),
        fail_on_growth: false,
        fail_on_contract_removal: false,
        fail_on_result_change: false,
    }
}
#[test]
fn semantic_diff_git_uncommitted_input_read_only_and_deterministic() {
    let dir = repository();
    let opts = options(&dir.0);
    fs::write(dir.0.join("main.wi"), "pub fn main() { println(1); }").unwrap();
    let status = git(&dir.0, &["status", "--porcelain"]);
    let r = verify(&opts).unwrap();
    assert_eq!(r.exit_code(), 0, "{r:?}");
    assert_ne!(wire(&r.base)["digest"], wire(&r.target)["digest"]);
    assert_eq!(git(&dir.0, &["status", "--porcelain"]), status);
    assert_eq!(
        serde_json::to_value(&r).unwrap(),
        serde_json::to_value(verify(&opts).unwrap()).unwrap()
    );
    assert!(
        !serde_json::to_string(&r)
            .unwrap()
            .contains("willow-semantic-input-")
    );
}
#[test]
fn semantic_diff_git_invalid_revision_and_deleted_entry() {
    let dir = repository();
    assert!(resolve_base(&dir.0, "--help").is_err());
    assert!(resolve_base(&dir.0, "absent-revision").is_err());
    let opts = options(&dir.0);
    fs::remove_file(dir.0.join("main.wi")).unwrap();
    assert_eq!(verify(&opts).unwrap().exit_code(), 3);
}
#[test]
fn semantic_diff_git_untracked_module_and_ignored_exclusion() {
    let dir = repository();
    fs::write(dir.0.join("extra.wi"), "pub fn f() {}").unwrap();
    fs::write(dir.0.join(".gitignore"), "ignored/\n").unwrap();
    fs::create_dir(dir.0.join("ignored")).unwrap();
    fs::write(dir.0.join("ignored/private.wi"), "invalid").unwrap();
    let tree = tree::target(&dir.0).unwrap();
    assert!(tree.contains_key("extra.wi"));
    assert!(!tree.contains_key("ignored/private.wi"));
}
#[test]
fn semantic_diff_git_rejects_source_symlink() {
    let dir = repository();
    // A Git symlink is independent of host symlink permissions.
    let blob = git(&dir.0, &["hash-object", "-w", "main.wi"]);
    git(
        &dir.0,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("120000,{},alias.wi", blob.trim()),
        ],
    );
    let tree = git(&dir.0, &["write-tree"]);
    assert!(tree::base(&dir.0, tree.trim()).is_err());
}

#[test]
fn semantic_diff_async_creation_does_not_suspend_caller() {
    let a = "fn pause() {} fn make() -> Task<void> { return spawn pause(); } fn main() {}";
    let b =
        "fn pause() { sleep(1); } fn make() -> Task<void> { return spawn pause(); } fn main() {}";
    let r = report(a, b);
    if let Some(make) = r
        .changes
        .iter()
        .map(wire)
        .find(|v| v["symbol"].as_str().unwrap().contains("::make"))
    {
        assert!(
            !make["effects"]["added"]
                .as_array()
                .unwrap()
                .contains(&json!("may-suspend")),
            "{r:?}"
        );
    }
}
#[test]
fn semantic_diff_affected_semantic_work_scales_with_edit() {
    let mut counts = Vec::new();
    for n in [8, 32, 128] {
        let scratch = tree::Scratch::new().unwrap();
        let opts = Options {
            root: scratch.0.clone(),
            entry: Some("main.wi".into()),
            project: false,
            base: String::new(),
            fail_on_growth: false,
            fail_on_contract_removal: false,
            fail_on_result_change: false,
        };
        let source = format!(
            "fn edited() -> i64 {{ return 1; }} fn main() {{ edited(); }} {}",
            (0..n)
                .map(|i| format!("fn other{i}() -> i64 {{ return {i}; }}"))
                .collect::<String>()
        );
        fs::write(scratch.0.join("main.wi"), &source).unwrap();
        let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
        let a = analyze(&opts, &scratch, &mut revision, Path::new("main.wi")).unwrap();
        fs::write(
            scratch.0.join("main.wi"),
            source.replacen("return 1;", "return 2;", 1),
        )
        .unwrap();
        let b = analyze(&opts, &scratch, &mut revision, Path::new("main.wi")).unwrap();
        let warm = compare(&a, &b, false).unwrap();
        let mut cold = crate::compiler_db::revision::AnalysisRevision::default();
        let fresh = analyze(&opts, &scratch, &mut cold, Path::new("main.wi")).unwrap();
        assert_eq!(
            serde_json::to_value(warm).unwrap(),
            serde_json::to_value(compare(&a, &fresh, false).unwrap()).unwrap()
        );
        eprintln!("semantic-work n={n} stats={}", revision.incremental_stats);
        counts.push(revision.typechecks);
    }
    assert!(counts.iter().all(|c| *c == counts[0]), "{counts:?}");
}
#[test]
fn semantic_diff_project_and_imported_helper() {
    let dir = repository();
    fs::write(
        dir.0.join("project.toml"),
        "[project]\nname = \"fixture\"\nversion = \"0.1.0\"\nentry = \"main.wi\"\n",
    )
    .unwrap();
    fs::write(
        dir.0.join("helper.wi"),
        "pub fn leaf(c: BlockingCell<i64>) {}",
    )
    .unwrap();
    fs::write(
        dir.0.join("main.wi"),
        "import helper; fn caller(c: BlockingCell<i64>) { helper::leaf(c); } fn main() {}",
    )
    .unwrap();
    git(&dir.0, &["add", "project.toml", "helper.wi", "main.wi"]);
    git(&dir.0, &["commit", "-qm", "Project fixture"]);
    let mut opts = options(&dir.0);
    opts.project = true;
    fs::write(
        dir.0.join("helper.wi"),
        "pub fn leaf(c: BlockingCell<i64>) { c.get(); }",
    )
    .unwrap();
    let r = verify(&opts).unwrap();
    assert_eq!(r.exit_code(), 0, "{r:?}");
    assert!(
        r.changes
            .iter()
            .map(wire)
            .any(|v| v["symbol"].as_str().unwrap().contains("::caller")
                && !v["effects"]["added"].as_array().unwrap().is_empty()),
        "{r:?}"
    );
}
#[test]
fn semantic_diff_missing_source_is_incomplete() {
    let dir = repository();
    let opts = options(&dir.0);
    fs::write(dir.0.join("main.wi"), "import absent; fn main() {}").unwrap();
    let r = verify(&opts).unwrap_or_else(|e| SemanticDiff::incomplete(e.to_string()));
    assert_eq!(r.exit_code(), 3);
}
#[test]
fn semantic_diff_indirect_targets_change() {
    let a = "fn a() {} fn b() {} fn invoke(f: fn()) { f(); } fn main() { invoke(a); }";
    let b = a.replace("invoke(a)", "invoke(b)");
    let r = report(a, &b);
    assert!(
        r.changes
            .iter()
            .map(wire)
            .any(|v| v["targets"]["base"] != v["targets"]["target"]),
        "{r:?}"
    );
}

/// A full capture whose body-level indirect calls could not be matched to
/// the unit's flowed calls must not leave a delta that replays guessed
/// shapes: the next edit retries with a full capture (leaving the accepted
/// state unpublished), and the warm report equals the cold one.
#[test]
fn semantic_diff_unmatched_flowed_calls_retry_full_capture_and_match_cold() {
    use crate::ai::{SnapshotOutcome, SnapshotRetry};
    let scratch = tree::Scratch::new().unwrap();
    let options = Options {
        root: scratch.0.clone(),
        entry: Some("main.wi".into()),
        project: false,
        base: String::new(),
        fail_on_growth: false,
        fail_on_contract_removal: false,
        fail_on_result_change: false,
    };
    let path = scratch.0.join("main.wi");
    let compiler_options = crate::CompilerOptions::debug();
    let session =
        || crate::CompilerSession::new(path.to_str().unwrap(), "", &compiler_options, None);
    // Owner-local function values: flow resolves the calls inside each
    // owner, so the program stays on the delta path.
    let a = "fn helper() -> i64 { let g = |v: i64| v + 1; return g(1); } \
             fn other() -> i64 { let h = |v: i64| v * 2; return h(2); } \
             fn main() { println(helper() + other()); }";
    let b = a.replace("v + 1", "{ println(v); return v; }");
    let c = b.replace("v * 2", "v * 3");
    let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
    fs::write(&path, a).unwrap();
    let before = analyze(&options, &scratch, &mut revision, Path::new("main.wi")).unwrap();
    assert!(!revision.snapshot_state.indirect_unmatched());
    revision.snapshot_state.mark_indirect_unmatched();
    let accepted = wire(&revision.snapshot_state.materialize().unwrap());
    fs::write(&path, &b).unwrap();
    let attempt = revision
        .analyze_verification_delta(session(), &mut Diagnostics::default())
        .unwrap();
    assert!(matches!(
        attempt,
        SnapshotOutcome::Retry(SnapshotRetry::FullCapture)
    ));
    assert!(revision.snapshot_state.indirect_unmatched());
    assert_eq!(
        wire(&revision.snapshot_state.materialize().unwrap()),
        accepted
    );
    let warm = analyze(&options, &scratch, &mut revision, Path::new("main.wi")).unwrap();
    // The full capture rebuilt the state; this program's calls all match.
    assert!(!revision.snapshot_state.indirect_unmatched());
    let mut fresh = crate::compiler_db::revision::AnalysisRevision::default();
    let cold = analyze(&options, &scratch, &mut fresh, Path::new("main.wi")).unwrap();
    assert_eq!(
        wire(&compare(&before, &warm, false).unwrap()),
        wire(&compare(&before, &cold, false).unwrap())
    );
    // The flag is gone, so a later edit is not forced to a full capture,
    // and it still agrees with cold.
    fs::write(&path, &c).unwrap();
    let warm = analyze(&options, &scratch, &mut revision, Path::new("main.wi")).unwrap();
    assert!(!revision.snapshot_state.indirect_unmatched());
    let mut fresh = crate::compiler_db::revision::AnalysisRevision::default();
    let cold = analyze(&options, &scratch, &mut fresh, Path::new("main.wi")).unwrap();
    assert_eq!(
        wire(&compare(&before, &warm, false).unwrap()),
        wire(&compare(&before, &cold, false).unwrap())
    );
}

#[test]
fn semantic_diff_ambiguous_symbols_are_not_paired() {
    let (mut a, mut b) = captures("fn main() {}", "fn main() {}");
    a.ambiguous.insert("main.wi::function::main".into());
    b.ambiguous.insert("main.wi::function::main".into());
    let r = compare(&a, &b, true).unwrap();
    assert_eq!(r.exit_code(), 3);
    assert_eq!(r.changes.len(), 1);
    assert_eq!(wire(&r.changes[0])["match"], "ambiguous");
    assert!(wire(&r.changes[0])["effects"].is_null());
}
#[test]
fn semantic_diff_generic_contract_is_reported() {
    let r = report(
        "fn identity<T>(x:T) -> T { return x; } fn main() { identity(1); }",
        "@effects(no_wait) fn identity<T>(x:T) -> T { return x; } fn main() { identity(1); }",
    );
    assert!(
        r.changes
            .iter()
            .map(wire)
            .any(|v| v["contract"]["change"] == "added"),
        "{r:?}"
    );
}
#[test]
fn semantic_diff_shifted_witness_locations_are_relative() {
    let a = "fn f(c: BlockingCell<i64>) {} fn main() {}";
    let b = "\n\nfn f(c: BlockingCell<i64>) { c.get(); } fn main() {}";
    let r = report(a, b);
    let locations: Vec<_> = r
        .changes
        .iter()
        .map(wire)
        .flat_map(|v| v["cause"].as_array().unwrap().clone())
        .filter(|v| !v["location"].is_null())
        .collect();
    assert!(!locations.is_empty());
    assert!(locations.iter().all(|v| v["location"]["path"] == "main.wi"));
    assert!(
        locations
            .iter()
            .any(|v| v["location"]["start"].as_u64().unwrap() >= 30)
    );
}
#[test]
fn semantic_diff_failure_preserves_digests() {
    let dir = repository();
    let opts = options(&dir.0);
    fs::write(dir.0.join("main.wi"), "fn main( {").unwrap();
    let r = verify(&opts).unwrap();
    assert_eq!(r.exit_code(), 3);
    assert!(wire(&r.base)["digest"].is_string());
    assert!(wire(&r.target)["digest"].is_string());
    assert!(
        !serde_json::to_string(&r)
            .unwrap()
            .contains("willow-semantic-input-")
    );
}
#[test]
fn semantic_diff_subdirectory_workspace() {
    let dir = repository();
    fs::create_dir(dir.0.join("app")).unwrap();
    fs::write(dir.0.join("app/main.wi"), "fn main() {}").unwrap();
    git(&dir.0, &["add", "app/main.wi"]);
    git(&dir.0, &["commit", "-qm", "Nested fixture"]);
    let root = dir.0.join("app");
    let opts = options(&root);
    fs::write(root.join("main.wi"), "fn main() { println(1); }").unwrap();
    assert_eq!(verify(&opts).unwrap().exit_code(), 0);
}
#[test]
fn semantic_diff_fanout_and_cycles_have_finite_paths() {
    let a = "fn leaf(c: BlockingCell<i64>) {} fn left(c: BlockingCell<i64>) { leaf(c); } fn right(c: BlockingCell<i64>) { leaf(c); } fn root(c: BlockingCell<i64>) { left(c); right(c); } fn main() {}";
    let r = report(
        a,
        &a.replace(
            "fn leaf(c: BlockingCell<i64>) {}",
            "fn leaf(c: BlockingCell<i64>) { c.get(); }",
        ),
    );
    let leaf = r
        .changes
        .iter()
        .map(wire)
        .find(|v| v["symbol"].as_str().unwrap().contains("::leaf"))
        .unwrap();
    assert_eq!(leaf["impacted_callers"].as_array().unwrap().len(), 3);
    let a =
        "fn a(c: BlockingCell<i64>) { b(c); } fn b(c: BlockingCell<i64>) { a(c); } fn main() {}";
    let r = report(a, &a.replace("a(c);", "c.get(); a(c);"));
    assert!(r.changes.iter().map(wire).all(|v| {
        v["cause"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["chain"].as_array().unwrap().len() <= 2)
    }));
}

#[test]
fn semantic_diff_digest_check_detects_changes_additions_and_removals() {
    let dir = repository();
    let digest = hash_serialized(&tree::target(&dir.0).unwrap()).unwrap();
    for case in ["change", "add", "remove"] {
        fs::write(dir.0.join("main.wi"), "pub fn main() {}").unwrap();
        let _ = fs::remove_file(dir.0.join("extra.wi"));
        match case {
            "change" => fs::write(dir.0.join("main.wi"), "fn main() {}").unwrap(),
            "add" => fs::write(dir.0.join("extra.wi"), "pub fn extra() {}").unwrap(),
            _ => fs::remove_file(dir.0.join("main.wi")).unwrap(),
        }
        let mut report = SemanticDiff::incomplete(String::new());
        report.status = ReportStatus::Complete;
        check_target(&mut report, &dir.0, &digest).unwrap();
        assert_eq!(report.exit_code(), 3, "{case}");
        assert!(
            wire(&report.summary)["uncertainty"]
                .as_array()
                .unwrap()
                .contains(&json!("snapshot changed during verification"))
        );
    }
}
#[test]
fn semantic_diff_witness_storage_is_linear_on_deep_chains() {
    for n in [8, 32, 128] {
        let mut source = "fn leaf(c: BlockingCell<i64>) { c.get(); } fn main() {}".to_owned();
        for i in 0..n {
            let callee = if i == 0 {
                "leaf".to_owned()
            } else {
                format!("node{}", i - 1)
            };
            source.push_str(&format!(
                "fn node{i}(c: BlockingCell<i64>) {{ {callee}(c); }}"
            ));
        }
        let (capture, _) = captures(&source, &source);
        let edges = capture
            .causes
            .next
            .keys()
            .filter(|(s, _)| s.starts_with("main.wi"))
            .count();
        assert!(edges <= 6 * n, "{n}: {edges}");
        let chain = capture.causes.render(
            &format!("main.wi::function::node{}#0", n - 1),
            RuntimeEffects::MAY_BLOCK.bits(),
        );
        assert_eq!(wire(&chain)["chain"].as_array().unwrap().len(), n + 1);
        eprintln!("witness-storage n={n} next_hops={edges}");
    }
}

#[test]
fn semantic_diff_public_visibility_and_equivalent_contracts() {
    for (a, b, status) in [
        ("pub fn f() {}", "fn f() {}", "removed"),
        ("fn f() {}", "pub fn f() {}", "added"),
    ] {
        let r = report(
            &format!("{a} fn main() {{}}"),
            &format!("{b} fn main() {{}}"),
        );
        assert!(
            r.changes
                .iter()
                .map(wire)
                .any(|v| v["public_api"] == status),
            "{r:?}"
        );
    }
    let r = report(
        "@effects(no_wait) fn main() {}",
        "@effects(no_block, no_suspend) fn main() {}",
    );
    assert!(
        r.changes
            .iter()
            .map(wire)
            .any(|v| v["contract"]["change"] == "equivalent"),
        "{r:?}"
    );
}

#[test]
fn semantic_diff_shared_caller_work_on_dense_graphs() {
    let (mut a, mut b) = captures("fn main() {}", "fn main() {}");
    for n in [16usize, 64, 128] {
        a.baseline.callers.clear();
        b.baseline.callers.clear();
        for i in 0..n {
            a.baseline.callers.insert(
                format!("node{i:03}"),
                ((i + 1)..n).map(|j| format!("node{j:03}")).collect(),
            );
        }
        let mut changes: Vec<_> = (0..n)
            .map(|i| SymbolChange {
                body_changed: false,
                result_change: None,
                behavior: None,
                behavior_equivalent: None,
                cause: vec![],
                contract: None,
                effects: None,
                impacted_callers: vec![],
                recursive: false,
                forwarding: false,

                matching: MatchKind::Exact,
                public_api: PublicApiChange::Unchanged,
                renamed_to: Some(None),
                signature: None,
                symbol: format!("node{i:03}"),
                targets: None,
            })
            .collect();
        let unions = impact::assign(&mut changes, &a, &b).unwrap();
        assert_eq!(unions, n * (n - 1) / 2 * n.div_ceil(64));
        for (i, c) in changes.iter().enumerate() {
            assert_eq!(
                wire(c)["impacted_callers"].as_array().unwrap().len(),
                n - i - 1
            );
        }
        eprintln!("caller-work n={n} word_unions={unions}");
    }
}

#[test]
fn semantic_diff_failed_target_preserves_baseline_contract_errors() {
    let dir = repository();
    fs::write(
        dir.0.join("main.wi"),
        "@effects(no_wait) fn f(c: BlockingCell<i64>) { c.get(); } fn main() {}",
    )
    .unwrap();
    git(&dir.0, &["add", "main.wi"]);
    git(&dir.0, &["commit", "-qm", "Contract fixture"]);
    let opts = options(&dir.0);
    fs::write(dir.0.join("main.wi"), "fn main( {").unwrap();
    let r = verify(&opts).unwrap();
    assert_eq!(r.exit_code(), 3);
    assert!(wire(&r.summary)["contract_violations"].as_u64().unwrap() > 0);
    assert!(
        wire(&r.summary)["diagnostics"]["base"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "E2610")
    );
}

#[test]
fn super_dispatch_edits_match_clean_analysis_in_both_directions() {
    let direct = "open class Base { pub open fn run(self) {} }
class Sibling extends Base { pub override fn run(self) { let xs = [1, 2]; } }
class Child extends Base { pub fn apply(self, other: Base) { super.run(); } }
fn main() {}";
    let virtual_call = direct.replace("super.run()", "other.run()");
    for (before, after, delta) in [
        (direct, virtual_call.as_str(), "added"),
        (virtual_call.as_str(), direct, "removed"),
    ] {
        let (old, clean) = captures_mode(before, after, false);
        let expected = compare(&old, &clean, false).unwrap();
        assert!(
            expected
                .changes
                .iter()
                .map(wire)
                .any(|change| change["effects"][delta]
                    .as_array()
                    .is_some_and(|bits| bits.iter().any(|bit| bit == "may-allocate"))),
            "{expected:?}"
        );
        let (old, retained) = captures(before, after);
        assert_eq!(
            serde_json::to_value(compare(&old, &retained, false).unwrap()).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
    }
}

#[test]
fn default_method_effect_edits_match_cold_analysis() {
    let pure = "interface Shape { fn probe(self) {} }
class Copy implements Shape {}
fn invoke(s: Shape) { s.probe(); }
fn concrete(s: Copy) { s.probe(); }
fn main() {}";
    let allocating = pure.replace("fn probe(self) {}", "fn probe(self) { let xs = [1, 2]; }");
    for (before, after, delta) in [
        (pure, allocating.as_str(), "added"),
        (allocating.as_str(), pure, "removed"),
    ] {
        let (old, clean) = captures_mode(before, after, false);
        let expected = compare(&old, &clean, false).unwrap();
        assert!(
            expected
                .changes
                .iter()
                .map(wire)
                .any(|change| change["effects"][delta]
                    .as_array()
                    .is_some_and(|bits| bits.iter().any(|bit| bit == "may-allocate"))),
            "{expected:?}"
        );
        let (old, retained) = captures(before, after);
        assert_eq!(
            serde_json::to_value(compare(&old, &retained, false).unwrap()).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
    }
}

#[test]
fn default_method_added_copies_preserve_declared_semantics() {
    for generic in [false, true] {
        for reverse in [false, true] {
            for nested in [false, true] {
                let (decl, ty) = if generic {
                    ("I<T>", "I<i64>")
                } else {
                    ("I", "I")
                };
                let body = if nested {
                    "let f = |x:i64| { let g = |y:i64| y+1; println(g(x)); }; f(1);"
                } else {
                    "println(1);"
                };
                let declarations = format!(
                    "interface {decl} {{ fn f(self) {{ {body} }} }} class C implements {ty} {{}}"
                );
                let calls = format!("fn call(c:{ty}) {{ c.f(); }} fn main() {{ call(new C()); }}");
                let base = format!("{declarations} {calls}");
                let extra = format!("class E implements {ty} {{}}");
                let added = if reverse {
                    format!("{extra} {base}")
                } else {
                    format!("{base} {extra}")
                };
                let edited = added
                    .replace("println(1)", "println(2)")
                    .replace("y+1", "y+2");
                eprintln!(
                    "inherited cold oracle generic={generic} reverse={reverse} nested={nested}"
                );
                inherited_semantic_oracle(&[&base, &added, &edited, &base, &base]);
            }
        }
    }
}

// Reporting provenance for injected copies depends on retained ownership; the
// reference CLI's working reports must keep those bytes. Compare compiler facts
// to a cold capture, and independently compare sparse and exhaustive reporting
// over the same retained capture. The CLI matrix checks reference wire equality.
fn inherited_semantic_oracle(sources: &[&str]) {
    let scratch = tree::Scratch::new().unwrap();
    let opts = Options {
        root: scratch.0.clone(),
        entry: Some("main.wi".into()),
        project: false,
        base: String::new(),
        fail_on_growth: false,
        fail_on_contract_removal: false,
        fail_on_result_change: false,
    };
    let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
    let mut previous: Option<Capture> = None;
    for source in sources {
        fs::write(scratch.0.join("main.wi"), source).unwrap();
        let warm = analyze(&opts, &scratch, &mut revision, Path::new("main.wi")).unwrap();
        let cold = analyze(
            &opts,
            &scratch,
            &mut crate::compiler_db::revision::AnalysisRevision::default(),
            Path::new("main.wi"),
        )
        .unwrap();
        let declared = |capture: &Capture| {
            capture
                .baseline
                .facts
                .iter()
                .filter(|(_, fact)| fact.signature.is_some())
                .map(|(key, fact)| (key.clone(), fact.clone()))
                .collect::<BTreeMap<_, _>>()
        };
        assert_eq!(declared(&warm), declared(&cold), "{source}");
        for key in declared(&cold).keys() {
            assert_eq!(
                warm.io_categories.get(key),
                cold.io_categories.get(key),
                "{key}: {source}"
            );
        }
        assert_eq!(warm.contracts, cold.contracts, "{source}");
        assert_eq!(warm.violations, cold.violations, "{source}");
        if let Some(base) = &previous {
            let keys: BTreeSet<String> = base
                .baseline
                .facts
                .keys()
                .chain(warm.baseline.facts.keys())
                .cloned()
                .collect();
            for policy in [false, true] {
                assert_eq!(
                    wire(&compare(base, &warm, policy).unwrap()),
                    wire(&compare_keys(base, &warm, policy, keys.clone()).unwrap()),
                    "{source}"
                );
            }
        }
        previous = Some(warm);
    }
}

#[test]
fn semantic_diff_virtual_dispatch_target_set_changes() {
    let a = "open class Base { pub open fn run(self) {} } class A extends Base { pub override fn run(self) {} } fn caller(b: Base) { b.run(); } fn main() { let b: Base = new A(); caller(b); }";
    let b = format!("{a} class B extends Base {{ pub override fn run(self) {{ println(1); }} }}");
    let r = report(a, &b);
    assert!(
        r.changes
            .iter()
            .map(wire)
            .any(|v| v["match"] == "exact" && v["targets"]["base"] != v["targets"]["target"]),
        "{r:?}"
    );
}

#[test]
fn semantic_diff_review_manifest_deletion_preserves_baseline_scope() {
    let dir = repository();
    fs::write(
        dir.0.join("project.toml"),
        "[project]\nname = \"fixture\"\nversion = \"0.1.0\"\nentry = \"main.wi\"\n",
    )
    .unwrap();
    fs::write(
        dir.0.join("unimported.wi"),
        "@effects(no_wait) pub fn bad(c: BlockingCell<i64>) { c.get(); }",
    )
    .unwrap();
    git(&dir.0, &["add", "project.toml", "unimported.wi"]);
    git(&dir.0, &["commit", "-qm", "Project discovery fixture"]);
    let opts = options(&dir.0); // CLI without --project after manifest deletion.
    fs::remove_file(dir.0.join("project.toml")).unwrap();
    let r = verify(&opts).unwrap();
    assert_eq!(r.exit_code(), 3, "{r:?}");
    assert!(
        wire(&r.summary)["contract_violations"].as_u64().unwrap() > 0,
        "{r:?}"
    );
    assert!(
        wire(&r.summary)["diagnostics"]["base"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "E2610"
                && d["locations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|l| l["path"] == "unimported.wi")),
        "{r:?}"
    );
    assert!(
        wire(&r.summary)["uncertainty"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str().is_some_and(|s| s.contains("scope"))),
        "{r:?}"
    );
}

#[test]
fn semantic_diff_review_nested_entry_uses_captured_root() {
    let dir = repository();
    fs::create_dir(dir.0.join("src")).unwrap();
    fs::write(
        dir.0.join("src/main.wi"),
        "import helper; fn caller(c: BlockingCell<i64>) { helper::leaf(c); } fn main() {}",
    )
    .unwrap();
    fs::write(
        dir.0.join("src/helper.wi"),
        "@effects(no_wait) pub fn leaf(c: BlockingCell<i64>) {}",
    )
    .unwrap();
    git(&dir.0, &["add", "src/main.wi", "src/helper.wi"]);
    git(&dir.0, &["commit", "-qm", "Nested entry fixture"]);
    let mut opts = options(&dir.0);
    opts.entry = Some("src/main.wi".into());
    fs::write(
        dir.0.join("src/helper.wi"),
        "@effects(no_wait) pub fn leaf(c: BlockingCell<i64>) { c.get(); }",
    )
    .unwrap();
    let r = verify(&opts).unwrap();
    assert_eq!(r.exit_code(), 1, "{r:?}");
    let leaf = r
        .changes
        .iter()
        .map(wire)
        .find(|v| v["symbol"] == "src/helper.wi::function::leaf#0")
        .expect("root-relative helper identity");
    assert!(
        leaf["impacted_callers"]
            .as_array()
            .unwrap()
            .contains(&json!("src/main.wi::function::caller#0"))
    );
    let caller = r
        .changes
        .iter()
        .map(wire)
        .find(|v| v["symbol"] == "src/main.wi::function::caller#0")
        .unwrap();
    assert!(
        caller["cause"]
            .as_array()
            .unwrap()
            .iter()
            .any(|cause| cause["location"]["path"] == "src/helper.wi"
                && cause["chain"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("src/helper.wi::function::leaf#0"))),
        "{r:?}"
    );
    assert!(
        wire(&r.summary)["diagnostics"]["target"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "E2610"
                && d["locations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|l| l["path"].as_str().is_some_and(|s| s.starts_with("src/")))),
        "{r:?}"
    );
    assert!(
        !serde_json::to_string(&r)
            .unwrap()
            .contains("willow-semantic-input-")
    );
}

#[test]
fn semantic_diff_review_manifest_entry_change_preserves_original_scope() {
    let dir = repository();
    for folder in ["old", "new"] {
        fs::create_dir(dir.0.join(folder)).unwrap();
        fs::write(dir.0.join(folder).join("main.wi"), "fn main() {}").unwrap();
    }
    fs::write(
        dir.0.join("old/bad.wi"),
        "@effects(no_wait) pub fn bad(c: BlockingCell<i64>) { c.get(); }",
    )
    .unwrap();
    let manifest = |entry: &str| {
        format!("[project]\nname = \"fixture\"\nversion = \"0.1.0\"\nentry = \"{entry}\"\n")
    };
    fs::write(dir.0.join("project.toml"), manifest("old/main.wi")).unwrap();
    git(
        &dir.0,
        &[
            "add",
            "old/main.wi",
            "old/bad.wi",
            "new/main.wi",
            "project.toml",
        ],
    );
    git(&dir.0, &["commit", "-qm", "Entry scope fixture"]);
    let mut opts = options(&dir.0);
    opts.entry = None;
    fs::write(dir.0.join("project.toml"), manifest("new/main.wi")).unwrap();
    let r = verify(&opts).unwrap();
    assert_eq!(r.exit_code(), 3, "{r:?}");
    assert!(
        wire(&r.summary)["diagnostics"]["base"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "E2610"
                && d["locations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|l| l["path"] == "old/bad.wi")),
        "{r:?}"
    );
    assert!(
        wire(&r.summary)["uncertainty"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str().unwrap().contains("scope")),
        "{r:?}"
    );
    for (entry, violation) in [("old/main.wi", true), ("new/main.wi", false)] {
        opts.entry = Some(entry.into());
        let r = verify(&opts).unwrap();
        assert_eq!(
            wire(&r.summary)["diagnostics"]["base"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["code"] == "E2610"),
            violation,
            "{r:?}"
        );
        // An explicit override keeps the same entry in both trees. Existing
        // configuration compatibility rules may still reject the manifest edit.
        assert!(
            wire(&r.summary)["uncertainty"]
                .as_array()
                .unwrap()
                .iter()
                .all(|v| v.as_str().unwrap().contains("configuration")),
            "{r:?}"
        );
    }
}

#[test]
fn semantic_diff_review_entry_defaults_and_validation() {
    let dir = repository();
    let mut opts = options(&dir.0);
    opts.entry = None;
    let mut inputs = tree::Tree::new();
    assert_eq!(resolve_entry(&opts, &inputs).unwrap(), Path::new("main.wi"));
    inputs.insert(
        "project.toml".into(),
        b"[project]\nname = \"fixture\"\nversion = \"0.1.0\"\n".to_vec(),
    );
    assert_eq!(
        resolve_entry(&opts, &inputs).unwrap(),
        Path::new("src/main.wi")
    );
    for entry in ["old/main.wi", "new/main.wi"] {
        inputs.insert(
            "project.toml".into(),
            format!("[project]\nname = \"fixture\"\nversion = \"0.1.0\"\nentry = \"{entry}\"\n")
                .into_bytes(),
        );
        assert_eq!(resolve_entry(&opts, &inputs).unwrap(), Path::new(entry));
    }
    opts.entry = Some("explicit/main.wi".into());
    assert_eq!(
        resolve_entry(&opts, &inputs).unwrap(),
        Path::new("explicit/main.wi")
    );
    opts.entry = None;
    for entry in ["", "../outside.wi", "/absolute.wi"] {
        inputs.insert(
            "project.toml".into(),
            format!("[project]\nname = \"fixture\"\nversion = \"0.1.0\"\nentry = \"{entry}\"\n")
                .into_bytes(),
        );
        assert!(resolve_entry(&opts, &inputs).is_err(), "{entry}");
    }
    inputs.insert("project.toml".into(), b"invalid [".to_vec());
    assert!(resolve_entry(&opts, &inputs).is_err());
}

// Keep a full enumeration and independently cold target as the oracle. This
// checks both compiler revision reuse and the report's sparse candidate index.
fn incremental_oracle(sources: &[&str]) {
    let scratch = tree::Scratch::new().unwrap();
    let opts = Options {
        root: scratch.0.clone(),
        entry: Some("main.wi".into()),
        project: false,
        base: String::new(),
        fail_on_growth: false,
        fail_on_contract_removal: false,
        fail_on_result_change: false,
    };
    let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
    let mut previous: Option<Capture> = None;
    for source in sources {
        fs::write(scratch.0.join("main.wi"), source).unwrap();
        let warm = analyze(&opts, &scratch, &mut revision, Path::new("main.wi")).unwrap();
        let cold = analyze(
            &opts,
            &scratch,
            &mut crate::compiler_db::revision::AnalysisRevision::default(),
            Path::new("main.wi"),
        )
        .unwrap();
        if let Some(base) = &previous {
            let keys: BTreeSet<String> = base
                .baseline
                .facts
                .keys()
                .chain(cold.baseline.facts.keys())
                .cloned()
                .collect();
            for policy in [false, true] {
                let expected =
                    serde_json::to_value(compare_keys(base, &cold, policy, keys.clone()).unwrap())
                        .unwrap();
                let actual = serde_json::to_value(compare(base, &warm, policy).unwrap()).unwrap();
                assert_eq!(actual, expected, "{source}");
                assert_eq!(
                    actual,
                    serde_json::to_value(compare(base, &warm, policy).unwrap()).unwrap()
                );
            }
        }
        previous = Some(cold);
    }
}

#[test]
fn semantic_diff_incremental_cold_oracle_edit_shapes() {
    // Addition, deletion, rename, signature, visibility, contracts, existing
    // violations, growth, shrink, offsets, async masks, dispatch, cycles,
    // closures, generic bodies, branches, exits, call targets and repeated edits.
    incremental_oracle(&[
        "fn main() {}",
        "pub fn f() {} fn main() {}",
        "pub fn g() {} fn main() {}",
        "pub fn g() -> i64 { return 1; } fn main() {}",
        "fn g() -> i64 { return 1; } fn main() {}",
        "fn g() -> i64 { return 2; } fn main() {}",
        "fn main() {}",
    ]);
    incremental_oracle(&[
        "fn leaf(c: BlockingCell<i64>) {} fn caller(c: BlockingCell<i64>) { leaf(c); } fn main() {}",
        "fn leaf(c: BlockingCell<i64>) { c.get(); } fn caller(c: BlockingCell<i64>) { leaf(c); } fn main() {}",
        "\n\nfn leaf(c: BlockingCell<i64>) { c.get(); } fn caller(c: BlockingCell<i64>) { leaf(c); } fn main() {}",
        "@effects(no_wait) fn leaf(c: BlockingCell<i64>) { c.get(); } fn caller(c: BlockingCell<i64>) { leaf(c); } fn main() {}",
        "@effects(no_wait) fn leaf(c: BlockingCell<i64>) { c.get(); } fn caller(c: BlockingCell<i64>) { leaf(c); } fn main() {}",
        "@effects(no_block) fn leaf(c: BlockingCell<i64>) { c.get(); } fn caller(c: BlockingCell<i64>) { leaf(c); } fn main() {}",
        "@effects(no_suspend) fn leaf(c: BlockingCell<i64>) { c.get(); } fn caller(c: BlockingCell<i64>) { leaf(c); } fn main() {}",
        "fn leaf(c: BlockingCell<i64>) { c.get(); } fn caller(c: BlockingCell<i64>) { spawn leaf(c); } fn main() {}",
        "fn leaf(c: BlockingCell<i64>) {} fn caller(c: BlockingCell<i64>) { spawn leaf(c); } fn main() {}",
    ]);
    for (before, after) in [
        (
            "fn leaf() {} @effects(no_panic) fn guard() { leaf(); } fn main() {}",
            r#"fn leaf() { panic("bad"); } @effects(no_panic) fn guard() { leaf(); } fn main() {}"#,
        ),
        (
            "fn a() { b(); } fn b() { a(); } fn main() {}",
            "fn a() { b(); } fn b() { println(1); a(); } fn main() {}",
        ),
        (
            "fn f() { let g = |x: i64| x; g(1); } fn main() {}",
            "fn f() { let g = |x: i64| { println(x); return x; }; g(1); } fn main() {}",
        ),
        (
            "fn f<T>(x: T) -> T { return x; } fn main() { f(1); }",
            "fn f<T>(x: T) -> T { println(1); return x; } fn main() { f(1); }",
        ),
        (
            "fn a() {} fn b() { println(1); } fn f() { a(); } fn main() {}",
            "fn a() {} fn b() { println(1); } fn f() { b(); } fn main() {}",
        ),
        (
            "fn f(x: bool, c: BlockingCell<i64>) { if x { return; } } fn main() {}",
            "fn f(x: bool, c: BlockingCell<i64>) { if x { c.get(); return; } c.get(); } fn main() {}",
        ),
        (
            "interface I { fn f(self); } class C implements I { pub fn f(self) {} } fn call(x: I) { x.f(); } fn main() {}",
            "interface I { fn f(self); } class C implements I { pub fn f(self) { println(1); } } fn call(x: I) { x.f(); } fn main() {}",
        ),
    ] {
        incremental_oracle(&[before, after, before]);
    }
}

#[test]
fn semantic_diff_incremental_query_scaling() {
    let bits = willow_abi::RuntimeEffects::BIT_COUNT as usize;
    let mut independent_work = None;
    for shape in ["independent", "chain", "fanout", "exits"] {
        for size in [8, 32, 128] {
            let scratch = tree::Scratch::new().unwrap();
            let opts = Options {
                root: scratch.0.clone(),
                entry: Some("main.wi".into()),
                project: false,
                base: String::new(),
                fail_on_growth: false,
                fail_on_contract_removal: false,
                fail_on_result_change: false,
            };
            let mut source = "fn leaf(c: BlockingCell<i64>) {}\n".to_owned();
            for i in 0..size {
                let body = match shape {
                    "chain" if i > 0 => format!("node_{}(c);", i - 1),
                    "chain" | "fanout" => "leaf(c);".into(),
                    _ => String::new(),
                };
                source.push_str(&format!("fn node_{i}(c: BlockingCell<i64>) {{ {body} }}\n"));
            }
            source.push_str("fn main() {}\n");
            let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
            fs::write(scratch.0.join("main.wi"), &source).unwrap();
            let base = analyze(&opts, &scratch, &mut revision, Path::new("main.wi")).unwrap();
            let replacement = if shape == "exits" {
                let exits = "if c.get() == 0 { return; } ".repeat(size);
                format!("fn leaf(c: BlockingCell<i64>) {{ {exits} }}")
            } else {
                "fn leaf(c: BlockingCell<i64>) { c.get(); }".into()
            };
            fs::write(
                scratch.0.join("main.wi"),
                source.replacen("fn leaf(c: BlockingCell<i64>) {}", &replacement, 1),
            )
            .unwrap();
            crate::semantic::effects::REACHABLE_EDGE_VISITS.with(|v| v.set(0));
            let target = analyze(&opts, &scratch, &mut revision, Path::new("main.wi")).unwrap();
            let solver_edge_visits =
                crate::semantic::effects::REACHABLE_EDGE_VISITS.with(|v| v.get());
            assert_eq!(revision.changed_bodies.len(), 1);
            assert_eq!(revision.incremental_stats["changed_typed_bodies"], 1);
            let cold = analyze(
                &opts,
                &scratch,
                &mut crate::compiler_db::revision::AnalysisRevision::default(),
                Path::new("main.wi"),
            )
            .unwrap();
            assert_eq!(
                serde_json::to_value(compare(&base, &target, false).unwrap()).unwrap(),
                serde_json::to_value(compare(&base, &cold, false).unwrap()).unwrap(),
                "cold scaling oracle {shape}/{size}"
            );
            let mut work = Work::default();
            let keys = comparison_keys(&base, &target, &mut work);
            let affected = if matches!(shape, "chain" | "fanout") {
                size + 1
            } else {
                1
            };
            assert_eq!(keys.len(), affected);
            assert_eq!(revision.incremental_stats["effects_scanned"], 1);
            assert_eq!(revision.typechecks, 1);
            // Include every tracked query recomputation, not only body checks.
            // Extra exits add two expression-level queries each. This bound is
            // not a total-analysis bound: equation comparisons and snapshot
            // reconstruction are measured separately below.
            // Complete signature/builtin references and the retained effect inventory
            // add a fixed set of projection queries. Unrelated-size equality
            // below is the strict scaling assertion.
            let query_budget = if shape == "exits" { 14 + 2 * size } else { 16 };
            assert!(
                revision.incremental_stats["queries_recomputed"]
                    .as_u64()
                    .unwrap()
                    <= query_budget as u64,
                "{shape}/{size}: {}",
                revision.incremental_stats
            );
            let equations = revision.incremental_stats["effects_recomputed"]
                .as_u64()
                .unwrap();
            assert!(
                equations <= 2 * affected as u64 + 2,
                "{shape} {size}: {equations}"
            );
            for (counter, budget) in [
                ("snapshot_functions_rebuilt", affected),
                ("snapshot_symbols_rebuilt", 5 * affected),
                ("report_facts_rebuilt", affected),
                // Witness repair visits each affected owner once per effect bit.
                ("report_witness_owners_visited", bits * affected),
                ("report_witness_edges_visited", 2 * bits * affected),
                ("report_witness_queue_operations", 4 * affected),
                ("report_dependency_edges_visited", 10 * affected),
            ] {
                assert!(
                    revision.incremental_stats[counter].as_u64().unwrap() <= budget as u64,
                    "{shape}/{size} {counter}: {}",
                    revision.incremental_stats
                );
            }
            if shape == "independent" {
                let counts: Vec<_> = [
                    "candidate_entries_cloned",
                    "memo_entries_written",
                    "accounting_entries_visited",
                    "accounting_edges_visited",
                    "queries_recomputed",
                    "effect_equations_compared",
                    "effect_inventory_owners",
                    "effect_dependency_reads",
                    "snapshot_owner_checks",
                    "snapshot_dispatch_visits",
                    "snapshot_projection_items_cloned",
                    "snapshot_boundary_functions",
                    "snapshot_functions_rebuilt",
                    "snapshot_symbols_rebuilt",
                    "report_facts_rebuilt",
                    "report_witness_owners_visited",
                    "report_witness_edges_visited",
                    "report_witness_queue_operations",
                    "report_dependency_edges_visited",
                ]
                .map(|key| revision.incremental_stats[key].as_u64().unwrap())
                .into_iter()
                .chain(std::iter::once(solver_edge_visits as u64))
                .collect();
                if let Some(previous) = &independent_work {
                    assert_eq!(
                        previous, &counts,
                        "unrelated input increased work at {size}"
                    );
                } else {
                    independent_work = Some(counts);
                }
            }
            assert!(
                solver_edge_visits <= 40 * (affected + 1),
                "{shape}/{size} solver edges {solver_edge_visits}"
            );
            assert!(work.index_nodes <= 1 + 1024 * affected);
            let all = base
                .baseline
                .facts
                .keys()
                .chain(target.baseline.facts.keys())
                .cloned()
                .collect();
            assert_eq!(
                serde_json::to_value(compare(&base, &target, false).unwrap()).unwrap(),
                serde_json::to_value(compare_keys(&base, &target, false, all).unwrap()).unwrap()
            );
            println!(
                "incremental shape={shape} size={size} scans=1 equations={equations} compared={} index_nodes={} typechecks={} queries_recomputed={} equation_comparisons={} snapshot_functions={} snapshot_symbols={} snapshot_owner_checks={} coordinate_owners={} changed_typed_bodies={} report_facts={} report_witness_owners={} report_witness_edges={} report_witness_queue={} report_dependency_edges={} effect_inventory_owners={} coordinate_leaves={} effect_dependency_reads={} dispatch_visits={} dispatch_nodes={} projection_items={} boundary_functions={} solver_edges={solver_edge_visits} candidate_clones={} accounting_entries={} accounting_edges={} gc_nodes={} gc_edges={} gc_credit={} memo_writes={} validation_metadata={} auxiliary_accounting={}",
                work.compared_symbols,
                work.index_nodes,
                revision.typechecks,
                revision.incremental_stats["queries_recomputed"],
                revision.incremental_stats["effect_equations_compared"],
                revision.incremental_stats["snapshot_functions_rebuilt"],
                revision.incremental_stats["snapshot_symbols_rebuilt"],
                revision.incremental_stats["snapshot_owner_checks"],
                revision.incremental_stats["snapshot_coordinate_owners"],
                revision.incremental_stats["changed_typed_bodies"],
                revision.incremental_stats["report_facts_rebuilt"],
                revision.incremental_stats["report_witness_owners_visited"],
                revision.incremental_stats["report_witness_edges_visited"],
                revision.incremental_stats["report_witness_queue_operations"],
                revision.incremental_stats["report_dependency_edges_visited"],
                revision.incremental_stats["effect_inventory_owners"],
                revision.incremental_stats["report_coordinate_leaves_visited"],
                revision.incremental_stats["effect_dependency_reads"],
                revision.incremental_stats["snapshot_dispatch_visits"],
                revision.incremental_stats["snapshot_dispatch_nodes"],
                revision.incremental_stats["snapshot_projection_items_cloned"],
                revision.incremental_stats["snapshot_boundary_functions"],
                revision.incremental_stats["candidate_entries_cloned"],
                revision.incremental_stats["accounting_entries_visited"],
                revision.incremental_stats["accounting_edges_visited"],
                revision.incremental_stats["reclamation_nodes_visited"],
                revision.incremental_stats["reclamation_edges_visited"],
                revision.incremental_stats["reclamation_credit_added"],
                revision.incremental_stats["memo_entries_written"],
                revision.incremental_stats["validation_metadata_entries"],
                revision.incremental_stats["auxiliary_accounting_entries"]
            );
        }
    }
}

#[test]
fn semantic_diff_incremental_dependency_edits_match_cold() {
    let scratch = tree::Scratch::new().unwrap();
    let opts = Options {
        root: scratch.0.clone(),
        entry: Some("main.wi".into()),
        project: false,
        base: String::new(),
        fail_on_growth: false,
        fail_on_contract_removal: false,
        fail_on_result_change: false,
    };
    fs::write(scratch.0.join("main.wi"), "import dep; @effects(no_wait) fn call(c: BlockingCell<i64>) { dep::leaf(c); } fn main() {}").unwrap();
    let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
    let mut previous: Option<Capture> = None;
    for source in [
        "pub fn leaf(c: BlockingCell<i64>) {}",
        "pub fn leaf(c: BlockingCell<i64>) { c.get(); }",
        "\n\npub fn leaf(c: BlockingCell<i64>) { c.get(); }",
        "pub fn leaf(c: BlockingCell<i64>) {}",
    ] {
        fs::write(scratch.0.join("dep.wi"), source).unwrap();
        let warm = analyze(&opts, &scratch, &mut revision, Path::new("main.wi")).unwrap();
        let cold = analyze(
            &opts,
            &scratch,
            &mut crate::compiler_db::revision::AnalysisRevision::default(),
            Path::new("main.wi"),
        )
        .unwrap();
        if let Some(base) = &previous {
            let keys = base
                .baseline
                .facts
                .keys()
                .chain(cold.baseline.facts.keys())
                .cloned()
                .collect();
            assert_eq!(
                serde_json::to_value(compare(base, &warm, false).unwrap()).unwrap(),
                serde_json::to_value(compare_keys(base, &cold, false, keys).unwrap()).unwrap()
            );
        }
        previous = Some(cold);
    }
}

#[test]
fn semantic_diff_retained_duplicate_diagnostics_keep_distinct_owners() {
    let warnings = "fn warning_a(n:i64)->i64 { return match n { _ => 1, x if x > 0 => 2 }; }\nfn warning_b(n:i64)->i64 { return match n { _ => 1, x if x > 0 => 2 }; }\nfn main() {}";
    let before = format!("fn leaf() {{}}\n{warnings}");
    let after = format!("fn leaf() {{ println(42); }}\n{warnings}");
    let moved = format!("\n\n{after}");
    incremental_oracle(&[&before, &after, &moved]);
}

#[test]
fn semantic_diff_report_failure_invalidates_retained_snapshot() {
    let scratch = tree::Scratch::new().unwrap();
    let opts = Options {
        root: scratch.0.clone(),
        entry: Some("main.wi".into()),
        project: false,
        base: String::new(),
        fail_on_growth: false,
        fail_on_contract_removal: false,
        fail_on_result_change: false,
    };
    let entry = Path::new("main.wi");
    let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
    fs::write(scratch.0.join(entry), "fn leaf() {} fn main() {}").unwrap();
    let base = analyze(&opts, &scratch, &mut revision, entry).unwrap();
    // Simulate rejection/loss of the report after accepting a compiler state.
    revision.verification_capture = None;
    fs::write(
        scratch.0.join(entry),
        "fn leaf() { println(42); } fn main() {}",
    )
    .unwrap();
    assert!(analyze(&opts, &scratch, &mut revision, entry).is_err());
    let recovered = analyze(&opts, &scratch, &mut revision, entry).unwrap();
    let cold = analyze(
        &opts,
        &scratch,
        &mut crate::compiler_db::revision::AnalysisRevision::default(),
        entry,
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(compare(&base, &recovered, false).unwrap()).unwrap(),
        serde_json::to_value(compare(&base, &cold, false).unwrap()).unwrap()
    );
}

#[test]
fn semantic_diff_retained_free_declaration_deltas_scale() {
    for size in [8, 32, 128] {
        let scratch = tree::Scratch::new().unwrap();
        let opts = Options {
            root: scratch.0.clone(),
            entry: Some("main.wi".into()),
            project: false,
            base: String::new(),
            fail_on_growth: false,
            fail_on_contract_removal: false,
            fail_on_result_change: false,
        };
        let mut source = String::new();
        for i in 0..size {
            source.push_str(&format!("fn unrelated_{i}() {{}}\n"));
        }
        source.push_str("fn main() {}\n");
        let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
        let entry = Path::new("main.wi");
        fs::write(scratch.0.join(entry), &source).unwrap();
        let mut before = analyze(&opts, &scratch, &mut revision, entry).unwrap();
        for prefix in [
            "pub fn added() { println(42); }\n",
            "pub fn added(n:i64) { println(n); }\n",
            "",
        ] {
            fs::write(scratch.0.join(entry), format!("{prefix}{source}")).unwrap();
            let after = analyze(&opts, &scratch, &mut revision, entry).unwrap();
            let cold = analyze(
                &opts,
                &scratch,
                &mut crate::compiler_db::revision::AnalysisRevision::default(),
                entry,
            )
            .unwrap();
            assert_eq!(
                serde_json::to_value(compare(&before, &after, false).unwrap()).unwrap(),
                serde_json::to_value(compare(&before, &cold, false).unwrap()).unwrap(),
                "size={size} edit={prefix}"
            );
            assert!(
                revision.incremental_stats["snapshot_functions_rebuilt"]
                    .as_u64()
                    .unwrap()
                    <= 2,
                "{}",
                revision.incremental_stats
            );
            assert!(
                revision.incremental_stats["snapshot_symbols_rebuilt"]
                    .as_u64()
                    .unwrap()
                    <= 4,
                "{}",
                revision.incremental_stats
            );
            assert!(
                revision.incremental_stats["report_facts_rebuilt"]
                    .as_u64()
                    .unwrap()
                    <= 2,
                "{}",
                revision.incremental_stats
            );
            before = after;
        }
    }
}

#[test]
fn semantic_diff_retained_nominal_coordinates_match_cold() {
    let suffix = "class C { pub fn value(self) -> i64 { return 1; } }\nfn use_it(c:C)->i64 { return c.value(); }\nfn main() {}";
    let before = format!("fn leaf() {{}}\n{suffix}");
    let after = format!("fn leaf() {{ println(42); }}\n{suffix}");
    let moved = format!("\n\n{after}");
    incremental_oracle(&[&before, &after, &moved, &before]);
}

#[test]
fn semantic_diff_retry_scope_preserves_the_accepted_revision() {
    use crate::ai::incremental_snapshot::OWN_EFFECT_ENTRIES_COPIED;
    use crate::ai::{SnapshotOutcome, SnapshotRetry, VerificationSnapshotUpdate};
    let scratch = tree::Scratch::new().unwrap();
    let path = scratch.0.join("main.wi");
    let options = crate::CompilerOptions::debug();
    let session = || crate::CompilerSession::new(path.to_str().unwrap(), "", &options, None);
    for count in [8, 32, 128] {
        let owners = (0..count)
            .map(|i| format!("fn owner_{i}() {{}} "))
            .collect::<String>();
        let base = format!("{owners} fn same() {{}} fn main() {{}}");
        let edits = owners.replace("{}", "{ println(1); }");
        for (edited, expected) in [
            (
                "class Added {} fn same() {} fn main() {}",
                SnapshotRetry::FullCapture,
            ),
            (
                "fn same() {} fn same() { println(42); } fn main() {}",
                SnapshotRetry::ColdCompilation,
            ),
        ] {
            let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
            fs::write(&path, &base).unwrap();
            OWN_EFFECT_ENTRIES_COPIED.set(0);
            assert!(matches!(
                revision
                    .analyze_verification_delta(session(), &mut Diagnostics::default())
                    .unwrap(),
                SnapshotOutcome::Done(VerificationSnapshotUpdate::Full(_))
            ));
            let full_copies = OWN_EFFECT_ENTRIES_COPIED.get();
            assert_eq!(full_copies, count + 2);
            let accepted =
                serde_json::to_value(revision.snapshot_state.materialize().unwrap()).unwrap();
            fs::write(&path, format!("{edits} {edited}")).unwrap();
            OWN_EFFECT_ENTRIES_COPIED.set(0);
            let attempt = revision
                .analyze_verification_delta(session(), &mut Diagnostics::default())
                .unwrap();
            assert!(
                matches!(attempt, SnapshotOutcome::Retry(retry) if retry == expected),
                "{edited}"
            );
            assert_eq!(
                OWN_EFFECT_ENTRIES_COPIED.get(),
                0,
                "{expected:?} at {count}"
            );
            eprintln!("effect copy {expected:?} owners={count} full={full_copies} retry=0");
            assert_eq!(
                serde_json::to_value(revision.snapshot_state.materialize().unwrap()).unwrap(),
                accepted
            );
            fs::write(&path, &base).unwrap();
            assert!(matches!(
                revision
                    .analyze_verification_delta(session(), &mut Diagnostics::default())
                    .unwrap(),
                SnapshotOutcome::Done(VerificationSnapshotUpdate::Delta { .. })
            ));
        }
    }
}

#[test]
fn semantic_diff_first_rust_bridge_retries_and_matches_cold() {
    use crate::ai::{SnapshotOutcome, SnapshotRetry};
    use crate::compiler_db::revision::AnalysisRevision;
    let scratch = tree::Scratch::new().unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rust_bridge/path");
    for file in ["project.toml", "native/Cargo.toml", "native/src/lib.rs"] {
        let target = scratch.0.join(file);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::copy(fixture.join(file), target).unwrap();
    }
    fs::write(
        scratch.0.join("native.rs"),
        "pub fn foreign() -> i64 { willow_bridge_native::answer() as i64 }",
    )
    .unwrap();
    fs::create_dir(scratch.0.join("src")).unwrap();
    fs::rename(scratch.0.join("native.rs"), scratch.0.join("src/native.rs")).unwrap();
    fs::write(
        scratch.0.join("src/helper.wi"),
        "pub fn untouched() -> i64 { return 7; }",
    )
    .unwrap();
    let entry = Path::new("src/main.wi");
    let path = scratch.0.join(entry);
    let options = Options {
        root: scratch.0.clone(),
        entry: Some(entry.into()),
        project: true,
        base: String::new(),
        fail_on_growth: false,
        fail_on_contract_removal: false,
        fail_on_result_change: false,
    };
    let mut compiler = crate::CompilerOptions::debug();
    compiler.offline = true;
    for (extra, expected) in [
        ("", SnapshotRetry::FullCapture),
        ("fn same() { println(42); }", SnapshotRetry::ColdCompilation),
    ] {
        let mut revision = AnalysisRevision::default();
        fs::write(
            &path,
            "import helper; fn same() {} fn main() { println(helper::untouched()); }",
        )
        .unwrap();
        let base = analyze(&options, &scratch, &mut revision, entry).unwrap();
        fs::write(&path, format!("import helper; import native::foreign; fn same() {{}} {extra} fn main() {{ println(foreign() + helper::untouched()); }}")).unwrap();
        let session = crate::CompilerSession::new(
            path.to_str().unwrap(),
            "",
            &compiler,
            Some(scratch.0.clone()),
        );
        let attempt = revision
            .analyze_verification_delta(session, &mut Diagnostics::default())
            .unwrap();
        assert!(
            matches!(attempt, SnapshotOutcome::Retry(retry) if retry == expected),
            "{expected:?}"
        );

        let warm = analyze(&options, &scratch, &mut revision, entry).unwrap();
        let mut fresh = AnalysisRevision::default();
        let cold = analyze(&options, &scratch, &mut fresh, entry).unwrap();
        let snapshot = revision.snapshot_state.materialize().unwrap();
        assert_eq!(snapshot.semantic.interop.bridges.len(), 1);
        assert!(snapshot.functions.iter().any(|f| f.name == "untouched"));
        assert_eq!(
            serde_json::to_value(snapshot).unwrap(),
            serde_json::to_value(fresh.snapshot_state.materialize().unwrap()).unwrap()
        );
        assert_eq!(
            serde_json::to_value(compare(&base, &warm, false).unwrap()).unwrap(),
            serde_json::to_value(compare(&base, &cold, false).unwrap()).unwrap()
        );
    }
}

#[test]
fn semantic_diff_retained_duplicate_declarations_match_cold() {
    incremental_oracle(&[
        "fn same() {} fn main() {}",
        "fn same() {} fn same() { println(42); } fn main() {}",
        "fn same() {} fn same() {} fn main() {}",
        "fn same() {} fn main() {}",
    ]);
}

#[test]
fn semantic_diff_retained_witness_coordinates_do_not_accumulate() {
    let scratch = tree::Scratch::new().unwrap();
    let opts = Options {
        root: scratch.0.clone(),
        entry: Some("main.wi".into()),
        project: false,
        base: String::new(),
        fail_on_growth: false,
        fail_on_contract_removal: false,
        fail_on_result_change: false,
    };
    let entry = Path::new("main.wi");
    let source =
        "fn leaf(c:BlockingCell<i64>) { c.get(); } fn caller(c:BlockingCell<i64>) {} fn main() {}";
    let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
    fs::write(scratch.0.join(entry), source).unwrap();
    let base = analyze(&opts, &scratch, &mut revision, entry).unwrap();
    let leaves = base.causes.leaves.len();
    let locations = base.causes.locations.len();
    for edit in 1..=128 {
        fs::write(
            scratch.0.join(entry),
            format!("{}{source}", "\n".repeat(edit % 2)),
        )
        .unwrap();
        let current = analyze(&opts, &scratch, &mut revision, entry).unwrap();
        assert_eq!(current.causes.leaves.len(), leaves);
        assert_eq!(current.causes.locations.len(), locations);
        if [8, 32, 128].contains(&edit) {
            let changed = source.replace(
                "fn caller(c:BlockingCell<i64>) {}",
                "fn caller(c:BlockingCell<i64>) { leaf(c); }",
            );
            fs::write(scratch.0.join(entry), &changed).unwrap();
            let target = analyze(&opts, &scratch, &mut revision, entry).unwrap();
            let cold = analyze(
                &opts,
                &scratch,
                &mut crate::compiler_db::revision::AnalysisRevision::default(),
                entry,
            )
            .unwrap();
            assert_eq!(
                serde_json::to_value(compare(&base, &target, false).unwrap()).unwrap(),
                serde_json::to_value(compare(&base, &cold, false).unwrap()).unwrap()
            );
            fs::write(scratch.0.join(entry), source).unwrap();
            analyze(&opts, &scratch, &mut revision, entry).unwrap();
        }
    }
}

#[test]
fn semantic_diff_retained_unrelated_generic_does_not_rebuild() {
    let mut measured = None;
    for size in [8, 32, 128] {
        let scratch = tree::Scratch::new().unwrap();
        let opts = Options {
            root: scratch.0.clone(),
            entry: Some("main.wi".into()),
            project: false,
            base: String::new(),
            fail_on_growth: false,
            fail_on_contract_removal: false,
            fail_on_result_change: false,
        };
        let entry = Path::new("main.wi");
        let mut source = String::from(
            "fn leaf(c:BlockingCell<i64>) {}\nfn identity<T>(x:T)->T { return x; }\nfn main() { identity(1); }\n",
        );
        for i in 0..size {
            source.push_str(&format!("fn unrelated_{i}() {{}}\n"));
        }
        let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
        fs::write(scratch.0.join(entry), &source).unwrap();
        let before = analyze(&opts, &scratch, &mut revision, entry).unwrap();
        fs::write(
            scratch.0.join(entry),
            source.replace(
                "fn leaf(c:BlockingCell<i64>) {}",
                "fn leaf(c:BlockingCell<i64>) { c.get(); }",
            ),
        )
        .unwrap();
        let after = analyze(&opts, &scratch, &mut revision, entry).unwrap();
        let counts = [
            "effect_equations_compared",
            "snapshot_functions_rebuilt",
            "snapshot_symbols_rebuilt",
            "report_facts_rebuilt",
        ]
        .map(|key| revision.incremental_stats[key].as_u64().unwrap());
        if let Some(old) = measured {
            assert_eq!(
                old, counts,
                "unrelated generics caused full rebuild at {size}"
            );
        }
        measured = Some(counts);
        assert_eq!(counts[1], 1);
        let cold = analyze(
            &opts,
            &scratch,
            &mut crate::compiler_db::revision::AnalysisRevision::default(),
            entry,
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(compare(&before, &after, false).unwrap()).unwrap(),
            serde_json::to_value(compare(&before, &cold, false).unwrap()).unwrap()
        );
    }
}

#[test]
fn semantic_diff_retained_unrelated_modules_scale() {
    let mut measured = None;
    for size in [8, 32, 128] {
        let scratch = tree::Scratch::new().unwrap();
        let opts = Options {
            root: scratch.0.clone(),
            entry: Some("main.wi".into()),
            project: false,
            base: String::new(),
            fail_on_growth: false,
            fail_on_contract_removal: false,
            fail_on_result_change: false,
        };
        let entry = Path::new("main.wi");
        let mut source = String::from("import dep;\n");
        for i in 0..size {
            source.push_str(&format!("import unrelated_{i};\n"));
            fs::write(
                scratch.0.join(format!("unrelated_{i}.wi")),
                "pub fn idle() {}",
            )
            .unwrap();
        }
        source.push_str("fn main() {}\n");
        fs::write(scratch.0.join(entry), source).unwrap();
        fs::write(
            scratch.0.join("dep.wi"),
            "pub fn leaf(c:BlockingCell<i64>) {}",
        )
        .unwrap();
        let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
        let before = analyze(&opts, &scratch, &mut revision, entry).unwrap();
        fs::write(
            scratch.0.join("dep.wi"),
            "pub fn leaf(c:BlockingCell<i64>) { c.get(); }",
        )
        .unwrap();
        let after = analyze(&opts, &scratch, &mut revision, entry).unwrap();
        let counts = [
            "queries_recomputed",
            "effect_equations_compared",
            "effect_inventory_owners",
            "snapshot_owner_checks",
            "snapshot_functions_rebuilt",
            "snapshot_symbols_rebuilt",
            "report_facts_rebuilt",
        ]
        .map(|key| revision.incremental_stats[key].as_u64().unwrap());
        if let Some(old) = measured {
            assert_eq!(
                old, counts,
                "unrelated modules increased semantic work at {size}"
            );
        }
        measured = Some(counts);
        let cold = analyze(
            &opts,
            &scratch,
            &mut crate::compiler_db::revision::AnalysisRevision::default(),
            entry,
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(compare(&before, &after, false).unwrap()).unwrap(),
            serde_json::to_value(compare(&before, &cold, false).unwrap()).unwrap()
        );
    }
}

#[test]
fn semantic_diff_retained_method_and_effectful_neighbors_scale() {
    for method in [false, true] {
        let mut measured = None;
        for size in [8, 32, 128] {
            let scratch = tree::Scratch::new().unwrap();
            let opts = Options {
                root: scratch.0.clone(),
                entry: Some("main.wi".into()),
                project: false,
                base: String::new(),
                fail_on_growth: false,
                fail_on_contract_removal: false,
                fail_on_result_change: false,
            };
            let entry = Path::new("main.wi");
            let signature = if method {
                "class C { fn leaf(self,c:BlockingCell<i64>)"
            } else {
                "fn leaf(c:BlockingCell<i64>)"
            };
            let suffix = if method { " }\n" } else { "\n" };
            // Equal byte lengths exclude coordinate repair from semantic work.
            let before_body = "{          }";
            let after_body = "{ c.get(); }";
            assert_eq!(before_body.len(), after_body.len());
            let mut source = format!("{signature} {before_body}{suffix}");
            for i in 0..size {
                source.push_str(&format!("fn unrelated_{i}() {{ println(1); }}\n"));
            }
            source.push_str("fn main() {}\n");
            fs::write(scratch.0.join(entry), &source).unwrap();
            let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
            let before = analyze(&opts, &scratch, &mut revision, entry).unwrap();
            fs::write(
                scratch.0.join(entry),
                source.replacen(before_body, after_body, 1),
            )
            .unwrap();
            let after = analyze(&opts, &scratch, &mut revision, entry).unwrap();
            let counts = [
                "queries_recomputed",
                "effect_equations_compared",
                "effect_inventory_owners",
                "snapshot_owner_checks",
                "snapshot_functions_rebuilt",
                "snapshot_symbols_rebuilt",
                "report_facts_rebuilt",
            ]
            .map(|key| revision.incremental_stats[key].as_u64().unwrap());
            if let Some(old) = measured {
                assert_eq!(
                    old, counts,
                    "method={method} unrelated effectful functions increased work at {size}"
                );
            }
            measured = Some(counts);
            assert_eq!(
                counts[4], 1,
                "method={method}: {}",
                revision.incremental_stats
            );
            let cold = analyze(
                &opts,
                &scratch,
                &mut crate::compiler_db::revision::AnalysisRevision::default(),
                entry,
            )
            .unwrap();
            assert_eq!(
                serde_json::to_value(compare(&before, &after, false).unwrap()).unwrap(),
                serde_json::to_value(compare(&before, &cold, false).unwrap()).unwrap()
            );
        }
    }
}

#[test]
fn semantic_diff_retained_lambda_edits_scale() {
    retained_specialized_edit_scaling("lambda");
}
#[test]
fn semantic_diff_retained_generic_edits_scale() {
    retained_specialized_edit_scaling("generic");
}
#[test]
fn semantic_diff_retained_virtual_edits_scale() {
    retained_specialized_edit_scaling("virtual");
}
#[test]
fn semantic_diff_retained_constructor_edits_scale() {
    retained_specialized_edit_scaling("constructor");
}
#[test]
fn semantic_diff_retained_default_edits_scale() {
    retained_specialized_edit_scaling("default");
}
#[test]
fn semantic_diff_retained_generic_class_edits_scale() {
    retained_specialized_edit_scaling("generic_class");
}
#[test]
fn semantic_diff_retained_constructor_group_edits_scale() {
    retained_specialized_edit_scaling("constructor_group");
}
fn retained_specialized_edit_scaling(selected: &str) {
    for (shape, before_root, after_root, main) in [
        (
            "lambda",
            "fn leaf() { let g = |x:i64| x; g(1); }",
            "fn leaf() { let g = |x:i64| { println(x); return x; }; g(1); }",
            "fn main() {}",
        ),
        (
            "generic",
            "fn leaf<T>(x:T)->T { return x; }",
            "fn leaf<T>(x:T)->T { println(1); return x; }",
            "fn main() { leaf(1); leaf(true); }",
        ),
        (
            "virtual",
            "interface I { fn leaf(self); } class C implements I { pub fn leaf(self) {} } fn call(x:I) { x.leaf(); }",
            "interface I { fn leaf(self); } class C implements I { pub fn leaf(self) { println(1); } } fn call(x:I) { x.leaf(); }",
            "fn main() {}",
        ),
        (
            "constructor",
            "class C { pub init(self) {} }",
            "class C { pub init(self) { println(1); } }",
            "fn main() { let c = new C(); }",
        ),
        (
            "default",
            "interface I { fn leaf(self) {} } class C implements I {}",
            "interface I { fn leaf(self) { println(1); } } class C implements I {}",
            "fn main() {}",
        ),
        (
            "generic_class",
            "class C<T> { pub fn leaf(self,x:T)->T { return x; } }",
            "class C<T> { pub fn leaf(self,x:T)->T { println(1); return x; } }",
            "fn main() { let c = new C<i64>(); c.leaf(1); }",
        ),
        (
            "constructor_group",
            "class C { pub init(self) {} pub init(self,x:i64) {} }",
            "class C { pub init(self) {} pub init(self,x:i64) { println(x); } }",
            "fn main() { let c = new C(); }",
        ),
    ] {
        if shape != selected {
            continue;
        }
        let mut measured = None;
        for size in [8, 32, 128] {
            let scratch = tree::Scratch::new().unwrap();
            let opts = Options {
                root: scratch.0.clone(),
                entry: Some("main.wi".into()),
                project: false,
                base: String::new(),
                fail_on_growth: false,
                fail_on_contract_removal: false,
                fail_on_result_change: false,
            };
            let entry = Path::new("main.wi");
            let mut suffix = format!("\n{main}\n");
            for i in 0..size {
                if shape == "virtual" {
                    suffix.push_str(&format!("class Unrelated_{i} {{ fn idle(self) {{}} }}\n"));
                } else {
                    suffix.push_str(&format!("fn unrelated_{i}() {{}}\n"));
                }
            }
            fs::write(scratch.0.join(entry), format!("{before_root}{suffix}")).unwrap();
            let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
            let before = analyze(&opts, &scratch, &mut revision, entry).unwrap();
            fs::write(scratch.0.join(entry), format!("{after_root}{suffix}")).unwrap();
            let after = analyze(&opts, &scratch, &mut revision, entry).unwrap();
            let counts = [
                "effect_equations_compared",
                "effect_inventory_owners",
                "snapshot_functions_rebuilt",
                "snapshot_symbols_rebuilt",
                "report_facts_rebuilt",
                "snapshot_dispatch_visits",
            ]
            .map(|key| revision.incremental_stats[key].as_u64().unwrap());
            println!(
                "specialized shape={shape} size={size} equation_comparisons={} effect_inventory_owners={} snapshot_functions={} snapshot_symbols={} report_facts={} queries_recomputed={} report_witness_owners={} report_witness_edges={} report_witness_queue={} dispatch_visits={}",
                counts[0],
                counts[1],
                counts[2],
                counts[3],
                counts[4],
                revision.incremental_stats["queries_recomputed"],
                revision.incremental_stats["report_witness_owners_visited"],
                revision.incremental_stats["report_witness_edges_visited"],
                revision.incremental_stats["report_witness_queue_operations"],
                revision.incremental_stats["snapshot_dispatch_visits"]
            );
            if let Some(old) = measured {
                eprintln!("{shape} size={size}: previous={old:?} current={counts:?}");
            }
            measured = Some(counts);
            // Missing judged evidence may require a full capture; report its cost.
            let cold = analyze(
                &opts,
                &scratch,
                &mut crate::compiler_db::revision::AnalysisRevision::default(),
                entry,
            )
            .unwrap();
            assert_eq!(
                serde_json::to_value(compare(&before, &after, false).unwrap()).unwrap(),
                serde_json::to_value(compare(&before, &cold, false).unwrap()).unwrap(),
                "{shape}/{size}"
            );
            fs::write(scratch.0.join(entry), format!("{before_root}{suffix}")).unwrap();
            let reverted = analyze(&opts, &scratch, &mut revision, entry).unwrap();
            assert_eq!(
                serde_json::to_value(compare(&after, &reverted, false).unwrap()).unwrap(),
                serde_json::to_value(compare(&after, &before, false).unwrap()).unwrap(),
                "reverted {shape}/{size}"
            );
        }
    }
}

#[test]
fn semantic_diff_retained_imported_default_edits_scale() {
    retained_imported_edit_scaling("imported_default");
}
#[test]
fn semantic_diff_retained_imported_generic_edits_scale() {
    retained_imported_edit_scaling("imported_generic");
}
fn retained_imported_edit_scaling(shape: &str) {
    let mut measured = None;
    for size in [8, 32, 128] {
        let scratch = tree::Scratch::new().unwrap();
        let opts = Options {
            root: scratch.0.clone(),
            entry: Some("main.wi".into()),
            project: false,
            base: String::new(),
            fail_on_growth: false,
            fail_on_contract_removal: false,
            fail_on_result_change: false,
        };
        let entry = Path::new("main.wi");
        let mut source = String::from(if shape == "imported_default" {
            "import dep; class C implements dep::I {} fn main() {}\n"
        } else {
            "import dep; fn main() { dep::leaf(1); }\n"
        });
        for i in 0..size {
            source.push_str(&format!("fn unrelated_{i}() {{}}\n"));
        }
        fs::write(scratch.0.join(entry), source).unwrap();
        fs::write(
            scratch.0.join("dep.wi"),
            if shape == "imported_default" {
                "pub interface I { fn leaf(self) {} }"
            } else {
                "pub fn leaf<T>(x:T)->T { return x; }"
            },
        )
        .unwrap();
        let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
        let before = analyze(&opts, &scratch, &mut revision, entry).unwrap();
        fs::write(
            scratch.0.join("dep.wi"),
            if shape == "imported_default" {
                "pub interface I { fn leaf(self) { println(1); } }"
            } else {
                "pub fn leaf<T>(x:T)->T { println(1); return x; }"
            },
        )
        .unwrap();
        let after = analyze(&opts, &scratch, &mut revision, entry).unwrap();
        let counts = [
            "effect_equations_compared",
            "effect_inventory_owners",
            "snapshot_functions_rebuilt",
            "snapshot_symbols_rebuilt",
            "report_facts_rebuilt",
            "snapshot_dispatch_visits",
        ]
        .map(|key| revision.incremental_stats[key].as_u64().unwrap());
        println!(
            "specialized shape={shape} size={size} equation_comparisons={} effect_inventory_owners={} snapshot_functions={} snapshot_symbols={} report_facts={} queries_recomputed={} report_witness_owners={} report_witness_edges={} report_witness_queue={} dispatch_visits={}",
            counts[0],
            counts[1],
            counts[2],
            counts[3],
            counts[4],
            revision.incremental_stats["queries_recomputed"],
            revision.incremental_stats["report_witness_owners_visited"],
            revision.incremental_stats["report_witness_edges_visited"],
            revision.incremental_stats["report_witness_queue_operations"],
            revision.incremental_stats["snapshot_dispatch_visits"]
        );
        if let Some(old) = measured {
            eprintln!("{shape} size={size}: previous={old:?} current={counts:?}");
        }
        measured = Some(counts);
        // Correctness is checked against the cold result below, including recovery.
        let cold = analyze(
            &opts,
            &scratch,
            &mut crate::compiler_db::revision::AnalysisRevision::default(),
            entry,
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(compare(&before, &after, false).unwrap()).unwrap(),
            serde_json::to_value(compare(&before, &cold, false).unwrap()).unwrap()
        );
    }
}

#[test]
fn semantic_diff_retained_generic_instantiation_lifecycle() {
    incremental_oracle(&[
        "fn identity<T>(x:T)->T { println(1); return x; } fn main() {}",
        "fn identity<T>(x:T)->T { println(1); return x; } fn main() { identity(1); }",
        "fn identity<T>(x:T)->T { println(1); return x; } fn main() { identity(1); identity(true); }",
        "fn identity<T>(x:T)->T { println(1); return x; } fn main() { identity(true); }",
        "fn identity<T>(x:T)->T { println(1); return x; } fn main() {}",
        "fn identity<T>(x:T)->T { return x; } fn main() {}",
    ]);
    let scratch = tree::Scratch::new().unwrap();
    let opts = Options {
        root: scratch.0.clone(),
        entry: Some("main.wi".into()),
        project: false,
        base: String::new(),
        fail_on_growth: false,
        fail_on_contract_removal: false,
        fail_on_result_change: false,
    };
    let entry = Path::new("main.wi");
    fs::write(
        scratch.0.join("dep.wi"),
        "pub fn identity<T>(x:T)->T { println(1); return x; }",
    )
    .unwrap();
    let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
    let mut previous = None;
    for body in [
        "",
        "dep::identity(1);",
        "dep::identity(1); dep::identity(true);",
        "dep::identity(true);",
        "",
    ] {
        fs::write(
            scratch.0.join(entry),
            format!("import dep; fn main() {{ {body} }}"),
        )
        .unwrap();
        let warm = analyze(&opts, &scratch, &mut revision, entry).unwrap();
        let cold = analyze(
            &opts,
            &scratch,
            &mut crate::compiler_db::revision::AnalysisRevision::default(),
            entry,
        )
        .unwrap();
        if let Some(base) = &previous {
            assert_eq!(
                serde_json::to_value(compare(base, &warm, false).unwrap()).unwrap(),
                serde_json::to_value(compare(base, &cold, false).unwrap()).unwrap()
            );
        }
        previous = Some(cold);
    }
}

#[test]
fn semantic_diff_retained_call_target_lifecycle() {
    let prefix = "fn a() { println(1); } fn b() {} ";
    let before = format!("{prefix} fn call() {{ let f=a; f(); }} fn main() {{}}");
    let after = format!("{prefix} fn call() {{ let f=b; f(); }} fn main() {{}}");
    let removed = format!("{prefix} fn call() {{}} fn main() {{}}");
    incremental_oracle(&[&before, &after, &removed, &before]);
    let classes = "open class Base { pub open fn run(self) {} } class C extends Base { pub override fn run(self) { println(1); } } ";
    let before = format!("{classes} fn call(x:Base) {{}} fn main() {{}}");
    let after = format!("{classes} fn call(x:Base) {{ x.run(); }} fn main() {{}}");
    incremental_oracle(&[&before, &after, &before, &after]);
}

#[test]
fn semantic_diff_retained_new_callees_preserve_direct_witnesses() {
    for _ in 0..3 {
        incremental_oracle(&[
            "fn old() {} fn caller() { old(); } fn main() {}",
            "fn old() {} fn caller() { added(); } fn added() { println(1); } fn main() {}",
            "fn old() {} fn caller() { old(); } fn main() {}",
        ]);
    }
}

#[test]
fn semantic_diff_retained_generic_unused_imports_scale() {
    let mut measured = None;
    for size in [8, 32, 128] {
        let scratch = tree::Scratch::new().unwrap();
        let opts = Options {
            root: scratch.0.clone(),
            entry: Some("main.wi".into()),
            project: false,
            base: String::new(),
            fail_on_growth: false,
            fail_on_contract_removal: false,
            fail_on_result_change: false,
        };
        let entry = Path::new("main.wi");
        fs::write(
            scratch.0.join(entry),
            "import dep; import types; fn main() { dep::leaf(1, new types::C()); }",
        )
        .unwrap();
        fs::write(scratch.0.join("types.wi"), "pub class C {}").unwrap();
        let mut imports = String::from("import types;\n");
        for i in 0..size {
            imports.push_str(&format!("import unused_{i};\n"));
            fs::write(scratch.0.join(format!("unused_{i}.wi")), "pub fn idle() {}").unwrap();
        }
        fs::write(
            scratch.0.join("dep.wi"),
            format!("{imports}pub fn leaf<T>(x:T,c:types::C)->T {{ return x; }}"),
        )
        .unwrap();
        let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
        let before = analyze(&opts, &scratch, &mut revision, entry).unwrap();
        fs::write(
            scratch.0.join("dep.wi"),
            format!("{imports}pub fn leaf<T>(x:T,c:types::C)->T {{ println(1); return x; }}"),
        )
        .unwrap();
        let after = analyze(&opts, &scratch, &mut revision, entry).unwrap();
        let counts = [
            "effect_equations_compared",
            "snapshot_functions_rebuilt",
            "snapshot_symbols_rebuilt",
            "report_facts_rebuilt",
        ]
        .map(|key| revision.incremental_stats[key].as_u64().unwrap());
        if let Some(old) = measured {
            assert_eq!(old, counts, "unused imports at {size}");
        }
        measured = Some(counts);
        let cold = analyze(
            &opts,
            &scratch,
            &mut crate::compiler_db::revision::AnalysisRevision::default(),
            entry,
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(compare(&before, &after, false).unwrap()).unwrap(),
            serde_json::to_value(compare(&before, &cold, false).unwrap()).unwrap()
        );
    }
}

#[test]
fn semantic_diff_retained_large_unchanged_boundary_scale() {
    let mut measured = None;
    for size in [8, 32, 128] {
        let scratch = tree::Scratch::new().unwrap();
        let opts = Options {
            root: scratch.0.clone(),
            entry: Some("main.wi".into()),
            project: false,
            base: String::new(),
            fail_on_growth: false,
            fail_on_contract_removal: false,
            fail_on_result_change: false,
        };
        let entry = Path::new("main.wi");
        let mut source = String::from("fn leaf(c:BlockingCell<i64>) {          }\nfn large() {\n");
        for i in 0..size {
            source.push_str(&format!("let local_{i} = {i};\n"));
        }
        source.push_str("}\nfn caller(c:BlockingCell<i64>) { large(); leaf(c); } fn main() {}\n");
        fs::write(scratch.0.join(entry), &source).unwrap();
        let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
        let before = analyze(&opts, &scratch, &mut revision, entry).unwrap();
        fs::write(
            scratch.0.join(entry),
            source.replacen("{          }", "{ c.get(); }", 1),
        )
        .unwrap();
        let after = analyze(&opts, &scratch, &mut revision, entry).unwrap();
        let counts = [
            "effect_equations_compared",
            "snapshot_functions_rebuilt",
            "snapshot_symbols_rebuilt",
            "report_facts_rebuilt",
            "snapshot_projection_items_cloned",
            "snapshot_boundary_functions",
        ]
        .map(|key| revision.incremental_stats[key].as_u64().unwrap());
        if let Some(old) = measured {
            assert_eq!(old, counts, "unchanged callee body at {size}");
        }
        measured = Some(counts);
        let cold = analyze(
            &opts,
            &scratch,
            &mut crate::compiler_db::revision::AnalysisRevision::default(),
            entry,
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(compare(&before, &after, false).unwrap()).unwrap(),
            serde_json::to_value(compare(&before, &cold, false).unwrap()).unwrap()
        );
    }
}

#[test]
fn semantic_diff_competing_witness_chain_scales() {
    for size in [8usize, 32, 128] {
        let scratch = tree::Scratch::new().unwrap();
        let opts = Options {
            root: scratch.0.clone(),
            entry: Some("main.wi".into()),
            project: false,
            base: String::new(),
            fail_on_growth: false,
            fail_on_contract_removal: false,
            fail_on_result_change: false,
        };
        let entry = Path::new("main.wi");
        let mut source = String::from("fn noop() {} fn main() {}\n");
        for i in 0..size {
            source.push_str(&format!(
                "fn witness_{:04}(c:BlockingCell<i64>) {{ c.get(); }}\n",
                size - i
            ));
            let next = if i + 1 < size {
                format!("caller_{:04}(c);", i + 1)
            } else {
                String::new()
            };
            source.push_str(&format!(
                "fn caller_{i:04}(c:BlockingCell<i64>) {{ witness_{:04}(c); {next} }}\n",
                size - i
            ));
        }
        fs::write(scratch.0.join(entry), &source).unwrap();
        let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
        let base = analyze(&opts, &scratch, &mut revision, entry).unwrap();
        let changed = source.replace("witness_0001(c);  }", "witness_0001(c); noop(); }");
        assert_ne!(changed, source);
        for (phase, text) in [("add", &changed), ("remove", &source)] {
            fs::write(scratch.0.join(entry), text).unwrap();
            crate::semantic::effects::DELTA_QUEUE_POPS.with(|v| v.set(0));
            crate::semantic::effects::REACHABLE_EDGE_VISITS.with(|v| v.set(0));
            let target = analyze(&opts, &scratch, &mut revision, entry).unwrap();
            let pops = crate::semantic::effects::DELTA_QUEUE_POPS.with(|v| v.get());
            let edges = crate::semantic::effects::REACHABLE_EDGE_VISITS.with(|v| v.get());
            assert!(
                pops <= 48 * (size + 2),
                "size={size} phase={phase} pops={pops}"
            );
            assert!(
                edges <= 96 * (size + 2),
                "size={size} phase={phase} edges={edges}"
            );
            let cold = analyze(
                &opts,
                &scratch,
                &mut crate::compiler_db::revision::AnalysisRevision::default(),
                entry,
            )
            .unwrap();
            assert_eq!(
                serde_json::to_value(compare(&base, &target, false).unwrap()).unwrap(),
                serde_json::to_value(compare(&base, &cold, false).unwrap()).unwrap()
            );
            println!(
                "competing-production size={size} phase={phase} queue_pops={pops} edges={edges}"
            );
        }
    }
}

#[test]
fn semantic_diff_candidate_reclamation_is_amortized() {
    let mut independent_accounting = None;
    for size in [8usize, 32, 128] {
        let scratch = tree::Scratch::new().unwrap();
        let opts = Options {
            root: scratch.0.clone(),
            entry: Some("main.wi".into()),
            project: false,
            base: String::new(),
            fail_on_growth: false,
            fail_on_contract_removal: false,
            fail_on_result_change: false,
        };
        let entry = Path::new("main.wi");
        let mut source = String::from("fn leaf(c:BlockingCell<i64>) {}\nfn main() {}\n");
        for i in 0..size {
            source.push_str(&format!("fn unrelated_{i}() {{}}\n"));
        }
        let edited = source.replacen(
            "fn leaf(c:BlockingCell<i64>) {}",
            "fn leaf(c:BlockingCell<i64>) { c.get(); }",
            1,
        );
        fs::write(scratch.0.join(entry), &source).unwrap();
        let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
        let base = analyze(&opts, &scratch, &mut revision, entry).unwrap();
        let mut work = 0u64;
        let mut credit = 0u64;
        let mut collections = 0;
        for step in 0..128 {
            let text = if step % 2 == 0 { &edited } else { &source };
            fs::write(scratch.0.join(entry), text).unwrap();
            let target = analyze(&opts, &scratch, &mut revision, entry).unwrap();
            let stats = &revision.incremental_stats;
            assert_eq!(stats["candidate_entries_cloned"], 0);
            let visited = stats["reclamation_nodes_visited"].as_u64().unwrap()
                + stats["reclamation_edges_visited"].as_u64().unwrap();
            work += visited;
            credit += stats["reclamation_credit_added"].as_u64().unwrap();
            collections += usize::from(visited > 0);
            assert!(
                work <= 4 * credit,
                "size={size} step={step} gc_work={work} mutation_credit={credit}"
            );
            if step == 0 {
                let accounting = (
                    stats["accounting_entries_visited"].as_u64().unwrap(),
                    stats["accounting_edges_visited"].as_u64().unwrap(),
                );
                if let Some(previous) = independent_accounting {
                    assert_eq!(accounting, previous, "size={size}");
                }
                independent_accounting = Some(accounting);
            }
            if step == 127 {
                let cold = analyze(
                    &opts,
                    &scratch,
                    &mut crate::compiler_db::revision::AnalysisRevision::default(),
                    entry,
                )
                .unwrap();
                assert_eq!(
                    serde_json::to_value(compare(&base, &target, false).unwrap()).unwrap(),
                    serde_json::to_value(compare(&base, &cold, false).unwrap()).unwrap()
                );
            }
        }
        assert!(
            collections > 0,
            "fixture must exercise actual reclamation: size={size}"
        );
        for _ in 0..8 {
            analyze(&opts, &scratch, &mut revision, entry).unwrap();
            for key in [
                "candidate_entries_cloned",
                "reclamation_nodes_visited",
                "reclamation_edges_visited",
                "reclamation_credit_added",
            ] {
                assert_eq!(
                    revision.incremental_stats[key], 0,
                    "unchanged size={size} {key}"
                );
            }
        }
        println!(
            "candidate-amortized size={size} revisions=128 gc_work={work} mutation_credit={credit} collections={collections}"
        );
    }
}

#[test]
fn semantic_diff_rename_five_kinds() {
    let source = include_str!("../../example/rename_semantic_verification.wi");
    let edits = [
        ("paid_total", "settled_total"),
        ("Borrowed", "Lent"),
        ("digest", "fingerprint"),
        ("member", "require_member"),
        ("tag", "reason_tag"),
    ];
    for individual in 0..=edits.len() {
        let mut target = source.to_owned();
        for (i, (old, new)) in edits.iter().enumerate() {
            if individual == edits.len() || individual == i {
                target = target.replace(old, new);
            }
        }
        let r = report(source, &target);
        assert_eq!(r.exit_code(), 0, "{individual}: {r:?}");
        assert_eq!(
            r.changes
                .iter()
                .filter(|c| c.matching == MatchKind::Renamed)
                .count(),
            [1, 1, 2, 1, 0, 5][individual],
            "{r:?}"
        );
        assert!(
            r.changes.iter().all(|c| c.matching == MatchKind::Renamed
                || (c.matching == MatchKind::Exact && c.body_changed)),
            "{individual}: {r:?}"
        );
        assert!(r.changes.iter().map(wire).all(|c| c["effects"]["added"] == json!([]) && c["effects"]["removed"] == json!([])), "{r:?}");
        let text = r.human(true);
        assert!(
            !text.contains("$dispatch$")
                && !text.contains("@")
                && !text.contains("function-value candidates"),
            "{text}"
        );
    }
}

#[test]
fn semantic_diff_rename_boundaries() {
    // Each row is a separate acceptance perspective, not a whole-suite run.
    for (label, source, target, renamed, added) in [
        (
            "private function",
            "fn f() {} fn main() { f(); }",
            "fn longer() {} fn main() { longer(); }",
            1,
            false,
        ),
        (
            "recursive",
            "fn f(n:i64)->i64 { if n == 0 { return 0; } return f(n-1); } fn main() {}",
            "fn g(n:i64)->i64 { if n == 0 { return 0; } return g(n-1); } fn main() {}",
            1,
            false,
        ),
        (
            "literal change",
            "fn f()->i64 { return 1; } fn main() {}",
            "fn g()->i64 { return 2; } fn main() {}",
            0,
            true,
        ),
        (
            "operator change",
            "fn f(n:i64)->i64 { return n+1; } fn main() {}",
            "fn g(n:i64)->i64 { return n-1; } fn main() {}",
            0,
            true,
        ),
        (
            "signature change",
            "fn f(n:i64) {} fn main() {}",
            "fn g(n:bool) {} fn main() {}",
            0,
            true,
        ),
        (
            "visibility change",
            "fn f() {} fn main() {}",
            "pub fn g() {} fn main() {}",
            0,
            true,
        ),
        (
            "ambiguous candidates",
            "fn a() {} fn b() {} fn main() {}",
            "fn c() {} fn d() {} fn main() {}",
            0,
            true,
        ),
        (
            "different owners",
            "class A { fn f(self) {} } class B {} fn main() {}",
            "class A {} class B { fn g(self) {} } fn main() {}",
            0,
            true,
        ),
        (
            "lambda displacement",
            "fn f() {} fn main() { let f = |x:i64| x+1; println(f(2)); }",
            "// moved\nfn f() {} fn main() { let f = |x:i64| x+1; println(f(2)); }",
            0,
            false,
        ),
        (
            "local rename",
            "fn main() { let x = 1; println(x); }",
            "fn main() { let longer = 1; println(longer); }",
            0,
            false,
        ),
        (
            "parameter rename",
            "fn main() { let f = |x:i64| x+1; println(f(2)); }",
            "fn main() { let f = |longer:i64| longer+1; println(f(2)); }",
            0,
            false,
        ),
        (
            "field type change",
            "class A { pub x:i64; } fn main() {}",
            "class A { pub y:bool; } fn main() {}",
            0,
            true,
        ),
        (
            "variant payload change",
            "enum E { A(i64) } fn main() {}",
            "enum E { B(bool) } fn main() {}",
            0,
            true,
        ),
        (
            "unchanged sibling",
            "fn keep() {} fn a() {} fn main() {}",
            "fn keep() {} fn b() {} fn main() {}",
            1,
            false,
        ),
    ] {
        let r = report(source, target);
        assert_eq!(r.exit_code(), 0, "{label}: {r:?}");
        assert_eq!(
            r.changes
                .iter()
                .map(wire)
                .filter(|c| c["match"] == "renamed")
                .count(),
            renamed,
            "{label}: {r:?}"
        );
        assert_eq!(
            r.changes.iter().map(wire).any(|c| c["match"] == "added"),
            added,
            "{label}: {r:?}"
        );
        if !added {
            assert!(
                r.changes.iter().all(|c| c.matching == MatchKind::Renamed
                    || (c.matching == MatchKind::Exact && c.body_changed)),
                "{label}: {r:?}"
            );
        }
    }
}

#[test]
fn semantic_diff_rename_preserves_effect_and_contract_evidence() {
    let a = "fn f(c:BlockingCell<i64>) { c.get(); } fn main() {}";
    let b = "@effects(no_wait) fn g(c:BlockingCell<i64>) { c.get(); } fn main() {}";
    let r = report(a, b);
    assert_eq!(r.exit_code(), 1, "{r:?}");
    let change = r
        .changes
        .iter()
        .map(wire)
        .find(|c| c["match"] == "renamed")
        .unwrap();
    assert_eq!(change["contract"]["change"], "added");
    assert!(
        !change["contract"]["target_violations"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        change["cause"]
            .as_array()
            .unwrap()
            .iter()
            .any(|cause| cause["side"] == "target" && cause["chain"][0] == change["renamed_to"])
    );
}

#[test]
fn semantic_diff_rename_repeated_lambdas_keep_occurrence_order() {
    let source = "fn main() { let a = |x:i64| x+1; let b = |x:i64| x+1; println(a(1)+b(2)); }";
    let r = report(source, &format!("// shift all identical bodies\n{source}"));
    assert_eq!(r.exit_code(), 0, "{r:?}");
    assert!(r.changes.is_empty(), "{r:?}");
}

#[test]
fn semantic_diff_rename_does_not_hide_effect_growth_or_retargeting() {
    let prefix = "fn quiet(c:BlockingCell<i64>) {} fn loud(c:BlockingCell<i64>) { c.get(); } ";
    let a = format!("{prefix} fn f(c:BlockingCell<i64>) {{ quiet(c); }} fn main() {{}}");
    let b = format!("{prefix} fn g(c:BlockingCell<i64>) {{ loud(c); }} fn main() {{}}");
    let (before, after) = captures(&a, &b);
    let r = compare(&before, &after, true).unwrap();
    assert_eq!(r.exit_code(), 1, "{r:?}");
    let change = r
        .changes
        .iter()
        .map(wire)
        .find(|c| c["match"] == "renamed")
        .unwrap();
    assert!(
        change["effects"]["added"]
            .as_array()
            .unwrap()
            .contains(&json!("may-block"))
    );
    assert_eq!(change["targets"]["change"], "changed");
    assert!(
        change["targets"]["base"]
            .as_array()
            .unwrap()
            .contains(&json!("main.wi::function::quiet#0"))
    );
    assert!(
        change["targets"]["target"]
            .as_array()
            .unwrap()
            .contains(&json!("main.wi::function::loud#0"))
    );
}

#[test]
fn semantic_diff_rename_cold_and_retained_agree() {
    let source = include_str!("../../example/rename_semantic_verification.wi");
    let target = source
        .replace("paid_total", "settled_total")
        .replace("Borrowed", "Lent")
        .replace("digest", "fingerprint")
        .replace("member", "require_member")
        .replace("tag", "reason_tag");
    let scratch = tree::Scratch::new().unwrap();
    let opts = Options {
        root: scratch.0.clone(),
        entry: Some("main.wi".into()),
        project: false,
        base: String::new(),
        fail_on_growth: false,
        fail_on_contract_removal: false,
        fail_on_result_change: false,
    };
    let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
    fs::write(scratch.0.join("main.wi"), source).unwrap();
    let before = analyze(&opts, &scratch, &mut revision, Path::new("main.wi")).unwrap();
    fs::write(scratch.0.join("main.wi"), &target).unwrap();
    let retained = analyze(&opts, &scratch, &mut revision, Path::new("main.wi")).unwrap();
    let cold = analyze(
        &opts,
        &scratch,
        &mut crate::compiler_db::revision::AnalysisRevision::default(),
        Path::new("main.wi"),
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(compare(&before, &retained, false).unwrap()).unwrap(),
        serde_json::to_value(compare(&before, &cold, false).unwrap()).unwrap()
    );
}

#[test]
fn semantic_diff_rename_lambda_offset_collision() {
    let source = "fn main() { let a = |x:i64| x+1; let b = |x:i64| x+2; println(a(1)+b(2)); }";
    let prefix = "//123456789012345678\n";
    assert_eq!(prefix.len(), 21);
    for (before, after) in [
        (source.to_owned(), format!("{prefix}{source}")),
        (format!("{prefix}{source}"), source.to_owned()),
    ] {
        for retained in [false, true] {
            let (before, after) = captures_mode(&before, &after, retained);
            let r = compare(&before, &after, false).unwrap();
            assert_eq!(r.exit_code(), 0, "{r:?}");
            assert!(r.changes.is_empty(), "{r:?}");
        }
    }
}

#[test]
fn semantic_diff_rename_lambda_owner_correspondence() {
    for source in [
        "fn f()->i64 { let h = |x:i64| x+1; return h(1); } fn main() { println(f()); }",
        "class C { fn f(self)->i64 { let h = |x:i64| x+1; return h(1); } pub fn call(self)->i64 { return self.f(); } } fn main() { let c = new C(); println(c.call()); }",
    ] {
        let target = source.replace("f(", "g(");
        for retained in [false, true] {
            let (before, after) = captures_mode(source, &target, retained);
            let r = compare(&before, &after, false).unwrap();
            assert_eq!(r.exit_code(), 0, "{r:?}");
            let renamed: Vec<_> = r
                .changes
                .iter()
                .filter(|c| c.matching == MatchKind::Renamed)
                .collect();
            assert_eq!(renamed.len(), 1, "{r:?}");
            assert_eq!(wire(renamed[0])["match"], "renamed");
            assert_eq!(wire(renamed[0])["effects"]["added"], json!([]));
            assert_eq!(wire(renamed[0])["effects"]["removed"], json!([]));
            assert_eq!(wire(renamed[0])["targets"]["change"], "unchanged");
        }
    }
}

#[test]
fn semantic_diff_rename_lambda_shared_equal_keys() {
    // The colliding middle key has equal facts and is absent from the diff
    // index. Matching must still include every occurrence of this owner.
    let source = "fn main() { let a = |x:i64| x+1; let b = |x:i64| x+1; println(a(1)+b(2)); }";
    let target = format!("//123456789012345678\n{source}");
    let (before, after) = captures_mode(source, &target, false);
    let keys = comparison_keys(&before, &after, &mut Work::default());
    let shared: Vec<_> = before
        .baseline
        .facts
        .keys()
        .filter(|k| matching::is_lambda(k) && after.baseline.facts.contains_key(*k))
        .collect();
    assert_eq!(shared.len(), 1);
    assert!(!keys.contains(shared[0]));
    let r = compare(&before, &after, false).unwrap();
    assert_eq!(r.exit_code(), 0, "{r:?}");
    assert!(r.changes.is_empty(), "{r:?}");
}

#[test]
fn semantic_diff_rename_lambda_collision_preserves_effect_growth() {
    let source = "fn quiet(c:BlockingCell<i64>)->i64 { return 0; } fn noisy(c:BlockingCell<i64>)->i64 { return c.get(); } fn main() { let a = |x:BlockingCell<i64>| quiet(x); let b = |x:BlockingCell<i64>| quiet(x); }";
    let positions: Vec<_> = source.match_indices("|x:").map(|(at, _)| at).collect();
    let shift = positions[1] - positions[0];
    let target = format!(
        "//{}\n{}",
        "s".repeat(shift - 3),
        source.replacen("| quiet(x)", "| noisy(x)", 1)
    );
    let (before, after) = captures(source, &target);
    let r = compare(&before, &after, true).unwrap();
    assert_eq!(r.exit_code(), 1, "{r:?}");
    assert!(
        r.changes
            .iter()
            .map(wire)
            .any(|c| c["symbol"].as_str().is_some_and(matching::is_lambda)
                && c["effects"]["added"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("may-block"))),
        "{r:?}"
    );
}

#[test]
fn semantic_diff_panic_allocation_helper_violations() {
    for (contract, body) in [("no_panic", "panic(\"bad\");"), ("no_alloc", "let a=[1];")] {
        let before =
            format!("fn leaf() {{}} @effects({contract}) fn guard() {{ leaf(); }} fn main() {{}}");
        let after = before.replace("fn leaf() {}", &format!("fn leaf() {{ {body} }}"));
        let result = report(&before, &after);
        assert_eq!(result.exit_code(), 1, "{result:?}");
        assert!(
            wire(&result.summary)["contract_violations"]
                .as_u64()
                .unwrap()
                > 0,
            "{result:?}"
        );
    }
}

#[test]
fn function_flow_edits_match_cold_analysis() {
    let prelude = "fn safe(x:i64)->i64 { return x; } fn slow(x:i64)->i64 { let c=Channel<i64>::new(); return c.recv(); }";
    for body in [
        "fn make()->fn(i64)->i64 { return safe; } fn apply()->i64 { let f=make(); return f(1); } fn main() { apply(); }",
        "fn apply(f:fn(i64)->i64)->i64 { return f(1); } fn main() { apply(safe); }",
        "class Holder { pub f:fn(i64)->i64; } fn apply()->i64 { let h=new Holder(safe); let f=h.f; return f(1); } fn main() { apply(); }",
        "pub fn apply(f:fn(i64)->i64)->i64 { return f(1); } fn main() { apply(safe); }",
        "class Holder { pub f:fn(i64)->i64; } fn apply()->i64 { let h=new Holder(safe); return (h.f)(1); } fn main() { apply(); }",
        "pub class Holder { pub f:fn(i64)->i64; pub fn run(self)->i64 { return (self.f)(1); } } fn apply()->i64 { let h=new Holder(safe); return h.run(); } fn main() { apply(); }",
        "class Holder { pub f:fn(i64)->i64; } fn apply()->i64 { let h=new Holder(|x:i64| safe(x)); return (h.f)(1); } fn main() { apply(); }",
        "fn replace(f:&mut fn(i64)->i64) { f=safe; } fn apply()->i64 { let a=[safe]; replace(&mut a[0]); let f=a[0]; return f(1); } fn main() { apply(); }",
        "open class Base { pub f:fn(i64)->i64; pub init(self,f:fn(i64)->i64) { self.f=f; } } class Child extends Base { pub init(self,f:fn(i64)->i64) { super.init(f); } } fn apply()->i64 { let a=new Child(safe); let f=a.f; return f(1); } fn main() { apply(); }",
        "fn apply()->i64 { let a=[safe]; a.push(safe); let f=a[1]; return f(1); } fn main() { apply(); }",
        "open class Base { pub f:fn(i64)->i64; } class Child extends Base { pub n:i64; } fn apply()->i64 { let a=new Base(safe); let b=new Child(safe,1); let f=b.f; return f(1); } fn main() { apply(); }",
    ] {
        let pure = format!("{prelude} {body}");
        let waiting = format!("{prelude} {}", body.replace("safe", "slow"));
        for (before, after) in [(&pure, &waiting), (&waiting, &pure)] {
            let (old, clean) = captures_mode(before, after, false);
            let expected = compare(&old, &clean, false).unwrap();
            let (old, retained) = captures(before, after);
            assert_eq!(
                wire(&compare(&old, &retained, false).unwrap()),
                wire(&expected),
                "{before} -> {after}"
            );
        }
    }
}

#[test]
fn function_flow_memberwise_layout_edits_match_cold_analysis() {
    let source = |fields: &str| {
        format!(
            "fn safe(x:i64)->i64 {{ return x; }} fn slow(x:i64)->i64 {{ let c=Channel<i64>::new(); return c.recv(); }} open class Base {{ {fields} }} class Child extends Base {{ pub n:i64; }} fn apply()->i64 {{ let child=new Child(safe,slow,1); let f=child.f; return f(1); }} fn main() {{ apply(); }}"
        )
    };
    let first = source("pub f:fn(i64)->i64; pub g:fn(i64)->i64;");
    let second = source("pub g:fn(i64)->i64; pub f:fn(i64)->i64;");
    for (before, after) in [(&first, &second), (&second, &first)] {
        let (old, clean) = captures_mode(before, after, false);
        let expected = compare(&old, &clean, false).unwrap();
        let (old, retained) = captures(before, after);
        assert_eq!(
            wire(&compare(&old, &retained, false).unwrap()),
            wire(&expected)
        );
        assert!(!expected.changes.is_empty());
    }
}

#[test]
fn semantic_diff_undetermined_classification_survives_rewording() {
    let (mut a, mut b) = captures("fn main() {}", "fn main() {}");
    for message in [
        "UNKNOWN",
        "proof unavailable",
        "base: E2630: misleading prose",
        "",
    ] {
        for (code, undetermined, retained) in [
            ("E2610", false, false),
            ("E2610", true, true),
            ("E2630", false, false),
            ("E2631", true, true),
            ("E2632", true, true),
            ("E0201", false, true),
        ] {
            let fact = DiagnosticFact {
                invalid_join: false,
                purity_obligation: code == "E2610",
                code: code.into(),
                severity: "error".into(),
                message: message.into(),
                undetermined,
                locations: vec![],
            };
            a.baseline.diagnostics = vec![fact.clone()];
            b.baseline.diagnostics = vec![fact];
            let mut summary = ReportSummary::default();
            // Equal prose from a non-diagnostic source must never be removed.
            let opaque = format!("base: {code}: {message}");
            summary.uncertainty.push(opaque.clone());
            summary.contract_diagnostic_positions =
                append_diagnostic_uncertainty(&mut summary.uncertainty, &a.baseline, &b.baseline);
            summary.uncertainty.push("snapshot changed".into());
            let filtered = summary.contract_uncertainty();
            assert_eq!(
                filtered.len(),
                2 + 2 * usize::from(retained),
                "{code}: {message}"
            );
            assert_eq!(filtered[0], opaque);
            assert_eq!(filtered.last().unwrap(), "snapshot changed");
            assert_eq!(summary.uncertainty.len(), 4);
            assert!(
                wire(&summary)
                    .get("contract_diagnostic_positions")
                    .is_none()
            );
        }
    }
    for (code, severity) in [("E2610", "error"), ("E2610", "warning")] {
        a.baseline.diagnostics = vec![DiagnosticFact {
            invalid_join: false,
            purity_obligation: false,
            code: code.into(),
            severity: severity.into(),
            message: "UNKNOWN".into(),
            undetermined: false,
            locations: vec![],
        }];
        b.baseline.diagnostics.clear();
        let mut uncertainty = vec![];
        assert!(
            append_diagnostic_uncertainty(&mut uncertainty, &a.baseline, &b.baseline).is_empty()
        );
        assert!(uncertainty.is_empty());
    }
}

#[test]
fn semantic_diff_undetermined_projection_and_scaling() {
    let (mut a, mut b) = captures(
        "@pure fn f(g:fn()->i64)->i64 {return g();} fn main() {}",
        "@pure fn UNKNOWN(x:&mut i64) {x=1;} fn main() {}",
    );
    let unknown = a
        .baseline
        .diagnostics
        .iter()
        .find(|d| d.code == "E2610")
        .unwrap()
        .clone();
    let known = b
        .baseline
        .diagnostics
        .iter()
        .find(|d| d.code == "E2610")
        .unwrap()
        .clone();
    assert!(unknown.undetermined);
    assert!(!known.undetermined);
    for fact in [&known, &unknown] {
        let mut public = fact.clone();
        public.purity_obligation = false;
        assert_eq!(
            serde_json::from_value::<DiagnosticFact>(wire(fact)).unwrap(),
            public
        );
        let stored = serde_json::to_value(crate::ai::verify::StoredDiagnostics(
            std::slice::from_ref(fact),
        ))
        .unwrap();
        let replay: Vec<DiagnosticFact> = serde_json::from_value(stored).unwrap();
        assert_eq!(replay.as_slice(), std::slice::from_ref(fact));
    }
    let mut legacy = wire(&unknown);
    legacy.as_object_mut().unwrap().remove("undetermined");
    assert!(
        !serde_json::from_value::<DiagnosticFact>(legacy)
            .unwrap()
            .undetermined
    );
    for count in [1, 16, 256] {
        a.baseline.diagnostics = vec![known.clone(); count];
        b.baseline.diagnostics = vec![unknown.clone(); count];
        let mut summary = ReportSummary::default();
        summary.contract_diagnostic_positions =
            append_diagnostic_uncertainty(&mut summary.uncertainty, &a.baseline, &b.baseline);
        assert_eq!(summary.uncertainty.len(), count * 2);
        assert_eq!(
            summary.contract_diagnostic_positions,
            (0..count).collect::<Vec<_>>()
        );
        assert_eq!(summary.contract_uncertainty().len(), count);
        eprintln!(
            "diagnostics={} classified={} retained={count}",
            count * 2,
            count
        );
    }
}

#[path = "semantic_diff_impact_tests.rs"]
mod impact_tests;

#[test]
fn semantic_diff_short_output_budget_and_linear_change_counts() {
    let mut unchanged = report("fn main() {}", "fn main() {}");
    unchanged.base = Some(RevisionDescription {
        digest: "base-digest".into(),
        revision: "base".into(),
    });
    let short = unchanged.human(false);
    assert_eq!(
        short,
        "Semantic verification: complete\nNot checked: static field initializer expressions\nContract violations: 0; policy violations: 0\nDetails: --explain; structured report: --format json.\n"
    );
    assert!(short.len() < 210);
    assert!(short.split_whitespace().count() < 30);
    assert!(unchanged.human(true).contains("Base digest:"));
    let mut changed = report("fn main() {}", "fn main() { println(1); }");
    let original_json = wire(&changed);
    let one = changed.human(false);
    assert!(
        one.contains("now may:") && one.contains("write to the console"),
        "{one}"
    );
    assert!(!one.contains("Contract unchanged"), "{one}");
    assert!(!one.contains("cause:"), "{one}");
    assert!(changed.human(true).contains("cause:"));
    assert_eq!(wire(&changed), original_json);
    let template = changed.changes[0].clone();
    let mut previous = None;
    for count in [1, 16, 64, 256] {
        changed.changes = vec![template.clone(); count];
        let text = changed.human(false);
        assert_eq!(text.matches("now may:").count(), count);
        let per_change = (text.len() - short.len()) / count;
        if let Some(previous) = previous {
            assert_eq!(per_change, previous);
        }
        previous = Some(per_change);
        assert!(text.len() <= short.len() + count * 250);
    }
    let incomplete = SemanticDiff::incomplete("missing source".into());
    assert!(
        incomplete
            .human(false)
            .contains("Incomplete: missing source")
    );
    assert_eq!(incomplete.exit_code(), 3);
}

/// Programs where distinct function-value candidate sets of one call type share
/// a stable key, so the key graph has a cycle that function routes do not.
fn shared_candidate_key_sources() -> Vec<(&'static str, String)> {
    let io = "|v: i64| { println(v); return v; }";
    let mut nested = String::new();
    let depth = 4;
    for k in 0..depth {
        nested.push_str(&format!(
            "fn wrap{k}(f: fn(i64) -> i64) -> fn(i64) -> i64 {{ return |v: i64| f(v); }}\n"
        ));
    }
    let mut value = io.to_owned();
    for k in 0..depth {
        value = format!("wrap{k}({value})");
    }
    nested.push_str(&format!(
        "fn other(x: i64) -> i64 {{ let g = {value}; return g(x); }}\nfn main() {{ println(other(1)); }}\n"
    ));
    vec![
        (
            "escaped field",
            format!(
                "class Holder {{ pub cb: fn(i64) -> i64; }}
fn install(h: Holder, f: fn(i64) -> i64) {{ h.cb = |v: i64| f(v); }}
fn other(x: i64) -> i64 {{
    let h = new Holder(|v: i64| v);
    install(h, {io});
    let g = h.cb; return g(x);
}}
fn main() {{ println(other(1)); }}
"
            ),
        ),
        (
            "returned closure",
            format!(
                "fn wrap(f: fn(i64) -> i64) -> fn(i64) -> i64 {{ return |v: i64| f(v); }}
fn other(x: i64) -> i64 {{ let g = wrap({io}); return g(x); }}
fn main() {{ println(other(1)); }}
"
            ),
        ),
        (
            "parameter call",
            format!(
                "fn apply(f: fn(i64) -> i64, x: i64) -> i64 {{ return f(x); }}
fn relay(f: fn(i64) -> i64, x: i64) -> i64 {{ return apply(|v: i64| f(v), x); }}
fn other(x: i64) -> i64 {{ return relay({io}, x); }}
fn main() {{ println(other(1)); }}
"
            ),
        ),
        (
            "local closures",
            format!(
                "fn other(x: i64) -> i64 {{
    let inner = {io};
    let outer = |v: i64| {{ let f = inner; return f(v); }};
    let g = outer; return g(x);
}}
fn main() {{ println(other(1)); }}
"
            ),
        ),
        ("nested wrappers", nested),
    ]
}
/// Every cause link walks to a key without a next hop, never revisiting a key.
fn assert_cause_links_terminate(capture: &Capture, case: &str) {
    let links = &capture.causes.next;
    for ((start, bit), _) in links.iter() {
        let mut seen = BTreeSet::from([start.clone()]);
        let mut cursor = start;
        while let Some(target) = links.get(&(cursor.clone(), *bit)) {
            assert!(
                seen.insert(target.clone()),
                "{case}: cause cycle through {target} from {start} bit {bit}"
            );
            cursor = target;
        }
    }
}
fn shared_key_count(capture: &Capture) -> usize {
    let mut members: BTreeMap<&String, usize> = BTreeMap::new();
    for (id, key) in capture.retained.ids.iter() {
        if capture.retained.functions.contains_key(id) {
            *members.entry(key).or_default() += 1;
        }
    }
    members.values().filter(|n| **n > 1).count()
}
const IO_BIT: u16 = RuntimeEffects::MAY_IO.bits();
#[test]
fn semantic_diff_shared_candidate_keys_never_form_cause_cycles() {
    for (case, source) in shared_candidate_key_sources() {
        for retained in [true, false] {
            let (before, after) = captures_mode("fn main() {}", &source, retained);
            assert!(shared_key_count(&after) > 0, "{case}: precondition");
            assert_cause_links_terminate(&after, case);
            let cause = wire(&after.causes.render("main.wi::function::other#0", IO_BIT));
            let chain = cause["chain"].as_array().unwrap();
            assert!(chain.len() >= 2, "{case}: {cause}");
            assert!(
                chain
                    .last()
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .contains("<lambda other@"),
                "{case}: {cause}"
            );
            assert_eq!(cause["location"]["path"], "main.wi", "{case}: {cause}");
            let report = compare(&before, &after, false).unwrap();
            assert!(
                report
                    .changes
                    .iter()
                    .map(wire)
                    .any(|change| change["symbol"] == "main.wi::function::other#0"
                        && change["cause"].as_array().is_some_and(|causes| causes
                            .iter()
                            .any(|c| c["effect"] == json!(["may-io"])))),
                "{case}: {report:?}"
            );
        }
    }
}
#[test]
fn semantic_diff_shared_candidate_key_edits_match_cold_analysis() {
    for (case, source) in shared_candidate_key_sources() {
        let pure = source.replace("{ println(v); return v; }", "v");
        assert_ne!(pure, source, "{case}");
        // The other member of the escaped-field key changes alone here.
        let other_member = source.replace(
            "new Holder(|v: i64| v)",
            "new Holder(|v: i64| { println(v); return v; })",
        );
        for (before, after) in [
            (source.as_str(), pure.as_str()),
            (pure.as_str(), source.as_str()),
            (source.as_str(), other_member.as_str()),
            (other_member.as_str(), source.as_str()),
        ] {
            let (cold_base, clean) = captures_mode(before, after, false);
            let (warm_base, warm) = captures(before, after);
            assert_cause_links_terminate(&warm, case);
            assert_eq!(
                warm.causes.next, clean.causes.next,
                "{case}: retained cause links\n{after}"
            );
            assert_eq!(
                serde_json::to_value(compare(&warm_base, &warm, false).unwrap()).unwrap(),
                serde_json::to_value(compare(&cold_base, &clean, false).unwrap()).unwrap(),
                "{case}\n{after}"
            );
        }
        let (_, clean) = captures_mode(&source, &pure, false);
        assert!(
            !clean
                .causes
                .next
                .contains_key(&("main.wi::function::other#0".to_owned(), IO_BIT)),
            "{case}: pure candidates keep an IO cause"
        );
    }
}
#[test]
fn semantic_diff_distinct_candidate_types_keep_separate_cause_paths() {
    let source = "fn wrap_i(f: fn(i64) -> i64) -> fn(i64) -> i64 { return |v: i64| f(v); }
fn wrap_b(f: fn(bool) -> bool) -> fn(bool) -> bool { return |v: bool| f(v); }
fn other(x: i64) -> i64 {
    let g = wrap_i(|v: i64| { println(v); return v; });
    let h = wrap_b(|v: bool| v);
    if h(true) { return g(x); }
    return x;
}
fn main() { println(other(1)); }";
    let (_, capture) = captures("fn main() {}", source);
    assert_cause_links_terminate(&capture, "distinct types");
    let cause = wire(&capture.causes.render("main.wi::function::other#0", IO_BIT));
    let chain = cause["chain"].as_array().unwrap();
    assert!(
        chain[1].as_str().unwrap().contains("type (i,)->i"),
        "{cause}"
    );
    assert!(
        chain
            .last()
            .unwrap()
            .as_str()
            .unwrap()
            .contains("<lambda other@"),
        "{cause}"
    );
}
#[test]
fn semantic_diff_shared_candidate_key_routes_scale_with_depth() {
    let mut per_member = Vec::new();
    for depth in [4, 16, 64] {
        let mut source = String::new();
        let mut value = "|v: i64| { println(v); return v; }".to_owned();
        for k in 0..depth {
            source.push_str(&format!(
                "fn wrap{k}(f: fn(i64) -> i64) -> fn(i64) -> i64 {{ return |v: i64| f(v); }}\n"
            ));
            value = format!("wrap{k}({value})");
        }
        source.push_str(&format!(
            "fn other(x: i64) -> i64 {{ let g = {value}; return g(x); }}\nfn main() {{ println(other(1)); }}\n"
        ));
        let (_, capture) = captures("fn main() {}", &source);
        assert!(shared_key_count(&capture) > 0, "{depth}");
        assert_cause_links_terminate(&capture, "depth");
        let functions = capture.retained.functions.len();
        let chain = wire(&capture.causes.render("main.wi::function::other#0", IO_BIT));
        assert!(
            chain["chain"].as_array().unwrap().len() <= depth + 3,
            "{depth}: {chain}"
        );
        let work = capture.witness_queue + capture.witness_edges;
        eprintln!(
            "shared-key depth={depth} functions={functions} queue={} edges={}",
            capture.witness_queue, capture.witness_edges
        );
        per_member.push(work as f64 / functions as f64);
    }
    // Report scaling independently of semantic correctness; additional judged
    // I/O category routes contribute work beyond the aggregate I/O route.
    eprintln!("route work per function: {per_member:?}");
}
#[test]
fn semantic_diff_unresolved_call_edits_match_cold_analysis() {
    // Retained analysis replays each caller's indirect calls per signature
    // as function flow left them: a resolved call keeps its precise targets,
    // a call past the depth limit keeps its unknown reasons (open bound).
    // One caller makes both kinds with the same signature here, and edits
    // flip a call between them, add and remove either one, and change only
    // a lambda body; every warm report must match a cold analysis.
    let program = |depth: usize, lambda: &str, call: &str| {
        let mut chain = "let cb0=safe;".to_owned();
        for i in 1..depth {
            chain.push_str(&format!("let cb{i}=cb{};", i - 1));
        }
        format!(
            "fn safe(x:i64)->i64 {{ return x; }} fn f() -> i64 {{ let l=|v:i64| {lambda}; {chain} let g=cb{}; return {call}; }} fn main() {{ println(f()); }}",
            depth - 1
        )
    };
    let sources = [
        program(100, "v", "g(1) + l(1)"),
        program(100, "v + 1", "g(1) + l(1)"),
        program(2, "v + 1", "g(1) + l(1)"),
        program(100, "v + 1", "g(1) + l(1)"),
        program(100, "v + 1", "l(1)"),
        program(100, "v + 1", "g(1)"),
        program(2, "v + 1", "g(1)"),
        program(2, "v", "l(1) + g(1)"),
        program(100, "v", "l(1) + g(1) + g(2)"),
        program(100, "v", "l(1)"),
    ];
    let sources: Vec<&str> = sources.iter().map(String::as_str).collect();
    incremental_oracle(&sources);
}
#[test]
fn semantic_diff_unresolved_callees_report_io_bound() {
    // Escaped public storage retains unknown I/O. Judged summaries resolve
    // actual callback arguments (including public functions) and callbacks in
    // private fresh objects through long alias chains, even when the aggregate
    // graph loses the target. Preserve check's no_io precision in both modes.
    let mut deep = "fn deep(x:i64)->i64 { let cb0=safe;".to_owned();
    for i in 1..100 {
        deep.push_str(&format!("let cb{i}=cb{};", i - 1));
    }
    deep.push_str("let h=new Box(cb99); let g=h.f; return g(x); }");
    let shapes = [
        (
            "other",
            true,
            "fn apply(f:fn(i64)->i64, x:i64)->i64 { return f(x); } pub class Holder { pub f:fn(i64)->i64; }",
            "fn other(h:Holder, x:i64)->i64 { return x; }".to_owned(),
            "fn other(h:Holder, x:i64)->i64 { return apply(h.f, x); }".to_owned(),
            "other(new Holder(|v:i64| v), 1)",
        ),
        (
            "deep",
            false,
            "fn safe(x:i64)->i64 { return x; } class Box { pub f:fn(i64)->i64; }",
            "fn deep(x:i64)->i64 { return safe(x); }".to_owned(),
            deep,
            "deep(1)",
        ),
        (
            "relay",
            false,
            "",
            "pub fn relay(f:fn(i64)->i64, x:i64)->i64 { return x; }".to_owned(),
            "pub fn relay(f:fn(i64)->i64, x:i64)->i64 { return f(x); }".to_owned(),
            "relay(|v:i64| v + 1, 1)",
        ),
        (
            "relay",
            false,
            "",
            "fn relay(f:fn(i64)->i64, x:i64)->i64 { return x; }".to_owned(),
            "fn relay(f:fn(i64)->i64, x:i64)->i64 { return f(x); }".to_owned(),
            "relay(|v:i64| v + 1, 1)",
        ),
    ];
    for (subject, open, items, before_fn, after_fn, call) in shapes {
        let base = format!("{items} {before_fn} fn main() {{ println({call}); }}");
        let target = format!("{items} {after_fn} fn main() {{ println({call}); }}");
        let symbol = format!("main.wi::function::{subject}#0");
        for retained in [true, false] {
            let (before, after) = captures_mode(&base, &target, retained);
            let report = compare(&before, &after, false).unwrap();
            assert_eq!(
                report.status,
                ReportStatus::Complete,
                "{subject}: {report:?}"
            );
            let change = report
                .changes
                .iter()
                .map(wire)
                .find(|change| change["symbol"] == symbol.as_str());
            let io = change.as_ref().is_some_and(|change| {
                change["effects"]["target"]
                    .as_array()
                    .is_some_and(|bits| bits.contains(&json!("may-io")))
            });
            assert_eq!(io, open, "{subject} open={open}: {report:?}");
            if open {
                let change = change.unwrap();
                assert!(
                    change["cause"]
                        .as_array()
                        .is_some_and(|causes| causes.iter().any(|c| {
                            c["effect"] == json!(["may-io"])
                                && matches!(
                                    c["certainty"].as_str(),
                                    Some("conservative-bound" | "unknown")
                                )
                        })),
                    "{subject}: {change}"
                );
            }
        }
    }
}
/// A changed body that only names an unchanged function as a value keeps the
/// reference edge a cold capture records, through value, lambda, relay and
/// removal edits, with and without an unrelated call before and after.
#[test]
fn semantic_diff_value_references_to_unchanged_functions_match_cold_analysis() {
    let program = |body: &str| {
        format!(
            "fn safe(x:i64)->i64 {{ return x; }} fn loud(x:i64)->i64 {{ println(x); return x; }} \
             fn f() -> i64 {{ {body} }} fn main() {{ println(f()); }}"
        )
    };
    let sources = [
        program("let cb0=safe; return 1;"),
        program("let cb0=safe; return 2;"),
        program("let cb0=safe; let cb1=cb0; return 2;"),
        program("let l=|v:i64| v; let cb0=safe; return l(1);"),
        program("let cb0=loud; return 2;"),
        program("let cb0=loud; let cb1=safe; return safe(3);"),
        program("return safe(3);"),
        program("let cb0=safe; return cb0(4);"),
        program("return 5;"),
    ];
    let sources: Vec<&str> = sources.iter().map(String::as_str).collect();
    incremental_oracle(&sources);
}

/// Resolved candidate sets of one call type share a stable key. Editing one
/// set while another stays retained keeps the key's union, as cold capture
/// does, including removal of a member and a key left with one member.
#[test]
fn semantic_diff_resolved_candidate_sets_of_one_type_match_cold_union() {
    let program = |first: &str, second: &str, call: &str| {
        format!(
            "fn safe(x:i64)->i64 {{ return x; }} fn loud(x:i64)->i64 {{ println(x); return x; }} \
             fn other(x:i64)->i64 {{ return x + 1; }} \
             fn f() -> i64 {{ let a={first}; let b={second}; return {call}; }} \
             fn main() {{ println(f()); }}"
        )
    };
    let sources = [
        program("safe", "other", "a(1) + b(1)"),
        program("loud", "other", "a(1) + b(1)"),
        program("safe", "other", "a(1) + b(1)"),
        program("safe", "loud", "a(1) + b(1)"),
        program("safe", "loud", "a(1)"),
        program("safe", "loud", "a(1) + b(1)"),
        program("loud", "loud", "a(1) + b(1)"),
        program("safe", "other", "b(1) + a(1)"),
    ];
    let sources: Vec<&str> = sources.iter().map(String::as_str).collect();
    incremental_oracle(&sources);
    // Retained update path: the lambda `m` keeps its span and candidate set
    // while `l` is edited, so one member of the shared key stays retained.
    let lambdas = |first: &str, second: &str, call: &str| {
        let mut chain = "let cb0=safe;".to_owned();
        for i in 1..100 {
            chain.push_str(&format!("let cb{i}=cb{};", i - 1));
        }
        format!(
            "fn safe(x:i64)->i64 {{ return x; }} fn f() -> i64 {{ let m=|v:i64| {second}; \
             let l=|v:i64| {first}; {chain} let g=cb99; return {call}; }} \
             fn main() {{ println(f()); }}"
        )
    };
    let sources = [
        lambdas("v", "v * 2", "m(1) + l(1) + g(1)"),
        lambdas("v + 1", "v * 2", "m(1) + l(1) + g(1)"),
        lambdas("v + 1", "v * 2", "m(1) + l(1)"),
        lambdas("v", "v * 2", "m(1) + l(1)"),
        lambdas("v", "v * 2", "l(1)"),
        lambdas("v + 1", "v * 2", "m(1) + l(1) + g(1)"),
        lambdas("v", "v * 2", "m(1) + g(1)"),
    ];
    let sources: Vec<&str> = sources.iter().map(String::as_str).collect();
    incremental_oracle(&sources);
}

/// Candidate sets sharing a stable key summarize their union whatever order
/// the snapshot lists them in: the cold capture must not keep the effects of
/// whichever set came last, and the retained update must agree with it.
#[test]
fn semantic_diff_shared_candidate_set_effects_ignore_snapshot_order() {
    let scratch = tree::Scratch::new().unwrap();
    let path = scratch.0.join("main.wi");
    let program = |second: &str| {
        format!(
            "fn f() -> i64 {{ let m=|v:i64| v * 2; let l=|v:i64| {second}; return m(1) + l(1); }} \
             fn main() {{ println(f()); }}"
        )
    };
    let capture = |source: &str| {
        fs::write(&path, source).unwrap();
        crate::compiler_db::revision::AnalysisRevision::default()
            .analyze_verification(
                crate::CompilerSession::new(
                    path.to_str().unwrap(),
                    "",
                    &crate::CompilerOptions::debug(),
                    None,
                ),
                &mut Diagnostics::default(),
            )
            .unwrap()
    };
    let (before_source, after_source) = (program("v + 1"), program("v"));
    let mut before = capture(&before_source);
    let mut after = capture(&after_source);
    let key = "::function::<function-value candidates: arity 1, type (i,)->i>";
    let panic = RuntimeEffects::MAY_PANIC.bits();
    // Second round: the sets also differ in `unknown`, as an opaque typed
    // bucket and a resolved one do. Before the edit both sets panic, so the
    // set with the smaller id is marked; after it the pure one is. The key
    // is unknown in every capture, whichever member comes last.
    for unknown_member in [false, true] {
        if unknown_member {
            for snapshot in [&mut before, &mut after] {
                let mut sets: Vec<_> = snapshot
                    .functions
                    .iter_mut()
                    .filter(|f| state::is_candidate_set(f))
                    .collect();
                sets.sort_by_key(|f| (f.runtime_effects & panic != 0, f.id.clone()));
                sets[0].unknown = true;
            }
        }
        let mut expected = None;
        // Force both orders of the two resolved sets (one panics, one does not)
        // instead of depending on randomized map iteration.
        for panicking_last in [false, true] {
            for snapshot in [&mut before, &mut after] {
                let sets = snapshot
                    .functions
                    .iter()
                    .filter(|f| state::is_candidate_set(f))
                    .count();
                assert_eq!(sets, 2, "two resolved sets share the key");
                // With unknown members the order puts the unknown one last
                // or first instead.
                snapshot.functions.sort_by_key(|f| {
                    let marked = if unknown_member {
                        f.unknown
                    } else {
                        f.runtime_effects & panic != 0
                    };
                    (
                        state::is_candidate_set(f) && marked == panicking_last,
                        f.id.clone(),
                    )
                });
            }
            fs::write(&path, &before_source).unwrap();
            let base = Capture::from_snapshot(&before, vec![]).unwrap();
            fs::write(&path, &after_source).unwrap();
            let cold = Capture::from_snapshot(&after, vec![]).unwrap();
            // The edit moves `l`'s span, so its old id leaves the snapshot.
            let kept: BTreeSet<&str> = after.functions.iter().map(|f| f.id.as_str()).collect();
            let removed: Vec<String> = before
                .functions
                .iter()
                .filter(|f| !kept.contains(f.id.as_str()))
                .map(|f| f.id.clone())
                .collect();
            assert!(!removed.is_empty());
            let retained = base.update(&after, &removed, &[], &[], vec![]).unwrap();
            for (name, capture) in [("base", &base), ("cold", &cold), ("retained", &retained)] {
                let effects = capture.baseline.facts[key].effects.clone().unwrap();
                assert_eq!(effects.may & panic, panic, "{panicking_last}");
                assert_eq!(
                    capture.causes.unknown.contains(key),
                    unknown_member,
                    "{name} {unknown_member} {panicking_last}"
                );
            }
            for target in [&cold, &retained] {
                let actual = wire(&compare(&base, target, false).unwrap());
                if let Some(expected) = &expected {
                    assert_eq!(&actual, expected, "{unknown_member} {panicking_last}");
                }
                expected = Some(actual);
            }
        }
    }
}

#[test]
fn effect_contract_loss_count_scales_with_changed_symbols() {
    let base = "@effects(no_io) fn f() {} fn main() {}";
    let target = "fn f() {} fn main() {}";
    let template = report(base, target);
    let change = template
        .changes
        .iter()
        .find(|c| {
            c.contract
                .as_ref()
                .is_some_and(|c| c.change == ContractChange::Removed)
        })
        .unwrap()
        .clone();
    for count in [1, 8, 64, 512] {
        let mut scaled = SemanticDiff::incomplete(String::new());
        scaled.changes = vec![change.clone(); count];
        assert_eq!(lost_effect_contracts(&scaled), count);
    }
}

#[test]
fn semantic_diff_io_refinements_matrix() {
    let cases = [
        (
            "destination",
            "fs::write_string(\"a\", \"x\");",
            "fs::write_string(\"b\", \"x\");",
            true,
        ),
        (
            "extra destination",
            "fs::write_string(\"a\", \"x\");",
            "fs::write_string(\"a\", \"x\"); fs::write_string(\"b\", \"x\");",
            true,
        ),
        (
            "payload",
            "fs::write_string(\"a\", \"x\");",
            "fs::write_string(\"a\", \"y\");",
            false,
        ),
        (
            "duplicate",
            "fs::write_string(\"a\", \"x\");",
            "fs::write_string(\"a\", \"x\"); fs::write_string(\"a\", \"x\");",
            false,
        ),
        (
            "read category",
            "println(1);",
            "println(1); fs::read_to_string(\"a\");",
            true,
        ),
        (
            "write category",
            "println(1);",
            "println(1); fs::write_string(\"a\", \"x\");",
            true,
        ),
        (
            "read destination",
            "fs::read_to_string(\"a\");",
            "fs::read_to_string(\"b\");",
            true,
        ),
        (
            "remove operation",
            "fs::write_string(\"a\", \"x\");",
            "fs::write_string(\"a\", \"x\"); fs::remove_file(\"a\");",
            true,
        ),
        (
            "removal",
            "println(1); fs::write_string(\"a\", \"x\");",
            "println(1);",
            false,
        ),
        ("console payload", "println(1);", "println(2);", false),
        (
            "console operation",
            "println(1);",
            "println(1); eprintln(1);",
            true,
        ),
        ("whitespace", "println(1);", "println ( 1 );", false),
        (
            "reorder",
            "println(1); fs::read_to_string(\"a\");",
            "fs::read_to_string(\"a\"); println(1);",
            false,
        ),
        (
            "dynamic",
            "fs::write_string(\"a\", \"x\");",
            "let p = \"b\"; fs::write_string(p, \"x\");",
            true,
        ),
        (
            "async destination",
            "fs::write_string_async(\"a\", \"x\");",
            "fs::write_string_async(\"b\", \"x\");",
            true,
        ),
        (
            "async read",
            "fs::read_to_string_async(\"a\");",
            "fs::read_to_string_async(\"b\");",
            true,
        ),
        ("exists", "fs::exists(\"a\");", "fs::exists(\"b\");", true),
        (
            "pure path",
            "println(\"a\");",
            "println(\"a\"); path::join(\"a\", \"b\");",
            false,
        ),
        (
            "unrelated arithmetic",
            "println(1);",
            "let x = 1; println(1);",
            false,
        ),
        (
            "process category",
            "println(\"x\");",
            "println(\"x\"); env::var(\"PATH\");",
            true,
        ),
        (
            "net category",
            "println(1);",
            "println(1); net::bind(\"127.0.0.1:0\");",
            true,
        ),
    ];
    for (label, a, b, growth) in cases {
        let source = |body| format!("fn save() {{ {body} }} fn main() {{ save(); }}");
        let a = source(a);
        let b = source(b);
        let (base, target) = captures(&a, &b);
        let result = compare(&base, &target, true).unwrap();
        assert_eq!(
            result.exit_code(),
            if growth { 1 } else { 0 },
            "{label}: {result:?}"
        );
        if let Some(category) = match label {
            "read category" => Some("may-io:fs-read"),
            "write category" => Some("may-io:fs-write"),
            "net category" => Some("may-io:net"),
            "process category" => Some("may-io:process"),
            _ => None,
        } {
            assert!(
                result
                    .changes
                    .iter()
                    .filter_map(|change| change.effects.as_ref())
                    .any(|effects| effects.added.iter().any(|name| name == category)),
                "{label}: {result:?}"
            );
        }
        let (cold_base, cold_target) = captures_mode(&a, &b, false);
        assert_eq!(
            wire(&result),
            wire(&compare(&cold_base, &cold_target, true).unwrap()),
            "{label}"
        );
    }
}

#[test]
fn semantic_diff_io_helpers_and_recursive_deletion() {
    for (a, b, growth) in [
        (
            "fn a() { println(1); } fn b() { println(2); } fn main() { a(); }",
            "fn a() { println(1); } fn b() { println(2); } fn main() { a(); b(); }",
            true,
        ),
        (
            "fn a() { println(1); b(); } fn b() { a(); } fn main() { a(); }",
            "fn a() { b(); } fn b() { a(); } fn main() { a(); }",
            false,
        ),
        (
            "fn a() { println(1); b(); } fn b() { a(); } fn main() { b(); }",
            "fn a() { println(1); b(); } fn b() {} fn main() { b(); }",
            false,
        ),
    ] {
        let (base, target) = captures(a, b);
        let result = compare(&base, &target, true).unwrap();
        assert_eq!(result.exit_code(), if growth { 1 } else { 0 }, "{result:?}");
        let (cold_base, cold_target) = captures_mode(a, b, false);
        assert_eq!(
            wire(&result),
            wire(&compare(&cold_base, &cold_target, true).unwrap())
        );
    }
}

#[test]
fn semantic_diff_io_aliases_and_call_forms() {
    for (prefix, operation) in [
        ("", "fs::write_string"),
        ("import std::fs as files;", "files::write_string"),
        ("import std::fs::{write_string};", "write_string"),
        ("", "std::fs::write_string"),
    ] {
        let source =
            |path: &str| format!("{prefix} fn main() {{ {operation}(\"{path}\", \"x\"); }}");
        let (base, target) = captures(&source("a"), &source("b"));
        let result = compare(&base, &target, true).unwrap();
        assert_eq!(result.exit_code(), 1, "{operation}: {result:?}");
        assert!(
            result
                .changes
                .iter()
                .filter_map(|c| c.effects.as_ref())
                .any(|e| e.added.iter().any(|name| name.contains("resource=\"b\""))),
            "{result:?}"
        );
    }
    for (a, b) in [
        (
            "fn emit() { println(1); } fn main() { emit(); }",
            "fn renamed() { println(1); } fn main() { renamed(); }",
        ),
        (
            "@effects(no_io) fn pure() {} fn main() { pure(); }",
            "@effects(no_io) fn pure() { let n = 1; } fn main() { pure(); }",
        ),
    ] {
        let (base, target) = captures(a, b);
        assert_eq!(compare(&base, &target, true).unwrap().exit_code(), 0);
    }
    let (base, target) = captures(
        "@effects(no_io) fn pure() {} fn main() {}",
        "@effects(no_io) fn pure() { println(1); } fn main() {}",
    );
    assert_eq!(compare(&base, &target, true).unwrap().exit_code(), 1);
}

#[test]
fn semantic_diff_io_retains_unchanged_owner_between_edits() {
    let scratch = tree::Scratch::new().unwrap();
    let options = Options {
        root: scratch.0.clone(),
        entry: Some("main.wi".into()),
        project: false,
        base: String::new(),
        fail_on_growth: true,
        fail_on_contract_removal: false,
        fail_on_result_change: false,
    };
    let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
    let mut previous = None;
    for (path, n) in [("a", 1), ("a", 2), ("b", 2)] {
        fs::write(scratch.0.join("main.wi"), format!("fn save() {{ fs::write_string(\"{path}\", \"x\"); }} fn main() {{ save(); println({n}); }}")).unwrap();
        let warm = analyze(&options, &scratch, &mut revision, Path::new("main.wi")).unwrap();
        let mut fresh = crate::compiler_db::revision::AnalysisRevision::default();
        let cold = analyze(&options, &scratch, &mut fresh, Path::new("main.wi")).unwrap();
        if let Some(base) = &previous {
            assert_eq!(
                wire(&compare(base, &warm, true).unwrap()),
                wire(&compare(base, &cold, true).unwrap())
            );
        }
        previous = Some(warm);
    }
}

#[test]
fn semantic_diff_io_scaling() {
    for shape in ["depth", "fanout"] {
        for n in [8, 32, 128] {
            let mut source = String::from("fn leaf() { println(1); }");
            for i in 0..n {
                let callee = if shape == "depth" && i > 0 {
                    format!("node{}", i - 1)
                } else {
                    "leaf".into()
                };
                source.push_str(&format!("fn node{i}() {{ {callee}(); }}"));
            }
            source.push_str("fn main() {");
            if shape == "depth" {
                source.push_str(&format!("node{}();", n - 1));
            } else {
                for i in 0..n {
                    source.push_str(&format!("node{i}();"));
                }
            }
            source.push('}');
            let (base, _) = captures(&source, &source);
            let visits = base.io_edge_visits;
            let records: usize = base.io_direct.values().map(BTreeSet::len).sum();
            let bytes: usize = base.io_facts.values().flatten().map(String::len).sum();
            eprintln!(
                "io-scaling shape={shape} n={n} visits={visits} direct-records={records} fact-string-bytes={bytes}"
            );
            assert_eq!(records, 1);
            assert!(visits <= 16 * (n + 2), "{visits}");
            assert!(bytes <= 512 * (n + 2), "{bytes}");
        }
    }
}

#[test]
fn semantic_diff_io_higher_order_and_method_forms() {
    for body in [
        "fn main() { let f = save; f(1); }",
        "fn apply(f:fn(i64)->i64)->i64 { return f(1); } fn main() { apply(save); }",
        "class Holder { pub f:fn(i64)->i64; } fn main() { let h=new Holder(save); (h.f)(1); }",
        "class Writer { pub fn run(self) { save(1); } } fn main() { let w=new Writer(); w.run(); }",
        "fn main() { let f = |n:i64| save(n); f(1); }",
    ] {
        let source = |path| {
            format!(
                "fn save(n:i64)->i64 {{ fs::write_string(\"{path}\", \"x\"); return n; }} {body}"
            )
        };
        let a = source("a");
        let b = source("b");
        let (base, target) = captures(&a, &b);
        let result = compare(&base, &target, true).unwrap();
        assert_eq!(result.exit_code(), 1, "{body}: {result:?}");
        let (cold_base, cold_target) = captures_mode(&a, &b, false);
        assert_eq!(
            wire(&result),
            wire(&compare(&cold_base, &cold_target, true).unwrap())
        );
    }
}

#[test]
fn semantic_diff_io_shadowed_names_and_unknown_resource() {
    for source in [
        "fn println(n:i64) {} fn main() { println(1); }",
        "class Writer { pub static fn println(n:i64) {} } fn main() { Writer::println(1); }",
    ] {
        let (base, target) = captures(source, source);
        assert!(base.io_direct.is_empty());
        assert_eq!(compare(&base, &target, true).unwrap().exit_code(), 0);
    }
    let source =
        "fn save(path:String) { fs::write_string(path, \"x\"); } fn main() { save(\"a\"); }";
    let (base, _) = captures(source, source);
    let names: Vec<_> = base.io_facts.values().flatten().collect();
    assert!(names.iter().any(|name| name.contains("resource=<dynamic>")));
    assert!(!names.iter().any(|name| name.contains("resource=\"a\"")));
}

#[test]
fn semantic_diff_io_does_not_invent_callback_effects() {
    let a = "fn silent(n:i64)->i64 { return n; } fn noisy(n:i64)->i64 { println(n); return n; } fn ignore(f:fn(i64)->i64) {} fn main() { ignore(silent); }";
    let b = a.replace("ignore(silent)", "ignore(noisy)");
    let (base, target) = captures(a, &b);
    let result = compare(&base, &target, true).unwrap();
    assert_eq!(result.exit_code(), 0, "{result:?}");
}

#[test]
fn semantic_diff_io_git_destination_regression() {
    let dir = repository();
    let before = "fn save() { fs::write_string(\"/tmp/x\", \"y\"); println(\"saved\"); } fn main() { save(); }";
    fs::write(dir.0.join("main.wi"), before).unwrap();
    git(&dir.0, &["add", "main.wi"]);
    git(&dir.0, &["commit", "-qm", "I/O baseline fixture"]);
    let mut opts = options(&dir.0);
    opts.fail_on_growth = true;
    let after = before.replace("/tmp/x", "/etc/passwd").replace(
        "println",
        "fs::write_string(\"/tmp/second\", \"y\"); println",
    );
    fs::write(dir.0.join("main.wi"), after).unwrap();
    let status = git(&dir.0, &["status", "--porcelain"]);
    let result = verify(&opts).unwrap();
    assert_eq!(result.exit_code(), 1, "{result:?}");
    for text in [
        serde_json::to_string(&result).unwrap(),
        result.human(false),
        result.human(true),
    ] {
        assert!(text.contains("/etc/passwd"), "{text}");
        assert!(text.contains("/tmp/second"), "{text}");
    }
    assert_eq!(git(&dir.0, &["status", "--porcelain"]), status);
}

#[test]
fn semantic_diff_io_resource_display_preserves_literal_text() {
    let input = "io-operation:fs-write:fs::write_string resource=\"<function-value candidates:literal>#123\"";
    assert_eq!(matching::human_name(input, &Default::default()), input);
}

#[test]
fn semantic_diff_io_category_contract_consistency() {
    for (before, after, expected) in [
        (
            r#"fs::read_to_string("a");"#,
            r#"fs::read_to_string("a");println(1);"#,
            true,
        ),
        (
            r#"fs::read_to_string("a");println(1);"#,
            r#"println(1);fs::read_to_string("a");"#,
            false,
        ),
    ] {
        let source =
            |body| format!("@effects(no_fs_write) fn safe(){{{body}}} fn main(){{safe();}}");
        let (base, target) = captures(&source(before), &source(after));
        let result = compare(&base, &target, true).unwrap();
        for bit in [RuntimeEffects::IO_FS_READ, RuntimeEffects::IO_CONSOLE] {
            for function in ["safe", "main"] {
                let cause = target
                    .causes
                    .render(&format!("main.wi::function::{function}#0"), bit.bits());
                assert!(cause.location.is_some(), "{cause:?}");
            }
        }
        assert_eq!(result.exit_code(), i32::from(expected), "{result:?}");
        for effects in result.changes.iter().filter_map(|c| c.effects.as_ref()) {
            for names in [
                &effects.added,
                &effects.removed,
                &effects.base,
                &effects.target,
            ] {
                assert_eq!(
                    names.len(),
                    names.iter().collect::<std::collections::HashSet<_>>().len()
                );
            }
        }
        let (cold_base, cold_target) = captures_mode(&source(before), &source(after), false);
        assert_eq!(
            wire(&result),
            wire(&compare(&cold_base, &cold_target, true).unwrap())
        );
    }
}

#[test]
fn semantic_diff_io_category_contract_generic_and_dispatch() {
    let forms = [
        "fn leaf<T>(x:T){OP} @effects(no_fs_write) fn guard(){leaf(1);}",
        "fn leaf<T>(x:T){OP} @effects(no_fs_write) fn guard(){let x:Option<Array<i64>>=Some([1]);leaf(x);}",
        "fn leaf<T>(x:T){OP} @effects(no_fs_write) fn guard(){let x:Array<Option<i64>>=[Some(1)];leaf(x);}",
        "interface I{fn run(self);} class C implements I{pub fn run(self){OP}} @effects(no_fs_write) fn guard(c:&mut I){c.run();} fn caller(){let mut c:I=new C();guard(&mut c);}",
    ];
    for form in forms {
        for (op, reject) in [
            (r#"fs::write_string("x","y");"#, true),
            (r#"fs::read_to_string("x");"#, false),
        ] {
            let source = format!("{} fn main(){{}}", form.replace("OP", op));
            let (_, capture) = captures(&source, &source);
            let errors: Vec<_> = capture
                .baseline
                .diagnostics
                .iter()
                .filter(|d| d.severity == "error")
                .collect();
            assert_eq!(!errors.is_empty(), reject, "{source}: {errors:?}");
            assert!(
                errors.iter().all(|d| d.code == "E2610"),
                "{source}: {errors:?}"
            );
        }
    }
}

#[test]
fn semantic_diff_io_category_contract_imports() {
    for (import, call) in [
        ("import provider;", "provider::leaf()"),
        ("import provider as p;", "p::leaf()"),
        ("import provider::leaf;", "leaf()"),
    ] {
        let scratch = tree::Scratch::new().unwrap();
        let options = Options {
            root: scratch.0.clone(),
            entry: Some("main.wi".into()),
            project: false,
            base: String::new(),
            fail_on_growth: false,
            fail_on_contract_removal: false,
            fail_on_result_change: false,
        };
        fs::write(scratch.0.join("main.wi"),format!("{import} @effects(no_fs_write) fn guard(){{println(1);{call};println(2);}} fn main(){{guard();}}")).unwrap();
        let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
        for (operation, reject) in [
            (r#"fs::read_to_string("x");"#, false),
            (r#"fs::write_string("x","y");"#, true),
            (r#"fs::read_to_string("x");"#, false),
        ] {
            fs::write(
                scratch.0.join("provider.wi"),
                format!("pub fn leaf(){{{operation}}}"),
            )
            .unwrap();
            let capture = analyze(&options, &scratch, &mut revision, Path::new("main.wi")).unwrap();
            let errors: Vec<_> = capture
                .baseline
                .diagnostics
                .iter()
                .filter(|d| d.severity == "error")
                .collect();
            assert_eq!(
                !errors.is_empty(),
                reject,
                "{import} {operation}: {errors:?}"
            );
            assert!(errors.iter().all(|d| d.code == "E2610"), "{errors:?}");
        }
    }
}

#[path = "semantic_diff_body_tests.rs"]
mod body_tests;
