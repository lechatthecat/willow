#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

//! Deterministic default-cache policy and separate-process semantic guarantees.
//! Synthetic admitted policies exercise restoration, not performance admission.
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    time::SystemTime,
};

const SOURCE: &str = "fn first() -> i64 { return 1; } fn second() -> i64 { return first(); } fn main() { println(second()); }";

struct Fixture(PathBuf);
impl Fixture {
    fn new(source: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "willow-automatic-cache-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let fixture = Self(fs::canonicalize(root).unwrap());
        fixture.write(source);
        fixture
    }
    fn write(&self, source: &str) {
        fs::write(self.0.join("main.wi"), source).unwrap();
    }
    fn cache(&self) -> PathBuf {
        self.0.join("cache")
    }
    fn command(&self, args: &[&str], setting: Option<&str>) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_willow"));
        command
            .current_dir(&self.0)
            .args(args)
            .env_remove("WILLOW_QUERY_CACHE")
            // Exercise disk persistence and corruption independently of the live owner.
            .env("WILLOW_COMPILER_OWNER", "0")
            .env("WILLOW_QUERY_CACHE_STATS", "1")
            .env("WILLOW_QUERY_CACHE_DIR", self.cache())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(setting) = setting {
            command.env("WILLOW_QUERY_CACHE", setting);
        }
        command
    }
    fn run(&self, args: &[&str], setting: Option<&str>) -> Output {
        self.command(args, setting).output().unwrap()
    }
    fn admitted(&self) {
        let seed = self.run(&["check", "main.wi"], Some("1"));
        success(&seed);
        self.admit_current_snapshot();
    }
    fn admit_current_snapshot(&self) {
        let bytes = fs::read(self.cache().join("analysis.cache")).unwrap();
        // Calibration is deliberately fixture-controlled. No timing result or
        // claim about profitable reuse follows from this policy.
        let snapshot: Value = serde_json::from_slice(&bytes[65..]).unwrap();
        let entry = snapshot["admission"]["sources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|input| input["file"] == 0)
            .unwrap()["source"]
            .as_array()
            .unwrap()
            .iter()
            .map(|byte| format!("{:02x}", byte.as_u64().unwrap()))
            .collect::<String>();
        let policy = json!({
            "entry": entry,
            "admitted": true,
            "checksum": std::str::from_utf8(&bytes[..64]).unwrap(),
            "clean_us": 10,
            "creation_us": 1,
            "warm_check_us": 1,
            "warm_analysis_us": 1,
            "discovery": "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a",
        });
        fs::write(
            self.cache().join("admission.json"),
            serde_json::to_vec(&policy).unwrap(),
        )
        .unwrap();
    }
    fn parity(&self, args: &[&str], expected: Option<(bool, u64)>) -> Output {
        let before = inventory(&self.cache());
        let automatic = self.run(args, None);
        let clean = self.run(args, Some("0"));
        assert_output_eq(&automatic, &clean);
        assert_eq!(inventory(&self.cache()), before, "cache was rewritten");
        if let Some((loaded, checks)) = expected {
            let observed = statistics(&automatic);
            assert_eq!(
                observed.len(),
                1,
                "{args:?}: {observed:?}; stderr={}; stdout={}",
                String::from_utf8_lossy(&automatic.stderr),
                String::from_utf8_lossy(&automatic.stdout)
            );
            assert_eq!(observed[0]["loaded"], loaded, "{observed:?}");
            assert_eq!(observed[0]["typechecks"], checks, "{observed:?}");
        }
        automatic
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn success(output: &Output) {
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
fn diagnostics(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter(|line| {
            !line.starts_with("willow-query-cache ")
                && !line.starts_with("willow-verification-phase ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}
fn assert_output_eq(automatic: &Output, clean: &Output) {
    assert_eq!(automatic.status.code(), clean.status.code());
    // Protocol streams identify each independent invocation with a fresh ID.
    // Compare every event, sequence number and payload after removing only
    // that transport identity; direct command output stays byte-for-byte.
    let events = |output: &Output| {
        let mut events = String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        if events.is_empty() || !events.iter().all(|event| event.get("event").is_some()) {
            return None;
        }
        for event in &mut events {
            event.as_object_mut()?.remove("stream_id");
        }
        Some(events)
    };
    match (events(automatic), events(clean)) {
        (Some(automatic), Some(clean)) => assert_eq!(automatic, clean),
        _ => assert_eq!(automatic.stdout, clean.stdout),
    }
    assert_eq!(diagnostics(automatic), diagnostics(clean));
}
fn statistics(output: &Output) -> Vec<Value> {
    let values: Vec<Value> = String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter_map(|line| line.strip_prefix("willow-query-cache "))
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let observed: Vec<_> = values
        .iter()
        .filter(|value| value.get("loaded").is_some())
        .cloned()
        .collect();
    if !observed.is_empty() {
        return observed;
    }
    values
        .iter()
        .filter(|value| value["completed_check"] == true)
        .map(|value| {
            assert_eq!(value["cache_restoration"]["semantic_records"], 0);
            assert_eq!(value["semantic_analysis"]["queries"], 0);
            json!({"loaded":true, "typechecks":0})
        })
        .collect()
}
fn inventory(root: &Path) -> BTreeMap<PathBuf, (Vec<u8>, SystemTime)> {
    let mut files = BTreeMap::new();
    if !root.exists() {
        return files;
    }
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        let metadata = fs::metadata(&path).unwrap();
        if metadata.is_dir() {
            files.extend(inventory(&path));
        } else {
            let bytes = fs::read(&path).unwrap();
            files.insert(path, (bytes, metadata.modified().unwrap()));
        }
    }
    files
}

#[test]
fn automatic_cache_initial_population_and_opt_out_bound_storage() {
    let fixture = Fixture::new(&format!("import std::collections::Array;\n{SOURCE}"));
    let clean = fixture.run(&["check", "main.wi"], Some("0"));
    success(&clean);
    assert!(!fixture.cache().exists());
    let initial = fixture.run(&["check", "main.wi"], None);
    success(&initial);
    assert_output_eq(&initial, &clean);
    let certificate = fs::read(fixture.cache().join("completed-check.json")).unwrap();
    let completed: Value = serde_json::from_slice(&certificate[65..]).unwrap();
    assert!(completed["observations"]["sources"].is_object());
    let saved = inventory(&fixture.cache());
    assert_eq!(saved.len(), 4);
    for setting in [None, Some(""), Some("true"), Some("2"), Some("0")] {
        let output = fixture.run(&["check", "main.wi"], setting);
        success(&output);
        assert_output_eq(&output, &clean);
        assert_eq!(inventory(&fixture.cache()), saved);
    }
    // New entries replace the fixed cache slots; generations never accumulate.
    for index in 0..8 {
        let name = format!("entry{index}.wi");
        fs::write(fixture.0.join(&name), SOURCE).unwrap();
        let output = fixture.run(&["check", &name], None);
        success(&output);
        assert!(!statistics(&output).iter().any(|s| s["loaded"] == true));
        let current = inventory(&fixture.cache());
        assert_eq!(
            current.keys().collect::<Vec<_>>(),
            saved.keys().collect::<Vec<_>>()
        );
        assert!(
            current
                .values()
                .map(|(bytes, _)| bytes.len())
                .sum::<usize>()
                <= saved.values().map(|(bytes, _)| bytes.len()).sum::<usize>() * 2
        );
    }
}

#[test]
fn automatic_cache_admitted_queries_restore_zero_checks_and_warnings() {
    let fixture = Fixture::new(&format!("import std::collections::Array;\n{SOURCE}"));
    fixture.admitted();
    for kind in ["refs", "effects", "impact", "symbol", "type"] {
        let output = fixture.parity(
            &[
                kind,
                "first",
                "--source",
                "main.wi",
                "--format",
                "json",
                "--warnings",
            ],
            Some((true, 0)),
        );
        success(&output);
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["diagnostics"]["warnings"], 1);
    }
    success(&fixture.parity(&["check", "main.wi"], Some((true, 0))));
}

#[test]
fn automatic_cache_cold_queries_never_create_a_cache() {
    let fixture = Fixture::new(SOURCE);
    for kind in ["refs", "effects", "impact", "symbol", "type"] {
        success(&fixture.parity(
            &[kind, "first", "--source", "main.wi", "--format", "json"],
            Some((false, 3)),
        ));
        assert!(!fixture.cache().exists());
    }
}

#[test]
fn automatic_cache_edits_configuration_deletions_and_revert_match_clean() {
    let source = format!(
        "import helper;\n{}",
        SOURCE.replace("return 1;", "return helper::value();")
    );
    let fixture = Fixture::new(&source);
    let helper = fixture.0.join("helper.wi");
    let original_helper = "pub fn value() -> i64 { return 1; }";
    fs::write(&helper, original_helper).unwrap();
    fixture.admitted();
    let args = ["refs", "first", "--source", "main.wi", "--format", "json"];
    fixture.parity(&args, Some((true, 0)));
    for changed in [
        source.replace("helper::value()", "helper::value() + 1"),
        source.replace("first() -> i64", "first() -> bool"),
        source.replace("helper::value()", "missing"),
        source.replace("helper::value()", "@"),
        source.replace("import helper;", ""),
    ] {
        fixture.write(&changed);
        let output = fixture.parity(&args, None);
        assert!(!statistics(&output).iter().any(|s| s["loaded"] == true));
    }
    fixture.write(&source);
    fs::write(&helper, original_helper.replace("return 1;", "return 2;")).unwrap();
    fixture.parity(&args, Some((false, 4)));
    fs::write(&helper, original_helper).unwrap();
    for name in ["project.toml", "project.lock"] {
        let path = fixture.0.join(name);
        fs::write(&path, "# changed configuration\n").unwrap();
        let output = fixture.parity(&args, None);
        assert!(!statistics(&output).iter().any(|s| s["loaded"] == true));
        fs::remove_file(path).unwrap();
    }
    fs::rename(&helper, fixture.0.join("renamed.wi")).unwrap();
    let output = fixture.parity(&args, None);
    assert!(!statistics(&output).iter().any(|s| s["loaded"] == true));
    fs::rename(fixture.0.join("renamed.wi"), &helper).unwrap();
    fs::remove_file(&helper).unwrap();
    fixture.parity(&args, None);
    fs::write(&helper, original_helper).unwrap();
    // Returning to the exact original revision uses its retained snapshot.
    fixture.parity(&args, Some((true, 0)));
}

#[test]
fn automatic_cache_positive_invalidation_does_not_scan_old_bodies() {
    for count in [8, 64, 256] {
        let source = format!(
            "import helper;\n{}\n{}",
            SOURCE.replace("return 1;", "return helper::value();"),
            (0..count)
                .map(|i| format!("fn caller{i}() -> i64 {{ return first(); }}\n"))
                .collect::<String>()
        );
        let fixture = Fixture::new(&source);
        let helper = fixture.0.join("helper.wi");
        let dependency = "pub fn value() -> i64 { return 1; }";
        fs::write(&helper, dependency).unwrap();
        fixture.admitted();
        let policy_bytes = fs::metadata(fixture.cache().join("admission.json"))
            .unwrap()
            .len();
        success(&fixture.parity(
            &["refs", "main", "--source", "main.wi", "--format", "json"],
            Some((true, 0)),
        ));
        for changed in [
            source.replace("return helper::value();", "return helper::value() + 1;"),
            source.replace("caller0()", "caller0(x: i64)"),
            "fn main() {}".to_owned(),
        ] {
            fixture.write(&changed);
            for _ in 0..3 {
                let output = fixture.parity(
                    &["refs", "main", "--source", "main.wi", "--format", "json"],
                    None,
                );
                success(&output);
                let stats = &statistics(&output)[0];
                assert_eq!(stats["loaded"], false);
                let work = &stats["restore_work"];
                assert_eq!(work["admission_bytes"], policy_bytes);
                assert_eq!(work["validated_sources"], 0);
                assert_eq!(work["validated_owners"], 0);
                assert_eq!(work["payload_loads"], 0);
                assert_eq!(work["current_source_bytes"], changed.len());
            }
        }
        fixture.write(&source);
        fs::write(&helper, dependency.replace("return 1;", "return 2;")).unwrap();
        for _ in 0..3 {
            let output = fixture.parity(
                &["refs", "main", "--source", "main.wi", "--format", "json"],
                None,
            );
            success(&output);
            let stats = &statistics(&output)[0];
            assert_eq!(stats["loaded"], false);
            let work = &stats["restore_work"];
            assert!(work["admission_bytes"].as_u64().unwrap() <= policy_bytes + 4096);
            assert_eq!(work["validated_sources"], 2);
            assert_eq!(work["validated_owners"], 0);
            assert_eq!(work["payload_loads"], 0);
        }
        fs::write(&helper, dependency).unwrap();
        fs::write(fixture.0.join("project.lock"), "# configuration changed\n").unwrap();
        for _ in 0..3 {
            let output = fixture.parity(
                &["refs", "main", "--source", "main.wi", "--format", "json"],
                None,
            );
            success(&output);
            let stats = &statistics(&output)[0];
            assert_eq!(stats["loaded"], false);
            let work = &stats["restore_work"];
            assert!(work["admission_bytes"].as_u64().unwrap() <= policy_bytes + 4096);
            assert_eq!(work["validated_owners"], 0);
            assert_eq!(work["payload_loads"], 0);
        }
        fs::remove_file(fixture.0.join("project.lock")).unwrap();
        // No miss mutates the saved policy: switching back can still reuse it.
        success(&fixture.parity(
            &["refs", "main", "--source", "main.wi", "--format", "json"],
            Some((true, 0)),
        ));

        // Independent adverse shape: the entry stays small and unchanged while
        // a dependency loses many bodies. The policy entry shortcut cannot
        // reject this case; compact dependency admission must stay bounded.
        fixture.write(&format!(
            "import helper;\n{}",
            SOURCE.replace("return 1;", "return helper::value();")
        ));
        let large_dependency = format!(
            "{dependency}\n{}",
            (0..count)
                .map(|i| format!("pub fn unused{i}() -> i64 {{ return value(); }}\n"))
                .collect::<String>()
        );
        fs::write(&helper, &large_dependency).unwrap();
        fixture.admitted();
        fs::write(&helper, dependency).unwrap();
        for _ in 0..3 {
            let output = fixture.parity(
                &["refs", "main", "--source", "main.wi", "--format", "json"],
                Some((false, 4)),
            );
            success(&output);
            let work = &statistics(&output)[0]["restore_work"];
            assert!(work["admission_bytes"].as_u64().unwrap() <= 4096 + 512);
            assert_eq!(work["validated_owners"], 0);
            assert_eq!(work["payload_loads"], 0);
        }
        fs::write(&helper, large_dependency).unwrap();
        success(&fixture.parity(
            &["refs", "main", "--source", "main.wi", "--format", "json"],
            Some((true, 0)),
        ));
    }
}

#[test]
fn automatic_cache_imported_package_and_manifest_lock_edits_match_clean() {
    let fixture = Fixture::new(
        "import library::util; fn first() -> i64 { return util::value(); } fn main() { println(first()); }",
    );
    fs::create_dir(fixture.0.join("src")).unwrap();
    fs::rename(fixture.0.join("main.wi"), fixture.0.join("src/main.wi")).unwrap();
    fs::create_dir_all(fixture.0.join("dep/src")).unwrap();
    let manifest = "[project]\nname='app'\nversion='1.0.0'\n[willow]\nmanifest-version=1\n[dependencies]\nlibrary={path='dep'}\n";
    let dependency_manifest =
        "[project]\nname='library'\nversion='1.0.0'\n[willow]\nmanifest-version=1\n";
    let dependency_source = "module util; pub fn value() -> i64 { return 42; }";
    fs::write(fixture.0.join("project.toml"), manifest).unwrap();
    fs::write(fixture.0.join("dep/project.toml"), dependency_manifest).unwrap();
    fs::write(fixture.0.join("dep/src/util.wi"), dependency_source).unwrap();
    success(&fixture.run(&["check", "."], Some("1")));
    // Direct semantic queries use overview discovery. The controlled policy
    // must match its actual project module inventory, just as check does.
    fixture.admit_current_snapshot();
    let policy_path = fixture.cache().join("admission.json");
    let mut policy: Value = serde_json::from_slice(&fs::read(&policy_path).unwrap()).unwrap();
    let modules = BTreeMap::from([("main", fixture.0.join("src/main.wi"))]);
    use sha2::{Digest, Sha256};
    policy["discovery"] = json!(
        Sha256::digest(serde_json::to_vec(&modules).unwrap())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    );
    fs::write(policy_path, serde_json::to_vec(&policy).unwrap()).unwrap();
    let args = ["effects", "first", "--project-dir", ".", "--format", "json"];
    success(&fixture.parity(&args, Some((true, 0))));
    let lock = fs::read(fixture.0.join("project.lock")).unwrap();
    for (name, bytes) in [
        (
            "dep/src/util.wi",
            dependency_source
                .replace("return 42;", "println(7); return 43;")
                .into_bytes(),
        ),
        (
            "project.toml",
            manifest.replace("1.0.0", "1.1.0").into_bytes(),
        ),
        (
            "dep/project.toml",
            dependency_manifest.replace("1.0.0", "1.1.0").into_bytes(),
        ),
        (
            "project.lock",
            [lock.as_slice(), b"\n# changed lock bytes\n"].concat(),
        ),
    ] {
        let path = fixture.0.join(name);
        let original = fs::read(&path).unwrap();
        fs::write(&path, &bytes).unwrap();
        let before = inventory(&fixture.0);
        let output = fixture.parity(&args, None);
        if name == "dep/src/util.wi" {
            success(&output);
        }
        assert!(!statistics(&output).iter().any(|s| s["loaded"] == true));
        assert_eq!(
            inventory(&fixture.0),
            before,
            "analysis changed project files"
        );
        fs::write(&path, original).unwrap();
    }
    success(&fixture.parity(&args, Some((true, 0))));
    assert_eq!(fs::read(fixture.0.join("project.lock")).unwrap(), lock);
}

#[test]
fn automatic_cache_rename_preview_matches_disabled_without_writes() {
    let fixture = Fixture::new(SOURCE);
    fixture.admitted();
    let before = inventory(&fixture.0);
    for replacement in ["answer", "second"] {
        let output = fixture.parity(
            &[
                "rename",
                "first",
                replacement,
                "--dry-run",
                "--diff",
                "--source",
                "main.wi",
                "--format",
                "json",
            ],
            None,
        );
        if replacement == "answer" {
            success(&output);
            assert!(
                statistics(&output)
                    .iter()
                    .any(|s| s["loaded"] == true && s["typechecks"] == 0)
            );
        } else {
            assert!(!output.status.success());
        }
        assert_eq!(inventory(&fixture.0), before);
    }
}

#[test]
fn automatic_cache_structured_edit_verification_matches_disabled() {
    let fixture = Fixture::new(SOURCE);
    fixture.admitted();
    fs::write(
        fixture.0.join("symbols.json"),
        r#"[{"kind":"symbols","symbol_kind":"function"}]"#,
    )
    .unwrap();
    let queried = fixture.parity(
        &["query", "main.wi", "--requests", "symbols.json"],
        Some((true, 0)),
    );
    success(&queried);
    let queried = String::from_utf8(queried.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|value| value["event"] == "analysis.result")
        .unwrap()["data"]
        .clone();
    let function = queried["results"][0]["result"]["symbols"]
        .as_array()
        .unwrap()
        .iter()
        .find(|symbol| symbol["name"] == "first")
        .unwrap()["id"]
        .clone();
    fs::write(
        fixture.0.join("requests.json"),
        serde_json::to_vec(&json!({
            "revision": queried["revision"],
            "operations": [{"kind":"replace-body", "function":function, "body":"{ return 2; }"}]
        }))
        .unwrap(),
    )
    .unwrap();
    let prepared = fixture.run(
        &[
            "edit",
            "prepare",
            "--entry",
            "main.wi",
            "--requests",
            "requests.json",
            "--format",
            "human",
        ],
        None,
    );
    success(&prepared);
    let prepared: Value = serde_json::from_slice(&prepared.stdout).unwrap();
    fs::write(
        fixture.0.join("manifest.json"),
        serde_json::to_vec(&prepared["verification_manifest"]).unwrap(),
    )
    .unwrap();
    let before = inventory(&fixture.0);
    let output = fixture.parity(
        &[
            "edit",
            "verify",
            "--transaction",
            prepared["transaction"].as_str().unwrap(),
            "--manifest",
            "manifest.json",
            "--format",
            "human",
        ],
        None,
    );
    success(&output);
    assert_eq!(inventory(&fixture.0), before);
    assert_eq!(
        fs::read_to_string(fixture.0.join("main.wi")).unwrap(),
        SOURCE
    );
}

#[test]
fn automatic_cache_corruption_and_partial_files_preserve_clean_results() {
    let fixture = Fixture::new(SOURCE);
    fixture.admitted();
    let policy = fixture.cache().join("admission.json");
    let snapshot = fixture.cache().join("analysis.cache");
    let valid_policy = fs::read(&policy).unwrap();
    let valid_snapshot = fs::read(&snapshot).unwrap();
    let mut legacy_policy: Value = serde_json::from_slice(&valid_policy).unwrap();
    legacy_policy.as_object_mut().unwrap().remove("entry");
    fs::write(&policy, serde_json::to_vec(&legacy_policy).unwrap()).unwrap();
    success(&fixture.parity(
        &["refs", "first", "--source", "main.wi", "--format", "json"],
        Some((false, 3)),
    ));
    fs::write(&policy, &valid_policy).unwrap();
    for bytes in [
        vec![],
        b"{".to_vec(),
        b"null".to_vec(),
        vec![b' '; 512],
        vec![b' '; 513],
    ] {
        let negative_hint = bytes.len() == 512;
        fs::write(&policy, bytes).unwrap();
        let output = fixture.parity(
            &["refs", "first", "--source", "main.wi", "--format", "json"],
            Some((false, 3)),
        );
        success(&output);
        if negative_hint {
            let work = &statistics(&output)[0]["restore_work"];
            assert_eq!(work["policy_metadata_checks"], 1);
            assert_eq!(work["admission_bytes"], 0);
            assert_eq!(work["payload_loads"], 0);
        }
    }
    let mut mismatch: Value = serde_json::from_slice(&valid_policy).unwrap();
    mismatch["checksum"] = json!("different-generation");
    fs::write(&policy, serde_json::to_vec(&mismatch).unwrap()).unwrap();
    success(&fixture.parity(
        &["refs", "first", "--source", "main.wi", "--format", "json"],
        Some((false, 3)),
    ));
    fs::write(&policy, &valid_policy).unwrap();
    let mut instrumentation: Value = serde_json::from_slice(&valid_policy).unwrap();
    instrumentation["instrumented"] = json!(true);
    fs::write(&policy, serde_json::to_vec(&instrumentation).unwrap()).unwrap();
    success(&fixture.parity(
        &["refs", "first", "--source", "main.wi", "--format", "json"],
        Some((false, 3)),
    ));
    fs::write(&policy, &valid_policy).unwrap();
    for bytes in [
        vec![],
        valid_snapshot[..32].to_vec(),
        valid_snapshot[..valid_snapshot.len() - 1].to_vec(),
    ] {
        fs::write(&snapshot, bytes).unwrap();
        success(&fixture.parity(
            &["refs", "first", "--source", "main.wi", "--format", "json"],
            Some((false, 3)),
        ));
    }
    fs::remove_file(&snapshot).unwrap();
    success(&fixture.parity(
        &["refs", "first", "--source", "main.wi", "--format", "json"],
        Some((false, 3)),
    ));
    fs::write(&snapshot, &valid_snapshot).unwrap();
    // A positive policy must not turn a huge/corrupt compact inventory into an
    // unbounded speculative decode, even when its checksum was recomputed.
    let mut oversized: Value = serde_json::from_slice(&valid_snapshot[65..]).unwrap();
    let item = oversized["admission"]["sources"][0].clone();
    oversized["admission"]["sources"] = json!(vec![item; 512]);
    let payload = serde_json::to_vec(&oversized).unwrap();
    use sha2::{Digest, Sha256};
    let checksum = Sha256::digest(&payload)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    fs::write(&snapshot, [checksum.as_bytes(), b"\n", &payload].concat()).unwrap();
    fixture.admit_current_snapshot();
    let output = fixture.parity(
        &["refs", "first", "--source", "main.wi", "--format", "json"],
        Some((false, 3)),
    );
    success(&output);
    let work = &statistics(&output)[0]["restore_work"];
    assert!(work["admission_bytes"].as_u64().unwrap() <= 16 * 1024 + 512);
    assert_eq!(work["payload_loads"], 0);
    fs::write(&snapshot, &valid_snapshot).unwrap();
    fs::write(&policy, &valid_policy).unwrap();
    for name in ["analysis.partial", "admission.partial"] {
        fs::write(fixture.cache().join(name), "interrupted writer").unwrap();
    }
    success(&fixture.parity(
        &["refs", "first", "--source", "main.wi", "--format", "json"],
        Some((true, 0)),
    ));
    let fresh = Fixture::new(SOURCE);
    fs::create_dir(fresh.cache()).unwrap();
    fs::write(fresh.cache().join("analysis.partial"), "interrupted writer").unwrap();
    success(&fresh.run(
        &["refs", "first", "--source", "main.wi", "--format", "json"],
        None,
    ));
    success(&fresh.parity(
        &["refs", "first", "--source", "main.wi", "--format", "json"],
        Some((false, 3)),
    ));
}

#[test]
fn automatic_cache_unavailable_directory_falls_back_without_crashing() {
    let fixture = Fixture::new(SOURCE);
    fs::write(fixture.cache(), "not a directory").unwrap();
    let clean = fixture.run(&["check", "main.wi"], Some("0"));
    for _ in 0..2 {
        let output = fixture.run(&["check", "main.wi"], None);
        success(&output);
        assert_output_eq(&output, &clean);
        assert_eq!(
            fs::read_to_string(fixture.cache()).unwrap(),
            "not a directory"
        );
    }
}

#[cfg(unix)]
#[test]
fn automatic_cache_read_only_and_unreadable_files_fall_back() {
    use std::os::unix::fs::PermissionsExt;
    struct RestorePermissions(PathBuf, fs::Permissions);
    impl Drop for RestorePermissions {
        fn drop(&mut self) {
            fs::set_permissions(&self.0, self.1.clone()).unwrap();
        }
    }
    let restrict = |path: &Path, mode| {
        let guard = RestorePermissions(path.to_owned(), fs::metadata(path).unwrap().permissions());
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        guard
    };
    let fixture = Fixture::new(SOURCE);
    fs::create_dir(fixture.cache()).unwrap();
    let clean = fixture.run(&["check", "main.wi"], Some("0"));
    {
        let _guard = restrict(&fixture.cache(), 0o555);
        let automatic = fixture.run(&["check", "main.wi"], None);
        success(&automatic);
        assert_output_eq(&automatic, &clean);
        assert!(inventory(&fixture.cache()).is_empty());
    }
    fixture.admitted();
    let saved = inventory(&fixture.cache());
    for name in ["analysis.cache", "admission.json"] {
        {
            let _guard = restrict(&fixture.cache().join(name), 0);
            let automatic = fixture.run(
                &["refs", "first", "--source", "main.wi", "--format", "json"],
                None,
            );
            success(&automatic);
            assert_output_eq(
                &automatic,
                &fixture.run(
                    &["refs", "first", "--source", "main.wi", "--format", "json"],
                    Some("0"),
                ),
            );
            assert_eq!(statistics(&automatic)[0]["loaded"], false);
        }
        assert_eq!(inventory(&fixture.cache()), saved);
    }
}

#[test]
fn automatic_cache_crlf_and_relative_paths_preserve_results() {
    let fixture = Fixture::new(&SOURCE.replace(" } ", " }\r\n"));
    fixture.admitted();
    fs::create_dir(fixture.0.join("sub")).unwrap();
    for source in ["main.wi", "./main.wi", "sub/../main.wi"] {
        success(&fixture.parity(&["check", source], Some((true, 0))));
    }
    fixture.write(SOURCE);
    let changed = fixture.run(&["check", "main.wi"], None);
    success(&changed);
    assert_output_eq(&changed, &fixture.run(&["check", "main.wi"], Some("0")));
    success(&fixture.parity(&["check", "main.wi"], Some((true, 0))));
}

#[cfg(unix)]
#[test]
fn automatic_cache_symlink_alias_restores_canonical_entry() {
    let fixture = Fixture::new(SOURCE);
    fixture.admitted();
    // Includes the same canonicalization boundary as macOS /var -> /private/var.
    std::os::unix::fs::symlink(&fixture.0, fixture.0.join("alias")).unwrap();
    success(&fixture.parity(&["check", "alias/main.wi"], Some((true, 0))));
}

#[cfg(windows)]
#[test]
fn automatic_cache_windows_path_case_matches_clean() {
    let fixture = Fixture::new(SOURCE);
    fixture.admitted();
    success(&fixture.parity(&["check", "MAIN.WI"], None));
}

#[test]
fn automatic_cache_concurrent_processes_publish_one_complete_slot() {
    let fixture = Fixture::new(SOURCE);
    let clean = fixture.run(&["check", "main.wi"], Some("0"));
    let children: Vec<_> = (0..4)
        .map(|_| {
            fixture
                .command(&["check", "main.wi"], None)
                .spawn()
                .unwrap()
        })
        .collect();
    for child in children {
        let output = child.wait_with_output().unwrap();
        success(&output);
        assert_output_eq(&output, &clean);
    }
    assert_eq!(inventory(&fixture.cache()).len(), 4);
    let certificate = fs::read(fixture.cache().join("completed-check.json")).unwrap();
    let _: Value = serde_json::from_slice(&certificate[65..]).unwrap();
    success(&fixture.parity(&["check", "main.wi"], Some((true, 0))));
}

#[test]
fn completed_checks_bound_semantic_work_and_load_selected_effect_summaries() {
    for count in [8, 64] {
        let source = (0..count)
            .map(|i| format!("fn item{i}() -> i64 {{ return 1; }}\n"))
            .collect::<String>()
            + "fn main() { println(item0()); }\n";
        let fixture = Fixture::new(&source);
        let clean = fixture.run(&["check", "main.wi"], Some("0"));
        success(&clean);
        success(&fixture.run(&["check", "main.wi"], None));
        for setting in [None, Some("1")] {
            let warm = fixture.run(&["check", "main.wi"], setting);
            assert_output_eq(&warm, &clean);
            let reports: Vec<Value> = String::from_utf8_lossy(&warm.stderr)
                .lines()
                .filter_map(|line| line.strip_prefix("willow-query-cache "))
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect();
            let report = reports
                .iter()
                .find(|v| v["completed_check"] == true)
                .unwrap();
            assert_eq!(report["semantic_analysis"]["queries"], 0);
            assert_eq!(report["cache_restoration"]["semantic_records"], 0);
            assert_eq!(report["source_inspection"]["files"], 1);
        }
        let mut edited = source.clone();
        let at = edited.rfind("return 1;").unwrap();
        edited.replace_range(at..at + 9, "return 2;");
        fixture.write(&edited);
        let changed = fixture.run(&["check", "main.wi"], None);
        success(&changed);
        assert_output_eq(&changed, &fixture.run(&["check", "main.wi"], Some("0")));
        let work = &statistics(&changed)[0];
        assert_eq!(work["typechecks"], 1);
        assert!(work["queries_recomputed"].as_u64().unwrap() < 80, "{work}");
        assert!(work["queries_validated"].as_u64().unwrap() < 80, "{work}");
        assert!(
            work["invalidation_edges_visited"].as_u64().unwrap() < 80,
            "{work}"
        );
        let args = [
            "effects", "item0", "--source", "main.wi", "--format", "json",
        ];
        let effects = fixture.parity(&args, Some((true, 0)));
        success(&effects);
        let reports: Vec<Value> = String::from_utf8_lossy(&effects.stderr)
            .lines()
            .filter_map(|line| line.strip_prefix("willow-query-cache "))
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        let report = reports
            .iter()
            .find(|v| v["effect_summary_query"] == true)
            .unwrap();
        assert_eq!(report["cache_restoration"]["function_summaries"], 1);
        assert_eq!(report["semantic_analysis"]["body_checks"], 0);
        // Corrupt summaries must fall back to the complete checked frontend.
        fs::write(
            fixture.cache().join("completed-effects.cache"),
            b"truncated",
        )
        .unwrap();
        fixture.parity(&args, None);
    }
}

#[test]
fn completed_check_detects_unrelated_same_size_same_timestamp_errors() {
    let fixture = Fixture::new("import good; import hidden; fn main() { println(good::value()); }");
    fs::write(
        fixture.0.join("good.wi"),
        "pub fn value() -> i64 { return 42; }",
    )
    .unwrap();
    let hidden = fixture.0.join("hidden.wi");
    fs::write(&hidden, "pub fn value() -> i64 { return 1   ; }").unwrap();
    success(&fixture.run(&["check", "main.wi"], None));
    let metadata = fs::metadata(&hidden).unwrap();
    fs::write(&hidden, "pub fn value() -> i64 { return true; }").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&hidden)
        .unwrap()
        .set_modified(metadata.modified().unwrap())
        .unwrap();
    assert_eq!(fs::metadata(&hidden).unwrap().len(), metadata.len());
    assert_eq!(
        fs::metadata(&hidden).unwrap().modified().unwrap(),
        metadata.modified().unwrap()
    );
    for args in [
        vec!["check", "main.wi"],
        vec!["effects", "main", "--source", "main.wi", "--format", "json"],
    ] {
        let warm = fixture.run(&args, None);
        let clean = fixture.run(&args, Some("0"));
        assert!(!warm.status.success());
        assert_output_eq(&warm, &clean);
        let error = diagnostics(&warm);
        assert!(
            error.contains("E0201") && error.contains("hidden.wi"),
            "{error}"
        );
    }
}

#[test]
fn completed_effects_keep_warnings_and_noncallable_selector_ambiguities() {
    let fixture = Fixture::new(
        "import std::collections::Array; fn chosen() -> i64 { return 1; } fn main() { let chosen = 2; println(chosen); }",
    );
    success(&fixture.run(&["check", "main.wi"], None));
    for selector in ["chosen", "main::chosen", "main"] {
        for warnings in [false, true] {
            let mut args = vec![
                "effects", selector, "--source", "main.wi", "--format", "json",
            ];
            if warnings {
                args.push("--warnings");
            }
            fixture.parity(&args, None);
        }
    }
}

#[test]
fn completed_projection_restoration_limits_body_capture_across_chain_edits() {
    for count in [32, 256] {
        let source = (0..count)
            .map(|i| {
                let call = if i + 1 < count {
                    format!("item{}();", i + 1)
                } else {
                    String::new()
                };
                format!("fn item{i}() -> i64 {{ {call} return 1; }}\n")
            })
            .collect::<String>()
            + "fn main() { println(item0()); }\n";
        let fixture = Fixture::new(&source);
        success(&fixture.run(&["check", "main.wi"], None));
        assert!(fixture.cache().join("completed-projection.cache").is_file());
        let at = source.rfind("return 1;").unwrap();
        let mut edited = source.clone();
        edited.replace_range(at..at + 9, "return 2;");
        fixture.write(&edited);
        let output = fixture
            .command(&["check", "main.wi"], None)
            .env("WILLOW_QUERY_STATS", "1")
            .output()
            .unwrap();
        success(&output);
        let text = String::from_utf8_lossy(&output.stderr);
        assert!(text.contains("analysis_bodies=1 "), "{text}");
        assert!(!text.contains("projection capture skipped"), "{text}");
        let reports: Vec<Value> = text
            .lines()
            .filter_map(|line| line.strip_prefix("willow-query-cache "))
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        assert!(
            reports
                .iter()
                .any(|r| r["cache_restoration"]["projection_owners"]
                    .as_u64()
                    .is_some_and(|owners| (count + 1..=count + 32).contains(&owners))),
            "{text}"
        );
        let graph = reports
            .iter()
            .find(|r| r["snapshot_effects"] == true)
            .unwrap();
        assert!(
            graph["cache_validation"]["equations"].as_u64().unwrap() <= 2,
            "{text}"
        );
        assert_eq!(graph["semantic_analysis"]["effect_summaries"], 0, "{text}");
        assert_eq!(graph["semantic_analysis"]["inventory_visits"], 0, "{text}");
        fixture.parity(
            &[
                "effects", "item0", "--source", "main.wi", "--format", "json",
            ],
            Some((true, 0)),
        );
        // A real effect change must still propagate through every changed
        // summary and reproduce the complete compiler's output.
        fixture.write(&edited.replacen("return 2;", "println(2); return 2;", 1));
        success(&fixture.run(&["check", "main.wi"], None));
        fixture.parity(
            &[
                "effects", "item0", "--source", "main.wi", "--format", "json",
            ],
            Some((true, 0)),
        );
    }
}

#[test]
fn completed_projection_corruption_and_generation_misses_preserve_diagnostics() {
    for damaged in ["analysis.cache", "completed-projection.cache"] {
        let fixture = Fixture::new(SOURCE);
        success(&fixture.run(&["check", "main.wi"], None));
        let path = fixture.cache().join(damaged);
        let mut bytes = fs::read(&path).unwrap();
        // Preserve the advertised generation while damaging the actual data.
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        fs::write(&path, bytes).unwrap();
        for literal in [2, 3] {
            fixture.write(&SOURCE.replacen("return 1;", &format!("return {literal};"), 1));
            let actual = fixture.run(&["check", "main.wi"], None);
            success(&actual);
            assert_output_eq(&actual, &fixture.run(&["check", "main.wi"], Some("0")));
            fixture.parity(
                &[
                    "effects", "first", "--source", "main.wi", "--format", "json",
                ],
                Some((true, 0)),
            );
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn completed_projection_last_proof_withdrawal_uses_no_solver() {
    let verified =
        format!("@pure @verified fn id(x:i64)->i64 ensures result==x{{return x;}} {SOURCE}");
    let fixture = Fixture::new(&verified);
    let check = &["check", "main.wi"];
    success(&fixture.run(check, None));
    for path in [
        "analysis.cache",
        "completed-projection.cache",
        "completed-effects.cache",
        "completed-check.json",
    ] {
        assert!(!fixture.cache().join(path).exists(), "{path}");
    }
    fixture.write(SOURCE);
    for _ in 0..2 {
        let out = fixture.run(check, None);
        success(&out);
        let log = String::from_utf8_lossy(&out.stderr);
        assert!(
            !log.contains("solver_launch")
                && !log.contains("solver_image")
                && !log.contains("solver_discovery"),
            "{log}"
        );
    }
    fixture.write(&verified);
    let out = fixture.run(check, None);
    success(&out);
    assert!(String::from_utf8_lossy(&out.stderr).contains("solver_launch"));
}
