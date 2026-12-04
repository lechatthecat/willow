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
        assert_eq!(query["result"]["eligible"], 1);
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
        .filter(|candidate| candidate["eligibility"] == "ELIGIBLE")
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
    let source = "fn id(x:i64)->i64{return x;} fn main(){let __willow_parallel_task_0=99;let a=id(1);let b=id(2);let c=id(3);let d=id(4);println(__willow_parallel_task_0);println(a);println(b);println(c);println(d);}";
    let f = Fixture::new(source);
    let query = f.query("main");
    assert_eq!(query["result"]["eligible"], 3, "{query}");
    let transaction = f.prepare(&query, &[0, 2]);
    let preview = f.edit("preview", &transaction);
    assert_eq!(preview["changes"].as_array().unwrap().len(), 1);
    let after = preview["changes"][0]["after"].as_str().unwrap();
    assert_eq!(after.matches("let __willow_parallel_task_0=").count(), 1);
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
            "fn id(x:i64)->i64{return x;} class C{pub fn subject(self){let a=id(1);let b=id(2);println(a);println(b);}} open class Base{} class Derived extends Base{} fn main(){let c=new C();c.subject();}",
            "1\n2\n",
        ),
        (
            "fn id(x:i64)->i64{return x;} interface I{@effects(no_wait) fn other(self);} class C implements I{pub fn other(self){} pub fn subject(self){let a=id(1);let b=id(2);println(a);println(b);}} fn main(){let c=new C();c.subject();}",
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
        let transaction = f.prepare(&query, &[0]);
        let preview = f.edit("preview", &transaction);
        assert_eq!(preview["changes"].as_array().unwrap().len(), 1);
        assert_eq!(f.source(), source);
        let validated = f.edit("validate", &transaction);
        assert_eq!(validated["verification"]["complete"], true);
        f.edit("apply", &transaction);
        assert_eq!(f.compile_and_observe("transformed"), original);
    }
    for source in [
        "fn child(x:i64)->i64{return x+1;} fn subject(x:i64){(spawn child(x)).join();(spawn child(x)).join();} fn main(){}",
        "fn child(){println(1);} fn subject(){(spawn child()).join();(spawn child()).join();} fn main(){}",
        "fn child(){sleep(1);} fn subject(){(spawn child()).join();(spawn child()).join();} fn main(){}",
        "fn child()->i64{return child();} fn subject(){(spawn child()).join();(spawn child()).join();} fn main(){}",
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
