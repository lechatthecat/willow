#![allow(
    clippy::unwrap_used,
    reason = "Process fixtures fail on invalid observations"
)]
//! Byte-level resident versus in-process semantic command contracts.
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

struct Project(PathBuf);
impl Project {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "willow-semantic-owner-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("project.toml"),
            "[project]\nname=\"semantic_owner\"\nversion=\"0.1.0\"\n[willow]\nmanifest-version=1\n",
        )
        .unwrap();
        fs::write(
            root.join("src/main.wi"),
            "import worker; fn main() { println(worker::leaf(1)); }",
        )
        .unwrap();
        fs::write(
            root.join("src/worker.wi"),
            "pub fn leaf(x: i64) -> i64 { return x + 1; }",
        )
        .unwrap();
        let fixture = Self(root);
        let check = fixture.run(&["check", "."], true);
        assert!(
            check.status.success(),
            "{}",
            String::from_utf8_lossy(&check.stderr)
        );
        fixture
    }
    fn command(&self, owner: bool) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_willow"));
        cmd.current_dir(&self.0)
            .env("HOME", &self.0)
            .env("USERPROFILE", &self.0)
            .env("WILLOW_QUERY_CACHE_DIR", self.0.join("cache"))
            .env("WILLOW_COMPILER_OWNER", if owner { "1" } else { "0" })
            .env_remove("WILLOW_QUERY_CACHE_STATS")
            .env_remove("WILLOW_QUERY_STATS")
            .env_remove("WILLOW_QUERY_CACHE");
        cmd
    }
    fn run(&self, args: &[&str], owner: bool) -> Output {
        self.command(owner).args(args).output().unwrap()
    }
    fn parity(&self, args: &[&str]) -> Output {
        let resident = self.run(args, true);
        let local = self.run(args, false);
        assert_eq!(resident.status.code(), local.status.code(), "{args:?}");
        assert_eq!(resident.stdout, local.stdout, "stdout {args:?}");
        assert_eq!(resident.stderr, local.stderr, "stderr {args:?}");
        resident
    }
    fn write(&self, path: &str, text: &str) {
        fs::write(self.0.join(path), text).unwrap();
    }
}
impl Drop for Project {
    fn drop(&mut self) {
        let _ = willow_compiler::compiler_db::owner::stop(&self.0.join("cache/owner"));
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn commands() -> Vec<Vec<&'static str>> {
    vec![
        vec!["refs", "worker::leaf"],
        vec!["references", "worker::leaf"],
        vec!["symbol", "worker::leaf"],
        vec!["type", "worker::leaf"],
        vec!["impact", "worker::leaf"],
        vec!["overview", "."],
        vec!["parallel", "worker::leaf"],
        vec!["suggest", "parallel", "worker::leaf"],
        vec!["rename", "worker::leaf", "renamed", "--dry-run"],
    ]
}

#[test]
fn semantic_owner_formats_flags_errors_and_ambiguity_match_bytes() {
    let project = Project::new();
    for command in commands() {
        for format in ["human", "json", "ndjson"] {
            let mut args = command.clone();
            args.extend(["--format", format]);
            let output = project.parity(&args);
            assert!(
                output.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        for flag in ["--all", "--absolute-paths"] {
            let mut args = command.clone();
            args.push(flag);
            project.parity(&args);
        }
        if command[0] != "overview" && command[0] != "suggest" {
            for flag in ["--show-id", "--explain"] {
                let mut args = command.clone();
                args.push(flag);
                project.parity(&args);
            }
        }
        if !matches!(command[0], "parallel" | "suggest") {
            for cap in ["1", "80", "4096"] {
                let mut args = command.clone();
                args.extend(["--max-chars", cap]);
                project.parity(&args);
            }
        }
    }
    for args in [
        vec!["refs", "missing", "--format", "json"],
        vec!["symbol", "missing", "--format", "ndjson"],
        vec!["type", "src/worker.wi:1:999", "--format", "human"],
        vec!["refs", "--bad", "--format", "json"],
        vec!["overview", ".", "--depth", "9", "--format", "json"],
        vec!["parallel", "worker::leaf", "--max-chars", "1"],
        vec!["rename", "worker::leaf", "renamed", "--dry-run", "--diff"],
    ] {
        project.parity(&args);
    }
    project.write("src/other.wi", "pub fn leaf(x: i64) -> i64 { return x; }");
    for format in ["human", "json", "ndjson"] {
        let ambiguous = project.parity(&["symbol", "leaf", "--format", format]);
        assert!(!ambiguous.status.success());
    }
    project.write("project.toml", "[project invalid");
    for format in ["human", "json", "ndjson"] {
        for command in commands() {
            let mut args = command;
            args.extend(["--format", format]);
            assert!(!project.parity(&args).status.success());
        }
    }
}

#[test]
fn semantic_owner_warning_replay_matches_cold_and_warm_bytes() {
    let project = Project::new();
    project.write(
        "src/worker.wi",
        "import std::collections::Array; pub fn leaf(x: i64) -> i64 { return x + 1; }",
    );
    for command in commands() {
        for format in ["human", "json", "ndjson"] {
            let mut args = command.clone();
            args.extend(["--format", format]);
            assert!(project.parity(&args).status.success());
            assert!(project.parity(&args).status.success());
            if command[0] != "overview" {
                args.push("--warnings");
                let shown = project.parity(&args);
                assert!(shown.status.success());
                assert!(String::from_utf8_lossy(&shown.stderr).contains("warning[W2003]"));
            }
        }
    }
}

#[test]
fn semantic_owner_edits_discovery_and_import_changes_match_bytes() {
    let project = Project::new();
    for step in 0..7 {
        match step {
            0 => project.write(
                "src/worker.wi",
                "pub fn leaf(x: i64) -> i64 { return x + 9; }",
            ),
            1 => project.write("src/extra.wi", "pub fn extra() -> i64 { return 5; }"),
            2 => {
                fs::rename(
                    project.0.join("src/extra.wi"),
                    project.0.join("src/renamed.wi"),
                )
                .unwrap();
            }
            3 => {
                fs::remove_file(project.0.join("src/renamed.wi")).unwrap();
            }
            4 => {
                project.write("src/provider.wi", "pub fn value() -> i64 { return 3; }");
                project.write(
                    "src/worker.wi",
                    "import provider; pub fn leaf(x: i64) -> i64 { return x + provider::value(); }",
                );
            }
            5 => project.write("src/provider.wi", "pub fn value() -> i64 { return 8; }"),
            _ => {
                project.write("src/worker.wi", "pub fn leaf(x: i64) -> i64 { return x; }");
                fs::remove_file(project.0.join("src/provider.wi")).unwrap();
            }
        }
        // No check between mutation and query: each command must validate freshness.
        for mut args in commands() {
            args.extend(["--format", "json"]);
            let output = project.parity(&args);
            assert!(
                output.status.success(),
                "step {step}: {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
    project.write(
        "src/worker.wi",
        "pub fn leaf(x: i64) -> i64 { return missing; }",
    );
    for mut args in commands() {
        args.extend(["--format", "json"]);
        project.parity(&args);
    }
    project.write("src/worker.wi", "pub fn leaf(x: i64) -> i64 { return x; }");
    for mut args in commands() {
        args.extend(["--format", "json"]);
        project.parity(&args);
    }
}

fn cache_hits(output: &Output) -> Vec<serde_json::Value> {
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter_map(|line| line.strip_prefix("willow-query-cache "))
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|event| event["semantic_cache"] == "hit")
        .collect()
}

fn run_admitted_query(project: &Project, args: &[&str]) -> Output {
    assert!(args[0] != "rename" || args.contains(&"--dry-run"));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut fallback: Option<Output> = None;
    loop {
        let output = run_with_stats(project, args);
        if let Some(previous) = &fallback {
            assert_eq!(previous.status.code(), output.status.code(), "{args:?}");
            assert_eq!(previous.stdout, output.stdout, "{args:?}");
        }
        // Discovery deliberately falls back when its short admission budget is
        // exhausted. That local query cannot warm the owner's cache. Wait for
        // admission, not a cache hit: an admitted rebuild must still fail the
        // reuse assertions below. The deadline is only a hang guard.
        let unavailable = String::from_utf8_lossy(&output.stderr)
            .lines()
            .any(|line| line.starts_with("willow-query-cache semantic owner unavailable: "));
        if !unavailable {
            return output;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "owner never admitted {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        fallback = Some(output);
    }
}

fn run_with_stats(project: &Project, args: &[&str]) -> Output {
    project
        .command(true)
        .env("WILLOW_QUERY_CACHE_STATS", "1")
        .env("WILLOW_QUERY_STATS", "1")
        .args(args)
        .output()
        .unwrap()
}

fn read_owner_frame(stream: &mut std::net::TcpStream) -> serde_json::Value {
    use std::io::Read;
    let mut length = [0u8; 8];
    stream.read_exact(&mut length).unwrap();
    ciborium::from_reader(stream.take(u64::from_be_bytes(length))).unwrap()
}

fn write_owner_frame(stream: &mut std::net::TcpStream, value: &serde_json::Value) {
    use std::io::Write;
    let mut bytes = Vec::new();
    ciborium::into_writer(value, &mut bytes).unwrap();
    stream
        .write_all(&(bytes.len() as u64).to_be_bytes())
        .unwrap();
    stream.write_all(&bytes).unwrap();
}

#[test]
fn semantic_owner_warmup_recovers_after_unavailable_discovery() {
    let project = Project::new();
    start_with_stats(&project);
    let endpoint = project.0.join("cache/owner/endpoint.json");
    let original = fs::read(&endpoint).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    fs::write(
        &endpoint,
        serde_json::to_vec(&serde_json::json!({
            "address": listener.local_addr().unwrap(),
            "token": "test-only",
            "pid": std::process::id(),
        }))
        .unwrap(),
    )
    .unwrap();
    let server = std::thread::spawn(move || {
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        assert_eq!(read_owner_frame(&mut peer)["token"], "test-only");
        // Restore discovery before rejecting the first query. Its local
        // fallback leaves the real owner cold; the helper must admit another
        // query before the test can require subsequent cache hits.
        fs::write(endpoint, original).unwrap();
        write_owner_frame(
            &mut peer,
            &serde_json::json!({"Hello": {"compatible": false}}),
        );
    });
    let args = ["refs", "worker::leaf", "--format", "json"];
    let first = run_admitted_query(&project, &args);
    server.join().unwrap();
    assert!(
        cache_hits(&first).is_empty(),
        "first admitted query is cold"
    );
    let warm = run_admitted_query(&project, &args);
    assert_eq!(first.stdout, warm.stdout);
    assert!(
        !cache_hits(&warm).is_empty(),
        "second admitted query is warm"
    );
    project.write(
        "src/worker.wi",
        "pub fn leaf(x: i64) -> i64 { return x + 2; }",
    );
    let changed = run_admitted_query(&project, &args);
    assert!(
        cache_hits(&changed).is_empty(),
        "an admitted rebuild must not be retried into a cache hit"
    );
    let updated = run_admitted_query(&project, &args);
    assert_eq!(changed.stdout, updated.stdout);
    assert!(!cache_hits(&updated).is_empty());
}

fn start_with_stats(project: &Project) {
    willow_compiler::compiler_db::owner::stop(&project.0.join("cache/owner")).unwrap();
    let checked = project
        .command(true)
        .env("WILLOW_QUERY_CACHE_STATS", "1")
        .env("WILLOW_QUERY_STATS", "1")
        .args(["check", "."])
        .output()
        .unwrap();
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );
}

#[test]
fn semantic_owner_warm_queries_reuse_resident_indexes_on_increasing_projects() {
    for n in [1, 8, 32] {
        let project = Project::new();
        let mut source = String::from("pub fn leaf(x:i64)->i64{return x+1;}");
        for index in 0..n {
            source.push_str(&format!(
                "pub fn caller{index}(x:i64)->i64{{return leaf(x);}}"
            ));
        }
        project.write("src/worker.wi", &source);
        start_with_stats(&project);
        for command in commands() {
            let mut args = command;
            args.extend(["--format", "json"]);
            let first = run_admitted_query(&project, &args);
            assert!(
                first.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&first.stderr)
            );
            for _ in 0..2 {
                let repeated = run_admitted_query(&project, &args);
                assert_eq!(first.status.code(), repeated.status.code());
                assert_eq!(first.stdout, repeated.stdout, "{args:?}");
                let hits = cache_hits(&repeated);
                assert!(
                    !hits.is_empty(),
                    "silent fallback or rebuild: n={n}, {args:?}: {}",
                    String::from_utf8_lossy(&repeated.stderr)
                );
                if args[0] != "rename" {
                    // Unlike cache hit labels, these counters are incremented at
                    // the actual disk-read, analysis and checker construction sites.
                    // Rename separately validates its candidate edited program.
                    let log = String::from_utf8_lossy(&repeated.stderr);
                    let reports: Vec<_> = log
                        .lines()
                        .filter(|line| line.starts_with("[query-stats] "))
                        .collect();
                    assert!(!reports.is_empty(), "missing operation counts: {log}");
                    for report in reports {
                        for key in ["artifact_read", "analysis_bodies", "type_checkers"] {
                            let measured = report
                                .split_whitespace()
                                .find_map(|field| {
                                    let (name, value) = field.split_once('=')?;
                                    (name == key).then(|| value.parse::<u64>().unwrap())
                                })
                                .unwrap();
                            assert_eq!(measured, 0, "n={n}, {args:?}, {key}: {report}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn semantic_owner_rename_apply_uses_resident_edits_and_refreshes_references() {
    let resident = Project::new();
    let original_main = fs::read(resident.0.join("src/main.wi")).unwrap();
    let original_worker = fs::read(resident.0.join("src/worker.wi")).unwrap();
    let args = ["rename", "worker::leaf", "renamed", "--format", "json"];
    let in_process = resident.run(&args, false);
    assert!(in_process.status.success());
    let expected_main = fs::read(resident.0.join("src/main.wi")).unwrap();
    let expected_worker = fs::read(resident.0.join("src/worker.wi")).unwrap();
    fs::write(resident.0.join("src/main.wi"), original_main).unwrap();
    fs::write(resident.0.join("src/worker.wi"), original_worker).unwrap();
    start_with_stats(&resident);
    let preview = run_with_stats(
        &resident,
        &[
            "rename",
            "worker::leaf",
            "renamed",
            "--dry-run",
            "--format",
            "json",
        ],
    );
    assert!(
        preview.status.success(),
        "{}",
        String::from_utf8_lossy(&preview.stderr)
    );
    let args = ["rename", "worker::leaf", "renamed", "--format", "json"];
    let applied = run_with_stats(&resident, &args);

    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    assert_eq!(applied.status.code(), in_process.status.code());
    assert!(
        !cache_hits(&applied).is_empty(),
        "rename did not use resident edits: {}",
        String::from_utf8_lossy(&applied.stderr)
    );
    assert_eq!(applied.stdout, in_process.stdout);
    assert_eq!(
        fs::read(resident.0.join("src/main.wi")).unwrap(),
        expected_main
    );
    assert_eq!(
        fs::read(resident.0.join("src/worker.wi")).unwrap(),
        expected_worker
    );
    for (path, expected) in [
        (
            "src/main.wi",
            "import worker; fn main() { println(worker::renamed(1)); }",
        ),
        (
            "src/worker.wi",
            "pub fn renamed(x: i64) -> i64 { return x + 1; }",
        ),
    ] {
        assert_eq!(fs::read_to_string(resident.0.join(path)).unwrap(), expected);
    }
    for selector in ["worker::renamed", "worker::leaf"] {
        let args = ["refs", selector, "--format", "json"];
        let actual = run_with_stats(&resident, &args);
        let expected = resident.run(&args, false);
        assert_eq!(actual.status.code(), expected.status.code());
        assert_eq!(actual.stdout, expected.stdout);
        assert_eq!(actual.status.success(), selector == "worker::renamed");
    }
}

#[test]
fn semantic_owner_standalone_source_errors_preserve_spelling_and_bytes() {
    let project = Project::new();
    project.write(
        "standalone.wi",
        "pub fn leaf()->i64{return 1;} fn main(){println(leaf());}",
    );
    let checked = project.run(&["check", "./standalone.wi"], true);
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );
    for format in ["human", "json", "ndjson"] {
        let args = [
            "symbol",
            "leaf",
            "--source",
            "./standalone.wi",
            "--format",
            format,
        ];
        let first = project.parity(&args);
        assert!(first.status.success());
    }
    fs::write(project.0.join("standalone.wi"), [0xff, 0xfe, 0x0a]).unwrap();
    for format in ["human", "json", "ndjson"] {
        for command in ["refs", "symbol", "type", "impact", "parallel"] {
            let output = project.parity(&[
                command,
                "leaf",
                "--source",
                "./standalone.wi",
                "--format",
                format,
            ]);
            assert!(!output.status.success());
        }
    }
    fs::remove_file(project.0.join("standalone.wi")).unwrap();
    for format in ["human", "json", "ndjson"] {
        let output = project.parity(&[
            "symbol",
            "leaf",
            "--source",
            "./standalone.wi",
            "--format",
            format,
        ]);
        assert!(!output.status.success());
    }
}

#[cfg(unix)]
#[test]
fn semantic_owner_standalone_symlink_retarget_observes_new_source() {
    use std::os::unix::fs::symlink;
    let project = Project::new();
    project.write(
        "a.wi",
        "pub fn leaf()->i64{return 1;} fn main(){println(leaf());}",
    );
    project.write(
        "b.wi",
        "pub fn leaf()->bool{return true;} fn main(){println(leaf());}",
    );
    let alias = project.0.join("standalone.wi");
    symlink("a.wi", &alias).unwrap();
    let checked = project.run(&["check", "standalone.wi"], true);
    assert!(checked.status.success());
    let args = [
        "type",
        "leaf",
        "--source",
        "standalone.wi",
        "--format",
        "json",
    ];
    let before = project.parity(&args);
    assert!(before.status.success());
    fs::remove_file(&alias).unwrap();
    symlink("b.wi", &alias).unwrap();
    let after = project.parity(&args);
    assert!(after.status.success());
    assert_ne!(before.stdout, after.stdout);
}

#[test]
fn semantic_owner_unavailable_busy_and_incompatible_fall_back_without_waiting_for_work() {
    use std::{net::TcpListener, sync::mpsc, time::Duration};
    let project = Project::new();
    let endpoint = project.0.join("cache/owner/endpoint.json");
    let original = fs::read(&endpoint).unwrap();
    let args = ["refs", "worker::leaf", "--format", "json"];
    let local = project.run(&args, false);
    fs::remove_file(&endpoint).unwrap();
    let unavailable = project.run(&args, true);
    assert_eq!(unavailable.stdout, local.stdout);
    assert_eq!(unavailable.stderr, local.stderr);
    assert_eq!(unavailable.status.code(), local.status.code());
    for compatible in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        fs::write(&endpoint, serde_json::to_vec(&serde_json::json!({"address":address,"token":"test-only","pid":std::process::id()})).unwrap()).unwrap();
        let (release, wait) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut peer, _) = listener.accept().unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let hello = read_owner_frame(&mut peer);
            assert_eq!(hello["token"], "test-only");
            write_owner_frame(
                &mut peer,
                &serde_json::json!({"Hello":{"compatible":compatible}}),
            );
            if compatible {
                let request = read_owner_frame(&mut peer);
                assert!(request.get("Semantic").is_some());
                // Explicitly keep the owner occupied until the client has
                // completed its in-process fallback; no timer releases work.
                wait.recv_timeout(Duration::from_secs(30))
                    .expect("client completed");
            }
        });
        let fallback = project.run(&args, true);
        let _ = release.send(());
        server.join().unwrap();
        assert_eq!(fallback.stdout, local.stdout);
        assert_eq!(fallback.stderr, local.stderr);
        assert_eq!(fallback.status.code(), local.status.code());
    }
    fs::write(endpoint, original).unwrap();
}

#[test]
fn semantic_owner_broken_output_preserves_direct_exit_status() {
    use std::process::Stdio;
    let project = Project::new();
    assert!(
        project
            .run(&["refs", "worker::leaf"], true)
            .status
            .success()
    );
    let invoke = |owner| {
        let mut child = project
            .command(owner)
            .args(["refs", "worker::leaf", "--format", "json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        drop(child.stdout.take());
        child.wait_with_output().unwrap()
    };
    let remote = invoke(true);
    let local = invoke(false);
    assert!(!remote.status.success());
    assert_eq!(remote.status.code(), local.status.code());
    assert_eq!(remote.stderr, local.stderr);
}
