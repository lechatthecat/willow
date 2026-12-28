#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

//! Exercise production initialization, which unit-test symbol contexts can mask.
use std::{fs, path::Path, process::Command};

#[test]
fn verify_edit_impacted_callers_cli() {
    let root = std::env::temp_dir().join(format!("willow-caller-cli-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.name", "Fixture"]);
    git(&root, &["config", "user.email", "fixture@example.invalid"]);
    let source = include_str!("../example/verify_edit_callers.wi");
    fs::write(root.join("main.wi"), source).unwrap();
    git(&root, &["add", "main.wi"]);
    git(&root, &["commit", "-qm", "Caller fixture"]);
    let base = git(&root, &["rev-parse", "HEAD"]);
    for (declaration, symbol, expected, recursive) in [
        (
            "fn plain(n: i64) -> i64 {",
            "function::plain#0",
            vec!["function::main#0"],
            false,
        ),
        (
            "fn direct(n: i64) -> i64 {",
            "function::direct#0",
            vec!["function::direct#0", "function::main#0"],
            true,
        ),
        (
            "fn left(n: i64) -> i64 {",
            "function::left#0",
            vec!["function::main#0", "function::right#0"],
            false,
        ),
        (
            "fn eval(self, n: i64) -> i64 {",
            "method::Pos::eval#0",
            vec!["function::main#0"],
            false,
        ),
    ] {
        fs::write(
            root.join("main.wi"),
            source.replacen(declaration, &format!("{declaration} println(n);"), 1),
        )
        .unwrap();
        for schema in ["v3", "v4"] {
            let mut command = Command::new(env!("CARGO_BIN_EXE_willow"));
            command
                .args(["verify-edit", "--root"])
                .arg(&root)
                .args(["--base", &base, "--schema", schema, "--format", "json"]);
            if schema == "v4" {
                command.args(["--protected-base", &base]);
            }
            let output = command.output().unwrap();
            // v4 deliberately reports recursive semantic dependencies as
            // incomplete proof evidence, while retaining the caller report.
            assert_eq!(
                output.status.code(),
                Some(if schema == "v4" { 3 } else { 0 }),
                "stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            if schema == "v4" {
                let uncertainty = report["summary"]["uncertainty"].as_array().unwrap();
                assert!(!uncertainty.is_empty());
                assert!(
                    uncertainty
                        .iter()
                        .all(|reason| reason == "recursive semantic dependency"),
                    "{uncertainty:?}"
                );
            }
            let changes = if schema == "v3" {
                &report["changes"]
            } else {
                &report["summary"]["effects"]["changes"]
            };
            let change = changes
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["symbol"] == format!("main.wi::{symbol}"))
                .unwrap();
            let expected: Vec<_> = expected
                .iter()
                .map(|name| format!("main.wi::{name}"))
                .collect();
            assert_eq!(change["impacted_callers"], serde_json::json!(expected));
            assert_eq!(change["recursive"], recursive);
        }
        let output = Command::new(env!("CARGO_BIN_EXE_willow"))
            .args(["verify-edit", "--root"])
            .arg(&root)
            .args(["--base", &base, "--format", "text", "--explain"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            text.matches("(recursive)").count(),
            usize::from(recursive),
            "{text}"
        );
    }
}

#[test]
fn verify_edit_forwarding_callers_cli() {
    for (label, source, owner, recursive) in [
        (
            "mutual",
            "class Pos { pub fn eval(self,n:i64) { if n>0 { self.other(n-1); } } pub fn other(self,n:i64) { self.eval(n); } } fn main() {}",
            "Pos",
            false,
        ),
        (
            "default",
            "interface I { fn eval(self,n:i64) { if n>0 { self.eval(n-1); } } } class C implements I {} fn main() { let c=new C(); c.eval(2); }",
            "I",
            true,
        ),
        (
            "interface",
            "interface I { fn eval(self,n:i64); } class Child implements I { pub fn eval(self,n:i64) { if n>0 { let b:I=self; b.eval(n-1); } } } fn main() { let c=new Child(); c.eval(2); }",
            "Child",
            true,
        ),
    ] {
        let root =
            std::env::temp_dir().join(format!("willow-forward-cli-{label}-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        git(&root, &["init", "-q"]);
        git(&root, &["config", "user.name", "Fixture"]);
        git(&root, &["config", "user.email", "fixture@example.invalid"]);
        fs::write(root.join("main.wi"), source).unwrap();
        git(&root, &["add", "main.wi"]);
        git(&root, &["commit", "-qm", "Forwarding fixture"]);
        let base = git(&root, &["rev-parse", "HEAD"]);
        fs::write(
            root.join("main.wi"),
            source.replace("if n>0", "println(n); if n>0"),
        )
        .unwrap();
        let run = |format| {
            let output = Command::new(env!("CARGO_BIN_EXE_willow"))
                .args(["verify-edit", "--root"])
                .arg(&root)
                .args([
                    "--base",
                    &base,
                    "--schema",
                    "v3",
                    "--format",
                    format,
                    "--explain",
                ])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap()
        };
        let report: serde_json::Value = serde_json::from_str(&run("json")).unwrap();
        let changes = report["changes"].as_array().unwrap();
        let source = format!("main.wi::method::{owner}::eval#0");
        let change = changes.iter().find(|c| c["symbol"] == source).unwrap();
        assert_eq!(change["recursive"], recursive);
        assert_eq!(
            change["impacted_callers"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|c| **c == source)
                .count(),
            usize::from(recursive)
        );
        let text = run("text");
        assert_eq!(
            text.matches("(recursive)").count(),
            usize::from(recursive),
            "{text}"
        );
        let mut summaries = 0;
        for c in changes {
            let forwarding = c["forwarding"].as_bool().unwrap();
            summaries += usize::from(forwarding);
            let symbol = c["symbol"].as_str().unwrap();
            let method = if symbol.contains("::other") {
                "other"
            } else {
                "eval"
            };
            let represented = format!("main.wi::method::{owner}::{method}#0");
            let callers = c["impacted_callers"].as_array().unwrap();
            if forwarding || !recursive {
                assert!(!callers.iter().any(|caller| *caller == represented), "{c}");
            }
            assert!(
                callers.iter().all(|caller| {
                    let name = caller.as_str().unwrap();
                    name == "main.wi::function::main#0"
                        || name.starts_with(&format!("main.wi::method::{owner}::"))
                }),
                "{c}"
            );
        }
        assert!(summaries > 0);
        assert_eq!(
            text.matches(" (forwarding summary):").count(),
            summaries,
            "{text}"
        );
    }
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
    String::from_utf8(output.stdout).unwrap().trim().into()
}
#[test]
fn contract_comparison_cli_initializes_checked_context_and_preserves_versions() {
    let root = std::env::temp_dir().join(format!("willow-contract-cli-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.name", "Fixture"]);
    git(&root, &["config", "user.email", "fixture@example.invalid"]);
    let source =
        "@pure @verified fn f(x:i64)->i64 requires x>=0 ensures result>=0 {return x;} fn main() {}";
    fs::write(root.join("main.wi"), source).unwrap();
    git(&root, &["add", "main.wi"]);
    git(&root, &["commit", "-qm", "Initial fixture"]);
    let commit = git(&root, &["rev-parse", "HEAD"]);
    let run = |extra: &[&str], expected: i32| {
        let o = Command::new(env!("CARGO_BIN_EXE_willow"))
            .args(["verify-edit", "--root"])
            .arg(&root)
            .args(["--base", &commit, "--format", "json"])
            .args(extra)
            .output()
            .unwrap();
        assert_eq!(
            o.status.code(),
            Some(expected),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&o.stdout).unwrap()
    };
    assert_eq!(run(&[], 0)["schema"], "willow.semantic-diff.v3");
    let r = run(&["--schema", "v4", "--protected-base", &commit], 0);
    assert_eq!(r["schema"], "willow.semantic-diff.v4");
    assert_eq!(r["changes"][0]["implementation_verified"], true);
    assert_eq!(r["changes"][0]["contract_preserved"], "PROVEN");
    assert_eq!(run(&["--schema", "v4"], 3)["status"], "incomplete");
    fs::write(
        root.join("main.wi"),
        source.replace("requires x>=0", "requires x>=10"),
    )
    .unwrap();
    assert_eq!(
        run(&["--schema", "v4", "--protected-base", &commit], 1)["changes"][0]["contract_preserved"],
        "NOT_PRESERVED"
    );
}

#[test]
fn contract_comparison_cli_protected_manifest_and_semantic_status() {
    let root =
        std::env::temp_dir().join(format!("willow-contract-policy-cli-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.name", "Fixture"]);
    git(&root, &["config", "user.email", "fixture@example.invalid"]);
    let source =
        "const LIMIT:i64=1; @pure fn f()->i64 ensures (result>=LIMIT) {return LIMIT;} fn main() {}";
    fs::write(root.join("main.wi"), source).unwrap();
    git(&root, &["add", "main.wi"]);
    git(&root, &["commit", "-qm", "Initial fixture"]);
    let run = |commit: &str, extra: &[&str], expected: i32| {
        let output = Command::new(env!("CARGO_BIN_EXE_willow"))
            .args(["verify-edit", "--root"])
            .arg(&root)
            .args([
                "--base",
                commit,
                "--protected-base",
                commit,
                "--schema",
                "v4",
                "--format",
                "json",
            ])
            .args(extra)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(expected),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let initial = git(&root, &["rev-parse", "HEAD"]);
    run(&initial, &["--write-contracts-lock"], 0);
    let lock = fs::read(root.join("contracts.lock")).unwrap();
    git(&root, &["add", "contracts.lock"]);
    git(&root, &["commit", "-qm", "Protect contract manifest"]);
    let protected = git(&root, &["rev-parse", "HEAD"]);
    let unchanged = run(&protected, &[], 0);
    assert_eq!(unchanged["summary"]["lock_manifest"]["change"], "unchanged");
    fs::remove_file(root.join("contracts.lock")).unwrap();
    let removed = run(&protected, &[], 1);
    assert_eq!(
        removed["summary"]["approval"]["approval_status"],
        "approval_required"
    );
    assert_eq!(
        removed["summary"]["approval"]["contract_status"],
        "contract_digest_unchanged"
    );
    assert_eq!(
        removed["summary"]["approval"]["semantic_dependencies_changed"],
        false
    );
    assert_eq!(removed["summary"]["lock_manifest"]["change"], "removed");
    assert_eq!(
        removed["summary"]["approval"]["binding"]["protected_lock_present"],
        true
    );
    assert_eq!(
        removed["summary"]["approval"]["binding"]["target_lock_present"],
        false
    );
    fs::write(root.join("contracts.lock"), &lock).unwrap();
    assert_eq!(
        run(&protected, &[], 0)["summary"]["approval"]["approval_status"],
        "not_required"
    );
    for (edited, dependency_changed) in [
        (source.replace("LIMIT:i64=1", "LIMIT:i64=2"), true),
        (source.replace("result>=LIMIT", "result==LIMIT"), false),
    ] {
        fs::write(root.join("main.wi"), edited).unwrap();
        fs::write(root.join("contracts.lock"), &lock).unwrap();
        // Repairing local consistency must not establish policy approval.
        run(&protected, &["--write-contracts-lock"], 3);
        let report = run(&protected, &[], 1);
        assert_eq!(
            report["summary"]["approval"]["contract_status"],
            "contract_changed"
        );
        assert_eq!(
            report["summary"]["approval"]["semantic_dependencies_changed"],
            dependency_changed
        );
        assert_eq!(
            report["summary"]["approval"]["approval_status"],
            "approval_required"
        );
        assert_eq!(report["summary"]["lock_manifest"]["change"], "unchanged");
        assert_eq!(report["changes"][0]["contract_preserved"], "PROVEN");
    }
}

#[test]
fn contract_repair_cli_exposes_evidence_and_rechecks_fixed_source() {
    let root = std::env::temp_dir().join(format!("willow-contract-repair-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.name", "Fixture"]);
    git(&root, &["config", "user.email", "fixture@example.invalid"]);
    let source = include_str!("../example/contract_repair.wi");
    fs::write(root.join("main.wi"), source).unwrap();
    git(&root, &["add", "main.wi"]);
    git(&root, &["commit", "-qm", "Initial fixture"]);
    let commit = git(&root, &["rev-parse", "HEAD"]);
    let check = |expected: bool| {
        let output = Command::new(env!("CARGO_BIN_EXE_willow"))
            .args(["check"])
            .arg(root.join("main.wi"))
            .env("WILLOW_VERIFICATION_DIR", root.join("artifacts"))
            .output()
            .unwrap();
        assert_eq!(
            output.status.success(),
            expected,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let run = |expected: i32, missing_solver: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_willow"));
        command
            .args(["verify-edit", "--root"])
            .arg(&root)
            .args([
                "--base",
                &commit,
                "--schema",
                "v4",
                "--protected-base",
                &commit,
                "--format",
                "json",
            ])
            .env("WILLOW_VERIFICATION_DIR", root.join("artifacts"));
        if missing_solver {
            command.env("WILLOW_Z3", root.join("missing-solver"));
        }
        let output = command.output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(expected),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    check(true);
    let initial = run(0, false);
    let base = &initial["summary"]["verification"]["target"][0];
    assert_eq!(base["status"], "PROVEN");
    assert_eq!(initial["summary"]["verification"]["source_path"], "main.wi");
    fs::write(
        root.join("main.wi"),
        source.replace("if x < 0 { return 0; }", ""),
    )
    .unwrap();
    check(false);
    let broken = run(1, false);
    let evidence = &broken["summary"]["verification"]["target"][0];
    assert_eq!(evidence["schema"], "willow.verification.v1");
    assert_eq!(evidence["status"], "COUNTEREXAMPLE");
    assert_eq!(evidence["declaration_id"], base["declaration_id"]);
    assert_eq!(evidence["contract_digest"], base["contract_digest"]);
    let symbol = evidence["input_symbols"]
        .as_object()
        .unwrap()
        .iter()
        .find(|(_, name)| *name == "x")
        .unwrap()
        .0;
    let obligation = evidence["obligations"].as_array().unwrap().last().unwrap();
    assert_eq!(obligation["kind"], "ensures truth");
    assert!(
        obligation["counterexample_candidate"]
            .as_str()
            .unwrap()
            .contains(symbol)
    );
    assert_eq!(
        obligation["presentation"]["schema"],
        "willow.verification.presentation.v1"
    );
    assert_eq!(obligation["presentation"]["evidence"], "CANDIDATE");
    assert_eq!(obligation["presentation"]["inputs"][0]["name"], "x");
    assert_eq!(obligation["presentation"]["inputs"][0]["value"], "-1");
    assert!(!obligation["presentation"]["location"].is_null());
    assert_eq!(
        evidence["specification_provenance"]["approval_status"],
        "UNVERIFIED"
    );
    for field in [
        "location",
        "analyzer_version",
        "solver_version",
        "verified_scope",
        "dependencies",
        "contract",
    ] {
        assert!(!evidence[field].is_null(), "{field}");
    }
    let unknown = run(3, true);
    let evidence = &unknown["summary"]["verification"]["target"][0];
    assert_eq!(evidence["status"], "UNKNOWN");
    assert!(!evidence["unknown_reasons"].as_array().unwrap().is_empty());
    assert_eq!(evidence["declaration_id"], base["declaration_id"]);
    fs::write(root.join("main.wi"), source).unwrap();
    check(true);
    assert_eq!(run(0, false)["changes"][0]["implementation_verified"], true);
    // A replacement contract can prove the faulty body but still needs independent approval.
    fs::write(
        root.join("main.wi"),
        source
            .replace("if x < 0 { return 0; }", "")
            .replace("result >= 0", "result == x"),
    )
    .unwrap();
    check(true);
    let changed = run(1, false);
    assert_eq!(
        changed["summary"]["approval"]["approval_status"],
        "approval_required"
    );
    assert_eq!(
        changed["summary"]["approval"]["specification_provenance"],
        "UNVERIFIED"
    );
    assert_eq!(changed["changes"][0]["contract_preserved"], "NOT_PRESERVED");
    assert_eq!(
        changed["changes"][0]["input_symbols"]["cmp0_return"],
        "result"
    );
    assert!(
        changed["changes"][0]["obligations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["counterexample_candidate"].is_string())
    );
}

#[test]
fn contract_comparison_cli_immutable_data_and_quantified_lock() {
    let root = std::env::temp_dir().join(format!(
        "willow-immutable-contract-cli-{}",
        std::process::id()
    ));
    fs::create_dir(&root).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.name", "Fixture"]);
    git(&root, &["config", "user.email", "fixture@example.invalid"]);
    let source = "class Limit {pub value:i64;} enum Value { Present(i64), Empty } @pure @verified fn first(a:FrozenArray<i64>, limit:Limit)->i64 requires a.len()>0 requires forall(0,a.len(),|i:i64| a[i]>=limit.value) ensures result>=limit.value {return a[0];} @pure @verified fn decode(v:Value)->i64 ensures result==match v {Value::Present(x)=>x,Value::Empty=>0} {return match v {Value::Present(x)=>x,Value::Empty=>0};} fn main() {}";
    fs::write(root.join("main.wi"), source).unwrap();
    git(&root, &["add", "main.wi"]);
    git(
        &root,
        &["commit", "-qm", "Initial immutable contract fixture"],
    );
    let initial = git(&root, &["rev-parse", "HEAD"]);
    let run = |base: &str, write: bool, expected: i32| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_willow"));
        cmd.args(["verify-edit", "--root"]).arg(&root).args([
            "--base",
            base,
            "--protected-base",
            base,
            "--schema",
            "v4",
            "--format",
            "json",
        ]);
        if write {
            cmd.arg("--write-contracts-lock");
        }
        let output = cmd.output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(expected),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let generated = run(&initial, true, 0);
    assert!(
        generated["changes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["contract_preserved"] == "PROVEN"),
        "{generated}"
    );
    let lock = fs::read(root.join("contracts.lock")).unwrap();
    git(&root, &["add", "contracts.lock"]);
    git(&root, &["commit", "-qm", "Protect immutable contracts"]);
    let protected = git(&root, &["rev-parse", "HEAD"]);
    let unchanged = run(&protected, false, 0);
    assert_eq!(unchanged["summary"]["lock_manifest"]["change"], "unchanged");
    fs::write(
        root.join("main.wi"),
        source.replace("ensures result>=limit.value", "ensures true"),
    )
    .unwrap();
    let changed = run(&protected, false, 3);
    assert!(
        changed["changes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["contract_preserved"] == "NOT_PRESERVED"),
        "{changed}"
    );
    fs::write(
        root.join("main.wi"),
        source.replace("pub value:i64;", "pub value:i64; pub label:bool;"),
    )
    .unwrap();
    let changed = run(&protected, false, 3);
    assert_eq!(
        changed["summary"]["approval"]["semantic_dependencies_changed"], true,
        "{changed}"
    );
    assert_eq!(fs::read(root.join("contracts.lock")).unwrap(), lock);
}

#[test]
fn io_contract_verify_edit_reports_new_external_effect() {
    let root = std::env::temp_dir().join(format!("willow-io-diff-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.name", "Fixture"]);
    git(&root, &["config", "user.email", "fixture@example.invalid"]);
    fs::write(root.join("main.wi"), "fn leaf() {} fn main() { leaf(); }").unwrap();
    git(&root, &["add", "main.wi"]);
    git(&root, &["commit", "-qm", "Initial fixture"]);
    let base = git(&root, &["rev-parse", "HEAD"]);
    fs::write(
        root.join("main.wi"),
        "fn leaf() { println(1); } fn main() { leaf(); }",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_willow"))
        .args(["verify-edit", "--root"])
        .arg(&root)
        .args(["--base", &base, "--format", "json"])
        .output()
        .unwrap();
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        result["changes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|change| change["effects"]["added"]
                .as_array()
                .is_some_and(|effects| effects.iter().any(|effect| effect == "may-io"))),
        "{result}"
    );
}

#[test]
fn verify_edit_panic_allocation_contract_changes() {
    let root = std::env::temp_dir().join(format!("willow-effect-changes-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.name", "Fixture"]);
    git(&root, &["config", "user.email", "fixture@example.invalid"]);
    for (before, after, change) in [
        ("", "no_panic", "added"),
        ("no_panic", "", "removed"),
        ("", "no_alloc", "added"),
        ("no_alloc", "", "removed"),
        ("no_panic", "no_panic,no_alloc", "strengthened"),
        ("no_alloc", "no_panic,no_alloc", "strengthened"),
        ("no_panic,no_alloc", "no_panic", "weakened"),
        ("no_panic,no_alloc", "no_alloc", "weakened"),
    ] {
        let source = |c: &str| {
            format!(
                "{} fn f() {{ {} }} fn main() {{}}",
                if c.is_empty() {
                    String::new()
                } else {
                    format!("@effects({c})")
                },
                if !before.contains("no_panic") && !after.contains("no_panic") {
                    "i64::abs(-3); i64::clamp(3,0,9); f64::clamp(3.0,0.0,9.0);"
                } else {
                    ""
                }
            )
        };
        fs::write(root.join("main.wi"), source(before)).unwrap();
        git(&root, &["add", "main.wi"]);
        let staged_files = git(&root, &["diff", "--cached", "--name-only"]);
        if !staged_files.is_empty() {
            assert_eq!(staged_files, "main.wi");
            let staged = git(&root, &["diff", "--cached"]);
            assert!(staged.contains("fn f()"));
            git(&root, &["commit", "-qm", "Contract baseline"]);
        }
        fs::write(root.join("main.wi"), source(after)).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_willow"))
            .args(["verify-edit", "--root"])
            .arg(&root)
            .args(["--base", "HEAD", "--format", "json"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(
            result["changes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["contract"]["change"] == change),
            "{before} -> {after}: {result}"
        );
    }
}

#[test]
fn modular_verification_cli_dependency_changes_and_unknown_exit() {
    let root = std::env::temp_dir().join(format!(
        "willow-modular-contract-cli-{}",
        std::process::id()
    ));
    fs::create_dir(&root).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.name", "Fixture"]);
    git(&root, &["config", "user.email", "fixture@example.invalid"]);
    for file in ["main.wi", "bounds.wi", "arithmetic.wi"] {
        fs::copy(
            Path::new("example/modular_verification").join(file),
            root.join(file),
        )
        .unwrap();
    }
    git(&root, &["add", "main.wi", "bounds.wi", "arithmetic.wi"]);
    git(&root, &["commit", "-qm", "Modular example"]);
    let base = git(&root, &["rev-parse", "HEAD"]);
    let run = |expected| {
        let output = Command::new(env!("CARGO_BIN_EXE_willow"))
            .args(["verify-edit", "--root"])
            .arg(&root)
            .args([
                "--base",
                &base,
                "--protected-base",
                &base,
                "--schema",
                "v4",
                "--format",
                "json",
            ])
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(expected),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let same = run(0);
    assert!(
        same["changes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["verification"]["target"] == "PROVEN")
            .count()
            >= 2
    );
    let bounds = fs::read_to_string(root.join("bounds.wi")).unwrap();
    fs::write(root.join("bounds.wi"), bounds.replace("x >= 0", "x > 0")).unwrap();
    let changed = run(1);
    assert!(
        changed["changes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["symbol"] == "twice" && r["proof_dependencies_changed"] == true)
    );
    fs::write(
        root.join("bounds.wi"),
        "@pure pub fn small(x:i64)->bool {return small(x);}",
    )
    .unwrap();
    let unknown = run(3);
    assert_eq!(unknown["status"], "incomplete");
    assert!(
        unknown["summary"]["verification"]["target"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["status"] == "UNKNOWN")
    );
}

#[test]
fn modular_verification_cli_unchanged_opaque_helpers_preserve_contracts() {
    let root =
        std::env::temp_dir().join(format!("willow-opaque-helper-cli-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.name", "Fixture"]);
    git(&root, &["config", "user.email", "fixture@example.invalid"]);
    let module = "@pure fn a(x:i64)->bool {return x>=0;} @pure fn b(x:i64)->bool {return x<=10;} @pure @verified pub fn helper(x:i64)->bool {return a(x) && b(x);} @pure @verified pub fn positive(x:i64)->bool {return x>=0;} @pure @verified pub fn bounded(x:i64)->i64 ensures result>=0 {return 1;}";
    fs::write(root.join("math.wi"), module).unwrap();
    fs::write(root.join("main.wi"), "import math; @pure @verified fn caller(x:i64)->i64 requires math::positive(x) ensures result==x {return x;} @pure @verified fn bounded(x:i64)->i64 requires math::bounded(x)>0 ensures result==x {return x;} @pure @verified fn reordered(x:i64)->i64 requires math::helper(x) ensures result==x {return x;} fn main() {}").unwrap();
    git(&root, &["add", "main.wi", "math.wi"]);
    git(&root, &["commit", "-qm", "Opaque helper contracts"]);
    let base = git(&root, &["rev-parse", "HEAD"]);
    let run = |expected| {
        let output = Command::new(env!("CARGO_BIN_EXE_willow"))
            .args(["verify-edit", "--root"])
            .arg(&root)
            .args([
                "--base",
                &base,
                "--protected-base",
                &base,
                "--schema",
                "v4",
                "--format",
                "json",
            ])
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(expected),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let same = run(0);
    for caller in ["caller", "bounded", "reordered"] {
        let change = same["changes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["symbol"] == caller)
            .unwrap();
        assert_eq!(change["contract_preserved"], "PROVEN");
        assert_eq!(change["implementation_verified"], true);
        assert_eq!(change["proof_dependencies_changed"], false);
    }
    let swapped = module.replace(
        "@pure fn a(x:i64)->bool {return x>=0;} @pure fn b(x:i64)->bool {return x<=10;}",
        "@pure fn b(x:i64)->bool {return x<=10;} @pure fn a(x:i64)->bool {return x>=0;}",
    );
    fs::write(root.join("math.wi"), swapped).unwrap();
    let reordered = run(0);
    for change in reordered["changes"].as_array().unwrap() {
        assert_eq!(change["contract_preserved"], "PROVEN", "{change}");
        assert_eq!(change["proof_dependencies_changed"], false, "{change}");
    }
    assert_eq!(
        reordered["summary"]["proof_cache"]["misses"],
        same["summary"]["proof_cache"]["misses"]
    );
    assert_eq!(
        reordered["summary"]["proof_cache"]["hits"],
        same["summary"]["proof_cache"]["hits"]
    );
    // Same contracts cannot justify coupling different implementations.
    fs::write(root.join("math.wi"), module.replace("x>=0", "x>0")).unwrap();
    let changed = run(1);
    let caller = changed["changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["symbol"] == "caller")
        .unwrap();
    assert_eq!(caller["contract_preserved"], "NOT_PRESERVED");
    assert_eq!(caller["proof_dependencies_changed"], true);
}

#[test]
fn purity_spelling_verify_edit_and_protected_lock_are_equivalent() {
    let root = std::env::temp_dir().join(format!("willow-purity-spelling-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.name", "Fixture"]);
    git(&root, &["config", "user.email", "fixture@example.invalid"]);
    let source = "@pure fn helper(x:i64)->i64 ensures result==x {return x;} @pure @verified fn f(x:i64)->i64 ensures result==x {return helper(x);} fn main() {}";
    fs::write(root.join("main.wi"), source).unwrap();
    git(&root, &["add", "main.wi"]);
    git(&root, &["commit", "-qm", "Initial fixture"]);
    let initial = git(&root, &["rev-parse", "HEAD"]);
    let run = |base: &str, write: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_willow"));
        cmd.args(["verify-edit", "--root"]).arg(&root).args([
            "--base",
            base,
            "--protected-base",
            base,
            "--schema",
            "v4",
            "--format",
            "json",
        ]);
        if write {
            cmd.arg("--write-contracts-lock");
        }
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    run(&initial, true);
    let lock = fs::read(root.join("contracts.lock")).unwrap();
    git(&root, &["add", "contracts.lock"]);
    git(&root, &["commit", "-qm", "Protect contracts"]);
    let protected = git(&root, &["rev-parse", "HEAD"]);
    for spelling in ["@effects(pure)", "@pure @effects(pure, pure)"] {
        for implied in [false, true] {
            let candidate = if implied {
                source.replace("@pure @verified", "@verified")
            } else {
                source.into()
            };
            fs::write(root.join("main.wi"), candidate.replace("@pure", spelling)).unwrap();
            let report = run(&protected, true);
            assert_eq!(
                report["summary"]["lock_manifest"]["change"], "unchanged",
                "{report}"
            );
            assert_eq!(
                report["summary"]["approval"]["contract_status"], "contract_digest_unchanged",
                "{report}"
            );
            for change in report["changes"].as_array().unwrap() {
                assert_eq!(change["contract_preserved"], "PROVEN", "{change}");
            }
            assert_eq!(fs::read(root.join("contracts.lock")).unwrap(), lock);
        }
    }
}

#[test]
fn verify_edit_source_location_ranges_cli() {
    let root = std::env::temp_dir().join(format!("willow-location-cli-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.name", "Fixture"]);
    git(&root, &["config", "user.email", "fixture@example.invalid"]);
    // Keep Git from normalizing the captured CRLF bytes on any host.
    git(&root, &["config", "core.autocrlf", "false"]);
    for newline in ["\n", "\r\n"] {
        for (source, expected, effect, span_text) in [
            (
                "// 日本\nfn main() {\n    println(1);\n}\n",
                "main.wi:3:5-12",
                "may-io",
                "println",
            ),
            (
                include_str!("../example/verify_edit_locations.wi"),
                "main.wi:3:13-4:8",
                "may-allocate",
                "\"first\nsecond\"",
            ),
        ] {
            let source = source.replace('\n', newline);
            fs::write(root.join("main.wi"), "fn main() {}\n").unwrap();
            git(&root, &["add", "main.wi"]);
            git(&root, &["commit", "--allow-empty", "-qm", "No effects"]);
            let empty_base = git(&root, &["rev-parse", "HEAD"]);
            fs::write(root.join("main.wi"), &source).unwrap();
            for removed in [false, true] {
                let base = if removed {
                    git(&root, &["add", "main.wi"]);
                    git(&root, &["commit", "-qm", "Effect evidence"]);
                    let base = git(&root, &["rev-parse", "HEAD"]);
                    fs::write(
                        root.join("main.wi"),
                        "// relocated target\n\n\nfn main() {}\n",
                    )
                    .unwrap();
                    base
                } else {
                    empty_base.clone()
                };
                for format in ["text", "json"] {
                    let output = Command::new(env!("CARGO_BIN_EXE_willow"))
                        .args(["verify-edit", "--root"])
                        .arg(&root)
                        .args(["--base", &base, "--format", format, "--explain"])
                        .output()
                        .unwrap();
                    assert!(
                        output.status.success(),
                        "stdout={} stderr={}",
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr)
                    );
                    let text = String::from_utf8(output.stdout).unwrap();
                    if format == "text" {
                        assert!(text.contains(&format!("    {expected}\n")), "{text}");
                        assert!(!text.contains("source location unavailable"), "{text}");
                        assert!(
                            text.contains(if removed {
                                "cause: base "
                            } else {
                                "cause: target "
                            }),
                            "{text}"
                        );
                    } else {
                        let report: serde_json::Value = serde_json::from_str(&text).unwrap();
                        let causes = report["changes"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .flat_map(|change| change["cause"].as_array().unwrap());
                        let location = causes
                            .filter(|cause| {
                                cause["effect"]
                                    .as_array()
                                    .unwrap()
                                    .iter()
                                    .any(|name| name == effect)
                            })
                            .find_map(|cause| {
                                cause.get("location").filter(|location| !location.is_null())
                            })
                            .unwrap();
                        let start = location["start"].as_u64().unwrap() as usize;
                        let end = location["end"].as_u64().unwrap() as usize;
                        assert_eq!(&source[start..end], span_text.replace('\n', newline));
                        assert!(
                            location.get("line").is_none(),
                            "wire schema must retain raw offsets"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn verify_edit_concise_text_budgets_preserve_status_and_full_reports() {
    let root = std::env::temp_dir().join(format!("willow-concise-verify-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.name", "Fixture"]);
    git(&root, &["config", "user.email", "fixture@example.invalid"]);
    let source =
        "@pure @verified fn f(x:i64)->i64 requires x>=0 ensures result>=0 {return x;} fn main() {}";
    fs::write(root.join("main.wi"), source).unwrap();
    git(&root, &["add", "main.wi"]);
    git(&root, &["commit", "-qm", "Fixture"]);
    let commit = git(&root, &["rev-parse", "HEAD"]);
    for state in ["unchanged", "violation", "incomplete"] {
        fs::write(
            root.join("main.wi"),
            if state == "violation" {
                source.replace("requires x>=0", "requires x>=10")
            } else {
                source.into()
            },
        )
        .unwrap();
        for schema in ["v3", "v4"] {
            let run = |flags: &[&str]| {
                let mut command = Command::new(env!("CARGO_BIN_EXE_willow"));
                command.current_dir(&root).args([
                    "verify-edit",
                    "--base",
                    &commit,
                    "--schema",
                    schema,
                ]);
                if schema == "v4" && state != "incomplete" {
                    command.args(["--protected-base", &commit]);
                }
                command.args(flags).output().unwrap()
            };
            let compact = run(&[]);
            let explicit_text = run(&["--format", "text"]);
            assert_eq!(compact.stdout, explicit_text.stdout);
            let json = run(&["--format", "json"]);
            let explained = run(&["--explain"]);
            let explained_json = run(&["--format", "json", "--explain"]);
            assert_eq!(compact.status.code(), json.status.code());
            assert_eq!(compact.status.code(), explained.status.code());
            assert_eq!(json.stdout, explained_json.stdout);
            let report: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
            assert_eq!(report["schema"], format!("willow.semantic-diff.{schema}"));
            let text = String::from_utf8(compact.stdout).unwrap();
            assert!(
                text.len() < 900,
                "{state}/{schema}: {} bytes: {text}",
                text.len()
            );
            assert!(text.split_whitespace().count() < 110, "{text}");
            assert!(text.contains(report["status"].as_str().unwrap()));
            assert!(text.contains("--explain"));
            assert!(!text.contains("digest"), "{text}");
            assert!(text.len() < explained.stdout.len());
            if schema == "v4" {
                let full: serde_json::Value = serde_json::from_slice(&explained.stdout).unwrap();
                assert_eq!(full, report);
                if state != "incomplete" {
                    let approval = &report["summary"]["approval"];
                    assert!(
                        text.contains(&format!(
                            "Approval: {}; specification provenance: {}",
                            approval["approval_status"].as_str().unwrap(),
                            approval["specification_provenance"].as_str().unwrap()
                        )),
                        "{text}"
                    );
                }
                let expected = match state {
                    "violation" => 1,
                    "incomplete" => 3,
                    _ => 0,
                };
                assert_eq!(compact.status.code(), Some(expected), "{text}");
                if state == "violation" {
                    assert!(text.contains("NOT_PRESERVED"), "{text}");
                }
                if state == "incomplete" {
                    assert!(text.contains("Incomplete:"), "{text}");
                }
            }
        }
    }
}
