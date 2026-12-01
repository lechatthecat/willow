//! Explicit task start through the CLI: `spawn f(args)` and `await f(args)`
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
            "module jobs;\nimport std::collections::Array;\npub async fn work(n: i64) -> i64 { return n * 2; }\npub async fn tagged<T>(n: i64) -> i64 { return n + 100; }\n\
             pub class Inner { pub inboxes: Array<Channel<i64>>; }\n\
             pub class Bank { pub inner: Inner; }\n\
             pub async fn consume(bank: Bank) {}\n\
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

const BARE: &str = "import jobs;\n\
    async fn work(n: i64) -> i64 { return n + 1; }\n\
    async fn start() -> i64 {\n    let a = jobs::work(2);\n    let b = work(3);\n    return await a + await b;\n}\n\
    async fn main() { println(await start()); }\n";

// Imported (qualified) and local bare calls each get one E0814 whose
// machine fix inserts `spawn ` before the whole callee path; applying every
// fix gives a program that checks clean and runs.
#[test]
fn task_start_cli_fixes_qualified_and_local_calls_then_runs() {
    let f = Fixture::new(BARE);
    let found = f.diagnostics();
    assert_eq!(found.len(), 2, "{found:?}");
    let source = f.main();
    let mut inserts = Vec::new();
    for (code, data) in &found {
        assert_eq!(code, "E0814", "{data}");
        let fixes = data["fix_suggestions"].as_array().unwrap();
        assert_eq!(fixes.len(), 1, "{data}");
        assert_eq!(fixes[0]["replacement"], "spawn ");
        assert_eq!(fixes[0]["path"], "src/main.wi");
        inserts.push(fixes[0]["span"]["start"].as_u64().unwrap() as usize);
    }
    assert!(
        source[inserts[0]..].starts_with("jobs::work(2)"),
        "{source}"
    );
    assert!(source[inserts[1]..].starts_with("work(3)"), "{source}");
    let mut repaired = source.clone();
    inserts.sort_unstable();
    for at in inserts.into_iter().rev() {
        repaired.insert_str(at, "spawn ");
    }
    assert!(repaired.contains("let a = spawn jobs::work(2);"));
    fs::write(f.0.join("src/main.wi"), &repaired).unwrap();
    assert!(f.diagnostics().is_empty(), "{repaired}");
    let out = f.run(&["run", "."]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim_end(), "8");
}

// Spawning a non-async imported function or imported static method is E0815
// with a fix that removes `spawn ` and leaves a program that checks clean.
#[test]
fn task_start_cli_rejects_spawn_of_sync_imported_call() {
    for (call, callee) in [
        ("jobs::sync_fn(1)", "sync_fn"),
        ("jobs::Svc::count()", "count"),
    ] {
        let f = Fixture::new(&format!(
            "import jobs;\nasync fn main() {{ let x = spawn {call}; println(x); }}\n"
        ));
        let found = f.diagnostics();
        assert_eq!(found.len(), 1, "{call}: {found:?}");
        assert_eq!(found[0].0, "E0815", "{call}");
        assert!(
            found[0].1["message"].as_str().unwrap().contains(callee),
            "{}",
            found[0].1
        );
        let fix = &found[0].1["fix_suggestions"][0];
        assert_eq!(fix["replacement"], "");
        let source = f.main();
        let (start, end) = (
            fix["span"]["start"].as_u64().unwrap() as usize,
            fix["span"]["end"].as_u64().unwrap() as usize,
        );
        assert_eq!(&source[start..end], "spawn ", "{call}");
        let mut repaired = source.clone();
        repaired.replace_range(start..end, "");
        fs::write(f.0.join("src/main.wi"), &repaired).unwrap();
        assert!(f.diagnostics().is_empty(), "{repaired}");
    }
}

// A non-Sync object passed to a spawned task is rejected: the task may run
// on another worker while the caller keeps using the object.
#[test]
fn task_start_cli_rejects_non_sync_argument_to_spawn() {
    let f = Fixture::new(
        "import jobs;\nasync fn call(bank: jobs::Bank) { spawn jobs::consume(bank); }\nfn main() {}\n",
    );
    let out = f.run(&["check", "."]);
    assert!(!out.status.success());
    assert!(text(&out).contains("E2402"), "{}", text(&out));
}

// Effects attribute the task start to the `spawn` keyword, impact reaches
// callers through spawned tasks, and rename keeps the `spawn` keyword in
// front of the renamed callee.
#[test]
fn task_start_cli_effects_and_rename_keep_the_spawn_site() {
    let source = "async fn notify(c: Channel<i64>) { c.send(1); }\n\
        async fn start(c: Channel<i64>) { let t = spawn notify(c); await t; }\n\
        async fn main() { let c = Channel<i64>::new(); spawn start(c); println(c.recv()); }\n";
    let f = Fixture::new(source);
    let out = f.run(&["effects", "main::start", "--explain"]);
    assert!(out.status.success(), "{}", text(&out));
    let effects = String::from_utf8_lossy(&out.stdout);
    assert!(effects.contains("task=spawn"), "{effects}");
    // Column 43 is the `spawn` keyword of `let t = spawn notify(c);`.
    let column = source.lines().nth(1).unwrap().find("spawn notify").unwrap() + 1;
    assert_eq!(column, 43);
    assert!(
        effects.contains("task=spawn; task-site=src/main.wi:2:43 "),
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

// Detached, spawned and directly awaited tasks all run to completion,
// including imported generic calls with explicit type arguments.
#[test]
fn task_start_cli_detach_spawn_and_direct_await_run() {
    let f = Fixture::new(
        "import jobs;\n\
         async fn report(done: Channel<i64>) { done.send(7); }\n\
         async fn main() {\n\
             let done = Channel<i64>::new();\n\
             spawn report(done);\n\
             let t = spawn jobs::work(5);\n\
             println(await jobs::work(1));\n\
             let g = spawn jobs::tagged<String>(1);\n\
             println(await t);\n\
             println(await g + await jobs::tagged<i64>(2));\n\
             println(done.recv());\n\
         }\n",
    );
    assert!(f.diagnostics().is_empty());
    let out = f.run(&["run", "."]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "2\n10\n203\n7\n");
}
