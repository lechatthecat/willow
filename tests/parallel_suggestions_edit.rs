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

const SAFE: &str =
    "fn id(x:i64)->i64{return x;} fn main(){let a=id(1);let b=id(2);println(a);println(b);}";

struct Fixture(PathBuf);
impl Fixture {
    fn new(source: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "willow-suggestion-edits-{}-{}",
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
        ["1", "4"]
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

#[test]
fn parallel_proof_scopes_documented_edit_preserves_output() {
    let source = include_str!("../example/parallel_proof_scopes.wi");
    let f = Fixture::new(source);
    let original = f.compile_and_observe("original");
    assert_eq!(original, ["1\n2\n", "1\n2\n"]);
    let query = f.query("main");
    let selected: Vec<_> = query["result"]["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .filter_map(|(i, c)| (c["eligibility"] == "ELIGIBLE").then_some(i))
        .collect();
    assert_eq!(selected.len(), 1);
    let transaction = f.prepare(&query, &selected);
    let preview = f.edit("preview", &transaction);
    assert_eq!(preview["changes"].as_array().unwrap().len(), 1);
    assert_eq!(f.source(), source);
    let validated = f.edit("validate", &transaction);
    assert_eq!(validated["verification"]["complete"], true);
    assert_eq!(
        validated["verification"]["signatures"]["changed"],
        json!([])
    );
    f.edit("apply", &transaction);
    assert_eq!(f.compile_and_observe("transformed"), original);
}

#[test]
fn parallel_suggestion_edit_lifecycle_preserves_native_observations() {
    for source in [
        SAFE,
        "fn id(x:i64)->i64{return x;} fn main(){let a=(spawn id(1)).join();let b=(spawn id(2)).join();println(a);println(b);}",
        "fn id(x:i64)->i64{return x;} fn main(){let a=/* left */ ((id(1)));let b=((spawn id((2)))).join();println(a);println(b);}",
        "class Ops {pub static fn id(x:i64)->i64{return x;}} fn main(){let a=Ops::id(1);let b=(spawn Ops::id(2)).join();println(a);println(b);}",
        "fn id<T>(x:T)->T{return x;} fn main(){let a=id<i64>(1);let b=(spawn id<i64>(2)).join();println(a);println(b);}",
    ] {
        let f = Fixture::new(source);
        let original = f.compile_and_observe("original");
        assert_eq!(original, ["1\n2\n", "1\n2\n"]);
        let query = f.query("main");
        assert_eq!(
            query["result"]["eligible"], 1,
            "source={source} query={query}"
        );
        assert_eq!(query["result"]["candidates"][0]["eligibility"], "ELIGIBLE");
        assert!(!f.0.join(".willow-edits").exists());
        assert_eq!(f.source(), source);
        let transaction = f.prepare(&query, &[0]);
        assert_eq!(f.source(), source);
        let preview = f.edit("preview", &transaction);
        assert_eq!(preview["changes"].as_array().unwrap().len(), 1);
        assert_eq!(
            preview["changes"][0]["after"]
                .as_str()
                .unwrap()
                .matches("spawn ")
                .count(),
            2
        );
        rejected(&f.edit_output("apply", &transaction), "validated");
        assert_eq!(f.source(), source);
        let validated = f.edit("validate", &transaction);
        assert_eq!(validated["verification"]["complete"], true);
        assert_eq!(
            validated["verification"]["signatures"]["changed"],
            json!([])
        );
        assert_eq!(f.source(), source);
        f.edit("apply", &transaction);
        assert_ne!(f.source(), source);
        assert_eq!(f.compile_and_observe("transformed"), original);
        assert_ne!(f.query("main")["revision"], query["revision"]);
        rejected(&f.edit_output("apply", &transaction), "unapplied");
    }
}

#[test]
fn parallel_suggestion_edit_preserves_indentation_and_line_endings() {
    for unit in ["    ", "\t", " \t "] {
        for newline in ["\n", "\r\n"] {
            for nested in [false, true] {
                for returns_value in [false, true] {
                    let indent = unit.repeat(if nested { 2 } else { 1 });
                    let declarations = if returns_value {
                        "fn normalize(x:i64)->i64{return x & 255;}"
                    } else {
                        "class Label{pub code:i64;} fn normalize(x:&mut i64){x=x & 255;}"
                    };
                    let setup = if returns_value {
                        String::new()
                    } else {
                        format!(
                            "{indent}let mut left=new Label(513);\n{indent}let mut right=new Label(514);\n"
                        )
                    };
                    let (first, second, call_a, call_b, joined_a, joined_b, observe) =
                        if returns_value {
                            (
                                "let a: i64 = normalize(513);",
                                "let b = normalize(514);",
                                "normalize(513)",
                                "normalize(514)",
                                "let a: i64 = a_task.join();",
                                "let b = b_task.join();",
                                format!("{indent}println(a);\n{indent}println(b);\n"),
                            )
                        } else {
                            (
                                "normalize(&mut left.code);",
                                "normalize(&mut right.code);",
                                "normalize(&mut left.code)",
                                "normalize(&mut right.code)",
                                "parallel_task.join();",
                                "parallel_task_1.join();",
                                format!(
                                    "{indent}println(left.code);\n{indent}println(right.code);\n"
                                ),
                            )
                        };
                    // A method body nests inside a class block and is an
                    // existing selectable body; do not expand eligibility to
                    // conditional control flow just to exercise deeper layout.
                    let open = if nested {
                        format!("class Runner {{\n{unit}pub static fn run() {{\n")
                    } else {
                        "fn main() {\n".into()
                    };
                    let close = if nested {
                        format!("{unit}}}\n}}\nfn main() {{ Runner::run(); }}\n")
                    } else {
                        "}\n".into()
                    };
                    let prefix = format!(
                        "// untouched 日本語\n{declarations}\n{open}{setup}{indent}// before calls\n"
                    );
                    let between =
                        format!(" // first call\n\n{indent}/* between calls */\n{indent}");
                    let suffix = format!(" // second call\n{observe}{close}// untouched end\n");
                    let source = format!("{prefix}{indent}{first}{between}{second}{suffix}")
                        .replace('\n', newline);
                    let task_a = if returns_value {
                        "a_task"
                    } else {
                        "parallel_task"
                    };
                    let task_b = if returns_value {
                        "b_task"
                    } else {
                        "parallel_task_1"
                    };
                    let expected = format!("{prefix}{indent}let {task_a} = spawn {call_a};\n{indent}let {task_b} = spawn {call_b};\n{indent}{joined_a}{between}{joined_b}{suffix}")
                        .replace('\n', newline);
                    let f = Fixture::new(&source);
                    let original = f.compile_and_observe("original");
                    assert_eq!(original, ["1\n2\n", "1\n2\n"]);
                    let query = f.query(if nested { "Runner::run" } else { "main" });
                    assert_eq!(query["result"]["eligible"], 1, "{query}");
                    let transaction = f.prepare(&query, &[0]);
                    let preview = f.edit("preview", &transaction);
                    assert_eq!(preview["changes"][0]["before"], source);
                    assert_eq!(preview["changes"][0]["after"], expected);
                    assert_eq!(f.source(), source);
                    let validated = f.edit("validate", &transaction);
                    assert_eq!(validated["verification"]["complete"], true);
                    f.edit("apply", &transaction);
                    assert_eq!(f.source(), expected);
                    success(&f.run(&["check", "main.wi"]));
                    assert_eq!(f.compile_and_observe("transformed"), original);
                }
            }
        }
    }
}

#[test]
fn parallel_suggestion_edit_preserves_inline_and_multiline_layout() {
    for (source, original_calls, expected_calls) in [
        (
            SAFE,
            "let a=id(1);let b=id(2);",
            "let a_task = spawn id(1);\nlet b_task = spawn id(2);\nlet a=a_task.join();let b=b_task.join();",
        ),
        (
            "fn id(x:i64)->i64{return x;}\r\n  fn main(){ /* 日本語 */ let a=id(1);let b=id(2);println(a);println(b);}",
            "let a=id(1);let b=id(2);",
            "let a_task = spawn id(1);\r\n  let b_task = spawn id(2);\r\n  let a=a_task.join();let b=b_task.join();",
        ),
        (
            "fn id(x:i64)->i64{return x;}\r\nfn main(){\n  let a=/* initializer */ ((id(\r\n    1\r\n  )));\n\tlet b=(spawn id(\n    2\n  )).join();\r\n  println(a);\n  println(b);\r\n}",
            "let a=/* initializer */ ((id(\r\n    1\r\n  )));\n\tlet b=(spawn id(\n    2\n  )).join();",
            "let a_task = spawn id(\r\n    1\r\n  );\r\n  let b_task = spawn id(\n    2\n  );\r\n  let a=/* initializer */ a_task.join();\n\tlet b=b_task.join();",
        ),
    ] {
        let expected = source.replacen(original_calls, expected_calls, 1);
        let f = Fixture::new(source);
        let original = f.compile_and_observe("original");
        let transaction = f.prepare(&f.query("main"), &[0]);
        let preview = f.edit("preview", &transaction);
        assert_eq!(preview["changes"][0]["after"], expected);
        let validated = f.edit("validate", &transaction);
        assert_eq!(validated["verification"]["complete"], true);
        f.edit("apply", &transaction);
        assert_eq!(f.source(), expected);
        success(&f.run(&["check", "main.wi"]));
        assert_eq!(f.compile_and_observe("transformed"), original);
    }
}

#[test]
fn parallel_suggestion_edit_rejects_wrong_revision_and_changed_sources() {
    let f = Fixture::new(SAFE);
    let query = f.query("main");
    let id = query["result"]["candidates"][0]["id"].as_str().unwrap();
    rejected(&f.prepare_output(&[id], "obsolete"), "stale");
    assert_eq!(f.source(), SAFE);
    let transaction = f.prepare(&query, &[0]);
    let changed = format!("{SAFE}\n// user modification\n");
    fs::write(f.0.join("main.wi"), &changed).unwrap();
    rejected(
        &f.prepare_output(&[id], query["revision"].as_str().unwrap()),
        "stale",
    );
    rejected(
        &f.edit_output("validate", &transaction),
        "stale transaction",
    );
    assert_eq!(f.source(), changed);
}

#[test]
fn parallel_suggestion_edit_rejects_configuration_drift_before_apply() {
    for change in ["workers", "added-input"] {
        let f = Fixture::new(SAFE);
        let query = f.query("main");
        let transaction = f.prepare(&query, &[0]);
        f.edit("validate", &transaction);
        let output = if change == "workers" {
            f.run_workers(&["edit", "apply", "--transaction", &transaction], "4")
        } else {
            fs::write(f.0.join("project.lock"), "new configuration").unwrap();
            f.edit_output("apply", &transaction)
        };
        rejected(
            &output,
            if change == "workers" {
                "environment changed"
            } else {
                "stale transaction"
            },
        );
        assert_eq!(f.source(), SAFE);
        assert!(!f.0.join(".willow-edits/active").exists());
    }
}

#[test]
fn parallel_suggestion_edit_rejects_overlapping_duplicate_and_unknown_candidates() {
    let source = "fn id(x:i64)->i64{return x;} fn main(){let a=id(1);let b=id(2);let c=id(3);println(a);println(b);println(c);}";
    let f = Fixture::new(source);
    let query = f.query("main");
    let candidates: Vec<_> = query["result"]["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|candidate| {
            candidate["eligibility"] == "ELIGIBLE" && candidate["kind"] == "overlap_adjacent_calls"
        })
        .collect();
    assert_eq!(candidates.len(), 2, "{query}");
    let a = candidates[0]["id"].as_str().unwrap();
    let b = candidates[1]["id"].as_str().unwrap();
    let revision = query["revision"].as_str().unwrap();
    for (ids, expected) in [
        (vec![a, b], "overlapping"),
        (vec![a, a], "duplicate"),
        (vec!["missing"], "unknown or stale"),
    ] {
        rejected(&f.prepare_output(&ids, revision), expected);
        assert_eq!(f.source(), source);
    }
}

#[test]
fn parallel_suggestion_edit_never_prepares_blocked_or_unknown_candidates() {
    for (source, selector, expected) in [
        (
            "fn id(x:i64)->i64{return x;} fn main(){let a=id(1);let b=id(a);println(b);}",
            "main",
            "BLOCKED",
        ),
        (
            "fn output()->i64{println(1);return 1;} fn main(){let a=output();let b=output();println(a);println(b);}",
            "main",
            "BLOCKED",
        ),
        (
            "fn test(g:fn()->i64){let a=g();let b=g();println(a);println(b);} fn main(){}",
            "test",
            "UNKNOWN",
        ),
    ] {
        let f = Fixture::new(source);
        let query = f.query(selector);
        let candidate = &query["result"]["candidates"][0];
        assert_eq!(candidate["eligibility"], expected, "{query}");
        assert_eq!(candidate["edit_available"], false, "{query}");
        rejected(
            &f.prepare_output(
                &[candidate["id"].as_str().unwrap()],
                query["revision"].as_str().unwrap(),
            ),
            "ELIGIBLE",
        );
        assert_eq!(f.source(), source);
    }
}

#[test]
fn parallel_suggestion_edit_rejects_changed_candidate_bytes_and_inventory() {
    for (change, expected) in [
        ("invalid", "modified after preview"),
        ("comment", "modified after preview"),
        ("extra", "inventory changed"),
        ("plan", "integrity failure"),
    ] {
        let f = Fixture::new(SAFE);
        let query = f.query("main");
        let transaction = f.prepare(&query, &[0]);
        let directory = f.0.join(".willow-edits");
        let sandbox = directory.join(&transaction);
        match change {
            "invalid" => fs::write(sandbox.join("main.wi"), "fn main(){missing();}").unwrap(),
            "comment" => {
                let path = sandbox.join("main.wi");
                fs::write(
                    &path,
                    format!("{}\n// changed", fs::read_to_string(&path).unwrap()),
                )
                .unwrap();
            }
            "extra" => fs::write(sandbox.join("extra.wi"), "fn unused(){}").unwrap(),
            _ => {
                let path = directory.join(format!("{transaction}.json"));
                let mut plan: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                plan["parallel_suggestion"]["candidate_ids"] = json!(["unproved"]);
                fs::write(path, serde_json::to_vec(&plan).unwrap()).unwrap();
            }
        }
        rejected(&f.edit_output("validate", &transaction), expected);
        assert_eq!(f.source(), SAFE);
        assert!(!directory.join("active").exists());
    }
}

#[test]
fn parallel_suggestion_edit_shared_cold_validation_refuses_invalid_replacement() {
    let f = Fixture::new(SAFE);
    let query = f.query("main");
    let request = json!({
        "revision": query["revision"],
        "operations": [{"kind":"replace-body", "function": query["result"]["candidates"][0]["function"], "body":"{ missing(); }"}]
    });
    fs::write(
        f.0.join("request.json"),
        serde_json::to_vec(&request).unwrap(),
    )
    .unwrap();
    let prepared = f.run(&[
        "edit",
        "prepare",
        "--entry",
        "main.wi",
        "--requests",
        "request.json",
    ]);
    success(&prepared);
    let prepared = protocol_result(&prepared);
    let transaction = prepared["transaction"].as_str().unwrap();
    assert!(!f.edit_output("validate", transaction).status.success());
    rejected(&f.edit_output("apply", transaction), "validated");
    assert_eq!(f.source(), SAFE);
}

#[test]
fn parallel_suggestion_edit_combines_disjoint_candidates_and_avoids_name_capture() {
    let source = "fn id(x:i64)->i64{return x;} fn main(){let a_task=99;let a=id(1);let b=id(2);let c=id(3);let d=id(4);println(a_task);println(a);println(b);println(c);println(d);}";
    let f = Fixture::new(source);
    let query = f.query("main");
    assert_eq!(query["result"]["eligible"], 3, "{query}");
    let transaction = f.prepare(&query, &[0, 2]);
    let preview = f.edit("preview", &transaction);
    assert_eq!(preview["changes"].as_array().unwrap().len(), 1);
    let after = preview["changes"][0]["after"].as_str().unwrap();
    assert_eq!(after.matches("let a_task=").count(), 1);
    assert_eq!(after.matches("spawn id(").count(), 4);
    f.edit("validate", &transaction);
    f.edit("apply", &transaction);
    assert_eq!(
        f.compile_and_observe("disjoint"),
        ["99\n1\n2\n3\n4\n", "99\n1\n2\n3\n4\n"]
    );
}

#[test]
fn parallel_suggestion_edit_typed_arguments_and_instance_dispatch() {
    for (source, expected) in [
        (
            "fn id(x:f64)->f64{return x;} fn subject(x:f64){let a=id(x+1.0);let b=id(-x);println(a==3.0);println(b== -2.0);} fn main(){subject(2.0);}",
            "true\ntrue\n",
        ),
        (
            "class R{pub x:i64;pub fn get(self)->i64{return self.x;}} fn subject(r:R){let a=r.get();let b=r.get();println(a);println(b);} fn main(){subject(new R(7));}",
            "7\n7\n",
        ),
        (
            "class R{pub x:i64;pub fn get(self)->i64{return self.x;}} fn read(r:R)->i64{return r.get();} fn subject(r:R){let a=read(r);let b=read(r);println(a);println(b);} fn main(){subject(new R(9));}",
            "9\n9\n",
        ),
        (
            "class R{pub x:i64;pub fn get(self)->i64{return self.x;} pub fn read(self)->i64{return self.get();}} fn subject(r:R){let a=(spawn r.read()).join();let b=r.read();println(a);println(b);} fn main(){subject(new R(11));}",
            "11\n11\n",
        ),
    ] {
        let f = Fixture::new(source);
        let original = f.compile_and_observe("original");
        assert_eq!(original, [expected, expected]);
        let query = f.query("subject");
        assert_eq!(query["result"]["eligible"], 1, "{query}");
        let transaction = f.prepare(&query, &[0]);
        let preview = f.edit("preview", &transaction);
        assert_eq!(preview["changes"].as_array().unwrap().len(), 1);
        assert_eq!(f.source(), source);
        let validated = f.edit("validate", &transaction);
        assert_eq!(validated["verification"]["complete"], true);
        f.edit("apply", &transaction);
        assert_eq!(f.compile_and_observe("transformed"), original);
    }
}

#[test]
fn parallel_suggestion_edit_scoped_inheritance_and_short_circuit_arguments() {
    for (source, expected) in [
        (
            "fn id(x:i64)->i64{return x;} class C{pub fn subject(self){let a=id(1);let b=id(2);println(a);println(b);}} open class Base{} class Derived extends Base{} fn main(){let mut c=new C();c.subject();}",
            "1\n2\n",
        ),
        (
            "fn id(x:i64)->i64{return x;} interface I{@effects(no_wait) fn other(self);} class C implements I{pub fn other(self){} pub fn subject(self){let a=id(1);let b=id(2);println(a);println(b);}} fn main(){let mut c=new C();c.subject();}",
            "1\n2\n",
        ),
        (
            "fn id(x:bool)->bool{return x;} fn subject(x:bool,y:bool){let a=id(x&&y);let b=id(x||y);println(a);println(b);} fn main(){subject(false,false);subject(false,true);subject(true,false);subject(true,true);}",
            "false\nfalse\nfalse\ntrue\nfalse\ntrue\ntrue\ntrue\n",
        ),
        (
            "fn id(x:bool)->bool{return x;} fn subject(x:bool,y:bool){let a=(spawn id(x&&id(y))).join();let b=id(x||id(y));println(a);println(b);} fn main(){subject(false,true);subject(true,false);}",
            "false\ntrue\nfalse\ntrue\n",
        ),
    ] {
        let f = Fixture::new(source);
        let original = f.compile_and_observe("original");
        assert_eq!(original, [expected, expected]);
        let query = f.query("subject");
        assert_eq!(query["result"]["eligible"], 1, "{query}");
        let transaction = f.prepare(&query, &[0]);
        let preview = f.edit("preview", &transaction);
        assert_eq!(preview["changes"].as_array().unwrap().len(), 1);
        assert_eq!(f.source(), source);
        let validated = f.edit("validate", &transaction);
        assert_eq!(validated["verification"]["complete"], true);
        f.edit("apply", &transaction);
        assert_eq!(f.compile_and_observe("transformed"), original);
    }
}

#[test]
fn parallel_suggestion_edit_conditional_arguments_and_immutable_comparisons() {
    for (source, expected) in [
        (
            "fn id(x:bool)->bool{return x;} class R{pub text:String;} fn subject(r:R,y:String){let a=id(r.text==y);let b=id(r.text!=y);println(a);println(b);} fn main(){subject(new R(\"same\"),\"same\");subject(new R(\"left\"),\"right\");}",
            "true\nfalse\nfalse\ntrue\n",
        ),
        (
            "fn id(x:i64)->i64{return x;} fn subject(c:bool,x:i64,y:i64){let a=id(c ? x : y);let b=id(c ? y : x);println(a);println(b);} fn main(){subject(true,3,7);subject(false,3,7);}",
            "3\n7\n7\n3\n",
        ),
        (
            "fn id(x:i64)->i64{return x;} fn subject(c:bool,x:i64,y:i64){let a=(spawn id(match c {true=>id(x),false=>y})).join();let b=id(match c {true=>y,false=>id(x)});println(a);println(b);} fn main(){subject(true,3,7);subject(false,3,7);}",
            "3\n7\n7\n3\n",
        ),
        (
            "fn id(x:i64)->i64{return x;} fn subject(c:i64){let a=id(match c {n if n>0=>n,_=>0});let b=id(match c {0=>2,n=>n});println(a);println(b);} fn main(){subject(4);subject(0);subject(-3);}",
            "4\n4\n0\n2\n0\n-3\n",
        ),
        (
            "fn id(x:bool)->bool{return x;} fn subject(x:String,y:String){let a=id(x==y);let b=id(x!=y);println(a);println(b);} fn main(){subject(\"same\",\"same\");subject(\"left\",\"right\");subject(\"\",\"雪\");}",
            "true\nfalse\nfalse\ntrue\nfalse\ntrue\n",
        ),
        (
            "fn id(x:bool)->bool{return x;} fn subject(c:bool,x:String,y:String){let a=id((c ? x : y)==y);let b=id((match c {true=>y,false=>x})!=x);println(a);println(b);} fn main(){subject(true,\"a\",\"b\");subject(false,\"a\",\"b\");}",
            "false\ntrue\ntrue\nfalse\n",
        ),
    ] {
        let f = Fixture::new(source);
        let original = f.compile_and_observe("original");
        assert_eq!(original, [expected, expected]);
        let query = f.query("subject");
        assert_eq!(query["result"]["eligible"], 1, "{query}");
        let transaction = f.prepare(&query, &[0]);
        let preview = f.edit("preview", &transaction);
        assert_eq!(preview["changes"].as_array().unwrap().len(), 1);
        assert_eq!(f.source(), source);
        let validated = f.edit("validate", &transaction);
        assert_eq!(validated["verification"]["complete"], true);
        f.edit("apply", &transaction);
        assert_eq!(f.compile_and_observe("transformed"), original);
    }
}

#[test]
fn parallel_suggestion_edit_constants_and_resolved_function_values() {
    for (source, expected) in [
        (
            "const N:i64=7; fn id(x:i64)->i64{return x;} fn subject(){let a=id(N);let b=id(N);println(a);println(b);} fn main(){subject();}",
            "7\n7\n",
        ),
        (
            "const S:String=\"雪\"; fn id(x:String)->String{return x;} fn subject(){let a=id(S);let b=id(S);println(a);println(b);} fn main(){subject();}",
            "雪\n雪\n",
        ),
        (
            "fn id(x:i64)->i64{return x;} fn subject(){let f=id;let g=f;let a=g(3);let b=g(5);println(a);println(b);} fn main(){subject();}",
            "3\n5\n",
        ),
        (
            "fn id(x:i64)->i64{return x;} @effects(pure) fn helper()->i64{let f=id;return f(9);} fn subject(){let a=helper();let b=helper();println(a);println(b);} fn main(){subject();}",
            "9\n9\n",
        ),
        (
            "fn id(x:i64)->i64{return x;} fn other(x:i64)->i64{return x & 1;} fn subject(c:bool){let f=c ? id : other;let a=(spawn f(4)).join();let b=f(7);println(a);println(b);} fn main(){subject(true);subject(false);}",
            "4\n7\n0\n1\n",
        ),
        (
            "fn subject(mask:i64){let f=|x:i64|->i64{return x & mask;};let a=f(3);let b=f(5);println(a);println(b);} fn main(){subject(6);}",
            "2\n4\n",
        ),
        (
            "fn subject(){let f=|x:i64| x;let a=f(3);let b=f(5);println(a);println(b);} fn main(){subject();}",
            "3\n5\n",
        ),
    ] {
        let f = Fixture::new(source);
        let original = f.compile_and_observe("original");
        assert_eq!(original, [expected, expected]);
        let query = f.query("subject");
        assert_eq!(query["result"]["eligible"], 1, "{query}");
        let transaction = f.prepare(&query, &[0]);
        let preview = f.edit("preview", &transaction);
        assert_eq!(preview["changes"].as_array().unwrap().len(), 1);
        assert_eq!(f.source(), source);
        let validated = f.edit("validate", &transaction);
        assert_eq!(validated["verification"]["complete"], true);
        f.edit("apply", &transaction);
        assert_eq!(f.compile_and_observe("transformed"), original);
    }
}

#[test]
fn parallel_suggestion_edit_imported_constant() {
    let source = "import values; fn id(x:String)->String{return x;} fn subject(){let a=id(values::LABEL);let b=id(values::LABEL);println(a);println(b);} fn main(){subject();}";
    let f = Fixture::new(source);
    let declarations = "module values; pub const LABEL:String=\"text\";";
    fs::write(f.0.join("values.wi"), declarations).unwrap();
    let original = f.compile_and_observe("original");
    assert_eq!(original, ["text\ntext\n", "text\ntext\n"]);
    let query = f.query("subject");
    assert_eq!(query["result"]["eligible"], 1, "{query}");
    let transaction = f.prepare(&query, &[0]);
    assert_eq!(f.source(), source);
    f.edit("validate", &transaction);
    f.edit("apply", &transaction);
    assert_eq!(
        fs::read_to_string(f.0.join("values.wi")).unwrap(),
        declarations
    );
    assert_eq!(f.compile_and_observe("transformed"), original);
}

#[test]
fn parallel_suggestion_edit_discarded_and_nested_joins() {
    for (source, expected) in [
        (
            "fn f()->i64{return 1;} fn subject(){(spawn f()).join();(spawn f()).join();println(9);} fn main(){subject();}",
            "9\n",
        ),
        (
            "fn f(){} fn subject(){(spawn f()).join();(spawn f()).join();println(9);} fn main(){subject();}",
            "9\n",
        ),
        (
            "fn f()->i64{return 1;} fn subject(){let a=(spawn f()).join();(spawn f()).join();println(a);} fn main(){subject();}",
            "1\n",
        ),
        (
            "fn f()->i64{return 2;} fn subject(){(spawn f()).join();let b=(spawn f()).join();println(b);} fn main(){subject();}",
            "2\n",
        ),
        (
            "fn f(){} fn subject(){f();(spawn f()).join();println(9);} fn main(){subject();}",
            "9\n",
        ),
        (
            "fn f()->i64{return 2;} fn subject(){let g=f;(spawn g()).join();let b=g();println(b);} fn main(){subject();}",
            "2\n",
        ),
        (
            "class C{pub x:i64;pub fn get(self)->i64{return self.x;}} fn subject(r:C){(spawn r.get()).join();let b=(spawn r.get()).join();println(b);} fn main(){subject(new C(7));}",
            "7\n",
        ),
        (
            "fn id(x:i64)->i64{return x;} fn subject(c:bool){let a=id(c ? (spawn id(1)).join() : 2);let b=id((spawn id(3)).join() & 3);println(a);println(b);} fn main(){subject(true);subject(false);}",
            "1\n3\n2\n3\n",
        ),
        (
            "fn id(x:i64)->i64{return x;} fn helper()->i64{return (spawn id(7)).join();} fn subject(){let a=helper();let b=(spawn helper()).join();println(a);println(b);} fn main(){subject();}",
            "7\n7\n",
        ),
        (
            "fn child(x:i64)->i64{if x>0{return x;}return 0;} fn helper(x:i64)->i64{return (spawn child(x)).join();} fn subject(x:i64){let a=helper(x);let b=helper(2);println(a);println(b);} fn main(){subject(7);subject(-1);}",
            "7\n2\n0\n2\n",
        ),
        (
            "fn id(x:i64)->i64{return x;} fn subject(){let f=|x:i64| (spawn id(x)).join();let a=f(1);let b=f(2);println(a);println(b);} fn main(){subject();}",
            "1\n2\n",
        ),
        (
            "fn child()->String{return \"ok\";} fn helper()->String{return (spawn child()).join();} fn subject(){let a=helper();let b=helper();println(a);println(b);} fn main(){subject();}",
            "ok\nok\n",
        ),
    ] {
        let f = Fixture::new(source);
        let original = f.compile_and_observe("original");
        assert_eq!(original, [expected, expected]);
        let query = f.query("subject");
        assert_eq!(query["result"]["eligible"], 1, "{query}");
        let index = query["result"]["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .position(|candidate| candidate["eligibility"] == "ELIGIBLE")
            .unwrap();
        let transaction = f.prepare(&query, &[index]);
        let preview = f.edit("preview", &transaction);
        assert_eq!(preview["changes"].as_array().unwrap().len(), 1);
        assert_eq!(f.source(), source);
        let validated = f.edit("validate", &transaction);
        assert_eq!(validated["verification"]["complete"], true);
        f.edit("apply", &transaction);
        assert_eq!(f.compile_and_observe("transformed"), original);
    }
    for source in [
        // Pure children that may panic or not terminate are eligible: joins
        // observe them in source order. I/O and waits stay blocked.
        "fn child(){println(1);} fn subject(){(spawn child()).join();(spawn child()).join();} fn main(){}",
        "fn child(){sleep(1);} fn subject(){(spawn child()).join();(spawn child()).join();} fn main(){}",
    ] {
        let f = Fixture::new(source);
        let query = f.query("subject");
        assert_eq!(query["result"]["eligible"], 0);
        assert!(!f.0.join(".willow-edits").exists());
        let candidate = &query["result"]["candidates"][0];
        assert_ne!(candidate["eligibility"], "ELIGIBLE");
        assert!(
            !f.prepare_output(
                &[candidate["id"].as_str().unwrap()],
                query["revision"].as_str().unwrap()
            )
            .status
            .success()
        );
        assert_eq!(f.source(), source);
        assert!(!f.0.join(".willow-edits/active").exists());
        assert!(
            fs::read_dir(f.0.join(".willow-edits"))
                .unwrap()
                .all(|entry| {
                    entry
                        .unwrap()
                        .path()
                        .extension()
                        .is_none_or(|extension| extension != "json")
                })
        );
    }
}

#[test]
fn parallel_suggestion_edit_preserves_callable_values_and_qualified_constants() {
    for (source, expected) in [
        (
            "fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(){let a=run(id,1);let b=run(id,2);println(a);println(b);} fn main(){subject();}",
            "1\n2\n",
        ),
        (
            "fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(){let f=id;let a=(spawn run(f,1)).join();let b=run(f,2);println(a);println(b);} fn main(){subject();}",
            "1\n2\n",
        ),
        (
            "fn id(x:i64)->i64{return x;} fn give()->fn(i64)->i64{return id;} fn subject(){let a=give();let b=give();println(a(1));println(b(2));} fn main(){subject();}",
            "1\n2\n",
        ),
        (
            "fn id(x:i64)->i64{return x;} fn give()->fn(i64)->i64{return id;} fn subject(){let a=(spawn give()).join();let b=(spawn give()).join();println(a(1));println(b(2));} fn main(){subject();}",
            "1\n2\n",
        ),
        (
            "fn id(x:i64)->i64{return x;} class C{pub x:i64;pub fn give(self)->fn(i64)->i64{return id;}} fn subject(r:C){let a=r.give();let b=r.give();println(a(1));println(b(2));} fn main(){subject(new C(7));}",
            "1\n2\n",
        ),
        (
            "import values; fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(){let a=run(values::id,1);let b=run(values::id,2);println(a);println(b);} fn main(){subject();}",
            "1\n2\n",
        ),
        (
            "fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(mask:i64){let a=run(|x:i64| x & mask,3);let b=run(|x:i64| x & mask,5);println(a);println(b);} fn main(){subject(6);}",
            "2\n4\n",
        ),
        (
            "fn give(mask:i64)->fn(i64)->i64{return |x:i64| x & mask;} fn subject(){let a=give(6);let b=give(6);println(a(3));println(b(5));} fn main(){subject();}",
            "2\n4\n",
        ),
        (
            "import values; fn id(x:i64)->i64{return x;} fn subject(){let n=values::N;let a=id(n);let b=id(values::N);println(a);println(b);} fn main(){subject();}",
            "7\n7\n",
        ),
    ] {
        let f = Fixture::new(source);
        fs::write(
            f.0.join("values.wi"),
            "module values; pub const N:i64=7; pub fn id(x:i64)->i64{return x;}",
        )
        .unwrap();
        let original = f.compile_and_observe("original");
        assert_eq!(original, [expected, expected]);
        let query = f.query("subject");
        let candidates = query["result"]["candidates"].as_array().unwrap();
        let selected: Vec<_> = candidates
            .iter()
            .enumerate()
            .filter_map(|(i, c)| (c["eligibility"] == "ELIGIBLE").then_some(i))
            .collect();
        assert_eq!(selected.len(), 1, "{query}");
        let transaction = f.prepare(&query, &selected);
        let preview = f.edit("preview", &transaction);
        assert_eq!(preview["changes"].as_array().unwrap().len(), 1);
        assert_eq!(f.source(), source);
        let validated = f.edit("validate", &transaction);
        assert_eq!(validated["verification"]["complete"], true);
        f.edit("apply", &transaction);
        assert_eq!(f.compile_and_observe("transformed"), original);
        assert!(!f.source().contains("spawn values::N"));
    }
}

#[test]
fn parallel_suggestion_edit_private_regions_and_scalar_loans() {
    for source in [
        "class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}pub fn forward(&mut self){self.put();}}   fn main(){let mut a=new Cell(1);let mut alias=a;let mut b=new Cell(2);alias.forward();b.forward();println(a.value);println(b.value);}",
        "fn set(x:&mut i64){x=7;} fn main(){let mut a=1;let mut b=2;set(&mut a);set(&mut b);println(a);println(b);}",
        "fn get(x:&i64)->i64{return x;} fn main(){let a=7;let x=get(&a);let y=get(&a);println(x);println(y);}",
        "class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn main(){let mut a=new Cell(1);let mut b=new Cell(2);(spawn a.put()).join();(spawn b.put()).join();println(a.value);println(b.value);}",
        "class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn main(){let mut a=new Cell(1);let mut b=new Cell(2);a.put();b.put();println(a.value);println(b.value);}",
        "class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn main(){let mut a=new Cell(1);let mut b=new Cell(2);let mut c=new Cell(3);let capture=||a.value;b.put();c.put();println(b.value);println(c.value);}",
        "class Cell{pub value:i64;pub fn put(&mut self)->i64{self.value=7;return self.value;}}  fn main(){let mut first=new Cell(1);let mut second=new Cell(2);let a=first.put();let b=second.put();println(a);println(b);}",
    ] {
        let f = Fixture::new(source);
        let original = f.compile_and_observe("original");
        assert_eq!(original, ["7\n7\n", "7\n7\n"]);
        let query = f.query("main");
        assert_eq!(query["result"]["eligible"], 1, "{query}");
        let transaction = f.prepare(&query, &[0]);
        let validated = f.edit("validate", &transaction);
        assert_eq!(validated["verification"]["complete"], true);
        assert_eq!(
            validated["verification"]["signatures"]["changed"],
            json!([])
        );
        f.edit("apply", &transaction);
        assert_eq!(f.compile_and_observe("transformed"), original);
    }
}

#[test]
fn parallel_suggestion_edit_cost_order_restores_source_order() {
    let steps = (0..128)
        .map(|i| {
            let input = if i == 0 {
                "x".to_owned()
            } else {
                format!("v{}", i - 1)
            };
            format!("let v{i}={input}*{input};")
        })
        .collect::<String>();
    let source = format!(
        "fn small(x:f64)->f64{{return x;}} fn heavy(x:f64)->f64{{{steps}return v127;}} fn main(){{let a=small(1.0);let b=small(2.0);let c=heavy(1.0);let d=heavy(0.5);println(a);println(b);println(c);println(d);}}"
    );
    let f = Fixture::new(&source);
    let query = f.query("main");
    let candidates = query["result"]["candidates"].as_array().unwrap();
    let indices: Vec<_> = candidates
        .iter()
        .enumerate()
        .filter_map(|(i, c)| {
            if c["kind"] != "overlap_adjacent_calls" {
                return None;
            }
            let start = c["spans"][0]["start"].as_u64().unwrap() as usize;
            [
                source.find("let a=").unwrap(),
                source.find("let c=").unwrap(),
            ]
            .contains(&start)
            .then_some(i)
        })
        .collect();
    assert_eq!(indices.len(), 2);
    assert!(
        candidates[indices[0]]["spans"][0]["start"].as_u64()
            > candidates[indices[1]]["spans"][0]["start"].as_u64()
    );
    let transaction = f.prepare(&query, &indices);
    f.edit("validate", &transaction);
    let original = f.compile_and_observe("original");
    f.edit("apply", &transaction);
    assert_eq!(f.compile_and_observe("transformed"), original);
}

#[test]
fn parallel_suggestion_edit_declared_loan_conflicts() {
    for (definitions, first, second) in [
        ("fn nop(x:&mut i64){}", "nop(&mut x)", "nop(&mut x)"),
        (
            "fn read(x:&mut i64)->i64{return x;}",
            "read(&mut x)",
            "read(&mut x)",
        ),
        (
            "fn nop(x:&mut i64){} fn read(x:&i64)->i64{return x;}",
            "nop(&mut x)",
            "read(&mut x)",
        ),
        (
            "fn nop(x:&mut i64){} fn read(x:&i64)->i64{return x;}",
            "read(&mut x)",
            "nop(&mut x)",
        ),
        (
            "fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn nop(x:&mut i64){}",
            "nop(&mut x)",
            "id(get(&x))",
        ),
    ] {
        let source = format!("{definitions} fn main(){{let mut x=1;{first};{second};}}");
        let f = Fixture::new(&source);
        let query = f.query("main");
        assert_eq!(query["result"]["eligible"], 0, "{query}");
        let candidate = &query["result"]["candidates"][0];
        assert!(
            candidate["obligations"]
                .as_array()
                .unwrap()
                .iter()
                .any(|o| o["reason_code"] == "LOAN_CONFLICT")
        );
        assert!(
            !f.prepare_output(
                &[candidate["id"].as_str().unwrap()],
                query["revision"].as_str().unwrap()
            )
            .status
            .success()
        );
        // Independently ask the compiler to validate the proposed overlap shape.
        // This exercises the cold edit gate even though suggestion preparation refuses it.
        let body =
            format!("{{let mut x=1;let a=spawn {first};let b=spawn {second};a.join();b.join();}}");
        let request = json!({"revision":query["revision"],"operations":[{"kind":"replace-body","function":candidate["function"],"body":body}]});
        fs::write(
            f.0.join("request.json"),
            serde_json::to_vec(&request).unwrap(),
        )
        .unwrap();
        let prepared = f.run(&[
            "edit",
            "prepare",
            "--entry",
            "main.wi",
            "--requests",
            "request.json",
        ]);
        success(&prepared);
        let prepared = protocol_result(&prepared);
        let transaction = prepared["transaction"].as_str().unwrap();
        let validation = f.edit_output("validate", transaction);
        assert!(
            !validation.status.success(),
            "{first}; {second}: {}",
            text(&validation)
        );
        rejected(&validation, "E1706");
        rejected(&f.edit_output("apply", transaction), "validated");
        assert_eq!(f.source(), source);
    }
}

#[test]
fn parallel_suggestion_edit_conditional_regions() {
    for (definitions, body, expected) in [
        (
            "class Cell{pub value:i64;pub fn put(&mut self,flag:bool){if flag{self.value=7;}else{self.value=8;}}} ",
            "let mut a=new Cell(1);let mut b=new Cell(2);a.put(true);b.put(false);println(a.value);println(b.value);",
            "7\n8\n",
        ),
        (
            "class Cell{pub value:i64;pub fn put(&mut self,flag:bool){let mut alias=self;if flag{if flag{alias.store();}else{alias.value=8;}}else{alias.value=9;}}pub fn store(&mut self){self.value=7;}}  ",
            "let mut a=new Cell(1);let mut b=new Cell(2);a.put(true);b.put(false);println(a.value);println(b.value);",
            "7\n9\n",
        ),
        (
            "fn put(x:&mut i64,flag:bool){if flag{x=7;}else{x=8;}}",
            "let mut a=1;let mut b=2;put(&mut a,true);put(&mut b,false);println(a);println(b);",
            "7\n8\n",
        ),
        (
            "fn nop(x:&mut i64){} fn read(x:&mut i64)->i64{return x;}",
            "let mut a=1;let mut b=2;let x=read(&mut a);let y=read(&mut b);println(x);println(y);",
            "1\n2\n",
        ),
        (
            "fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn nop(x:&mut i64){}",
            "let mut x=1;let a=id(get(&x));nop(&mut x);println(a);println(x);",
            "1\n1\n",
        ),
    ] {
        let source = format!("{definitions} fn main(){{{body}}}");
        let f = Fixture::new(&source);
        let original = f.compile_and_observe("original");
        assert_eq!(original, [expected, expected]);
        let query = f.query("main");
        assert_eq!(query["result"]["eligible"], 1, "{query}");
        let transaction = f.prepare(&query, &[0]);
        let validated = f.edit("validate", &transaction);
        assert_eq!(validated["verification"]["complete"], true);
        assert_eq!(
            validated["verification"]["signatures"]["changed"],
            json!([])
        );
        f.edit("apply", &transaction);
        assert_eq!(f.compile_and_observe("transformed"), original);
    }
}

#[test]
fn parallel_suggestion_edit_argument_access_phases() {
    for (definitions, body, expected) in [
        (
            "fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;}",
            "let mut x=1;let a=id(get(&x));set(&mut x);println(a);println(x);",
            "1\n7\n",
        ),
        (
            "fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn write(x:&mut i64)->i64{x=7;return x;}",
            "let mut x=1;let a=id(write(&mut x));let b=get(&x);println(a);println(b);",
            "7\n7\n",
        ),
        (
            "fn id(x:i64)->i64{return x;} fn write(x:&mut i64,n:i64)->i64{x=n;return x;}",
            "let mut x=1;let a=id(write(&mut x,3));let b=id(write(&mut x,5));println(a);println(b);println(x);",
            "3\n5\n5\n",
        ),
        (
            "class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} ",
            "let mut c=new Cell(1);let a=id(c.value);c.put();println(a);println(c.value);",
            "1\n7\n",
        ),
        (
            "fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{if x>0{return x;}return 0;} fn set(x:&mut i64){x=7;}",
            "let mut x=1;let a=(spawn id(get(&x))).join();(spawn set(&mut x)).join();println(a);println(x);",
            "1\n7\n",
        ),
        (
            "class Ops{pub static fn id(x:i64)->i64{return x;}} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;}",
            "let mut x=1;let a=Ops::id(get(&x));set(&mut x);println(a);println(x);",
            "1\n7\n",
        ),
        (
            "fn id<T>(x:T)->T{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;}",
            "let mut x=1;let a=id<i64>(get(&x));set(&mut x);println(a);println(x);",
            "1\n7\n",
        ),
    ] {
        let source = format!("{definitions} fn main(){{{body}}}");
        let f = Fixture::new(&source);
        let original = f.compile_and_observe("original");
        assert_eq!(original, [expected, expected]);
        let query = f.query("main");
        assert_eq!(query["result"]["eligible"], 1, "{query}");
        let transaction = f.prepare(&query, &[0]);
        let validated = f.edit("validate", &transaction);
        assert_eq!(validated["verification"]["complete"], true);
        assert_eq!(
            validated["verification"]["signatures"]["changed"],
            json!([])
        );
        f.edit("apply", &transaction);
        assert_eq!(f.compile_and_observe("transformed"), original);
    }
}

#[test]
fn parallel_suggestion_edit_argument_access_reverse_order() {
    let defs = "fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;}";
    for (first, second) in [
        ("set(&mut x)", "id(get(&x))"),
        ("get(&x)", "id(write(&mut x))"),
        ("set(&mut x)", "id(write(&mut x))"),
    ] {
        let source = format!("{defs} fn main(){{let mut x=1;{first};{second};}}");
        let f = Fixture::new(&source);
        let query = f.query("main");
        assert_eq!(query["result"]["eligible"], 0, "{query}");
        let candidate = &query["result"]["candidates"][0];
        assert!(
            candidate["obligations"]
                .as_array()
                .unwrap()
                .iter()
                .any(|o| o["reason_code"] == "DATA_DEPENDENCY")
        );
        assert!(
            !f.prepare_output(
                &[candidate["id"].as_str().unwrap()],
                query["revision"].as_str().unwrap()
            )
            .status
            .success()
        );
        let body =
            format!("{{let mut x=1;let a=spawn {first};let b=spawn {second};a.join();b.join();}}");
        let request = json!({"revision":query["revision"],"operations":[{"kind":"replace-body","function":candidate["function"],"body":body}]});
        fs::write(
            f.0.join("request.json"),
            serde_json::to_vec(&request).unwrap(),
        )
        .unwrap();
        let prepared = f.run(&[
            "edit",
            "prepare",
            "--entry",
            "main.wi",
            "--requests",
            "request.json",
        ]);
        success(&prepared);
        let prepared = protocol_result(&prepared);
        let transaction = prepared["transaction"].as_str().unwrap();
        rejected(&f.edit_output("validate", transaction), "E1706");
        rejected(&f.edit_output("apply", transaction), "validated");
        assert_eq!(f.source(), source);
    }
}

#[test]
fn parallel_suggestion_edit_generic_objects_and_fields() {
    for (definitions, body, expected) in [
        (
            "class Cell<T>{pub value:T;} fn put(c:&mut i64){c=7;}",
            "let mut a=new Cell<i64>(1);let mut b=new Cell<i64>(2);put(&mut a.value);put(&mut b.value);println(a.value);println(b.value);",
            "7\n7\n",
        ),
        (
            "class Cell<T>{pub value:T;} fn put(c:&mut i64,flag:bool){if flag{c=7;}else{c=8;}}",
            "let mut a=new Cell<i64>(1);let mut b=new Cell<i64>(2);put(&mut a.value,true);put(&mut b.value,false);println(a.value);println(b.value);",
            "7\n8\n",
        ),
        (
            "class Cell<T>{pub value:T;pub fn set(&mut self,x:T){self.value=x;}}",
            "let mut a=new Cell<i64>(1);let mut b=new Cell<i64>(2);a.set(7);b.set(8);println(a.value);println(b.value);",
            "7\n8\n",
        ),
        (
            "class Cell{pub value:i64;} fn set(x:&mut i64){x=7;}",
            "let mut a=new Cell(1);let mut b=new Cell(2);set(&mut a.value);set(&mut b.value);println(a.value);println(b.value);",
            "7\n7\n",
        ),
        (
            "class Pair{pub left:i64;pub right:i64;} fn set(x:&mut i64){x=7;}",
            "let a=new Pair(1,2);let b=a;set(&mut a.left);set(&mut b.right);println(a.left);println(a.right);",
            "7\n7\n",
        ),
        (
            "class Cell{pub value:i64;} fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}",
            "let mut a=new Cell(1);let copied=id(get(&a.value));set(&mut a.value);println(copied);println(a.value);",
            "1\n7\n",
        ),
        (
            "class Cell<T>{pub value:T;} fn set(x:&mut i64){x=7;} fn put(c:&mut i64){set(&mut c);}",
            "let mut a=new Cell<i64>(1);let mut b=new Cell<i64>(2);put(&mut a.value);put(&mut b.value);println(a.value);println(b.value);",
            "7\n7\n",
        ),
    ] {
        let f = Fixture::new(&format!("{definitions} fn main(){{{body}}}"));
        let original = f.compile_and_observe("original");
        assert_eq!(original, [expected, expected]);
        let query = f.query("main");
        assert_eq!(query["result"]["eligible"], 1, "{query}");
        let transaction = f.prepare(&query, &[0]);
        let validated = f.edit("validate", &transaction);
        assert_eq!(validated["verification"]["complete"], true);
        assert_eq!(
            validated["verification"]["signatures"]["changed"],
            json!([])
        );
        f.edit("apply", &transaction);
        assert_eq!(f.compile_and_observe("transformed"), original);
    }
}

#[test]
fn parallel_suggestion_edit_generic_and_field_conflicts() {
    for (definitions, body) in [
        (
            "class Cell<T>{pub value:T;} fn put(c:&mut i64){c=7;}",
            "let mut a=new Cell<i64>(1);let mut b=a;put(&mut a.value);put(&mut b.value);",
        ),
        (
            "class Cell{pub value:i64;} fn set(x:&mut i64){x=7;}",
            "let mut a=new Cell(1);let mut b=a;set(&mut a.value);set(&mut b.value);",
        ),
        (
            "class Cell{pub value:i64;pub fn put(&mut self){self.value=8;}} fn set(x:&mut i64){x=7;} ",
            "let mut a=new Cell(1);a.put();set(&mut a.value);",
        ),
        (
            "class Cell{pub value:i64;} fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}",
            "let mut a=new Cell(1);set(&mut a.value);id(get(&a.value));",
        ),
    ] {
        let source = format!("{definitions} fn main(){{{body}}}");
        let f = Fixture::new(&source);
        let query = f.query("main");
        assert_eq!(query["result"]["eligible"], 0, "{query}");
        let candidate = &query["result"]["candidates"][0];
        assert!(
            !f.prepare_output(
                &[candidate["id"].as_str().unwrap()],
                query["revision"].as_str().unwrap()
            )
            .status
            .success()
        );
        assert_eq!(f.source(), source);
    }
}

#[test]
fn parallel_suggestion_generic_method_loan_gates() {
    let declarations = "class Cell<T>{pub value:T;pub fn set(&mut self,x:T){self.value=x;} pub fn leak(self)->Cell<T>{return self;}}";
    for body in [
        "let mut a=new Cell<i64>(1);let x=spawn a.set(7);let y=spawn a.set(8);x.join();y.join();",
        "let mut a=new Cell<i64>(1);a.set(0);let x=spawn a.leak();x.join();",
    ] {
        let f = Fixture::new(&format!("{declarations} fn main(){{{body}}}"));
        let output = f.run(&["check", "main.wi"]);
        rejected(&output, "E2408");
        assert!(
            !text(&output).contains("statically known callee"),
            "{}",
            text(&output)
        );
    }
    let f = Fixture::new(
        "open class Cell<T>{pub value:T;pub open fn set(&mut self,x:T){self.value=x;}} fn main(){let mut a=new Cell<i64>(1);let t=spawn a.set(7);t.join();}",
    );
    // Virtual dispatch passes the receiver; structural Sync is still required.
    rejected(&f.run(&["check", "main.wi"]), "E2402");
}

#[test]
fn parallel_suggestion_edit_reference_slots_and_reassignment() {
    for (defs, body, expected) in [
        (
            "class Value{pub n:i64;} fn set(x:&mut Value){x=new Value(7);}",
            "let mut a=new Value(1);let mut b=a;set(&mut a);set(&mut b);println(a.n);println(b.n);",
            "7\n7\n",
        ),
        (
            "class Cell{pub value:String;} fn set(x:&mut String){x=\"ok\";}",
            "let mut a=new Cell(\"a\");let mut b=new Cell(\"b\");set(&mut a.value);set(&mut b.value);println(a.value);println(b.value);",
            "ok\nok\n",
        ),
        (
            "class Pair{pub left:String;pub right:String;} fn set(x:&mut String){x=\"ok\";}",
            "let a=new Pair(\"a\",\"b\");set(&mut a.left);set(&mut a.right);println(a.left);println(a.right);",
            "ok\nok\n",
        ),
        (
            "fn set(x:&mut String){x=\"ok\";}",
            "let mut a=\"a\";let mut b=a;set(&mut a);set(&mut b);println(a);println(b);",
            "ok\nok\n",
        ),
        (
            "class Cell<T>{pub value:T;} fn set(x:&mut String){x=\"ok\";}",
            "let mut a=new Cell<String>(\"a\");let mut b=new Cell<String>(\"b\");set(&mut a.value);set(&mut b.value);println(a.value);println(b.value);",
            "ok\nok\n",
        ),
        (
            "class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} ",
            "let mut a=new Cell(1);let mut b=new Cell(2);a=new Cell(3);a.put();b.put();println(a.value);println(b.value);",
            "7\n7\n",
        ),
        (
            "class Cell{pub value:i64;pub fn put(&mut self,n:i64){self.value=n;}} ",
            "let mut a=new Cell(1);let mut b=a;a=new Cell(3);a.put(7);b.put(8);println(a.value);println(b.value);",
            "7\n8\n",
        ),
        (
            "class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} ",
            "let mut a=new Cell(1);let mut b=a;b=new Cell(3);a.put();b.put();println(a.value);println(b.value);",
            "7\n7\n",
        ),
        (
            "class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} ",
            "let mut a=new Cell(1);let mut b=new Cell(2);a=b;a=new Cell(3);a.put();b.put();println(a.value);println(b.value);",
            "7\n7\n",
        ),
    ] {
        let f = Fixture::new(&format!("{defs} fn main(){{{body}}}"));
        let original = f.compile_and_observe("original");
        assert_eq!(original, [expected, expected]);
        let query = f.query("main");
        assert_eq!(query["result"]["eligible"], 1, "{query}");
        let transaction = f.prepare(&query, &[0]);
        let validated = f.edit("validate", &transaction);
        assert_eq!(validated["verification"]["complete"], true);
        assert_eq!(
            validated["verification"]["signatures"]["changed"],
            json!([])
        );
        f.edit("apply", &transaction);
        assert_eq!(f.compile_and_observe("transformed"), original);
    }
}

#[test]
fn parallel_suggestion_edit_storage_alias_conflicts() {
    for (defs, prefix, first, second, code) in [
        (
            "class Cell{pub value:String;} fn set(x:&mut String){x=\"ok\";}",
            "let mut a=new Cell(\"a\");",
            "set(&mut a.value)",
            "set(&mut a.value)",
            "E1706",
        ),
        (
            "class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} ",
            "let mut a=new Cell(1);let mut b=new Cell(2);a=b;",
            "a.put()",
            "b.put()",
            "E2408",
        ),
    ] {
        let f = Fixture::new(&format!("{defs} fn main(){{{prefix}{first};{second};}}"));
        let source = f.source();
        let query = f.query("main");
        assert_eq!(query["result"]["eligible"], 0, "{query}");
        let candidate = &query["result"]["candidates"][0];
        assert!(
            !f.prepare_output(
                &[candidate["id"].as_str().unwrap()],
                query["revision"].as_str().unwrap()
            )
            .status
            .success()
        );
        let body =
            format!("{{{prefix}let x=spawn {first};let y=spawn {second};x.join();y.join();}}");
        let request = json!({"revision":query["revision"],"operations":[{"kind":"replace-body","function":candidate["function"],"body":body}]});
        fs::write(
            f.0.join("request.json"),
            serde_json::to_vec(&request).unwrap(),
        )
        .unwrap();
        let prepared = f.run(&[
            "edit",
            "prepare",
            "--entry",
            "main.wi",
            "--requests",
            "request.json",
        ]);
        success(&prepared);
        let prepared = protocol_result(&prepared);
        let transaction = prepared["transaction"].as_str().unwrap();
        rejected(&f.edit_output("validate", transaction), code);
        rejected(&f.edit_output("apply", transaction), "validated");
        assert_eq!(f.source(), source);
    }
}

#[test]
fn parallel_suggestion_edit_checked_constructors() {
    for (defs, body, expected) in [
        (
            r#"class Cell{pub value:i64;pub init(self,n:i64){self.value=n;}pub fn put(&mut self,n:i64){self.value=n;}} "#,
            r#"let mut a=new Cell(1);let mut b=new Cell(2);a.put(7);b.put(8);println(a.value);println(b.value);"#,
            "7\n8\n",
        ),
        (
            r#"class Cell{pub value:i64;pub init(self,n:i64){self.value=n;self.initialise();}pub fn put(&mut self,n:i64){self.value=n;}pub fn initialise(&mut self){self.write();}pub fn write(&mut self){self.value=2;}}   "#,
            r#"let mut a=new Cell(1);let mut b=new Cell(2);a.put(7);b.put(8);println(a.value);println(b.value);"#,
            "7\n8\n",
        ),
        (
            r#"class Cell<T>{pub value:T;pub init(self,n:T){self.value=n;}} fn put(c:&mut i64,n:i64){c=n;}"#,
            r#"let mut a=new Cell<i64>(1);let mut b=new Cell<i64>(2);put(&mut a.value,7);put(&mut b.value,8);println(a.value);println(b.value);"#,
            "7\n8\n",
        ),
        (
            r#"class Cell{pub value:String;pub init(self,n:String){self.value=n;}} fn set(c:&mut String,n:String){c=n;}"#,
            r#"let mut a=new Cell("a");let mut b=new Cell("b");set(&mut a.value,"left");set(&mut b.value,"right");println(a.value);println(b.value);"#,
            "left\nright\n",
        ),
        (
            r#"class Cell{pub value:i64;pub init(self,n:&i64){self.value=n;}pub fn put(&mut self,n:i64){self.value=n;}} "#,
            r#"let n=1;let mut a=new Cell(&n);let mut b=new Cell(&n);a.put(7);b.put(8);println(a.value);println(b.value);"#,
            "7\n8\n",
        ),
        (
            r#"class Cell{pub value:i64;pub init(self,n:i64){self.value=n;}pub fn put(&mut self,n:i64){self.value=n;}} "#,
            r#"let mut a=new Cell(1);let mut b=a;a=new Cell(2);a.put(7);b.put(8);println(a.value);println(b.value);"#,
            "7\n8\n",
        ),
        (
            r#"class Cell{pub value:i64;pub init(self,n:i64){self.value=id(n);}pub fn put(&mut self,n:i64)->i64{self.value=n;return self.value;}} fn id(n:i64)->i64{return n;} "#,
            r#"let mut first=new Cell(1);let mut second=new Cell(2);let a=first.put(7);let b=second.put(8);println(a);println(b);"#,
            "7\n8\n",
        ),
        (
            r#"class Cell{pub value:i64;pub init(self,n:i64){self.value=n;println(n);}pub fn put(&mut self,n:i64){self.value=n;}} "#,
            r#"let mut a=new Cell(1);let mut b=new Cell(2);a.put(7);b.put(8);println(a.value);println(b.value);"#,
            "1\n2\n7\n8\n",
        ),
        (
            r#"class State{pub value:i64;} fn touch(s:&mut State){s.value=3;} class Cell{pub value:i64;pub init(self,s:&mut State){self.value=s.value;touch(&mut s);}pub fn put(&mut self,n:i64){self.value=n;}} "#,
            r#"let mut s=new State(1);let mut a=new Cell(&mut s);let mut b=new Cell(&mut s);a.put(7);b.put(8);println(a.value);println(b.value);println(s.value);"#,
            "7\n8\n3\n",
        ),
    ] {
        let f = Fixture::new(&format!("{defs} fn main(){{{body}}}"));
        let original = f.compile_and_observe("original");
        assert_eq!(original, [expected, expected]);
        let query = f.query("main");
        assert_eq!(query["result"]["eligible"], 1, "{query}");
        let transaction = f.prepare(&query, &[0]);
        let validated = f.edit("validate", &transaction);
        assert_eq!(validated["verification"]["complete"], true);
        assert_eq!(
            validated["verification"]["signatures"]["changed"],
            json!([])
        );
        f.edit("apply", &transaction);
        assert_eq!(f.compile_and_observe("transformed"), original);
    }
}

#[test]
fn parallel_suggestion_edit_constructor_escape_conflicts() {
    for (defs, prefix, first, second, code) in [
        (
            r#"class Cell{pub value:i64;pub init(self,n:i64){self.value=n;}pub fn put(&mut self){self.value=7;}} "#,
            r#"let mut a=new Cell(1);let mut b=a;"#,
            r#"a.put()"#,
            r#"b.put()"#,
            r#"E2408"#,
        ),
        (
            r#"import std::collections::Array; class Cell{pub value:i64;pub init(self,n:i64,sink:&mut Array<Cell>){self.value=n;save(self,&mut sink);}pub fn put(&mut self){self.value=7;}} fn save(c:Cell,sink:&mut Array<Cell>){sink.push(c);} "#,
            r#"let mut sink:Array<Cell>=[];let mut a=new Cell(1,&mut sink);let mut b=new Cell(2,&mut sink);"#,
            r#"a.put()"#,
            r#"b.put()"#,
            r#"E2408"#,
        ),
    ] {
        let f = Fixture::new(&format!("{defs} fn main(){{{prefix}{first};{second};}}"));
        let source = f.source();
        let query = f.query("main");
        assert_eq!(query["result"]["eligible"], 0, "{query}");
        let candidate = &query["result"]["candidates"][0];
        assert!(
            !f.prepare_output(
                &[candidate["id"].as_str().unwrap()],
                query["revision"].as_str().unwrap()
            )
            .status
            .success()
        );
        let body =
            format!("{{{prefix}let x=spawn {first};let y=spawn {second};x.join();y.join();}}");
        let request = json!({"revision":query["revision"],"operations":[{"kind":"replace-body","function":candidate["function"],"body":body}]});
        fs::write(
            f.0.join("request.json"),
            serde_json::to_vec(&request).unwrap(),
        )
        .unwrap();
        let prepared = f.run(&[
            "edit",
            "prepare",
            "--entry",
            "main.wi",
            "--requests",
            "request.json",
        ]);
        success(&prepared);
        let prepared = protocol_result(&prepared);
        let transaction = prepared["transaction"].as_str().unwrap();
        rejected(&f.edit_output("validate", transaction), code);
        rejected(&f.edit_output("apply", transaction), "validated");
        assert_eq!(f.source(), source);
    }
}

#[test]
fn parallel_suggestion_edit_imported_constructor() {
    let f = Fixture::new(
        "import cells::Cell; fn main(){let mut a=new Cell(1);let mut b=new Cell(2);a.put(7);b.put(8);println(a.value);println(b.value);}",
    );
    fs::write(f.0.join("cells.wi"), "pub class Cell{pub value:i64;pub init(self,n:i64){self.value=n;self.initialise();}pub fn put(&mut self,n:i64){self.value=n;}pub fn initialise(&mut self){self.value=2;}}  ").unwrap();
    let original = f.compile_and_observe("original");
    assert_eq!(original, ["7\n8\n", "7\n8\n"]);
    let query = f.query("main");
    assert_eq!(query["result"]["eligible"], 1, "{query}");
    let transaction = f.prepare(&query, &[0]);
    assert_eq!(
        f.edit("validate", &transaction)["verification"]["complete"],
        true
    );
    f.edit("apply", &transaction);
    assert_eq!(f.compile_and_observe("transformed"), original);
}

#[test]
fn parallel_suggestion_edit_evaluated_values_and_parent_reads() {
    for (defs, body, expected) in [
        (
            r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn use_early(x:&mut i64,n:i64){x=8;} fn id(n:i64)->i64{return n;} fn hold(c:Cell){}"#,
            r#"let mut a=new Cell(1);let mut b=new Cell(2);let old=a;use_early(&mut a.value,replace(&mut a,b));b.put();println(old.value);println(b.value);"#,
            "8\n7\n",
        ),
        (
            r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn use_early(x:&mut i64,n:i64){x=8;} fn id(n:i64)->i64{return n;} fn hold(c:Cell){}"#,
            r#"let mut a=new Cell(1);let mut b=new Cell(2);let old=a;use_early(&mut a.value,id(replace(&mut a,b)));b.put();println(old.value);println(b.value);"#,
            "8\n7\n",
        ),
        (
            r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn use_early(x:&mut i64,n:i64){x=8;}"#,
            r#"let mut a=new Cell(1);let mut b=new Cell(2);let old=a;use_early(&mut a.value,true?replace(&mut a,b):0);b.put();println(old.value);println(b.value);"#,
            "8\n7\n",
        ),
        (
            r#"class Cell{pub value:i64;pub fn use(&mut self,n:i64){self.value=8;}pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn use_early(x:&mut i64,n:i64){x=8;} fn id(n:i64)->i64{return n;} fn hold(c:Cell){}"#,
            r#"let mut a=new Cell(1);let mut b=new Cell(2);let old=a;a.use(replace(&mut a,b));b.put();println(old.value);println(b.value);"#,
            "8\n7\n",
        ),
        (
            r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn use_early(x:&mut i64,n:i64){x=8;} fn id(n:i64)->i64{return n;} fn hold(c:Cell){}"#,
            r#"let mut a=new Cell(1);let y=id(a.value);hold(a);println(y);"#,
            "1\n",
        ),
        (
            r#"fn nop(x:&mut i64){} fn id(n:i64)->i64{return n;}"#,
            r#"let mut a=1;nop(&mut a);let y=id(a);println(y);"#,
            "1\n",
        ),
        (
            r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=8;}} fn set(x:&mut i64)->i64{x=7;return 1;} "#,
            r#"let mut x=1;new Cell(set(&mut x)).put();set(&mut x);println(x);"#,
            "7\n",
        ),
    ] {
        let f = Fixture::new(&format!("{defs} fn main(){{{body}}}"));
        let original = f.compile_and_observe("original");
        assert_eq!(original, [expected, expected]);
        let query = f.query("main");
        assert_eq!(query["result"]["eligible"], 1, "{query}");
        let transaction = f.prepare(&query, &[0]);
        let validated = f.edit("validate", &transaction);
        assert_eq!(validated["verification"]["complete"], true);
        assert_eq!(
            validated["verification"]["signatures"]["changed"],
            json!([])
        );
        f.edit("apply", &transaction);
        assert_eq!(f.compile_and_observe("transformed"), original);
    }
}

#[test]
fn parallel_suggestion_edit_late_value_and_object_read_conflicts() {
    for (defs, prefix, first, second, observe, expected) in [
        (
            "class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn id(n:i64)->i64{return n;}",
            "let mut a=new Cell(1);let mut b=new Cell(2);replace(&mut a,b);",
            "b.put()",
            "id(a.value)",
            "println(b.value);",
            "7\n",
        ),
        (
            "class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn use_value(n:i64,x:&mut i64){x=8;}",
            "let mut a=new Cell(1);let mut b=new Cell(2);",
            "use_value(replace(&mut a,b),&mut a.value)",
            "b.put()",
            "println(b.value);",
            "7\n",
        ),
        (
            "class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn hold(c:Cell){}  fn id(n:i64)->i64{return n;}",
            "let mut a=new Cell(1);",
            "hold(a)",
            "id(a.value)",
            "println(a.value);",
            "1\n",
        ),
    ] {
        let f = Fixture::new(&format!(
            "{defs} fn main(){{{prefix}{first};{second};{observe}}}"
        ));
        assert_eq!(f.compile_and_observe("sequential"), [expected, expected]);
        let source = f.source();
        let query = f.query("main");
        assert_eq!(query["result"]["eligible"], 0, "{query}");
        let candidate = &query["result"]["candidates"][0];
        assert!(
            !f.prepare_output(
                &[candidate["id"].as_str().unwrap()],
                query["revision"].as_str().unwrap()
            )
            .status
            .success()
        );
        let body = format!(
            "{{{prefix}let x=spawn {first};let y=spawn {second};x.join();y.join();{observe}}}"
        );
        fs::write(f.0.join("request.json"),serde_json::to_vec(&json!({"revision":query["revision"],"operations":[{"kind":"replace-body","function":candidate["function"],"body":body}]})).unwrap()).unwrap();
        let prepared = f.run(&[
            "edit",
            "prepare",
            "--entry",
            "main.wi",
            "--requests",
            "request.json",
        ]);
        success(&prepared);
        let prepared = protocol_result(&prepared);
        let transaction = prepared["transaction"].as_str().unwrap();
        rejected(&f.edit_output("validate", transaction), "E2408");
        rejected(&f.edit_output("apply", transaction), "validated");
        assert_eq!(f.source(), source);
    }
}

#[test]
fn parallel_extended_edit_lifecycle_native_equivalence() {
    let f = Fixture::new(include_str!("../example/parallel_extended.wi"));
    let original = f.compile_and_observe("extended_original");
    assert_eq!(original[0], original[1]);
    let mut ids = Vec::<String>::new();
    let mut revision = String::new();
    for name in [
        "entry_fields",
        "entry_indices",
        "entry_loop",
        "fields",
        "indices",
        "branch",
        "main::iteration",
        "protocol",
        "collect",
    ] {
        let output = f.run(&[
            "parallel",
            name,
            "--extended",
            "--source",
            "main.wi",
            "--all",
            "--format",
            "json",
        ]);
        success(&output);
        let query: Value = serde_json::from_slice(&output.stdout).unwrap();
        revision = query["revision"].as_str().unwrap().to_owned();
        ids.extend(
            query["result"]["extended"]["opportunities"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|c| c["edit_available"] == true)
                .map(|c| c["id"].as_str().unwrap().to_owned()),
        );
    }
    assert_eq!(ids.len(), 10);
    let output = f.prepare_output(
        &ids.iter().map(String::as_str).collect::<Vec<_>>(),
        &revision,
    );
    success(&output);
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    let transaction = result["result"]["transaction"].as_str().unwrap();
    assert_eq!(f.source(), include_str!("../example/parallel_extended.wi"));
    f.edit("preview", transaction);
    assert_eq!(
        f.edit("validate", transaction)["verification"]["complete"],
        true
    );
    f.edit("apply", transaction);
    assert_eq!(f.compile_and_observe("extended_transformed"), original);
    assert!(!f.prepare_output(&[&ids[0]], &revision).status.success());
}

#[test]
fn parallel_suggestion_edit_structured_loops() {
    for (definitions, body, expected) in [
        (
            "fn fold(r:Range<i64>)->i64{let mut v=0;for i in r{v=v ^ i;}return v;}",
            "let r=0..8;let a=fold(r);let b=fold(r);println(a);println(b);",
            "0\n0\n",
        ),
        (
            "class Cell{pub value:i64;pub fn put(&mut self,flag:bool){match flag{true=>{for i in 0..8{self.value=i;}},false=>{self.value=8;}}}} ",
            "let mut a=new Cell(0);let mut b=new Cell(1);a.put(true);b.put(false);println(a.value);println(b.value);",
            "7\n8\n",
        ),
        (
            "fn fold(n:i64)->i64{let mut v=0;for i in 0..n{if i==2{continue;}v=v ^ i;}return v;}",
            "let a=fold(8);let b=fold(4);println(a);println(b);",
            "2\n2\n",
        ),
        (
            "class Cell{pub value:i64;pub fn put(&mut self){for i in 0..8{if i==6{break;}self.value=i;}}} ",
            "let mut a=new Cell(0);let mut b=new Cell(1);a.put();b.put();println(a.value);println(b.value);",
            "5\n5\n",
        ),
        (
            "fn put(x:&mut i64){for i in 0..8{for j in 0..4{x=i ^ j;}}}",
            "let mut a=0;let mut b=0;put(&mut a);put(&mut b);println(a);println(b);",
            "4\n4\n",
        ),
    ] {
        let f = Fixture::new(&format!("{definitions} fn main(){{{body}}}"));
        let original = f.compile_and_observe("original");
        assert_eq!(original, [expected, expected]);
        let query = f.query("main");
        assert_eq!(query["result"]["eligible"], 1, "{query}");
        let transaction = f.prepare(&query, &[0]);
        let validated = f.edit("validate", &transaction);
        assert_eq!(validated["verification"]["complete"], true);
        f.edit("apply", &transaction);
        assert_eq!(f.compile_and_observe("transformed"), original);
    }
}

#[test]
fn parallel_suggestion_edit_joined_panics_preserve_sequential_observation() {
    for (first, second) in [
        ("1", "2"),
        ("9223372036854775807", "2"),
        ("1", "9223372036854775807"),
    ] {
        let source = format!(
            r#"
fn checked(x:i64)->i64 {{return x+1;}}
fn subject() {{let a=checked({first});let b=checked({second});println(a);println(b);}}
fn main() {{
    if true {{
        defer match recover() {{Some(info)=>println(info.message),None=>{{}}}}
        subject();
    }}
    println("after");
}}
"#
        );
        let f = Fixture::new(&source);
        let before = f.compile_and_observe("before");
        let query = f.query("subject");
        // Ranking reflects estimated work, so select the intended source pair.
        let index = query["result"]["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .position(|candidate| {
                candidate["spans"][0]["start"].as_u64()
                    == Some(source.find("let a=").unwrap() as u64)
            })
            .unwrap();
        assert_eq!(
            query["result"]["candidates"][index]["eligibility"], "ELIGIBLE",
            "{query}"
        );
        let tx = f.prepare(&query, &[index]);
        f.edit("validate", &tx);
        f.edit("apply", &tx);
        assert!(f.source().contains("spawn"));
        assert_eq!(f.compile_and_observe("after"), before);
    }
}

#[test]
fn parallel_benefit_end_to_end() {
    let source = include_str!("../example/parallel_benefit.wi");
    let f = Fixture::new(source);
    let query = f.query("main");
    let candidate = &query["result"]["candidates"][0];
    assert_eq!(candidate["eligibility"], "ELIGIBLE");
    assert_eq!(candidate["profitability"], "LIKELY_BENEFICIAL");
    assert!(candidate["estimated_work"].as_u64().unwrap() > 1_000_000);
    let output = f.run(&[
        "parallel", "main", "--source", "main.wi", "--format", "json", "--all",
    ]);
    success(&output);
    let parallel: Value = serde_json::from_slice(&output.stdout).unwrap();
    let opportunity = &parallel["result"]["extended"]["opportunities"][0];
    assert_eq!(opportunity["rewrite_safety"], "proven");
    assert_eq!(opportunity["profitability"], candidate["profitability"]);
    assert_eq!(opportunity["estimated_work"], candidate["estimated_work"]);
    for command in [
        vec!["parallel", "main"],
        vec!["suggest", "parallel", "main"],
    ] {
        let mut args = command;
        args.extend(["--source", "main.wi", "--all"]);
        let output = f.run(&args);
        success(&output);
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("ELIGIBLE"), "{text}");
        assert!(
            text.contains("likely beneficial (static work estimate)"),
            "{text}"
        );
    }
    let original = f.compile_and_observe("sequential");
    assert_eq!(original, ["500000332040\n", "500000332040\n"]);
    let transaction = f.prepare(&query, &[0]);
    f.edit("preview", &transaction);
    assert_eq!(f.source(), source);
    let validated = f.edit("validate", &transaction);
    assert_eq!(validated["verification"]["complete"], true);
    f.edit("apply", &transaction);
    let edited = f.source();
    assert_eq!(edited.matches(" = spawn ").count(), 2);
    assert_eq!(edited.matches(".join()").count(), 2);
    assert_eq!(f.compile_and_observe("parallel"), original);
}

#[test]
fn parallel_readonly_array_edits_validate_and_run() {
    for source in [
        include_str!("../example/parallel_readonly_arrays.wi").to_owned(),
        "import std::collections::Array; fn read(xs:Array<i64>)->i64{return xs.len();} fn report(){let xs=[1,2,3];let a=read(xs);let b=read(xs);println(a);println(b);} fn main(){report();}".into(),
    ] {
        let fixture=Fixture::new(&source);
        let original=fixture.compile_and_observe("readonly_original");
        let query=fixture.query("report");
        assert_eq!(query["result"]["candidates"][0]["eligibility"],"ELIGIBLE","{query}");
        let transaction=fixture.prepare(&query,&[0]);
        let validated=fixture.edit("validate",&transaction);
        assert_eq!(validated["verification"]["complete"],true,"{validated}");
        fixture.edit("apply",&transaction);
        assert_eq!(fixture.compile_and_observe("readonly_parallel"),original);
    }
}

#[test]
fn parallel_portable_candidate_prepares_relocated_source() {
    let original = Fixture::new(SAFE);
    let relocated = Fixture::new(SAFE);
    let before = original.query("main");
    let after = relocated.query("main");
    assert_eq!(
        before["result"]["candidates"][0]["id"],
        after["result"]["candidates"][0]["id"]
    );
    success(&relocated.prepare_output(
        &[before["result"]["candidates"][0]["id"].as_str().unwrap()],
        after["revision"].as_str().unwrap(),
    ));
}

#[test]
fn parallel_example_comment_commands_execute() {
    let fixture = Fixture::new(SAFE);
    let example = include_str!("../example/parallel_benefit.wi");
    fs::create_dir(fixture.0.join("example")).unwrap();
    fs::write(fixture.0.join("example/parallel_benefit.wi"), example).unwrap();
    let query = fixture.run(&[
        "suggest",
        "parallel",
        "main",
        "--source",
        "example/parallel_benefit.wi",
        "--all",
        "--format",
        "json",
    ]);
    success(&query);
    let query: Value = serde_json::from_slice(&query.stdout).unwrap();
    let id = query["result"]["candidates"][0]["id"].as_str().unwrap();
    let revision = query["revision"].as_str().unwrap();
    let mut transaction = String::new();
    for line in example.lines().filter(|line| line.starts_with("//")) {
        let Some((_, command)) = line.split_once("willow ") else {
            continue;
        };
        let command = command
            .replace("<id>", id)
            .replace("<revision>", revision)
            .replace("<transaction>", &transaction);
        let args: Vec<_> = command.split_whitespace().collect();
        let output = fixture.run(&args);
        success(&output);
        if args.contains(&"--prepare") {
            let result: Value = serde_json::from_slice(&output.stdout).unwrap();
            transaction = result["result"]["transaction"].as_str().unwrap().into();
        }
    }
    let source = fs::read_to_string(fixture.0.join("example/parallel_benefit.wi")).unwrap();
    assert!(source.contains("let first_task = spawn fib(30)"));
    assert!(source.contains("let first = first_task.join()"));
}

#[test]
fn parallel_edit_workspace_selectors_lifecycle() {
    for project in [false, true] {
        let f = Fixture::new(SAFE);
        if project {
            fs::create_dir(f.0.join("src")).unwrap();
            fs::write(f.0.join("project.toml"), "[willow]\nmanifest-version=1\n[project]\nname='parallel'\nversion='0.1.0'\nentry='main.wi'\n").unwrap();
        }
        let (flag, value) = if project {
            ("--project-dir", ".")
        } else {
            ("--source", "main.wi")
        };
        let output = f.run(&[
            "suggest", "parallel", "main", flag, value, "--format", "json", "--all",
        ]);
        success(&output);
        let q: Value = serde_json::from_slice(&output.stdout).unwrap();
        let output = f.run(&[
            "suggest",
            "parallel",
            flag,
            value,
            "--prepare",
            q["result"]["candidates"][0]["id"].as_str().unwrap(),
            "--revision",
            q["revision"].as_str().unwrap(),
            "--format",
            "json",
        ]);
        success(&output);
        let prepared: Value = serde_json::from_slice(&output.stdout).unwrap();
        let id = prepared["result"]["transaction"].as_str().unwrap();
        for operation in ["preview", "validate", "apply", "recover"] {
            if operation == "recover" {
                // Simulate interruption after commit but before marker cleanup.
                fs::write(f.0.join(".willow-edits/active"), id).unwrap();
            }
            success(&f.run(&["edit", operation, flag, value, "--transaction", id]));
        }
        assert!(f.source().contains("let a=a_task.join()"));
    }
}

#[test]
fn parallel_imported_candidates_survive_relocation_at_different_depths() {
    for (source, selector) in [
        (format!("import std::collections::Array; {SAFE}"), "main"),
        (
            format!("import std::collections::Array; import std::json; {SAFE}"),
            "main",
        ),
        (
            include_str!("../example/parallel_map_suggestions.wi").to_owned(),
            "collect",
        ),
    ] {
        let original = Fixture::new(&source);
        let before = original.query(selector);
        for depth in [1, 4, 12] {
            let relocated = Fixture::new(&source);
            let nested = relocated.0.join("nested/".repeat(depth));
            fs::create_dir_all(&nested).unwrap();
            fs::write(nested.join("main.wi"), &source).unwrap();
            let nested = Fixture(nested);
            let after = nested.query(selector);
            let id = before["result"]["candidates"][0]["id"].as_str().unwrap();
            assert_eq!(id, after["result"]["candidates"][0]["id"].as_str().unwrap());
            success(&nested.prepare_output(&[id], after["revision"].as_str().unwrap()));
        }
    }
}
