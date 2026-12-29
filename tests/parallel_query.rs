#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

use crate::support::TestCommand as _;
use serde_json::Value;
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};
struct Fixture(PathBuf);
impl Fixture {
    fn new(source: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "willow-parallel-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("main.wi"), source).unwrap();
        Self(root)
    }
    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(&self.0)
            .args(args)
            .test_output()
            .unwrap()
    }
    fn query(&self, selector: &str, extra: &[&str]) -> Value {
        let mut args = vec![
            "parallel", selector, "--source", "main.wi", "--format", "json", "--all",
        ];
        args.extend(extra);
        let o = self.run(&args);
        assert_eq!(
            o.status.code(),
            Some(0),
            "{}\n{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        serde_json::from_slice(&o.stdout).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
const PURE: &str = "fn id(x:i64)->i64{return x;} fn test(){let a=id(1);let b=id(2);} fn main(){}";

#[test]
fn parallel_prepared_three_child_panics_observe_source_order() {
    for order in [["first", "second", "third"], ["third", "second", "first"]] {
        let source = format!(
            "fn first()->i64{{panic(\"first failure\");}} fn second()->i64{{panic(\"second failure\");}} fn third()->i64{{panic(\"third failure\");}} fn subject(){{let a={}();let b={}();let c={}();println(a);println(b);println(c);}} fn main(){{subject();}}",
            order[0], order[1], order[2]
        );
        let fixture = Fixture::new(&source);
        let output = fixture.run(&[
            "suggest", "parallel", "subject", "--source", "main.wi", "--format", "json", "--all",
        ]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        let report = &value["result"];
        let candidate = report["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| {
                c["kind"] == "overlap_call_group" && c["spans"].as_array().unwrap().len() == 3
            })
            .unwrap();
        for rewritten in [false, true] {
            if rewritten {
                let prepared = fixture.run(&[
                    "suggest",
                    "parallel",
                    "--source",
                    "main.wi",
                    "--format",
                    "json",
                    "--revision",
                    report["revision"].as_str().unwrap(),
                    "--prepare",
                    candidate["id"].as_str().unwrap(),
                ]);
                assert!(
                    prepared.status.success(),
                    "{}",
                    String::from_utf8_lossy(&prepared.stderr)
                );
                let prepared: Value = serde_json::from_slice(&prepared.stdout).unwrap();
                let transaction = prepared["result"]["transaction"].as_str().unwrap();
                for action in ["validate", "apply"] {
                    let result = fixture.run(&["edit", action, "--transaction", transaction]);
                    assert!(
                        result.status.success(),
                        "{}",
                        String::from_utf8_lossy(&result.stderr)
                    );
                }
            }
            let built = fixture.run(&["build", "main.wi", "-o", "program"]);
            assert!(
                built.status.success(),
                "{}",
                String::from_utf8_lossy(&built.stderr)
            );
            for workers in ["1", "4"] {
                let result = Command::new(fixture.0.join("program"))
                    .current_dir(&fixture.0)
                    .env("WILLOW_WORKERS", workers)
                    .test_output()
                    .unwrap();
                let stderr = String::from_utf8_lossy(&result.stderr);
                assert!(!result.status.success());
                assert!(result.stdout.is_empty());
                assert!(
                    stderr.contains(&format!("runtime panic: {} failure", order[0])),
                    "rewritten={rewritten} workers={workers}: {stderr}"
                );
                for later in &order[1..] {
                    assert!(
                        !stderr.contains(&format!("runtime panic: {later} failure")),
                        "{stderr}"
                    );
                }
            }
        }
    }
}
fn groups(v: &Value) -> Vec<&Value> {
    v["result"]["segments"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|s| s["groups"].as_array().into_iter().flatten())
        .collect()
}
fn has_code(v: &Value, code: &str) -> bool {
    serde_json::to_string(v)
        .unwrap()
        .contains(&format!("\"code\":\"{code}\""))
}

const PROOF_SCOPES: &str = include_str!("../example/parallel_proof_scopes.wi");

#[test]
fn parallel_shared_engine_verdicts_and_witnesses() {
    let cases = [
        (
            "scalar",
            "fn subject(x:i64){let a=id(x);let b=id(x);}",
            "proven",
        ),
        ("void", "fn f(){} fn subject(){f();f();}", "proven"),
        (
            "branch",
            "fn f(x:i64)->i64{if x>0{return x;}return 0;} fn subject(){let a=f(1);let b=f(2);}",
            "proven",
        ),
        (
            "string",
            "fn f(x:String)->i64{return x.len();} fn subject(x:String){let a=f(x);let b=f(x);}",
            "proven",
        ),
        (
            "frozen",
            "fn f(x:FrozenArray<i64>)->i64{return x.len();} fn subject(x:FrozenArray<i64>){let a=f(x);let b=f(x);}",
            "proven",
        ),
        (
            "private",
            "class C{pub n:i64;pub fn f(&mut self){self.n=1;}} fn subject(){let mut a=new C(0);let mut b=new C(0);a.f();b.f();}",
            "proven",
        ),
        (
            "aliased_private",
            "class C{pub n:i64;pub fn f(&mut self){self.n=1;}} fn subject(){let mut a=new C(0);let mut b=a;a.f();b.f();}",
            "blocked",
        ),
        (
            "exclusive_loans",
            "fn f(x:&mut i64){x=1;} fn subject(){let mut a=0;let mut b=0;f(&mut a);f(&mut b);}",
            "proven",
        ),
        (
            "same_loan",
            "fn f(x:&mut i64){x=1;} fn subject(){let mut a=0;f(&mut a);f(&mut a);}",
            "blocked",
        ),
        (
            "shared_mutex",
            "fn f(m:Mutex<i64>){lock m as x{let v=x;}} fn subject(m:Mutex<i64>){f(m);f(m);}",
            "blocked",
        ),
        (
            "same_array",
            "fn f(a:Array<i64>){let n=a.len();} fn subject(){let a=[0];f(a);f(a);}",
            "proven",
        ),
        ("println", "fn subject(){println(1);println(2);}", "blocked"),
        (
            "transitive_io",
            "fn f()->i64{println(1);return 1;} fn subject(){let a=f();let b=f();}",
            "blocked",
        ),
        (
            "argument_io",
            "fn f()->i64{println(1);return 1;} fn subject(){let a=id(f());let b=id(f());}",
            "blocked",
        ),
        (
            "data_dependence",
            "fn subject(){let a=id(1);let b=id(a);}",
            "blocked",
        ),
        (
            "caller_contract",
            "@effects(no_wait) fn subject(){let a=id(1);let b=id(2);}",
            "blocked",
        ),
        (
            "cleanup",
            "fn subject(){defer{println(0);}let a=id(1);let b=id(2);}",
            "blocked",
        ),
        (
            "panic",
            "fn f(x:i64)->i64{return x+1;} fn subject(x:i64){let a=f(x);let b=f(x);}",
            "proven",
        ),
        (
            "recursive",
            "fn f(x:i64)->i64{return f(x);} fn subject(){let a=f(1);let b=f(2);}",
            "proven",
        ),
        (
            "immediate_join",
            "fn subject(){let a=(spawn id(1)).join();let b=(spawn id(2)).join();}",
            "proven",
        ),
        (
            "mixed_join",
            "fn subject(){let a=id(1);let b=(spawn id(2)).join();}",
            "proven",
        ),
        (
            "nested_scope",
            "fn subject(x:bool){if x{let a=id(1);let b=id(2);}}",
            "proven",
        ),
    ];
    for (name, source, expected) in cases {
        let source = format!(
            "import std::collections::Array; fn id(x:i64)->i64{{return x;}} {source} fn main(){{}}"
        );
        let fixture = Fixture::new(&source);
        let suggestion = fixture.run(&[
            "suggest",
            "parallel",
            "subject",
            "--source",
            "main.wi",
            "--format",
            "json",
            "--all",
            "--explain",
        ]);
        assert!(
            suggestion.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&suggestion.stderr)
        );
        let suggestion: Value = serde_json::from_slice(&suggestion.stdout).unwrap();
        let candidates = suggestion["result"]["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 1, "{name}: {suggestion}");
        for options in [vec![], vec!["--extended"]] {
            let report = fixture.query("subject", &options);
            let pairs = report["result"]["extended"]["opportunities"]
                .as_array()
                .unwrap();
            assert_eq!(pairs.len(), candidates.len(), "{name}: {report}");
            for (pair, candidate) in pairs.iter().zip(candidates) {
                let verdict = match candidate["eligibility"].as_str().unwrap() {
                    "ELIGIBLE" => "proven",
                    "BLOCKED" => "blocked",
                    "UNKNOWN" => "unknown",
                    other => panic!("{other}"),
                };
                assert_eq!(verdict, expected, "{name}: {candidate}");
                let required_reason = match name {
                    "shared_mutex" => Some("LOCK_CONTEXT"),
                    "println" => Some("IO_ORDER"),
                    "data_dependence" => Some("DATA_DEPENDENCY"),
                    _ => None,
                };
                if let Some(reason) = required_reason {
                    assert!(
                        candidate["obligations"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|o| o["reason_code"] == reason && o["status"] == "FAILED"),
                        "{name}: {candidate}"
                    );
                }

                assert_eq!(pair["rewrite_safety"], verdict, "{name}: {report}");
                for field in ["id", "spans", "obligations", "edit_available"] {
                    assert_eq!(pair[field], candidate[field], "{name}: {field}");
                }
                // A graph group that describes this exact pair must agree too.
                for segment in report["result"]["segments"].as_array().unwrap() {
                    let Some(operations) = segment["operations"].as_array() else {
                        continue;
                    };
                    for group in segment["groups"].as_array().unwrap() {
                        let spans: Vec<_> = group["operations"].as_array().unwrap().iter()
                            .map(|id| &operations.iter().find(|op| op["id"] == *id).unwrap()["location"])
                            .collect();
                        if spans == pair["spans"].as_array().unwrap().iter().collect::<Vec<_>>() {
                            assert_eq!(group["rewrite_safety"], verdict, "{name}: {report}");
                        }
                    }
                }
            }
        }
        assert_eq!(
            fs::read_to_string(fixture.0.join("main.wi")).unwrap(),
            source
        );
        assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 1);
    }
}

#[test]
fn parallel_proof_scopes_help_explains_both_commands() {
    let f = Fixture::new(PROOF_SCOPES);
    for (args, scope, next) in [
        (
            vec!["parallel", "--help"],
            "whole-function",
            "willow suggest parallel",
        ),
        (
            vec!["help", "parallel"],
            "whole-function",
            "willow suggest parallel",
        ),
        (
            vec!["parallel", "-h"],
            "whole-function",
            "willow suggest parallel",
        ),
        (
            vec!["suggest", "--help"],
            "adjacent-call",
            "--prepare ID --revision REV",
        ),
        (
            vec!["suggest", "parallel", "--help"],
            "adjacent-call",
            "--prepare ID --revision REV",
        ),
        (
            vec!["help", "suggest"],
            "adjacent-call",
            "--prepare ID --revision REV",
        ),
    ] {
        let output = f.run(&args);
        assert!(output.status.success(), "{args:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        for expected in [
            scope,
            next,
            "same checked",
            "private-region",
            "independence",
        ] {
            assert!(
                text.contains(expected),
                "{args:?}: missing {expected}: {text}"
            );
        }
        for removed in [
            "not a contradiction",
            "proof scopes differ",
            "unknown can coexist",
            "scalar-oriented",
        ] {
            assert!(!text.contains(removed), "{text}");
        }
        let lower = text.to_lowercase();
        for expected in [
            "unknown means a required fact is unproven",
            "blocked means a dependency",
            "neither permits",
        ] {
            assert!(lower.contains(expected), "{text}");
        }
    }
}

#[test]
fn parallel_proof_scopes_same_input_all_formats() {
    let f = Fixture::new(PROOF_SCOPES);
    for suggest in [false, true] {
        let mut machine = None;
        for explain in [false, true] {
            for format in ["human", "json", "ndjson"] {
                let mut args = if suggest {
                    vec!["suggest", "parallel"]
                } else {
                    vec!["parallel"]
                };
                args.extend(["main", "--source", "main.wi", "--all", "--format", format]);
                if suggest {
                    args.push("--include-unknown");
                }
                if explain {
                    args.push("--explain");
                }
                let output = f.run(&args);
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let text = String::from_utf8(output.stdout).unwrap();
                if format == "human" {
                    assert_human_rows(&text);
                    assert!(text.contains("ELIGIBLE"), "{text}");
                    assert!(!text.contains("cannot analyze this boundary"), "{text}");
                    continue;
                }
                if format == "ndjson" {
                    assert_eq!(text.lines().count(), 1);
                }
                let value: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(value["status"], "ok");
                let report = &value["result"];
                let guidance = report["guidance"].as_str().unwrap();
                assert!(guidance.contains("same checked"));
                assert!(guidance.contains("private-region"));
                if suggest {
                    let eligible: Vec<_> = report["candidates"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter(|c| c["eligibility"] == "ELIGIBLE")
                        .collect();
                    assert_eq!(eligible.len(), 1, "{value}");
                    let pair = eligible[0];
                    assert_eq!(pair["edit_available"], true);
                    for (span, call) in pair["spans"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .zip(["normalize(&mut left.code);", "normalize(&mut right.code);"])
                    {
                        let start = span["start"].as_u64().unwrap() as usize;
                        let end = span["end"].as_u64().unwrap() as usize;
                        assert_eq!(&PROOF_SCOPES[start..end], call);
                    }
                    assert!(
                        pair["obligations"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .all(|o| o["status"] == "DISCHARGED")
                    );
                } else {
                    assert_eq!(report["proof_policy"], "checked-v1");
                    let opportunities = report["extended"]["opportunities"].as_array().unwrap();
                    assert_eq!(
                        opportunities
                            .iter()
                            .filter(|c| c["rewrite_safety"] == "proven")
                            .count(),
                        1,
                        "{value}"
                    );
                }
                // --explain may reveal extra blocked suggestion candidates;
                // the two machine encodings must still agree exactly.
                if format == "json" {
                    machine = Some(value);
                } else {
                    assert_eq!(machine.as_ref(), Some(&value));
                }
            }
        }
    }
    assert_eq!(
        fs::read_to_string(f.0.join("main.wi")).unwrap(),
        PROOF_SCOPES
    );
    assert_eq!(
        fs::read_dir(&f.0).unwrap().count(),
        1,
        "queries must not prepare edits"
    );
}

#[test]
fn parallel_proof_scopes_guidance_never_approves_aliases_or_io() {
    for source in [
        PROOF_SCOPES.replace("normalize(&mut right.code);", "normalize(&mut left.code);"),
        PROOF_SCOPES.replace("code = code & 255;", "println(code);"),
    ] {
        let f = Fixture::new(&source);
        let output = f.run(&[
            "suggest",
            "parallel",
            "main",
            "--source",
            "main.wi",
            "--all",
            "--explain",
            "--format",
            "json",
        ]);
        assert!(output.status.success());
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["result"]["eligible"], 0, "{value}");
        let candidates = value["result"]["candidates"].as_array().unwrap();
        assert!(!candidates.is_empty());
        assert!(
            candidates
                .iter()
                .all(|c| c["edit_available"] == false && c["eligibility"] != "ELIGIBLE")
        );
        assert!(candidates.iter().any(|c| c["eligibility"] == "BLOCKED"));
    }
}

#[test]
fn parallel_proof_scopes_empty_reports_are_concise() {
    let f = Fixture::new("fn main(){}");
    for command in [vec!["parallel"], vec!["suggest", "parallel"]] {
        let mut args = command;
        args.extend(["main", "--source", "main.wi"]);
        let output = f.run(&args);
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        assert_eq!(text, "No parallel candidates.\n");
    }
}

#[test]
fn parallel_query_formats_share_facts_and_revision() {
    let f = Fixture::new(PURE);
    let expected = f.query("test", &[]);
    assert_eq!(expected["schema"], 1);
    assert_eq!(expected["kind"], "parallel");
    assert_eq!(expected["status"], "ok");
    for format in ["json", "ndjson"] {
        let o = f.run(&[
            "parallel",
            "test",
            "--source",
            "main.wi",
            "--format",
            format,
            "--all",
            "--explain",
        ]);
        assert!(o.status.success());
        let value: Value = serde_json::from_slice(&o.stdout).unwrap();
        assert_eq!(expected, value);
        if format == "ndjson" {
            assert_eq!(o.stdout.iter().filter(|&&b| b == b'\n').count(), 1);
        }
    }
    let o = f.run(&["parallel", "test", "--source", "main.wi", "--explain"]);
    assert!(o.status.success());
    let text = String::from_utf8(o.stdout).unwrap();
    assert_human_rows(&text);
    assert!(text.contains("ELIGIBLE"), "{text}");
    assert!(expected["result"]["assumptions"].is_array());
    assert!(expected["result"]["budget"]["work"].is_object());
    assert!(expected["result"]["segments"][0]["event_dependencies"].is_array());
}
#[test]
fn parallel_query_scalar_bindings_prove_snapshot_rewrite() {
    let f = Fixture::new(
        "fn id(x:i64)->i64{return x;} fn test(a:i64,b:i64){let x=id(a);let y=id(b);let z=a&b;let p=x|z;let q=y^z;} fn main(){}",
    );
    let value = f.query("test", &[]);
    let g = groups(&value);
    assert_eq!(g.len(), 2, "{value}");
    assert_eq!(value["result"]["segments"][0]["unordered_pairs"], "proven");
    assert_eq!(g[0]["operations"], serde_json::json!(["o0", "o1", "o2"]));
    assert_eq!(g[1]["operations"], serde_json::json!(["o3", "o4"]));
    assert_eq!(g[1]["requires"], serde_json::json!(["o0", "o1", "o2"]));
    for group in &g {
        assert_eq!(group["independence"], "proven");
        assert_eq!(group["rewrite_safety"], "proven");
        assert_eq!(group["transformation"], "snapshot_spawn_join");
        assert_eq!(group["recommendation"], "consider_spawn_join");
        assert!(group["reasons"].as_array().unwrap().is_empty());
    }
    for extra in [vec![], vec!["--explain"]] {
        let mut args = vec!["parallel", "test", "--source", "main.wi"];
        args.extend(extra);
        let output = f.run(&args);
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        assert_human_rows(&text);
        assert!(
            text.contains("snapshot inputs and join in source order"),
            "{text}"
        );
        // The call pair and both larger graph groups each occupy one line.
        assert_eq!(text.lines().count(), 3);
    }
}

#[test]
fn parallel_query_rejects_invalid_options_and_never_applies() {
    let f = Fixture::new(PURE);
    for extra in [
        vec!["--apply"],
        vec!["--single"],
        vec!["--max-chars", "1000"],
        vec!["other"],
        vec!["--dry-run"],
        vec!["--format", "yaml"],
        vec!["--source", "main.wi", "--project-dir", "."],
        vec!["--all", "--all"],
    ] {
        let mut args = vec!["parallel", "test"];
        args.extend(extra);
        let o = f.run(&args);
        assert_eq!(
            o.status.code(),
            Some(2),
            "{args:?}: {}",
            String::from_utf8_lossy(&o.stdout)
        );
    }
    assert_eq!(f.run(&["parallel"]).status.code(), Some(2));
    assert!(f.run(&["parallel", "--help"]).status.success());
}
#[test]
fn parallel_query_missing_and_noncallable_selectors_fail() {
    let f = Fixture::new(PURE);
    for selector in ["missing", "main.wi:1:9999", "main.wi:0:1", "test::a"] {
        let o = f.run(&[
            "parallel", selector, "--source", "main.wi", "--format", "json",
        ]);
        assert_eq!(
            o.status.code(),
            Some(1),
            "{selector}: {}",
            String::from_utf8_lossy(&o.stdout)
        );
        let v: Value = serde_json::from_slice(&o.stdout).unwrap();
        assert_ne!(v["status"], "ok");
    }
}
#[test]
fn parallel_query_method_selection_and_unicode_positions() {
    let f = Fixture::new(
        "/* 猫 */ fn id(x:i64)->i64{return x;} class C {pub fn test(self){let a=id(1);let b=id(2);}} fn main(){}",
    );
    let v = f.query("C::test", &["--kind", "method"]);
    assert_eq!(groups(&v).len(), 1);
    let source = fs::read_to_string(f.0.join("main.wi")).unwrap();
    let offset = source.find("test(self)").unwrap();
    let column = source[..offset].chars().count() + 1;
    assert_eq!(
        f.query(&format!("main.wi:1:{column}"), &[])["result"]["symbol"],
        v["result"]["symbol"]
    );
    let invalid = source.chars().count() + 2;
    assert_eq!(
        f.run(&[
            "parallel",
            &format!("main.wi:1:{invalid}"),
            "--source",
            "main.wi"
        ])
        .status
        .code(),
        Some(1)
    );
}
#[test]
fn parallel_query_ambiguity_is_not_resolved_by_all() {
    let f = Fixture::new("fn same(){} class C {pub fn same(self){}} fn main(){}");
    for all in [false, true] {
        let mut args = vec![
            "parallel", "same", "--source", "main.wi", "--format", "json",
        ];
        if all {
            args.push("--all");
        }
        let o = f.run(&args);
        assert_eq!(o.status.code(), Some(1));
        let v: Value = serde_json::from_slice(&o.stdout).unwrap();
        assert_eq!(v["status"], "ambiguous");
        assert!(v["result"]["candidates"].as_array().unwrap().len() >= 2);
    }
    assert_eq!(f.query("same", &["--kind", "function"])["status"], "ok");
}
#[test]
fn parallel_query_does_not_execute_or_write_source_or_transactions() {
    let f = Fixture::new("fn main(){println(\"EXECUTION_MARKER\");}");
    let before = fs::read(f.0.join("main.wi")).unwrap();
    let v = f.query("main", &[]);
    assert!(has_code(&v, "effect.io"));
    assert_eq!(fs::read(f.0.join("main.wi")).unwrap(), before);
    assert!(!f.0.join(".willow").join("edit").exists());
    assert!(!f.0.join("main").exists());
    let o = f.run(&["parallel", "main", "--source", "main.wi"]);
    assert!(!String::from_utf8_lossy(&o.stdout).contains("EXECUTION_MARKER"));
}
#[test]
fn parallel_query_invalid_source_uses_analysis_failure() {
    let f = Fixture::new("fn main(){let x:bool=12;}");
    let o = f.run(&[
        "parallel", "main", "--source", "main.wi", "--format", "json",
    ]);
    assert_eq!(o.status.code(), Some(1));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["kind"], "parallel");
    assert_ne!(v["status"], "ok");
}
#[test]
fn parallel_query_waiting_calls_are_sequential_barriers() {
    let f = Fixture::new(
        "fn wait()->i64{sleep(1);return 1;} fn test(){let a=wait();let b=wait();} fn main(){}",
    );
    let v = f.query("test", &[]);
    assert!(groups(&v).is_empty());
    assert!(has_code(&v, "progress.unknown"));
    assert!(!has_code(&v, "task.spawn"));
}
#[test]
fn parallel_query_spawn_and_join_keep_lifetime_boundaries() {
    let f = Fixture::new(
        "fn id(x:i64)->i64{return x;} fn test(){let t=spawn id(1);let a=t.join();let b=id(2);} fn main(){}",
    );
    let v = f.query("test", &[]);
    assert!(has_code(&v, "task.spawn"));
    assert!(has_code(&v, "task.join"));
    assert!(groups(&v).is_empty());
}
#[test]
fn parallel_query_select_is_readiness_not_eager_calls() {
    let f = Fixture::new(
        "fn id(x:i64)->i64{return x;} fn test(){let t=spawn id(1);let ch:Channel<i64>=Channel::new();select{let x=t.join()=>{println(x);}let y=ch.recv()=>{println(y);}sleep(1)=>{}default=>{}}} fn main(){}",
    );
    let v = f.query("test", &[]);
    assert!(has_code(&v, "task.select"));
    assert!(has_code(&v, "task.lifetime"));
    assert!(groups(&v).is_empty());
    assert!(
        v["result"]["segments"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["operation"]["kind"] == "select_readiness_commit")
    );
}
#[test]
fn parallel_query_sync_and_atomic_operations_are_boundaries() {
    for (body, code) in [
        ("let m=Mutex::new(0);lock m as v{println(v);}", "sync.lock"),
        (
            "let a=Mutex::new(0);let b=Mutex::new(1);lock a as x,b as y{println(x);println(y);}",
            "sync.lock",
        ),
        (
            "let mut m=Mutex::new(0);lock walk m as v{break;}",
            "sync.lock",
        ),
        (
            "let ch:Channel<i64>=Channel::new();ch.send(1);",
            "sync.channel",
        ),
        ("let a=AtomicI64::new(0);a.store(1);", "sync.atomic"),
    ] {
        let f = Fixture::new(&format!("fn main(){{{body}}}"));
        let v = f.query("main", &[]);
        assert!(has_code(&v, code), "{v}");
        assert!(groups(&v).is_empty());
    }
}
#[test]
fn parallel_query_capture_legality_is_separate_from_independence() {
    let f = Fixture::new(
        "fn ignore(f:fn()->i64)->i64{return 1;} fn test(){let mut x=1;let f=||{x=2;return x;};let a=ignore(f);let b=ignore(f);} fn main(){}",
    );
    let v = f.query("test", &[]);
    let g = groups(&v);
    assert!(!g.is_empty(), "{v}");
    assert_eq!(g[0]["independence"], "proven");
    assert_eq!(g[0]["rewrite_safety"], "blocked");
    assert!(has_code(&v, "ownership.capture"));
}
#[test]
fn parallel_query_mutable_aliases_and_unknown_targets_never_prove() {
    for (source, complete) in [
        (
            "class Cell{pub x:i64;} fn write(c:&mut Cell){c.x=1;} fn read(c:Cell)->i64{return c.x;} fn test(c:Cell){let a=read(c);let b=read(c);} fn main(){}",
            true,
        ),
        (
            "fn test(f:fn(i64)->i64){let a=f(1);let b=f(2);} fn main(){}",
            false,
        ),
    ] {
        let f = Fixture::new(source);
        let v = f.query("test", &[]);
        assert!(
            groups(&v).iter().all(|g| g["rewrite_safety"] != "proven"),
            "{v}"
        );
        // Complete capture of shared aliases still cannot prove independence.
        assert_eq!(v["result"]["coverage"]["complete"], complete, "{v}");
    }
}

#[test]
fn parallel_query_time_and_native_state_are_not_pure() {
    let f = Fixture::new(
        "import std::time; fn test(){let a=time::now_ns();let b=time::now_ns();} fn main(){}",
    );
    let v = f.query("test", &[]);
    assert!(groups(&v).is_empty());
    // The std catalog marks clock reads as external I/O; a native boundary or
    // incomplete dispatch blocks them as well.
    assert!(
        ["effect.io", "native.boundary", "dispatch.incomplete"]
            .iter()
            .any(|code| has_code(&v, code)),
        "{v}"
    );
}
#[test]
fn parallel_query_nested_callable_declaration_does_not_execute_body() {
    let f = Fixture::new(
        "fn id(x:i64)->i64{return x;} fn test(){let f=||{println(1);};let a=id(1);let b=id(2);} fn main(){}",
    );
    let v = f.query("test", &[]);
    assert_eq!(groups(&v).len(), 1);
    assert_eq!(groups(&v)[0]["rewrite_safety"], "proven");
    assert!(!has_code(&v, "effect.io"));
}
#[test]
fn parallel_query_shadowed_bindings_never_mix_branches() {
    let f = Fixture::new(
        "fn id(x:i64)->i64{return x;} fn test(){let x=1;if true{let x=2;let a=id(x);}else{let x=3;let b=id(x);}let c=id(x);} fn main(){}",
    );
    let v = f.query("test", &[]);
    assert!(groups(&v).is_empty());
    assert!(has_code(&v, "control.branch"));
}
#[test]
fn parallel_query_exact_statement_ranges_cover_operands() {
    let f = Fixture::new(
        "fn id(x:i64)->i64{return x;} fn test(){let mut x=1; x=2; id(x); return;} fn main(){}",
    );
    let v = f.query("test", &[]);
    let source = fs::read_to_string(f.0.join("main.wi")).unwrap();
    let mut slices = Vec::new();
    for segment in v["result"]["segments"].as_array().unwrap() {
        let ops = segment["operations"]
            .as_array()
            .cloned()
            .unwrap_or_else(|| vec![segment["operation"].clone()]);
        for op in ops {
            let l = &op["location"];
            slices.push(
                &source[l["start"].as_u64().unwrap() as usize..l["end"].as_u64().unwrap() as usize],
            );
        }
    }
    assert_eq!(slices, ["let mut x=1;", "x=2;", "id(x);", "return;"]);
}

#[allow(dead_code, reason = "Reuse the focused native execution harness")]
#[path = "integration/support.rs"]
mod support;

#[test]
fn parallel_query_exact_proven_transform_matches_native_behavior() {
    let source = include_str!("../example/parallel_query.wi");
    let f = Fixture::new(source);
    let value = f.query("sequential", &[]);
    assert_eq!(groups(&value).len(), 1);
    assert_eq!(groups(&value)[0]["rewrite_safety"], "proven");
    for workers in ["1", "4"] {
        let (output, ok) =
            support::compile_and_run_with_env(source, &[("WILLOW_WORKERS", workers)]);
        assert!(ok, "{output}");
        assert_eq!(output, "1\n-1\n1\n-1\n");
    }
}

#[test]
fn parallel_query_immediate_split_model_formats_and_native_equivalence() {
    let source = include_str!("../example/parallel_overlap.wi");
    let f = Fixture::new(source);
    for selector in ["ordinary", "immediate"] {
        let value = f.query(selector, &[]);
        assert_eq!(groups(&value).len(), 1, "{value}");
        assert_eq!(groups(&value)[0]["rewrite_safety"], "proven");
        let region = &value["result"]["segments"][0];
        assert_eq!(region["event_dependencies"].as_array().unwrap().len(), 5);
        let output = f.run(&[
            "parallel",
            selector,
            "--source",
            "main.wi",
            "--all",
            "--format",
            "ndjson",
            "--explain",
        ]);
        assert!(output.status.success());
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            value
        );
        let human = f.run(&[
            "parallel",
            selector,
            "--source",
            "main.wi",
            "--all",
            "--explain",
        ]);
        let text = String::from_utf8(human.stdout).unwrap();
        assert_human_rows(&text);
        assert_eq!(
            text.lines().count(),
            value["result"]["extended"]["opportunities"]
                .as_array()
                .unwrap()
                .len()
        );
        assert!(text.contains("ELIGIBLE"), "{text}");
        let absolute = f.query(selector, &["--absolute-paths"]);
        let path = absolute["result"]["segments"][0]["operations"][0]["execution"]["start_location"]["path"].as_str().unwrap();
        assert!(std::path::Path::new(path).is_absolute());
    }
    let dependent = f.query("dependent", &[]);
    assert!(groups(&dependent).is_empty());
    assert!(
        dependent["result"]["segments"][0]["event_dependencies"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["from"] == "o0.join"
                && e["to"] == "o1.arguments"
                && e["reason"]["code"] == "data.raw")
    );
    for workers in ["1", "2", "4"] {
        let (output, ok) =
            support::compile_and_run_with_env(source, &[("WILLOW_WORKERS", workers)]);
        assert!(ok, "{output}");
        assert_eq!(output, "1\n766\n1\n766\n1\n766\n1\n254\n");
    }
}

#[test]
fn parallel_query_scalar_snapshot_transform_matches_native_behavior() {
    let source = include_str!("../example/parallel_scalar.wi");
    let value = Fixture::new(source).query("sequential", &[]);
    assert_eq!(groups(&value).len(), 1, "{value}");
    assert_eq!(groups(&value)[0]["rewrite_safety"], "proven");
    assert_eq!(groups(&value)[0]["transformation"], "snapshot_spawn_join");
    for workers in ["1", "2", "4"] {
        let (output, ok) =
            support::compile_and_run_with_env(source, &[("WILLOW_WORKERS", workers)]);
        assert!(ok, "{output}");
        assert_eq!(output, "1\ntrue\n1\ntrue\n");
    }
}

#[test]
fn parallel_query_dependency_level_transform_matches_native_behavior() {
    let source = include_str!("../example/parallel_dependency_levels.wi");
    let fixture = Fixture::new(source);
    for function in ["ordinary", "immediate"] {
        let value = fixture.query(function, &[]);
        let groups = groups(&value);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0]["operations"], serde_json::json!(["o0", "o2"]));
        assert_eq!(groups[0]["rewrite_safety"], "proven");
        let edges = value["result"]["segments"][0]["event_dependencies"]
            .as_array()
            .unwrap();
        assert!(
            edges
                .iter()
                .any(|e| e["from"] == "o0.join" && e["to"] == "o1.arguments")
        );
        assert!(
            edges
                .iter()
                .any(|e| e["from"] == "o0.arguments" && e["to"] == "o2.arguments")
        );
    }
    for workers in ["1", "2", "4"] {
        let (output, ok) =
            support::compile_and_run_with_env(source, &[("WILLOW_WORKERS", workers)]);
        assert!(ok, "{output}");
        assert_eq!(output, "1\n1\n2\n1\n1\n2\n1\n1\n2\n");
    }
}

#[test]
fn parallel_query_immediate_uses_checked_captures_and_keeps_lifetime_limits() {
    for (source, code) in [
        (
            "class Cell{pub x:i64;}fn read(c:Cell)->i64{return c.x;}fn test(c:Cell){let a=(spawn read(c)).join();let b=(spawn read(c)).join();}fn main(){}",
            "checked.proven",
        ),
        (
            "fn id(x:i64)->i64{return x;}fn test(){let f=|x:i64| x;let a=(spawn f(1)).join();let b=(spawn id(2)).join();}fn main(){}",
            "checked.proven",
        ),
        (
            "fn id(x:i64)->i64{return x;}fn test(){let t=spawn id(1);let a=t.join();let b=(spawn id(2)).join();}fn main(){}",
            "task.join",
        ),
        (
            "class Fake{pub fn join(self)->i64{return 1;}}fn test(x:Fake){let a=x.join();let b=x.join();}fn main(){}",
            "checked.proven",
        ),
        (
            "fn id(x:i64)->i64{return x;}fn test(){let a=(spawn id(1)).join();defer println(0);let b=(spawn id(2)).join();}fn main(){}",
            "cleanup.defer",
        ),
    ] {
        let value = Fixture::new(source).query("test", &[]);
        if code == "checked.proven" {
            assert!(
                groups(&value)
                    .iter()
                    .any(|g| g["rewrite_safety"] == "proven"),
                "{value}"
            );
            assert!(
                value["result"]["extended"]["opportunities"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|c| c["rewrite_safety"] == "proven"),
                "{value}"
            );
            continue;
        }
        assert!(
            groups(&value)
                .iter()
                .all(|g| g["rewrite_safety"] != "proven"),
            "{value}"
        );
        assert!(has_code(&value, code), "{value}");
    }
}

#[test]
fn parallel_query_immediate_loan_and_nested_spawn_never_prove() {
    let source = "import std::collections::Array;fn mutate(xs:&mut Array<i64>)->i64{xs[0]=1;return 1;}fn test(){let mut xs=[0];let alias=xs;let task=spawn mutate(&mut xs);let a=alias[0];let b=task.join();}fn main(){}";
    let fixture = Fixture::new(source);
    let output = fixture.run(&[
        "parallel", "test", "--source", "main.wi", "--format", "json", "--all",
    ]);
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    if output.status.success() {
        assert!(
            groups(&value)
                .iter()
                .all(|g| g["rewrite_safety"] != "proven")
        );
        assert!(has_code(&value, "memory.alias-unknown"));
    } else {
        assert_eq!(output.status.code(), Some(1));
        assert_ne!(value["status"], "ok");
    }
    let nested = Fixture::new(
        "fn id(x:i64)->i64{return x;}fn test(){let a=(spawn (spawn id(1)).join()).join();let b=(spawn id(2)).join();}fn main(){}",
    );
    let output = nested.run(&[
        "parallel", "test", "--source", "main.wi", "--format", "json", "--all",
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("E2402"));
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["status"], "error");
    assert!(value.get("result").is_none());
}
#[test]
fn parallel_query_argument_effects_prevent_overlap() {
    for (arg, code) in [
        ("noisy()", "effect.io"),
        ("waiting()", "progress.unknown"),
        ("1 / zero", "effect.panic"),
    ] {
        let f = Fixture::new(&format!(
            "fn id(x:i64)->i64{{return x;}} fn noisy()->i64{{println(1);return 1;}} fn waiting()->i64{{sleep(1);return 1;}} fn test(){{let zero = 0; let a=id({arg});let b=id(2);}} fn main(){{}}"
        ));
        let value = f.query("test", &[]);
        assert!(has_code(&value, code), "{value}");
        assert!(groups(&value).iter().all(|g| {
            g["rewrite_safety"] != "proven"
                || !g["operations"]
                    .as_array()
                    .unwrap()
                    .contains(&serde_json::json!("o1"))
        }));
    }
}
#[test]
fn parallel_query_contract_failure_is_not_hidden_by_pure_body() {
    let f = Fixture::new(
        "@pure @verified fn checked(x:i64)->i64 requires x>=0 {return x;} fn test(){let a=checked(-1);let b=checked(-2);} fn main(){}",
    );
    let value = f.query("test", &[]);
    // Pure children may overlap, but their contract failures must remain
    // visible at source-order joins. A pure body is not a no-panic proof.
    let segments = value["result"]["segments"].as_array().unwrap();
    let operations: Vec<_> = segments
        .iter()
        .flat_map(|s| s["operations"].as_array().into_iter().flatten())
        .collect();
    assert_eq!(operations.len(), 2);
    for operation in operations {
        assert!(
            operation["reasons"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["code"] == "effect.panic"),
            "{value}"
        );
    }
    assert!(
        segments
            .iter()
            .flat_map(|s| s["event_dependencies"].as_array().into_iter().flatten())
            .any(|edge| edge["from"] == "o0.join"
                && edge["to"] == "o1.join"
                && edge["reason"]["code"] == "join.order"),
        "{value}"
    );
}

#[test]
fn parallel_query_project_imports_and_filter_reuse() {
    let f =
        Fixture::new("import other; fn test(){let a=other::id(1);let b=other::id(2);} fn main(){}");
    fs::create_dir_all(f.0.join("src")).unwrap();
    fs::rename(f.0.join("main.wi"), f.0.join("src/main.wi")).unwrap();
    fs::write(
        f.0.join("src/other.wi"),
        "module other; pub fn id(x:i64)->i64{return x;}",
    )
    .unwrap();
    fs::write(f.0.join("project.toml"),"[willow]\nmanifest-version=1\n[project]\nname='parallel'\nversion='0.1.0'\nentry='src/main.wi'\n").unwrap();
    let out = f.run(&[
        "parallel",
        "test",
        "--project-dir",
        ".",
        "--format",
        "json",
        "--all",
    ]);
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(groups(&value)[0]["rewrite_safety"], "proven");
    for command in ["symbol", "effects", "refs"] {
        assert!(
            f.run(&[command, "test", "--format", "json"])
                .status
                .success()
        );
    }
    assert!(f.run(&["check", "."]).status.success());
    let manifest = f.0.join("project.toml");
    fs::write(
        &manifest,
        fs::read_to_string(&manifest)
            .unwrap()
            .replace("0.1.0", "0.2.0"),
    )
    .unwrap();
    let configured = f.run(&["parallel", "test", "--format", "json", "--all"]);
    assert!(configured.status.success());
    let configured: Value = serde_json::from_slice(&configured.stdout).unwrap();
    assert_ne!(value["revision"], configured["revision"]);
    assert_eq!(groups(&value), groups(&configured));
    fs::write(
        f.0.join("src/other.wi"),
        "module other; pub fn id(x:i64)->i64{println(x);return x;}",
    )
    .unwrap();
    let out = f.run(&["parallel", "test", "--format", "json", "--all"]);
    assert!(out.status.success());
    let changed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_ne!(value["revision"], changed["revision"]);
    assert!(has_code(&changed, "effect.io"));
    assert!(groups(&changed).is_empty());
}

#[test]
fn parallel_query_complete_dynamic_dispatch_unions_targets() {
    let f = Fixture::new(
        "fn first(x:i64)->i64{return x;} fn second(x:i64)->i64{println(x);return x;} fn test(flag:bool){let f=flag?first:second;let a=f(1);let b=f(2);} fn main(){}",
    );
    let value = f.query("test", &[]);
    assert!(
        groups(&value)
            .iter()
            .all(|g| g["rewrite_safety"] != "proven")
    );
    assert!(
        has_code(&value, "effect.io") || has_code(&value, "dispatch.incomplete"),
        "{value}"
    );
}
#[test]
fn parallel_query_paths_and_expanded_evidence_keep_revision() {
    let f = Fixture::new(PURE);
    let relative = f.query("test", &[]);
    let absolute = f.query("test", &["--absolute-paths"]);
    assert_eq!(relative["revision"], absolute["revision"]);
    assert_eq!(
        relative["result"]["selected"]["location"]["path"],
        "main.wi"
    );
    assert!(
        std::path::Path::new(
            absolute["result"]["selected"]["location"]["path"]
                .as_str()
                .unwrap()
        )
        .is_absolute()
    );
    assert_eq!(groups(&relative), groups(&absolute));
}

#[test]
fn parallel_query_task_cancellation_and_scheduler_observation_are_boundaries() {
    for body in [
        "let t=spawn id(1); t.cancel(); let stopped=t.is_cancelled();",
        "let a=sched_global_pushes();let b=sched_global_pushes();",
    ] {
        let f = Fixture::new(&format!(
            "fn id(x:i64)->i64{{return x;}} fn test(){{{body}}} fn main(){{}}"
        ));
        let value = f.query("test", &[]);
        assert!(groups(&value).is_empty());
        assert!(
            has_code(&value, "task.lifetime")
                || has_code(&value, "native.boundary")
                || has_code(&value, "dispatch.incomplete")
        );
    }
}

#[test]
fn parallel_query_bounds_and_explicit_panic_keep_exact_causes() {
    for source in [
        "import std::collections::Array;fn test(xs:Array<i64>){let a=xs[0];let b=xs[1];}fn main(){}",
        "fn test(){panic(\"stop\");}fn main(){}",
    ] {
        let f = Fixture::new(source);
        let value = f.query("test", &[]);
        assert!(has_code(&value, "effect.panic"), "{value}");
        assert!(groups(&value).is_empty());
        for segment in value["result"]["segments"].as_array().unwrap() {
            for reason in segment["reasons"].as_array().into_iter().flatten() {
                if reason["code"] == "effect.panic" {
                    let start = reason["location"]["start"].as_u64().unwrap() as usize;
                    let end = reason["location"]["end"].as_u64().unwrap() as usize;
                    let witness = &source[start..end];
                    assert!(
                        witness.contains('[') || witness.contains("panic"),
                        "{witness}"
                    );
                }
            }
        }
    }
}

const CONTRACT_BODY: &str = "let a=id(1);let b=id(2);";
const CONTRACT_TRANSFORM: &str = "let (a,b)=join(spawn id(1),spawn id(2));";
fn contract_rewrite_case(source: &str, selector: &str, error: Option<&str>) -> Value {
    let f = Fixture::new(source);
    let original = f.run(&["check", "main.wi"]);
    assert!(
        original.status.success(),
        "{}",
        String::from_utf8_lossy(&original.stderr)
    );
    let value = f.query(selector, &[]);
    assert!(!groups(&value).is_empty(), "{value}");
    assert!(
        groups(&value).iter().all(|g| g["independence"] == "proven"),
        "{value}"
    );
    if error.is_some() {
        assert!(
            groups(&value)
                .iter()
                .all(|g| g["rewrite_safety"] != "proven"),
            "{value}"
        );
        assert!(has_code(&value, "rewrite.contract"), "{value}");
    } else {
        assert!(
            groups(&value)
                .iter()
                .all(|g| g["rewrite_safety"] == "proven"),
            "{value}"
        );
    }
    fs::write(
        f.0.join("main.wi"),
        source.replace(CONTRACT_BODY, CONTRACT_TRANSFORM),
    )
    .unwrap();
    let changed = f.run(&["check", "main.wi"]);
    if let Some(code) = error {
        assert!(!changed.status.success());
        assert!(
            String::from_utf8_lossy(&changed.stderr).contains(code),
            "{}",
            String::from_utf8_lossy(&changed.stderr)
        );
    } else {
        assert!(
            changed.status.success(),
            "{}",
            String::from_utf8_lossy(&changed.stderr)
        );
    }
    value
}
#[test]
fn parallel_query_rewrite_checks_enclosing_and_transitive_effect_contracts() {
    for (attribute, error) in [
        ("@effects(no_suspend)", "E2610"),
        ("@effects(no_wait)", "E2610"),
        ("@effects(no_alloc)", "E2610"),
        ("@effects(no_panic)", "E2610"),
        ("@pure", "E2610"),
    ] {
        for transitive in [false, true] {
            let declaration = if transitive {
                format!(
                    "fn test(){{{CONTRACT_BODY}}}fn middle(){{test();}}{attribute} fn caller(){{middle();}}"
                )
            } else {
                format!("{attribute} fn test(){{{CONTRACT_BODY}}}")
            };
            let source = format!("fn id(x:i64)->i64{{return x;}}{declaration}fn main(){{}}");
            let value = contract_rewrite_case(&source, "test", Some(error));
            let reason = groups(&value)[0]["reasons"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["code"] == "rewrite.contract")
                .unwrap();
            assert_eq!(reason["certainty"], "policy");
            let origin = &reason["origin"];
            let at = origin["start"].as_u64().unwrap() as usize;
            assert!(
                source[at..].starts_with(if transitive { "caller" } else { "test" }),
                "{reason}"
            );
            if transitive {
                assert_eq!(reason["evidence_truncated"], true);
            }
        }
    }
}
#[test]
fn parallel_query_rewrite_preserves_compatible_contracts_and_spawn_masks() {
    for attribute in ["@effects(no_block)", "@effects(no_io)"] {
        contract_rewrite_case(
            &format!(
                "fn id(x:i64)->i64{{return x;}}{attribute} fn test(){{{CONTRACT_BODY}}}fn main(){{}}"
            ),
            "test",
            None,
        );
    }
    let source = format!(
        "@pure fn id(x:i64)->i64{{return x;}}fn test(){{{CONTRACT_BODY}}}@effects(no_suspend) fn caller(){{let task=spawn test();}}fn main(){{}}"
    );
    contract_rewrite_case(&source, "test", None);
    contract_rewrite_case(
        &source.replace("let task=spawn test();", "let task=spawn test();test();"),
        "test",
        Some("E2610"),
    );
    contract_rewrite_case(
        &source.replace("let task=spawn test();", "let f=test;f();"),
        "test",
        Some("E2610"),
    );
}
#[test]
fn parallel_query_rewrite_inherited_obligations_never_become_empty_proofs() {
    for source in [
        format!(
            "fn id(x:i64)->i64{{return x;}}interface I{{@effects(no_suspend) fn test(self);}}class C implements I{{pub fn test(self){{{CONTRACT_BODY}}}}}fn main(){{}}"
        ),
        format!(
            "fn id(x:i64)->i64{{return x;}}open class B{{@effects(no_alloc) pub open fn test(self){{}}}}class C extends B{{pub override fn test(self){{{CONTRACT_BODY}}}}}fn main(){{}}"
        ),
    ] {
        contract_rewrite_case(&source, "C::test", Some("E2610"));
    }
    let source = format!(
        "fn id(x:i64)->i64{{return x;}}interface I{{@effects(no_suspend)fn test(self);}}open class B{{pub open fn test(self){{{CONTRACT_BODY}}}}}class C extends B implements I{{}}fn main(){{}}"
    );
    contract_rewrite_case(&source, "B::test", Some("E2610"));
}
#[test]
fn parallel_query_rewrite_imported_caller_contract_and_invalidation() {
    let f = Fixture::new("import other;@effects(no_suspend)fn guard(){other::test();}fn main(){}");
    let other =
        format!("module other;fn id(x:i64)->i64{{return x;}}pub fn test(){{{CONTRACT_BODY}}}");
    fs::write(f.0.join("other.wi"), &other).unwrap();
    let restricted = f.query("other::test", &[]);
    assert_eq!(groups(&restricted)[0]["rewrite_safety"], "blocked");
    fs::write(
        f.0.join("other.wi"),
        other.replace(CONTRACT_BODY, CONTRACT_TRANSFORM),
    )
    .unwrap();
    let checked = f.run(&["check", "main.wi"]);
    assert!(!checked.status.success());
    assert!(String::from_utf8_lossy(&checked.stderr).contains("E2610"));
    fs::write(f.0.join("other.wi"), other).unwrap();
    fs::write(
        f.0.join("main.wi"),
        "import other;fn guard(){other::test();}fn main(){}",
    )
    .unwrap();
    let allowed = f.query("other::test", &[]);
    assert_ne!(restricted["revision"], allowed["revision"]);
    assert_eq!(groups(&allowed)[0]["rewrite_safety"], "proven");
}
fn display_location(value: &Value) -> String {
    format!(
        "{}:{}:{}",
        value["path"].as_str().unwrap(),
        value["line"],
        value["column"]
    )
}
fn assert_human_rows(text: &str) {
    for internal in [
        "Scope:",
        "Assumptions:",
        "Cancellation policy:",
        "certainty=",
        "evidence_truncated=",
        "rewrite_safety",
        "independence=",
        "coverage=",
        "Proof policy:",
        "DISCHARGED",
        "PROVEN",
        "revision=",
        "configuration=",
        "Checked opportunities",
        "benefit=",
        "proof_policy",
    ] {
        assert!(!text.contains(internal), "{internal}: {text}");
    }
    for line in text.lines() {
        if line.starts_with("More candidates available; use ") {
            continue;
        }
        assert!(line.contains("main.wi:") && line.contains(" — "), "{text}");
        assert!(
            ["ELIGIBLE", "BLOCKED", "UNKNOWN", "GRAPH GROUP"]
                .iter()
                .any(|v| line.contains(v)),
            "{line}"
        );
    }
}

#[test]
fn parallel_query_human_concise_reasons_preserve_json_evidence() {
    for body in ["let a=bad(1);let b=bad(2);", "println(1);"] {
        let f = Fixture::new(&format!(
            "fn bad(x:i64)->i64{{return x+1;}}fn test(){{{body}}}fn main(){{}}"
        ));
        let value = f.query("test", &[]);
        for explain in [false, true] {
            let mut args = vec!["parallel", "test", "--source", "main.wi", "--all"];
            if explain {
                args.push("--explain");
            }
            let output = f.run(&args);
            assert!(output.status.success());
            let human = String::from_utf8(output.stdout).unwrap();
            assert_human_rows(&human);
            assert_eq!(human.lines().count(), 1);
            assert_eq!(human.contains("; facts:"), explain);
            assert_eq!(human.contains("; assumptions:"), explain);
            assert!(
                human.contains(if body.contains("println") {
                    "move I/O after the independent computation"
                } else {
                    "independent work; can overlap with ordered joins"
                }),
                "{human}"
            );
            assert!(
                !value["result"]["assumptions"]
                    .as_array()
                    .unwrap()
                    .is_empty()
            );
            assert!(value["result"]["cancellation_policy"].is_string());
            assert_eq!(value, f.query("test", &["--explain"]));
        }
    }
}

#[test]
fn parallel_query_rewrite_checks_lock_call_scopes_and_task_boundaries() {
    let prefix =
        format!("fn id(x:i64)->i64{{return x;}}fn test(){{{CONTRACT_BODY}}}fn middle(){{test();}}");
    for body in [
        "let m=Mutex::new(0);lock m as v{test();}",
        "let m=Mutex::new(0);lock m as v{middle();}",
        "let m=Mutex::new(0);lock m as v{if true{test();}}",
        "let f=||{let m=Mutex::new(0);lock m as v{test();}};f();",
        "let m=Mutex::new(0);let f=test;lock m as v{f();}",
    ] {
        contract_rewrite_case(
            &format!("{prefix}fn main(){{{body}}}"),
            "test",
            Some("E2604"),
        );
    }
    contract_rewrite_case(
        &format!(
            "{prefix}class C{{pub init(self){{let m=Mutex::new(0);lock m as v{{test();}}}}}}fn main(){{}}"
        ),
        "test",
        Some("E2604"),
    );
    for body in [
        "let m=Mutex::new(0);lock m as v{let child=spawn test();}",
        "let m=Mutex::new(0);lock m as v{let child=spawn middle();}",
        "let m=Mutex::new(0);lock m as v{}test();",
        "let m=Mutex::new(0);lock m as v{let f=||{test();};}",
    ] {
        contract_rewrite_case(&format!("{prefix}fn main(){{{body}}}"), "test", None);
    }
}

#[test]
fn parallel_query_rewrite_cleanup_exact_execution_before_and_after_recovery() {
    for recovered in [false, true] {
        for transitive in [false, true] {
            let call = if transitive { "middle();" } else { "test();" };
            let cleanup = if recovered {
                format!("match recover(){{Some(_) => {{{call}}},None => {{}}}}")
            } else {
                call.to_owned()
            };
            let source = format!(
                "fn id(x:i64)->i64{{return x;}}fn test(){{{CONTRACT_BODY}println(a);println(b);}}fn middle(){{test();}}fn main(){{defer {{{cleanup}}}panic(\"stop\");}}"
            );
            let f = Fixture::new(&source);
            let value = f.query("test", &[]);
            let group = groups(&value)[0];
            assert_eq!(group["independence"], "proven", "{value}");
            assert_eq!(group["rewrite_safety"], "unknown", "{value}");
            let reason = group["reasons"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["code"] == "cleanup.unwind")
                .unwrap();
            assert_eq!(reason["certainty"], "unknown");
            let at = reason["origin"]["start"].as_u64().unwrap() as usize;
            assert_eq!(at, source.rfind(call).unwrap(), "{reason}");
            if transitive {
                assert_eq!(reason["evidence_truncated"], true);
            }
            let human = f.run(&["parallel", "test", "--source", "main.wi", "--explain"]);
            assert!(human.status.success());
            let human = String::from_utf8(human.stdout).unwrap();
            assert!(
                human.contains("cleanup order may change") && !human.contains("certainty="),
                "{human}"
            );
            assert!(
                human.contains(&format!("origin {}", display_location(&reason["origin"]))),
                "{human}"
            );
            for transformed in [false, true] {
                fs::write(
                    f.0.join("main.wi"),
                    if transformed {
                        source.replace(CONTRACT_BODY, CONTRACT_TRANSFORM)
                    } else {
                        source.clone()
                    },
                )
                .unwrap();
                let checked = f.run(&["check", "main.wi"]);
                assert!(
                    checked.status.success(),
                    "{}",
                    String::from_utf8_lossy(&checked.stderr)
                );
                let built = f.run(&["build", "main.wi", "-o", "program"]);
                assert!(
                    built.status.success(),
                    "{}",
                    String::from_utf8_lossy(&built.stderr)
                );
                for workers in ["1", "4"] {
                    let output = Command::new(f.0.join("program"))
                        .current_dir(&f.0)
                        .env("WILLOW_WORKERS", workers)
                        .test_output()
                        .unwrap();
                    let stdout = String::from_utf8(output.stdout).unwrap();
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    if transformed && !recovered {
                        assert!(!output.status.success());
                        let forbidden =
                            stderr.contains("suspension attempted from panic-unwinding defer");
                        // One worker must park to run the queued children. With
                        // several workers they may already be ready at join.
                        if workers == "1" {
                            assert!(forbidden, "{stderr}");
                        }
                        if forbidden {
                            assert_eq!(stdout, "");
                        } else {
                            assert_eq!(stdout, "1\n2\n");
                            assert!(stderr.contains("runtime panic: stop"), "{stderr}");
                        }
                    } else {
                        assert_eq!(stdout, "1\n2\n", "{stderr}");
                        assert_eq!(output.status.success(), recovered, "{stderr}");
                        if !recovered {
                            assert!(stderr.contains("runtime panic: stop"), "{stderr}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn parallel_query_rewrite_cleanup_scopes_and_task_boundaries() {
    let prefix =
        format!("fn id(x:i64)->i64{{return x;}}fn test(){{{CONTRACT_BODY}}}fn middle(){{test();}}");
    for body in [
        "defer test();",
        "defer {middle();}",
        "defer {let f=test;f();}",
        "defer {let f=||{test();};f();}",
        "let f=||{defer test();};f();",
        "defer {defer test();}",
    ] {
        let source = format!("{prefix}fn main(){{{body}}}");
        let value = Fixture::new(&source).query("test", &[]);
        assert_eq!(groups(&value)[0]["independence"], "proven", "{value}");
        assert_eq!(groups(&value)[0]["rewrite_safety"], "unknown", "{value}");
        assert!(has_code(&value, "cleanup.unwind"), "{value}");
    }
    for body in [
        "defer {let task=spawn test();}",
        "defer {let task=spawn middle();}",
        "defer {let f=||{test();};}",
        "defer {println(0);}test();",
    ] {
        contract_rewrite_case(&format!("{prefix}fn main(){{{body}}}"), "test", None);
    }
    // A definite contract conflict must not be replaced by cleanup uncertainty.
    let value = Fixture::new(&format!(
        "{prefix}@effects(no_suspend)fn caller(){{test();}}fn main(){{defer test();}}"
    ))
    .query("test", &[]);
    assert_eq!(groups(&value)[0]["rewrite_safety"], "blocked", "{value}");
    assert!(has_code(&value, "rewrite.contract") && has_code(&value, "cleanup.unwind"));
}

#[test]
fn parallel_extended_scopes_heap_protocol_and_map() {
    let f = Fixture::new(include_str!("../example/parallel_extended.wi"));
    for (name, count, scopes) in [
        ("fields", 1, 0),
        ("indices", 1, 0),
        ("branch", 2, 2),
        ("main::iteration", 1, 1),
        ("protocol", 1, 0),
        ("collect", 1, 1),
    ] {
        let query = f.query(name, &["--extended"]);
        assert_eq!(query["result"]["proof_policy"], "extended-v1");
        let extended = &query["result"]["extended"];
        let candidates = extended["opportunities"].as_array().unwrap();
        assert_eq!(
            candidates
                .iter()
                .filter(|c| c["rewrite_safety"] == "proven")
                .count(),
            count,
            "{name}: {query}"
        );
        assert_eq!(extended["scopes"].as_array().unwrap().len(), scopes);
        for candidate in candidates
            .iter()
            .filter(|c| c["rewrite_safety"] == "proven")
        {
            assert_eq!(candidate["independence"], "proven");
            assert_eq!(candidate["edit_available"], true);
            assert!(
                candidate["obligations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|o| o["status"] == "DISCHARGED")
            );
            for span in candidate["spans"].as_array().unwrap() {
                assert!(span["line"].as_u64().unwrap() > 0);
            }
        }
        if name == "protocol" {
            assert_eq!(
                extended["protocols"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|p| p["status"] == "proven")
                    .count(),
                2
            );
        }
        if name == "branch" {
            for candidate in candidates
                .iter()
                .filter(|c| c["rewrite_safety"] == "proven")
            {
                let spans = candidate["spans"].as_array().unwrap();
                assert!(extended["scopes"].as_array().unwrap().iter().any(|scope| {
                    spans.iter().all(|span| {
                        span["start"].as_u64() >= scope["location"]["start"].as_u64()
                            && span["end"].as_u64() <= scope["location"]["end"].as_u64()
                    })
                }));
            }
        }
        assert_eq!(f.query(name, &[])["result"]["extended"], *extended);
    }
}

#[test]
fn parallel_extended_adversarial_alias_bounds_control_and_cleanup() {
    let prefix = "import std::collections::Array; fn id(x:i64)->i64{return x;} fn store(x:&mut i64){x=7;} class Cell{pub value:i64;pub fn set(&mut self){self.value=7;}} ";
    for (definition, reason) in [
        (
            "fn subject(){let mut a=new Cell(1);let mut b=a;a.set();b.set();}",
            "LOAN_CONFLICT",
        ),
        (
            "fn subject(a:&mut Cell,b:&mut Cell){a.set();b.set();}",
            "ALIAS_UNKNOWN",
        ),
        (
            "fn subject(flag:bool){if flag{let mut a=1;let mut b=2;if flag{let mutate=||{a=7;};mutate();}store(&mut a);store(&mut b);}}",
            "ALIAS_UNKNOWN",
        ),
        (
            "fn subject(){let mut a=new Cell(1);let mut b=new Cell(2);let capture=||a.value;a.set();b.set();}",
            "ALIAS_UNKNOWN",
        ),
        (
            "fn subject(){let m=Mutex::new(0);lock m as v {let a=id(1);let b=id(2);}}",
            "LOCK_CONTEXT",
        ),
        (
            "fn subject(){let a:Array<i64>=[1,2];a.pop();store(&mut a[0]);store(&mut a[1]);}",
            "PANIC_ORDER",
        ),
        (
            "fn subject(){if true{let a=id(1);let b=id(a);}}",
            "DATA_DEPENDENCY",
        ),
        (
            "fn subject(){let a:Array<i64>=[1,2];store(&mut a[0]);store(&mut a[0]);}",
            "LOAN_CONFLICT",
        ),
        (
            "fn subject(i:i64){let a:Array<i64>=[1,2];store(&mut a[i]);store(&mut a[1]);}",
            "PANIC_ORDER",
        ),
        (
            "fn subject(){let a:Array<i64>=[1,2];store(&mut a[2]);store(&mut a[1]);}",
            "PANIC_ORDER",
        ),
        (
            "fn subject(){defer{println(0);}if true{let a=id(1);let b=id(2);}}",
            "LIFETIME_CHANGE",
        ),
        (
            "fn panic_value(x:i64)->i64{return 1/x;} fn subject(){let a=id(panic_value(0));let b=id(2);}",
            "PANIC_ORDER",
        ),
        (
            "@effects(no_suspend)fn subject(){if true{let a=id(1);let b=id(2);}}",
            "CONTRACT_CHANGE",
        ),
        (
            "fn io(x:i64)->i64{println(x);return x;} fn subject(values:FrozenArray<i64>)->Array<i64>{let mut out:Array<i64>=[];for value in values{out.push(io(value));}return out;}",
            "IO_ORDER",
        ),
        (
            "fn subject(){let a:Array<i64>=[1,2];let b=a;store(&mut a[0]);store(&mut b[0]);}",
            "LOAN_CONFLICT",
        ),
    ] {
        let f = Fixture::new(&format!("{prefix}{definition}fn main(){{}}"));
        let query = f.query("subject", &["--extended"]);
        let candidates = query["result"]["extended"]["opportunities"]
            .as_array()
            .unwrap();
        assert!(!candidates.is_empty(), "{definition}: {query}");
        assert!(
            candidates
                .iter()
                .all(|c| c["rewrite_safety"] != "proven" && c["edit_available"] == false),
            "{definition}: {query}"
        );
        assert!(
            candidates.iter().any(|c| c["obligations"]
                .as_array()
                .unwrap()
                .iter()
                .any(|o| o["reason_code"] == reason && o["witness"]["line"].as_u64().unwrap() > 0)),
            "{definition}: {query}"
        );
    }
    for definition in [
        "fn subject(flag:bool){if flag{let a=id(1);}else{let b=id(2);}}",
        "fn subject(values:FrozenArray<i64>){for value in values{let a=id(value);}}",
        "fn subject(){return;if true{let a=id(1);let b=id(2);}}",
    ] {
        let query = Fixture::new(&format!("{prefix}{definition}fn main(){{}}"))
            .query("subject", &["--extended"]);
        assert!(
            query["result"]["extended"]["opportunities"]
                .as_array()
                .unwrap()
                .is_empty(),
            "{query}"
        );
    }
}

#[test]
fn parallel_extended_formats_profiles_and_revision() {
    let f = Fixture::new(PURE);
    let baseline = f.query("test", &["--extended"]);
    let mut profile = serde_json::json!({"schema":"willow.parallel.profile.v1","revision":baseline["revision"],"compiler":baseline["result"]["extended"]["compiler"],"configuration":baseline["result"]["extended"]["configuration"],"measurements":[{"candidate_id":baseline["result"]["extended"]["opportunities"][0]["id"],"workload":"synthetic validation fixture","provenance":"unit input; not a measured performance claim","workers":2,"settings":{"test":"true"},"original":vec![serde_json::json!({"wall_ns":100,"cpu_ns":100,"peak_bytes":100});3],"candidate":vec![serde_json::json!({"wall_ns":50,"cpu_ns":100,"peak_bytes":100});3]}]});
    fs::write(
        f.0.join("profile.json"),
        serde_json::to_vec(&profile).unwrap(),
    )
    .unwrap();
    let measured = f.query("test", &["--extended", "--profile", "profile.json"]);
    let candidate = &measured["result"]["extended"]["opportunities"][0];
    assert_eq!(candidate["profitability"], "MEASURED_BENEFICIAL");
    assert_eq!(
        candidate["rewrite_safety"],
        baseline["result"]["extended"]["opportunities"][0]["rewrite_safety"]
    );
    profile["revision"] = serde_json::json!("stale");
    fs::write(
        f.0.join("profile.json"),
        serde_json::to_vec(&profile).unwrap(),
    )
    .unwrap();
    assert!(
        !f.run(&[
            "parallel",
            "test",
            "--extended",
            "--source",
            "main.wi",
            "--profile",
            "profile.json"
        ])
        .status
        .success()
    );
    for format in ["json", "ndjson", "human"] {
        let output = f.run(&[
            "parallel",
            "test",
            "--extended",
            "--source",
            "main.wi",
            "--all",
            "--format",
            format,
        ]);
        assert!(output.status.success());
        if format != "human" {
            assert_eq!(
                serde_json::from_slice::<Value>(&output.stdout).unwrap(),
                baseline
            );
        } else {
            assert_human_rows(&String::from_utf8_lossy(&output.stdout));
        }
    }
    assert!(
        !f.run(&["effects", "test", "--extended", "--source", "main.wi"])
            .status
            .success()
    );
    assert!(
        !f.run(&[
            "parallel",
            "test",
            "--profile",
            "profile.json",
            "--source",
            "main.wi"
        ])
        .status
        .success()
    );
}

#[test]
fn parallel_extended_named_handle_protocol_uses_checked_identity() {
    for (body, expected) in [
        (
            "let a=spawn id(1);let b=spawn id(2);let x=a.join();let y=b.join();",
            2,
        ),
        ("let a=spawn id(1);let alias=a;let x=alias.join();", 0),
        ("let a=spawn id(1);if true{}let x=a.join();", 0),
        (
            "let mut a=spawn id(1);let b=spawn id(2);a=b;let x=a.join();",
            0,
        ),
        ("let a=spawn id(1);if flag{let x=a.join();}", 0),
        (
            "let a=spawn id(1);if flag{let x=a.join();}else{let y=a.join();}",
            0,
        ),
        ("if flag{let a=spawn id(1);let x=a.join();}", 1),
    ] {
        let query = Fixture::new(&format!(
            "fn id(x:i64)->i64{{return x;}}fn subject(flag:bool){{{body}}}fn main(){{}}"
        ))
        .query("subject", &["--extended"]);
        let protocols = query["result"]["extended"]["protocols"].as_array().unwrap();
        let matched: Vec<_> = protocols
            .iter()
            .filter(|p| p["kind"] == "handle_join")
            .collect();
        assert_eq!(matched.len(), expected, "{body}: {query}");
        for protocol in matched {
            assert_eq!(protocol["status"], "unknown");
            assert_eq!(protocol["reason"]["certainty"], "known");
            assert!(
                protocol["reason"]["origin"]["start"].as_u64()
                    < protocol["reason"]["location"]["start"].as_u64()
            );
        }
    }
}

#[test]
fn parallel_extended_reassigned_array_has_new_bounded_identity() {
    let f = Fixture::new(
        "import std::collections::Array; fn set(x:&mut i64){x=7;} fn subject(){let mut a:Array<i64>=[1];let old=a;a=[2,3];set(&mut old[0]);set(&mut a[1]);} fn main(){}",
    );
    let query = f.query("subject", &["--extended"]);
    let candidates = query["result"]["extended"]["opportunities"]
        .as_array()
        .unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0]["rewrite_safety"], "proven", "{query}");
}

#[test]
fn parallel_extended_entry_facts_survive_only_sound_scope_edges() {
    let prefix = "import std::collections::Array; class Pair{pub left:i64;pub right:i64;pub fn touch(&mut self)->bool{self.left=3;return true;}} fn store(x:&mut i64){x=7;} fn shrink(a:&mut Array<i64>)->bool{a.pop();return true;} fn replace(x:&mut Pair,y:Pair)->bool{x=y;return true;} ";
    for (body, proven) in [
        (
            "let pair=new Pair(1,2);if flag{store(&mut pair.left);store(&mut pair.right);}",
            true,
        ),
        (
            "let pair=new Pair(1,2);if flag{if flag{store(&mut pair.left);store(&mut pair.right);}}",
            true,
        ),
        (
            "let pair=new Pair(1,2);if flag{store(&mut pair.left);store(&mut pair.left);}else{store(&mut pair.left);store(&mut pair.right);}",
            true,
        ),
        (
            "let a:Array<i64>=[1,2];if flag{store(&mut a[0]);store(&mut a[1]);}",
            true,
        ),
        (
            "let pair=new Pair(1,2);for value in values{store(&mut pair.left);store(&mut pair.right);}",
            false,
        ),
        (
            "let a:Array<i64>=[1,2];for value in values{store(&mut a[0]);store(&mut a[1]);}",
            false,
        ),
        (
            "let pair=new Pair(1,2);let mut count=0;while count<2{store(&mut pair.left);store(&mut pair.right);count=count+1;}",
            false,
        ),
        (
            "let mut a:Array<i64>=[1,2];if shrink(&mut a){store(&mut a[0]);store(&mut a[1]);}",
            false,
        ),
        (
            "let a:Array<i64>=[1,2];for value in values{store(&mut a[0]);store(&mut a[1]);a.pop();}",
            false,
        ),
        (
            "let mut a:Array<i64>=[1,2];while shrink(&mut a){store(&mut a[0]);store(&mut a[1]);}",
            false,
        ),
        (
            "let mut a=new Pair(1,2);let b=new Pair(3,4);for value in values{store(&mut a.left);store(&mut b.left);a=b;}",
            false,
        ),
        (
            "for value in values{let mut a=new Pair(1,2);let b=new Pair(3,4);for other in values{store(&mut a.left);store(&mut b.left);a=b;}}",
            false,
        ),
        (
            "let mut a=new Pair(1,2);let b=new Pair(3,4);if replace(&mut a,b){store(&mut a.left);store(&mut b.left);}",
            false,
        ),
        (
            "let mut pair=new Pair(1,2);if pair.touch(){store(&mut pair.left);store(&mut pair.right);}",
            true,
        ),
    ] {
        let source =
            format!("{prefix}fn subject(flag:bool,values:FrozenArray<i64>){{{body}}}fn main(){{}}");
        let q = Fixture::new(&source).query("subject", &["--extended"]);
        let candidates = q["result"]["extended"]["opportunities"].as_array().unwrap();
        assert!(!candidates.is_empty(), "{body}: {q}");
        assert_eq!(
            candidates.iter().any(|c| c["rewrite_safety"] == "proven"),
            proven,
            "{body}: {q}"
        );
        if body.contains("else") {
            assert_eq!(
                candidates
                    .iter()
                    .filter(|c| c["rewrite_safety"] == "proven")
                    .count(),
                1,
                "{q}"
            );
            assert!(
                candidates.iter().any(|c| c["independence"] == "blocked"),
                "{q}"
            );
        }
    }
}

#[test]
fn parallel_extended_dependency_proof_is_separate_from_schedule_safety() {
    for (definition, safety) in [
        (
            // Possible panics are observed at source-order joins.
            "fn div(x:i64)->i64{return 1/x;}fn subject(x:i64,y:i64){div(x);div(y);}",
            "proven",
        ),
        (
            "fn id(x:i64)->i64{return x;}@effects(no_suspend)fn subject(x:i64,y:i64){id(x);id(y);}",
            "blocked",
        ),
        (
            // Pure calls may run concurrently even when termination is unknown.
            "fn recurse(x:i64)->i64{return recurse(x);}fn subject(x:i64,y:i64){recurse(x);recurse(y);}",
            "proven",
        ),
    ] {
        let q =
            Fixture::new(&format!("{definition}fn main(){{}}")).query("subject", &["--extended"]);
        let c = &q["result"]["extended"]["opportunities"][0];
        assert_eq!(c["independence"], "proven", "{q}");
        assert_eq!(c["rewrite_safety"], safety, "{q}");
        assert_eq!(c["edit_available"], safety == "proven", "{q}");
    }
}

#[test]
fn parallel_human_verdicts_and_locations_for_both_commands() {
    for (body, verdict, hint) in [
        ("let a=id(1);let b=id(2);", "ELIGIBLE", "independent work"),
        (
            "let a=risky(1);let b=risky(2);",
            "ELIGIBLE",
            "independent work",
        ),
        (
            "let a=spin(1);let b=spin(2);",
            "ELIGIBLE",
            "independent work",
        ),
        (
            "let a=noisy(1);let b=noisy(2);",
            "BLOCKED",
            "I/O order is observable",
        ),
    ] {
        let f = Fixture::new(&format!(
            "fn noisy(x:i64)->i64{{println(x);return x;}}fn id(x:i64)->i64{{return x;}}fn risky(x:i64)->i64{{return x+1;}}fn spin(x:i64)->i64{{return spin(x);}}fn subject(){{{body}}}fn main(){{}}"
        ));
        for prefix in [vec!["parallel"], vec!["suggest", "parallel"]] {
            let mut args = prefix;
            args.extend(["subject", "--source", "main.wi", "--all", "--explain"]);
            let output = f.run(&args);
            assert!(output.status.success());
            let text = String::from_utf8(output.stdout).unwrap();
            assert_human_rows(&text);
            assert_eq!(text.lines().count(), 1, "{text}");
            assert!(text.contains(verdict) && text.contains(hint), "{text}");
            if verdict != "ELIGIBLE" {
                assert!(text.contains(" at main.wi:1:"), "{text}");
            }
            args.extend(["--format", "json"]);
            let output = f.run(&args);
            assert!(output.status.success());
            let json: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert!(json["result"]["assumptions"].is_array());
            let candidate = if args[0] == "suggest" {
                &json["result"]["candidates"][0]
            } else {
                &json["result"]["extended"]["opportunities"][0]
            };
            assert!(candidate["id"].is_string());
            assert!(!candidate["obligations"].as_array().unwrap().is_empty());
            assert_eq!(
                text.contains(candidate["id"].as_str().unwrap()),
                verdict == "ELIGIBLE"
            );
        }
    }
}

#[test]
fn parallel_joined_panic_and_progress_perspectives() {
    let cases = [
        (
            "overflow",
            "fn work(x:i64)->i64{return x+1;}",
            "work(x)",
            true,
        ),
        (
            "division",
            "fn work(x:i64)->i64{return 1/x;}",
            "work(x)",
            true,
        ),
        (
            "explicit",
            "fn work(x:i64)->i64{panic(\"stop\");}",
            "work(x)",
            true,
        ),
        (
            "bounded_loop",
            "fn work(x:i64)->i64{let mut n=0;for i in 0..x {n=n+i;}return n;}",
            "work(x)",
            true,
        ),
        (
            "while_loop",
            "fn work(x:i64)->i64{let mut n=x;while n>0{n=n-1;}return n;}",
            "work(x)",
            true,
        ),
        (
            "recursive",
            "fn work(x:i64)->i64{if x==0{return 1;}return work(x-1);}",
            "work(x)",
            true,
        ),
        (
            "divergent",
            "fn work(x:i64)->i64{return work(x);}",
            "work(x)",
            true,
        ),
        (
            "argument_overflow",
            "fn work(x:i64)->i64{return x;}",
            "work(x+1)",
            false,
        ),
        (
            "argument_call",
            "fn fail(x:i64)->i64{return 1/x;}fn work(x:i64)->i64{return x;}",
            "work(fail(x))",
            false,
        ),
        (
            "io",
            "fn work(x:i64)->i64{println(x);return x+1;}",
            "work(x)",
            false,
        ),
        (
            "transitive_io",
            "fn noisy(x:i64){println(x);}fn work(x:i64)->i64{noisy(x);return x;}",
            "work(x)",
            false,
        ),
        (
            "wait",
            "fn work(x:i64)->i64{yield();return x;}",
            "work(x)",
            false,
        ),
    ];
    for (name, declarations, call, eligible) in cases {
        let f = Fixture::new(&format!(
            "{declarations} fn subject(x:i64){{let a={call};let b={call};}}fn main(){{}}"
        ));
        let query = f.query("subject", &[]);
        let opportunities = query["result"]["extended"]["opportunities"]
            .as_array()
            .unwrap();
        assert_eq!(opportunities.len(), 1, "{name}: {query}");
        assert_eq!(
            opportunities[0]["rewrite_safety"] == "proven",
            eligible,
            "{name}: {query}"
        );
    }
}

#[test]
fn parallel_joined_frozen_bounds_and_mutable_effects() {
    for (source, eligible) in [
        (
            "fn work(x:FrozenArray<i64>)->i64{return x[9];}fn subject(x:FrozenArray<i64>){let a=work(x);let b=work(x);}",
            true,
        ),
        (
            "fn work(x:AtomicI64)->i64{return x.load()+1;}fn subject(x:AtomicI64){let a=work(x);let b=work(x);}",
            false,
        ),
        (
            "class C{pub n:i64;}fn work(x:&mut C){x.n=x.n+1;}fn subject(){let mut x=new C(0);let mut y=new C(0);work(&mut x);work(&mut y);}",
            false,
        ),
    ] {
        let f = Fixture::new(&format!("{source}fn main(){{}}"));
        let q = f.query("subject", &[]);
        assert_eq!(
            q["result"]["extended"]["opportunities"][0]["rewrite_safety"] == "proven",
            eligible,
            "{q}"
        );
    }
}

#[test]
fn parallel_std_builtin_value_summaries() {
    // Each row exercises checked capture, transitive progress, and both public queries.
    let cases = [
        ("wrapping_mul", "i64", "x.wrapping_mul(3)"),
        ("wrapping_add", "i64", "x.wrapping_add(3)"),
        ("wrapping_sub", "i64", "x.wrapping_sub(3)"),
        ("wrapping_neg", "i64", "x.wrapping_neg()"),
        ("checked_mul", "i64", "x.checked_mul(3)"),
        ("checked_add", "i64", "x.checked_add(3)"),
        ("checked_sub", "i64", "x.checked_sub(3)"),
        ("checked_neg", "i64", "x.checked_neg()"),
        ("narrow_wrapping", "u8", "x.wrapping_mul(3)"),
        ("widen", "u8", "x.to_i64()"),
        ("convert_wrapping", "i64", "x.wrapping_to_u8()"),
        ("convert_checked", "i64", "x.checked_to_u8()"),
        ("integer_string", "i64", "x.to_string()"),
        ("float_string", "f64", "x.to_string()"),
        ("bool_string", "bool", "x.to_string()"),
        ("scalar_string", "u8", "x.to_string()"),
        ("string_identity", "String", "x.to_string()"),
        ("string_length", "String", "x.len()"),
        ("contains", "String", "x.contains(\"a\")"),
        ("starts_with", "String", "x.starts_with(\"a\")"),
        ("ends_with", "String", "x.ends_with(\"a\")"),
        ("find", "String", "x.find(\"a\")"),
        ("trim", "String", "x.trim()"),
        ("trim_start", "String", "x.trim_start()"),
        ("trim_end", "String", "x.trim_end()"),
        ("lower", "String", "x.to_lower()"),
        ("upper", "String", "x.to_upper()"),
        ("split", "String", "x.split(\",\")"),
        ("frozen_length", "FrozenArray<i64>", "x.len()"),
    ];
    for (name, ty, expr) in cases {
        let fixture = Fixture::new(&format!(
            "fn leaf(x:{ty}){{let value={expr};}} fn outer(x:{ty}){{leaf(x);}} fn subject(x:{ty}){{outer(x);outer(x);}} fn main(){{}}"
        ));
        let report = fixture.query("subject", &[]);
        let pairs = report["result"]["extended"]["opportunities"]
            .as_array()
            .unwrap();
        assert_eq!(pairs.len(), 1, "{name}: {report}");
        assert_eq!(pairs[0]["rewrite_safety"], "proven", "{name}: {report}");
        let leaf = fixture.query("leaf", &[]);
        assert!(!has_code(&leaf, "native.boundary"), "{name}: {leaf}");
        assert!(!has_code(&leaf, "progress.unknown"), "{name}: {leaf}");
        let output = fixture.run(&[
            "suggest",
            "parallel",
            "subject",
            "--source",
            "main.wi",
            "--format",
            "json",
            "--all",
            "--explain",
        ]);
        assert!(
            output.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let suggestion: Value = serde_json::from_slice(&output.stdout).unwrap();
        let candidates = suggestion["result"]["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 1, "{name}: {suggestion}");
        assert_eq!(
            candidates[0]["eligibility"], "ELIGIBLE",
            "{name}: {suggestion}"
        );
        assert_eq!(
            pairs[0]["obligations"], candidates[0]["obligations"],
            "{name}"
        );
    }
}

#[test]
fn parallel_std_builtin_effects_remain_visible() {
    let cases = [
        (
            "substring",
            "fn leaf(x:String){let v=x.substring(0,1);} fn subject(x:String){leaf(x);leaf(x);}",
            Some("effect.panic"),
        ),
        (
            "byte_at",
            "fn leaf(x:String){let v=x.byte_at(0);} fn subject(x:String){leaf(x);leaf(x);}",
            Some("effect.panic"),
        ),
        (
            "repeat",
            "fn leaf(x:String){let v=x.repeat(2);} fn subject(x:String){leaf(x);leaf(x);}",
            Some("effect.panic"),
        ),
        (
            "replace",
            "fn leaf(x:String){let v=x.replace(\"a\",\"b\");} fn subject(x:String){leaf(x);leaf(x);}",
            Some("effect.panic"),
        ),
        (
            "nested_io",
            "fn side()->i64{println(1);return 3;} fn leaf(x:i64){let v=x.wrapping_mul(side());} fn subject(x:i64){leaf(x);leaf(x);}",
            Some("effect.io"),
        ),
        (
            "nested_panic",
            "fn leaf(x:i64){let v=x.wrapping_mul(3/x);} fn subject(x:i64){leaf(x);leaf(x);}",
            Some("effect.panic"),
        ),
        (
            "lookalike",
            "class C{pub fn wrapping_mul(self, x:i64)->i64{println(x);return x;}} fn subject(c:C){let a=c.wrapping_mul(3);let b=c.wrapping_mul(4);}",
            Some("effect.io"),
        ),
        (
            "array_push",
            "fn leaf(a:&mut Array<i64>){a.push(1);} fn subject(){let mut a=[0];leaf(&mut a);leaf(&mut a);}",
            Some("effect.panic"),
        ),
        (
            "array_fill",
            "fn leaf(a:&mut Array<i64>){a.fill(1);} fn subject(){let mut a=[0];leaf(&mut a);leaf(&mut a);}",
            Some("effect.panic"),
        ),
        (
            "array_length_alias",
            "fn leaf(a:Array<i64>){let n=a.len();} fn subject(){let a=[0];leaf(a);leaf(a);}",
            None,
        ),
        (
            "atomic",
            "fn leaf(a:&mut AtomicI64){a.store(1);} fn subject(a:&mut AtomicI64){leaf(&mut a);leaf(&mut a);}",
            Some("sync.atomic"),
        ),
        (
            "channel",
            "fn leaf(c:&mut Channel<i64>){c.send(1);} fn subject(c:&mut Channel<i64>){leaf(&mut c);leaf(&mut c);}",
            Some("sync.channel"),
        ),
    ];
    for (name, source, reason) in cases {
        let fixture = Fixture::new(&format!(
            "import std::collections::Array; {source} fn main(){{}}"
        ));
        let report = fixture.query("subject", &[]);
        let pairs = report["result"]["extended"]["opportunities"]
            .as_array()
            .unwrap();
        assert_eq!(pairs.len(), 1, "{name}: {report}");
        let Some(reason) = reason else {
            // Read-only array arguments can share a scoped task loan. Verify
            // the proposed safety against the checker's actual rewrite form.
            assert_eq!(pairs[0]["rewrite_safety"], "proven", "{name}: {report}");
            let rewritten = source.replace(
                "leaf(a);leaf(a);",
                "let first=spawn leaf(a);let second=spawn leaf(a);first.join();second.join();",
            );
            assert_ne!(rewritten, source);
            fs::write(
                fixture.0.join("main.wi"),
                format!("import std::collections::Array; {rewritten} fn main(){{}}"),
            )
            .unwrap();
            let checked = fixture.run(&["check", "main.wi"]);
            assert!(
                checked.status.success(),
                "{}",
                String::from_utf8_lossy(&checked.stderr)
            );
            continue;
        };
        if matches!(
            name,
            "substring" | "byte_at" | "repeat" | "replace" | "nested_panic"
        ) {
            // Pure child panics are observed by joins in source order.
            assert_eq!(pairs[0]["rewrite_safety"], "proven", "{name}: {report}");
            let rewritten = source.replace(
                "leaf(x);leaf(x);",
                "let first=spawn leaf(x);let second=spawn leaf(x);first.join();second.join();",
            );
            assert_ne!(rewritten, source);
            fs::write(
                fixture.0.join("main.wi"),
                format!("{rewritten} fn main(){{}}"),
            )
            .unwrap();
            let checked = fixture.run(&["check", "main.wi"]);
            assert!(
                checked.status.success(),
                "{}",
                String::from_utf8_lossy(&checked.stderr)
            );
        } else {
            assert_ne!(pairs[0]["rewrite_safety"], "proven", "{name}: {report}");
        }
        assert!(
            has_code(&report, reason)
                || pairs[0]["obligations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|o| o["reason_code"] == reason),
            "{name}: {report}"
        );
    }
}

#[test]
fn parallel_std_builtin_array_storage_summaries() {
    for (index, source) in [
        "fn leaf(a:Array<i64>){let n=a.len();} fn subject(){let a=[1];let b=[2];leaf(a);leaf(b);}",
        "fn leaf(a:Array<i64>){let n=a.len();} fn subject(a:Array<i64>,b:Array<i64>){leaf(a);leaf(b);}",
        "fn leaf(a:&mut Array<i64>){a.push(1);} fn subject(){let mut a=[1];let mut b=[2];leaf(&mut a);leaf(&mut b);}",
        "fn leaf(a:Array<i64>){let b=a.freeze();} fn subject(){let a=[1];let b=[2];leaf(a);leaf(b);}",
    ].into_iter().enumerate() {
        let fixture = Fixture::new(&format!(
            "import std::collections::Array; {source} fn main(){{}}"
        ));
        let leaf = fixture.query("leaf", &[]);
        assert!(!has_code(&leaf, "native.boundary"), "{source}: {leaf}");
        let report = fixture.query("subject", &[]);
        assert!(!has_code(&report, "native.boundary"), "{source}: {report}");
        let pairs = report["result"]["extended"]["opportunities"].as_array().unwrap();
        assert_eq!(pairs.len(), 1, "{source}: {report}");
        // Length reads can share loans; freezing disjoint local arrays is also safe.
        // The mutating push case still carries a panic obligation.
        if index != 2 {
            assert_eq!(pairs[0]["rewrite_safety"], "proven", "{source}: {report}");
            let rewritten = source.replace(
                "leaf(a);leaf(b);",
                "let first=spawn leaf(a);let second=spawn leaf(b);first.join();second.join();",
            );
            assert_ne!(rewritten, source);
            fs::write(fixture.0.join("main.wi"), format!(
                "import std::collections::Array; {rewritten} fn main(){{}}"
            )).unwrap();
            let checked = fixture.run(&["check", "main.wi"]);
            assert!(checked.status.success(), "{}", String::from_utf8_lossy(&checked.stderr));
        } else {
            assert_ne!(pairs[0]["rewrite_safety"], "proven", "{source}: {report}");
        }

    }
}

#[test]
fn parallel_std_builtin_returned_optional_scalars() {
    for (ty, result, expression) in [
        ("i64", "Option<i64>", "x.checked_mul(3)"),
        ("i64", "Option<u8>", "x.checked_to_u8()"),
        ("String", "Option<i64>", "x.find(\"a\")"),
    ] {
        let fixture = Fixture::new(&format!(
            "fn leaf(x:{ty})->{result}{{return {expression};}} fn subject(x:{ty}){{let a=leaf(x);let b=leaf(x);}} fn main(){{}}"
        ));
        let report = fixture.query("subject", &[]);
        let pairs = report["result"]["extended"]["opportunities"]
            .as_array()
            .unwrap();
        assert_eq!(pairs.len(), 1, "{report}");
        assert_eq!(pairs[0]["rewrite_safety"], "proven", "{report}");
    }
}

#[test]
fn parallel_readonly_array_verdicts_and_write_witnesses() {
    let readers = "fn read(xs:Array<i64>)->i64{return xs.len();} fn forward(xs:Array<i64>)->i64{return read(xs);} fn write(xs:&mut Array<i64>){xs[0]=2;}";
    let cases = [
        (
            "parameter",
            "fn subject(xs:Array<i64>){let a=read(xs);let b=read(xs);}",
            true,
        ),
        (
            "local",
            "fn subject(){let xs=[1];let a=read(xs);let b=read(xs);}",
            true,
        ),
        (
            "empty",
            "fn subject(){let xs:Array<i64>=[];let a=read(xs);let b=read(xs);}",
            true,
        ),
        (
            "alias",
            "fn subject(){let xs=[1];let ys=xs;let a=read(xs);let b=read(ys);}",
            true,
        ),
        (
            "parameter_alias",
            "fn subject(xs:Array<i64>){let ys=xs;let a=read(xs);let b=read(ys);}",
            true,
        ),
        (
            "three",
            "fn subject(xs:Array<i64>){let a=read(xs);let b=read(xs);let c=read(xs);}",
            true,
        ),
        (
            "forward",
            "fn subject(xs:Array<i64>){let a=forward(xs);let b=read(xs);}",
            true,
        ),
        (
            "different_parameters",
            "fn subject(xs:Array<i64>,ys:Array<i64>){let a=read(xs);let b=read(ys);}",
            true,
        ),
        (
            "mutable_binding_readers",
            "fn subject(){let mut xs=[1];let a=read(xs);let b=read(xs);}",
            true,
        ),
        (
            "duplicate_argument",
            "fn both(xs:Array<i64>,ys:Array<i64>)->i64{return xs.len()+ys.len();} fn subject(xs:Array<i64>){let a=both(xs,xs);let b=read(xs);}",
            true,
        ),
        (
            "strings",
            "fn text(xs:Array<String>)->i64{return xs.len();} fn subject(xs:Array<String>){let a=text(xs);let b=text(xs);}",
            true,
        ),
        (
            "generic",
            "fn size<T>(xs:Array<T>)->i64{return xs.len();} fn subject(xs:Array<i64>){let a=size(xs);let b=size(xs);}",
            true,
        ),
        (
            "write_left",
            "fn subject(){let mut xs=[1];write(&mut xs);let b=read(xs);}",
            false,
        ),
        (
            "write_right",
            "fn subject(){let mut xs=[1];let a=read(xs);write(&mut xs);}",
            false,
        ),
        (
            "both_write",
            "fn subject(){let mut xs=[1];write(&mut xs);write(&mut xs);}",
            false,
        ),
        (
            "unused_mut_loan",
            "fn loan(xs:&mut Array<i64>){} fn subject(){let mut xs=[1];loan(&mut xs);let b=read(xs);}",
            false,
        ),
        (
            "mutating_method",
            "fn subject(){let xs=[1];xs.push(2);let b=read(xs);}",
            false,
        ),
        (
            "field",
            "class Holder{pub xs:Array<i64>;} fn subject(h:Holder){let a=read(h.xs);let b=read(h.xs);}",
            false,
        ),
        (
            "field_alias",
            "class Holder{pub xs:Array<i64>;} fn subject(h:Holder){let xs=h.xs;let a=read(xs);let b=read(xs);}",
            false,
        ),
        (
            "nested_mutable",
            "fn rows(xs:Array<Array<i64>>)->i64{return xs.len();} fn subject(xs:Array<Array<i64>>){let a=rows(xs);let b=rows(xs);}",
            true,
        ),
        (
            "returned_alias",
            "fn same(xs:Array<i64>)->Array<i64>{return xs;} fn subject(){let xs=same([1]);let a=read(xs);let b=read(xs);}",
            false,
        ),
        (
            "escaped_capture",
            "fn subject(){let xs=[1];let keep=||xs.len();let a=read(xs);let b=read(xs);}",
            false,
        ),
        (
            "io",
            "fn noisy(xs:Array<i64>)->i64{println(1);return xs.len();} fn subject(xs:Array<i64>){let a=noisy(xs);let b=read(xs);}",
            false,
        ),
        (
            "mutable_parameter",
            "fn subject(xs:&mut Array<i64>){let a=read(xs);let b=read(xs);}",
            false,
        ),
        (
            "conditional_parameter_operand",
            "fn subject(xs:Array<i64>){let a=read(true?xs:xs);let b=read(xs);}",
            false,
        ),
        (
            "unused_readonly_parameter",
            "fn ignore(xs:Array<i64>)->i64{return 1;} fn subject(xs:Array<i64>){let a=ignore(xs);let b=ignore(xs);}",
            true,
        ),
    ];
    for (name, body, eligible) in cases {
        let source = format!("import std::collections::Array; {readers} {body} fn main(){{}}");
        let fixture = Fixture::new(&source);
        let out = fixture.run(&[
            "suggest",
            "parallel",
            "subject",
            "--source",
            "main.wi",
            "--format",
            "json",
            "--all",
            "--explain",
            "--include-unknown",
        ]);
        assert!(
            out.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        let candidates = report["result"]["candidates"].as_array().unwrap();
        let candidate = candidates.last().expect(name);
        assert_eq!(
            candidate["eligibility"],
            if eligible { "ELIGIBLE" } else { "BLOCKED" },
            "{name}: {candidate}"
        );
        let graph = fixture.query("subject", &[]);
        let pair = graph["result"]["extended"]["opportunities"]
            .as_array()
            .unwrap()
            .last()
            .unwrap();
        assert_eq!(
            pair["rewrite_safety"],
            if eligible { "proven" } else { "blocked" },
            "{name}: {pair}"
        );
        assert_eq!(pair["edit_available"], eligible, "{name}");
        if eligible {
            validate_readonly_candidate(&fixture, &report, candidate, name);
        }
        if name.starts_with("write_") || name == "unused_mut_loan" {
            let obligation = candidate["obligations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|o| o["reason_code"] == "LOAN_CONFLICT")
                .unwrap();
            let start = obligation["witness"]["start"].as_u64().unwrap() as usize;
            assert!(source[..start].ends_with("&mut "), "{name}: {obligation}");
            for command in [
                vec!["parallel", "subject"],
                vec!["suggest", "parallel", "subject"],
            ] {
                let mut args = command;
                args.extend(["--source", "main.wi", "--all", "--explain"]);
                let out = fixture.run(&args);
                let human = String::from_utf8(out.stdout).unwrap();
                assert!(
                    human.contains("&mut") && !human.contains("disjoint fields"),
                    "{name}: {human}"
                );
            }
        }
    }
}

fn validate_readonly_candidate(fixture: &Fixture, report: &Value, candidate: &Value, name: &str) {
    let prepared = fixture.run(&[
        "suggest",
        "parallel",
        "--source",
        "main.wi",
        "--format",
        "json",
        "--revision",
        report["revision"].as_str().unwrap(),
        "--prepare",
        candidate["id"].as_str().unwrap(),
    ]);
    assert!(
        prepared.status.success(),
        "{name}: {}",
        String::from_utf8_lossy(&prepared.stderr)
    );
    let prepared: Value = serde_json::from_slice(&prepared.stdout).unwrap();
    let transaction = prepared["result"]["transaction"].as_str().unwrap();
    let validated = fixture.run(&["edit", "validate", "--transaction", transaction]);
    assert!(
        validated.status.success(),
        "{name}: {} {}",
        String::from_utf8_lossy(&validated.stdout),
        String::from_utf8_lossy(&validated.stderr)
    );
}

fn validate_blocked_readonly_candidate(
    fixture: &Fixture,
    report: &Value,
    candidate: &Value,
    name: &str,
    source: &str,
    reads: &str,
) {
    let prepared = fixture.run(&[
        "suggest",
        "parallel",
        "--source",
        "main.wi",
        "--format",
        "json",
        "--revision",
        report["revision"].as_str().unwrap(),
        "--prepare",
        candidate["id"].as_str().unwrap(),
    ]);
    assert!(
        !prepared.status.success(),
        "blocked edit must not prepare: {name}"
    );
    // Independently check the overlapping shape rejected by provenance.
    // This exercises edit/checker agreement without bypassing edit policy.
    fs::write(
        fixture.0.join("main.wi"),
        source.replace(
            reads,
            "let ta=spawn read(xs);let tb=spawn read(xs);let a=ta.join();let b=tb.join();",
        ),
    )
    .unwrap();
    let checked = fixture.run(&["check", "main.wi"]);
    // Advice requires whole-body private provenance. The checker can
    // additionally accept an unrelated object read after both joins;
    // the same read before the loans still invalidates their proof.
    let accepted_after_join = name == "object_input_after";
    assert_eq!(
        checked.status.success(),
        accepted_after_join,
        "{name}: {}",
        String::from_utf8_lossy(&checked.stderr)
    );
    if !accepted_after_join {
        assert!(
            String::from_utf8_lossy(&checked.stderr).contains("E2408"),
            "{name}: {}",
            String::from_utf8_lossy(&checked.stderr)
        );
    }
}

#[test]
fn parallel_readonly_array_whole_body_provenance_matches_edit_validation() {
    let reads = "let a=read(xs);let b=read(xs);";
    for (name, signature, prefix, suffix, eligible) in [
        (
            "mutable_input_after",
            "xs:Array<i64>,ys:&mut Array<i64>",
            "",
            "ys[0]=2;",
            false,
        ),
        (
            "mutable_input_before",
            "xs:Array<i64>,ys:&mut Array<i64>",
            "ys[0]=2;",
            "",
            false,
        ),
        (
            "unused_mutable_input",
            "xs:Array<i64>,ys:&mut Array<i64>",
            "",
            "",
            true,
        ),
        (
            "object_input_after",
            "xs:Array<i64>,holder:Holder",
            "",
            "println(holder.xs.len());",
            false,
        ),
        (
            "object_input_before",
            "xs:Array<i64>,holder:Holder",
            "println(holder.xs.len());",
            "",
            false,
        ),
        (
            "unused_object_input",
            "xs:Array<i64>,holder:Holder",
            "",
            "",
            true,
        ),
        (
            "parameter_capture_before",
            "xs:Array<i64>",
            "let keep=||xs.len();",
            "",
            false,
        ),
        (
            "parameter_capture_after",
            "xs:Array<i64>",
            "",
            "let keep=||xs.len();",
            false,
        ),
        (
            "local_capture_before",
            "",
            "let xs=[1];let keep=||xs.len();",
            "",
            false,
        ),
        (
            "local_capture_after",
            "",
            "let xs=[1];",
            "let keep=||xs.len();",
            false,
        ),
        (
            "parameter_alias_capture",
            "xs:Array<i64>",
            "let ys=xs;",
            "let keep=||ys.len();",
            false,
        ),
        (
            "local_alias_capture",
            "",
            "let xs=[1];let ys=xs;",
            "let keep=||ys.len();",
            false,
        ),
        (
            "conditional_parameter_capture",
            "xs:Array<i64>",
            "",
            "if true {let keep=||xs.len();}",
            false,
        ),
        (
            "conditional_local_capture",
            "",
            "let xs=[1];",
            "if true {let keep=||xs.len();}",
            false,
        ),
        (
            "retaining_call_after",
            "xs:Array<i64>",
            "",
            "let alias=retain(xs);",
            false,
        ),
        (
            "nonretaining_call_after",
            "xs:Array<i64>",
            "",
            "let c=read(xs);",
            true,
        ),
        (
            "local_unrelated_object_after",
            "holder:Holder",
            "let xs=[1];",
            "println(holder.xs.len());",
            true,
        ),
        (
            "local_capture_new_value",
            "",
            "let mut xs=[1];",
            "xs=[2];let keep=||xs.len();",
            true,
        ),
    ] {
        let source = format!(
            "import std::collections::Array;class Holder{{pub xs:Array<i64>;}}fn read(xs:Array<i64>)->i64{{return xs.len();}}fn retain(xs:Array<i64>)->Array<i64>{{return xs;}}fn subject({signature}){{{prefix}{reads}{suffix}}}fn main(){{}}"
        );
        let fixture = Fixture::new(&source);
        let out = fixture.run(&[
            "suggest",
            "parallel",
            "subject",
            "--source",
            "main.wi",
            "--format",
            "json",
            "--all",
            "--explain",
        ]);
        assert!(
            out.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        let candidate = &report["result"]["candidates"][0];
        assert_eq!(
            candidate["eligibility"],
            if eligible { "ELIGIBLE" } else { "BLOCKED" },
            "{name}: {report}"
        );
        let graph = fixture.query("subject", &[]);
        let pair = &graph["result"]["extended"]["opportunities"][0];
        assert_eq!(
            pair["rewrite_safety"],
            if eligible { "proven" } else { "blocked" },
            "{name}: {graph}"
        );
        assert_eq!(pair["edit_available"], eligible, "{name}");
        if eligible {
            validate_readonly_candidate(&fixture, &report, candidate, name);
        } else {
            validate_blocked_readonly_candidate(&fixture, &report, candidate, name, &source, reads);
        }
    }
}

#[test]
fn parallel_human_graph_groups_are_analysis_only_and_all_eligible_ids_prepare() {
    for (body, expected_eligible) in [
        ("let a=id(1);let b=id(2);let c=id(3);", 3),
        ("let a=x&1;let b=y&1;let c=x^y;", 0),
    ] {
        let source = format!(
            "fn id(x:i64)->i64{{return x;}} fn subject(x:i64,y:i64){{{body}}} fn main(){{}}"
        );
        let f = Fixture::new(&source);
        let machine = f.query("subject", &[]);
        assert_eq!(groups(&machine).len(), 1);
        assert_eq!(groups(&machine)[0]["rewrite_safety"], "proven");
        for all in [false, true] {
            for explain in [false, true] {
                for show_id in [false, true] {
                    let mut args = vec!["parallel", "subject", "--source", "main.wi"];
                    if all {
                        args.push("--all");
                    }
                    if explain {
                        args.push("--explain");
                    }
                    if show_id {
                        args.push("--show-id");
                    }
                    let output = f.run(&args);
                    assert!(
                        output.status.success(),
                        "{}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                    let text = String::from_utf8(output.stdout).unwrap();
                    assert_human_rows(&text);
                    let graph_rows: Vec<_> = text
                        .lines()
                        .filter(|row| row.contains("GRAPH GROUP"))
                        .collect();
                    assert_eq!(graph_rows.len(), 1, "{text}");
                    let graph_row = graph_rows[0];
                    assert!(
                        graph_row.contains("analysis only; no prepared edit"),
                        "{text}"
                    );
                    assert!(
                        !graph_row.contains("ELIGIBLE") && !graph_row.contains("--revision"),
                        "{text}"
                    );
                    let graph_id = groups(&machine)[0]["id"].as_str().unwrap();
                    assert_eq!(
                        graph_row.contains(&format!("[graph {graph_id}]")),
                        show_id,
                        "{text}"
                    );
                    assert_eq!(graph_row.contains("; facts:"), explain, "{text}");
                    let eligible: Vec<_> = text
                        .lines()
                        .filter(|row| row.contains("ELIGIBLE"))
                        .collect();
                    assert_eq!(eligible.len(), expected_eligible, "{text}");
                    let mut ids = std::collections::HashSet::new();
                    for row in eligible {
                        let id = row
                            .split("ELIGIBLE [")
                            .nth(1)
                            .unwrap()
                            .split(']')
                            .next()
                            .unwrap();
                        assert!(ids.insert(id), "duplicate edit candidate: {text}");
                        let revision = row
                            .split("--revision ")
                            .nth(1)
                            .unwrap()
                            .split(';')
                            .next()
                            .unwrap();
                        let prepared = f.run(&[
                            "suggest",
                            "parallel",
                            "--source",
                            "main.wi",
                            "--prepare",
                            id,
                            "--revision",
                            revision,
                            "--format",
                            "json",
                        ]);
                        assert!(
                            prepared.status.success(),
                            "{row}\n{}\n{}",
                            String::from_utf8_lossy(&prepared.stdout),
                            String::from_utf8_lossy(&prepared.stderr)
                        );
                        let prepared: Value = serde_json::from_slice(&prepared.stdout).unwrap();
                        assert_eq!(prepared["result"]["state"], "prepared");
                    }
                    assert_eq!(fs::read_to_string(f.0.join("main.wi")).unwrap(), source);
                }
            }
        }
        assert_eq!(machine, f.query("subject", &[]));
    }
}

#[test]
fn fault_only_math_keeps_parallel_rewrite_contract_restrictions() {
    let source = format!(
        "fn id(x:i64)->i64{{return x;}} @effects(no_alloc) fn test(){{i64::abs(-3); {CONTRACT_BODY}}} fn main(){{}}"
    );
    contract_rewrite_case(&source, "test", Some("E2610"));
}

#[path = "parallel_query/receiver_identity.rs"]
mod receiver_identity;
