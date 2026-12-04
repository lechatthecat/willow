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
            false,
            "PANIC_ORDER",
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
            "fn f(c:Channel<i64>)->i64{return c.recv();} fn subject(c:Channel<i64>){let a=f(c);let b=f(c);}",
            false,
            "WAIT_PROTOCOL",
        ),
        (
            "callback",
            "fn subject(f:fn(i64)->i64){let a=f(1);let b=id(2);}",
            false,
            "UNSUPPORTED_PATTERN",
        ),
        (
            "recursive",
            "fn f(x:i64)->i64{return f(x);} fn subject(x:i64){let a=f(x);let b=id(x);}",
            false,
            "MAY_NOT_TERMINATE",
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
            "mutable_record",
            "class R{pub value:i64;} fn write(r:R){r.value=4;} fn f(r:R)->i64{return r.value;} fn subject(r:R){let a=f(r);let b=f(r);}",
            false,
            "ALIAS_UNKNOWN",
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
        assert_eq!(c["profitability"], "UNKNOWN");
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
        text.contains("ELIGIBLE")
            && text.contains("DISCHARGED PROVEN")
            && text.contains("Assumptions")
    );
    for identity in ["revision", "compiler", "configuration"] {
        assert!(
            text.contains(&format!(
                "{identity}={}",
                first["result"][identity].as_str().unwrap()
            )),
            "{text}"
        );
    }
    let empty = f.query(Some("empty"), &[]);
    let empty_human = f.run(&["suggest", "parallel", "empty", "--source", "main.wi"]);
    assert!(empty_human.status.success());
    let empty_text = String::from_utf8(empty_human.stdout).unwrap();
    for identity in ["revision", "compiler", "configuration"] {
        assert!(
            empty_text.contains(&format!(
                "{identity}={}",
                empty["result"][identity].as_str().unwrap()
            )),
            "{empty_text}"
        );
    }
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
        assert_eq!(all["result"]["total"], n - 1);
        assert_eq!(all["result"]["eligible"], n - 1);
        let limited = f.query(Some("subject"), &[]);
        assert_eq!(limited["result"]["shown"], (n - 1).min(50));
        assert_eq!(limited["result"]["truncated"], n > 51);
        eprintln!("suggest operations={n} candidates={}", n - 1);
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
            false,
            "PANIC_ORDER",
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
            false,
            "MAY_NOT_TERMINATE",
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
            "fn id(x:bool)->bool{return x;} class R{pub text:String;} fn change(r:R){r.text=\"changed\";} fn subject(r:R,y:String){let a=id(r.text==y);let b=id(r.text!=y);}",
            false,
            "ALIAS_UNKNOWN",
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
            false,
            "PANIC_ORDER",
        ),
        (
            "recursive_fn",
            "fn cycle(x:i64)->i64{let f=cycle;return f(x);} fn subject(){let f=cycle;let a=f(3);let b=f(5);}",
            false,
            "MAY_NOT_TERMINATE",
        ),
        (
            "unknown_fn",
            "fn subject(f:fn(i64)->i64){let a=f(3);let b=f(5);}",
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
        if name == "panicking_fn" {
            let panic = candidate["obligations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|o| o["reason_code"] == "PANIC_ORDER")
                .unwrap();
            assert_eq!(
                panic["origin"]["start"].as_u64().unwrap() as usize,
                source.find("x+1").unwrap() + 1,
                "{report}"
            );
        }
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
            false,
            "PANIC_ORDER",
        ),
        (
            "lambda_loop",
            "fn subject(){let f=|x:i64|->i64{while x>0{}return x;};let a=f(3);let b=f(5);}",
            false,
            "MAY_NOT_TERMINATE",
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
            if name == "lambda_loop" {
                let progress = c["obligations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|o| o["reason_code"] == reason)
                    .unwrap();
                let origin = &progress["origin"];
                assert_eq!(origin["start"], source.find("while").unwrap());
                assert_eq!(origin["end"], source.find("{}return").unwrap() + 2);
            }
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
        false,
        "PANIC_ORDER",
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
        false,
        "MAY_NOT_TERMINATE",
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
        false,
        "PANIC_ORDER",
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
        false,
        "PANIC_ORDER",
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
        false,
        "PANIC_ORDER",
    ),
    (
        "nested_hazard",
        r#"fn id(x:i64)->i64{return x;} fn noop(){} fn child(x:i64)->i64{return x+1;} fn helper(x:i64)->i64{return (spawn child(x)).join();} fn subject(x:i64){(spawn helper(x)).join();(spawn id(2)).join();} fn main(){}"#,
        false,
        "PANIC_ORDER",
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
        "PANIC_ORDER",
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
        "MAY_NOT_TERMINATE",
    ),
    (
        "unknown_callable",
        r#"fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(f:fn(i64)->i64){let a=run(f,1);let b=run(f,2);} fn main(){}"#,
        1,
        "TASK_ESCAPE",
    ),
    (
        "task_local_capture",
        r#"fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(){let mut value=0;let f=|x:i64|->i64{value=x;return x;};let a=run(f,1);let b=run(f,2);} fn main(){}"#,
        1,
        "TASK_ESCAPE",
    ),
    (
        "hazardous_lambda",
        r#"fn id(x:i64)->i64{return x;} fn run(f:fn(i64)->i64,x:i64)->i64{return f(x);} fn subject(){let a=run(|x:i64| x+1,1);let b=run(|x:i64| x+1,2);} fn main(){}"#,
        1,
        "PANIC_ORDER",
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
        "PANIC_ORDER",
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
        1,
        "TASK_ESCAPE",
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
