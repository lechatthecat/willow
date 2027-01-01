#![allow(
    clippy::unwrap_used,
    reason = "Documentation fixtures must fail loudly when their inputs drift"
)]

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn read(path: impl AsRef<Path>) -> String {
    fs::read_to_string(root().join(path))
        .unwrap()
        .replace("\r\n", "\n")
}

fn block<'a>(document: &'a str, name: &str, language: &str) -> &'a str {
    let marker = format!("<!-- readme:{name} -->\n```{language}\n");
    assert_eq!(document.matches(&marker).count(), 1, "{name}");
    document
        .split_once(&marker)
        .unwrap()
        .1
        .split_once("```\n")
        .unwrap()
        .0
}

fn assert_transcript(expected: &str, output: &Output) {
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n"),
        expected
    );
}

fn demo(name: &str) {
    let readme = read("README.md");
    let command = block(&readme, &format!("{name}-command"), "sh");
    let mut arguments = command.split_whitespace();
    assert_eq!(arguments.next(), Some("python3"));
    let output = Command::new(if cfg!(windows) { "python" } else { "python3" })
        .args(arguments)
        .args(["--willow", env!("CARGO_BIN_EXE_willow")])
        .current_dir(root())
        .output()
        .unwrap();
    let expected = block(&readme, &format!("{name}-output"), "text");
    assert_transcript(expected, &output);
    assert_eq!(
        block(&readme, &format!("{name}-edit"), "diff"),
        read(format!("example/verify_edit_demos/{name}/edit.patch"))
    );
    if name == "score" {
        assert_eq!(
            block(&readme, "score-source", "willow"),
            read("example/verify_edit_demos/score/main.wi")
        );
        assert_eq!(
            block(&read("guide/semantic-cli.md"), "score-output", "text"),
            expected
        );
    } else {
        assert!(readme.contains("(example/verify_edit_demos/chess/main.wi)"));
    }

    // Exercise the same assertion with changed, missing and extra output.
    // Each mutation must fail, including one confined to the final line.
    for changed in [
        expected.replacen("now may:", "no longer may:", 1),
        expected.replace("Exit status: 1\n", ""),
        format!("{expected}unexpected output\n"),
    ] {
        assert!(std::panic::catch_unwind(|| assert_transcript(&changed, &output)).is_err());
    }
}

#[test]
fn score_transcript_matches_readme_and_guide() {
    demo("score");
}

#[test]
fn chess_transcript_matches_readme() {
    demo("chess");
}

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "willow-readme-check-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn run(&self, source: &str, command: &str, code: i32) -> Output {
        fs::write(self.0.join("main.wi"), source).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_willow"))
            .args([command, "main.wi"])
            .env("WILLOW_COMPILER_OWNER", "0")
            .env("WILLOW_QUERY_CACHE", "0")
            .current_dir(&self.0)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        output
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn task_borrows_accept_distinct_places_and_reject_outstanding_same_place() {
    let readme = read("README.md");
    let source = block(&readme, "task-borrow-source", "willow");
    let fixture = Fixture::new();
    let output = fixture.run(source, "run", 0);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "2498500\n");
    let rejected = source.replace("&mut b, 2000", "&mut a, 2000");
    assert_ne!(rejected, source);
    let output = fixture.run(&rejected, "check", 1);
    assert_eq!(
        String::from_utf8_lossy(&output.stderr).replace("\r\n", "\n"),
        block(&readme, "task-borrow-error", "text")
    );
    // Joining the first task releases its place for the second task.
    let joined = rejected.replace(
        "scope.add(spawn add_all(&mut a, 1000));",
        "let first = spawn add_all(&mut a, 1000); first.join();",
    );
    let output = fixture.run(&joined, "run", 0);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "2498500\n");
    let escaping = source.replace(
        "fn main() {",
        "fn escape() -> Task<void> { let mut value = 0; return spawn add_all(&mut value, 1); }\nfn main() {",
    );
    let output = fixture.run(&escaping, "check", 1);
    assert!(String::from_utf8_lossy(&output.stderr).contains("error[E1708]"));
}

#[test]
fn mutable_permission_accepts_object_aliases_but_rejects_readonly_writes() {
    let readme = read("README.md");
    let source = block(&readme, "object-alias-source", "willow");
    let fixture = Fixture::new();
    let output = fixture.run(source, "run", 0);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "2\n");
    for readonly in [
        source.replace("a: &mut Cell", "a: &Cell"),
        source.replace("b: &mut Cell", "b: &Cell"),
    ] {
        let output = fixture.run(&readonly, "check", 1);
        assert!(String::from_utf8_lossy(&output.stderr).contains("error[E0301]"));
    }
}

#[test]
fn demo_sources_run_and_chess_contracts_cover_direct_and_transitive_edits() {
    let fixture = Fixture::new();
    for (name, expected) in [("score", "295\n"), ("chess", "100\n")] {
        let source = read(format!("example/verify_edit_demos/{name}/main.wi"));
        let output = fixture.run(&source, "run", 0);
        assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
    }
    let source = read("example/verify_edit_demos/chess/main.wi").replace(
        "    pub fn eval(self)",
        "    @effects(no_block, no_io, no_alloc)\n    pub fn eval(self)",
    );
    fixture.run(&source, "check", 0);
    let direct = source.replace(
        "        return score * self.side;",
        "        println(\"eval\", score);\n        return score * self.side;",
    );
    let output = fixture.run(&direct, "check", 1);
    let errors = String::from_utf8_lossy(&output.stderr);
    for contract in ["no_block", "no_io", "no_alloc"] {
        assert!(
            errors.contains(&format!(
                "effect contract `{contract}` violated by `Pos::eval`"
            )),
            "{errors}"
        );
    }
    let transitive = source.replace(
        "    let a = if p < 0",
        "    let allocation = [p];\n    let p = allocation[0];\n    let a = if p < 0",
    );
    let output = fixture.run(&transitive, "check", 1);
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(
        errors.contains("effect contract `no_alloc` violated by `Pos::eval`"),
        "{errors}"
    );
}
