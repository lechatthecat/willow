use super::super::tests::wire;
use super::*;
use std::{fs, process::Command};
fn git(root: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap().trim().into()
}
fn fixture() -> (tree::Scratch, Options, Policy) {
    let dir = tree::Scratch::new().unwrap();
    git(&dir.0, &["init", "-q"]);
    git(&dir.0, &["config", "user.name", "Fixture"]);
    git(&dir.0, &["config", "user.email", "fixture@example.invalid"]);
    fs::write(
        dir.0.join("main.wi"),
        "@pure fn f(x:i64)->i64 requires x>=0 ensures result>=0 {return x;} fn main() {}",
    )
    .unwrap();
    git(&dir.0, &["add", "main.wi"]);
    git(&dir.0, &["commit", "-qm", "Initial fixture"]);
    let commit = git(&dir.0, &["rev-parse", "HEAD"]);
    let options = Options {
        root: dir.0.clone(),
        entry: None,
        base: resolve_base(&dir.0, "HEAD").unwrap(),
        project: false,
        fail_on_growth: false,
        fail_on_contract_removal: false,
        fail_on_result_change: false,
    };
    let policy = Policy {
        protected_base: Some(commit),
        ..Default::default()
    };
    (dir, options, policy)
}
#[test]
fn contract_policy_lock_and_source_changed_together_need_approval() {
    let (dir, o, mut p) = fixture();
    let initial = verify(&o, &p).unwrap();
    assert_eq!(initial.schema, "willow.semantic-diff.v4");
    assert_eq!(initial.exit_code(), 0, "{initial:?}");
    assert_eq!(
        wire(&initial.summary)["approval"]["contract_status"],
        "contract_digest_unchanged"
    );
    fs::write(
        dir.0.join("main.wi"),
        "@pure fn f(x:i64)->i64 requires x>=0 ensures result==x {return x;} fn main() {}",
    )
    .unwrap();
    p.write_lock = true;
    let first = verify(&o, &p).unwrap();
    assert_eq!(first.exit_code(), 1, "{first:?}");
    p.write_lock = false;
    let second = verify(&o, &p).unwrap();
    assert_eq!(second.exit_code(), 1, "{second:?}");
    assert_eq!(wire(&second.changes[0])["contract_preserved"], "PROVEN");
    assert_eq!(
        wire(&second.summary)["approval"]["approval_status"],
        "approval_required"
    );
    assert_eq!(
        wire(&second.summary)["approval"]["specification_provenance"],
        "UNVERIFIED"
    );
    let again = verify(&o, &p).unwrap();
    assert_eq!(
        serde_json::to_value(second).unwrap(),
        serde_json::to_value(again).unwrap()
    );
    assert!(super::super::verify(&o).unwrap().schema.ends_with("v3"));
}
#[test]
fn contract_policy_missing_baseline_mutable_revision_and_corrupt_lock() {
    let (dir, o, p) = fixture();
    assert_eq!(verify(&o, &Policy::default()).unwrap().exit_code(), 3);
    assert!(
        verify(
            &o,
            &Policy {
                protected_base: Some("HEAD".into()),
                ..Default::default()
            }
        )
        .is_err()
    );
    fs::write(dir.0.join("contracts.lock"), "{}").unwrap();
    assert!(verify(&o, &p).is_err());
}
#[test]
fn contract_policy_legacy_does_not_capture_new_lock() {
    let (dir, o, _) = fixture();
    let before = super::super::verify(&o).unwrap();
    fs::write(dir.0.join("contracts.lock"), "untrusted content").unwrap();
    let after = super::super::verify(&o).unwrap();
    assert_eq!(
        serde_json::to_value(before).unwrap(),
        serde_json::to_value(after).unwrap()
    );
}
#[test]
#[cfg(unix)]
fn contract_policy_external_verifier_binding_and_fail_closed() {
    let workspace = tree::Scratch::new().unwrap();
    let trusted = tree::Scratch::new().unwrap();
    let evidence = trusted.0.join("verifier-fixture.sh");
    fs::write(&evidence, "{}").unwrap();
    let verifier = PathBuf::from("/bin/sh");
    let binding = json!({"protected_commit":"base","base_tree":"before","target_tree":"after","protected_contracts":"old","target_contracts":"new","normalization":"v1"});
    let policy = Policy {
        approval_evidence: Some(evidence.clone()),
        approval_verifier: Some(verifier.clone()),
        ..Default::default()
    };
    let set_script = |body: &str| {
        fs::write(&evidence, format!("{body}\n")).unwrap();
    };
    set_script(
        "printf '{\"schema\":\"willow.contract-approval.v1\",\"approved\":true,\"binding\":%s}' \"$1\"",
    );
    assert!(approval(&policy, &workspace.0, &binding).unwrap());
    let untrusted = workspace.0.join("untrusted-verifier");
    fs::write(&untrusted, "fixture").unwrap();
    let untrusted_policy = Policy {
        approval_evidence: Some(evidence.clone()),
        approval_verifier: Some(untrusted),
        ..Default::default()
    };
    assert!(approval(&untrusted_policy, &workspace.0, &binding).is_err());
    for field in binding.as_object().unwrap().keys() {
        let mut replay = binding.clone();
        replay[field] = json!("stale");
        let response =
            json!({"schema":"willow.contract-approval.v1","approved":true,"binding":replay});
        set_script(&format!("printf '%s' '{}'", response));
        assert!(
            !approval(&policy, &workspace.0, &binding).unwrap(),
            "{field}"
        );
    }
    for response in [
        json!({"schema":"willow.contract-approval.v1","approved":false,"binding":binding}),
        json!({"schema":"wrong","approved":true,"binding":binding}),
        json!({"schema":"willow.contract-approval.v1","approved":true,"binding":binding,"extra":true}),
    ] {
        set_script(&format!("printf '%s' '{}'", response));
        assert!(!approval(&policy, &workspace.0, &binding).unwrap());
    }
    set_script("exit 1");
    assert!(approval(&policy, &workspace.0, &binding).is_err());
    set_script("printf '{}'");
    assert!(!approval(&policy, &workspace.0, &binding).unwrap());
    set_script("printf 'invalid'");
    assert!(approval(&policy, &workspace.0, &binding).is_err());
}

// Re-execute a single test so changing CI never mutates the parallel test
// process's environment. Exercise the real approval entry point in each child.
#[test]
#[cfg(unix)]
fn contract_policy_ci_environment_is_not_trust_signal() {
    for ci in [None, Some("false"), Some("true"), Some("arbitrary")] {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args([
            "--exact",
            "ai::verify::semantic_diff::contracts::tests::contract_policy_external_verifier_binding_and_fail_closed",
        ]);
        command.env_remove("CI");
        if let Some(value) = ci {
            command.env("CI", value);
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "CI={ci:?}: {output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }
}

#[test]
fn contract_policy_missing_verifier_or_evidence_cannot_approve() {
    let workspace = tree::Scratch::new().unwrap();
    for policy in [
        Policy::default(),
        Policy {
            approval_verifier: Some("missing".into()),
            ..Default::default()
        },
        Policy {
            approval_evidence: Some("missing".into()),
            ..Default::default()
        },
    ] {
        assert!(!approval(&policy, &workspace.0, &json!({})).unwrap());
    }
}

#[test]
#[cfg(unix)]
fn contract_policy_verifier_input_and_output_limits() {
    let workspace = tree::Scratch::new().unwrap();
    let external = tree::Scratch::new().unwrap();
    let evidence = external.0.join("verifier.sh");
    let policy = Policy {
        approval_verifier: Some("/bin/sh".into()),
        approval_evidence: Some(evidence.clone()),
        ..Default::default()
    };
    let response =
        json!({"schema":"willow.contract-approval.v1","approved":true,"binding":{}}).to_string();
    // Exactly the limit remains valid; one byte over must fail closed. Output
    // padding also exceeds pipe capacity, exercising concurrent bounded reads.
    for length in [65536, 65537] {
        let script = format!(
            "printf '%s' '{response}'; printf '%{}s' ''\n",
            length - response.len()
        );
        fs::write(&evidence, script).unwrap();
        let result = approval(&policy, &workspace.0, &json!({}));
        if length == 65536 {
            assert!(result.unwrap());
        } else {
            assert_eq!(
                result.unwrap_err().to_string(),
                "approval verifier output exceeds limit"
            );
        }
        let mut script = format!("printf '%s' '{response}'\n#");
        script.extend(std::iter::repeat_n('x', length - script.len()));
        fs::write(&evidence, script).unwrap();
        let result = approval(&policy, &workspace.0, &json!({}));
        if length == 65536 {
            assert!(result.unwrap());
        } else {
            assert_eq!(
                result.unwrap_err().to_string(),
                "approval evidence exceeds limit"
            );
        }
    }
}

#[test]
#[cfg(unix)]
fn contract_policy_growing_bindings_invoke_verifier_once() {
    let workspace = tree::Scratch::new().unwrap();
    let external = tree::Scratch::new().unwrap();
    let evidence = external.0.join("verifier.sh");
    fs::write(
        &evidence,
        r#"printf x >> "$0.count"
printf '{"schema":"willow.contract-approval.v1","approved":true,"binding":%s}' "$1"
"#,
    )
    .unwrap();
    let policy = Policy {
        approval_verifier: Some("/bin/sh".into()),
        approval_evidence: Some(evidence),
        ..Default::default()
    };
    for (index, size) in [1, 32, 256].into_iter().enumerate() {
        let binding = json!({"changes": vec!["change"; size]});
        assert!(approval(&policy, &workspace.0, &binding).unwrap());
        assert_eq!(
            fs::read(external.0.join("verifier.sh.count"))
                .unwrap()
                .len(),
            index + 1
        );
        println!("binding_items={size} verifier_invocations=1");
    }
}

#[test]
fn contract_policy_wait_child() {
    match std::env::var("WILLOW_APPROVAL_WAIT_TEST").as_deref() {
        Ok("success") => (),
        Ok("reject") => std::process::exit(7),
        Ok("block") => {
            // Parent keeps the pipe open without writing. No timing assumption:
            // the verifier wait must kill this process at its real deadline.
            use std::io::Read;
            std::io::stdin().read_exact(&mut [0]).unwrap();
            panic!("blocked verifier unexpectedly received input");
        }
        _ => (),
    }
}

#[test]
fn contract_policy_blocking_wait_exit_and_ten_second_timeout() {
    for mode in ["success", "reject", "block"] {
        let child = shared_child::SharedChild::spawn(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "ai::verify::semantic_diff::contracts::tests::contract_policy_wait_child",
                ])
                .env("WILLOW_APPROVAL_WAIT_TEST", mode)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null()),
        )
        .unwrap();
        let started = std::time::Instant::now();
        let result = wait_for_approval(&child);
        match mode {
            "success" => assert!(result.unwrap().success()),
            "reject" => assert_eq!(result.unwrap().code(), Some(7)),
            _ => {
                assert_eq!(
                    result.unwrap_err().to_string(),
                    "approval verifier timed out"
                );
                assert!(started.elapsed() >= std::time::Duration::from_secs(10));
                assert!(
                    !child
                        .try_wait()
                        .unwrap()
                        .expect("verifier must be reaped")
                        .success()
                );
            }
        }
    }
}

#[test]
#[cfg(unix)]
fn contract_policy_closed_stdout_still_obeys_verifier_timeout() {
    let workspace = tree::Scratch::new().unwrap();
    let external = tree::Scratch::new().unwrap();
    let evidence = external.0.join("verifier.sh");
    // The timer is the behavior under test. exec keeps the timeout target and
    // sleeper the same process; closing stdout must not count as process exit.
    fs::write(&evidence, "exec 1>&-; exec sleep 60\n").unwrap();
    let policy = Policy {
        approval_verifier: Some("/bin/sh".into()),
        approval_evidence: Some(evidence),
        ..Default::default()
    };
    let started = std::time::Instant::now();
    let error = approval(&policy, &workspace.0, &json!({})).unwrap_err();
    assert_eq!(error.to_string(), "approval verifier timed out");
    assert!(started.elapsed() >= std::time::Duration::from_secs(10));
}

#[test]
fn contract_policy_project_scope_cannot_silently_omit_sources() {
    let (dir, mut o, mut p) = fixture();
    fs::create_dir(dir.0.join("src")).unwrap();
    fs::rename(dir.0.join("main.wi"), dir.0.join("src/main.wi")).unwrap();
    fs::write(
        dir.0.join("project.toml"),
        "[project]\nname=\"comparison\"\nversion=\"0.1.0\"\n",
    )
    .unwrap();
    git(&dir.0, &["add", "main.wi", "src/main.wi", "project.toml"]);
    git(&dir.0, &["commit", "-qm", "Project scope fixture"]);
    o.base = resolve_base(&dir.0, "HEAD").unwrap();
    p.protected_base = Some(git(&dir.0, &["rev-parse", "HEAD"]));
    o.project = true;
    let same = verify(&o, &p).unwrap();
    assert_eq!(same.exit_code(), 0, "{same:?}");
    fs::write(
        dir.0.join("src/extra.wi"),
        "@pure fn other()->i64 {return 1;}",
    )
    .unwrap();
    let changed = verify(&o, &p).unwrap();
    assert_eq!(changed.exit_code(), 1, "{changed:?}");
    assert!(
        changed
            .changes
            .iter()
            .any(|c| c.symbol.ends_with("extra::other") && c.base.is_none()),
        "{changed:?}"
    );
}

#[test]
fn contract_policy_ignored_lock_is_checked() {
    let (dir, o, p) = fixture();
    fs::write(dir.0.join(".gitignore"), "contracts.lock\n").unwrap();
    fs::write(dir.0.join("contracts.lock"), "{}").unwrap();
    assert!(verify(&o, &p).is_err());
}
#[test]
#[cfg(unix)]
fn contract_policy_lock_symlink_cannot_overwrite_external_file() {
    let (dir, o, mut p) = fixture();
    let outside = tree::Scratch::new().unwrap();
    let keep = outside.0.join("keep");
    fs::write(&keep, "keep").unwrap();
    fs::write(dir.0.join(".gitignore"), "contracts.lock\n").unwrap();
    std::os::unix::fs::symlink(&keep, dir.0.join("contracts.lock")).unwrap();
    p.write_lock = true;
    assert!(verify(&o, &p).is_err());
    assert_eq!(fs::read_to_string(keep).unwrap(), "keep");
}

#[test]
fn proof_no_panic_verify_edit_and_lock_evidence() {
    let (dir, o, mut policy) = fixture();
    let source = "@pure @verified @effects(no_panic) fn f(x:i64)->i64 requires x>=0 && x<100 {return x+1;} @effects(no_panic) fn plain(x:i64)->i64 {return x;} fn main() {}";
    fs::write(dir.0.join("main.wi"), source).unwrap();
    git(&dir.0, &["add", "main.wi"]);
    git(&dir.0, &["commit", "-qm", "Proven arithmetic"]);
    let mut o = o;
    o.base = resolve_base(&dir.0, "HEAD").unwrap();
    policy.protected_base = Some(git(&dir.0, &["rev-parse", "HEAD"]));
    fs::write(
        dir.0.join("main.wi"),
        source
            .replace("return x+1;", "return 1+x;")
            .replace("{return x;}", "{return 0;}"),
    )
    .unwrap();
    let legacy = super::super::verify(&o).unwrap();
    assert_eq!(legacy.exit_code(), 0, "{legacy:?}");
    assert!(
        wire(&legacy.summary)["no_panic"]
            .to_string()
            .contains("solver-proof"),
        "{legacy:?}"
    );
    assert!(!legacy.human(false).contains("solver-proof"));
    assert!(legacy.human(true).contains("solver-proof"));
    policy.write_lock = true;
    let report = verify(&o, &policy).unwrap();
    assert_eq!(report.exit_code(), 0, "{report:?}");
    let lock: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.0.join("contracts.lock")).unwrap()).unwrap();
    assert_eq!(lock["functions"]["f"]["no_panic"]["basis"], "solver-proof");
    assert_eq!(
        lock["functions"]["plain"]["no_panic"]["basis"],
        "effect-analysis"
    );
    fs::write(dir.0.join("main.wi"), source.replace("x<100", "x>=0")).unwrap();
    let report = super::super::verify(&o).unwrap();
    assert_ne!(report.exit_code(), 0, "{report:?}");
    assert!(
        wire(&report.summary)["diagnostics"]
            .to_string()
            .contains("E2610"),
        "{report:?}"
    );
}

#[test]
fn proof_no_panic_verify_edit_dependency_and_output_bounds() {
    for n in [0, 32, 128] {
        let (dir, mut options, _) = fixture();
        let mut source = "@effects(no_panic) fn f(x:i64)->i64 {return x;} fn main() {}".to_owned();
        for i in 0..n {
            source += &format!("fn unrelated{i}(x:i64)->i64 {{return x;}}");
        }
        fs::write(dir.0.join("main.wi"), &source).unwrap();
        git(&dir.0, &["add", "main.wi"]);
        git(&dir.0, &["commit", "-qm", "Evidence inventory"]);
        options.base = resolve_base(&dir.0, "HEAD").unwrap();
        fs::write(
            dir.0.join("main.wi"),
            source.replacen("return x;", "return 0;", 1),
        )
        .unwrap();
        let report = super::super::verify(&options).unwrap();
        assert_eq!(report.exit_code(), 0, "{report:?}");
        for side in ["base", "target"] {
            assert_eq!(
                wire(&report.summary)["no_panic"][side]
                    .as_object()
                    .unwrap()
                    .len(),
                1
            );
        }
        println!(
            "proof-output unrelated={n} evidence_entries=2 bytes={}",
            wire(&report.summary)["no_panic"].to_string().len()
        );
    }
    let (dir, mut options, _) = fixture();
    let source = "@pure @verified fn helper(x:i64)->i64 requires x>=0 && x<100 {return x+1;} @pure @verified @effects(no_panic) fn f(x:i64)->i64 requires x>=0 && x<100 {return helper(x);} fn main() {}";
    fs::write(dir.0.join("main.wi"), source).unwrap();
    git(&dir.0, &["add", "main.wi"]);
    git(&dir.0, &["commit", "-qm", "Proven caller"]);
    options.base = resolve_base(&dir.0, "HEAD").unwrap();
    fs::write(dir.0.join("main.wi"), source.replacen("x<100", "x<50", 1)).unwrap();
    let report = super::super::verify(&options).unwrap();
    assert_ne!(report.exit_code(), 0, "{report:?}");
    assert!(
        wire(&report.summary)["diagnostics"]["target"]
            .to_string()
            .contains("E2610"),
        "{report:?}"
    );
    assert!(
        wire(&report.summary)["no_panic"]["target"]
            .as_object()
            .unwrap()
            .values()
            .any(|e| e["status"] == "UNPROVEN"),
        "{report:?}"
    );
    for (side, status) in [("base", "PROVEN"), ("target", "UNPROVEN")] {
        let summary = wire(&report.summary);
        let evidence = summary["no_panic"][side].as_object().unwrap();
        assert_eq!(evidence.len(), 2, "{report:?}");
        assert_eq!(evidence["main.wi::function::f#0"]["status"], status);
        assert_eq!(evidence["main.wi::function::helper#0"]["status"], "PROVEN");
    }
}

#[test]
fn modular_contract_verify_edit_dependency_digests_and_cache() {
    let _invocation = crate::semantic::verification::service::Scope::begin();
    let mut tree = tree::Tree::new();
    let module =
        "@pure @verified pub fn id(x:i64)->i64 requires x>=0 ensures result==x {return x;}";
    tree.insert("math.wi".into(), module.as_bytes().to_vec());
    tree.insert("main.wi".into(),b"import math; @pure @verified fn caller(x:i64)->i64 requires x>=1 ensures result==x {return math::id(x);} @pure @verified fn unrelated(x:i64)->i64 ensures result==x {return x;} fn main() {}".to_vec());
    let mut cache = ProofCache::default();
    let a = capture(&tree, Path::new("main.wi"), &mut cache).unwrap();
    assert!(a.errors.is_empty(), "{:?}", a.errors);
    assert!(
        a.verification
            .reports
            .iter()
            .all(|r| r.status == verification::Status::Proven),
        "{:?}",
        a.verification.reports
    );
    assert_eq!(cache.misses, 3);
    tree.insert(
        "math.wi".into(),
        module.replace("x>=0", "x>=1").into_bytes(),
    );
    let b = capture(&tree, Path::new("main.wi"), &mut cache).unwrap();
    assert_eq!(cache.hits, 1);
    assert_eq!(cache.misses, 5);
    let report = comparison::compare_typed(
        &a,
        &b,
        &verification::Options {
            artifacts: None,
            ..Default::default()
        },
    );
    let caller = report
        .changes
        .iter()
        .find(|c| c.symbol == "caller")
        .unwrap();
    assert!(caller.proof_dependencies_changed, "{report:?}");
    assert_eq!(
        caller.proof_dependencies.base.as_ref().unwrap().functions,
        ["$local::math::id"]
    );
    assert!(caller.implementation_verified, "{report:?}");
    assert_eq!(
        caller.contract_preserved,
        comparison::Preservation::Proven,
        "{report:?}"
    );
}

#[test]
fn modular_contract_verify_edit_reports_and_unknown_exit() {
    let (dir, mut o, mut p) = fixture();
    fs::write(
        dir.0.join("math.wi"),
        "@pure @verified pub fn id(x:i64)->i64 requires x>=0 ensures result==x {return x;}",
    )
    .unwrap();
    fs::write(dir.0.join("main.wi"),"import math; @pure @verified fn caller(x:i64)->i64 requires x>=1 ensures result==x {return math::id(x);} fn main() {}").unwrap();
    git(&dir.0, &["add", "main.wi", "math.wi"]);
    git(&dir.0, &["commit", "-qm", "Modular contracts"]);
    o.base = resolve_base(&dir.0, "HEAD").unwrap();
    p.protected_base = Some(git(&dir.0, &["rev-parse", "HEAD"]));
    let same = verify(&o, &p).unwrap();
    assert_eq!(same.exit_code(), 0, "{same:?}");
    fs::write(
        dir.0.join("math.wi"),
        "@pure @verified pub fn id(x:i64)->i64 requires x>=1 ensures result==x {return x;}",
    )
    .unwrap();
    let changed = verify(&o, &p).unwrap();
    assert_eq!(changed.exit_code(), 1, "{changed:?}");
    assert!(
        changed
            .changes
            .iter()
            .any(|c| c.symbol == "caller" && c.proof_dependencies_changed),
        "{changed:?}"
    );
    fs::write(
        dir.0.join("math.wi"),
        "@pure @verified pub fn id(x:i64)->i64 {return id(x);}",
    )
    .unwrap();
    let unknown = verify(&o, &p).unwrap();
    assert_eq!(unknown.exit_code(), 3, "{unknown:?}");
}

#[test]
fn modular_contract_pure_helper_changes_are_compared_with_isolated_definitions() {
    let mut tree = tree::Tree::new();
    tree.insert(
        "math.wi".into(),
        b"@pure pub fn positive(x:i64)->bool {return x>=0;}".to_vec(),
    );
    tree.insert("main.wi".into(),b"import math; @pure @verified fn caller(x:i64)->i64 requires math::positive(x) ensures math::positive(result) {return x;} fn main() {}".to_vec());
    let mut cache = ProofCache::default();
    let a = capture(&tree, Path::new("main.wi"), &mut cache).unwrap();
    let same = capture(&tree, Path::new("main.wi"), &mut cache).unwrap();
    let options = verification::Options {
        artifacts: None,
        ..Default::default()
    };
    let unchanged = comparison::compare_typed(&a, &same, &options);
    assert!(unchanged.uncertainty.is_empty(), "{unchanged:?}");
    assert!(
        unchanged
            .changes
            .iter()
            .all(|c| c.contract_preserved == comparison::Preservation::Proven),
        "{unchanged:?}"
    );
    tree.insert(
        "math.wi".into(),
        b"@pure pub fn positive(x:i64)->bool {return x>0;}".to_vec(),
    );
    let b = capture(&tree, Path::new("main.wi"), &mut cache).unwrap();
    let changed = comparison::compare_typed(&a, &b, &options);
    let caller = changed
        .changes
        .iter()
        .find(|c| c.symbol == "caller")
        .unwrap();
    assert!(caller.proof_dependencies_changed, "{changed:?}");
    assert_eq!(
        caller.contract_preserved,
        comparison::Preservation::NotPreserved,
        "{changed:?}"
    );
    assert!(caller.implementation_verified, "{changed:?}");
}

#[test]
fn modular_contract_constants_keep_module_identity_and_dependencies() {
    let mut tree = tree::Tree::new();
    let left = "const LIMIT:i64=100; @pure @verified pub fn id(x:i64)->i64 requires x<LIMIT ensures result==x {return x;}";
    tree.insert("left.wi".into(), left.as_bytes().to_vec());
    tree.insert("right.wi".into(), left.replace("100", "200").into_bytes());
    tree.insert("main.wi".into(), b"import left; import right; @pure @verified fn caller(x:i64)->i64 requires x<90 ensures result==x {return left::id(right::id(x));} fn main() {}".to_vec());
    let mut cache = ProofCache::default();
    let a = capture(&tree, Path::new("main.wi"), &mut cache).unwrap();
    let options = verification::Options {
        artifacts: None,
        ..Default::default()
    };
    let same = comparison::compare_typed(&a, &a, &options);
    assert!(same.uncertainty.is_empty(), "{same:?}");
    assert!(
        same.changes
            .iter()
            .all(|c| c.contract_preserved == comparison::Preservation::Proven),
        "{same:?}"
    );
    tree.insert("left.wi".into(), left.replace("100", "99").into_bytes());
    let b = capture(&tree, Path::new("main.wi"), &mut cache).unwrap();
    let changed = comparison::compare_typed(&a, &b, &options);
    let left = changed
        .changes
        .iter()
        .find(|c| c.symbol == "$local::left::id")
        .unwrap();
    assert!(left.proof_dependencies_changed, "{changed:?}");
    assert_eq!(
        left.contract_preserved,
        comparison::Preservation::NotPreserved,
        "{changed:?}"
    );
    let right = changed
        .changes
        .iter()
        .find(|c| c.symbol == "$local::right::id")
        .unwrap();
    assert!(!right.proof_dependencies_changed, "{changed:?}");
    assert_eq!(
        right.contract_preserved,
        comparison::Preservation::Proven,
        "{changed:?}"
    );
}

#[test]
fn contract_policy_undetermined_known_name_and_unknown_call() {
    let (dir, o, p) = fixture();
    for (source, exit) in [
        ("@pure fn UNKNOWN(x:&mut i64) { x=1; } fn main() {}", 1),
        (
            "@pure fn f(g:fn()->i64)->i64 { return g(); } fn main() {}",
            3,
        ),
    ] {
        fs::write(dir.0.join("main.wi"), source).unwrap();
        let report = verify(&o, &p).unwrap();
        assert_eq!(report.exit_code(), exit, "{report:?}");
        let unknown = report
            .summary
            .semantic
            .diagnostics
            .as_ref()
            .unwrap()
            .target
            .iter()
            .find(|d| d.code == "E2610")
            .unwrap()
            .undetermined;
        assert_eq!(unknown, exit == 3);
        assert!(
            !report
                .summary
                .effects
                .as_ref()
                .unwrap()
                .summary
                .uncertainty
                .is_empty()
        );
        assert_eq!(
            report.summary.semantic.uncertainty.is_empty(),
            exit == 1,
            "{report:?}"
        );
    }
}

#[test]
fn verified_task_verify_edit_and_contract_lock() {
    let (dir, mut options, mut policy) = fixture();
    let source = include_str!("../../example/verified_tasks.wi");
    fs::write(dir.0.join("main.wi"), source).unwrap();
    git(&dir.0, &["add", "main.wi"]);
    git(&dir.0, &["commit", "-qm", "Verified task fixture"]);
    options.base = resolve_base(&dir.0, "HEAD").unwrap();
    policy.protected_base = Some(git(&dir.0, &["rev-parse", "HEAD"]));
    let unchanged = verify(&options, &policy).unwrap();
    assert_eq!(unchanged.exit_code(), 0, "{unchanged:?}");
    policy.write_lock = true;
    fs::write(
        dir.0.join("main.wi"),
        source.replace("return value + 1;", "return 1 + value;"),
    )
    .unwrap();
    let equivalent = verify(&options, &policy).unwrap();
    // A helper implementation edit changes the protected semantic dependency
    // identity even when every contract is preserved. Proof is not approval.
    assert_eq!(equivalent.exit_code(), 1, "{equivalent:?}");
    assert!(
        equivalent.changes.iter().all(|c| c.implementation_verified
            && c.contract_preserved == comparison::Preservation::Proven),
        "{equivalent:?}"
    );
    let lock: comparison::Lock =
        serde_json::from_slice(&fs::read(dir.0.join("contracts.lock")).unwrap()).unwrap();
    for name in ["increment", "compute"] {
        assert!(lock.functions.contains_key(name), "{lock:?}");
    }
    policy.write_lock = false;
    fs::write(
        dir.0.join("main.wi"),
        source.replace("ensures result == value + 2", "ensures result >= value + 2"),
    )
    .unwrap();
    let stale = verify(&options, &policy).unwrap();
    assert_eq!(stale.exit_code(), 3, "{stale:?}");
    assert!(
        stale
            .summary
            .semantic
            .uncertainty
            .iter()
            .any(|reason| reason == "local contracts.lock does not match analyzed contracts")
    );
    fs::remove_file(dir.0.join("contracts.lock")).unwrap();
    let weakened = verify(&options, &policy).unwrap();
    assert_eq!(weakened.exit_code(), 1, "{weakened:?}");
    assert!(
        weakened.changes.iter().any(|c| c.symbol == "compute"
            && c.contract_preserved == comparison::Preservation::NotPreserved),
        "{weakened:?}"
    );
    fs::write(
        dir.0.join("main.wi"),
        source.replace("return value + 1;", "return increment(value);"),
    )
    .unwrap();
    let unknown = verify(&options, &policy).unwrap();
    assert_eq!(unknown.exit_code(), 3, "{unknown:?}");
}

#[test]
fn approval_summary_spellings_match_wire_contract() {
    for approval in [
        ApprovalStatus::ApprovalVerified,
        ApprovalStatus::ApprovalRequired,
        ApprovalStatus::NotRequired,
    ] {
        for provenance in [
            SpecificationProvenance::ApprovedByPolicy,
            SpecificationProvenance::Unverified,
        ] {
            let mut report = incomplete("evidence unavailable".into());
            report.summary.approval = Some(ApprovalEvidence {
                approval_status: approval,
                binding: None,
                contract_status: ContractStatus::DigestUnchanged,
                semantic_dependencies_changed: false,
                specification_provenance: provenance,
            });
            let json = wire(&report);
            let evidence = &json["summary"]["approval"];
            assert!(report.human_summary().contains(&format!(
                "Approval: {}; specification provenance: {}",
                evidence["approval_status"].as_str().unwrap(),
                evidence["specification_provenance"].as_str().unwrap(),
            )));
            // Rendering neither changes the wire report nor incomplete status.
            assert_eq!(wire(&report), json);
            assert_eq!(report.exit_code(), 3);
        }
    }
}

#[test]
fn contract_policy_publication_requires_single_writer() {
    let (dir, o, mut p) = fixture();
    p.write_lock = true;
    let path = dir.0.join("contracts.lock");
    let lock = tree::writer_guard(&dir.0).unwrap();
    assert!(verify(&o, &p).is_err());
    assert!(!path.exists());
    assert!(fs::read_dir(&dir.0).unwrap().all(|f| {
        !f.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".willow-init-")
    }));
    drop(lock);
    let report = verify(&o, &p).unwrap();
    assert_eq!(
        format!(
            "{}\n",
            serde_json::to_string_pretty(&report.summary.contracts_lock.unwrap()).unwrap()
        ),
        fs::read_to_string(path).unwrap()
    );
}

#[cfg(unix)]
#[test]
fn contract_policy_discards_report_on_approval_input_race() {
    let (dir, o, mut p) = fixture();
    let external = tree::Scratch::new().unwrap();
    let evidence = external.0.join("approval.sh");
    let path = dir.0.join("contracts.lock");
    fs::write(&evidence,format!("printf concurrent > '{}'\nprintf x >> \"$0.count\"\nprintf '{{\"schema\":\"willow.contract-approval.v1\",\"approved\":true,\"binding\":%s}}' \"$1\"\n",path.display())).unwrap();
    p.approval_evidence = Some(evidence.clone());
    p.approval_verifier = Some("/bin/sh".into());
    p.write_lock = true;
    let report = verify(&o, &p).unwrap();
    assert_eq!(report.exit_code(), 3);
    assert!(
        report.changes.is_empty()
            && report.summary.contracts_lock.is_none()
            && report.summary.approval.is_none()
    );
    assert_eq!(fs::read_to_string(path).unwrap(), "concurrent");
    assert_eq!(
        fs::read_to_string(evidence.with_extension("sh.count")).unwrap(),
        "x"
    );
}

#[test]
fn effect_contract_removal_policy_matrix() {
    let (dir, mut options, mut policy) = fixture();
    let source = |contract: &str| {
        format!(
            "{} fn f(x:i64)->i64 {{ x }} fn main() {{ println(f(1)); }}",
            if contract.is_empty() {
                String::new()
            } else {
                format!("@effects({contract})")
            }
        )
    };
    let mut cases = Vec::new();
    for contract in [
        "no_block",
        "no_suspend",
        "no_wait",
        "no_io",
        "no_alloc",
        "no_panic",
    ] {
        cases.extend([
            (contract, "", true),
            ("", contract, false),
            (contract, contract, false),
        ]);
    }
    cases.extend([
        ("no_wait", "no_block", true),
        ("no_wait", "no_suspend", true),
        ("no_block", "no_wait", false),
        ("no_suspend", "no_wait", false),
        ("no_wait", "no_block,no_suspend", false),
        ("no_block,no_suspend", "no_wait", false),
        ("no_io,no_alloc", "no_io", true),
        ("no_io", "no_fs_write", true),
        (
            "no_io",
            "no_fs_write,no_fs_read,no_console,no_net,no_process,no_other_io",
            false,
        ),
        (
            "no_fs_write,no_fs_read,no_console,no_net,no_process,no_other_io",
            "no_io",
            false,
        ),
        ("no_fs_write", "no_io", false),
        ("no_fs_write,no_console", "no_console,no_fs_write", false),
        ("no_fs_write,no_console", "no_fs_write", true),
        ("no_io", "no_io,no_alloc", false),
        ("no_io", "no_alloc", true),
        ("no_io,no_alloc", "no_alloc,no_io", false),
        ("no_io", "no_io_except_callbacks", true),
        ("no_io_except_callbacks", "no_io", false),
        ("no_io_except_callbacks", "", true),
    ]);
    for (base, target, lost) in cases {
        fs::write(dir.0.join("main.wi"), source(base)).unwrap();
        git(&dir.0, &["add", "main.wi"]);
        git(
            &dir.0,
            &["commit", "--allow-empty", "-qm", "Effect baseline"],
        );
        options.base = git(&dir.0, &["rev-parse", "HEAD"]);
        policy.protected_base = Some(options.base.clone());
        fs::write(dir.0.join("main.wi"), source(target)).unwrap();
        options.fail_on_contract_removal = true;
        let v3 = super::super::verify(&options).unwrap();
        assert_eq!(
            v3.exit_code(),
            i32::from(lost),
            "{base} -> {target}: {v3:?}"
        );
        let v4 = verify(&options, &policy).unwrap();
        assert_eq!(
            v4.exit_code(),
            i32::from(lost),
            "{base} -> {target}: {v4:?}"
        );
        options.fail_on_contract_removal = false;
        let default = verify(&options, &policy).unwrap();
        assert_eq!(
            default.exit_code(),
            i32::from(lost),
            "{base} -> {target}: {default:?}"
        );
        assert_eq!(
            wire(&default.summary)["approval"]["approval_status"],
            if lost {
                "approval_required"
            } else {
                "not_required"
            }
        );
    }
}

#[test]
fn effect_contract_removal_protected_baseline_cannot_be_bypassed() {
    let (dir, mut options, mut policy) = fixture();
    fs::write(
        dir.0.join("main.wi"),
        "@effects(no_io) fn f() {} fn main() {}",
    )
    .unwrap();
    git(&dir.0, &["add", "main.wi"]);
    git(&dir.0, &["commit", "-qm", "Protected effects"]);
    policy.protected_base = Some(git(&dir.0, &["rev-parse", "HEAD"]));
    fs::write(dir.0.join("main.wi"), "fn f() {} fn main() {}").unwrap();
    git(&dir.0, &["add", "main.wi"]);
    git(&dir.0, &["commit", "-qm", "Removed effects"]);
    options.base = git(&dir.0, &["rev-parse", "HEAD"]);
    let report = verify(&options, &policy).unwrap();
    assert_eq!(report.exit_code(), 1, "{report:?}");
    assert_eq!(
        wire(&report.summary)["approval"]["approval_status"],
        "approval_required"
    );
}

#[test]
fn approval_projection_modular_effect_gain_and_mixed_change() {
    let _invocation = verification::service::Scope::begin();
    let mut inputs = tree::Tree::new();
    inputs.insert(
        "main.wi".into(),
        b"import math; @pure fn caller(x:i64)->i64 {math::id(x)} fn main() {}".to_vec(),
    );
    let module = "@pure pub fn id(x:i64)->i64 {x}";
    inputs.insert("math.wi".into(), module.as_bytes().to_vec());
    let mut cache = ProofCache::default();
    let a = capture(&inputs, Path::new("main.wi"), &mut cache).unwrap();
    inputs.insert(
        "math.wi".into(),
        format!("@effects(no_panic,no_io) {module}").into_bytes(),
    );
    let b = capture(&inputs, Path::new("main.wi"), &mut cache).unwrap();
    assert!(a.errors.is_empty(), "{:?}", a.errors);
    assert!(b.errors.is_empty(), "{:?}", b.errors);
    assert_eq!(a.approval_lock, b.approval_lock);
    assert_ne!(a.lock, b.lock);
    inputs.insert(
        "math.wi".into(),
        format!("@effects(no_panic,no_io) {}", module.replace("{x}", "{0}")).into_bytes(),
    );
    let c = capture(&inputs, Path::new("main.wi"), &mut cache).unwrap();
    assert_ne!(b.approval_lock, c.approval_lock);
}

#[test]
fn approval_projection_invalid_effect_gain_still_rejected() {
    let (dir, mut o, mut p) = fixture();
    let source = "fn f() {println(1);} fn main() {f();}";
    fs::write(dir.0.join("main.wi"), source).unwrap();
    git(&dir.0, &["add", "main.wi"]);
    git(&dir.0, &["commit", "-qm", "Baseline"]);
    o.base = git(&dir.0, &["rev-parse", "HEAD"]);
    p.protected_base = Some(o.base.clone());
    fs::write(dir.0.join("main.wi"), format!("@effects(no_io) {source}")).unwrap();
    assert_ne!(verify(&o, &p).unwrap().exit_code(), 0);
    assert_ne!(super::super::verify(&o).unwrap().exit_code(), 0);
}

#[test]
fn relative_io_contract_change_ordering() {
    for (a, b, expected) in [
        ("no_io", "no_io_except_callbacks", ContractChange::Weakened),
        (
            "no_io_except_callbacks",
            "no_io",
            ContractChange::Strengthened,
        ),
        (
            "no_io_except_callbacks",
            "no_alloc",
            ContractChange::Changed,
        ),
    ] {
        let a = [a.to_owned()].into_iter().collect();
        let b = [b.to_owned()].into_iter().collect();
        assert_eq!(contract_difference(&a, &b, 0, 0).change, expected);
    }
}

#[test]
fn verified_result_reports_and_policy() {
    let (dir, mut options, _) = fixture();
    let source = "@pure @verified fn f(x:i64)->i64 requires x>=0 && x<100 ensures result>=0 {return x*x+1;} fn main(){f(3);}";
    fs::write(dir.0.join("main.wi"), source).unwrap();
    git(&dir.0, &["add", "main.wi"]);
    git(&dir.0, &["commit", "-qm", "Verified baseline"]);
    options.base = resolve_base(&dir.0, "HEAD").unwrap();
    for (target, expected) in [
        (source.replace("x*x+1", "x*x+2"), "yes"),
        (source.replace("x*x+1", "1+x*x"), "none (proven equivalent)"),
    ] {
        fs::write(dir.0.join("main.wi"), target).unwrap();
        for fail in [false, true] {
            options.fail_on_result_change = fail;
            let report = super::super::verify(&options).unwrap();
            assert_eq!(
                report.exit_code(),
                i32::from(fail && expected == "yes"),
                "{report:?}"
            );
            let change = report
                .changes
                .iter()
                .find(|c| c.symbol.contains("::f#"))
                .unwrap();
            assert_eq!(change.result_change, Some(expected));
            assert_eq!(change.impacted_callers.is_empty(), expected != "yes");
            for explain in [false, true] {
                assert!(
                    report
                        .human(explain)
                        .contains(&format!("Result change: {expected}"))
                );
                if expected == "yes" {
                    assert!(report.human(explain).contains("new_result"));
                }
            }
            assert!(wire(change)["behavior"]["status"].is_string());
            let v4 = verify(
                &options,
                &Policy {
                    protected_base: Some(git(&dir.0, &["rev-parse", "HEAD"])),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(v4.exit_code(), report.exit_code(), "{v4:?}");
            assert!(
                v4.human_summary()
                    .contains(&format!("Result change: {expected}"))
            );
            assert_eq!(
                v4.changes
                    .iter()
                    .find(|c| c.symbol == "f")
                    .unwrap()
                    .behavior_equivalent,
                if expected == "yes" {
                    comparison::BehaviorEquivalence::Different
                } else {
                    comparison::BehaviorEquivalence::Proven
                }
            );
        }
    }
}

#[test]
fn verified_result_impact_keeps_independent_contract_and_rename_changes() {
    let (dir, mut options, _) = fixture();
    let source =
        "@pure @verified fn f(x:i64)->i64 requires x>=0 && x<100 {return x*2;} fn main(){f(3);}";
    fs::write(dir.0.join("main.wi"), source).unwrap();
    git(&dir.0, &["add", "main.wi"]);
    git(&dir.0, &["commit", "-qm", "Verified baseline"]);
    options.base = resolve_base(&dir.0, "HEAD").unwrap();
    for target in [
        source.replace("x*2", "x+x").replace("x>=0", "x>0"),
        source
            .replace("x*2", "x+x")
            .replace("{return", "ensures result>=0 {return"),
        source
            .replace("x*2", "x+x")
            .replace("@pure", "@effects(no_io) @pure"),
        source
            .replace("fn f", "fn renamed")
            .replace("f(3)", "renamed(3)")
            .replace("x*2", "x+x"),
    ] {
        fs::write(dir.0.join("main.wi"), target).unwrap();
        let report = super::super::verify(&options).unwrap();
        assert!(
            report
                .changes
                .iter()
                .any(|c| !c.impacted_callers.is_empty()),
            "{report:?}"
        );
    }
}

#[test]
fn verified_result_module_identity_is_not_a_short_name_match() {
    let (dir, mut options, _) = fixture();
    let helper = "@pure @verified pub fn f(x:i64)->i64 requires x>=0 && x<100 {return x*2;}";
    fs::write(dir.0.join("math.wi"), helper).unwrap();
    fs::write(
        dir.0.join("main.wi"),
        "import math; @pure @verified fn f()->i64 {return 9;} fn main(){math::f(3); f();}",
    )
    .unwrap();
    git(&dir.0, &["add", "main.wi", "math.wi"]);
    git(&dir.0, &["commit", "-qm", "Module baseline"]);
    options.base = resolve_base(&dir.0, "HEAD").unwrap();
    fs::write(dir.0.join("math.wi"), helper.replace("x*2", "x+x")).unwrap();
    let report = super::super::verify(&options).unwrap();
    let change = report
        .changes
        .iter()
        .find(|c| c.symbol.starts_with("math.wi::function::f#"))
        .unwrap();
    assert_eq!(
        change.result_change,
        Some("none (proven equivalent)"),
        "{report:?}"
    );
    assert!(change.impacted_callers.is_empty());
    assert!(
        !report
            .changes
            .iter()
            .any(|c| c.symbol.starts_with("main.wi::function::f#"))
    );
}
