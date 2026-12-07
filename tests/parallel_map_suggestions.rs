#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

//! Explicit suggestion transactions: proof-bound preparation, cold validation,
//! stale/tamper rejection, and native observation preservation.
use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

struct Fixture(PathBuf);
impl Fixture {
    fn new(source: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "willow-map-suggestions-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        fs::write(root.join("main.wi"), source).unwrap();
        Self(fs::canonicalize(root).unwrap())
    }
    fn run(&self, args: &[&str]) -> Output {
        self.run_workers(args, "1")
    }
    fn run_workers(&self, args: &[&str], workers: &str) -> Output {
        Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(&self.0)
            .env("WILLOW_WORKERS", workers)
            .args(args)
            .output()
            .unwrap()
    }
    fn source(&self) -> String {
        fs::read_to_string(self.0.join("main.wi")).unwrap()
    }
    fn query(&self, selector: &str) -> Value {
        let output = self.run(&[
            "suggest",
            "parallel",
            selector,
            "--source",
            "main.wi",
            "--format",
            "json",
            "--all",
            "--explain",
        ]);
        success(&output);
        serde_json::from_slice(&output.stdout).unwrap()
    }
    fn prepare_output(&self, ids: &[&str], revision: &str) -> Output {
        let mut args = vec![
            "suggest",
            "parallel",
            "--source",
            "main.wi",
            "--format",
            "json",
            "--revision",
            revision,
        ];
        for id in ids {
            args.extend(["--prepare", id]);
        }
        self.run(&args)
    }
    fn prepare(&self, query: &Value, indices: &[usize]) -> String {
        let ids: Vec<_> = indices
            .iter()
            .map(|&i| query["result"]["candidates"][i]["id"].as_str().unwrap())
            .collect();
        let output = self.prepare_output(&ids, query["revision"].as_str().unwrap());
        success(&output);
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["result"]["state"], "prepared");
        result["result"]["transaction"].as_str().unwrap().into()
    }
    fn edit_output(&self, operation: &str, transaction: &str) -> Output {
        self.run(&["edit", operation, "--transaction", transaction])
    }
    fn edit(&self, operation: &str, transaction: &str) -> Value {
        let output = self.edit_output(operation, transaction);
        success(&output);
        protocol_result(&output)
    }
    fn compile_and_observe(&self, name: &str) -> Vec<String> {
        let name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
        success(&self.run(&["build", "main.wi", "-o", &name]));
        ["1", "2", "7"]
            .into_iter()
            .map(|workers| {
                let output = Command::new(self.0.join(&name))
                    .current_dir(&self.0)
                    .env("WILLOW_WORKERS", workers)
                    .output()
                    .unwrap();
                success(&output);
                String::from_utf8(output.stdout)
                    .unwrap()
                    .replace("\r\n", "\n")
            })
            .collect()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn text(output: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}
fn success(output: &Output) {
    assert!(output.status.success(), "{}", text(output));
}
fn rejected(output: &Output, reason: &str) {
    assert!(!output.status.success(), "{}", text(output));
    assert!(
        text(output).contains(reason),
        "expected {reason}: {}",
        text(output)
    );
}
fn protocol_result(output: &Output) -> Value {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|value| value["event"] == "analysis.result")
        .unwrap_or_else(|| panic!("missing analysis.result: {}", text(output)))["data"]
        .clone()
}

const EXAMPLE: &str = include_str!("../example/parallel_map_suggestions.wi");

#[test]
fn map_suggestions_differential_edit_and_guards() {
    for values in ["[5, 2, 9, 4, 7]", "[]", "[9]"] {
        let source = EXAMPLE.replace("[5, 2, 9, 4, 7]", values);
        let f = Fixture::new(&source);
        let before = f.compile_and_observe("before");
        let query = f.query("collect");
        assert_eq!(query["result"]["eligible"], 1, "{query}");
        let tx = f.prepare(&query, &[0]);
        assert_eq!(f.source(), source);
        let preview = f.edit("preview", &tx);
        let after = preview["changes"][0]["after"].as_str().unwrap();
        assert!(after.contains("::map(values, low_bit).join()"), "{after}");
        assert_eq!(
            after.matches("freeze()").count(),
            source.matches("freeze()").count()
        );
        rejected(&f.edit_output("apply", &tx), "validated");
        let validated = f.edit("validate", &tx);
        assert_eq!(validated["verification"]["complete"], true);
        assert_eq!(
            validated["verification"]["signatures"]["changed"],
            json!([])
        );
        f.edit("apply", &tx);
        assert_eq!(f.compile_and_observe("after"), before);
        rejected(
            &f.prepare_output(
                &[query["result"]["candidates"][0]["id"].as_str().unwrap()],
                query["revision"].as_str().unwrap(),
            ),
            "stale",
        );
    }
}

#[test]
fn map_suggestions_safety_matrix() {
    let cases = [
        ("identity", "return value & 1;", "return value;", true),
        ("inline_bitwise", "low_bit(value)", "value & 1", true),
        ("inline_identity", "low_bit(value)", "value", true),
        ("inline_overflow", "low_bit(value)", "value + 1", false),
        ("constant_expression", "low_bit(value)", "42", true),
        (
            "argument_expression",
            "low_bit(value)",
            "low_bit(value & 1)",
            true,
        ),
        (
            "branch",
            "return value & 1;",
            "if value > 0 { return 1; } return 0;",
            true,
        ),
        (
            "panic",
            "return value & 1;",
            "panic(\"bad\"); return value;",
            false,
        ),
        ("overflow", "return value & 1;", "return value + 1;", false),
        (
            "io",
            "return value & 1;",
            "println(value); return value;",
            false,
        ),
        (
            "recursion",
            "return value & 1;",
            "return low_bit(value);",
            false,
        ),
        (
            "mutable_input",
            "values: FrozenArray<i64>",
            "values: Array<i64>",
            false,
        ),
        (
            "nonempty",
            "result: Array<i64> = []",
            "result: Array<i64> = [1]",
            false,
        ),
        ("constant_argument", "low_bit(value)", "low_bit(1)", true),
        (
            "dependent_argument",
            "low_bit(value)",
            "low_bit(result.len())",
            false,
        ),
        (
            "extra_body",
            "result.push(low_bit(value));",
            "result.push(low_bit(value)); println(value);",
            false,
        ),
        (
            "break",
            "result.push(low_bit(value));",
            "result.push(low_bit(value)); break;",
            false,
        ),
        (
            "continue",
            "result.push(low_bit(value));",
            "continue;",
            false,
        ),
        (
            "reduction",
            "result.push(low_bit(value));",
            "result.push(low_bit(value)); result[0] = value;",
            false,
        ),
        (
            "defer",
            "let mut result:",
            "defer { println(1); } let mut result:",
            false,
        ),
        (
            "alias_mapper",
            "let mut result:",
            "let mapper = low_bit; let mut result:",
            true,
        ),
        (
            "lambda_mapper",
            "let mut result:",
            "let mapper = |value: i64| value & 1; let mut result:",
            true,
        ),
        (
            "capturing_mapper",
            "let mut result:",
            "let offset = 1; let mapper = |value: i64| value & offset; let mut result:",
            false,
        ),
        (
            "transitive",
            "return value & 1;",
            "return helper(value);",
            true,
        ),
        (
            "cleanup_callee",
            "return value & 1;",
            "defer { println(value); } return value;",
            false,
        ),
    ];
    for (name, from, to, safe) in cases {
        let mut source = EXAMPLE.replace(from, to);
        if name == "mutable_input" {
            source = source.replace("collect(values.freeze())", "collect(values)");
        }
        if name.ends_with("mapper") {
            source = source.replace("result.push(low_bit(value))", "result.push(mapper(value))");
        }
        if name == "transitive" {
            source.push_str("fn helper(value:i64)->i64 {return value & 1;}");
        }
        let f = Fixture::new(&source);
        let query = f.query("collect");
        let maps: Vec<_> = query["result"]["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["kind"] == "parallel_map")
            .collect();
        assert_eq!(
            maps.iter().any(|c| c["eligibility"] == "ELIGIBLE"),
            safe,
            "{name}: {query}"
        );
        if safe {
            let index = query["result"]["candidates"]
                .as_array()
                .unwrap()
                .iter()
                .position(|c| c["kind"] == "parallel_map")
                .unwrap();
            let tx = f.prepare(&query, &[index]);
            f.edit("validate", &tx);
        }
        for c in maps.into_iter().filter(|c| c["eligibility"] != "ELIGIBLE") {
            assert_eq!(c["edit_available"], false);
            assert!(
                c["obligations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|o| o["status"] != "DISCHARGED" && o["witness"]["start"].is_number())
            );
            rejected(
                &f.prepare_output(
                    &[c["id"].as_str().unwrap()],
                    query["revision"].as_str().unwrap(),
                ),
                "ELIGIBLE",
            );
        }
    }
}

#[test]
fn map_suggestions_external_io_review_only() {
    let f = Fixture::new(
        "fn read(x:i64)->i64 { println(x); return x; } fn main(){let a=read(1);let b=read(2);println(a);println(b);}",
    );
    let query = f.query("main");
    for candidate in query["result"]["candidates"].as_array().unwrap() {
        assert_eq!(candidate["kind"], "review_external_io");
        assert_eq!(candidate["edit_available"], false);
        assert!(
            candidate["obligations"]
                .as_array()
                .unwrap()
                .iter()
                .any(|o| o["reason_code"] == "EXTERNAL_IO_REVIEW")
        );
        rejected(
            &f.prepare_output(
                &[candidate["id"].as_str().unwrap()],
                query["revision"].as_str().unwrap(),
            ),
            "ELIGIBLE",
        );
    }
}

#[test]
fn map_suggestions_profile_binding_safety_and_trial_validation() {
    let f = Fixture::new(EXAMPLE);
    let query = f.query("collect");
    let report = &query["result"];
    let trial = |wall| json!({"wall_ns":wall,"cpu_ns":100,"peak_bytes":1024});
    let evidence = json!({"candidate_id":report["candidates"][0]["id"],"workload":"ordered fixture","provenance":"explicit test fixture (synthetic costs)","workers":2,"settings":{"optimization":"debug"},"original":[trial(200),trial(210),trial(220)],"candidate":[trial(100),trial(110),trial(120)]});
    let profile = json!({"schema":"willow.parallel.profile.v1","revision":report["revision"],"compiler":report["compiler"],"configuration":report["configuration"],"measurements":[evidence]});
    let args = [
        "suggest",
        "parallel",
        "collect",
        "--source",
        "main.wi",
        "--all",
        "--explain",
        "--format",
        "json",
        "--profile",
        "profile.json",
    ];
    for (kind, expected) in [
        ("fast", "MEASURED_BENEFICIAL"),
        ("slow", "MEASURED_NOT_BENEFICIAL"),
        ("overlap", "UNKNOWN"),
    ] {
        let mut input = profile.clone();
        if kind != "fast" {
            input["measurements"][0]["candidate"] = if kind == "slow" {
                json!([trial(300), trial(310), trial(320)])
            } else {
                json!([trial(190), trial(210), trial(230)])
            };
        }
        fs::write(f.0.join("profile.json"), input.to_string()).unwrap();
        let output = f.run(&args);
        success(&output);
        let measured: Value = serde_json::from_slice(&output.stdout).unwrap();
        let c = &measured["result"]["candidates"][0];
        assert_eq!(c["profitability"], expected);
        for field in ["id", "eligibility", "obligations", "edit_available"] {
            assert_eq!(c[field], report["candidates"][0][field]);
        }
        assert_eq!(c["profile"], input["measurements"][0]);
        assert_eq!(f.source(), EXAMPLE);
        assert!(!f.0.join(".willow-edits").exists());
    }
    for attack in [
        "revision",
        "compiler",
        "configuration",
        "unknown",
        "duplicate",
        "few",
        "zero",
        "settings",
        "provenance",
        "schema",
    ] {
        let mut input = profile.clone();
        match attack {
            "revision" | "compiler" | "configuration" | "schema" => input[attack] = json!("stale"),
            "unknown" => input["measurements"][0]["candidate_id"] = json!("missing"),
            "duplicate" => {
                let e = input["measurements"][0].clone();
                input["measurements"].as_array_mut().unwrap().push(e);
            }
            "few" => input["measurements"][0]["original"] = json!([trial(200)]),
            "zero" => input["measurements"][0]["workers"] = json!(0),
            "settings" => input["measurements"][0]["settings"] = json!({}),
            "provenance" => input["measurements"][0]["provenance"] = json!(""),
            _ => unreachable!(),
        }
        fs::write(f.0.join("profile.json"), input.to_string()).unwrap();
        assert!(!f.run(&args).status.success(), "{attack}");
    }
}

#[test]
fn map_suggestions_linear_candidate_counts() {
    for count in [4, 16, 64] {
        let mut source = "import std::collections::Array; fn id(x:i64)->i64{return x;} fn collect(values:FrozenArray<i64>){".to_owned();
        for n in 0..count {
            source.push_str(&format!(
                "let mut r{n}:Array<i64>=[];for x in values{{r{n}.push(id(x));}}"
            ));
        }
        source.push_str("} fn main(){}");
        let f = Fixture::new(&source);
        let query = f.query("collect");
        assert_eq!(query["result"]["eligible"], count);
        assert_eq!(query["result"]["work"]["candidate_pairs"], 3 * count - 1);
        // Map analysis and the nested-scope pass for extended proofs are
        // reported separately; each must stay linear in the candidate count.
        let work = &query["result"]["work"];
        let scoped = work["scoped_expressions"].as_u64().unwrap();
        let primary = work["expressions"].as_u64().unwrap() - scoped;
        assert!(primary <= 8 * count + 10, "{work}");
        assert!(scoped <= 16 * count, "{work}");
        let selected: Vec<_> = (0..count as usize).collect();
        let tx = f.prepare(&query, &selected);
        let preview = f.edit("preview", &tx);
        let after = preview["changes"][0]["after"].as_str().unwrap();
        assert_eq!(after.matches("::map(").count(), count as usize);
        assert_eq!(after.matches("import std::parallel as").count(), 1);
        assert!(after.len() <= source.len() + 200 * count as usize);
    }
}

#[test]
fn map_suggestions_async_resources_and_profiles_remain_review_only() {
    let source = "import std::fs; fn main(){let a=fs::read_to_string_async(\"a\").join();let b=fs::read_to_string_async(\"b\").join();}";
    let f = Fixture::new(source);
    let query = f.query("main");
    let report = &query["result"];
    let candidate = &report["candidates"][0];
    assert_eq!(candidate["kind"], "review_external_io");
    assert_eq!(candidate["edit_available"], false);
    let trial = |wall| json!({"wall_ns":wall,"cpu_ns":1,"peak_bytes":1});
    let input = json!({"schema":"willow.parallel.profile.v1","revision":report["revision"],"compiler":report["compiler"],"configuration":report["configuration"],"measurements":[{"candidate_id":candidate["id"],"workload":"synthetic review fixture","provenance":"test","workers":2,"settings":{"mode":"test"},"original":[trial(100),trial(100),trial(100)],"candidate":[trial(1),trial(1),trial(1)]}]});
    fs::write(f.0.join("profile.json"), input.to_string()).unwrap();
    let out = f.run(&[
        "suggest",
        "parallel",
        "main",
        "--source",
        "main.wi",
        "--format",
        "json",
        "--explain",
        "--profile",
        "profile.json",
    ]);
    success(&out);
    let measured: Value = serde_json::from_slice(&out.stdout).unwrap();
    let c = &measured["result"]["candidates"][0];
    assert_eq!(c["eligibility"], candidate["eligibility"]);
    assert_eq!(c["obligations"], candidate["obligations"]);
    assert_eq!(c["edit_available"], false);
    assert_eq!(c["profitability"], "MEASURED_BENEFICIAL");
    rejected(
        &f.prepare_output(
            &[c["id"].as_str().unwrap()],
            query["revision"].as_str().unwrap(),
        ),
        "ELIGIBLE",
    );
    assert_eq!(f.source(), source);
}

#[test]
fn map_suggestions_import_aliases_layout_and_explicit_snapshot() {
    for source in [
        EXAMPLE.replace("import std::parallel;", ""),
        EXAMPLE
            .replace("in values {", "in ((values)) {")
            .replace("low_bit(value)", "low_bit((value))"),
        EXAMPLE.replace("import std::parallel;", "import std::parallel as par;"),
        EXAMPLE.replace(
            "let mut result:",
            "let __willow_parallel_map_0=0; println(__willow_parallel_map_0); let mut result:",
        ),
        EXAMPLE.replace('\n', "\r\n"),
        EXAMPLE
            .replace(
                "fn low_bit(value: i64) -> i64 { return value & 1; }",
                "fn low_bit<T>(value:T)->T{return value;}",
            )
            .replace("low_bit(value)", "low_bit<i64>(value)"),
        EXAMPLE
            .replace("values: FrozenArray<i64>", "values: Array<i64>")
            .replace("in values {", "in values.freeze() {")
            .replace("collect(values.freeze())", "collect(values)"),
    ] {
        let f = Fixture::new(&source);
        let query = f.query("collect");
        let index = query["result"]["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .position(|c| c["kind"] == "parallel_map")
            .unwrap();
        assert_eq!(
            query["result"]["candidates"][index]["eligibility"], "ELIGIBLE",
            "{query}"
        );
        let tx = f.prepare(&query, &[index]);
        f.edit("validate", &tx);
        f.edit("apply", &tx);
        assert_eq!(
            f.source().matches("freeze()").count(),
            source.matches("freeze()").count()
        );
    }
}

#[test]
fn map_suggestions_compact_generic_adjacent_initializer() {
    let f = Fixture::new(
        "import std::collections::Array;fn id(x:FrozenArray<i64>)->FrozenArray<i64>{return x;}fn inspect(values:FrozenArray<i64>){let a:FrozenArray<i64>=id(values);let b:FrozenArray<i64>=id(values);}fn main(){}",
    );
    let query = f.query("inspect");
    assert_eq!(query["result"]["eligible"], 1, "{query}");
    let tx = f.prepare(&query, &[0]);
    f.edit("validate", &tx);
}

fn assert_map_rewrite_observations(source: &str, expected_mapper: &str) {
    let f = Fixture::new(source);
    let before = f.compile_and_observe("before");
    let query = f.query("collect");
    assert_eq!(query["result"]["eligible"], 1, "{query}");
    let tx = f.prepare(&query, &[0]);
    let preview = f.edit("preview", &tx);
    let after = preview["changes"][0]["after"].as_str().unwrap();
    assert!(after.contains(expected_mapper), "{after}");
    f.edit("validate", &tx);
    f.edit("apply", &tx);
    assert_eq!(f.compile_and_observe("after"), before);
}

#[test]
fn map_suggestions_parenthesized_push_receiver() {
    for receiver in ["(result)", "(((result)))"] {
        let source = EXAMPLE.replace(
            "result.push(low_bit(value))",
            &format!("{receiver}.push(value & 1)"),
        );
        assert_map_rewrite_observations(&source, "|value: i64| value & 1");
    }
    let source = EXAMPLE.replace("result.push(low_bit(value))", "(result).push((value & 1))");
    assert_map_rewrite_observations(&source, "|value: i64| (value & 1)");
    // A same-scope duplicate is invalid source, not a safe shadowing example.
    let f = Fixture::new(&source.replace("let mut result:", "let result = 42; let mut result:"));
    rejected(
        &f.run(&["suggest", "parallel", "collect", "--source", "main.wi"]),
        "already defined",
    );
}

#[test]
fn map_suggestions_inferred_and_explicit_generic_adapters() {
    let generic = EXAMPLE.replace(
        "fn low_bit(value: i64) -> i64 { return value & 1; }",
        "fn low_bit<T>(value:T)->T{return value;}",
    );
    for call in ["low_bit(value)", "low_bit<i64>(value)"] {
        let source = generic.replace("low_bit(value)", call);
        assert_map_rewrite_observations(&source, &format!("|value: i64| {call}"));
    }
}

#[test]
fn map_suggestions_expression_comments_preserve_termination() {
    for source in [
        EXAMPLE.replace("in values {", "in values // input comment\n {"),
        EXAMPLE.replace("low_bit(value)", "value & 1 // mapper comment\n"),
        EXAMPLE
            .replace("in values {", "in values // input comment\n {")
            .replace(
                "result.push(low_bit(value))",
                "((result)).push((value & 1) // mapper comment\n)",
            ),
    ] {
        for source in [source.clone(), source.replace('\n', "\r\n")] {
            assert_map_rewrite_observations(&source, ".join()");
        }
    }
}

#[test]
fn map_suggestions_grouped_callee_preserves_balanced_source() {
    for call in [
        "(low_bit)(value)",
        "((low_bit))(value)",
        "(((low_bit)(value)))",
        "((low_bit // callee comment\n))(value)",
        "((low_bit // callee comment\r\n))(value)",
    ] {
        let source = EXAMPLE.replace("low_bit(value)", call);
        assert_map_rewrite_observations(&source, ".join()");
    }
    let source = EXAMPLE
        .replace("let mut result:", "let mapper = low_bit; let mut result:")
        .replace("low_bit(value)", "((mapper))(value)");
    assert_map_rewrite_observations(&source, "::map(values, ((mapper))).join()");
}

#[test]
fn map_suggestions_grouped_callee_linear_output() {
    for depth in [4, 16, 64] {
        let callee = format!("{}low_bit{}", "(".repeat(depth), ")".repeat(depth));
        let source = EXAMPLE.replace("low_bit(value)", &format!("{callee}(value)"));
        let f = Fixture::new(&source);
        let query = f.query("collect");
        assert_eq!(query["result"]["eligible"], 1, "{query}");
        let tx = f.prepare(&query, &[0]);
        let preview = f.edit("preview", &tx);
        let after = preview["changes"][0]["after"].as_str().unwrap();
        assert!(
            after.contains(&format!("::map(values, {callee}).join()")),
            "{after}"
        );
        assert_eq!(after.matches(&callee).count(), 1);
        assert!(after.len() <= source.len() + 100);
        f.edit("validate", &tx);
    }
}
