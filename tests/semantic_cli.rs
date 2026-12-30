#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

use serde_json::Value;
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "willow-semantic-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("project.toml"),"[willow]\nmanifest-version=1\n[project]\nname='direct'\nversion='0.1.0'\nentry='src/main.wi'\n").unwrap();
        fs::write(root.join("src/order.wi"),"module order;\npub class Order {\n    pub qty: i64;\n    pub init(self, qty: i64) { self.qty = qty; }\n    pub fn value(self) -> i64 { return self.qty; }\n}\npub fn submit(n: i64) -> i64 { return n + 1; }\n").unwrap();
        fs::write(root.join("src/main.wi"),"import order;\nfn submit(n: i64) -> i64 { return order::submit(n); }\nfn main() { let item = new order::Order(2); println(submit(item.value())); }\n").unwrap();
        Self(fs::canonicalize(root).unwrap())
    }
    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(&self.0)
            .args(args)
            .output()
            .unwrap()
    }
    fn json(&self, args: &[&str], code: i32) -> Value {
        let mut args = args.to_vec();
        args.extend(["--format", "json"]);
        let output = self.run(&args);
        assert_eq!(
            output.status.code(),
            Some(code),
            "{args:?}\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn applied_rename_obeys_warning_policy_in_every_output_mode() {
    for project in [false, true] {
        for format in ["human", "json", "ndjson"] {
            for warnings in [false, true] {
                for dry_run in [false, true] {
                    let f = Fixture::new();
                    let path = f.0.join("src/order.wi");
                    let original = fs::read_to_string(&path).unwrap();
                    fs::write(
                        &path,
                        original.replace(
                            "module order;",
                            "module order;\nimport std::collections::Array;",
                        ),
                    )
                    .unwrap();
                    let mut args = vec![
                        "rename",
                        "order::Order::qty",
                        "renamed_qty",
                        "--format",
                        format,
                    ];
                    if !project {
                        args.extend(["--source", "src/main.wi"]);
                    }
                    if warnings {
                        args.push("--warnings");
                    }
                    if dry_run {
                        args.push("--dry-run");
                    }
                    let output = f.run(&args);
                    let stderr = String::from_utf8(output.stderr).unwrap();
                    assert!(
                        output.status.success(),
                        "{args:?}: {stderr} {}",
                        String::from_utf8_lossy(&output.stdout)
                    );
                    assert_eq!(
                        stderr.contains("warning[W2003]"),
                        warnings,
                        "{args:?}: {stderr}"
                    );
                    if !warnings && format != "human" {
                        assert!(stderr.is_empty(), "{args:?}: {stderr}");
                    }
                    if format != "human" {
                        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
                        assert_eq!(value["status"], "ok");
                        // Initial, candidate, and published-source analyses each
                        // report the warning; dry-run performs initial analysis only.
                        assert_eq!(
                            value["diagnostics"]["warnings"],
                            if dry_run { 1 } else { 3 }
                        );
                    }
                    let changed = fs::read_to_string(path).unwrap();
                    assert_eq!(changed.contains("pub renamed_qty:"), !dry_run);
                    let check = f.run(&["check"]);
                    assert!(
                        check.status.success(),
                        "{args:?}: {} {}",
                        String::from_utf8_lossy(&check.stdout),
                        String::from_utf8_lossy(&check.stderr)
                    );
                }
            }
        }
    }
}

#[test]
fn direct_checker_warnings_use_check_project_paths() {
    let f = Fixture::new();
    for file in ["src/main.wi", "src/order.wi"] {
        let path = f.0.join(file);
        let source = fs::read_to_string(&path).unwrap();
        let (first, rest) = source.split_once('\n').unwrap();
        fs::write(
            path,
            format!("{first}\nimport std::collections::Array;\n{rest}"),
        )
        .unwrap();
    }
    let check = f.run(&["check"]);
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    let check_stderr = String::from_utf8(check.stderr).unwrap();
    let expected = &check_stderr[check_stderr.find("warning[W2003]").unwrap()..];
    // `check` alone ends with its success summary; queries print none.
    let expected = expected
        .strip_suffix("check ok: no errors, 2 warnings\n")
        .unwrap_or_else(|| panic!("{expected}"));
    assert!(expected.contains("warning[W2003]"), "{expected}");
    for file in ["main.wi", "order.wi"] {
        assert!(expected.contains(file), "{expected}");
    }
    assert!(!expected.contains(f.0.to_str().unwrap()), "{expected}");
    for args in [
        vec!["symbol", "order::submit"],
        vec!["refs", "order::submit"],
        vec!["references", "order::submit"],
        vec!["type", "order::submit"],
        vec!["effects", "order::submit"],
        vec!["impact", "order::submit"],
        vec!["rename", "main::main::item", "product", "--dry-run"],
    ] {
        for format in ["human", "json", "ndjson"] {
            // Default: warnings are counted, never printed in full.
            let mut quiet = args.clone();
            quiet.extend(["--format", format]);
            let output = f.run(&quiet);
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(
                output.status.success(),
                "{quiet:?}: {stderr}\n{}",
                String::from_utf8_lossy(&output.stdout)
            );
            assert!(!stderr.contains("warning["), "{quiet:?}: {stderr}");
            if format == "human" {
                assert_eq!(
                    stderr,
                    "note: 2 checker warnings suppressed; rerun with --warnings to show them\n",
                    "{quiet:?}"
                );
            } else {
                assert_eq!(stderr, "", "{quiet:?}");
                let value: Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(value["diagnostics"], serde_json::json!({"warnings": 2}));
            }
            // Opt-in: identical to `willow check`, without the summary note.
            let mut loud = quiet.clone();
            loud.push("--warnings");
            let output = f.run(&loud);
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(output.status.success(), "{loud:?}: {stderr}");
            assert_eq!(stderr, expected, "{loud:?}");
            if format != "human" {
                let value: Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(value["diagnostics"]["warnings"], 2, "{loud:?}");
            }
        }
    }
    // Clean projects report no diagnostics field and print nothing to stderr.
    let clean = Fixture::new();
    for format in ["human", "json"] {
        let output = clean.run(&["symbol", "order::submit", "--format", format]);
        assert!(output.status.success());
        assert!(output.stderr.is_empty(), "{output:?}");
        if format == "json" {
            let value: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert!(value.get("diagnostics").is_none(), "{value}");
        }
    }
    // Errors that affect the answer are still printed in full.
    fs::write(
        f.0.join("src/order.wi"),
        "module order;\npub fn submit(n: i64) -> i64 { return missing; }\n",
    )
    .unwrap();
    for format in ["human", "json"] {
        let output = f.run(&["symbol", "order::submit", "--format", format]);
        assert!(!output.status.success());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("error["), "{stderr}");
        assert!(!stderr.contains("warning["), "{stderr}");
    }
}

#[test]
fn impact_prints_definition_location_once() {
    let f = Fixture::new();
    let value = f.json(&["impact", "order::submit"], 0);
    let location = &value["result"]["symbol"]["location"];
    let expected = format!(
        "{}:{}:{}",
        location["path"].as_str().unwrap(),
        location["line"],
        location["column"]
    );
    let output = f.run(&["impact", "order::submit"]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        text.lines().filter(|line| *line == expected).count(),
        1,
        "{text}"
    );
    assert!(text.contains("Symbol: order::submit (function)"), "{text}");
    assert!(text.contains("Affected functions:"), "{text}");
}

#[test]
fn direct_queries_resolve_fields_functions_and_locations() {
    let f = Fixture::new();
    for args in [
        vec!["refs", "order::Order::qty"],
        vec!["references", "order::Order::qty"],
        vec!["symbol", "order::Order::qty"],
        vec!["type", "src/order.wi:3:9"],
        vec!["refs", "src/order.wi:3:9"],
        vec!["effects", "order::submit"],
        vec!["impact", "order::submit"],
    ] {
        let value = f.json(&args, 0);
        assert_eq!(value["schema"], 1);
        assert_eq!(value["status"], "ok", "{value}");
    }
    let refs = f.json(&["refs", "order::Order::qty"], 0);
    assert_eq!(refs["result"]["total"], 2);
    for reference in refs["result"]["references"].as_array().unwrap() {
        assert_eq!(reference["location"]["path"], "src/order.wi");
        assert!(reference["location"]["line"].as_u64().unwrap() > 0);
    }
    let ambiguous = f.json(&["symbol", "submit"], 1);
    assert_eq!(ambiguous["status"], "ambiguous");
    for candidate in ambiguous["result"]["candidates"].as_array().unwrap() {
        f.json(&["symbol", candidate["selector"].as_str().unwrap()], 0);
    }
    f.json(
        &[
            "symbol",
            "submit",
            "--module",
            "order",
            "--kind",
            "function",
            "--package",
            "direct",
        ],
        0,
    );
    assert_eq!(f.json(&["refs", "not_existing"], 1)["status"], "unknown");
    assert!(!f.0.join(".willow-edits").exists());
    assert!(!f.0.join("snapshot.json").exists());
}

#[test]
fn direct_cli_formats_errors_discovery_and_legacy_compatibility() {
    let f = Fixture::new();
    let human = f.run(&["refs", "order::Order::qty"]);
    assert!(human.status.success());
    let text = String::from_utf8(human.stdout).unwrap();
    assert!(text.contains("total=2 shown=2 truncated=false"), "{text}");
    assert!(text.contains("Coverage:"));
    for args in [
        vec!["symbol"],
        vec!["refs", "submit", "--bad"],
        vec![
            "refs",
            "submit",
            "--source",
            "src/main.wi",
            "--project-dir",
            ".",
        ],
        vec!["refs", "submit", "--kind", "function", "--kind", "function"],
    ] {
        assert_eq!(f.json(&args, 2)["status"], "invalid-arguments");
    }
    for selector in [
        "src/order.wi:0:1",
        "src/order.wi:3:0",
        "src/order.wi:999:1",
        "src/order.wi:3:999",
        "src/order.wi:x:2",
        "missing.wi:1:1",
    ] {
        let value = f.json(&["type", selector], 1);
        assert!(
            value["message"]
                .as_str()
                .unwrap()
                .contains("invalid-location"),
            "{value}"
        );
    }
    let ndjson = f.run(&["symbol", "order::submit", "--format=ndjson"]);
    assert!(ndjson.status.success());
    assert_eq!(String::from_utf8(ndjson.stdout).unwrap().lines().count(), 1);
    let nested = Command::new(env!("CARGO_BIN_EXE_willow"))
        .current_dir(f.0.join("src"))
        .args(["symbol", "order::submit", "--format=json"])
        .output()
        .unwrap();
    assert!(
        nested.status.success(),
        "{}",
        String::from_utf8_lossy(&nested.stdout)
    );
    let check = f.run(&["check", ".", "--format=ndjson"]);
    assert!(check.status.success());
    assert!(
        String::from_utf8(check.stdout)
            .unwrap()
            .contains("request.finished")
    );
}

#[test]
fn references_are_bounded_and_agree_with_low_level_queries() {
    let f = Fixture::new();
    let calls = "order::submit(1);".repeat(500);
    fs::write(
        f.0.join("src/main.wi"),
        format!("import order; fn main() {{ {calls} }}"),
    )
    .unwrap();
    let short = f.json(&["refs", "order::submit"], 0);
    assert_eq!(short["result"]["total"], 500);
    assert_eq!(short["result"]["shown"], 50);
    assert_eq!(short["result"]["truncated"], true);
    let all = f.json(&["refs", "order::submit", "--all"], 0);
    assert_eq!(all["result"]["shown"], 500);
    let id = all["result"]["selected"]["id"].as_str().unwrap();
    fs::write(
        f.0.join("requests.json"),
        serde_json::json!([{"kind":"references","function":id}]).to_string(),
    )
    .unwrap();
    let low = f.run(&["query", ".", "--requests", "requests.json"]);
    assert!(
        low.status.success(),
        "{}",
        String::from_utf8_lossy(&low.stderr)
    );
    let events: Vec<Value> = String::from_utf8(low.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let low = &events
        .iter()
        .find(|event| event["event"] == "analysis.result")
        .expect("query emits analysis.result")["data"]["results"][0]["result"];
    fn normalized(references: &Value) -> Vec<Value> {
        fn paths(value: &mut Value) {
            match value {
                Value::Object(fields) => {
                    if let Some(Value::String(path)) = fields.get_mut("path") {
                        // Low-level storage uses the host separator; direct CLI
                        // locations use '/'. Compare the same logical path.
                        *path = path.replace('\\', "/");
                        if path == "${workspace}" {
                            *path = ".".into();
                        } else if let Some(relative) = path.strip_prefix("${workspace}/") {
                            *path = relative.to_owned();
                        }
                    }
                    for value in fields.values_mut() {
                        paths(value);
                    }
                }
                Value::Array(values) => {
                    for value in values {
                        paths(value);
                    }
                }
                _ => {}
            }
        }
        let mut references: Vec<_> = references
            .as_array()
            .expect("reference array")
            .iter()
            .map(|reference| {
                serde_json::json!({
                    "location": {
                        "path": reference["location"]["path"],
                        "start": reference["location"]["start"],
                        "end": reference["location"]["end"],
                    },
                    "identity": reference["identity"],
                    "certainty": reference["certainty"],
                    "role": reference["role"],
                    "target": reference["target"],
                })
            })
            .collect();
        for reference in &mut references {
            paths(reference);
        }
        references.sort_by_key(Value::to_string);
        references
    }
    for path in [
        "${workspace}/src/main.wi",
        r"${workspace}\src\main.wi",
        "src/main.wi",
    ] {
        let reference = serde_json::json!([{"location":{"path":path,"start":0,"end":1}}]);
        assert_eq!(normalized(&reference)[0]["location"]["path"], "src/main.wi");
    }
    assert_eq!(low["status"], all["result"]["status"]);
    assert_eq!(low["coverage"], all["result"]["coverage"]);
    let low = normalized(&low["references"]);
    let direct = normalized(&all["result"]["references"]);
    assert_eq!(low.len(), direct.len());
    for (index, (low, direct)) in low.iter().zip(&direct).enumerate() {
        assert_eq!(low, direct, "reference {index}");
    }
}

#[test]
fn standalone_and_project_selectors_distinguish_same_named_owners() {
    let f = Fixture::new();
    let mut order = fs::read_to_string(f.0.join("src/order.wi")).unwrap();
    order.push_str("pub class Other { pub qty: i64; pub init(self, qty: i64) { self.qty = qty; } pub fn value(self) -> i64 { return self.qty; } }\n");
    fs::write(f.0.join("src/order.wi"), order).unwrap();
    for source in [false, true] {
        let mut selected = Vec::new();
        for owner in ["Order", "Other"] {
            let selector = format!("order::{owner}::qty");
            let mut args = vec!["refs", &selector, "--module", "order", "--kind", "field"];
            if source {
                args.extend(["--source", "src/main.wi"]);
            }
            let value = f.json(&args, 0);
            assert_eq!(value["result"]["total"], 2, "{value}");
            selected.push(value["result"]["selected"]["id"].clone());
            let method = format!("order::{owner}::value");
            let mut args = vec!["symbol", &method, "--module", "order"];
            if source {
                args.extend(["--source", "src/main.wi"]);
            }
            f.json(&args, 0);
        }
        assert_ne!(selected[0], selected[1]);
    }
}

#[test]
fn position_selectors_respect_filters() {
    let f = Fixture::new();
    for command in ["symbol", "refs", "type"] {
        for (option, value) in [
            ("--kind", "function"),
            ("--module", "absent"),
            ("--package", "absent"),
        ] {
            let result = f.json(&[command, "src/order.wi:3:9", option, value], 1);
            assert_eq!(result["status"], "unknown", "{result}");
        }
    }
}

#[test]
fn human_output_exposes_symbol_location_ids_and_impact_names() {
    let f = Fixture::new();
    for command in ["symbol", "refs", "effects"] {
        let output = f.run(&[command, "order::submit", "--show-id"]);
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("src/order.wi:7:"), "{text}");
        assert!(
            text.lines()
                .any(|line| line.starts_with("ID: ") && line != "ID: ?"),
            "{text}"
        );
    }
    let output = f.run(&["impact", "order::submit"]);
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("main::submit"), "{text}");
    assert!(text.contains("main::main"), "{text}");
    assert!(text.contains("truncated=false"), "{text}");
}

#[test]
fn references_distinguish_possible_virtual_dispatch() {
    let f = Fixture::new();
    fs::write(f.0.join("src/main.wi"), "open class Base { pub open fn hook(self) -> i64 { return 1; } }\nclass Child extends Base { pub override fn hook(self) -> i64 { return 2; } }\nfn via_base(x: Base) -> i64 { return x.hook(); }\nfn via_child(x: Child) -> i64 { return x.hook(); }\nfn main() {}\n").unwrap();
    let result = f.json(&["refs", "main::Child::hook"], 0);
    assert!(
        result["result"]["coverage"]
            .as_str()
            .unwrap()
            .contains("possible virtual dispatch")
    );
    let references = result["result"]["references"].as_array().unwrap();
    assert!(
        references
            .iter()
            .any(|reference| reference["certainty"] == "possible-dispatch"
                && reference["location"]["line"] == 3),
        "{result}"
    );
    assert!(
        references
            .iter()
            .any(|reference| reference["certainty"] == "resolved"
                && reference["location"]["line"] == 4),
        "{result}"
    );
}

#[test]
fn type_positions_explain_absent_types_and_keep_structured_status() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        "fn main() {\n    let value = 1;\n    println(value);\n}\n",
    )
    .unwrap();
    for selector in ["src/main.wi:1:1", "src/main.wi:2:1", "src/main.wi:2:5"] {
        let value = f.json(&["type", selector], 1);
        assert_eq!(value["status"], "unknown", "{value}");
        let out = f.run(&["type", selector]);
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(
            text.contains("No typed expression or declaration"),
            "{text}"
        );
        assert!(text.contains("Place the cursor"), "{text}");
    }
    for selector in ["src/main.wi:2:17", "src/main.wi:3:13"] {
        let value = f.json(&["type", selector], 0);
        assert_eq!(value["result"]["type_display"], "i64");
    }
    fs::write(f.0.join("src/main.wi"), "fn main() { let x = ; }").unwrap();
    let value = f.json(&["type", "src/main.wi:1:1"], 1);
    assert_eq!(value["status"], "error");
    assert!(value["message"].is_string());
}

#[test]
fn binding_declarations_report_declared_types_and_gaps_have_no_expression() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        "fn apply(f: fn(i64) -> f64, x: i64) -> f64 { return f(x); }\n\
         fn pick(o: Option<f64>) -> i64 {\n\
         \x20   return match o {\n\
         \x20       Some(h) => 1,\n\
         \x20       None => 0\n\
         \x20   };\n\
         }\n\
         fn main() {\n\
         \x20   let total = apply(|i: i64| -> f64 { return 1.5; }, 3);\n\
         \x20   let g: fn(i64) -> i64 = |n| n * 2; let twice = [g(1), 2];\n\
         \x20   for item in twice { println( item /* note */ ); }\n\
         \x20   println(pick(Some(total)) + ( 1 ));\n\
         }\n",
    )
    .unwrap();
    for (selector, expected) in [
        ("src/main.wi:9:24", "i64"),            // annotated lambda parameter
        ("src/main.wi:10:35", "i64"),           // inferred lambda parameter
        ("src/main.wi:4:14", "f64"),            // pattern binding in an i64 match
        ("src/main.wi:9:9", "f64"),             // let binding
        ("src/main.wi:11:9", "i64"),            // for binding
        ("src/main.wi:1:10", "fn(i64) -> f64"), // function parameter
        ("src/main.wi:2:9", "Option<f64>"),     // function parameter
        ("src/main.wi:1:55", "i64"),            // parameter use
        ("src/main.wi:3:18", "Option<f64>"),    // scrutinee use
        ("src/main.wi:12:13", "fn(Option<f64>) -> i64"), // callee token
        ("src/main.wi:12:35", "i64"),           // literal inside parentheses
        ("src/main.wi:11:34", "i64"),           // for binding use
    ] {
        let value = f.json(&["type", selector], 0);
        assert_eq!(
            value["result"]["type_display"], expected,
            "{selector}: {value}"
        );
    }
    // The match expression itself still reports its own value type.
    let value = f.json(&["type", "src/main.wi:3:12"], 0);
    assert_eq!(value["result"]["type_display"], "i64", "{value}");
    // Whitespace and comments inside an enclosing expression are not typed.
    for (selector, found) in [
        ("src/main.wi:12:34", "whitespace"),
        ("src/main.wi:12:36", "whitespace"),
        ("src/main.wi:11:33", "whitespace"),
        ("src/main.wi:11:38", "whitespace"),
        ("src/main.wi:11:43", "a comment"),
        ("src/main.wi:9:31", "whitespace"),
    ] {
        let value = f.json(&["type", selector], 1);
        assert_eq!(value["status"], "unknown", "{selector}: {value}");
        assert!(value["result"].get("type_display").is_none(), "{value}");
        let text = String::from_utf8(f.run(&["type", selector]).stdout).unwrap();
        assert!(
            text.contains(&format!("found {found}")),
            "{selector}: {text}"
        );
        assert!(!text.contains("Type:"), "{selector}: {text}");
    }
    // `symbol` prints exactly one Type line, the declared type.
    for (selector, expected) in [
        ("src/main.wi:9:24", "Type: i64"),
        ("src/main.wi:4:14", "Type: f64"),
        ("main::pick", "Type: fn(Option<f64>) -> i64"),
    ] {
        let text = String::from_utf8(f.run(&["symbol", selector]).stdout).unwrap();
        let types: Vec<_> = text.lines().filter(|l| l.starts_with("Type:")).collect();
        assert_eq!(types, [expected], "{selector}: {text}");
    }
}

#[test]
fn effects_human_decodes_masks_and_retains_source_evidence() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        "fn empty() {}\nfn main() { println(1); }\n",
    )
    .unwrap();
    let empty = f.run(&["effects", "main::empty"]);
    assert!(!String::from_utf8(empty.stdout).unwrap().contains("may-"));
    for extra in [vec![], vec!["--all"], vec!["--explain"], vec!["--verbose"]] {
        let mut args = vec!["effects", "main::main"];
        args.extend(extra.clone());
        let out = f.run(&args);
        let text = String::from_utf8(out.stdout).unwrap();
        let detailed = extra.contains(&"--explain") || extra.contains(&"--verbose");
        assert_eq!(text.contains("may-allocate"), detailed, "{text}");
        assert_eq!(text.contains("may-panic"), detailed, "{text}");
        assert!(text.contains("may-io: may"), "{text}");
        assert!(text.contains("src/main.wi:2:"), "{text}");
        assert_eq!(
            text.contains("evidence for main::main") || text.contains("Evidence for main::main"),
            detailed,
            "{text}"
        );
        assert_eq!(
            text.contains("external business effects"),
            extra.contains(&"--explain"),
            "{text}"
        );
    }
    let out = f.run(&["effects", "main::main", "--format=json"]);
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    // `println(1)` carries the scalar output ABI mask, not every effect.
    use willow_compiler::semantic::effects::RuntimeEffects;
    assert_eq!(
        value["result"]["bounds"]["runtime"],
        RuntimeEffects::MAY_BLOCK
            .union(RuntimeEffects::MAY_IO)
            .bits()
    );
    assert!(value["result"]["effect_evidence"].is_array());
    assert!(value["result"].get("compiler_witnesses").is_none());
}

#[test]
fn power_effects_follow_lowered_guards_and_cite_the_integer_power() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        "fn big() -> f64 { return 2.0 ** 1100.0; }\n\
         fn neg(x: f64) -> f64 { return x ** 0.5; }\n\
         fn gen<T>(t: T, x: f64) -> f64 { return x ** 2.0; }\n\
         fn ivar(x: i64, e: i64) -> i64 { return x ** e; }\n\
         fn ilit(x: i64) -> i64 { return x ** 3; }\n\
         fn main() { println(big()); println(gen(1, 3.0)); }\n",
    )
    .unwrap();
    for name in ["big", "neg", "gen"] {
        let value = f.json(&["effects", &format!("main::{name}")], 0);
        assert_eq!(value["result"]["bounds"]["runtime"], 0, "{name}: {value}");
        let text = String::from_utf8(f.run(&["effects", &format!("main::{name}")]).stdout).unwrap();
        assert!(!text.contains("may-allocate"), "{name}: {text}");
        assert!(!text.contains("panic-guard"), "{name}: {text}");
    }
    // Debug analysis: the dynamic exponent's sign guard and the literal
    // exponent's checked multiplications both cite the `**` expression.
    for (name, at) in [("ivar", "src/main.wi:4:43"), ("ilit", "src/main.wi:5:35")] {
        let value = f.json(&["effects", &format!("main::{name}")], 0);
        assert_eq!(value["result"]["bounds"]["runtime"], 32, "{name}: {value}");
        let text = String::from_utf8(
            f.run(&["effects", &format!("main::{name}"), "--verbose"])
                .stdout,
        )
        .unwrap();
        assert!(text.contains("operation=panic-guard"), "{name}: {text}");
        assert!(text.contains(&format!("at {at}")), "{name}: {text}");
    }
}

#[test]
fn imported_interface_effects_use_completed_implementation_summaries() {
    use willow_compiler::semantic::effects::RuntimeEffects;
    for (body, waiting) in [
        ("", RuntimeEffects::NONE),
        (
            "let values = [3, 1, 2]; for value in values { let copy = value; }",
            RuntimeEffects::NONE,
        ),
        ("helper();", RuntimeEffects::NONE),
        ("self.channel.recv();", RuntimeEffects::MAY_SUSPEND),
        ("self.cell.get();", RuntimeEffects::MAY_BLOCK),
    ] {
        for (import, ty) in [
            ("import pairing;", "pairing::Pairing"),
            ("import pairing as model;", "model::Pairing"),
            (
                "import pairing::Lottery; import pairing::Pairing;",
                "Pairing",
            ),
            ("import pairing::Pairing as Contract;", "Contract"),
        ] {
            let f = Fixture::new();
            fs::write(f.0.join("src/pairing.wi"), format!("pub interface Pairing {{ fn pairings(&mut self); }} pub class Lottery implements Pairing {{ pub channel: Channel<i64>; pub cell: BlockingCell<i64>; pub fn pairings(&mut self) {{ {body} }} }} fn helper() {{ let n = 1; }}")).unwrap();
            fs::write(
                f.0.join("src/main.wi"),
                format!("{import} fn round(p: &mut {ty}) {{ p.pairings(); }} fn main() {{}}"),
            )
            .unwrap();
            let result = f.json(&["effects", "main::round"], 0);
            let effects = result["result"]["bounds"]["runtime"].as_u64().unwrap();
            let waits = RuntimeEffects::MAY_BLOCK
                .union(RuntimeEffects::MAY_SUSPEND)
                .bits() as u64;
            assert_eq!(
                effects & waits,
                u64::from(waiting.bits()),
                "body={body} import={import}: {result}"
            );
        }
    }
}

#[test]
fn imported_interface_all_pure_implementations_have_no_waiting_evidence() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/players.wi"),
        include_str!("../tests/regressions/interface_effect_evidence/players.wi"),
    )
    .unwrap();
    fs::write(
        f.0.join("src/main.wi"),
        include_str!("../tests/regressions/interface_effect_evidence/main.wi"),
    )
    .unwrap();
    let result = f.json(&["effects", "main::serve"], 0);
    let result = &result["result"];
    assert_eq!(result["status"], "ok", "{result}");
    use willow_compiler::semantic::effects::RuntimeEffects;
    let waits = RuntimeEffects::MAY_BLOCK
        .union(RuntimeEffects::MAY_SUSPEND)
        .bits() as u64;
    assert_eq!(
        result["bounds"]["runtime"].as_u64().unwrap() & waits,
        0,
        "{result}"
    );
    assert!(
        result["effect_evidence"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["effect"].as_u64().unwrap() & waits == 0),
        "{result}"
    );
}

#[test]
fn imported_interface_lock_checks_allow_pure_and_reject_waiting_bodies() {
    for waiting in [false, true] {
        let f = Fixture::new();
        let body = if waiting {
            "self.channel.recv();"
        } else {
            "let value = 1;"
        };
        fs::write(f.0.join("src/pairing.wi"), format!("pub interface Pairing extends Send {{ fn pairings(&mut self); }} pub class Lottery implements Pairing {{ pub channel: Channel<i64>; pub fn pairings(&mut self) {{ {body} }} }}")).unwrap();
        fs::write(f.0.join("src/main.wi"), "import pairing; fn invoke(p: &mut pairing::Pairing) { p.pairings(); } fn main() { let m = Mutex::new(0); let mut ch: Channel<i64> = Channel::new(); let mut p: pairing::Pairing = new pairing::Lottery(ch); lock m as n { invoke(&mut p); } }").unwrap();
        let output = f.run(&["check", "."]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.success(), !waiting, "{stderr}");
        assert_eq!(stderr.contains("E2604"), waiting, "{stderr}");
    }
}

#[test]
fn imported_interface_defaults_and_overrides_keep_the_selected_wait_effect() {
    for (default, override_body, waiting) in [
        ("let value = 1;", None, false),
        ("ch.recv();", None, true),
        ("ch.recv();", Some("let value = 1;"), false),
        ("let value = 1;", Some("ch.recv();"), true),
    ] {
        let f = Fixture::new();
        let method = override_body.map_or_else(String::new, |body| {
            format!("pub fn pairings(&mut self, ch: &mut Channel<i64>) {{ {body} }}")
        });
        fs::write(f.0.join("src/pairing.wi"), format!("pub interface Pairing extends Send {{ fn pairings(&mut self, ch: &mut Channel<i64>) {{ {default} }} }} pub class Lottery implements Pairing {{ {method} }}")).unwrap();
        fs::write(f.0.join("src/main.wi"), "import pairing; fn invoke(p: &mut pairing::Pairing, ch: &mut Channel<i64>) { p.pairings(&mut ch); } fn main() { let m = Mutex::new(0); let mut ch: Channel<i64> = Channel::new(); let mut p: pairing::Pairing = new pairing::Lottery(); lock m as n { invoke(&mut p, &mut ch); } }").unwrap();
        let output = f.run(&["check", "."]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.success(), !waiting, "{stderr}");
        assert_eq!(stderr.contains("E2604"), waiting, "{stderr}");
    }
}

#[test]
fn default_method_source_projection_round_trips_all_output_names() {
    for imported in [false, true] {
        for generic in [false, true] {
            let f = Fixture::new();
            let params = if generic { "<T>" } else { "" };
            let args = if generic { "<i64>" } else { "" };
            let child = if generic {
                "pub class Child<T> implements Shape<T> {}"
            } else {
                "pub class Child extends Sq {}"
            };
            let declarations = format!(
                "pub interface Shape{params} {{ fn flat(self, callback: fn() -> bool) -> bool {{ return callback(); }} }}
                 pub open class Sq{params} implements Shape{params} {{}}
                 pub class Pt{params} implements Shape{params} {{}}
                 {child}
                 pub class Ln{params} implements Shape{params} {{ pub fn flat(self, callback: fn() -> bool) -> bool {{ return false; }} }}"
            );
            let (prefix, imports, local) = if imported {
                fs::write(f.0.join("src/shapes.wi"), &declarations).unwrap();
                ("shapes", "import shapes;", "")
            } else {
                ("main", "", declarations.as_str())
            };
            let qualifier = if imported { "shapes::" } else { "" };
            fs::write(f.0.join("src/main.wi"), format!(
                "{imports} {local}
                 fn concrete(s: {qualifier}Sq{args}, f: fn() -> bool) -> bool {{ return s.flat(f); }}
                 fn dispatch(s: {qualifier}Shape{args}, f: fn() -> bool) -> bool {{ return s.flat(f); }}
                 fn yes() -> bool {{ return true; }}
                 fn main() {{ let s = new {qualifier}Sq{args}(); concrete(s, yes); dispatch(s, yes); }}"
            )).unwrap();
            if imported && generic {
                let output = f.run(&["run", "."]);
                assert!(output.status.success(), "{output:?}");
            }
            let default = format!("{prefix}::Shape::flat");
            let override_name = format!("{prefix}::Ln::flat");
            let mut selectors = std::collections::BTreeSet::new();
            for format in ["human", "json", "ndjson"] {
                for (command, selector) in [
                    ("impact", default.as_str()),
                    ("effects", "main::concrete"),
                    ("effects", default.as_str()),
                ] {
                    let output =
                        f.run(&[command, selector, "--format", format, "--all", "--explain"]);
                    let text = String::from_utf8_lossy(&output.stdout);
                    assert!(
                        matches!(output.status.code(), Some(0 | 1)),
                        "{text} {output:?}"
                    );
                    assert!(
                        !text.contains("$default$")
                            && !text.contains("$pkg")
                            && !text.contains("$mono"),
                        "{imported} {generic} {command} {format}: {text}"
                    );
                    for owner in ["Sq", "Pt", "Child"] {
                        assert!(
                            !text.contains(&format!("{prefix}::{owner}::flat")),
                            "{text}"
                        );
                    }
                    if format == "human" {
                        if selector == default {
                            assert!(
                                text.contains("(default)"),
                                "{imported} {generic}: {text} {}",
                                String::from_utf8_lossy(&output.stderr)
                            );
                            assert!(text.contains("inherited"), "{text}");
                        }
                        continue;
                    }
                    let value: Value = serde_json::from_str(&text).unwrap();
                    if command == "impact" {
                        let nodes = value["result"]["impact"]["nodes"].as_array().unwrap();
                        let definitions: Vec<_> = nodes
                            .iter()
                            .filter(|n| n["relation"] == "definition")
                            .collect();
                        assert_eq!(definitions.len(), 2, "{text}");
                        assert!(
                            definitions
                                .iter()
                                .any(|n| n["selector"] == default && n["kind"] == "default-method"),
                            "{text}"
                        );
                        assert!(
                            definitions.iter().any(|n| n["selector"] == override_name),
                            "{text}"
                        );
                        for node in nodes {
                            selectors.insert(node["selector"].as_str().unwrap().to_owned());
                        }
                    } else {
                        for cause in value["result"]["unknown_causes"].as_array().unwrap() {
                            selectors.insert(cause["name"].as_str().unwrap().to_owned());
                        }
                    }
                }
                let output = f.run(&["overview", ".", "--depth", "1", "--all", "--format", format]);
                assert!(output.status.success(), "{output:?}");
                let text = String::from_utf8(output.stdout).unwrap();
                assert!(!text.contains('$'), "{text}");
                for owner in ["Sq", "Pt", "Child"] {
                    assert!(
                        !text.contains(&format!("{prefix}::{owner}::flat")),
                        "{text}"
                    );
                }
                if format == "human" {
                    assert!(text.contains("(default)"), "{text}");
                    assert!(text.contains("inherited"), "{text}");
                } else {
                    let value: Value = serde_json::from_str(&text).unwrap();
                    let method = value["files"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .flat_map(|f| f["symbols"].as_array().unwrap())
                        .flat_map(|s| s["members"].as_array().into_iter().flatten())
                        .find(|m| m["selector"] == default)
                        .unwrap();
                    assert_eq!(method["is_default"], true, "{text}");
                }
            }
            for selector in selectors {
                for command in ["symbol", "effects", "refs"] {
                    let output = f.run(&[command, &selector, "--format", "json"]);
                    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
                    assert!(
                        value["result"]["selected"].is_object(),
                        "{command} {selector}: {value}"
                    );
                    if command != "effects" {
                        assert_ne!(value["result"]["status"], "unknown", "{value}");
                    }
                }
            }
        }
    }
}

#[test]
fn default_method_imported_conformance_keeps_generic_arguments_distinct() {
    let f = Fixture::new();
    fs::write(f.0.join("src/shapes.wi"), "pub interface Shape<T> { fn flat(self) -> bool { return true; } } pub class Sq<T> implements Shape<T> {}").unwrap();
    fs::write(f.0.join("src/main.wi"), "import shapes; fn dispatch(s: shapes::Shape<bool>) -> bool { return s.flat(); } fn main() { dispatch(new shapes::Sq<i64>()); }").unwrap();
    let output = f.run(&["check", "."]);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("E0201") && error.contains("Shape<bool>") && error.contains("Sq<i64>"),
        "{error}"
    );
}

#[test]
fn default_method_effects_cover_twenty_body_and_call_perspectives() {
    // Five bodies through four entry points: declaration, interface dispatch,
    // concrete inherited method, and transitive wrapper of a deep subclass.
    for (body, expected, bit) in [
        ("return true;", "none", 1),
        ("let xs = [1, 2]; return true;", "may", 1),
        ("ch.recv(); return true;", "may", 4),
        ("println(1); return true;", "may", 64),
        ("return f();", "unknown", 1),
    ] {
        let f = Fixture::new();
        fs::write(f.0.join("src/main.wi"), format!(
            "interface Shape {{ fn probe(&mut self, ch: &mut Channel<i64>, f: &mut fn() -> bool) -> bool {{ {body} }} }}\n\
             open class Base implements Shape {{}}\n\
             open class Middle extends Base {{}}\n\
             class Child extends Middle {{}}\n\
             class Other implements Shape {{}}\n\
             fn through_interface(s: &mut Shape, ch: &mut Channel<i64>, f: &mut fn() -> bool) -> bool {{ return s.probe(&mut ch, &mut f); }}\n\
             fn through_concrete(s: &mut Other, ch: &mut Channel<i64>, f: &mut fn() -> bool) -> bool {{ return s.probe(&mut ch, &mut f); }}\n\
             fn deep(s: &mut Child, ch: &mut Channel<i64>, f: &mut fn() -> bool) -> bool {{ return s.probe(&mut ch, &mut f); }}\n\
             fn relay(s: &mut Child, ch: &mut Channel<i64>, f: &mut fn() -> bool) -> bool {{ return deep(&mut s, &mut ch, &mut f); }}\n\
             fn main() {{}}\n"
        )).unwrap();
        let mut states = None;
        for selector in [
            "Shape::probe",
            "through_interface",
            "through_concrete",
            "relay",
        ] {
            let selector = format!("main::{selector}");
            let value = f.json(
                &["effects", &selector, "--explain"],
                i32::from(expected == "unknown"),
            );
            let result = &value["result"];
            let effects = result["effects"].as_array().unwrap();
            assert_eq!(
                effects.iter().find(|e| e["effect"] == bit).unwrap()["state"],
                expected,
                "{selector}: {value}"
            );
            let current: Vec<_> = effects.iter().map(|e| e["state"].clone()).collect();
            if let Some(states) = &states {
                assert_eq!(&current, states, "{selector}: {value}");
            } else {
                states = Some(current);
            }
            if body == "return true;" {
                assert!(effects.iter().all(|e| e["state"] == "none"), "{value}");
                assert_eq!(result["no_panic"]["status"], "PROVEN", "{value}");
            }
            if expected == "unknown" {
                let causes = result["unknown_causes"].as_array().unwrap();
                assert!(!causes.is_empty(), "{value}");
                for cause in causes {
                    let name = cause["name"].as_str().unwrap();
                    assert!(!name.contains('$'), "{value}");
                    assert!(
                        !["Base", "Middle", "Child", "Other"]
                            .iter()
                            .any(|owner| name == format!("main::{owner}::probe")),
                        "{value}"
                    );
                    for command in ["symbol", "refs"] {
                        let output = f.run(&[command, name, "--format", "json"]);
                        let resolved: Value = serde_json::from_slice(&output.stdout).unwrap();
                        assert!(
                            resolved["result"]["selected"].is_object(),
                            "{command} {name}: {cause} {resolved}"
                        );
                    }
                }

                let output = f.run(&["effects", &selector, "--verbose"]);
                let text = String::from_utf8(output.stdout).unwrap();
                assert!(
                    text.contains("Incomplete effect summary: main::Shape::probe"),
                    "{text}"
                );
                for owner in ["Base", "Middle", "Child", "Other"] {
                    assert!(
                        !text.contains(&format!("Incomplete effect summary: main::{owner}::probe")),
                        "{text}"
                    );
                }
                assert!(!text.contains("$default$"), "{text}");
            }
        }
    }
}

#[test]
fn default_method_effects_select_canonical_body_independently_of_copy_order() {
    use willow_compiler::{CompilerOptions, CompilerSession, diagnostics::HumanEmitter};
    for count in [0, 1, 8, 32] {
        let f = Fixture::new();
        let classes: String = (0..count)
            .map(|i| format!("class Copy{i} implements Shape {{}}\n"))
            .collect();
        fs::write(f.0.join("src/main.wi"), format!(
            "interface Shape {{ fn probe(self) -> bool {{ return true; }} }}\n{classes}\nfn main() {{}}"
        )).unwrap();
        let snapshot = CompilerSession::new(
            f.0.join("src/main.wi").to_str().unwrap(),
            "",
            &CompilerOptions::debug(),
            None,
        )
        .analysis_with_emitter(&mut HumanEmitter)
        .unwrap();
        let canonical = snapshot
            .functions
            .iter()
            .find(|f| f.name == "Shape::$default$probe")
            .unwrap();
        let symbol = snapshot
            .semantic
            .symbols
            .iter()
            .find(|s| s.source_name.as_deref() == Some("Shape::probe"))
            .unwrap();
        assert_eq!(symbol.id, canonical.id, "copies={count}");
        let result = f.json(&["effects", "main::Shape::probe"], 0);
        assert!(
            result["result"]["effects"]
                .as_array()
                .unwrap()
                .iter()
                .all(|e| e["state"] == "none"),
            "{result}"
        );
        println!("default copies={count} canonical source declarations=1");
    }
}

#[test]
fn default_method_effects_do_not_union_overrides_into_the_body() {
    for (default, implementation, default_io, caller_io) in [
        ("return true;", "println(1); return true;", "none", "may"),
        ("println(1); return true;", "return true;", "may", "none"),
    ] {
        let f = Fixture::new();
        fs::write(f.0.join("src/main.wi"), format!(
            "interface Shape {{ fn probe(self) -> bool {{ {default} }} }} class Override implements Shape {{ pub fn probe(self) -> bool {{ {implementation} }} }} fn invoke(s: Shape) -> bool {{ return s.probe(); }} fn main() {{}}"
        )).unwrap();
        for (selector, state) in [
            ("Shape::probe", default_io),
            ("Override::probe", caller_io),
            ("invoke", caller_io),
        ] {
            let value = f.json(&["effects", &format!("main::{selector}")], 0);
            let io = value["result"]["effects"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["effect"] == 64)
                .unwrap();
            assert_eq!(io["state"], state, "{value}");
        }
    }
}

#[test]
fn default_method_effects_imported_unknowns_name_the_source_declaration() {
    let f = Fixture::new();
    fs::write(f.0.join("src/shapes.wi"), "pub interface Shape { fn probe(self, f: fn() -> bool) -> bool { return f(); } } pub class Base implements Shape {}\n").unwrap();
    fs::write(f.0.join("src/main.wi"), "import shapes; class Local implements shapes::Shape {} fn invoke(s: Local, f: fn() -> bool) -> bool { return s.probe(f); } fn imported(s: shapes::Base, f: fn() -> bool) -> bool { return s.probe(f); } fn main() {}\n").unwrap();
    for selector in ["shapes::Shape::probe", "main::invoke", "main::imported"] {
        let result = f.json(&["effects", selector], 1);
        assert!(
            result["result"]["effects"]
                .as_array()
                .unwrap()
                .iter()
                .all(|e| e["state"] == "unknown"),
            "{result}"
        );
        let output = f.run(&["effects", selector, "--verbose"]);
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(
            text.contains("Incomplete effect summary: shapes::Shape::probe"),
            "{text}"
        );
        assert!(!text.contains("$default$"), "{text}");
        assert!(
            !text.contains("::Local::probe") && !text.contains("::Base::probe"),
            "{text}"
        );
    }
}

#[test]
fn default_method_effects_imported_edits_and_generic_instances() {
    use willow_compiler::{CompilerOptions, CompilerSession, diagnostics::HumanEmitter};
    for local in [false, true] {
        let f = Fixture::new();
        let class = if local {
            "class Box<T> implements shapes::Shape<T> {}"
        } else {
            ""
        };
        let ty = if local {
            "Box<i64>"
        } else {
            "shapes::Box<i64>"
        };
        fs::write(f.0.join("src/main.wi"), format!("import shapes; {class} fn invoke(s: {ty}) -> bool {{ return s.probe(); }} fn main() {{ let s = new {ty}(); invoke(s); }}\n")).unwrap();
        for body in ["return true;", "println(1); return true;", "return true;"] {
            let class = if local {
                ""
            } else {
                "pub class Box<T> implements Shape<T> {}"
            };
            fs::write(
                f.0.join("src/shapes.wi"),
                format!(
                    "pub interface Shape<T> {{ fn probe(self) -> bool {{ {body} }} }} {class}\n"
                ),
            )
            .unwrap();
            let snapshot = CompilerSession::new(
                f.0.join("src/main.wi").to_str().unwrap(),
                "",
                &CompilerOptions::debug(),
                None,
            )
            .analysis_with_emitter(&mut HumanEmitter)
            .unwrap();
            let canonical = snapshot
                .functions
                .iter()
                .find(|f| f.name == "Shape::$default$probe")
                .unwrap();
            let symbol = snapshot
                .semantic
                .symbols
                .iter()
                .find(|s| s.source_name.as_deref() == Some("Shape::probe"))
                .unwrap();
            assert_eq!(symbol.id, canonical.id);
            for selector in ["shapes::Shape::probe", "main::invoke"] {
                let value = f.json(&["effects", selector], 0);
                let effects = value["result"]["effects"].as_array().unwrap();
                assert_eq!(
                    effects.iter().find(|e| e["effect"] == 64).unwrap()["state"],
                    if body.contains("println") {
                        "may"
                    } else {
                        "none"
                    },
                    "{value}"
                );
                if !body.contains("println") {
                    assert!(effects.iter().all(|e| e["state"] == "none"), "{value}");
                    assert_eq!(value["result"]["no_panic"]["status"], "PROVEN", "{value}");
                }
            }
        }
    }
}

#[test]
fn condition_diagnostics_preserve_errors_and_do_not_cascade_through_cached_bodies() {
    for (expression, mismatch) in [
        ("\"abc\".missing(\"a\")", false),
        ("empty()", true),
        ("(match true { _ => 1, true => 2 })", true),
    ] {
        for statement in [
            format!("if {expression} {{}}"),
            format!("while {expression} {{}}"),
            format!("let n = {expression} ? 1 : 2;"),
            format!("let n: i64 = {expression} ? 1 : 2;"),
        ] {
            let f = Fixture::new();
            fs::write(
                f.0.join("src/main.wi"),
                format!("fn empty() {{}} fn main() {{ {statement} }}"),
            )
            .unwrap();
            let output = f.run(&["check", "."]);
            let text = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{statement}");
            assert_eq!(text.contains("E0201"), mismatch, "{statement}: {text}");
            if !mismatch {
                assert!(text.contains("E0350"), "{text}");
            }
        }
    }
}

#[test]
fn contract_impact_and_effects_explain_bodyless_declarations() {
    for (label, interface, implementation, expected) in [
        (
            "contract",
            "pub interface I { fn pick(self) -> i64; }",
            "pub class A implements api::I { pub fn pick(self) -> i64 { return 1; } }",
            "implementation::A::pick",
        ),
        (
            "default",
            "pub interface I { fn pick(self) -> i64 { return 2; } }",
            "pub class A implements api::I {}",
            "api::I::pick",
        ),
    ] {
        let f = Fixture::new();
        fs::write(f.0.join("src/api.wi"), interface).unwrap();
        fs::write(
            f.0.join("src/implementation.wi"),
            format!("import api; {implementation}"),
        )
        .unwrap();
        fs::write(f.0.join("src/main.wi"), "import api; import implementation; fn call(x: api::I) -> i64 { return x.pick(); } fn main() { println(call(new implementation::A())); }").unwrap();
        f.json(&["symbol", "api::I::pick"], 0);
        f.json(&["refs", "api::I::pick"], 0);
        let result = f.json(&["impact", "api::I::pick"], 0);
        let names: Vec<_> = result["result"]["impact"]["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|n| n["selector"].as_str())
            .collect();
        assert!(names.contains(&expected), "{label}: {result}");
        assert!(names.contains(&"main::call"), "{label}: {result}");
        if label == "contract" {
            let result = f.json(&["effects", "api::I::pick"], 1);
            assert!(
                result["result"]["reason"]
                    .as_str()
                    .unwrap()
                    .contains("no executable body")
            );
            let output = f.run(&["effects", "api::I::pick"]);
            assert!(String::from_utf8_lossy(&output.stdout).contains("implementing method"));
        }
    }
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        "interface I { fn pick(self) -> i64; } fn main() {}",
    )
    .unwrap();
    let result = f.json(&["impact", "main::I::pick"], 1);
    assert!(
        result["result"]["reason"]
            .as_str()
            .unwrap()
            .contains("no analyzed implementation")
    );
    let result = f.json(&["impact", "main::I"], 1);
    assert!(
        result["result"]["reason"]
            .as_str()
            .unwrap()
            .contains("function or method")
    );
}

#[test]
fn impact_groups_definitions_direct_and_indirect_callers() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        "interface Ev { fn score(self, n: i64) -> i64; }\nclass A implements Ev { pub fn score(self, n: i64) -> i64 { return n; } }\nclass B implements Ev { pub fn score(self, n: i64) -> i64 { return new A().score(n) + 1; } }\nclass C implements Ev { pub fn score(self, n: i64) -> i64 { return 3; } }\nclass Other { pub fn score(self, n: i64) -> i64 { return 9; } }\nfn dispatch(e: Ev) -> i64 { return e.score(1); }\nfn concrete() -> i64 { return new C().score(2); }\nfn both(e: Ev) -> i64 { return e.score(3) + dispatch(e); }\nfn via<T>(x: T, e: Ev) -> i64 { return e.score(4); }\nfn recurse(e: Ev, k: i64) -> i64 { if k == 0 { return e.score(5); } return recurse(e, k - 1); }\nfn apply(f: fn(i64) -> i64) -> i64 { return f(6); }\nfn hop1(e: Ev) -> i64 { return dispatch(e) + concrete(); }\nfn hop2(e: Ev) -> i64 { return hop1(e); }\nfn unrelated() -> i64 { return new Other().score(7); }\nfn main() {\n    let e: Ev = new B();\n    println(hop2(e));\n    println(both(e));\n    println(via(1, e));\n    println(via(true, e));\n    println(recurse(e, 2));\n    println(apply(|n: i64| -> i64 { return e.score(n); }));\n    println(unrelated());\n}\n",
    )
    .unwrap();
    let listing = |args: &[&str]| {
        let output = f.run(args);
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        let mut groups: Vec<(String, Vec<String>)> = vec![];
        for line in text
            .lines()
            .skip_while(|line| !line.starts_with("Affected functions:"))
            .skip(1)
            .take_while(|line| !line.starts_with("total="))
        {
            if line.starts_with("    ") {
                continue;
            }
            match line.strip_prefix("  ") {
                Some(name) => groups.last_mut().unwrap().1.push(name.into()),
                None => groups.push((line.into(), vec![])),
            }
        }
        (text, groups)
    };
    let names = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    // Interface method, any implementation and its own selector agree: the
    // implementations are definitions; dispatch, concrete-receiver, generic,
    // recursive and lambda bodies are direct; reach only through those is
    // indirect; a same-named unrelated method is absent.
    for selected in ["main::Ev::score", "main::A::score", "main::C::score"] {
        let (text, groups) = listing(&["impact", selected]);
        assert_eq!(
            groups,
            [
                (
                    "Definitions (the method, its overrides and implementations): 3".into(),
                    names(&["main::A::score", "main::B::score", "main::C::score"])
                ),
                (
                    "Direct callers: 6".into(),
                    names(&[
                        "main::both",
                        "main::concrete",
                        "main::dispatch",
                        "main::recurse",
                        "main::via",
                        "lambda src/main.wi:22:19",
                    ])
                ),
                (
                    "Indirect callers (only through another affected function): 4".into(),
                    names(&[
                        "main::apply (distance 2)",
                        "main::hop1 (distance 2)",
                        "main::main (distance 2)",
                        "main::hop2 (distance 3)",
                    ])
                ),
            ],
            "{selected}: {text}"
        );
        assert!(
            !text.contains("Other") && !text.contains("unrelated"),
            "{text}"
        );
        // JSON marks the same relation on every node, consistent with distance.
        let result = f.json(&["impact", selected], 0);
        for node in result["result"]["impact"]["nodes"].as_array().unwrap() {
            let expected = match node["distance"].as_u64().unwrap() {
                0 => "definition",
                1 => "direct-caller",
                _ => "indirect-caller",
            };
            assert_eq!(node["relation"], expected, "{result}");
        }
    }
    // A plain function has a single definition; a caller that is both direct
    // and indirect (`both`) is listed once, as direct.
    let (text, groups) = listing(&["impact", "main::dispatch"]);
    assert_eq!(
        groups,
        [
            ("Definition: 1".into(), names(&["main::dispatch"])),
            (
                "Direct callers: 2".into(),
                names(&["main::both", "main::hop1"])
            ),
            (
                "Indirect callers (only through another affected function): 2".into(),
                names(&["main::hop2 (distance 2)", "main::main (distance 2)"])
            ),
        ],
        "{text}"
    );
    // A same-named method of an unrelated class is its own family.
    let (text, groups) = listing(&["impact", "main::Other::score"]);
    assert_eq!(groups.len(), 3, "{text}");
    assert_eq!(
        groups[0].0,
        "Definitions (the method, its overrides and implementations): 1"
    );
    assert_eq!(
        groups[1],
        ("Direct callers: 1".into(), names(&["main::unrelated"])),
        "{text}"
    );
    // Truncation keeps whole-group counts in each header.
    let callers: String = (0..60)
        .map(|i| format!("fn c{i:02}() -> i64 {{ return leaf(); }}\n"))
        .collect();
    fs::write(
        f.0.join("src/main.wi"),
        format!("fn leaf() -> i64 {{ return 1; }}\n{callers}fn main() {{ println(c00()); }}\n"),
    )
    .unwrap();
    let (text, groups) = listing(&["impact", "main::leaf"]);
    assert_eq!(groups[0].0, "Definition: 1", "{text}");
    assert_eq!(groups[1].0, "Direct callers: 60", "{text}");
    assert_eq!(groups[1].1.len(), 49, "{text}");
    assert_eq!(groups.len(), 2, "{text}");
    assert!(text.contains("total=62 shown=50 truncated=true"), "{text}");
    let (text, groups) = listing(&["impact", "main::leaf", "--all"]);
    assert_eq!(groups[1].1.len(), 60, "{text}");
    assert_eq!(
        groups[2],
        (
            "Indirect callers (only through another affected function): 1".into(),
            names(&["main::main (distance 2)"])
        ),
        "{text}"
    );
    // No caller: only the definition group is printed.
    let (text, groups) = listing(&["impact", "main::main"]);
    assert_eq!(
        groups,
        [("Definition: 1".into(), names(&["main::main"]))],
        "{text}"
    );
}

#[test]
fn class_method_impact_includes_override_family_and_callers() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/base.wi"),
        include_str!("../tests/regressions/impact_override_family/src/base.wi"),
    )
    .unwrap();
    fs::write(
        f.0.join("src/children.wi"),
        include_str!("../tests/regressions/impact_override_family/src/children.wi"),
    )
    .unwrap();
    fs::write(
        f.0.join("src/main.wi"),
        include_str!("../tests/regressions/impact_override_family/src/main.wi"),
    )
    .unwrap();
    for selected in [
        "base::Base::label",
        "children::Left::label",
        "children::Leaf::label",
        "children::Right::label",
    ] {
        let result = f.json(&["impact", selected], 0);
        let nodes = result["result"]["impact"]["nodes"].as_array().unwrap();
        let names: Vec<_> = nodes
            .iter()
            .filter_map(|n| n["selector"].as_str())
            .collect();
        for expected in [
            "base::Base::label",
            "children::Left::label",
            "children::Leaf::label",
            "children::Right::label",
            "base::Base::summary",
            "children::Left::name",
            "children::Leaf::name_leaf",
            "children::Right::name",
            "main::call",
            "main::wrapper",
            "main::main",
        ] {
            assert!(
                names.contains(&expected),
                "{selected}: missing {expected}: {result}"
            );
        }
        assert!(!names.iter().any(|n| n.contains("Unrelated")), "{result}");
        let unique: std::collections::HashSet<_> =
            nodes.iter().map(|n| n["id"].as_str().unwrap()).collect();
        assert_eq!(unique.len(), nodes.len(), "{result}");
        for node in nodes.iter().filter(|n| {
            n["selector"]
                .as_str()
                .is_some_and(|s| s.ends_with("::label"))
        }) {
            assert_eq!(node["distance"], 0, "{result}");
            assert_eq!(node["relation"], "definition", "{result}");
        }
    }
    for (selected, excluded) in [
        ("base::Base::summary", "children::Left::label"),
        ("children::Unrelated::label", "base::Base::label"),
        ("main::call", "base::Base::label"),
    ] {
        let result = f.json(&["impact", selected], 0);
        assert!(
            !result["result"]["impact"]["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| n["selector"] == excluded),
            "{result}"
        );
    }
}

#[test]
fn class_method_impact_scaling_preserves_each_family_member_once() {
    for shape in ["chain", "fanout"] {
        for n in [4, 16, 64] {
            let f = Fixture::new();
            let mut source =
                String::from("open class C0 { pub open fn label(self) -> i64 { return 0; } }\n");
            for i in 1..n {
                let parent = if shape == "chain" { i - 1 } else { 0 };
                source.push_str(&format!("open class C{i} extends C{parent} {{ pub open override fn label(self) -> i64 {{ return {i}; }} }}\n"));
            }
            source.push_str("fn main() {}\n");
            fs::write(f.0.join("src/main.wi"), source).unwrap();
            for selected in [
                "main::C0::label".to_owned(),
                format!("main::C{}::label", n - 1),
            ] {
                let result = f.json(&["impact", &selected], 0);
                let impact = &result["result"]["impact"];
                let nodes = impact["nodes"].as_array().unwrap();
                assert_eq!(nodes.len(), n, "{shape}/{n}: {result}");
                for i in 0..n {
                    assert_eq!(
                        nodes
                            .iter()
                            .filter(|node| node["selector"] == format!("main::C{i}::label")
                                && node["distance"] == 0)
                            .count(),
                        1,
                        "{result}"
                    );
                }
                assert_eq!(impact["edge_visits"], 0, "{result}");
                assert_eq!(impact["truncated"], false, "{result}");
                println!(
                    "method-family shape={shape} members={n} selected={selected} nodes={} caller_edge_visits=0",
                    nodes.len()
                );
            }
        }
    }
}

#[test]
fn project_check_checks_unimported_sources_without_importing_names() {
    for (label, path, source, success) in [
        (
            "return mismatch",
            "junk.wi",
            "fn value() -> i64 { return \"bad\"; }",
            false,
        ),
        ("reserved keyword", "junk.wi", "fn override() {}", false),
        (
            "nested module",
            "nested/junk.wi",
            "fn value() -> i64 { return \"bad\"; }",
            false,
        ),
        (
            "directory module",
            "nested/mod.wi",
            "fn value() -> i64 { return \"bad\"; }",
            false,
        ),
        (
            "valid unused",
            "junk.wi",
            "fn value() -> i64 { return 1; }",
            true,
        ),
        (
            "private name collision",
            "junk.wi",
            "fn submit() {} fn main() {}",
            true,
        ),
        (
            "transitive dependency",
            "junk.wi",
            "import order; fn value() -> i64 { return order::submit(1); }",
            true,
        ),
        ("missing import", "junk.wi", "import missing;", false),
    ] {
        let f = Fixture::new();
        let file = f.0.join("src").join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, source).unwrap();
        let output = f.run(&["check", "."]);
        assert_eq!(
            output.status.success(),
            success,
            "{label}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        if !success {
            let diagnostics = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                diagnostics.contains("junk.wi") || diagnostics.contains("mod.wi"),
                "{label}: {diagnostics}"
            );
        }
        // Explicit source checks keep their reachable-source semantics.
        assert!(f.run(&["check", "src/main.wi"]).status.success(), "{label}");
    }
}

#[test]
fn constructor_local_selectors_accept_source_names_and_keep_overload_identity() {
    let f = Fixture::new();
    fs::write(f.0.join("src/order.wi"), "module order;\npub class Order {\n pub qty: i64;\n pub init(self, qty: i64) { let initial = qty; self.qty = initial; }\n pub fn value(self) -> i64 { let result = self.qty; return result; }\n}\npub fn submit(n: i64) -> i64 { return n; }\n").unwrap();
    for project in [false, true] {
        let extra = if project {
            vec![]
        } else {
            vec!["--source", "src/main.wi"]
        };
        for command in ["symbol", "refs", "type"] {
            for name in ["self", "qty", "initial"] {
                let plain = format!("order::Order::init::{name}");
                let numbered = format!("order::Order::init#0::{name}");
                let plain = f.json(&[vec![command, &plain], extra.clone()].concat(), 0);
                let numbered = f.json(&[vec![command, &numbered], extra.clone()].concat(), 0);
                assert_eq!(
                    plain["result"]["selected"]["id"],
                    numbered["result"]["selected"]["id"]
                );
                assert!(plain["result"]["selected"]["id"].is_string());
            }
        }
        for name in [
            "Order::init::qty",
            "init::initial",
            "order::Order::value::result",
        ] {
            f.json(&[vec!["symbol", name], extra.clone()].concat(), 0);
        }
        f.json(
            &[
                vec!["rename", "order::Order::init::qty", "amount", "--dry-run"],
                extra.clone(),
            ]
            .concat(),
            0,
        );
        f.json(
            &[
                vec![
                    "symbol",
                    "order::Order::init::initial",
                    "--kind",
                    "parameter",
                ],
                extra,
            ]
            .concat(),
            1,
        );
    }
    fs::write(f.0.join("src/main.wi"), "class C { pub n: i64; pub init(self) { let value = 1; self.n = value; } pub init(self, n: i64) { let value = n; self.n = value; } } fn main() { println(new C().n); }\n").unwrap();
    for name in [
        "main::C::init",
        "main::C::init::self",
        "main::C::init::value",
    ] {
        let ambiguous = f.json(&["symbol", name], 1);
        assert_eq!(ambiguous["status"], "ambiguous", "{ambiguous}");
        let candidates = ambiguous["result"]["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 2);
        assert_ne!(candidates[0]["selector"], candidates[1]["selector"]);
        for candidate in candidates {
            let chosen = f.json(&["symbol", candidate["selector"].as_str().unwrap()], 0);
            assert_eq!(chosen["result"]["selected"]["id"], candidate["id"]);
        }
    }
    // An explicit ordinal must never silently select another overload.
    f.json(&["symbol", "main::C::init#0::n"], 1);
    f.json(&["symbol", "main::C::init#1::n"], 0);
    f.json(&["symbol", "main::C::init#2::self"], 1);
}

#[test]
fn ambiguous_local_selectors_are_pasteable_in_every_output_format() {
    let f = Fixture::new();
    fs::write(f.0.join("src/main.wi"), "fn summarize(a: i64) -> i64 {\n let f = |a: i64| a + 1;\n if a > 0 { let a = 2; return f(a); }\n return a;\n}\nfn main() { println(summarize(1)); }\n").unwrap();
    for extra in [&[][..], &["--source", "src/main.wi"][..]] {
        for command in ["symbol", "refs", "type", "rename"] {
            let mut args = vec![command, "main::summarize::a"];
            if command == "rename" {
                args.extend(["amount", "--dry-run"]);
            }
            args.extend_from_slice(extra);
            let ambiguous = f.json(&args, 1);
            assert_eq!(ambiguous["status"], "ambiguous", "{ambiguous}");
            let candidates = ambiguous["result"]["candidates"].as_array().unwrap();
            assert_eq!(candidates.len(), 3, "{ambiguous}");
            let text = String::from_utf8(f.run(&args).stdout).unwrap();
            assert!(!text.contains("this position"), "{text}");
            if command == "type" {
                assert!(text.contains("this selector"), "{text}");
            }
            let displayed: Vec<_> = text
                .lines()
                .filter_map(|line| {
                    line.strip_prefix("  ")
                        .and_then(|line| line.split_whitespace().next())
                })
                .collect();
            assert_eq!(displayed.len(), candidates.len(), "{text}");
            let ndjson = f.run(&[args.clone(), vec!["--format", "ndjson"]].concat());
            assert_eq!(ndjson.status.code(), Some(1));
            let ndjson: Value = serde_json::from_slice(&ndjson.stdout).unwrap();
            assert_eq!(
                ndjson["result"]["candidates"],
                ambiguous["result"]["candidates"]
            );
            let mut ids = std::collections::BTreeSet::new();
            for (candidate, shown) in candidates.iter().zip(displayed) {
                let selector = candidate["selector"].as_str().unwrap();
                assert_eq!(shown, selector, "{text}");
                let chosen = f.json(&[&["symbol", shown][..], extra].concat(), 0);
                assert_eq!(chosen["result"]["selected"]["id"], candidate["id"]);
                assert!(ids.insert(candidate["id"].as_str().unwrap()));
                let mut round_trip = vec![command, shown];
                if command == "rename" {
                    round_trip.extend(["amount", "--dry-run"]);
                }
                round_trip.extend_from_slice(extra);
                f.json(&round_trip, 0);
            }
        }
        // Filtering a mixed binding/parameter collision preserves reusable positions.
        let binding = f.json(
            &[
                &["symbol", "main::summarize::a", "--kind", "binding"][..],
                extra,
            ]
            .concat(),
            0,
        );
        let selector = binding["result"]["selected"]["selector"].as_str().unwrap();
        let chosen = f.json(&[&["symbol", selector][..], extra].concat(), 0);
        assert_eq!(
            chosen["result"]["selected"]["id"],
            binding["result"]["selected"]["id"]
        );
        let unknown = f.json(&[&["symbol", "main::summarize::aa"][..], extra].concat(), 1);
        assert_eq!(unknown["status"], "unknown", "{unknown}");
        let suggestions = unknown["result"]["suggestions"].as_array().unwrap();
        assert!(suggestions.len() >= 3, "{unknown}");
        let mut ids = std::collections::BTreeSet::new();
        for suggestion in suggestions {
            let chosen = f.json(
                &[&["symbol", suggestion.as_str().unwrap()][..], extra].concat(),
                0,
            );
            assert!(
                ids.insert(
                    chosen["result"]["selected"]["id"]
                        .as_str()
                        .unwrap()
                        .to_owned()
                )
            );
        }
    }
}

#[test]
fn ambiguity_retry_hints_cover_commands_kinds_and_formats() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        include_str!("../example/semantic_ambiguity.wi"),
    )
    .unwrap();
    for (selector, kinds) in [
        ("main::Counter::advance", ["field", "method"]),
        ("Twin", ["class", "variant"]),
        ("main::shadow::value", ["binding", "parameter"]),
        ("main", ["function", "module"]),
    ] {
        for command in [
            "symbol",
            "type",
            "refs",
            "references",
            "impact",
            "effects",
            "rename",
            "parallel",
        ] {
            let mut args = vec![command, selector];
            if command == "rename" {
                args.extend(["replacement", "--dry-run"]);
            }
            let value = f.json(&args, 1);
            assert_eq!(value["status"], "ambiguous", "{args:?}: {value}");
            let candidates = value["result"]["candidates"].as_array().unwrap();
            assert_eq!(candidates.len(), 2, "{value}");
            let mut actual_kinds: Vec<_> = candidates
                .iter()
                .map(|c| c["kind"].as_str().unwrap())
                .collect();
            actual_kinds.sort();
            assert_eq!(actual_kinds, kinds);
            let output = f.run(&args);
            assert_eq!(output.status.code(), Some(1));
            let text = String::from_utf8(output.stdout).unwrap();
            let output = f.run(&[args.clone(), vec!["--format", "ndjson"]].concat());
            assert_eq!(output.status.code(), Some(1));
            let ndjson: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(
                ndjson["result"]["candidates"],
                value["result"]["candidates"]
            );
            for candidate in candidates {
                let kind = candidate["kind"].as_str().unwrap();
                let retry = candidate["selector"].as_str().unwrap();
                let position = candidate["position_selector"].as_str().unwrap();
                assert!(text.contains(&format!("--kind {kind}")), "{text}");
                assert!(
                    text.contains(&format!("position selector `{position}`")),
                    "{text}"
                );
                for chosen in [retry, position] {
                    let selected = f.json(&["symbol", chosen, "--kind", kind], 0);
                    assert_eq!(selected["result"]["selected"]["id"], candidate["id"]);
                    let mut retry_args = args.clone();
                    retry_args[1] = chosen;
                    retry_args.extend(["--kind", kind]);
                    let output = f.run(&[retry_args, vec!["--format", "json"]].concat());
                    let selected: Value = serde_json::from_slice(&output.stdout).unwrap();
                    // Non-callables may be unanalyzed by effects/impact/parallel;
                    // module rename is unsupported. Resolution must still succeed.
                    assert_ne!(selected["status"], "ambiguous", "{selected}");
                    assert_ne!(selected["status"], "unknown", "{selected}");
                    assert_ne!(selected["status"], "invalid", "{selected}");
                    if command == "rename" && kind == "module" {
                        assert!(
                            selected["message"]
                                .as_str()
                                .unwrap()
                                .contains("unsupported rename target"),
                            "{selected}"
                        );
                    } else {
                        assert_ne!(selected["status"], "error", "{selected}");
                    }
                }
            }
        }
    }
    assert_eq!(
        fs::read_to_string(f.0.join("src/main.wi")).unwrap(),
        include_str!("../example/semantic_ambiguity.wi")
    );
}

#[test]
fn kind_accepting_commands_document_the_filter() {
    let f = Fixture::new();
    for command in [
        "overview",
        "symbol",
        "type",
        "refs",
        "references",
        "impact",
        "effects",
        "rename",
        "parallel",
        "suggest",
    ] {
        for args in [vec![command, "--help"], vec!["help", command]] {
            let output = f.run(&args);
            assert!(output.status.success(), "{args:?}");
            let text = String::from_utf8(output.stdout).unwrap();
            assert!(text.contains("--kind"), "{args:?}: {text}");
            if command != "overview" {
                assert!(text.contains("--module"), "{args:?}: {text}");
            }
        }
    }
    let output = f.run(&["--help"]);
    let text = String::from_utf8(output.stdout).unwrap();
    for line in text
        .lines()
        .filter(|line| line.contains("willow rename ") || line.contains("willow suggest parallel "))
    {
        assert!(
            line.contains("--kind") && line.contains("--module"),
            "{line}"
        );
    }
}

#[test]
fn ambiguity_retries_preserve_source_filters_and_absolute_unicode_paths() {
    let f = Fixture::new();
    let source = "class A { pub static fn same() -> i64 { return 1; } }\nclass B { pub fn same(self) -> i64 { return 2; } }\nfn main() {}\n";
    let path = f.0.join("src/猫 source.wi");
    fs::write(&path, source).unwrap();
    for command in [
        "symbol", "type", "refs", "impact", "effects", "rename", "parallel", "suggest",
    ] {
        let mut args = vec![command];
        if command == "suggest" {
            args.push("parallel");
        }
        let selector_index = args.len();
        args.push("same");
        if command == "rename" {
            args.extend(["renamed", "--dry-run"]);
        }
        args.extend([
            "--source",
            path.to_str().unwrap(),
            "--kind",
            "method",
            "--module",
            "猫 source",
            "--absolute-paths",
        ]);
        let value = f.json(&args, 1);
        assert_eq!(value["status"], "ambiguous", "{value}");
        let output = f.run(&args);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(text.contains("--kind method"), "{text}");
        assert!(!text.contains("--kind static method"), "{text}");
        for candidate in value["result"]["candidates"].as_array().unwrap() {
            let position = candidate["position_selector"].as_str().unwrap();
            // Rename keeps its established workspace-relative display policy.
            if command != "rename" {
                assert!(position.starts_with(path.to_str().unwrap()), "{value}");
            }
            assert!(
                text.contains(&format!("position selector `{position}`")),
                "{text}"
            );
            let mut retry = args.clone();
            retry[selector_index] = position;
            let value = f.json(&retry, 0);
            assert_eq!(value["status"], "ok", "{retry:?}: {value}");
        }
        let output = f.run(&[args, vec!["--format", "ndjson"]].concat());
        assert_eq!(output.status.code(), Some(1));
        let ndjson: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            ndjson["result"]["candidates"],
            value["result"]["candidates"]
        );
    }
    assert_eq!(fs::read_to_string(path).unwrap(), source);
}

#[test]
fn function_rename_preserves_same_named_module_declarations() {
    for module in ["order", "outer::order"] {
        let f = Fixture::new();
        fs::remove_file(f.0.join("src/order.wi")).unwrap();
        let path = f.0.join(format!("src/{}.wi", module.replace("::", "/")));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let before = format!("module {module};\npub fn order(n: i64) -> i64 {{ return n + 1; }}\n");
        let caller = format!("import {module};\nfn main() {{ println(order::order(1)); }}\n");
        fs::write(&path, &before).unwrap();
        fs::write(f.0.join("src/main.wi"), &caller).unwrap();
        let selector = format!("{module}::order");
        let value = f.json(
            &[
                "rename",
                &selector,
                "renamed",
                "--kind",
                "function",
                "--dry-run",
                "--diff",
            ],
            0,
        );
        assert_eq!(value["result"]["declarations"], 1, "{value}");
        assert_eq!(value["result"]["references"], 1, "{value}");
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        let value = f.json(&["rename", &selector, "renamed", "--kind", "function"], 0);
        assert_eq!(value["status"], "ok", "{value}");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            before.replace("fn order(", "fn renamed(")
        );
        assert_eq!(
            fs::read_to_string(f.0.join("src/main.wi")).unwrap(),
            caller.replace("::order(", "::renamed(")
        );
        let output = f.run(&["check"]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn ambiguity_suggestion_hints_explain_non_callable_candidates() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        include_str!("../example/semantic_ambiguity.wi"),
    )
    .unwrap();
    let args = ["suggest", "parallel", "main::Counter::advance"];
    let value = f.json(&args, 1);
    assert_eq!(value["status"], "ambiguous", "{value}");
    let output = f.run(&args);
    let text = String::from_utf8(output.stderr).unwrap();
    assert!(
        text.contains("not a callable body; inspect with willow symbol:"),
        "{text}"
    );
    for candidate in value["result"]["candidates"].as_array().unwrap() {
        let kind = candidate["kind"].as_str().unwrap();
        let position = candidate["position_selector"].as_str().unwrap();
        assert!(text.contains(&format!("--kind {kind}")), "{text}");
        assert!(
            text.contains(&format!("position selector `{position}`")),
            "{text}"
        );
        let selected = f.json(&["symbol", position, "--kind", kind], 0);
        assert_eq!(selected["result"]["selected"]["id"], candidate["id"]);
    }
}

#[test]
fn local_selectors_accept_unique_names_and_disambiguate_shadowing() {
    let f = Fixture::new();
    fs::write(f.0.join("src/main.wi"), "fn serve(arg: i64) { let mut running = arg; if true { let slot = 1; println(slot); } if false { let slot = 2; println(slot); } println(running); }\nfn customer() { let r = 1; println(r); }\nfn main() { serve(1); }\n").unwrap();
    for command in ["symbol", "refs", "type"] {
        for name in ["main::serve::running", "main::serve::arg"] {
            assert_eq!(f.json(&[command, name], 0)["status"], "ok");
        }
    }
    let rename = f.json(
        &["rename", "main::serve::running", "active", "--dry-run"],
        0,
    );
    assert_eq!(rename["status"], "ok");
    let ambiguous = f.json(&["symbol", "main::serve::slot"], 1);
    assert_eq!(ambiguous["status"], "ambiguous", "{ambiguous}");
    let candidates = ambiguous["result"]["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2);
    for candidate in candidates {
        f.json(&["symbol", candidate["selector"].as_str().unwrap()], 0);
    }
    let unknown = f.json(&["symbol", "main::serve::runn"], 1);
    let suggestions = unknown["result"]["suggestions"].as_array().unwrap();
    assert_eq!(suggestions.len(), 1, "{unknown}");
    assert!(suggestions[0].as_str().unwrap().ends_with("serve::running"));
}

#[test]
fn invalid_locations_report_requested_coordinates_and_valid_ranges() {
    let f = Fixture::new();
    let source = "fn main() {\n    // 日本😀\n}\n";
    fs::write(f.0.join("src/main.wi"), source).unwrap();
    for command in [
        "type",
        "symbol",
        "refs",
        "effects",
        "impact",
        "rename",
        "references",
        "parallel",
    ] {
        for (position, expected) in [
            (
                "0:7",
                "invalid-location: line is out of range: requested line 0, column 7; source has 4 lines (valid line range: 1..=4)",
            ),
            (
                "5:7",
                "invalid-location: line is out of range: requested line 5, column 7; source has 4 lines (valid line range: 1..=4)",
            ),
            (
                "2:0",
                "invalid-location: column is out of range: requested line 2, column 0; valid column range: 1..=11 (Unicode scalar values, end-of-line position included)",
            ),
            (
                "2:12",
                "invalid-location: column is out of range: requested line 2, column 12; valid column range: 1..=11 (Unicode scalar values, end-of-line position included)",
            ),
        ] {
            for format in ["human", "json", "ndjson"] {
                for mode in ["--project-dir", "--source"] {
                    // Position paths are relative to the analyzed workspace;
                    // standalone analysis uses the entry file's directory.
                    let file = if mode == "--source" {
                        "main.wi"
                    } else {
                        "src/main.wi"
                    };
                    let selector = format!("{file}:{position}");
                    let mut args = vec![command, &selector];
                    if command == "rename" {
                        args.extend(["other", "--dry-run"]);
                    }
                    args.extend([
                        "--format",
                        format,
                        mode,
                        if mode == "--source" {
                            "src/main.wi"
                        } else {
                            "."
                        },
                    ]);
                    let output = f.run(&args);
                    let stdout = String::from_utf8(output.stdout).unwrap();
                    let stderr = String::from_utf8(output.stderr).unwrap();
                    assert_eq!(output.status.code(), Some(1), "{args:?}: {stdout}{stderr}");
                    if format == "human" {
                        assert!(
                            format!("{stdout}{stderr}").contains(expected),
                            "{args:?}: {stdout}{stderr}"
                        );
                    } else {
                        let value: Value = serde_json::from_str(&stdout).unwrap();
                        assert_eq!(value["message"], expected, "{args:?}: {value}");
                    }
                }
            }
        }
    }
    assert_eq!(fs::read_to_string(f.0.join("src/main.wi")).unwrap(), source);
}

#[test]
fn missing_position_symbols_explain_token_and_nearest_identifier() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        "fn main() {\n    let value: i64 = 1;\n    println(value);\n}\n",
    )
    .unwrap();
    for command in ["symbol", "refs", "type", "effects", "impact", "rename"] {
        for (position, found) in [
            ("src/main.wi:2:14", "token `:`"),
            ("src/main.wi:2:1", "whitespace"),
            ("src/main.wi:2:24", "end of line"),
        ] {
            let mut args = vec![command, position];
            if command == "rename" {
                args.extend(["other", "--dry-run"]);
            }
            let value = f.json(&args, 1);
            assert_eq!(value["status"], "unknown", "{value}");
            let reason = value["result"]["reason"].as_str().unwrap();
            assert!(reason.contains(found), "{value}");
            assert!(
                reason.contains(if found == "end of line" {
                    "`i64` at 2:16"
                } else {
                    "`value` at 2:9"
                }),
                "{value}"
            );
            let out = f.run(&args);
            assert!(String::from_utf8(out.stdout).unwrap().contains(found));
        }
    }
    for (position, reason) in [
        ("src/missing.wi:1:1", "source file not found"),
        ("src/main.wi:99:1", "line is out of range"),
        ("src/main.wi:2:99", "column is out of range"),
    ] {
        let value = f.json(&["symbol", position], 1);
        assert!(value.to_string().contains(reason), "{value}");
    }
}

#[test]
fn async_capture_diagnostic_explains_nested_field_without_package_hash() {
    let f = Fixture::new();
    fs::write(f.0.join("src/order.wi"), "module order;\nimport std::collections::Array;\npub class Inner { pub inboxes: Array<Channel<i64>>; }\npub class Bank { pub inner: Inner; }\npub fn consume(bank: Bank) {}\n").unwrap();
    fs::write(
        f.0.join("src/main.wi"),
        "import order;\nfn call(bank: order::Bank) { spawn order::consume(bank); }\nfn main() {}\n",
    )
    .unwrap();
    let out = f.run(&["check"]);
    assert!(!out.status.success());
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains("E2408"), "{text}");
    assert!(!text.contains("$pkg"), "{text}");
    for part in [
        "order::Bank",
        "inner:",
        "inboxes: Array<Channel<i64>>",
        "FrozenArray via .freeze()",
        "Mutex<Array<T>> when the elements are Send",
    ] {
        assert!(text.contains(part), "missing {part}: {text}");
    }
}

#[test]
fn suspension_evidence_preserves_await_sites_alongside_locks() {
    use willow_compiler::semantic::effects::RuntimeEffects as E;
    let f = Fixture::new();
    for (mode, ty) in [
        ("lock", "Mutex"),
        ("lock read", "RwLock"),
        ("lock write", "RwLock"),
    ] {
        for first in [false, true] {
            let lock = format!("    {mode} m as v {{ }}\n");
            let waits = "    sleep(0);\n    yield();\n";
            let body = if first {
                format!("{waits}{lock}")
            } else {
                format!("{lock}{waits}")
            };
            fs::write(
                f.0.join("src/main.wi"),
                format!("fn watch(m: {ty}<i64>) {{\n{body}}}\nfn main() {{}}\n"),
            )
            .unwrap();
            let expected = if first { [2, 3] } else { [3, 4] };
            for source in [false, true] {
                let mut args = vec!["effects", "main::watch", "--all"];
                if source {
                    args.extend(["--source", "src/main.wi"]);
                }
                let mut json_args = args.clone();
                json_args.push("--explain");
                let value = f.json(&json_args, 0);
                let evidence = value["result"]["effect_evidence"].as_array().unwrap();
                let awaits: Vec<_> = evidence
                    .iter()
                    .filter(|e| {
                        e["effect"] == E::MAY_SUSPEND.bits()
                            && e["witness"]["cause"]["operation"] == "await"
                    })
                    .collect();
                assert_eq!(awaits.len(), 2, "{value}");
                for (site, line) in awaits.iter().zip(expected) {
                    assert_eq!(
                        site["witness"]["cause"]["location"]["line"], line,
                        "{value}"
                    );
                    assert_eq!(site["witness"]["cause"]["location"]["column"], 5);
                    assert_eq!(site["witness"]["awaited_type"], "void");
                    assert_eq!(site["task_relationship"]["kind"], "await");
                }
                assert!(
                    evidence.iter().any(|e| e["effect"] == E::MAY_SUSPEND.bits()
                        && e["witness"]["cause"]["operation"] == "lock"),
                    "{value}"
                );
                for explain in [false, true] {
                    let mut args = args.clone();
                    // `--all` lifts caps only inside a detail mode.
                    args.push(if explain { "--explain" } else { "--verbose" });
                    let out = f.run(&args);
                    assert!(out.status.success());
                    let text = String::from_utf8(out.stdout).unwrap();
                    for line in expected {
                        assert!(text.contains(&format!("main.wi:{line}:5")), "{text}");
                    }
                    assert!(text.contains("operation=lock"), "{text}");
                }
            }
        }
    }
}

#[test]
fn suspension_evidence_all_preserves_large_await_loop_body() {
    let f = Fixture::new();
    for n in [8, 32, 64] {
        let waits = "    sleep(0);\n".repeat(n);
        fs::write(f.0.join("src/main.wi"), format!("fn watch(m: Mutex<i64>) {{\n  let mut i = 0;\n  while i < 1 {{\n    lock m as v {{ }}\n{waits}    i += 1;\n  }}\n}}\nfn main() {{}}\n")).unwrap();
        for all in [false, true] {
            let mut args = vec!["effects", "main::watch", "--verbose"];
            if all {
                args.push("--all");
            }
            let out = f.run(&args);
            assert!(out.status.success());
            let text = String::from_utf8(out.stdout).unwrap();
            if all {
                assert_eq!(text.matches("operation=await").count(), n, "{text}");
                for line in 5..5 + n {
                    assert!(text.contains(&format!("main.wi:{line}:5")), "{text}");
                }
                assert!(text.contains("operation=lock"), "{text}");
            } else {
                assert!(text.matches("operation=await").count() <= 50, "{text}");
            }
        }
    }
}

#[test]
fn locks_have_suspend_compiler_evidence_after_await_and_in_callers() {
    let f = Fixture::new();
    for (mode, ty) in [
        ("lock", "Mutex"),
        ("lock read", "RwLock"),
        ("lock write", "RwLock"),
    ] {
        fs::write(f.0.join("src/main.wi"), format!("fn fees(m: {ty}<i64>) -> i64 {{\n    let mut out = 0;\n    {mode} m as value {{ out = value; }}\n    return out;\n}}\nfn transfer(m: {ty}<i64>) {{\n    sleep(0);\n    {mode} m as value {{ }}\n}}\nfn relay(m: {ty}<i64>) {{ spawn fees(m); }}\nfn main() {{}}\n")).unwrap();
        for (name, line) in [("fees", 3), ("transfer", 8), ("relay", 3)] {
            let value = f.json(&["effects", &format!("main::{name}"), "--explain"], 0);
            let evidence = value["result"]["effect_evidence"].as_array().unwrap();
            assert!(
                evidence.iter().any(|e| e["status"] == "compiler-fact"
                    && e["witness"]["cause"]["operation"] == "lock"
                    && e["witness"]["cause"]["location"]["line"] == line),
                "{mode} {name}: {value}"
            );
        }
    }
}

#[test]
fn lock_evidence_names_locked_value_type_and_mode_end_to_end() {
    let f = Fixture::new();
    fs::write(f.0.join("src/store.wi"), "module store;\npub enum Level { Low, High(i64) }\npub class Holder {\n    pub cache: Mutex<i64>;\n    pub init(self, cache: Mutex<i64>) { self.cache = cache; }\n}\n").unwrap();
    let long = "a_lock_operand_name_that_is_deliberately_much_longer_than_the_eighty_character_cap";
    fs::write(f.0.join("src/main.wi"), format!("import store;\nimport store::Level;\nfn plain(m: Mutex<i64>) {{\n    lock m as v {{ }}\n}}\nfn reader(read: RwLock<Level>) {{\n    lock read read as v {{ }}\n}}\nfn writer(cache: RwLock<Level>) {{\n    lock write cache as mut v {{ v = Level::High(2); }}\n}}\nfn field(h: store::Holder) {{\n    lock h\n        .cache as v {{ }}\n}}\nfn wide({long}: Mutex<i64>) {{\n    lock {long} as v {{ }}\n}}\nfn relay(m: Mutex<i64>) {{ spawn plain(m); }}\nfn same<T>(x: T) -> T {{ return x; }}\nfn main() {{ println(same(1)); }}\n")).unwrap();
    // `same<T>` keeps generic presentation active; displays must not depend on it.
    let truncated = format!("{}…", &long[..80]);
    for (name, expression, mode, ty, line, column) in [
        ("plain", "m", "lock", "Mutex<i64>", 4, 10),
        ("relay", "m", "lock", "Mutex<i64>", 4, 10),
        ("reader", "read", "lock read", "RwLock<store::Level>", 7, 15),
        (
            "writer",
            "cache",
            "lock write",
            "RwLock<store::Level>",
            10,
            16,
        ),
        ("field", "h.cache", "lock", "Mutex<i64>", 13, 10),
        ("wide", truncated.as_str(), "lock", "Mutex<i64>", 17, 10),
    ] {
        let value = f.json(&["effects", &format!("main::{name}"), "--explain"], 0);
        let evidence = value["result"]["effect_evidence"].as_array().unwrap();
        let lock = evidence
            .iter()
            .map(|e| &e["witness"]["cause"]["lock"])
            .find(|lock| lock.is_object())
            .unwrap_or_else(|| panic!("{name}: {value}"));
        assert_eq!(lock["expression"], expression, "{name}: {lock}");
        assert_eq!(lock["mode"], mode, "{name}: {lock}");
        assert_eq!(lock["type_display"], ty, "{name}: {lock}");
        assert_eq!(lock["target"]["path"], "src/main.wi", "{name}: {lock}");
        assert_eq!(lock["target"]["line"], line, "{name}: {lock}");
        assert_eq!(lock["target"]["column"], column, "{name}: {lock}");
        // `type` keeps the compiler's exact value; only the display is canonical.
        assert!(lock["type"].is_array(), "{name}: {lock}");
        // A caller's own witnesses exclude the callee's lock; it arrives via evidence.
        let witnesses = value["result"]["compiler_witnesses"].to_string();
        assert_eq!(
            witnesses.contains(&format!("\"type_display\":\"{ty}\"")),
            name != "relay",
            "{name}: {witnesses}"
        );
        let human = f.run(&["effects", &format!("main::{name}"), "--verbose"]);
        let text = String::from_utf8_lossy(&human.stdout);
        let suffix = match mode {
            "lock read" => " (read)",
            "lock write" => " (write)",
            _ => "",
        };
        assert!(
            text.contains(&format!("locked={expression}: {ty}{suffix}")),
            "{name}: {text}"
        );
        let explain = f.run(&["effects", &format!("main::{name}"), "--explain"]);
        let text = String::from_utf8_lossy(&explain.stdout);
        assert!(
            text.contains(&format!("{expression}: {ty}{suffix}")),
            "{name}: {text}"
        );
    }
}

#[test]
fn mismatch_diagnostics_keep_dependency_type_names_distinct() {
    let f = Fixture::new();
    fs::create_dir_all(f.0.join("ledger/src")).unwrap();
    fs::write(
        f.0.join("ledger/project.toml"),
        "[willow]\nmanifest-version=1\n[project]\nname='ledger'\nversion='1.0.0'\n",
    )
    .unwrap();
    fs::write(
        f.0.join("ledger/src/order.wi"),
        "module order; pub class Bank {} pub fn make() -> Bank { return new Bank(); }\n",
    )
    .unwrap();
    let manifest = fs::read_to_string(f.0.join("project.toml")).unwrap();
    fs::write(
        f.0.join("project.toml"),
        format!("{manifest}\n[dependencies]\nexternal={{path='ledger'}}\n"),
    )
    .unwrap();
    fs::write(
        f.0.join("src/order.wi"),
        "module order; pub class Bank {} pub fn make() -> Bank { return new Bank(); }\n",
    )
    .unwrap();
    fs::write(f.0.join("src/main.wi"), "import order; import external::order as other;\nfn takes(bank: order::Bank) {}\nfn wrong() { takes(other::make()); }\nfn main() {}\n").unwrap();
    let out = f.run(&["check"]);
    assert!(!out.status.success());
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!text.contains("$pkg"), "{text}");
    assert!(text.contains("order::Bank"), "{text}");
    assert!(text.contains("ledger::order::Bank"), "{text}");
}

#[test]
fn semantic_outputs_present_awaited_nominal_types_in_every_format() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/model.wi"),
        "module model; pub class Item {}\npub fn make() -> Result<Item, String> { return Ok(new Item()); }\n",
    )
    .unwrap();
    fs::write(
        f.0.join("src/main.wi"),
        "import model;\nfn relay() -> Result<model::Item, String> { return (spawn model::make()).join(); }\nfn main() { let task = spawn relay(); let item = task.join(); }\n",
    )
    .unwrap();
    for project in [false, true] {
        for format in ["human", "json", "ndjson"] {
            for (command, selector) in [
                ("effects", "main::main"),
                ("effects", "main::relay"),
                ("type", "main::main::task"),
                ("type", "model::Item"),
                ("symbol", "model::make"),
                ("refs", "model::Item"),
                ("impact", "model::make"),
            ] {
                let mut args = vec![command, selector, "--format", format, "--all"];
                if command == "effects" {
                    args.push("--explain");
                }
                if !project {
                    args.extend(["--source", "src/main.wi"]);
                }
                let out = f.run(&args);
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                assert!(out.status.success(), "{args:?}: {text}");
                for internal in ["$pkg", "$local", "$mono$", "$Tuple", "$receiver"] {
                    assert!(!text.contains(internal), "{args:?}: {text}");
                }
                if command == "effects" {
                    assert!(
                        text.contains("Waiting on Task<Result<model::Item, String>>"),
                        "{args:?}: {text}"
                    );
                }
                if command == "type" && selector.ends_with("task") {
                    assert!(text.contains("Task<Result<model::Item, String>>"), "{text}");
                }
            }
        }
    }
}

#[test]
fn semantic_outputs_keep_dependency_await_types_distinct() {
    let f = Fixture::new();
    fs::create_dir_all(f.0.join("ledger/src")).unwrap();
    fs::write(
        f.0.join("ledger/project.toml"),
        "[willow]\nmanifest-version=1\n[project]\nname='ledger'\nversion='1.0.0'\n",
    )
    .unwrap();
    let model = "module model; pub class Item {}\npub fn make() -> Result<Item, String> { return Ok(new Item()); }\n";
    fs::write(f.0.join("ledger/src/model.wi"), model).unwrap();
    fs::write(f.0.join("src/model.wi"), model).unwrap();
    let manifest = fs::read_to_string(f.0.join("project.toml")).unwrap();
    fs::write(
        f.0.join("project.toml"),
        format!("{manifest}\n[dependencies]\nexternal={{path='ledger'}}\n"),
    )
    .unwrap();
    fs::write(
        f.0.join("src/main.wi"),
        "import model; import external::model as other;\nfn same<T>(x: T) -> T { return x; }\nfn main() {\nlet local = spawn model::make(); let remote = spawn other::make();\nlet a = local.join(); let b = remote.join();\nlet c = (spawn other::make()).join_result();\nprintln(same(1));\n}\n",
    )
    .unwrap();
    for format in ["human", "json", "ndjson"] {
        for (command, selector, expected) in [
            (
                "effects",
                "main::main",
                "Task<Result<ledger::model::Item, String>>",
            ),
            (
                "type",
                "main::main::local",
                "Task<Result<model::Item, String>>",
            ),
            (
                "type",
                "main::main::remote",
                "Task<Result<ledger::model::Item, String>>",
            ),
            ("symbol", "main::main::b", "ledger::model::Item"),
            ("impact", "main::main", "main::main"),
        ] {
            let mut args = vec![command, selector, "--format", format, "--all"];
            if command == "effects" {
                args.push("--explain");
            }
            let out = f.run(&args);
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(out.status.success(), "{args:?}: {text}");
            for internal in ["$pkg", "$local", "$mono$", "$Tuple", "$receiver"] {
                assert!(!text.contains(internal), "{args:?}: {text}");
            }
            assert!(text.contains(expected), "{args:?}: {text}");
            if command == "effects" {
                for ty in [
                    "Task<Result<model::Item, String>>",
                    "Task<Result<ledger::model::Item, String>>",
                ] {
                    assert!(text.contains(&format!("Waiting on {ty}")), "{text}");
                }
                if format == "json" {
                    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
                    for evidence in ["effect_evidence", "compiler_witnesses"] {
                        let rows = value["result"][evidence].as_array().unwrap();
                        assert!(
                            rows.iter()
                                .any(|row| row["witness"]["awaited_type"] == expected),
                            "{text}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn semantic_await_witness_types_match_type_queries() {
    for (argument, value, expected) in [
        ("", "", "Task<main::Item>"),
        ("i64", "42", "Task<model::Box<i64>>"),
        (
            "Result<Item, String>",
            "Ok(new Item())",
            "Task<model::Box<Result<model::Item, String>>>",
        ),
        ("(i64, bool)", "(42, true)", "Task<model::Box<(i64, bool)>>"),
    ] {
        let f = Fixture::new();
        let (prefix, declaration, item, value) = if !argument.is_empty() {
            fs::write(
                f.0.join("src/model.wi"),
                format!("module model; pub class Item {{}} pub class Box<T> {{ pub value: T; }}\npub fn make() -> Box<{argument}> {{ return new Box<{argument}>({value}); }}\n"),
            )
            .unwrap();
            (
                "import model;",
                "",
                expected
                    .strip_prefix("Task<")
                    .unwrap()
                    .strip_suffix('>')
                    .unwrap(),
                "spawn model::make()",
            )
        } else {
            (
                "",
                "class Item {} fn make() -> Item { return new Item(); }",
                "Item",
                "spawn make()",
            )
        };
        fs::write(
            f.0.join("src/main.wi"),
            format!("{prefix}\n{declaration}\nfn relay() -> {item} {{ let task = {value}; return task.join(); }}\nfn main() {{ let task = spawn relay(); let item = task.join(); }}\n"),
        ).unwrap();
        for owner in ["main", "relay"] {
            let binding = format!("main::{owner}::task");
            let ty = f.json(&["type", &binding], 0);
            let display = ty["result"]["type_display"].as_str().unwrap();
            assert_eq!(display, expected, "{ty}");
            for format in ["human", "json", "ndjson"] {
                let output = f.run(&[
                    "effects",
                    &format!("main::{owner}"),
                    "--format",
                    format,
                    "--explain",
                    "--all",
                ]);
                let text = String::from_utf8(output.stdout).unwrap();
                assert!(
                    output.status.success(),
                    "{text}\n{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                for internal in ["$pkg", "$local", "$mono$", "$Tuple", "$receiver"] {
                    assert!(!text.contains(internal), "{text}");
                }
                assert!(text.contains(&format!("Waiting on {display}")), "{text}");
                if format != "human" {
                    assert!(
                        text.contains(&format!(
                            "\"awaited_type\":{}",
                            serde_json::to_string(display).unwrap()
                        )),
                        "{text}"
                    );
                }
                if format == "json" {
                    let result: Value = serde_json::from_str(&text).unwrap();
                    for field in ["effect_evidence", "compiler_witnesses"] {
                        let witnesses: Vec<_> = result["result"][field]
                            .as_array()
                            .unwrap()
                            .iter()
                            .filter_map(|fact| fact["witness"]["awaited_type"].as_str())
                            .collect();
                        assert!(!witnesses.is_empty(), "{text}");
                        assert!(witnesses.iter().all(|&ty| ty == display), "{text}");
                    }
                }
            }
        }
    }
}

#[test]
fn semantic_void_types_use_source_spelling_in_every_output_format() {
    for (declaration, expected) in [
        ("fn work() {}", "Task<void>"),
        ("fn work() -> void {}", "Task<void>"),
        ("fn work() -> () {}", "Task<void>"),
        (
            "fn work() -> Option<void> { return None; }",
            "Task<Option<void>>",
        ),
        (
            "fn work() -> fn() -> void { return done; } fn done() {}",
            "Task<fn() -> void>",
        ),
    ] {
        let f = Fixture::new();
        fs::write(
            f.0.join("src/main.wi"),
            format!("{declaration}\nfn relay() {{ let task = spawn work(); task.join(); }}\nfn main() {{ relay(); }}\n"),
        ).unwrap();
        for format in ["human", "json", "ndjson"] {
            for (command, selector) in [
                ("effects", "main::relay"),
                ("effects", "main::main"),
                ("impact", "main::relay"),
                ("type", "main::relay::task"),
                ("symbol", "main::relay::task"),
            ] {
                for explain in [false, true] {
                    let mut args = vec![command, selector, "--format", format, "--all"];
                    if explain {
                        args.push("--explain");
                    }
                    let output = f.run(&args);
                    let text = String::from_utf8(output.stdout).unwrap();
                    assert!(
                        output.status.success(),
                        "{args:?}: {text} {}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                    for legacy in ["<()>", "-> ()", ", ()", "((),"] {
                        assert!(!text.contains(legacy), "{args:?}: {text}");
                    }
                    if command == "effects" && explain {
                        assert!(
                            text.contains(&format!("Waiting on {expected}")),
                            "{args:?}: {text}"
                        );
                        if format != "human" {
                            let value: Value = serde_json::from_str(&text).unwrap();
                            let witnesses = value["result"]["effect_evidence"].as_array().unwrap();
                            assert!(
                                witnesses
                                    .iter()
                                    .any(|fact| fact["witness"]["awaited_type"] == expected),
                                "{text}"
                            );
                        }
                    } else if matches!(command, "type" | "symbol") {
                        assert!(text.contains(expected), "{args:?}: {text}");
                    } else if command == "impact" {
                        assert!(
                            text.contains("main::relay") && text.contains("main::main"),
                            "{args:?}: {text}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn void_type_diagnostics_use_source_spelling_in_every_output_format() {
    let f = Fixture::new();
    for (source, expected) in [
        ("fn work(task: Task) {} fn main() {}", "Task<void>"),
        ("fn work(task: (,)) {} fn main() {}", "`void`"),
        (
            "fn done() {} fn work() { let task: i64 = spawn done(); } fn main() {}",
            "Task<void>",
        ),
    ] {
        fs::write(f.0.join("src/main.wi"), source).unwrap();
        for format in ["human", "json", "ndjson"] {
            let output = f.run(&["effects", "main::work", "--format", format]);
            assert!(!output.status.success());
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(text.contains(expected), "{format}: {text}");
            assert!(
                !text.contains("Task<()>") && !text.contains("`()`"),
                "{format}: {text}"
            );
            if format != "human" {
                let value: Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(value["status"], "error", "{value}");
            }
        }
        let output = f.run(&["check", ".", "--format", "ndjson"]);
        assert!(!output.status.success());
        let events: Vec<Value> = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let diagnostics: Vec<_> = events
            .iter()
            .filter(|event| event["event"] == "diagnostic")
            .collect();
        assert!(!diagnostics.is_empty(), "{events:?}");
        let text = serde_json::to_string(&diagnostics).unwrap();
        assert!(text.contains(expected), "{text}");
        assert!(
            !text.contains("Task<()>") && !text.contains("`()`"),
            "{text}"
        );
    }
}

#[test]
fn await_block_bounds_explain_lowering_without_blaming_locks() {
    use willow_compiler::semantic::effects::RuntimeEffects;
    for (mode, ty) in [
        ("lock", "Mutex"),
        ("lock read", "RwLock"),
        ("lock write", "RwLock"),
    ] {
        for (setup, wait, operand) in [
            ("", "sleep(0);", "void"),
            ("", "sleep(1);", "void"),
            ("", "yield();", "void"),
            ("let timer = spawn sleep(0);", "timer.join();", "Task<void>"),
        ] {
            let f = Fixture::new();
            fs::write(f.0.join("src/main.wi"), format!("fn fees(m: {ty}<i64>) {{ {mode} m as value {{ }} }}\nfn transfer(m: {ty}<i64>) {{\n{setup}\n{wait}\n{mode} m as value {{ }}\n}}\nfn relay(m: {ty}<i64>) {{ spawn transfer(m); }}\nfn main() {{}}\n")).unwrap();
            for name in ["transfer", "relay"] {
                let selector = format!("main::{name}");
                let result = f.json(&["effects", &selector, "--explain"], 0);
                let evidence = result["result"]["effect_evidence"].as_array().unwrap();
                assert!(
                    evidence
                        .iter()
                        .all(|e| e["effect"] != RuntimeEffects::MAY_BLOCK.bits()),
                    "{result}"
                );
                assert_eq!(
                    result["result"]["bounds"]["runtime"].as_u64().unwrap()
                        & u64::from(
                            RuntimeEffects::MAY_BLOCK.bits()
                                | RuntimeEffects::NO_PREEMPT_REGION.bits()
                        ),
                    0,
                    "{result}"
                );
                let waited = evidence
                    .iter()
                    .find(|e| {
                        e["effect"] == RuntimeEffects::MAY_SUSPEND.bits()
                            && e["witness"]["cause"]["operation"] == "await"
                            && e["witness"]["cause"]["location"]["line"] == 4
                    })
                    .unwrap();
                assert_eq!(waited["status"], "conservative-bound", "{result}");
                assert_eq!(waited["witness"]["awaited_type"], operand, "{result}");
                assert_eq!(
                    waited["task_relationship"]["kind"],
                    if name == "relay" { "spawn" } else { "await" },
                    "{result}"
                );
                let reason = waited["witness"]["reason"].as_str().unwrap();
                assert!(
                    reason.contains(operand)
                        && reason.contains("parks")
                        && reason.contains("no OS thread blocks"),
                    "{result}"
                );
                let output = f.run(&["effects", &selector, "--verbose"]);
                assert!(output.status.success());
                let text = String::from_utf8(output.stdout).unwrap();
                assert!(
                    text.contains("operation=await") && text.contains(reason),
                    "{text}"
                );
                assert!(!text.contains("typed-expression-lowering"), "{text}");
            }
            let fees = f.json(&["effects", "main::fees"], 0);
            assert_eq!(
                fees["result"]["bounds"]["runtime"].as_u64().unwrap()
                    & u64::from(RuntimeEffects::MAY_BLOCK.bits()),
                0,
                "{fees}"
            );
        }
    }
}

#[test]
fn async_task_await_parks_instead_of_blocking() {
    use willow_compiler::semantic::effects::RuntimeEffects as E;
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        "import std::collections::Array;\nclass Svc { pub fn run(self) -> i64 { return 3; } pub fn twice(self) -> i64 { let t = spawn n(); return 2 * t.join(); } }\nfn n() -> i64 { return 1; }\nfn u() { }\nfn s() -> String { return \"x\"; }\nfn b() -> bool { return true; }\nfn a1() -> i64 { let t = spawn n(); return t.join(); }\nfn a2() { let t = spawn u(); t.join(); }\nfn a3() { let t: Task<()> = spawn u(); t.join(); }\nfn a4() -> i64 { return (spawn n()).join(); }\nfn a5() { let t = spawn n(); let r = t.join_result(); }\nfn a6() -> i64 { let h: JoinHandle<i64> = spawn n(); return h.join(); }\nfn a7(t: Task<i64>) -> i64 { return t.join(); }\nfn a8() -> i64 { let t = spawn n(); return 1 + t.join(); }\nfn a9() -> i64 { let mut x = 0; for i in 0..3 { x = x + (spawn n()).join(); } return x; }\nfn a10() -> String { return (spawn s()).join(); }\nfn a11(c: Svc) -> i64 { return (spawn c.run()).join(); }\nfn a12() -> i64 { let t = spawn n(); if (t.join() > 0) { return 1; } return 0; }\nfn a13() -> i64 { let x = (spawn n()).join(); let y = (spawn n()).join(); return x + y; }\nfn a14() { a1(); }\nfn a15() -> i64 { let mut x = 0; while (x < 3) { x = x + (spawn n()).join(); } return x; }\nfn a16() -> i64 { let t = spawn n(); match 1 { 1 => { return t.join(); }, _ => { return 0; } } }\nfn a17() -> bool { return (spawn b()).join(); }\nfn a18() -> i64 { let ts: Array<Task<i64>> = [spawn n(), spawn n()]; return ts[0].join(); }\nfn a19() -> bool { let t = spawn b(); return true && t.join(); }\nfn a20() -> i64 { let t = spawn n(); let r = t.join_result(); return match r { Ok(v) => v, Err(_) => 0 }; }\nfn relay() { spawn a1(); }\nfn printed() -> i64 { let t = spawn n(); println(\"x\"); return t.join(); }\nfn task_parameter(f: Task<i64>) -> i64 { return f.join(); }\nfn timer() { sleep(0); }\nfn main() {}\n",
    )
    .unwrap();
    let check = f.run(&["check"]);
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    let parks = E::MAY_SUSPEND.union(E::MAY_PREEMPT).bits();
    let excluded = E::MAY_BLOCK.union(E::NO_PREEMPT_REGION).bits();
    let await_witnesses = |value: &Value| -> Vec<Value> {
        ["effect_evidence", "compiler_witnesses"]
            .iter()
            .flat_map(|key| value["result"][key].as_array().cloned().unwrap_or_default())
            .filter(|w| w["witness"]["cause"]["operation"] == "await")
            .collect()
    };
    for (name, awaited) in [
        ("a1", "Task<i64>"),
        ("a2", "Task<void>"),
        ("a3", "Task<void>"),
        ("a4", "Task<i64>"),
        ("a5", "Task<i64>"),
        ("a6", "Task<i64>"),
        ("a7", "Task<i64>"),
        ("a8", "Task<i64>"),
        ("a9", "Task<i64>"),
        ("a10", "Task<String>"),
        ("a11", "Task<i64>"),
        ("a12", "Task<i64>"),
        ("a13", "Task<i64>"),
        ("a14", "Task<i64>"),
        ("a15", "Task<i64>"),
        ("a16", "Task<i64>"),
        ("a17", "Task<bool>"),
        ("a18", "Task<i64>"),
        ("a19", "Task<bool>"),
        ("a20", "Task<i64>"),
        ("Svc::twice", "Task<i64>"),
    ] {
        let selector = format!("main::{name}");
        let value = f.json(&["effects", &selector, "--explain"], 0);
        let runtime = value["result"]["bounds"]["runtime"].as_u64().unwrap();
        assert_eq!(runtime & u64::from(excluded), 0, "{name}: {value}");
        assert_eq!(
            runtime & u64::from(parks),
            u64::from(parks),
            "{name}: {value}"
        );
        let witnesses = await_witnesses(&value);
        assert!(!witnesses.is_empty(), "{name}: {value}");
        for w in &witnesses {
            assert_ne!(w["effect"], E::MAY_BLOCK.bits(), "{name}: {value}");
            assert_eq!(w["witness"]["awaited_type"], awaited, "{name}: {value}");
            let reason = w["witness"]["reason"].as_str().unwrap();
            assert!(
                reason.contains(&format!("Waiting on {awaited}"))
                    && reason.contains("parks")
                    && reason.contains("no OS thread blocks"),
                "{name}: {value}"
            );
        }
        let output = f.run(&["effects", &selector, "--verbose"]);
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            text.lines()
                .filter(|line| line.starts_with("may-block:"))
                .collect::<Vec<_>>(),
            ["may-block: none"],
            "{name}: {text}"
        );
        for line in text.lines().filter(|l| l.contains("operation=await")) {
            assert_eq!(line.matches("status=").count(), 1, "{name}: {text}");
            assert_eq!(line.matches("kind=").count(), 1, "{name}: {text}");
        }
    }
    // Creating a task in a synchronous caller does not run the await.
    let relay = f.json(&["effects", "main::relay"], 0);
    assert_eq!(
        relay["result"]["bounds"]["runtime"].as_u64().unwrap() & u64::from(excluded),
        0,
        "{relay}"
    );
    // A blocking print elsewhere in the body keeps its own evidence; the await
    // is still not blamed for blocking.
    let printed = f.json(&["effects", "main::printed", "--explain"], 0);
    assert_ne!(
        printed["result"]["bounds"]["runtime"].as_u64().unwrap() & u64::from(E::MAY_BLOCK.bits()),
        0,
        "{printed}"
    );
    assert!(
        await_witnesses(&printed)
            .iter()
            .all(|w| w["effect"] != E::MAY_BLOCK.bits()),
        "{printed}"
    );
    // Both handle waits and timers park this task; neither is an OS-thread wait.
    for (name, awaited) in [("task_parameter", "Task<i64>"), ("timer", "void")] {
        let value = f.json(&["effects", &format!("main::{name}"), "--explain"], 0);
        let bits = value["result"]["bounds"]["runtime"].as_u64().unwrap();
        assert_eq!(bits & u64::from(excluded), 0, "{value}");
        assert_ne!(bits & u64::from(E::MAY_SUSPEND.bits()), 0, "{value}");
        let waits = await_witnesses(&value);
        assert!(!waits.is_empty(), "{value}");
        for wait in waits {
            assert_eq!(wait["witness"]["awaited_type"], awaited, "{value}");
            let reason = wait["witness"]["reason"].as_str().unwrap();
            assert!(
                reason.contains("parks") && reason.contains("no OS thread blocks"),
                "{value}"
            );
        }
    }
    // Removed future-await surface is diagnosed, never silently treated as join.
    fs::write(
        f.0.join("src/main.wi"),
        "fn invalid(f: Future<i64>) -> i64 { return f.join(); } fn main() {}",
    )
    .unwrap();
    let rejected = f.run(&["check"]);
    assert!(!rejected.status.success());
    let diagnostics = String::from_utf8_lossy(&rejected.stderr);
    assert!(
        diagnostics.contains("E0350") && diagnostics.contains("Future<i64>"),
        "{diagnostics}"
    );
}

#[test]
fn transposed_typos_rank_declarations_above_lambdas_and_skip_imports() {
    let f = Fixture::new();
    let lambdas: String = (0..6)
        .map(|i| format!("    let f{i} = |x: i64| x + {i};\n    total = f{i}(total);\n"))
        .collect();
    fs::write(
        f.0.join("src/sim.wi"),
        format!("module sim;\nimport std::collections::Array;\npub fn run(n: i64) -> i64 {{\n    let mut total = n;\n{lambdas}    return total;\n}}\n"),
    )
    .unwrap();
    fs::write(
        f.0.join("src/main.wi"),
        "import sim;\nfn main() { println(sim::run(2)); }\n",
    )
    .unwrap();
    // Adjacent transpositions are one edit, including in short leaves and scopes.
    for typo in [
        "sim::rnu",
        "sim::urn",
        "smi::run",
        "sim::rn",
        "sim::runn",
        "rnu",
    ] {
        for command in ["refs", "symbol"] {
            let value = f.json(&[command, typo], 1);
            assert_eq!(
                value["result"]["suggestions"][0], "sim::run",
                "{typo}: {value}"
            );
        }
    }
    // Same-scope fallback: declarations first, then lambdas by source position,
    // labelled `path:line:column`; the import alias is not a sim declaration.
    let value = f.json(&["refs", "sim::zzz"], 1);
    let suggestions: Vec<_> = value["result"]["suggestions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        suggestions,
        [
            "sim::run",
            "src/sim.wi:5:14",
            "src/sim.wi:7:14",
            "src/sim.wi:9:14",
            "src/sim.wi:11:14"
        ],
        "{value}"
    );
    for label in &suggestions[1..] {
        let resolved = f.json(&["refs", label], 0);
        assert_eq!(resolved["status"], "ok", "{label}: {resolved}");
    }
    for typo in ["sim::Arary", "sim::Aray", "sim::<lambda"] {
        let value = f.json(&["refs", typo], 1);
        assert!(
            value["result"]["suggestions"]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| {
                    let s = s.as_str().unwrap();
                    s != "sim::Array" && !s.contains("<lambda") && !s.contains('@')
                }),
            "{typo}: {value}"
        );
    }
    // Exact import selectors still resolve.
    f.json(&["symbol", "sim::Array"], 0);
}

#[test]
fn buildgraph_typo_suggestions_stay_in_scope() {
    let f = Fixture::new();
    fs::write(f.0.join("src/main.wi"), "class Bank { pub fn transfer(self) {} } fn serve() { let running = true; let slot = 1; println(slot); } fn unrelated() { let r = 1; } fn main() {} ").unwrap();
    for (typo, wanted) in [
        ("main::Bank::tranfer", "transfer"),
        ("main::serve::runing", "running"),
        ("main::serve::slto", "slot"),
    ] {
        for command in ["refs", "symbol", "type"] {
            let value = f.json(&[command, typo], 1);
            let suggestions = value["result"]["suggestions"].as_array().unwrap();
            assert!(
                suggestions
                    .iter()
                    .any(|s| s.as_str().unwrap().contains(wanted)),
                "{value}"
            );
            assert!(
                suggestions
                    .iter()
                    .all(|s| !s.as_str().unwrap().contains("unrelated")),
                "{value}"
            );
        }
    }
}

#[test]
fn buildgraph_element_mutation_references() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        "import std::collections::Array;
class Data { pub values: Array<i64>; }
fn f() {
let xs = [1, 2];
let i = 0;
xs[i] = xs[i] + 1;
let d = new Data(xs);
d.values[i] = d.values[i] + 1;
}
fn main() {}
",
    )
    .unwrap();
    for (selector, line) in [("main::f::xs", 6), ("main::Data::values", 8)] {
        let value = f.json(&["refs", selector], 0);
        let refs = value["result"]["references"].as_array().unwrap();
        assert!(
            refs.iter()
                .any(|r| r["location"]["line"] == line && r["role"] == "write-element"),
            "{value}"
        );
        assert!(
            refs.iter()
                .any(|r| r["location"]["line"] == line && r["role"] != "write-element"),
            "{value}"
        );
    }
    let indices = f.json(&["refs", "main::f::i"], 0);
    assert!(
        indices["result"]["references"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["role"] == "read"),
        "{indices}"
    );
}

#[test]
fn buildgraph_rename_counts_all_edits() {
    for (source, selector, declarations, references) in [
        (
            "class A { pub fn unused(self) {} } fn main() {}",
            "main::A::unused",
            1,
            0,
        ),
        (
            "interface P { fn choose(self) -> i64; } class A implements P { pub fn choose(self) -> i64 { return 1; } } class B implements P { pub fn choose(self) -> i64 { return 2; } } class C implements P { pub fn choose(self) -> i64 { return 3; } } fn f(p: P) { println(p.choose()); } fn main() {}",
            "main::P::choose",
            4,
            1,
        ),
    ] {
        let f = Fixture::new();
        fs::write(f.0.join("src/main.wi"), source).unwrap();
        let value = f.json(&["rename", selector, "pick"], 0);
        assert_eq!(
            value["result"]["edits"],
            declarations + references,
            "{value}"
        );
        assert_eq!(
            value["result"]["declarations_updated"], declarations,
            "{value}"
        );
        assert_eq!(value["result"]["references_updated"], references, "{value}");
        let after = fs::read_to_string(f.0.join("src/main.wi")).unwrap();
        assert_eq!(
            after.matches("pick").count(),
            (declarations + references) as usize
        );
    }
    let f = Fixture::new();
    let output = f.run(&["rename", "order::Order::value", "get"]);
    assert!(output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("2 edits (1 declaration, 1 reference)")
    );
}

#[test]
fn buildgraph_loop_evidence_has_origin_and_explanation() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        "fn work(n: i64) {
let mut i = 0;
while i < n { i = i + 1; }
}
fn relay() { work(2); }
fn main() {}
",
    )
    .unwrap();
    for name in ["main::work", "main::relay"] {
        let value = f.json(&["effects", name, "--explain"], 0);
        let output = f.run(&["effects", name, "--verbose"]);
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(
            text.contains("operation=synchronous-loop") && text.contains("src/main.wi:3:1"),
            "{value}\n{text}"
        );
        assert!(text.contains("runtime/platform gating"), "{text}");
        assert!(!text.contains("typed-expression-lowering"), "{text}");
    }
}

#[test]
fn diagnostic_selector_regressions() {
    let f = Fixture::new();
    fs::write(f.0.join("src/main.wi"), "enum Trap { Underflow, Overflow } fn apply() { let modified = true; println(modified); } fn main() {} ").unwrap();
    for (selector, wanted) in [
        ("Trap::Underflw", "Underflow"),
        ("main::apply::changed", "modified"),
    ] {
        for command in ["refs", "symbol", "type", "effects", "impact"] {
            let value = f.json(&[command, selector], 1);
            assert!(
                value["result"]["suggestions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|s| s.as_str().unwrap().contains(wanted)),
                "{value}"
            );
        }
    }
}

#[test]
fn diagnostic_missing_import_hints_and_recovery() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/vm.wi"),
        "module vm; pub enum Trap { Underflow } pub fn trap() -> Trap { return Trap::Underflow; }",
    )
    .unwrap();
    fs::write(
        f.0.join("src/main.wi"),
        "import vm; fn run() -> Result<i64, Trap> { return Err(vm::trap()); } fn main() {} ",
    )
    .unwrap();
    let output = f.run(&["check", "."]);
    assert!(!output.status.success());
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(text.contains("import vm::Trap;"), "{text}");
    assert!(!text.contains("expected `Result"), "{text}");
}

#[test]
fn diagnostic_import_hints_cover_public_type_kinds() {
    let f = Fixture::new();
    fs::write(f.0.join("src/vm.wi"), "module vm; pub class Machine {} pub interface Device { fn run(self); } enum Secret { Hidden }").unwrap();
    fs::write(
        f.0.join("src/main.wi"),
        "import vm; fn run(a: Machine, b: Device, c: Secret) {} fn main() {} ",
    )
    .unwrap();
    let output = f.run(&["check", "."]);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(text.contains("import vm::Machine;"), "{text}");
    assert!(text.contains("import vm::Device;"), "{text}");
    assert!(!text.contains("import vm::Secret;"), "{text}");
}

#[test]
fn buildgraph_storage_reference_roles() {
    for (statement, selector, expected) in [
        ("println(d.n);", "main::Data::n", vec!["read"]),
        ("d.n = 2;", "main::Data::n", vec!["write"]),
        ("d.n += 2;", "main::Data::n", vec!["read", "write"]),
        ("d.n -= 2;", "main::Data::n", vec!["read", "write"]),
        ("d.n *= 2;", "main::Data::n", vec!["read", "write"]),
        ("d.n /= 2;", "main::Data::n", vec!["read", "write"]),
        ("d.n %= 2;", "main::Data::n", vec!["read", "write"]),
        ("xs[i] = 2;", "main::f::xs", vec!["write-element"]),
        ("xs[i] += 2;", "main::f::xs", vec!["read", "write-element"]),
        ("xs[i] -= 2;", "main::f::xs", vec!["read", "write-element"]),
        ("xs[i] *= 2;", "main::f::xs", vec!["read", "write-element"]),
        ("xs[i] /= 2;", "main::f::xs", vec!["read", "write-element"]),
        ("xs[i] %= 2;", "main::f::xs", vec!["read", "write-element"]),
        (
            "d.values[i] = 2;",
            "main::Data::values",
            vec!["write-element"],
        ),
        (
            "d.values[i] += 2;",
            "main::Data::values",
            vec!["read", "write-element"],
        ),
        (
            "d.values[i] -= 2;",
            "main::Data::values",
            vec!["read", "write-element"],
        ),
        ("d.values[i] += 2;", "main::f::d", vec!["read"]),
        ("d.values[i] += 2;", "main::f::i", vec!["read"]),
        (
            "xs[i] += xs[i];",
            "main::f::xs",
            vec!["read", "read", "write-element"],
        ),
        (
            "grid[i][i] += 2;",
            "main::f::grid",
            vec!["read", "write-element"],
        ),
        ("grid[i][i] += 2;", "main::f::i", vec!["read", "read"]),
        ("d.n = d.n + 1;", "main::Data::n", vec!["read", "write"]),
    ] {
        let f = Fixture::new();
        fs::write(f.0.join("src/main.wi"), format!(
            "import std::collections::Array;\nclass Data {{ pub n: i64; pub values: Array<i64>; }}\nfn f() {{\nlet xs = [8]; let grid = [[8]]; let i = 0; let d = new Data(8, xs);\n{statement}\n}}\nfn main() {{ f(); }}\n"
        )).unwrap();
        let value = f.json(&["refs", selector], 0);
        let mut roles: Vec<_> = value["result"]["references"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["location"]["line"] == 5)
            .map(|r| r["role"].as_str().unwrap())
            .collect();
        roles.sort_unstable();
        assert_eq!(roles, expected, "{statement}: {value}");
    }
}

#[test]
fn buildgraph_self_and_static_field_roles() {
    let f = Fixture::new();
    fs::write(f.0.join("src/main.wi"), "class Counter {\n pub n: i64;\n pub static mut total: i64 = 0;\n pub init(self) { self.n = 1; }\n pub fn bump(&mut self) {\n self.n += 2;\n Counter::total = self.n;\n println(Counter::total);\n }\n}\nfn main() { let mut c = new Counter(); c.bump(); }\n").unwrap();
    for (selector, line, expected) in [
        ("main::Counter::n", 4, vec!["write"]),
        ("main::Counter::n", 6, vec!["read", "write"]),
        ("main::Counter::n", 7, vec!["read"]),
        ("main::Counter::total", 7, vec!["write"]),
        ("main::Counter::total", 8, vec!["read"]),
    ] {
        let value = f.json(&["refs", selector], 0);
        let mut roles: Vec<_> = value["result"]["references"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["location"]["line"] == line)
            .map(|r| r["role"].as_str().unwrap())
            .collect();
        roles.sort_unstable();
        assert_eq!(roles, expected, "{value}");
    }
}

#[test]
fn buildgraph_compound_roles_do_not_duplicate_rename_edits() {
    let f = Fixture::new();
    fs::write(f.0.join("src/main.wi"), "class Counter { pub n: i64; pub init(self) { self.n = 0; } pub fn bump(&mut self) { self.n += 1; } } fn main() { let mut c = new Counter(); c.bump(); println(c.n); let xs = [1]; xs[0] += 2; println(xs[0]); }").unwrap();
    for (selector, destination, edits) in [
        ("main::Counter::n", "count", 4),
        ("main::main::xs", "values", 3),
    ] {
        let value = f.json(&["rename", selector, destination], 0);
        assert_eq!(value["result"]["edits"], edits, "{value}");
    }
}

#[test]
fn assignment_target_types() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        "class Counter {
 pub n: i64;
 pub init(self) { self.n = 8; }
 pub fn bump(&mut self) {
 self.n += 2;
 self.n = 3;
 }
}
fn main() {
 let mut n = 8; let xs = [8]; let i = 0; let c = new Counter();
 n += 2;
 n = 3;
 xs[i] += 2;
 xs[i] = 3;
 c.n += 2;
 c.n = 3;
}
",
    )
    .unwrap();
    for (line, column) in [
        (11, 2),
        (12, 2),
        (5, 7),
        (6, 7),
        (13, 4),
        (14, 4),
        (15, 4),
        (16, 4),
    ] {
        let selector = format!("src/main.wi:{line}:{column}");
        let value = f.json(&["type", &selector], 0);
        assert_eq!(
            value["result"]["type_display"], "i64",
            "{selector}: {value}"
        );
    }
}

#[test]
fn unknown_effects_and_impact_explain_conservative_capabilities() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        // Keep the candidate set empty: the runnable example takes increment's
        // address, which the current closed-workspace analysis can resolve.
        r#"
fn apply(f: fn(i64) -> i64, value: i64) -> i64 { return f(value); }
fn relay(f: fn(i64) -> i64, value: i64) -> i64 { return apply(f, value); }
fn worker(f: fn(i64) -> i64, value: i64) -> i64 { return relay(f, value); }
fn increment(value: i64) -> i64 { return value + 1; }
fn main() {}
"#,
    )
    .unwrap();
    for name in ["apply", "relay", "worker"] {
        let selector = format!("main::{name}");
        let value = f.json(&["effects", &selector, "--explain"], 1);
        let result = &value["result"];
        assert_eq!(result["status"], "unknown", "{value}");
        assert!(
            result["reason"].as_str().unwrap().contains("conservative"),
            "{value}"
        );
        let missing: Vec<_> = result["effect_evidence"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["status"] == "missing-witness")
            .collect();
        assert!(!missing.is_empty(), "{value}");
        for fact in missing {
            let reason = fact["reason"].as_str().unwrap();
            assert!(
                reason.contains("unresolved") && reason.contains("synchronous"),
                "{value}"
            );
        }
        assert!(
            result["witness"]
                .as_array()
                .unwrap()
                .iter()
                .any(
                    |w| w["unresolved"].as_array().is_some_and(|u| !u.is_empty())
                        && w["reason"].as_str().is_some()
                ),
            "{value}"
        );
        let output = f.run(&["effects", &selector, "--verbose"]);
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains(result["reason"].as_str().unwrap()), "{text}");
        assert!(
            text.contains("This does not prove that this function suspends or blocks"),
            "{text}"
        );
    }
    for name in ["apply", "increment"] {
        let selector = format!("main::{name}");
        let value = f.json(&["impact", &selector], 0);
        assert_eq!(value["result"]["impact"]["unknown"], true, "{value}");
        let reason = value["result"]["impact"]["reason"].as_str().unwrap();
        assert!(reason.contains("points-to proof"), "{value}");
        let output = f.run(&["impact", &selector]);
        assert!(String::from_utf8(output.stdout).unwrap().contains(reason));
        for node in value["result"]["impact"]["nodes"].as_array().unwrap() {
            for effect in node["effects"].as_array().unwrap() {
                if effect["state"] == "unknown" {
                    assert!(
                        !effect["unknown_reasons"].as_array().unwrap().is_empty(),
                        "{node}"
                    );
                }
            }
        }
    }
    for command in ["effects", "impact"] {
        let value = f.json(&[command, "main::absent"], 1);
        assert!(value["result"]["reason"].is_string(), "{value}");
    }
}

#[test]
fn length_queries_have_no_allocation_and_resolved_dispatch_stays_known() {
    use willow_compiler::semantic::effects::RuntimeEffects as E;
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        include_str!("../tests/regressions/effect_explanations.wi"),
    )
    .unwrap();
    for name in [
        "array_len",
        "frozen_len",
        "map_len",
        "frozen_map_len",
        "string_len",
        "increment",
        "dispatch",
    ] {
        let value = f.json(&["effects", &format!("main::{name}"), "--explain"], 0);
        let result = &value["result"];
        assert_eq!(result["status"], "ok", "{name}: {value}");
        assert!(result["reason"].is_null(), "{value}");
        assert_eq!(
            result["bounds"]["runtime"].as_u64().unwrap() & u64::from(E::MAY_ALLOCATE.bits()),
            0,
            "{value}"
        );
        if ["array_len", "frozen_len"].contains(&name) {
            for effect in [E::MAY_ALLOCATE, E::MAY_PANIC] {
                assert_eq!(
                    result["bounds"]["runtime"].as_u64().unwrap() & u64::from(effect.bits()),
                    0,
                    "{value}"
                );
                assert!(
                    result["effect_evidence"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|e| e["effect"] != effect.bits()),
                    "{value}"
                );
            }
            let output = f.run(&["effects", &format!("main::{name}"), "--explain"]);
            let text = String::from_utf8(output.stdout).unwrap();
            assert!(!text.contains("panic-payload-allocation"), "{text}");
        }
    }
}

#[test]
fn constants_report_their_value_type_and_references() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/limits.wi"),
        "module limits;\npub const MAX: i64 = 3;\npub const SPARE: bool = true;\n",
    )
    .unwrap();
    fs::write(
        f.0.join("src/main.wi"),
        "import limits;\nimport limits::MAX;\nfn main() { println(MAX + limits::MAX); }\n",
    )
    .unwrap();
    let symbol = f.json(&["symbol", "limits::MAX"], 0);
    assert_eq!(symbol["result"]["type_display"], "i64", "{symbol}");
    let refs = f.json(&["refs", "limits::MAX"], 0);
    assert_eq!(refs["result"]["total"], 3, "{refs}");
    assert!(
        refs["result"]["references"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["role"] != "call"),
        "{refs}"
    );
    let renamed = f.run(&["rename", "limits::SPARE", "UNUSED"]);
    assert!(
        renamed.status.success(),
        "{}",
        String::from_utf8_lossy(&renamed.stderr)
    );
    let source = fs::read_to_string(f.0.join("src/limits.wi")).unwrap();
    assert!(
        source.contains("pub const UNUSED: bool = true;"),
        "{source}"
    );
}

#[test]
fn callee_type_cli_reports_callable_types() {
    let f = Fixture::new();
    let source = include_str!("../tests/regressions/callee_type_queries.wi");
    fs::write(f.0.join("src/main.wi"), source).unwrap();
    for (needle, expected) in [
        ("callback(value)", "fn(i64) -> f64"),
        ("function(value)", "fn(i64) -> i64"),
        ("increment(3)", "fn(i64) -> i64"),
        ("local(4)", "fn(i64) -> i64"),
        ("captured(5)", "fn(i64) -> i64"),
    ] {
        let byte = source.find(needle).unwrap();
        let line = source[..byte].bytes().filter(|&b| b == b'\n').count() + 1;
        let column = byte - source[..byte].rfind('\n').unwrap();
        let selector = format!("src/main.wi:{line}:{column}");
        let value = f.json(&["type", &selector], 0);
        assert_eq!(
            value["result"]["type_display"], expected,
            "{selector}: {value}"
        );
        let output = f.run(&["type", &selector]);
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains(&format!("Type: {expected}")), "{text}");
    }
}

#[test]
fn lambda_human_anchors_and_legacy_selectors_round_trip() {
    let f = Fixture::new();
    let source = "fn leaf(n: i64) -> i64 { println(n); return n; }\nfn main() {\n    let f = |n: i64| leaf(n);\n    println(f(1));\n}\n";
    fs::write(f.0.join("src/main.wi"), source).unwrap();
    let impact = f.json(&["impact", "main::leaf"], 0);
    let node = impact["result"]["impact"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["selector"].as_str().unwrap().contains("<lambda "))
        .unwrap();
    let legacy = node["selector"].as_str().unwrap();
    assert!(
        legacy.contains(&format!("@{}:", source.find("|n:").unwrap())),
        "{legacy}"
    );
    let unqualified = legacy.strip_prefix("main::").unwrap();
    let short = f.json(
        &[
            "effects",
            unqualified,
            "--kind",
            "function",
            "--module",
            "main",
        ],
        0,
    );
    assert_eq!(short["result"]["selected"]["id"], node["id"]);
    for command in ["effects", "impact"] {
        let old = f.json(&[command, legacy], 0);
        let anchored = f.json(&[command, "src/main.wi:3:13"], 0);
        let selected = if command == "impact" {
            "symbol"
        } else {
            "selected"
        };
        assert_eq!(old["result"][selected]["id"], node["id"]);
        assert_eq!(anchored["result"][selected]["id"], node["id"]);
        let output = f.run(&[command, legacy]);
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("Symbol: src/main.wi:3:13"), "{text}");
        if command == "effects" {
            // The lambda's effects come from the body it calls; the concise
            // default omits evidence chains, so ask for them.
            let output = f.run(&[command, legacy, "--verbose"]);
            assert!(output.status.success(), "{output:?}");
            let text = String::from_utf8(output.stdout).unwrap();
            assert!(text.contains("Symbol: src/main.wi:3:13"), "{text}");
            assert!(text.contains("via=main::leaf"), "{text}");
        }
    }
    for absolute in [false, true] {
        let mut args = vec!["impact", "main::leaf"];
        if absolute {
            args.push("--absolute-paths");
        }
        let output = f.run(&args);
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        let anchor = if absolute {
            format!("{}:3:13", f.0.join("src/main.wi").display())
        } else {
            "src/main.wi:3:13".into()
        };
        let labelled = format!("lambda {anchor}");
        assert!(text.lines().any(|line| line.trim() == labelled), "{text}");
        assert!(!text.contains("<lambda "), "{text}");
        let resolved = f.json(&["effects", &anchor], 0);
        assert_eq!(resolved["result"]["selected"]["id"], node["id"]);
    }
}

#[test]
fn lambda_anchors_cover_imports_nested_siblings_and_unicode_crlf() {
    use willow_compiler::ai::direct::SourceIndex;
    for (body, newline) in [
        ("let f = |n: i64| leaf(n); return f(n);", "\n"),
        (
            "let a = |n: i64| { return leaf(n); }; let b = |n: i64| leaf(n); return a(n) + b(n);",
            "\n",
        ),
        (
            "let a = |n: i64| { let b = |v: i64| leaf(v); return b(n); }; return a(n);",
            "\n",
        ),
        (
            "let label = \"日本😀\"; let f = |n: i64| leaf(n); return f(n);",
            "\r\n",
        ),
    ] {
        let f = Fixture::new();
        let source = format!(
            "module order;{newline}pub fn leaf(n: i64) -> i64 {{ println(n); return n; }}{newline}pub fn run(n: i64) -> i64 {{ {body} }}{newline}"
        );
        fs::write(f.0.join("src/order.wi"), &source).unwrap();
        fs::write(
            f.0.join("src/main.wi"),
            "import order; fn main() { println(order::run(1)); }\n",
        )
        .unwrap();
        let impact = f.json(&["impact", "order::leaf"], 0);
        let nodes = impact["result"]["impact"]["nodes"].as_array().unwrap();
        let lambdas: Vec<_> = nodes
            .iter()
            .filter(|n| n["selector"].as_str().unwrap().contains("<lambda "))
            .collect();
        assert!(!lambdas.is_empty(), "{impact}");
        let human = f.run(&["impact", "order::leaf"]);
        assert!(human.status.success(), "{human:?}");
        let text = String::from_utf8(human.stdout).unwrap();
        let index = SourceIndex::new(source);
        for node in lambdas {
            let legacy = node["selector"].as_str().unwrap();
            let offset: usize = legacy
                .rsplit_once('@')
                .unwrap()
                .1
                .split(':')
                .next()
                .unwrap()
                .parse()
                .unwrap();
            let (line, column) = index.position(offset).unwrap();
            let anchor = format!("src/order.wi:{line}:{column}");
            let labelled = format!("lambda {anchor}");
            // Indirect callers carry their distance after the label.
            assert!(
                text.lines().any(|line| {
                    let line = line.trim();
                    line == labelled
                        || line
                            .strip_prefix(labelled.as_str())
                            .is_some_and(|rest| rest.starts_with(" (distance "))
                }),
                "{text}"
            );
            for selector in [legacy, anchor.as_str()] {
                // A lambda that calls a local function value has a bounded
                // indirect call: the status is incomplete, and only
                // indirect-call reasons may cause that.
                let output = f.run(&["effects", selector, "--format", "json"]);
                let result: Value = serde_json::from_slice(&output.stdout).unwrap();
                let reasons: Vec<_> = result["result"]["effects"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .flat_map(|e| e["unknown_reasons"].as_array().unwrap())
                    .collect();
                assert!(
                    reasons.iter().all(|r| r["code"] == "indirect-call"),
                    "{result}"
                );
                let (status, code) = if reasons.is_empty() {
                    ("ok", 0)
                } else {
                    ("incomplete", 1)
                };
                assert_eq!(result["status"], status, "{result}");
                assert_eq!(output.status.code(), Some(code), "{result}");
                assert_eq!(result["result"]["selected"]["id"], node["id"]);
            }
            let filtered = f.json(&["effects", &anchor, "--kind", "method"], 1);
            assert_eq!(filtered["status"], "unknown");
        }
        assert!(!text.contains("<lambda "), "{text}");
    }
}

#[test]
fn stale_local_rename_prefers_same_declaration_and_rejects_collision() {
    let f = Fixture::new();
    let path = f.0.join("src/main.wi");
    let source = "fn main() {\n    let pred = 1;\n    let rejected = 2;\n    let expr = 3;\n    println(pred + rejected + expr);\n}\n";
    fs::write(&path, source).unwrap();
    let offset_selector = format!("main::main::pred@{}", source.find("pred").unwrap());
    f.json(&["rename", "main::main::pred", "matcher", "--dry-run"], 0);
    assert!(!f.0.join(".willow-edits/last-local-rename.json").exists());
    f.json(&["rename", "main::main::pred", "matcher"], 0);
    let after = fs::read_to_string(&path).unwrap();
    for selector in ["main::main::pred", "main::pred", "pred", &offset_selector] {
        let result = f.json(&["rename", selector, "rejected"], 1);
        assert_eq!(result["status"], "unknown", "{result}");
        assert_eq!(
            result["result"]["suggestions"][0], "main::main::matcher",
            "{result}"
        );
        let suggestions = result["result"]["suggestions"].as_array().unwrap();
        assert!(
            suggestions
                .iter()
                .all(|s| !s.as_str().unwrap().contains('@')),
            "{result}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), after);
    }
    let collision = f.run(&["rename", "main::main::matcher", "rejected"]);
    assert!(!collision.status.success());
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&collision.stdout),
        String::from_utf8_lossy(&collision.stderr)
    );
    // Windows diagnostics use backslashes in relative paths.
    let normalized = text.replace('\\', "/");
    assert!(normalized.contains("src/main.wi:3:9"), "{text}");
    assert_eq!(fs::read_to_string(&path).unwrap(), after);
    let filtered = f.json(&["symbol", "main::main::pred", "--kind", "function"], 1);
    assert!(
        !filtered["result"]["suggestions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s == "main::main::matcher")
    );
    fs::write(&path, after.replace("matcher", "different")).unwrap();
    let stale = f.json(&["symbol", "main::main::pred"], 1);
    assert!(
        stale["result"]["suggestions"]
            .as_array()
            .unwrap()
            .is_empty(),
        "{stale}"
    );
    fs::write(f.0.join(".willow-edits/last-local-rename.json"), "invalid").unwrap();
    f.json(&["symbol", "main::main::different"], 0);
}

#[test]
fn stale_parameter_suggestion_beats_similar_spelling_and_respects_scope() {
    let f = Fixture::new();
    fs::write(f.0.join("src/main.wi"), "fn serve(pred: i64) { let preds = 2; println(pred + preds); } fn other() { let pred = 3; println(pred); } fn main() { serve(1); }\n").unwrap();
    f.json(&["rename", "main::serve::pred", "matcher"], 0);
    let result = f.json(&["symbol", "main::serve::pred"], 1);
    let suggestions = result["result"]["suggestions"].as_array().unwrap();
    assert_eq!(suggestions[0], "main::serve::matcher", "{result}");
    assert_eq!(suggestions[1], "main::serve::preds", "{result}");
    assert_eq!(suggestions.len(), 2, "{result}");
    f.json(&["symbol", "main::other::pred"], 0);
}

#[test]
fn stale_rename_history_tracks_sequential_members_and_locals() {
    let f = Fixture::new();
    fs::write(f.0.join("src/order.wi"), "module order; pub enum Node { Alt, Apple, Banana, Cherry } pub class Order { pub qty: i64; pub apple: i64; pub init(self, qty: i64) { self.qty = qty; self.apple = 0; } pub fn value(self) -> i64 { return self.qty; } pub fn alpha(self) -> i64 { return 0; } }\n").unwrap();
    fs::write(f.0.join("src/main.wi"), "import order; fn serve(pred: i64) { let split = pred; let other = 2; println(split + other); } fn main() { let item = new order::Order(2); let node = order::Node::Alt; serve(item.value()); }\n").unwrap();
    let initial = fs::read_to_string(f.0.join("src/main.wi")).unwrap();
    let old_offset = format!("main::serve::split@{}", initial.find("split").unwrap());
    let renames = [
        (
            "main::serve::split",
            "disagreements",
            "main::serve::disagreements",
        ),
        ("order::Node::Alt", "Either", "order::Node::Either"),
        ("order::Order::qty", "built", "order::Order::built"),
        ("order::Order::value", "find", "order::Order::find"),
        (
            "main::serve::pred",
            "long_parameter",
            "main::serve::long_parameter",
        ),
        ("main::serve::other", "x", "main::serve::x"),
    ];
    for (i, (old, new, _)) in renames.iter().enumerate() {
        f.json(&["rename", old, new], 0);
        for (stale, _, expected) in &renames[..=i] {
            let result = f.json(&["symbol", stale], 1);
            assert_eq!(result["status"], "unknown", "{result}");
            assert_eq!(
                result["result"]["suggestions"][0], *expected,
                "{stale}: {result}"
            );
        }
    }
    for selector in [old_offset.as_str(), "serve::split", "split"] {
        let result = f.json(&["symbol", selector], 1);
        assert_eq!(
            result["result"]["suggestions"][0], "main::serve::disagreements",
            "{result}"
        );
    }
    // Chained renames keep all earlier spellings aimed at the current declaration.
    f.json(&["rename", "main::serve::disagreements", "result"], 0);
    for stale in ["main::serve::split", "main::serve::disagreements"] {
        let result = f.json(&["symbol", stale], 1);
        assert_eq!(
            result["result"]["suggestions"][0], "main::serve::result",
            "{result}"
        );
    }
    let history = f.0.join(".willow-edits/last-local-rename.json");
    let before = fs::read(&history).unwrap();
    f.json(&["rename", "main::serve::result", "x"], 1);
    f.json(
        &["rename", "main::serve::result", "preview", "--dry-run"],
        0,
    );
    assert_eq!(fs::read(&history).unwrap(), before);
    let filtered = f.json(&["symbol", "order::Order::qty", "--kind", "method"], 1);
    assert!(
        !filtered["result"]["suggestions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "order::Order::built")
    );
    // A real reused name still resolves normally, rather than following history.
    let path = f.0.join("src/main.wi");
    let source = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        source
            .replace("let x =", "let split =")
            .replace("+ x", "+ split"),
    )
    .unwrap();
    let result = f.json(&["symbol", "main::serve::split"], 0);
    assert_eq!(result["result"]["symbol"]["name"], "split");
}

#[test]
fn effect_precision_arithmetic_select_concat_and_allocation() {
    use willow_compiler::semantic::effects::RuntimeEffects as E;
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        include_str!("../tests/regressions/effect_precision.wi"),
    )
    .unwrap();
    for name in [
        "float_div",
        "float_zero",
        "int_div",
        "int_rem",
        "int_one",
        "rem_one",
    ] {
        let value = f.json(&["effects", &format!("main::{name}")], 0);
        assert_eq!(
            value["result"]["bounds"]["runtime"].as_u64().unwrap() & u64::from(E::MAY_PANIC.bits()),
            0,
            "{name}: {value}"
        );
    }
    for name in [
        "int_variable",
        "rem_variable",
        "int_zero",
        "rem_zero",
        "int_negative_one",
    ] {
        let value = f.json(&["effects", &format!("main::{name}")], 0);
        assert_ne!(
            value["result"]["bounds"]["runtime"].as_u64().unwrap() & u64::from(E::MAY_PANIC.bits()),
            0,
            "{name}: {value}"
        );
    }
    for name in ["concat", "concat_relay", "async_select", "Selector::wait"] {
        let value = f.json(&["effects", &format!("main::{name}")], 0);
        let bits = value["result"]["bounds"]["runtime"].as_u64().unwrap();
        assert_eq!(bits & u64::from(E::MAY_BLOCK.bits()), 0, "{name}: {value}");
        assert_eq!(
            bits & u64::from(E::NO_PREEMPT_REGION.bits()),
            0,
            "{name}: {value}"
        );
        if name.contains("concat") {
            assert_ne!(bits & u64::from(E::MAY_ALLOCATE.bits()), 0, "{value}");
            assert_ne!(bits & u64::from(E::MAY_PANIC.bits()), 0, "{value}");
        } else {
            assert_ne!(bits & u64::from(E::MAY_SUSPEND.bits()), 0, "{value}");
        }
    }
    for (name, blocks) in [("sync_select", false), ("select_with_io", true)] {
        let value = f.json(&["effects", &format!("main::{name}")], 0);
        let bits = value["result"]["bounds"]["runtime"].as_u64().unwrap();
        assert_eq!(
            bits & u64::from(E::MAY_BLOCK.bits()) != 0,
            blocks,
            "{name}: {value}"
        );
        assert_ne!(
            bits & u64::from(E::MAY_SUSPEND.bits()),
            0,
            "{name}: {value}"
        );
    }
    let length = f.json(&["effects", "main::len_only", "--explain"], 0);
    assert!(
        length["result"]["effects"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["state"] == "none"),
        "{length}"
    );
    for (name, operation) in [
        ("allocate_after_len", "array-allocation"),
        ("allocate_before_len", "array-allocation"),
        ("allocate_in_callee", "array-allocation"),
    ] {
        let value = f.json(&["effects", &format!("main::{name}"), "--explain"], 0);
        let allocation = value["result"]["effect_evidence"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["effect"] == E::MAY_ALLOCATE.bits())
            .unwrap();
        assert_eq!(
            allocation["witness"]["cause"]["operation"], operation,
            "{name}: {value}"
        );
    }
}

#[test]
fn effect_precision_select_callable_contexts() {
    use willow_compiler::semantic::effects::RuntimeEffects as E;
    use willow_compiler::{CompilerOptions, CompilerSession, diagnostics::HumanEmitter};
    let f = Fixture::new();
    let path = f.0.join("src/main.wi");
    fs::write(
        &path,
        r#"
fn enclosing() { || { select { sleep(0) => {} } }; }
fn recv_case(ch: &mut Channel<i64>) { select { let v = ch.recv() => {} } }
fn send_case(ch: &mut Channel<i64>) { select { ch.send(1) => {} } }
fn default_case() { select { default => {} } }
class Selector {
    pub fn wait(self) { select { sleep(0) => {} } }
    pub fn cooperative(self) { select { sleep(0) => {} } }
}
interface Waiting { fn wait(self) { select { sleep(0) => {} } } }
fn main() {}
"#,
    )
    .unwrap();
    let snapshot =
        CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
            .analysis_with_emitter(&mut HumanEmitter)
            .unwrap();
    for name in [
        "enclosing",
        "recv_case",
        "send_case",
        "default_case",
        "Selector::cooperative",
    ] {
        let function = snapshot
            .functions
            .iter()
            .find(|f| f.name == name)
            .unwrap_or_else(|| panic!("missing {name}"));
        assert_eq!(
            function.runtime_effects & E::MAY_BLOCK.bits(),
            0,
            "{name}: {function:?}"
        );
        assert_eq!(
            function.runtime_effects & E::NO_PREEMPT_REGION.bits(),
            0,
            "{name}: {function:?}"
        );
    }
    let waiting: Vec<_> = snapshot
        .functions
        .iter()
        .filter(|f| {
            f.name.contains("<lambda")
                || f.name == "Selector::wait"
                || f.name.contains("$default$wait")
        })
        .collect();
    assert_eq!(
        waiting.len(),
        3,
        "{:?}",
        snapshot
            .functions
            .iter()
            .map(|f| &f.name)
            .collect::<Vec<_>>()
    );
    for function in waiting {
        assert_eq!(
            function.runtime_effects & E::MAY_BLOCK.bits(),
            0,
            "{function:?}"
        );
        assert_ne!(
            function.runtime_effects & E::MAY_SUSPEND.bits(),
            0,
            "{function:?}"
        );
    }
}

#[test]
fn references_sort_source_positions_and_show_roles() {
    let f = Fixture::new();
    fs::write(f.0.join("src/main.wi"), "import order::{submit};\nfn z() { submit(1); submit(2); }\nfn a() { submit(3); }\nfn main() { z(); a(); }\n").unwrap();
    let result = f.json(&["refs", "order::submit", "--all"], 0);
    let refs = result["result"]["references"].as_array().unwrap();
    assert_eq!(refs.len(), 4, "{result}");
    assert_eq!(refs[0]["role"], "import-target");
    assert!(refs[1..].iter().all(|r| r["role"] == "call"));
    let positions: Vec<_> = refs
        .iter()
        .map(|r| {
            (
                r["location"]["path"].as_str().unwrap(),
                r["location"]["line"].as_u64().unwrap(),
                r["location"]["column"].as_u64().unwrap(),
            )
        })
        .collect();
    assert!(positions.windows(2).all(|w| w[0] < w[1]), "{result}");
    assert_eq!(result["result"]["coverage"], "compiler-resolved");
    let out = f.run(&["refs", "order::submit"]);
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    assert_eq!(
        text.lines()
            .filter(|l| l.ends_with(" import-target"))
            .count(),
        1,
        "{text}"
    );
    assert_eq!(
        text.lines().filter(|l| l.ends_with(" call")).count(),
        3,
        "{text}"
    );
    assert_eq!(
        f.json(&["refs", "order::Order::value"], 0)["result"]["coverage"],
        "compiler-resolved; override and implementation declarations are excluded; impact lists them with direct and indirect callers"
    );
}

#[test]
fn method_reference_order_scales_across_files_and_callers() {
    for n in [16, 64, 256] {
        let f = Fixture::new();
        let mut source = String::from("import order;\n");
        for i in (0..n).rev() {
            source.push_str(&format!(
                "fn caller{i}(x: order::Order) {{ x.value(); x.value(); }}\n"
            ));
        }
        source.push_str("fn main() {}\n");
        fs::write(f.0.join("src/main.wi"), source).unwrap();
        let mut order = fs::read_to_string(f.0.join("src/order.wi")).unwrap();
        order.push_str("fn local(x: Order) { x.value(); }\n");
        fs::write(f.0.join("src/order.wi"), order).unwrap();
        let result = f.json(&["refs", "order::Order::value", "--all"], 0);
        let refs = result["result"]["references"].as_array().unwrap();
        assert_eq!(refs.len(), 2 * n + 1, "{result}");
        let keys: Vec<_> = refs
            .iter()
            .map(|r| {
                (
                    r["location"]["path"].as_str().unwrap(),
                    r["location"]["line"].as_u64().unwrap(),
                    r["location"]["column"].as_u64().unwrap(),
                )
            })
            .collect();
        assert!(keys.windows(2).all(|w| w[0] < w[1]), "{result}");
        assert!(result["result"]["coverage"].as_str().unwrap().starts_with(
            "compiler-resolved; override and implementation declarations are excluded"
        ));
        assert!(refs.iter().all(|r| r["role"] == "call"));
        println!(
            "callers={n} references={} adjacent_checks={}",
            refs.len(),
            keys.len() - 1
        );
    }
}

#[test]
fn select_bindings_support_direct_queries_and_rename() {
    for (operation, ty, setup) in [
        ("ch.recv()", "i64", ""),
        ("ch.recv_opt()", "Option<i64>", ""),
        ("task.join()", "i64", "let task = spawn answer();"),
    ] {
        for rename_selector in 0..3 {
            let f = Fixture::new();
            let source = format!(
                "module engine;\nfn answer() -> i64 {{ return 7; }}\npub fn search() {{\n    let ch = Channel<i64>::new();\n    {setup}\n    select {{\n        let resp = {operation} => {{ let first = resp; let second = resp; }}\n        default => {{}}\n    }}\n}}\n"
            );
            fs::write(f.0.join("src/engine.wi"), &source).unwrap();
            fs::write(
                f.0.join("src/main.wi"),
                "import engine;\nfn main() { engine::search(); }\n",
            )
            .unwrap();
            let line = source.lines().nth(6).unwrap();
            let usage = format!("src/engine.wi:7:{}", line.find("= resp;").unwrap() + 3);
            let selectors = ["engine::search::resp", "src/engine.wi:7:13", &usage];
            for selector in selectors
                .into_iter()
                .take(if rename_selector == 0 { 3 } else { 0 })
            {
                let symbol = f.json(&["symbol", selector], 0);
                assert_eq!(
                    symbol["result"]["selected"]["selector"]
                        .as_str()
                        .unwrap()
                        .split('@')
                        .next()
                        .unwrap(),
                    "engine::search::resp",
                    "{symbol}"
                );
                let result = f.json(&["type", selector], 0);
                assert_eq!(result["result"]["type_display"], ty, "{result}");
                let refs = f.json(&["refs", selector], 0);
                assert_eq!(refs["result"]["total"], 2, "{refs}");
            }
            let preview = f.json(
                &[
                    "rename",
                    selectors[rename_selector],
                    "response",
                    "--dry-run",
                    "--diff",
                ],
                0,
            );
            assert_eq!(preview["result"]["edits"], 3, "{preview}");
            assert_eq!(
                fs::read_to_string(f.0.join("src/engine.wi")).unwrap(),
                source
            );
            let applied = f.json(&["rename", selectors[rename_selector], "response"], 0);
            assert_eq!(applied["result"]["validation"], "passed");
            assert_eq!(
                fs::read_to_string(f.0.join("src/engine.wi")).unwrap(),
                source.replace("resp", "response")
            );
        }
    }
}

#[test]
fn select_bindings_keep_sibling_outer_and_nested_scopes_separate() {
    let f = Fixture::new();
    let source = "fn main() {\n let ch = Channel<i64>::new();\n let resp = 1;\n select {\n  let resp = ch.recv() => { println(resp); select { let nested = ch.recv() => { println(nested); } default => {} } }\n  let resp = ch.recv() => { println(resp); }\n  let _ = ch.recv() => {}\n  ch.recv() => {}\n  ch.send(resp) => {}\n  default => {}\n }\n println(resp);\n}\n";
    fs::write(f.0.join("src/main.wi"), source).unwrap();
    let ambiguous = f.json(&["symbol", "main::main::resp"], 1);
    assert_eq!(ambiguous["status"], "ambiguous");
    assert_eq!(
        ambiguous["result"]["candidates"].as_array().unwrap().len(),
        3
    );
    for (line, count) in [(3, 2), (5, 1), (6, 1)] {
        let selector = format!("src/main.wi:{line}:{}", if line == 3 { 6 } else { 7 });
        let refs = f.json(&["refs", &selector], 0);
        assert_eq!(refs["result"]["total"], count, "{refs}");
    }
    let nested = f.json(&["refs", "main::main::nested"], 0);
    assert_eq!(nested["result"]["total"], 1);
    let renamed = f.json(&["rename", "src/main.wi:5:7", "response"], 0);
    assert_eq!(renamed["result"]["edits"], 2);
    assert_eq!(
        fs::read_to_string(f.0.join("src/main.wi")).unwrap(),
        source.replacen(
            "let resp = ch.recv() => { println(resp);",
            "let response = ch.recv() => { println(response);",
            1
        )
    );
}

#[test]
fn indirect_reference_candidates_explain_each_site_in_json_and_text() {
    let f = Fixture::new();
    fs::write(f.0.join("src/main.wi"), "fn submit(n: i64) -> i64 { return n + 1; }\nfn apply(f: fn(i64) -> i64) -> i64 { return f(1) + f(2); }\nfn main() { let local: fn(i64) -> i64 = submit; println(local(3)); println(apply(submit)); }\n").unwrap();
    let value = f.json(&["refs", "main::submit"], 1);
    assert_eq!(value["result"]["status"], "incomplete");
    let candidates = value["result"]["unresolved_candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 3, "{value}");
    let output = f.run(&["refs", "main::submit"]);
    assert_eq!(output.status.code(), Some(1));
    let text = String::from_utf8(output.stdout).unwrap();
    for candidate in candidates {
        assert_eq!(candidate["certainty"], "signature-matched");
        let reason = candidate["reason"].as_str().unwrap();
        assert!(reason.contains("same function type"), "{reason}");
        assert!(reason.contains("not resolved"), "{reason}");
        let loc = &candidate["location"];
        assert_eq!(loc["path"], "src/main.wi");
        let site = format!("src/main.wi:{}:{}", loc["line"], loc["column"]);
        assert!(
            text.contains(&format!("{site} indirect candidate: {reason}")),
            "{text}"
        );
        let source = fs::read_to_string(f.0.join("src/main.wi")).unwrap();
        let token =
            &source[loc["start"].as_u64().unwrap() as usize..loc["end"].as_u64().unwrap() as usize];
        assert!(matches!(token, "f" | "local"), "{token}");
    }
    let absolute = f.json(
        &["references", "main::submit", "--absolute-paths", "--all"],
        1,
    );
    for candidate in absolute["result"]["unresolved_candidates"]
        .as_array()
        .unwrap()
    {
        assert!(
            std::path::Path::new(candidate["location"]["path"].as_str().unwrap()).is_absolute()
        );
        assert!(candidate["reason"].is_string());
    }
    let other = f.json(&["refs", "main::main"], 0);
    assert_eq!(other["result"]["status"], "ok");
    assert!(
        other["result"]["unresolved_candidates"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn indirect_reference_candidate_counts_scale_without_truncation() {
    let f = Fixture::new();
    for n in [1, 8, 64] {
        let calls = "println(f(1));".repeat(n);
        fs::write(f.0.join("src/main.wi"), format!("fn submit(n: i64) -> i64 {{ return n + 1; }}\nfn apply(f: fn(i64) -> i64) {{ {calls} }}\nfn main() {{ apply(submit); }}\n")).unwrap();
        let value = f.json(&["refs", "main::submit"], 1);
        let candidates = value["result"]["unresolved_candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), n);
        let sites: std::collections::HashSet<_> = candidates
            .iter()
            .map(|c| c["location"].to_string())
            .collect();
        assert_eq!(sites.len(), n);
        let output = f.run(&["refs", "main::submit"]);
        assert_eq!(output.status.code(), Some(1));
        let text = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            text.lines()
                .filter(|line| line.contains("indirect candidate:"))
                .count(),
            n,
            "{text}"
        );
        println!(
            "indirect calls={n} JSON candidates={} text candidates={n}",
            candidates.len()
        );
    }
}

#[test]
fn indirect_reference_candidates_include_imported_static_methods() {
    let f = Fixture::new();
    fs::write(f.0.join("src/order.wi"), "module order;\npub class Plain { pub static fn normalize(t: String) -> String { return t; } }\npub class Stem { pub static fn normalize(t: String) -> String { return t; } }\n").unwrap();
    fs::write(f.0.join("src/main.wi"), "import order;\nfn map_terms(f: fn(String) -> String, t: String) -> String { return f(t); }\nfn main() { println(order::Plain::normalize(\"hi\")); }\n").unwrap();
    for selector in ["order::Plain::normalize", "order::Stem::normalize"] {
        let value = f.json(&["refs", selector], 1);
        let candidates = value["result"]["unresolved_candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 1, "{value}");
        assert_eq!(candidates[0]["location"]["path"], "src/main.wi");
        assert_eq!(candidates[0]["location"]["line"], 2);
        assert_eq!(candidates[0]["location"]["column"], 69);
        assert_eq!(candidates[0]["certainty"], "signature-matched");
        assert!(
            candidates[0]["reason"]
                .as_str()
                .unwrap()
                .contains("same function type")
        );
    }
}

#[test]
fn literal_effect_capture_respects_shadowed_panic_callable() {
    use willow_compiler::semantic::effects::RuntimeEffects as E;
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        r#"
fn identity(s: String) -> String { return s; }
fn invoke(panic: fn(String) -> String, message: String) -> String { return panic(message); }
fn ordinary(f: fn(String) -> String, message: String) -> String { return f(message); }
fn main() { println(invoke(identity, "x")); println(ordinary(identity, "x")); }
"#,
    )
    .unwrap();
    let normal = f.json(&["effects", "ordinary"], 0);
    let shadowed = f.json(&["effects", "invoke", "--explain"], 0);
    assert_eq!(
        shadowed["result"]["bounds"], normal["result"]["bounds"],
        "{shadowed}"
    );
    assert_eq!(
        shadowed["result"]["bounds"]["runtime"].as_u64().unwrap()
            & u64::from(E::MAY_ALLOCATE.bits()),
        0,
        "{shadowed}"
    );
    assert!(
        shadowed["result"]["effect_evidence"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["witness"]["cause"]["operation"] != "builtin-call"),
        "{shadowed}"
    );
}

#[test]
fn explicit_panic_effects_locate_raise_and_payload_allocation() {
    use willow_compiler::semantic::effects::RuntimeEffects as E;
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        r#"
fn raise(message: String) { panic(message); }
fn async_raise(message: String) { panic(message); }
fn relay(message: String) { raise(message); }
fn literal_first(message: String) { let label = "cold"; panic(message); }
fn main() {}
"#,
    )
    .unwrap();
    for name in ["raise", "async_raise", "relay", "literal_first"] {
        let value = f.json(&["effects", name, "--explain"], 0);
        assert_eq!(value["result"]["status"], "ok", "{value}");
        assert_eq!(
            value["result"]["bounds"]["runtime"],
            E::MAY_ALLOCATE.union(E::MAY_PANIC).bits(),
            "{value}"
        );
        for effect in [E::MAY_ALLOCATE, E::MAY_PANIC] {
            let evidence = value["result"]["effect_evidence"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["effect"] == effect.bits());
            // The payload is allocated only while panicking, which the
            // allocation effect does not count.
            if name != "literal_first" && effect == E::MAY_ALLOCATE {
                assert!(evidence.is_none(), "{value}");
                assert_eq!(value["result"]["effects"][0]["state"], "none", "{value}");
                continue;
            }
            let evidence = evidence.unwrap();
            assert_eq!(evidence["status"], "conservative-bound", "{value}");
            assert!(
                evidence["witness"]["cause"]["location"]["line"].is_number(),
                "{value}"
            );
            let operation = if effect == E::MAY_PANIC {
                "builtin-call"
            } else {
                "string-literal-allocation"
            };
            assert_eq!(
                evidence["witness"]["cause"]["operation"], operation,
                "{value}"
            );
        }
    }
}

#[test]
fn string_literal_witness_does_not_hide_unknown_call_capabilities() {
    use willow_compiler::semantic::effects::RuntimeEffects as E;
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        r#"
fn apply(f: fn(i64) -> i64) -> i64 { let label = "cold"; return f(1); }
fn relay(f: fn(i64) -> i64) -> i64 { return apply(f); }
fn main() {}
"#,
    )
    .unwrap();
    for name in ["apply", "relay"] {
        let value = f.json(&["effects", name, "--explain"], 1);
        assert_eq!(value["result"]["status"], "unknown", "{value}");
        let evidence = value["result"]["effect_evidence"].as_array().unwrap();
        let allocation = evidence
            .iter()
            .find(|e| e["effect"] == E::MAY_ALLOCATE.bits())
            .unwrap();
        assert_eq!(
            allocation["witness"]["cause"]["operation"], "string-literal-allocation",
            "{value}"
        );
        assert!(
            evidence.iter().any(|e| e["status"] == "missing-witness"),
            "{value}"
        );
        assert!(
            !value["result"]["unknown_causes"]
                .as_array()
                .unwrap()
                .is_empty(),
            "{value}"
        );
    }
}

#[test]
fn string_literal_effects_have_cold_allocation_witnesses() {
    use willow_compiler::semantic::effects::RuntimeEffects as E;
    let f = Fixture::new();
    let source = include_str!("../example/string_literal_effects.wi");
    fs::write(f.0.join("src/main.wi"), source).unwrap();
    for selector in [
        "literal",
        "empty",
        "unicode",
        "escaped",
        "local",
        "branch",
        "argument",
        "nested_argument",
        "relay",
        "repeated",
        "generic",
        "generic_call",
        "Label::name",
        "Label::argument",
        "Label::relay",
        "GenericLabel::name",
        "method",
        "method_argument",
        "inherited",
        "dispatch",
    ] {
        let qualified = format!("main::{selector}");
        for source_mode in [false, true] {
            let mut args = vec!["effects", &qualified, "--explain"];
            if source_mode {
                args.extend(["--source", "src/main.wi"]);
            }
            let value = f.json(&args, 0);
            assert_eq!(value["status"], "ok", "{selector}: {value}");
            let result = &value["result"];
            assert_eq!(result["status"], "ok", "{selector}: {value}");
            assert_eq!(
                result["bounds"]["runtime"],
                E::MAY_ALLOCATE.bits(),
                "{selector}: {value}"
            );
            assert_eq!(result["unknown_causes"], serde_json::json!([]), "{value}");
            let evidence = result["effect_evidence"].as_array().unwrap();
            assert_eq!(evidence.len(), 1, "{value}");
            let allocation = &evidence[0];
            assert_eq!(allocation["effect"], E::MAY_ALLOCATE.bits(), "{value}");
            assert_eq!(allocation["status"], "conservative-bound", "{value}");
            let witness = &allocation["witness"];
            assert_eq!(
                witness["cause"]["operation"], "string-literal-allocation",
                "{value}"
            );
            let location = &witness["cause"]["location"];
            assert_eq!(
                location["path"],
                if source_mode {
                    "main.wi"
                } else {
                    "src/main.wi"
                },
                "{value}"
            );
            let start = location["start"].as_u64().unwrap() as usize;
            let end = location["end"].as_u64().unwrap() as usize;
            assert!(source[start..end].starts_with('"'), "{value}");
            assert!(source[start..end].ends_with('"'), "{value}");
            let reason = witness["reason"].as_str().unwrap();
            assert!(
                reason.contains("first use") && reason.contains("without allocating"),
                "{value}"
            );
        }
    }
    for selector in ["identity", "integer"] {
        let value = f.json(&["effects", selector], 0);
        assert_eq!(value["result"]["bounds"]["runtime"], 0, "{value}");
        assert_eq!(
            value["result"]["effect_evidence"],
            serde_json::json!([]),
            "{value}"
        );
    }
    for selector in ["concat", "literal_concat"] {
        let value = f.json(&["effects", selector, "--explain"], 0);
        let allocation = value["result"]["effect_evidence"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["effect"] == E::MAY_ALLOCATE.bits())
            .unwrap();
        assert_eq!(
            allocation["witness"]["cause"]["operation"], "string-concatenation",
            "{value}"
        );
    }
    let output = f.run(&["effects", "literal", "--explain"]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("effects literal: ok"), "{text}");
    assert!(text.contains("may-allocate: may"), "{text}");
    assert!(
        text.contains("operation=string-literal-allocation"),
        "{text}"
    );
    assert!(!text.contains("missing-witness"), "{text}");
}

#[test]
fn effect_witness_precision_literals_scheduler_and_unknown_origins() {
    use willow_compiler::semantic::effects::RuntimeEffects as E;
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        include_str!("../tests/regressions/effect_witness_precision.wi"),
    )
    .unwrap();
    for name in ["literal", "literal_relay"] {
        let value = f.json(&["effects", &format!("main::{name}"), "--explain"], 0);
        assert_ne!(
            value["result"]["bounds"]["runtime"].as_u64().unwrap()
                & u64::from(E::MAY_ALLOCATE.bits()),
            0,
            "{value}"
        );
        let allocation = value["result"]["effect_evidence"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["effect"] == E::MAY_ALLOCATE.bits())
            .unwrap();
        assert_eq!(value["result"]["status"], "ok", "{value}");
        assert_eq!(allocation["status"], "conservative-bound", "{value}");
        assert_eq!(
            allocation["witness"]["cause"]["operation"], "string-literal-allocation",
            "{value}"
        );
        assert_eq!(
            allocation["witness"]["cause"]["location"]["line"], 3,
            "{value}"
        );
    }
    for name in [
        "panic_message",
        "allocate_after_literal",
        "allocate_before_literal",
        "allocate_relay",
        "concat",
    ] {
        let value = f.json(&["effects", &format!("main::{name}"), "--explain"], 0);
        assert!(!value.to_string().contains("string-allocation"), "{value}");
        if name.starts_with("allocate") || name == "concat" {
            let allocation = value["result"]["effect_evidence"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["effect"] == E::MAY_ALLOCATE.bits())
                .unwrap();
            assert_eq!(
                allocation["witness"]["cause"]["operation"],
                if name == "concat" {
                    "string-concatenation"
                } else {
                    "object-allocation"
                },
                "{value}"
            );
            assert!(
                allocation["witness"]["cause"]["location"]["line"].is_number(),
                "{value}"
            );
        }
    }
    for name in [
        "timer_zero",
        "timer_positive",
        "timer_negative",
        "scheduler_yield",
        "timer_relay",
    ] {
        let value = f.json(&["effects", &format!("main::{name}"), "--explain"], 0);
        let bits = value["result"]["bounds"]["runtime"].as_u64().unwrap();
        assert_eq!(
            bits & u64::from(E::MAY_BLOCK.bits() | E::NO_PREEMPT_REGION.bits()),
            0,
            "{value}"
        );
        assert_eq!(
            bits & u64::from(E::MAY_SUSPEND.bits()) != 0,
            name != "timer_relay",
            "{value}"
        );
        if name == "timer_relay" {
            let sites: Vec<_> = value["result"]["effect_evidence"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|site| site["effect"] == E::MAY_SUSPEND.bits())
                .collect();
            assert_eq!(sites.len(), 1, "{value}");
            assert_eq!(sites[0]["task_relationship"]["kind"], "spawn", "{value}");
            assert_eq!(
                sites[0]["task_relationship"]["location"]["line"], 14,
                "{value}"
            );
            assert_eq!(
                sites[0]["witness"]["cause"]["location"]["line"], 11,
                "{value}"
            );
        }
    }
    // `increment` is the only known value of `f`, so its panic is a bound for
    // the indirect call in `apply`. Nothing calls `dispatch`, so the value it
    // passes on may have any other effect.
    for name in ["apply", "relay", "dispatch"] {
        let value = f.json(&["effects", &format!("main::{name}"), "--explain"], 1);
        assert_eq!(
            value["result"]["unknown_causes"],
            serde_json::json!([]),
            "{value}"
        );
        let panic = value["result"]["effect_evidence"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["effect"] == E::MAY_PANIC.bits())
            .unwrap();
        assert_eq!(panic["status"], "conservative-bound", "{value}");
        assert_eq!(
            panic["witness"]["cause"]["operation"], "indirect-call",
            "{value}"
        );
        assert_eq!(panic["witness"]["cause"]["location"]["line"], 16, "{value}");
        let output = f.run(&["effects", &format!("main::{name}"), "--verbose"]);
        let text = String::from_utf8(output.stdout).unwrap();
        // Wrappers name the call chain that reaches the indirect call.
        let chain = match name {
            "apply" => "",
            "relay" => "chain=main::relay -> main::apply; ",
            _ => "chain=main::dispatch -> main::Child::run -> main::apply; ",
        };
        assert!(
            text.contains(&format!(
                "operation=indirect-call; {chain}at src/main.wi:16:45"
            )),
            "{text}"
        );
        assert!(!text.contains("Incomplete effect summary"), "{text}");
        assert!(!text.contains("kind=unavailable"), "{text}");
        let rows = value["result"]["effect_evidence"].as_array().unwrap().len();
        assert!(
            text.contains(&format!("Evidence for main::{name}: {rows}\n")),
            "{text}"
        );
    }
}

#[test]
fn effect_witness_precision_shadowed_scheduler_names_are_task_awaits() {
    use willow_compiler::semantic::effects::RuntimeEffects as E;
    let f = Fixture::new();
    // A user `sleep` is not the scheduler builtin: its explicit join waits for its Task.
    fs::write(
        f.0.join("src/main.wi"),
        "fn done() {}\nfn sleep(n: i64) -> Task<()> { return spawn done(); }\nfn custom() { let task = sleep(1); task.join(); }\nfn main() {}\n",
    )
    .unwrap();
    let value = f.json(&["effects", "main::custom", "--explain"], 0);
    let evidence = value["result"]["effect_evidence"].as_array().unwrap();
    assert!(
        evidence.iter().all(|e| e["effect"] != E::MAY_BLOCK.bits()),
        "{value}"
    );
    let suspend = evidence
        .iter()
        .find(|e| e["witness"]["cause"]["operation"] == "await")
        .unwrap();
    assert_eq!(suspend["witness"]["awaited_type"], "Task<void>", "{value}");
    // The same spelling with an ordinary result cannot fabricate a wait site.
    fs::write(
        f.0.join("src/main.wi"),
        "fn sleep(n: i64) {} fn yield() {} fn custom() { sleep(1); yield(); } fn main() {}\n",
    )
    .unwrap();
    let ordinary = f.json(&["effects", "main::custom", "--explain"], 0);
    assert_eq!(
        ordinary["result"]["bounds"]["runtime"].as_u64().unwrap()
            & u64::from(E::MAY_SUSPEND.bits()),
        0,
        "{ordinary}"
    );
    assert!(
        ordinary["result"]["effect_evidence"]
            .as_array()
            .unwrap()
            .iter()
            .all(|site| site["witness"]["cause"]["operation"] != "await"),
        "{ordinary}"
    );
    for source in [
        "fn custom() { let sleep = |n: i64| {}; let yield = || {}; sleep(1); yield(); } fn main() { custom(); }\n",
        "fn noop(n: i64) {} fn pause() {} fn custom(sleep: fn(i64) -> void, yield: fn() -> void) { sleep(1); yield(); } fn main() { custom(noop, pause); }\n",
    ] {
        fs::write(f.0.join("src/main.wi"), source).unwrap();
        let shadowed = f.json(&["effects", "main::custom", "--explain"], 0);
        assert_eq!(
            shadowed["result"]["bounds"]["runtime"].as_u64().unwrap()
                & u64::from(E::MAY_SUSPEND.union(E::MAY_BLOCK).bits()),
            0,
            "{source}\n{shadowed}"
        );
        for field in ["effect_evidence", "compiler_witnesses"] {
            assert!(
                shadowed["result"][field]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|site| site["witness"]["cause"]["operation"] != "await"),
                "{source}\n{shadowed}"
            );
        }
    }
}

#[test]
fn builtin_wait_effect_evidence_separates_spawn_from_ordinary_calls() {
    use willow_compiler::semantic::effects::RuntimeEffects as E;
    let f = Fixture::new();
    let source = "fn only_spawn() {\n    spawn sleep(1);\n}\nfn mixed() {\n    spawn sleep(1);\n    sleep(2);\n}\nfn argument() -> i64 { sleep(0); return 1; }\nfn spawned_argument() { spawn sleep(argument()); }\nfn main() {}\n";
    fs::write(f.0.join("src/main.wi"), source).unwrap();
    for (name, suspends, child_line, local_line) in
        [("only_spawn", false, 2, None), ("mixed", true, 5, Some(6))]
    {
        let value = f.json(
            &["effects", &format!("main::{name}"), "--all", "--explain"],
            0,
        );
        let runtime = value["result"]["bounds"]["runtime"].as_u64().unwrap();
        assert_eq!(
            runtime & u64::from(E::MAY_SUSPEND.bits()) != 0,
            suspends,
            "{value}"
        );
        let state = value["result"]["effects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|state| state["effect"] == E::MAY_SUSPEND.bits())
            .unwrap();
        assert_eq!(
            state["state"],
            if suspends { "may" } else { "none" },
            "{value}"
        );
        let sites: Vec<_> = value["result"]["effect_evidence"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|site| {
                site["effect"] == E::MAY_SUSPEND.bits()
                    && site["witness"]["cause"]["operation"] == "await"
            })
            .collect();
        let child: Vec<_> = sites
            .iter()
            .filter(|site| site["task_relationship"]["kind"] == "spawn")
            .collect();
        assert_eq!(child.len(), 1, "{value}");
        assert_eq!(
            child[0]["witness"]["cause"]["location"]["line"], child_line,
            "{value}"
        );
        let local: Vec<_> = sites
            .iter()
            .filter(|site| site["task_relationship"]["kind"] != "spawn")
            .collect();
        assert_eq!(local.len(), usize::from(local_line.is_some()), "{value}");
        if let Some(line) = local_line {
            assert_eq!(
                local[0]["witness"]["cause"]["location"]["line"], line,
                "{value}"
            );
        }
    }
    let argument = f.json(&["effects", "main::spawned_argument", "--all"], 0);
    let state = argument["result"]["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|state| state["effect"] == E::MAY_SUSPEND.bits())
        .unwrap();
    assert_eq!(state["state"], "may", "{argument}");
    assert_ne!(
        argument["result"]["bounds"]["runtime"].as_u64().unwrap()
            & u64::from(E::MAY_SUSPEND.bits()),
        0,
        "{argument}"
    );
}

#[test]
fn generic_closure_value_calls_keep_queries_available() {
    let f = Fixture::new();
    // Closure-value calls inside generic functions and methods, instantiated
    // several times, from the entry module and from an imported module.
    fs::write(
        f.0.join("src/coll.wi"),
        "module coll;\n\
         pub fn apply<T>(x: T, f: fn(T) -> T) -> T { return f(x); }\n\
         pub fn relay<T>(x: T, f: fn(T) -> T) -> T { return apply(x, f); }\n\
         pub fn nested<T>(x: T, f: fn(T) -> T) -> T { let h = |y: T| f(y); return h(x); }\n\
         pub class Box<T> {\n    pub value: T;\n    pub fn map(self, f: fn(T) -> T) -> T { return f(self.value); }\n    pub fn twice(self, f: fn(T) -> T) -> T { let g = f; return g(g(self.value)); }\n}\n",
    )
    .unwrap();
    fs::write(
        f.0.join("src/main.wi"),
        "import coll;\nimport coll::Box;\n\
         fn local<T>(x: T, f: fn(T) -> T) -> T { return f(x); }\n\
         fn unrelated() -> i64 { return 7; }\n\
         fn main() {\n    let k = 1;\n    println(local(3, |x: i64| x + k));\n    println(local(\"a\", |s: String| s + \"b\"));\n    println(coll::apply(3, |x: i64| x + k));\n    println(coll::apply(\"c\", |s: String| s + \"d\"));\n    println(coll::relay(4, |x: i64| x * 2));\n    println(coll::nested(5, |x: i64| x - k));\n    let b = new Box<i64>(10);\n    println(b.map(|x: i64| x + k));\n    println(b.twice(|x: i64| x + 1));\n    let c = new Box<String>(\"q\");\n    println(c.map(|s: String| s + \"!\"));\n    println(c.twice(|s: String| s + \"?\"));\n    println(unrelated());\n}\n",
    )
    .unwrap();
    let check = f.run(&["check"]);
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    // Unrelated symbols, the generic declarations, and the call sites all answer.
    for selector in [
        "main::main",
        "main::unrelated",
        "main::local",
        "coll::apply",
        "coll::relay",
        "coll::nested",
        "coll::Box::map",
        "coll::Box::twice",
    ] {
        for command in ["symbol", "type", "refs", "impact"] {
            let value = f.json(&[command, selector], 0);
            let text = value.to_string();
            assert!(!text.contains("$mono$"), "{command} {selector}: {text}");
            assert!(!text.contains("$pkg"), "{command} {selector}: {text}");
        }
    }
    let unrelated = f.json(&["effects", "main::unrelated"], 0);
    assert_eq!(unrelated["result"]["status"], "ok", "{unrelated}");
    // Body-based bounds now resolve these indirect calls. Preserve the source
    // ownership/count regression independently of effect certainty.
    let snapshot = willow_compiler::CompilerSession::new(
        f.0.join("src/main.wi").to_str().unwrap(),
        "",
        &willow_compiler::CompilerOptions::debug(),
        None,
    )
    .analysis_with_emitter(&mut willow_compiler::diagnostics::HumanEmitter)
    .unwrap();
    for (selector, sites) in [
        ("main::local", 1),
        ("coll::apply", 1),
        ("coll::nested", 1),
        ("coll::Box::map", 1),
        ("coll::Box::twice", 2),
    ] {
        let value = f.json(&["effects", selector], 1);
        let text = value.to_string();
        assert_eq!(value["result"]["status"], "incomplete", "{text}");
        // The callbacks known here do not wait, but the storage and callers of
        // public declarations are open, and so is the value `local` receives.
        assert_eq!(value["result"]["effects"][1]["state"], "unknown", "{text}");
        let name = selector.split_once("::").unwrap().1;
        let function = snapshot.functions.iter().find(|f| f.name == name).unwrap();
        let calls = &snapshot.semantic.effect_calls[&function.id];
        // Specializations can select different candidate buckets at one source
        // site. Count source sites, retaining every resolved target in the graph.
        let locations: std::collections::HashSet<_> = calls
            .iter()
            .filter(|call| call.indirect.is_some())
            .map(|call| (&call.location.path, call.location.start, call.location.end))
            .collect();
        assert_eq!(locations.len(), sites, "{selector}: {calls:?}");
        assert!(
            snapshot
                .semantic
                .unresolved_calls
                .get(&function.id)
                .is_none_or(Vec::is_empty),
            "{selector}"
        );
        assert!(!text.contains("$mono$"), "{selector}: {text}");
        assert!(!text.contains("$pkg"), "{selector}: {text}");
    }
    // Known bounds propagate through merged generic identities to callers.
    let relay = f.json(&["effects", "coll::relay"], 1);
    assert_eq!(relay["result"]["status"], "incomplete", "{relay}");
    // The concrete caller supplies every callback, so the shared contract
    // judgment closes these calls even though the public declarations stay open.
    let main = f.json(&["effects", "main::main"], 0);
    assert_eq!(main["result"]["status"], "ok", "{main}");
    assert_eq!(main["result"]["bounds"]["judged"]["unknown"], 0, "{main}");
    let binding = f.json(&["type", "main::main::b"], 0);
    assert_eq!(
        binding["result"]["type_display"], "coll::Box<i64>",
        "{binding}"
    );
    let position = f.json(&["type", "src/main.wi:7:13"], 0);
    assert!(
        position["result"]["type_display"]
            .as_str()
            .is_some_and(|ty| ty.starts_with("fn<")),
        "{position}"
    );
    let preview = f.json(&["rename", "coll::apply", "run", "--dry-run", "--diff"], 0);
    assert!(preview.to_string().contains("run"), "{preview}");
    let preview = f.json(&["rename", "main::local", "call", "--dry-run", "--diff"], 0);
    assert!(preview.to_string().contains("call"), "{preview}");
}

#[test]
fn generic_source_queries() {
    let f = Fixture::new();
    fs::write(f.0.join("src/coll.wi"), "module coll;\npub fn fold<T>(value: T) -> T { return value; }\npub fn unused<T>(value: T) -> T { return value; }\npub class Ring<T> {\n    pub value: T;\n    pub fn push(self, value: T) -> T { return value; }\n}\n").unwrap();
    fs::write(f.0.join("src/main.wi"), "import coll::fold;\nimport coll::Ring;\nfn main() { println(fold(1)); println(fold(2.0)); let r = new Ring<i64>(3); println(r.push(4)); }\n").unwrap();
    let check = f.run(&["check"]);
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    let overview = f.json(&["overview", "src/coll.wi", "--depth", "1"], 0);
    let text = overview.to_string();
    assert!(text.contains("fold"), "{text}");
    assert!(text.contains("unused"), "{text}");
    assert!(text.contains("Ring"), "{text}");
    let symbols = overview["files"][0]["symbols"].as_array().unwrap();
    for name in ["fold", "unused", "Ring"] {
        let symbol = symbols.iter().find(|s| s["name"] == name).unwrap();
        assert_eq!(symbol["type_params"], serde_json::json!(["T"]), "{symbol}");
    }
    assert!(!text.contains("$mono$"));
    assert!(!text.contains("$pkg"));
    let callee = f.json(&["type", "src/main.wi:3:21"], 0);
    assert_eq!(
        callee["result"]["type_display"], "fn<T>(T) -> T",
        "{callee}"
    );
    let unused = f.json(&["symbol", "coll::unused"], 0);
    assert_eq!(
        unused["result"]["selected"]["selector"], "coll::unused",
        "{unused}"
    );
    let ring = f.json(&["symbol", "coll::Ring"], 0);
    assert_eq!(
        ring["result"]["selected"]["selector"], "coll::Ring",
        "{ring}"
    );
    let binding = f.json(&["type", "main::main::r"], 0);
    assert_eq!(
        binding["result"]["type_display"], "coll::Ring<i64>",
        "{binding}"
    );
    let effects = f.json(&["effects", "main::main"], 0);
    assert_eq!(effects["result"]["status"], "ok", "{effects}");
    for selector in [
        "coll::fold",
        "coll::Ring::push",
        "src/coll.wi:2:8",
        "src/coll.wi:6:12",
    ] {
        for command in ["symbol", "refs", "type", "impact", "effects"] {
            let value = f.json(&[command, selector], 0);
            let text = value.to_string();
            if command == "type" {
                assert!(
                    value["result"]["type_display"]
                        .as_str()
                        .is_some_and(|ty| ty.starts_with("fn<")),
                    "callee/declaration must report callable type: {text}"
                );
            }
            if command == "refs" && selector == "coll::fold" {
                assert_eq!(
                    value["result"]["references"].as_array().unwrap().len(),
                    3,
                    "{value}"
                );
            }
            if command == "effects" {
                assert_eq!(value["result"]["status"], "ok", "{value}");
                assert_eq!(
                    value["result"]["unknown_causes"],
                    serde_json::json!([]),
                    "{value}"
                );
            }
            assert!(!text.contains("$mono$"), "{command} {selector}: {text}");
            assert!(!text.contains("$pkg"), "{command} {selector}: {text}");
        }
    }
    let refs = f.json(&["refs", "coll::fold"], 0);
    assert!(refs.to_string().contains("main.wi"), "{refs}");
    let preview = f.json(
        &["rename", "coll::fold", "reduce", "--dry-run", "--diff"],
        0,
    );
    assert!(preview.to_string().contains("reduce"), "{preview}");
    assert_eq!(preview["result"]["edits"], 4, "{preview}");
    let method = f.json(
        &["rename", "coll::Ring::push", "put", "--dry-run", "--diff"],
        0,
    );
    assert_eq!(method["result"]["edits"], 2, "{method}");
    for format in ["human", "ndjson"] {
        for args in [
            vec!["overview", "src/coll.wi", "--depth", "1"],
            vec!["effects", "main::main"],
            vec!["symbol", "coll::fol"],
        ] {
            let mut args = args;
            args.extend(["--format", format]);
            let out = f.run(&args);
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(!text.contains("$mono$"), "{text}");
            assert!(!text.contains("$pkg"), "{text}");
        }
    }
    f.json(&["rename", "coll::fold", "reduce"], 0);
    assert!(
        fs::read_to_string(f.0.join("src/coll.wi"))
            .unwrap()
            .contains("fn reduce<T>")
    );
    let main = fs::read_to_string(f.0.join("src/main.wi")).unwrap();
    assert!(main.contains("import coll::reduce;"));
    assert_eq!(main.matches("reduce(").count(), 2);
    f.json(&["rename", "coll::Ring::push", "put"], 0);
    assert!(
        fs::read_to_string(f.0.join("src/coll.wi"))
            .unwrap()
            .contains("fn put(")
    );
    assert!(
        fs::read_to_string(f.0.join("src/main.wi"))
            .unwrap()
            .contains("r.put(")
    );
    fs::write(f.0.join("src/other.wi"), "module other;\nimport coll::reduce as preserve;\nimport coll::Ring as Bucket;\npub fn apply() -> i64 { let bucket = new Bucket<i64>(2); return preserve(bucket.put(9)); }\n").unwrap();
    let main = fs::read_to_string(f.0.join("src/main.wi")).unwrap();
    fs::write(f.0.join("src/main.wi"), format!("import other;\n{main}")).unwrap();
    let source = fs::read_to_string(f.0.join("src/other.wi")).unwrap();
    for (token, command, expected) in [
        ("preserve(bucket", "type", "fn<T>(T) -> T"),
        ("Bucket<i64>", "symbol", "coll::Ring"),
    ] {
        let start = source.find(token).unwrap();
        let prefix = &source[..start];
        let line = prefix.bytes().filter(|b| *b == b'\n').count() + 1;
        let column = prefix.rsplit('\n').next().unwrap().chars().count() + 1;
        let selector = format!("src/other.wi:{line}:{column}");
        let result = f.json(&[command, &selector], 0);
        if command == "type" {
            assert_eq!(result["result"]["type_display"], expected, "{result}");
        } else {
            assert_eq!(
                result["result"]["selected"]["selector"], expected,
                "{result}"
            );
        }
    }
    let refs = f.json(&["refs", "coll::reduce"], 0);
    assert_eq!(
        refs["result"]["references"].as_array().unwrap().len(),
        5,
        "{refs}"
    );
    let preview = f.json(
        &["rename", "coll::reduce", "combine", "--dry-run", "--diff"],
        0,
    );
    assert_eq!(preview["result"]["edits"], 5, "{preview}");
    f.json(&["rename", "coll::reduce", "combine"], 0);
    let other = fs::read_to_string(f.0.join("src/other.wi")).unwrap();
    assert!(
        other.contains("import coll::combine as preserve;"),
        "{other}"
    );
    assert!(other.contains("return preserve(bucket.put(9))"), "{other}");
}

#[test]
fn uninstantiated_generic_body_refs_and_rename() {
    for (cross_module, instantiated_target) in
        [(false, false), (true, false), (false, true), (true, true)]
    {
        let f = Fixture::new();
        let (selector, caller, file, original) = if cross_module {
            fs::write(
                f.0.join("src/coll.wi"),
                "module coll;\npub fn fold<T>(x: T) -> T { return x; }\n",
            )
            .unwrap();
            let source = "module unused;\nimport coll::fold as imported;\npub fn wrapper<T>(x: T) -> T { return imported(x); }\n";
            fs::write(f.0.join("src/unused.wi"), source).unwrap();
            fs::write(
                f.0.join("src/main.wi"),
                if instantiated_target {
                    "import unused; import coll; fn main() { println(coll::fold(1)); }\n"
                } else {
                    "import unused; fn main() {}\n"
                },
            )
            .unwrap();
            (
                "coll::fold",
                "unused::wrapper",
                "src/unused.wi",
                source.to_owned(),
            )
        } else {
            let source = format!(
                "fn fold<T>(x: T) -> T {{ return x; }}\nfn wrapper<T>(x: T) -> T {{ return fold(x); }}\nfn main() {{ {} }}\n",
                if instantiated_target {
                    "println(fold(1));"
                } else {
                    ""
                }
            );
            fs::write(f.0.join("src/main.wi"), &source).unwrap();
            ("main::fold", "main::wrapper", "src/main.wi", source)
        };
        let refs = f.json(&["refs", selector], 0);
        let references = refs["result"]["references"].as_array().unwrap();
        assert_eq!(
            references.len(),
            if cross_module { 2 } else { 1 } + usize::from(instantiated_target),
            "{refs}"
        );
        let call = references
            .iter()
            .find(|r| r["location"]["path"] == file && r["role"] == "call")
            .unwrap();
        let position = format!(
            "{file}:{}:{}",
            call["location"]["line"], call["location"]["column"]
        );
        let symbol = f.json(&["symbol", &position], 0);
        assert_eq!(
            symbol["result"]["selected"]["selector"], selector,
            "{symbol}"
        );
        let typed = f.json(&["type", &position], 0);
        assert_eq!(typed["result"]["type_display"], "fn<T>(T) -> T", "{typed}");
        let impact = f.json(&["impact", selector], 0);
        assert!(impact.to_string().contains(caller), "{impact}");
        if !cross_module {
            fs::write(
                f.0.join(file),
                format!(
                    "{original}fn shadow<T>(fold: fn(T) -> T, x: T) -> T {{ return fold(x); }}\n"
                ),
            )
            .unwrap();
        }
        let preview = f.json(&["rename", selector, "reduce", "--dry-run", "--diff"], 0);
        assert_eq!(
            preview["result"]["edits"],
            2 + usize::from(instantiated_target),
            "{preview}"
        );
        f.json(&["rename", selector, "reduce"], 0);
        let source = fs::read_to_string(f.0.join(file)).unwrap();
        assert!(
            source.contains(if cross_module {
                "return imported(x);"
            } else {
                "return reduce(x);"
            }),
            "{source}"
        );
        if cross_module {
            assert!(
                source.contains("import coll::reduce as imported;"),
                "{source}"
            );
            assert!(
                fs::read_to_string(f.0.join("src/coll.wi"))
                    .unwrap()
                    .contains("fn reduce<T>")
            );
        } else {
            assert!(source.contains("fn reduce<T>"));
            assert!(
                source.contains("fn shadow<T>(fold: fn(T) -> T, x: T) -> T { return fold(x); }"),
                "{source}"
            );
        }
        assert_eq!(
            original.matches("fn wrapper<T>").count(),
            source.matches("fn wrapper<T>").count()
        );
        for text in [
            refs.to_string(),
            symbol.to_string(),
            typed.to_string(),
            preview.to_string(),
        ] {
            assert!(!text.contains("$mono$"), "{text}");
            assert!(!text.contains("$pkg"), "{text}");
        }
    }
}

#[test]
fn analysis_readonly_routes_leave_lock_and_metadata_untouched() {
    for project in [true, false] {
        for existing in [false, true] {
            for route in ["api", "query", "impact", "overview", "symbol"] {
                let f = Fixture::new();
                fs::write(f.0.join("src/main.wi"), "fn main() { println(1); }\n").unwrap();
                fs::write(f.0.join("requests.json"), "[]").unwrap();
                let workspace = if project {
                    f.0.clone()
                } else {
                    f.0.join("src")
                };
                let metadata = workspace.join(".willow-edits");
                if existing {
                    fs::create_dir(&metadata).unwrap();
                    fs::write(metadata.join("keep"), "unchanged").unwrap();
                }
                let entry = f.0.join("src/main.wi");
                let target = if project { "." } else { "src/main.wi" };
                if route == "api" {
                    willow_compiler::CompilerSession::new(
                        entry.to_str().unwrap(),
                        "",
                        &willow_compiler::CompilerOptions::debug(),
                        project.then(|| f.0.clone()),
                    )
                    .analysis_with_emitter(&mut willow_compiler::diagnostics::HumanEmitter)
                    .unwrap();
                } else {
                    let args = match route {
                        "query" => vec!["query", target, "--requests", "requests.json"],
                        "impact" => vec!["impact", target, "--file", "src/main.wi", "--byte", "3"],
                        "overview" => vec!["overview", target, "--format=json"],
                        "symbol" if project => vec![
                            "symbol",
                            "main::main",
                            "--project-dir",
                            ".",
                            "--format=json",
                        ],
                        "symbol" => vec![
                            "symbol",
                            "main::main",
                            "--source",
                            "src/main.wi",
                            "--format=json",
                        ],
                        _ => unreachable!(),
                    };
                    let output = f.run(&args);
                    assert!(
                        output.status.success(),
                        "route={route} project={project}: {} {}",
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr)
                    );
                }
                assert_eq!(
                    metadata.exists(),
                    existing,
                    "route={route} project={project} existing={existing}"
                );
                assert!(
                    !f.0.join("project.lock").exists(),
                    "route={route} project={project}"
                );
                if existing {
                    assert_eq!(
                        fs::read_to_string(metadata.join("keep")).unwrap(),
                        "unchanged"
                    );
                }
            }
        }
    }
}

#[test]
fn generic_import_source_provenance_matches_project_and_standalone() {
    #[derive(Default)]
    struct Warnings(Vec<willow_compiler::diagnostics::Diagnostic>);
    impl willow_compiler::diagnostics::DiagnosticEmitter for Warnings {
        fn emit(
            &mut self,
            diagnostic: &willow_compiler::diagnostics::Diagnostic,
            _: &dyn willow_compiler::diagnostics::source_map::SourceLookup,
        ) -> std::io::Result<()> {
            self.0.push(diagnostic.clone());
            Ok(())
        }
    }
    for project in [false, true] {
        for (import, callee) in [
            ("import coll::fold;", "fold"),
            ("import coll::fold as keep;", "keep"),
            ("import coll::{fold};", "fold"),
            ("import coll;", "coll::fold"),
            ("import coll as model;", "model::fold"),
        ] {
            for explicit in [false, true] {
                let f = Fixture::new();
                fs::write(
                    f.0.join("src/coll.wi"),
                    "pub fn fold<T>(value: T) -> T { return value; }\n",
                )
                .unwrap();
                let args = if explicit { "<i64>" } else { "" };
                let source = format!("{import}\nfn main() {{ println({callee}{args}(7)); }}\n");
                fs::write(f.0.join("src/main.wi"), &source).unwrap();
                let entry = f.0.join("src/main.wi");
                let mut diagnostics = Warnings::default();
                let snapshot = willow_compiler::CompilerSession::new(
                    entry.to_str().unwrap(),
                    "",
                    &willow_compiler::CompilerOptions::debug(),
                    project.then(|| f.0.clone()),
                )
                .analysis_with_emitter(&mut diagnostics)
                .unwrap();
                if !callee.contains("::") {
                    assert!(
                        !snapshot
                            .semantic
                            .symbols
                            .iter()
                            .any(|s| s.kind == willow_compiler::ai::SymbolKind::BuiltinType
                                && s.name == "coll"),
                        "phantom namespace for {import} project={project}"
                    );
                }
                assert!(
                    !diagnostics
                        .0
                        .iter()
                        .any(|d| d.code == willow_compiler::diagnostics::ErrorCode::W2003),
                    "{import} project={project}: {:?}",
                    diagnostics.0
                );
                let function = snapshot
                    .semantic
                    .symbols
                    .iter()
                    .find(|s| {
                        s.name == "fold" && s.kind == willow_compiler::ai::SymbolKind::Function
                    })
                    .unwrap();
                let calls: Vec<_> = snapshot
                    .semantic
                    .references
                    .iter()
                    .filter(|r| r.target == function.id && r.role == "call")
                    .collect();
                assert_eq!(calls.len(), 1, "{import} project={project}");
                let call = &calls[0].location;
                assert_eq!(
                    &source[call.start..call.end],
                    callee.rsplit("::").next().unwrap()
                );
            }
        }
    }

    // The provenance filter must not hide a genuinely unused source import.
    let f = Fixture::new();
    fs::write(
        f.0.join("src/coll.wi"),
        "pub fn fold<T>(value: T) -> T { return value; }\n",
    )
    .unwrap();
    fs::write(
        f.0.join("src/main.wi"),
        "import coll::fold as keep; fn main() {}\n",
    )
    .unwrap();
    let entry = f.0.join("src/main.wi");
    let mut diagnostics = Warnings::default();
    willow_compiler::CompilerSession::new(
        entry.to_str().unwrap(),
        "",
        &willow_compiler::CompilerOptions::debug(),
        None,
    )
    .analysis_with_emitter(&mut diagnostics)
    .unwrap();
    let unused: Vec<_> = diagnostics
        .0
        .iter()
        .filter(|d| d.code == willow_compiler::diagnostics::ErrorCode::W2003)
        .collect();
    assert_eq!(unused.len(), 1, "{unused:?}");
    assert_eq!(unused[0].message, "unused import `keep`");
}

#[test]
fn builtin_effect_summaries_are_complete_and_located() {
    use willow_compiler::semantic::effects::RuntimeEffects as E;
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        r#"
import std::collections::Map;
fn res(r: Result<i64, String>) -> i64 { return r.unwrap(); }
fn opt(m: Map<String, i64>) -> i64 { return m.get("a").unwrap(); }
fn some(o: Option<i64>) -> bool { return o.is_some(); }
fn ok(r: Result<i64, String>) -> bool { return r.is_ok(); }
fn parse_only(s: String) -> bool { return f64::parse(s).is_ok(); }
fn conv(s: String) -> f64 { return match f64::parse(s) { Ok(v) => v, Err(_) => 0.0 }; }
fn main() {}
"#,
    )
    .unwrap();
    for name in ["res", "opt", "some", "ok", "parse_only", "conv"] {
        let v = f.json(&["effects", &format!("main::{name}"), "--explain"], 0);
        assert_eq!(v["result"]["status"], "ok", "{v}");
        let bits = v["result"]["bounds"]["runtime"].as_u64().unwrap();
        assert_eq!(
            bits & !u64::from(E::MAY_PANIC.union(E::MAY_ALLOCATE).bits()),
            0,
            "{v}"
        );
        for evidence in v["result"]["effect_evidence"].as_array().unwrap() {
            assert!(
                evidence["witness"]["cause"]["location"]["line"].is_number(),
                "{v}"
            );
        }
    }
}

#[test]
fn effect_await_reasons_use_checked_operand_types() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        r#"
fn value() -> i64 { return 1; }
fn task_wait(t: Task<i64>) -> i64 { return t.join(); }
fn timer_wait() { sleep(1); }
fn main() {}
"#,
    )
    .unwrap();
    for (name, ty) in [("task_wait", "Task<i64>"), ("timer_wait", "void")] {
        let v = f.json(&["effects", &format!("main::{name}"), "--explain"], 0);
        let evidence = v["result"]["effect_evidence"].as_array().unwrap();
        let waits: Vec<_> = evidence
            .iter()
            .filter(|e| e["witness"]["cause"]["operation"] == "await")
            .collect();
        assert!(!waits.is_empty(), "{v}");
        for e in waits {
            assert_eq!(e["witness"]["awaited_type"], ty, "{v}");
            assert!(e["witness"]["reason"].as_str().unwrap().contains(ty), "{v}");
            assert!(!e.to_string().contains("willow_future_await_void"), "{v}");
        }
    }
}

#[test]
fn effect_unresolved_calls_name_the_exact_site() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        "fn apply(f: fn(i64) -> i64) -> i64 { return f(1); }\nfn main() {}\n",
    )
    .unwrap();
    let v = f.json(&["effects", "main::apply", "--explain"], 1);
    let sites = v["result"]["unknown_causes"][0]["call_sites"]
        .as_array()
        .unwrap();
    assert_eq!(sites.len(), 1, "{v}");
    assert_eq!(sites[0]["operation"], "f", "{v}");
    assert_eq!(sites[0]["location"]["column"], 45, "{v}");
    let out = f.run(&["effects", "main::apply", "--verbose"]);
    assert!(
        String::from_utf8(out.stdout)
            .unwrap()
            .contains("Unresolved call `f` at src/main.wi:1:45")
    );
}

#[test]
fn module_selector_does_not_duplicate_its_own_name() {
    let f = Fixture::new();
    fs::write(f.0.join("src/main.wi"), "module main;\nfn main() {}\n").unwrap();
    let function = f.json(&["symbol", "main::main"], 0);
    assert_eq!(
        function["result"]["selected"]["kind"], "function",
        "{function}"
    );
    let module = f.json(&["symbol", "main", "--kind", "module"], 0);
    assert_eq!(module["result"]["selected"]["selector"], "main", "{module}");
    let position = f.json(&["symbol", "src/main.wi:1:8"], 0);
    assert_eq!(
        position["result"]["selected"]["kind"], "module",
        "{position}"
    );
}

#[test]
fn channel_effect_sites_and_unresolved_callee_locations() {
    use willow_compiler::semantic::effects::RuntimeEffects as E;
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        include_str!("../tests/regressions/channel_effect_witnesses.wi"),
    )
    .unwrap();
    for name in ["exchange", "relay", "optional"] {
        let value = f.json(&["effects", &format!("main::{name}"), "--explain"], 0);
        assert_eq!(value["result"]["status"], "ok", "{value}");
        assert!(
            value["result"]["unknown_causes"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            value["result"]["bounds"]["runtime"].as_u64().unwrap() & u64::from(E::MAY_BLOCK.bits()),
            0
        );
        let sites: Vec<_> = value["result"]["effect_evidence"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| {
                e["witness"]["cause"]["operation"]
                    .as_str()
                    .is_some_and(|op| op.starts_with("channel-"))
            })
            .collect();
        let expected = if name == "optional" {
            vec![("channel-recv-opt", 7)]
        } else {
            vec![("channel-recv", 3), ("channel-send", 4)]
        };
        assert_eq!(sites.len(), expected.len(), "{value}");
        for (site, (operation, line)) in sites.iter().zip(expected) {
            assert_eq!(site["effect"], E::MAY_SUSPEND.bits());
            assert_eq!(site["witness"]["cause"]["operation"], operation);
            assert_eq!(site["witness"]["cause"]["location"]["path"], "src/main.wi");
            assert_eq!(site["witness"]["cause"]["location"]["line"], line);
            assert!(
                site["witness"]["cause"]["location"]["column"]
                    .as_u64()
                    .unwrap()
                    > 0
            );
            let text = String::from_utf8(
                f.run(&["effects", &format!("main::{name}"), "--verbose"])
                    .stdout,
            )
            .unwrap();
            assert!(text.contains(operation), "{text}");
            assert!(text.contains(&format!("src/main.wi:{line}:")), "{text}");
        }
    }
    // With no supplied function value, this obligation remains unresolved.
    fs::write(f.0.join("src/main.wi"), "fn apply(f: fn(i64) -> i64) -> i64 { return f(1); }\nfn unresolved_relay(f: fn(i64) -> i64) -> i64 { return apply(f); }\nfn main() {}\n").unwrap();
    let value = f.json(&["effects", "main::unresolved_relay", "--explain"], 1);
    let causes = value["result"]["unknown_causes"].as_array().unwrap();
    assert!(
        causes
            .iter()
            .all(|cause| cause["name"] != "main::unresolved_relay")
    );
    let cause = causes
        .iter()
        .find(|cause| cause["name"] == "main::apply")
        .unwrap();
    assert_eq!(cause["call_sites"][0]["operation"], "f");
    assert_eq!(cause["call_sites"][0]["location"]["line"], 1);
    assert_eq!(cause["call_sites"][0]["location"]["column"], 45);
    let text = String::from_utf8(
        f.run(&["effects", "main::unresolved_relay", "--verbose"])
            .stdout,
    )
    .unwrap();
    assert!(
        text.contains("Unresolved call `f` at src/main.wi:1:45"),
        "{text}"
    );
}

#[test]
fn channel_effect_site_counts_scale_linearly() {
    let f = Fixture::new();
    for n in [1, 8, 64] {
        let body = "ch.send(1); ch.recv();".repeat(n);
        fs::write(
            f.0.join("src/main.wi"),
            format!("fn worker(ch: &mut Channel<i64>) {{ {body} }}\nfn main() {{}}\n"),
        )
        .unwrap();
        let value = f.json(&["effects", "main::worker", "--all", "--explain"], 0);
        let sites: Vec<_> = value["result"]["effect_evidence"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| {
                e["witness"]["cause"]["operation"]
                    .as_str()
                    .is_some_and(|op| op.starts_with("channel-"))
            })
            .collect();
        assert_eq!(sites.len(), 2 * n, "{value}");
        let unique: std::collections::HashSet<_> = sites
            .iter()
            .map(|e| e["witness"]["cause"]["location"].to_string())
            .collect();
        assert_eq!(unique.len(), 2 * n);
        println!(
            "channel pairs={n}, witnesses={}, unique={}",
            sites.len(),
            unique.len()
        );
    }
}

#[test]
fn channel_effect_types_async_and_nonchannel_controls() {
    use willow_compiler::semantic::effects::RuntimeEffects as E;
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        r#"
fn boolean(ch: &mut Channel<bool>) { ch.send(true); let v = ch.recv(); }
fn floating(ch: &mut Channel<f64>) { ch.send(1.0); let v = ch.recv(); }
fn pointer(ch: &mut Channel<String>, v: String) { ch.send(v); let x = ch.recv(); }
fn asynchronous(ch: &mut Channel<i64>) { ch.send(1); let x = ch.recv_opt(); }
fn closed(ch: &mut Channel<i64>) { ch.close(); }
class Custom { pub fn recv(self) -> i64 { return 1; } }
fn custom(c: Custom) -> i64 { return c.recv(); }
fn main() {}
"#,
    )
    .unwrap();
    for name in [
        "boolean",
        "floating",
        "pointer",
        "asynchronous",
        "closed",
        "custom",
    ] {
        let value = f.json(&["effects", &format!("main::{name}"), "--explain"], 0);
        let sites: Vec<_> = value["result"]["effect_evidence"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| {
                e["witness"]["cause"]["operation"]
                    .as_str()
                    .is_some_and(|op| op.starts_with("channel-"))
            })
            .collect();
        assert_eq!(
            sites.len(),
            if matches!(name, "closed" | "custom") {
                0
            } else {
                2
            },
            "{value}"
        );
        assert_eq!(
            value["result"]["bounds"]["runtime"].as_u64().unwrap() & u64::from(E::MAY_BLOCK.bits()),
            0,
            "{value}"
        );
        for site in sites {
            assert_eq!(site["effect"], E::MAY_SUSPEND.bits());
        }
    }
}

#[test]
fn channel_effect_imported_generic_sites_are_unique() {
    let f = Fixture::new();
    fs::write(f.0.join("src/order.wi"), "module order;\npub fn exchange<T>(ch: &mut Channel<i64>, tag: T) { ch.send(1); let x = ch.recv(); }\n").unwrap();
    fs::write(f.0.join("src/main.wi"), "import order;\nfn main() { let mut a = Channel<i64>::new(); order::exchange(&mut a, 1); order::exchange(&mut a, true); }\n").unwrap();
    let value = f.json(&["effects", "order::exchange", "--explain"], 0);
    let sites: Vec<_> = value["result"]["effect_evidence"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| {
            e["witness"]["cause"]["operation"]
                .as_str()
                .is_some_and(|op| op.starts_with("channel-"))
        })
        .collect();
    assert_eq!(sites.len(), 2, "{value}");
    for site in sites {
        assert_eq!(site["witness"]["cause"]["location"]["path"], "src/order.wi");
    }
}

#[test]
fn minor_semantic_cli_source_spellings_calls_and_coverage() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        include_str!("../tests/regressions/semantic_cli_minor/src/main.wi"),
    )
    .unwrap();
    let check = f.run(&["check"]);
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    for command in ["refs", "references", "symbol", "type"] {
        let result = f.json(&[command, "main::Base::ini"], 1);
        let suggestions = result["result"]["suggestions"]
            .as_array()
            .unwrap_or_else(|| panic!("{result}"));
        assert!(!suggestions.is_empty(), "{result}");
        assert!(
            suggestions
                .iter()
                .all(|s| !s.as_str().unwrap().contains('#')),
            "{result}"
        );
        assert!(
            suggestions.iter().any(|s| s == "main::Base::init"),
            "{result}"
        );
    }
    f.json(&["symbol", "main::Base::init"], 0);
    for command in ["refs", "references"] {
        for selector in ["main::Base::hook", "main::I::hook", "main::Child::hook"] {
            let result = f.json(&[command, selector], 0);
            assert!(
                result["result"]["coverage"]
                    .as_str()
                    .unwrap()
                    .contains("declarations are excluded"),
                "{result}"
            );
            for reference in result["result"]["references"].as_array().unwrap() {
                assert_eq!(reference["role"], "call", "{result}");
            }
            let output = f.run(&[command, selector]);
            assert!(
                String::from_utf8(output.stdout)
                    .unwrap()
                    .contains("declarations are excluded")
            );
        }
    }
    let refs = f.json(&["refs", "main::Base::hook"], 0);
    assert!(
        refs["result"]["references"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["location"]["line"] == 13 || r["location"]["line"] == 15)
            .count()
            >= 2,
        "{refs}"
    );
    let collision = f.run(&["rename", "main::Choice::First", "Second", "--dry-run"]);
    assert!(!collision.status.success());
    let message = format!(
        "{}{}",
        String::from_utf8_lossy(&collision.stdout),
        String::from_utf8_lossy(&collision.stderr)
    );
    assert!(message.contains("variant in enum Choice"), "{message}");
    assert!(!message.contains("same hierarchy"), "{message}");
    for selector in ["main::Base::hook", "main::I::hook"] {
        let result = f.json(&["impact", selector], 0);
        assert!(
            result["result"]["impact"]["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| n["selector"] == "main::Child::hook"),
            "{result}"
        );
    }
}

#[test]
fn minor_semantic_cli_constructor_overloads_and_field_controls() {
    let f = Fixture::new();
    fs::write(f.0.join("src/main.wi"), "class C { pub n: i64; pub init(self) { self.n = 0; } pub init(self, n: i64) { self.n = n; } pub fn get(self) -> i64 { return self.n; } pub fn other(self) -> i64 { return 1; } } fn main() { let c = new C(); println(c.n); println(new C().get()); }").unwrap();
    let check = f.run(&["check"]);
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    let result = f.json(&["symbol", "main::C::init"], 1);
    assert_eq!(result["status"], "ambiguous", "{result}");
    assert_eq!(result["result"]["candidates"].as_array().unwrap().len(), 2);
    let refs = f.json(&["refs", "main::C::n"], 0);
    assert!(
        refs["result"]["references"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["role"] != "call"),
        "{refs}"
    );
    let refs = f.json(&["refs", "main::C::get"], 0);
    assert_eq!(refs["result"]["references"][0]["role"], "call", "{refs}");
    let before = fs::read_to_string(f.0.join("src/main.wi")).unwrap();
    let preview = f.json(&["rename", "main::C::get", "n", "--dry-run"], 0);
    assert_eq!(preview["result"]["declarations"], 1, "{preview}");
    assert_eq!(preview["result"]["references"], 1, "{preview}");
    assert_eq!(fs::read_to_string(f.0.join("src/main.wi")).unwrap(), before);
    let collision = f.run(&["rename", "main::C::get", "other", "--dry-run"]);
    assert!(!collision.status.success());
    assert!(
        format!(
            "{}{}",
            String::from_utf8_lossy(&collision.stdout),
            String::from_utf8_lossy(&collision.stderr)
        )
        .contains("conflicts with existing member C::other")
    );
}

fn direct_max_chars_command(command: &str) {
    let f = Fixture::new();
    for format in ["human", "json", "ndjson"] {
        let selector = if command == "rename" {
            "main::main::item"
        } else {
            "order::submit"
        };
        let mut args = vec![command, selector, "--format", format];
        if command == "rename" {
            args.extend(["product", "--dry-run", "--diff"]);
        }
        let baseline = f.run(&args);
        assert!(
            baseline.status.success(),
            "{args:?}: {}\n{}",
            String::from_utf8_lossy(&baseline.stderr),
            String::from_utf8_lossy(&baseline.stdout)
        );
        let text = String::from_utf8(baseline.stdout.clone()).unwrap();
        let length = text.chars().count();
        for cap in [0, 1, 40, length - 1, length, length + 1000] {
            let cap_text = cap.to_string();
            let mut capped_args = args.clone();
            capped_args.extend(["--max-chars", &cap_text]);
            let output = f.run(&capped_args);
            let stdout = String::from_utf8(output.stdout).unwrap();
            assert!(stdout.chars().count() <= cap, "{capped_args:?}: {stdout}");
            if cap < 2 {
                assert_eq!(output.status.code(), Some(2));
                assert!(stdout.is_empty());
                assert!(
                    String::from_utf8_lossy(&output.stderr)
                        .contains("cannot fit omission metadata")
                );
                continue;
            }
            assert!(
                output.status.success(),
                "{capped_args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(output.stderr, baseline.stderr);
            if cap >= length {
                assert_eq!(stdout.as_bytes(), baseline.stdout);
            } else if format == "human" {
                let (prefix, marker) = stdout.rsplit_once("... ").unwrap();
                assert!(text.starts_with(prefix));
                assert!(marker.ends_with(" more\n"));
                assert!(marker.trim_end_matches(" more\n").parse::<usize>().unwrap() > 0);
            } else {
                let value: Value = serde_json::from_str(&stdout).unwrap();
                assert_eq!(value["truncated"], true);
                assert!(value["omitted"].as_u64().unwrap() > 0);
            }
        }
        assert_eq!(f.run(&args).stdout, baseline.stdout);
    }
}

macro_rules! max_chars_command_test {
    ($name:ident, $command:literal) => {
        #[test]
        fn $name() {
            direct_max_chars_command($command);
        }
    };
}
max_chars_command_test!(direct_max_chars_refs, "refs");
max_chars_command_test!(direct_max_chars_references, "references");
max_chars_command_test!(direct_max_chars_symbol, "symbol");
max_chars_command_test!(direct_max_chars_type, "type");
max_chars_command_test!(direct_max_chars_effects, "effects");
max_chars_command_test!(direct_max_chars_impact, "impact");
max_chars_command_test!(direct_max_chars_rename, "rename");

#[test]
fn direct_max_chars_error_paths_and_help() {
    let f = Fixture::new();
    for args in [
        vec!["refs", "missing", "--max-chars=40", "--format=json"],
        vec![
            "refs",
            "order::submit",
            "--source=missing.wi",
            "--max-chars=40",
            "--format=json",
        ],
    ] {
        let output = f.run(&args);
        assert_eq!(output.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&output.stdout).chars().count() <= 40);
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["truncated"], true);
    }
    for args in [
        vec!["refs", "order::submit", "--max-chars=no", "--format=json"],
        vec![
            "rename",
            "order::submit",
            "send",
            "--max-chars=100",
            "--format=json",
        ],
    ] {
        let output = f.run(&args);
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.is_empty());
    }
    let help = f.run(&["help"]);
    let text = String::from_utf8(help.stdout).unwrap();
    for command in ["refs", "symbol", "type", "effects", "impact", "rename"] {
        assert!(
            text.lines()
                .any(|line| line.contains(&format!("willow {command} SELECTOR"))
                    && line.contains("--max-chars N")),
            "{text}"
        );
    }
    assert!(text.contains("empty stdout"));
}

#[test]
fn effects_compact_worker_is_smaller_than_source_and_explain_keeps_details() {
    let f = Fixture::new();
    let source = include_str!("fixtures/semantic_cli_effects_pool.wi");
    fs::write(f.0.join("src/pool.wi"), source).unwrap();
    fs::write(f.0.join("src/main.wi"), "import pool; fn main() {}\n").unwrap();
    let out = f.run(&["effects", "pool::worker"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    let detailed = f.run(&["effects", "pool::worker", "--explain"]);
    assert!(detailed.status.success());
    let detailed = String::from_utf8(detailed.stdout).unwrap();
    eprintln!(
        "worker source={}B compact={}B explain={}B",
        source.len(),
        text.len(),
        detailed.len()
    );
    assert!(text.len() < source.len(), "{text}");
    assert!(!text.contains("operation="), "{text}");
    assert_eq!(
        text.lines()
            .filter(|line| line.starts_with("may-suspend:"))
            .count(),
        1
    );
    assert!(!text.contains("May park the task"), "{text}");
    assert!(!text.contains("external business effects"));
    assert!(detailed.contains("Local evidence"));
    assert!(detailed.contains("external business effects"));
    assert!(detailed.matches("May park the task").count() > 1);
    let json = f.json(&["effects", "pool::worker", "--explain"], 0);
    assert!(json["result"]["compiler_witnesses"].is_array());
    assert!(json["result"]["effect_evidence"].is_array());
}

#[test]
fn imported_constructor_effects_match_local_field_initialization() {
    use willow_compiler::semantic::effects::RuntimeEffects as E;
    let f = Fixture::new();
    fs::create_dir_all(f.0.join("src/imported_constructor_effects_support")).unwrap();
    fs::write(
        f.0.join("src/imported_constructor_effects_support/model.wi"),
        include_str!("../tests/regressions/imported_constructor_effects_support/model.wi"),
    )
    .unwrap();
    fs::write(
        f.0.join("src/main.wi"),
        include_str!("../tests/regressions/imported_constructor_effects.wi"),
    )
    .unwrap();
    let local = f.json(&["effects", "main::local", "--explain"], 0);
    assert_eq!(local["result"]["bounds"]["compiler"], 0);
    for name in [
        "memberwise",
        "explicit",
        "empty",
        "pair",
        "inherited",
        "aliased",
        "repeated",
        "relay",
        "enum_unit",
        "enum_payload",
        "enum_nested",
    ] {
        let value = f.json(&["effects", &format!("main::{name}"), "--explain"], 0);
        assert_eq!(
            value["result"]["bounds"]["compiler"], local["result"]["bounds"]["compiler"],
            "{value}"
        );
        if name.starts_with("enum_") {
            assert_eq!(
                value["result"]["bounds"]["runtime"].as_u64().unwrap()
                    & u64::from(E::MAY_BLOCK.bits() | E::MAY_SUSPEND.bits()),
                0,
                "{value}"
            );
        } else {
            assert_eq!(
                value["result"]["bounds"]["runtime"], local["result"]["bounds"]["runtime"],
                "{value}"
            );
        }
        assert!(!value.to_string().contains("missing-witness"), "{value}");
        if matches!(name, "enum_payload" | "enum_nested") {
            let allocation = value["result"]["effect_evidence"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["effect"] == E::MAY_ALLOCATE.bits())
                .unwrap();
            assert_eq!(
                allocation["witness"]["cause"]["operation"], "enum-allocation",
                "{value}"
            );
            assert_eq!(
                allocation["witness"]["cause"]["location"]["path"], "src/main.wi",
                "{value}"
            );
        }
    }
    let risky = f.json(&["effects", "main::risky", "--explain"], 0);
    assert_ne!(
        risky["result"]["bounds"]["compiler"].as_u64().unwrap() & u64::from(E::MAY_PANIC.bits()),
        0,
        "{risky}"
    );
    assert_eq!(
        risky["result"]["bounds"]["compiler"].as_u64().unwrap()
            & u64::from(E::MAY_BLOCK.bits() | E::MAY_SUSPEND.bits()),
        0,
        "{risky}"
    );
    let waiting = f.json(&["effects", "main::waiting", "--explain"], 0);
    assert_ne!(
        waiting["result"]["bounds"]["compiler"].as_u64().unwrap()
            & u64::from(E::MAY_BLOCK.bits() | E::MAY_SUSPEND.bits()),
        0,
        "{waiting}"
    );
    assert!(
        !waiting.to_string().contains("missing-witness"),
        "{waiting}"
    );
}

#[test]
fn local_selectors_symbol_line_order_and_rename_dry_run_counts() {
    // offsets are identities, not selectors.
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        include_str!("../example/semantic_cli_local_selectors.wi")
            .replace("semantic_cli_local_selectors::", "main::"),
    )
    .unwrap();
    let unique = f.json(&["symbol", "main::search::evals"], 0);
    let selected = &unique["result"]["selected"];
    assert_eq!(selected["selector"], "main::search::evals", "{unique}");
    assert!(selected.get("qualified_name").is_none(), "{unique}");
    let offset = selected["location"]["start"].as_u64().unwrap();
    // Legacy offset spellings and parameter names still resolve.
    let legacy = f.json(&["refs", &format!("main::search::evals@{offset}")], 0);
    assert_eq!(
        legacy["result"]["selected"]["selector"],
        "main::search::evals"
    );
    let parameter = f.json(&["symbol", "main::search::e"], 0);
    assert_eq!(
        parameter["result"]["selected"]["selector"],
        "main::search::e"
    );
    let shadowed = f.json(&["symbol", "main::shadow::x"], 1);
    let candidates = shadowed["result"]["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2, "{shadowed}");
    for candidate in candidates {
        let selector = candidate["selector"].as_str().unwrap();
        assert!(selector.starts_with("src/main.wi:"), "{shadowed}");
        assert!(!selector.contains('@'), "{shadowed}");
        assert_eq!(candidate["qualified_name"], "main::shadow::x", "{shadowed}");
        let chosen = f.json(&["symbol", selector], 0);
        assert_eq!(chosen["result"]["selected"]["selector"], selector);
        assert_eq!(
            chosen["result"]["selected"]["qualified_name"],
            "main::shadow::x"
        );
        let text = String::from_utf8(f.run(&["symbol", selector]).stdout).unwrap();
        assert!(
            text.contains("Symbol: main::shadow::x (binding)\n"),
            "{text}"
        );
    }
    let text = String::from_utf8(f.run(&["symbol", "main::shadow::x"]).stdout).unwrap();
    assert!(!text.contains('@'), "{text}");
    assert!(
        text.contains("  src/main.wi:") && text.contains("[main::shadow::x]"),
        "{text}"
    );
    for typo in ["main::shadow::y", "main::search::eval"] {
        let missing = f.json(&["symbol", typo], 1);
        let suggestions = missing["result"]["suggestions"].as_array().unwrap();
        assert!(!suggestions.is_empty(), "{missing}");
        for suggestion in suggestions {
            assert!(!suggestion.as_str().unwrap().contains('@'), "{missing}");
        }
    }
    // Every query prints Symbol, location, then Type.
    for args in [
        ["symbol", "main::Base::score"],
        ["type", "main::Base::score"],
        ["symbol", "main::search::evals"],
        ["type", "main::search::evals"],
        ["symbol", "main::search"],
        ["type", "main::Evaluator::score"],
    ] {
        let text = String::from_utf8(f.run(&args).stdout).unwrap();
        let lines: Vec<_> = text.lines().collect();
        let symbol = lines.iter().position(|l| l.starts_with("Symbol: "));
        let ty = lines.iter().position(|l| l.starts_with("Type: "));
        assert!(
            matches!((symbol, ty), (Some(s), Some(t)) if t == s + 2),
            "{args:?}: {text}"
        );
    }
    // Dry-run counts equal the applied edit counts, including declarations.
    for selector in [
        "main::Evaluator::score",
        "main::Base::score",
        "main::search::evals",
    ] {
        let dry = f.json(&["rename", selector, "renamed", "--dry-run"], 0);
        let diff = f.json(&["rename", selector, "renamed", "--dry-run", "--diff"], 0);
        for key in ["files", "edits", "declarations", "references"] {
            assert_eq!(dry["result"][key], diff["result"][key], "{key}: {dry}");
        }
        let text =
            String::from_utf8(f.run(&["rename", selector, "renamed", "--dry-run"]).stdout).unwrap();
        let source = fs::read_to_string(f.0.join("src/main.wi")).unwrap();
        let applied = f.json(&["rename", selector, "renamed"], 0);
        for (dry_key, applied_key) in [
            ("files", "files_changed"),
            ("edits", "edits"),
            ("declarations", "declarations_updated"),
            ("references", "references_updated"),
        ] {
            assert_eq!(
                dry["result"][dry_key], applied["result"][applied_key],
                "{dry} {applied}"
            );
        }
        let count = |key: &str| dry["result"][key].as_u64().unwrap();
        assert!(count("declarations") > 0, "{dry}");
        assert_eq!(count("edits"), count("declarations") + count("references"));
        assert!(
            text.contains(&format!(
                "/ {} edits ({} declaration",
                count("edits"),
                count("declarations")
            )),
            "{text}"
        );
        fs::write(f.0.join("src/main.wi"), source).unwrap();
    }
    let dry = f.json(
        &["rename", "main::Evaluator::score", "rate", "--dry-run"],
        0,
    );
    assert_eq!(dry["result"]["declarations"], 3, "{dry}");
    assert_eq!(dry["result"]["references"], 2, "{dry}");
}

#[test]
fn rename_conflicts_name_owner_and_impact_labels_lambdas_in_order() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        "interface Policy {\n    fn before(self) -> i64;\n    fn name(self) -> i64;\n}\nclass Fifo implements Policy {\n    pub fn before(self) -> i64 { return 1; }\n    pub fn name(self) -> i64 { return 2; }\n}\nclass Counter {\n    pub hits: i64;\n    pub misses: i64;\n    pub init(self) { self.hits = 0; self.misses = 0; }\n}\nopen class Base {\n    pub fn tag(self) -> i64 { return 1; }\n}\nclass Child extends Base {\n    pub fn label(self) -> i64 { return 2; }\n}\nfn has(xs: i64, k: i64) -> bool { return xs == k; }\nfn apply(f: fn(i64) -> bool) -> bool { return f(1); }\nfn main() {\n    let c = new Counter();\n    let p: Policy = new Fifo();\n    println(p.before());\n    println(p.name());\n    println(new Child().label());\n    println(apply(|x: i64| -> bool { return has(x, 2); }));\n    println(has(c.hits, 3));\n    println(apply(|y: i64| -> bool { return has(y, 4); }));\n}\n",
    )
    .unwrap();
    let check = f.run(&["check"]);
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    let rejected = |args: &[&str]| {
        let result = f.json(args, 1);
        let location = &result["location"];
        (
            result["message"].as_str().unwrap().to_owned(),
            format!(
                "{}:{}:{}",
                location["path"].as_str().unwrap().replace('\\', "/"),
                location["line"],
                location["column"]
            ),
        )
    };
    // (b) Plain class: no hierarchy wording; names the existing member.
    let (message, at) = rejected(&["rename", "main::Counter::hits", "misses", "--dry-run"]);
    assert!(
        message.contains("conflicts with existing member Counter::misses"),
        "{message}"
    );
    assert!(!message.contains("hierarchy"), "{message}");
    assert_eq!(at, "src/main.wi:11:9");
    // Inherited member: owner differs, so the hierarchy is named.
    let (message, at) = rejected(&["rename", "main::Child::label", "tag", "--dry-run"]);
    assert!(
        message.contains("conflicts with member Base::tag in the same hierarchy"),
        "{message}"
    );
    assert_eq!(at, "src/main.wi:15:12");
    // (c) Interface rename points at the interface's own member, every run.
    for _ in 0..4 {
        let (message, at) = rejected(&["rename", "main::Policy::before", "name", "--dry-run"]);
        assert!(
            message.contains("conflicts with existing member Policy::name"),
            "{message}"
        );
        assert_eq!(at, "src/main.wi:3:8");
        let (message, at) = rejected(&["rename", "main::Fifo::before", "name", "--dry-run"]);
        assert!(
            message.contains("conflicts with existing member Fifo::name"),
            "{message}"
        );
        assert_eq!(at, "src/main.wi:7:12");
    }
    // (d) Lambdas are labelled; entries sort by distance, then name/position.
    let output = f.run(&["impact", "main::has"]);
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    let listed: Vec<_> = text
        .lines()
        .skip_while(|line| !line.starts_with("Affected functions:"))
        .take_while(|line| !line.starts_with("total="))
        .filter(|line| !line.starts_with("    "))
        .filter_map(|line| line.strip_prefix("  "))
        .collect();
    assert_eq!(
        listed,
        [
            "main::has",
            "main::main",
            "lambda src/main.wi:28:19",
            "lambda src/main.wi:30:19",
            "main::apply (distance 2)",
        ],
        "{text}"
    );
    let impact = f.json(&["impact", "main::has"], 0);
    let nodes = impact["result"]["impact"]["nodes"].as_array().unwrap();
    assert_eq!(
        nodes.iter().filter(|n| n["kind"] == "lambda").count(),
        2,
        "{impact}"
    );
    let distances: Vec<_> = nodes.iter().map(|n| n["distance"].as_u64()).collect();
    assert!(distances.is_sorted(), "{impact}");
}

#[test]
fn variant_symbol_and_type_report_module_qualified_payloads() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/shapes.wi"),
        "module shapes;\npub class Rect { pub w: i64; }\npub class Label { pub text: String; }\n",
    )
    .unwrap();
    fs::write(
        f.0.join("src/scene.wi"),
        "module scene;\n\
         import shapes;\n\
         import shapes::Rect;\n\
         import shapes::Label as Caption;\n\
         pub enum Node {\n\
         \x20   Box(Rect),\n\
         \x20   Titled(Rect, Caption),\n\
         \x20   Note(shapes::Label),\n\
         \x20   Maybe(Option<Rect>),\n\
         \x20   Pair((i64, f64)),\n\
         \x20   Empty,\n\
         }\n\
         pub enum Wrap<T> {\n\
         \x20   Some(T),\n\
         \x20   Nothing,\n\
         }\n\
         pub fn caption(c: Caption) -> Caption { return c; }\n",
    )
    .unwrap();
    fs::write(
        f.0.join("src/main.wi"),
        "import scene;\n\
         enum Condition {\n\
         \x20   Fever(f64),\n\
         \x20   Many(i64, String, bool),\n\
         \x20   Healthy,\n\
         }\n\
         fn main() {\n\
         \x20   let c = Condition::Fever(1.5);\n\
         \x20   let n = scene::Node::Empty;\n\
         \x20   match c {\n\
         \x20       Condition::Fever(t) => println(t),\n\
         \x20       _ => println(0),\n\
         \x20   }\n\
         }\n",
    )
    .unwrap();
    let cases: [(&str, &str, &[&str]); 12] = [
        ("main::Condition::Fever", "main::Condition", &["f64"]),
        (
            "main::Condition::Many",
            "main::Condition",
            &["i64", "String", "bool"],
        ),
        ("main::Condition::Healthy", "main::Condition", &[]),
        // Item import, aliased item import and module-qualified spellings
        // present the declaration's canonical name.
        ("scene::Node::Box", "scene::Node", &["shapes::Rect"]),
        (
            "scene::Node::Titled",
            "scene::Node",
            &["shapes::Rect", "shapes::Label"],
        ),
        ("scene::Node::Note", "scene::Node", &["shapes::Label"]),
        (
            "scene::Node::Maybe",
            "scene::Node",
            &["Option<shapes::Rect>"],
        ),
        ("scene::Node::Pair", "scene::Node", &["(i64, f64)"]),
        ("scene::Node::Empty", "scene::Node", &[]),
        ("scene::Wrap::Some", "scene::Wrap", &["T"]),
        ("scene::Wrap::Nothing", "scene::Wrap", &[]),
        // A position selector on the declaration reports the same payload.
        ("src/main.wi:3:5", "main::Condition", &["f64"]),
    ];
    for (selector, ty, payload) in cases {
        for command in ["symbol", "type"] {
            let value = f.json(&[command, selector], 0);
            let result = &value["result"];
            let typed = if command == "symbol" {
                &result["symbol"]
            } else {
                result
            };
            assert_eq!(typed["type_display"], ty, "{command} {selector}: {value}");
            if payload.is_empty() {
                assert!(typed.get("payload").is_none(), "{value}");
                assert!(typed.get("payload_display").is_none(), "{value}");
            } else {
                assert_eq!(typed["payload_display"], serde_json::json!(payload));
                assert_eq!(
                    typed["payload"].as_array().map(Vec::len),
                    Some(payload.len()),
                    "{value}"
                );
            }
            let output = f.run(&[command, selector]);
            assert!(output.status.success(), "{output:?}");
            let text = String::from_utf8(output.stdout).unwrap();
            assert!(text.contains(&format!("Type: {ty}\n")), "{text}");
            if payload.is_empty() {
                assert!(!text.contains("Payload:"), "{text}");
            } else {
                let line = format!("Payload: ({})\n", payload.join(", "));
                assert!(text.contains(&line), "{text}");
            }
        }
    }
    // A constructor variant token reports the enum type with its payload,
    // like a pattern variant token.
    let value = f.json(&["type", "src/main.wi:8:24"], 0);
    assert_eq!(
        value["result"]["type_display"], "main::Condition",
        "{value}"
    );
    assert_eq!(
        value["result"]["payload_display"],
        serde_json::json!(["f64"]),
        "{value}"
    );
    // The aliased import also presents canonically in ordinary signatures.
    let caption = f.json(&["symbol", "scene::caption"], 0);
    assert_eq!(
        caption["result"]["type_display"],
        "fn(shapes::Label) -> shapes::Label"
    );
}

#[test]
fn module_qualified_calls_and_unit_variants_resolve_in_effects_impact_and_refs() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/v.wi"),
        "module v;\npub enum V { Nil, Num(i64) }\npub fn wrap(x: V) -> V { return x; }\n",
    )
    .unwrap();
    // `import v::V` alone: `v::wrap` resolves through the module path.
    for import in ["import v::V;", "import v;\nimport v::V;"] {
        fs::write(
            f.0.join("src/main.wi"),
            format!(
                "module main;\n{import}\nfn both() -> V {{\n    let t = V::Nil;\n    return v::wrap(t);\n}}\nfn main() {{ both(); }}\n"
            ),
        )
        .unwrap();
        let effects = f.json(&["effects", "main::both"], 0);
        assert_eq!(effects["result"]["bounds"]["runtime"], 1, "{effects}");
        let effects = String::from_utf8(f.run(&["effects", "main::both"]).stdout).unwrap();
        assert!(effects.starts_with("effects main::both: ok"), "{effects}");
        assert!(!effects.contains("Unresolved call"), "{effects}");
        let impact = f.json(&["impact", "v::wrap"], 0);
        let nodes = impact["result"]["impact"]["nodes"].as_array().unwrap();
        let relations: Vec<_> = nodes
            .iter()
            .map(|n| {
                (
                    n["selector"].as_str().unwrap(),
                    n["relation"].as_str().unwrap(),
                    n["effects"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|e| e["state"] == "unknown"),
                )
            })
            .collect();
        assert!(
            relations.contains(&("main::both", "direct-caller", false)),
            "{relations:?}"
        );
        let refs = f.json(&["refs", "v::wrap"], 0);
        let roles: Vec<_> = refs["result"]["references"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["call"], "{refs}");
    }
    // An unknown caller lists only the call that lacks a summary, not the
    // variant constructor whose effect is known without a body.
    fs::write(
        f.0.join("src/main.wi"),
        "module main;\nimport v::V;\npub interface Sh { fn go(self) -> V; }\npub fn both(s: Sh) -> V {\n    let t = V::Nil;\n    s.go();\n    return v::wrap(t);\n}\nfn main() { }\n",
    )
    .unwrap();
    let effects = String::from_utf8(f.run(&["effects", "main::both", "--verbose"]).stdout).unwrap();
    assert!(effects.contains("Unresolved call `go`"), "{effects}");
    assert!(!effects.contains("V::Nil"), "{effects}");
    assert!(!effects.contains("v::wrap"), "{effects}");
}

#[test]
fn pattern_variant_tokens_report_enum_type_and_pattern_role() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/v.wi"),
        "module v;\npub enum V { Nil, Num(i64) }\n",
    )
    .unwrap();
    fs::write(
        f.0.join("src/main.wi"),
        "module main;\nimport v::V;\nclass Box<T> {\n    pub v: T;\n    pub init(self, v: T) { self.v = v; }\n}\nfn f(x: V) -> i64 {\n    match x {\n        V::Num(n) => { return n; }\n        V::Nil => { return 0; }\n    }\n    return 1;\n}\nfn main() { let k = V::Num(3); let b = new Box<i64>(1); println(f(k) + b.v); }\n",
    )
    .unwrap();
    let human = |args: &[&str]| {
        let output = f.run(args);
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    // Pattern enum and variant tokens, construction tokens: the enum type,
    // with the payload on a payload variant; never the enclosing `match`.
    for (position, payload) in [
        ("src/main.wi:9:9", None),
        ("src/main.wi:9:12", Some("Payload: (i64)")),
        ("src/main.wi:10:12", None),
        ("src/main.wi:14:24", Some("Payload: (i64)")),
    ] {
        let text = human(&["type", position]);
        assert!(text.contains("Type: v::V\n"), "{position}: {text}");
        assert_eq!(
            payload.is_some_and(|p| text.contains(p)),
            payload.is_some(),
            "{position}: {text}"
        );
    }
    // A pattern binding keeps its own type.
    assert!(human(&["type", "src/main.wi:9:16"]).contains("Type: i64\n"));
    // A generic class token keeps the instantiation of its `new` expression.
    let text = human(&["type", "src/main.wi:14:44"]);
    assert!(text.contains("Type: main::Box<i64>\n"), "{text}");
    // Human --explain stays line-oriented: the answering expression, no JSON.
    let text = human(&["type", "src/main.wi:14:44", "--explain"]);
    assert!(text.contains("Typed at: src/main.wi:14:"), "{text}");
    assert!(!text.contains('{'), "{text}");
    // Construction and pattern references are distinguished.
    let refs = f.json(&["refs", "v::V::Num"], 0);
    let roles: Vec<_> = refs["result"]["references"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["location"]["line"].as_u64().unwrap(),
                r["role"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(roles, [(9, "pattern"), (14, "variant")], "{refs}");
    let text = human(&["refs", "v::V::Nil"]);
    assert!(text.contains("src/main.wi:10:12 pattern"), "{text}");
}

#[test]
fn generic_class_annotations_reference_the_template() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/v.wi"),
        "module v;\npub class Bag<T> {\n    pub v: T;\n    pub init(self, v: T) { self.v = v; }\n}\n",
    )
    .unwrap();
    fs::write(
        f.0.join("src/main.wi"),
        "module main;\nimport v::Bag;\nimport v as w;\nclass Box<T> {\n    pub v: T;\n    pub init(self, v: T) { self.v = v; }\n    pub fn same(self) -> Box<T> { return self; }\n}\nfn g(b: Box<i64>) -> Box<i64> { return b; }\nfn h(b: Bag<i64>, c: w::Bag<i64>) -> i64 { return b.v + c.v; }\nfn main() { let b = new Box<i64>(3); let c = new Bag<i64>(4); println(g(b).same().v + h(c, c)); }\n",
    )
    .unwrap();
    let locations = |selector: &str| -> Vec<String> {
        let refs = f.json(&["refs", selector], 0);
        refs["result"]["references"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["role"] == "type")
            .map(|r| format!("{}:{}", r["location"]["line"], r["location"]["column"]))
            .collect()
    };
    // Template body, parameter, return and `new` annotations of a local
    // generic class all name its declaration.
    assert_eq!(
        locations("main::Box"),
        ["7:26", "9:9", "9:22", "11:25"],
        "local generic class"
    );
    // An imported template, spelled through a direct import or a module alias.
    assert_eq!(
        locations("v::Bag"),
        ["10:9", "10:25", "11:50"],
        "imported generic class"
    );
    let output = f.run(&["symbol", "src/main.wi:10:25"]);
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("Symbol: v::Bag (class)"), "{text}");
}

#[test]
fn every_effect_evidence_line_has_a_status() {
    let f = Fixture::new();
    // The callee's allocation is the cited evidence, so the local send's
    // allocation witness is listed on its own line.
    fs::write(
        f.0.join("src/main.wi"),
        "module main;\nclass Box { pub n: i64; }\nfn make(k: i64) -> Box { return new Box(10 / k); }\nfn worker(out: &mut Channel<Box>, k: i64) {\n    out.send(make(k));\n}\nfn main() { }\n",
    )
    .unwrap();
    let output = f.run(&["effects", "main::worker", "--verbose"]);
    let text = String::from_utf8(output.stdout).unwrap();
    let evidence: Vec<_> = text
        .lines()
        .filter(|line| line.starts_with("  may-"))
        .collect();
    assert!(
        evidence
            .iter()
            .any(|line| line.contains("operation=builtin-method-call")),
        "{text}"
    );
    for line in evidence {
        assert!(line.contains(": status="), "{text}");
    }
    let value = f.json(&["effects", "main::worker", "--explain"], 0);
    for fact in value["result"]["compiler_witnesses"].as_array().unwrap() {
        assert!(fact["status"].is_string(), "{value}");
    }
}

#[test]
fn sentinel_diagnostics_original_reproductions() {
    for (source, primary) in [
        (
            "class Gen<T> { v: T; pub static fn make(x: T) -> Gen { return new Gen(x); } } fn main() {}",
            "E1001",
        ),
        (
            "fn f(s: String) -> String { let i = s.len(); return match i { Some(k) => if k > 0 { s } else { s }, None => s }; } fn main() {}",
            "E0201",
        ),
    ] {
        let f = Fixture::new();
        fs::write(f.0.join("src/main.wi"), source).unwrap();
        for format in ["human", "ndjson", "json"] {
            let output = if format == "json" {
                f.run(&["symbol", "main", "--format", format])
            } else {
                f.run(&["check", ".", "--format", format])
            };
            assert!(!output.status.success());
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(text.contains(primary), "{text}");
            for forbidden in [
                "diagnostic-error",
                "\0",
                "\\u0000",
                "E0350",
                "condition must be `bool`",
            ] {
                assert!(!text.contains(forbidden), "{format}: {text:?}");
            }
        }
    }
}

// Every diagnostic payload is scanned, including labels, notes and JSON strings.
#[test]
fn sentinel_diagnostics_recovery_perspectives() {
    let uses = [
        "let n: i64 = if bad { 1 } else { 2 };",
        "let n = if bad { 1 } else { 2 };",
        "let n: i64 = bad ? 1 : 2;",
        "let n = bad ? 1 : 2;",
        "take(if bad { 1 } else { 2 });",
        "return if bad { 1 } else { 2 };",
        "let n: i64 = if bad { if bad { 1 } else { 2 } } else { 3 };",
        "let alias = bad; let n: i64 = if alias { 1 } else { 2 };",
        "if bad {}",
        "while bad {}",
        "println(bad);",
        "let n = bad.field;",
        "let n = bad.nope();",
        "let n = bad + 1;",
        "let n = -bad;",
        "let n = bad[0];",
        "take(bad);",
        "let n: i64 = bad;",
        "let n = if true { bad } else { 1 };",
        "let n: i64 = if true { 1 } else { bad };",
    ];
    let f = Fixture::new();
    for use_site in uses {
        fs::write(f.0.join("src/main.wi"), format!(
            "fn take(n: i64) {{}} fn probe() -> i64 {{ let bad = absent; {use_site} return 0; }} fn main() {{}}"
        )).unwrap();
        for format in ["human", "ndjson", "json"] {
            let output = if format == "json" {
                f.run(&["symbol", "main", "--format", format])
            } else {
                f.run(&["check", ".", "--format", format])
            };
            assert!(!output.status.success(), "{use_site}");
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(text.contains("absent"), "{use_site}: {text}");
            if format == "human" {
                assert_eq!(text.matches("error[E").count(), 1, "{use_site}: {text}");
            }
            for forbidden in ["diagnostic-error", "\0", "\\u0000", "E0201"] {
                assert!(!text.contains(forbidden), "{use_site}: {text:?}");
            }
        }
    }
}

#[test]
fn sentinel_diagnostics_preserve_independent_errors_and_if_wording() {
    for (source, expected) in [
        (
            "fn main() { let arr = [1]; let x = if arr { 1 } else { 2 }; }",
            "if-expression condition",
        ),
        (
            "fn main() { let arr = (1, true); let x: i64 = if arr { 1 } else { 2 }; }",
            "if-expression condition",
        ),
        (
            "fn main() { let arr = |n: i64| n; let x: i64 = if arr { 1 } else { 2 }; }",
            "if-expression condition",
        ),
        (
            "fn main() { let bad = absent; let arr = [bad]; let x: i64 = if arr { missing } else { 2 }; }",
            "missing",
        ),
        (
            "class Gen<T> { v: T; } fn main() { let x = new Gen(absent); }",
            "absent",
        ),
        ("fn main() { let x = new Missing(); }", "E0350"),
        (
            "fn main() { let x = if 1 { 2 } else { 3 }; }",
            "if-expression condition",
        ),
        (
            "fn main() { let x: i64 = if 1 { 2 } else { 3 }; }",
            "if-expression condition",
        ),
    ] {
        let f = Fixture::new();
        fs::write(f.0.join("src/main.wi"), source).unwrap();
        for format in ["human", "ndjson", "json"] {
            let output = if format == "json" {
                f.run(&["symbol", "main", "--format", format])
            } else {
                f.run(&["check", ".", "--format", format])
            };
            assert!(!output.status.success());
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(text.contains(expected), "{text}");
            assert!(
                !text.contains("diagnostic-error")
                    && !text.contains('\0')
                    && !text.contains("\\u0000"),
                "{text:?}"
            );
        }
    }
}

#[test]
fn sentinel_diagnostics_compound_conditions() {
    let f = Fixture::new();
    for compound in ["[bad]", "[[bad]]", "(1, bad)", "|n: i64| bad"] {
        for use_site in [
            "let x: i64 = if arr { 1 } else { 2 };",
            "let x = if arr { 1 } else { 2 };",
            "let x: i64 = arr ? 1 : 2;",
            "let x = arr ? 1 : 2;",
            "if arr {}",
            "while arr {}",
        ] {
            fs::write(
                f.0.join("src/main.wi"),
                format!("fn main() {{ let bad = absent; let arr = {compound}; {use_site} }}"),
            )
            .unwrap();
            for format in ["human", "ndjson", "json"] {
                let output = if format == "json" {
                    f.run(&["symbol", "main", "--format", format])
                } else {
                    f.run(&["check", ".", "--format", format])
                };
                assert!(!output.status.success());
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(text.contains("absent"), "{compound}: {use_site}: {text}");
                for forbidden in ["diagnostic-error", "\0", "\\u0000", "E0201"] {
                    assert!(
                        !text.contains(forbidden),
                        "{compound}: {use_site}: {text:?}"
                    );
                }
                if format == "human" {
                    assert_eq!(
                        text.matches("error[E").count(),
                        1,
                        "{compound}: {use_site}: {text}"
                    );
                }
            }
        }
    }
}
#[test]
fn sentinel_diagnostics_compound_uses() {
    let f = Fixture::new();
    for compound in ["[bad]", "[[bad]]", "(1, bad)", "|n: i64| bad"] {
        for use_site in [
            "println(arr);",
            "print(arr);",
            "let x = [1][arr];",
            "let x = arr[0];",
            "let x = arr.nope();",
            "let x = arr.to_string();",
            "let x = arr.field;",
            "let x = arr + 1;",
            "let x = -arr;",
            "let x = !arr;",
            "let x: i64 = arr;",
            "let x = [arr, 1];",
            "let x: i64 = if true { arr } else { 1 };",
            "for x in arr { println(x); }",
            "let x = match arr { _ => 1 };",
            "take(arr);",
            "let x = format(\"{}\", arr);",
            "let x = format(\"{:.6f}\", arr);",
            "let x = match 1 { n if arr => n, _ => 0 };",
            "let x = arr == arr;",
            "let x = arr && true;",
            "let alias = arr; println(alias);",
            "let x = arr.join();",
            "let x = arr(1);",
        ] {
            fs::write(
                f.0.join("src/main.wi"),
                format!("fn take(n: i64) {{}} fn main() {{ let bad = absent; let arr = {compound}; {use_site} }}"),
            )
            .unwrap();
            for format in ["human", "ndjson", "json"] {
                let output = if format == "json" {
                    f.run(&["symbol", "main", "--format", format])
                } else {
                    f.run(&["check", ".", "--format", format])
                };
                assert!(!output.status.success());
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(text.contains("absent"), "{compound}: {use_site}: {text}");
                for forbidden in [
                    "diagnostic-error",
                    "\0",
                    "\\u0000",
                    "E0201",
                    "E0201",
                    "E1402",
                ] {
                    assert!(
                        !text.contains(forbidden),
                        "{compound}: {use_site}: {text:?}"
                    );
                }
                if format == "human" {
                    assert_eq!(
                        text.matches("error[E").count(),
                        1,
                        "{compound}: {use_site}: {text}"
                    );
                }
            }
        }
    }
}

#[test]
fn sentinel_diagnostics_compound_independent_errors() {
    let f = Fixture::new();
    for use_site in [
        "let x = arr[true];",
        "let x = arr.nope(missing);",
        "let x = arr(missing);",
        "let x = arr + missing;",
        "let x = match arr { _ => missing };",
        "for x in arr { println(missing); }",
        "let x: (i64, i64) = (arr, true);",
    ] {
        fs::write(
            f.0.join("src/main.wi"),
            format!("fn main() {{ let bad = absent; let arr = [bad]; {use_site} }}"),
        )
        .unwrap();
        for format in ["human", "ndjson", "json"] {
            let output = if format == "json" {
                f.run(&["symbol", "main", "--format", format])
            } else {
                f.run(&["check", ".", "--format", format])
            };
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(!output.status.success());
            assert!(text.contains("absent"), "{text}");
            assert!(
                text.contains(if use_site.contains("(arr, true)") {
                    "bool"
                } else if use_site.contains("true") {
                    "array index must"
                } else {
                    "cannot find variable `missing`"
                }),
                "{text}"
            );
            for forbidden in ["diagnostic-error", "\0", "\\u0000"] {
                assert!(!text.contains(forbidden), "{text:?}");
            }
            if format == "human" {
                assert_eq!(text.matches("error[E").count(), 2, "{text}");
            }
        }
    }
}

#[test]
fn sentinel_diagnostics_index_assignments() {
    let f = Fixture::new();
    for recovery in ["bad", "[bad]", "[[bad]]", "(1, bad)", "|n: i64| bad"] {
        for (assignment, count, independent) in [
            ("xs[poison] = 2;", 1, ""),
            ("poison[0] = 2;", 1, ""),
            ("xs[poison] = true;", 2, "cannot assign"),
            ("poison[true] = 2;", 2, "array index must"),
            ("poison[0] = missing;", 2, "missing"),
            ("poison[true] = missing;", 3, "missing"),
            ("xs[poison] = missing;", 2, "missing"),
            ("poison[poison] = 2;", 1, ""),
        ] {
            fs::write(f.0.join("src/main.wi"), format!(
                "fn main() {{ let bad = absent; let poison = {recovery}; let xs = [1]; {assignment} }}"
            )).unwrap();
            for format in ["human", "ndjson", "json"] {
                let output = if format == "json" {
                    f.run(&["symbol", "main", "--format", format])
                } else {
                    f.run(&["check", ".", "--format", format])
                };
                assert!(!output.status.success());
                let stdout = String::from_utf8(output.stdout).unwrap();
                let text = format!("{stdout}{}", String::from_utf8_lossy(&output.stderr));
                for forbidden in ["diagnostic-error", "\0", "\\u0000"] {
                    assert!(!text.contains(forbidden), "{text:?}");
                }
                assert!(
                    text.contains("absent") && text.contains(independent),
                    "{text}"
                );
                let actual = match format {
                    "human" => text.matches("error[E").count(),
                    "json" => {
                        let value: Value = serde_json::from_str(&stdout).unwrap();
                        assert_eq!(
                            value["message"],
                            format!("aborting due to {count} error(s)")
                        );
                        sentinel_error_count(&value)
                            + String::from_utf8_lossy(&output.stderr)
                                .matches("error[E")
                                .count()
                    }
                    _ => stdout
                        .lines()
                        .map(|line| {
                            sentinel_error_count(&serde_json::from_str::<Value>(line).unwrap())
                        })
                        .sum(),
                };
                assert_eq!(actual, count, "{recovery}: {assignment}: {format}: {text}");
            }
        }
    }
}

fn sentinel_error_count(value: &Value) -> usize {
    match value {
        Value::Object(fields) => {
            usize::from(
                fields
                    .get("code")
                    .and_then(Value::as_str)
                    .is_some_and(|code| {
                        code.starts_with('E') && code[1..].bytes().all(|b| b.is_ascii_digit())
                    }),
            ) + fields.values().map(sentinel_error_count).sum::<usize>()
        }
        Value::Array(values) => values.iter().map(sentinel_error_count).sum(),
        _ => 0,
    }
}

#[test]
fn sentinel_diagnostics_range_and_try() {
    let f = Fixture::new();
    for recovery in ["bad", "[bad]", "[[bad]]", "(1, bad)", "|n: i64| bad"] {
        for (expression, count, independent) in [
            ("poison..3", 1, ""),
            ("0..poison", 1, ""),
            ("poison..poison", 1, ""),
            ("poison..true", 2, "range bounds must"),
            ("true..poison", 2, "range bounds must"),
            ("poison..missing", 2, "missing"),
            ("poison?", 1, ""),
            ("(poison?)?", 1, ""),
        ] {
            let source = format!(
                "fn main() {{ let bad = absent; let poison = {recovery}; let x = {expression}; }}"
            );
            sentinel_assert_diagnostics(&f, &source, count, independent);
        }
    }
    for (source, count, independent) in [
        (
            "fn main() { let bad = absent; let x = Option::Some(bad)?; }",
            2,
            "E0201",
        ),
        (
            "fn main() { let bad = absent; let x = Ok(bad)?; }",
            2,
            "E0201",
        ),
        (
            "fn main() { let bad = absent; let x = Err(bad)?; }",
            2,
            "E0201",
        ),
        (
            "fn f() -> Option<i64> { let bad = absent; let x = Option::Some(bad)?; return Option::Some(1); } fn main() {}",
            1,
            "",
        ),
        (
            "fn f() -> Result<i64, String> { let bad = absent; let x = Err(bad)?; return Ok(1); } fn main() {}",
            1,
            "",
        ),
        (
            // The unannotated shorthand lacks context independently of `bad`.
            "fn f() -> Result<i64, String> { let bad = absent; let x = Ok(bad); let y = x?; return Ok(1); } fn main() {}",
            2,
            "E1001",
        ),
        (
            "fn f() -> Result<i64, String> { let bad = absent; let x: Result<i64, i64> = Ok(bad); let y = x?; return Ok(1); } fn main() {}",
            2,
            "E0201",
        ),
        ("fn main() { let x = 1?; }", 1, "E0201"),
        ("fn main() { let x = true..3; }", 1, "range bounds must"),
    ] {
        sentinel_assert_diagnostics(&f, source, count, independent);
    }
}

fn sentinel_assert_diagnostics(f: &Fixture, source: &str, count: usize, independent: &str) {
    fs::write(f.0.join("src/main.wi"), source).unwrap();
    for format in ["human", "ndjson", "json"] {
        let output = if format == "json" {
            f.run(&["symbol", "main", "--format", format])
        } else {
            f.run(&["check", ".", "--format", format])
        };
        assert!(!output.status.success());
        let stdout = String::from_utf8(output.stdout).unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        let text = format!("{stdout}{stderr}");
        for forbidden in ["diagnostic-error", "\0", "\\u0000"] {
            assert!(!text.contains(forbidden), "{text:?}");
        }
        assert!(text.contains(independent), "{text}");
        let actual = match format {
            "human" => stderr.matches("error[E").count(),
            "json" => {
                let value: Value = serde_json::from_str(&stdout).unwrap();
                assert_eq!(
                    value["message"],
                    format!("aborting due to {count} error(s)"),
                    "{source}: {text}"
                );
                sentinel_error_count(&value) + stderr.matches("error[E").count()
            }
            _ => stdout
                .lines()
                .map(|line| sentinel_error_count(&serde_json::from_str::<Value>(line).unwrap()))
                .sum(),
        };
        assert_eq!(actual, count, "{source}: {format}: {text}");
    }
}

#[test]
fn sentinel_diagnostics_generic_static_calls() {
    let f = Fixture::new();
    for (receiver, code) in [("Gen", "E1001"), ("Gen<i64, i64>", "E0201")] {
        for method in ["make", "missing", "init"] {
            for (args, count) in [("", 1), ("absent", 2), ("absent, other", 3)] {
                let source = format!(
                    "class Gen<T> {{ pub static fn make() -> i64 {{ return 1; }} }} fn main() {{ {receiver}::{method}({args}); }}"
                );
                sentinel_assert_diagnostics(&f, &source, count, code);
            }
        }
    }
    sentinel_assert_diagnostics(
        &f,
        "class Gen<T> { pub static fn make() -> i64 { return 1; } } fn main() { Gen<i64>::missing(); }",
        1,
        "E0350",
    );
    sentinel_assert_diagnostics(&f, "fn main() { Missing::make(); }", 1, "E0350");
    sentinel_assert_diagnostics(
        &f,
        "class Gen<T> { pub static fn make() -> i64 { return 1; } } fn main() { let x = Gen::make(); println(x); }",
        1,
        "E1001",
    );
}

#[test]
fn sentinel_diagnostics_concurrency_arguments() {
    let f = Fixture::new();
    for recovery in ["bad", "[bad]", "[[bad]]", "(1, bad)"] {
        for statement in [
            "o.expect(poison);",
            "r.expect(poison);",
            "o.map(poison);",
            "o.and_then(poison);",
            "o.or_else(poison);",
            "r.map(poison);",
            "r.map_err(poison);",
            "r.and_then(poison);",
            "r.or_else(poison);",
            "select { sleep(poison) => {} }",
            "select { ch.send(poison) => {} }",
            "select { let x = poison.join() => { println(x); } }",
            "select { let x = poison.recv() => { println(x); } }",
            "select { poison.send(1) => {} }",
            "atomic.store(poison);",
            "cell.set(poison);",
            "token.attach(poison);",
        ] {
            let source = format!(
                "fn main() {{ let bad = absent; let poison = {recovery}; let o = Option::Some(1); let r: Result<i64, String> = Ok(1); let ch = Channel<i64>::new(); let atomic = AtomicI64::new(0); let cell = BlockingCell<i64>::new(0); let token = CancellationToken::new(); {statement} }}"
            );
            sentinel_assert_diagnostics(&f, &source, 1, "absent");
        }
    }
}

#[test]
fn sentinel_diagnostics_concurrency_independent_errors() {
    let f = Fixture::new();
    for (source, count, message) in [
        (
            "fn main() { let bad = absent; let o = Option::Some(1); o.expect(bad, missing); }",
            3,
            "wrong number of arguments",
        ),
        (
            "fn main() { let bad = absent; let r: Result<i64, String> = Ok(1); r.map(bad, missing); }",
            3,
            "wrong number of arguments",
        ),
        (
            "fn main() { let bad = absent; let o = Option::Some(1); o.expect(bad); }",
            1,
            "absent",
        ),
        (
            "fn main() { let bad = absent; select { sleep(bad) => { println(missing); } } }",
            2,
            "missing",
        ),
        (
            "fn main() { let bad = absent; select { let x = bad.join() => { println(x); } } }",
            1,
            "absent",
        ),
        (
            "fn main() { let bad = absent; select { let x = bad.join() => { println(missing); } } }",
            2,
            "missing",
        ),
        (
            "fn main() { let bad = absent; let ch = Channel<i64>::new(); select { ch.send([bad]) => { println(missing); } } }",
            2,
            "missing",
        ),
        (
            "fn main() { let bad = absent; select { bad.send(missing) => {} } }",
            2,
            "missing",
        ),
        (
            "fn main() { let bad = absent; select { let x = bad.recv_opt() => { println(x); } } }",
            1,
            "absent",
        ),
        (
            "fn main() { let bad = absent; let a = AtomicI64::new(0); a.compare_exchange(bad, true); }",
            2,
            "expects `i64`",
        ),
        (
            "fn main() { let bad = absent; let ch = Channel<(i64, i64)>::new(); select { ch.send((bad, true)) => {} } }",
            2,
            "tuple element expects `i64`, found `bool`",
        ),
        (
            "fn main() { let o = Option::Some(1); o.expect(1); }",
            1,
            "expect message",
        ),
        (
            "fn main() { let r: Result<i64, String> = Ok(1); r.expect(true); }",
            1,
            "expect message",
        ),
        (
            "fn main() { let o = Option::Some(1); o.map(1); }",
            1,
            "expects a function",
        ),
        (
            "fn main() { let bad = absent; let o = Option::Some(1); o.map(|x: i64, y: i64| bad); }",
            2,
            "expects a function",
        ),
        (
            "fn main() { select { sleep(true) => {} } }",
            1,
            "timeout must",
        ),
        (
            "fn main() { select { let x = 1.join() => {} } }",
            1,
            "Task<T>",
        ),
    ] {
        sentinel_assert_diagnostics(&f, source, count, message);
    }
}

#[test]
fn sentinel_diagnostics_lock_targets() {
    let f = Fixture::new();
    for recovery in ["bad", "[bad]", "[[bad]]", "(1, bad)"] {
        for mode in ["lock", "lock read", "lock write"] {
            for (context, body, count, message) in [
                ("yield();", "let x = value + 1;", 1, "absent"),
                ("yield();", "let x = missing;", 2, "missing"),
                ("", "let x = value + 1;", 1, "absent"),
            ] {
                let source = format!(
                    "fn main() {{ {context} let bad = absent; let poison = {recovery}; {mode} poison as value {{ {body} }} }}"
                );
                sentinel_assert_diagnostics(&f, &source, count, message);
            }
        }
    }
    for mode in ["lock", "lock read", "lock write"] {
        let source = format!("fn main() {{ let target = 1; {mode} target as value {{}} }}");
        sentinel_assert_diagnostics(&f, &source, 1, "E0201");
    }
    sentinel_assert_diagnostics(
        &f,
        "fn main() { lock absent as value { let x = value + 1; } }",
        1,
        "absent",
    );
}

#[test]
fn array_literal_effect_queries_match_allocation_only_abi() {
    use willow_compiler::semantic::effects::RuntimeEffects;
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        r#"
import std::collections::Array;
fn empty() -> Array<i64> { return []; }
fn scalar() -> Array<i64> { return [1, 2, 3]; }
fn constructor() -> Array<i64> { return Array::new(); }
fn child() -> i64 { panic("element"); return 0; }
fn risky() -> Array<i64> { return [child()]; }
fn main() {}
"#,
    )
    .unwrap();
    for name in ["empty", "scalar", "constructor", "risky"] {
        let result = f.json(&["effects", &format!("main::{name}")], 0);
        let bits = result["result"]["bounds"]["runtime"].as_u64().unwrap();
        assert_ne!(
            bits & u64::from(RuntimeEffects::MAY_ALLOCATE.bits()),
            0,
            "{result}"
        );
        assert_eq!(
            bits & u64::from(RuntimeEffects::MAY_PANIC.bits()) != 0,
            name == "risky",
            "{result}"
        );
    }
}

#[test]
fn task_effect_evidence_keeps_local_sites_and_labels_task_boundaries() {
    use willow_compiler::semantic::effects::RuntimeEffects as E;
    let f = Fixture::new();
    let source = include_str!("../tests/regressions/task_effect_evidence.wi");
    fs::write(f.0.join("src/main.wi"), source).unwrap();
    for source_mode in [false, true] {
        for name in ["parent", "child", "waits"] {
            let mut args = vec!["effects"];
            if source_mode {
                args.extend(["--source", "src/main.wi"]);
            }
            args.extend([name, "--explain"]);
            let value = f.json(&args, 0);
            let result = &value["result"];
            let expected_path = if source_mode {
                "main.wi"
            } else {
                "src/main.wi"
            };
            let start = source.find(&format!("fn {name}")).unwrap();
            let end = source[start..].find("\n}").unwrap() + start + 2;
            for fact in result["compiler_witnesses"].as_array().unwrap() {
                let loc = &fact["witness"]["cause"]["location"];
                assert_eq!(loc["path"], expected_path, "{value}");
                assert!(loc["start"].as_u64().unwrap() >= start as u64, "{value}");
                assert!(loc["end"].as_u64().unwrap() <= end as u64, "{value}");
                assert!(
                    fact["witness"]["owner"]
                        .as_str()
                        .is_none_or(|owner| owner == result["selected"]["id"].as_str().unwrap()),
                    "{value}"
                );
            }
            for key in ["effect_evidence", "compiler_witnesses"] {
                let mut seen = std::collections::HashSet::new();
                for fact in result[key].as_array().unwrap() {
                    assert!(
                        seen.insert((
                            fact["effect"].to_string(),
                            fact["witness"]["cause"]["location"].to_string()
                        )),
                        "duplicate: {value}"
                    );
                }
            }
            let evidence = result["effect_evidence"].as_array().unwrap();
            if name == "parent" {
                let send = evidence
                    .iter()
                    .find(|fact| fact["witness"]["cause"]["operation"] == "channel-send")
                    .unwrap();
                assert_eq!(send["task_relationship"]["kind"], "spawn", "{value}");
                assert_eq!(send["task_relationship"]["location"]["line"], 13, "{value}");
                assert_eq!(send["witness"]["cause"]["location"]["line"], 3, "{value}");
                let wait = evidence
                    .iter()
                    .find(|fact| {
                        fact["effect"] == E::MAY_SUSPEND.bits()
                            && fact["witness"]["cause"]["operation"] == "await"
                    })
                    .unwrap();
                assert_eq!(wait["task_relationship"]["kind"], "await", "{value}");
                assert_eq!(wait["task_relationship"]["location"]["line"], 14, "{value}");
                for explain in [false, true] {
                    let mut human = args.clone();
                    if !explain {
                        human.pop();
                        human.push("--verbose");
                    }
                    let out = f.run(&human);
                    assert!(out.status.success());
                    let text = String::from_utf8(out.stdout).unwrap();
                    assert!(
                        text.contains("task=spawn") && text.contains("task=await"),
                        "{text}"
                    );
                    assert!(
                        text.contains(&format!("task-site={expected_path}:13:")),
                        "{text}"
                    );
                }
            } else if name == "child" {
                assert_eq!(
                    evidence
                        .iter()
                        .filter(|fact| fact["effect"] == E::MAY_SUSPEND.bits())
                        .count(),
                    1,
                    "{value}"
                );
                assert!(
                    evidence
                        .iter()
                        .all(|fact| fact["task_relationship"].is_null()),
                    "{value}"
                );
            }
        }
    }
}

#[test]
fn task_effect_evidence_imports_generics_methods_and_sync_relays() {
    let f = Fixture::new();
    fs::write(f.0.join("src/order.wi"), "module order;\nclass Shared { pub static channel:Channel<i64>=Channel<i64>::new(); } pub fn send(ch: i64) { Shared::channel.send(1); Shared::channel.send(2); }\npub fn worker<T>(ch: i64, tag: T) -> Task<()> { return spawn send(ch); }\npub class Worker { pub fn run(self, ch: i64) { Shared::channel.send(3); } }\n").unwrap();
    fs::write(f.0.join("src/main.wi"), "import order;\nclass Shared { pub static channel:Channel<i64>=Channel<i64>::new(); } fn sync_send(ch: i64) { Shared::channel.send(4); }\nfn nested(ch: i64) { sync_send(ch); }\nfn relay(ch: i64) { spawn nested(ch); }\nfn generic(ch: i64) { let a = order::worker(ch, 1); let b = order::worker(ch, true); a.join(); b.join(); }\nfn method(w: order::Worker, ch: i64) { let task = spawn w.run(ch); task.join(); }\nfn direct(ch: i64) { sync_send(ch); }\nfn hop(ch: i64) { direct(ch); }\nfn mixed(ch: i64) { spawn nested(ch); hop(ch); }\nfn main() {}\n").unwrap();
    for (name, expected, task) in [
        ("generic", 2, true),
        ("method", 1, true),
        ("relay", 1, true),
        ("direct", 1, false),
        ("mixed", 1, false),
    ] {
        let value = f.json(&["effects", name, "--explain"], 0);
        if name == "method" {
            let panic = value["result"]["effect_evidence"]
                .as_array()
                .unwrap()
                .iter()
                .find(|fact| fact["effect"] == 32)
                .unwrap();
            assert_eq!(panic["task_relationship"]["kind"], "await", "{value}");
        }
        let sites: Vec<_> = value["result"]["effect_evidence"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|fact| fact["witness"]["cause"]["operation"] == "channel-send")
            .collect();
        assert_eq!(sites.len(), expected, "{value}");
        for site in sites {
            assert_eq!(
                site["task_relationship"]["kind"] == "spawn",
                task,
                "{value}"
            );
            if task {
                assert_eq!(
                    site["task_relationship"]["location"]["path"],
                    if name == "generic" {
                        "src/order.wi"
                    } else {
                        "src/main.wi"
                    },
                    "{value}"
                );
            }
        }
        for fact in value["result"]["compiler_witnesses"].as_array().unwrap() {
            assert_ne!(
                fact["witness"]["cause"]["operation"], "channel-send",
                "{value}"
            );
        }
    }
}

#[test]
fn task_effect_dispatch_candidates_use_explicit_boundary_and_call_location() {
    use willow_compiler::semantic::effects::RuntimeEffects as E;
    for interface in [false, true] {
        for inherited in [false, true] {
            for spawned in [false, true] {
                let f = Fixture::new();
                let contract = if interface {
                    "interface Reading extends Sync { fn read(self, ch: i64) -> void; }"
                } else {
                    "open class Reading { pub open fn read(self, ch: i64) -> void { Shared::channel.send(10); } }"
                };
                let sync = if interface {
                    "class SyncReader implements Reading { pub fn read(self, ch: i64) -> void { Shared::channel.send(10); } }"
                } else {
                    ""
                };
                let asynchronous = match (interface, inherited) {
                    (true, false) => {
                        "class AsyncReader implements Reading { pub fn read(self, ch: i64) { Shared::channel.send(20); } }"
                    }
                    (true, true) => {
                        "open class Parent { pub fn read(self, ch: i64) { Shared::channel.send(20); } }\nclass AsyncReader extends Parent implements Reading {}"
                    }
                    (false, false) => {
                        "class AsyncReader extends Reading { pub override fn read(self, ch: i64) { Shared::channel.send(20); } }"
                    }
                    (false, true) => {
                        "open class Parent extends Reading { pub override fn read(self, ch: i64) { Shared::channel.send(20); } }\nclass AsyncReader extends Parent {}"
                    }
                };
                let boundary = if spawned { "spawn " } else { "" };
                let result = if spawned { "Task<()>" } else { "void" };
                let returning = if spawned { "return " } else { "" };
                let source = format!(
                    "class Shared {{ pub static channel:Channel<i64>=Channel<i64>::new(); }} fn done() {{}}\n{contract}\n{sync}\n{asynchronous}\nfn invoke(r: &mut Reading, ch: i64) -> {result} {{ {returning}{boundary}r.read(ch); }}\nfn main() {{}}\n"
                );
                fs::write(f.0.join("src/main.wi"), &source).unwrap();
                let line = |needle| {
                    source[..source.find(needle).unwrap()]
                        .bytes()
                        .filter(|&b| b == b'\n')
                        .count()
                        + 1
                };
                let value = f.json(&["effects", "invoke", "--explain"], 0);
                assert_eq!(
                    value["result"]["bounds"]["runtime"].as_u64().unwrap()
                        & u64::from(E::MAY_SUSPEND.bits())
                        != 0,
                    !spawned,
                    "interface={interface} inherited={inherited} spawned={spawned}: {value}"
                );
                let sites: Vec<_> = value["result"]["effect_evidence"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|fact| fact["witness"]["cause"]["operation"] == "channel-send")
                    .collect();
                assert_eq!(
                    sites.len(),
                    2,
                    "interface={interface} inherited={inherited}: {value}"
                );
                for needle in ["Shared::channel.send(10)", "Shared::channel.send(20)"] {
                    let site = sites
                        .iter()
                        .find(|site| site["witness"]["cause"]["location"]["line"] == line(needle))
                        .unwrap();
                    assert_eq!(
                        site["task_relationship"]["kind"] == "spawn",
                        spawned,
                        "interface={interface} inherited={inherited}: {value}"
                    );
                    if spawned {
                        assert_eq!(
                            site["task_relationship"]["location"]["path"], "src/main.wi",
                            "{value}"
                        );
                        assert_eq!(
                            site["task_relationship"]["location"]["line"],
                            line("r.read"),
                            "{value}"
                        );
                        let start = site["task_relationship"]["location"]["start"]
                            .as_u64()
                            .unwrap() as usize;
                        let end = site["task_relationship"]["location"]["end"]
                            .as_u64()
                            .unwrap() as usize;
                        assert_eq!(&source[start..end], "spawn r.read", "{value}");
                    }
                }
            }
        }
    }
}

#[test]
fn task_effect_dispatch_imported_and_keyed_contracts_keep_call_site() {
    use willow_compiler::semantic::effects::RuntimeEffects as E;
    for kind in ["interface", "generic", "virtual"] {
        for spawned_boundary in [false, true] {
            let f = Fixture::new();
            let (contract, ty, sync, asynchronous, noise) = match kind {
                "interface" => (
                    "pub interface Reading extends Sync { fn read(self, ch: i64) -> void; }",
                    "Reading",
                    "class SyncReader implements order::Reading { pub fn read(self, ch: i64) -> void { Shared::channel.send(10); } }",
                    "class AsyncReader implements order::Reading { pub fn read(self, ch: i64) { Shared::channel.send(20); } }",
                    "",
                ),
                "generic" => (
                    "pub interface Reading<T> extends Sync { fn read(self, ch: i64) -> void; }",
                    "Reading<i64>",
                    "class SyncReader implements order::Reading<i64> { pub fn read(self, ch: i64) -> void { Shared::channel.send(10); } }",
                    "class AsyncReader implements order::Reading<i64> { pub fn read(self, ch: i64) { Shared::channel.send(20); } }",
                    "",
                ),
                _ => (
                    "pub open class Reading { pub open fn read(self, ch: i64) -> void { Shared::channel.send(10); } }",
                    "Reading",
                    "",
                    "class AsyncReader extends order::Reading { pub override fn read(self, ch: i64) { Shared::channel.send(20); } }",
                    "",
                ),
            };
            let boundary = if spawned_boundary { "spawn " } else { "" };
            let result = if spawned_boundary { "Task<()>" } else { "void" };
            let returning = if spawned_boundary { "return " } else { "" };
            let api = format!(
                "module order;\nclass Shared {{ pub static channel:Channel<i64>=Channel<i64>::new(); }} {contract}\npub fn invoke(r: &mut {ty}, ch: i64) -> {result} {{ {returning}{boundary}r.read(ch); }}\nfn done() {{}}\n"
            );
            fs::write(f.0.join("src/order.wi"), &api).unwrap();
            fs::write(
            f.0.join("src/main.wi"),
            format!(
                "import order;\nclass Shared {{ pub static channel:Channel<i64>=Channel<i64>::new(); }} fn done() {{}}\n{sync}\n{asynchronous}\n{noise}\nfn main() {{}}\n"
            ),
        )
        .unwrap();
            let value = f.json(&["effects", "order::invoke", "--explain"], 0);
            assert_eq!(
                value["result"]["bounds"]["runtime"].as_u64().unwrap()
                    & u64::from(E::MAY_SUSPEND.bits())
                    != 0,
                !spawned_boundary,
                "{kind} spawned={spawned_boundary}: {value}"
            );
            let sites: Vec<_> = value["result"]["effect_evidence"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|fact| fact["witness"]["cause"]["operation"] == "channel-send")
                .collect();
            assert_eq!(sites.len(), 2, "{kind}: {value}");
            let spawned: Vec<_> = sites
                .iter()
                .filter(|fact| fact["task_relationship"]["kind"] == "spawn")
                .collect();
            assert_eq!(
                spawned.len(),
                if spawned_boundary { 2 } else { 0 },
                "{kind}: {value}"
            );
            if !spawned_boundary {
                assert!(
                    sites.iter().all(|site| site["task_relationship"].is_null()),
                    "{value}"
                );
                continue;
            }
            let fact = spawned
                .iter()
                .find(|fact| {
                    fact["witness"]["cause"]["location"]["path"] == "src/main.wi"
                        && fact["witness"]["cause"]["location"]["line"] == 4
                })
                .unwrap();
            assert_eq!(
                fact["witness"]["cause"]["location"]["path"], "src/main.wi",
                "{value}"
            );
            assert_eq!(fact["witness"]["cause"]["location"]["line"], 4, "{value}");
            assert_eq!(
                fact["task_relationship"]["location"]["path"], "src/order.wi",
                "{value}"
            );
            assert_eq!(fact["task_relationship"]["location"]["line"], 3, "{value}");
            for fact in spawned {
                let start = fact["task_relationship"]["location"]["start"]
                    .as_u64()
                    .unwrap() as usize;
                let end = fact["task_relationship"]["location"]["end"]
                    .as_u64()
                    .unwrap() as usize;
                assert_eq!(&api[start..end], "spawn r.read", "{value}");
            }
        }
    }
}

#[test]
fn generic_declaration_signatures() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        include_str!("../tests/regressions/generic_signature_queries.wi"),
    )
    .unwrap();
    for (name, expected) in [
        ("identity", "fn<T>(T) -> T"),
        ("choose", "fn<A, B>(A, B) -> A"),
        ("iterate", "fn<T>(T, i64, fn(T) -> T) -> T"),
        ("Box", "main::Box<T>"),
        ("Pair", "main::Pair<A, B>"),
        ("Box::get", "fn<T>() -> T"),
        ("Pair::first", "fn<A, B>() -> A"),
        ("plain", "fn(i64) -> i64"),
    ] {
        let selector = format!("main::{name}");
        for command in ["symbol", "type"] {
            let value = f.json(&[command, &selector], 0);
            let displayed = if command == "symbol" {
                value["result"]["symbol"]
                    .get("type_display")
                    .unwrap_or(&value["result"]["type_display"])
            } else {
                &value["result"]["type_display"]
            };
            assert_eq!(displayed, expected, "{command} {selector}: {value}");
            let human = f.run(&[command, &selector]);
            assert!(human.status.success());
            let text = String::from_utf8(human.stdout).unwrap();
            assert!(text.contains(expected), "{command} {selector}: {text}");
        }
    }
}

#[test]
fn direct_kind_rejects_effect_names_and_unknown_values() {
    let f = Fixture::new();
    // Invalid arguments must be diagnosed before project discovery/compilation.
    fs::remove_file(f.0.join("project.toml")).unwrap();
    for command in [
        "effects",
        "refs",
        "references",
        "symbol",
        "type",
        "impact",
        "rename",
    ] {
        for kind in ["may-suspend", "may-allocate", "no-such-kind", "Function"] {
            for format in ["human", "json", "ndjson"] {
                for inline in [false, true] {
                    let option = format!("--kind={kind}");
                    let mut args = vec![command, "main::parallel"];
                    if command == "rename" {
                        args.extend(["new_name", "--dry-run"]);
                    }
                    if inline {
                        args.push(&option);
                    } else {
                        args.extend(["--kind", kind]);
                    }
                    args.extend(["--format", format]);
                    let output = f.run(&args);
                    assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
                    let message = if format == "human" {
                        assert!(output.stdout.is_empty());
                        String::from_utf8(output.stderr).unwrap()
                    } else {
                        assert!(output.stderr.is_empty());
                        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
                        assert_eq!(value["status"], "invalid-arguments");
                        value["message"].as_str().unwrap().to_owned()
                    };
                    assert!(
                        message.contains(&format!("invalid --kind '{kind}'")),
                        "{message}"
                    );
                    assert!(message.contains("Valid symbol kinds:"), "{message}");
                    assert!(message.contains("type-parameter"), "{message}");
                    assert!(
                        message.contains("--kind filters symbol kinds, not effect names"),
                        "{message}"
                    );
                    assert!(message.contains("no effect filter"), "{message}");
                }
            }
        }
    }
}

#[test]
fn unresolved_effect_selectors_have_no_effect_values() {
    let f = Fixture::new();
    for selector in ["order::Ordr::value", "totally_absent", "submit"] {
        for format in ["human", "json", "ndjson"] {
            for explain in [false, true] {
                let mut args = vec!["effects", selector, "--format", format];
                if explain {
                    args.push("--explain");
                }
                let output = f.run(&args);
                assert_eq!(output.status.code(), Some(1));
                let text = String::from_utf8(output.stdout).unwrap();
                if format == "human" {
                    assert!(!text.contains("missing-body"), "{text}");
                    assert!(!text.contains("Evidence for selected"), "{text}");
                    assert!(!text.contains("may-allocate:"), "{text}");
                    if selector == "order::Ordr::value" {
                        assert!(text.contains("suggestion: order::Order::value"), "{text}");
                    }
                } else {
                    let value: Value = serde_json::from_str(&text).unwrap();
                    let result = &value["result"];
                    assert_eq!(
                        result["status"],
                        if selector == "submit" {
                            "ambiguous"
                        } else {
                            "unknown"
                        }
                    );
                    for key in ["effects", "bounds", "effect_evidence", "runtime_effects"] {
                        assert!(result.get(key).is_none(), "{text}");
                    }
                }
            }
        }
    }
}

#[test]
fn wrong_module_effect_selector_suggests_single_file_module() {
    let f = Fixture::new();
    fs::write(
        f.0.join("ow.wi"),
        "module ow;\nclass Base { pub fn count(self) -> i64 { return 1; } }\nfn main() {}\n",
    )
    .unwrap();
    for selector in ["main::Base::count", "unrelated::Base::count"] {
        let value = f.json(&["effects", selector, "--source", "ow.wi"], 1);
        assert_eq!(value["result"]["status"], "unknown");
        assert!(value["result"].get("effects").is_none());
        assert!(
            value["result"]["suggestions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s == "ow::Base::count"),
            "{value}"
        );
    }
    let human = f.run(&["effects", "main::Base::count", "--source", "ow.wi"]);
    let text = String::from_utf8(human.stdout).unwrap();
    assert!(text.contains("suggestion: ow::Base::count"), "{text}");
    assert_eq!(text.lines().count(), 3, "{text}");
    let position = f.json(&["effects", "ow.wi:1:1", "--source", "ow.wi"], 1);
    assert!(position["result"].get("effects").is_none());
    let filtered = f.json(
        &[
            "effects",
            "main::Base::count",
            "--source",
            "ow.wi",
            "--module",
            "main",
        ],
        1,
    );
    assert_eq!(filtered["result"]["suggestions"], serde_json::json!([]));
    let resolved = f.json(&["effects", "ow::Base::count", "--source", "ow.wi"], 0);
    assert!(resolved["result"]["effects"].is_array());
}

#[test]
fn effect_states_versioned_schema_matches_impact_and_preserves_witnesses() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        include_str!("../example/effect_states.wi"),
    )
    .unwrap();
    let value = f.json(&["effects", "main::mixed"], 0);
    let result = &value["result"];
    assert_eq!(result["schema"], "willow.effects.v4");
    assert!(result.get("runtime_effects").is_none());
    let effects = result["effects"].as_array().unwrap();
    assert_eq!(
        effects.len(),
        willow_compiler::semantic::effects::RuntimeEffects::ALL
            .bits()
            .count_ones() as usize
    );
    let panic = effects.iter().find(|e| e["effect"] == 32).unwrap();
    assert_eq!(panic["state"], "may", "{value}");
    assert!(panic["witness"]["location"].is_object(), "{value}");
    let impact = f.json(&["impact", "main::mixed"], 0);
    assert_eq!(impact["result"]["impact"]["schema"], "willow.effects.v4");
    let node = impact["result"]["impact"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["distance"] == 0)
        .unwrap();
    assert_eq!(node["effects"], result["effects"]);
    assert!(node.get("runtime_effects").is_none());
    assert!(node.get("unknown").is_none());
    let missing = f.json(&["effects", "main::absent"], 1);
    assert_eq!(missing["result"]["schema"], "willow.effects.v4");
    assert_eq!(missing["result"]["status"], "unknown");
    assert!(missing["result"].get("effects").is_none());
    let pure = f.json(&["effects", "main::pure"], 0);
    assert!(
        pure["result"]["effects"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["state"] == "none")
    );
}

#[test]
fn open_self_call_effects_use_closed_dispatch_family() {
    // Five inheritance shapes crossed with four call paths: twenty explicit
    // dispatch perspectives, including inherited bodies and sibling overrides.
    for classes in [
        "class Child extends Base {}",
        "class Child extends Base { pub override fn weight(self) -> i64 { return 2; } }",
        "open class Middle extends Base {} class Child extends Middle {}",
        "open class Middle extends Base { pub open override fn weight(self) -> i64 { return 2; } } class Child extends Middle { pub override fn weight(self) -> i64 { return 3; } }",
        "class Sibling extends Base { pub override fn weight(self) -> i64 { return 3; } } class Child extends Base {}",
    ] {
        let f = Fixture::new();
        let source = include_str!("../tests/regressions/open_method_effect_queries.wi");
        let begin = source.find("class Child").unwrap();
        let end = source.find("fn through_interface").unwrap();
        let source = format!("{}{}\n{}", &source[..begin], classes, &source[end..]);
        fs::write(f.0.join("src/main.wi"), &source).unwrap();
        for name in ["Base::count", "through_interface", "through_base", "relay"] {
            let value = f.json(&["effects", &format!("main::{name}")], 0);
            for effect in value["result"]["effects"].as_array().unwrap() {
                // Arithmetic in count may panic; the interface implementation
                // family itself is pure, including its panic effect.
                if effect["effect"] != 32 || name == "through_interface" {
                    assert_eq!(effect["state"], "none", "{name}: {value}");
                    assert_eq!(effect["unknown_reasons"], serde_json::json!([]), "{value}");
                }
                for reason in effect["unknown_reasons"].as_array().unwrap() {
                    let location = &reason["location"];
                    assert!(location.is_object(), "{name}: {value}");
                    let start = location["start"].as_u64().unwrap() as usize;
                    let end = location["end"].as_u64().unwrap() as usize;
                    assert!(source[start..end].contains("weight"), "{name}: {value}");
                }
            }
        }
    }
}

#[test]
fn open_self_call_effects_preserve_effectful_overrides() {
    for (body, bit) in [
        ("select { sleep(0) => {} } return 2;", 4),
        ("let values = [1, 2]; return 2;", 1),
        ("let zero = 0; return 1 / zero;", 32),
    ] {
        let f = Fixture::new();
        let source = include_str!("../tests/regressions/open_method_effect_queries.wi")
            .replace("return 2;", body);
        fs::write(f.0.join("src/main.wi"), source).unwrap();
        for name in ["Base::count", "through_interface", "relay"] {
            let value = f.json(&["effects", &format!("main::{name}")], 0);
            let effect = value["result"]["effects"]
                .as_array()
                .unwrap()
                .iter()
                .find(|effect| effect["effect"] == bit)
                .unwrap();
            assert_eq!(effect["state"], "may", "{name}: {value}");
            assert!(effect["witness"]["location"].is_object(), "{value}");
        }
    }
}

#[test]
fn interface_boundary_reasons_keep_reachable_caller_provenance() {
    let f = Fixture::new();
    let source = "interface W { fn weight(self) -> i64; }\nfn first(w: W) -> i64 { return w.weight(); }\nfn second(w: W) -> i64 { return w.weight(); }\nfn wrap_first(w: W) -> i64 { return first(w); }\nfn wrap_second(w: W) -> i64 { return second(w); }\nfn outer(w: W) -> i64 { return wrap_second(w); }\nfn main() {}\n";
    fs::write(f.0.join("src/main.wi"), source).unwrap();
    let first = source.find("w.weight()").unwrap() + 2;
    let second = source.rfind("w.weight()").unwrap() + 2;
    for (name, start) in [
        ("first", first),
        ("second", second),
        ("wrap_first", first),
        ("wrap_second", second),
        ("outer", second),
    ] {
        let value = f.json(&["effects", &format!("main::{name}")], 1);
        let reasons: Vec<_> = value["result"]["effects"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|e| e["unknown_reasons"].as_array().unwrap())
            .collect();
        assert!(!reasons.is_empty(), "{name}: {value}");
        for reason in reasons {
            assert_eq!(reason["location"]["path"], "src/main.wi", "{name}: {value}");
            assert_eq!(reason["location"]["start"], start, "{name}: {value}");
            assert_eq!(
                reason["location"]["end"],
                start + "weight".len(),
                "{name}: {value}"
            );
        }
    }
}

fn super_dispatch_fixture() -> Fixture {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/base.wi"),
        r#"module base;
fn base_hit() -> i64 { let xs = [1, 2]; return 1; }
pub open class Base {
    pub open fn score(self) -> i64 { return base_hit(); }
    pub fn via_self(self) -> i64 { return self.score(); }
}"#,
    )
    .unwrap();
    fs::write(
        f.0.join("src/main.wi"),
        r#"import base;
fn sibling_hit() -> i64 {
    let mut i = 0;
    while i < 3 { i += 1; }
    return i;
}
open class Middle extends base::Base {
    pub open override fn score(self) -> i64 { return super.score(); }
}
open class Gap extends Middle {}
class Leaf extends Gap {
    pub override fn score(self) -> i64 { return super.score(); }
    pub fn mixed(self, other: base::Base, flag: bool) -> i64 {
        if flag { let super = other; return super.score(); }
        return super.score();
    }
}
class Sibling extends base::Base {
    pub override fn score(self) -> i64 { return sibling_hit(); }
}
fn via_base(other: base::Base) -> i64 { return other.score(); }
fn via_shadow(super: base::Base) -> i64 { return super.score(); }
fn main() { println(new Leaf().score()); println(via_base(new Sibling())); }
"#,
    )
    .unwrap();
    f
}

#[test]
fn super_dispatch_effects_keep_only_the_selected_chain() {
    let f = super_dispatch_fixture();
    let effects = |name| f.json(&["effects", name, "--explain"], 0)["result"].clone();
    let base_hit = effects("base::base_hit")["selected"]["id"].clone();
    let base = effects("base::Base::score")["selected"]["id"].clone();
    let middle = effects("main::Middle::score");
    let leaf = effects("main::Leaf::score");
    let sibling = effects("main::Sibling::score");
    let middle_id = &middle["selected"]["id"];
    let leaf_id = &leaf["selected"]["id"];
    for (result, path) in [
        (&middle, vec![middle_id, &base, &base_hit]),
        (&leaf, vec![leaf_id, middle_id, &base, &base_hit]),
    ] {
        let witnesses = result["witness"].as_array().unwrap();
        assert_eq!(witnesses.len(), path.len(), "{result}");
        for (node, target) in witnesses.iter().zip(&path) {
            assert_eq!(&node["function"], *target, "{result}");
        }
        let evidence = result["effect_evidence"].as_array().unwrap();
        assert_eq!(evidence.len(), 1, "{result}");
        assert_eq!(evidence[0]["call_chain"], serde_json::json!(path));
        assert_eq!(
            evidence[0]["witness"]["cause"]["operation"],
            "array-allocation"
        );
        assert_eq!(
            evidence[0]["witness"]["cause"]["location"]["path"],
            "src/base.wi"
        );
    }
    for caller in [
        "main::via_base",
        "base::Base::via_self",
        "main::via_shadow",
        "main::Leaf::mixed",
    ] {
        // The checked revision includes every override, including callers
        // declared in the imported base module and shadowed `super` names.
        let result = effects(caller);
        assert_eq!(
            result["bounds"]["judged"]["unknown"], 0,
            "{caller}: {result}"
        );
        assert_eq!(result["unknown_causes"], serde_json::json!([]), "{result}");
        for effect in result["effects"].as_array().unwrap() {
            let expected = if matches!(effect["effect"].as_u64(), Some(1 | 8 | 16 | 32)) {
                "may"
            } else {
                "none"
            };
            assert_eq!(effect["state"], expected, "{caller}: {result}");
            assert_eq!(effect["unknown_reasons"], serde_json::json!([]), "{result}");
        }
        let witnesses = result["witness"].as_array().unwrap();
        for target in [&base, middle_id, leaf_id, &sibling["selected"]["id"]] {
            assert!(
                witnesses.iter().any(|w| &w["function"] == target),
                "{caller}: {result}"
            );
        }
        assert!(
            result["effect_evidence"].as_array().unwrap().iter().any(
                |entry| entry["witness"]["cause"]["operation"] == "loop-safepoint"
                    && entry["call_chain"]
                        .as_array()
                        .unwrap()
                        .contains(&sibling["selected"]["id"])
            ),
            "{caller}: {result}"
        );
    }
}

#[test]
fn super_dispatch_impact_preserves_only_reachable_callers() {
    let f = super_dispatch_fixture();
    // Query helpers with unique names so override-family definition grouping
    // cannot hide a false caller edge or shorten the selected ancestor path.
    let callers = |name| {
        let result = f.json(&["impact", name], 0);
        result["result"]["impact"]["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|node| {
                (
                    node["selector"].as_str().unwrap().to_owned(),
                    node["distance"].as_u64().unwrap(),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let base = callers("base::base_hit");
    assert_eq!(base["base::Base::score"], 1);
    assert_eq!(base["main::Middle::score"], 2);
    assert_eq!(base["main::Leaf::score"], 3);
    assert!(!base.contains_key("main::Sibling::score"));
    let sibling = callers("main::sibling_hit");
    assert_eq!(sibling["main::Sibling::score"], 1);
    for excluded in [
        "base::Base::score",
        "main::Middle::score",
        "main::Leaf::score",
    ] {
        assert!(!sibling.contains_key(excluded), "{sibling:?}");
    }
    for caller in [
        "main::via_base",
        "base::Base::via_self",
        "main::via_shadow",
        "main::Leaf::mixed",
    ] {
        assert_eq!(sibling[caller], 2);
        assert_eq!(base[caller], 2);
    }
}

#[test]
fn inherited_method_effects_match_base_and_contract() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        include_str!("../tests/regressions/inherited_method_effects.wi"),
    )
    .unwrap();
    let base = f.json(&["effects", "main::Base::charge"], 0);
    let child = f.json(&["effects", "main::Child::work"], 0);
    assert_eq!(
        child["result"]["effects"], base["result"]["effects"],
        "{child}"
    );
    assert!(
        child["result"]["effects"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["effect"] == 32 || e["state"] == "none")
    );
}

#[test]
fn inherited_method_effects_resolve_twenty_call_shapes() {
    // Five inheritance shapes x four paths, all with a checked no_wait contract.
    for classes in [
        "class Child extends Base { @effects(no_wait) pub fn work(&mut self) { self.charge(); } }",
        "open class Middle extends Base {} class Child extends Middle { @effects(no_wait) pub fn work(&mut self) { self.charge(); } }",
        "open class Middle extends Base { @effects(no_wait) pub fn work(&mut self) { self.charge(); } } class Child extends Middle {}",
        "class Sibling extends Base {} class Child extends Base { @effects(no_wait) pub fn work(&mut self) { self.charge(); } }",
        "open class Middle extends Base {} open class Deep extends Middle {} class Child extends Deep { @effects(no_wait) pub fn work(&mut self) { self.charge(); } }",
    ] {
        let f = Fixture::new();
        let source = format!(
            "open class Base {{ pub n: i64; @effects(no_wait) pub fn charge(&mut self) {{ self.n = 0; }} }} {classes}\n@effects(no_wait) fn through_child(c: &mut Child) {{ c.charge(); }}\n@effects(no_wait) fn through_base(c: &mut Base) {{ c.charge(); }}\n@effects(no_wait) fn relay(c: &mut Child) {{ c.work(); }} fn main() {{}}"
        );
        fs::write(f.0.join("src/main.wi"), source).unwrap();
        assert!(f.run(&["check"]).status.success());
        let method = if classes.contains("Middle extends Base { @") {
            "Middle::work"
        } else {
            "Child::work"
        };
        let base = f.json(&["effects", "main::Base::charge", "--explain"], 0);
        let id = &base["result"]["selected"]["id"];
        for name in [method, "through_child", "through_base", "relay"] {
            let value = f.json(&["effects", &format!("main::{name}"), "--explain"], 0);
            assert!(
                value["result"]["effects"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|e| e["state"] == "none"),
                "{name}: {value}"
            );
            assert!(
                value["result"]["witness"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|w| &w["function"] == id && w["via"].is_string()),
                "{value}"
            );
        }
    }
}

#[test]
fn inherited_method_effects_show_override_witness_chain() {
    let f = Fixture::new();
    fs::write(f.0.join("src/main.wi"), "fn allocate() -> i64 { let xs = [1, 2]; return 2; } open class Metered { pub fn charge(self) -> i64 { return self.edit_cost(); } pub open fn edit_cost(self) -> i64 { return 0; } } class PieceTable extends Metered { pub override fn edit_cost(self) -> i64 { return allocate(); } } fn main() { println(new PieceTable().charge()); }").unwrap();
    let value = f.json(&["effects", "main::Metered::charge", "--explain"], 0);
    let allocation = value["result"]["effect_evidence"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["effect"] == 1)
        .unwrap();
    let ids: Vec<_> = ["Metered::charge", "PieceTable::edit_cost", "allocate"]
        .iter()
        .map(|name| {
            f.json(&["effects", &format!("main::{name}")], 0)["result"]["selected"]["id"].clone()
        })
        .collect();
    assert_eq!(allocation["call_chain"], serde_json::json!(ids), "{value}");
    for explain in [false, true] {
        let mut args = vec!["effects", "main::Metered::charge"];
        // The concise default omits evidence chains.
        args.push(if explain { "--explain" } else { "--verbose" });
        let output = f.run(&args);
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(
            text.contains(
                "chain=main::Metered::charge -> main::PieceTable::edit_cost -> main::allocate"
            ),
            "{text}"
        );
        assert!(!text.contains("$dispatch$"), "{text}");
    }
}

#[test]
fn inherited_method_effects_keep_imported_override_and_std_chain() {
    let f = Fixture::new();
    fs::write(f.0.join("src/base.wi"), "module base; import std::collections::Array; pub open class Base { pub fn charge(self, xs: &mut Array<i64>) -> i64 { return self.cost(&mut xs); } pub open fn cost(self, xs: &mut Array<i64>) -> i64 { return 0; } }").unwrap();
    fs::write(f.0.join("src/main.wi"), "import base; import std::collections::Array; class Child extends base::Base { pub override fn cost(self, xs: &mut Array<i64>) -> i64 { return xs.freeze().len(); } pub fn work(self, xs: &mut Array<i64>) -> i64 { return self.charge(&mut xs); } } fn main() { let mut xs = [1, 2]; println(new Child().work(&mut xs)); }").unwrap();
    for source in [false, true] {
        let mut args = vec!["effects", "main::Child::work", "--explain"];
        if source {
            args.extend(["--source", "src/main.wi"]);
        }
        let value = f.json(&args, 0);
        assert!(
            value["result"]["effects"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|e| e["unknown_reasons"].as_array().unwrap())
                .all(|r| r["code"] != "unresolved-callee" && r["code"] != "external-interop"),
            "{value}"
        );
        let output = f.run(&args);
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("chain=main::Child::work -> base::Base::charge -> main::Child::cost -> <std>::collections::Array::freeze"), "{text}");
    }
}

#[test]
fn inherited_method_effects_preserve_waits_and_contract_rejection() {
    let f = Fixture::new();
    let source = "open class Base { pub fn charge(self) { select { sleep(0) => {} } } } class Child extends Base { pub fn work(self) { self.charge(); } } fn main() {}";
    fs::write(f.0.join("src/main.wi"), source).unwrap();
    let value = f.json(&["effects", "main::Child::work"], 0);
    assert!(
        value["result"]["effects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["effect"] == 4 && e["state"] == "may"),
        "{value}"
    );
    fs::write(
        f.0.join("src/main.wi"),
        source.replace("pub fn work", "@effects(no_wait) pub fn work"),
    )
    .unwrap();
    let output = f.run(&["check"]);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !output.status.success() && text.contains("E2610") && text.contains("no_wait"),
        "{text}"
    );
}

#[test]
fn discarded_task_check_warns_for_direct_and_imported_calls() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/order.wi"),
        "module order; fn base() -> i64 { return 1; } pub fn work<T>(value: T) -> Task<i64> { return spawn base(); }",
    )
    .unwrap();
    fs::write(
        f.0.join("src/main.wi"),
        "import order; fn timer() -> Task<void> { return spawn sleep(1); } fn main() { timer(); order::work(1); }",
    )
    .unwrap();
    for args in [vec!["check"], vec!["check", "src/main.wi"]] {
        let output = f.run(&args);
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{stderr}");
        assert_eq!(stderr.matches("warning[W0802]").count(), 2, "{stderr}");
        assert!(stderr.contains("`.join()`"), "{stderr}");
        assert!(
            stderr.contains("check ok: no errors, 2 warnings"),
            "{stderr}"
        );
    }
    fs::write(f.0.join("src/main.wi"), "import order; fn main() { sleep(1); let task = order::work(1); task.join(); let _ = order::work(1); }").unwrap();
    let output = f.run(&["check"]);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("check ok: no errors, 0 warnings"),
        "{stderr}"
    );
}

#[test]
fn waiting_declaration_type_uses_the_ordinary_callable_signature() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        "fn serve(n: i64) { sleep(n); }\nfn sync(n: i64) {}\nfn main() { serve(1); }\n",
    )
    .unwrap();
    for (selector, expected) in [
        ("serve", "fn(i64) -> void"),
        ("main.wi:1:4", "fn(i64) -> void"),
        ("main.wi:3:13", "fn(i64) -> void"),
        ("sync", "fn(i64) -> void"),
    ] {
        for command in ["type", "symbol"] {
            let output = f.run(&[command, "--source", "src/main.wi", selector]);
            assert!(output.status.success(), "{:?}", output);
            let text = String::from_utf8(output.stdout).unwrap();
            assert!(text.contains(&format!("Type: {expected}\n")), "{text}");
        }
    }
}

#[test]
fn string_builtin_paths_preserve_conservative_bounds() {
    let f = Fixture::new();
    let cases = [
        (
            "bounded",
            "let mut h = 0; for i in 0..s.len() { h += s.byte_at(i); } return h;",
        ),
        ("unknown", "return s.byte_at(n);"),
        ("negative", "return s.byte_at(-1);"),
        ("at_end", "return s.byte_at(s.len());"),
        (
            "shifted",
            "for i in 0..s.len() { return s.byte_at(i + 1); } return 0;",
        ),
        (
            "different_receiver",
            "for i in 0..s.len() { return t.byte_at(i); } return 0;",
        ),
        (
            "mixed",
            "for i in 0..s.len() { s.byte_at(i); } return s.byte_at(n);",
        ),
        (
            "nested",
            "for i in 0..s.len() { for j in 0..t.len() { s.byte_at(i); t.byte_at(j); } } return 0;",
        ),
        (
            "branch",
            "for i in 0..s.len() { if n == i { return s.byte_at(i); } } return 0;",
        ),
        (
            "deferred",
            "for i in 0..s.len() { defer { s.byte_at(i); } } return 0;",
        ),
        (
            "local",
            "let text = s; for i in 0..text.len() { return text.byte_at(i); } return 0;",
        ),
        (
            "shadow",
            "for i in 0..s.len() { let s = t; s.byte_at(i); } return 0;",
        ),
    ];
    let mut source = String::new();
    for (name, body) in cases {
        source.push_str(&format!(
            "fn {name}(s: String, t: String, n: i64) -> i64 {{ {body} }}\n"
        ));
    }
    for (name, ret, method) in [
        ("length", "i64", "len()"),
        ("contains", "bool", "contains(t)"),
        ("find", "Option<i64>", "find(t)"),
        ("starts", "bool", "starts_with(t)"),
        ("ends", "bool", "ends_with(t)"),
    ] {
        source.push_str(&format!(
            "fn {name}(s: String, t: String) -> {ret} {{ return s.{method}; }}\n"
        ));
    }
    source.push_str("fn main() {}\n");
    fs::write(f.0.join("src/main.wi"), source).unwrap();
    for (name, byte) in cases.iter().map(|(n, _)| (*n, true)).chain([
        ("length", false),
        ("contains", false),
        ("find", false),
        ("starts", false),
        ("ends", false),
    ]) {
        let value = f.json(
            &[
                "effects",
                "--source",
                "src/main.wi",
                name,
                "--explain",
                "--verbose",
            ],
            0,
        );
        // `byte_at` allocates only for the panic of a failed index check. The
        // runtime bound and the path report show it; the effect does not count it.
        assert_eq!(
            value["result"]["effects"][0]["state"], "none",
            "{name}: {value}"
        );
        assert_eq!(
            value["result"]["bounds"]["runtime"].as_u64().unwrap() & 1,
            u64::from(byte),
            "{value}"
        );
        let paths: Vec<_> = value["result"]["effect_evidence"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e.get("paths"))
            .filter(|p| !byte || p["operation"] == "String.byte_at")
            .collect();
        assert!(!paths.is_empty(), "{name}: {value}");
        for path in paths {
            assert_eq!(path["normal"]["may_allocate"], "none");
            assert_eq!(
                path["panic"]["may_allocate"],
                if byte { "may" } else { "none" }
            );
            assert!(path["location"].is_object(), "{path}");
        }
    }
    for explain in [false, true] {
        let mut args = vec!["effects", "--source", "src/main.wi", "bounded", "--verbose"];
        if explain {
            args.push("--explain");
        }
        let out = f.run(&args);
        assert!(out.status.success());
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(
            text.contains("normal may-allocate: none; panic may-allocate: may"),
            "{text}"
        );
        assert!(text.lines().any(|l| l == "may-allocate: none"), "{text}");
    }
    // Concise JSON also retains path metadata when verbose witness data is removed.
    let value = f.json(&["effects", "--source", "src/main.wi", "unknown"], 0);
    assert!(
        value["result"]["effect_evidence"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["paths"]["operation"] == "String.byte_at"
                && e["paths"]["panic"]["may_allocate"] == "may"),
        "{value}"
    );
}

#[test]
fn string_builtin_paths_propagate_without_narrowing_imported_calls() {
    let f = Fixture::new();
    fs::write(f.0.join("src/order.wi"), "module order;\npub fn scan(s: String) -> i64 { let mut h = 0; for i in 0..s.len() { h += s.byte_at(i); } return h; }\n").unwrap();
    fs::write(
        f.0.join("src/main.wi"),
        "import order;\nfn relay(s: String) -> i64 { return order::scan(s); }\nfn main() {}\n",
    )
    .unwrap();
    for standalone in [false, true] {
        let mut args = vec!["effects", "relay", "--explain"];
        if standalone {
            args.extend(["--source", "src/main.wi"]);
        }
        let value = f.json(&args, 0);
        assert_eq!(value["result"]["effects"][0]["state"], "none", "{value}");
        assert_eq!(
            value["result"]["bounds"]["runtime"].as_u64().unwrap() & 1,
            1
        );
        assert!(
            value["result"]["effect_evidence"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["paths"]["operation"] == "String.byte_at"
                    && e["paths"]["panic"]["may_allocate"] == "may"),
            "{value}"
        );
    }
}

#[test]
fn io_contract_effect_queries_report_external_access() {
    let f = Fixture::new();
    fs::write(f.0.join("src/main.wi"), "fn leaf() { println(1); } fn relay() { leaf(); } @effects(no_io) fn pure() {} fn main() {}").unwrap();
    for (name, state) in [("leaf", "may"), ("relay", "may"), ("pure", "none")] {
        let value = f.json(&["effects", &format!("main::{name}")], 0);
        let fact = value["result"]["effects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|fact| fact["effect"] == 64)
            .unwrap();
        assert_eq!(fact["state"], state, "{value}");
        if state == "may" {
            assert!(!fact["witness"].is_null(), "{value}");
        }
    }
    let foreign = |annotation: &str| {
        fs::write(
            f.0.join("src/native.rs"),
            format!("{annotation} pub fn foreign() {{}}"),
        )
        .unwrap();
        fs::write(
            f.0.join("src/main.wi"),
            "import native::foreign; fn relay() { foreign(); } fn main() {}",
        )
        .unwrap();
    };
    foreign("");
    let value = f.json(&["effects", "main::relay"], 1);
    let fact = value["result"]["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|fact| fact["effect"] == 64)
        .unwrap();
    assert_eq!(fact["state"], "unknown", "{value}");
    // An unreviewed external `no_io` claim is never evidence: the query fails
    // closed instead of reporting `none`.
    foreign("#[willow::assume(no_io)]");
    let output = f.run(&["effects", "main::relay", "--format", "json"]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("rust_nonblocking_review_required"),
        "{stderr}"
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("\"state\":\"none\""));
}

#[test]
fn type_parameter_project_selectors_and_positions_share_identity() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        "import util; fn main() { println(util::fold(1)); }",
    )
    .unwrap();
    fs::write(
        f.0.join("src/util.wi"),
        "pub fn fold<T>(value: T) -> T { return value; }\npub class TopK<T> { pub value: T; }\n",
    )
    .unwrap();
    for (selector, count) in [("util::fold::T", 2), ("util::TopK::T", 1)] {
        let result = f.json(&["refs", selector, "--kind", "type-parameter"], 0);
        assert_eq!(result["result"]["total"], count);
        assert_eq!(result["result"]["selected"]["identity"]["module"], "util");
        let id = &result["result"]["selected"]["id"];
        for loc in std::iter::once(&result["result"]["selected"]["location"]).chain(
            result["result"]["references"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| &r["location"]),
        ) {
            let at = format!("src/util.wi:{}:{}", loc["line"], loc["column"]);
            let symbol = f.json(&["symbol", &at], 0);
            assert_eq!(&symbol["result"]["selected"]["id"], id);
            assert_eq!(symbol["result"]["selected"]["selector"], selector);
        }
        let human = f.run(&["symbol", selector]);
        assert!(human.status.success());
        assert!(
            String::from_utf8(human.stdout)
                .unwrap()
                .contains("type-parameter")
        );
        let renamed = f.json(&["rename", selector, "Element"], 0);
        assert_eq!(renamed["result"]["validation"], "passed");
    }
}

/// The descriptive query closes checked consumer dispatch. Provider contracts
/// remain open; newly witnessed effects are bounds rather than new proofs.
fn assert_current_dispatch(value: &serde_json::Value, witnessed: u64, bounded: u64) {
    let result = &value["result"];
    assert_eq!(result["status"], "ok", "{value}");
    for effect in result["effects"].as_array().unwrap() {
        let bit = effect["effect"].as_u64().unwrap();
        let (state, kind) = if bit & witnessed == 0 {
            ("none", "compiler-proven")
        } else if bit & bounded != 0 {
            ("may", "conservative-bound")
        } else {
            ("may", "compiler-proven")
        };
        assert_eq!(effect["state"], state, "{value}");
        assert_eq!(effect["evidence_kind"], kind, "{value}");
        assert_eq!(effect["witness"].is_null(), state != "may", "{value}");
        assert_eq!(effect["unknown_reasons"], serde_json::json!([]), "{value}");
    }
}

#[test]
fn dispatch_effects_imported_union_removes_unit_external_bounds() {
    let f = Fixture::new();
    fs::write(f.0.join("src/contract.wi"), "module contract; pub interface Worker extends Sync { fn work(self) -> void; }\npub fn invoke(w: Worker) -> void { w.work(); }\n").unwrap();
    fs::write(f.0.join("src/main.wi"), "import contract; class Pure implements contract::Worker { pub fn work(self) {} } class Other implements contract::Worker { pub fn work(self) {} } fn main() {}\n").unwrap();
    let value = f.json(&["effects", "contract::invoke", "--explain"], 0);
    assert_current_dispatch(&value, 0, 0);
    // The implementations in the program add nothing of their own.
    assert_eq!(value["result"]["bounds"]["runtime"], 0, "{value}");
    assert_eq!(value["result"]["effect_evidence"], serde_json::json!([]));
}

#[test]
fn dispatch_effects_unresolved_names_and_positions() {
    let f = Fixture::new();
    let source = "interface Worker { fn work(self); }\nfn invoke(w: Worker) { w.work(); }\nfn relay(w: Worker) { invoke(w); }\nfn main() {}\n";
    fs::write(f.0.join("src/main.wi"), source).unwrap();
    for name in ["invoke", "relay"] {
        for explain in [false, true] {
            let selector = format!("main::{name}");
            let mut args = vec!["effects", &selector];
            // The concise default omits unknown-reason details.
            args.push(if explain { "--explain" } else { "--verbose" });
            let value = f.json(&args, 1);
            for effect in value["result"]["effects"].as_array().unwrap() {
                let reason = effect["unknown_reasons"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|r| r["code"] == "unresolved-callee")
                    .unwrap();
                assert_eq!(reason["callee"], "work", "{value}");
                assert_eq!(reason["location"]["path"], "src/main.wi");
                assert_eq!(reason["location"]["line"], 2);
                assert_eq!(reason["location"]["column"], 26);
            }
            let output = f.run(&args);
            let text = String::from_utf8(output.stdout).unwrap();
            assert!(
                text.contains("Unknown: unresolved-callee `work` at src/main.wi:2:26"),
                "{text}"
            );
        }
    }
}

fn closed_dispatch_fixture(
    kind: &str,
    imported: bool,
    suspends: bool,
) -> (Fixture, String, String) {
    let f = Fixture::new();
    let prefix = if imported { "api::" } else { "" };
    let body = if suspends { "sleep(0);" } else { "" };
    let (contract, receiver, implementations) = match kind {
        "interface" => (
            "pub interface Worker { fn work(self) -> void; }",
            "Worker",
            format!(
                "class Pure implements {prefix}Worker {{ pub fn work(self) {{}} }}\nclass Other implements {prefix}Worker {{ pub fn work(self) {{ {body} }} }}"
            ),
        ),
        "generic" => (
            "pub interface Worker<T> { fn work(self) -> void; }",
            "Worker<i64>",
            format!(
                "class Pure implements {prefix}Worker<i64> {{ pub fn work(self) {{}} }}\nclass Other implements {prefix}Worker<i64> {{ pub fn work(self) {{ {body} }} }}\nclass Noise implements {prefix}Worker<bool> {{ pub fn work(self) {{ sleep(0); }} }}"
            ),
        ),
        "open" => (
            "pub open class Worker { pub open fn work(self) -> void {  } }",
            "Worker",
            format!(
                "class Pure extends {prefix}Worker {{}}\nclass Other extends {prefix}Worker {{ pub override fn work(self) {{ {body} }} }}"
            ),
        ),
        "inherited" => (
            "pub interface Worker { fn work(self) -> void; }",
            "Worker",
            format!(
                "open class Parent {{ pub fn work(self) {{ {body} }} }}\nclass Other extends Parent implements {prefix}Worker {{}}\nclass Pure implements {prefix}Worker {{ pub fn work(self) {{}} }}"
            ),
        ),
        "default" => (
            "pub interface Worker { fn work(self) -> void {  } }",
            "Worker",
            format!(
                "class Pure implements {prefix}Worker {{}}\nclass Other implements {prefix}Worker {{ pub fn work(self) {{ {body} }} }}"
            ),
        ),
        _ => unreachable!(),
    };
    let api = format!(
        "{contract}\nfn done() {{}}\npub fn invoke(w: {receiver}) -> void {{ w.work(); }}\npub fn relay(w: {receiver}) -> void {{ invoke(w); }}\n"
    );
    let selector = if imported {
        fs::write(f.0.join("src/api.wi"), format!("module api;\n{api}")).unwrap();
        fs::write(
            f.0.join("src/main.wi"),
            format!("import api;\n{implementations}\nfn main() {{}}\n"),
        )
        .unwrap();
        "api::invoke"
    } else {
        fs::write(
            f.0.join("src/main.wi"),
            format!("{api}{implementations}\nfn main() {{}}\n"),
        )
        .unwrap();
        "main::invoke"
    };
    let implementation = if kind == "inherited" {
        "main::Parent::work"
    } else {
        "main::Other::work"
    };
    (f, selector.into(), implementation.into())
}

#[test]
fn dispatch_effects_closed_unions_twenty_perspectives() {
    for kind in ["interface", "generic", "open", "inherited", "default"] {
        for imported in [false, true] {
            for suspends in [false, true] {
                let (f, selector, implementation) =
                    closed_dispatch_fixture(kind, imported, suspends);
                let value = f.json(&["effects", &selector, "--explain"], 0);
                let effects = value["result"]["effects"].as_array().unwrap();
                assert!(
                    effects
                        .iter()
                        .all(|e| e["unknown_reasons"] == serde_json::json!([])),
                    "{kind}/{imported}/{suspends}: {value}"
                );
                let implementation = f.json(&["effects", &implementation], 0);
                let id = &implementation["result"]["selected"]["id"];
                if imported {
                    assert_current_dispatch(
                        &value,
                        if suspends { 4 } else { 0 },
                        if suspends { 4 } else { 0 },
                    );
                }
                // The other reachable bodies are pure: a union closed over the
                // program is exactly this implementation, across every effect,
                // not just waiting.
                for effect in effects {
                    let expected = implementation["result"]["effects"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|e| e["effect"] == effect["effect"])
                        .unwrap();
                    assert_eq!(
                        effect["state"], expected["state"],
                        "{kind}/{imported}/{suspends}: {value}"
                    );
                    if !suspends {
                        assert_eq!(effect["state"], "none", "{value}");
                    }
                }
                let suspension = effects.iter().find(|e| e["effect"] == 4).unwrap();
                assert_eq!(
                    suspension["state"],
                    if suspends { "may" } else { "none" },
                    "{value}"
                );
                if suspends {
                    assert_eq!(&suspension["witness"]["function"], id, "{value}");
                    let evidence = value["result"]["effect_evidence"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|e| e["effect"] == 4 && &e["via_function"] == id)
                        .unwrap();
                    assert_eq!(
                        evidence["call_chain"],
                        serde_json::json!([value["result"]["selected"]["id"], id]),
                        "{value}"
                    );
                    let location = &evidence["witness"]["cause"]["location"];
                    let path = location["path"].as_str().unwrap();
                    let source = fs::read_to_string(f.0.join(path)).unwrap();
                    let start = location["start"].as_u64().unwrap() as usize;
                    let end = location["end"].as_u64().unwrap() as usize;
                    assert!(source[start..end].starts_with("sleep"), "{value}");
                    assert_ne!(evidence["task_relationship"]["kind"], "spawn", "{value}");
                    let method = selector.replace("invoke", "Worker::work");
                    let references = f.json(&["refs", &method, "--all"], 0);
                    assert!(
                        references["result"]["references"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|reference| {
                                let location = &reference["location"];
                                let path = location["path"].as_str().unwrap();
                                let source = fs::read_to_string(f.0.join(path)).unwrap();
                                let start = location["start"].as_u64().unwrap() as usize;
                                let end = location["end"].as_u64().unwrap() as usize;
                                reference["role"] == "call" && &source[start..end] == "work"
                            }),
                        "{references}"
                    );
                    assert!(location["line"].is_number() && location["column"].is_number());
                }
                let impact = f.json(&["impact", &selector], 0);
                let node = impact["result"]["impact"]["nodes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|n| n["selector"] == selector)
                    .unwrap();
                assert_eq!(node["effects"], value["result"]["effects"], "{impact}");
            }
        }
    }
}

#[test]
fn dispatch_effects_keep_local_panics_and_unresolved_calls() {
    let f = Fixture::new();
    fs::write(f.0.join("src/api.wi"), "module api; pub interface Worker { fn work(self) -> i64; } pub fn invoke(w: Worker, n: i64) -> i64 { w.work(); return 10 / n; } pub fn relay(w: Worker, n: i64) -> i64 { return invoke(w, n); }\n").unwrap();
    fs::write(f.0.join("src/main.wi"), "import api; class Pure implements api::Worker { pub fn work(self) -> i64 { return 0; } } fn mixed(w: api::Worker, f: fn() -> i64) -> i64 { w.work(); return f(); } fn main() {}\n").unwrap();
    for selector in ["api::invoke", "api::relay"] {
        let value = f.json(&["effects", selector, "--explain"], 0);
        // Closing dispatch preserves the division's existing concrete proof.
        assert_current_dispatch(&value, 32, 0);
    }
    let value = f.json(&["effects", "main::mixed"], 1);
    for effect in value["result"]["effects"].as_array().unwrap() {
        assert_eq!(effect["state"], "unknown", "{value}");
        let reason = effect["unknown_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["code"] == "indirect-call")
            .unwrap();
        // An unbounded function parameter is a named indirect site; the
        // flow fallback explains why no candidate bucket applies.
        assert_eq!(reason["callee"], "f", "{value}");
        assert_eq!(
            reason["fallback"],
            serde_json::json!(["function-flow-unresolved-source"]),
            "{value}"
        );
        assert_eq!(reason["location"]["path"], "src/main.wi");
        assert!(reason["location"]["line"].is_number() && reason["location"]["column"].is_number());
    }
}

#[test]
fn dispatch_effects_generic_imports_keep_distinct_interface_keys() {
    let f = Fixture::new();
    for (module, ty) in [("api", "i64"), ("alternate", "bool")] {
        fs::write(f.0.join(format!("src/{module}.wi")), format!("module {module}; pub interface Worker<T> {{ fn work(self) -> void; }} pub fn invoke(w: Worker<{ty}>) -> void {{ w.work(); }}\n")).unwrap();
    }
    fs::write(f.0.join("src/main.wi"), "import api; import alternate; class Both implements api::Worker<i64>, alternate::Worker<bool> { pub fn work(self) {} } class Wrong implements alternate::Worker<i64> { pub fn work(self) { sleep(0); } } class Other implements api::Worker<bool> { pub fn work(self) { sleep(0); } } fn main() {}\n").unwrap();
    for selector in ["api::invoke", "alternate::invoke"] {
        let value = f.json(&["effects", selector, "--explain"], 0);
        assert_current_dispatch(&value, 0, 0);
        // The suspending classes implement the other instantiations.
        assert_eq!(value["result"]["bounds"]["runtime"], 0, "{value}");
    }
}

#[test]
fn output_effects_resolved_forms_keep_call_site_evidence() {
    use willow_compiler::semantic::effects::RuntimeEffects as E;
    for (imports, operation) in [
        ("", "print"),
        ("", "println"),
        ("", "std::io::print"),
        ("", "std::io::println"),
        ("import std::io as out;", "out::print"),
        ("import std::io as out;", "out::println"),
        ("import std::io::print;", "print"),
        ("import std::io::println;", "println"),
        ("import std::io::print as write;", "write"),
        ("import std::io::println as line;", "line"),
        ("import std::io::print as println;", "println"),
        ("import std::io::println as print;", "print"),
    ] {
        for context in ["direct", "suspending", "lambda", "loop", "spawn"] {
            let call = format!("{operation}(1)");
            let body = match context {
                "direct" => format!("{call};"),
                "suspending" => format!("yield(); {call};"),
                "lambda" => format!("let emit = || {{ {call}; }}; emit();"),
                "loop" => format!("for n in 0..2 {{ {call}; }}"),
                "spawn" => format!("(spawn {call}).join();"),
                _ => unreachable!(),
            };
            let source = format!(
                "{imports}\nfn emit() {{ {body} }}\nfn main() {{ (spawn emit()).join(); }}\n"
            );
            let f = Fixture::new();
            fs::write(f.0.join("src/main.wi"), &source).unwrap();
            for source_mode in [false, true] {
                // Query the lambda body itself: function-value callers retain
                // their deliberately conservative indirect-call state.
                let selector = if context == "lambda" {
                    let start = source.find("||").unwrap();
                    let column = start - source[..start].rfind('\n').unwrap();
                    format!(
                        "{}:2:{column}",
                        if source_mode {
                            "main.wi"
                        } else {
                            "src/main.wi"
                        }
                    )
                } else {
                    "main::emit".into()
                };
                let mut args = vec!["effects", &selector, "--explain"];
                if source_mode {
                    args.extend(["--source", "src/main.wi"]);
                }
                let value = f.json(&args, 0);
                let result = &value["result"];
                assert_eq!(result["status"], "ok", "{source}: {value}");
                assert!(!value.to_string().contains("missing-witness"), "{value}");
                for effect in [E::MAY_IO, E::MAY_BLOCK] {
                    let state = result["effects"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|e| e["effect"] == effect.bits())
                        .unwrap();
                    assert_eq!(state["state"], "may", "{source}: {value}");
                    assert_eq!(state["unknown_reasons"], serde_json::json!([]), "{value}");
                    let witness = &state["witness"];
                    assert_eq!(witness["operation"], "print", "{source}: {value}");
                    let location = &witness["location"];
                    assert_eq!(
                        location["path"],
                        if source_mode {
                            "main.wi"
                        } else {
                            "src/main.wi"
                        }
                    );
                    assert_eq!(
                        location["start"],
                        source.find(&call).unwrap(),
                        "{source}: {value}"
                    );
                    assert_eq!(location["line"], 2, "{value}");
                    let evidence = result["effect_evidence"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|e| e["effect"] == effect.bits())
                        .unwrap();
                    assert!(evidence["via_function"].is_string(), "{value}");
                    assert_eq!(
                        evidence["witness"]["cause"]["location"], *location,
                        "{value}"
                    );
                }
                let output = f.run(&args);
                assert!(output.status.success());
                let text = String::from_utf8(output.stdout).unwrap();
                assert!(
                    text.contains("may-io: may") && text.contains("may-block: may"),
                    "{text}"
                );
                assert!(!text.contains("missing-witness"), "{text}");
                args[0] = "impact";
                let impact = f.json(&args, 0);
                let node = impact["result"]["impact"]["nodes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|node| node["distance"] == 0)
                    .unwrap();
                assert_eq!(node["effects"], result["effects"], "{source}: {impact}");
            }
        }
    }
}

#[test]
fn output_effects_call_chain_and_quiet_functions() {
    use willow_compiler::semantic::effects::RuntimeEffects as E;
    let f = Fixture::new();
    let source = include_str!("../example/output_effects.wi");
    fs::write(f.0.join("src/main.wi"), source).unwrap();
    let mut ids = Vec::new();
    for name in ["leaf", "middle", "relay"] {
        let value = f.json(&["effects", name, "--explain"], 0);
        ids.insert(0, value["result"]["selected"]["id"].clone());
        for bit in [E::MAY_IO, E::MAY_BLOCK] {
            let evidence = value["result"]["effect_evidence"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["effect"] == bit.bits())
                .unwrap();
            assert_eq!(evidence["call_chain"], serde_json::json!(ids), "{value}");
            assert_eq!(evidence["via_function"], *ids.last().unwrap(), "{value}");
            assert_eq!(
                evidence["witness"]["cause"]["location"]["start"],
                source.find("std::io::println(1)").unwrap(),
                "{value}"
            );
        }
    }
    let value = f.json(&["effects", "quiet"], 0);
    assert_eq!(value["result"]["bounds"]["runtime"], 0, "{value}");
    let output = f.run(&["effects", "quiet"]);
    assert!(!String::from_utf8(output.stdout).unwrap().contains("may-io"));
    for source in [
        "fn print(n: i64) {} fn main() { print(1); }",
        "fn println(n: i64) {} fn main() { println(1); }",
        "fn quiet(n: i64) {} fn main() { let println = quiet; println(1); }",
        "import std::io::println as line; fn quiet(n: i64) {} fn main() { let line = quiet; line(1); }",
        "class Writer { pub static fn println(n: i64) {} } fn main() { Writer::println(1); }",
    ] {
        fs::write(f.0.join("src/main.wi"), source).unwrap();
        let value = f.json(&["effects", "main::main"], 0);
        for bit in [E::MAY_IO, E::MAY_BLOCK] {
            let state = value["result"]["effects"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["effect"] == bit.bits())
                .unwrap();
            assert_eq!(state["state"], "none", "{source}: {value}");
        }
    }
}

#[test]
fn multi_output_effects_witness_at_call_and_display_panic() {
    use willow_compiler::semantic::effects::RuntimeEffects as E;
    let fixture = Fixture::new();
    for (declaration, call) in [
        ("", "println()"),
        ("", "std::io::println(1, true, 2.0)"),
        ("import std::io::print as emit;", "emit(1, 2)"),
        (
            "class Record { pub fn to_string(self) -> String { panic(\"display\"); } }",
            "println(1, new Record(), 2)",
        ),
    ] {
        let source = format!("{declaration}\nfn show() {{ {call}; }} fn main() {{ show(); }}");
        fs::write(fixture.0.join("src/main.wi"), &source).unwrap();
        let value = fixture.json(&["effects", "main::show", "--explain"], 0);
        let effects = value["result"]["effects"].as_array().unwrap();
        let io = effects
            .iter()
            .find(|e| e["effect"] == E::MAY_IO.bits())
            .unwrap();
        assert_eq!(io["state"], "may", "{value}");
        assert_eq!(
            io["witness"]["location"]["start"],
            source.find(call).unwrap(),
            "{value}"
        );
        if declaration.contains("Record") {
            let panic = effects
                .iter()
                .find(|e| e["effect"] == E::MAY_PANIC.bits())
                .unwrap();
            assert_eq!(panic["state"], "may", "{value}");
        }
    }
}

#[test]
fn effect_consistency_length_generic_recursion_and_explain() {
    use willow_compiler::semantic::effects::RuntimeEffects as E;
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        include_str!("../example/effect_evidence_consistency.wi"),
    )
    .unwrap();
    for name in ["length", "frozen_length", "Bag::n", "count_rec"] {
        for source in [false, true] {
            let selector = format!("main::{name}");
            let mut args = vec!["effects", selector.as_str(), "--explain"];
            if source {
                args.extend(["--source", "src/main.wi"]);
            }
            let value = f.json(&args, 0);
            let result = &value["result"];
            for effect in [E::MAY_ALLOCATE, E::MAY_PANIC] {
                let state = result["effects"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|e| e["effect"] == effect.bits())
                    .unwrap();
                assert_eq!(state["state"], "none", "{name}: {value}");
                assert!(
                    state["unknown_reasons"].as_array().unwrap().is_empty(),
                    "{value}"
                );
                assert!(
                    result["effect_evidence"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|e| e["effect"] != effect.bits()),
                    "{value}"
                );
            }
            assert!(
                !value.to_string().contains("panic-payload-allocation"),
                "{value}"
            );
        }
    }
    for all in [false, true] {
        let mut args = vec!["effects", "main::worker", "--explain"];
        if all {
            args.push("--all");
        }
        let output = f.run(&args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8(output.stdout).unwrap();
        for operation in ["lock", "channel-send"] {
            let sites: Vec<_> = text
                .lines()
                .filter(|line| {
                    line.trim_start().starts_with("may-suspend:")
                        && line.contains(&format!("operation={operation}"))
                })
                .collect();
            assert_eq!(sites.len(), 1, "{operation}: {text}");
            assert!(sites[0].contains("via=main::worker"), "{text}");
        }
    }
    let output = f.run(&["run"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().replace('\r', ""),
        "3\n3\n3\n7\n"
    );
}

#[test]
fn effect_consistency_status_matches_unknown_reasons_in_all_formats() {
    let f = Fixture::new();
    // Function flow is deliberately open at this exported boundary. The
    // available candidate has a real panic witness, plus an indirect reason.
    // A caller supplying that known candidate has a concrete panic witness.
    fs::write(f.0.join("src/main.wi"), "pub fn apply(f: fn(i64) -> i64, x: i64) -> i64 { return f(x); } fn checked(x: i64) -> i64 { return x + 1; } pub fn mixed(f: fn(i64) -> i64, x: i64) -> i64 { return f(x) + 1; } fn relay(x: i64) -> i64 { return apply(checked, x); } fn main() { println(relay(1)); }").unwrap();
    for name in ["apply", "relay", "mixed"] {
        let known = name == "relay";
        let status = if known { "ok" } else { "incomplete" };
        let selector = format!("main::{name}");
        for explain in [false, true] {
            for format in ["json", "ndjson", "human"] {
                let mut args = vec!["effects", selector.as_str(), "--format", format];
                // The concise default omits unknown-reason details.
                args.push(if explain { "--explain" } else { "--verbose" });
                let output = f.run(&args);
                assert_eq!(
                    output.status.code(),
                    Some(i32::from(!known)),
                    "{} {}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                let text = String::from_utf8(output.stdout).unwrap();
                if format == "human" {
                    assert!(
                        text.contains(&format!("effects {selector}: {status}")),
                        "{text}"
                    );
                    assert_eq!(text.contains("Unknown: indirect-call"), !known, "{text}");
                } else {
                    let value: Value = serde_json::from_str(&text).unwrap();
                    assert_eq!(value["result"]["status"], status, "{value}");
                    if name == "mixed" {
                        let panic = value["result"]["effects"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .find(|e| e["effect"] == 32)
                            .unwrap();
                        assert_eq!(panic["state"], "may", "{value}");
                        assert!(
                            !panic["unknown_reasons"].as_array().unwrap().is_empty(),
                            "{value}"
                        );
                    }
                    assert_eq!(
                        value["result"]["effects"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|e| !e["unknown_reasons"].as_array().unwrap().is_empty()),
                        !known,
                        "{value}"
                    );
                }
            }
        }
    }
}

#[test]
fn inherited_selectors_suggest_declarations_across_commands() {
    let f = Fixture::new();
    let source = include_str!("../example/inherited_selectors.wi");
    fs::write(f.0.join("src/main.wi"), source).unwrap();
    for command in [
        "symbol",
        "type",
        "refs",
        "references",
        "effects",
        "impact",
        "rename",
    ] {
        for (owner, method, declaration) in [
            ("Square", "flat", "Shape"),
            ("DeepSquare", "flat", "Shape"),
            ("Child", "value", "Base"),
            ("DeepChild", "value", "Base"),
            ("DeepOverride", "value", "Override"),
        ] {
            let selector = format!("main::{owner}::{method}");
            let mut args = vec![command, &selector];
            if command == "rename" {
                args.extend(["renamed", "--dry-run"]);
            }
            let value = f.json(&args, 1);
            assert_eq!(value["result"]["status"], "unknown", "{value}");
            assert_eq!(
                value["result"]["suggestions"][0],
                format!("main::{declaration}::{method}"),
                "{command} {selector}: {value}"
            );
        }
        for selector in ["main::OwnSquare::flat", "main::Override::value"] {
            let mut args = vec![command, selector];
            if command == "rename" {
                args.extend(["renamed", "--dry-run", "--diff"]);
            }
            let value = f.json(&args, 0);
            let field = if command == "impact" {
                "symbol"
            } else {
                "selected"
            };
            assert_eq!(value["result"][field]["selector"], selector, "{value}");
        }
    }
    assert_eq!(fs::read_to_string(f.0.join("src/main.wi")).unwrap(), source);
}

#[test]
fn inherited_selectors_keep_imports_generics_filters_and_formats() {
    let f = Fixture::new();
    fs::write(f.0.join("src/shapes.wi"), "pub interface Shape<T> { fn flat(self) -> bool { return true; } } pub class Square<T> implements Shape<T> {} pub class Unused<T> implements Shape<T> {} pub interface Plain { fn flat(self) -> bool { return true; } } pub interface More extends Plain {} pub class Other implements More {} pub open class Base { pub open fn value(self) -> i64 { return 1; } }").unwrap();
    fs::write(f.0.join("src/main.wi"), "import shapes; import shapes::Base as Parent; class Child extends Parent {} fn main() { println(new shapes::Square<i64>().flat()); println(new Child().value()); }").unwrap();
    for (selector, expected) in [
        ("shapes::Square::flat", "shapes::Shape::flat"),
        ("Square::flat", "shapes::Shape::flat"),
        ("shapes::Unused::flat", "shapes::Shape::flat"),
        ("shapes::Other::flat", "shapes::Plain::flat"),
        ("shapes.Square.flat", "shapes::Shape::flat"),
        ("main::Child::value", "shapes::Base::value"),
        ("Child::value", "shapes::Base::value"),
    ] {
        for command in ["symbol", "type", "refs", "effects", "impact", "rename"] {
            for source in [false, true] {
                let mut args = vec![command, selector];
                if command == "rename" {
                    args.extend(["renamed", "--dry-run"]);
                }
                if source {
                    args.extend(["--source", "src/main.wi"]);
                }
                let value = f.json(&args, 1);
                assert_eq!(
                    value["result"]["suggestions"][0], expected,
                    "{args:?}: {value}"
                );
            }
        }
    }
    for format in ["human", "ndjson"] {
        let output = f.run(&["symbol", "Child::value", "--format", format]);
        assert_eq!(output.status.code(), Some(1));
        assert!(
            String::from_utf8(output.stdout)
                .unwrap()
                .contains("shapes::Base::value")
        );
    }
    let filtered = f.json(&["symbol", "Child::value", "--kind", "field"], 1);
    assert_eq!(filtered["result"]["suggestions"], serde_json::json!([]));
    let filtered = f.json(&["symbol", "Child::value", "--module", "main"], 1);
    assert!(
        !filtered["result"]["suggestions"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("shapes::Base::value"))
    );
    // An unknown inherited name must also leave source untouched on apply.
    let before = fs::read_to_string(f.0.join("src/main.wi")).unwrap();
    f.json(&["rename", "Child::value", "renamed"], 1);
    assert_eq!(fs::read_to_string(f.0.join("src/main.wi")).unwrap(), before);
}

#[test]
fn renamed_owner_local_suggestions_cover_methods_functions_and_middle_typos() {
    let f = Fixture::new();
    fs::write(f.0.join("src/main.wi"), "class Activity { pub fn pick(self, input: i64) -> i64 { let a = input; return a; } } fn search(input: i64) -> i64 { let result = input; return result; } fn main() {}\n").unwrap();
    f.json(&["rename", "main::Activity::pick", "choose"], 0);
    f.json(&["rename", "main::search", "evaluate"], 0);
    // Candidate discovery must also work without a local rename journal.
    fs::remove_dir_all(f.0.join(".willow-edits")).unwrap();
    for (stale, expected) in [
        ("main::Activity::pick::a", "main::Activity::choose::a"),
        ("Activity::pick::a", "main::Activity::choose::a"),
        (
            "main::Activity::pick::input",
            "main::Activity::choose::input",
        ),
        ("main::search::result", "main::evaluate::result"),
        ("main::search::input", "main::evaluate::input"),
        ("main::Activity::chose::a", "main::Activity::choose::a"),
        ("main::Actvity::choose::a", "main::Activity::choose::a"),
        ("main::evalaute::result", "main::evaluate::result"),
    ] {
        for command in ["symbol", "refs", "type"] {
            let value = f.json(&[command, stale], 1);
            assert_eq!(value["status"], "unknown", "{value}");
            assert_eq!(
                value["result"]["suggestions"][0], expected,
                "{stale}: {value}"
            );
        }
        f.json(&["symbol", expected], 0);
    }
    let human = f.run(&["symbol", "main::Activity::pick::a"]);
    assert_eq!(human.status.code(), Some(1));
    assert!(
        String::from_utf8(human.stdout)
            .unwrap()
            .contains("main::Activity::choose::a")
    );
}

#[test]
fn renamed_owner_local_suggestions_are_ranked_bounded_and_filtered() {
    let f = Fixture::new();
    let methods: String = [
        "choose", "evaluate", "inspect", "collect", "execute", "decide", "picks",
    ]
    .into_iter()
    .map(|name| format!("pub fn {name}(self) -> i64 {{ let a = 1; return a; }}\n"))
    .collect();
    fs::write(f.0.join("src/main.wi"), format!("import order; class Activity {{ {methods} }} class Elsewhere {{ pub fn choose(self) {{ let a = 1; }} }} fn main() {{}}\n")).unwrap();
    fs::write(
        f.0.join("src/order.wi"),
        "module order; pub class Activity { pub fn choose(self) { let a = 1; } }\n",
    )
    .unwrap();
    let expected = serde_json::json!([
        "main::Activity::picks::a",
        "main::Activity::choose::a",
        "main::Activity::evaluate::a",
        "main::Activity::inspect::a",
        "main::Activity::collect::a"
    ]);
    for _ in 0..2 {
        let value = f.json(&["symbol", "main::Activity::pick::a"], 1);
        assert_eq!(value["result"]["suggestions"], expected, "{value}");
    }
    for filter in [
        ["--kind", "method"],
        ["--module", "order"],
        ["--package", "missing"],
    ] {
        let value = f.json(
            &["symbol", "main::Activity::pick::a", filter[0], filter[1]],
            1,
        );
        assert_eq!(
            value["result"]["suggestions"],
            serde_json::json!([]),
            "{value}"
        );
    }
    let value = f.json(
        &["symbol", "main::Activity::pick::a", "--kind", "binding"],
        1,
    );
    assert_eq!(value["result"]["suggestions"], expected, "{value}");
}

#[test]
fn renamed_owner_local_suggestions_keep_shadowed_locals_resolvable() {
    let f = Fixture::new();
    fs::write(f.0.join("src/main.wi"), "fn choose(input: i64) -> i64 {\n    let a = input;\n    if input > 0 { let a = input + 1; return a; }\n    return a;\n}\nfn main() {}\n").unwrap();
    let value = f.json(&["symbol", "main::pick::a"], 1);
    let suggestions = value["result"]["suggestions"].as_array().unwrap();
    assert_eq!(suggestions.len(), 2, "{value}");
    for suggestion in suggestions {
        let label = suggestion.as_str().unwrap();
        assert!(label.starts_with("src/main.wi:"), "{value}");
        assert!(!label.contains('@'), "{value}");
        f.json(&["symbol", label], 0);
    }
}

#[test]
fn renamed_owner_local_suggestions_do_not_borrow_from_existing_empty_scopes() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        "fn pick() {} fn choose() { let a = 1; } fn main() {}\n",
    )
    .unwrap();
    for filter in [vec![], vec!["--kind", "binding"]] {
        let mut args = vec!["symbol", "main::pick::a"];
        args.extend(filter);
        let value = f.json(&args, 1);
        assert_eq!(
            value["result"]["suggestions"],
            serde_json::json!([]),
            "{value}"
        );
    }
}

#[test]
fn method_call_forms_cover_declarations_tokens_inheritance_and_formats() {
    let f = Fixture::new();
    let source = include_str!("../example/semantic_static_methods.wi");
    fs::write(f.0.join("src/main.wi"), source).unwrap();
    // Six declarations and eight call tokens, each through both commands and
    // all three formats: static/instance, generic, contract/default, inherited.
    let cases = [
        ("fn build", 3, "Base::build", true),
        ("pub fn name", 7, "Base::name", false),
        ("fn name(self)", 3, "Named::name", false),
        ("fn default_value", 3, "Named::default_value", false),
        ("fn echo", 3, "Box::echo", true),
        ("fn value", 3, "Box::value", false),
        ("Base::build(1)", 6, "Base::build", true),
        ("Child::build(4)", 7, "Base::build", true),
        ("Child().name", 8, "Base::name", false),
        ("named.name", 6, "Named::name", false),
        ("named.default_value", 6, "Named::default_value", false),
        ("Child().default_value", 8, "Named::default_value", false),
        ("Box<i64>::echo", 10, "Box::echo", true),
        ("Box<i64>().value", 11, "Box::value", false),
    ];
    for (needle, offset, method, is_static) in cases {
        let byte = source.find(needle).unwrap() + offset;
        let prefix = &source[..byte];
        let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
        let column = prefix.rsplit('\n').next().unwrap().chars().count() + 1;
        let position = format!("src/main.wi:{line}:{column}");
        let qualified = format!("main::{method}");
        let expected = if is_static {
            qualified.clone()
        } else {
            format!("receiver.{}", method.rsplit("::").next().unwrap())
        };
        for selector in [&qualified, &position] {
            for command in ["symbol", "type"] {
                for format in ["human", "json", "ndjson"] {
                    let output = f.run(&[command, selector, "--format", format]);
                    let text = String::from_utf8(output.stdout).unwrap();
                    assert!(
                        output.status.success(),
                        "{command} {selector} {format}: {text}\n{}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                    if format == "human" {
                        let kind = if is_static { "static method" } else { "method" };
                        assert!(
                            text.contains(&format!("Symbol: {qualified} ({kind})")),
                            "{text}"
                        );
                        assert!(text.contains(&format!("Call: {expected}(...)")), "{text}");
                        assert!(text.contains("Type: fn"), "{text}");
                    } else {
                        let value: Value = serde_json::from_str(&text).unwrap();
                        let selected = &value["result"]["selected"];
                        assert_eq!(
                            selected["is_static"], is_static,
                            "{command} {selector}: {text}"
                        );
                        assert_eq!(selected["call_form"], expected, "{text}");
                        assert_eq!(selected["kind"], "method", "{text}");
                        assert_eq!(selected["selector"], qualified, "{text}");
                        if command == "type" && selector == &position && needle.contains("Box<i64>")
                        {
                            assert_eq!(value["result"]["type_display"], "fn(i64) -> i64", "{text}");
                        }
                    }
                }
            }
        }
    }
    // A call expression has its result type, not the method's invocation metadata.
    let byte = source.find("Base::build(1)").unwrap() + "Base::build".len();
    let prefix = &source[..byte];
    let position = format!(
        "src/main.wi:{}:{}",
        prefix.bytes().filter(|&b| b == b'\n').count() + 1,
        prefix.rsplit('\n').next().unwrap().len() + 1
    );
    let value = f.json(&["type", &position], 0);
    assert_eq!(value["result"]["type_display"], "i64", "{value}");
    assert!(value["result"].get("selected").is_none(), "{value}");
    for command in ["symbol", "type"] {
        let value = f.json(&[command, "plain"], 0);
        assert!(
            value["result"]["selected"].get("is_static").is_none(),
            "{value}"
        );
        assert!(
            value["result"]["selected"].get("call_form").is_none(),
            "{value}"
        );
    }
}

#[test]
fn method_call_forms_preserve_imports_filters_and_ambiguity() {
    let f = Fixture::new();
    fs::write(f.0.join("src/model.wi"), "pub open class Base { pub static fn build(n: i64) -> i64 { return n; } pub fn read(self) -> i64 { return 2; } } pub class Child extends Base {} pub class Other { pub fn build(self, n: i64) -> i64 { return n; } }").unwrap();
    fs::write(f.0.join("src/main.wi"), "import model; import model::Child as Derived; fn main() { println(Derived::build(1)); println(new model::Child().read()); }").unwrap();
    for command in ["symbol", "type"] {
        for standalone in [false, true] {
            for (selector, is_static, call) in [
                ("model::Base::build", true, "model::Base::build"),
                ("model::Base::read", false, "receiver.read"),
                ("model::Other::build", false, "receiver.build"),
            ] {
                let mut args = vec![command, selector, "--kind", "method"];
                if standalone {
                    args.extend(["--source", "src/main.wi"]);
                }
                let value = f.json(&args, 0);
                assert_eq!(
                    value["result"]["selected"]["is_static"], is_static,
                    "{value}"
                );
                assert_eq!(value["result"]["selected"]["call_form"], call, "{value}");
            }
        }
        let value = f.json(&[command, "build"], 1);
        let candidates = value["result"]["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 2, "{value}");
        assert!(
            candidates
                .iter()
                .any(|c| c["is_static"] == true && c["call_form"] == "model::Base::build"),
            "{value}"
        );
        assert!(
            candidates
                .iter()
                .any(|c| c["is_static"] == false && c["call_form"] == "receiver.build"),
            "{value}"
        );
        let value = f.json(&[command, "model::Child::build"], 1);
        assert_eq!(
            value["result"]["suggestions"][0], "model::Base::build",
            "{value}"
        );
        let output = f.run(&[command, "build"]);
        let text = String::from_utf8(output.stdout).unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(
            text.contains("model::Base::build (static method)"),
            "{text}"
        );
        assert!(text.contains("model::Other::build (method)"), "{text}");
    }
    let value = f.json(
        &["rename", "model::Child", "Leaf", "--dry-run", "--diff"],
        0,
    );
    let text = value.to_string();
    assert!(text.contains("Leaf"), "{text}");
    // The receiver type token names the child, even when the body belongs to Base.
    let source = fs::read_to_string(f.0.join("src/main.wi")).unwrap();
    let column = source.find("Derived::build").unwrap() + 1;
    let value = f.json(&["symbol", &format!("src/main.wi:1:{column}")], 0);
    assert_eq!(
        value["result"]["selected"]["selector"], "model::Child",
        "{value}"
    );
    let output = f.run(&["run"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "1\n2\n");
}

#[test]
fn method_call_forms_scale_with_calls_without_inherited_body_copies() {
    use willow_compiler::{
        CompilerOptions, CompilerSession,
        ai::direct::{DirectCommand, DirectSession, SelectorFilter},
        diagnostics::HumanEmitter,
    };
    let f = Fixture::new();
    let path = f.0.join("src/main.wi");
    for n in [8, 32, 128] {
        for fanout in [false, true] {
            let mut source =
                String::from("open class C0 { pub static fn value() -> i64 { return 1; } }\n");
            for i in 1..n {
                source.push_str(&format!(
                    "open class C{i} extends C{} {{}}\n",
                    if fanout { 0 } else { i - 1 }
                ));
            }
            source.push_str("fn main() {\n");
            for i in 0..n {
                source.push_str(&format!("    println(C{i}::value());\n"));
            }
            source.push_str("}\n");
            fs::write(&path, source).unwrap();
            let snapshot =
                CompilerSession::new(path.to_str().unwrap(), "", &CompilerOptions::debug(), None)
                    .analysis_with_emitter(&mut HumanEmitter)
                    .unwrap();
            let bodies = snapshot
                .functions
                .iter()
                .filter(|f| f.name.ends_with("::value"))
                .count();
            assert_eq!(bodies, 1);
            let mut session = DirectSession::new(snapshot).unwrap();
            let mut metadata_bytes = 0;
            for i in 0..n {
                let selector = format!(
                    "{}:{}:{}",
                    path.display(),
                    n + 2 + i,
                    16 + i.to_string().len()
                );
                let result = session
                    .query_typed(
                        DirectCommand::Type,
                        &selector,
                        &SelectorFilter::default(),
                        false,
                    )
                    .unwrap();
                let selected = result.selected.unwrap();
                assert_eq!(selected.is_static, Some(true));
                assert_eq!(selected.call_form.as_deref(), Some("main::C0::value"));
                metadata_bytes += selected.call_form.unwrap().len();
            }
            assert_eq!(metadata_bytes, n * "main::C0::value".len());
            println!(
                "method presentation: classes={n} fanout={fanout} calls={n} bodies={bodies} call_form_bytes={metadata_bytes}"
            );
        }
    }
}

#[test]
fn transcendental_cli_symbol_type_and_effects() {
    let f = Fixture::new();
    let ops = [
        "sin", "cos", "tan", "asin", "acos", "atan", "atan2", "exp", "ln", "log2", "log10", "sinh",
        "cosh", "tanh",
    ];
    let mut source = String::new();
    let mut selectors = Vec::new();
    for (line, op) in ops.iter().enumerate() {
        let args = if *op == "atan2" { "x, x" } else { "x" };
        let declaration = format!("fn probe_{op}(x: f64) -> f64 {{ return f64::{op}({args}); }}");
        let column = declaration.find(&format!("::{op}")).unwrap() + 3;
        selectors.push(format!("main.wi:{}:{column}", line + 1));
        source.push_str(&declaration);
        source.push('\n');
    }
    source.push_str("fn main() {}\n");
    fs::write(f.0.join("src/main.wi"), source).unwrap();
    for (op, selector) in ops.iter().zip(selectors) {
        let expected = if *op == "atan2" {
            "fn(f64, f64) -> f64"
        } else {
            "fn(f64) -> f64"
        };
        for command in ["symbol", "type"] {
            let output = f.run(&[command, "--source", "src/main.wi", &selector]);
            assert!(output.status.success(), "{op}: {output:?}");
            let text = String::from_utf8(output.stdout).unwrap();
            let expected_line = if command == "symbol" {
                format!("Symbol: {op} (builtin-function)\n")
            } else {
                format!("Type: {expected}\n")
            };
            assert!(text.contains(&expected_line), "{op}: {text}");
        }
        let value = f.json(
            &["effects", "--source", "src/main.wi", &format!("probe_{op}")],
            0,
        );
        assert_eq!(value["result"]["bounds"]["runtime"], 0, "{op}: {value}");
        for effect in value["result"]["effects"].as_array().unwrap() {
            assert_eq!(effect["state"], "none", "{op}: {effect}");
        }
    }
}

#[test]
fn builtin_allocation_paths_filter_capture_and_preserve_locations() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        include_str!("../example/builtin_allocation_paths.wi"),
    )
    .unwrap();
    for (name, count) in [("scalar", 0), ("allocating", 6), ("mixed", 6), ("relay", 6)] {
        for explain in [false, true] {
            let mut args = vec!["effects", "--source", "src/main.wi", name];
            if explain {
                args.push("--explain");
            }
            let value = f.json(&args, 0);
            let paths: Vec<_> = value["result"]["effect_evidence"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|fact| fact.get("paths"))
                .collect();
            assert_eq!(paths.len(), count, "{name}: {value}");
            let mut human_args = args.clone();
            if !explain {
                human_args.push("--explain");
            }
            let output = f.run(&human_args);
            assert!(output.status.success(), "{output:?}");
            let text = String::from_utf8(output.stdout).unwrap();
            assert_eq!(
                text.contains("Builtin allocation paths"),
                count > 0,
                "{text}"
            );
            assert!(
                !text.contains("normal may-allocate: none; panic may-allocate: none"),
                "{text}"
            );
            if count == 0 {
                assert!(
                    value["result"].get("builtin_path_count").is_none(),
                    "{value}"
                );
                continue;
            }
            assert_eq!(
                value["result"]["builtin_path_count"],
                serde_json::json!({"total":6,"shown":6,"omitted":0})
            );
            for operation in [
                "String.substring",
                "String.split",
                "String.trim",
                "i64::parse",
                "format",
                "String.concat",
            ] {
                let path = paths
                    .iter()
                    .find(|p| p["operation"] == operation)
                    .unwrap_or_else(|| panic!("{operation}: {value}"));
                assert_eq!(path["normal"]["may_allocate"], "may", "{path}");
                assert_eq!(path["location"]["path"], "main.wi", "{path}");
                let line = path["location"]["line"].as_u64().unwrap();
                let column = path["location"]["column"].as_u64().unwrap();
                assert!(line > 0 && column > 0, "{path}");
                assert!(
                    text.contains(&format!("{operation} at main.wi:{line}:{column}:")),
                    "{text}"
                );
            }
        }
    }
    for explain in [false, true] {
        let mut args = vec!["effects", "--source", "src/main.wi", "scalar", "--verbose"];
        if explain {
            args.push("--explain");
        }
        let value = f.json(&args, 0);
        assert_eq!(value["result"]["builtin_path_count"]["total"], 5);
        let output = f.run(&args);
        assert!(output.status.success());
        assert!(
            String::from_utf8(output.stdout)
                .unwrap()
                .contains("String.len at")
        );
    }
}

#[test]
fn builtin_allocation_paths_cover_aliases_and_panic_only_operations() {
    let f = Fixture::new();
    let cases = [
        ("slice", "s.slice(0, 1)", "String.slice", "may", "may"),
        (
            "trim_start",
            "s.trim_start()",
            "String.trim_start",
            "may",
            "none",
        ),
        ("trim_end", "s.trim_end()", "String.trim_end", "may", "none"),
        ("replace", "s.replace(s, s)", "String.replace", "may", "may"),
        ("lower", "s.to_lower()", "String.to_lower", "may", "none"),
        ("upper", "s.to_upper()", "String.to_upper", "may", "none"),
        ("repeat", "s.repeat(2)", "String.repeat", "may", "may"),
        ("float_parse", "f64::parse(s)", "f64::parse", "may", "none"),
        ("byte", "s.byte_at(0)", "String.byte_at", "none", "may"),
        ("absolute", "i64::abs(-3)", "i64::abs", "none", "may"),
        (
            "int_clamp",
            "i64::clamp(3,0,9)",
            "i64::clamp",
            "none",
            "may",
        ),
        (
            "float_clamp",
            "f64::clamp(3.0,0.0,9.0)",
            "f64::clamp",
            "none",
            "may",
        ),
        (
            "identity",
            "s.to_string()",
            "String.to_string",
            "none",
            "none",
        ),
        (
            "scalar_parse",
            "s.parse_i64()",
            "String.parse_i64",
            "none",
            "none",
        ),
    ];
    let mut source = String::new();
    for (name, expression, ..) in cases {
        source.push_str(&format!("fn {name}(s: String) {{ {expression}; }}\n"));
    }
    source.push_str("fn main() {}\n");
    fs::write(f.0.join("src/main.wi"), source).unwrap();
    for (name, _, operation, normal, panic) in cases {
        let value = f.json(&["effects", "--source", "src/main.wi", name], 0);
        let paths: Vec<_> = value["result"]["effect_evidence"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|fact| fact.get("paths"))
            .collect();
        if normal == "none" && panic == "none" {
            assert!(paths.is_empty(), "{value}");
        } else {
            assert_eq!(paths.len(), 1, "{value}");
            assert_eq!(paths[0]["operation"], operation, "{value}");
            assert_eq!(paths[0]["normal"]["may_allocate"], normal, "{value}");
            assert_eq!(paths[0]["panic"]["may_allocate"], panic, "{value}");
        }
    }
    // A source declaration called format must never be classified as the builtin.
    fs::write(
        f.0.join("src/main.wi"),
        r#"fn format(s: String) -> String { return s; } fn main() { format("x"); }"#,
    )
    .unwrap();
    let value = f.json(
        &["effects", "--source", "src/main.wi", "main", "--verbose"],
        0,
    );
    assert!(value["result"]["builtin_path_count"].is_null(), "{value}");
}

#[test]
fn builtin_allocation_paths_bound_diamond_and_recursive_callee_output() {
    let f = Fixture::new();
    fs::write(f.0.join("src/order.wi"), format!(
        "module order; pub fn leaf(s: String) {{ {} }} pub fn left(s: String) {{ leaf(s); leaf(s); }} pub fn right(s: String) {{ leaf(s); }} pub fn root(s: String) {{ left(s); right(s); root(s); }}",
        "s.trim();".repeat(64)
    )).unwrap();
    fs::write(
        f.0.join("src/main.wi"),
        "import order; fn relay(s: String) { order::root(s); } fn main() {}",
    )
    .unwrap();
    for all in [false, true] {
        for explain in [false, true] {
            let mut args = vec!["effects", "main::relay"];
            if all {
                args.push("--all");
            }
            if explain {
                args.push("--explain");
            }
            let value = f.json(&args, 0);
            let paths: Vec<_> = value["result"]["effect_evidence"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|fact| fact.get("paths").is_some())
                .collect();
            let shown = if all { 64 } else { 50 };
            assert_eq!(paths.len(), shown, "{value}");
            assert_eq!(
                value["result"]["builtin_path_count"],
                serde_json::json!({"total":64,"shown":shown,"omitted":64-shown})
            );
            let mut locations = std::collections::HashSet::new();
            for fact in paths {
                assert_eq!(fact["paths"]["operation"], "String.trim");
                assert_eq!(fact["paths"]["location"]["path"], "src/order.wi");
                assert!(locations.insert(fact["paths"]["location"].to_string()));
                assert_eq!(fact["call_chain"].as_array().unwrap().len(), 4, "{fact}");
            }
            let mut human_args = args.clone();
            human_args.push("--verbose");
            let output = f.run(&human_args);
            assert!(output.status.success(), "{output:?}");
            let text = String::from_utf8(output.stdout).unwrap();
            // Compact output groups the same operation's sites on one line.
            assert_eq!(
                text.matches("String.trim at").count(),
                if explain { shown } else { 1 },
                "{text}"
            );
            let sites: usize = text
                .lines()
                .filter(|line| line.trim_start().starts_with("String.trim at"))
                .map(|line| line.matches("src/order.wi:").count())
                .sum();
            assert_eq!(sites, shown, "{text}");
            assert_eq!(
                text.contains("14 builtin paths omitted; use --all"),
                !all,
                "{text}"
            );
        }
    }
}

#[test]
fn inherited_field_selectors_cover_commands_hierarchies_and_collisions() {
    let f = Fixture::new();
    let source = include_str!("../example/inherited_field_selectors.wi");
    fs::write(f.0.join("src/main.wi"), source).unwrap();
    // Seven commands × five hierarchy/spelling perspectives, plus kind collisions.
    for command in [
        "symbol",
        "type",
        "refs",
        "references",
        "impact",
        "rename",
        "effects",
    ] {
        for (selector, expected) in [
            ("main::Mid::count", "main::Root::count"),
            ("main::Leaf::count", "main::Root::count"),
            ("main::Leaf::middle", "main::Mid::middle"),
            ("Sibling::count", "main::Root::count"),
            ("main.Leaf.count", "main::Root::count"),
        ] {
            let mut args = vec![command, selector];
            if command == "rename" {
                args.extend(["changed", "--dry-run"]);
            }
            let value = f.json(&args, 1);
            assert_eq!(value["result"]["status"], "unknown", "{value}");
            assert_eq!(
                value["result"]["suggestions"][0], expected,
                "{args:?}: {value}"
            );
        }
        let mut args = vec![command, "main::Leaf::pair"];
        if command == "rename" {
            args.extend(["changed", "--dry-run"]);
        }
        let value = f.json(&args, 1);
        let candidates = value["result"]["suggestion_candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 2, "{value}");
        for kind in ["field", "method"] {
            assert!(
                candidates
                    .iter()
                    .any(|c| c["selector"] == "main::Root::pair" && c["kind"] == kind),
                "{value}"
            );
            let mut filtered = args.clone();
            filtered.extend(["--kind", kind]);
            let value = f.json(&filtered, 1);
            assert_eq!(
                value["result"]["suggestion_candidates"]
                    .as_array()
                    .unwrap()
                    .len(),
                1,
                "{value}"
            );
            assert_eq!(
                value["result"]["suggestion_candidates"][0]["kind"], kind,
                "{value}"
            );
        }
    }
    for (selector, kind) in [
        ("main::Leaf::own", "field"),
        ("main::Root::count", "field"),
        ("main::Root::pair", "field"),
        ("main::Root::pair", "method"),
    ] {
        let value = f.json(&["symbol", selector, "--kind", kind], 0);
        assert_eq!(value["result"]["selected"]["selector"], selector, "{value}");
        assert_eq!(value["result"]["selected"]["kind"], kind, "{value}");
    }
    let value = f.json(&["symbol", "main::Leaf::pair", "--absolute-paths"], 1);
    for candidate in value["result"]["suggestion_candidates"].as_array().unwrap() {
        assert!(
            std::path::Path::new(candidate["location"]["path"].as_str().unwrap()).is_absolute(),
            "{value}"
        );
    }
    f.json(&["rename", "main::Leaf::count", "changed"], 1);
    assert_eq!(fs::read_to_string(f.0.join("src/main.wi")).unwrap(), source);
    for format in ["human", "ndjson"] {
        let output = f.run(&["symbol", "main::Leaf::pair", "--format", format]);
        assert_eq!(output.status.code(), Some(1));
        let text = String::from_utf8(output.stdout).unwrap();
        for word in ["main::Root::pair", "field", "method"] {
            assert!(text.contains(word), "{text}");
        }
    }
}

#[test]
fn inherited_field_selectors_follow_rename_history_across_commands() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        include_str!("../example/inherited_field_selectors.wi"),
    )
    .unwrap();
    f.json(&["rename", "main::Root::count", "completely_different"], 0);
    for command in ["symbol", "type", "refs", "impact", "rename", "effects"] {
        for selector in ["main::Mid::count", "Leaf::count", "main.Leaf.count"] {
            let mut args = vec![command, selector];
            if command == "rename" {
                args.extend(["changed", "--dry-run"]);
            }
            let value = f.json(&args, 1);
            assert_eq!(
                value["result"]["suggestions"][0], "main::Root::completely_different",
                "{args:?}: {value}"
            );
        }
    }
}

#[test]
fn inherited_field_selectors_respect_imports_visibility_and_filters() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/model.wi"),
        "pub open class Root { pub count: i64; secret: i64; } pub class Local extends Root {}\n",
    )
    .unwrap();
    fs::write(f.0.join("src/main.wi"), "import model; import model::Root as Parent; open class Mid extends Parent {} class Leaf extends Mid {} class Roots extends Parent {} class Box<T> extends model::Root { pub data: T; } fn main() {}\n").unwrap();
    for command in ["symbol", "type", "refs", "impact", "rename", "effects"] {
        for (selector, expected) in [
            ("main::Leaf::count", "model::Root::count"),
            ("Mid::count", "model::Root::count"),
            ("Box::count", "model::Root::count"),
            ("model::Local::secret", "model::Root::secret"),
        ] {
            for source in [false, true] {
                let mut args = vec![command, selector];
                if command == "rename" {
                    args.extend(["changed", "--dry-run"]);
                }
                if source {
                    args.extend(["--source", "src/main.wi"]);
                }
                let value = f.json(&args, 1);
                assert_eq!(
                    value["result"]["suggestions"][0], expected,
                    "{args:?}: {value}"
                );
            }
        }
        for selector in [
            "main::Leaf::secret",
            "Leaf::secret",
            "main.Leaf.secret",
            "main::Roots::secret",
        ] {
            let mut args = vec![command, selector];
            if command == "rename" {
                args.extend(["changed", "--dry-run"]);
            }
            let value = f.json(&args, 1);
            assert!(
                !value.to_string().contains("Root::secret"),
                "{args:?}: {value}"
            );
        }
    }
    for extra in [
        ["--kind", "method"],
        ["--module", "main"],
        ["--package", "missing"],
    ] {
        let value = f.json(&["symbol", "Leaf::count", extra[0], extra[1]], 1);
        assert!(!value.to_string().contains("model::Root::count"), "{value}");
    }
    f.json(&["rename", "model::Root::secret", "secret_replacement"], 0);
    let value = f.json(&["symbol", "main::Leaf::secret"], 1);
    assert!(!value.to_string().contains("secret_replacement"), "{value}");
    let value = f.json(&["symbol", "model::Local::secret"], 1);
    assert_eq!(
        value["result"]["suggestions"][0], "model::Root::secret_replacement",
        "{value}"
    );
}

#[test]
fn inherited_field_selectors_keep_history_inside_the_checked_hierarchy() {
    let f = Fixture::new();
    let source = "open class Root { pub count: i64; } class Leaf extends Root {} open class Other { pub count: i64; } class Stranger extends Other {} fn main() {}\n";
    fs::write(f.0.join("src/main.wi"), source).unwrap();
    f.json(&["rename", "main::Other::count", "unrelated"], 0);
    f.json(&["rename", "main::Root::count", "intermediate"], 0);
    f.json(&["rename", "main::Root::intermediate", "replacement"], 0);
    for (selector, expected) in [
        ("Leaf::count", "main::Root::replacement"),
        ("Leaf::intermediate", "main::Root::replacement"),
        ("Stranger::count", "main::Other::unrelated"),
    ] {
        let value = f.json(&["symbol", selector], 1);
        assert_eq!(value["result"]["suggestions"][0], expected, "{value}");
        let candidates = value["result"]["suggestion_candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 1, "{value}");
        assert_eq!(candidates[0]["selector"], expected, "{value}");
    }
    // An external edit invalidates advisory anchors instead of applying stale history.
    let path = f.0.join("src/main.wi");
    fs::write(
        &path,
        format!("// external edit\n{}", fs::read_to_string(&path).unwrap()),
    )
    .unwrap();
    let value = f.json(&["symbol", "Leaf::count"], 1);
    assert!(
        value["result"]["suggestion_candidates"].is_null(),
        "{value}"
    );
    assert!(
        !value["result"]["suggestions"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("main::Root::replacement")),
        "{value}"
    );
}

#[test]
fn effects_default_example_byte_budgets_and_first_witnesses() {
    for (name, golden_bytes, golden_lines) in [
        ("parallel_benefit", 364, 6),
        ("effect_states", 240, 4),
        ("verify_edit_locations", 287, 4),
    ] {
        let run = |extra: &[&str]| {
            Command::new(env!("CARGO_BIN_EXE_willow"))
                .current_dir(env!("CARGO_MANIFEST_DIR"))
                .args(["effects", "main", "--source", &format!("example/{name}.wi")])
                .args(extra)
                .output()
                .unwrap()
        };
        let output = run(&[]);
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        assert_eq!(text.len(), golden_bytes, "{name}: {text}");
        assert!(text.len() <= 400);
        assert!(text.split_whitespace().count() <= 35);
        let effects: Vec<_> = text
            .lines()
            .filter(|line| line.starts_with("may-"))
            .collect();
        assert_eq!(effects.len(), golden_lines, "{text}");
        assert!(
            effects
                .iter()
                .all(|line| line.contains(" at ") && !line.contains(": none"))
        );
        assert!(!text.contains("Evidence"));
        assert!(!text.contains("operation="));
        assert_eq!(text.as_bytes(), run(&["--all"]).stdout);
        let json = run(&["--format", "json"]);
        let json: Value = serde_json::from_slice(&json.stdout).unwrap();
        assert_eq!(json["result"]["schema"], "willow.effects.v4");
        let present: Vec<_> = json["result"]["effects"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|effect| effect["state"] != "none")
            .collect();
        assert_eq!(present.len(), effects.len());
        for (effect, line) in present.iter().zip(effects) {
            let at = &effect["witness"]["location"];
            assert!(
                line.contains(&format!(
                    "{}:{}:{}",
                    at["path"].as_str().unwrap(),
                    at["line"],
                    at["column"]
                )),
                "{line}: {effect}"
            );
        }
        for flag in ["--explain", "--verbose"] {
            let detailed = run(&[flag]);
            assert!(detailed.status.success());
            let detailed = String::from_utf8(detailed.stdout).unwrap();
            assert!(detailed.len() > text.len());
            assert!(detailed.contains("operation="));
            assert!(detailed.contains(": none"));
        }
    }
}

#[test]
fn effects_short_unknown_output_keeps_uncertainty_and_status() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/main.wi"),
        "fn apply(f: fn(i64) -> i64) -> i64 { return f(1); } fn main() {}\n",
    )
    .unwrap();
    let output = f.run(&["effects", "main::apply"]);
    assert_eq!(output.status.code(), Some(1));
    let text = String::from_utf8(output.stdout).unwrap();
    let result = f.json(&["effects", "main::apply"], 1);
    let states = result["result"]["effects"].as_array().unwrap();
    assert!(states.iter().all(|state| state["state"] == "unknown"));
    assert_eq!(
        text.lines()
            .filter(|line| line.contains(": unknown at src/main.wi:1:45"))
            .count(),
        states.len(),
        "{text}"
    );
    assert!(!text.contains(": none"));
    assert!(!text.contains("operation="));
    assert!(!text.contains("Evidence for"));
    let detailed = f.run(&["effects", "main::apply", "--explain"]);
    assert_eq!(detailed.status.code(), output.status.code());
    assert!(
        String::from_utf8(detailed.stdout)
            .unwrap()
            .contains("Unresolved call `f` at src/main.wi:1:45")
    );
}

#[test]
fn task_loan_cascade_is_shared_by_human_and_json_consumers() {
    let f = Fixture::new();
    fs::write(f.0.join("src/main.wi"), "class Stats { pub count: i64; pub fn record(&mut self) { self.count = self.count + 1; } } fn worker(s: Stats) { println(s.count); } fn main() { let s = new Stats(0); let ws = [spawn worker(s), spawn worker(s), spawn worker(s)]; for w in ws { w.join(); } println(s.count, s.count, s.count); }").unwrap();
    for format in ["human", "ndjson"] {
        let output = if format == "human" {
            f.run(&["check"])
        } else {
            f.run(&["check", "--format", format])
        };
        assert!(!output.status.success());
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(text.contains("Mutex<Stats>"), "{text}");
        if format == "human" {
            assert_eq!(text.matches("error[E2408]").count(), 1, "{text}");
        } else {
            let events: Vec<Value> = serde_json::Deserializer::from_slice(&output.stdout)
                .into_iter()
                .map(Result::unwrap)
                .collect();
            let diagnostics: Vec<_> = events
                .iter()
                .filter(|event| event["code"] == "E2408")
                .collect();
            assert_eq!(diagnostics.len(), 1, "{text}");
            let data = &diagnostics[0]["data"];
            assert!(
                data["helps"][0].as_str().unwrap().contains("Mutex<Stats>"),
                "{text}"
            );
            assert!(data["labels"].as_array().unwrap().len() >= 4, "{text}");
        }
    }
}

#[test]
fn self_type_module_execution_navigation_and_rename() {
    let f = Fixture::new();
    fs::write(
        f.0.join("src/order.wi"),
        "module order;
pub open class Order {
 pub qty: i64;
 pub init(self, qty: i64) { self.qty = qty; }
 pub fn choose(self, x: Self) -> Self { x }
}
",
    )
    .unwrap();
    fs::write(
        f.0.join("src/main.wi"),
        "import order;
fn main() { let a = new order::Order(1); let b = new order::Order(42); println(a.choose(b).qty); }
",
    )
    .unwrap();
    let result = f.json(&["references", "order::Order"], 0);
    let references = result["result"]["references"].as_array().unwrap();
    assert_eq!(
        references
            .iter()
            .filter(|r| r["role"] == "self-type")
            .count(),
        2,
        "{result}"
    );
    let build = f.run(&["build", ".", "-o", "app.exe"]);
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let run = Command::new(f.0.join("app.exe")).output().unwrap();
    assert!(run.status.success(), "{run:?}");
    assert_eq!(String::from_utf8_lossy(&run.stdout), "42\n");
    f.json(&["rename", "order::Order", "Purchase"], 0);
    let source = fs::read_to_string(f.0.join("src/order.wi")).unwrap();
    assert!(source.contains("class Purchase"), "{source}");
    assert!(source.contains("x: Self) -> Self"), "{source}");
    let check = f.run(&["check", "."]);
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
}

#[test]
fn self_type_generic_interface_inheritance_and_negative_controls() {
    let f = Fixture::new();
    let source = r#"
import std::collections::Array;
interface Identity { fn keep(self, x: Self) -> Self { x } }
class Impl implements Identity { pub init(self) {} }
open class Base {
 pub n: i64;
 pub init(self, n: i64) { self.n = n; }
 pub fn keep(self, x: Self) -> Self { x }
}
class Child extends Base { pub init(self, n: i64) { super.init(n); } }
class Pair<A, B> {
 pub a: A; pub b: B;
 pub init(self, a: A, b: B) { self.a = a; self.b = b; }
 pub fn keep<U>(self, x: Self, ignored: U) -> Self { x }
 pub static fn same(x: Self) -> Self { x }
}
fn main() {
 let i: Identity = new Impl();
 let j = i.keep(i);
 let c = new Child(3);
 let b: Base = c.keep(new Base(42));
 let p = new Pair(42, true);
 let q = Pair<i64, bool>::same(p.keep(p, "ok"));
 let nested = new Pair(p, [p]);
 let kept = Pair<Pair<i64, bool>, Array<Pair<i64, bool>>>::same(nested.keep(nested, 0));
 println(b.n + q.a + kept.a.a - 42);
}
"#;
    fs::write(f.0.join("src/main.wi"), source).unwrap();
    let check = f.run(&["check", "."]);
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    let build = f.run(&["build", ".", "-o", "app.exe"]);
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let run = Command::new(f.0.join("app.exe")).output().unwrap();
    assert!(run.status.success(), "{run:?}");
    assert_eq!(String::from_utf8_lossy(&run.stdout), "84\n");
    let explicit = source
        .replacen("x: Self) -> Self", "x: Identity) -> Identity", 1)
        .replacen("x: Self) -> Self", "x: Base) -> Base", 1)
        .replace(
            "x: Self, ignored: U) -> Self",
            "x: Pair<A, B>, ignored: U) -> Pair<A, B>",
        )
        .replace("same(x: Self) -> Self", "same(x: Pair<A, B>) -> Pair<A, B>");
    fs::write(f.0.join("src/main.wi"), explicit).unwrap();
    let build = f.run(&["build", ".", "-o", "explicit.exe"]);
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let run = Command::new(f.0.join("explicit.exe")).output().unwrap();
    assert!(run.status.success(), "{run:?}");
    assert_eq!(String::from_utf8_lossy(&run.stdout), "84\n");
    for bad in [
        source.replace("let b: Base", "let b: Child"),
        source.replace("p.keep(p,", "p.keep(new Pair(true, 42),"),
    ] {
        fs::write(f.0.join("src/main.wi"), bad).unwrap();
        assert!(!f.run(&["check", "."]).status.success());
    }
}

#[test]
fn self_type_generic_alias_navigation_and_rename_at_use() {
    let f = Fixture::new();
    let source = "module order;
pub class Box<T> {
 pub value: T;
 pub init(self, value: T) { self.value = value; }
 pub fn same(self, x: Self) -> Self { x }
}
";
    fs::write(f.0.join("src/order.wi"), source).unwrap();
    fs::write(
        f.0.join("src/main.wi"),
        "import order::Box as Cell;
fn main() { let x = new Cell(42); println(x.same(x).value); }
",
    )
    .unwrap();
    let refs = f.json(&["references", "order::Box"], 0);
    assert_eq!(
        refs["result"]["references"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["role"] == "self-type")
            .count(),
        2,
        "{refs}"
    );
    let col = source.lines().nth(4).unwrap().find("Self").unwrap() + 1;
    let selector = format!("src/order.wi:5:{col}");
    f.json(&["rename", &selector, "Container"], 0);
    let changed = fs::read_to_string(f.0.join("src/order.wi")).unwrap();
    assert!(changed.contains("class Container<T>"), "{changed}");
    assert!(changed.contains("x: Self) -> Self"), "{changed}");
    let check = f.run(&["check", "."]);
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    let parameter_col = changed.lines().nth(1).unwrap().find("<T>").unwrap() + 2;
    let parameter = format!("src/order.wi:2:{parameter_col}");
    let reject = f.run(&["rename", &parameter, "Self", "--dry-run"]);
    assert!(!reject.status.success());
    assert!(
        String::from_utf8_lossy(&reject.stdout).contains("reserved")
            || String::from_utf8_lossy(&reject.stderr).contains("reserved"),
        "{reject:?}"
    );
}
