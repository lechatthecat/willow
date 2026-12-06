#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

use serde_json::Value;
use std::{fs, path::PathBuf, process::Command};

struct Fixture(PathBuf);
impl Fixture {
    fn new(source: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "willow-direct-rename-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        fs::write(root.join("main.wi"), source).unwrap();
        Self(fs::canonicalize(root).unwrap())
    }
    fn write(&self, path: &str, text: &str) {
        fs::write(self.0.join(path), text).unwrap();
    }
    fn run(&self, args: &[&str], code: i32) -> Value {
        let output = Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(&self.0)
            .args(args)
            .args(["--source", "main.wi", "--format=json"])
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(code),
            "{args:?}\n{}\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
            fs::read_to_string(self.0.join("main.wi")).unwrap()
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }
    fn run_source(&self, command: &str) -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(&self.0)
            .args([command, "main.wi"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{command}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }
    fn human(&self, args: &[&str], code: i32) -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(&self.0)
            .args(args)
            .args(["--source", "main.wi"])
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.status.code(), Some(code), "{text}");
        text
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn direct_rename_previews_without_metadata_and_applies_cross_file_imports() {
    for import in [
        "import helper;",
        "import helper::value;",
        "import helper::value as alias;",
    ] {
        let call = if import.contains("alias") {
            "alias()"
        } else if import.contains("::value") {
            "value()"
        } else {
            "helper::value()"
        };
        let f = Fixture::new(&format!("{import} fn main() {{ println({call}); }}"));
        f.write("helper.wi", "pub fn value() -> i64 { return 2; }");
        let before = fs::read(f.0.join("main.wi")).unwrap();
        let preview = f.run(
            &["rename", "helper::value", "answer", "--dry-run", "--diff"],
            0,
        );
        assert!(preview["result"]["changes"].as_array().unwrap().len() == 2);
        assert_eq!(fs::read(f.0.join("main.wi")).unwrap(), before);
        assert!(!f.0.join(".willow-edits").exists());
        let applied = f.run(&["rename", "helper::value", "answer"], 0);
        assert_eq!(applied["result"]["files_changed"], 2);
        assert_eq!(applied["result"]["validation"], "passed");
        assert!(applied["result"].get("transaction").is_none());
        assert!(
            fs::read_to_string(f.0.join("helper.wi"))
                .unwrap()
                .contains("fn answer")
        );
        f.run(&["refs", "helper::answer"], 0);
        let main = fs::read_to_string(f.0.join("main.wi")).unwrap();
        assert!(main.contains(if import.contains("alias") {
            "alias()"
        } else {
            "answer()"
        }));
    }
}

#[test]
fn direct_rename_history_publication_failure_warns_after_success() {
    for human in [false, true] {
        let f = Fixture::new("fn main() { let old = 1; println(old); }");
        let history = f.0.join(".willow-edits/last-local-rename.json");
        fs::create_dir_all(&history).unwrap();
        let args = ["rename", "main::main::old", "renamed"];
        if human {
            let text = f.human(&args, 0);
            assert!(
                text.contains("Renamed main::main::old -> renamed"),
                "{text}"
            );
            assert!(
                text.contains("Warning: Rename succeeded, but rename history could not be saved"),
                "{text}"
            );
        } else {
            let result = f.run(&args, 0);
            assert_eq!(result["status"], "ok", "{result}");
            assert_eq!(result["result"]["status"], "ok", "{result}");
            assert_eq!(result["result"]["validation"], "passed", "{result}");
            let warnings = result["result"]["warnings"].as_array().unwrap();
            assert_eq!(warnings.len(), 1);
            assert!(
                warnings[0]
                    .as_str()
                    .unwrap()
                    .contains("Rename succeeded, but rename history could not be saved"),
                "{result}"
            );
        }
        assert_eq!(
            fs::read_to_string(f.0.join("main.wi")).unwrap(),
            "fn main() { let renamed = 1; println(renamed); }"
        );
        assert!(history.is_dir());
        assert!(!f.0.join(".willow-edits/active").exists());
        // Removing the advisory-file obstruction permits the next rename normally.
        fs::remove_dir(&history).unwrap();
        let next = f.run(&["rename", "main::main::renamed", "final_name"], 0);
        assert!(next["result"].get("warnings").is_none(), "{next}");
        assert_eq!(
            fs::read_to_string(f.0.join("main.wi")).unwrap(),
            "fn main() { let final_name = 1; println(final_name); }"
        );
        assert!(history.is_file());
    }
}

#[test]
fn rename_rejections_preserve_sources_and_report_collision_location() {
    for (selector, name) in [
        ("missing", "new_name"),
        ("value", "answer"),
        ("value", "if"),
        ("value", "value"),
    ] {
        let source = "fn value() -> i64 { return 1; } fn answer() {} fn main() { value(); }";
        let f = Fixture::new(source);
        let result = f.run(&["rename", selector, name], 1);
        assert_eq!(fs::read_to_string(f.0.join("main.wi")).unwrap(), source);
        if name == "answer" {
            assert_eq!(result["location"]["path"], "main.wi");
            assert_eq!(result["location"]["line"], 1);
            assert!(result["location"]["column"].as_u64().unwrap() > 1);
        }
    }
    let f = Fixture::new("import helper; fn value() {} fn main() { helper::value(); value(); }");
    f.write("helper.wi", "pub fn value() {}");
    assert_eq!(
        f.run(&["rename", "value", "answer"], 1)["status"],
        "ambiguous"
    );
    assert!(!f.0.join(".willow-edits").exists());
}

#[test]
fn binding_capture_and_validation_failure_preserve_source() {
    for (source, selector, name) in [
        (
            "fn main() { let local = 1; let other = 2; println(local + other); }",
            "local",
            "other",
        ),
        (
            "fn value() -> i64 { return 1; } fn main() { let answer = 3; println(value()); }",
            "value",
            "answer",
        ),
    ] {
        let f = Fixture::new(source);
        let result = f.run(&["rename", selector, name], 1);
        assert_eq!(result["status"], "error");
        assert_eq!(fs::read_to_string(f.0.join("main.wi")).unwrap(), source);
        assert!(!f.0.join(".willow-edits/active").exists());
    }
}

#[test]
fn source_race_after_resolution_is_rejected_before_application() {
    use willow_compiler::{
        CompilerOptions, CompilerSession,
        ai::direct::{DirectSession, SelectorFilter},
        diagnostics::HumanEmitter,
    };
    let f = Fixture::new("fn value() {} fn main() { value(); }");
    let entry = f.0.join("main.wi");
    let snapshot =
        CompilerSession::new(entry.to_str().unwrap(), "", &CompilerOptions::debug(), None)
            .analysis_for_edit_with_emitter(&mut HumanEmitter)
            .unwrap();
    let session = DirectSession::new(snapshot).unwrap();
    let edited = "fn value() {} fn main() { value(); value(); }";
    f.write("main.wi", edited);
    assert!(
        session
            .rename(
                &entry,
                false,
                "value",
                &SelectorFilter::default(),
                "answer",
                false
            )
            .is_err()
    );
    assert_eq!(fs::read_to_string(entry).unwrap(), edited);
}

#[test]
fn configuration_changes_after_analysis_reject_preview_and_apply() {
    use willow_compiler::{
        CompilerOptions, CompilerSession,
        ai::direct::{DirectSession, SelectorFilter},
        diagnostics::HumanEmitter,
    };
    for file in ["project.toml", "project.lock"] {
        for dry_run in [false, true] {
            let source = "fn value() {} fn main() { value(); }";
            let f = Fixture::new(source);
            let entry = f.0.join("main.wi");
            let snapshot =
                CompilerSession::new(entry.to_str().unwrap(), "", &CompilerOptions::debug(), None)
                    .analysis_for_edit_with_emitter(&mut HumanEmitter)
                    .unwrap();
            f.write(file, "changed configuration");
            let error = DirectSession::new(snapshot)
                .unwrap()
                .rename(
                    &entry,
                    false,
                    "value",
                    &SelectorFilter::default(),
                    "answer",
                    dry_run,
                )
                .unwrap_err();
            assert!(
                error.to_string().contains("stale analysis configuration"),
                "{error:#}"
            );
            assert_eq!(fs::read_to_string(entry).unwrap(), source);
        }
    }
}

#[test]
fn method_dispatch_family_rename_updates_both_implementations() {
    let f = Fixture::new(
        "open class Base { pub open fn value(self) -> i64 { return 1; } } class Child extends Base { pub override fn value(self) -> i64 { return 2; } } fn call(x: Base) -> i64 { return x.value(); } fn main() { println(call(new Child())); }",
    );
    let result = f.run(&["rename", "main::Base::value", "answer"], 0);
    assert_eq!(result["result"]["files_changed"], 1);
    assert_eq!(result["result"]["references_updated"], 1);
    let text = fs::read_to_string(f.0.join("main.wi")).unwrap();
    assert_eq!(text.matches("fn answer").count(), 2);
    assert!(text.contains("x.answer()"));
}

#[test]
fn project_rename_dry_run_and_failure_never_publish_a_lock() {
    for name in ["answer", "main"] {
        let source = "fn value() {} fn main() { value(); }";
        let f = Fixture::new(source);
        fs::create_dir(f.0.join("src")).unwrap();
        f.write("project.toml", "[willow]\nmanifest-version=1\n[project]\nname='demo'\nversion='0.1.0'\nentry='main.wi'\n");
        let output = Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(&f.0)
            .args(["rename", "main::value", name, "--dry-run"])
            .output()
            .unwrap();
        assert_eq!(
            output.status.success(),
            name == "answer",
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!f.0.join("project.lock").exists());
        assert!(!f.0.join(".willow-edits").exists());
        assert_eq!(fs::read_to_string(f.0.join("main.wi")).unwrap(), source);
    }
}

#[test]
fn direct_rename_rejects_entry_that_disagrees_with_current_manifest() {
    use willow_compiler::{
        CompilerOptions, CompilerSession,
        ai::direct::{DirectSession, SelectorFilter},
        diagnostics::HumanEmitter,
    };
    let f = Fixture::new("fn value() {} fn main() { value(); }");
    f.write("alternate.wi", "fn main() {}");
    f.write(
        "project.toml",
        "[project]\nname='demo'\nversion='0.1.0'\nentry='alternate.wi'\n",
    );
    let entry = f.0.join("main.wi");
    let snapshot = CompilerSession::new(
        entry.to_str().unwrap(),
        "",
        &CompilerOptions::debug(),
        Some(f.0.clone()),
    )
    .analysis_for_edit_with_emitter(&mut HumanEmitter)
    .unwrap();
    let error = DirectSession::new(snapshot)
        .unwrap()
        .rename(
            &entry,
            true,
            "value",
            &SelectorFilter::default(),
            "answer",
            true,
        )
        .unwrap_err();
    assert!(error.to_string().contains("entry differs"), "{error:#}");
    assert!(!f.0.join("project.lock").exists());
    // The ordinary analysis API still honors an explicitly selected alternate
    // source; manifest-entry consistency is required by direct project selection.
    CompilerSession::new(
        entry.to_str().unwrap(),
        "",
        &CompilerOptions::debug(),
        Some(f.0.clone()),
    )
    .analysis_with_emitter(&mut HumanEmitter)
    .unwrap();
}

#[test]
fn semantic_member_rename_covers_declarations_references_and_dispatch() {
    let cases = [
        (
            "field reads",
            "class A { pub old: i64; pub init(self) { self.old = 1; } pub fn get(self) -> i64 { return self.old; } } fn main() {}",
            "main::A::old",
        ),
        (
            "field writes",
            "class A { pub old: i64; pub init(self) { self.old = 1; } } fn main() { let a = new A(); a.old = 2; println(a.old); }",
            "main::A::old",
        ),
        (
            "field unrelated owner",
            "class A { pub old: i64; pub init(self) { self.old = 1; } } class B { pub old: i64; pub init(self) { self.old = 2; } } fn main() { let a = new A(); let b = new B(); println(a.old + b.old); }",
            "main::A::old",
        ),
        (
            "field same-name binding",
            "class A { pub old: i64; pub init(self) { self.old = 1; } } fn main() { let old = 2; let a = new A(); println(a.old + old); }",
            "main::A::old",
        ),
        (
            "inherited field",
            "open class A { pub old: i64; pub init(self) { self.old = 1; } } class B extends A { pub init(self) { super.init(); } } fn read(b: B) -> i64 { return b.old; } fn main() {}",
            "main::A::old",
        ),
        (
            "variant value",
            "enum E { Old, Other } fn main() { let e = E::Old; }",
            "main::E::Old",
        ),
        (
            "variant payload",
            "enum E { Old(i64), Other } fn main() { let e = E::Old(1); }",
            "main::E::Old",
        ),
        (
            "variant pattern",
            "enum E { Old(i64), Other } fn main() { let e = E::Old(1); match e { E::Old(v) => { println(v); }, E::Other => {} }; }",
            "main::E::Old",
        ),
        (
            "variant bare pattern",
            "enum E { Old(i64), Other } fn main() { let e = E::Old(1); match e { Old(v) => { println(v); }, Other => {} }; }",
            "main::E::Old",
        ),
        (
            "variant unrelated owner",
            "enum E { Old, Other } enum F { Old, Other } fn main() { let e = E::Old; let f = F::Old; }",
            "main::E::Old",
        ),
        (
            "variant same as type",
            "enum Old { Old, Other } fn main() { let e = Old::Old; }",
            "main::Old::Old",
        ),
        (
            "generic variant",
            "enum E<T> { Old(T), Other } fn main() { let e = E<i64>::Old(1); }",
            "main::E::Old",
        ),
        (
            "interface contract",
            "interface I { fn old(self) -> i64; } class A implements I { pub fn old(self) -> i64 { return 1; } } fn call(x: I) -> i64 { return x.old(); } fn main() {}",
            "main::I::old",
        ),
        (
            "implementation entry",
            "interface I { fn old(self) -> i64; } class A implements I { pub fn old(self) -> i64 { return 1; } } fn call(x: I) -> i64 { return x.old(); } fn main() {}",
            "main::A::old",
        ),
        (
            "multiple implementations",
            "interface I { fn old(self) -> i64; } class A implements I { pub fn old(self) -> i64 { return 1; } } class B implements I { pub fn old(self) -> i64 { return 2; } } fn call(x: I) -> i64 { return x.old(); } fn main() {}",
            "main::A::old",
        ),
        (
            "unrelated method",
            "interface I { fn old(self) -> i64; } class A implements I { pub fn old(self) -> i64 { return 1; } } class B { pub fn old(self) -> i64 { return 2; } } fn call(x: I, y: B) -> i64 { return x.old() + y.old(); } fn main() {}",
            "main::I::old",
        ),
        (
            "generic interface",
            "interface I<T> { fn old(self, x: T) -> T; } class A implements I<i64> { pub fn old(self, x: i64) -> i64 { return x; } } fn call(x: I<i64>) -> i64 { return x.old(1); } fn main() {}",
            "main::I::old",
        ),
        (
            "interface inheritance",
            "interface I { fn old(self) -> i64; } interface J extends I {} class A implements J { pub fn old(self) -> i64 { return 1; } } fn call(x: J) -> i64 { return x.old(); } fn main() {}",
            "main::I::old",
        ),
        (
            "multiple contracts",
            "interface I { fn old(self) -> i64; } interface J { fn old(self) -> i64; } class A implements I, J { pub fn old(self) -> i64 { return 1; } } fn main() {}",
            "main::I::old",
        ),
        (
            "inherited implementation",
            "interface I { fn old(self) -> i64; } open class A { pub open fn old(self) -> i64 { return 1; } } class B extends A implements I {} fn call(x: I) -> i64 { return x.old(); } fn main() {}",
            "main::I::old",
        ),
        (
            "override family without calls",
            "open class A { pub open fn old(self) -> i64 { return 1; } } class B extends A { pub override fn old(self) -> i64 { return 2; } } fn main() {}",
            "main::B::old",
        ),
    ];
    for (label, source, selector) in cases {
        let f = Fixture::new(source);
        eprintln!("rename perspective: {label}");
        let new_name = if selector.rsplit("::").next().unwrap().starts_with('O') {
            "Renamed"
        } else {
            "renamed"
        };
        let preview = f.run(&["rename", selector, new_name, "--dry-run", "--diff"], 0);
        assert!(
            preview["result"]["changes"]
                .as_array()
                .is_some_and(|c| !c.is_empty()),
            "{label}: {preview}"
        );
        assert_eq!(fs::read_to_string(f.0.join("main.wi")).unwrap(), source);
        assert!(!f.0.join(".willow-edits").exists());
        let applied = f.run(&["rename", selector, new_name], 0);
        assert_eq!(applied["result"]["validation"], "passed", "{label}");
        let after = fs::read_to_string(f.0.join("main.wi")).unwrap();
        assert!(after.contains(new_name), "{label}");
        if label == "unrelated method" {
            assert!(after.contains("y.old()"));
        }
        if label == "field unrelated owner" {
            assert!(after.contains("b.old"));
        }
        if label == "variant unrelated owner" {
            assert!(after.contains("F::Old"));
        }
        if label == "variant same as type" {
            assert!(after.contains("Old::Renamed"));
        }
    }
}

#[test]
fn member_rename_across_modules_and_aliases() {
    for (main, model, selector, name) in [
        (
            "import model; fn main() { let a = new model::A(); println(a.old); }",
            "pub class A { pub old: i64; pub init(self) { self.old = 1; } }",
            "model::A::old",
            "updated",
        ),
        (
            "import model::A as Item; fn main() { let a = new Item(); println(a.old); }",
            "pub class A { pub old: i64; pub init(self) { self.old = 1; } }",
            "model::A::old",
            "updated",
        ),
        (
            "import model; fn main() { let x = model::E::Old; }",
            "pub enum E { Old, Other }",
            "model::E::Old",
            "Updated",
        ),
        (
            "import model::E as Choice; fn main() { let x = Choice::Old(1); match x { Choice::Old(v) => { println(v); }, Choice::Other => {} }; }",
            "pub enum E { Old(i64), Other }",
            "model::E::Old",
            "Updated",
        ),
    ] {
        let f = Fixture::new(main);
        f.write("model.wi", model);
        let result = f.run(&["rename", selector, name], 0);
        assert_eq!(result["result"]["files_changed"], 2);
        assert!(
            fs::read_to_string(f.0.join("model.wi"))
                .unwrap()
                .contains(name)
        );
        assert!(
            fs::read_to_string(f.0.join("main.wi"))
                .unwrap()
                .contains(name)
        );
    }
    for selector in ["api::Search::run", "search::BestFirst::run"] {
        let f = Fixture::new(
            "import api; import search; fn call(x: api::Search) -> i64 { return x.run(); } fn main() { let x = new search::BestFirst(); println(call(x)); println(x.run()); }",
        );
        f.write("api.wi", "pub interface Search { fn run(self) -> i64; }");
        f.write("search.wi", "import api::Search as Contract; pub class BestFirst implements Contract { pub fn run(self) -> i64 { return 1; } }");
        let result = f.run(&["rename", selector, "execute"], 0);
        assert_eq!(result["result"]["files_changed"], 3);
        for path in ["main.wi", "api.wi", "search.wi"] {
            let after = fs::read_to_string(f.0.join(path)).unwrap();
            assert!(after.contains("execute"), "{path}: {after}");
            assert!(!after.contains("run("), "{path}: {after}");
        }
    }
}

#[test]
fn semantic_member_rename_failures_are_atomic() {
    for (source, selector, name) in [
        (
            "class A { pub old: i64; pub other: i64; pub init(self) { self.old = 1; self.other = 2; } } fn main() {}",
            "main::A::old",
            "other",
        ),
        (
            "enum E { Old, Other } fn main() { let e = E::Old; }",
            "main::E::Old",
            "Other",
        ),
        (
            "interface I { fn old(self) -> i64; fn other(self) -> i64; } class A implements I { pub fn old(self) -> i64 { return 1; } pub fn other(self) -> i64 { return 2; } } fn main() {}",
            "main::I::old",
            "other",
        ),
        (
            "class A { pub old: i64; pub init(self) { self.old = 1; } } fn main() {}",
            "main::A::old",
            "if",
        ),
        (
            "enum E { Old, Other } fn main() { let e = E::Old; }",
            "main::E::Old",
            "lowercase",
        ),
    ] {
        let f = Fixture::new(source);
        f.run(&["rename", selector, name], 1);
        assert_eq!(fs::read_to_string(f.0.join("main.wi")).unwrap(), source);
        assert!(!f.0.join(".willow-edits/active").exists());
    }
}

#[test]
fn static_members_and_constructor_parameter_shadowing() {
    for (source, selector) in [
        (
            "class A { pub static mut old: i64 = 1; } fn main() { A::old = 2; println(A::old); }",
            "main::A::old",
        ),
        (
            "class A { pub static fn old(x: i64) -> i64 { return x; } } fn main() { println(A::old(1)); }",
            "main::A::old",
        ),
        (
            "class A { pub old: i64; pub init(self, old: i64) { self.old = old; } } fn main() { let a = new A(1); println(a.old); }",
            "main::A::old",
        ),
    ] {
        let f = Fixture::new(source);
        f.run(&["rename", selector, "updated"], 0);
        let after = fs::read_to_string(f.0.join("main.wi")).unwrap();
        assert!(after.contains("updated"));
        if source.contains("init(self, old") {
            assert!(after.contains("self.updated = old"));
        }
    }
}

#[test]
fn default_and_nested_method_renames() {
    let cases = [
        (
            "default interface method",
            "interface I { fn old(self) -> i64 { return 1; } } class A implements I {} class B implements I {} fn call(x: I) -> i64 { return x.old(); } fn main() {}",
            "main::I::old",
        ),
        (
            "nested method calls",
            "class A { pub fn old(self) -> A { return self; } } fn call(x: A) -> A { return x.old().old(); } fn main() {}",
            "main::A::old",
        ),
    ];
    for (label, source, selector) in cases {
        let f = Fixture::new(source);
        eprintln!("{label}");
        f.run(&["rename", selector, "renamed", "--dry-run"], 0);
        f.run(&["rename", selector, "renamed"], 0);
        assert!(
            !fs::read_to_string(f.0.join("main.wi"))
                .unwrap()
                .contains("old(")
        );
    }
}

#[test]
fn project_default_contract_uses_source_owner_selector() {
    let f = Fixture::new(
        "import api; import implementation; fn call(x: api::I) -> i64 { return x.old(); } fn main() { let a = new implementation::A(); println(call(a)); println(a.old()); }",
    );
    f.write("project.toml", "[willow]\nmanifest-version=1\n[project]\nname='rename_test'\nversion='0.1.0'\nentry='src/main.wi'\n");
    f.write(
        "api.wi",
        "pub interface I { fn old(self) -> i64 { return 7; } }",
    );
    f.write(
        "implementation.wi",
        "import api; pub class A implements api::I {}",
    );
    fs::create_dir(f.0.join("src")).unwrap();
    for file in ["main.wi", "api.wi", "implementation.wi"] {
        fs::rename(f.0.join(file), f.0.join("src").join(file)).unwrap();
    }
    let output = Command::new(env!("CARGO_BIN_EXE_willow"))
        .current_dir(&f.0)
        .args(["rename", "api::I::old", "renamed", "--format=json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        fs::read_to_string(f.0.join("src/api.wi"))
            .unwrap()
            .contains("fn renamed")
    );
    assert!(
        fs::read_to_string(f.0.join("src/main.wi"))
            .unwrap()
            .contains("a.renamed()")
    );
}

#[test]
fn member_rename_ignores_module_prefixes_and_unrelated_destinations() {
    for (name, extra) in [
        ("count", "class Pair { pub count: i64; }"),
        ("goals", "fn goals() -> i64 { return 0; }"),
        ("n", "fn unrelated() { let n = 1; println(n); }"),
        ("value", "fn unrelated(value: i64) { println(value); }"),
        ("Rating", "class Rating {}"),
        ("delta", ""),
    ] {
        for import in ["import elo::delta;", "import elo;"] {
            let source = format!(
                "{import} import team; {extra} fn main() {{ let t = new team::Team(2); println(t.elo); }}"
            );
            let f = Fixture::new(&source);
            f.write("elo.wi", "pub fn delta() -> i64 { return 1; }");
            f.write("team.wi", "pub class Team { pub elo: i64; }");
            let preview = f.run(&["rename", "team::Team::elo", name, "--dry-run"], 0);
            assert_eq!(preview["status"], "ok");
            assert_eq!(fs::read_to_string(f.0.join("main.wi")).unwrap(), source);
            f.run(&["rename", "team::Team::elo", name], 0);
            let after = fs::read_to_string(f.0.join("main.wi")).unwrap();
            assert!(after.contains(import), "{after}");
            assert!(after.contains(extra), "{after}");
            assert!(after.contains(&format!("t.{name}")), "{after}");
        }
    }
}

#[test]
fn member_rename_destination_respects_hierarchy_and_dispatch_scopes() {
    for (source, selector, reject) in [
        (
            "interface I { fn old(self) {} } class A implements I { pub fn next(self) {} } fn main() {}",
            "main::I::old",
            true,
        ),
        (
            "interface I { fn next(self); } interface J extends I { fn old(self); } fn main() {}",
            "main::J::old",
            true,
        ),
        (
            "open class A { pub old: i64; } class B extends A { pub next: i64; } fn main() {}",
            "main::A::old",
            true,
        ),
        (
            "open class A { pub next: i64; } class B extends A { pub old: i64; } fn main() {}",
            "main::B::old",
            true,
        ),
        (
            "open class Root {} class A extends Root { pub old: i64; } class B extends Root { pub next: i64; } fn main() {}",
            "main::A::old",
            false,
        ),
        (
            "interface I { fn old(self); fn next(self); } class A implements I { pub fn old(self) {} pub fn next(self) {} } fn main() {}",
            "main::I::old",
            true,
        ),
        (
            "class A { pub fn old(self) {} } class B { pub fn next(self) {} } fn main() {}",
            "main::A::old",
            false,
        ),
    ] {
        let f = Fixture::new(source);
        for dry in [true, false] {
            let mut args = vec!["rename", selector, "next"];
            if dry {
                args.push("--dry-run");
            }
            let result = f.run(&args, i32::from(reject));
            if reject {
                assert_eq!(result["location"]["path"], "main.wi", "{result}");
            }
            if reject || dry {
                assert_eq!(fs::read_to_string(f.0.join("main.wi")).unwrap(), source);
            }
        }
    }
}

#[test]
fn local_binding_rename_preserves_identity_and_previews() {
    for (label, source, selector, expected) in [
        (
            "closure capture",
            "fn main() { let old = 1; let f = |x: i64| { return x + old; }; println(f(2)); }",
            "old",
            "x + renamed",
        ),
        (
            "lambda parameter",
            "fn main() { let f = |old: i64| { return old + 1; }; println(f(2)); }",
            "old",
            "renamed + 1",
        ),
        (
            "match binding",
            "enum E { Some(i64), None } fn main() { let e = E::Some(1); match e { E::Some(old) => { println(old); }, E::None => {} }; }",
            "old",
            "println(renamed)",
        ),
        (
            "simple",
            "fn main() { let old = 1; println(old); }",
            "old",
            "println(renamed)",
        ),
        (
            "assignment",
            "fn main() { let mut old = 1; old = 2; println(old); }",
            "old",
            "renamed = 2",
        ),
        (
            "parameter",
            "fn f(old: i64) -> i64 { return old; } fn main() {}",
            "old",
            "return renamed",
        ),
        (
            "nested use",
            "fn main() { let old = 1; if true { println(old); } }",
            "old",
            "println(renamed)",
        ),
        (
            "unrelated destination",
            "fn other() { let renamed = 3; } fn main() { let old = 1; println(old); }",
            "old",
            "println(renamed)",
        ),
        (
            "same spelling field",
            "class A { pub old: i64; } fn main() { let old = 1; let a = new A(old); println(a.old); }",
            "main::main::old",
            "a.old",
        ),
        ("unused", "fn main() { let old = 1; }", "old", "let renamed"),
        (
            "string untouched",
            "fn main() { let old = 1; println(\"old\"); println(old); }",
            "old",
            "\"old\"",
        ),
        (
            "shadowed binding",
            "fn main() { let old = 1; if true { let old = 2; println(old); } println(old); }",
            "main.wi:1:17",
            "let old = 2; println(old)",
        ),
    ] {
        let f = Fixture::new(source);
        eprintln!("local rename: {label}");
        f.run(&["rename", selector, "renamed", "--dry-run"], 0);
        assert_eq!(fs::read_to_string(f.0.join("main.wi")).unwrap(), source);
        f.run(&["rename", selector, "renamed"], 0);
        let after = fs::read_to_string(f.0.join("main.wi")).unwrap();
        assert!(after.contains(expected), "{label}: {after}");
        assert!(after.contains("renamed"), "{label}: {after}");
    }
}

#[test]
fn rename_keywords_name_the_reserved_word_for_all_target_kinds() {
    for (source, selector) in [
        ("fn old() {} fn main() { old(); }", "old"),
        ("class A { pub old: i64; } fn main() {}", "main::A::old"),
        (
            "class A { pub fn old(self) {} } fn main() {}",
            "main::A::old",
        ),
        ("fn main() { let old = 1; println(old); }", "old"),
    ] {
        for keyword in ["if", "class", "return", "i64"] {
            let f = Fixture::new(source);
            let result = f.run(&["rename", selector, keyword], 1);
            assert!(
                result["message"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("'{keyword}' is a reserved keyword")),
                "{result}"
            );
            if keyword == "i64" {
                assert!(
                    result["message"]
                        .as_str()
                        .unwrap()
                        .contains("'i64' is a type name"),
                    "{result}"
                );
            }
            assert_eq!(fs::read_to_string(f.0.join("main.wi")).unwrap(), source);
        }
    }
}

#[test]
fn rename_to_output_function_names_for_all_target_kinds() {
    for (source, selector) in [
        ("fn old() {} fn main() { old(); }", "old"),
        (
            "class A { pub old: i64; } fn main() { let a = new A(1); std::io::println(a.old); }",
            "main::A::old",
        ),
        (
            "class A { pub fn old(self) {} } fn main() { new A().old(); }",
            "main::A::old",
        ),
        ("fn main() { let old = 1; std::io::println(old); }", "old"),
        (
            "fn main() { let old = |v: i64| v; std::io::println(old(1)); }",
            "old",
        ),
    ] {
        for name in ["print", "println"] {
            let f = Fixture::new(source);
            let result = f.run(&["rename", selector, name], 0);
            assert_eq!(result["result"]["validation"], "passed", "{result}");
            assert_eq!(
                fs::read_to_string(f.0.join("main.wi")).unwrap(),
                source.replace("old", name),
            );
        }
    }
}

const BUILTIN_NAMED_VEC: &str = "pub class Vec3 {
    pub x: f64;
    pub fn len(self) -> f64 { return self.x; }
    pub fn add(self, o: Vec3) -> Vec3 { return new Vec3(self.x + o.x); }
    pub fn unwrap(self) -> f64 { return self.x; }
    pub fn to_string(self) -> String { return \"v\" + self.x.to_string(); }
}
pub interface Sized { fn len(self) -> f64; }
pub class Box implements Sized { pub n: f64; pub fn len(self) -> f64 { return self.n; } }
pub fn min(a: f64, b: f64) -> f64 { if a < b { return a; } return b; }
pub fn max(a: f64, b: f64) -> f64 { if a > b { return a; } return b; }
";
const BUILTIN_NAMED_MAIN: &str = "import vec::{Vec3, Sized, Box, max, min};
import std::collections::{Array, Map};
fn size(s: Sized) -> f64 { return s.len(); }
fn main() {
    let items: Array<i64> = [1, 2, 3];
    let frozen = items.freeze();
    let words: Map<String, i64> = Map::new();
    words.insert(\"a\", 1);
    let s = \"abc\";
    let o: Option<i64> = Some(4);
    let rays = AtomicI64::new(0);
    rays.add(items.len() + frozen.len() + words.len() + s.len() + o.unwrap());
    let v = new Vec3(1.0).add(new Vec3(2.0));
    println(v.len() + v.unwrap() + size(new Box(2.0)) + max(1.0, 2.0) + min(1.0, 2.0));
    println(v.to_string() + items.len().to_string() + s.to_string());
    println(rays.load());
}
";

/// Builtin member calls (Array/FrozenArray/Map/String/Option/AtomicI64 and
/// primitive `to_string`) are proven non-targets, so user methods sharing their
/// spelling rename without touching builtin calls and the program still runs.
#[test]
fn user_methods_named_like_builtins_rename_without_touching_builtin_calls() {
    for (selector, old, new, edits) in [
        ("vec::Vec3::len", "len", "length", 2),
        ("vec::Vec3::add", "add", "plus", 2),
        ("vec::Vec3::unwrap", "unwrap", "value", 2),
        ("vec::Vec3::to_string", "to_string", "show", 2),
        ("vec::Sized::len", "len", "measure", 3),
        ("vec::Box::len", "len", "measure", 3),
    ] {
        let f = Fixture::new(BUILTIN_NAMED_MAIN);
        f.write("vec.wi", BUILTIN_NAMED_VEC);
        let preview = f.run(&["rename", selector, new, "--dry-run", "--diff"], 0);
        assert_eq!(preview["result"]["edits"], edits, "{selector}: {preview}");
        assert_eq!(
            fs::read_to_string(f.0.join("main.wi")).unwrap(),
            BUILTIN_NAMED_MAIN
        );
        let applied = f.run(&["rename", selector, new], 0);
        assert_eq!(applied["result"]["edits"], edits, "{selector}");
        assert_eq!(applied["result"]["validation"], "passed");
        let main = fs::read_to_string(f.0.join("main.wi")).unwrap();
        // Every builtin call keeps its spelling.
        for builtin in [
            "items.len()",
            "frozen.len()",
            "words.len()",
            "s.len()",
            "o.unwrap()",
            "rays.add(",
            "items.len().to_string()",
            "s.to_string()",
        ] {
            assert!(
                main.contains(builtin),
                "{selector}: {builtin} changed\n{main}"
            );
        }
        let changed = main.matches(&format!(".{new}(")).count()
            + fs::read_to_string(f.0.join("vec.wi"))
                .unwrap()
                .matches(&format!("fn {new}("))
                .count();
        assert_eq!(changed, edits, "{selector} {old}->{new}\n{main}");
        let output = Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(&f.0)
            .args(["run", "main.wi"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "11.0\nv3.03abc\n14\n",
            "{selector}"
        );
    }
}

#[test]
fn rename_collision_cites_conflicting_declaration_not_import() {
    let f = Fixture::new(BUILTIN_NAMED_MAIN);
    f.write("vec.wi", BUILTIN_NAMED_VEC);
    let result = f.run(&["rename", "vec::min", "max"], 1);
    assert_eq!(
        result["message"],
        "rename destination conflicts with an existing declaration at vec.wi:11:8"
    );
    assert_eq!(result["location"]["path"], "vec.wi");
    assert_eq!(
        (&result["location"]["line"], &result["location"]["column"]),
        (&11.into(), &8.into())
    );
    // A destination spelled only by builtin calls has no declaration to cite.
    let result = f.run(&["rename", "vec::min", "load"], 1);
    assert_eq!(
        result["message"],
        "rename destination already occurs in workspace at main.wi:16:18"
    );
    assert_eq!(
        fs::read_to_string(f.0.join("main.wi")).unwrap(),
        BUILTIN_NAMED_MAIN
    );
    assert_eq!(
        fs::read_to_string(f.0.join("vec.wi")).unwrap(),
        BUILTIN_NAMED_VEC
    );
}

#[test]
fn rename_dry_run_reports_counts_with_singular_and_plural_nouns() {
    let f = Fixture::new("fn value() -> i64 { return 1; } fn main() { println(value()); }");
    let preview = f.run(&["rename", "value", "answer", "--dry-run", "--diff"], 0);
    assert_eq!(preview["result"]["files"], 1);
    assert_eq!(preview["result"]["references"], 1);
    let text = f.human(&["rename", "value", "answer", "--dry-run"], 0);
    assert_eq!(
        text,
        "1 file / 2 edits (1 declaration, 1 reference) / 0 collisions / 0 unresolved\n"
    );
    let summary = f.run(&["rename", "value", "answer", "--dry-run"], 0);
    assert_eq!(
        summary["result"],
        serde_json::json!({"files":1,"edits":2,"declarations":1,"references":1,"collisions":0,"unresolved":0})
    );
    let text = f.human(&["rename", "value", "answer", "--dry-run", "--diff"], 0);
    assert!(text.contains("-fn value()"), "{text}");
    assert!(text.contains("+fn answer()"), "{text}");
    assert!(text.ends_with(
        "1 file / 2 edits (1 declaration, 1 reference) / 0 collisions / 0 unresolved\n"
    ));
    let text = f.human(&["rename", "value", "answer"], 0);
    assert!(
        text.starts_with("Renamed value -> answer\n1 file changed\n2 edits (1 declaration, 1 reference)\nValidation: passed"),
        "{text}"
    );
    let f = Fixture::new(BUILTIN_NAMED_MAIN);
    f.write("vec.wi", BUILTIN_NAMED_VEC);
    let text = f.human(
        &[
            "rename",
            "vec::Sized::len",
            "measure",
            "--dry-run",
            "--diff",
        ],
        0,
    );
    assert!(
        text.ends_with(
            "2 files / 3 edits (2 declarations, 1 reference) / 0 collisions / 0 unresolved\n"
        ),
        "{text}"
    );
}

#[test]
fn free_function_named_like_builtin_method_renames_past_builtin_calls() {
    let source = "import std::collections::Array;\nfn len(x: i64) -> i64 { return x + 1; }\nfn main() { let items: Array<i64> = [1]; println(len(items.len()) + \"ab\".len()); }";
    let f = Fixture::new(source);
    let applied = f.run(&["rename", "len", "size"], 0);
    assert_eq!(applied["result"]["edits"], 2);
    let main = fs::read_to_string(f.0.join("main.wi")).unwrap();
    assert!(main.contains("fn size(x: i64)"), "{main}");
    assert!(
        main.contains("println(size(items.len()) + \"ab\".len())"),
        "{main}"
    );
}

/// Deeply nested builtin calls in arguments, and builtin calls chained on a
/// user-method result, are each classified once without rescanning arguments.
#[test]
fn nested_builtin_arguments_and_chains_are_proven_non_targets() {
    for depth in [1usize, 16, 64] {
        let nested = format!("{}0{}", "rays.add(".repeat(depth), ")".repeat(depth));
        let source = format!(
            "class P {{ pub n: i64; pub fn add(self, x: i64) -> i64 {{ return self.n + x; }} }}\nfn main() {{ let rays = AtomicI64::new(0); let p = new P(1); println(p.add({nested}).to_string() + p.add(1).to_string().len().to_string()); }}"
        );
        let f = Fixture::new(&source);
        let applied = f.run(&["rename", "main::P::add", "plus"], 0);
        assert_eq!(applied["result"]["edits"], 3, "depth={depth}");
        let main = fs::read_to_string(f.0.join("main.wi")).unwrap();
        assert_eq!(main.matches("rays.add(").count(), depth, "{main}");
        assert_eq!(main.matches("p.plus(").count(), 2, "{main}");
    }
}

#[test]
fn referenced_constant_rename_preserves_aliases_and_shadowed_locals() {
    let source = "import helper; import helper::{value, value as v}; fn main() { println(value + helper::value + v); if true { let value = 9; println(value); } }";
    let f = Fixture::new(source);
    f.write("helper.wi", "pub const value: i64 = 7;");
    let preview = f.run(
        &["rename", "helper::value", "answer", "--dry-run", "--diff"],
        0,
    );
    assert_eq!(preview["result"]["changes"].as_array().unwrap().len(), 2);
    assert_eq!(fs::read_to_string(f.0.join("main.wi")).unwrap(), source);
    let applied = f.run(&["rename", "helper::value", "answer"], 0);
    assert_eq!(applied["result"]["validation"], "passed");
    assert_eq!(applied["result"]["files_changed"], 2);
    assert_eq!(
        fs::read_to_string(f.0.join("helper.wi")).unwrap(),
        "pub const answer: i64 = 7;"
    );
    assert_eq!(
        fs::read_to_string(f.0.join("main.wi")).unwrap(),
        "import helper; import helper::{answer, answer as v}; fn main() { println(answer + helper::answer + v); if true { let value = 9; println(value); } }"
    );
    f.run(&["refs", "helper::answer"], 0);
}

#[test]
fn repeated_import_path_and_item_rename_keeps_module_qualifier() {
    let source =
        "import value::value; import value::{value as v}; fn main() { println(value + v); }";
    let f = Fixture::new(source);
    f.write("value.wi", "pub const value: i64 = 7;");
    f.run(&["rename", "value::value", "answer", "--dry-run"], 0);
    assert_eq!(fs::read_to_string(f.0.join("main.wi")).unwrap(), source);
    let applied = f.run(&["rename", "value::value", "answer"], 0);
    assert_eq!(applied["result"]["validation"], "passed");
    assert_eq!(
        fs::read_to_string(f.0.join("value.wi")).unwrap(),
        "pub const answer: i64 = 7;"
    );
    assert_eq!(
        fs::read_to_string(f.0.join("main.wi")).unwrap(),
        "import value::answer; import value::{answer as v}; fn main() { println(answer + v); }"
    );
}

#[test]
fn refs_and_rename_share_canonical_ids_across_import_order() {
    let fixture = Fixture::new("");
    fixture.write("base.wi", "pub class Parcel { pub fn read(self) -> i64 { return 42; } } pub fn value() -> i64 { return 42; }");
    let mut previous = None;
    for imports in [
        "import base as proto; import base::Parcel; import base::value as answer;",
        "import base::value as answer; import base::Parcel; import base as proto;",
        "import base as another; import base::Parcel; import base::value as answer; import base as proto;",
    ] {
        fixture.write("main.wi", &format!("{imports} fn main() {{ println(new Parcel().read()); println(proto::value()); println(answer()); }}"));
        let mut ids = Vec::new();
        for (selector, new_name) in [
            ("base::value", "renamed_value"),
            ("base::Parcel::read", "renamed_read"),
        ] {
            let refs = fixture.run(&["refs", selector], 0);
            let rename = fixture.run(&["rename", selector, new_name, "--dry-run", "--diff"], 0);
            let id = refs["result"]["selected"]["id"].clone();
            assert!(id.is_string(), "{refs}");
            assert_eq!(rename["result"]["selected"]["id"], id, "{rename}");
            ids.push(id);
        }
        if let Some(previous) = &previous {
            assert_eq!(&ids, previous);
        }
        previous = Some(ids);
    }
    let applied = fixture.run(&["rename", "base::value", "renamed_value"], 0);
    assert_eq!(applied["result"]["selected"]["id"], previous.unwrap()[0]);
}

#[test]
fn rename_summary_modes_scale_and_preserve_sources() {
    for references in [0, 1, 8, 32] {
        let source = format!(
            "fn value() {{}}\nfn main() {{ {} }}\n",
            "value(); ".repeat(references)
        );
        let f = Fixture::new(&source);
        let expected = serde_json::json!({
            "files":1,
            "edits":references + 1,
            "declarations":1,
            "references":references,
            "collisions":0,
            "unresolved":0
        });
        for extra in [vec![], vec!["--verbose"], vec!["--diff"]] {
            let mut args = vec!["rename", "value", "answer", "--dry-run"];
            args.extend(extra);
            let result = f.run(&args, 0);
            for key in [
                "files",
                "edits",
                "declarations",
                "references",
                "collisions",
                "unresolved",
            ] {
                assert_eq!(result["result"][key], expected[key]);
            }
            if args.contains(&"--diff") {
                let diff = result["result"]["changes"][0]["diff"].as_str().unwrap();
                assert!(diff.contains("--- a/main.wi"), "{diff}");
                assert!(diff.contains("+++ b/main.wi"), "{diff}");
                assert!(diff.contains("@@"), "{diff}");
            } else {
                assert_eq!(result["result"], expected);
            }
            assert_eq!(fs::read_to_string(f.0.join("main.wi")).unwrap(), source);
            assert!(!f.0.join(".willow-edits").exists());
        }
        let out = Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(&f.0)
            .args([
                "rename",
                "value",
                "answer",
                "--dry-run",
                "--source",
                "main.wi",
                "--format=ndjson",
            ])
            .output()
            .unwrap();
        assert!(out.status.success());
        let text = String::from_utf8(out.stdout).unwrap();
        assert_eq!(text.lines().count(), 1);
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap()["result"],
            expected
        );
    }
}

#[test]
fn rename_diff_option_validation_and_help() {
    let f = Fixture::new("fn value() {} fn main() { value(); }");
    for args in [
        vec!["rename", "value", "answer", "--diff"],
        vec!["rename", "value", "answer", "--dry-run", "--diff", "--diff"],
        vec!["rename", "value", "answer", "--dry-run", "--diff=true"],
        vec!["refs", "value", "--diff"],
    ] {
        assert_eq!(f.run(&args, 2)["status"], "invalid-arguments");
    }
    let out = Command::new(env!("CARGO_BIN_EXE_willow"))
        .arg("--help")
        .output()
        .unwrap();
    let help = String::from_utf8(out.stdout).unwrap();
    assert!(help.contains("--dry-run [--diff]"), "{help}");
    assert!(
        help.contains("files / edits (declarations, references) / collisions / unresolved"),
        "{help}"
    );
}

#[test]
fn rename_to_contextual_open_for_all_target_kinds() {
    for (source, selector) in [
        ("fn old() {} fn main() { old(); }", "old"),
        ("class A { pub old: i64; } fn main() {}", "main::A::old"),
        (
            "class A { pub fn old(self) {} } fn main() {}",
            "main::A::old",
        ),
        ("fn main() { let old = 1; println(old); }", "old"),
    ] {
        let f = Fixture::new(source);
        let result = f.run(&["rename", selector, "open"], 0);
        assert_eq!(result["result"]["validation"], "passed");
        let after = fs::read_to_string(f.0.join("main.wi")).unwrap();
        assert_eq!(after, source.replace("old", "open"));
    }
}

#[test]
fn type_parameter_selectors_positions_refs_and_atomic_rename() {
    let source = include_str!("../example/semantic_type_parameters.wi");
    for (owner, parameter, count) in [
        ("fold", "T", 3),
        ("fold", "A", 4),
        ("TopK", "T", 4),
        ("unused", "T", 2),
    ] {
        let f = Fixture::new(source);
        let selector = format!("main::{owner}::{parameter}");
        let refs = f.run(&["refs", &selector, "--all", "--kind", "type-parameter"], 0);
        assert_eq!(refs["result"]["total"], count, "{refs}");
        let selected = &refs["result"]["selected"];
        assert_eq!(selected["kind"], "type-parameter");
        let positions = std::iter::once(&selected["location"]).chain(
            refs["result"]["references"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| &r["location"]),
        );
        for location in positions {
            let position = format!("main.wi:{}:{}", location["line"], location["column"]);
            let at = f.run(&["symbol", &position], 0);
            assert_eq!(at["result"]["selected"]["id"], selected["id"], "{at}");
            assert_eq!(at["result"]["selected"]["selector"], selector);
        }
        let preview = f.run(&["rename", &selector, "Element", "--dry-run", "--diff"], 0);
        assert_eq!(preview["result"]["declarations_updated"], 1);
        assert_eq!(preview["result"]["references_updated"], count);
        assert_eq!(fs::read_to_string(f.0.join("main.wi")).unwrap(), source);
        let applied = f.run(&["rename", &selector, "Element"], 0);
        assert_eq!(applied["result"]["validation"], "passed");
        assert_eq!(applied["result"]["edits"], count + 1);
        let new_selector = format!("main::{owner}::Element");
        assert_eq!(f.run(&["refs", &new_selector], 0)["result"]["total"], count);
        let changed = fs::read_to_string(f.0.join("main.wi")).unwrap();
        assert!(changed.contains("TopK<String>(\"T\")"));
        assert!(changed.contains("// willow symbol semantic_type_parameters::fold::T"));
        for other in ["fold", "TopK", "unused"] {
            if other != owner {
                f.run(&["symbol", &format!("main::{other}::T")], 0);
            }
        }
    }
}

#[test]
fn type_parameter_rename_rejects_capture_without_changing_files() {
    let source = "import helper::Remote as Alias;\nclass Local {}\ninterface Contract {}\nenum Choice { One }\nfn fold<T, A>(value: T, acc: A) -> T { let item: Alias = new Alias(); return value; }\nclass TopK<T, A> { pub value: T; }\nfn main() {}\n";
    for selector in ["main::fold::T", "main::TopK::T"] {
        for name in [
            "A", "Local", "Contract", "Choice", "Alias", "Array", "String", "void", "i64", "if",
            "T",
        ] {
            let f = Fixture::new(source);
            f.write("helper.wi", "pub class Remote {}");
            let rejected = f.run(&["rename", selector, name, "--dry-run"], 1);
            assert_eq!(rejected["status"], "error", "{rejected}");
            assert!(
                rejected["message"]
                    .as_str()
                    .is_some_and(|s| s.contains("conflict")
                        || s.contains("capture")
                        || s.contains("keyword")
                        || s.contains("no effect")),
                "{rejected}"
            );
            assert_eq!(fs::read_to_string(f.0.join("main.wi")).unwrap(), source);
            assert!(!f.0.join(".willow-edits/active").exists());
        }
    }
}

#[test]
fn type_parameter_cross_module_unicode_and_unused_binders() {
    let f = Fixture::new("import util; fn main() { println(util::identity(1)); }");
    let source = "/* 型 */ pub fn identity<T>(value: T) -> T { return value; }\npub class Empty<T> {}\npub fn unused<T>() {}\n";
    f.write("util.wi", source);
    for (owner, count) in [("identity", 2), ("Empty", 0), ("unused", 0)] {
        let selector = format!("util::{owner}::T");
        let refs = f.run(&["refs", &selector], 0);
        assert_eq!(refs["result"]["total"], count, "{refs}");
        let location = &refs["result"]["selected"]["location"];
        let position = format!("util.wi:{}:{}", location["line"], location["column"]);
        let result = f.run(&["rename", &position, "Element"], 0);
        assert_eq!(result["result"]["edits"], count + 1);
        f.run(&["symbol", &format!("util::{owner}::Element")], 0);
    }
    assert_eq!(
        fs::read_to_string(f.0.join("main.wi")).unwrap(),
        "import util; fn main() { println(util::identity(1)); }"
    );
}

#[test]
fn type_parameter_enum_interface_and_scope_isolation() {
    let source = "enum Maybe<T> { Some(T), None }\ninterface Reader<T> { fn get(self) -> T; }\nfn f<T>(x: T) -> T { return x; }\nfn g<Element>(x: Element) -> Element { return x; }\nfn main() {}\n";
    let f = Fixture::new(source);
    for owner in ["Maybe", "Reader", "f"] {
        let result = f.run(&["rename", &format!("main::{owner}::T"), "Element"], 0);
        assert_eq!(result["result"]["validation"], "passed");
    }
    f.run(&["refs", "main::g::Element"], 0);
}

#[test]
fn type_parameter_rename_work_scales_with_source_uses() {
    for n in [8, 32, 128] {
        let args = (0..n)
            .map(|i| format!("x{i}: T"))
            .collect::<Vec<_>>()
            .join(", ");
        let source = format!("fn f<T>({args}) {{}} fn main() {{}}");
        let f = Fixture::new(&source);
        let preview = f.run(
            &["rename", "main::f::T", "Element", "--dry-run", "--diff"],
            0,
        );
        assert_eq!(preview["result"]["edits"], n + 1, "{preview}");
        assert_eq!(
            preview["result"]["work"]["references_visited"], n,
            "{preview}"
        );
        assert_eq!(preview["result"]["declarations_updated"], 1);
        println!(
            "type_parameter uses={n} patches={} reference_visits={n}",
            n + 1
        );
    }
}

#[test]
fn type_parameter_constraints_interfaces_and_explicit_arguments() {
    let source = "interface Reader<R> { fn read(self) -> R; }\nclass Child<T> implements Reader<T> { pub value: T; pub fn read(self) -> T { return self.value; } pub fn get(self) -> T where T: i64 | f64 { let value: T = self.value; return identity<T>(value); } }\nfn identity<T>(value: T) -> T { return value; }\nfn main() { println(new Child<i64>(7).get()); }\n";
    let f = Fixture::new(source);
    let refs = f.run(&["refs", "main::Child::T"], 0);
    assert_eq!(refs["result"]["total"], 7, "{refs}");
    for reference in refs["result"]["references"].as_array().unwrap() {
        let l = &reference["location"];
        let position = format!("main.wi:{}:{}", l["line"], l["column"]);
        assert_eq!(
            f.run(&["symbol", &position], 0)["result"]["selected"]["id"],
            refs["result"]["selected"]["id"]
        );
    }
    let result = f.run(&["rename", "main::Child::T", "Element"], 0);
    assert_eq!(result["result"]["edits"], 8);
    let changed = fs::read_to_string(f.0.join("main.wi")).unwrap();
    assert!(changed.contains("where Element: i64 | f64"));
    assert!(changed.contains("identity<Element>(value)"));
    assert!(changed.contains("fn identity<T>"));
}

#[test]
fn qualified_new_constructor_references_preserve_module_and_alias_tokens() {
    for (import, call, token, declaration) in [
        (
            "import model;",
            "model::User(1)",
            "User",
            "pub class User { pub score: i64; }",
        ),
        (
            "import model;",
            "model::User<i64>(1)",
            "User",
            "pub class User<T> { pub score: T; }",
        ),
        (
            "import model as m;",
            "m::User<i64>(1)",
            "User",
            "pub class User<T> { pub score: T; }",
        ),
        (
            "import model as m;",
            "m::User(1)",
            "User",
            "pub class User { pub score: i64; }",
        ),
        (
            "import model::User as U;",
            "U(1)",
            "U",
            "pub class User { pub score: i64; }",
        ),
    ] {
        let source = format!("{import} fn main() {{ println(new {call}.score); }}");
        let f = Fixture::new(&source);
        f.write("model.wi", declaration);
        let result = f.run(&["refs", "model::User"], 0);
        let expected_start = source.find(call).unwrap() + call.find(token).unwrap();
        let references = result["result"]["references"].as_array().unwrap();
        assert!(
            references
                .iter()
                .any(|r| r["location"]["start"] == expected_start),
            "{source}: {result}"
        );
        let result = f.run(&["rename", "model::User", "Person"], 0);
        assert_eq!(result["result"]["validation"], "passed");
        assert_eq!(
            fs::read_to_string(f.0.join("main.wi")).unwrap(),
            source.replace("User", "Person")
        );
        assert!(
            fs::read_to_string(f.0.join("model.wi"))
                .unwrap()
                .contains("class Person")
        );
    }
}

#[test]
fn nominal_type_rename_source_forms() {
    for (source, kind) in [
        (
            "class Old {} fn main() { let item: Old = new Old(); }",
            "class",
        ),
        (
            "class Old {} fn identity(value: Old) -> Old { return value; } fn main() { identity(new Old()); }",
            "class",
        ),
        (
            "class Old {} class Holder { pub item: Old; } fn main() { new Holder(new Old()); }",
            "class",
        ),
        (
            "class Old<T> { pub item: T; } fn main() { let item: Old<i64> = new Old<i64>(1); }",
            "class",
        ),
        (
            "class Old {} class Holder<T> { pub item: T; } fn main() { new Holder<Old>(new Old()); }",
            "class",
        ),
        (
            "class Old { pub static fn value() -> i64 { return 1; } } fn main() { println(Old::value()); }",
            "class",
        ),
        (
            "class Old {} fn identity<T>(item: T) -> T { return item; } fn main() { identity<Old>(new Old()); }",
            "class",
        ),
        (
            "class Old {} fn main() { let f = |item: Old| item; f(new Old()); }",
            "class",
        ),
        (
            "class Old<T> {} fn unused<T>(item: Old<T>) -> Old<T> { return item; } fn main() {}",
            "class",
        ),
        (
            "enum Old { One, Two(i64) } fn main() { let item: Old = Old::Two(1); println(match item { Old::One => 0, Old::Two(n) => n }); }",
            "enum",
        ),
        (
            "enum Old<T> { One(T), None } fn main() { let item: Old<i64> = Old::One(1); println(match item { Old::One(n) => n, Old::None => 0 }); }",
            "enum",
        ),
        (
            "interface Old { fn value(self) -> i64; } class A implements Old { pub fn value(self) -> i64 { return 1; } } fn read(item: Old) -> i64 { return item.value(); } fn main() { println(read(new A())); }",
            "interface",
        ),
        (
            "interface Old<T> { fn value(self) -> T; } class A implements Old<i64> { pub fn value(self) -> i64 { return 1; } } fn main() {}",
            "interface",
        ),
        (
            "class Old {} class Other {} fn main() { let Old = 1; println(Old); new Old(); }",
            "class",
        ),
    ] {
        let f = Fixture::new(source);
        let refs = f.run(&["refs", "main::Old", "--kind", kind, "--all"], 0);
        let location = &refs["result"]["selected"]["location"];
        let position = format!("main.wi:{}:{}", location["line"], location["column"]);
        let preview = f.run(&["rename", &position, "Renamed", "--dry-run", "--diff"], 0);
        assert_eq!(
            preview["result"]["declarations_updated"], 1,
            "{source}: {preview}"
        );
        assert_eq!(fs::read_to_string(f.0.join("main.wi")).unwrap(), source);
        let result = f.run(&["rename", "main::Old", "Renamed", "--kind", kind], 0);
        assert_eq!(
            result["result"]["validation"], "passed",
            "{source}: {result}"
        );
        let expected = if source.contains("let Old") {
            source
                .replace("class Old", "class Renamed")
                .replace("new Old", "new Renamed")
        } else {
            source.replace("Old", "Renamed")
        };
        assert_eq!(fs::read_to_string(f.0.join("main.wi")).unwrap(), expected);
        f.run(&["refs", "main::Renamed", "--kind", kind], 0);
    }
}

#[test]
fn nominal_type_rename_imports_and_aliases() {
    for (declaration, usage) in [
        ("pub class Old {}", "let item: TYPE = new TYPE();"),
        (
            "pub class Old<T> { pub item: T; }",
            "let item: TYPE<i64> = new TYPE<i64>(1);",
        ),
        (
            "pub enum Old<T> { One(T), None }",
            "let item: TYPE<i64> = TYPE::One(1); println(match item { TYPE::One(n) => n, TYPE::None => 0 });",
        ),
        (
            "pub enum Old { One, Two }",
            "let item: TYPE = TYPE::One; println(match item { TYPE::One => 1, TYPE::Two => 2 });",
        ),
        ("pub interface Old { fn read(self) -> i64; }", ""),
    ] {
        for (import, spelling) in [
            ("import model;", "model::Old"),
            ("import model as m;", "m::Old"),
            ("import model::Old;", "Old"),
            ("import model::{Old};", "Old"),
            ("import model::Old as Alias;", "Alias"),
            ("import model::Old as Old;", "Old"),
        ] {
            let source = if declaration.contains("interface") {
                format!(
                    "{import} class A implements {spelling} {{ pub fn read(self) -> i64 {{ return 1; }} }} fn accept(item: {spelling}) -> i64 {{ return item.read(); }} fn main() {{ println(accept(new A())); }}"
                )
            } else {
                format!(
                    "{import} fn main() {{ {} }}",
                    usage.replace("TYPE", spelling)
                )
            };
            let f = Fixture::new(&source);
            f.write("model.wi", declaration);
            let result = f.run(&["rename", "model::Old", "Renamed"], 0);
            assert_eq!(result["result"]["validation"], "passed");
            let expected = if import.contains(" as ") && !import.contains(" as m;") {
                source.replacen("model::Old", "model::Renamed", 1)
            } else {
                source.replace("Old", "Renamed")
            };
            assert_eq!(fs::read_to_string(f.0.join("main.wi")).unwrap(), expected);
            assert_eq!(
                fs::read_to_string(f.0.join("model.wi")).unwrap(),
                declaration.replace("Old", "Renamed")
            );
        }
    }
}

#[test]
fn nominal_type_rename_rejects_collisions_and_keywords_atomically() {
    for declaration in ["class Old {}", "enum Old { One }", "interface Old {}"] {
        for destination in [
            "Taken",
            "Other",
            "Contract",
            "Alias",
            "T",
            "String",
            "Array",
            "void",
            "i64",
            "if",
            "Old",
            "invalid-name",
        ] {
            let source = format!(
                "import model::Remote as Alias; {declaration} class Taken {{}} enum Other {{ One }} interface Contract {{}} fn identity<T>(x: T) -> T {{ return x; }} fn main() {{}}"
            );
            let f = Fixture::new(&source);
            f.write("model.wi", "pub class Remote {}");
            f.run(&["rename", "main::Old", destination, "--dry-run"], 1);
            f.run(&["rename", "main::Old", destination], 1);
            assert_eq!(fs::read_to_string(f.0.join("main.wi")).unwrap(), source);
            assert_eq!(
                fs::read_to_string(f.0.join("model.wi")).unwrap(),
                "pub class Remote {}"
            );
            assert!(!f.0.join(".willow-edits/active").exists());
        }
    }
}

#[test]
fn nominal_type_rename_work_scales_with_references() {
    for n in [8, 32, 128] {
        let source = format!("class Old {{}} fn main() {{ {} }}", "new Old(); ".repeat(n));
        let f = Fixture::new(&source);
        let preview = f.run(
            &["rename", "main::Old", "Renamed", "--dry-run", "--diff"],
            0,
        );
        assert_eq!(preview["result"]["edits"], n + 1);
        assert_eq!(preview["result"]["work"]["references_visited"], n);
        println!("nominal references={n} edits={} visits={n}", n + 1);
    }
}

#[test]
fn nominal_type_rename_preserves_executable_output() {
    let f = Fixture::new("");
    fs::create_dir(f.0.join("src")).unwrap();
    f.write(
        "src/main.wi",
        include_str!("../example/rename_nominal_types.wi"),
    );
    f.write("project.toml", "[willow]\nmanifest-version=1\n[project]\nname='nominal_rename'\nversion='0.1.0'\nentry='src/main.wi'\n");
    let run = || {
        let output = Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(&f.0)
            .args(["run", "."])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };
    let before = run();
    assert_eq!(String::from_utf8_lossy(&before).trim(), "10");
    for (old, new) in [
        ("Parcel", "Package"),
        ("Delivery", "Shipment"),
        ("Readable", "Reader"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(&f.0)
            .args([
                "rename",
                &format!("main::{old}"),
                new,
                "--project-dir",
                ".",
                "--format=json",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["result"]["validation"], "passed");
    }
    assert_eq!(run(), before);
}

#[test]
fn nominal_type_rename_repeated_module_names_and_scope_isolation() {
    for import in [
        "import Old::Old;",
        "import Old::{Old};",
        "import Old::Old as Alias;",
        "import Old::Old as Old;",
    ] {
        let spelling = if import.contains("Alias") {
            "Alias"
        } else {
            "Old"
        };
        let source =
            format!("{import} import other; fn main() {{ new {spelling}(); new other::Old(); }}");
        let f = Fixture::new(&source);
        f.write("Old.wi", "pub class Old {}");
        f.write("other.wi", "pub class Old {}");
        f.run(&["rename", "Old::Old", "Renamed"], 0);
        let expected = match import {
            "import Old::Old;" => source
                .replace("Old::Old", "Old::Renamed")
                .replace("new Old()", "new Renamed()"),
            "import Old::{Old};" => source
                .replace("Old::{Old}", "Old::{Renamed}")
                .replace("new Old()", "new Renamed()"),
            _ => source.replace("Old::Old", "Old::Renamed"),
        };
        assert_eq!(fs::read_to_string(f.0.join("main.wi")).unwrap(), expected);
        assert_eq!(
            fs::read_to_string(f.0.join("other.wi")).unwrap(),
            "pub class Old {}"
        );
    }
}

#[test]
fn nominal_type_rename_inheritance_static_fields_and_trivia() {
    for source in [
        "open class Old {} class Child extends Old {} fn main() { new Child(); }",
        "interface Old { fn value(self) -> i64; } interface Child extends Old {} fn main() {}",
        "class Old { pub static value: i64 = 7; } fn main() { println(Old::value); }",
        "/* 日本語 Old */\r\nclass Old {}\r\nfn main() { new Old(); println(\"Old\"); }\r\n",
    ] {
        let f = Fixture::new(source);
        f.run(&["rename", "main::Old", "Renamed"], 0);
        let expected = source
            .replace("Old", "Renamed")
            .replace("日本語 Renamed", "日本語 Old")
            .replace("\"Renamed\"", "\"Old\"");
        assert_eq!(fs::read_to_string(f.0.join("main.wi")).unwrap(), expected);
    }
}

#[test]
fn nominal_type_rename_alias_work_scales_without_editing_uses() {
    for n in [8, 32, 128] {
        let source = format!(
            "import model::Old as Old; fn main() {{ {} }}",
            "new Old<i64>(1); ".repeat(n)
        );
        let f = Fixture::new(&source);
        f.write("model.wi", "pub class Old<T> { pub value: T; }");
        let preview = f.run(
            &["rename", "model::Old", "Renamed", "--dry-run", "--diff"],
            0,
        );
        assert_eq!(preview["result"]["edits"], 2, "{preview}");
        assert_eq!(
            preview["result"]["work"]["references_visited"],
            n + 1,
            "{preview}"
        );
        println!(
            "nominal alias references={} edits=2 visits={}",
            n + 1,
            n + 1
        );
    }
}

#[test]
fn nominal_type_rename_qualified_repeated_tokens() {
    for (declaration, source, expected) in [
        (
            "pub class Old<T> { pub value: T; pub static fn Old() -> i64 { return 1; } }",
            "import Old; fn main() { let item: Old::Old<i64> = new Old::Old<i64>(Old::Old<i64>::Old()); println(item.value); }",
            "import Old; fn main() { let item: Old::Renamed<i64> = new Old::Renamed<i64>(Old::Renamed<i64>::Old()); println(item.value); }",
        ),
        (
            "pub class Old { pub value: i64; pub static fn Old() -> i64 { return 1; } }",
            "import Old; fn main() { let item: Old::Old = new Old::Old(Old::Old::Old()); println(item.value); }",
            "import Old; fn main() { let item: Old::Renamed = new Old::Renamed(Old::Renamed::Old()); println(item.value); }",
        ),
        (
            "pub enum Old { Old(i64), Empty }",
            "import Old; fn main() { let item: Old::Old = Old::Old::Old(1); println(match item { Old::Old::Old(n) => n, Old::Old::Empty => 0 }); }",
            "import Old; fn main() { let item: Old::Renamed = Old::Renamed::Old(1); println(match item { Old::Renamed::Old(n) => n, Old::Renamed::Empty => 0 }); }",
        ),
        (
            "pub interface Old { fn read(self) -> i64; }",
            "import Old; class A implements Old::Old { pub fn read(self) -> i64 { return 1; } } fn read(item: Old::Old) -> i64 { return item.read(); } fn main() { println(read(new A())); }",
            "import Old; class A implements Old::Renamed { pub fn read(self) -> i64 { return 1; } } fn read(item: Old::Renamed) -> i64 { return item.read(); } fn main() { println(read(new A())); }",
        ),
    ] {
        let f = Fixture::new(source);
        f.write("Old.wi", declaration);
        let kind = declaration.split_whitespace().nth(1).unwrap();
        f.run(&["rename", "Old::Old", "Renamed", "--kind", kind], 0);
        assert_eq!(fs::read_to_string(f.0.join("main.wi")).unwrap(), expected);
        assert_eq!(
            fs::read_to_string(f.0.join("Old.wi")).unwrap(),
            declaration.replacen(" Old", " Renamed", 1)
        );
    }
}

#[test]
fn nominal_type_rename_class_patterns_preserve_aliases() {
    for (import, name) in [
        ("import model::Old;", "Old"),
        ("import model::Old as Alias;", "Alias"),
    ] {
        let source = format!(
            "{import} import model::Reader; fn read(value: Reader) -> i64 {{ return match value {{ {name}(item) => item.read(), _ => 0 }}; }} fn main() {{ println(read(new {name}())); }}"
        );
        let f = Fixture::new(&source);
        f.write("model.wi", "pub interface Reader { fn read(self) -> i64; } pub class Old implements Reader { pub fn read(self) -> i64 { return 7; } }");
        f.run(&["rename", "model::Old", "Renamed"], 0);
        assert_eq!(
            fs::read_to_string(f.0.join("main.wi")).unwrap(),
            source.replace("Old", "Renamed")
        );
    }
}

/// The checker resolves bare fields and method calls in separate namespaces,
/// including callable fields: parentheses explicitly select the field value.
#[test]
fn member_namespace_rename_preserves_check_and_execution() {
    let cases = [
        (
            "instance reads and writes",
            "class A { pub value_field: i64; pub init(self) { self.value_field = 3; } pub fn value_method(self) -> i64 { self.value_field } } fn main() { let a = new A(); a.value_field = 4; println(a.value_field); println(a.value_method()); }",
            "A",
            "A",
            "4\n4\n",
        ),
        (
            "callable fn field and method with different signatures",
            "fn inc(x: i64) -> i64 { x + 1 } class A { pub value_field: fn(i64) -> i64; pub fn value_method(self) -> i64 { (self.value_field)(3) } } fn main() { let a = new A(inc); println((a.value_field)(2)); println(a.value_method()); }",
            "A",
            "A",
            "3\n4\n",
        ),
        (
            "capturing callable field",
            "class A { pub value_field: fn(i64) -> i64; pub fn value_method(self, x: i64) -> i64 { (self.value_field)(x) + 10 } } fn main() { let offset = 2; let a = new A(|x: i64| x + offset); let f = a.value_field; println(f(1)); println(a.value_method(1)); }",
            "A",
            "A",
            "3\n13\n",
        ),
        (
            "static field and static method",
            "class A { pub static mut value_field: i64 = 3; pub static fn value_method() -> i64 { A::value_field } } fn main() { A::value_field = 4; println(A::value_field); println(A::value_method()); }",
            "A",
            "A",
            "4\n4\n",
        ),
        (
            "static field and instance method",
            "class A { pub static value_field: i64 = 3; pub fn value_method(self) -> i64 { A::value_field + 1 } } fn main() { println(A::value_field); println(new A().value_method()); }",
            "A",
            "A",
            "3\n4\n",
        ),
        (
            "instance field and static method",
            "class A { pub value_field: i64; pub static fn value_method() -> i64 { 4 } } fn main() { println(new A(3).value_field); println(A::value_method()); }",
            "A",
            "A",
            "3\n4\n",
        ),
        (
            "inherited field and descendant method",
            "open class A { pub value_field: i64; pub init(self) { self.value_field = 3; } } class B extends A { pub init(self) { super.init(); } pub fn value_method(self) -> i64 { self.value_field + 1 } } fn main() { let b = new B(); println(b.value_field); println(b.value_method()); }",
            "A",
            "B",
            "3\n4\n",
        ),
        (
            "inherited method and descendant field",
            "open class A { pub fn value_method(self) -> i64 { 4 } } class B extends A { pub value_field: i64; pub init(self) { super.init(); self.value_field = 3; } } fn main() { let b = new B(); println(b.value_field); println(b.value_method()); }",
            "B",
            "A",
            "3\n4\n",
        ),
        (
            "interface dispatch family and callable field",
            "interface I { fn value_method(self) -> i64; } class A implements I { pub value_field: fn() -> i64; pub fn value_method(self) -> i64 { (self.value_field)() + 1 } } fn call(i: I) -> i64 { i.value_method() } fn main() { let a = new A(|| 3); println((a.value_field)()); println(call(a)); }",
            "A",
            "I",
            "3\n4\n",
        ),
        (
            "generic field and method",
            "class A<T> { pub value_field: T; pub fn value_method(self) -> T { self.value_field } } fn main() { let a = new A<i64>(3); let b = new A<String>(\"text\"); println(a.value_field); println(a.value_method()); println(b.value_field); println(b.value_method()); }",
            "A",
            "A",
            "3\n3\ntext\ntext\n",
        ),
        (
            "inherited callable field example",
            include_str!("../example/rename_member_namespaces.wi"),
            "CallbackStore",
            "Counter",
            "3\n4\n5\n",
        ),
    ];
    for (label, source, field_owner, method_owner, expected) in cases {
        for field in [true, false] {
            eprintln!("namespace perspective: {label}, rename field={field}");
            let f = Fixture::new(source);
            f.run_source("check");
            assert_eq!(f.run_source("run"), expected, "{label}");
            let (owner, old, new) = if field {
                (field_owner, "value_field", "value_method")
            } else {
                (method_owner, "value_method", "value_field")
            };
            let selector = format!("main::{owner}::{old}");
            let preview = f.run(&["rename", &selector, new, "--dry-run", "--diff"], 0);
            assert!(
                preview["result"]["edits"].as_u64().unwrap() >= 2,
                "{preview}"
            );
            assert_eq!(fs::read_to_string(f.0.join("main.wi")).unwrap(), source);
            assert!(!f.0.join(".willow-edits").exists());
            let applied = f.run(&["rename", &selector, new], 0);
            assert_eq!(applied["result"]["validation"], "passed", "{applied}");
            assert_eq!(applied["result"]["edits"], preview["result"]["edits"]);
            let after = fs::read_to_string(f.0.join("main.wi")).unwrap();
            assert!(
                !after
                    .lines()
                    .filter(|line| !line.trim_start().starts_with("//"))
                    .any(|line| line.contains(old)),
                "{after}"
            );
            f.run_source("check");
            assert_eq!(f.run_source("run"), expected, "{label}");
        }
    }
}

#[test]
fn member_namespace_rename_keeps_same_kind_collisions_atomic() {
    for (label, source, selector) in [
        (
            "field behind same-name method",
            "class A { pub old: i64; pub dest: i64; pub fn dest(self) -> i64 { self.old + self.dest } } fn main() { println(new A(1, 2).dest()); }",
            "main::A::old",
        ),
        (
            "method behind callable field",
            "class A { pub dest: fn() -> i64; pub fn dest(self) -> i64 { (self.dest)() } pub fn old(self) -> i64 { 4 } } fn main() { let a = new A(|| 3); println(a.dest()); println(a.old()); }",
            "main::A::old",
        ),
        (
            "inherited field behind same-name method",
            "open class A { pub dest: i64; pub init(self) { self.dest = 1; } } class B extends A { pub old: i64; pub init(self) { super.init(); self.old = 2; } pub fn dest(self) -> i64 { self.old + self.dest } } fn main() { println(new B().dest()); }",
            "main::B::old",
        ),
        (
            "inherited method behind callable field",
            "open class A { pub fn dest(self) -> i64 { 3 } } class B extends A { pub dest: fn() -> i64; pub init(self) { super.init(); self.dest = || 2; } pub fn old(self) -> i64 { (self.dest)() } } fn main() { println(new B().old()); }",
            "main::B::old",
        ),
    ] {
        eprintln!("namespace collision perspective: {label}");
        let f = Fixture::new(source);
        f.run_source("check");
        for dry in [true, false] {
            let mut args = vec!["rename", selector, "dest"];
            if dry {
                args.push("--dry-run");
            }
            let rejected = f.run(&args, 1);
            assert!(
                rejected["message"]
                    .as_str()
                    .unwrap()
                    .contains("conflicts with"),
                "{label}: {rejected}"
            );
            assert_eq!(rejected["location"]["path"], "main.wi", "{rejected}");
            assert_eq!(fs::read_to_string(f.0.join("main.wi")).unwrap(), source);
            assert!(!f.0.join(".willow-edits/active").exists());
        }
        f.run_source("check");
    }
}
