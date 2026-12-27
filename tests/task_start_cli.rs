#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

//! Explicit task start through the CLI: ordinary calls and `spawn f(args)`
//! across modules, machine fixes, effects, rename and runtime behavior.

use serde_json::Value;
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};

struct Fixture(PathBuf);
impl Fixture {
    fn new(main: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "willow-task-start-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("project.toml"),
            "[willow]\nmanifest-version=1\n[project]\nname='tasks'\nversion='0.1.0'\nentry='src/main.wi'\n",
        )
        .unwrap();
        fs::write(
            root.join("src/jobs.wi"),
            "module jobs;\nimport std::collections::Array;\npub fn work(n: i64) -> i64 { return n * 2; }\npub fn tagged<T>(n: i64) -> i64 { return n + 100; }\n\
             pub class Inner { pub inboxes: Array<Channel<i64>>; }\n\
             pub class Bank { pub inner: Inner; }\n\
             pub fn consume(bank: Bank) {}\n\
             pub fn sync_fn(n: i64) -> i64 { return n; }\n\
             pub class Svc { pub static fn count() -> i64 { return 3; } }\n",
        )
        .unwrap();
        fs::write(root.join("src/main.wi"), main).unwrap();
        Self(fs::canonicalize(root).unwrap())
    }
    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(&self.0)
            .args(args)
            .output()
            .unwrap()
    }
    fn main(&self) -> String {
        fs::read_to_string(self.0.join("src/main.wi")).unwrap()
    }
    /// `willow check` diagnostics as ndjson `data` objects with their code.
    fn diagnostics(&self) -> Vec<(String, Value)> {
        let out = self.run(&["check", ".", "--format", "ndjson"]);
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|event| event["event"] == "diagnostic")
            .map(|event| {
                (
                    event["code"].as_str().unwrap().to_owned(),
                    event["data"].clone(),
                )
            })
            .collect()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

// Keep removed syntax here: this is the input to the migration diagnostic test.
const LEGACY: &str = "import jobs;\nasync fn work(n: i64) -> i64 { return n + 1; }\nasync fn start() -> i64 {\n    let a = await jobs::work(2);\n    let b = await work(3);\n    return a + b;\n}\nasync fn main() { println(await start()); }\n";

// Removed modifiers and waits retain exact, non-overlapping machine edits.
// Qualified/imported and local ordinary calls both run to completion afterward.
#[test]
fn task_start_cli_fixes_qualified_and_local_calls_then_runs() {
    let f = Fixture::new(LEGACY);
    let found = f.diagnostics();
    assert_eq!(found.len(), 6, "{found:?}");
    assert!(found.iter().all(|(code, _)| code == "E0102"));
    for message in ["`async fn` has been removed", "`await` has been removed"] {
        assert_eq!(
            found
                .iter()
                .filter(|(_, data)| data["message"] == message)
                .count(),
            3
        );
    }
    let source = f.main();
    let mut edits = Vec::new();
    let mut awaited_calls = Vec::new();
    for (code, data) in &found {
        let fixes = data["fix_suggestions"].as_array().unwrap();
        assert_eq!(fixes.len(), 1, "{data}");
        assert_eq!(fixes[0]["replacement"], "");
        assert_eq!(
            PathBuf::from(fixes[0]["path"].as_str().unwrap()),
            PathBuf::from("src").join("main.wi")
        );
        let start = fixes[0]["span"]["start"].as_u64().unwrap() as usize;
        let end = fixes[0]["span"]["end"].as_u64().unwrap() as usize;
        if data["message"] == "`async fn` has been removed" {
            assert_eq!(data["message"], "`async fn` has been removed");
            assert_eq!(&source[start..end], "async ");
            assert!(source[end..].starts_with("fn "));
        } else {
            assert_eq!(code, "E0102");
            assert_eq!(data["message"], "`await` has been removed");
            assert_eq!(&source[start..end], "await ");
            awaited_calls.push(end);
        }
        edits.push((start, end));
    }
    awaited_calls.sort_unstable();
    for (at, call) in awaited_calls
        .iter()
        .zip(["jobs::work(2)", "work(3)", "start()"])
    {
        assert!(source[*at..].starts_with(call), "{source}");
    }
    let mut repaired = source.clone();
    edits.sort_unstable();
    assert!(edits.windows(2).all(|pair| pair[0].1 <= pair[1].0));
    for (start, end) in edits.into_iter().rev() {
        repaired.replace_range(start..end, "");
    }
    assert_eq!(repaired, LEGACY.replace("async ", "").replace("await ", ""));
    assert!(repaired.contains("let a = jobs::work(2);"));
    fs::write(f.0.join("src/main.wi"), &repaired).unwrap();
    assert!(f.diagnostics().is_empty(), "{repaired}");
    let out = f.run(&["run", "."]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim_end(), "8");
}

// Native imported functions and static methods support ordinary and spawned
// entries. Legacy call-site async is diagnosed without choosing either behavior.
#[test]
fn task_start_cli_migrates_call_async_for_native_imported_calls() {
    for (call, expected) in [("jobs::sync_fn(1)", "1"), ("jobs::Svc::count()", "3")] {
        let source = format!("import jobs;\nfn main() {{ let x = async {call}; println(x); }}\n");
        let f = Fixture::new(&source);
        let found = f.diagnostics();
        assert_eq!(found.len(), 1, "{call}: {found:?}");
        assert_eq!(found[0].0, "E0102", "{call}");
        let data = &found[0].1;
        assert_eq!(data["message"], "`async` has been removed");
        assert!(
            data["fix_suggestions"].as_array().is_none_or(Vec::is_empty),
            "{data}"
        );
        assert!(
            data["helps"]
                .as_array()
                .unwrap()
                .iter()
                .any(|help| help.as_str().is_some_and(
                    |help| help.contains("current task") && help.contains("spawn f(args)")
                )),
            "{data}"
        );
        // Both explicit interpretations are executable; no call color gate remains.
        for repaired in [
            source.replace("async ", ""),
            source
                .replace("async ", "spawn ")
                .replace("println(x)", "println(x.join())"),
        ] {
            fs::write(f.0.join("src/main.wi"), &repaired).unwrap();
            assert!(
                f.diagnostics().is_empty(),
                "{repaired}: {:?}",
                f.diagnostics()
            );
            let out = f.run(&["run", "."]);
            assert!(out.status.success(), "{}", text(&out));
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim_end(), expected);
        }
    }
}

// A non-Sync object passed to a spawned task is rejected: the task may run
// on another worker while the caller keeps using the object.
#[test]
fn task_start_cli_rejects_non_sync_argument_to_spawn() {
    let f = Fixture::new(
        "import jobs;\nfn call(bank: jobs::Bank) { spawn jobs::consume(bank); }\nfn main() {}\n",
    );
    let out = f.run(&["check", "."]);
    assert!(!out.status.success());
    assert!(text(&out).contains("E2408"), "{}", text(&out));
}

// Effects attribute the task start to the `spawn` keyword, impact reaches
// callers through spawned tasks, and rename keeps the `spawn` keyword in
// front of the renamed callee.
#[test]
fn task_start_cli_effects_and_rename_keep_the_spawn_site() {
    // Join already witnesses allocation/panic locally. Give the child a
    // distinct IO effect so its spawn provenance must appear regardless of
    // which equivalent local allocation witness the explainer prefers.
    let source = "class Signals { pub static channel:Channel<i64>=Channel<i64>::new(); } fn notify(c: i64) { println(1); Signals::channel.send(c); }\n\
        fn start(c: i64) { let t = spawn notify(c); t.join(); }\n\
        fn main() { let c=1; spawn start(c); println(Signals::channel.recv()); }\n";
    let f = Fixture::new(source);
    let out = f.run(&["effects", "main::start", "--explain"]);
    assert!(out.status.success(), "{}", text(&out));
    let effects = String::from_utf8_lossy(&out.stdout);
    assert!(effects.contains("may-io: may"), "{effects}");
    assert!(effects.contains("task=spawn"), "{effects}");
    // Locate the keyword after the migrated scalar signal argument.
    let column = source.lines().nth(1).unwrap().find("spawn notify").unwrap() + 1;
    assert!(
        effects.contains(&format!("task=spawn; task-site=src/main.wi:2:{column} ")),
        "{effects}"
    );

    let out = f.run(&["impact", "main::notify", "--format", "json"]);
    assert!(out.status.success(), "{}", text(&out));
    let impact: Value = serde_json::from_slice(&out.stdout).unwrap();
    let nodes: Vec<(&str, u64)> = impact["result"]["impact"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| {
            (
                node["selector"].as_str().unwrap(),
                node["distance"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        nodes,
        [("main::notify", 0), ("main::start", 1), ("main::main", 2)],
        "{impact}"
    );

    let out = f.run(&["rename", "main::notify", "job", "--dry-run", "--diff"]);
    assert!(out.status.success(), "{}", text(&out));
    let diff = String::from_utf8_lossy(&out.stdout);
    assert!(diff.contains("spawn job(c)"), "{diff}");

    let out = f.run(&["rename", "main::notify", "job"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(f.main().contains("let t = spawn job(c);"), "{}", f.main());
    assert!(f.diagnostics().is_empty());
}

// Detached tasks, joined handles and ordinary calls all run to completion,
// including imported generic calls with explicit type arguments.
#[test]
fn task_start_cli_detach_spawn_and_ordinary_calls_run() {
    let f = Fixture::new(
        "import jobs;\n\
         class Signals { pub static done:Channel<i64>=Channel<i64>::new(); } fn report(value: i64) { Signals::done.send(value); }\n\
         fn main() {\n\
             let done = Signals::done;\n\
             spawn report(7);\n\
             let t = spawn jobs::work(5);\n\
             println(jobs::work(1));\n\
             let g = spawn jobs::tagged<String>(1);\n\
             println(t.join());\n\
             println(g.join() + jobs::tagged<i64>(2));\n\
             println(done.recv());\n\
         }\n",
    );
    assert!(f.diagnostics().is_empty());
    let out = f.run(&["run", "."]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "2\n10\n203\n7\n");
}

#[test]
fn task_start_cli_task_completion_fixes_preserve_handle_and_spawn_grouping() {
    let source = "fn work() -> i64 { yield(); return 7; } fn main() { let task = spawn work(); println(await task); match await task.result() { Ok(value) => println(value), Err(_) => println(0) }; println(await spawn work()); }";
    let fixture = Fixture::new(source);
    let diagnostics = fixture.diagnostics();
    assert_eq!(diagnostics.len(), 3, "{diagnostics:?}");
    let mut edits = Vec::new();
    for (code, data) in diagnostics {
        assert_eq!(code, "E0102", "{data}");
        let fixes = data["fix_suggestions"].as_array().unwrap();
        assert_eq!(fixes.len(), 2, "{data}");
        for fix in fixes {
            assert_eq!(
                PathBuf::from(fix["path"].as_str().unwrap()),
                PathBuf::from("src").join("main.wi")
            );
            edits.push((
                fix["span"]["start"].as_u64().unwrap() as usize,
                fix["span"]["end"].as_u64().unwrap() as usize,
                fix["replacement"].as_str().unwrap().to_owned(),
            ));
        }
    }
    edits.sort_by_key(|(start, end, _)| (*start, *end));
    assert!(edits.windows(2).all(|pair| pair[0].1 <= pair[1].0));
    assert_eq!(
        edits
            .iter()
            .filter(|(_, _, replacement)| replacement == "join_result")
            .count(),
        1
    );
    assert_eq!(
        edits
            .iter()
            .filter(|(_, _, replacement)| replacement == ").join()")
            .count(),
        1
    );
    let mut repaired = source.to_owned();
    for (start, end, replacement) in edits.into_iter().rev() {
        repaired.replace_range(start..end, &replacement);
    }
    assert!(repaired.contains("println(task.join())"), "{repaired}");
    assert!(repaired.contains("match task.join_result()"), "{repaired}");
    assert!(
        repaired.contains("println((spawn work()).join())"),
        "{repaired}"
    );
    fs::write(fixture.0.join("src/main.wi"), repaired).unwrap();
    assert!(fixture.diagnostics().is_empty());
    let out = fixture.run(&["run", "."]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "7\n7\n7\n");
}

#[test]
fn task_start_cli_imported_effect_and_entry_changes_invalidate_cached_results() {
    let source = "import jobs; @effects(no_suspend) fn caller() { jobs::work(1); } fn main() { let task = spawn jobs::work(3); println(task.join()); }";
    let fixture = Fixture::new(source);
    let jobs_path = fixture.0.join("src/jobs.wi");
    let native = fs::read_to_string(&jobs_path).unwrap();
    for _ in 0..2 {
        assert!(fixture.diagnostics().is_empty());
        let out = fixture.run(&["run", "."]);
        assert!(out.status.success(), "{}", text(&out));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "6\n");
    }
    let waiting = native.replacen("return n * 2;", "yield(); return n * 2;", 1);
    assert_ne!(waiting, native);
    fs::write(&jobs_path, waiting).unwrap();
    let errors = fixture.diagnostics();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].0, "E2610", "{errors:?}");
    // Child suspension no longer propagates after changing the edge to spawn.
    fs::write(
        fixture.0.join("src/main.wi"),
        source.replace("jobs::work(1);", "spawn jobs::work(1);"),
    )
    .unwrap();
    for _ in 0..2 {
        assert!(fixture.diagnostics().is_empty());
        let out = fixture.run(&["run", "."]);
        assert!(out.status.success(), "{}", text(&out));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "6\n");
    }
    fs::write(
        &jobs_path,
        native.replacen("return n * 2;", "return n * 3;", 1),
    )
    .unwrap();
    assert!(fixture.diagnostics().is_empty());
    let out = fixture.run(&["run", "."]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "9\n");
}

#[test]
fn task_start_cli_generated_builtin_entries_survive_repeated_and_shifted_cache_reads() {
    let fixture = Fixture::new("fn main() { let task = spawn yield(); task.join(); println(1); }");
    for (source, expected) in [
        (
            "fn main() { let task = spawn yield(); task.join(); println(1); }",
            "1\n",
        ),
        (
            "// shifted coordinates\nfn helper() -> i64 { return 2; }\nfn main() { let task = spawn sleep(0); task.join(); println(helper()); }",
            "2\n",
        ),
        (
            "fn main() { let task = spawn \"cached\".len(); println(task.join()); }",
            "6\n",
        ),
    ] {
        fs::write(fixture.0.join("src/main.wi"), source).unwrap();
        for _ in 0..2 {
            assert!(
                fixture.diagnostics().is_empty(),
                "{:?}",
                fixture.diagnostics()
            );
            let out = fixture.run(&["run", "."]);
            assert!(out.status.success(), "{}", text(&out));
            assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
        }
    }
}
