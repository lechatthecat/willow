#![allow(
    clippy::unwrap_used,
    reason = "Process fixtures fail immediately on invalid setup or observations"
)]

//! Process ownership and CLI boundary tests. Readiness and completion are
//! explicit pipe/lock/join events; elapsed time never orders test actions.
use serde_json::Value;
use std::{
    fs,
    io::Read,
    path::PathBuf,
    process::{Command, Output, Stdio},
    sync::{
        Arc, Barrier,
        atomic::{AtomicU64, Ordering},
    },
};

struct Project(PathBuf);
impl Project {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "willow-compiler-owner-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        fs::write(
            path.join("main.wi"),
            "fn leaf() -> i64 { return 1; } fn main() { leaf(); }\n",
        )
        .unwrap();
        Self(path)
    }
    fn directory(&self) -> PathBuf {
        self.0.join("cache/owner")
    }
    fn command(&self) -> Command {
        self.configure_command(Command::new(env!("CARGO_BIN_EXE_willow")))
    }
    fn configure_command(&self, mut command: Command) -> Command {
        command
            .current_dir(&self.0)
            // A fixture owns its registry. Other parallel projects must
            // not evict this owner between two protocol observations.
            .env("HOME", &self.0)
            .env("USERPROFILE", &self.0)
            .env("WILLOW_QUERY_CACHE_DIR", self.0.join("cache"))
            .env("WILLOW_QUERY_CACHE_STATS", "1")
            .env("WILLOW_QUERY_STATS", "1")
            .env_remove("WILLOW_QUERY_CACHE")
            .env_remove("WILLOW_COMPILER_OWNER");
        command
    }
    fn check(&self, source: &str) -> Output {
        let result = self.command().args(["check", source]).output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        result
    }
    fn endpoint(&self) -> Value {
        serde_json::from_slice(&fs::read(self.directory().join("endpoint.json")).unwrap()).unwrap()
    }
}
impl Drop for Project {
    fn drop(&mut self) {
        if self.directory().exists() {
            let _ = willow_compiler::compiler_db::owner::stop(&self.directory());
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}
fn is_retained_noop(output: &Output) -> bool {
    let log = stderr(output);
    log.contains("\"changed_sources\":0")
        && !log.contains("\"resident_producer\":\"authoritative\"")
}

#[test]
fn concurrent_clients_elect_one_owner_and_share_unchanged_revision() {
    let project = Arc::new(Project::new());
    let ready = Arc::new(Barrier::new(5));
    let workers: Vec<_> = (0..4)
        .map(|_| {
            let project = Arc::clone(&project);
            let ready = Arc::clone(&ready);
            std::thread::spawn(move || {
                ready.wait();
                project.check("main.wi")
            })
        })
        .collect();
    ready.wait();
    let outputs: Vec<_> = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect();
    let cold = outputs
        .iter()
        .filter(|output| stderr(output).contains("\"resident_producer\":\"authoritative\""))
        .count();
    assert_eq!(cold, 1);
    let before = project.endpoint();
    project.check("./main.wi");
    assert_eq!(project.endpoint(), before);
    fs::write(
        project.0.join("main.wi"),
        "fn leaf() -> i64 { return 222; } fn main() { leaf(); }\n",
    )
    .unwrap();
    let edited = stderr(&project.check("main.wi"));
    assert!(edited.contains("declaration_records=0"), "{edited}");
    assert!(edited.contains("\"typed_bodies_evaluated\":1"), "{edited}");
    assert_eq!(project.endpoint(), before);
}

#[test]
fn owner_reuses_canonical_source_and_cache_aliases() {
    let project = Project::new();
    project.check("main.wi");
    let endpoint = project.endpoint();
    let absolute = project.0.join("main.wi").to_str().unwrap().to_owned();
    project.check(&absolute);
    assert_eq!(project.endpoint(), endpoint);
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(project.0.join("cache"), project.0.join("alias-cache")).unwrap();
        std::os::unix::fs::symlink(project.0.join("main.wi"), project.0.join("alias.wi")).unwrap();
        let output = project
            .command()
            .env("WILLOW_QUERY_CACHE_DIR", project.0.join("alias-cache"))
            .args(["check", "alias.wi"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        assert_eq!(project.endpoint(), endpoint);
        // Cache and source aliases resolve to the same OS-held domain.
        let lock = fs::File::open(project.directory().join("owner.lock")).unwrap();
        assert!(matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)));
        assert!(!project.0.join("alias-cache/owner/owner").exists());
    }
}

#[test]
fn owner_configuration_change_retires_before_replacement_and_ignores_pid() {
    let project = Project::new();
    project.check("main.wi");
    let original = project.endpoint();
    let mut stale_pid = original.clone();
    stale_pid["pid"] = serde_json::json!(std::process::id());
    fs::write(
        project.directory().join("endpoint.json"),
        serde_json::to_vec(&stale_pid).unwrap(),
    )
    .unwrap();
    project.check("main.wi");
    assert_eq!(project.endpoint()["token"], original["token"]);
    let output = project
        .command()
        .env("WILLOW_WORKERS", "1")
        .args(["check", "main.wi"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert_ne!(project.endpoint()["token"], original["token"]);
    assert!(stderr(&output).contains("declaration_records="));
}

#[test]
fn owner_crash_and_stale_endpoint_restart_with_new_ownership() {
    let project = Project::new();
    // The first check creates the private directory, then relinquishes it.
    project.check("main.wi");
    willow_compiler::compiler_db::owner::stop(&project.directory()).unwrap();
    let mut child = launch_owner(&project);
    let original = project.endpoint();
    project.check("main.wi");
    assert_eq!(project.endpoint(), original);
    // Kill only the child handle this test created. Never act on an endpoint PID.
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(project.endpoint(), original);
    #[cfg(unix)]
    assert!(
        !std::env::temp_dir()
            .join(format!("willow-units-{}-0/artifacts.pack", child.id()))
            .exists()
    );
    project.check("main.wi");
    assert_ne!(project.endpoint()["token"], original["token"]);
}

fn diagnostic_text(output: &Output) -> String {
    stderr(output)
        .lines()
        .filter(|line| {
            !line.starts_with("willow-query-cache") && !line.starts_with("[query-stats]")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn retained_owner_diagnostics_match_disabled_cache_and_recover_after_error() {
    let project = Project::new();
    project.check("main.wi");
    let before = project.endpoint();
    for source in [
        "fn leaf() -> i64 { return true; } fn main() { leaf(); }",
        "fn leaf() -> i64 { return 222; } fn main() { leaf(); }",
        "fn helper() { let a = 1; } fn main() { helper(); let c=Channel<i64>::new(); c.recv(); }",
    ] {
        fs::write(project.0.join("main.wi"), source).unwrap();
        for format in ["human", "ndjson"] {
            let cached = project
                .command()
                .args(["check", "main.wi", "--format", format])
                .output()
                .unwrap();
            let cold = project
                .command()
                .env("WILLOW_QUERY_CACHE", "0")
                .args(["check", "main.wi", "--format", format])
                .output()
                .unwrap();
            assert_eq!(cached.status.code(), cold.status.code());
            if format == "human" {
                assert_eq!(diagnostic_text(&cached), diagnostic_text(&cold));
            } else {
                let records = |bytes: &[u8]| {
                    String::from_utf8_lossy(bytes)
                        .lines()
                        .map(|line| {
                            let mut value: Value = serde_json::from_str(line).unwrap();
                            value.as_object_mut().unwrap().remove("stream_id");
                            value
                        })
                        .collect::<Vec<_>>()
                };
                assert_eq!(records(&cached.stdout), records(&cold.stdout));
            }
        }
    }
    assert_eq!(project.endpoint(), before);
}

#[test]
fn owner_effects_publish_changed_records_and_relocate_untouched_functions() {
    exercise_projection(false);
}

fn check_selected_effects(project: &Project, selector: &str, records: usize) {
    compare_effects(project, selector, records, 0);
}
fn compare_effects(project: &Project, selector: &str, records: usize, status: i32) -> Output {
    let args = [
        "effects",
        selector,
        "--source",
        "main.wi",
        "--format",
        "json",
        "--explain",
        "--show-id",
    ];
    let retained = project.command().args(args).output().unwrap();
    let cold = project
        .command()
        .env("WILLOW_QUERY_CACHE", "0")
        .args(args)
        .output()
        .unwrap();
    assert_eq!(cold.status.code(), Some(status), "{}", stderr(&cold));
    assert_eq!(retained.status.code(), cold.status.code());
    assert_eq!(
        String::from_utf8_lossy(&retained.stdout),
        String::from_utf8_lossy(&cold.stdout),
        "{selector}"
    );
    assert!(
        stderr(&retained).contains(&format!("\"records_loaded\":{records}")),
        "{}",
        stderr(&retained)
    );
    retained
}

#[test]
fn owner_effects_rebase_lexical_ids_and_replace_component_proofs() {
    for (body, selector, count, status) in [
        (
            "fn main(){let n=1;let f=|x:i64|x+n;println(f(2));}",
            "main",
            3,
            0,
        ),
        ("fn a(){} fn main(){let a=3;}", "a", 1, 1),
        (
            "fn main(){let n=1; let f=|x:i64| leaf(x)+n;println(f(2));}",
            "main",
            4,
            0,
        ),
        (
            "fn a(x:i64)->i64{if x==0{return leaf(x);}return b(x);} fn b(x:i64)->i64{return a(x);} fn main(){println(a(2));}",
            "a",
            3,
            0,
        ),
        (
            "fn value<T>(t:T)->i64{return leaf(1);} fn main(){println(value(1));println(value(true));}",
            "value",
            2,
            0,
        ),
    ] {
        let project = Project::new();
        for change in ["x", "x+x", "x", "1"] {
            let text = format!("fn leaf(x:i64)->i64{{return {change};}} {body}");
            fs::write(project.0.join("main.wi"), text).unwrap();
            let check = project.check("main.wi");
            if change != "x" {
                assert!(
                    stderr(&check).contains("regions_checked"),
                    "{}",
                    stderr(&check)
                );
            }
            compare_effects(&project, selector, count, status);
        }
    }
}

#[test]
fn owner_effects_inventory_activates_receivers_and_transitive_templates() {
    let project = Project::new();
    let integer = "println(new Box<i64>().value(1));";
    let boolean = "println(new Box<bool>().value(true));";
    for calls in [
        integer,
        "println(new Box<i64>().value(2));",
        "",
        boolean,
        integer,
        "",
    ] {
        fs::write(
            project.0.join("main.wi"),
            format!("class Box<T>{{pub fn value(self,x:T)->T{{return x;}}}} fn main(){{{calls}}}"),
        )
        .unwrap();
        project.check("main.wi");
        compare_effects(&project, "Box::value", 1, i32::from(calls.is_empty()));
        check_selected_effects(&project, "main", if calls.is_empty() { 1 } else { 3 });
    }
    let project = Project::new();
    for calls in [
        "",
        "println(wrap(1));",
        "println(wrap(true));",
        "",
        "println(wrap(2));",
    ] {
        fs::write(project.0.join("main.wi"),format!("fn id<T>(v:T)->T{{return v;}} fn wrap<T>(v:T)->T{{return id(v);}} fn main(){{{calls}}}")).unwrap();
        project.check("main.wi");
        compare_effects(&project, "wrap", 2, i32::from(calls.is_empty()));
        compare_effects(&project, "id", 1, i32::from(calls.is_empty()));
        check_selected_effects(&project, "main", if calls.is_empty() { 1 } else { 3 });
    }
}

#[test]
fn owner_effects_inventory_tracks_imported_instances() {
    let project = Project::new();
    fs::write(project.0.join("prov.wi"), "pub fn id<T>(v:T)->T{return v;}").unwrap();
    for calls in [
        "",
        "println(wrap(1));",
        "println(wrap(true));",
        "",
        "println(wrap(1));",
    ] {
        let source =
            format!("import prov; fn wrap<T>(v:T)->T{{return prov::id(v);}} fn main(){{{calls}}}");
        fs::write(project.0.join("main.wi"), source).unwrap();
        let output = project.check("main.wi");
        assert!(!stderr(&output).contains("W2003"));
        compare_effects(&project, "id", 1, i32::from(calls.is_empty()));
        compare_effects(&project, "wrap", 2, i32::from(calls.is_empty()));
        check_selected_effects(&project, "main", if calls.is_empty() { 1 } else { 3 });
    }
}

#[test]
fn owner_effects_inventory_expands_in_the_provider_scope() {
    let project = Project::new();
    fs::write(
        project.0.join("prov.wi"),
        "pub fn id<T>(v:T)->T{return v;} pub fn wrap<T>(v:T)->T{return id(v);}",
    )
    .unwrap();
    for calls in [
        "",
        "println(prov::wrap(1));",
        "println(prov::wrap(true));",
        "",
        "println(prov::wrap(1));",
    ] {
        let source = format!("import prov; fn main(){{{calls}}}");
        fs::write(project.0.join("main.wi"), source).unwrap();
        let output = project.check("main.wi");
        assert!(!stderr(&output).contains("resident_fallback"));
        compare_effects(&project, "id", 1, i32::from(calls.is_empty()));
        compare_effects(&project, "wrap", 2, i32::from(calls.is_empty()));
        check_selected_effects(&project, "main", if calls.is_empty() { 1 } else { 3 });
    }
}

#[test]
fn owner_effects_inventory_projects_imported_receiver_dependencies() {
    let project = Project::new();
    fs::write(project.0.join("prov.wi"),"pub fn id<T>(v:T)->T{return v;} pub class Box<T>{pub fn value(self,v:T)->T{return id(v);}}").unwrap();
    for calls in [
        "",
        "println(new prov::Box<i64>().value(1));",
        "",
        "println(new prov::Box<bool>().value(true));",
        "println(new prov::Box<i64>().value(2));",
        "",
    ] {
        fs::write(
            project.0.join("main.wi"),
            format!("import prov; fn main(){{{calls}}}"),
        )
        .unwrap();
        let output = project.check("main.wi");
        assert_eq!(stderr(&output).contains("W2003"), calls.is_empty());
        assert!(!stderr(&output).contains("resident_fallback"));
        check_selected_effects(&project, "main", if calls.is_empty() { 1 } else { 4 });
        compare_effects(&project, "Box::value", 2, i32::from(calls.is_empty()));
        compare_effects(&project, "id", 1, i32::from(calls.is_empty()));
    }
}

#[test]
fn owner_effects_inventory_follows_first_demands_across_reordering() {
    let project = Project::new();
    for calls in [
        "println(f(true));println(f(1));",
        "println(f(1));println(f(true));",
        "println(f(true));",
        "println(f(true));println(f(1));",
        "",
        "println(f(1));println(f(true));",
    ] {
        fs::write(
            project.0.join("main.wi"),
            format!("fn f<T>(v:T)->i64{{let g=|x:i64| x+1;return g(1);}} fn main(){{{calls}}}"),
        )
        .unwrap();
        let output = project.check("main.wi");
        assert!(!stderr(&output).contains("resident_fallback"));
        if calls.is_empty() {
            check_selected_effects(&project, "main", 1);
        } else {
            compare_effects(&project, "main", 4, 0);
            compare_effects(&project, "f", 3, 0);
        }
    }
}

#[test]
fn owner_effects_inventory_relocates_specialized_flow_targets() {
    let project = Project::new();
    for value in ["1", "4321", "2"] {
        let source = format!(
            "fn before()->i64{{return {value};}} fn f<T>(v:T)->i64{{let g=|x:i64| x+1;return g(1);}} fn main(){{println(f(1));println(f(true));}}"
        );
        fs::write(project.0.join("main.wi"), source).unwrap();
        project.check("main.wi");
        compare_effects(&project, "f", 3, 0);
        compare_effects(&project, "main", 4, 0);
    }
}

#[test]
fn owner_effects_inventory_uses_projected_lexical_witnesses() {
    let project = Project::new();
    for body in [
        "return 1;",
        "let g=|x:i64| x+1;return g(1);",
        "let g=|x:i64| x+x;return g(1);",
        "return 1;",
    ] {
        fs::write(
            project.0.join("main.wi"),
            format!("fn f<T>(v:T)->i64{{{body}}} fn main(){{println(f(1));println(f(true));}}"),
        )
        .unwrap();
        project.check("main.wi");
        let lexical = body.starts_with("let");
        compare_effects(&project, "main", if lexical { 4 } else { 2 }, 0);
    }
}

#[test]
fn owner_effects_inventory_tracks_instantiation_and_last_use() {
    let project = Project::new();
    let integer = "println(id(1));";
    let boolean = "println(id(true));";
    for calls in [
        "",
        integer,
        boolean,
        "println(id(1));println(id(true));",
        integer,
        "",
        boolean,
        "",
    ]
    .into_iter()
    .enumerate()
    {
        let (index, calls) = calls;
        let text = format!("fn id<T>(x:T)->T{{return x;}} fn main(){{{calls}}}");
        fs::write(project.0.join("main.wi"), text).unwrap();
        let checked = project.check("main.wi");
        if index > 0 {
            assert!(
                stderr(&checked).contains("regions_checked"),
                "{}",
                stderr(&checked)
            );
        }
        compare_effects(&project, "id", 1, i32::from(calls.is_empty()));
        check_selected_effects(&project, "main", 1 + usize::from(!calls.is_empty()));
    }
}

#[test]
fn owner_effects_inventory_refreshes_before_selection_and_relocates_receivers() {
    let project = Project::new();
    for (i, (value, selector)) in [
        ("1", "main"),
        ("12345", "pad"),
        ("4", "leaf"),
        ("123", "Box::value"),
    ]
    .into_iter()
    .enumerate()
    {
        let text = format!(
            "fn pad(){{}} fn leaf()->i64{{return {value};}} class Box<T>{{pub fn value(self,x:T)->i64{{return 2+1;}}}} fn main(){{println(new Box<i64>().value(1));}}"
        );
        fs::write(project.0.join("main.wi"), text).unwrap();
        if i == 0 {
            project.check("main.wi");
        }
        check_selected_effects(&project, selector, if selector == "main" { 3 } else { 1 });
        check_selected_effects(&project, "Box::value", 1);
        check_selected_effects(&project, "main", 3);
        let check = project.check("main.wi");
        assert!(is_retained_noop(&check), "{}", stderr(&check));
    }
}

#[test]
fn owner_effects_preserve_generic_source_evidence() {
    for extra in ["", "println(id(true));"] {
        let project = Project::new();
        for value in ["1", "333", "1+2", "1"] {
            let source =
                format!("fn id<T>(x:T)->T{{return x;}} fn main(){{println(id({value}));{extra}}}");
            fs::write(project.0.join("main.wi"), source).unwrap();
            project.check("main.wi");
            check_selected_effects(&project, "id", 1);
            check_selected_effects(&project, "main", 2);
        }
    }
}

#[test]
fn owner_effects_preserve_concrete_method_call_forms_and_dispatch() {
    for (decl, call, count) in [
        ("fn value(self)", "new Box().value()", 3),
        ("static fn value()", "Box::value()", 2),
    ] {
        let project = Project::new();
        for value in ["1", "(3 + 4)", "1"] {
            let source = format!(
                "class Box {{ pub {decl} -> i64 {{return {value};}} }} fn main() {{println({call});}}"
            );
            fs::write(project.0.join("main.wi"), source).unwrap();
            project.check("main.wi");
            for (selector, records) in [("Box::value", 1), ("main", count)] {
                check_selected_effects(&project, selector, records);
            }
        }
    }
}

#[test]
fn owner_replaces_exported_effect_records_without_replaying_dependents() {
    exercise_projection(true);
}

fn exercise_projection(imported: bool) {
    let project = Project::new();
    let initial = "fn leaf(x:i64) -> i64 { return x + 1; }\nfn caller(x:i64) -> i64 { return leaf(x); }\nfn main() { caller(1); }\n";
    let (path, initial, leaf) = if imported {
        fs::write(project.0.join("main.wi"), "import provider; fn caller(x:i64) -> i64 { return provider::leaf(x); } fn main() { caller(1); }").unwrap();
        (
            "provider.wi",
            "pub fn leaf(x:i64) -> i64 { return x + 1; }",
            "provider::leaf",
        )
    } else {
        ("main.wi", initial, "leaf")
    };
    fs::write(project.0.join(path), initial).unwrap();
    project.check("main.wi");
    for expression in ["x + 22", "x / 1", "x", "x * 2"] {
        fs::write(project.0.join(path), initial.replace("x + 1", expression)).unwrap();
        let check = project.check("main.wi");
        assert!(
            stderr(&check).contains("records_published"),
            "{}",
            stderr(&check)
        );
        assert!(
            !stderr(&check).contains("projection unavailable"),
            "{}",
            stderr(&check)
        );
        for selector in [leaf, "caller", "main"] {
            for format in ["json", "human"] {
                let args = [
                    "effects",
                    selector,
                    "--source",
                    "main.wi",
                    "--format",
                    format,
                    "--all",
                    "--explain",
                ];
                let retained = project.command().args(args).output().unwrap();
                let cold = project
                    .command()
                    .env("WILLOW_QUERY_CACHE", "0")
                    .args(args)
                    .output()
                    .unwrap();
                assert_eq!(
                    retained.status.code(),
                    cold.status.code(),
                    "{}",
                    stderr(&retained)
                );
                assert!(
                    stderr(&retained).contains("resident_effect_query"),
                    "{}",
                    stderr(&retained)
                );
                if format == "json" {
                    let result = |bytes: &[u8]| serde_json::from_slice::<Value>(bytes).unwrap();
                    assert_eq!(
                        result(&retained.stdout),
                        result(&cold.stdout),
                        "{expression}: {selector}"
                    );
                } else {
                    assert_eq!(
                        String::from_utf8_lossy(&retained.stdout),
                        String::from_utf8_lossy(&cold.stdout),
                        "{expression}: {selector}"
                    );
                }
            }
        }
    }
}

#[test]
fn owner_unavailable_and_disabled_paths_preserve_diagnostics_without_live_ownership() {
    let project = Project::new();
    fs::write(project.0.join("cache"), "unavailable cache directory").unwrap();
    let recovered = project.check("main.wi");
    assert!(stderr(&recovered).contains("compiler owner unavailable"));
    assert_eq!(
        fs::read_to_string(project.0.join("cache")).unwrap(),
        "unavailable cache directory"
    );
    fs::remove_file(project.0.join("cache")).unwrap();
    let disabled = project
        .command()
        .env("WILLOW_COMPILER_OWNER", "0")
        .args(["check", "main.wi"])
        .output()
        .unwrap();
    assert!(disabled.status.success(), "{}", stderr(&disabled));
    assert!(!project.directory().exists());
    assert!(project.0.join("cache/analysis.cache").is_file());
    project.check("main.wi");
    assert!(!project.0.join("cache/analysis.cache").exists());
    assert!(!project.0.join("cache/completed-projection.cache").exists());
}

#[test]
fn owner_cross_command_revision_round_trip_rejects_stale_inputs() {
    let project = Project::new();
    project.check("main.wi");
    let query = |operation: &str, cache: &str| {
        let mut command = project.command();
        if cache == "0" {
            command.env("WILLOW_QUERY_CACHE", cache);
        } else if cache == "disk" {
            command.env("WILLOW_COMPILER_OWNER", "0");
        }
        let output = command
            .args([
                operation,
                "leaf",
                "--source",
                "main.wi",
                "--format",
                "json",
                "--show-id",
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        if operation == "effects" && cache == "auto" {
            assert!(
                stderr(&output).contains("resident_effect_query"),
                "{}",
                stderr(&output)
            );
        }
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let impact = |id: &str, revision: &str| {
        project
            .command()
            .args([
                "impact",
                "main.wi",
                "--function",
                id,
                "--revision",
                revision,
            ])
            .output()
            .unwrap()
    };
    for n in 1..=2 {
        let effects = query("effects", "auto");
        let revision = effects["revision"].as_str().unwrap();
        let id = effects["result"]["selected"]["id"].as_str().unwrap();
        assert_eq!(effects, query("effects", "0"));
        assert_eq!(effects, query("effects", "disk"));
        assert_eq!(effects["revision"], query("symbol", "auto")["revision"]);
        let result = impact(id, revision);
        assert!(
            result.status.success(),
            "{} {}",
            stderr(&result),
            String::from_utf8_lossy(&result.stdout)
        );
        assert!(String::from_utf8_lossy(&result.stdout).contains(revision));
        fs::write(
            project.0.join("main.wi"),
            format!(
                "fn leaf() -> i64 {{ return {}; }} fn main() {{ leaf(); }}\n",
                n + 1
            ),
        )
        .unwrap();
        let stale = impact(id, revision);
        assert!(!stale.status.success());
        assert!(
            format!(
                "{}{}",
                stderr(&stale),
                String::from_utf8_lossy(&stale.stdout)
            )
            .contains("stale workspace revision")
        );
        project.check("main.wi");
    }
}

#[test]
fn owner_clients_share_across_directories_and_unrelated_environment() {
    let project = Project::new();
    let sub = project.0.join("src");
    fs::create_dir(&sub).unwrap();
    project.check("main.wi");
    let endpoint = project.endpoint();
    for pane in ["editor-1", "editor-2"] {
        let output = project
            .command()
            .current_dir(&sub)
            .env("TMUX_PANE", pane)
            .env("TERM_SESSION_ID", pane)
            .args(["check", "../main.wi"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        assert!(is_retained_noop(&output), "{}", stderr(&output));
        assert_eq!(project.endpoint(), endpoint);
    }
}

#[cfg(unix)]
#[test]
fn owner_retargeted_alias_cannot_publish_or_retire_another_domains_checkpoint() {
    let project = Project::new();
    let a = project.0.join("cache");
    let b = project.0.join("second");
    let alias = project.0.join("link");
    for directory in [&a, &b] {
        fs::create_dir(directory).unwrap();
    }
    let check = || {
        let result = project
            .command()
            .env("WILLOW_QUERY_CACHE_DIR", &alias)
            .args(["check", "main.wi"])
            .output()
            .unwrap();
        assert!(result.status.success(), "{}", stderr(&result));
    };
    std::os::unix::fs::symlink(&a, &alias).unwrap();
    check();
    let first = project.endpoint();
    fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(&b, &alias).unwrap();
    check();
    let checkpoint = || {
        [
            "completed-check.json",
            "completed-effects.cache",
            "owner/endpoint.json",
        ]
        .map(|name| fs::read(b.join(name)).unwrap())
    };
    let other = checkpoint();
    fs::write(
        project.0.join("main.wi"),
        "fn leaf() -> i64 { return 222; } fn main() { leaf(); }\n",
    )
    .unwrap();
    project.check("main.wi");
    assert!(!a.join("completed-check.json").exists());
    assert_eq!(checkpoint(), other);
    fs::write(
        project.0.join("main.wi"),
        "fn replacement() {} fn main() { replacement(); }",
    )
    .unwrap();
    project.check("main.wi");
    assert!(a.join("completed-check.json").is_file());
    assert_eq!(checkpoint(), other);
    assert_eq!(first, project.endpoint());
    willow_compiler::compiler_db::owner::stop(&b.join("owner")).unwrap();
}

fn launch_owner(project: &Project) -> std::process::Child {
    launch_owner_command(project, project.command())
}

fn launch_owner_command(project: &Project, mut command: Command) -> std::process::Child {
    let mut child = command
        .arg(willow_compiler::compiler_db::owner::COMMAND)
        .arg(project.directory())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut pipe = child.stdout.take().unwrap();
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    let reader = std::thread::spawn(move || {
        let result = (|| -> std::io::Result<Option<String>> {
            let mut length = [0; 8];
            pipe.read_exact(&mut length)?;
            let mut payload = vec![0; u64::from_be_bytes(length) as usize];
            pipe.read_exact(&mut payload)?;
            ciborium::from_reader(payload.as_slice()).map_err(std::io::Error::other)
        })();
        let _ = send.send(result);
    });
    let ready = receive.recv_timeout(std::time::Duration::from_secs(60));
    if ready.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    assert_eq!(ready.unwrap().unwrap(), None);
    reader.join().unwrap();
    child
}

#[test]
fn owner_rejected_edits_recover_with_a_small_native_stack() {
    for count in [16, 256] {
        let pad: String = (0..count)
            .map(|i| format!("fn pad{i}()->i64{{return {i};}}\n"))
            .collect();
        for (source, invalid, fixed, error) in [
            (
                "@pure @verified fn id(x:i64)->i64 ensures result==x{return VALUE;}",
                "0",
                "x",
                "E2630",
            ),
            ("fn id()->i64{return VALUE;}", "false", "1", "E0201"),
            (
                "class G{pub static a:Mutex<i64> =Mutex::new(1);}fn id(){lock G::a as x{VALUE x;}}",
                "lock G::a as y{y;}",
                "",
                "E2605",
            ),
            (
                "fn id<T>(x:T)->i64{return VALUE;}fn used(){println(id(1));}",
                "false",
                "1",
                "E0201",
            ),
        ] {
            let project = Project::new();
            project.check("main.wi");
            willow_compiler::compiler_db::owner::stop(&project.directory()).unwrap();
            #[cfg(unix)]
            let command = {
                // Darwin rejects shrinking RLIMIT_STACK from the test worker's
                // stack, including after fork in pre_exec. A fresh shell sets
                // and verifies the same 1 MiB soft limit on its main stack,
                // then exec preserves the limit, PID and readiness pipes.
                let mut command = Command::new("/bin/sh");
                command.args([
                    "-c",
                    r#"ulimit -S -s 1024 && [ "$(ulimit -S -s)" = 1024 ] && exec "$@""#,
                    "willow-owner-small-stack",
                    env!("CARGO_BIN_EXE_willow"),
                ]);
                project.configure_command(command)
            };
            // Windows executables already use their native small main stack.
            #[cfg(not(unix))]
            let command = project.command();
            let mut owner = launch_owner_command(&project, command);
            let endpoint = project.endpoint();
            for step in 0..4 {
                let rejected = step < 2;
                let body = source.replace("VALUE", if rejected { invalid } else { fixed });
                fs::write(
                    project.0.join("main.wi"),
                    format!(
                        "{pad}{body}fn side()->i64{{return {};}}fn main(){{println(side());}}",
                        if step == 0 { 1 } else { 2 }
                    ),
                )
                .unwrap();
                let out = compare_revision(&project, &["check", "main.wi"]);
                assert_eq!(out.status.success(), !rejected, "{}", stderr(&out));
                assert_eq!(diagnostic_text(&out).contains(error), rejected);
                assert_eq!(project.endpoint(), endpoint);
                assert!(owner.try_wait().unwrap().is_none(), "owner exited");
                if step > 0 {
                    assert_bounded_recheck(&out);
                }
            }
            willow_compiler::compiler_db::owner::stop(&project.directory()).unwrap();
            assert!(owner.wait().unwrap().success());
        }
    }
}

#[test]
fn owner_loss_during_a_request_discards_partial_diagnostics_and_checks_locally() {
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    fn forward(from: &mut TcpStream, to: &mut TcpStream) -> Vec<u8> {
        let mut length = [0; 8];
        from.read_exact(&mut length).unwrap();
        let mut data = vec![0; u64::from_be_bytes(length) as usize];
        from.read_exact(&mut data).unwrap();
        to.write_all(&length).unwrap();
        to.write_all(&data).unwrap();
        data
    }
    let project = Project::new();
    project.check("main.wi");
    willow_compiler::compiler_db::owner::stop(&project.directory()).unwrap();
    let mut owner = launch_owner(&project);
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let mut endpoint = project.endpoint();
    let destination = endpoint["address"].as_str().unwrap().to_owned();
    endpoint["address"] = Value::String(listener.local_addr().unwrap().to_string());
    fs::write(
        project.directory().join("endpoint.json"),
        serde_json::to_vec(&endpoint).unwrap(),
    )
    .unwrap();
    fs::write(
        project.0.join("main.wi"),
        "fn main() { let broken: i64 = true; }",
    )
    .unwrap();
    let client = project
        .command()
        .args(["check", "main.wi"])
        .stderr(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // A frame relay provides an exact sequence point after an authentic
    // diagnostic, before the client can receive the terminal response.
    let (send, ready) = std::sync::mpsc::sync_channel(1);
    let relay = std::thread::spawn(move || {
        let (mut downstream, _) = listener.accept().unwrap();
        let mut upstream = TcpStream::connect(destination).unwrap();
        forward(&mut downstream, &mut upstream);
        forward(&mut upstream, &mut downstream);
        forward(&mut downstream, &mut upstream);
        loop {
            let frame = forward(&mut upstream, &mut downstream);
            if frame.windows(10).any(|w| w == b"Diagnostic") {
                break;
            }
        }
        send.send((upstream, downstream)).unwrap();
    });
    let response = ready.recv_timeout(std::time::Duration::from_secs(60));
    owner.kill().unwrap();
    owner.wait().unwrap();
    drop(response.unwrap());
    relay.join().unwrap();
    let output = client.wait_with_output().unwrap();
    let cold = project
        .command()
        .env("WILLOW_QUERY_CACHE", "0")
        .args(["check", "main.wi"])
        .output()
        .unwrap();
    let clean = |result: &Output| {
        stderr(result)
            .lines()
            .filter(|line| {
                !line.starts_with("willow-query-cache") && !line.starts_with("[query-stats]")
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert!(!cold.status.success());
    assert_eq!(output.status.code(), cold.status.code());
    assert_eq!(clean(&output), clean(&cold));
    assert_eq!(project.endpoint(), endpoint);
    assert!(!project.0.join("cache/analysis.cache").exists());
    fs::write(project.0.join("main.wi"), "fn main() {}").unwrap();
    project.check("main.wi");
    assert_ne!(project.endpoint()["token"], endpoint["token"]);
}

#[cfg(unix)]
#[test]
fn owner_stop_scopes_current_project_and_all_within_private_home() {
    let home = Project::new();
    let first = Project::new();
    let second = Project::new();
    let run = |project: &Project, args: &[&str]| {
        let output = project
            .command()
            .env("HOME", &home.0)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
    };
    for project in [&first, &second] {
        run(project, &["check", "main.wi"]);
    }
    let original = first.endpoint();
    let other = second.endpoint();
    let registry = home.0.join(".willow-owners-v1");
    for endpoint in [&original, &other] {
        assert!(
            registry
                .join(format!("{}.json", endpoint["token"].as_str().unwrap()))
                .exists()
        );
    }
    run(&first, &["daemon", "stop"]);
    assert!(!first.directory().join("endpoint.json").exists());
    run(&second, &["check", "main.wi"]);
    assert_eq!(other, second.endpoint());
    run(&first, &["check", "main.wi"]);
    assert_ne!(original["token"], first.endpoint()["token"]);
    let stale = registry.join("a".repeat(64));
    fs::write(stale.with_extension("lease"), "").unwrap();
    fs::write(stale.with_extension("json"), "corrupt").unwrap();
    run(&home, &["daemon", "stop", "--all"]);
    assert!(!stale.with_extension("json").exists());
    for project in [&first, &second] {
        assert!(!project.directory().join("endpoint.json").exists());
    }
    run(&home, &["daemon", "stop", "--all"]);
}

fn observe_publication_outcome(mut produce: impl FnMut(usize) -> Output, expected: &str) -> Output {
    // Publication is optional and has a short exchange deadline. Probe fresh
    // revisions without sleeps, but still require the requested outcome within
    // the same bounded number of attempts for acceptance and refusal checks.
    let mut last = String::new();
    for attempt in 0..5 {
        let output = produce(attempt);
        let log = stderr(&output);
        assert!(output.status.success(), "{log}");
        let skipped = log
            .matches("willow-query-cache publication skipped:")
            .count();
        let published = log.matches("willow-query-cache {\"publication\":").count();
        assert_eq!(
            skipped + published,
            1,
            "publication outcome missing or repeated: {log}"
        );
        if log.contains(expected) {
            return output;
        }
        assert_eq!(skipped, 1, "unexpected publication outcome: {log}");
        last = log;
    }
    panic!("publication outcome {expected:?} not observed after bounded probes: {last}");
}

#[test]
fn owner_receives_build_and_run_before_either_consumer() {
    let project = Project::new();
    let source = project.0.join("main.wi");
    let compile = |cmd: &str| {
        let out = project.command().args([cmd, "main.wi"]).output().unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        out
    };
    let write = |expr: &str| {
        fs::write(&source,format!("fn leaf(x:i64) -> i64 {{ let m = Mutex::new(1); lock m as y {{ y; }} return {expr}; }} fn main() {{ println(leaf(12)); }}")).unwrap()
    };
    write("x");
    compile("build");
    assert!(!project.directory().exists());
    project.check("main.wi");
    let owner = project.endpoint();
    for (producer, expr) in [("build", "x + 1"), ("run", "x / 2")] {
        let result = observe_publication_outcome(
            |attempt| {
                write(&format!("{expr} + {attempt} - {attempt}"));
                let result = compile(producer);
                if producer == "run" {
                    assert_eq!(
                        String::from_utf8(result.stdout.clone()).unwrap().trim(),
                        "6"
                    );
                }
                result
            },
            "\"accepted\":true",
        );
        let log = stderr(&result);
        assert!(
            log.contains("\"accepted\":true") && log.contains("\"records_sent\":1"),
            "{log}"
        );
        assert_eq!(project.endpoint(), owner);
        let args = [
            "effects",
            "leaf",
            "--source",
            "main.wi",
            "--format",
            "json",
            "--explain",
            "--show-id",
        ];
        let warm = project.command().args(args).output().unwrap();
        let cold = project
            .command()
            .env("WILLOW_QUERY_CACHE", "0")
            .args(args)
            .output()
            .unwrap();
        assert!(
            warm.status.success()
                && cold.status.success()
                && stderr(&warm).contains("resident_effect_query"),
            "{}",
            stderr(&warm)
        );
        assert_eq!(warm.stdout, cold.stdout);
        let warm = project.check("main.wi");
        assert!(is_retained_noop(&warm), "{}", stderr(&warm));
    }
}

#[test]
fn owner_detaches_from_client_pipes_and_terminal() {
    let project = Project::new();
    let child = project
        .command()
        .args(["check", "main.wi"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = send.send(child.wait_with_output());
    });
    let out = receive
        .recv_timeout(std::time::Duration::from_secs(60))
        .expect("owner kept a client pipe open")
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let endpoint = project.endpoint();
    #[cfg(unix)]
    {
        let pid = endpoint["pid"].as_i64().unwrap() as libc::pid_t;
        // SAFETY: query the process group of the still-running owner.
        assert_eq!(unsafe { libc::getpgid(pid) }, pid);
    }
    assert!(is_retained_noop(&project.check("main.wi")));
    assert_eq!(endpoint, project.endpoint());
}

#[test]
fn owner_election_with_concurrent_build_and_effects_probes() {
    for args in [
        vec!["build", "main.wi"],
        vec!["effects", "leaf", "--source", "main.wi", "--format", "json"],
    ] {
        let project = Project::new();
        // Leave the lock files of a retired incarnation in place.
        project.check("main.wi");
        let prior = project.endpoint();
        willow_compiler::compiler_db::owner::stop(&project.directory()).unwrap();
        let ready = Barrier::new(3);
        std::thread::scope(|scope| {
            let probe = scope.spawn(|| {
                ready.wait();
                project.command().args(&args).output().unwrap()
            });
            let check = scope.spawn(|| {
                ready.wait();
                project.check("main.wi")
            });
            ready.wait();
            let result = probe.join().unwrap();
            assert!(result.status.success(), "{}", stderr(&result));
            let cold = check.join().unwrap();
            assert!(stderr(&cold).contains("\"resident_producer\":\"authoritative\""));
        });
        let elected = project.endpoint();
        assert_ne!(prior["token"], elected["token"]);
        assert!(is_retained_noop(&project.check("main.wi")));
        assert_eq!(elected, project.endpoint());
    }
}

#[test]
fn owner_effects_inventory_orders_transitive_specialization_witnesses() {
    let project = Project::new();
    for calls in [
        "println(w(true));println(w(1));",
        "println(w(1));println(w(true));",
        "println(w(1));",
        "",
        "println(w(true));println(w(1));",
    ] {
        fs::write(project.0.join("main.wi"), format!("fn f<T>(v:T)->i64{{let g=|x:i64| x+1;return g(1);}} fn w<T>(x:T)->i64{{return f(x);}} fn main(){{{calls}}}")).unwrap();
        let checked = project.check("main.wi");
        assert!(!stderr(&checked).contains("resident_fallback"));
        if calls.is_empty() {
            check_selected_effects(&project, "main", 1);
        } else {
            for (selector, count) in [("main", 5), ("w", 4), ("f", 3)] {
                let output = compare_effects(&project, selector, count, 0);
                let value: Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(value["result"]["bounds"]["judged"]["unknown"], 0);
            }
        }
    }
}

#[test]
fn owner_effects_inventory_refreshes_argument_consumers() {
    for (caller, edits) in [
        (
            "fn relay(g:fn(i64)->i64)->i64{return apply(g);} fn main(){println(relay(BODY));}",
            [("pure", 0), ("risk", 1), ("pure", 0)],
        ),
        (
            "fn main(){let g=|x:i64| BODY;println(apply(g));}",
            [("x", 0), ("x+1", 1), ("x", 0)],
        ),
    ] {
        let project = Project::new();
        for (body, status) in edits {
            let frame = "fn apply(f:fn(i64)->i64)->i64{return f(1);} fn pure(x:i64)->i64{return x;} fn risk(x:i64)->i64{println(x);return x+1;}";
            fs::write(
                project.0.join("main.wi"),
                format!("{frame} {}", caller.replace("BODY", body)),
            )
            .unwrap();
            let checked = project.check("main.wi");
            assert!(
                checked.status.success() && !stderr(&checked).contains("resident_fallback"),
                "{}",
                stderr(&checked)
            );
            compare_effects(&project, "apply", 3, status);
            if caller.starts_with("fn relay") {
                compare_effects(&project, "relay", 4, status);
                compare_effects(&project, "main", 5, 0);
            } else {
                compare_effects(&project, "main", 4, 0);
            }
        }
    }
}

#[test]
fn owner_effects_inventory_retains_lexical_arguments_and_cold_contract_labels() {
    // Exercise both an existing lexical slot and the first insertion in
    // this owner. After retirement an open argument can still reach a
    // compatible value captured in a different lexical tree.
    for extra in ["", "fn extra(){let h=|x:i64| x+1;h(1);}"] {
        let project = Project::new();
        for (expr, success) in [
            (if extra.is_empty() { "x" } else { "" }, true),
            ("{println(x);return x;}", false),
            ("x+1", true),
            ("", true),
            ("x", true),
        ] {
            let body = if expr.is_empty() {
                String::new()
            } else {
                format!("let g=|x:i64| {expr};apply(g);")
            };
            let source = format!(
                "fn apply(f:fn(i64)->i64)->i64{{return f(1);}} {extra} @effects(no_io) fn safe(){{{body}}} fn main(){{safe();}}"
            );
            fs::write(project.0.join("main.wi"), source).unwrap();
            let cached = project
                .command()
                .args(["check", "main.wi"])
                .output()
                .unwrap();
            assert_eq!(cached.status.success(), success, "{}", stderr(&cached));
            assert!(
                !stderr(&cached).contains("resident_fallback"),
                "{}",
                stderr(&cached)
            );
            if !success {
                let cold = project
                    .command()
                    .env("WILLOW_QUERY_CACHE", "0")
                    .args(["check", "main.wi"])
                    .output()
                    .unwrap();
                assert_eq!(cold.status.code(), cached.status.code());
                assert!(stderr(&cached).contains("E2610"));
                assert_eq!(diagnostic_text(&cached), diagnostic_text(&cold));
            } else if expr == "x" {
                compare_effects(&project, "apply", 3, 0);
            } else if expr.is_empty() && !extra.is_empty() {
                compare_effects(&project, "apply", 3, 1);
            }
        }
    }
}

#[test]
fn owner_callback_membership_preserves_other_readers_and_rejection_labels() {
    for (other, overlapping) in [
        ("fn watch(f:fn(i64)->i64)->i64{return f(1);}", true),
        ("fn watch(f:fn(bool)->bool)->bool{return f(true);}", false),
    ] {
        let project = Project::new();
        for (step, expression) in ["x", "", "x+1", "{println(x);return x;}", "", "x"]
            .into_iter()
            .enumerate()
        {
            let body = if expression.is_empty() {
                String::new()
            } else {
                format!("let g=|x:i64| {expression};apply(g);")
            };
            fs::write(project.0.join("main.wi"), format!(
                "fn apply(f:fn(i64)->i64)->i64{{return f(1);}} {other} @effects(no_io) fn safe(){{{body}}} fn main(){{safe();}}"
            )).unwrap();
            let check = compare_revision(&project, &["check", "main.wi"]);
            assert_eq!(check.status.success(), step != 3);
            if !overlapping || step == 3 {
                assert!(
                    !stderr(&check).contains("resident_fallback"),
                    "{}",
                    stderr(&check)
                );
            }
            if step == 3 {
                assert!(
                    diagnostic_text(&check).contains("safe -> apply -> <lambda"),
                    "{}",
                    diagnostic_text(&check)
                );
            }
            for name in ["apply", "watch"] {
                compare_revision(
                    &project,
                    &[
                        "effects",
                        name,
                        "--source",
                        "main.wi",
                        "--format",
                        "json",
                        "--explain",
                    ],
                );
            }
        }
    }
}

#[test]
fn owner_effects_inventory_shares_demand_order_across_lexical_children() {
    for n in [4, 8, 16, 32] {
        let project = Project::new();
        let children: String = (0..n)
            .map(|i| format!("let g{i}=|x:i64| x+1;g{i}(1);"))
            .collect();
        let readers: String = (0..n).map(|i| format!("fn use{i}(){{f({i});}}")).collect();
        let calls: String = (0..n).map(|i| format!("use{i}();")).collect();
        fs::write(
            project.0.join("main.wi"),
            format!(
                "fn f<T>(v:T)->i64{{{children}return 1;}} {readers} fn main(){{{calls}f(true);}}"
            ),
        )
        .unwrap();
        assert!(project.check("main.wi").status.success());
        let result = compare_effects(&project, "main", 3 * n + 2, 0);
        let stats = stderr(&result);
        assert_eq!(stats.matches("\"demand_order\"").count(), 1, "{stats}");
        assert!(stats.contains("\"demand_order\":{\"edges\":2,"), "{stats}");
    }
}

#[test]
fn owner_effects_inventory_unmodified_callback_fan_in_is_not_reloaded() {
    for n in [8, 64, 256] {
        let project = Project::new();
        let suppliers: String = (0..n)
            .map(|i| format!("fn use{i}(){{apply(pure);}}"))
            .collect();
        for literal in [1, 2] {
            fs::write(project.0.join("main.wi"),format!(
                "fn apply(f:fn(i64)->i64)->i64{{return f(1);}} fn pure(x:i64)->i64{{return x;}} {suppliers} fn main(){{apply(pure);println({literal});}}"
            )).unwrap();
            let result = project.check("main.wi");
            if literal == 2 {
                let stats = stderr(&result);
                assert!(stats.contains("\"typed_bodies_evaluated\":1"), "{stats}");
                assert!(!stats.contains("resident_fallback"), "{stats}");
                let events: Vec<serde_json::Value> = stats
                    .lines()
                    .filter_map(|line| line.strip_prefix("willow-query-cache "))
                    .filter_map(|line| serde_json::from_str(line).ok())
                    .collect();
                for (name, expected) in [
                    (
                        "flow_delta",
                        serde_json::json!({"consumers":0,"edges":0,"slots":0}),
                    ),
                    ("flow_constraints", serde_json::json!({"edges":0,"ports":0})),
                ] {
                    let visits: Vec<_> = events.iter().filter_map(|e| e.get(name)).collect();
                    assert_eq!(visits, [&expected], "{stats}");
                }
                let restored: Vec<_> = events
                    .iter()
                    .filter_map(|e| e.get("resident_restore"))
                    .map(|e| &e["records"])
                    .collect();
                assert_eq!(restored, [&serde_json::json!(2)], "{stats}");
                compare_effects(&project, "apply", 3, 0);
            }
        }
    }
}

#[test]
fn owner_effects_inventory_preserves_nested_callback_suppliers() {
    let project = Project::new();
    for (arg, literal, records) in [
        ("pure", 1, 4),
        ("pure", 2, 4),
        ("risk", 2, 3),
        ("pure", 2, 4),
    ] {
        let code = format!(
            "fn apply(f:fn(i64)->i64)->i64{{return f(1);}} fn pure(x:i64)->i64{{return x;}} fn risk(x:i64)->i64{{println(x);return x+1;}} fn also(){{let f=|x:i64| apply(risk);println(f(1));}} fn main(){{apply({arg});println({literal});}}"
        );
        fs::write(project.0.join("main.wi"), code).unwrap();
        let checked = project.check("main.wi");
        assert!(!stderr(&checked).contains("resident_fallback"));
        compare_effects(&project, "apply", records, 1);
    }
}

#[test]
fn owner_effects_inventory_preserves_returned_and_stored_callbacks() {
    let functions = "fn pure(x:i64)->i64{return x;} fn risk(x:i64)->i64{println(x);return x+1;}";
    let reader = "fn read(box:Box){let g=box.f;g(1);}";
    for (frame, selector, records) in [
        (
            "fn choose()->fn(i64)->i64{return BODY;} fn main(){let g=choose();g(1);}",
            "main",
            4,
        ),
        (
            "class Box{pub f:fn(i64)->i64;} READER fn main(){read(new Box(BODY));}",
            "read",
            3,
        ),
        (
            "class Box{pub f:fn(i64)->i64;pub init(self,v:fn(i64)->i64){self.f=v;}} READER fn main(){read(new Box(BODY));}",
            "read",
            3,
        ),
        (
            "class Box{pub f:fn(i64)->i64;pub fn set(&mut self){self.f=BODY;}} READER fn main(){let b=new Box(pure);b.set();read(b);}",
            "read",
            4,
        ),
    ] {
        let project = Project::new();
        let frame = format!("{functions} {}", frame.replace("READER", reader));
        for (arg, status) in [("pure", 0), ("risk", 1), ("pure", 0)] {
            fs::write(project.0.join("main.wi"), frame.replace("BODY", arg)).unwrap();
            let checked = project.check("main.wi");
            assert!(!stderr(&checked).contains("resident_fallback"));
            let count = if selector == "read" && status == 0 {
                3
            } else {
                records
            };
            // A returned callback invoked in this body has a concrete effect;
            // an unconstrained storage reader retains its callback bound.
            let output = compare_effects(
                &project,
                selector,
                count,
                if selector == "main" { 0 } else { status },
            );
            let value: Value = serde_json::from_slice(&output.stdout).unwrap();
            let io = value["result"]["effects"]
                .as_array()
                .unwrap()
                .iter()
                .find(|effect| effect["effect"] == 2)
                .unwrap();
            assert_eq!(io["state"], if arg == "risk" { "may" } else { "none" });
        }
    }
}

#[test]
fn owner_effects_inventory_reuses_unchanged_value_sources() {
    for (frame, selector, n, status) in [
        (
            "fn choose()->fn(i64)->i64{return pure;} fn main(){let g=choose();println(g(BODY));}",
            "main",
            4,
            0,
        ),
        (
            "class Box{pub f:fn(i64)->i64;} fn read(box:Box){let g=box.f;g(BODY);} fn main(){read(new Box(pure));}",
            "read",
            3,
            0,
        ),
        (
            "pub class Box{pub f:fn(i64)->i64;} fn read(box:Box){let g=box.f;g(BODY);} fn main(){read(new Box(pure));}",
            "read",
            3,
            1,
        ),
    ] {
        let project = Project::new();
        for value in ["1", "2", "1"] {
            fs::write(
                project.0.join("main.wi"),
                format!(
                    "fn pure(x:i64)->i64{{return x;}} {}",
                    frame.replace("BODY", value)
                ),
            )
            .unwrap();
            let checked = project.check("main.wi");
            assert!(!stderr(&checked).contains("resident_fallback"));
            compare_effects(&project, selector, n, status);
        }
    }
}

#[test]
fn owner_effects_inventory_shares_initially_empty_storage() {
    let project = Project::new();
    let frame = "fn pure(x:i64)->i64{return x;} fn risk(x:i64)->i64{println(x);return x+1;}
        class Box{pub f:fn(i64)->i64;}
        fn read(box:Box){let g=box.f;g(1);}
        fn a(b:&mut Box,v:fn(i64)->i64){b.f=v;}
        fn b(c:&mut Box,v:fn(i64)->i64){c.f=v;}
        fn main(){let mut obj=new Box(pure);BODY read(obj);}";
    for body in [
        "",
        "a(&mut obj,pure);b(&mut obj,risk);",
        "",
        "a(&mut obj,risk);b(&mut obj,pure);",
    ] {
        fs::write(project.0.join("main.wi"), frame.replace("BODY", body)).unwrap();
        let checked = project.check("main.wi");
        assert!(checked.status.success(), "{}", stderr(&checked));
        assert!(!stderr(&checked).contains("resident_fallback"));
        compare_effects(
            &project,
            "read",
            if body.is_empty() { 3 } else { 4 },
            i32::from(!body.is_empty()),
        );
    }
}

#[test]
fn owner_effects_inventory_follows_new_forwarding_edges_and_escapes() {
    let base = "fn pure(x:i64)->i64{return x;} fn apply(f:fn(i64)->i64)->i64{return f(1);} fn other(f:fn(i64)->i64)->i64{return f(1);}";
    for frame in [
        "fn risk(x:i64)->i64{println(x);return x+1;} fn relay(f:fn(fn(i64)->i64)->i64){f(risk);} fn main(){apply(pure);relay(BODY);}",
        "fn risk(x:i64)->i64{return x+1;} fn also(){let g=risk;g(1);} pub fn expose()->fn(fn(i64)->i64)->i64{return BODY;} fn main(){apply(pure);}",
        "fn risk(x:i64)->i64{return x+1;} fn also(){let g=risk;g(1);} fn source()->fn(fn(i64)->i64)->i64{return BODY;} pub fn expose()->fn(fn(i64)->i64)->i64{return source();} fn main(){apply(pure);}",
        "fn risk(x:i64)->i64{println(x);return x+1;} fn pass(g:fn(fn(i64)->i64)->i64)->fn(fn(i64)->i64)->i64{return g;} fn main(){let h=pass(BODY);h(risk);apply(pure);}",
    ] {
        let project = Project::new();
        for arg in ["other", "apply", "other", "apply"] {
            let source = format!("{base} {}", frame.replace("BODY", arg));
            fs::write(project.0.join("main.wi"), source).unwrap();
            let checked = project.check("main.wi");
            assert!(!stderr(&checked).contains("resident_fallback"));
            let exposed = arg == "apply";
            compare_effects(
                &project,
                "apply",
                if exposed && !frame.contains("pub fn expose") {
                    4
                } else {
                    3
                },
                // The entry unit cannot be imported: returning a callback from
                // an uncalled public function does not supply external arguments.
                i32::from(exposed && !frame.contains("pub fn expose")),
            );
        }
    }
}

#[test]
fn owner_effects_inventory_forwards_changed_lexical_targets() {
    let project = Project::new();
    let frame = "fn apply(f:fn(i64)->i64)->i64{return f(1);} fn relay(g:fn(i64)->i64)->i64{return apply(g);} fn main(){let g=|x:i64| BODY;println(relay(g));}";
    for value in ["x", "x+1", "x"] {
        fs::write(project.0.join("main.wi"), frame.replace("BODY", value)).unwrap();
        let checked = project.check("main.wi");
        assert!(!stderr(&checked).contains("resident_fallback"));
        compare_effects(&project, "apply", 3, i32::from(value == "x+1"));
    }
}

#[test]
fn owner_effects_inventory_resolves_indirect_results_and_static_initializers() {
    for (frame, selector, loaded, edits) in [
        (
            "fn choose()->fn(i64)->i64{return pure;} fn relay(f:fn()->fn(i64)->i64){let g=f();g(BODY);} fn main(){relay(choose);}",
            "relay",
            5,
            ["1", "2", "1"],
        ),
        (
            "fn choose()->fn(i64)->i64{return BODY;} class G{pub static f:fn(i64)->i64=choose();} fn main(){let g=G::f;g(1);}",
            "main",
            3,
            ["pure", "risk", "pure"],
        ),
    ] {
        let project = Project::new();
        for body in edits {
            fs::write(project.0.join("main.wi"),format!("fn pure(x:i64)->i64{{return x;}} fn risk(x:i64)->i64{{println(x);return x+1;}} {}",frame.replace("BODY",body))).unwrap();
            let checked = project.check("main.wi");
            assert!(
                !stderr(&checked).contains("resident_fallback"),
                "{}",
                stderr(&checked)
            );
            compare_effects(&project, selector, loaded, i32::from(body == "risk"));
        }
    }
}

#[test]
fn owner_effects_inventory_stops_at_unchanged_forwarded_arguments() {
    for n in [8, 64, 256] {
        let project = Project::new();
        let mut source = String::from(
            "fn pure(x:i64)->i64{return x;} fn risk(x:i64)->i64{println(x);return x+1;}",
        );
        for i in 0..n {
            source.push_str(&format!("fn t{i}(g:fn(i64)->i64){{g(1);"));
            if i + 1 < n {
                source.push_str(&format!("t{}(pure);", i + 1));
            }
            source.push('}');
        }
        for (index, arg) in ["pure", "risk", "pure"].into_iter().enumerate() {
            fs::write(
                project.0.join("main.wi"),
                format!("{source} fn main(){{t0({arg});}}"),
            )
            .unwrap();
            let result = project.check("main.wi");
            if index == 0 {
                continue;
            }
            let stats = stderr(&result);
            assert!(!stats.contains("resident_fallback"), "{stats}");
            let events: Vec<Value> = stats
                .lines()
                .filter_map(|line| line.strip_prefix("willow-query-cache "))
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect();
            let sum = |group: &str, key: &str| -> u64 {
                events.iter().filter_map(|e| e[group][key].as_u64()).sum()
            };
            assert_eq!(sum("flow_delta", "consumers"), 1, "{stats}");
            assert_eq!(sum("flow_delta", "edges"), 1, "{stats}");
            assert!(
                (1..=4).contains(&sum("resident_restore", "records")),
                "{stats}"
            );
            assert!(
                (1..=2).contains(&sum("resident_check", "typed_bodies_evaluated")),
                "{stats}"
            );
        }
    }
}

#[test]
fn owner_effects_inventory_visits_shared_demand_chains_once() {
    for n in [4, 8, 16, 32, 64] {
        let project = Project::new();
        let mut source = String::new();
        for i in 0..n {
            source.push_str(&format!("fn t{i}<T>(x:T){{let g=|v:i64| v;g(1);"));
            if i > 0 {
                source.push_str(&format!("t{}(x);", i - 1));
            }
            source.push('}');
        }
        let root = n - 1;
        for (a, b) in [("1", "true"), ("true", "1")] {
            fs::write(
                project.0.join("main.wi"),
                format!("{source} fn main(){{t{root}({a});t{root}({b});}}"),
            )
            .unwrap();
            project.check("main.wi");
            let result = compare_effects(&project, "main", 3 * n + 1, 0);
            let stats = stderr(&result);
            assert_eq!(stats.matches("\"demand_order\"").count(), 1, "{stats}");
            assert!(
                stats.contains(&format!("\"demand_order\":{{\"edges\":{},", 2 * n)),
                "{stats}"
            );
        }
    }
}

fn compare_revision(project: &Project, args: &[&str]) -> Output {
    let actual = project.command().args(args).output().unwrap();
    let expected = project
        .command()
        .env("WILLOW_QUERY_CACHE", "0")
        .args(args)
        .output()
        .unwrap();
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{args:?} {}\nretained: {}\ncold: {}",
        stderr(&actual),
        String::from_utf8_lossy(&actual.stdout),
        String::from_utf8_lossy(&expected.stdout)
    );
    assert_eq!(
        diagnostic_text(&actual),
        diagnostic_text(&expected),
        "{args:?}"
    );
    assert_eq!(
        String::from_utf8_lossy(&actual.stdout),
        String::from_utf8_lossy(&expected.stdout),
        "{args:?}"
    );
    actual
}

#[test]
fn owner_verification_readers_reject_stale_effects_before_check() {
    let project = Project::new();
    for (i, body) in ["x", "0", "0", "x", "x+0", "0", "x"].iter().enumerate() {
        fs::write(project.0.join("main.wi"),format!("@pure fn id(x:i64)->i64{{return {body};}} @pure @verified fn caller(x:i64)->i64 ensures result==x {{return id(x);}} fn main(){{}}")).unwrap();
        if i == 0 {
            project.check("main.wi");
        }
        let query = compare_revision(
            &project,
            &[
                "effects",
                "caller",
                "--source",
                "main.wi",
                "--format",
                "json",
                "--explain",
                "--show-id",
            ],
        );
        let check = compare_revision(&project, &["check", "main.wi"]);
        assert_eq!(check.status.success(), *body != "0");
        if *body == "0" {
            assert!(stderr(&check).contains("E2630"));
            assert!(stderr(&check).contains("verification_delta"));
        }
        for out in [&query, &check] {
            assert!(
                !stderr(out).contains("resident_recompute"),
                "{}",
                stderr(out)
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn owner_verification_respects_client_solver_search() {
    use std::os::unix::fs::symlink;
    let solver = std::env::var_os("WILLOW_Z3").unwrap_or_else(|| "z3".into());
    let real = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join(&solver))
        .find(|file| file.is_file())
        .unwrap()
        .canonicalize()
        .unwrap();
    for component in ["tools", "", ".", "sub dir"] {
        let project = Project::new();
        let dir = project.0.join(component);
        fs::create_dir_all(&dir).unwrap();
        let local = dir.join("willow-test-solver");
        fs::write(
            project.0.join("main.wi"),
            "@pure @verified fn caller()->i64 ensures result==1 {return 1;} fn main(){}",
        )
        .unwrap();
        let mut endpoint = None;
        for (step, available) in [true, true, false, false, true, true]
            .into_iter()
            .enumerate()
        {
            if available && !local.exists() {
                symlink(&real, &local).unwrap();
            } else if !available && local.exists() {
                fs::remove_file(&local).unwrap();
            }
            let mut command = project.command();
            command
                .env("PATH", format!("{component}:/usr/bin:/bin"))
                .env("WILLOW_Z3", "willow-test-solver")
                .args(["check", "main.wi"]);
            let actual = command.output().unwrap();
            let uncached = command
                .env("WILLOW_COMPILER_OWNER", "0")
                .env("WILLOW_QUERY_CACHE", "0")
                .output()
                .unwrap();
            assert_eq!(actual.status.success(), available, "{}", stderr(&actual));
            if !available {
                let log = stderr(&actual);
                assert!(
                    log.contains("E2632")
                        && log.contains("revision_roots")
                        && !log.contains("resident_producer")
                        && !log.contains("compiler owner unavailable"),
                    "{log}"
                );
            }
            assert_eq!(actual.status.code(), uncached.status.code());
            assert_eq!(diagnostic_text(&actual), diagnostic_text(&uncached));
            assert_eq!(
                *endpoint.get_or_insert_with(|| project.endpoint()),
                project.endpoint()
            );
            if matches!(step, 1 | 5) {
                assert!(is_retained_noop(&actual), "{}", stderr(&actual));
                assert!(!query_events(&actual, "solver_input").is_empty());
            }
        }
    }
}

#[test]
fn owner_verification_cuts_off_identical_unsupported_exports() {
    for n in [8, 64, 256] {
        let project = Project::new();
        let mut previous = String::from("rec");
        let mut callers = String::new();
        for i in 0..n {
            callers += &format!("@pure fn link{i:04}(x:i64)->i64{{return {previous}(x);}}");
            previous = format!("link{i:04}");
        }
        for base in [1, 2] {
            fs::write(project.0.join("main.wi"),format!("@pure fn rec(n:i64)->i64{{if n==0{{return {base};}}return rec(n-1);}}{callers} fn main(){{}}")).unwrap();
            let output = compare_revision(&project, &["check", "main.wi"]);
            let stats = stderr(&output);
            assert!(
                output.status.success() && !stats.contains("resident_recompute"),
                "{stats}"
            );
            let events: Vec<_> = stats
                .lines()
                .filter_map(|l| l.strip_prefix("willow-query-cache "))
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .collect();
            let sum = |name: &str| {
                events
                    .iter()
                    .filter_map(|e| e["verification_data"][name].as_u64())
                    .sum::<u64>()
            };
            assert_eq!(sum("rendered_bytes"), 0);
            if base == 1 {
                assert_eq!(sum("failure_nodes"), n + 1);
                assert!(sum("failure_bytes") <= 128 * (n + 1));
            } else {
                assert!(sum("failure_nodes") <= 2);
                let work = events
                    .iter()
                    .find_map(|e| e.get("resident_dependents"))
                    .expect("retained proof update");
                assert_eq!(work["functions"], 1);
                assert_eq!(work["effect_summaries_recomputed"], 0);
                assert!(work["effect_equations_compared"].as_u64().unwrap() <= 3);
            }
        }
    }
}

#[test]
fn owner_verification_transmits_only_required_datatypes() {
    for n in [8, 64, 256] {
        let project = Project::new();
        let padding: String = (0..n)
            .map(|i| format!("class R{i}{{pub n:i64;}} fn use{i}(x:R{i}){{}}"))
            .collect();
        for (body, types) in [
            ("return 1;", 0),
            ("return 2;", 0),
            ("let c=new Counter(1);return c.n;", 1),
            ("return 3;", 0),
        ] {
            fs::write(project.0.join("main.wi"),format!("{padding} class Counter{{pub n:i64;}} @verified(heap) fn caller()->i64 ensures result>0 {{{body}}} fn main(){{}}")).unwrap();
            let output = compare_revision(&project, &["check", "main.wi"]);
            let stats = stderr(&output);
            assert!(
                output.status.success() && !stats.contains("resident_recompute"),
                "{stats}"
            );
            let records: Vec<_> = stats
                .lines()
                .filter_map(|line| line.strip_prefix("willow-query-cache "))
                .filter_map(|text| serde_json::from_str::<Value>(text).ok())
                .filter_map(|value| value.get("verification_data").cloned())
                .collect();
            assert!(!records.is_empty(), "{stats}");
            for record in records {
                assert_eq!(record["types"], types);
                assert_eq!(record["datatype_bytes"], record["definition_bytes"]);
                assert_eq!(record["datatype_bytes"] == 0, types == 0);
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn owner_verification_observes_solver_withdrawal_and_recovery() {
    use std::os::unix::fs::PermissionsExt;
    let project = Project::new();
    let solver = project.0.join("proof-service");
    fs::write(
        project.0.join("main.wi"),
        "@pure @verified fn caller(x:i64)->i64 ensures result==x {return x;} fn main(){}",
    )
    .unwrap();
    for available in [true, false, true] {
        if available {
            fs::write(&solver, "#!/bin/sh\nexec \"$TEST_PROOF_SERVICE\" \"$@\"\n").unwrap();
            fs::set_permissions(&solver, fs::Permissions::from_mode(0o700)).unwrap();
        } else {
            fs::remove_file(&solver).unwrap();
        }
        let mut command = project.command();
        command
            .env(
                "TEST_PROOF_SERVICE",
                std::env::var_os("WILLOW_Z3").unwrap_or_else(|| "z3".into()),
            )
            .env("WILLOW_Z3", &solver)
            .args(["check", "main.wi"]);
        let result = command.output().unwrap();
        assert_eq!(result.status.success(), available, "{}", stderr(&result));
        if !available {
            assert!(stderr(&result).contains("E2632"));
            let disk = command.env("WILLOW_COMPILER_OWNER", "0").output().unwrap();
            assert_eq!(diagnostic_text(&disk), diagnostic_text(&result));
        }
    }
}

#[test]
fn owner_effects_methods_use_declaring_unit_for_injected_anchors() {
    for n in [16, 128] {
        let project = Project::new();
        let padding: String = (0..n).map(|i| format!("fn unused{i}(){{}}")).collect();
        fs::write(
            project.0.join("main.wi"),
            "import prov::I as Face; class C implements Face{} fn main(){new C().f();}",
        )
        .unwrap();
        for (i, (prefix, body)) in [
            ("1", ""),
            ("12345", ""),
            ("12345", "println(1);"),
            ("1", ""),
            ("1", ""),
        ]
        .iter()
        .enumerate()
        {
            fs::write(project.0.join("prov.wi"), format!("{padding}fn pad()->i64{{return {prefix};}} pub interface I{{fn f(self){{{body}}}}}")).unwrap();
            if i == 0 {
                project.check("main.wi");
            }
            let query = compare_revision(
                &project,
                &[
                    "effects",
                    "main",
                    "--source",
                    "main.wi",
                    "--format",
                    "json",
                    "--explain",
                    "--show-id",
                ],
            );
            let stats = stderr(&query);
            assert!(
                stats.contains("\"resident_effect_query\"") && !stats.contains("resident_fallback"),
                "{stats}"
            );
            assert!(
                compare_revision(&project, &["check", "main.wi"])
                    .status
                    .success()
            );
        }
    }
}

#[test]
fn owner_effects_methods_retain_importing_callback_candidates() {
    let project = Project::new();
    let query = [
        "effects",
        "main",
        "--source",
        "main.wi",
        "--format",
        "json",
        "--explain",
        "--show-id",
    ];
    let mut prior = "pure";
    for (i, (target, action)) in [
        ("pure", ""),
        ("pure", "println(1);"),
        ("pure", ""),
        ("risk", ""),
        ("risk", "println(1);"),
        ("risk", "println(1);"),
        ("pure", ""),
        ("pure", "println(2);"),
    ]
    .into_iter()
    .enumerate()
    {
        fs::write(project.0.join("main.wi"),format!("import prov; class C implements prov::I{{}} fn pure(x:i64)->i64{{return x;}} fn risk(x:i64)->i64{{println(x);return x+1;}} fn main(){{new C().f({target});}}")).unwrap();
        fs::write(
            project.0.join("prov.wi"),
            format!("pub interface I{{fn f(self,g:fn(i64)->i64)->i64{{{action} return g(1);}}}}"),
        )
        .unwrap();
        let check = compare_revision(&project, &["check", "main.wi"]);
        assert!(check.status.success(), "{}", stderr(&check));
        let stats = stderr(&check);
        if i != 0 && prior == target {
            assert!(!stats.contains("resident_fallback"), "{stats}");
            if i != 5 {
                assert!(stats.contains("workspace_values"), "{stats}");
            }
        }
        let selected = compare_revision(&project, &query);
        assert!(
            stderr(&selected).contains("resident_effect_query"),
            "{}",
            stderr(&selected)
        );
        prior = target;
    }
}

#[test]
fn owner_effects_methods_relocate_and_refresh_defaults_before_selection() {
    for n in [16, 128] {
        let project = Project::new();
        let padding: String = (0..n).map(|i| format!("fn unused{i}(){{}}")).collect();
        for (i, (pad, expr, action)) in [
            ("1", "true", ""),
            ("12345", "true", ""),
            ("2", "false", ""),
            ("3", "p()", ""),
            ("3", "p()", "println(2);"),
            ("3", "p()", ""),
            ("4", "true", ""),
        ]
        .iter()
        .enumerate()
        {
            fs::write(project.0.join("main.wi"),format!("{padding}fn pad()->i64{{return {pad};}} fn p()->bool{{{action}return true;}} interface Shape {{fn flat(self)->bool{{return {expr};}}}} class Square implements Shape {{}} fn main(){{println(new Square().flat());}}")).unwrap();
            if i == 0 {
                project.check("main.wi");
            }
            for selector in ["Shape::flat", "main"] {
                let query = compare_revision(
                    &project,
                    &[
                        "effects",
                        selector,
                        "--source",
                        "main.wi",
                        "--format",
                        "json",
                        "--explain",
                        "--show-id",
                    ],
                );
                let stats = stderr(&query);
                assert!(
                    stats.contains("\"records_loaded\"") && !stats.contains("resident_fallback"),
                    "{stats}"
                );
            }
            assert!(
                compare_revision(&project, &["check", "main.wi"])
                    .status
                    .success()
            );
        }
    }
}

#[test]
fn owner_effects_methods_refresh_interface_dispatch() {
    for n in [16, 128] {
        let project = Project::new();
        let padding: String = (0..n).map(|i| format!("fn unused{i}(){{}}")).collect();
        for action in ["", "println(1);", "println(2);", ""] {
            fs::write(project.0.join("main.wi"), format!("{padding}interface I{{fn f(self){{{action}}}}} class C implements I{{}} class D implements I{{pub fn f(self){{}}}} fn call(x:I){{x.f();}} fn main(){{call(new C());call(new D());}}")).unwrap();
            assert!(
                compare_revision(&project, &["check", "main.wi"])
                    .status
                    .success()
            );
            for selector in ["call", "main", "I::f"] {
                let output = compare_revision(
                    &project,
                    &[
                        "effects",
                        selector,
                        "--source",
                        "main.wi",
                        "--format",
                        "json",
                        "--explain",
                        "--show-id",
                    ],
                );
                assert!(stderr(&output).contains("\"records_loaded\""));
            }
        }
    }
}

#[test]
fn owner_effects_methods_index_resolved_obligations_across_joint_edits() {
    for n in [8, 64] {
        let project = Project::new();
        let parents: String = (0..n)
            .map(|i| {
                let base = if i == 0 {
                    String::new()
                } else {
                    format!(" extends A{}", i - 1)
                };
                format!("open class A{i}{base}{{@effects(no_io) pub fn other{i}(self){{}}}}")
            })
            .collect();
        let siblings: String = (0..n)
            .map(|i| format!("@effects(no_io) pub fn sibling{i}(self){{}}"))
            .collect();
        for (i, (pad, body)) in [
            ("1", ""),
            ("12345", "println(1);"),
            ("12345", "println(1);"),
            ("123", "let x=1;"),
            ("2", "println(2);"),
            ("1", ""),
        ]
        .iter()
        .enumerate()
        {
            fs::write(project.0.join("main.wi"),format!("{parents}fn pad()->i64{{return {pad};}} interface I{{@effects(no_io) fn f(self);}} open class Base extends A{}{{{siblings}pub fn f(self){{{body}}}}} class C extends Base implements I{{}} fn main(){{new C().f();}}",n-1)).unwrap();
            let checked = compare_revision(&project, &["check", "main.wi"]);
            let stats = stderr(&checked);
            assert_eq!(
                checked.status.success(),
                !body.starts_with("println"),
                "{stats}"
            );
            if i > 0 {
                assert!(
                    !stats.contains("resident_fallback") && !stats.contains("member_visits"),
                    "{stats}"
                );
                assert!(stats.contains("\"lookups\":1,\"obligations\":1"), "{stats}");
            }
            compare_revision(
                &project,
                &[
                    "effects",
                    "Base::f",
                    "--source",
                    "main.wi",
                    "--format",
                    "json",
                    "--explain",
                    "--show-id",
                ],
            );
        }
    }
}

#[test]
fn owner_effects_refreshes_simultaneous_demand_producers() {
    for integer in ["apply(pure,1)", "apply(risk,1)"] {
        let boolean = "apply(pure,true)";
        let forward = format!("{integer};{boolean}");
        let reverse = format!("{boolean};{integer}");
        for n in [16, 128] {
            let project = Project::new();
            let padding: String = (0..n).map(|i| format!("fn pad{i}(){{}}")).collect();
            for (i, (a, lock, ok)) in [
                (forward.as_str(), "", true),
                (reverse.as_str(), "lock m as x{x;}", true),
                (forward.as_str(), "lock m as x{lock m as y{}}", false),
                (reverse.as_str(), "lock m as x{x;}", true),
                (forward.as_str(), "", true),
            ]
            .into_iter()
            .enumerate()
            {
                let source = format!(
                    "{padding}fn pure(x:i64)->i64{{return x;}} fn risk(x:i64)->i64{{println(x);return x+1;}} fn apply<T>(g:fn(i64)->i64,x:T)->i64{{return g(1);}} fn a(){{{a};}} fn b(){{{a};}} fn take(m:Mutex<i64>){{{lock}}} fn main(){{a();b();}}"
                );
                fs::write(project.0.join("main.wi"), source).unwrap();
                let checked = compare_revision(&project, &["check", "main.wi"]);
                let stats = stderr(&checked);
                assert_eq!(checked.status.success(), ok, "{stats}");
                if i > 0 && integer.contains("pure") {
                    assert!(!stats.contains("resident_fallback"), "{stats}");
                }
                if ok {
                    for selector in ["apply", "main"] {
                        let query = compare_revision(
                            &project,
                            &[
                                "effects",
                                selector,
                                "--source",
                                "main.wi",
                                "--format",
                                "json",
                                "--explain",
                                "--show-id",
                            ],
                        );
                        assert!(
                            stderr(&query).contains("\"records_loaded\""),
                            "{}",
                            stderr(&query)
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn owner_lock_proof_ignores_unrelated_allocations() {
    let mut baseline = None;
    for n in [8, 64, 256] {
        let project = Project::new();
        let padding = (0..n)
            .map(|i| format!("fn pad{i}(){{let m=Mutex::new(1);lock m as t{{t;}}}}\n"))
            .collect::<String>();
        let mut work = Vec::new();
        for (i, target) in ["b", "c", "a", "a", "b"].iter().enumerate() {
            fs::write(project.0.join("main.wi"),format!("{padding}fn other(m:Mutex<i64>){{lock m as t{{t;}}}} fn main(){{let a=Mutex::new(1);let b=Mutex::new(2);let c=Mutex::new(3);lock a as x{{lock {target} as y{{x;y;}}}}}}")).unwrap();
            let result = compare_revision(&project, &["check", "main.wi"]);
            assert_eq!(result.status.success(), *target != "a");
            if i == 0 {
                continue;
            }
            let stats = stderr(&result);
            assert!(
                !stats.contains("resident_fallback") && !stats.contains("lock_proof_replay"),
                "{stats}"
            );
            let events: Vec<Value> = stats
                .lines()
                .filter_map(|line| line.strip_prefix("willow-query-cache "))
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect();
            let sum = |group: &str, key: &str| -> u64 {
                events.iter().filter_map(|e| e[group][key].as_u64()).sum()
            };
            let nodes = sum("lock_proof_delta", "nodes");
            assert!((1..=4).contains(&nodes), "{stats}");
            work.push((
                nodes,
                sum("lock_proof_delta", "edges"),
                sum("lock_proof_delta", "scc_nodes"),
                sum("lock_proof_delta", "scc_edges"),
                sum("lock_proof_stage", "edges"),
                sum("lock_proof_commit", "edges"),
            ));
        }
        assert_eq!(baseline.get_or_insert_with(|| work.clone()), &work);
    }
}

#[test]
fn owner_effects_refreshes_simultaneous_receiver_bodies() {
    let project = Project::new();
    for (i, expr) in ["1", "22", "1+1", "333", "1"].iter().enumerate() {
        fs::write(project.0.join("main.wi"),format!("class Box<T>{{pub fn f(self)->i64{{return {expr};}} pub fn g(self)->i64{{return {expr};}}}} fn main(){{new Box<bool>().f();new Box<bool>().g();new Box<i64>().f();new Box<i64>().g();}}")).unwrap();
        if i == 0 {
            project.check("main.wi");
        }
        for selector in ["main", "Box::f", "Box::g"] {
            let result = compare_revision(
                &project,
                &[
                    "effects",
                    selector,
                    "--source",
                    "main.wi",
                    "--format",
                    "json",
                    "--explain",
                    "--show-id",
                ],
            );
            let trace = stderr(&result);
            assert!(
                !trace.contains("resident_fallback") && !trace.contains("projection unavailable"),
                "{trace}"
            );
            if selector != "main" {
                assert!(trace.contains("analysis_bodies=0"), "{trace}");
            }
        }
        assert!(stderr(&project.check("main.wi")).contains("analysis_bodies=0"));
    }
}

#[test]
fn owner_effects_refreshes_simultaneous_callback_arguments() {
    let project = Project::new();
    let path = project.0.join("main.wi");
    for (i, expr) in ["", "+1", "+12345", "", "+2"].iter().enumerate() {
        fs::write(&path,format!("fn apply(g:fn(i64)->i64)->i64{{return g(1);}} fn b(){{let g=|x:i64| x{expr};apply(g);}} fn a(){{let f=|x:i64| x{expr};apply(f);}} fn main(){{a();b();}}")).unwrap();
        if i == 0 {
            project.check("main.wi");
        }
        for selector in ["apply", "main", "a", "b"] {
            let result = compare_revision(
                &project,
                &[
                    "effects",
                    selector,
                    "--source",
                    "main.wi",
                    "--format",
                    "json",
                    "--explain",
                    "--show-id",
                ],
            );
            let trace = stderr(&result);
            assert!(!trace.contains("resident_fallback"), "{trace}");
            if selector != "apply" {
                assert!(trace.contains("analysis_bodies=0"), "{trace}");
            }
        }
        assert!(
            compare_revision(&project, &["check", "main.wi"])
                .status
                .success()
        );
    }
}

#[test]
fn owner_effects_refreshes_simultaneous_edits_before_selection() {
    let project = Project::new();
    let path = project.0.join("main.wi");
    let query = [
        "effects",
        "main",
        "--source",
        "main.wi",
        "--format",
        "json",
        "--explain",
        "--show-id",
    ];
    for (i, expr) in ["1", "22", "123+1", "1", "4+2", "5"].iter().enumerate() {
        fs::write(
            project.0.join("prov.wi"),
            format!("pub fn a()->i64{{return {expr};}}"),
        )
        .unwrap();
        fs::write(&path,format!("import prov; fn b()->i64{{return {expr};}} fn c()->i64{{return {expr};}} fn main(){{println(prov::a());println(b());println(c());}}")).unwrap();
        if i == 0 {
            project.check("main.wi");
        }
        let result = compare_revision(&project, &query);
        let trace = stderr(&result);
        assert!(!trace.contains("resident_fallback"), "{trace}");
        if i != 0 {
            assert!(trace.contains("\"typed_bodies_evaluated\":3"), "{trace}");
        }
        let warm = compare_revision(&project, &["check", "main.wi"]);
        assert!(warm.status.success());
        assert!(
            stderr(&warm).contains("analysis_bodies=0"),
            "{}",
            stderr(&warm)
        );
    }
}

fn compare_callback_changes(
    provider: &str,
    frame: &str,
    edits: &[&str],
    selector: &str,
    error: Option<&str>,
) {
    let project = Project::new();
    fs::write(project.0.join("prov.wi"), provider).unwrap();
    let query = [
        "effects",
        selector,
        "--source",
        "main.wi",
        "--format",
        "json",
        "--explain",
        "--show-id",
    ];
    for (index, edit) in edits.iter().enumerate() {
        fs::write(project.0.join("main.wi"), frame.replace("BODY", edit)).unwrap();
        if index == 1 {
            compare_revision(&project, &query);
        }
        let check = compare_revision(&project, &["check", "main.wi"]);
        if index == 1 {
            let stats = stderr(&check);
            assert!(
                stats.contains("\"resident_recompute\"")
                    && stats.contains("\"scope\":\"whole project\""),
                "{stats}"
            );
        }
        if let Some(code) = error.filter(|_| index == 1) {
            assert_eq!(check.status.code(), Some(1));
            assert!(diagnostic_text(&check).contains(code), "{}", stderr(&check));
        } else {
            assert!(check.status.success(), "{}", stderr(&check));
            compare_revision(&project, &query);
            let mut main = query;
            main[1] = "main";
            compare_revision(&project, &main);
        }
    }
}

const CALLBACKS: &str =
    "fn pure(x:i64)->i64{return x;} fn risk(x:i64)->i64{println(x);return x+1;}";
const WRAPPER: &str =
    "fn apply(f:fn(i64)->i64)->i64{return f(1);} pub fn wrap<T>(x:T){apply(risk);}";

#[test]
fn owner_effects_inventory_rechecks_provider_callback_safety() {
    for (context, code) in [
        ("pub fn safe(){apply(pure);}", None),
        ("@effects(no_io) pub fn safe(){apply(pure);}", Some("E2610")),
        (
            "class G{pub static a:Mutex<i64> =Mutex::new(1);} fn risk(x:i64)->i64{lock G::a as y{y;}return x;} pub fn safe(){lock G::a as y{apply(pure);}}",
            Some("E2605"),
        ),
    ] {
        let imports = if context.contains("Array") {
            "import std::collections::Array;"
        } else {
            ""
        };
        let callbacks = if context.contains("fn risk") {
            "fn pure(x:i64)->i64{return x;}"
        } else {
            CALLBACKS
        };
        compare_callback_changes(
            &format!("{imports}{callbacks}{WRAPPER}{context}"),
            "import prov; fn main(){prov::safe();BODY}",
            &["", "prov::wrap(1);", ""],
            "apply",
            None,
        );
        if let Some(code) = code {
            let project = Project::new();
            let provider = format!("{imports}{callbacks}{WRAPPER}{context}");
            fs::write(project.0.join("prov.wi"), &provider).unwrap();
            fs::write(
                project.0.join("main.wi"),
                "import prov; fn main(){prov::safe();prov::wrap(1);}",
            )
            .unwrap();
            assert!(
                compare_revision(&project, &["check", "main.wi"])
                    .status
                    .success()
            );
            // The unrelated wrapper must not contaminate apply(pure), while
            // changing this call's actual callback must invalidate its proof.
            fs::write(
                project.0.join("prov.wi"),
                provider.replace("apply(pure)", "apply(risk)"),
            )
            .unwrap();
            let result = compare_revision(&project, &["check", "main.wi"]);
            assert_eq!(result.status.code(), Some(1));
            assert!(
                diagnostic_text(&result).contains(code),
                "{}",
                stderr(&result)
            );
        }
    }
    // Task sharing uses build-wide reachability, independently from the
    // argument-sensitive effect and lock contracts checked above.
    compare_callback_changes(
        &format!(
            "import std::collections::Array;fn pure(x:i64)->i64{{return x;}}{WRAPPER}class G{{pub static data:Array<i64>=[1];}}fn risk(x:i64)->i64{{println(G::data.len());return x;}}fn work(){{apply(pure);}}pub fn safe(){{spawn work();}}"
        ),
        "import prov;fn main(){prov::safe();BODY}",
        &["", "prov::wrap(1);", ""],
        "apply",
        Some("E2402"),
    );
}

#[test]
fn owner_effects_inventory_rechecks_retiring_edited_producers() {
    let active = "one();} fn main(){id(1)+id(true);";
    compare_callback_changes(
        "",
        "fn one()->i64{return 1;} fn two()->i64{return 2;} fn id<T>(x:T)->i64{return BODY}",
        &[active, "two();} fn main(){", active],
        "id",
        None,
    );
}

#[test]
fn owner_effects_inventory_rechecks_callback_producers_and_retirement() {
    compare_callback_changes(
        "",
        "fn pure(x:i64)->i64{return x;} fn apply(f:fn(i64)->i64)->i64{return f(1);} fn wrap<T>(x:T){apply(risk);} class G{pub static a:i64=make();} fn make()->i64{return apply(pure);} fn risk(x:i64)->i64{return G::a;} fn main(){println(G::a);BODY}",
        &["", "wrap(1);", ""],
        "apply",
        Some("E0838"),
    );
    compare_callback_changes(
        "",
        &format!("{CALLBACKS}{WRAPPER} fn main(){{apply(pure);BODY}}"),
        &["wrap(1);", "", "wrap(true);"],
        "apply",
        None,
    );
    compare_callback_changes(
        "",
        &format!("{CALLBACKS} fn a(f:fn(i64)->i64){{f(1);a(f);}} fn main(){{a(BODY);}}"),
        &["pure", "risk", "pure"],
        "a",
        None,
    );
    let generic = format!(
        "{CALLBACKS} fn apply<T>(f:fn(i64)->i64,x:T)->i64{{return f(1);}} fn main(){{BODY}}"
    );
    compare_callback_changes(
        "",
        &generic,
        &[
            "apply(pure,1);apply(pure,true);",
            "apply(risk,1);apply(pure,true);",
            "apply(pure,true);apply(risk,1);",
            "apply(pure,1);",
            "",
            "apply(pure,1);",
        ],
        "apply",
        None,
    );
}

#[test]
fn owner_effects_inventory_rechecks_storage_escape_and_withdrawal() {
    // Escaping an unrelated Thing cannot replace the callback stored in Box.
    // The companion first-use test also selects Box(risk) and requires E2610.
    for contract in ["", "@effects(no_panic)"] {
        compare_callback_changes(
            "pub class Thing{} pub fn other()->Thing{return new Thing();}",
            &format!(
                "import prov; fn pure(x:i64)->i64{{return x;}} fn risk(x:i64)->i64{{return x+1;}} fn also(){{let g=risk;g(1);}} class Box{{pub f:fn(i64)->i64;}} fn change(){{BODY}} {contract} fn read(){{let b=new Box(pure);let g=b.f;g(1);}} fn main(){{read();}}"
            ),
            &["", "prov::other();", ""],
            "read",
            None,
        );
    }
}

#[test]
fn owner_effects_inventory_keeps_stable_generic_callback_edits_local() {
    for n in [64, 256] {
        let project = Project::new();
        let padding: String = (0..n).map(|i| format!("fn pad{i}(){{}}")).collect();
        for (i, (bonus, arg)) in [("1", "1"), ("2", "1"), ("2", "2"), ("1", "1")]
            .into_iter()
            .enumerate()
        {
            let code = format!(
                "{padding}{CALLBACKS} fn apply<T>(f:fn(i64)->i64,x:T)->i64{{return f(1);}} fn main(){{let g=|v:i64| v+{bonus};apply(g,{arg});apply(pure,true);}}"
            );
            fs::write(project.0.join("main.wi"), code).unwrap();
            let result = compare_revision(&project, &["check", "main.wi"]);
            assert!(result.status.success(), "{}", stderr(&result));
            if i > 0 {
                let stats = stderr(&result);
                assert!(!stats.contains("resident_fallback"), "{stats}");
                let bodies = stats
                    .lines()
                    .filter_map(|line| line.strip_prefix("willow-query-cache "))
                    .filter_map(|s| serde_json::from_str::<Value>(s).ok())
                    .find_map(|v| v["resident_check"]["typed_bodies_evaluated"].as_u64())
                    .unwrap();
                assert!(bodies <= 4, "{stats}");
            }
            for selector in ["apply", "main"] {
                let query = compare_revision(
                    &project,
                    &[
                        "effects",
                        selector,
                        "--source",
                        "main.wi",
                        "--format",
                        "json",
                        "--explain",
                        "--show-id",
                    ],
                );
                assert!(
                    stderr(&query).contains("\"records_loaded\""),
                    "{}",
                    stderr(&query)
                );
            }
        }
    }
}

#[test]
fn owner_effects_inventory_observes_storage_before_first_callback_use() {
    let frame = "import prov; fn pure(x:i64)->i64{return x;} fn risk(x:i64)->i64{return x+1;} class Box{pub f:fn(i64)->i64;} fn change(){prov::other();} @effects(no_panic) fn read(){BODY} fn main(){read();}";
    let provider = "pub class Thing{} pub fn other()->Thing{return new Thing();}";
    let read = "let h=risk;h;let b=new Box(pure);let g=b.f;g(1);";
    // Merely storing an unused risky callback does not taint the pure value
    // selected from a different object. Calling the risky value still fails.
    compare_callback_changes(provider, frame, &["", read, ""], "read", None);
    compare_callback_changes(
        provider,
        frame,
        &["", &read.replace("new Box(pure)", "new Box(risk)"), ""],
        "read",
        Some("E2610"),
    );
    compare_callback_changes(
        provider,
        &frame.replace("@effects(no_panic) ", ""),
        &["", read, "", read],
        "read",
        None,
    );
}

#[test]
fn owner_effects_inventory_observes_dormant_forwarder_on_first_use() {
    let frame = "fn pure(x:i64)->i64{return x;} fn risk(x:i64)->i64{return x+1;} fn pass(f:fn(i64)->i64)->fn(i64)->i64{return f;} fn main(){BODY}";
    compare_callback_changes(
        "",
        frame,
        &["", "let g=pass(pure);g(1);", "", "let g=pass(risk);g(1);"],
        "main",
        None,
    );
}

fn query_events(output: &Output, key: &str) -> Vec<Value> {
    stderr(output)
        .lines()
        .filter_map(|l| l.strip_prefix("willow-query-cache "))
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|v| v.get(key).cloned())
        .collect()
}

#[test]
fn owner_verification_cumulative_budget_includes_unchanged_proofs() {
    let mut chain = String::new();
    let mut call = "x".to_owned();
    for i in 0..15 {
        let name = format!("long{i}{}", "a".repeat(10_000));
        chain += &format!("@pure fn {name}(x:i64)->i64{{return {call};}}\n");
        call = format!("{name}(x)");
    }
    for fixed in [0, 4] {
        let project = Project::new();
        let mut source = format!("{chain}@pure fn helper(x:i64)->i64{{return BODY;}}\n");
        for i in 0..6 {
            let body = if i < fixed { &call } else { "helper(x)" };
            source += &format!(
                "@pure @verified fn caller{i}(x:i64)->i64 ensures result==x {{return {body};}}\n"
            );
        }
        source += "fn main(){}";
        for (step, body) in ["x", &call, &call, "x", "x"].into_iter().enumerate() {
            fs::write(project.0.join("main.wi"), source.replace("BODY", body)).unwrap();
            let out = compare_revision(&project, &["check", "main.wi"]);
            let rejected = matches!(step, 1 | 2);
            assert_eq!(out.status.success(), !rejected);
            assert!(query_events(&out, "resident_recompute").is_empty());
            if rejected {
                let text = diagnostic_text(&out);
                assert!(text.contains("SMT byte budget exceeded"));
                assert!(text.contains("solver session is invalid"));
                assert_eq!(
                    query_events(&out, "verification_budget")[0]["exhausted"],
                    true
                );
                assert_eq!(
                    query_events(&out, "verification_budget_replay")[0]["roots"],
                    6
                );
                assert!(query_events(&out, "candidate_published").is_empty());
            }
            if step >= 3 {
                assert!(!query_events(&out, "solver_input").is_empty());
            }
        }
    }
}

#[test]
fn owner_qualified_templates_bind_only_selected_accesses() {
    for n in [2, 12, 32] {
        let project = Project::new();
        let mut imports = String::new();
        for i in 0..n {
            fs::write(project.0.join(format!("m{i}.wi")), "pub fn id<T>(x:T)->T{return x;} pub class Box<T>{pub v:T;pub fn get(self)->T{return self.v;}}").unwrap();
            if i != 0 {
                imports += &format!("import m{i};\n");
            }
        }
        for (import, call, class) in [
            ("import m0;", "m0::id(BODY)", false),
            ("import m0 as chosen;", "chosen :: id(BODY)", false),
            ("import m0::id as selected;", "selected(BODY)", false),
            ("import m0;", "new m0::Box<i64>(BODY).get()", true),
            (
                "import m0 as chosen;",
                "new chosen::Box<i64>(BODY).get()",
                true,
            ),
            (
                "import m0::Box as Selected;",
                "new Selected<i64>(BODY).get()",
                true,
            ),
        ] {
            let source = format!("{imports}{import} fn main(){{println({call});}}");
            for (step, body) in ["1", "2", "2", "1"].into_iter().enumerate() {
                fs::write(project.0.join("main.wi"), source.replace("BODY", body)).unwrap();
                let out = compare_revision(&project, &["check", "main.wi"]);
                assert!(out.status.success(), "{}", stderr(&out));
                if step == 0 {
                    continue;
                }
                assert!(
                    query_events(&out, "resident_recompute").is_empty(),
                    "{}",
                    stderr(&out)
                );
                let bindings = query_events(&out, "template_bindings");
                let visits = |field: &str| {
                    bindings
                        .iter()
                        .map(|b| b[field].as_u64().unwrap())
                        .sum::<u64>()
                };
                let edits = u64::from(step != 2);
                assert_eq!(
                    visits("functions"),
                    edits * u64::from(!class),
                    "{call}: {bindings:?}"
                );
                assert_eq!(
                    visits("classes"),
                    edits * u64::from(class),
                    "{call}: {bindings:?}"
                );
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn owner_verification_denied_first_slot_checks_live_service() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let solver = std::env::var_os("WILLOW_Z3").unwrap_or_else(|| "z3".into());
    let real = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join(&solver))
        .find(|p| p.is_file())
        .unwrap()
        .canonicalize()
        .unwrap();
    let project = Project::new();
    let first = project.0.join("first");
    let second = project.0.join("second");
    fs::create_dir(&first).unwrap();
    fs::create_dir(&second).unwrap();
    let shadow = first.join("z3");
    fs::write(&shadow, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&shadow, fs::Permissions::from_mode(0o601)).unwrap();
    // Root can execute with any execute bit. This control needs an ordinary user.
    if Command::new(&shadow).status().is_ok() {
        return;
    }
    let path = std::env::join_paths([first, second.clone()]).unwrap();
    fs::write(
        project.0.join("main.wi"),
        "@pure @verified fn caller(x:i64)->i64 ensures result==x {return x;} fn main(){}",
    )
    .unwrap();
    let working = second.join("z3");
    let mut endpoint = None;
    for step in 0..6 {
        if matches!(step, 0 | 4) {
            symlink(&real, &working).unwrap()
        }
        if step == 2 {
            fs::remove_file(&working).unwrap()
        }
        for args in [
            &["check", "main.wi"][..],
            &[
                "effects",
                "caller",
                "--source",
                "main.wi",
                "--format",
                "json",
                "--explain",
                "--show-id",
            ],
        ] {
            let mut cmd = project.command();
            cmd.env("PATH", &path).env_remove("WILLOW_Z3").args(args);
            let actual = cmd.output().unwrap();
            let disk = cmd.env("WILLOW_COMPILER_OWNER", "0").output().unwrap();
            let cold = cmd.env("WILLOW_QUERY_CACHE", "0").output().unwrap();
            for out in [&actual, &disk] {
                assert_eq!(out.status.code(), cold.status.code(), "{}", stderr(out));
                assert_eq!(diagnostic_text(out), diagnostic_text(&cold));
                assert_eq!(out.stdout, cold.stdout);
            }
            if matches!(step, 2 | 3) {
                assert!(!actual.status.success());
                let log = stderr(&actual);
                assert!(!log.contains("compiler owner unavailable"), "{log}");
                assert!(log.contains(r#""opened":false"#), "{log}");
                assert!(
                    log.contains("E2632")
                        && log.contains("revision_roots")
                        && !log.contains("resident_producer")
                        && !log.contains("resident_fallback"),
                    "{log}"
                );
            }
            if args[0] == "check" && matches!(step, 1 | 5) {
                assert!(is_retained_noop(&actual), "{}", stderr(&actual));
                assert!(
                    !stderr(&disk).contains("\"completed_check\":true")
                        && !query_events(&disk, "solver_input").is_empty(),
                    "{}",
                    stderr(&disk)
                );
            }
            assert_eq!(
                *endpoint.get_or_insert_with(|| project.endpoint()),
                project.endpoint()
            );
        }
    }
}

#[test]
fn owner_verification_relative_search_unused_preserves_incremental_work() {
    for n in [256, 512, 1024] {
        let project = Project::new();
        let pad: String = (0..n).map(|i| format!("fn pad{i}(){{}}\n")).collect();
        let path = std::env::join_paths(
            [PathBuf::from("tools"), PathBuf::new()]
                .into_iter()
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let mut endpoint = None;
        for (step, value) in [1, 1, 2, 2, 1].into_iter().enumerate() {
            fs::write(
                project.0.join("main.wi"),
                format!("{pad}fn leaf()->i64{{return {value};}} fn main(){{leaf();}}"),
            )
            .unwrap();
            let out = project
                .command()
                .env("PATH", &path)
                .env("WILLOW_Z3", format!("missing-{step}"))
                .args(["check", "main.wi"])
                .output()
                .unwrap();
            let log = stderr(&out);
            assert!(out.status.success(), "{log}");
            assert!(!log.contains("solver_input"));
            if step > 0 {
                assert!(
                    !log.contains("resident_producer") && !log.contains("resident_fallback"),
                    "{log}"
                );
                assert_eq!(is_retained_noop(&out), matches!(step, 1 | 3), "{log}");
            }
            assert_eq!(
                *endpoint.get_or_insert_with(|| project.endpoint()),
                project.endpoint()
            );
        }
    }
}

#[test]
fn owner_verification_subscribes_to_shared_model_once_per_user() {
    for (width, users) in [(128, 128), (256, 256), (512, 512), (512, 1), (1, 512)] {
        let project = Project::new();
        let fields = (0..width)
            .map(|i| format!("pub n{i}:i64;"))
            .collect::<String>();
        let readers = (0..users)
            .map(|i| format!("@pure fn use{i}(x:Wide)->i64{{return 1;}}"))
            .collect::<String>();
        let frame = format!("class Wide{{{fields}}}{readers}fn main(){{}}");
        for (step, src) in [
            frame.clone(),
            frame.replacen("return 1", "return 2", 1),
            frame,
        ]
        .into_iter()
        .enumerate()
        {
            fs::write(project.0.join("main.wi"), src).unwrap();
            let output = compare_revision(&project, &["check", "main.wi"]);
            let stats = stderr(&output);
            assert!(
                output.status.success()
                    && !stats.contains("resident_recompute")
                    && !stats.contains("solver_input"),
                "{stats}"
            );
            let records: Vec<_> = stats
                .lines()
                .filter_map(|line| line.strip_prefix("willow-query-cache "))
                .filter_map(|text| serde_json::from_str::<Value>(text).ok())
                .filter_map(|v| v.get("verification_data").cloned())
                .collect();
            assert!(!records.is_empty(), "{stats}");
            let sum = |name: &str| {
                records
                    .iter()
                    .map(|v| v[name].as_u64().unwrap())
                    .sum::<u64>()
            };
            assert_eq!(sum("contexts"), 0);
            assert_eq!(sum("definition_bytes"), 0);
            assert_eq!(sum("types"), u64::from(step == 0));
            assert_eq!(sum("field_edges"), if step == 0 { 3 * width } else { 0 });
            assert_eq!(sum("root_subscriptions"), if step == 0 { users } else { 1 });
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn owner_verification_compiled_proofs_are_reissued_by_consumers() {
    for change_proof in [true, false] {
        let project = Project::new();
        let source = project.0.join("main.wi");
        let write = |n: usize| {
            let proof = if change_proof { n } else { 1 };
            let plain = if change_proof { 1 } else { n };
            fs::write(&source,format!("@pure @verified fn leaf()->i64 ensures result>0 {{return {proof};}} fn main(){{println(leaf()+{plain});}}")).unwrap();
        };
        write(1);
        project.check("main.wi");
        let endpoint = project.endpoint();
        for (i, producer) in ["build", "run"].into_iter().enumerate() {
            write(i + 2);
            let out = project
                .command()
                .args([producer, "main.wi"])
                .output()
                .unwrap();
            assert!(
                out.status.success() && query_events(&out, "publication").is_empty(),
                "{}",
                stderr(&out)
            );
            let args = [
                "effects",
                "leaf",
                "--source",
                "main.wi",
                "--format",
                "json",
                "--explain",
                "--show-id",
            ];
            let query = compare_revision(&project, &args);
            assert!(
                !query_events(&query, "solver_input").is_empty(),
                "{}",
                stderr(&query)
            );
            let check = project.check("main.wi");
            assert!(is_retained_noop(&check), "{}", stderr(&check));
            assert_eq!(project.endpoint(), endpoint);
        }
    }
}

#[test]
fn owner_verification_nested_width_reuses_structural_slots() {
    for width in [8, 128, 512] {
        let project = Project::new();
        let fields = (0..width)
            .map(|i| format!("pub n{i}:Inner;"))
            .collect::<String>();
        let frame = format!(
            "class Inner{{pub n:i64;pub fn set(&mut self){{BODY}}}} class Wide{{{fields}}} @pure fn use_wide(x:Wide)->i64{{return 1;}} fn main(){{}}"
        );
        for (step, edit) in ["", "self.n=1;", "self.n=2;", "", "self.n=1;", ""]
            .iter()
            .enumerate()
        {
            fs::write(project.0.join("main.wi"), frame.replace("BODY", edit)).unwrap();
            let out = compare_revision(&project, &["check", "main.wi"]);
            let log = stderr(&out);
            assert!(
                out.status.success() && !log.contains("resident_fallback"),
                "{log}"
            );
            let stats: Vec<Value> = log
                .lines()
                .filter_map(|l| l.strip_prefix("willow-query-cache "))
                .filter_map(|s| serde_json::from_str(s).ok())
                .collect();
            let sum = |key: &str, field: &str| {
                stats
                    .iter()
                    .filter_map(|s| s[key][field].as_u64())
                    .sum::<u64>()
            };
            assert_eq!(
                sum("verification_data", "field_edges"),
                if step == 0 { 3 * (width + 1) } else { 0 },
                "{log}"
            );
            if step > 0 {
                assert!(!log.contains("resident_producer"), "{log}");
                assert_eq!(
                    sum("field_proof", "model_edges"),
                    // Removing the assignment also visits its own marker
                    // subscription. Replacing one positive vote keeps the
                    // joined field fact unchanged.
                    [0, 2, 0, 3, 2, 3][step],
                    "{log}"
                );
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn owner_verification_only_selected_prefix_and_live_obligations_require_a_solver() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let solver = std::env::var_os("WILLOW_Z3").unwrap_or_else(|| "z3".into());
    let real = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join(&solver))
        .find(|f| f.is_file())
        .unwrap()
        .canonicalize()
        .unwrap();
    for n in [256, 512] {
        let project = Project::new();
        for dir in ["first", "last"] {
            fs::create_dir(project.0.join(dir)).unwrap();
        }
        symlink(&real, project.0.join("first/z3")).unwrap();
        let script = project.0.join("last/z3");
        fs::write(&script, "#!/bin/sh\nexit 12\n").unwrap();
        fs::set_permissions(script, fs::Permissions::from_mode(0o700)).unwrap();
        let pad: String = (0..n)
            .map(|i| format!("fn pad{i}()->i64{{\nlet x=1;\nreturn x;\n}}\n"))
            .collect();
        let proof = "@pure @verified fn id(x:i64)->i64 ensures result==x{return x;}";
        let mut endpoint = None;
        for (step, (decl, value)) in [
            (proof, 1),
            (proof, 1),
            (proof, 2),
            (proof, 2),
            ("", 2),
            ("", 2),
            (proof, 2),
            (proof, 2),
        ]
        .into_iter()
        .enumerate()
        {
            fs::write(
                project.0.join("main.wi"),
                format!("{pad}{decl}fn main(){{println({value});}}"),
            )
            .unwrap();
            let args = &["check", "main.wi"];
            let out = project
                .command()
                .env_remove("WILLOW_Z3")
                .env("PATH", "first:last")
                .args(args)
                .output()
                .unwrap();
            let log = stderr(&out);
            assert!(out.status.success(), "{step} {log}");
            assert_eq!(
                *endpoint.get_or_insert_with(|| project.endpoint()),
                project.endpoint()
            );
            if matches!(step, 1 | 2 | 3 | 5 | 7) {
                assert!(
                    !log.contains("resident_producer") && !log.contains("resident_fallback"),
                    "{log}"
                );
                assert_eq!(is_retained_noop(&out), step != 2, "{log}");
            }
            if decl.is_empty() {
                for event in [
                    "solver_discovery",
                    "solver_launch",
                    "solver_image",
                    "solver_freshness",
                    "solver_input",
                    "solver_transport",
                ] {
                    assert!(!log.contains(event), "{step}: {log}");
                }
            } else {
                assert!(
                    !query_events(&out, "solver_input").is_empty()
                        && !log.contains("solver_freshness")
                        && !log.contains("solver_image"),
                    "{log}"
                );
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn owner_verification_effects_first_launch_failure_and_withdrawal() {
    let project = Project::new();
    let source = project.0.join("main.wi");
    let verified = "@pure @verified fn id(x:i64)->i64 ensures result==x{return x;} fn main(){}";
    fs::write(&source, verified).unwrap();
    project.check("main.wi");
    let endpoint = project.endpoint();
    let args = [
        "effects",
        "main",
        "--source",
        "main.wi",
        "--format",
        "json",
        "--explain",
        "--show-id",
    ];
    for step in 0..5 {
        if step == 2 {
            fs::write(&source, "fn main(){}").unwrap();
        }
        if step == 4 {
            fs::write(&source, verified).unwrap();
        }
        let mut cmd = project.command();
        cmd.args(args);
        if step < 2 {
            cmd.env("WILLOW_Z3", "./absent");
        }
        let actual = cmd.output().unwrap();
        let cold = cmd
            .env("WILLOW_QUERY_CACHE", "0")
            .env("WILLOW_COMPILER_OWNER", "0")
            .output()
            .unwrap();
        let log = stderr(&actual);
        assert_eq!(actual.status.success(), step >= 2, "{log}");
        assert_eq!(actual.status.code(), cold.status.code());
        assert_eq!(actual.stdout, cold.stdout);
        assert_eq!(diagnostic_text(&actual), diagnostic_text(&cold));
        if step < 2 {
            assert!(
                log.contains("revision_roots") && log.contains(r#""opened":false"#),
                "{log}"
            );
        } else if step < 4 {
            assert!(
                !log.contains("solver_discovery")
                    && !log.contains("solver_launch")
                    && !log.contains("solver_image"),
                "{log}"
            );
        } else {
            assert!(log.contains("resident_effect_query"), "{log}");
        }
        assert_eq!(endpoint, project.endpoint());
    }
}

#[cfg(target_os = "linux")]
fn direct_solver() -> PathBuf {
    let name = std::env::var_os("WILLOW_Z3").unwrap_or_else(|| "z3".into());
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join(&name))
        .find(|p| p.is_file())
        .unwrap()
        .canonicalize()
        .unwrap()
}

#[cfg(target_os = "linux")]
#[test]
fn owner_verification_solver_withdrawal_preserves_unrelated_records() {
    let mut withdrawal_work = std::collections::BTreeMap::new();
    for count in [256, 512] {
        let project = Project::new();
        let pad: String = (0..count)
            .map(|i| format!("fn pad{i}()->i64{{\nlet x=1;\nreturn x;\n}}\n"))
            .collect();
        let service = project.0.join("solver");
        fs::write(project.0.join("main.wi"),format!("{pad}@pure fn inc(x:i64)->i64{{return x;}} @pure @verified fn id(x:i64)->i64 ensures result==x{{return inc(x);}} @pure @verified fn caller(x:i64)->i64 ensures result==x{{return id(x);}} fn main(){{}}")).unwrap();
        let mut endpoint = None;
        for step in 0..10 {
            if step == 6 {
                fs::remove_file(&service).unwrap();
                // Change a body without changing the proof inventory.
                let entry = project.0.join("main.wi");
                let src = fs::read_to_string(&entry)
                    .unwrap()
                    .replacen("let x=1;", "let x=2;", 1);
                fs::write(entry, src).unwrap();
            }
            if step == 8 {
                if count == 512 {
                    fs::copy(direct_solver(), &service).unwrap();
                } else {
                    std::os::unix::fs::symlink(direct_solver(), &service).unwrap();
                }
            }
            if step == 4 && count == 512 {
                // Same version but a new file identity requires real proofs.
                fs::copy(direct_solver(), &service).unwrap();
            } else if matches!(step, 0 | 4) {
                std::os::unix::fs::symlink(direct_solver(), &service).unwrap();
            }
            if step == 2 {
                fs::remove_file(&service).unwrap();
            }
            for args in [
                &["check", "main.wi"][..],
                &[
                    "effects", "caller", "--source", "main.wi", "--format", "json",
                ],
            ] {
                let mut cmd = project.command();
                cmd.env("WILLOW_Z3", &service).args(args);
                let out = cmd.output().unwrap();
                let log = stderr(&out);
                assert_eq!(
                    *endpoint.get_or_insert_with(|| project.endpoint()),
                    project.endpoint()
                );
                let missing = matches!(step, 2 | 3 | 6 | 7);
                assert_eq!(out.status.success(), !missing, "{log}");
                if step == 0 {
                    continue;
                }
                assert!(
                    !log.contains("resident_producer")
                        && !log.contains("resident_fallback")
                        && !log.contains("compiler owner unavailable"),
                    "{log}"
                );
                for field in ["analysis_bodies=", "effect_inventory="] {
                    let counts = log
                        .split_whitespace()
                        .filter_map(|s| s.strip_prefix(field)?.parse::<usize>().ok())
                        .collect::<Vec<_>>();
                    assert!(!counts.is_empty(), "{log}");
                    let total = counts.iter().sum::<usize>();
                    if missing {
                        // The unit check and the diagnostic pass both consume
                        // the contract set. The edited pad adds one body.
                        assert_eq!(
                            *withdrawal_work
                                .entry((step, args[0], field))
                                .or_insert(total),
                            total,
                            "{log}"
                        );
                    }
                    if missing && step >= 6 && field == "effect_inventory=" {
                        assert_eq!(total, 70, "{log}");
                    } else {
                        assert!(total <= 64, "{log}");
                    }
                }
                if !missing {
                    assert!(!query_events(&out, "solver_input").is_empty(), "{log}");
                }
                if missing {
                    assert!(log.contains(r#""opened":false"#), "{log}");
                    assert_eq!(
                        query_events(&out, "revision_roots")[0]["owners"],
                        2,
                        "{log}"
                    );
                    // Both contracts run together. Diagnostic reconstruction
                    // can also load the pure definition and the changed pad.
                    assert!(log.contains(r#""rejected":true"#), "{log}");
                    let attempts = query_events(&out, "candidate_attempts");
                    assert!(
                        (2..=8).contains(&attempts[0]["typed_bodies"].as_u64().unwrap()),
                        "{log}"
                    );
                    assert_eq!(diagnostic_text(&out).matches("E2632").count(), 1);
                    let cold = cmd.env("WILLOW_QUERY_CACHE", "0").output().unwrap();
                    assert_eq!(out.status.code(), cold.status.code());
                    assert_eq!(out.stdout, cold.stdout);
                    assert_eq!(diagnostic_text(&out), diagnostic_text(&cold));
                } else if step == 8 && args[0] == "check" {
                    assert!(log.contains("resident_check"), "{log}");
                } else {
                    assert!(
                        is_retained_noop(&out) && log.contains(r#""opened":true"#),
                        "{log}"
                    );
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn owner_verification_search_preserves_native_launch_descriptor_capacity() {
    use std::os::unix::{fs::symlink, process::CommandExt};
    for mode in ["duplicates", "aliases", "distinct", "opaque"] {
        let project = Project::new();
        let solver = direct_solver();
        let mut dirs = Vec::new();
        for n in 0..64 {
            let dir = project.0.join(format!("dir{n}"));
            fs::create_dir(&dir).unwrap();
            if mode == "distinct" && n > 0 {
                fs::copy("/bin/false", dir.join("z3")).unwrap();
            } else {
                symlink(&solver, dir.join("z3")).unwrap();
            }
            dirs.push(dir);
        }
        if mode == "duplicates" {
            dirs.fill(project.0.join("dir0"));
        }
        let path = std::env::join_paths(dirs).unwrap();
        let limit = if mode == "opaque" { 19 } else { 64 };
        let run = |cmd: &mut Command| {
            cmd.env_remove("WILLOW_Z3").env("PATH", &path);
            // SAFETY: setrlimit only changes the child's file limit before exec.
            unsafe {
                cmd.pre_exec(move || {
                    let bounds = libc::rlimit {
                        rlim_cur: limit,
                        rlim_max: limit,
                    };
                    if libc::setrlimit(libc::RLIMIT_NOFILE, &bounds) == 0 {
                        Ok(())
                    } else {
                        Err(std::io::Error::last_os_error())
                    }
                });
            }
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "mode={mode} {}", stderr(&out));
            out
        };
        run(Command::new("z3").arg("-version"));
        fs::write(
            project.0.join("main.wi"),
            "@pure @verified fn id(x:i64)->i64 ensures result==x{return x;} fn main(){}",
        )
        .unwrap();
        let out = run(project
            .command()
            .env("WILLOW_QUERY_CACHE", "0")
            .args(["check", "main.wi"]));
        assert!(!stderr(&out).contains("solver_image"));
        assert!(!query_events(&out, "solver_input").is_empty());
        if mode != "opaque" {
            run(project.command().args(["check", "main.wi"]));
            let warm = run(project.command().args(["check", "main.wi"]));
            assert!(is_retained_noop(&warm), "{}", stderr(&warm));
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn owner_verification_revalidates_published_destinations() {
    for owner in ["0", "1"] {
        for args in [
            &["check", "main.wi"][..],
            &["effects", "id", "--source", "main.wi", "--format", "json"],
        ] {
            let project = Project::new();
            let dir = project.0.join("reports");
            fs::write(
                project.0.join("main.wi"),
                "@pure @verified fn id(x:i64)->i64 ensures result==x{return x;} fn main(){}",
            )
            .unwrap();
            let call = |args: &[&str], cached: bool| {
                let mut cmd = project.command();
                cmd.env("WILLOW_Z3", direct_solver())
                    .env("WILLOW_COMPILER_OWNER", owner)
                    .env("WILLOW_VERIFICATION_DIR", &dir);
                if !cached {
                    cmd.env("WILLOW_QUERY_CACHE", "0");
                }
                cmd.args(args).output().unwrap()
            };
            let seed = call(&["check", "main.wi"], true);
            assert!(seed.status.success(), "{}", stderr(&seed));
            let dest = fs::read_dir(&dir)
                .unwrap()
                .map(|item| item.unwrap().path())
                .find(|d| {
                    d.join("verification.smt2")
                        .metadata()
                        .is_ok_and(|m| m.len() > 0)
                })
                .unwrap();
            let saved = project.0.join("saved");
            fs::rename(&dest, &saved).unwrap();
            fs::write(&dest, "obstructed").unwrap();
            for blocked in [true, true, false, false] {
                if !blocked && saved.exists() {
                    fs::remove_file(&dest).unwrap();
                    fs::rename(&saved, &dest).unwrap();
                }
                let out = call(args, true);
                let cold = call(args, false);
                assert_eq!(out.status.success(), !blocked, "{}", stderr(&out));
                assert_eq!(out.status.code(), cold.status.code());
                assert_eq!(out.stdout, cold.stdout);
                assert_eq!(diagnostic_text(&out), diagnostic_text(&cold));
                assert_eq!(diagnostic_text(&out).contains("E2632"), blocked);
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn owner_verification_retry_respects_semantic_errors_and_phase_suppression() {
    let project = Project::new();
    let service = project.0.join("solver");
    std::os::unix::fs::symlink(direct_solver(), &service).unwrap();
    let mut cmd = project.command();
    cmd.env("WILLOW_Z3", &service).args(["check", "main.wi"]);
    for (step, body) in ["1", "true", "2", "3", "3", "3"].into_iter().enumerate() {
        if step == 1 {
            fs::remove_file(&service).unwrap();
        }
        if step == 5 {
            std::os::unix::fs::symlink(direct_solver(), &service).unwrap();
        }
        let effect = if step == 3 { "println(42);" } else { "" };
        fs::write(project.0.join("main.wi"),format!("@pure @verified fn id(x:i64)->i64 ensures result==x{{return x;}} fn other()->i64{{return {body};}} @effects(no_io) fn main(){{{effect}}}")).unwrap();
        let out = cmd.env_remove("WILLOW_QUERY_CACHE").output().unwrap();
        let cold = cmd.env("WILLOW_QUERY_CACHE", "0").output().unwrap();
        assert_eq!(
            out.status.success(),
            matches!(step, 0 | 5),
            "{}",
            stderr(&out)
        );
        assert_eq!(out.status.code(), cold.status.code());
        assert_eq!(out.stdout, cold.stdout);
        assert_eq!(diagnostic_text(&out), diagnostic_text(&cold));
        if step == 3 {
            let messages = diagnostic_text(&out);
            assert!(
                messages.contains("E2632") && messages.contains("E2610"),
                "{messages}"
            );
        }
        if step > 0 {
            assert!(
                !stderr(&out).contains("resident_producer"),
                "{}",
                stderr(&out)
            );
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn owner_verification_retries_provider_before_consumer_during_unrelated_edit() {
    let project = Project::new();
    let service = project.0.join("solver");
    std::os::unix::fs::symlink(direct_solver(), &service).unwrap();
    fs::write(
        project.0.join("prov.wi"),
        "@pure @verified pub fn id(x:i64)->i64 ensures result==x{return x;}",
    )
    .unwrap();
    for step in 0..4 {
        if step == 1 {
            fs::remove_file(&service).unwrap();
        }
        if step == 3 {
            std::os::unix::fs::symlink(direct_solver(), &service).unwrap();
        }
        let body = if step == 0 { "" } else { "println(1);" };
        fs::write(project.0.join("main.wi"), format!("import prov; @pure @verified fn caller(x:i64)->i64 ensures result==x{{return prov::id(x);}} fn main(){{{body}}}")).unwrap();
        for args in [
            &["check", "main.wi"][..],
            &[
                "effects", "caller", "--source", "main.wi", "--format", "json",
            ],
        ] {
            let mut cmd = project.command();
            let out = cmd.env("WILLOW_Z3", &service).args(args).output().unwrap();
            let cold = cmd.env("WILLOW_QUERY_CACHE", "0").output().unwrap();
            assert_eq!(
                out.status.success(),
                matches!(step, 0 | 3),
                "{}",
                stderr(&out)
            );
            assert_eq!(out.status.code(), cold.status.code());
            assert_eq!(out.stdout, cold.stdout);
            assert_eq!(diagnostic_text(&out), diagnostic_text(&cold));
            if step > 0 {
                assert!(
                    !stderr(&out).contains("resident_producer"),
                    "{}",
                    stderr(&out)
                );
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn owner_verification_initial_failure_retries_only_pending_owners() {
    let check = &["check", "main.wi"][..];
    let effects = &[
        "effects",
        "id",
        "--source",
        "main.wi",
        "--format",
        "json",
        "--explain",
    ][..];
    for count in [256, 512] {
        let project = Project::new();
        let pad: String = (0..count)
            .map(|i| format!("fn pad{i}()->i64{{\nlet x=1;\nreturn x;\n}}\n"))
            .collect();
        let solver = project.0.join("solver");
        let mut endpoint = None;
        for (step, args) in [
            check,
            check,
            effects,
            check,
            effects,
            effects,
            check,
            if count == 256 { check } else { effects },
            effects,
            check,
        ]
        .into_iter()
        .enumerate()
        {
            if step == 7 {
                std::os::unix::fs::symlink(direct_solver(), &solver).unwrap();
            }
            if matches!(step, 0 | 3 | 4) {
                fs::write(project.0.join("main.wi"),format!("{pad}fn other()->i64{{return {step};}} @pure @verified fn id(x:i64)->i64 ensures result==x{{return x+0;}} fn main(){{println(other());}}")).unwrap();
            }
            let mut cmd = project.command();
            cmd.env("WILLOW_Z3", &solver).args(args);
            let out = cmd.output().unwrap();
            let log = stderr(&out);
            assert_eq!(
                *endpoint.get_or_insert_with(|| project.endpoint()),
                project.endpoint()
            );
            assert_eq!(out.status.success(), step >= 7, "{log}");
            if step < 7 {
                assert!(log.contains(r#""opened":false"#), "{log}");
                assert_eq!(diagnostic_text(&out).matches("E2632").count(), 1);
            }
            if step > 0 {
                assert!(
                    !log.contains("resident_producer")
                        && !log.contains("resident_fallback")
                        && !log.contains("compiler owner unavailable"),
                    "{log}"
                );
                for field in [
                    "analysis_bodies=",
                    "effect_inventory=",
                    "declaration_records=",
                ] {
                    let counts: Vec<_> = log
                        .split_whitespace()
                        .filter_map(|s| s.strip_prefix(field)?.parse::<usize>().ok())
                        .collect();
                    assert!(
                        !counts.is_empty() && counts.iter().sum::<usize>() <= 64,
                        "{log}"
                    );
                }
                if step <= 7 {
                    assert!(
                        !query_events(&out, "candidate_attempts").is_empty(),
                        "{log}"
                    );
                } else {
                    assert!(is_retained_noop(&out), "{log}");
                }
            }
            if matches!(step, 1 | 4 | 7 | 8) {
                let cold = cmd.env("WILLOW_QUERY_CACHE", "0").output().unwrap();
                assert_eq!(out.status.code(), cold.status.code());
                assert_eq!(out.stdout, cold.stdout);
                assert_eq!(diagnostic_text(&out), diagnostic_text(&cold));
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn owner_verification_uses_candidate_unit_destination_after_edit() {
    let check = &["check", "main.wi"][..];
    let effects = &[
        "effects", "first", "--source", "main.wi", "--format", "json",
    ][..];
    let first = "@pure @verified fn first(x:i64)->i64 ensures result==x{return x+0;}";
    let source = format!(
        "{first}\n@pure @verified fn second(x:i64)->i64 ensures result==x{{return x;}} fn main(){{}}"
    );
    let control = Project::new();
    let destination = |text: &str, name: &str| {
        let dir = control.0.join(name);
        fs::write(control.0.join("main.wi"), text).unwrap();
        let out = control
            .command()
            .env("WILLOW_QUERY_CACHE", "0")
            .env("WILLOW_VERIFICATION_DIR", &dir)
            .args(check)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        fs::read_dir(&dir)
            .unwrap()
            .map(|item| item.unwrap().path())
            .find(|d| {
                d.join("verification.smt2")
                    .metadata()
                    .is_ok_and(|m| m.len() > 0)
            })
            .unwrap()
    };
    let whole = destination(&source, "whole");
    let fragment = destination(&format!("{first} fn main(){{}}"), "fragment");
    assert_ne!(whole.file_name(), fragment.file_name());
    for obstruct_whole in [true, false] {
        for consumer in [check, effects] {
            let project = Project::new();
            let dir = project.0.join("reports");
            let invoke = |args: &[&str], cached: bool| {
                let mut cmd = project.command();
                cmd.env("WILLOW_VERIFICATION_DIR", &dir);
                if !cached {
                    cmd.env("WILLOW_QUERY_CACHE", "0");
                }
                cmd.args(args).output().unwrap()
            };
            let entry = project.0.join("main.wi");
            fs::write(&entry, source.replace("x+0", "x")).unwrap();
            let seed = invoke(check, true);
            assert!(seed.status.success(), "{}", stderr(&seed));
            fs::write(&entry, &source).unwrap();
            let target = dir.join(
                if obstruct_whole { &whole } else { &fragment }
                    .file_name()
                    .unwrap(),
            );
            fs::write(&target, "blocked").unwrap();
            let live = dir.join(whole.file_name().unwrap());
            let saved = dir.join("saved");
            for step in 0..7 {
                if step == 4 {
                    fs::rename(&live, &saved).unwrap();
                    fs::write(&live, "blocked").unwrap();
                }
                if step == 6 {
                    fs::remove_file(&live).unwrap();
                    fs::rename(&saved, &live).unwrap();
                }
                if step == 2 {
                    fs::remove_file(&target).unwrap();
                }
                let out = invoke(consumer, true);
                let log = stderr(&out);
                let blocked = (obstruct_whole && step < 2) || matches!(step, 4 | 5);
                assert!(
                    !log.contains("resident_producer") && !log.contains("resident_fallback"),
                    "{log}"
                );
                assert_eq!(out.status.success(), !blocked, "{log}");
                if !blocked {
                    for file in ["verification.json", "verification.smt2"] {
                        assert_eq!(
                            fs::read(dir.join(whole.file_name().unwrap()).join(file)).unwrap(),
                            fs::read(whole.join(file)).unwrap()
                        );
                    }
                    if step == 0 {
                        assert_eq!(query_events(&out, "solver_input").len(), 1, "{log}");
                    }
                }
                let cold = invoke(consumer, false);
                assert_eq!(out.status.code(), cold.status.code());
                assert_eq!(out.stdout, cold.stdout);
                assert_eq!(diagnostic_text(&out), diagnostic_text(&cold));
                assert_eq!(diagnostic_text(&out).contains("E2632"), blocked);
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn assert_output_retry(command: &mut Command, errors: usize) -> Output {
    let out = command.output().unwrap();
    let log = stderr(&out);
    assert_eq!(out.status.success(), errors == 0, "{log}");
    assert_eq!(
        diagnostic_text(&out).matches("E2632").count(),
        errors,
        "{log}"
    );
    assert!(
        !log.contains("resident_producer")
            && !log.contains("resident_fallback")
            && !log.contains("compiler owner unavailable"),
        "{log}"
    );
    let cold = command.env("WILLOW_QUERY_CACHE", "0").output().unwrap();
    assert_eq!(out.status.code(), cold.status.code());
    assert_eq!(out.stdout, cold.stdout);
    assert_eq!(diagnostic_text(&out), diagnostic_text(&cold));
    out
}

#[cfg(target_os = "linux")]
#[test]
fn owner_verification_retries_provider_output_independently_of_solver() {
    for blocked_initially in [false, true] {
        let project = Project::new();
        fs::write(
            project.0.join("prov.wi"),
            "@pure pub fn id(x:i64)->i64{return x;}",
        )
        .unwrap();
        let write = |n| {
            fs::write(project.0.join("main.wi"), format!(
            "import prov; @pure @verified fn caller(x:i64)->i64 ensures result==x{{return prov::id(x);}} fn other()->i64{{return {n};}} fn main(){{println(other());}}"
        )).unwrap()
        };
        write(1);
        let service = project.0.join("solver");
        std::os::unix::fs::symlink(direct_solver(), &service).unwrap();
        let reports = project.0.join("reports");
        let invoke = |args: &[&str]| {
            let mut cmd = project.command();
            cmd.env("WILLOW_VERIFICATION_DIR", &reports)
                .env("WILLOW_Z3", &service)
                .args(args);
            cmd
        };
        let check = &["check", "main.wi"][..];
        let effects = &[
            "effects", "caller", "--source", "main.wi", "--format", "json",
        ][..];
        let mut seed = invoke(check);
        if blocked_initially {
            seed.env("WILLOW_QUERY_CACHE", "0");
        }
        assert!(seed.output().unwrap().status.success());
        let provider = fs::read_dir(&reports)
            .unwrap()
            .map(|item| item.unwrap().path())
            .find(|d| fs::metadata(d.join("verification.smt2")).unwrap().len() == 0)
            .unwrap();
        fs::rename(&provider, project.0.join("original")).unwrap();
        fs::write(&provider, "blocked").unwrap();
        fs::remove_file(&service).unwrap();
        if blocked_initially {
            let out = invoke(check).output().unwrap();
            assert_eq!(diagnostic_text(&out).matches("E2632").count(), 2);
        }
        let endpoint = project.endpoint();
        for step in 0..7 {
            match step {
                2 => write(2),
                4 if blocked_initially => fs::remove_file(&provider).unwrap(),
                5 if !blocked_initially => fs::remove_file(&provider).unwrap(),
                4 | 5 => std::os::unix::fs::symlink(direct_solver(), &service).unwrap(),
                _ => (),
            }
            let count = usize::from(step < 4) + usize::from(step < 5);
            for args in if step % 2 == 0 {
                [check, effects]
            } else {
                [effects, check]
            } {
                let out = assert_output_retry(&mut invoke(args), count);
                assert_eq!(project.endpoint(), endpoint);
                if step < 4 || (step == 4 && !blocked_initially) {
                    let text = diagnostic_text(&out);
                    assert!(
                        text.contains("prov.wi")
                            && text.contains("cannot save verification artifacts"),
                        "{text}"
                    );
                } else {
                    assert!(provider.join("verification.json").is_file());
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn owner_verification_obstructed_output_preserves_ordinary_edit_scaling() {
    let check = &["check", "main.wi"][..];
    let effects = &["effects", "main", "--source", "main.wi", "--format", "json"][..];
    for count in [256, 512] {
        let project = Project::new();
        let pad: String = (0..count)
            .map(|i| format!("fn pad{i}()->i64{{\nlet x=1;\nreturn x;\n}}\n"))
            .collect();
        let write = |n| {
            fs::write(project.0.join("main.wi"),format!("{pad}@pure @verified fn id(x:i64)->i64 ensures result==x{{return x;}} fn unrelated()->i64{{return {n};}} fn main(){{println(unrelated());}}")).unwrap()
        };
        write(1);
        project.check("main.wi");
        let endpoint = project.endpoint();
        let dir = fs::read_dir(project.0.join("target/willow-verification"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        fs::rename(&dir, project.0.join("original")).unwrap();
        fs::write(&dir, "blocked").unwrap();
        write(2);
        for step in 0..6 {
            if step == 4 {
                fs::remove_file(&dir).unwrap();
            }
            let args = if (step % 2 == 0) == (count == 256) {
                check
            } else {
                effects
            };
            let out = assert_output_retry(project.command().args(args), usize::from(step < 4));
            assert_eq!(project.endpoint(), endpoint);
            let log = stderr(&out);
            for field in [
                "analysis_bodies=",
                "effect_inventory=",
                "declaration_records=",
            ] {
                let counts: Vec<_> = log
                    .split_whitespace()
                    .filter_map(|s| s.strip_prefix(field)?.parse::<usize>().ok())
                    .collect();
                assert!(
                    !counts.is_empty() && counts.iter().sum::<usize>() <= 16,
                    "{log}"
                );
            }
            assert_eq!(query_events(&out, "solver_input").len(), 1, "{log}");
            if step < 5 {
                assert_eq!(
                    query_events(&out, "candidate_attempts")[0]["typed_bodies"],
                    2,
                    "{log}"
                );
            } else {
                assert!(is_retained_noop(&out), "{log}");
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn owner_verification_source_abort_rebuilds_imported_contract_paths_before_publication() {
    let project = Project::new();
    fs::write(
        project.0.join("prov.wi"),
        "@pure pub fn id(x:i64)->i64{return x;}",
    )
    .unwrap();
    let reports = project.0.join("reports");
    let invoke = |args: &[&str]| {
        let mut cmd = project.command();
        cmd.env("WILLOW_VERIFICATION_DIR", &reports)
            .env("WILLOW_Z3", direct_solver())
            .args(args);
        cmd
    };
    let check = &["check", "main.wi"][..];
    let effects = &[
        "effects", "caller", "--source", "main.wi", "--format", "json",
    ][..];
    for (step, value) in ["1", "false", "false", "2", "2"].into_iter().enumerate() {
        fs::write(project.0.join("main.wi"),format!(
            "import prov; @pure @verified fn caller(x:i64)->i64 ensures result==x{{return prov::id(x);}} fn other()->i64{{return {value};}} fn main(){{println(other());}}"
        )).unwrap();
        match step {
            0 => {
                assert!(invoke(check).output().unwrap().status.success());
                continue;
            }
            1 => {
                fs::rename(&reports, project.0.join("original")).unwrap();
                fs::write(&reports, "blocked").unwrap();
            }
            4 => fs::remove_file(&reports).unwrap(),
            _ => (),
        }
        for args in [check, effects] {
            let mut cmd = invoke(args);
            if step >= 3 {
                assert_output_retry(&mut cmd, if step == 3 { 2 } else { 0 });
                continue;
            }
            let out = cmd.output().unwrap();
            let cold = cmd.env("WILLOW_QUERY_CACHE", "0").output().unwrap();
            let messages = diagnostic_text(&out);
            assert_eq!(out.status.code(), Some(1));
            assert_eq!(out.status.code(), cold.status.code());
            assert_eq!(out.stdout, cold.stdout);
            assert_eq!(messages, diagnostic_text(&cold));
            assert!(
                messages.contains("E0201")
                    && messages.contains("E2610")
                    && !messages.contains("E2632"),
                "{messages}"
            );
            let log = stderr(&out);
            assert!(
                !log.contains("resident_producer")
                    && !log.contains("resident_fallback")
                    && !log.contains("compiler owner unavailable"),
                "{log}"
            );
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn owner_verification_rechecks_rejected_source_after_solver_open() {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    for owner in ["0", "1"] {
        for imported in [false, true] {
            let project = Project::new();
            let entry = project.0.join("main.wi");
            let path = if imported {
                fs::write(&entry, "import prov; fn main(){println(prov::id(1));}").unwrap();
                project.0.join("prov.wi")
            } else {
                entry
            };
            let suffix = if imported { "" } else { "fn main(){}" };
            let source = format!(
                "@pure @verified pub fn id(x:i64)->i64 ensures result==x{{return x;}}{suffix}"
            );
            fs::write(&path, source.replace("return x", "return 0")).unwrap();
            let replacement = project.0.join("replacement");
            fs::write(&replacement, source).unwrap();
            let solver = project.0.join("solver");
            fs::copy(direct_solver(), &solver).unwrap();
            let name = std::ffi::CString::new(solver.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: the successful call returns a new descriptor owned here.
            let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
            assert!(fd >= 0);
            // SAFETY: fd has been checked and has no other owner.
            let watch = unsafe { OwnedFd::from_raw_fd(fd) };
            // SAFETY: the path and descriptor are live through registration.
            assert!(
                unsafe { libc::inotify_add_watch(watch.as_raw_fd(), name.as_ptr(), libc::IN_OPEN) }
                    >= 0
            );
            let mut cmd = project.command();
            cmd.env("WILLOW_COMPILER_OWNER", owner)
                .env("WILLOW_Z3", solver)
                .args(["check", "main.wi"])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let child = cmd.spawn().unwrap();
            let mut event = libc::pollfd {
                fd: watch.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one initialized pollfd. Only the solver open orders the edit.
            assert_eq!(unsafe { libc::poll(&mut event, 1, 120_000) }, 1);
            assert_ne!(event.revents & libc::POLLIN, 0);
            fs::rename(replacement, path).unwrap();
            let out = child.wait_with_output().unwrap();
            let cold = cmd.env("WILLOW_QUERY_CACHE", "0").output().unwrap();
            assert!(
                out.status.success() && cold.status.success(),
                "{}",
                stderr(&out)
            );
            assert_eq!(out.stdout, cold.stdout);
            assert_eq!(diagnostic_text(&out), diagnostic_text(&cold));
        }
    }
}

fn assert_bounded_recheck(out: &Output) {
    let log = stderr(out);
    assert!(
        !log.contains("resident_producer")
            && !log.contains("resident_fallback")
            && !log.contains("compiler owner unavailable"),
        "{log}"
    );
    for field in [
        "analysis_bodies=",
        "effect_inventory=",
        "declaration_records=",
    ] {
        let counts: Vec<_> = log
            .split_whitespace()
            .filter_map(|s| s.strip_prefix(field)?.parse::<usize>().ok())
            .collect();
        assert!(
            !counts.is_empty() && counts.iter().sum::<usize>() <= 64,
            "{log}"
        );
    }
}

#[test]
fn owner_verification_initial_semantic_rejection_rechecks_pending_bodies() {
    let check = &["check", "main.wi"][..];
    let effects = &["effects", "id", "--source", "main.wi", "--format", "json"][..];
    for count in [256, 512] {
        let pad: String = (0..count)
            .map(|i| format!("fn pad{i}()->i64{{\nlet x=1;\nreturn x;\n}}\n"))
            .collect();
        for (source, invalid, fixed, error) in [
            (
                "@pure @verified fn id(x:i64)->i64 ensures result==x{return VALUE;}",
                "0",
                "x",
                "E2630",
            ),
            ("fn id()->i64{return VALUE;}", "false", "1", "E0201"),
            (
                "class G{pub static a:Mutex<i64> =Mutex::new(1);}fn id(){lock G::a as x{VALUE x;}}",
                "lock G::a as y{y;}",
                "",
                "E2605",
            ),
            (
                "fn id<T>(x:T)->i64{return VALUE;}fn used(){println(id(1));}",
                "false",
                "1",
                "E0201",
            ),
        ] {
            let project = Project::new();
            let mut endpoint = None;
            for (step, args) in [check, check, effects, check, effects, check, effects]
                .into_iter()
                .enumerate()
            {
                let failing = step < 4;
                let side = if step < 3 { 1 } else { 2 };
                let decl = source.replace("VALUE", if failing { invalid } else { fixed });
                fs::write(
                    project.0.join("main.wi"),
                    format!(
                        "{pad}{decl}fn side()->i64{{return {side};}} fn main(){{println(side());}}"
                    ),
                )
                .unwrap();
                let out = compare_revision(&project, args);
                assert_eq!(out.status.success(), !failing, "{}", stderr(&out));
                assert_eq!(
                    *endpoint.get_or_insert_with(|| project.endpoint()),
                    project.endpoint()
                );
                if failing {
                    assert!(diagnostic_text(&out).contains(error));
                    assert!(!project.0.join("cache/completed-check.json").exists());
                }
                if step != 0 {
                    assert_bounded_recheck(&out);
                    if step <= 4 {
                        assert!(!query_events(&out, "candidate_attempts").is_empty());
                    } else {
                        assert!(is_retained_noop(&out));
                    }
                }
            }
        }
    }
}

#[test]
fn owner_verification_recovery_observes_source_and_contract_phases() {
    let check = &["check", "main.wi"][..];
    let effects = &["effects", "main", "--source", "main.wi", "--format", "json"][..];
    for (source, invalid, fixed) in [
        ("import prov; fn other()->i64{return VALUE;}", "true", "1"),
        ("fn dormant<T>(x:T)->i64{return VALUE;}", "false", "1"),
        (
            "class G{pub static a:Mutex<i64> =Mutex::new(1);}fn bad(){lock G::a as x{VALUE x;}}fn also(){lock G::a as y{y;}}",
            "also();",
            "",
        ),
        ("@effects(no_io) fn caller(){VALUE}", "println(1);", ""),
        (
            "@pure @verified fn id(x:i64)->i64 ensures result==x{return x;}fn other()->i64{return VALUE;}",
            "true",
            "1",
        ),
    ] {
        let project = Project::new();
        fs::write(
            project.0.join("prov.wi"),
            "@pure pub fn id(x:i64)->i64{return x;}",
        )
        .unwrap();
        for (step, args) in [check, check, effects, check, effects, check]
            .into_iter()
            .enumerate()
        {
            let failing = step < 4;
            let decl = source.replace("VALUE", if failing { invalid } else { fixed });
            let n = usize::from(step >= 3);
            fs::write(
                project.0.join("main.wi"),
                format!("{decl}fn main(){{println({n});}}"),
            )
            .unwrap();
            let out = compare_revision(&project, args);
            assert_eq!(out.status.success(), !failing, "{}", stderr(&out));
            if step != 0 {
                assert_bounded_recheck(&out);
            }
            if failing && source.contains("@verified") {
                assert!(
                    query_events(&out, "solver_launch").is_empty(),
                    "{}",
                    stderr(&out)
                );
            }
            if step == 5 && source.starts_with("import") {
                assert!(diagnostic_text(&out).contains("W2003"));
            }
        }
    }
}

#[test]
fn owner_verification_source_contract_index_skips_ordinary_import_readers() {
    for count in [256, 512] {
        let pad: String = (0..count)
            .map(|i| format!("fn pad{i}()->i64{{\nlet x=1;\nreturn prov::id(x);\n}}\n"))
            .collect();
        for contract in ["", "@pure fn caller(x:i64)->i64{return prov::id(x);}"] {
            let project = Project::new();
            fs::write(
                project.0.join("prov.wi"),
                "@pure pub fn id(x:i64)->i64{return x;}",
            )
            .unwrap();
            for (step, value) in ["1", "false", "false", "2"].into_iter().enumerate() {
                fs::write(project.0.join("main.wi"),format!("import prov;{pad}{contract}fn side()->i64{{return {value};}}fn main(){{println(side());}}")).unwrap();
                let out = compare_revision(&project, &["check", "main.wi"]);
                assert_eq!(out.status.success(), value != "false", "{}", stderr(&out));
                if step > 0 {
                    assert_bounded_recheck(&out);
                }
                if value == "false" {
                    let work = query_events(&out, "source_contracts");
                    assert_eq!(work.len(), 1, "{}", stderr(&out));
                    assert_eq!(work[0]["bodies"], 0);
                    assert_eq!(work[0]["edges"], 0);
                    assert_eq!(
                        query_events(&out, "source_contract_output")[0]["diagnostics"],
                        usize::from(!contract.is_empty())
                    );
                    assert_eq!(
                        diagnostic_text(&out).contains("E2610"),
                        !contract.is_empty()
                    );
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn owner_verification_compilation_keeps_large_proofs_local() {
    let project = Project::new();
    let source = project.0.join("main.wi");
    let reports = project.0.join("reports");
    let terms = "+0".repeat(96);
    let write = |n: usize| {
        fs::write(&source,format!(
        "@pure fn helper(x:i64)->i64{{return x{terms};}} @pure @verified fn leaf(x:i64)->i64 ensures result==x{{return helper(x)+0*{n};}} fn main(){{println(leaf(1));}}"
    )).unwrap()
    };
    let invoke = |args: &[&str]| {
        let mut cmd = project.command();
        cmd.env("WILLOW_VERIFICATION_DIR", &reports).args(args);
        cmd
    };
    let check = &["check", "main.wi"][..];
    let effects = &["effects", "leaf", "--source", "main.wi", "--format", "json"][..];
    write(1);
    let seed = invoke(check).output().unwrap();
    assert!(seed.status.success(), "{}", stderr(&seed));
    for (step, producer) in ["build", "run"].into_iter().enumerate() {
        write(step + 2);
        fs::remove_dir_all(&reports).unwrap();
        let out = invoke(&[producer, "main.wi"]).output().unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        assert!(
            query_events(&out, "publication").is_empty(),
            "{}",
            stderr(&out)
        );
        let artifact = || {
            fs::read_dir(&reports)
                .unwrap()
                .map(|e| e.unwrap().path())
                .find(|p| {
                    p.join("verification.smt2")
                        .metadata()
                        .is_ok_and(|m| m.len() > 0)
                })
                .unwrap()
        };
        let dir = artifact();
        let files = ["verification.smt2", "verification.json"];
        let expected = files.map(|f| fs::read(dir.join(f)).unwrap());
        assert!(expected[0].len() > 64 * 1024, "{} bytes", expected[0].len());
        for args in if step == 0 {
            [check, effects]
        } else {
            [effects, check]
        } {
            fs::remove_dir_all(&dir).unwrap();
            let actual = invoke(args).output().unwrap();
            assert!(
                !query_events(&actual, "solver_input").is_empty(),
                "{}",
                stderr(&actual)
            );
            assert_eq!(artifact(), dir);
            assert_eq!(files.map(|f| fs::read(dir.join(f)).unwrap()), expected);
            let cold = invoke(args)
                .env("WILLOW_QUERY_CACHE", "0")
                .output()
                .unwrap();
            assert_eq!(actual.status.code(), cold.status.code());
            assert_eq!(diagnostic_text(&actual), diagnostic_text(&cold));
            assert_eq!(actual.stdout, cold.stdout);
        }
    }
}

#[test]
fn owner_verification_source_contract_output_survives_unrelated_rejection() {
    for count in [256, 512] {
        let project = Project::new();
        fs::write(
            project.0.join("prov.wi"),
            "@pure pub fn id(x:i64)->i64{return x;}",
        )
        .unwrap();
        let pad: String = (0..count)
            .map(|i| format!("@pure fn pad{i}(x:i64)->i64{{\nlet y=x;\nreturn prov::id(y);\n}}\n"))
            .collect();
        for (step, value) in ["1", "false", "false", "2"].into_iter().enumerate() {
            fs::write(project.0.join("main.wi"),format!("import prov;\nfn side()->i64{{return {value};}}\n{pad}fn main(){{println(side());}}")).unwrap();
            let out = compare_revision(&project, &["check", "main.wi"]);
            assert_eq!(out.status.success(), value != "false");
            if step > 0 {
                assert_bounded_recheck(&out);
            }
            if value == "false" {
                assert_eq!(diagnostic_text(&out).matches("E2610").count(), count);
                assert_eq!(
                    query_events(&out, "source_contract_output")[0]["diagnostics"],
                    count
                );
                let work = query_events(&out, "source_contracts");
                assert_eq!(work.len(), 1);
                assert_eq!(work[0]["bodies"], 0);
                assert_eq!(work[0]["edges"], 0);
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn owner_verification_final_retry_rejects_a_second_source_change() {
    use std::os::fd::FromRawFd;
    for args in [
        &["check", "main.wi"][..],
        &["effects", "id", "--source", "main.wi", "--format", "json"],
    ] {
        let project = Project::new();
        let path = project.0.join("main.wi");
        let valid = project.0.join("valid");
        let invalid = project.0.join("invalid");
        let source = "@pure @verified fn id(x:i64)->i64 ensures result==x{return x;}fn main(){}";
        fs::write(&path, source.replace("return x", "return 0")).unwrap();
        fs::write(&valid, source).unwrap();
        fs::write(&invalid, source.replace("return x", "return 2")).unwrap();
        let solver = project.0.join("solver");
        fs::copy(direct_solver(), &solver).unwrap();
        // SAFETY: a successful call returns a fresh descriptor.
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
        assert!(fd >= 0);
        // SAFETY: fd is valid and owned solely by this file.
        let mut events = unsafe { fs::File::from_raw_fd(fd) };
        let watch = |file: &std::path::Path| {
            let name = std::ffi::CString::new(file.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: fd and the terminated path are live throughout registration.
            let id = unsafe { libc::inotify_add_watch(fd, name.as_ptr(), libc::IN_OPEN) };
            assert!(id >= 0);
            id
        };
        let executable = watch(&solver);
        let replacement = watch(&valid);
        let mut cmd = project.command();
        cmd.env("WILLOW_COMPILER_OWNER", "0")
            .env("WILLOW_Z3", solver)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = cmd.spawn().unwrap();
        // The replacement's inode follows the rename. Reading it separates
        // the two attempts even if the first launch opens the image repeatedly.
        let mut wait_for = |id| loop {
            let mut event = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one initialized poll descriptor, timeout guards hangs.
            assert_eq!(unsafe { libc::poll(&mut event, 1, 120_000) }, 1);
            assert_ne!(event.revents & libc::POLLIN, 0);
            let mut bytes = [0; size_of::<libc::inotify_event>()];
            events.read_exact(&mut bytes).unwrap();
            if i32::from_ne_bytes(bytes[..4].try_into().unwrap()) == id {
                break;
            }
        };
        wait_for(executable);
        fs::rename(valid, &path).unwrap();
        wait_for(replacement);
        wait_for(executable);
        fs::rename(invalid, &path).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(!out.status.success(), "{out:?}");
        let message = "inputs changed during verification retry";
        if args[0] == "effects" {
            let response: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(response["status"], "error");
            assert_eq!(response["message"], message);
        } else {
            assert!(stderr(&out).contains(message), "{}", stderr(&out));
        }
        assert!(!diagnostic_text(&out).contains("E2630"));
        let stable = cmd.output().unwrap();
        assert!(
            !stable.status.success() && diagnostic_text(&stable).contains("E2630"),
            "{}",
            stderr(&stable)
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn owner_verification_repairs_corrupt_artifact_pairs() {
    for owner in ["0", "1"] {
        for args in [
            &["check", "main.wi"][..],
            &["effects", "id", "--source", "main.wi", "--format", "json"],
        ] {
            let project = Project::new();
            let reports = project.0.join("reports");
            fs::write(
                project.0.join("main.wi"),
                "@pure @verified fn id(x:i64)->i64 ensures result==x{return x;}fn main(){}",
            )
            .unwrap();
            let run = |args: &[&str]| {
                project
                    .command()
                    .env("WILLOW_COMPILER_OWNER", owner)
                    .env("WILLOW_Z3", direct_solver())
                    .env("WILLOW_VERIFICATION_DIR", &reports)
                    .args(args)
                    .output()
                    .unwrap()
            };
            // Effects attaches to an existing owner. Establish the revision first.
            let initial = run(&["check", "main.wi"]);
            assert!(initial.status.success(), "{}", stderr(&initial));
            let seed = run(args);
            assert!(seed.status.success(), "{}", stderr(&seed));
            let dir = fs::read_dir(&reports)
                .unwrap()
                .map(|e| e.unwrap().path())
                .find(|d| {
                    d.join("verification.smt2")
                        .metadata()
                        .is_ok_and(|m| m.len() > 0)
                })
                .unwrap();
            let files = ["verification.smt2", "verification.json"].map(|name| dir.join(name));
            let read = || files.each_ref().map(|f| fs::read(f).unwrap());
            let expected = read();
            for blocked in 0..2 {
                let other = &files[1 - blocked];
                for missing in [true, false] {
                    fs::remove_file(&files[blocked]).unwrap();
                    fs::create_dir(&files[blocked]).unwrap();
                    if missing {
                        fs::remove_file(other).unwrap();
                    } else {
                        fs::write(other, "original").unwrap();
                    }
                    for _ in 0..2 {
                        let out = run(args);
                        assert!(
                            !out.status.success() && diagnostic_text(&out).contains("E2632"),
                            "{}",
                            stderr(&out)
                        );
                        assert!(files[blocked].is_dir());
                        if missing {
                            assert!(!other.exists());
                        } else {
                            assert_eq!(fs::read(other).unwrap(), b"original");
                        }
                    }
                    fs::remove_dir(&files[blocked]).unwrap();
                    let recovered = run(args);
                    assert!(recovered.status.success(), "{}", stderr(&recovered));
                    assert_eq!(read(), expected);
                }
            }
            for i in 0..5 {
                if i < 2 {
                    let mut data = expected[i].clone();
                    data[0] ^= 1;
                    fs::write(&files[i], data).unwrap();
                } else if i < 4 {
                    fs::write(&files[i - 2], "INVALID").unwrap();
                } else {
                    // Preserve concatenated bytes while corrupting the split.
                    let data = expected.concat();
                    let split = expected[0].len() - 1;
                    fs::write(&files[0], &data[..split]).unwrap();
                    fs::write(&files[1], &data[split..]).unwrap();
                }
                for _ in 0..2 {
                    let out = run(args);
                    assert!(out.status.success(), "{}", stderr(&out));
                    assert_eq!(out.stdout, seed.stdout);
                    assert_eq!(diagnostic_text(&out), diagnostic_text(&seed));
                    assert_eq!(read(), expected);
                    if owner == "1" {
                        assert_bounded_recheck(&out);
                    }
                }
            }
        }
    }
}

#[test]
fn owner_verification_source_contracts_merge_only_changed_readers() {
    for count in [64, 256] {
        let project = Project::new();
        fs::write(
            project.0.join("prov.wi"),
            "@pure pub fn id(x:i64)->i64{return x;}",
        )
        .unwrap();
        let pad: String = (0..count)
            .map(|i| format!("@pure fn pad{i}(x:i64)->i64{{return prov::id(x);}}\n"))
            .collect();
        let calls = ["x", "prov::id(x)", "last(x)", "helper(x)", "x"];
        for (step, call) in calls.into_iter().enumerate() {
            for value in ["1", "false", "2"] {
                fs::write(project.0.join("main.wi"),format!(
                    "import prov;\n{pad}@pure fn last(x:i64)->i64{{return prov::id(x);}}\nfn helper(x:i64)->i64{{return prov::id(x);}}\n@pure fn first(x:i64)->i64{{return {call};}}\nfn bad()->i64{{return {value};}}\nfn main(){{}}"
                )).unwrap();
                let out = compare_revision(&project, &["check", "main.wi"]);
                assert_eq!(out.status.success(), value != "false");
                if step != 0 || value != "1" {
                    assert_bounded_recheck(&out);
                }
                if value == "false" {
                    assert_eq!(
                        diagnostic_text(&out).matches("E2610").count(),
                        count + 1 + usize::from(call != "x")
                    );
                    let work = query_events(&out, "source_contracts");
                    assert_eq!(work.len(), 1);
                    assert!(work[0]["bodies"].as_u64().unwrap() <= 2);
                    assert!(work[0]["edges"].as_u64().unwrap() <= 2);
                }
            }
        }
    }
}

#[test]
fn owner_verification_refreshes_shared_source_contracts_once() {
    let check = &["check", "main.wi"][..];
    let effects = &["effects", "main", "--source", "main.wi", "--format", "json"][..];
    for n in [256, 512] {
        let pad: String = (0..n)
            .map(|i| format!("@pure fn pad{i}(x:i64)->i64{{\nlet y=x;\nreturn helper(y);\n}}\n"))
            .collect();
        for (prefix, old, new) in [
            ("", "x", "1"),
            ("import prov;\n", "prov::id(x)", "prov::id(1)"),
        ] {
            let project = Project::new();
            if !prefix.is_empty() {
                fs::write(
                    project.0.join("prov.wi"),
                    "@pure pub fn id(x:i64)->i64{return x;}",
                )
                .unwrap();
            }
            for (i, args) in [check, check, check, check, effects, effects, check]
                .into_iter()
                .enumerate()
            {
                let helper = if i == 0 { old } else { new };
                let rejected = (2..6).contains(&i);
                let value = if rejected { "false" } else { "1" };
                fs::write(project.0.join("main.wi"),format!("{prefix}{pad}@pure fn helper(x:i64)->i64{{return {helper};}}fn bad()->i64{{return {value};}}fn main(){{println(bad());}}")).unwrap();
                let out = compare_revision(&project, args);
                assert_eq!(out.status.success(), !rejected);
                if i > 0 {
                    if i == 1 {
                        // Changing a pure definition invalidates its actual
                        // verification readers once on this successful edit.
                        let work = query_events(&out, "resident_dependents");
                        assert_eq!(work.len(), 1);
                        assert_eq!(work[0]["body_checks"], 1);
                        assert!(work[0]["functions"].as_u64().unwrap() <= n as u64 + 1);
                        assert!(!stderr(&out).contains("resident_producer"));
                    } else {
                        assert_bounded_recheck(&out);
                    }
                    for work in query_events(&out, "source_contracts") {
                        assert_eq!(work["bodies"], 0);
                        assert_eq!(work["edges"], 0);
                    }
                }
                if rejected {
                    assert_eq!(
                        query_events(&out, "source_contract_output")[0]["diagnostics"],
                        if prefix.is_empty() { 0 } else { n + 1 }
                    );
                }
            }
        }
    }
}

#[test]
fn owner_verification_initial_permanent_wait_retries_the_witness() {
    let check = &["check", "main.wi"][..];
    let effects = &["effects", "main", "--source", "main.wi", "--format", "json"][..];
    for n in [256, 512] {
        let pad: String = (0..n)
            .map(|i| format!("fn pad{i}()->i64{{\nlet x=1;\nreturn x;\n}}\n"))
            .collect();
        let project = Project::new();
        for (i, args) in [
            check, check, effects, effects, check, effects, effects, check, check,
        ]
        .into_iter()
        .enumerate()
        {
            let value = if i < 4 { 1 } else { 22 };
            let blocked = i < 6 || i == 7;
            let close = if blocked { "" } else { "ch.close();" };
            fs::write(project.0.join("main.wi"),format!("{pad}fn side()->i64{{return {value};}}fn main(){{let ch=Channel<i64>::new();{close} ch.recv();}}")).unwrap();
            let out = compare_revision(&project, args);
            assert_eq!(out.status.success(), !blocked);
            if args == check {
                assert_eq!(
                    diagnostic_text(&out).matches("E2607").count(),
                    usize::from(blocked)
                );
            }
            if i == 0 {
                continue;
            }
            assert_bounded_recheck(&out);
            let log = stderr(&out);
            let bytes: Vec<_> = log
                .split_whitespace()
                .filter_map(|s| s.strip_prefix("artifact_read=")?.parse::<usize>().ok())
                .collect();
            assert!(
                !bytes.is_empty() && bytes.iter().sum::<usize>() < 65536,
                "{log}"
            );
            if i <= 7 {
                let work = query_events(&out, "retained_waits");
                assert!(
                    !work.is_empty()
                        && work.iter().all(|v| ["syntax", "operations", "graph_steps"]
                            .iter()
                            .all(|k| v[k].as_u64().unwrap() <= 64)),
                    "{log}"
                );
            }
        }
    }
}

#[test]
fn owner_verification_generic_rejection_restores_source_contracts() {
    let check = &["check", "main.wi"][..];
    let effects = &["effects", "main", "--source", "main.wi", "--format", "json"][..];
    let project = Project::new();
    fs::write(
        project.0.join("prov.wi"),
        "@pure pub fn id(x:i64)->i64{return x;}",
    )
    .unwrap();
    for (i, args) in [
        check, check, effects, check, effects, check, effects, check, check, effects,
    ]
    .into_iter()
    .enumerate()
    {
        let bad = matches!(i,0..=2 | 5..=7);
        let value = if bad { "false" } else { "1" };
        let side = if i < 4 { "1" } else { "1222" };
        fs::write(project.0.join("main.wi"),format!("import prov;fn side()->i64{{return {side};}}@pure fn f()->i64{{return prov::id(1);}}fn bad<T>(x:T)->i64{{return {value};}}fn main(){{bad(1);}}")).unwrap();
        let out = compare_revision(&project, args);
        assert_eq!(out.status.success(), !bad);
        if args == check {
            for code in ["E0201", "E2610"] {
                assert_eq!(
                    diagnostic_text(&out).matches(code).count(),
                    usize::from(bad)
                );
            }
        }
        if i > 0 {
            assert_bounded_recheck(&out);
        }
    }
}

#[test]
fn owner_verification_source_contract_overlay_rebases_and_rolls_back() {
    let project = Project::new();
    fs::write(
        project.0.join("prov.wi"),
        "@pure pub fn id(x:i64)->i64{return x;}",
    )
    .unwrap();
    for (i, (side, body, diagnostics)) in [
        ("1", "x", 0),
        ("1", "prov::id(x)", 0),
        ("false", "prov::id(x)", 2),
        ("false", "x", 0),
        ("false", "prov::id(x)", 2),
        ("1222", "  prov::id(1)", 0),
        ("false", "  prov::id(1)", 2),
        ("1222", "x", 0),
        ("false", "x", 0),
    ]
    .into_iter()
    .enumerate()
    {
        fs::write(project.0.join("main.wi"), format!("import prov;fn side()->i64{{return {side};}}@pure fn f()->i64{{return helper(1);}}@pure fn helper(x:i64)->i64{{return {body};}}fn main(){{}}")).unwrap();
        let out = compare_revision(&project, &["check", "main.wi"]);
        assert_eq!(out.status.success(), side != "false");
        assert_eq!(diagnostic_text(&out).matches("E2610").count(), diagnostics);
        if i > 0 {
            assert_bounded_recheck(&out);
        }
        if matches!(i, 2 | 4 | 6 | 8) {
            assert_eq!(query_events(&out, "source_contracts")[0]["bodies"], 0);
        }
    }
}

#[test]
fn owner_verification_initial_task_and_reference_failures_retry_only_their_owners() {
    let check = &["check", "main.wi"][..];
    let effects = &["effects", "main", "--source", "main.wi", "--format", "json"][..];
    for count in [256, 512] {
        let pad: String = (0..count)
            .map(|i| format!("fn pad{i}()->i64{{\nlet y=1;\nreturn y;\n}}\n"))
            .collect();
        for (head, source, bad, good, code) in [
            (
                "import std::collections::Array;\n",
                "fn take(x:Array<i64>){peer(x);}fn peer(x:Array<i64>)->Array<i64>{return BODY;}fn main(){let a=[1];let t=spawn take(a);t.join();}",
                "x",
                "[2]",
                "E2408",
            ),
            (
                "import std::collections::Array;\n",
                "fn take(x:Array<i64>)->Array<i64>{return BODY;}fn main(){let a=[1];let t=spawn take(a);t.join();}",
                "x",
                "[2]",
                "E2408",
            ),
            (
                "",
                "fn read(x:&i64)->i64{yield();return x;}fn main(){let x=1;let t=spawn read(&x);BODY}",
                "",
                "t.join();",
                "E1708",
            ),
        ] {
            let project = Project::new();
            for (i, args) in [
                check, check, effects, effects, check, effects, check, check, effects,
            ]
            .into_iter()
            .enumerate()
            {
                let broken = i < 5 || i == 7;
                let side = if i < 3 { 1 } else { 1222 };
                let body = source.replace("BODY", if broken { bad } else { good });
                fs::write(
                    project.0.join("main.wi"),
                    format!("{head}{pad}fn side()->i64{{return {side};}}{body}"),
                )
                .unwrap();
                let out = compare_revision(&project, args);
                assert_eq!(
                    out.status.success(),
                    !broken,
                    "{code} step {i}: {}",
                    stderr(&out)
                );
                if args == check {
                    assert_eq!(
                        diagnostic_text(&out).matches(code).count(),
                        usize::from(broken)
                    );
                }
                if i > 0 {
                    assert_bounded_recheck(&out);
                }
            }
        }
    }
}

#[test]
fn owner_verification_generic_source_phase_checks_template_and_reader() {
    let check = &["check", "main.wi"][..];
    let effects = &["effects", "main", "--source", "main.wi", "--format", "json"][..];
    for (source, changes) in [
        (
            "fn helper(x:i64)->i64{return BODY;}@pure fn f<T>(x:T)->i64{return helper(1);}fn main(){}",
            &[("x", 0, 0), ("prov::id(x)", 0, 1), ("x", 0, 0)][..],
        ),
        (
            "fn helper(x:i64)->i64{return BODY;}@pure fn f<T>(x:T)->i64{return PEER;}fn main(){f(1);}",
            &[
                ("x", 0, 0),
                ("prov::id(x)", 0, 1),
                ("x", 0, 0),
                ("prov::id(x)", 0, 1),
                ("x", 0, 0),
            ],
        ),
        (
            "fn helper(x:i64)->i64{return x;}@pure fn f<T>(x:T)->i64{return BODY;}fn main(){f(1);}",
            &[
                ("1", 0, 0),
                ("helper(1)", 0, 0),
                ("prov::id(1)", 0, 1),
                ("prov::id(false)", 1, 1),
                ("1", 0, 0),
            ][..],
        ),
        (
            "@pure fn f<T>(x:T)->i64{return BODY;}fn main(){f(1);}",
            &[
                ("prov::id(1)", 0, 1),
                ("prov::id(1)", 0, 1),
                ("1", 0, 0),
                ("prov::id(false)", 1, 1),
                ("1", 0, 0),
            ],
        ),
        (
            "@pure fn f()->i64{return bad(1);}fn bad<T>(x:T)->i64{BODY}fn main(){f();}",
            &[
                ("return 1;", 0, 0),
                ("println(1);return false;", 1, 0),
                ("return false;", 1, 0),
                ("let a=[1];return false;", 1, 1),
                ("return false;", 1, 0),
                ("return 1;", 0, 0),
                ("println(1);return 1;", 0, 1),
                ("return 1;", 0, 0),
            ],
        ),
        (
            "@pure fn f()->i64{return bad(1);}fn bad<T>(x:T)->i64{BODY}fn main(){f();}",
            &[
                ("let a=[1];return false;", 1, 1),
                ("return false;", 1, 0),
                ("return 1;", 0, 0),
                ("println(1);return false;", 1, 0),
                ("return 1;", 0, 0),
            ],
        ),
    ] {
        let project = Project::new();
        fs::write(
            project.0.join("prov.wi"),
            "@pure pub fn id(x:i64)->i64{return x;}",
        )
        .unwrap();
        for (i, &(body, types, contracts)) in changes.iter().enumerate() {
            let side = if i < 2 { 1 } else { 1222 };
            fs::write(
                project.0.join("main.wi"),
                format!(
                    "import prov;fn side()->i64{{return {side};}}{}",
                    source
                        .replace("BODY", body)
                        .replace("PEER", if i == 0 { "1" } else { "helper(1)" })
                ),
            )
            .unwrap();
            for args in [check, effects, check] {
                let out = compare_revision(&project, args);
                assert_eq!(out.status.success(), types + contracts == 0);
                if args == check {
                    let text = diagnostic_text(&out);
                    assert_eq!(text.matches("E0201").count(), types, "{text}");
                    assert_eq!(text.matches("E2610").count(), contracts, "{text}");
                }
                if i > 0 || args == effects {
                    assert_bounded_recheck(&out);
                }
            }
        }
    }
}

#[test]
fn owner_bound_proofs_refresh_after_bound_and_conformance_edits() {
    let project = Project::new();
    for (bound, implementation, accepted) in [
        ("Show", "Show", true),
        ("Other", "Show", false),
        ("Other", "Other", true),
        ("Show", "Other", false),
        ("Show", "Show", true),
    ] {
        fs::write(
            project.0.join("main.wi"),
            format!(
                "interface Show {{ fn show(self) -> String; }}
                 interface Other {{ fn show(self) -> String; }}
                 class Item implements {implementation} {{
                     pub fn show(self) -> String {{ return \"item\"; }}
                 }}
                 fn render<T: {bound}>(x: T) -> String {{ return x.show(); }}
                 fn main() {{ println(render(new Item())); }}"
            ),
        )
        .unwrap();
        // Both a changed revision and its warm replay must match a cold check.
        for _ in 0..2 {
            let out = compare_revision(&project, &["check", "main.wi"]);
            assert_eq!(out.status.success(), accepted, "{}", diagnostic_text(&out));
            if !accepted {
                let text = diagnostic_text(&out);
                assert!(text.contains("E0201"), "{text}");
                assert!(text.contains(bound), "{text}");
            }
        }
    }
}

#[test]
fn owner_verification_disconnects_and_reactivates_source_contract_paths() {
    for (count, cycle) in [(256, false), (512, false), (64, true), (256, true)] {
        let project = Project::new();
        fs::write(
            project.0.join("prov.wi"),
            "@pure pub fn id(x:i64)->i64{return x;}@pure pub fn alt(x:i64)->i64{return x;}",
        )
        .unwrap();
        let mut chain = String::new();
        for i in 0..count {
            let next = if i == 0 {
                "leaf".to_owned()
            } else {
                format!("t{}", i - 1)
            };
            let branch = if cycle && i == 0 {
                "if x==0{return t1(x);}"
            } else {
                ""
            };
            chain += &format!("fn t{i}(x:i64)->i64{{\nlet y=x;{branch}\nreturn {next}(y);\n}}\n");
        }
        let call = format!("t{}(x)", count - 1);
        for (step, name) in ["id", "id", "alt", "id", "alt", "alt", "id", "id", "id"]
            .into_iter()
            .enumerate()
        {
            let root = if step == 0 || step >= 5 { &call } else { "0" };
            let invalid = step == 7;
            let side = if invalid { "false" } else { "1" };
            fs::write(project.0.join("main.wi"),format!("import prov;\nfn leaf(x:i64)->i64{{return prov::{name}(x);}}\n{chain}@pure fn root(x:i64)->i64{{return {root};}}fn side()->i64{{return {side};}}fn main(){{}}")).unwrap();
            let out = compare_revision(&project, &["check", "main.wi"]);
            assert_eq!(out.status.success(), !invalid, "{}", stderr(&out));
            if (2..=4).contains(&step) {
                assert_bounded_recheck(&out);
                for event in query_events(&out, "source_contracts") {
                    assert_eq!(event["edges"], 0);
                    assert_eq!(event["bodies"], 0);
                }
                assert!(query_events(&out, "source_contract_index").is_empty());
            }
            if step == 6 {
                assert_eq!(
                    query_events(&out, "source_contracts")[0]["bodies"],
                    count + 2
                );
            }
            if invalid {
                assert_eq!(diagnostic_text(&out).matches("E2610").count(), 1);
            }
        }
    }
}

#[test]
fn owner_verification_abstract_contracts_share_source_bindings_and_phase() {
    let check = &["check", "main.wi"][..];
    let effects = &["effects", "main", "--source", "main.wi", "--format", "json"][..];
    for (source, good, changed, failures) in [
        (
            "import prov;fn helper(x:i64)->i64{return BODY;}class Box<T>{@pure pub fn f(self)->i64{return helper(1);}}fn main(){}",
            "x",
            "prov::id(x)",
            1,
        ),
        (
            "import prov;fn helper(x:i64)->i64{return BODY;}class Box<T>{@pure pub fn f(self)->i64{return helper(1);}}fn main(){new Box<i64>().f();}",
            "x",
            "prov::id(x)",
            1,
        ),
        (
            "import prov;fn helper(x:i64)->i64{return BODY;}interface I<T>{@pure fn f(self)->i64{return helper(1);}}fn main(){}",
            "x",
            "prov::id(x)",
            1,
        ),
        (
            "fn id<T>(x:T)->i64{BODY return 1;}@pure fn f<T>(x:T)->i64{return id(1);}fn main(){}",
            "",
            "println(1);",
            1,
        ),
        (
            "fn h(x:i64)->i64{return id(x);}fn id<T>(x:T)->T{return x;}@pure fn f<T>(x:T)->i64{let y=BODY;return h(1);}fn main(){f(1);}",
            "1",
            "2",
            0,
        ),
        (
            "import prov;class Box<T>{@pure pub fn f(self)->i64{return BODY;}pub fn g(self)->i64{return 1;}}fn main(){new Box<i64>().f();}",
            "1",
            "self.g()",
            1,
        ),
    ] {
        let project = Project::new();
        fs::write(
            project.0.join("prov.wi"),
            "@pure pub fn id(x:i64)->i64{return x;}",
        )
        .unwrap();
        for (step, body) in [good, changed, good, changed, good].into_iter().enumerate() {
            fs::write(project.0.join("main.wi"), source.replace("BODY", body)).unwrap();
            let commands = if step < 3 {
                [check, effects, check]
            } else {
                [effects, check, effects]
            };
            for (request, args) in commands.into_iter().enumerate() {
                let out = compare_revision(&project, args);
                let expected = if body == good { 0 } else { failures };
                assert_eq!(
                    out.status.success(),
                    expected == 0,
                    "{source} {}",
                    stderr(&out)
                );
                if args == check {
                    assert_eq!(diagnostic_text(&out).matches("E2610").count(), expected);
                }
                if step + request > 0 {
                    assert_bounded_recheck(&out);
                }
            }
        }
    }
}

#[test]
fn owner_verification_abstract_stable_edits_stop_at_direct_summaries() {
    for count in [256, 512] {
        let project = Project::new();
        let mut chain = String::new();
        for i in 0..count {
            let next = if i == 0 {
                "y".to_owned()
            } else {
                format!("t{}(y)", i - 1)
            };
            chain += &format!("fn t{i}(x:i64)->i64{{\nlet y=x;\nreturn {next};\n}}\n");
        }
        for (step, value) in [1, 2, 3, 1].into_iter().enumerate() {
            fs::write(
                project.0.join("main.wi"),
                format!(
                    "{chain}@pure fn f<T>(x:T)->i64{{let y={value};return t{}(1);}}fn main(){{}}",
                    count - 1
                ),
            )
            .unwrap();
            let args = if step == 2 {
                &["effects", "main", "--source", "main.wi", "--format", "json"][..]
            } else {
                &["check", "main.wi"][..]
            };
            let out = compare_revision(&project, args);
            assert!(out.status.success(), "{}", stderr(&out));
            if step > 0 {
                assert_bounded_recheck(&out);
                let work = query_events(&out, "template_dependencies");
                assert_eq!(work.len(), 1, "{}", stderr(&out));
                assert_eq!(work[0]["bodies"], 1);
                assert_eq!(work[0]["edges"], 1);
            }
        }
    }
}

#[test]
fn owner_verification_abstract_cutoff_and_reconnection() {
    for count in [64, 256] {
        let project = Project::new();
        let mut chain = String::from("fn t0(x:i64)->i64{return leaf(x)+1;}");
        for i in 1..count {
            chain += &format!("fn t{i}(x:i64)->i64{{return t{}(x);}}", i - 1);
        }
        let call = format!("t{}(1)", count - 1);
        for (step, (leaf, connected, valid)) in [
            ("return x;", true, true),
            ("return x+1;", true, true),
            ("return x;", true, true),
            ("return x;", false, true),
            ("println(x);return x;", false, true),
            ("println(x);return x;", true, false),
            ("println(x);return x;", true, false),
            ("return x;", true, true),
            ("println(x);return x;", true, false),
            ("return x;", true, true),
        ]
        .into_iter()
        .enumerate()
        {
            let root = if connected { &call } else { "0" };
            fs::write(project.0.join("main.wi"),format!("fn leaf(x:i64)->i64{{{leaf}}}{chain}@pure fn f<T>(x:T)->i64{{return {root};}}fn main(){{}}")).unwrap();
            let args = if matches!(step, 2 | 6 | 7) {
                &["effects", "main", "--source", "main.wi", "--format", "json"][..]
            } else {
                &["check", "main.wi"][..]
            };
            let out = compare_revision(&project, args);
            assert_eq!(out.status.success(), valid, "{step} {}", stderr(&out));
            if step > 0 {
                let log = stderr(&out);
                assert!(
                    !log.contains("resident_producer")
                        && !log.contains("resident_fallback")
                        && !log.contains("compiler owner unavailable"),
                    "{log}"
                );
            }
            if matches!(step, 1 | 2 | 4) {
                let work = query_events(&out, "template_dependencies");
                assert_eq!(work.len(), 1);
                assert!(work[0]["bodies"].as_u64().unwrap() <= 2, "{work:?}");
                assert!(work[0]["edges"].as_u64().unwrap() <= 3, "{work:?}");
            }
        }
    }
}

fn contract_helper_chain(count: usize, leaf: &str) -> String {
    let mut chain = String::new();
    let mut next = leaf.to_owned();
    for i in 0..count {
        chain += &format!("fn t{i}()->i64{{\nlet y={next};\nreturn y;\n}}\n");
        next = format!("t{i}()");
    }
    chain
}

#[test]
fn owner_verification_abstract_rejection_selects_only_the_failed_effect() {
    for count in [256, 512] {
        let project = Project::new();
        let chain = contract_helper_chain(count, "1+1");
        let top = count - 1;
        for (step, body) in [
            "",
            "println(1);",
            "println(1);",
            "println(1);",
            "let n=1;",
            "println(2);",
            "println(2);",
            "",
        ]
        .into_iter()
        .enumerate()
        {
            fs::write(project.0.join("main.wi"),format!(
                "{chain}@effects(no_io) fn f<T>(x:T)->i64{{{body}return t{top}();}}fn main(){{}}"
            )).unwrap();
            let args = if matches!(step, 3 | 5 | 7) {
                &["effects", "main", "--source", "main.wi", "--format", "json"][..]
            } else {
                &["check", "main.wi"][..]
            };
            let out = compare_revision(&project, args);
            let rejected = body.starts_with("println");
            assert_eq!(out.status.success(), !rejected, "{}", stderr(&out));
            if args[0] == "check" {
                assert_eq!(
                    diagnostic_text(&out).matches("E2610").count(),
                    usize::from(rejected)
                );
            }
            if step > 0 {
                assert_bounded_recheck(&out);
                let work = query_events(&out, "template_dependencies");
                assert_eq!(work.len(), 1);
                assert_eq!(work[0]["bodies"], 1);
                assert!(work[0]["edges"].as_u64().unwrap() <= 4, "{work:?}");
            }
        }
    }
}

#[test]
fn owner_verification_source_contract_reuses_chain_across_shift_and_abort() {
    for (count, leaf, contract) in [
        (256, "1", "@pure"),
        (512, "1", "@pure"),
        (64, "prov::id(1)", "@pure"),
        (256, "prov::id(1)", "@pure"),
        (64, "prov::id(1)", "@effects(no_io)"),
        (256, "prov::id(1)", "@effects(no_io)"),
    ] {
        let project = Project::new();
        fs::write(
            project.0.join("prov.wi"),
            "@pure pub fn id(x:i64)->i64{return x;}",
        )
        .unwrap();
        let chain = contract_helper_chain(count, leaf);
        let top = count - 1;
        // Exercise both a direct import and a diagnostic path through helpers.
        let expr = if leaf == "1" {
            format!("prov::id(t{top}())")
        } else {
            format!("t{top}()")
        };
        for (step, (value, side)) in [
            ("1", "1"),
            ("100", "1"),
            ("100", "false"),
            ("10000", "false"),
            ("10000", "1"),
            ("10000", "1"),
            ("1", "1"),
            ("1", "false"),
            ("100", "1"),
        ]
        .into_iter()
        .enumerate()
        {
            fs::write(project.0.join("main.wi"),format!(
                "import prov;{chain}{contract} fn f()->i64{{let y={value};return {expr};}}fn side()->i64{{return {side};}}fn main(){{}}"
            )).unwrap();
            let args = if matches!(step, 3 | 5 | 6 | 8) {
                &["effects", "main", "--source", "main.wi", "--format", "json"][..]
            } else {
                &["check", "main.wi"][..]
            };
            let out = compare_revision(&project, args);
            let rejected = side == "false";
            assert_eq!(out.status.success(), !rejected, "{}", stderr(&out));
            if args[0] == "check" {
                assert_eq!(
                    diagnostic_text(&out).matches("E2610").count(),
                    usize::from(rejected)
                );
            }
            if step > 0 {
                assert_bounded_recheck(&out);
                let work = query_events(&out, "source_contracts");
                if matches!(step, 1 | 3 | 4 | 6 | 8) {
                    assert_eq!(work.len(), 1);
                    let positions = query_events(&out, "source_contract_positions");
                    assert_eq!(positions.len(), 1);
                    assert_eq!(positions[0]["labels"], usize::from(contract == "@pure"));
                }
                for event in work {
                    assert_eq!(event["bodies"], 0, "{event}");
                    assert_eq!(event["edges"], 0, "{event}");
                }
            }
        }
    }
}

#[test]
fn owner_verification_source_contract_expression_reuses_imported_cause() {
    for n in [256, 512] {
        let project = Project::new();
        fs::write(
            project.0.join("prov.wi"),
            "@pure pub fn id(x:i64)->i64{return x;}",
        )
        .unwrap();
        let chain = contract_helper_chain(n, "prov::id(1)");
        let top = n - 1;
        for (step, (expr, side)) in [
            ("1", "1"),
            ("1+2", "1"),
            ("1+2", "false"),
            ("1+2", "false"),
            ("1", "false"),
            ("1+2", "1"),
            ("1", "1"),
            ("1+2", "false"),
            ("1+2", "1"),
        ]
        .into_iter()
        .enumerate()
        {
            fs::write(project.0.join("main.wi"),format!(
                "import prov;{chain}@pure fn f()->i64{{let y={expr};return t{top}();}}fn side()->i64{{return {side};}}fn main(){{}}"
            )).unwrap();
            let args = if matches!(step, 3 | 5 | 6 | 7) {
                &["effects", "main", "--source", "main.wi", "--format", "json"][..]
            } else {
                &["check", "main.wi"][..]
            };
            let out = compare_revision(&project, args);
            assert_eq!(out.status.success(), side == "1", "{}", stderr(&out));
            if step == 2 {
                let text = diagnostic_text(&out);
                assert_eq!(text.matches("E2610").count(), 1);
                assert!(text.contains("purity cause: f -> t") && text.contains(" -> t0"));
            }
            if step == 0 {
                continue;
            }
            assert_bounded_recheck(&out);
            let work = query_events(&out, "source_contracts");
            if matches!(step, 1 | 4 | 6 | 7 | 8) {
                assert_eq!(work.len(), 1);
                assert_eq!(
                    query_events(&out, "source_contract_positions")[0]["labels"],
                    1
                );
            }
            for event in work {
                assert!(event["bodies"].as_u64().unwrap() <= 1, "{event}");
                assert!(event["edges"].as_u64().unwrap() <= 1, "{event}");
            }
        }
    }
}

#[test]
fn owner_verification_source_contract_cutoff_at_masking_reader() {
    for n in [256, 512] {
        let callers: String = (0..n)
            .map(|i| format!("@pure fn p{i}()->i64{{\nlet y=mid();\nreturn y;\n}}\n"))
            .collect();
        // Both names give the same source bound. The concrete minimum
        // panic witness changes for h and stays at mid for z.
        for name in ["h", "z"] {
            let project = Project::new();
            fs::write(
                project.0.join("prov.wi"),
                "@pure pub fn id(x:i64)->i64{return x;}",
            )
            .unwrap();
            for (step, expr) in ["x", "x+1", "x", "x+1", "x"].into_iter().enumerate() {
                fs::write(project.0.join("main.wi"),format!(
                    "import prov;fn {name}(x:i64)->i64{{return {expr};}}fn mid()->i64{{return {name}(1)+1;}}{callers}fn main(){{prov::id(1);}}"
                )).unwrap();
                let args = if step >= 3 {
                    &[
                        "effects",
                        "p0",
                        "--explain",
                        "--source",
                        "main.wi",
                        "--format",
                        "json",
                    ][..]
                } else {
                    &["check", "main.wi"][..]
                };
                let out = compare_revision(&project, args);
                assert!(out.status.success(), "{}", stderr(&out));
                if step == 0 {
                    continue;
                }
                let log = stderr(&out);
                assert!(
                    !log.contains("resident_producer")
                        && !log.contains("resident_fallback")
                        && !log.contains("compiler owner unavailable"),
                    "{log}"
                );
                if name == "z" {
                    assert_bounded_recheck(&out);
                }
                let work = query_events(&out, "source_contracts");
                assert_eq!(work.len(), 1);
                assert_eq!(work[0]["bodies"], 2);
                assert_eq!(work[0]["edges"], 2);
            }
        }
    }
}

fn contract_revision(project: &Project, effects: bool, valid: bool) -> Output {
    let args = if effects {
        &["effects", "main", "--source", "main.wi", "--format", "json"][..]
    } else {
        &["check", "main.wi"][..]
    };
    let out = compare_revision(project, args);
    assert_eq!(out.status.success(), valid, "{}", stderr(&out));
    out
}

#[test]
fn owner_verification_retarget_preserves_independent_source_witness() {
    for n in [256, 512] {
        let project = Project::new();
        fs::write(
            project.0.join("prov.wi"),
            "@pure pub fn id(x:i64)->i64{return x;}",
        )
        .unwrap();
        let chain = contract_helper_chain(n, "prov::id(1)");
        for (step, (call, side)) in [
            ("g", "1"),
            ("longer", "1"),
            ("g", "false"),
            ("g", "false"),
            ("longer", "false"),
            ("g", "1"),
            ("longer", "1"),
            ("g", "1"),
        ]
        .into_iter()
        .enumerate()
        {
            fs::write(project.0.join("main.wi"), format!(
                "import prov;{chain}fn g()->i64{{return 1;}}fn longer()->i64{{return 2;}}@pure fn f()->i64{{let y={call}();return t{}();}}fn side()->i64{{return {side};}}fn main(){{}}",n-1
            )).unwrap();
            let out = contract_revision(&project, matches!(step, 3 | 5 | 6), side == "1");
            if step == 0 {
                continue;
            }
            assert_bounded_recheck(&out);
            if step == 2 {
                let text = diagnostic_text(&out);
                assert_eq!(text.matches("E2610").count(), 1);
                assert_eq!(text.matches("E0201").count(), 1);
                assert!(text.contains("purity cause: f -> t") && text.contains(" -> t0"));
            }
            let work = query_events(&out, "source_contracts");
            assert_eq!(work.len(), 1);
            assert!(work[0]["bodies"].as_u64().unwrap() <= 2, "{work:?}");
            assert!(work[0]["edges"].as_u64().unwrap() <= 2, "{work:?}");
            if step != 4 {
                assert_eq!(
                    query_events(&out, "source_contract_positions")[0]["labels"],
                    1
                );
            }
        }
    }
}

#[test]
fn owner_verification_detached_template_inputs_stop_before_unchanged_readers() {
    for n in [256, 512] {
        let project = Project::new();
        let readers: String = (0..n)
            .map(|i| format!("@pure fn p{i}<T>(x:T)->i64{{\nlet y=mid();\nreturn y;\n}}\n"))
            .collect();
        for (step, callee) in ["g", "k", "g", "k", "nested", "g", "nested"]
            .into_iter()
            .enumerate()
        {
            fs::write(project.0.join("main.wi"),format!(
                "fn g()->i64{{return 1;}}fn k()->i64{{return 2;}}fn leaf()->i64{{return 3;}}fn nested()->i64{{return leaf();}}fn mid()->i64{{return {callee}();}}{readers}fn main(){{}}"
            )).unwrap();
            let out = contract_revision(&project, step >= 3, true);
            if step == 0 {
                continue;
            }
            assert_bounded_recheck(&out);
            let work = query_events(&out, "template_dependencies");
            assert_eq!(work.len(), 1);
            assert!(work[0]["bodies"].as_u64().unwrap() <= 3, "{work:?}");
            assert!(work[0]["edges"].as_u64().unwrap() <= 5, "{work:?}");
            for event in query_events(&out, "abstract_order") {
                assert!(event["edges"].as_u64().unwrap() <= 6, "{event}");
                assert!(event["nodes"].as_u64().unwrap() <= 4, "{event}");
            }
        }
    }
}

#[test]
fn owner_verification_pruning_stops_at_shared_chain_and_cycle() {
    for (n, cycle) in [(256, false), (512, false), (64, true), (256, true)] {
        let project = Project::new();
        fs::write(
            project.0.join("prov.wi"),
            "@pure pub fn id(x:i64)->i64{return x;}",
        )
        .unwrap();
        let chain = contract_helper_chain(n, "1");
        let top = format!("t{}()", n - 1);
        let (bridge, first, second) = if cycle {
            (
                format!(
                    "fn a(x:i64)->i64{{if x==0{{return b(1);}}return {top};}}fn b(x:i64)->i64{{if x==0{{return a(1);}}return 1;}}"
                ),
                "a(1)",
                "b(1)",
            )
        } else {
            (String::new(), top.as_str(), top.as_str())
        };
        for (step, call) in [first, "0", first, "0", first].into_iter().enumerate() {
            fs::write(project.0.join("main.wi"),format!(
                "import prov;{chain}{bridge}@pure fn f()->i64{{return {call};}}@pure fn other()->i64{{return {second};}}fn main(){{prov::id(1);}}"
            )).unwrap();
            let out = contract_revision(&project, step >= 3, true);
            if step == 0 {
                continue;
            }
            assert_bounded_recheck(&out);
            let work = query_events(&out, "source_contract_index");
            let edges: u64 = work.iter().map(|e| e["edges"].as_u64().unwrap()).sum();
            assert!((1..=6).contains(&edges), "{work:?}");
        }
    }
}

#[cfg(target_os = "linux")]
fn create_fifo(path: &std::path::Path) {
    let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: the NUL-terminated path lives through mkfifo.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
}

#[cfg(target_os = "linux")]
#[test]
fn owner_publication_ignores_endpoint_without_fifo_writer() {
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt};
    let project = Project::new();
    fs::write(project.0.join("main.wi"), "fn main(){println(42);}").unwrap();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(project.directory())
        .unwrap();
    let path = project.directory().join("endpoint.json");
    create_fifo(&path);
    for producer in ["build", "run"] {
        let mut cmd = project.command();
        cmd.args([producer, "main.wi"]);
        let out = command_with_fifo(cmd, &path);
        assert!(out.status.success(), "{}", stderr(&out));
        if producer == "run" {
            assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), "42");
        }
        assert!(path.symlink_metadata().unwrap().file_type().is_fifo());
    }
    fs::remove_file(path).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn owner_solver_free_guard_rechecks_layout_and_manifest_during_read() {
    use std::io::Write;
    use std::os::unix::fs::symlink;
    for mode in [
        "cold",
        "warm",
        "edit",
        "disk",
        "effects",
        "effects-disk",
        "manifest",
    ] {
        let project = Project::new();
        let src = project.0.join("src");
        fs::create_dir(&src).unwrap();
        let manifest = project.0.join("project.toml");
        let config =
            "[project]\nname=\"project\"\nversion=\"0.1.0\"\n[willow]\nmanifest-version=1\n";
        fs::write(&manifest, config).unwrap();
        fs::write(src.join("main.wi"), "fn main(){}").unwrap();
        let file = src.join("sheet.wi");
        fs::write(&file, "fn leaf()->i64{return 1;}").unwrap();
        let invoke = |args: &[&str]| {
            let mut cmd = project.command();
            cmd.env(
                "WILLOW_COMPILER_OWNER",
                if mode.contains("disk") { "0" } else { "1" },
            )
            .args(args);
            cmd
        };
        let check = &["check", "."][..];
        if mode != "cold" {
            let out = invoke(check).output().unwrap();
            assert!(out.status.success(), "{}", stderr(&out));
        }
        let effects = mode.starts_with("effects");
        let args = if effects {
            &["effects", "main", "--project-dir", ".", "--format", "json"][..]
        } else {
            check
        };
        if mode == "edit" {
            fs::write(&file, "fn leaf()->i64{return 2;}").unwrap();
        }
        // Keep this read pending until discovery has become stale. Later
        // attempts see the identical source bytes through a regular file.
        let saved = project.0.join("original");
        fs::rename(&file, &saved).unwrap();
        let (mut writer, watch) = watched_fifo(&file);
        let child = invoke(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        wait_for_reader(watch);
        fs::rename(saved, &file).unwrap();
        let added = src.join(if effects { "other.wi" } else { "alias" });
        if mode == "manifest" {
            fs::write(&manifest, "[broken").unwrap();
        } else if effects {
            fs::write(&added, "broken syntax").unwrap();
        } else {
            symlink(".", &added).unwrap();
        }
        writer.write_all(&fs::read(&file).unwrap()).unwrap();
        drop(writer);
        let out = child.wait_with_output().unwrap();
        let cold = invoke(args)
            .env("WILLOW_QUERY_CACHE", "0")
            .output()
            .unwrap();
        assert!(!cold.status.success(), "{mode} {}", stderr(&cold));
        assert_eq!(
            out.status.code(),
            cold.status.code(),
            "{mode} {}",
            stderr(&out)
        );
        assert_eq!(out.stdout, cold.stdout, "{mode}");
        assert_eq!(diagnostic_text(&out), diagnostic_text(&cold), "{mode}");
        if mode == "cold" {
            assert!(!project.0.join("cache/completed-check.json").exists());
        }
        if mode == "manifest" {
            fs::write(manifest, config).unwrap();
        } else {
            fs::remove_file(added).unwrap();
        }
        let recovered = invoke(args).output().unwrap();
        assert!(recovered.status.success(), "{mode} {}", stderr(&recovered));
    }
}

#[cfg(target_os = "linux")]
fn watched_fifo(file: &std::path::Path) -> (fs::File, std::os::fd::OwnedFd) {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    create_fifo(file);
    let writer = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(file)
        .unwrap();
    let name = std::ffi::CString::new(file.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: a successful call returns a new descriptor owned here.
    let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
    assert!(fd >= 0);
    // SAFETY: valid descriptor with no other owner.
    let watch = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: both descriptor and path remain live throughout registration.
    assert!(
        unsafe { libc::inotify_add_watch(watch.as_raw_fd(), name.as_ptr(), libc::IN_OPEN) } >= 0
    );

    (writer, watch)
}

#[cfg(target_os = "linux")]
fn wait_for_reader(watch: std::os::fd::OwnedFd) {
    use std::os::fd::AsRawFd;
    let mut event = libc::pollfd {
        fd: watch.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one initialized pollfd, timeout is a hang guard.
    assert_eq!(unsafe { libc::poll(&mut event, 1, 120_000) }, 1);
    assert_ne!(event.revents & libc::POLLIN, 0);
}

#[cfg(target_os = "linux")]
fn command_with_fifo(mut cmd: Command, path: &std::path::Path) -> Output {
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let _ = tx.send(cmd.output());
    });
    let Ok(result) = rx.recv_timeout(std::time::Duration::from_secs(120)) else {
        // Release any stuck reader before the fixture shuts down.
        let _ = fs::OpenOptions::new().read(true).write(true).open(path);
        panic!("command hung with an orphaned FIFO at {path:?}");
    };
    worker.join().unwrap();
    result.unwrap()
}

#[cfg(target_os = "linux")]
#[test]
fn owner_solver_free_guard_detects_edits_during_final_dependency_read() {
    use std::io::Write;
    for disk in [false, true] {
        for change_entry in [true, false] {
            let project = Project::new();
            let src = project.0.join("src");
            fs::create_dir(&src).unwrap();
            fs::write(
                project.0.join("project.toml"),
                "[project]\nname=\"project\"\nversion=\"0.1.0\"\n[willow]\nmanifest-version=1\n",
            )
            .unwrap();
            let entry = src.join("main.wi");
            let other = src.join("early.wi");
            let sheet = src.join("sheet.wi");
            fs::write(&entry, "fn main(){}").unwrap();
            fs::write(&other, "fn more(){}").unwrap();
            fs::write(&sheet, "fn leaf(){}").unwrap();
            let invoke = || {
                let mut command = project.command();
                command
                    .env("WILLOW_COMPILER_OWNER", if disk { "0" } else { "1" })
                    .env("WILLOW_QUERY_CACHE", "1")
                    .args(["check", "."]);
                command
            };
            let initial = invoke().output().unwrap();
            assert!(initial.status.success(), "{}", stderr(&initial));
            let cached = invoke().output().unwrap();
            assert!(
                if disk {
                    stderr(&cached).contains("\"completed_check\":true")
                } else {
                    is_retained_noop(&cached)
                },
                "{}",
                stderr(&cached)
            );
            // Two independent opens. Arm the final guard's gate while the
            // inventory inspection still owns the first FIFO.
            let saved = project.0.join("original");
            fs::rename(&sheet, &saved).unwrap();
            let (mut first, watch) = watched_fifo(&sheet);
            let child = invoke()
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            wait_for_reader(watch);
            fs::remove_file(&sheet).unwrap();
            let (mut second, watch) = watched_fifo(&sheet);
            first.write_all(b"fn leaf(){}").unwrap();
            drop(first);
            wait_for_reader(watch);
            let changed = if change_entry { &entry } else { &other };
            let original = fs::read(changed).unwrap();
            fs::write(changed, "broken text").unwrap();
            fs::rename(saved, &sheet).unwrap();
            second.write_all(b"fn leaf(){}").unwrap();
            drop(second);
            let out = child.wait_with_output().unwrap();
            let reference = invoke().env("WILLOW_QUERY_CACHE", "0").output().unwrap();
            assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
            assert!(stderr(&out).contains("E0102"), "{}", stderr(&out));
            assert_eq!(out.status.code(), reference.status.code());
            assert_eq!(out.stdout, reference.stdout);
            assert_eq!(diagnostic_text(&out), diagnostic_text(&reference));
            let again = invoke().output().unwrap();
            assert_eq!(diagnostic_text(&again), diagnostic_text(&reference));
            fs::write(changed, original).unwrap();
            assert!(invoke().output().unwrap().status.success());
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn owner_publication_declines_obsolete_fifo_and_keeps_serving() {
    for producer in ["build", "run"] {
        let project = Project::new();
        let main = project.0.join("main.wi");
        let leaf = project.0.join("leaf.wi");
        fs::write(&leaf, "pub fn one()->i64{return 1;}").unwrap();
        fs::write(&main, "import leaf;fn main(){println(leaf::one());}").unwrap();
        project.check("main.wi");
        let endpoint = project.endpoint();
        fs::write(main, "fn main(){println(42);}").unwrap();
        fs::remove_file(&leaf).unwrap();
        create_fifo(&leaf);
        let mut cmd = project.command();
        cmd.args([producer, "main.wi"]);
        let out = command_with_fifo(cmd, &leaf);
        assert!(out.status.success(), "{}", stderr(&out));
        if producer == "run" {
            assert_eq!(out.stdout, b"42\n");
        }
        assert!(!stderr(&out).contains("\"accepted\":true"));
        // Leave the obsolete path in place through the next check, too.
        for warm in [false, true] {
            let mut cmd = project.command();
            cmd.args(["check", "main.wi"]);
            let out = command_with_fifo(cmd, &leaf);
            assert!(out.status.success(), "{}", stderr(&out));
            assert!(
                !stderr(&out).contains("checking locally"),
                "{}",
                stderr(&out)
            );
            if warm {
                assert!(is_retained_noop(&out), "{}", stderr(&out));
            }
            assert_eq!(project.endpoint(), endpoint);
        }
        willow_compiler::compiler_db::owner::stop(&project.directory()).unwrap();
    }
}

#[cfg(target_os = "linux")]
#[test]
fn owner_disabled_cache_fifos_are_misses_and_recover() {
    use std::os::unix::fs::FileTypeExt;
    for (name, command) in [
        ("completed-check.json", "check"),
        ("completed-check.json", "effects"),
        ("completed-effects.cache", "effects"),
        ("analysis.cache", "build"),
        ("completed-projection.cache", "check"),
        ("admission.json", "check"),
    ] {
        let project = Project::new();
        let automatic = name == "admission.json";
        let invoke = |verb| {
            let mut cmd = project.command();
            cmd.env("WILLOW_COMPILER_OWNER", "0");
            if !automatic {
                cmd.env("WILLOW_QUERY_CACHE", "1");
            }
            if verb == "effects" {
                cmd.args(["effects", "main", "--source", "main.wi", "--format", "json"]);
            } else {
                cmd.args([verb, "main.wi"]);
            }
            cmd
        };
        let init = invoke("check").output().unwrap();
        assert!(init.status.success(), "{}", stderr(&init));
        let cache = project.0.join("cache");
        let path = cache.join(name);
        if name == "completed-projection.cache" || automatic {
            fs::remove_file(cache.join("completed-check.json")).unwrap();
        }
        if path.exists() {
            fs::remove_file(&path).unwrap();
        }
        create_fifo(&path);
        let result = command_with_fifo(invoke(command), &path);
        assert!(result.status.success(), "{name} {}", stderr(&result));
        let cold = invoke(command)
            .env("WILLOW_QUERY_CACHE", "0")
            .output()
            .unwrap();
        assert_eq!(result.status.code(), cold.status.code());
        assert_eq!(result.stdout, cold.stdout, "{name}");
        if command != "build" {
            assert_eq!(diagnostic_text(&result), diagnostic_text(&cold), "{name}");
        }
        if path
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_fifo())
        {
            fs::remove_file(&path).unwrap();
        }
        let recovered = invoke(command).output().unwrap();
        assert!(recovered.status.success(), "{name} {}", stderr(&recovered));
        assert_eq!(recovered.stdout, cold.stdout);
        assert!(!project.directory().exists());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn owner_guard_skips_retired_transitive_fifo_and_recovers() {
    for owner in [true, false] {
        for effects in [false, true] {
            let project = Project::new();
            let mid = project.0.join("mid.wi");
            let leaf = project.0.join("leaf.wi");
            let original = "import leaf;pub fn value()->i64{return leaf::one();}";
            fs::write(
                project.0.join("main.wi"),
                "import mid;fn main(){println(mid::value());}",
            )
            .unwrap();
            fs::write(&mid, original).unwrap();
            fs::write(&leaf, "pub fn one()->i64{return 1;}").unwrap();
            let invoke = |query| {
                let mut cmd = project.command();
                cmd.env("WILLOW_QUERY_CACHE", "1")
                    .env("WILLOW_COMPILER_OWNER", if owner { "1" } else { "0" });
                if query {
                    cmd.args(["effects", "main", "--source", "main.wi", "--format", "json"]);
                } else {
                    cmd.args(["check", "main.wi"]);
                }
                cmd
            };
            assert!(invoke(false).output().unwrap().status.success());
            let endpoint = owner.then(|| project.endpoint());
            let warm = invoke(false).output().unwrap();
            assert!(
                if owner {
                    is_retained_noop(&warm)
                } else {
                    stderr(&warm).contains("\"completed_check\":true")
                },
                "{}",
                stderr(&warm)
            );
            fs::write(&mid, "pub fn value()->i64{return 2;}").unwrap();
            fs::remove_file(&leaf).unwrap();
            create_fifo(&leaf);
            for query in [effects, false, false, true] {
                let result = command_with_fifo(invoke(query), &leaf);
                let mut clean = invoke(query);
                clean.env("WILLOW_QUERY_CACHE", "0");
                let fresh = command_with_fifo(clean, &leaf);
                assert!(result.status.success(), "{}", stderr(&result));
                assert_eq!(result.status.code(), fresh.status.code());
                assert_eq!(result.stdout, fresh.stdout);
                assert_eq!(diagnostic_text(&result), diagnostic_text(&fresh));
                assert!(
                    !stderr(&result).contains("checking locally"),
                    "{}",
                    stderr(&result)
                );
                assert_eq!(owner.then(|| project.endpoint()), endpoint);
            }
            fs::remove_file(&leaf).unwrap();
            fs::write(&leaf, "pub fn one()->i64{return 3;}").unwrap();
            fs::write(mid, original).unwrap();
            assert!(invoke(false).output().unwrap().status.success());
            if owner {
                assert_eq!(Some(project.endpoint()), endpoint);
                willow_compiler::compiler_db::owner::stop(&project.directory()).unwrap();
            }
        }
    }
}

#[test]
fn owner_publication_declines_streaming_artifacts_without_affecting_compilation() {
    for producer in ["build", "run"] {
        let project = Project::new();
        let main = project.0.join("main.wi");
        let source = |n: &str| {
            format!(
                "fn leaf()->i64{{{}return {n};}}fn main(){{println(leaf());}}",
                (0..512)
                    .map(|i| format!("let local{i}={i};"))
                    .collect::<String>()
            )
        };
        fs::write(&main, source("1")).unwrap();
        project.check("main.wi");
        let endpoint = project.endpoint();
        let invoke = || {
            let mut cmd = project.command();
            cmd.args([producer, "main.wi"]);
            cmd
        };
        fs::write(&main, source("42")).unwrap();
        let out = invoke().output().unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        let log = stderr(&out);
        // The deterministic encoder test asserts the exact streaming refusal
        // with both small and oversized artifacts. Here the optional transport
        // may expire before encoding starts; either way it must decline exactly
        // once, preserve the owner revision, and not affect build/run results.
        assert_eq!(
            log.matches("willow-query-cache publication skipped:")
                .count(),
            1,
            "{log}"
        );
        assert!(!log.contains("\"publication\":"), "{log}");
        assert!(
            log.contains("artifact requires streaming decode")
                || log.contains("timed out")
                || log.contains("publication expired"),
            "{log}"
        );
        let cold = invoke()
            .env("WILLOW_COMPILER_OWNER", "0")
            .env("WILLOW_QUERY_CACHE", "0")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), cold.status.code());
        assert_eq!(out.stdout, cold.stdout);
        if producer == "run" {
            assert_eq!(out.stdout, b"42\n");
        }
        assert!(!is_retained_noop(&project.check("main.wi")));
        assert!(is_retained_noop(&project.check("main.wi")));
        assert_eq!(project.endpoint(), endpoint);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn owner_verification_each_invocation_observes_unknown_and_recovery() {
    use std::os::unix::fs::PermissionsExt;
    for owner in ["0", "1"] {
        let project = Project::new();
        let script = project.0.join("solver");
        // Keep the same executable and configured path. Only the next
        // invocation observes the changed response to actual obligations.
        fs::write(
            &script,
            r#"#!/bin/sh
if test ! -f unknown; then exec "$REAL_SOLVER" "$@"; fi
while IFS= read -r command; do
  case "$command" in
    "(get-info :version)") echo '(:version "4.15.4")' ;;
    "(check-sat)") echo unknown ;;
    '(echo "willow-end")') echo willow-end ;;
  esac
done
"#,
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let flag = project.0.join("unknown");
        let entry = project.0.join("main.wi");
        let source = "@pure @verified @effects(no_panic) fn id(x:i64)->i64 requires x>=0 && x<100 ensures result==x+1{return x+1;} fn main(){println(id(1));}";
        fs::write(&entry, source).unwrap();
        let mut endpoint = None;
        for step in 0..5 {
            match step {
                1 => fs::write(&flag, "").unwrap(),
                2 => fs::write(&entry, source.replace("id(1)", "id(2)")).unwrap(),
                3 => fs::remove_file(&flag).unwrap(),
                _ => (),
            }
            let unknown = matches!(step, 1 | 2);
            for args in [
                &["check", "main.wi"][..],
                &[
                    "effects",
                    "id",
                    "--source",
                    "main.wi",
                    "--format",
                    "json",
                    "--explain",
                ],
                &["build", "main.wi"],
                &["run", "main.wi"],
            ] {
                let mut cmd = project.command();
                cmd.env("WILLOW_COMPILER_OWNER", owner)
                    .env("WILLOW_QUERY_CACHE", "1")
                    .env("WILLOW_Z3", &script)
                    .env("REAL_SOLVER", direct_solver())
                    .args(args);
                let actual = cmd.output().unwrap();
                let cold = cmd
                    .env("WILLOW_QUERY_CACHE", "0")
                    .env("WILLOW_COMPILER_OWNER", "0")
                    .output()
                    .unwrap();
                let log = stderr(&actual);
                assert_eq!(actual.status.success(), !unknown, "{args:?} {log}");
                assert_eq!(actual.status.code(), cold.status.code());
                assert_eq!(actual.stdout, cold.stdout);
                // Codegen cache counters and the temporary run executable
                // path vary between processes. Preserve every diagnostic.
                let messages = |out: &Output| {
                    diagnostic_text(out)
                        .lines()
                        .filter(|line| {
                            !(line.starts_with("[codegen-cache] ")
                                || args[0] == "run" && line.starts_with("compiled [debug]: "))
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                assert_eq!(messages(&actual), messages(&cold));
                assert_eq!(diagnostic_text(&actual).contains("E2632"), unknown, "{log}");
                assert!(!query_events(&actual, "solver_input").is_empty(), "{log}");
                assert!(
                    !log.contains("compiler owner unavailable")
                        && !log.contains("solver_freshness"),
                    "{log}"
                );
                if owner == "1" {
                    assert_eq!(
                        *endpoint.get_or_insert_with(|| project.endpoint()),
                        project.endpoint()
                    );
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn owner_configuration_rejects_orphaned_files_and_recovers() {
    for manifest_project in [false, true] {
        let project = Project::new();
        let manifest = project.0.join("project.toml");
        let config =
            "[project]\nname=\"project\"\nversion=\"0.1.0\"\n[willow]\nmanifest-version=1\n";
        let (entry, selection) = if manifest_project {
            fs::create_dir(project.0.join("src")).unwrap();
            fs::rename(project.0.join("main.wi"), project.0.join("src/main.wi")).unwrap();
            fs::write(&manifest, config).unwrap();
            (".", "--project-dir")
        } else {
            ("main.wi", "--source")
        };
        project.check(entry);
        let endpoint = project.endpoint();
        for name in [
            "project.lock",
            "project.toml",
            "rust-review.toml",
            ".willow/rust/Cargo.lock",
        ] {
            let file = project.0.join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            let original = fs::read(&file).ok();
            if original.is_some() {
                fs::remove_file(&file).unwrap();
            }
            create_fifo(&file);
            for (owner, cache) in [("1", "1"), ("0", "1"), ("0", "0"), ("1", "0")] {
                for args in [
                    &["check", entry][..],
                    &["effects", "main", selection, entry, "--format", "json"][..],
                ] {
                    let mut command = project.command();
                    // Leave the enabled defaults identical to the warm client.
                    // Explicit overrides change the owner compatibility hash.
                    if owner == "0" {
                        command.env("WILLOW_COMPILER_OWNER", owner);
                    }
                    if cache == "0" {
                        command.env("WILLOW_QUERY_CACHE", cache);
                    }
                    command.args(args);
                    let output = command_with_fifo(command, &file);
                    assert!(
                        !output.status.success(),
                        "{name} {args:?} {owner} {cache} {}",
                        stderr(&output)
                    );
                }
            }
            fs::remove_file(&file).unwrap();
            if let Some(bytes) = original {
                fs::write(&file, bytes).unwrap();
            }
            project.check(entry);
            let effects = project
                .command()
                .args(["effects", "main", selection, entry, "--format", "json"])
                .output()
                .unwrap();
            assert!(effects.status.success(), "{}", stderr(&effects));
            assert_eq!(project.endpoint(), endpoint);
        }
    }
}

#[test]
fn owner_publication_reports_unavailable_discovery_once() {
    let project = Project::new();
    fs::write(project.0.join("main.wi"), "fn main(){println(1);}").unwrap();
    for producer in ["build", "run"] {
        let missing = project.0.join(format!("missing-{producer}"));
        let compile = |owner: &str| {
            project
                .command()
                .env("WILLOW_QUERY_CACHE_DIR", &missing)
                .env("WILLOW_QUERY_CACHE", "1")
                .env("WILLOW_COMPILER_OWNER", owner)
                .args([producer, "main.wi"])
                .output()
                .unwrap()
        };
        let enabled = compile("1");
        let disabled = compile("0");
        let log = stderr(&enabled);
        assert!(enabled.status.success(), "{log}");
        assert!(disabled.status.success(), "{}", stderr(&disabled));
        assert_eq!(enabled.stdout, disabled.stdout);
        assert_eq!(log.matches("publication skipped:").count(), 1, "{log}");
        assert!(!stderr(&disabled).contains("publication skipped:"));
        assert!(!log.contains("publication_prepare_bytes"), "{log}");
        assert!(!missing.join("owner").exists());
    }
}

#[test]
fn owner_publication_declines_large_and_simultaneous_changes_and_recovers() {
    let project = Project::new();
    let source = project.0.join("main.wi");
    let lock = project.0.join("project.lock");
    let original = "fn a()->i64{return 1;}fn b()->i64{return 2;}fn main(){println(a()+b());}";
    fs::write(&source, original).unwrap();
    project.check("main.wi");
    let endpoint = project.endpoint();
    for producer in ["build", "run"] {
        for (candidate, large_config) in [
            (original.to_owned(), false),
            (original.replace("1;", "3;").replace("2;", "4;"), false),
            (
                original.replace(
                    "return 1;",
                    &format!("// {}\nreturn 3;", "a".repeat(128 * 1024)),
                ),
                false,
            ),
            (original.replace("1;", "3;"), true),
        ] {
            fs::write(&source, candidate).unwrap();
            if large_config {
                fs::write(&lock, format!("#{}", "x".repeat(1024 * 1024))).unwrap();
            }
            let compile = |owner: &str| {
                project
                    .command()
                    .env("WILLOW_COMPILER_OWNER", owner)
                    .args([producer, "main.wi"])
                    .output()
                    .unwrap()
            };
            let warm = compile("1");
            let cold = compile("0");
            let log = stderr(&warm);
            assert!(
                warm.status.success() && cold.status.success(),
                "{log} {}",
                stderr(&cold)
            );
            assert_eq!(warm.stdout, cold.stdout);
            assert!(!log.contains("records_sent"), "{log}");
            assert_eq!(log.matches("publication skipped:").count(), 1, "{log}");
            if large_config {
                assert!(!log.contains("publication_prepare_bytes"), "{log}");
                fs::remove_file(&lock).unwrap();
            }
            fs::write(&source, original).unwrap();
            let check = project.check("main.wi");
            assert!(is_retained_noop(&check), "{}", stderr(&check));
            assert_eq!(project.endpoint(), endpoint);
        }
    }
    willow_compiler::compiler_db::owner::stop(&project.directory()).unwrap();
}

#[test]
fn owner_publication_fanout_serves_shutdown_at_the_exchange_boundary() {
    use std::io::{BufRead, BufReader};
    let project = Project::new();
    let source = project.0.join("main.wi");
    let mut text = String::from(
        "fn h(x:i64)->i64{return x;}fn mid()->i64{return h(1)+1;}fn main(){println(mid());}\n",
    );
    for i in 0..8000 {
        text.push_str(&format!("@pure fn read_{i}()->i64{{return mid();}}\n"));
    }
    fs::write(&source, &text).unwrap();
    project.check("main.wi");
    let endpoint = project.endpoint();
    fs::write(&source, text.replace("return x;", "return x+1;")).unwrap();
    let mut producer = project
        .command()
        .args(["build", "main.wi"])
        .stderr(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    // Synchronize with the publication outcome, before code generation
    // and linking can conceal an owner still draining its reader queue.
    let mut lines = BufReader::new(producer.stderr.take().unwrap()).lines();
    let mut recent = std::collections::VecDeque::new();
    let outcome = lines.by_ref().map(Result::unwrap).find(|line| {
        recent.push_back(line.clone());
        if recent.len() > 64 {
            recent.pop_front();
        }
        line.starts_with("willow-query-cache publication skipped:")
            || line.starts_with("willow-query-cache {\"publication\":")
    });
    assert!(
        outcome.is_some(),
        "no publication result: status {:?}, diagnostics {recent:?}",
        producer.try_wait()
    );
    assert_eq!(endpoint, project.endpoint());
    willow_compiler::compiler_db::owner::stop(&project.directory()).unwrap();
    let rest = lines.collect::<std::io::Result<Vec<_>>>().unwrap();
    assert!(producer.wait().unwrap().success(), "{rest:?}");
    project.check("main.wi");
    assert!(is_retained_noop(&project.check("main.wi")));
}

#[path = "compiler_owner/effect_judgments.rs"]
mod effect_judgments;

#[path = "compiler_owner/lock_arguments.rs"]
mod lock_arguments;
