use super::*;
use std::collections::{BTreeMap, BTreeSet};

fn expectations() -> BTreeMap<String, BTreeSet<String>> {
    let manifest: serde_json::Value =
        serde_json::from_str(include_str!("../../../../example/check-expectations.json"))
            .expect("valid example check expectations");
    assert_eq!(manifest["default"], "success");
    serde_json::from_value(manifest["diagnostics"].clone()).unwrap()
}

fn sources(root: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        if matches!(
            entry.file_name().to_str(),
            Some(".willow" | "target" | ".git")
        ) {
            continue;
        }
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "wi") {
            out.push(path);
        }
    }
}

fn inventory() -> BTreeSet<String> {
    let mut files = Vec::new();
    sources(Path::new("example"), &mut files);
    let entries: BTreeSet<String> = files
        .into_iter()
        .map(|file| {
            // Projects must be checked with their dependency and bridge metadata.
            // Standalone modules are checked independently, including their imports.
            let entry = file
                .ancestors()
                .skip(1)
                .find(|dir| dir.join("project.toml").is_file())
                .unwrap_or(&file);
            entry.to_string_lossy().replace('\\', "/")
        })
        .collect();
    let manifest: serde_json::Value =
        serde_json::from_str(include_str!("../../../../example/check-expectations.json")).unwrap();
    let entrypoints: BTreeMap<String, String> =
        serde_json::from_value(manifest["entrypoints"].clone()).unwrap();
    for (library, entry) in &entrypoints {
        assert!(
            entries.contains(library) && entries.contains(entry),
            "stale example entrypoint: {library} -> {entry}"
        );
        assert!(
            !entrypoints.contains_key(entry),
            "entrypoints must resolve directly"
        );
    }
    entries
        .into_iter()
        .map(|path| entrypoints.get(&path).cloned().unwrap_or(path))
        .collect()
}

fn diagnostic_codes(stderr: &str) -> BTreeSet<String> {
    stderr
        .split("error[")
        .skip(1)
        .filter_map(|part| part.split_once(']').map(|(code, _)| code.to_owned()))
        .collect()
}

fn check_case(path: &Path, expected: Option<&BTreeSet<String>>) {
    let output = Command::new(env!("CARGO_BIN_EXE_willow"))
        .arg("check")
        .arg(path)
        .test_output()
        .expect("launch example check");
    let stderr = String::from_utf8_lossy(&output.stderr);
    match expected {
        None => assert!(output.status.success(), "{}: {stderr}", path.display()),
        Some(codes) => {
            assert_eq!(
                output.status.code(),
                Some(1),
                "{}: {stderr}",
                path.display()
            );
            assert!(!codes.is_empty());
            assert_eq!(
                &diagnostic_codes(&stderr),
                codes,
                "{}: {stderr}",
                path.display()
            );
        }
    }
}

pub(super) fn run_official_example_checks() {
    let expected = expectations();
    let entries = inventory();
    for path in expected.keys() {
        assert!(entries.contains(path), "stale example expectation: {path}");
    }
    // Work in a copy: project checks may resolve dependencies and create locks.
    let copy = PathBuf::from(temp_path(format!(
        "willow_example_checks_{}",
        unique_test_id()
    )));
    copy_dir(Path::new("example"), &copy.join("example"));
    for entry in entries {
        if entry == "example/native_library" {
            let native = prepare_native_library_example(false);
            check_case(&native, None);
            fs::remove_dir_all(native).unwrap();
        } else {
            check_case(&copy.join(&entry), expected.get(&entry));
        }
    }
    fs::remove_dir_all(copy).unwrap();
}

#[test]
fn official_check_expectations_cover_catalog() {
    let entries = inventory();
    let expected = expectations();
    assert!(entries.contains("example/locks.wi"));
    assert!(entries.contains("example/function_values.wi"));
    assert!(entries.contains("example/game_of_life.wi"));
    assert!(entries.contains("example/rust_regex"));
    for (path, codes) in &expected {
        assert!(entries.contains(path), "stale expectation: {path}");
        assert!(!codes.is_empty());
        assert!(
            codes
                .iter()
                .all(|code| code.len() == 5 && code.starts_with('E'))
        );
    }
    assert_eq!(
        diagnostic_codes("error[E0402]: x\nerror[E0402]: y\nerror[E0702]: z"),
        BTreeSet::from(["E0402".to_owned(), "E0702".to_owned()])
    );
}

#[test]
fn official_check_capability_examples_and_diagnostic_controls() {
    let expected = expectations();
    for path in [
        "example/locks.wi",
        "example/function_values.wi",
        "example/module_demo/geometry.wi",
        "example/future/diagnostic_private_member.wi",
    ] {
        check_case(Path::new(path), expected.get(path));
    }
}

#[test]
fn imported_callable_contracts_survive_repeated_checks() {
    let dir = PathBuf::from(temp_path(format!(
        "willow_callable_contracts_{}",
        unique_test_id()
    )));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("apply.wi"), "pub fn apply(f:fn()->i64)->i64{f()}").unwrap();
    for writes in [false, true] {
        let body = if writes { "n=n+1;n" } else { "n" };
        fs::write(dir.join("main.wi"), format!("import apply; fn main(){{let mut n=1;let f=||->i64{{{body}}};println(apply::apply(f));}}")).unwrap();
        for _ in 0..2 {
            let output = Command::new(env!("CARGO_BIN_EXE_willow"))
                .arg("check")
                .arg(dir.join("main.wi"))
                .test_output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.success(), !writes, "{stderr}");
            if writes {
                assert!(
                    diagnostic_codes(&stderr)
                        .iter()
                        .any(|c| c == "E0301" || c == "E2408"),
                    "{stderr}"
                );
            }
        }
    }
    fs::write(dir.join("apply.wi"), "pub fn make()->fn(&mut fn()->i64)->i64{|g|g()} pub fn readonly()->fn(fn()->i64)->i64{|g|g()}").unwrap();
    for mutable in [true, false, true] {
        let (factory, argument) = if mutable {
            ("make", "&mut f")
        } else {
            ("readonly", "f")
        };
        fs::write(dir.join("main.wi"), format!("import apply; fn main(){{let mut n=1;let mut f:fn()->i64=||->i64{{n=n+1;n}};let invoke=apply::{factory}();println(invoke({argument}));}}")).unwrap();
        for _ in 0..2 {
            let output = Command::new(env!("CARGO_BIN_EXE_willow"))
                .arg("check")
                .arg(dir.join("main.wi"))
                .test_output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.success(), mutable, "{stderr}");
            if !mutable {
                assert!(
                    diagnostic_codes(&stderr)
                        .iter()
                        .any(|c| c == "E0301" || c == "E2408"),
                    "{stderr}"
                );
            }
        }
    }
    fs::remove_dir_all(dir).unwrap();
}
