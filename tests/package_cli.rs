#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::SystemTime,
};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        loop {
            let path = std::env::temp_dir().join(format!(
                "willow-package-commands-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("cannot create package fixture: {error}"),
            }
        }
    }
    fn write(&self, path: &str, text: &str) {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    fn package(&self, dir: &str, name: &str, version: &str, deps: &str) {
        self.write(&format!("{dir}/project.toml"), &format!("# Package comment\n[project]\nname = '{name}'\nversion = '{version}' # Version comment\n[willow]\nmanifest-version = 1\n{deps}"));
        self.write(&format!("{dir}/src/main.wi"), "fn main() { println(42); }");
    }
    fn cli(&self, args: &[&str]) -> Output {
        self.cli_from("app", args)
    }
    fn cli_from(&self, dir: &str, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(self.0.join(dir))
            .env("WILLOW_HOME", self.0.join("cache"))
            .args(args)
            .output()
            .unwrap()
    }
    fn git(&self, dir: &str, args: &[&str]) -> String {
        success(
            Command::new("git")
                .current_dir(self.0.join(dir))
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "tag.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap(),
        )
    }
    fn remote(&self, dir: &str, name: &str) -> String {
        self.package(dir, name, "1.0.0", "");
        self.git(dir, &["init", "--initial-branch=main", "--template="]);
        self.git(dir, &["config", "user.name", "Fixture"]);
        self.git(dir, &["config", "user.email", "fixture@example.invalid"]);
        self.release(dir, name, "1.0.0");
        format!("file://{}", self.0.join(dir).display())
    }
    fn release(&self, dir: &str, name: &str, version: &str) {
        self.package(dir, name, version, "");
        self.git(dir, &["add", "project.toml", "src/main.wi"]);
        self.git(dir, &["commit", "-m", version]);
        self.git(dir, &["tag", &format!("v{version}")]);
    }
    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.0.join(path)).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}
fn failure(output: Output, expected: &str) {
    assert!(!output.status.success());
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(text.contains(expected), "{text}");
}
fn snapshot(root: &Path) -> BTreeMap<PathBuf, (SystemTime, Option<Vec<u8>>)> {
    let mut result = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        let metadata = fs::metadata(&path).unwrap();
        let bytes = if metadata.is_file() {
            Some(fs::read(&path).unwrap())
        } else {
            pending.extend(fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
            None
        };
        result.insert(path, (metadata.modified().unwrap(), bytes));
    }
    result
}

#[test]
fn path_add_remove_round_trips_comments_tables_and_dry_run_is_read_only() {
    let f = Fixture::new();
    f.package("lib", "my-library", "1.0.0", "");
    for deps in [
        "",
        "\n# Dependencies comment\n[dependencies]\n# Trailing comment\n",
        "\n[dependencies]\nbase={path='../lib'} # Keep this\n\n[unrelated]\nfoo = 'bar' # untouched\n",
    ] {
        f.package("app", "app", "1.0.0", deps);
        let before = f.read("app/project.toml");
        let state = snapshot(&f.0);
        assert_eq!(
            success(f.cli(&["add", "--path", "../lib", "--dry-run"])),
            "Would Add my_library = { path = \"../lib\" }\nWould resolve 1 dependency packages\n"
        );
        assert_eq!(snapshot(&f.0), state);
        assert_eq!(
            success(f.cli(&["add", "--path", "../lib"])),
            "Add my_library = { path = \"../lib\" }\nResolved 1 dependency packages\n"
        );
        let added = f.read("app/project.toml");
        assert!(added.contains("[dependencies]\n"));
        assert!(added.contains("my_library = { path = \"../lib\" }"));
        assert!(!added.contains("dependencies.my_library"));
        assert!(added.find("[project]").unwrap() < added.find("[dependencies]").unwrap());
        let state = snapshot(&f.0);
        assert!(
            success(f.cli(&["remove", "my_library", "--dry-run"]))
                .starts_with("Would Remove my_library\n")
        );
        assert_eq!(snapshot(&f.0), state);
        assert!(
            success(f.cli(&["update", "--dry-run"])).starts_with("Would Update all dependencies\n")
        );
        assert_eq!(snapshot(&f.0), state);
        assert!(success(f.cli(&["remove", "my_library"])).starts_with("Remove my_library\n"));
        let expected = if deps.is_empty() {
            format!("{before}\n[dependencies]\n")
        } else {
            before
        };
        assert_eq!(f.read("app/project.toml"), expected);
    }
}

#[test]
fn tree_why_all_diamond_paths_and_remove_prunes_lock() {
    let f = Fixture::new();
    f.package("common", "shared", "1.0.0", "");
    f.package(
        "left",
        "left",
        "1.0.0",
        "[dependencies]\nc={path='../common'}\n",
    );
    f.package(
        "right",
        "right",
        "1.0.0",
        "[dependencies]\nc={path='../common'}\n",
    );
    f.package(
        "app",
        "app",
        "1.0.0",
        "[dependencies]\nl={path='../left'}\nr={path='../right'}\n",
    );
    assert_eq!(
        success(f.cli(&["deps", "why", "shared"])),
        "app v1.0.0 -> l: left v1.0.0 -> c: shared v1.0.0\napp v1.0.0 -> r: right v1.0.0 -> c: shared v1.0.0\n"
    );
    assert_eq!(
        success(f.cli(&["deps", "tree"])),
        "app v1.0.0\n  l: left v1.0.0\n    c: shared v1.0.0\n  r: right v1.0.0\n    c: shared v1.0.0 (*)\n"
    );
    assert!(!f.0.join("app/project.lock").exists());
    failure(f.cli(&["deps", "why", "missing"]), "not found");
    success(f.cli(&["remove", "l"]));
    assert!(!f.read("app/project.lock").contains("name = \"left\""));
    assert!(f.read("app/project.lock").contains("name = \"shared\""));
    success(f.cli(&["remove", "r"]));
    assert!(!f.read("app/project.lock").contains("name = \"shared\""));
}

#[test]
fn git_shorthand_stable_update_bounds_breaking_and_cache_preservation() {
    let f = Fixture::new();
    let url = f.remote("remote", "1-web.client");
    f.release("remote", "1-web.client", "1.1.0");
    f.release("remote", "1-web.client", "2.0.0-beta.1");
    f.package("app", "app", "1.0.0", "");
    // Cold-cache dry-run fails without creating even a cache lock or directory.
    let state = snapshot(&f.0);
    failure(f.cli(&["add", &url, "--dry-run"]), "cache_missing_offline");
    assert_eq!(snapshot(&f.0), state);
    let original = f.read("app/project.toml");
    let output = success(f.cli(&["add", &url]));
    assert!(output.contains("Add _1_web_client"));
    assert!(output.contains("version = \"^1.1.0\""));
    let added = f.read("app/project.toml");
    assert!(added.contains("[dependencies]\n_1_web_client = { git = "));
    assert!(!added.contains("branch"));
    f.release("remote", "1-web.client", "1.2.0");
    f.release("remote", "1-web.client", "2.0.0");
    assert_eq!(
        success(f.cli(&["update"])),
        "Update all dependencies\nResolved 1 dependency packages\n"
    );
    assert_eq!(f.read("app/project.toml"), added);
    assert!(f.read("app/project.lock").contains("version = \"1.2.0\""));
    // Seed the exact candidate tree using a separate consumer. Preview must
    // neither fetch nor materialize missing Git trees into the shared cache.
    f.package("preview_seed", "seed", "1.0.0", "");
    success(f.cli_from(
        "preview_seed",
        &["add", "candidate", "--git", &url, "--version", "2"],
    ));
    let state = snapshot(&f.0);
    let preview = success(f.cli(&["update", "_1_web_client", "--breaking", "--dry-run"]));
    assert!(preview.contains("Would Requirement _1_web_client: ^1.1.0 -> ^2.0.0"));
    assert_eq!(snapshot(&f.0), state);
    let output = success(f.cli(&["update", "_1_web_client", "--breaking"]));
    assert!(output.starts_with("Requirement _1_web_client: ^1.1.0 -> ^2.0.0\n"));
    assert!(f.read("app/project.lock").contains("version = \"2.0.0\""));
    let cache = snapshot(&f.0.join("cache"));
    success(f.cli(&["remove", "_1_web_client"]));
    assert_eq!(snapshot(&f.0.join("cache")), cache);
    assert_eq!(
        f.read("app/project.toml"),
        format!("{original}\n[dependencies]\n")
    );
    let state = snapshot(&f.0);
    assert!(success(f.cli(&["add", &url, "--dry-run"])).contains("version = \"^2.0.0\""));
    assert_eq!(snapshot(&f.0), state);
}

#[test]
fn targeted_update_keeps_other_branches_pinned_and_regular_fetch_never_follows() {
    let f = Fixture::new();
    let a = f.remote("a", "a");
    let b = f.remote("b", "b");
    f.package(
        "app",
        "app",
        "1.0.0",
        &format!("[dependencies]\na={{git='{a}',branch='main'}}\nb={{git='{b}',branch='main'}}\n"),
    );
    success(f.cli(&["fetch"]));
    let old = f.read("app/project.lock");
    f.release("a", "a", "1.1.0");
    f.release("b", "b", "1.1.0");
    success(f.cli(&["fetch"]));
    assert_eq!(f.read("app/project.lock"), old);
    success(f.cli(&["update", "a"]));
    let lock: toml::Value = toml::from_str(&f.read("app/project.lock")).unwrap();
    let versions: BTreeMap<_, _> = lock["package"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["name"].as_str().unwrap(), p["version"].as_str().unwrap()))
        .collect();
    assert_eq!(versions["a"], "1.1.0");
    assert_eq!(versions["b"], "1.0.0");
    success(f.cli(&["update"]));
    assert_eq!(
        f.read("app/project.lock")
            .matches("version = \"1.1.0\"")
            .count(),
        2
    );
}

#[test]
fn failed_plan_preserves_manifest_and_lock_and_run_discovers_project_from_children() {
    let f = Fixture::new();
    f.package("app", "app", "1.0.0", "");
    f.package(
        "lib",
        "lib",
        "1.0.0",
        "[dependencies]\nmissing={path='../absent'}\n",
    );
    success(f.cli(&["fetch"]));
    let before = snapshot(&f.0);
    failure(
        f.cli(&["add", "x", "--path", "../lib"]),
        "package_not_found",
    );
    assert_eq!(snapshot(&f.0), before);
    failure(f.cli(&["remove", "absent"]), "unknown dependency");
    assert_eq!(snapshot(&f.0), before);
    f.write("app/src/custom.wi", "fn main() { println(73); }");
    let configured = f
        .read("app/project.toml")
        .replace("[project]", "[project]\nentry = 'src/custom.wi'");
    f.write("app/project.toml", &configured);
    assert_eq!(success(f.cli(&["run", "."])), "73\n");
    assert_eq!(success(f.cli_from("app/src", &["run"])), "73\n");
    assert_eq!(success(f.cli(&["run", "src/main.wi"])), "42\n");
}

#[test]
fn targeted_update_refreshes_reachable_transitives_and_keeps_other_sources() {
    let f = Fixture::new();
    let shared = f.remote("shared", "shared");
    let other = f.remote("other", "other");
    f.package(
        "path",
        "path",
        "1.0.0",
        &format!("[dependencies]\nshared={{git='{shared}',version='1'}}\n"),
    );
    f.package(
        "app",
        "app",
        "1.0.0",
        &format!("[dependencies]\np={{path='../path'}}\no={{git='{other}',version='1'}}\n"),
    );
    success(f.cli(&["fetch"]));
    f.release("shared", "shared", "1.1.0");
    f.release("other", "other", "1.1.0");
    success(f.cli(&["update", "p"]));
    let lock: toml::Value = toml::from_str(&f.read("app/project.lock")).unwrap();
    let versions: BTreeMap<_, _> = lock["package"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["name"].as_str().unwrap(), p["version"].as_str().unwrap()))
        .collect();
    assert_eq!(versions["shared"], "1.1.0");
    assert_eq!(versions["other"], "1.0.0");
}

#[test]
fn editor_preserves_inline_dotted_and_nested_dependency_forms() {
    let f = Fixture::new();
    f.package("lib", "lib", "1.0.0", "");
    for prefix in [
        "dependencies = { base = {path='../lib'} } # Inline\n",
        "dependencies.base = {path='../lib'} # Dotted\n",
        "",
    ] {
        let suffix = if prefix.is_empty() {
            "[dependencies.base] # Named table\npath = '../lib' # Source comment\n\n[extra]\nanswer=42\n"
        } else {
            ""
        };
        f.package("app", "app", "1.0.0", suffix);
        let original = format!("{prefix}{}", f.read("app/project.toml"));
        f.write("app/project.toml", &original);
        success(f.cli(&["add", "added", "--path=../lib"]));
        success(f.cli(&["remove", "added"]));
        assert_eq!(f.read("app/project.toml"), original);
    }
}

#[test]
fn editor_preserves_line_endings_and_final_newline() {
    let f = Fixture::new();
    f.package("lib", "lib", "1.0.0", "");
    f.package("app", "app", "1.0.0", "");
    let base = f.read("app/project.toml");
    for original in [base.trim_end().to_string(), base.replace('\n', "\r\n")] {
        f.write("app/project.toml", &original);
        success(f.cli(&["add", "added", "--path=../lib"]));
        let added = f.read("app/project.toml");
        let newline = if original.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        assert_eq!(added.ends_with('\n'), original.ends_with('\n'));
        assert_eq!(added.matches('\n').count(), added.matches(newline).count());
        success(f.cli(&["remove", "added"]));
        let expected = format!(
            "{}{newline}{newline}[dependencies]{}",
            original.trim_end_matches(['\r', '\n']),
            if original.ends_with('\n') {
                newline
            } else {
                ""
            }
        );
        assert_eq!(f.read("app/project.toml"), expected);
    }
}

#[test]
fn add_resolves_new_transitive_constraints_without_following_locked_branches() {
    let f = Fixture::new();
    let versioned = f.remote("versioned", "versioned");
    let moving = f.remote("moving", "moving");
    f.package("app", "app", "1.0.0", &format!("[dependencies]\nv={{git='{versioned}',version='1'}}\nb={{git='{moving}',branch='main'}}\n"));
    success(f.cli(&["fetch"]));
    f.release("versioned", "versioned", "1.1.0");
    f.release("moving", "moving", "1.1.0");
    f.package(
        "new",
        "new",
        "1.0.0",
        &format!("[dependencies]\nv={{git='{versioned}',version='1.1'}}\n"),
    );
    success(f.cli(&["add", "new", "--path=../new"]));
    let lock: toml::Value = toml::from_str(&f.read("app/project.lock")).unwrap();
    let versions: BTreeMap<_, _> = lock["package"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["name"].as_str().unwrap(), p["version"].as_str().unwrap()))
        .collect();
    assert_eq!(versions["versioned"], "1.1.0");
    assert_eq!(versions["moving"], "1.0.0");
}

fn machine(output: Output, ok: bool) -> serde_json::Value {
    assert_eq!(output.status.success(), ok, "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    assert!(!output.stdout.contains(&0x1b));
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["schema"], 1);
    assert_eq!(value["ok"], ok);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("PackageId"));
    value
}

#[test]
fn machine_metadata_mutations_and_dry_run_preserve_files() {
    let f = Fixture::new();
    f.package("app", "app", "1.0.0", "");
    f.package("leaf", "leaf", "2.0.0", "");
    f.package(
        "lib",
        "lib",
        "1.0.0",
        "[dependencies]\nleaf={path='../leaf'}",
    );
    let original = f.read("app/project.toml");
    for format in ["json", "ndjson"] {
        let preview = machine(
            f.cli(&[
                "add",
                "a",
                "--path",
                "../lib",
                "--dry-run",
                "--format",
                format,
            ]),
            true,
        );
        assert_eq!(preview["applied"], false);
        assert_eq!(preview["manifest_changed"], true);
        assert_eq!(preview["lockfile_changed"], true);
        assert_eq!(preview["changes"][0]["alias"], "a");
        assert_eq!(preview["changes"][0]["resolved_after"]["version"], "1.0.0");
        assert_eq!(preview["transitive_changes"][0]["after"]["name"], "leaf");
        assert_eq!(preview["packages_added"].as_array().unwrap().len(), 2);
        assert_eq!(f.read("app/project.toml"), original);
        assert!(!f.0.join("app/project.lock").exists());
        assert!(!f.0.join("cache").exists());
    }
    let applied = machine(f.cli(&["add", "a", "--path=../lib", "--format=json"]), true);
    assert_eq!(applied["applied"], true);
    let lock = f.read("app/project.lock");
    let first = machine(f.cli(&["metadata", "--format=json"]), true);
    assert_eq!(
        first,
        machine(f.cli(&["metadata", "--format=ndjson"]), true)
    );
    assert_eq!(first["root_package"]["name"], "app");
    let packages = first["packages"].as_array().unwrap();
    assert_eq!(packages.len(), 3);
    let lib = packages.iter().find(|p| p["id"]["name"] == "lib").unwrap();
    assert_eq!(lib["aliases"], serde_json::json!(["a"]));
    assert_eq!(lib["direct"], true);
    assert_eq!(lib["id"]["revision"], serde_json::Value::Null);
    assert_eq!(lib["dependencies"][0]["package"]["name"], "leaf");
    let why = machine(f.cli(&["deps", "why", "leaf", "--format=json"]), true);
    assert_eq!(why["packages"].as_array().unwrap().len(), 3);
    let tree = machine(f.cli(&["deps", "tree", "--format=ndjson"]), true);
    assert_eq!(tree["packages"], first["packages"]);
    let update = machine(f.cli(&["update", "--dry-run", "--format=json"]), true);
    assert_eq!(update["changes"], serde_json::json!([]));
    assert_eq!(update["transitive_changes"], serde_json::json!([]));
    assert_eq!(update["lockfile_changed"], false);
    let removal = machine(f.cli(&["remove", "a", "--dry-run", "--format=json"]), true);
    assert_eq!(removal["changes"][0]["resolved_before"]["name"], "lib");
    assert!(removal["changes"][0]["resolved_after"].is_null());
    assert_eq!(removal["transitive_changes"][0]["before"]["name"], "leaf");
    assert_eq!(f.read("app/project.lock"), lock);
    machine(f.cli(&["remove", "a", "--format=ndjson"]), true);
}

#[test]
fn machine_errors_cover_parse_manifest_alias_and_lock_boundaries() {
    let f = Fixture::new();
    f.package("app", "app", "1.0.0", "");
    f.package("lib", "lib", "1.0.0", "");
    for format in ["json", "ndjson"] {
        assert_eq!(
            machine(f.cli(&["add", "--format", format]), false)["error"]["kind"],
            "package_command_failed"
        );
        assert_eq!(
            machine(f.cli(&["fetch", "--locked", "--format", format]), false)["error"]["kind"],
            "lockfile_missing"
        );
        assert_eq!(
            machine(
                f.cli(&["add", "bad-alias", "--path=../lib", "--format", format]),
                false
            )["error"]["kind"],
            "dependency_alias_invalid"
        );
    }
    machine(
        f.cli(&["add", "lib", "--path=../lib", "--format=json"]),
        true,
    );
    assert_eq!(
        machine(
            f.cli(&["add", "lib", "--path=../lib", "--format=json"]),
            false
        )["error"]["kind"],
        "dependency_alias_conflict"
    );
    f.write("app/src/lib.wi", "module lib;");
    assert_eq!(
        machine(f.cli(&["metadata", "--format=json"]), false)["error"]["kind"],
        "dependency_alias_conflict"
    );
    fs::remove_file(f.0.join("app/src/lib.wi")).unwrap();
    f.package("lib", "lib", "2.0.0", "");
    assert_eq!(
        machine(f.cli(&["fetch", "--locked", "--format=json"]), false)["error"]["kind"],
        "lockfile_stale"
    );
    f.write("app/project.toml", "invalid toml");
    assert_eq!(
        machine(f.cli(&["metadata", "--format=json"]), false)["error"]["kind"],
        "manifest_invalid"
    );
    f.write(
        "app/project.toml",
        "[project]\nname='app'\nversion='1.0.0'\n[willow]\nmanifest-version=99",
    );
    assert_eq!(
        machine(f.cli(&["metadata", "--format=json"]), false)["error"]["kind"],
        "unsupported_manifest_version"
    );
}

#[test]
fn machine_git_update_reports_exact_revision_delta() {
    let f = Fixture::new();
    f.package("app", "app", "1.0.0", "");
    let url = f.remote("remote", "library");
    let added = machine(f.cli(&["add", "lib", "--git", &url, "--format=json"]), true);
    let old_revision = added["resolved"][0]["revision"].as_str().unwrap();
    assert_eq!(old_revision.len(), 40);
    f.release("remote", "library", "1.1.0");
    let updated = machine(f.cli(&["update", "lib", "--format=ndjson"]), true);
    assert_eq!(updated["manifest_changed"], false);
    assert_eq!(
        updated["changes"][0]["resolved_before"]["revision"],
        old_revision
    );
    assert_eq!(updated["changes"][0]["resolved_after"]["version"], "1.1.0");
    assert_ne!(updated["resolved"][0]["revision"], old_revision);
    assert_eq!(updated["transitive_changes"], serde_json::json!([]));
}

#[test]
fn machine_dry_run_reports_direct_dependency_removed_from_manifest() {
    for count in [1, 16, 64] {
        let f = Fixture::new();
        let aliases: Vec<_> = (0..count).map(|i| format!("a{i:04}")).collect();
        let mut deps = String::from("[dependencies]\n");
        for alias in &aliases {
            deps.push_str(&format!("{alias}={{path='../lib'}}\n"));
        }
        f.package("app", "app", "1.0.0", &deps);
        f.package("lib", "library", "1.0.0", "");
        machine(f.cli(&["fetch", "--format=json"]), true);
        f.package("app", "app", "1.0.0", "");
        let manifest = f.read("app/project.toml");
        let lock = f.read("app/project.lock");
        for format in ["json", "ndjson"] {
            let result = machine(f.cli(&["update", "--dry-run", "--format", format]), true);
            assert_eq!(result["lockfile_changed"], true);
            assert_eq!(result["manifest_changed"], false);
            assert_eq!(result["applied"], false);
            let changes = result["changes"].as_array().unwrap();
            assert_eq!(changes.len(), count);
            for (change, alias) in changes.iter().zip(&aliases) {
                assert_eq!(change["alias"], *alias);
                assert_eq!(change["resolved_before"]["name"], "library");
                assert!(change["resolved_after"].is_null());
            }
            assert_eq!(result["transitive_changes"], serde_json::json!([]));
            assert_eq!(f.read("app/project.toml"), manifest);
            assert_eq!(f.read("app/project.lock"), lock);
            eprintln!(
                "removed_aliases={count} format={format} reported_changes={}",
                changes.len()
            );
        }
    }
}

#[test]
fn tidy_uses_all_root_modules_and_preserves_alias_identity() {
    let f = Fixture::new();
    f.package("lib", "lib", "1.0.0", "");
    f.write(
        "lib/src/util.wi",
        "module util; pub fn value() -> i64 { return 1; }",
    );
    f.package(
        "app",
        "app",
        "1.0.0",
        "[dependencies]\na={path='../lib'}\nb={path='../lib'}\nc={path='../lib'}",
    );
    f.write(
        "app/src/main.wi",
        "// import c::util;\nfn main() { println(42); }",
    );
    // Neither file is reachable from main. Item and module aliases both count.
    f.write(
        "app/src/extra.wi",
        "module extra; import a::util::value as v;",
    );
    f.write(
        "app/src/nested/mod.wi",
        "module nested; import b::util as renamed;",
    );
    let before = snapshot(&f.0.join("app"));
    let report: serde_json::Value =
        serde_json::from_str(&success(f.cli(&["tidy", "--format=json"]))).unwrap();
    assert_eq!(report["used"], serde_json::json!(["a", "b"]));
    assert_eq!(report["unused"], serde_json::json!(["c"]));
    assert_eq!(report["modules"], 4);
    assert_eq!(report["imports"], 2);
    let ndjson = success(f.cli(&["tidy", "--format=ndjson"]));
    assert_eq!(ndjson.lines().count(), 1);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&ndjson).unwrap(),
        report
    );
    let human = success(f.cli(&["tidy"]));
    for line in ["a: used", "b: used", "c: unused"] {
        assert!(human.contains(line), "{human}");
    }
    assert_eq!(before, snapshot(&f.0.join("app")));
}

#[test]
fn tidy_does_not_count_transitive_aliases_as_root_usage() {
    let f = Fixture::new();
    f.package("leaf", "leaf", "1.0.0", "");
    f.write(
        "leaf/src/util.wi",
        "module util; pub fn value() -> i64 { return 1; }",
    );
    f.package(
        "middle",
        "middle",
        "1.0.0",
        "[dependencies]\nleaf={path='../leaf'}",
    );
    f.write("middle/src/util.wi", "module util; import leaf::util;");
    f.package(
        "app",
        "app",
        "1.0.0",
        "[dependencies]\nleaf={path='../leaf'}\nmiddle={path='../middle'}",
    );
    f.write("app/src/main.wi", "import middle::util; fn main() {}");
    let report: serde_json::Value =
        serde_json::from_str(&success(f.cli(&["tidy", "--format=json"]))).unwrap();
    assert_eq!(report["unused"], serde_json::json!(["leaf"]));
    assert_eq!(report["used"], serde_json::json!(["middle"]));
}

#[test]
fn tidy_refuses_incomplete_graphs_and_invalid_source_layout() {
    let f = Fixture::new();
    f.package("lib", "lib", "1.0.0", "");
    f.package("app", "app", "1.0.0", "[dependencies]\ndep={path='../lib'}");
    for source in [
        "import dep::missing;",
        "import missing;",
        "fn broken( {",
        "fn main() { @ }",
        "import std::missing;",
    ] {
        f.write("app/src/main.wi", source);
        machine_failure(f.cli(&["tidy", "--format=json"]), "tidy_analysis_failed");
    }
    f.write("app/src/main.wi", "import other; fn main() {}");
    f.write("app/src/other.wi", "module other; import main;");
    failure(f.cli(&["tidy"]), "tidy_analysis_failed");
    f.write("app/src/main.wi", "fn main() {}");
    f.write("app/src/other.wi", "module wrong;");
    failure(f.cli(&["tidy"]), "tidy_analysis_failed");
    f.write("app/src/dep.wi", "module dep;");
    failure(f.cli(&["tidy"]), "dependency_alias_conflict");
}

#[test]
fn maintenance_empty_project_and_option_validation() {
    let f = Fixture::new();
    f.package("app", "app", "1.0.0", "");
    for command in ["tidy", "outdated"] {
        let value: serde_json::Value =
            serde_json::from_str(&success(f.cli(&[command, "--format=json"]))).unwrap();
        assert_eq!(value["ok"], true);
        assert_eq!(value["kind"], format!("package.{command}"));
        for option in [
            "--fix",
            "--dry-run",
            "--breaking",
            "--format=invalid",
            "unexpected",
        ] {
            assert!(
                !f.cli(&[command, option]).status.success(),
                "{command} {option}"
            );
        }
        success(f.cli_from("app/src", &[command, "--project-dir=."]));
    }
    machine_failure(
        f.cli(&["outdated", "--offline", "--format=json"]),
        "network_required",
    );
    assert!(!f.0.join("cache").exists());
}

#[test]
fn outdated_reports_compatible_and_breaking_file_git_releases_without_mutation() {
    let f = Fixture::new();
    let url = f.remote("remote", "lib");
    f.package("local", "local", "1.0.0", "");
    f.package("app", "app", "1.0.0", &format!("[dependencies]\ndep={{git='{url}',version='^1'}}\nduplicate={{git='{url}',version='^1'}}\npinned={{git='{url}',tag='v1.0.0'}}\nlocal={{path='../local'}}"));
    success(f.cli(&["fetch"]));
    f.release("remote", "lib", "1.6.2");
    f.release("remote", "lib", "2.0.0");
    f.release("remote", "lib", "3.0.0-beta.1");
    let before = snapshot(&f.0.join("app"));
    let report: serde_json::Value =
        serde_json::from_str(&success(f.cli(&["outdated", "--format=json"]))).unwrap();
    let rows = report["dependencies"].as_array().unwrap();
    for alias in ["dep", "duplicate"] {
        let row = rows.iter().find(|r| r["alias"] == alias).unwrap();
        assert_eq!(row["current"], "1.0.0");
        assert_eq!(row["compatible"], "1.6.2");
        assert_eq!(row["breaking"], "2.0.0");
    }
    assert_eq!(
        rows.iter().find(|r| r["alias"] == "local").unwrap()["skipped"],
        "path_dependency"
    );
    assert_eq!(
        rows.iter().find(|r| r["alias"] == "pinned").unwrap()["skipped"],
        "pinned_selector"
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&success(
            f.cli(&["outdated", "--format=ndjson"])
        ))
        .unwrap(),
        report
    );
    let human = success(f.cli(&["outdated"]));
    assert!(
        human.contains("dep 1.0.0 (requirement: ^1): compatible 1.6.2; breaking 2.0.0"),
        "{human}"
    );
    assert_eq!(before, snapshot(&f.0.join("app")));
    let cache_before = snapshot(&f.0.join("cache"));
    failure(f.cli(&["outdated", "--offline"]), "network_required");
    assert_eq!(cache_before, snapshot(&f.0.join("cache")));
}

#[test]
fn outdated_fails_on_unreachable_remote_and_mismatched_selected_tag() {
    let f = Fixture::new();
    let url = f.remote("remote", "lib");
    f.package(
        "app",
        "app",
        "1.0.0",
        &format!("[dependencies]\ndep={{git='{url}',version='^1'}}"),
    );
    success(f.cli(&["fetch"]));
    f.git("remote", &["tag", "v1.9.0"]);
    machine_failure(
        f.cli(&["outdated", "--format=json"]),
        "tag_manifest_version_mismatch",
    );
    fs::rename(f.0.join("remote"), f.0.join("gone")).unwrap();
    machine_failure(f.cli(&["outdated", "--format=json"]), "source_unreachable");
}

fn machine_failure(output: Output, kind: &str) {
    assert!(!output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["error"]["kind"], kind, "{value}");
    assert!(
        output.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn tidy_ignores_strings_and_counts_repeated_imports_without_duplicate_results() {
    let f = Fixture::new();
    f.package("lib", "lib", "1.0.0", "");
    f.write(
        "lib/src/util.wi",
        "module util; pub fn value() -> i64 { return 1; }",
    );
    f.package(
        "app",
        "app",
        "1.0.0",
        "[dependencies]\nused={path='../lib'}\nunused={path='../lib'}",
    );
    f.write("app/src/main.wi", "import used::util as a; import used::util as b; fn main() { println(\"import unused::util;\"); }");
    let report: serde_json::Value =
        serde_json::from_str(&success(f.cli(&["tidy", "--format=json"]))).unwrap();
    assert_eq!(report["used"], serde_json::json!(["used"]));
    assert_eq!(report["unused"], serde_json::json!(["unused"]));
    assert_eq!(report["imports"], 2);
    assert_eq!(report["modules"], 2);
}

#[test]
fn outdated_without_lock_reports_resolved_baseline_without_creating_lock() {
    let f = Fixture::new();
    let url = f.remote("remote", "lib");
    f.release("remote", "lib", "1.5.0");
    f.release("remote", "lib", "2.0.0");
    f.package(
        "app",
        "app",
        "1.0.0",
        &format!("[dependencies]\ndep={{git='{url}',version='^1'}}"),
    );
    let before = snapshot(&f.0.join("app"));
    let report: serde_json::Value =
        serde_json::from_str(&success(f.cli(&["outdated", "--format=json"]))).unwrap();
    let row = &report["dependencies"][0];
    assert_eq!(row["current"], "1.5.0");
    assert!(row["compatible"].is_null());
    assert_eq!(row["breaking"], "2.0.0");
    assert_eq!(before, snapshot(&f.0.join("app")));
}

/// A real child-process sentinel makes an accidental curl invocation observable
/// on every host, without any network access or process-global environment edits.
fn native_preview_fixture(warm: bool) -> Fixture {
    use object::write::{Object, Symbol, SymbolSection};
    let f = Fixture::new();
    f.package("lib", "base", "1.0.0", "");
    f.package("extra", "extra", "1.0.0", "");
    f.package(
        "app",
        "app",
        "1.0.0",
        "[dependencies]\nbase={path='../lib'}\n",
    );
    let target = target_lexicon::HOST.to_string();
    let (format, abi) = if target.ends_with("windows-msvc") {
        (object::BinaryFormat::Coff, "c-msvc")
    } else if target.ends_with("apple-darwin") {
        (object::BinaryFormat::MachO, "c-darwin")
    } else {
        (object::BinaryFormat::Elf, "c-sysv")
    };
    let arch_name = target_lexicon::HOST.architecture.to_string();
    let arch = if arch_name == "aarch64" {
        object::Architecture::Aarch64
    } else {
        object::Architecture::X86_64
    };
    let mut object = Object::new(format, arch, object::Endianness::Little);
    let section = object.section_id(object::write::StandardSection::Text);
    object.append_section_data(section, &[0xc3], 1);
    object.add_symbol(Symbol {
        name: b"native_preview_answer".to_vec(),
        value: 0,
        size: 1,
        kind: object::SymbolKind::Text,
        scope: object::SymbolScope::Linkage,
        weak: false,
        section: SymbolSection::Section(section),
        flags: object::SymbolFlags::None,
    });
    let bytes = object.write().unwrap();
    let mut archive = format!(
        "!<arch>\n{:<16}{:<12}{:<6}{:<6}{:<8o}{:<10}`\n",
        "entry.o/",
        0,
        0,
        0,
        0o100644,
        bytes.len()
    )
    .into_bytes();
    archive.extend(&bytes);
    if !bytes.len().is_multiple_of(2) {
        archive.push(b'\n');
    }
    let payload = f.0.join("payload.a");
    fs::write(&payload, &archive).unwrap();
    let digest = willow_compiler::toolchain::native::digest_file(&payload).unwrap();
    let native = format!(
        r#"
[native]
roots = ["sample"]
[native.libraries.sample]
name = "sample"
version = "1"
license = "MIT"
provenance = "test fixture"
[native.libraries.sample.targets."{target}"]
source = {{ kind = "artifact", url = "https://example.invalid/library.a" }}
digest = "{digest}"
architecture = "{arch_name}"
abi = "{abi}"
abi-version = "1"
linkage = "static"
inputs = [{{ kind = "file", value = "artifact" }}]
"#
    );
    f.write("app/project.toml", &(f.read("app/project.toml") + &native));
    if warm {
        let directory = f.0.join("app/.willow/native").join(&digest);
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("artifact"), archive).unwrap();
        // Cover existing root lock preservation as well as missing-lock previews.
        success(f.cli(&["fetch", "--offline"]));
    }
    f.write("bin/sentinel.rs", r#"fn main() {
        std::fs::write(std::env::var_os("NATIVE_PREVIEW_CURL_MARKER").unwrap(), b"invoked").unwrap();
        std::process::exit(97);
    }"#);
    let curl =
        f.0.join("bin")
            .join(if cfg!(windows) { "curl.exe" } else { "curl" });
    success(
        Command::new("rustc")
            .args(["--edition=2024", "--crate-name=native_preview_curl"])
            .arg(f.0.join("bin/sentinel.rs"))
            .arg("-o")
            .arg(curl)
            .output()
            .unwrap(),
    );
    f
}
fn assert_native_previews_read_only(f: &Fixture, expected_error: Option<&str>) {
    let marker = f.0.join("curl-invoked");
    let mut paths = vec![f.0.join("bin")];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let path = std::env::join_paths(paths).unwrap();
    let before = snapshot(&f.0);
    for args in [
        vec!["add", "--path", "../extra", "--dry-run"],
        vec!["remove", "base", "--dry-run"],
        vec!["update", "--dry-run"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(f.0.join("app"))
            .env("WILLOW_HOME", f.0.join("cache"))
            .env("PATH", &path)
            .env("NATIVE_PREVIEW_CURL_MARKER", &marker)
            .args(&args)
            .output()
            .unwrap();
        assert!(!marker.exists(), "{args:?} invoked curl during a preview");
        assert_eq!(
            snapshot(&f.0),
            before,
            "{args:?} changed files, directories, contents or modification times"
        );
        match expected_error {
            Some(error) => failure(output, error),
            None => {
                assert!(success(output).starts_with("Would "));
            }
        }
    }
}
#[test]
fn native_package_previews_cold_cache_have_no_network_or_filesystem_effects() {
    let f = native_preview_fixture(false);
    assert_native_previews_read_only(&f, Some("native_cache_missing_offline"));
}
#[test]
fn native_package_previews_warm_cache_verify_without_writes_or_network() {
    let f = native_preview_fixture(true);
    assert_native_previews_read_only(&f, None);
    // A cached payload is still verified; corrupt bytes cannot be accepted or
    // replaced by fetching during a preview.
    let cache = f.0.join("app/.willow/native");
    let entry = fs::read_dir(&cache)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
        .join("artifact");
    fs::write(entry, b"corrupt").unwrap();
    assert_native_previews_read_only(&f, Some("native_digest_mismatch"));
}

#[test]
fn json_standard_module_is_shared_with_path_dependency() {
    let f = Fixture::new();
    f.package("lib", "codec", "1.0.0", "");
    f.write(
        "lib/src/codec.wi",
        r#"
import std::json;
import std::json::Value;
pub fn read() -> Value { return json::parse("{\"x\":42}").unwrap(); }
"#,
    );
    f.package(
        "app",
        "app",
        "1.0.0",
        "[dependencies]\ncodec={path=\"../lib\"}\n",
    );
    f.write(
        "app/src/main.wi",
        r#"
import codec::codec;
import std::json;
fn main() { println(json::serialize(codec::read()).unwrap()); }
"#,
    );
    for _ in 0..2 {
        let output = f.cli(&["run"]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), "{\"x\":42}\n");
    }
}
