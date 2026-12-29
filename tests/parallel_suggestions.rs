#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

//! Focused suggestion protocol and safety perspectives; no program execution by query.
use serde_json::Value;
use std::{fs, path::PathBuf, process::Command};

struct Fixture(PathBuf);
impl Fixture {
    fn new(source: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "willow-suggestions-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("main.wi"), source).unwrap();
        Self(root)
    }
    fn run(&self, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(&self.0)
            .args(args)
            .output()
            .unwrap()
    }
    fn query(&self, selector: Option<&str>, flags: &[&str]) -> Value {
        let mut args = vec!["suggest", "parallel"];
        args.extend(selector);
        args.extend(["--source", "main.wi", "--format", "json"]);
        args.extend(flags);
        let output = self.run(&args);
        assert!(
            output.status.success(),
            "{}\n{}",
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
fn parallel_benefit_method_summary_fallback() {
    let source = include_str!("../example/parallel_method_benefit.wi");
    for (name, source, selector, expected) in [
        ("distinct_receivers", source.to_owned(), "calculate", "LIKELY_NOT_BENEFICIAL"),
        ("shared_receiver", source.replace("right.read()", "left.read()"), "calculate", "LIKELY_NOT_BENEFICIAL"),
        ("discarded_results", source.replace("let a = left.read();", "left.read();").replace("let b = right.read();", "right.read();").replace("return a + b;", "return 0;"), "calculate", "LIKELY_NOT_BENEFICIAL"),
        ("mixed_direct_method", source.replace("right.read()", "identity(9)") + " fn identity(x:i64)->i64{return x;}", "calculate", "LIKELY_NOT_BENEFICIAL"),
        ("modeled_unknown_control", "fn choose(x:bool)->i64{if x{return 1;}return 2;} fn subject(x:bool){let a=choose(x);let b=choose(x);} fn main(){}".into(), "subject", "UNKNOWN"),
    ] {
        let f = Fixture::new(&source);
        let report = f.query(Some(selector), &["--all"]);
        let candidates = report["result"]["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 1, "{name}: {report}");
        let candidate = &candidates[0];
        assert_eq!(candidate["eligibility"], "ELIGIBLE", "{name}: {report}");
        assert_eq!(candidate["profitability"], expected, "{name}: {report}");
        assert_eq!(candidate["estimated_work"].is_null(), expected == "UNKNOWN", "{name}: {report}");
        let output = f.run(&["parallel", selector, "--source", "main.wi", "--format", "json", "--all"]);
        assert!(output.status.success(), "{name}: {}", String::from_utf8_lossy(&output.stderr));
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        let opportunities = report["result"]["extended"]["opportunities"].as_array().unwrap();
        assert_eq!(opportunities.len(), 1, "{name}: {report}");
        assert_eq!(opportunities[0]["profitability"], expected, "{name}: {report}");
        assert_eq!(opportunities[0]["estimated_work"], candidate["estimated_work"], "{name}: {report}");
    }
}

#[test]
fn parallel_suggestions_safety_perspectives() {
    let prefix = "fn id(x:i64)->i64{return x;} fn flag(x:i64)->i64{return x & 1;} fn main(){}";
    let cases = [
        (
            "constant",
            "fn f()->i64{return 1;} fn subject(){let a=f();let b=f();}",
            true,
            "",
        ),
        (
            "shared_scalar",
            "fn subject(x:i64){let a=id(x);let b=flag(x);}",
            true,
            "",
        ),
        (
            "discarded_void",
            "fn f(){} fn subject(){f();f();}",
            true,
            "",
        ),
        (
            "branch_callee",
            "fn f(x:i64)->i64{if x>0{return x;}return 0;} fn subject(x:i64){let a=f(x);let b=id(x);}",
            true,
            "",
        ),
        (
            "immutable_text",
            "fn f(x:String)->i64{return x.len();} fn subject(x:String){let a=f(x);let b=f(x);}",
            true,
            "",
        ),
        (
            "immutable_record",
            "class R{pub value:i64;} fn f(r:R)->i64{return r.value;} fn subject(r:R){let a=f(r);let b=f(r);}",
            true,
            "",
        ),
        (
            "immutable_field_argument",
            "class R{pub value:i64;} fn subject(r:R){let a=id(r.value);let b=flag(r.value);}",
            true,
            "",
        ),
        (
            "direct_immutable_length",
            "fn subject(x:FrozenArray<i64>){let a=x.len();let b=x.len();}",
            true,
            "",
        ),
        (
            "frozen",
            "fn f(x:FrozenArray<i64>)->i64{return x.len();} fn subject(x:FrozenArray<i64>){let a=f(x);let b=f(x);}",
            true,
            "",
        ),
        (
            "pure_annotation",
            "@effects(pure) fn f(x:i64)->i64{return x;} fn subject(){let a=f(1);let b=f(2);}",
            true,
            "",
        ),
        (
            "verified",
            "@verified fn f()->i64 ensures result==0 {let mut n=2;while n>0 invariant n>=0 invariant n<=2 variant n {n=n-1;}return n;} fn subject(){let a=f();let b=id(1);}",
            true,
            "",
        ),
        (
            "immediate",
            "fn subject(){let a=(spawn id(1)).join();let b=(spawn id(2)).join();}",
            true,
            "",
        ),
        (
            "mixed",
            "fn subject(){let a=id(1);let b=(spawn id(2)).join();}",
            true,
            "",
        ),
        (
            "dependency",
            "fn subject(){let a=id(1);let b=id(a);}",
            false,
            "DATA_DEPENDENCY",
        ),
        (
            "overflow",
            "fn f(x:i64)->i64{return x+1;} fn subject(x:i64){let a=f(x);let b=id(x);}",
            true,
            "",
        ),
        (
            "io",
            "fn f()->i64{println(1);return 1;} fn subject(){let a=f();let b=f();}",
            false,
            "IO_ORDER",
        ),
        (
            "argument_io",
            "fn f()->i64{println(1);return 1;} fn subject(){let a=id(f());let b=id(f());}",
            false,
            "IO_ORDER",
        ),
        (
            "sleep",
            "fn f()->i64{sleep(1);return 1;} fn subject(){let a=f();let b=id(1);}",
            false,
            "WAIT_PROTOCOL",
        ),
        (
            "task_input",
            "fn subject(t:Task<i64>){let a=t.join();let b=id(1);}",
            false,
            "WAIT_PROTOCOL",
        ),
        (
            "channel",
            "fn f(c:&mut Channel<i64>)->i64{return c.recv();} fn subject(c:&mut Channel<i64>){let a=f(&mut c);let b=f(&mut c);}",
            false,
            "WAIT_PROTOCOL",
        ),
        (
            "callback",
            "fn subject(f:&mut fn(i64)->i64){let a=f(1);let b=id(2);}",
            false,
            "UNSUPPORTED_PATTERN",
        ),
        (
            "recursive",
            "fn f(x:i64)->i64{return f(x);} fn subject(x:i64){let a=f(x);let b=id(x);}",
            true,
            "",
        ),
        (
            "caller_contract",
            "@effects(no_wait) fn subject(){let a=id(1);let b=id(2);}",
            false,
            "CONTRACT_CHANGE",
        ),
        (
            "cleanup",
            "fn subject(){defer{println(0);}let a=id(1);let b=id(2);}",
            false,
            "LIFETIME_CHANGE",
        ),
        (
            "readonly_record_with_unused_writer",
            "class R{pub value:i64;} fn write(r:&mut R){r.value=4;} fn f(r:R)->i64{return r.value;} fn subject(r:R){let a=f(r);let b=f(r);}",
            true,
            "PROVEN",
        ),
        (
            "atomic",
            "fn f(a:AtomicI64)->i64{return a.load();} fn subject(a:AtomicI64){let x=f(a);let y=f(a);}",
            false,
            "WAIT_PROTOCOL",
        ),
    ];
    for (name, source, safe, reason) in cases {
        let f = Fixture::new(&format!("{prefix} {source}"));
        let report = f.query(Some("subject"), &["--all", "--explain"]);
        let candidates = report["result"]["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 1, "{name}: {report}");
        let c = &candidates[0];
        assert_eq!(c["eligibility"] == "ELIGIBLE", safe, "{name}: {report}");
        assert_eq!(c["edit_available"], safe, "{name}");
        assert!(
            ["UNKNOWN", "LIKELY_NOT_BENEFICIAL", "LIKELY_BENEFICIAL"]
                .contains(&c["profitability"].as_str().unwrap())
        );
        assert_eq!(c["spans"].as_array().unwrap().len(), 2);
        if !safe {
            assert!(
                c["obligations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|o| o["reason_code"] == reason),
                "{name}: {report}"
            );
        }
    }
}

#[test]
fn parallel_suggestions_formats_selection_and_no_writes() {
    let source =
        "fn f()->i64{return 1;} fn subject(){let a=f();let b=f();} fn empty(){} fn main(){}";
    let f = Fixture::new(source);
    let first = f.query(Some("subject"), &["--all"]);
    assert_eq!(first, f.query(Some("subject"), &["--all"]));
    let ndjson = f.run(&[
        "suggest", "parallel", "subject", "--source", "main.wi", "--format", "ndjson", "--all",
    ]);
    assert_eq!(
        first,
        serde_json::from_slice::<Value>(&ndjson.stdout).unwrap()
    );
    let human = f.run(&[
        "suggest",
        "parallel",
        "subject",
        "--source",
        "main.wi",
        "--explain",
    ]);
    let text = String::from_utf8(human.stdout).unwrap();
    assert!(
        text.contains("ELIGIBLE") && text.contains("main.wi:1:"),
        "{text}"
    );
    assert_eq!(text.lines().count(), 1);
    for internal in [
        "DISCHARGED",
        "Assumptions",
        "revision=",
        "compiler=",
        "configuration=",
    ] {
        assert!(!text.contains(internal), "{text}");
    }
    for identity in ["revision", "compiler", "configuration"] {
        assert!(first["result"][identity].is_string());
    }
    let empty_human = f.run(&["suggest", "parallel", "empty", "--source", "main.wi"]);
    assert!(empty_human.status.success());
    assert_eq!(
        String::from_utf8(empty_human.stdout).unwrap(),
        "No parallel candidates.\n"
    );
    assert_eq!(f.query(None, &["--all"])["result"]["total"], 1);
    assert_eq!(f.query(Some("empty"), &[])["result"]["total"], 0);
    assert_eq!(fs::read_to_string(f.0.join("main.wi")).unwrap(), source);
    assert!(!f.0.join(".willow-edits").exists());
    for (args, exit) in [
        (vec!["suggest", "parallel", "--fix"], 2),
        (vec!["suggest", "parallel", "--format", "json", "--bad"], 2),
        (
            vec![
                "suggest", "parallel", "missing", "--source", "main.wi", "--format", "json",
            ],
            1,
        ),
        (
            vec![
                "suggest",
                "parallel",
                "--source",
                "absent.wi",
                "--format",
                "json",
            ],
            1,
        ),
    ] {
        assert_eq!(f.run(&args).status.code(), Some(exit), "{args:?}");
    }
}

#[test]
fn parallel_suggestions_display_limits_budget_and_linear_pairs() {
    for n in [8, 32, 128] {
        let body = (0..n).map(|i| format!("let v{i}=f();")).collect::<String>();
        let f = Fixture::new(&format!(
            "fn f()->i64{{return 1;}} fn subject(){{{body}}} fn main(){{}}"
        ));
        let all = f.query(Some("subject"), &["--all"]);
        let candidates = all["result"]["candidates"].as_array().unwrap();
        assert_eq!(
            candidates
                .iter()
                .filter(|c| c["kind"] == "overlap_adjacent_calls")
                .count(),
            n - 1
        );
        assert_eq!(
            candidates
                .iter()
                .filter(|c| c["kind"] == "overlap_call_group")
                .count(),
            1
        );
        assert_eq!(all["result"]["total"], n);
        assert_eq!(all["result"]["eligible"], n);
        let limited = f.query(Some("subject"), &[]);
        assert_eq!(limited["result"]["shown"], n.min(50));
        assert_eq!(limited["result"]["truncated"], n > 50);
        eprintln!("suggest operations={n} pairs={} groups=1", n - 1);
    }
    let body = (0..2050)
        .map(|i| format!("let v{i}=f();"))
        .collect::<String>();
    let f = Fixture::new(&format!(
        "fn f()->i64{{return 1;}} fn subject(){{{body}}} fn main(){{}}"
    ));
    let report = f.query(Some("subject"), &["--all", "--include-unknown"]);
    assert_eq!(report["result"]["coverage"], "incomplete");
    assert_eq!(report["result"]["eligible"], 0);
}

#[test]
fn parallel_suggestions_golden_and_normal_compilation_invariance() {
    let f = Fixture::new(include_str!("regressions/parallel_suggestions.wi"));
    let before = f.run(&["build", "main.wi", "--emit-lir"]);
    assert!(
        before.status.success(),
        "{}",
        String::from_utf8_lossy(&before.stderr)
    );
    let mut actual = Vec::new();
    for selector in ["safe", "dependent", "fallible"] {
        let value = f.query(Some(selector), &["--all", "--explain"]);
        let candidate = &value["result"]["candidates"][0];
        let codes: Vec<_> = candidate["obligations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["reason_code"].clone())
            .collect();
        actual.push(serde_json::json!({"selector":candidate["selector"],"eligibility":candidate["eligibility"],"profitability":candidate["profitability"],"edit_available":candidate["edit_available"],"codes":codes}));
    }
    let golden: Value =
        serde_json::from_str(include_str!("fixtures/suggest_parallel.golden.json")).unwrap();
    assert_eq!(serde_json::json!(actual), golden);
    let after = f.run(&["build", "main.wi", "--emit-lir"]);
    assert!(after.status.success());
    assert_eq!(before.stdout, after.stdout);
    assert_eq!(before.stderr, after.stderr);
}

#[test]
fn parallel_suggestions_imports_ambiguity_and_revision() {
    let f = Fixture::new(
        "import left; import right; fn subject(){let a=left::value();let b=right::value();} fn main(){}",
    );
    fs::write(
        f.0.join("left.wi"),
        "module left; pub fn value()->i64{return 1;}",
    )
    .unwrap();
    fs::write(
        f.0.join("right.wi"),
        "module right; pub fn value()->i64{return 2;}",
    )
    .unwrap();
    let before = f.query(Some("subject"), &["--all", "--explain"]);
    assert_eq!(before["result"]["candidates"][0]["eligibility"], "ELIGIBLE");
    for all in [false, true] {
        let mut args = vec![
            "suggest", "parallel", "value", "--source", "main.wi", "--format", "json",
        ];
        if all {
            args.push("--all");
        }
        let output = f.run(&args);
        assert_eq!(output.status.code(), Some(1));
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["status"], "ambiguous");
    }
    fs::write(
        f.0.join("right.wi"),
        "module right; pub fn value()->i64{println(2);return 2;}",
    )
    .unwrap();
    let after = f.query(Some("subject"), &["--all", "--explain"]);
    assert_ne!(before["revision"], after["revision"]);
    assert_ne!(after["result"]["candidates"][0]["eligibility"], "ELIGIBLE");
}

#[test]
fn parallel_suggestions_typed_arguments_and_instance_dispatch() {
    for (name, source, eligible, reason) in [
        (
            "float_add",
            "fn id(x:f64)->f64{return x;} fn subject(x:f64){let a=id(x+1.0);let b=id(x+2.0);}",
            true,
            "",
        ),
        (
            "float_neg",
            "fn id(x:f64)->f64{return x;} fn subject(x:f64){let a=id(-x);let b=id(-x);}",
            true,
            "",
        ),
        (
            "float_div_rem_pow",
            "fn id(x:f64)->f64{return x;} fn subject(x:f64){let a=id((x/0.0)%2.0);let b=id(x**2.0);}",
            true,
            "",
        ),
        (
            "integer_divisor",
            "fn id(x:i64)->i64{return x;} fn subject(x:i64){let a=id(x/2);let b=id(x%2);}",
            true,
            "",
        ),
        (
            "integer_literal_neg",
            "fn id(x:i64)->i64{return x;} fn subject(){let a=id(-1);let b=id(-2);}",
            true,
            "",
        ),
        (
            "integer_shift",
            "fn id(x:i64)->i64{return x;} fn subject(x:i64){let a=id(x<<1);let b=id(x>>1);}",
            true,
            "",
        ),
        (
            "integer_add",
            "fn id(x:i64)->i64{return x;} fn subject(x:i64){let a=id(x+1);let b=id(x+2);}",
            false,
            "PANIC_ORDER",
        ),
        (
            "integer_neg",
            "fn id(x:i64)->i64{return x;} fn subject(x:i64){let a=id(-x);let b=id(-x);}",
            false,
            "PANIC_ORDER",
        ),
        (
            "integer_division",
            "fn id(x:i64)->i64{return x;} fn subject(x:i64,y:i64){let a=id(x/y);let b=id(x/y);}",
            false,
            "PANIC_ORDER",
        ),
        (
            "integer_shift_bound",
            "fn id(x:i64)->i64{return x;} fn subject(x:i64,n:i64){let a=id(x<<n);let b=id(x>>n);}",
            false,
            "PANIC_ORDER",
        ),
        (
            "nested_argument_panic",
            "fn id(x:f64,y:i64)->f64{return x;} fn subject(x:f64,y:i64){let a=id(x+1.0,y+1);let b=id(-x,y);}",
            false,
            "PANIC_ORDER",
        ),
        (
            "instance",
            "class R{pub x:i64;pub fn get(self)->i64{return self.x;}} fn subject(r:R){let a=r.get();let b=r.get();}",
            true,
            "",
        ),
        (
            "transitive_instance",
            "class R{pub x:i64;pub fn get(self)->i64{return self.x;}} fn read(r:R)->i64{return r.get();} fn subject(r:R){let a=read(r);let b=read(r);}",
            true,
            "",
        ),
        (
            "self_dispatch",
            "class R{pub x:i64;pub fn get(self)->i64{return self.x;} pub fn read(self)->i64{return self.get();}} fn subject(r:R){let a=r.read();let b=r.read();}",
            true,
            "",
        ),
        (
            "panicking_instance",
            "class R{pub x:i64;pub fn get(self)->i64{return self.x+1;}} fn subject(r:R){let a=r.get();let b=r.get();}",
            true,
            "",
        ),
        (
            "effectful_instance",
            "class R{pub x:i64;pub fn get(self)->i64{println(self.x);return self.x;}} fn read(r:R)->i64{return r.get();} fn subject(r:R){let a=read(r);let b=read(r);}",
            false,
            "IO_ORDER",
        ),
        (
            "recursive_instance",
            "class R{pub fn get(self)->i64{return self.get();}} fn read(r:R)->i64{return r.get();} fn subject(r:R){let a=read(r);let b=read(r);}",
            true,
            "",
        ),
        (
            "virtual_hazard",
            "open class R{pub open fn get(self)->i64{return 1;}} class D extends R{pub override fn get(self)->i64{println(1);return 1;}} fn subject(r:R){let a=r.get();let b=r.get();}",
            false,
            "IO_ORDER",
        ),
    ] {
        let f = Fixture::new(&format!("{source} fn main(){{}}"));
        let report = f.query(Some("subject"), &["--all", "--explain"]);
        let candidates = report["result"]["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 1, "{name}: {report}");
        assert_eq!(
            candidates[0]["eligibility"] == "ELIGIBLE",
            eligible,
            "{name}: {report}"
        );
        assert_eq!(
            candidates[0]["edit_available"], eligible,
            "{name}: {report}"
        );
        if name == "effectful_instance" {
            let io = candidates[0]["obligations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|o| o["reason_code"] == "IO_ORDER")
                .unwrap();
            assert_eq!(io["status"], "FAILED", "{report}");
            assert_eq!(
                io["origin"]["start"].as_u64().unwrap() as usize,
                source.find("println").unwrap(),
                "{report}"
            );
        }

        if !eligible {
            assert!(
                candidates[0]["obligations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|o| o["reason_code"] == reason),
                "{name}: {report}"
            );
        }
    }
}

#[test]
fn parallel_suggestions_scoped_inheritance_and_short_circuit_arguments() {
    for (name, declarations, eligible, reason) in [
        (
            "unrelated_hierarchy",
            "fn id(x:i64)->i64{return x;} class C{pub fn subject(self){let a=id(1);let b=id(2);}} open class Base{} class Derived extends Base{}",
            true,
            "",
        ),
        (
            "unrelated_conformance",
            "fn id(x:i64)->i64{return x;} class C{pub fn subject(self){let a=id(1);let b=id(2);}} interface I{@effects(no_wait) fn other(self);} class D implements I{pub fn other(self){}}",
            true,
            "",
        ),
        (
            "new_derived_method",
            "fn id(x:i64)->i64{return x;} open class Base{pub fn other(self){}} class C extends Base{pub fn subject(self){let a=id(1);let b=id(2);}}",
            true,
            "",
        ),
        (
            "unrelated_method_same_class",
            "fn id(x:i64)->i64{return x;} interface I{@effects(no_wait) fn other(self);} class C implements I{pub fn other(self){} pub fn subject(self){let a=id(1);let b=id(2);}}",
            true,
            "",
        ),
        (
            "inherited_requirement",
            "fn id(x:i64)->i64{return x;} interface I{@effects(no_wait) fn subject(self);} class C implements I{pub fn subject(self){let a=id(1);let b=id(2);}}",
            false,
            "CONTRACT_CHANGE",
        ),
        (
            "descendant_conformance",
            "fn id(x:i64)->i64{return x;} interface I{@effects(no_wait) fn subject(self);} open class Base{pub fn subject(self){let a=id(1);let b=id(2);}} class C extends Base implements I{}",
            false,
            "CONTRACT_CHANGE",
        ),
        (
            "inherited_caller",
            "fn id(x:i64)->i64{return x;} fn subject(){let a=id(1);let b=id(2);} interface I{@effects(no_wait) fn run(self);} open class Base{pub fn run(self){subject();}} class C extends Base implements I{}",
            false,
            "CONTRACT_CHANGE",
        ),
        (
            "short_circuit",
            "fn id(x:bool)->bool{return x;} fn subject(x:bool,y:bool){let a=id(x&&y);let b=id(x||y);}",
            true,
            "",
        ),
        (
            "nested_short_circuit",
            "fn id(x:bool)->bool{return x;} fn subject(x:bool,y:bool,z:bool){let a=id(x&&(y||z));let b=id((x||y)&& !z);}",
            true,
            "",
        ),
        (
            "short_circuit_pure_call",
            "fn id(x:bool)->bool{return x;} fn subject(x:bool,y:bool){let a=id(x&&id(y));let b=id(x||id(y));}",
            true,
            "",
        ),
        (
            "short_circuit_io",
            "fn id(x:bool)->bool{return x;} fn noisy()->bool{println(1);return true;} fn subject(x:bool){let a=id(x&&noisy());let b=id(x||noisy());}",
            false,
            "IO_ORDER",
        ),
        (
            "short_circuit_integer_panic",
            "fn id(x:bool)->bool{return x;} fn subject(x:bool,n:i64){let a=id(x&&n+1>0);let b=id(x||n+2>0);}",
            false,
            "PANIC_ORDER",
        ),
        (
            "short_circuit_unknown_call",
            "fn id(x:bool)->bool{return x;} fn subject(x:bool,f:fn()->bool){let a=id(x&&f());let b=id(x||f());}",
            false,
            "UNSUPPORTED_PATTERN",
        ),
        (
            "short_circuit_dependency",
            "fn id(x:bool)->bool{return x;} fn subject(x:bool,y:bool){let a=id(x&&y);let b=id(x||a);}",
            false,
            "DATA_DEPENDENCY",
        ),
    ] {
        let f = Fixture::new(&format!("{declarations} fn main(){{}}"));
        let selector = match name {
            "inherited_requirement" => "C::subject",
            "descendant_conformance" => "Base::subject",
            _ => "subject",
        };
        let report = f.query(Some(selector), &["--all", "--explain"]);
        assert_eq!(report["result"]["total"], 1, "{name}: {report}");
        let candidate = &report["result"]["candidates"][0];
        assert_eq!(
            candidate["eligibility"] == "ELIGIBLE",
            eligible,
            "{name}: {report}"
        );
        if !eligible {
            assert!(
                candidate["obligations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|o| o["reason_code"] == reason),
                "{name}: {report}"
            );
        }
    }
}

#[test]
fn parallel_suggestions_inheritance_uses_imported_declaration_identities() {
    let f = Fixture::new(
        "import other; fn id(x:i64)->i64{return x;} class C{pub fn subject(self){let a=id(1);let b=id(2);}} fn main(){}",
    );
    fs::write(f.0.join("other.wi"), "module other; pub interface I{@effects(no_wait) fn subject(self);} class C implements I{pub fn subject(self){}} open class Base{} class Child extends Base{}").unwrap();
    let report = f.query(
        Some("C::subject"),
        &["--module", "main", "--all", "--explain"],
    );
    assert_eq!(report["result"]["eligible"], 1, "{report}");
    fs::write(f.0.join("main.wi"), "import other; fn id(x:i64)->i64{return x;} class C implements other::I{pub fn subject(self){let a=id(1);let b=id(2);}} fn main(){}").unwrap();
    let report = f.query(
        Some("C::subject"),
        &["--module", "main", "--all", "--explain"],
    );
    assert_eq!(report["result"]["eligible"], 0, "{report}");
    assert!(
        report["result"]["candidates"][0]["obligations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["reason_code"] == "CONTRACT_CHANGE"),
        "{report}"
    );
}

#[test]
fn parallel_suggestions_conditional_arguments_and_immutable_comparisons() {
    for (name, source, eligible, reason) in [
        (
            "ternary",
            "fn id(x:i64)->i64{return x;} fn subject(c:bool,x:i64,y:i64){let a=id(c ? x : y);let b=id(c ? y : x);}",
            true,
            "",
        ),
        (
            "nested_ternary",
            "fn id(x:i64)->i64{return x;} fn subject(c:bool,d:bool,x:i64,y:i64){let a=id(c ? id(x) : (d ? y : x));let b=id(d ? x : id(y));}",
            true,
            "",
        ),
        (
            "match_bool",
            "fn id(x:i64)->i64{return x;} fn subject(c:bool,x:i64,y:i64){let a=id(match c {true=>x,false=>y});let b=id(match c {true=>y,false=>x});}",
            true,
            "",
        ),
        (
            "match_wildcard",
            "fn id(x:i64)->i64{return x;} fn subject(c:i64,x:i64,y:i64){let a=id(match c {0=>x,_=>y});let b=id(match c {0=>y,_=>x});}",
            true,
            "",
        ),
        (
            "match_binding",
            "fn id(x:i64)->i64{return x;} fn subject(c:i64){let a=id(match c {0=>1,n=>n});let b=id(match c {0=>2,n=>n});}",
            true,
            "",
        ),
        (
            "match_guard",
            "fn id(x:i64)->i64{return x;} fn subject(c:i64,x:i64,y:i64){let a=id(match c {n if n>0=>x,_=>y});let b=id(match c {n if n<0=>x,_=>y});}",
            true,
            "",
        ),
        (
            "nested_match",
            "fn id(x:i64)->i64{return x;} fn subject(c:bool,x:i64,y:i64){let a=id(c ? match c {true=>id(x),false=>y} : y);let b=id(match c {true=>y,false=> c ? x : id(y)});}",
            true,
            "",
        ),
        (
            "string_equality",
            "fn id(x:bool)->bool{return x;} fn subject(x:String,y:String){let a=id(x==y);let b=id(x!=y);}",
            true,
            "",
        ),
        (
            "string_order",
            "fn id(x:bool)->bool{return x;} fn subject(x:String,y:String){let a=id(x<y);let b=id(x>=y);}",
            true,
            "",
        ),
        (
            "immutable_field_comparison",
            "fn id(x:bool)->bool{return x;} class R{pub text:String;} fn subject(r:R,y:String){let a=id(r.text==y);let b=id(r.text!=y);}",
            true,
            "",
        ),
        (
            "conditional_strings",
            "fn id(x:bool)->bool{return x;} fn subject(c:bool,x:String,y:String){let a=id((c ? x : y)==y);let b=id((match c {true=>y,false=>x})!=x);}",
            true,
            "",
        ),
        (
            "condition_io",
            "fn id(x:i64)->i64{return x;} fn noisy()->bool{println(1);return true;} fn subject(x:i64,y:i64){let a=id(noisy() ? x : y);let b=id(noisy() ? y : x);}",
            false,
            "IO_ORDER",
        ),
        (
            "branch_io",
            "fn id(x:i64)->i64{return x;} fn noisy()->i64{println(1);return 1;} fn subject(c:bool){let a=id(c ? noisy() : 0);let b=id(c ? 0 : noisy());}",
            false,
            "IO_ORDER",
        ),
        (
            "branch_panic",
            "fn id(x:i64)->i64{return x;} fn subject(c:bool,x:i64){let a=id(c ? x+1 : 0);let b=id(c ? 0 : x+2);}",
            false,
            "PANIC_ORDER",
        ),
        (
            "conditional_dependency",
            "fn id(x:i64)->i64{return x;} fn subject(c:bool,x:i64,y:i64){let a=id(c ? x : y);let b=id(c ? y : a);}",
            false,
            "DATA_DEPENDENCY",
        ),
        (
            "match_scrutinee_io",
            "fn id(x:i64)->i64{return x;} fn noisy()->bool{println(1);return true;} fn subject(x:i64,y:i64){let a=id(match noisy() {true=>x,false=>y});let b=id(match noisy() {true=>y,false=>x});}",
            false,
            "IO_ORDER",
        ),
        (
            "match_arm_io",
            "fn id(x:i64)->i64{return x;} fn noisy()->i64{println(1);return 1;} fn subject(c:bool){let a=id(match c {true=>noisy(),false=>0});let b=id(match c {true=>0,false=>noisy()});}",
            false,
            "IO_ORDER",
        ),
        (
            "match_guard_io",
            "fn id(x:i64)->i64{return x;} fn noisy()->bool{println(1);return true;} fn subject(c:i64){let a=id(match c {0 if noisy()=>1,_=>2});let b=id(match c {0 if noisy()=>2,_=>1});}",
            false,
            "IO_ORDER",
        ),
        (
            "match_arm_panic",
            "fn id(x:i64)->i64{return x;} fn subject(c:bool,x:i64){let a=id(match c {true=>x+1,false=>0});let b=id(match c {true=>0,false=>x+2});}",
            false,
            "PANIC_ORDER",
        ),
        (
            "conditional_unknown_call",
            "fn id(x:i64)->i64{return x;} fn subject(c:bool,f:fn()->i64){let a=id(c ? f() : 0);let b=id(c ? 0 : f());}",
            false,
            "UNSUPPORTED_PATTERN",
        ),
        (
            "mutable_field_comparison",
            "fn id(x:bool)->bool{return x;} class R{pub text:String;} fn change(r:&mut R){r.text=\"changed\";} fn subject(r:R,y:String){let a=id(r.text==y);let b=id(r.text!=y);}",
            true,
            "",
        ),
        (
            "match_block_exit",
            "fn id(x:i64)->i64{return x;} fn subject(c:bool,x:i64,y:i64){let a=id(match c {true=>{return;},false=>y});let b=id(match c {true=>y,false=>x});}",
            false,
            "CONTROL_FLOW",
        ),
    ] {
        let f = Fixture::new(&format!("{source} fn main(){{}}"));
        let report = f.query(Some("subject"), &["--all", "--explain"]);
        assert_eq!(report["result"]["total"], 1, "{name}: {report}");
        let candidate = &report["result"]["candidates"][0];
        assert_eq!(
            candidate["eligibility"] == "ELIGIBLE",
            eligible,
            "{name}: {report}"
        );
        assert_eq!(candidate["edit_available"], eligible, "{name}: {report}");
        if !eligible {
            assert!(
                candidate["obligations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|o| o["reason_code"] == reason),
                "{name}: {report}"
            );
        }
    }
}

#[test]
fn parallel_suggestions_constants_and_resolved_function_values() {
    for (name, source, eligible, reason) in [
        (
            "constant_int",
            "const N:i64=3; fn id(x:i64)->i64{return x;} fn subject(){let a=id(N);let b=id(N);}",
            true,
            "",
        ),
        (
            "constant_string",
            "const S:String=\"雪\"; fn id(x:String)->String{return x;} fn subject(){let a=id(S);let b=id(S);}",
            true,
            "",
        ),
        (
            "constant_bool",
            "const B:bool=true; fn id(x:bool)->bool{return x;} fn subject(){let a=id(B);let b=id(!B);}",
            true,
            "",
        ),
        (
            "constant_expression",
            "const N:i64=3; fn id(x:i64)->i64{return x;} fn subject(x:i64){let a=id(x & N);let b=id(x | N);}",
            true,
            "",
        ),
        (
            "constant_helper",
            "const N:i64=3; fn id(x:i64)->i64{return x;} fn helper()->i64{return N;} fn subject(){let a=id(helper());let b=id(helper());}",
            true,
            "",
        ),
        (
            "constant_shadow",
            "const N:i64=3; fn id(x:i64)->i64{return x;} fn subject(N:i64){let a=id(N);let b=id(N);}",
            true,
            "",
        ),
        (
            "constant_panic",
            "const N:i64=3; fn id(x:i64)->i64{return x;} fn subject(x:i64){let a=id(x+N);let b=id(x+N);}",
            false,
            "PANIC_ORDER",
        ),
        (
            "constant_dependency",
            "const N:i64=3; fn id(x:i64)->i64{return x;} fn subject(){let a=id(N);let b=id(a);}",
            false,
            "DATA_DEPENDENCY",
        ),
        (
            "local_fn",
            "fn id(x:i64)->i64{return x;} fn subject(){let f=id;let a=f(3);let b=f(5);}",
            true,
            "",
        ),
        (
            "annotated_fn",
            "fn id(x:i64)->i64{return x;} @effects(pure) fn subject(){let f=id;let a=f(3);let b=f(5);}",
            false,
            "CONTRACT_CHANGE",
        ),
        (
            "wrapped_fn",
            "fn id(x:i64)->i64{return x;} @effects(pure) fn helper()->i64{let f=id;return f(3);} fn subject(){let a=helper();let b=helper();}",
            true,
            "",
        ),
        (
            "transitive_fn",
            "fn id(x:i64)->i64{return x;} fn helper(x:i64)->i64{let f=id;return f(x);} fn outer(x:i64)->i64{return helper(x);} fn subject(){let a=outer(3);let b=outer(5);}",
            true,
            "",
        ),
        (
            "alias_fn",
            "fn id(x:i64)->i64{return x;} fn subject(){let f=id;let g=f;let a=g(3);let b=g(5);}",
            true,
            "",
        ),
        (
            "choice_fn",
            "fn id(x:i64)->i64{return x;} fn other(x:i64)->i64{return x & 1;} fn subject(c:bool){let f=c ? id : other;let a=f(3);let b=f(5);}",
            true,
            "",
        ),
        (
            "reassigned_fn",
            "fn id(x:i64)->i64{return x;} fn other(x:i64)->i64{return x & 1;} fn subject(){let mut f=id;f=other;let a=f(3);let b=f(5);}",
            true,
            "",
        ),
        (
            "unrelated_function_value",
            "fn id(x:i64)->i64{return x;} fn noisy(x:i64)->i64{println(x);return x;} fn subject(){let unused=noisy;let f=id;let a=f(3);let b=f(5);}",
            true,
            "",
        ),
        (
            "lambda",
            "fn subject(){let f=|x:i64|->i64{return x;};let a=f(3);let b=f(5);}",
            true,
            "",
        ),
        (
            "immutable_capture",
            "fn subject(mask:i64){let f=|x:i64|->i64{return x & mask;};let a=f(3);let b=f(5);}",
            true,
            "",
        ),
        (
            "effectful_fn",
            "fn noisy(x:i64)->i64{println(x);return x;} fn subject(){let f=noisy;let a=f(3);let b=f(5);}",
            false,
            "IO_ORDER",
        ),
        (
            "panicking_fn",
            "fn bump(x:i64)->i64{return x+1;} fn subject(){let f=bump;let a=f(3);let b=f(5);}",
            true,
            "",
        ),
        (
            "recursive_fn",
            "fn cycle(x:i64)->i64{let f=cycle;return f(x);} fn subject(){let f=cycle;let a=f(3);let b=f(5);}",
            true,
            "",
        ),
        (
            "unknown_fn",
            "fn subject(f:&mut fn(i64)->i64){let a=f(3);let b=f(5);}",
            false,
            "UNSUPPORTED_PATTERN",
        ),
        (
            "effectful_choice",
            "fn id(x:i64)->i64{return x;} fn noisy(x:i64)->i64{println(x);return x;} fn subject(c:bool){let f=c ? id : noisy;let a=f(3);let b=f(5);}",
            false,
            "IO_ORDER",
        ),
        (
            "fn_dependency",
            "fn id(x:i64)->i64{return x;} fn subject(){let f=id;let a=f(3);let b=f(a);}",
            false,
            "DATA_DEPENDENCY",
        ),
    ] {
        let f = Fixture::new(&format!("{source} fn main(){{}}"));
        let report = f.query(Some("subject"), &["--all", "--explain"]);
        assert_eq!(report["result"]["total"], 1, "{name}: {report}");
        let candidate = &report["result"]["candidates"][0];
        assert_eq!(
            candidate["eligibility"] == "ELIGIBLE",
            eligible,
            "{name}: {report}"
        );
        assert_eq!(candidate["edit_available"], eligible, "{name}: {report}");
        if !eligible {
            assert!(
                candidate["obligations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|o| o["reason_code"] == reason),
                "{name}: {report}"
            );
        }
    }
}

#[test]
fn parallel_suggestions_resolved_lambda_body_hazards() {
    for (name, source, eligible, reason) in [
        (
            "expression_lambda",
            "fn subject(){let f=|x:i64| x;let a=f(3);let b=f(5);}",
            true,
            "",
        ),
        (
            "lambda_named_call",
            "fn id(x:i64)->i64{return x;} fn subject(){let f=|x:i64| id(x);let a=f(3);let b=f(5);}",
            true,
            "",
        ),
        (
            "lambda_io",
            "fn subject(){let f=|x:i64|->i64{println(x);return x;};let a=f(3);let b=f(5);}",
            false,
            "IO_ORDER",
        ),
        (
            "lambda_panic",
            "fn subject(){let f=|x:i64| x+1;let a=f(3);let b=f(5);}",
            true,
            "",
        ),
        (
            "lambda_explicit_panic",
            "fn subject(){let f=|x:i64|->i64{panic(\"stop\");};let a=f(3);let b=f(5);}",
            true,
            "",
        ),
        (
            "lambda_captured_panic",
            "fn subject(n:i64){let f=|x:i64| x+n;let a=f(3);let b=f(5);}",
            true,
            "",
        ),
        (
            "lambda_loop",
            "fn subject(){let f=|x:i64|->i64{while x>0{}return x;};let a=f(3);let b=f(5);}",
            true,
            "",
        ),
    ] {
        let f = Fixture::new(&format!("{source} fn main(){{}}"));
        let report = f.query(Some("subject"), &["--all", "--explain"]);
        assert_eq!(report["result"]["total"], 1, "{name}: {report}");
        let c = &report["result"]["candidates"][0];
        assert_eq!(c["eligibility"] == "ELIGIBLE", eligible, "{name}: {report}");
        if !eligible {
            assert!(
                c["obligations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|o| o["reason_code"] == reason),
                "{name}: {report}"
            );
        }
    }
}

#[test]
fn parallel_suggestions_imported_constants_keep_resolved_identity() {
    let f = Fixture::new(
        "import values; fn id(x:String)->String{return x;} fn subject(){let a=id(values::LABEL);let b=id(values::LABEL);} fn main(){}",
    );
    fs::write(
        f.0.join("values.wi"),
        "module values; pub const LABEL:String=\"text\";",
    )
    .unwrap();
    let report = f.query(Some("subject"), &["--all", "--explain"]);
    assert_eq!(report["result"]["eligible"], 1, "{report}");
}

const EXECUTION_EVIDENCE_CASES: &[(&str, &str, bool, &str)] = &[
    (
        "discard_scalar",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn subject(){(spawn id(1)).join();(spawn id(2)).join();} fn main(){}"#,
        true,
        "",
    ),
    (
        "discard_void",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn subject(){(spawn noop()).join();(spawn noop()).join();} fn main(){}"#,
        true,
        "",
    ),
    (
        "bound_discard",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn subject(){let a=(spawn id(1)).join();(spawn id(2)).join();} fn main(){}"#,
        true,
        "",
    ),
    (
        "discard_bound",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn subject(){(spawn id(1)).join();let b=(spawn id(2)).join();} fn main(){}"#,
        true,
        "",
    ),
    (
        "ordinary_discard",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn subject(){id(1);(spawn id(2)).join();} fn main(){}"#,
        true,
        "",
    ),
    (
        "immediate_ordinary",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn subject(){(spawn noop()).join();noop();} fn main(){}"#,
        true,
        "",
    ),
    (
        "void_bound",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn subject(){let a=(spawn noop()).join();(spawn noop()).join();} fn main(){}"#,
        true,
        "",
    ),
    (
        "static_discard",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} class C{pub static fn get()->i64{return 1;}} fn subject(){(spawn C::get()).join();(spawn C::get()).join();} fn main(){}"#,
        true,
        "",
    ),
    (
        "instance_discard",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} class C{pub x:i64;pub fn get(self)->i64{return self.x;}} fn subject(r:C){(spawn r.get()).join();(spawn r.get()).join();} fn main(){}"#,
        true,
        "",
    ),
    (
        "indirect_discard",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn subject(){let f=id;(spawn f(1)).join();(spawn f(2)).join();} fn main(){}"#,
        true,
        "",
    ),
    (
        "argument_join",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn subject(){let a=id((spawn id(1)).join());let b=id((spawn id(2)).join());} fn main(){}"#,
        true,
        "",
    ),
    (
        "compound_join",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn subject(){let a=id((spawn id(1)).join() & 3);let b=id((spawn id(2)).join() & 3);} fn main(){}"#,
        true,
        "",
    ),
    (
        "conditional_join",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn subject(c:bool){let a=id(c ? (spawn id(1)).join() : 2);let b=id(c ? 3 : (spawn id(4)).join());} fn main(){}"#,
        true,
        "",
    ),
    (
        "return_join",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn helper()->i64{return (spawn id(1)).join();} fn subject(){let a=helper();let b=helper();} fn main(){}"#,
        true,
        "",
    ),
    (
        "binding_join_wrapper",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn helper()->i64{let v=(spawn id(1)).join();return v;} fn subject(){let a=helper();let b=helper();} fn main(){}"#,
        true,
        "",
    ),
    (
        "discard_join_wrapper",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn helper(){(spawn noop()).join();} fn subject(){helper();helper();} fn main(){}"#,
        true,
        "",
    ),
    (
        "compound_return_join",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn helper()->i64{return (spawn id(1)).join() & 3;} fn subject(){let a=helper();let b=helper();} fn main(){}"#,
        true,
        "",
    ),
    (
        "nested_join",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn helper()->i64{return (spawn id(1)).join();} fn subject(){(spawn helper()).join();(spawn helper()).join();} fn main(){}"#,
        true,
        "",
    ),
    (
        "join_panic",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn hazard(x:i64)->i64{return x+1;} fn subject(x:i64){(spawn hazard(x)).join();(spawn id(2)).join();} fn main(){}"#,
        true,
        "",
    ),
    (
        "join_io",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn hazard()->i64{println(1);return 1;} fn subject(){(spawn hazard()).join();(spawn id(2)).join();} fn main(){}"#,
        false,
        "IO_ORDER",
    ),
    (
        "join_wait",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn hazard(){sleep(1);} fn subject(){(spawn hazard()).join();(spawn noop()).join();} fn main(){}"#,
        false,
        "WAIT_PROTOCOL",
    ),
    (
        "join_recursion",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn hazard()->i64{return hazard();} fn subject(){(spawn hazard()).join();(spawn id(2)).join();} fn main(){}"#,
        true,
        "",
    ),
    (
        "join_argument_panic",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn subject(x:i64){(spawn id(x+1)).join();(spawn id(2)).join();} fn main(){}"#,
        false,
        "PANIC_ORDER",
    ),
    (
        "compound_argument_panic",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn subject(x:i64){let a=id((spawn id(x)).join()+1);let b=id(2);} fn main(){}"#,
        false,
        "PANIC_ORDER",
    ),
    (
        "join_dependency",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn subject(){let a=(spawn id(1)).join();(spawn id(a)).join();} fn main(){}"#,
        false,
        "DATA_DEPENDENCY",
    ),
    (
        "external_handle",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn subject(t:Task<i64>){t.join();(spawn id(2)).join();} fn main(){}"#,
        false,
        "WAIT_PROTOCOL",
    ),
    (
        "wrapper_panic",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn hazard(x:i64)->i64{return (spawn id(x+1)).join();} fn subject(x:i64){let a=hazard(x);let b=id(2);} fn main(){}"#,
        true,
        "",
    ),
    (
        "wrapper_io",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn child()->i64{println(1);return 1;} fn helper()->i64{return (spawn child()).join();} fn subject(){let a=helper();let b=id(2);} fn main(){}"#,
        false,
        "IO_ORDER",
    ),
    (
        "wrapper_wait",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn child()->i64{sleep(1);return 1;} fn helper()->i64{return (spawn child()).join();} fn subject(){let a=helper();let b=id(2);} fn main(){}"#,
        false,
        "WAIT_PROTOCOL",
    ),
    (
        "conditional_hazard",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn hazard()->i64{println(1);return 1;} fn subject(c:bool){let a=id(c ? (spawn id(1)).join() : hazard());let b=id(2);} fn main(){}"#,
        false,
        "IO_ORDER",
    ),
    (
        "return_branch_child",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn child(x:i64)->i64{if x>0{return x;}return 0;} fn helper(x:i64)->i64{return (spawn child(x)).join();} fn subject(x:i64){let a=helper(x);let b=helper(x);} fn main(){}"#,
        true,
        "",
    ),
    (
        "return_instance_child",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} class C{pub x:i64;pub fn get(self)->i64{return self.x;}} fn helper(r:C)->i64{return (spawn r.get()).join();} fn subject(r:C){let a=helper(r);let b=helper(r);} fn main(){}"#,
        true,
        "",
    ),
    (
        "return_indirect_child",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn helper()->i64{let f=id;return (spawn f(1)).join();} fn subject(){let a=helper();let b=helper();} fn main(){}"#,
        true,
        "",
    ),
    (
        "return_lambda_child",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn helper()->i64{let f=|x:i64| x;return (spawn f(1)).join();} fn subject(){let a=helper();let b=helper();} fn main(){}"#,
        true,
        "",
    ),
    (
        "lambda_return_join",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn subject(){let f=|x:i64| (spawn id(x)).join();let a=f(1);let b=f(2);} fn main(){}"#,
        true,
        "",
    ),
    (
        "return_string_child",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn child()->String{return "ok";} fn helper()->String{return (spawn child()).join();} fn subject(){let a=helper();let b=helper();} fn main(){}"#,
        true,
        "",
    ),
    (
        "return_conditional_join",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn helper(c:bool)->i64{return c ? (spawn id(1)).join() : 2;} fn subject(c:bool){let a=helper(c);let b=helper(c);} fn main(){}"#,
        true,
        "",
    ),
    (
        "return_match_join",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn helper(c:bool)->i64{return match c {true=>(spawn id(1)).join(),false=>2};} fn subject(c:bool){let a=helper(c);let b=helper(c);} fn main(){}"#,
        true,
        "",
    ),
    (
        "wrapper_later_panic",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn helper(x:i64)->i64{(spawn noop()).join();return x+1;} fn subject(x:i64){let a=helper(x);let b=id(2);} fn main(){}"#,
        true,
        "",
    ),
    (
        "wrapper_second_wait",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn helper()->i64{(spawn noop()).join();sleep(1);return 1;} fn subject(){let a=helper();let b=id(2);} fn main(){}"#,
        false,
        "WAIT_PROTOCOL",
    ),
    (
        "wrapper_second_io",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn helper()->i64{(spawn noop()).join();println(1);return 1;} fn subject(){let a=helper();let b=id(2);} fn main(){}"#,
        false,
        "IO_ORDER",
    ),
    (
        "return_bounded_contract",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn child(x:i64)->i64 requires x>0 {return x;} fn helper(x:i64)->i64{return (spawn child(x)).join();} fn subject(x:i64){let a=helper(x);let b=id(2);} fn main(){}"#,
        true,
        "",
    ),
    (
        "nested_hazard",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn child(x:i64)->i64{return x+1;} fn helper(x:i64)->i64{return (spawn child(x)).join();} fn subject(x:i64){(spawn helper(x)).join();(spawn id(2)).join();} fn main(){}"#,
        true,
        "",
    ),
];

#[test]
fn parallel_suggestions_execution_evidence_across_contexts() {
    for &(name, source, positive, reason) in EXECUTION_EVIDENCE_CASES {
        let f = Fixture::new(source);
        let report = f.query(Some("subject"), &["--all", "--explain"]);
        let candidates = report["result"]["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 1, "{name}: {report}");
        let candidate = &candidates[0];
        assert_eq!(
            candidate["eligibility"] == "ELIGIBLE",
            positive,
            "{name}: {candidate}"
        );
        if !positive {
            assert!(
                candidate["obligations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|o| o["reason_code"] == reason && o["status"] != "DISCHARGED"),
                "{name}: {candidate}"
            );
        }
    }
}

// Possible panics and nontermination of pure callees no longer block a pair:
// joins observe panics in source order.
const QUALIFIED_CALLABLE_CASES: &[(&str, &str, usize, &str)] = &[
    (
        "constants",
        r#"import values; fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(){let a=values::N;let b=values::N;} fn main(){}"#,
        0,
        "",
    ),
    (
        "constant_call",
        r#"import values; fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(){let a=values::N;let b=id(2);} fn main(){}"#,
        0,
        "",
    ),
    (
        "call_constant",
        r#"import values; fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(){let a=id(1);let b=values::N;} fn main(){}"#,
        0,
        "",
    ),
    (
        "discard_constants",
        r#"import values; fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(){values::N;values::N;} fn main(){}"#,
        0,
        "",
    ),
    (
        "string_constants",
        r#"import values; fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(){let a=values::TEXT;let b=values::TEXT;} fn main(){}"#,
        0,
        "",
    ),
    (
        "function_members",
        r#"import values; fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(){let a=values::id;let b=values::id;} fn main(){}"#,
        0,
        "",
    ),
    (
        "constant_arguments",
        r#"import values; fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(){let a=id(values::N);let b=id(values::N);} fn main(){}"#,
        1,
        "",
    ),
    (
        "qualified_invocations",
        r#"import values; fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(){let a=values::id(1);let b=values::id(2);} fn main(){}"#,
        1,
        "",
    ),
    (
        "named_arguments",
        r#"fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(){let a=run(id,1);let b=run(id,2);} fn main(){}"#,
        1,
        "",
    ),
    (
        "bound_arguments",
        r#"fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(){let f=id;let a=run(f,1);let b=run(f,2);} fn main(){}"#,
        1,
        "",
    ),
    (
        "joined_arguments",
        r#"fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(){let a=(spawn run(id,1)).join();let b=(spawn run(id,2)).join();} fn main(){}"#,
        1,
        "",
    ),
    (
        "qualified_arguments",
        r#"import values; fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(){let a=run(values::id,1);let b=run(values::id,2);} fn main(){}"#,
        1,
        "",
    ),
    (
        "returned_functions",
        r#"fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn give()->fn(i64)->i64{return id;} fn subject(){let a=give();let b=give();} fn main(){}"#,
        1,
        "",
    ),
    (
        "joined_results",
        r#"fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn give()->fn(i64)->i64{return id;} fn subject(){let a=(spawn give()).join();let b=(spawn give()).join();} fn main(){}"#,
        1,
        "",
    ),
    (
        "wrapped_results",
        r#"fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn give()->fn(i64)->i64{return id;} fn wrapper()->fn(i64)->i64{return give();} fn subject(){let a=wrapper();let b=wrapper();} fn main(){}"#,
        1,
        "",
    ),
    (
        "conditional_values",
        r#"fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn mask(x:i64)->i64{return x & 1;} fn subject(c:bool){let a=run(c ? id : mask,3);let b=run(c ? mask : id,4);} fn main(){}"#,
        1,
        "",
    ),
    (
        "inline_lambda",
        r#"fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(){let a=run(|x:i64| x,1);let b=run(|x:i64| x,2);} fn main(){}"#,
        1,
        "",
    ),
    (
        "immutable_capture",
        r#"fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(mask:i64){let a=run(|x:i64| x & mask,1);let b=run(|x:i64| x & mask,2);} fn main(){}"#,
        1,
        "",
    ),
    (
        "capture_dependency",
        r#"fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(){let a=id(1);let b=run(|x:i64| x & a,2);} fn main(){}"#,
        1,
        "DATA_DEPENDENCY",
    ),
    (
        "lambda_return",
        r#"fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn give()->fn(i64)->i64{return |x:i64| x;} fn subject(){let a=give();let b=give();} fn main(){}"#,
        1,
        "",
    ),
    (
        "callable_dependency",
        r#"fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn give()->fn(i64)->i64{return id;} fn subject(){let a=give();let b=run(a,2);} fn main(){}"#,
        1,
        "DATA_DEPENDENCY",
    ),
    (
        "hazardous_named",
        r#"fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn hazard(x:i64)->i64{return x+1;} fn subject(){let a=run(hazard,1);let b=run(hazard,2);} fn main(){}"#,
        1,
        "",
    ),
    (
        "effectful_named",
        r#"fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn hazard(x:i64)->i64{println(x);return x;} fn subject(){let a=run(hazard,1);let b=run(hazard,2);} fn main(){}"#,
        1,
        "IO_ORDER",
    ),
    (
        "recursive_named",
        r#"fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn hazard(x:i64)->i64{return hazard(x);} fn subject(){let a=run(hazard,1);let b=run(hazard,2);} fn main(){}"#,
        1,
        "",
    ),
    (
        "unknown_callable",
        r#"fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(f:&mut fn(i64)->i64){let a=run(f,1);let b=run(f,2);} fn main(){}"#,
        1,
        "TASK_ESCAPE",
    ),
    (
        "task_local_capture",
        r#"fn id(x:i64)->i64{return x;} fn run(f:&mut fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(){let mut value=0;let mut f=|x:i64|->i64{value=x;return x;};let a=run(&mut f,1);let b=run(&mut f,2);} fn main(){}"#,
        1,
        "DATA_DEPENDENCY",
    ),
    (
        "hazardous_lambda",
        r#"fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(){let a=run(|x:i64| x+1,1);let b=run(|x:i64| x+1,2);} fn main(){}"#,
        1,
        "",
    ),
    (
        "return_effectful_target",
        r#"fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn hazard(x:i64)->i64{println(x);return x;} fn give()->fn(i64)->i64{return hazard;} fn subject(){let a=give();let b=give();} fn main(){}"#,
        1,
        "",
    ),
    (
        "invoke_returned_hazard",
        r#"fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn hazard(x:i64)->i64{return x+1;} fn give()->fn(i64)->i64{return hazard;} fn subject(){let f=give();let marker=0;let a=f(1);let b=f(2);} fn main(){}"#,
        1,
        "",
    ),
    (
        "static_return",
        r#"fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} class C{pub static fn give()->fn(i64)->i64{return id;}} fn subject(){let a=C::give();let b=C::give();} fn main(){}"#,
        1,
        "",
    ),
    (
        "instance_return",
        r#"fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} class C{pub x:i64;pub fn give(self)->fn(i64)->i64{return id;}} fn subject(r:C){let a=r.give();let b=r.give();} fn main(){}"#,
        1,
        "",
    ),
    (
        "immutable_capture_bound",
        r#"fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(mask:i64){let f=|x:i64| x & mask;let a=run(f,1);let b=run(f,2);} fn main(){}"#,
        1,
        "",
    ),
    (
        "capture_callable_dependency",
        r#"fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn give()->fn(i64)->i64{return id;} fn subject(){let a=give();let b=run(|x:i64| a(x),2);} fn main(){}"#,
        1,
        "DATA_DEPENDENCY",
    ),
    (
        "task_local_result",
        r#"fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn give()->fn(i64)->i64{let mut value=0;return |x:i64|->i64{value=x;return x;};} fn subject(){let a=give();let b=give();} fn main(){}"#,
        0,
        "",
    ),
    (
        "constant_discard_call",
        r#"import values; fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(){values::N;id(2);} fn main(){}"#,
        0,
        "",
    ),
];

#[test]
fn parallel_suggestions_qualified_values_and_callable_ownership() {
    for &(name, source, count, reason) in QUALIFIED_CALLABLE_CASES {
        let f = Fixture::new(source);
        fs::write(f.0.join("values.wi"), r#"module values; pub const N:i64=7; pub const TEXT:String="ok"; pub fn id(x:i64)->i64{return x;}"#).unwrap();
        let report = f.query(Some("subject"), &["--all", "--explain"]);
        let candidates = report["result"]["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), count, "{name}: {report}");
        if count == 0 {
            continue;
        }
        let candidate = &candidates[0];
        assert_eq!(
            candidate["eligibility"] == "ELIGIBLE",
            reason.is_empty(),
            "{name}: {candidate}"
        );
        if !reason.is_empty() {
            assert!(
                candidate["obligations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|o| o["reason_code"] == reason && o["status"] != "DISCHARGED"),
                "{name}: {candidate}"
            );
        }
    }
}

const REGION_CASES: &[(&str, &str, bool, &str)] = &[
    (
        "direct_allocations",
        r#"class Cell{pub value:i64;pub fn put(&mut self)->i64{self.value=7;return self.value;}}  fn subject(){let a=(new Cell(1)).put();let b=(new Cell(2)).put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "unrelated_capture",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn subject(){let a=new Cell(1);let b=new Cell(2);let c=new Cell(3);let capture=||a.value;b.put();c.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "background_mutation",
        r#"fn update(a:AtomicI64){a.store(7);} fn observe(a:AtomicI64)->i64{return a.load();} fn subject(a:AtomicI64){let t=spawn update(a);let x=observe(a);let y=observe(a);t.join();} fn main(){}"#,
        false,
        "WAIT_PROTOCOL",
    ),
    (
        "fresh_method",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn subject(){let a=new Cell(1);let b=new Cell(2);a.put();b.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "scalar_copies",
        r#"fn set(x:&mut i64){x=7;} fn subject(){let mut a=1;let mut b=a;set(&mut a);set(&mut b);} fn main(){}"#,
        true,
        "",
    ),
    (
        "rebound_alias",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn subject(){let mut a=new Cell(1);let b=new Cell(2);a=b;a.put();b.put();} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "fresh_writes",
        r#"class Cell { pub value:i64; pub fn put(&mut self){self.value=7;}pub fn forward(&mut self){self.put();}}  fn read(c:Cell)->i64{return c.value;}  fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;} fn subject(){let a=new Cell(1);let b=new Cell(2);a.put();b.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "fresh_read_write",
        r#"class Cell { pub value:i64; pub fn put(&mut self){self.value=7;}pub fn forward(&mut self){self.put();}}  fn read(c:Cell)->i64{return c.value;}  fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;} fn subject(){let a=new Cell(1);let b=new Cell(2);let x=read(a);b.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "transitive",
        r#"class Cell { pub value:i64; pub fn put(&mut self){self.value=7;}pub fn forward(&mut self){self.put();}}  fn read(c:Cell)->i64{return c.value;}  fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;} fn subject(){let a=new Cell(1);let b=new Cell(2);a.forward();b.forward();} fn main(){}"#,
        true,
        "",
    ),
    (
        "alias_write_write",
        r#"class Cell { pub value:i64; pub fn put(&mut self){self.value=7;}pub fn forward(&mut self){self.put();}}  fn read(c:Cell)->i64{return c.value;}  fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;} fn subject(){let a=new Cell(1);let b=a;a.put();b.put();} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "alias_read_write",
        r#"class Cell { pub value:i64; pub fn put(&mut self){self.value=7;}pub fn forward(&mut self){self.put();}}  fn read(c:Cell)->i64{return c.value;}  fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;} fn subject(){let a=new Cell(1);let b=a;let x=read(a);b.put();} fn main(){}"#,
        false,
        "DATA_DEPENDENCY",
    ),
    (
        "shared_mutable_reads",
        r#"class Cell { pub value:i64; pub fn put(&mut self){self.value=7;}pub fn forward(&mut self){self.put();}}  fn read(c:Cell)->i64{return c.value;}  fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;} fn subject(){let a=new Cell(1);let x=read(a);let y=read(a);} fn main(){}"#,
        true,
        "",
    ),
    (
        "fresh_alias_disjoint",
        r#"class Cell { pub value:i64; pub fn put(&mut self){self.value=7;}pub fn forward(&mut self){self.put();}}  fn read(c:Cell)->i64{return c.value;}  fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;} fn subject(){let a=new Cell(1);let alias=a;let b=new Cell(2);alias.put();b.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "scalar_mut_loans",
        r#"class Cell { pub value:i64; pub fn put(&mut self){self.value=7;}pub fn forward(&mut self){self.put();}}  fn read(c:Cell)->i64{return c.value;}  fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;} fn subject(){let mut a=1;let mut b=2;set(&mut a);set(&mut b);} fn main(){}"#,
        true,
        "",
    ),
    (
        "scalar_shared_loans",
        r#"class Cell { pub value:i64; pub fn put(&mut self){self.value=7;}pub fn forward(&mut self){self.put();}}  fn read(c:Cell)->i64{return c.value;}  fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;} fn subject(){let a=1;let x=get(&a);let y=get(&a);} fn main(){}"#,
        true,
        "",
    ),
    (
        "scalar_same_mut",
        r#"class Cell { pub value:i64; pub fn put(&mut self){self.value=7;}pub fn forward(&mut self){self.put();}}  fn read(c:Cell)->i64{return c.value;}  fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;} fn subject(){let mut a=1;set(&mut a);set(&mut a);} fn main(){}"#,
        false,
        "DATA_DEPENDENCY",
    ),
    (
        "scalar_read_write",
        r#"class Cell { pub value:i64; pub fn put(&mut self){self.value=7;}pub fn forward(&mut self){self.put();}}  fn read(c:Cell)->i64{return c.value;}  fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;} fn subject(){let mut a=1;let x=get(&a);set(&mut a);} fn main(){}"#,
        false,
        "DATA_DEPENDENCY",
    ),
    (
        "scalar_value_dependency",
        r#"class Cell { pub value:i64; pub fn put(&mut self){self.value=7;}pub fn forward(&mut self){self.put();}}  fn read(c:Cell)->i64{return c.value;}  fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;} fn subject(){let mut a=1;set(&mut a);let x=id(a);} fn main(){}"#,
        false,
        "DATA_DEPENDENCY",
    ),
    (
        "known_nonretaining_prefix",
        r#"class Cell { pub value:i64; pub fn put(&mut self){self.value=7;}pub fn forward(&mut self){self.put();}}  fn read(c:Cell)->i64{return c.value;}  fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;} fn subject(){let a=new Cell(1);let b=new Cell(2);a.put();let x=1;a.forward();b.forward();} fn main(){}"#,
        true,
        "",
    ),
    (
        "external_parameters",
        r#"class Cell { pub value:i64; pub fn put(&mut self){self.value=7;}pub fn forward(&mut self){self.put();}}  fn read(c:Cell)->i64{return c.value;}  fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;} fn subject(a:&mut Cell,b:&mut Cell){a.put();b.put();} fn main(){}"#,
        false,
        "ALIAS_UNKNOWN",
    ),
    (
        "field_alias",
        r#"class Cell { pub value:i64; pub fn put(&mut self){self.value=7;}pub fn forward(&mut self){self.put();}} fn read(c:Cell)->i64{return c.value;} fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;} class Holder{pub inner:Cell;} fn subject(a:&mut Holder,b:&mut Holder){a.inner.put();b.inner.put();} fn main(){}"#,
        false,
        "ALIAS_UNKNOWN",
    ),
    (
        "returned_alias",
        r#"class Cell { pub value:i64; pub fn put(&mut self){self.value=7;}pub fn forward(&mut self){self.put();}}  fn read(c:Cell)->i64{return c.value;}  fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;} fn same(c:Cell)->Cell{return c;} fn subject(){let a=new Cell(1);let b=same(a);a.put();b.put();} fn main(){}"#,
        false,
        "ALIAS_UNKNOWN",
    ),
    (
        "retained_closure",
        r#"class Cell { pub value:i64; pub fn put(&mut self){self.value=7;}pub fn forward(&mut self){self.put();}}  fn read(c:Cell)->i64{return c.value;}  fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;} fn subject(){let a=new Cell(1);let b=new Cell(2);let capture=||a.value;a.put();b.put();} fn main(){}"#,
        false,
        "ALIAS_UNKNOWN",
    ),
    (
        "panic_child",
        r#"class Cell { pub value:i64; pub fn put(&mut self){self.value=7;}pub fn forward(&mut self){self.put();}pub fn bad(&mut self){self.value=self.value+1;}}  fn read(c:Cell)->i64{return c.value;}  fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}  fn subject(){let a=new Cell(1);let b=new Cell(2);a.bad();b.bad();} fn main(){}"#,
        false,
        "PANIC_ORDER",
    ),
    (
        "io_child",
        r#"class Cell { pub value:i64; pub fn put(&mut self){self.value=7;}pub fn forward(&mut self){self.put();}}  fn read(c:Cell)->i64{return c.value;}  fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;} fn out(c:Cell){println(c.value);} fn subject(){let a=new Cell(1);let b=new Cell(2);out(a);out(b);} fn main(){}"#,
        false,
        "IO_ORDER",
    ),
    (
        "recursive_child",
        r#"class Cell { pub value:i64; pub fn put(&mut self){self.value=7;}pub fn forward(&mut self){self.put();}}  fn read(c:Cell)->i64{return c.value;}  fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;} fn recurse(c:Cell){recurse(c);} fn subject(){let a=new Cell(1);let b=new Cell(2);recurse(a);recurse(b);} fn main(){}"#,
        true,
        "",
    ),
    (
        "recursive_private_writer",
        r#"class Cell{pub value:i64;pub fn again(&mut self){self.value=7;self.again();}} fn subject(){let a=new Cell(1);let b=new Cell(2);a.again();b.again();} fn main(){}"#,
        false,
        "MAY_NOT_TERMINATE",
    ),
    (
        "mutable_array_alias",
        r#"import std::collections::Array; class Cell { pub value:i64; pub fn put(&mut self){self.value=7;}pub fn forward(&mut self){self.put();}}  fn read(c:Cell)->i64{return c.value;}  fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;} fn array(a:Array<i64>){let n=a.len();} fn subject(){let a=[1];let b=a;array(a);array(b);} fn main(){}"#,
        true,
        "",
    ),
    (
        "shared_task_state",
        r#"class Cell { pub value:i64; pub fn put(&mut self){self.value=7;}pub fn forward(&mut self){self.put();}}  fn read(c:Cell)->i64{return c.value;}  fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;} fn observe(a:AtomicI64)->i64{return a.load();} fn subject(a:AtomicI64){let x=observe(a);let y=observe(a);} fn main(){}"#,
        false,
        "WAIT_PROTOCOL",
    ),
    (
        "public_cpu",
        r#"class Cell { pub value:i64; pub fn put(&mut self){self.value=7;}pub fn forward(&mut self){self.put();}}  fn read(c:Cell)->i64{return c.value;}  fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;} pub fn subject(x:i64){let a=id(x);let b=id(x);} fn main(){}"#,
        true,
        "",
    ),
    (
        "immediate_loans",
        r#"class Cell { pub value:i64; pub fn put(&mut self){self.value=7;}pub fn forward(&mut self){self.put();}}  fn read(c:Cell)->i64{return c.value;}  fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;} fn subject(){let a=new Cell(1);let b=new Cell(2);(spawn a.put()).join();(spawn b.put()).join();} fn main(){}"#,
        true,
        "",
    ),
];

#[test]
fn parallel_suggestions_parameter_regions_and_loans() {
    for &(name, source, safe, reason) in REGION_CASES {
        let f = Fixture::new(source);
        let report = f.query(Some("subject"), &["--all", "--explain"]);
        let candidates = report["result"]["candidates"].as_array().unwrap();
        let c = if name == "background_mutation" {
            candidates
                .iter()
                .find(|c| {
                    c["spans"][0]["start"].as_u64()
                        == source.find("let x=observe").map(|n| n as u64)
                })
                .expect(name)
        } else {
            candidates
                .iter()
                .max_by_key(|c| c["spans"][0]["start"].as_u64())
                .expect(name)
        };
        assert_eq!(c["eligibility"] == "ELIGIBLE", safe, "{name}: {report}");
        if matches!(name, "field_alias" | "returned_alias") {
            assert!(
                c["obligations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|o| o["reason_code"] != "DATA_DEPENDENCY"
                        && o["reason_code"] != "LOAN_CONFLICT"),
                "Unknown identities cannot be reported as a proven same-object conflict: {report}"
            );
        }

        if !safe {
            assert!(
                c["obligations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|o| o["reason_code"] == reason),
                "{name}: {report}"
            );
        }
    }
}

const LOAN_BRANCH_CASES: &[(&str, &str, bool, &str)] = &[
    (
        "review_unused",
        r#"class Cell{pub value:i64;} fn nop(x:&mut i64){} fn read(x:&mut i64)->i64{return x;} fn shared(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}  fn subject(){let mut x=1;nop(&mut x);nop(&mut x);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "review_readonly",
        r#"class Cell{pub value:i64;} fn nop(x:&mut i64){} fn read(x:&mut i64)->i64{return x;} fn shared(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}  fn subject(){let mut x=1;let a=read(&mut x);let b=read(&mut x);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "review_exclusive_shared",
        r#"class Cell{pub value:i64;} fn nop(x:&mut i64){} fn read(x:&mut i64)->i64{return x;} fn shared(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}  fn subject(){let mut x=1;nop(&mut x);let b=shared(&x);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "review_shared_exclusive",
        r#"class Cell{pub value:i64;} fn nop(x:&mut i64){} fn read(x:&mut i64)->i64{return x;} fn shared(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}  fn subject(){let mut x=1;let a=shared(&x);nop(&mut x);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "review_exclusive_value",
        r#"class Cell{pub value:i64;} fn nop(x:&mut i64){} fn read(x:&mut i64)->i64{return x;} fn shared(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}  fn subject(){let mut x=1;nop(&mut x);let b=id(x);} fn main(){}"#,
        true,
        "",
    ),
    (
        "review_distinct_unused",
        r#"class Cell{pub value:i64;} fn nop(x:&mut i64){} fn read(x:&mut i64)->i64{return x;} fn shared(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}  fn subject(){let mut x=1;let mut y=2;nop(&mut x);nop(&mut y);} fn main(){}"#,
        true,
        "",
    ),
    (
        "review_distinct_readonly",
        r#"class Cell{pub value:i64;} fn nop(x:&mut i64){} fn read(x:&mut i64)->i64{return x;} fn shared(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}  fn subject(){let mut x=1;let mut y=2;let a=read(&mut x);let b=read(&mut y);} fn main(){}"#,
        true,
        "",
    ),
    (
        "review_shared_shared",
        r#"class Cell{pub value:i64;} fn nop(x:&mut i64){} fn read(x:&mut i64)->i64{return x;} fn shared(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}  fn subject(){let mut x=1;let mut y=2;let a=shared(&x);let b=shared(&x);} fn main(){}"#,
        true,
        "",
    ),
    (
        "review_value_exclusive",
        r#"class Cell{pub value:i64;} fn nop(x:&mut i64){} fn read(x:&mut i64)->i64{return x;} fn shared(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}  fn subject(){let mut x=1;let mut y=2;let a=id(x);nop(&mut x);} fn main(){}"#,
        true,
        "",
    ),
    (
        "review_branch",
        r#"class Cell{pub value:i64;pub fn put(&mut self,flag:bool){if flag{self.value=7;}else{self.value=8;}}} fn nop(x:&mut i64){} fn read(x:&mut i64)->i64{return x;} fn shared(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;} fn subject(){let a=new Cell(1);let b=new Cell(2);a.put(true);b.put(false);} fn main(){}"#,
        true,
        "",
    ),
    (
        "review_branch_same",
        r#"class Cell{pub value:i64;pub fn put(&mut self,flag:bool){if flag{self.value=7;}else{self.value=8;}}pub fn store(&mut self){self.value=7;}} fn nop(x:&mut i64){} fn read(x:&mut i64)->i64{return x;} fn shared(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}   fn subject(){let a=new Cell(1);let b=a;a.put(true);b.put(false);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "review_no_else",
        r#"class Cell{pub value:i64;pub fn put(&mut self,flag:bool){if flag{self.value=7;}}pub fn store(&mut self){self.value=7;}} fn nop(x:&mut i64){} fn read(x:&mut i64)->i64{return x;} fn shared(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}   fn subject(){let a=new Cell(1);let b=new Cell(2);a.put(true);b.put(false);} fn main(){}"#,
        true,
        "",
    ),
    (
        "review_no_else_same",
        r#"class Cell{pub value:i64;pub fn put(&mut self,flag:bool){if flag{self.value=7;}}pub fn store(&mut self){self.value=7;}} fn nop(x:&mut i64){} fn read(x:&mut i64)->i64{return x;} fn shared(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}   fn subject(){let a=new Cell(1);let b=a;a.put(true);b.put(false);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "review_nested",
        r#"class Cell{pub value:i64;pub fn put(&mut self,flag:bool){if flag{if flag{self.value=7;}else{self.value=8;}}else{self.value=9;}}pub fn store(&mut self){self.value=7;}} fn nop(x:&mut i64){} fn read(x:&mut i64)->i64{return x;} fn shared(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}   fn subject(){let a=new Cell(1);let b=new Cell(2);a.put(true);b.put(false);} fn main(){}"#,
        true,
        "",
    ),
    (
        "review_nested_same",
        r#"class Cell{pub value:i64;pub fn put(&mut self,flag:bool){if flag{if flag{self.value=7;}else{self.value=8;}}else{self.value=9;}}pub fn store(&mut self){self.value=7;}} fn nop(x:&mut i64){} fn read(x:&mut i64)->i64{return x;} fn shared(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}   fn subject(){let a=new Cell(1);let b=a;a.put(true);b.put(false);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "review_alias",
        r#"class Cell{pub value:i64;pub fn put(&mut self,flag:bool){let alias=self;if flag{alias.value=7;}else{alias.value=8;}}pub fn store(&mut self){self.value=7;}} fn nop(x:&mut i64){} fn read(x:&mut i64)->i64{return x;} fn shared(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}   fn subject(){let a=new Cell(1);let b=new Cell(2);a.put(true);b.put(false);} fn main(){}"#,
        true,
        "",
    ),
    (
        "review_alias_same",
        r#"class Cell{pub value:i64;pub fn put(&mut self,flag:bool){let alias=self;if flag{alias.value=7;}else{alias.value=8;}}pub fn store(&mut self){self.value=7;}} fn nop(x:&mut i64){} fn read(x:&mut i64)->i64{return x;} fn shared(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}   fn subject(){let a=new Cell(1);let b=a;a.put(true);b.put(false);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "review_arm_alias",
        r#"class Cell{pub value:i64;pub fn put(&mut self,flag:bool){if flag{let alias=self;alias.value=7;}else{let alias=self;alias.value=8;}}pub fn store(&mut self){self.value=7;}} fn nop(x:&mut i64){} fn read(x:&mut i64)->i64{return x;} fn shared(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}   fn subject(){let a=new Cell(1);let b=new Cell(2);a.put(true);b.put(false);} fn main(){}"#,
        true,
        "",
    ),
    (
        "review_arm_alias_same",
        r#"class Cell{pub value:i64;pub fn put(&mut self,flag:bool){if flag{let alias=self;alias.value=7;}else{let alias=self;alias.value=8;}}pub fn store(&mut self){self.value=7;}} fn nop(x:&mut i64){} fn read(x:&mut i64)->i64{return x;} fn shared(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}   fn subject(){let a=new Cell(1);let b=a;a.put(true);b.put(false);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "review_forward",
        r#"class Cell{pub value:i64;pub fn put(&mut self,flag:bool){if flag{self.store();}else{self.store();}}pub fn store(&mut self){self.value=7;}} fn nop(x:&mut i64){} fn read(x:&mut i64)->i64{return x;} fn shared(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}   fn subject(){let a=new Cell(1);let b=new Cell(2);a.put(true);b.put(false);} fn main(){}"#,
        true,
        "",
    ),
    (
        "review_forward_same",
        r#"class Cell{pub value:i64;pub fn put(&mut self,flag:bool){if flag{self.store();}else{self.store();}}pub fn store(&mut self){self.value=7;}} fn nop(x:&mut i64){} fn read(x:&mut i64)->i64{return x;} fn shared(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}   fn subject(){let a=new Cell(1);let b=a;a.put(true);b.put(false);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "review_panic",
        r#"class Cell{pub value:i64;pub fn put(&mut self,flag:bool){if flag{self.value=self.value+1;}else{self.value=8;}}} fn nop(x:&mut i64){} fn read(x:&mut i64)->i64{return x;} fn shared(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}  fn subject(){let a=new Cell(9223372036854775807);let b=new Cell(2);a.put(true);b.put(false);} fn main(){}"#,
        false,
        "PANIC_ORDER",
    ),
    (
        "review_recurse",
        r#"class Cell{pub value:i64;pub fn put(&mut self,flag:bool){if flag{self.put(flag);}else{self.value=8;}}} fn nop(x:&mut i64){} fn read(x:&mut i64)->i64{return x;} fn shared(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}  fn subject(){let a=new Cell(1);let b=new Cell(2);a.put(true);b.put(false);} fn main(){}"#,
        false,
        "MAY_NOT_TERMINATE",
    ),
    (
        "review_io",
        r#"class Cell{pub value:i64;pub fn put(&mut self,flag:bool){if flag{println(self.value);}else{self.value=8;}}} fn nop(x:&mut i64){} fn read(x:&mut i64)->i64{return x;} fn shared(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}  fn subject(){let a=new Cell(1);let b=new Cell(2);a.put(true);b.put(false);} fn main(){}"#,
        false,
        "IO_ORDER",
    ),
    (
        "review_loop",
        r#"class Cell{pub value:i64;pub fn put(&mut self,flag:bool){if flag{while flag{self.value=7;}}}} fn nop(x:&mut i64){} fn read(x:&mut i64)->i64{return x;} fn shared(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}  fn subject(){let a=new Cell(1);let b=new Cell(2);a.put(true);b.put(false);} fn main(){}"#,
        false,
        "MAY_NOT_TERMINATE",
    ),
    (
        "review_condition",
        r#"class Cell{pub value:i64;pub fn put(&mut self,flag:bool){if id(1)+self.value>0{self.value=7;}}} fn nop(x:&mut i64){} fn read(x:&mut i64)->i64{return x;} fn shared(x:&i64)->i64{return x;} fn id(x:i64)->i64{return x;}  fn subject(){let a=new Cell(9223372036854775807);let b=new Cell(2);a.put(true);b.put(false);} fn main(){}"#,
        false,
        "PANIC_ORDER",
    ),
    (
        "review_scalar_branch",
        r#"fn put(x:&mut i64,flag:bool){if flag{x=7;}else{x=8;}} fn subject(){let mut a=1;let mut b=2;put(&mut a,true);put(&mut b,false);} fn main(){}"#,
        true,
        "",
    ),
    (
        "review_scalar_branch_same",
        r#"fn put(x:&mut i64,flag:bool){if flag{x=7;}else{x=8;}} fn subject(){let mut a=1;put(&mut a,true);put(&mut a,false);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "review_branch_unknown",
        r#"class Cell{pub value:i64;pub fn put(&mut self,flag:bool){if flag{self.value=7;}else{self.value=8;}}}  fn subject(a:&mut Cell,b:&mut Cell){a.put(true);b.put(false);} fn main(){}"#,
        false,
        "ALIAS_UNKNOWN",
    ),
    (
        "review_multi_parameter",
        r#"class Cell{pub value:i64;} fn put(a:&mut i64,b:&mut i64,flag:bool){if flag{a=7;}else{b=8;}} fn subject(){let a=new Cell(1);let b=new Cell(2);let c=new Cell(3);let d=new Cell(4);put(&mut a.value,&mut b.value,true);put(&mut c.value,&mut d.value,false);} fn main(){}"#,
        true,
        "",
    ),
    (
        "review_multi_parameter_alias",
        r#"class Cell{pub value:i64;} fn put(a:&mut i64,b:&mut i64,flag:bool){if flag{a=7;}else{b=8;}} fn subject(){let a=new Cell(1);let b=new Cell(2);let c=new Cell(3);put(&mut a.value,&mut b.value,true);put(&mut c.value,&mut a.value,false);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "review_branch_rebound",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn subject(flag:bool){let a=new Cell(1);let mut b=new Cell(2);if flag{b=a;}a.put();b.put();} fn main(){}"#,
        false,
        "ALIAS_UNKNOWN",
    ),
    (
        "review_parameter_slot",
        r#"fn read(x:&i64)->i64{return x;} fn subject(x:i64){let a=read(&x);let b=read(&x);} fn main(){}"#,
        true,
        "",
    ),
    (
        "review_nested_loan_first",
        r#"fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn nop(x:&mut i64){} fn subject(){let mut x=1;id(get(&x));nop(&mut x);} fn main(){}"#,
        true,
        "",
    ),
    (
        "review_nested_loan_second",
        r#"fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn nop(x:&mut i64){} fn subject(){let mut x=1;nop(&mut x);id(get(&x));} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
];

#[test]
fn parallel_suggestions_declared_loans_and_conditional_summaries() {
    for &(name, source, safe, reason) in LOAN_BRANCH_CASES {
        let f = Fixture::new(source);
        let report = f.query(Some("subject"), &["--all", "--explain"]);
        let c = report["result"]["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .max_by_key(|c| c["spans"][0]["start"].as_u64())
            .expect(name);
        assert_eq!(c["eligibility"] == "ELIGIBLE", safe, "{name}: {report}");
        if !safe {
            assert!(
                c["obligations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|o| o["reason_code"] == reason),
                "{name}: {report}"
            );
        }
    }
}

const EVALUATION_PHASE_CASES: &[(&str, &str, bool, &str)] = &[
    (
        "phase_read",
        r#"class Cell{pub value:i64;} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;} fn put(c:&mut Cell){c.value=7;}  fn subject(){let mut x=1;let a=id(get(&x));set(&mut x);} fn main(){}"#,
        true,
        "",
    ),
    (
        "phase_discard",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;}   fn subject(){let mut x=1;id(get(&x));set(&mut x);} fn main(){}"#,
        true,
        "",
    ),
    (
        "phase_write",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;}   fn subject(){let mut x=1;let a=id(write(&mut x));let b=get(&x);} fn main(){}"#,
        true,
        "",
    ),
    (
        "phase_two_writes",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;}   fn subject(){let mut x=1;let a=id(write(&mut x));let b=id(write(&mut x));} fn main(){}"#,
        true,
        "",
    ),
    (
        "phase_value",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;}   fn subject(){let mut x=1;let a=id(x);set(&mut x);} fn main(){}"#,
        true,
        "",
    ),
    (
        "phase_immediate",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;}   fn subject(){let mut x=1;let a=(spawn id(get(&x))).join();(spawn set(&mut x)).join();} fn main(){}"#,
        true,
        "",
    ),
    (
        "phase_deep",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;}   fn subject(){let mut x=1;let a=id(id(id(get(&x))));set(&mut x);} fn main(){}"#,
        true,
        "",
    ),
    (
        "phase_ternary",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;}   fn subject(){let mut x=1;let a=id(true ? get(&x) : 0);set(&mut x);} fn main(){}"#,
        true,
        "",
    ),
    (
        "phase_two_reads",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;}   fn subject(){let mut x=1;let a=id(get(&x));let b=id(get(&x));} fn main(){}"#,
        true,
        "",
    ),
    (
        "phase_reverse_read",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;}   fn subject(){let mut x=1;set(&mut x);let a=id(get(&x));} fn main(){}"#,
        false,
        "DATA_DEPENDENCY",
    ),
    (
        "phase_reverse_write",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;}   fn subject(){let mut x=1;let a=get(&x);let b=id(write(&mut x));} fn main(){}"#,
        false,
        "DATA_DEPENDENCY",
    ),
    (
        "phase_write_write",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;}   fn subject(){let mut x=1;set(&mut x);let a=id(write(&mut x));} fn main(){}"#,
        false,
        "DATA_DEPENDENCY",
    ),
    (
        "phase_reverse_value",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;}   fn subject(){let mut x=1;set(&mut x);let a=id(x);} fn main(){}"#,
        false,
        "DATA_DEPENDENCY",
    ),
    (
        "phase_task_read",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;}   fn subject(){let mut x=1;let a=get(&x);set(&mut x);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "phase_reverse_ternary",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;}   fn subject(){let mut x=1;set(&mut x);let a=id(true ? get(&x) : 0);} fn main(){}"#,
        false,
        "DATA_DEPENDENCY",
    ),
    (
        "phase_field",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;}   fn subject(){let c=new Cell(1);let a=id(c.value);c.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "phase_object_read",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;}   fn subject(){let c=new Cell(1);let a=id(read(c));c.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "phase_reverse_field",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;}   fn subject(){let c=new Cell(1);c.put();let a=id(c.value);} fn main(){}"#,
        false,
        "DATA_DEPENDENCY",
    ),
    (
        "phase_reverse_object",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;}   fn subject(){let c=new Cell(1);c.put();let a=id(read(c));} fn main(){}"#,
        false,
        "DATA_DEPENDENCY",
    ),
    (
        "phase_alias",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;}   fn subject(){let c=new Cell(1);let alias=c;alias.put();let a=id(read(c));} fn main(){}"#,
        false,
        "DATA_DEPENDENCY",
    ),
    (
        "phase_wrapper",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;}  fn forward(x:&i64)->i64{return get(&x);} fn subject(){let mut x=1;let a=id(forward(&x));set(&mut x);} fn main(){}"#,
        true,
        "",
    ),
    (
        "phase_task_wrapper",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;}  fn forward(x:&i64)->i64{return id(get(&x));} fn subject(){let mut x=1;let a=forward(&x);set(&mut x);} fn main(){}"#,
        false,
        "DATA_DEPENDENCY",
    ),
    (
        "phase_conditional",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;}  fn choose(x:&i64,flag:bool)->i64{if flag{return get(&x);}else{return 0;}} fn subject(){let mut x=1;let a=id(choose(&x,true));set(&mut x);} fn main(){}"#,
        true,
        "",
    ),
    (
        "phase_static",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;}  class Ops{pub static fn id(x:i64)->i64{return x;}} fn subject(){let mut x=1;let a=Ops::id(get(&x));set(&mut x);} fn main(){}"#,
        true,
        "",
    ),
    (
        "phase_generic",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;}  fn generic<T>(x:T)->T{return x;} fn subject(){let mut x=1;let a=generic<i64>(get(&x));set(&mut x);} fn main(){}"#,
        true,
        "",
    ),
    (
        "phase_result",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;}   fn subject(){let a=id(1);let b=id(a);} fn main(){}"#,
        false,
        "DATA_DEPENDENCY",
    ),
    (
        "phase_result_address",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;}   fn subject(){let a=id(1);let b=get(&a);} fn main(){}"#,
        false,
        "DATA_DEPENDENCY",
    ),
    (
        "phase_result_capture",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn id(x:i64)->i64{return x;} fn get(x:&i64)->i64{return x;} fn set(x:&mut i64){x=7;} fn write(x:&mut i64)->i64{x=7;return x;} fn read(c:Cell)->i64{return c.value;}  fn run(f:fn()->i64)->i64{return f();} fn subject(){let a=id(1);let b=run(||a);} fn main(){}"#,
        false,
        "DATA_DEPENDENCY",
    ),
];
#[test]
fn parallel_suggestions_argument_access_phases() {
    for &(name, source, safe, reason) in EVALUATION_PHASE_CASES {
        let f = Fixture::new(source);
        let report = f.query(Some("subject"), &["--all", "--explain"]);
        let c = report["result"]["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .max_by_key(|c| c["spans"][0]["start"].as_u64())
            .expect(name);
        assert_eq!(c["eligibility"] == "ELIGIBLE", safe, "{name}: {report}");
        if !safe {
            assert!(
                c["obligations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|o| o["reason_code"] == reason),
                "{name}: {report}"
            );
        }
    }
}

const GENERIC_FIELD_CASES: &[(&str, &str, bool, &str)] = &[
    (
        "field_owner_loan_first",
        r#"class Cell{pub value:i64;} fn put(c:&mut Cell){c.value=7;} fn hold(c:Cell){} fn nop(x:&mut i64){} fn subject(){let a=new Cell(1);hold(a);nop(&mut a.value);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "field_owner_loan_last",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn hold(c:Cell){} fn nop(x:&mut i64){} fn subject(){let a=new Cell(1);nop(&mut a.value);hold(a);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "field_owner_loan_distinct",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn hold(c:Cell){} fn nop(x:&mut i64){} fn subject(){let a=new Cell(1);let b=new Cell(2);hold(a);nop(&mut b.value);} fn main(){}"#,
        true,
        "",
    ),
    (
        "field_unused_distinct",
        r#"class Cell{pub value:i64;} class Pair{pub left:i64;pub right:i64;} fn nop(x:&mut i64){} fn id(x:i64)->i64{return x;} fn subject(){let a=new Cell(1);let b=new Cell(2);nop(&mut a.value);nop(&mut b.value);} fn main(){}"#,
        true,
        "",
    ),
    (
        "field_unused_siblings",
        r#"class Cell{pub value:i64;} class Pair{pub left:i64;pub right:i64;} fn nop(x:&mut i64){} fn id(x:i64)->i64{return x;} fn subject(){let a=new Pair(1,2);nop(&mut a.left);nop(&mut a.right);} fn main(){}"#,
        true,
        "",
    ),
    (
        "field_unused_parent_read",
        r#"class Cell{pub value:i64;} class Pair{pub left:i64;pub right:i64;} fn nop(x:&mut i64){} fn id(x:i64)->i64{return x;} fn subject(){let a=new Cell(1);nop(&mut a.value);id(a.value);} fn main(){}"#,
        true,
        "",
    ),
    (
        "field_generic",
        r#"class Cell<T>{pub value:T;pub fn put(&mut self,value:T){self.value=value;}}  fn subject(){let a=new Cell<i64>(1);let b=new Cell<i64>(2);a.put(7);b.put(7);} fn main(){}"#,
        true,
        "",
    ),
    (
        "field_generic_alias",
        r#"class Cell<T>{pub value:T;pub fn put(&mut self,value:T){self.value=value;}}  fn subject(){let a=new Cell<i64>(1);let b=a;a.put(7);b.put(7);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "field_generic_direct",
        r#"class Cell<T>{pub value:T;pub fn put(&mut self,value:T){self.value=value;}} fn subject(){(new Cell<i64>(1)).put(7);(new Cell<i64>(2)).put(7);} fn main(){}"#,
        true,
        "",
    ),
    (
        "field_generic_forward",
        r#"class Cell<T>{pub value:T;pub fn put(&mut self,value:T){self.value=value;}pub fn forward(&mut self,value:T){self.put(value);}}   fn subject(){let a=new Cell<i64>(1);let b=new Cell<i64>(2);a.forward(7);b.forward(7);} fn main(){}"#,
        true,
        "",
    ),
    (
        "field_generic_conditional",
        r#"class Cell<T>{pub value:T;pub fn put(&mut self,value:T){self.value=value;}pub fn choose(&mut self,f:bool,a:T,b:T){if f{self.put(a);}else{self.value=b;}}} fn subject(){let a=new Cell<i64>(1);let b=new Cell<i64>(2);a.choose(true,7,8);b.choose(false,7,8);} fn main(){}"#,
        true,
        "",
    ),
    (
        "field_generic_string",
        r#"class Cell<T>{pub value:T;pub fn put(&mut self,value:T){self.value=value;}}  fn subject(){let a=new Cell<String>("a");let b=new Cell<String>("b");a.put("ok");b.put("ok");} fn main(){}"#,
        true,
        "",
    ),
    (
        "field_generic_pair",
        r#"class Pair<A,B>{pub a:A;pub b:B;pub fn put(&mut self,a:A,b:B){self.a=a;self.b=b;}} fn subject(){let a=new Pair<i64,bool>(1,false);let b=new Pair<i64,bool>(2,false);a.put(7,true);b.put(7,true);} fn main(){}"#,
        true,
        "",
    ),
    (
        "field_generic_method",
        r#"class Cell<T>{pub value:T;pub fn set(&mut self,x:T){self.value=x;}} fn subject(){let a=new Cell<i64>(1);let b=new Cell<i64>(2);a.set(7);b.set(7);} fn main(){}"#,
        true,
        "",
    ),
    (
        "field_distinct",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} class Pair{pub left:i64;pub right:i64;} fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn nop(x:&mut i64){} fn id(x:i64)->i64{return x;}  fn read(c:Cell)->i64{return c.value;}  fn subject(){let a=new Cell(1);let b=new Cell(2);set(&mut a.value);set(&mut b.value);} fn main(){}"#,
        true,
        "",
    ),
    (
        "field_same",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} class Pair{pub left:i64;pub right:i64;} fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn nop(x:&mut i64){} fn id(x:i64)->i64{return x;}  fn read(c:Cell)->i64{return c.value;}  fn subject(){let a=new Cell(1);set(&mut a.value);set(&mut a.value);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "field_alias",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} class Pair{pub left:i64;pub right:i64;} fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn nop(x:&mut i64){} fn id(x:i64)->i64{return x;}  fn read(c:Cell)->i64{return c.value;}  fn subject(){let a=new Cell(1);let b=a;set(&mut a.value);set(&mut b.value);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "field_siblings",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} class Pair{pub left:i64;pub right:i64;} fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn nop(x:&mut i64){} fn id(x:i64)->i64{return x;}  fn read(c:Cell)->i64{return c.value;}  fn subject(){let a=new Pair(1,2);set(&mut a.left);set(&mut a.right);} fn main(){}"#,
        true,
        "",
    ),
    (
        "field_siblings_alias",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} class Pair{pub left:i64;pub right:i64;} fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn nop(x:&mut i64){} fn id(x:i64)->i64{return x;}  fn read(c:Cell)->i64{return c.value;}  fn subject(){let a=new Pair(1,2);let b=a;set(&mut a.left);set(&mut b.right);} fn main(){}"#,
        true,
        "",
    ),
    (
        "field_siblings_shared",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} class Pair{pub left:i64;pub right:i64;} fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn nop(x:&mut i64){} fn id(x:i64)->i64{return x;}  fn read(c:Cell)->i64{return c.value;}  fn subject(){let a=new Pair(1,2);let x=get(&a.left);set(&mut a.right);} fn main(){}"#,
        true,
        "",
    ),
    (
        "field_shared",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} class Pair{pub left:i64;pub right:i64;} fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn nop(x:&mut i64){} fn id(x:i64)->i64{return x;}  fn read(c:Cell)->i64{return c.value;}  fn subject(){let a=new Cell(1);let x=get(&a.value);let y=get(&a.value);} fn main(){}"#,
        true,
        "",
    ),
    (
        "field_shared_exclusive",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} class Pair{pub left:i64;pub right:i64;} fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn nop(x:&mut i64){} fn id(x:i64)->i64{return x;}  fn read(c:Cell)->i64{return c.value;}  fn subject(){let a=new Cell(1);let x=get(&a.value);nop(&mut a.value);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "field_unused",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} class Pair{pub left:i64;pub right:i64;} fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn nop(x:&mut i64){} fn id(x:i64)->i64{return x;}  fn read(c:Cell)->i64{return c.value;}  fn subject(){let a=new Cell(1);nop(&mut a.value);nop(&mut a.value);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "field_object_first",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} class Pair{pub left:i64;pub right:i64;} fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn nop(x:&mut i64){} fn id(x:i64)->i64{return x;}  fn read(c:Cell)->i64{return c.value;}  fn subject(){let a=new Cell(1);a.put();set(&mut a.value);} fn main(){}"#,
        false,
        "DATA_DEPENDENCY",
    ),
    (
        "field_object_last",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} class Pair{pub left:i64;pub right:i64;} fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn nop(x:&mut i64){} fn id(x:i64)->i64{return x;}  fn read(c:Cell)->i64{return c.value;}  fn subject(){let a=new Cell(1);set(&mut a.value);a.put();} fn main(){}"#,
        false,
        "DATA_DEPENDENCY",
    ),
    (
        "field_object_read",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} class Pair{pub left:i64;pub right:i64;} fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn nop(x:&mut i64){} fn id(x:i64)->i64{return x;}  fn read(c:Cell)->i64{return c.value;}  fn subject(){let a=new Cell(1);let x=read(a);set(&mut a.value);} fn main(){}"#,
        false,
        "DATA_DEPENDENCY",
    ),
    (
        "field_parent_read",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} class Pair{pub left:i64;pub right:i64;} fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn nop(x:&mut i64){} fn id(x:i64)->i64{return x;}  fn read(c:Cell)->i64{return c.value;}  fn subject(){let a=new Cell(1);let x=id(get(&a.value));set(&mut a.value);} fn main(){}"#,
        true,
        "",
    ),
    (
        "field_parent_read_reverse",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} class Pair{pub left:i64;pub right:i64;} fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn nop(x:&mut i64){} fn id(x:i64)->i64{return x;}  fn read(c:Cell)->i64{return c.value;}  fn subject(){let a=new Cell(1);set(&mut a.value);let x=id(get(&a.value));} fn main(){}"#,
        false,
        "DATA_DEPENDENCY",
    ),
    (
        "field_ordinary_field_read",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} class Pair{pub left:i64;pub right:i64;} fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn nop(x:&mut i64){} fn id(x:i64)->i64{return x;}  fn read(c:Cell)->i64{return c.value;}  fn subject(){let a=new Cell(1);set(&mut a.value);let x=id(a.value);} fn main(){}"#,
        false,
        "DATA_DEPENDENCY",
    ),
    (
        "field_parameter_summary",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}pub fn wrap(&mut self){set(&mut self.value);}} class Pair{pub left:i64;pub right:i64;} fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn nop(x:&mut i64){} fn id(x:i64)->i64{return x;}  fn read(c:Cell)->i64{return c.value;}   fn subject(){let a=new Cell(1);let b=new Cell(2);a.wrap();b.wrap();} fn main(){}"#,
        true,
        "",
    ),
    (
        "field_parameter_alias",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}pub fn wrap(&mut self){set(&mut self.value);}} class Pair{pub left:i64;pub right:i64;} fn set(x:&mut i64){x=7;} fn get(x:&i64)->i64{return x;} fn nop(x:&mut i64){} fn id(x:i64)->i64{return x;}  fn read(c:Cell)->i64{return c.value;}   fn subject(){let a=new Cell(1);a.wrap();set(&mut a.value);} fn main(){}"#,
        false,
        "DATA_DEPENDENCY",
    ),
    (
        "field_generic_reference",
        r#"class Cell<T>{pub value:T;pub fn put(&mut self,value:T){self.value=value;}}  fn set(x:&mut i64){x=7;} fn subject(){let a=new Cell<i64>(1);let b=new Cell<i64>(2);set(&mut a.value);set(&mut b.value);} fn main(){}"#,
        true,
        "",
    ),
];
#[test]
fn parallel_suggestions_generic_objects_and_field_references() {
    for &(name, source, safe, reason) in GENERIC_FIELD_CASES {
        let report = Fixture::new(source).query(Some("subject"), &["--all", "--explain"]);
        let c = report["result"]["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .max_by_key(|c| c["spans"][0]["start"].as_u64())
            .expect(name);
        assert_eq!(c["eligibility"] == "ELIGIBLE", safe, "{name}: {report}");
        if !safe {
            assert!(
                c["obligations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|o| o["reason_code"] == reason),
                "{name}: {report}"
            );
        }
    }
}

const STORAGE_SLOT_CASES: &[(&str, &str, bool, &str)] = &[
    (
        "rebind_nested_reference",
        r#"class Cell{pub value:i64;} fn put(c:&mut Cell){c.value=7;} fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn use_slot(x:&mut Cell,n:i64){x.value=8;} fn subject(){let mut a=new Cell(1);let mut b=new Cell(2);use_slot(&mut a,replace(&mut a,b));put(&mut b);} fn main(){}"#,
        false,
        "ALIAS_UNKNOWN",
    ),
    (
        "slot_record_copies",
        r#"class Value{pub n:i64;} fn set(x:&mut Value){x=new Value(7);} fn subject(){let mut a=new Value(1);let mut b=a;set(&mut a);set(&mut b);} fn main(){}"#,
        true,
        "",
    ),
    (
        "slot_record_same",
        r#"class Value{pub n:i64;} fn set(x:&mut Value){x=new Value(7);} fn subject(){let mut a=new Value(1);set(&mut a);set(&mut a);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "rebind_read_capture",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn subject(){let mut a=new Cell(1);let b=new Cell(2);let f=||a.value;a=new Cell(3);a.put();b.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "rebind_reference_alias",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell){x=y;} fn subject(){let mut a=new Cell(1);let b=new Cell(2);replace(&mut a,b);a.put();b.put();} fn main(){}"#,
        false,
        "ALIAS_UNKNOWN",
    ),
    (
        "slot_string_fields",
        r#"class Cell{pub value:String;pub fn put(&mut self){self.value="ok";}} class Pair{pub left:String;pub right:String;} fn set(x:&mut String){x="ok";} fn get(x:&String)->String{return x;} fn nop(x:&mut String){} fn id(x:String)->String{return x;}  fn subject(){let a=new Cell("a");let b=new Cell("b");set(&mut a.value);set(&mut b.value);} fn main(){}"#,
        true,
        "",
    ),
    (
        "slot_string_alias",
        r#"class Cell{pub value:String;pub fn put(&mut self){self.value="ok";}} class Pair{pub left:String;pub right:String;} fn set(x:&mut String){x="ok";} fn get(x:&String)->String{return x;} fn nop(x:&mut String){} fn id(x:String)->String{return x;}  fn subject(){let a=new Cell("a");let b=a;set(&mut a.value);set(&mut b.value);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "slot_string_same",
        r#"class Cell{pub value:String;pub fn put(&mut self){self.value="ok";}} class Pair{pub left:String;pub right:String;} fn set(x:&mut String){x="ok";} fn get(x:&String)->String{return x;} fn nop(x:&mut String){} fn id(x:String)->String{return x;}  fn subject(){let a=new Cell("a");set(&mut a.value);set(&mut a.value);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "slot_string_siblings",
        r#"class Cell{pub value:String;pub fn put(&mut self){self.value="ok";}} class Pair{pub left:String;pub right:String;} fn set(x:&mut String){x="ok";} fn get(x:&String)->String{return x;} fn nop(x:&mut String){} fn id(x:String)->String{return x;}  fn subject(){let a=new Pair("a","b");set(&mut a.left);set(&mut a.right);} fn main(){}"#,
        true,
        "",
    ),
    (
        "slot_string_shared",
        r#"class Cell{pub value:String;pub fn put(&mut self){self.value="ok";}} class Pair{pub left:String;pub right:String;} fn set(x:&mut String){x="ok";} fn get(x:&String)->String{return x;} fn nop(x:&mut String){} fn id(x:String)->String{return x;}  fn subject(){let a=new Cell("a");get(&a.value);get(&a.value);} fn main(){}"#,
        true,
        "",
    ),
    (
        "slot_string_shared_exclusive",
        r#"class Cell{pub value:String;pub fn put(&mut self){self.value="ok";}} class Pair{pub left:String;pub right:String;} fn set(x:&mut String){x="ok";} fn get(x:&String)->String{return x;} fn nop(x:&mut String){} fn id(x:String)->String{return x;}  fn subject(){let a=new Cell("a");get(&a.value);nop(&mut a.value);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "slot_string_unused",
        r#"class Cell{pub value:String;pub fn put(&mut self){self.value="ok";}} class Pair{pub left:String;pub right:String;} fn set(x:&mut String){x="ok";} fn get(x:&String)->String{return x;} fn nop(x:&mut String){} fn id(x:String)->String{return x;}  fn subject(){let a=new Cell("a");nop(&mut a.value);nop(&mut a.value);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "slot_string_local",
        r#"class Cell{pub value:String;pub fn put(&mut self){self.value="ok";}} class Pair{pub left:String;pub right:String;} fn set(x:&mut String){x="ok";} fn get(x:&String)->String{return x;} fn nop(x:&mut String){} fn id(x:String)->String{return x;}  fn subject(){let mut a="a";let mut b="b";set(&mut a);set(&mut b);} fn main(){}"#,
        true,
        "",
    ),
    (
        "slot_string_copies",
        r#"class Cell{pub value:String;pub fn put(&mut self){self.value="ok";}} class Pair{pub left:String;pub right:String;} fn set(x:&mut String){x="ok";} fn get(x:&String)->String{return x;} fn nop(x:&mut String){} fn id(x:String)->String{return x;}  fn subject(){let mut a="a";let mut b=a;set(&mut a);set(&mut b);} fn main(){}"#,
        true,
        "",
    ),
    (
        "slot_string_local_alias",
        r#"class Cell{pub value:String;pub fn put(&mut self){self.value="ok";}} class Pair{pub left:String;pub right:String;} fn set(x:&mut String){x="ok";} fn get(x:&String)->String{return x;} fn nop(x:&mut String){} fn id(x:String)->String{return x;}  fn subject(){let mut a="a";set(&mut a);set(&mut a);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "slot_string_parent",
        r#"class Cell{pub value:String;pub fn put(&mut self){self.value="ok";}} class Pair{pub left:String;pub right:String;} fn set(x:&mut String){x="ok";} fn get(x:&String)->String{return x;} fn nop(x:&mut String){} fn id(x:String)->String{return x;}  fn subject(){let a=new Cell("a");id(get(&a.value));set(&mut a.value);} fn main(){}"#,
        true,
        "",
    ),
    (
        "slot_string_reverse",
        r#"class Cell{pub value:String;pub fn put(&mut self){self.value="ok";}} class Pair{pub left:String;pub right:String;} fn set(x:&mut String){x="ok";} fn get(x:&String)->String{return x;} fn nop(x:&mut String){} fn id(x:String)->String{return x;}  fn subject(){let a=new Cell("a");set(&mut a.value);id(get(&a.value));} fn main(){}"#,
        false,
        "DATA_DEPENDENCY",
    ),
    (
        "slot_string_object_overlap",
        r#"class Cell{pub value:String;pub fn put(&mut self){self.value="ok";}} class Pair{pub left:String;pub right:String;} fn set(x:&mut String){x="ok";} fn get(x:&String)->String{return x;} fn nop(x:&mut String){} fn id(x:String)->String{return x;}  fn subject(){let a=new Cell("a");a.put();set(&mut a.value);} fn main(){}"#,
        false,
        "DATA_DEPENDENCY",
    ),
    (
        "slot_string_wrapper",
        r#"class Cell{pub value:String;pub fn put(&mut self){self.value="ok";}pub fn wrap(&mut self){set(&mut self.value);}} class Pair{pub left:String;pub right:String;} fn set(x:&mut String){x="ok";} fn get(x:&String)->String{return x;} fn nop(x:&mut String){} fn id(x:String)->String{return x;}   fn subject(){let a=new Cell("a");let b=new Cell("b");a.wrap();b.wrap();} fn main(){}"#,
        true,
        "",
    ),
    (
        "slot_string_generic",
        r#"class Cell<T>{pub value:T;} fn set(x:&mut String){x="ok";} fn subject(){let a=new Cell<String>("a");let b=new Cell<String>("b");set(&mut a.value);set(&mut b.value);} fn main(){}"#,
        true,
        "",
    ),
    (
        "slot_string_parameter",
        r#"class Cell{pub value:String;pub fn put(&mut self){self.value="ok";}} class Pair{pub left:String;pub right:String;} fn set(x:&mut String){x="ok";} fn get(x:&String)->String{return x;} fn nop(x:&mut String){} fn id(x:String)->String{return x;}  fn subject(a:String){let b="b";get(&a);get(&b);} fn main(){}"#,
        true,
        "",
    ),
    (
        "rebind_fresh",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn set(x:&mut i64){x=7;} fn id(x:Cell)->Cell{return x;} fn subject(){let mut a=new Cell(1);let b=new Cell(2);a=new Cell(3);a.put();b.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "rebind_alias",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn set(x:&mut i64){x=7;} fn id(x:Cell)->Cell{return x;} fn subject(){let mut a=new Cell(1);let b=new Cell(2);a=b;a.put();b.put();} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "rebind_unaffected",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn set(x:&mut i64){x=7;} fn id(x:Cell)->Cell{return x;} fn subject(){let mut a=new Cell(1);let b=new Cell(2);let c=new Cell(3);a=b;b.put();c.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "rebind_old_alias",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn set(x:&mut i64){x=7;} fn id(x:Cell)->Cell{return x;} fn subject(){let mut a=new Cell(1);let b=a;a=new Cell(3);a.put();b.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "rebind_break_alias",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn set(x:&mut i64){x=7;} fn id(x:Cell)->Cell{return x;} fn subject(){let a=new Cell(1);let mut b=a;b=new Cell(3);a.put();b.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "rebind_alias_chain",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn set(x:&mut i64){x=7;} fn id(x:Cell)->Cell{return x;} fn subject(){let mut a=new Cell(1);let mut b=new Cell(2);let c=new Cell(3);a=c;b=a;a.put();b.put();} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "rebind_self",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn set(x:&mut i64){x=7;} fn id(x:Cell)->Cell{return x;} fn subject(){let mut a=new Cell(1);let b=new Cell(2);a=a;a.put();b.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "rebind_twice",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn set(x:&mut i64){x=7;} fn id(x:Cell)->Cell{return x;} fn subject(){let mut a=new Cell(1);let b=new Cell(2);a=b;a=new Cell(3);a.put();b.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "rebind_field",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn set(x:&mut i64){x=7;} fn id(x:Cell)->Cell{return x;} fn subject(){let mut a=new Cell(1);let b=new Cell(2);a=new Cell(3);set(&mut a.value);set(&mut b.value);} fn main(){}"#,
        true,
        "",
    ),
    (
        "rebind_field_alias",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn set(x:&mut i64){x=7;} fn id(x:Cell)->Cell{return x;} fn subject(){let mut a=new Cell(1);let b=new Cell(2);a=b;set(&mut a.value);set(&mut b.value);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "rebind_unknown",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn set(x:&mut i64){x=7;} fn id(x:Cell)->Cell{return x;} fn subject(){let mut a=new Cell(1);let b=new Cell(2);a=id(b);a.put();b.put();} fn main(){}"#,
        false,
        "ALIAS_UNKNOWN",
    ),
    (
        "rebind_branch_alias",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn set(x:&mut i64){x=7;} fn id(x:Cell)->Cell{return x;} fn subject(flag:bool){let mut a=new Cell(1);let b=new Cell(2);if flag{a=b;}a.put();b.put();} fn main(){}"#,
        false,
        "ALIAS_UNKNOWN",
    ),
    (
        "rebind_branch_unaffected",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn set(x:&mut i64){x=7;} fn id(x:Cell)->Cell{return x;} fn subject(flag:bool){let mut a=new Cell(1);let b=new Cell(2);let c=new Cell(3);if flag{a=b;}b.put();c.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "rebind_generic",
        r#"class Cell<T>{pub value:T;pub fn put(&mut self,value:T){self.value=value;}}  fn subject(){let mut a=new Cell<i64>(1);let b=new Cell<i64>(2);a=new Cell<i64>(3);a.put(7);b.put(7);} fn main(){}"#,
        true,
        "",
    ),
    (
        "rebind_string",
        r#"class Cell{pub value:String;pub fn put(&mut self){self.value="ok";}} class Pair{pub left:String;pub right:String;} fn set(x:&mut String){x="ok";} fn get(x:&String)->String{return x;} fn nop(x:&mut String){} fn id(x:String)->String{return x;}  fn subject(){let mut a=new Cell("a");let b=new Cell("b");a=new Cell("c");set(&mut a.value);set(&mut b.value);} fn main(){}"#,
        true,
        "",
    ),
    (
        "rebind_mutable_capture",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn set(x:&mut i64){x=7;} fn id(x:Cell)->Cell{return x;} fn subject(){let mut a=new Cell(1);let b=new Cell(2);let f=||{a=b;};a=new Cell(3);a.put();b.put();} fn main(){}"#,
        false,
        "ALIAS_UNKNOWN",
    ),
];

#[test]
fn parallel_suggestions_reference_slots_and_reassignment() {
    for &(name, source, safe, reason) in STORAGE_SLOT_CASES {
        let fixture = Fixture::new(source);
        let report = fixture.query(Some("subject"), &["--all", "--explain"]);
        let candidate = report["result"]["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .max_by_key(|c| c["spans"][0]["start"].as_u64())
            .expect(name);
        assert_eq!(
            candidate["eligibility"] == "ELIGIBLE",
            safe,
            "{name}: {report}"
        );
        if !safe {
            assert!(
                candidate["obligations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|o| o["reason_code"] == reason),
                "{name}: {report}"
            );
        }
    }
}

const CONSTRUCTOR_CASES: &[(&str, &str, bool, &str)] = &[
    (
        "ctor_scalar",
        r#"class Cell{pub value:i64;pub init(self,n:i64){self.value=n;}pub fn put(&mut self){self.value=7;}} fn subject(){let a=new Cell(1);let b=new Cell(2);a.put();b.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "ctor_alias",
        r#"class Cell{pub value:i64;pub init(self,n:i64){self.value=n;}pub fn put(&mut self){self.value=7;}}  fn subject(){let a=new Cell(1);let b=a;a.put();b.put();} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "ctor_rebind",
        r#"class Cell{pub value:i64;pub init(self,n:i64){self.value=n;}pub fn put(&mut self){self.value=7;}}  fn subject(){let mut a=new Cell(1);let b=a;a=new Cell(3);a.put();b.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "ctor_field",
        r#"class Cell{pub value:i64;pub init(self,n:i64){self.value=n;}pub fn put(&mut self){self.value=7;}}  fn set(x:&mut i64){x=8;} fn subject(){let a=new Cell(1);let b=new Cell(2);set(&mut a.value);set(&mut b.value);} fn main(){}"#,
        true,
        "",
    ),
    (
        "ctor_field_alias",
        r#"class Cell{pub value:i64;pub init(self,n:i64){self.value=n;}pub fn put(&mut self){self.value=7;}}  fn set(x:&mut i64){x=8;} fn subject(){let a=new Cell(1);set(&mut a.value);set(&mut a.value);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "ctor_direct",
        r#"class Cell{pub value:i64;pub init(self,n:i64){self.value=n;}pub fn put(&mut self){self.value=7;}}  fn subject(){(new Cell(1)).put();(new Cell(2)).put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "ctor_conditional",
        r#"class Cell{pub value:i64;pub init(self,n:i64){if n>0{self.value=n;}else{self.value=0;}}pub fn put(&mut self){self.value=7;}}  fn subject(){let a=new Cell(1);let b=new Cell(2);a.put();b.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "ctor_helper_value",
        r#"class Cell{pub value:i64;pub init(self,n:i64){self.value=identity(n);}pub fn put(&mut self){self.value=7;}}  fn identity(n:i64)->i64{return n;} fn subject(){let a=new Cell(1);let b=new Cell(2);a.put();b.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "ctor_helper_receiver",
        r#"class Cell{pub value:i64;pub init(self,n:i64){self.value=n;self.initialise();}pub fn put(&mut self){self.value=7;}pub fn initialise(&mut self){self.value=2;}}   fn subject(){let a=new Cell(1);let b=new Cell(2);a.put();b.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "ctor_transitive_receiver",
        r#"class Cell{pub value:i64;pub init(self,n:i64){self.value=n;self.initialise();}pub fn put(&mut self){self.value=7;}pub fn initialise(&mut self){self.write();}pub fn write(&mut self){self.value=2;}}    fn subject(){let a=new Cell(1);let b=new Cell(2);a.put();b.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "ctor_direct_helper",
        r#"class Cell{pub value:i64;pub init(self,n:i64){self.value=identity(n);}pub fn put(&mut self){self.value=7;}}  fn identity(n:i64)->i64{return n;} fn subject(){(new Cell(1)).put();(new Cell(2)).put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "ctor_string",
        r#"class Cell{pub value:String;pub init(self,n:String){self.value=n;}pub fn put(&mut self){self.value="ok";}}  fn subject(){let a=new Cell("a");let b=new Cell("b");a.put();b.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "ctor_generic",
        r#"class Cell<T>{pub value:T;pub init(self,n:T){self.value=n;}pub fn put(&mut self,n:T){self.value=n;}} fn subject(){let a=new Cell<i64>(1);let b=new Cell<i64>(2);a.put(7);b.put(7);} fn main(){}"#,
        true,
        "",
    ),
    (
        "ctor_reference_input",
        r#"class Cell{pub value:i64;pub init(self,n:&i64){self.value=n;}pub fn put(&mut self){self.value=7;}}  fn subject(){let n=1;let a=new Cell(&n);let b=new Cell(&n);a.put();b.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "ctor_io_prefix",
        r#"class Cell{pub value:i64;pub init(self,n:i64){self.value=n;println(n);}pub fn put(&mut self){self.value=7;}}  fn subject(){let a=new Cell(1);let b=new Cell(2);a.put();b.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "ctor_io_argument",
        r#"class Cell{pub value:i64;pub init(self,n:i64){self.value=n;println(n);}pub fn put(&mut self){self.value=7;}}  fn subject(){(new Cell(1)).put();(new Cell(2)).put();} fn main(){}"#,
        false,
        "IO_ORDER",
    ),
    (
        "ctor_panic_argument",
        r#"class Cell{pub value:i64;pub init(self,n:i64){self.value=n+1;}pub fn put(&mut self){self.value=7;}}  fn subject(n:i64){(new Cell(1)).put();(new Cell(n)).put();} fn main(){}"#,
        false,
        "PANIC_ORDER",
    ),
    (
        "ctor_panic_prefix",
        r#"class Cell{pub value:i64;pub init(self,n:i64){self.value=n+1;}pub fn put(&mut self){self.value=7;}}  fn subject(){let a=new Cell(1);let b=new Cell(2);a.put();b.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "ctor_escape",
        r#"import std::collections::Array; class Cell{pub value:i64;pub init(self,n:i64,sink:&mut Array<Cell>){self.value=n;sink.push(self);}pub fn put(&mut self){self.value=7;}}  fn subject(){let mut sink:Array<Cell>=[];let a=new Cell(1,&mut sink);let b=new Cell(2,&mut sink);a.put();b.put();} fn main(){}"#,
        false,
        "ALIAS_UNKNOWN",
    ),
    (
        "ctor_escape_transitive",
        r#"import std::collections::Array; class Cell{pub value:i64;pub init(self,n:i64,sink:&mut Array<Cell>){self.value=n;save(self,&mut sink);}pub fn put(&mut self){self.value=7;}} fn save(c:Cell,sink:&mut Array<Cell>){sink.push(c);}  fn subject(){let mut sink:Array<Cell>=[];let a=new Cell(1,&mut sink);let b=new Cell(2,&mut sink);a.put();b.put();} fn main(){}"#,
        false,
        "ALIAS_UNKNOWN",
    ),
    (
        "ctor_unknown",
        r#"class Cell{pub value:i64;pub init(self,n:i64,f:fn(Cell)){self.value=n;f(self);}pub fn put(&mut self){self.value=7;}}  fn ignore(c:Cell){} fn subject(){let a=new Cell(1,ignore);let b=new Cell(2,ignore);a.put();b.put();} fn main(){}"#,
        false,
        "ALIAS_UNKNOWN",
    ),
    (
        "ctor_capture",
        r#"class Cell{pub value:i64;pub init(self,n:i64){self.value=n;let f=||{self.value=8;};}pub fn put(&mut self){self.value=7;}}  fn subject(){let a=new Cell(1);let b=new Cell(2);a.put();b.put();} fn main(){}"#,
        false,
        "ALIAS_UNKNOWN",
    ),
    (
        "ctor_parent_loan",
        r#"class Cell{pub value:i64;pub init(self,n:&mut i64){self.value=n;n=5;}pub fn put(&mut self){self.value=7;}}  fn set(n:&mut i64){n=8;} fn subject(){let mut n=1;(new Cell(&mut n)).put();set(&mut n);} fn main(){}"#,
        true,
        "",
    ),
    (
        "ctor_parent_loan_reverse",
        r#"class Cell{pub value:i64;pub init(self,n:&mut i64){self.value=n;n=5;}pub fn put(&mut self){self.value=7;}}  fn set(n:&mut i64){n=8;} fn subject(){let mut n=1;set(&mut n);(new Cell(&mut n)).put();} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "ctor_io_transitive",
        r#"class Cell{pub value:i64;pub init(self,n:i64){self.value=n;log(n);}pub fn put(&mut self){self.value=7;}} fn log(n:i64){println(n);}  fn subject(){(new Cell(1)).put();(new Cell(2)).put();} fn main(){}"#,
        false,
        "IO_ORDER",
    ),
    (
        "ctor_generic_helper",
        r#"class Cell<T>{pub value:T;pub init(self,n:T){self.value=identity(n);}pub fn put(&mut self,n:T){self.value=n;}} fn identity<T>(n:T)->T{return n;} fn subject(){let a=new Cell<i64>(1);let b=new Cell<i64>(2);a.put(7);b.put(7);} fn main(){}"#,
        true,
        "",
    ),
    (
        "ctor_external_input",
        r#"class State{pub value:i64;pub fn touch(&mut self){self.value=3;}} class Cell{pub value:i64;pub init(self,s:&mut State){self.value=s.value;s.touch();}pub fn put(&mut self,n:i64){self.value=n;}} fn subject(){let mut s=new State(1);let a=new Cell(&mut s);let b=new Cell(&mut s);a.put(7);b.put(8);} fn main(){}"#,
        true,
        "",
    ),
    (
        "ctor_external_parent",
        r#"class State{pub value:i64;pub fn touch(&mut self){self.value=3;}} class Cell{pub value:i64;pub init(self,n:&mut i64){self.value=n;n=3;}pub fn put(&mut self,n:i64){self.value=n;}} fn subject(){let s=new State(1);(new Cell(&mut s.value)).put(7);s.touch();} fn main(){}"#,
        true,
        "",
    ),
    (
        "ctor_external_reverse",
        r#"class State{pub value:i64;pub fn touch(&mut self){self.value=3;}} class Cell{pub value:i64;pub init(self,n:&mut i64){self.value=n;n=3;}pub fn put(&mut self,n:i64){self.value=n;}} fn subject(){let s=new State(1);s.touch();(new Cell(&mut s.value)).put(7);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
];

#[test]
fn parallel_suggestions_checked_constructors() {
    for &(name, source, safe, reason) in CONSTRUCTOR_CASES {
        let fixture = Fixture::new(source);
        let report = fixture.query(Some("subject"), &["--all", "--explain"]);
        let candidate = report["result"]["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .max_by_key(|c| c["spans"][0]["start"].as_u64())
            .expect(name);
        assert_eq!(
            candidate["eligibility"] == "ELIGIBLE",
            safe,
            "{name}: {report}"
        );
        if !safe {
            assert!(
                candidate["obligations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|o| o["reason_code"] == reason),
                "{name}: {report}"
            );
        }
    }
}

const EVALUATION_ORDER_CASES: &[(&str, &str, bool, &str)] = &[
    (
        "unknown_parent_read",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn id(n:i64)->i64{return n;} fn subject(){let mut a=new Cell(1);let mut b=new Cell(2);replace(&mut a,b);b.put();id(a.value);} fn main(){}"#,
        false,
        "ALIAS_UNKNOWN",
    ),
    (
        "captured_unknown_alias",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn subject(){let mut a=new Cell(1);let mut b=new Cell(2);let mut c=new Cell(3);replace(&mut a,b);let alias=a;let f=||alias.value;b.put();c.put();} fn main(){}"#,
        false,
        "ALIAS_UNKNOWN",
    ),
    (
        "captured_replacement",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn subject(){let mut a=new Cell(1);let mut b=new Cell(2);let mut c=new Cell(3);let f=||{a.value=9;a=new Cell(4);};replace(&mut a,b);b.put();c.put();} fn main(){}"#,
        false,
        "ALIAS_UNKNOWN",
    ),
    (
        "late_value",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn use_value(n:i64,x:&mut i64){x=8;} fn use_early(x:&mut i64,n:i64){x=8;} fn id(n:i64)->i64{return n;} fn hold(c:Cell){} fn read(c:Cell)->i64{return c.value;} fn subject(){let mut a=new Cell(1);let mut b=new Cell(2);use_value(replace(&mut a,b),&mut a.value);b.put();} fn main(){}"#,
        false,
        "ALIAS_UNKNOWN",
    ),
    (
        "early_value",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn use_value(n:i64,x:&mut i64){x=8;} fn use_early(x:&mut i64,n:i64){x=8;} fn id(n:i64)->i64{return n;} fn hold(c:Cell){} fn read(c:Cell)->i64{return c.value;} fn subject(){let mut a=new Cell(1);let mut b=new Cell(2);use_early(&mut a.value,replace(&mut a,b));b.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "late_known_alias",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn use_value(n:i64,x:&mut i64){x=8;} fn use_early(x:&mut i64,n:i64){x=8;} fn id(n:i64)->i64{return n;} fn hold(c:Cell){} fn read(c:Cell)->i64{return c.value;} fn subject(){let mut a=new Cell(1);let mut b=new Cell(2);use_value(replace(&mut a,b),&mut b.value);b.put();} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "early_known_alias",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn use_value(n:i64,x:&mut i64){x=8;} fn use_early(x:&mut i64,n:i64){x=8;} fn id(n:i64)->i64{return n;} fn hold(c:Cell){} fn read(c:Cell)->i64{return c.value;} fn subject(){let mut a=new Cell(1);let mut b=new Cell(2);use_early(&mut b.value,replace(&mut a,b));b.put();} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "late_nested",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn use_value(n:i64,x:&mut i64){x=8;} fn use_early(x:&mut i64,n:i64){x=8;} fn id(n:i64)->i64{return n;} fn hold(c:Cell){} fn read(c:Cell)->i64{return c.value;} fn subject(){let mut a=new Cell(1);let mut b=new Cell(2);use_value(id(replace(&mut a,b)),&mut a.value);b.put();} fn main(){}"#,
        false,
        "ALIAS_UNKNOWN",
    ),
    (
        "early_nested",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn use_value(n:i64,x:&mut i64){x=8;} fn use_early(x:&mut i64,n:i64){x=8;} fn id(n:i64)->i64{return n;} fn hold(c:Cell){} fn read(c:Cell)->i64{return c.value;} fn subject(){let mut a=new Cell(1);let mut b=new Cell(2);use_early(&mut a.value,id(replace(&mut a,b)));b.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "late_field",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn use_value(n:i64,x:&mut i64){x=8;} fn use_early(x:&mut i64,n:i64){x=8;} fn id(n:i64)->i64{return n;} fn hold(c:Cell){} fn read(c:Cell)->i64{return c.value;} fn subject(){let mut a=new Cell(1);let mut b=new Cell(2);let x=id(replace(&mut a,b));use_value(x,&mut a.value);b.put();} fn main(){}"#,
        false,
        "ALIAS_UNKNOWN",
    ),
    (
        "late_ternary",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn use_value(n:i64,x:&mut i64){x=8;} fn use_early(x:&mut i64,n:i64){x=8;} fn id(n:i64)->i64{return n;} fn hold(c:Cell){} fn read(c:Cell)->i64{return c.value;} fn subject(){let mut a=new Cell(1);let mut b=new Cell(2);use_value(true?replace(&mut a,b):0,&mut a.value);b.put();} fn main(){}"#,
        false,
        "ALIAS_UNKNOWN",
    ),
    (
        "early_ternary",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn use_value(n:i64,x:&mut i64){x=8;} fn use_early(x:&mut i64,n:i64){x=8;} fn id(n:i64)->i64{return n;} fn hold(c:Cell){} fn read(c:Cell)->i64{return c.value;} fn subject(){let mut a=new Cell(1);let mut b=new Cell(2);use_early(&mut a.value,true?replace(&mut a,b):0);b.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "late_other_root",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn use_value(n:i64,x:&mut i64){x=8;} fn use_early(x:&mut i64,n:i64){x=8;} fn id(n:i64)->i64{return n;} fn hold(c:Cell){} fn read(c:Cell)->i64{return c.value;} fn subject(){let mut a=new Cell(1);let mut b=new Cell(2);use_value(replace(&mut a,b),&mut b.value);a.put();} fn main(){}"#,
        false,
        "ALIAS_UNKNOWN",
    ),
    (
        "early_old_alias",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn use_value(n:i64,x:&mut i64){x=8;} fn use_early(x:&mut i64,n:i64){x=8;} fn id(n:i64)->i64{return n;} fn hold(c:Cell){} fn read(c:Cell)->i64{return c.value;} fn subject(){let mut a=new Cell(1);let mut b=new Cell(2);let mut old=a;use_early(&mut old.value,replace(&mut a,b));b.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "early_unaffected",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn use_value(n:i64,x:&mut i64){x=8;} fn use_early(x:&mut i64,n:i64){x=8;} fn id(n:i64)->i64{return n;} fn hold(c:Cell){} fn read(c:Cell)->i64{return c.value;} fn subject(){let mut a=new Cell(1);let mut b=new Cell(2);let mut c=new Cell(3);use_value(replace(&mut a,b),&mut c.value);b.put();} fn main(){}"#,
        true,
        "",
    ),
    (
        "loan_object_read",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn use_value(n:i64,x:&mut i64){x=8;} fn use_early(x:&mut i64,n:i64){x=8;} fn id(n:i64)->i64{return n;} fn hold(c:Cell){} fn read(c:Cell)->i64{return c.value;} fn subject(){let mut a=new Cell(1);let b=new Cell(2);hold(a);let y=id(a.value);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "loan_object_read_reverse",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn use_value(n:i64,x:&mut i64){x=8;} fn use_early(x:&mut i64,n:i64){x=8;} fn id(n:i64)->i64{return n;} fn hold(c:Cell){} fn read(c:Cell)->i64{return c.value;} fn subject(){let mut a=new Cell(1);let b=new Cell(2);let y=id(a.value);hold(a);} fn main(){}"#,
        true,
        "",
    ),
    (
        "loan_object_read_distinct",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn use_value(n:i64,x:&mut i64){x=8;} fn use_early(x:&mut i64,n:i64){x=8;} fn id(n:i64)->i64{return n;} fn hold(c:Cell){} fn read(c:Cell)->i64{return c.value;} fn subject(){let mut a=new Cell(1);let b=new Cell(2);hold(a);let y=id(b.value);} fn main(){}"#,
        true,
        "",
    ),
    (
        "loan_object_read_alias",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn use_value(n:i64,x:&mut i64){x=8;} fn use_early(x:&mut i64,n:i64){x=8;} fn id(n:i64)->i64{return n;} fn hold(c:Cell){} fn read(c:Cell)->i64{return c.value;} fn subject(){let mut a=new Cell(1);let b=new Cell(2);let alias=a;hold(a);let y=id(alias.value);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "loan_object_read_nested",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn use_value(n:i64,x:&mut i64){x=8;} fn use_early(x:&mut i64,n:i64){x=8;} fn id(n:i64)->i64{return n;} fn hold(c:Cell){} fn read(c:Cell)->i64{return c.value;} fn subject(){let mut a=new Cell(1);let b=new Cell(2);hold(a);let y=id(id(a.value));} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "loan_object_reader",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn use_value(n:i64,x:&mut i64){x=8;} fn use_early(x:&mut i64,n:i64){x=8;} fn id(n:i64)->i64{return n;} fn hold(c:Cell){} fn read(c:Cell)->i64{return c.value;} fn subject(){let mut a=new Cell(1);let b=new Cell(2);let x=read(a);let y=id(a.value);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "loan_string_read",
        r#"class Cell{pub value:String;pub fn put(&mut self){self.value="x";}}  fn hold(c:Cell){} fn id(s:String)->String{return s;} fn subject(){let a=new Cell("a");hold(a);let y=id(a.value);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "loan_generic_read",
        r#"class Cell<T>{pub value:T;} fn put(c:&mut Cell<i64>){c.value=7;} fn hold(c:Cell<i64>){} fn id(n:i64)->i64{return n;} fn subject(){let a=new Cell<i64>(1);hold(a);let y=id(a.value);} fn main(){}"#,
        false,
        "LOAN_CONFLICT",
    ),
    (
        "loan_scalar_noop",
        r#"fn nop(x:&mut i64){} fn id(n:i64)->i64{return n;} fn subject(){let mut a=1;nop(&mut a);let y=id(a);} fn main(){}"#,
        true,
        "",
    ),
    (
        "loan_scalar_field_noop",
        r#"class Cell{pub value:i64;} fn nop(x:&mut i64){} fn id(n:i64)->i64{return n;} fn subject(){let mut a=new Cell(1);nop(&mut a.value);let y=id(a.value);} fn main(){}"#,
        true,
        "",
    ),
    (
        "late_method",
        r#"class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}}  fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;} fn use_value(n:i64,x:&mut i64){x=8;} fn use_early(x:&mut i64,n:i64){x=8;} fn id(n:i64)->i64{return n;} fn hold(c:Cell){} class Ops{pub static fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;}} fn subject(){let mut a=new Cell(1);let mut b=new Cell(2);use_value(Ops::replace(&mut a,b),&mut a.value);b.put();} fn main(){}"#,
        false,
        "ALIAS_UNKNOWN",
    ),
    (
        "early_receiver",
        r#"class Cell{pub value:i64;pub fn use(&mut self,n:i64){self.value=8;}pub fn put(&mut self){self.value=7;}} fn replace(x:&mut Cell,y:Cell)->i64{x=y;return 0;}  fn subject(){let mut a=new Cell(1);let mut b=new Cell(2);a.use(replace(&mut a,b));b.put();} fn main(){}"#,
        true,
        "",
    ),
];

#[test]
fn parallel_suggestions_argument_value_order_and_object_loans() {
    for &(name, source, safe, reason) in EVALUATION_ORDER_CASES {
        let fixture = Fixture::new(source);
        let report = fixture.query(Some("subject"), &["--all", "--explain"]);
        let candidate = report["result"]["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .max_by_key(|c| c["spans"][0]["start"].as_u64())
            .expect(name);
        assert_eq!(
            candidate["eligibility"] == "ELIGIBLE",
            safe,
            "{name}: {report}"
        );
        if !safe {
            assert!(
                candidate["obligations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|o| o["reason_code"] == reason),
                "{name}: {report}"
            );
        }
    }
}

#[test]
fn parallel_suggestions_stdlib_origin_positions() {
    let minimal = include_str!("../example/parallel_stdlib_origins.wi");
    let direct = "import std::collections::Array; fn main(){let text=[\"a\",\"b\"].join(\"|\");println(text);println(\"done\");}";
    let transitive = minimal.replace("let text = assemble(", "let text = forward(")
        + "fn forward(parts:Array<String>)->String{return assemble(parts);}";
    let registered = "import std::strings; fn main(){let parts=strings::lines(\"a\\nb\");println(parts.len());println(\"done\");}";
    for (label, source, virtual_path, bundled) in [
        (
            "direct",
            direct,
            "<std>/collections.wi",
            include_str!("../std/collections.wi"),
        ),
        (
            "wrapper",
            minimal,
            "<std>/collections.wi",
            include_str!("../std/collections.wi"),
        ),
        (
            "transitive",
            transitive.as_str(),
            "<std>/collections.wi",
            include_str!("../std/collections.wi"),
        ),
        (
            "registered",
            registered,
            "<std>/strings.wi",
            include_str!("../std/strings.wi"),
        ),
    ] {
        let f = Fixture::new(source);
        // A relative lookalike must never shadow the compiler's embedded bytes.
        // Angle brackets are not legal filesystem names on Windows.
        if !cfg!(windows) {
            fs::create_dir(f.0.join("<std>")).unwrap();
            fs::write(f.0.join(virtual_path), "wrong source").unwrap();
        }
        let report = f.query(Some("main"), &["--all", "--include-unknown", "--explain"]);
        let candidates = report["result"]["candidates"].as_array().unwrap();
        assert!(!candidates.is_empty(), "{label}: {report}");
        assert!(
            candidates
                .iter()
                .all(|c| c["eligibility"] == "BLOCKED" && c["edit_available"] == false)
        );
        let human = f.run(&[
            "suggest",
            "parallel",
            "main",
            "--source",
            "main.wi",
            "--all",
            "--include-unknown",
            "--explain",
        ]);
        assert!(human.status.success());
        let human = String::from_utf8(human.stdout).unwrap();
        assert!(!human.contains("null:null"), "{human}");
        assert!(!human.contains("position unavailable"), "{human}");
        let ndjson = f.run(&[
            "suggest",
            "parallel",
            "main",
            "--source",
            "main.wi",
            "--all",
            "--include-unknown",
            "--explain",
            "--format",
            "ndjson",
        ]);
        assert!(ndjson.status.success());
        assert_eq!(
            report,
            serde_json::from_slice::<Value>(&ndjson.stdout).unwrap()
        );
        let absolute = f.query(Some("main"), &["--all", "--explain", "--absolute-paths"]);
        assert!(
            std::path::Path::new(
                absolute["result"]["candidates"][0]["spans"][0]["path"]
                    .as_str()
                    .unwrap()
            )
            .is_absolute()
        );
        let mut reasons = std::collections::BTreeSet::new();
        for c in candidates {
            for o in c["obligations"].as_array().unwrap() {
                let at = &o["origin"];
                if at["path"] != virtual_path {
                    continue;
                }
                reasons.insert(o["reason_code"].as_str().unwrap());
                let start = at["start"].as_u64().unwrap() as usize;
                let end = at["end"].as_u64().unwrap() as usize;
                assert!(start < end && end <= bundled.len());
                let prefix = &bundled[..start];
                let line = prefix.bytes().filter(|b| *b == b'\n').count() + 1;
                let column = prefix.rsplit('\n').next().unwrap().chars().count() + 1;
                assert_eq!(at["line"], line, "{label}: {at}");
                assert_eq!(at["column"], column, "{label}: {at}");
                assert!(at.get("unavailable_reason").is_none());
                // --explain must retain every genuine library cause, even when
                // the primary reason is a dependency in the user's source.
                assert!(
                    human.contains(&format!("origin {virtual_path}:{line}:{column}")),
                    "{human}"
                );
                assert!(
                    absolute["result"]["candidates"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .flat_map(|c| c["obligations"].as_array().unwrap())
                        .any(|o| o["origin"] == *at)
                );
            }
        }
        // Checked callees can discharge control flow and modeled native calls. The
        // fallible library operation still supplies a concrete origin.
        assert!(reasons.contains("PANIC_ORDER"), "{label}: {report}");
        assert!(
            candidates
                .iter()
                .flat_map(|c| c["obligations"].as_array().unwrap())
                .any(|o| o["reason_code"] == "DATA_DEPENDENCY" && o["origin"]["path"] == "main.wi"),
            "{label}: {report}"
        );
        assert!(
            human.contains("data dependence: uses the result of line"),
            "{label}: {human}"
        );
        assert_eq!(fs::read_to_string(f.0.join("main.wi")).unwrap(), source);
        assert!(!f.0.join(".willow-edits").exists());
    }
}

const STRUCTURED_EFFECT_CASES: &[(&str, &str, bool, &str)] = &[
    (
        "range_value",
        "fn f(r:Range<i64>)->i64{let mut v=0;for i in r{v=v ^ i;}return v;} fn subject(r:Range<i64>){let a=f(r);let b=f(r);}",
        true,
        "",
    ),
    (
        "range_scalar",
        "fn f(x:i64)->i64{let mut v=x;for i in 0..8{v=v ^ i;}return v;} fn subject(x:i64){let a=f(x);let b=f(x);}",
        true,
        "",
    ),
    (
        "dynamic_range",
        "fn f(n:i64)->i64{let mut v=0;for i in 0..n{v=v ^ i;}return v;} fn subject(n:i64){let a=f(n);let b=f(n);}",
        true,
        "",
    ),
    (
        "nested_range",
        "fn f(x:i64)->i64{let mut v=x;for i in 0..8{for j in 0..4{if i>j{v=v ^ j;}else{v=v ^ i;}}}return v;} fn subject(){let a=f(1);let b=f(2);}",
        true,
        "",
    ),
    (
        "frozen_parameter",
        "fn f(xs:FrozenArray<i64>)->i64{let mut v=0;for x in xs{v=v ^ x;}return v;} fn subject(xs:FrozenArray<i64>){let a=f(xs);let b=f(xs);}",
        true,
        "",
    ),
    (
        "immutable_index_argument",
        "fn f(xs:FrozenArray<i64>)->i64{return xs[0];} fn subject(xs:FrozenArray<i64>){let a=f(xs);let b=f(xs);}",
        true,
        "",
    ),
    (
        "immutable_branch",
        "class R{pub x:i64;} fn f(r:R)->i64{if r.x>0{return r.x;}else{return 0;}} fn subject(r:R){let a=f(r);let b=f(r);}",
        true,
        "",
    ),
    (
        "immutable_string",
        "fn f(s:String)->i64{let mut v=0;for i in 0..s.len(){v=v ^ i;}return v;} fn subject(s:String){let a=f(s);let b=f(s);}",
        true,
        "",
    ),
    (
        "fresh_direct",
        "class Cell{pub value:i64;pub fn f(&mut self){for i in 0..8{self.value=i;}}}  fn subject(){(new Cell(1)).f();(new Cell(2)).f();}",
        true,
        "",
    ),
    (
        "fresh_bound",
        "class Cell{pub value:i64;pub fn f(&mut self){for i in 0..8{self.value=i;}}}  fn subject(){let a=new Cell(1);let b=new Cell(2);a.f();b.f();}",
        true,
        "",
    ),
    (
        "fresh_local_loop",
        "class Cell{pub value:i64;} fn f()->i64{let c=new Cell(0);for i in 0..8{c.value=i;}return c.value;} fn subject(){let a=f();let b=f();}",
        true,
        "",
    ),
    (
        "scalar_loans",
        "fn f(x:&mut i64){for i in 0..8{x=i;}} fn subject(){let mut x=0;let mut y=0;f(&mut x);f(&mut y);}",
        true,
        "",
    ),
    (
        "shared_scalar_slot",
        "fn f(x:&mut i64){for i in 0..8{x=i;}} fn subject(){let mut x=0;f(&mut x);f(&mut x);}",
        false,
        "LOAN_CONFLICT",
    ),
    (
        "shared_object",
        "class Cell{pub value:i64;pub fn f(&mut self){for i in 0..8{self.value=i;}}}  fn subject(){let a=new Cell(1);let b=a;a.f();b.f();}",
        false,
        "LOAN_CONFLICT",
    ),
    (
        "borrowed_objects",
        "class Cell{pub value:i64;pub fn f(&mut self){for i in 0..8{self.value=i;}}}  fn subject(a:&mut Cell,b:&mut Cell){a.f();b.f();}",
        false,
        "ALIAS_UNKNOWN",
    ),
    (
        "loop_io",
        "fn f(){for i in 0..8{println(i);}} fn subject(){f();f();}",
        false,
        "IO_ORDER",
    ),
    (
        "loop_branch_io",
        "fn f(x:bool){for i in 0..8{if x{println(i);}}} fn subject(){f(true);f(false);}",
        false,
        "IO_ORDER",
    ),
    (
        "loop_bound_io",
        "fn bound()->i64{println(1);return 8;} fn f(){for i in 0..bound(){}} fn subject(){f();f();}",
        false,
        "IO_ORDER",
    ),
    (
        "while_condition_io",
        "fn cond()->bool{println(1);return false;} fn f(){while cond(){}} fn subject(){f();f();}",
        false,
        "IO_ORDER",
    ),
    (
        "unbounded_while",
        "fn f(x:bool){while x{}} fn subject(){f(true);f(false);}",
        true,
        "",
    ),
    (
        "loop_panic",
        "fn f(x:i64)->i64{let mut v=x;for i in 0..8{v=v+1;}return v;} fn subject(){let a=f(1);let b=f(2);}",
        true,
        "",
    ),
    (
        "loop_continue",
        "fn f()->i64{let mut v=0;for i in 0..8{if i==2{continue;}v=v ^ i;}return v;} fn subject(){let a=f();let b=f();}",
        true,
        "",
    ),
    (
        "loop_break",
        "fn f()->i64{let mut v=0;for i in 0..8{if i==2{break;}v=v ^ i;}return v;} fn subject(){let a=f();let b=f();}",
        true,
        "",
    ),
    (
        "loop_return",
        "fn f(x:i64)->i64{for i in 0..8{if i==x{return i;}}return x;} fn subject(){let a=f(1);let b=f(2);}",
        true,
        "",
    ),
    (
        "transitive_loop",
        "fn f(x:i64)->i64{let mut v=x;for i in 0..8{v=v ^ i;}return v;} fn g(x:i64)->i64{return f(x);} fn subject(){let a=g(1);let b=g(2);}",
        true,
        "",
    ),
    (
        "match_fresh",
        "class Cell{pub value:i64;pub fn f(&mut self,x:bool){match x{true=>{self.value=7;},false=>{self.value=8;}}}}  fn subject(){let a=new Cell(1);let b=new Cell(2);a.f(true);b.f(false);}",
        true,
        "",
    ),
    (
        "match_shared",
        "class Cell{pub value:i64;pub fn f(&mut self,x:bool){match x{true=>{self.value=7;},false=>{self.value=8;}}}}  fn subject(){let a=new Cell(1);a.f(true);a.f(false);}",
        false,
        "LOAN_CONFLICT",
    ),
    (
        "match_io",
        "fn f(x:bool){match x{true=>{println(7);},false=>{println(8);}}} fn subject(){f(true);f(false);}",
        false,
        "IO_ORDER",
    ),
    (
        "match_loop",
        "class Cell{pub value:i64;pub fn f(&mut self,x:bool){match x{true=>{for i in 0..8{self.value=i;}},false=>{self.value=8;}}}}  fn subject(){let a=new Cell(1);let b=new Cell(2);a.f(true);b.f(false);}",
        true,
        "",
    ),
    (
        "loop_match_rebinding",
        "class Cell{pub value:i64;pub fn f(&mut self,flag:bool){let mut local=new Cell(0);for i in 0..8{local.value=i;match flag{true=>{local=self;},false=>{}}}}}  fn subject(c:&mut Cell){c.f(true);c.f(true);}",
        false,
        "ALIAS_UNKNOWN",
    ),
    (
        "loop_rebinding",
        "class Cell{pub value:i64;pub fn f(&mut self){let mut local=new Cell(0);for i in 0..8{local.value=i;local=self;}}}  fn subject(c:&mut Cell){c.f();c.f();}",
        false,
        "ALIAS_UNKNOWN",
    ),
    (
        "loop_reference_replacement",
        "class Cell{pub value:i64;pub fn f(&mut self){let mut local=new Cell(0);for i in 0..8{local.value=i;replace(&mut local,self);}}} fn replace(x:&mut Cell,y:Cell){x=y;}  fn subject(c:&mut Cell){c.f();c.f();}",
        false,
        "ALIAS_UNKNOWN",
    ),
];

#[test]
fn parallel_suggestions_structured_effects_and_value_aliases() {
    for &(name, source, safe, reason) in STRUCTURED_EFFECT_CASES {
        let f = Fixture::new(&format!("{source} fn main(){{}}"));
        let report = f.query(Some("subject"), &["--all", "--explain"]);
        let candidates = report["result"]["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 1, "{name}: {report}");
        let c = &candidates[0];
        assert_eq!(c["eligibility"] == "ELIGIBLE", safe, "{name}: {report}");
        let reasons: Vec<_> = c["obligations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["reason_code"].as_str().unwrap())
            .collect();
        assert!(!reasons.contains(&"CONTROL_FLOW"), "{name}: {report}");
        if !safe {
            assert!(reasons.contains(&reason), "{name}: {report}");
        }
        if name == "unbounded_while" || name == "immutable_index_argument" {
            assert!(!reasons.contains(&"ALIAS_UNKNOWN"), "{name}: {report}");
        }
        let output = f.run(&[
            "parallel", "subject", "--source", "main.wi", "--format", "json", "--all",
        ]);
        assert!(
            output.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let graph: Value = serde_json::from_slice(&output.stdout).unwrap();
        let pairs = graph["result"]["extended"]["opportunities"]
            .as_array()
            .unwrap();
        assert_eq!(pairs.len(), 1, "{name}: {graph}");
        assert_eq!(
            pairs[0]["rewrite_safety"] == "proven",
            safe,
            "{name}: {graph}"
        );
    }
}

fn human_dogfood(f: &Fixture, suggest: bool, selector: &str, flags: &[&str]) -> String {
    let mut args = if suggest {
        vec!["suggest", "parallel"]
    } else {
        vec!["parallel"]
    };
    args.extend([selector, "--source", "main.wi"]);
    args.extend(flags);
    let output = f.run(&args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn parallel_human_dogfood_hidden_flags() {
    for (name, source, limit, blocked) in [
        (
            "empty",
            "fn subject(){} fn main(){}".to_owned(),
            false,
            false,
        ),
        (
            "eligible",
            "fn id(x:i64)->i64{return x;} fn subject(){let a=id(1);let b=id(2);} fn main(){}"
                .into(),
            false,
            false,
        ),
        (
            "blocked",
            "fn id(x:i64)->i64{return x;} fn subject(){let a=id(1);let b=id(a);} fn main(){}"
                .into(),
            false,
            true,
        ),
        (
            "limited",
            format!(
                "fn id(x:i64)->i64{{return x;}} fn subject(){{{}}} fn main(){{}}",
                (0..53)
                    .map(|i| format!("let a{i}=id({i});"))
                    .collect::<String>()
            ),
            true,
            false,
        ),
    ] {
        let f = Fixture::new(&source);
        for all in [false, true] {
            for unknown in [false, true] {
                for explain in [false, true] {
                    let mut flags = Vec::new();
                    if all {
                        flags.push("--all");
                    }
                    if unknown {
                        flags.push("--include-unknown");
                    }
                    if explain {
                        flags.push("--explain");
                    }
                    let text = human_dogfood(&f, true, "subject", &flags);
                    let hint = text
                        .lines()
                        .find(|line| line.starts_with("More candidates"));
                    let expected = if limit && !all {
                        Some("More candidates available; use --all.")
                    } else if blocked && !explain {
                        Some("More candidates available; use --explain.")
                    } else {
                        None
                    };
                    assert_eq!(hint, expected, "{name}: {flags:?}: {text}");
                    if let Some(hint) = hint {
                        for given in &flags {
                            assert!(!hint.contains(given), "{text}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn parallel_human_dogfood_explain_and_prepare_ids() {
    let source =
        "fn id(x:i64)->i64{return x;} fn subject(){let a=id(1);let b=id(2);} fn main(){subject();}";
    for suggest in [false, true] {
        let f = Fixture::new(source);
        let plain = human_dogfood(&f, suggest, "subject", &["--all"]);
        let explained = human_dogfood(&f, suggest, "subject", &["--all", "--explain"]);
        assert!(!plain.contains("; facts:"), "{plain}");
        assert!(
            explained.contains("; facts: independence discharged:"),
            "{explained}"
        );
        assert!(
            explained.contains("; assumptions: wall_clock"),
            "{explained}"
        );
        assert_ne!(plain, explained);
        for text in [&plain, &explained] {
            let row = text
                .lines()
                .find(|line| line.contains("ELIGIBLE ["))
                .unwrap();
            let id = row
                .split("ELIGIBLE [")
                .nth(1)
                .unwrap()
                .split(']')
                .next()
                .unwrap();
            let revision = row
                .split("--revision ")
                .nth(1)
                .unwrap()
                .split(';')
                .next()
                .unwrap();
            let output = f.run(&[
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
                output.status.success(),
                "{} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let prepared: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(prepared["result"]["state"], "prepared");
            assert_eq!(fs::read_to_string(f.0.join("main.wi")).unwrap(), source);
        }
    }
}

#[test]
fn parallel_human_dogfood_dependency_origins() {
    let prefix = "import std::collections::Array;\nfn id(x:i64)->i64{return x;}\nfn bump(xs:&mut Array<i64>){xs.push(1);}\nfn size(xs:Array<i64>)->i64{return xs.len();}\nfn main(){}\n";
    for (name, setup, producer, consumer, message) in [
        (
            "scalar",
            "",
            "let a=id(1);",
            "let b=id(a);",
            "uses the result of",
        ),
        (
            "arithmetic_print",
            "let a=id(1);",
            "let b=id(2);",
            "println(a+b);",
            "uses the result of",
        ),
        (
            "nested_argument",
            "",
            "let a=id(1);",
            "let b=id(id(a));",
            "uses the result of",
        ),
        (
            "mutable_array",
            "let mut xs=[1,2];",
            "bump(&mut xs);",
            "let n=size(xs);",
            "uses data passed by mutable reference on",
        ),
        (
            "mutable_array_method",
            "let mut xs=[1,2];",
            "bump(&mut xs);",
            "let n=xs.len();",
            "uses data passed by mutable reference on",
        ),
        (
            "array_binding",
            "",
            "let xs=make();",
            "let n=xs.len();",
            "uses the result of",
        ),
    ] {
        let source = format!(
            "{prefix}fn make()->FrozenArray<i64>{{let values=[1,2];return values.freeze();}}\nfn subject(){{\n{setup}\n{producer}\n{consumer}\n}}\n"
        );
        let f = Fixture::new(&source);
        let producer_line = source.lines().position(|line| line == producer).unwrap() + 1;
        let consumer_line = producer_line + 1;
        let report = f.query(Some("subject"), &["--all", "--explain"]);
        let candidate = report["result"]["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["spans"][0]["line"] == producer_line)
            .unwrap();
        let dep = candidate["obligations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["reason_code"] == "DATA_DEPENDENCY")
            .unwrap_or_else(|| panic!("{name}: {candidate}"));
        assert_eq!(dep["origin"]["path"], "main.wi", "{name}: {candidate}");
        assert_eq!(dep["origin"]["line"], producer_line, "{name}: {candidate}");
        assert_eq!(dep["witness"]["line"], consumer_line, "{name}: {candidate}");
        for suggest in [false, true] {
            // Suggestions need --explain to include blocked candidates.
            let text = human_dogfood(&f, suggest, "subject", &["--all", "--explain"]);
            let row = text
                .lines()
                .find(|line| {
                    line.starts_with(&format!("main.wi:{producer_line}:"))
                        && line.contains(&format!(", main.wi:{consumer_line}:"))
                })
                .unwrap_or_else(|| panic!("{name}: {text}"));
            let primary = row.split("; facts:").next().unwrap();
            assert!(
                primary.contains(&format!("data dependence: {message} line {producer_line}")),
                "{name}: {row}"
            );
            assert!(
                !primary.contains("<std>") && !primary.contains("failure order"),
                "{name}: {row}"
            );
            assert!(
                row.contains("; facts:") && row.contains("; assumptions:"),
                "{row}"
            );
        }
    }
}

#[test]
fn parallel_human_dogfood_reference_evaluation_is_not_a_task_write() {
    let prefix = "import std::collections::Array; fn mutate(xs:&mut Array<i64>)->i64{xs.push(1);return 0;} fn size(xs:Array<i64>)->i64{return xs.len();} fn id(x:i64)->i64{return x;} fn main(){}";
    for (name, body) in [
        (
            "different_bindings",
            "let mut xs=[1];let ys=[2];mutate(&mut xs);let n=size(ys);",
        ),
        (
            "nested_completed_mutation",
            "let mut xs=[1];let a=id(mutate(&mut xs));let n=size(xs);",
        ),
        ("readonly", "let xs=[1];let a=size(xs);let b=size(xs);"),
    ] {
        let f = Fixture::new(&format!("{prefix} fn subject(){{{body}}}"));
        let report = f.query(Some("subject"), &["--all", "--explain"]);
        for candidate in report["result"]["candidates"].as_array().unwrap() {
            assert!(
                !candidate["obligations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|o| o["detail"] == "data.mutable-reference"),
                "{name}: {candidate}"
            );
        }
    }
}
