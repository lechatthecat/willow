use super::support::*;

#[test]
fn array_argument_access_example_runtime() {
    let source = include_str!("../../example/array_argument_access.wi");
    for run in [
        compile_and_run,
        compile_and_run_release,
        compile_and_run_gc_stress,
    ] {
        let (out, ok) = run(source);
        assert!(ok, "{out}");
        assert_eq!(out, "1\n1\n9\n2\n100\n9\n77\n9\n");
    }
}

#[test]
fn array_argument_access_imported_contracts() {
    let worker = "import std::collections::Array; pub fn read(a: Array<i64>) -> i64 { a[0] } pub fn write(a: &mut Array<i64>) { a[0] = 42; } pub fn fresh<T>(a: Array<T>, value: T) -> Array<T> { let rows = Array<Array<T>>::with_len(1, a); rows[0] = [value]; return a; }";
    let (out, ok) = compile_temp_project_and_run(
        &[
            ("worker.wi", worker),
            (
                "main.wi",
                "import worker; fn main() { let mut a = [1]; println(worker::read(a)); worker::write(&mut a); println(a[0]); println(worker::fresh(a, 99)[0]); }",
            ),
        ],
        "main.wi",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "1\n42\n42\n");
    let error = compile_temp_project_error_stderr(
        &[
            (
                "worker.wi",
                "import std::collections::Array; pub fn bad(a: Array<i64>) { let alias = a; alias.push(2); }",
            ),
            (
                "main.wi",
                "import worker; fn main() { let a = [1]; worker::bad(a); }",
            ),
        ],
        "main.wi",
    );
    assert!(error.contains("read-only array argument"), "{error}");
}

#[test]
fn array_argument_access_resolved_forms_and_call_markers() {
    for source in [
        "fn bad<T>(a: Array<T>, value: T) { a.push(value); } fn main() { let a = [1]; bad(a, 2); }",
        "class Worker { pub fn bad(self, a: Array<i64>) { a[0] = 2; } } fn main() { new Worker().bad([1]); }",
        "class Worker { pub static fn bad(a: Array<i64>) { a[0] = 2; } } fn main() { Worker::bad([1]); }",
        "class Worker { pub n: i64; pub init(self, a: Array<i64>) { a[0] = 2; self.n = 0; } } fn main() { let w = new Worker([1]); }",
        "fn main() { let f = |a: Array<i64>| { a[0] = 2; }; f([1]); }",
        "fn bad(a: [i64; 1]) { a[0] = 2; } fn main() { bad([1]); }",
        "fn bad(a: Array<Array<i64>>) { let row = a[0]; row.push(2); } fn main() { bad([[1]]); }",
        "fn bad(a: Array<i64>) { let get = || a; let b = get(); b[0] = 2; } fn main() { bad([1]); }",
    ] {
        let error = compile_error_stderr(&format!("import std::collections::Array; {source}"));
        assert!(
            error.contains("read-only array argument"),
            "{source}: {error}"
        );
    }
    let error = compile_error_stderr(
        "import std::collections::Array; fn write(a: &mut Array<i64>) { a.push(2); } fn main() { let mut a = [1]; write(a); }",
    );
    assert!(error.contains("E1702"), "{error}");
}

#[test]
fn array_argument_access_fresh_constructor_runtime_and_inner_rejection() {
    let source = r#"
import std::collections::Array;
import std::collections::Array as Rows;
class Holder { pub a: Array<i64>; }
fn explicit<T>(a: Array<T>, value: T) -> T {
    let rows = Array<Array<T>>::with_len(1, a);
    rows[0] = [value];
    return rows[0][0];
}
fn inferred<T>(a: Array<T>, value: T) -> T {
    let rows = Rows::with_len(1, a);
    rows[0] = [value];
    return rows[0][0];
}
fn literal<T>(a: Array<T>, value: T) -> T {
    let rows = [a];
    rows[0] = [value];
    return rows[0][0];
}
fn holder(a: Array<i64>) -> i64 {
    let h = new Holder(a);
    let rows = Array<Holder>::with_len(1, h);
    rows[0] = new Holder([9]);
    return a[0];
}
fn main() {
    let a = [1];
    println(explicit(a, 9)); println(inferred(a, 8)); println(literal(a, 7));
    println(holder(a)); println(a[0]);
    let words = ["original"];
    println(explicit(words, "explicit"));
    println(inferred(words, "inferred"));
    println(literal(words, "literal"));
    println(words[0]);
}
"#;
    for run in [
        compile_and_run,
        compile_and_run_release,
        compile_and_run_gc_stress,
    ] {
        let (out, ok) = run(source);
        assert!(ok, "{out}");
        assert_eq!(
            out,
            "9\n8\n7\n1\n1\nexplicit\ninferred\nliteral\noriginal\n"
        );
    }
    for constructor in [
        "Array<Array<T>>::with_len(1, a)",
        "Array::with_len(1, a)",
        "[a]",
    ] {
        let source = format!(
            "import std::collections::Array; fn bad<T>(a: Array<T>, value: T) {{ let rows = {constructor}; rows[0][0] = value; }} fn main() {{ let a = [1]; bad(a, 9); }}"
        );
        let error = compile_error_stderr(&source);
        assert!(
            error.contains("read-only array argument"),
            "{source}: {error}"
        );
    }
}

#[test]
fn array_argument_access_read_only_byte_copy_runtime() {
    for run in [
        compile_and_run,
        compile_and_run_release,
        compile_and_run_gc_stress,
    ] {
        let (out, ok) = run(include_str!("../../example/read_only_array_copy.wi"));
        assert!(ok, "{out}");
        assert_eq!(out, "9\n1\n0\ntrue\n128\n");
    }
}

#[test]
fn array_argument_access_imported_read_only_receiver_call() {
    let (out, ok) = compile_temp_project_and_run(
        &[
            (
                "worker.wi",
                "import std::collections::Array; class Copier {pub fn extend(self,values:Array<i64>) {}} pub fn copy(values:Array<i64>){new Copier().extend(values);}",
            ),
            (
                "main.wi",
                "import worker;fn main(){worker::copy([1]);println(7);}",
            ),
        ],
        "main.wi",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "7\n");
}

#[test]
fn array_argument_access_cli_structured_reasons() {
    let source = "import std::collections::Array; class Copier { pub fn extend(self, values: Array<i64>) {} } fn bad(values: Array<i64>) { values[0] = 9; let buffer = new Copier(); buffer.extend(values); } fn main() {}";
    let path = temp_path(format!("array_access_reasons_{}.wi", unique_test_id()));
    fs::write(&path, source).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_willow"))
        .args(["check", &path, "--format", "ndjson"])
        .test_output()
        .unwrap();
    fs::remove_file(&path).unwrap();
    assert!(!output.status.success());
    let events: Vec<serde_json::Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let diagnostics: Vec<_> = events
        .iter()
        .filter(|event| {
            event["event"] == "diagnostic" && (event["code"] == "E0301" || event["code"] == "E2408")
        })
        .collect();
    assert_eq!(diagnostics.len(), 1, "{events:?}");
    let (message, label, help) = (
        "cannot write through a read-only array argument",
        "this assignment writes an array element",
        "if modifying the caller's array is intended",
    );
    {
        let data = &diagnostics
            .iter()
            .find(|d| d["data"]["message"] == message)
            .unwrap()["data"];
        assert_eq!(data["severity"], "error");
        assert_eq!(data["labels"][0]["kind"], "Primary");
        assert_eq!(data["labels"][0]["message"], label);
        assert_eq!(data["labels"][1]["kind"], "Secondary");
        assert_eq!(data["labels"][1]["message"], "array parameter is read-only");
        assert!(data["helps"][0].as_str().unwrap().contains(help));
        let origin = &data["labels"][1]["span"];
        assert_eq!(
            &source[origin["start"].as_u64().unwrap() as usize
                ..origin["end"].as_u64().unwrap() as usize],
            "values"
        );
        let primary = &data["labels"][0]["span"];
        let text = &source[primary["start"].as_u64().unwrap() as usize
            ..primary["end"].as_u64().unwrap() as usize];
        if message.contains("cannot establish") {
            assert_eq!(text, "extend");
            assert!(!data["helps"][0].as_str().unwrap().contains("&mut"));
        } else {
            assert!(text.contains('['));
        }
    }
}

#[test]
fn array_method_effects_imported_read_and_write() {
    let model = "pub class G {pub c:i64;pub fn cost(self)->i64 {return self.c;} pub fn change(&mut self) {self.c=7;}} pub fn write(g:&mut G) {g.c=2;}";
    let (out, ok) = compile_temp_project_and_run(
        &[
            ("model.wi", model),
            (
                "main.wi",
                "import std::collections::Array; import model; fn total(gs:Array<model::G>)->i64 {return gs[0].cost();} fn main(){let mut g=new model::G(3);model::write(&mut g);println(total([g]));}",
            ),
        ],
        "main.wi",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "2\n");
    let error = compile_temp_project_error_stderr(
        &[
            ("model.wi", model),
            (
                "main.wi",
                "import std::collections::Array; import model; fn total(gs:Array<model::G>) {gs[0].change();} fn main(){}",
            ),
        ],
        "main.wi",
    );
    assert!(error.contains("field `c`"), "{error}");
}

#[test]
fn array_method_effects_example_runtime() {
    let (out, ok) = compile_and_run(include_str!("../../example/array_element_read_methods.wi"));
    assert!(ok, "{out}");
    assert_eq!(out, "12\n");
}

#[test]
fn array_aggregate_readers_runtime_and_modules() {
    let (out, ok) = compile_and_run(include_str!("../../example/array_aggregate_readers.wi"));
    assert!(ok, "{out}");
    assert_eq!(out, "3\n");
    let worker = "import std::collections::Array; pub enum P { Blob(Array<i64>) } pub fn size(p:P)->i64 {match p {P::Blob(xs)=>xs.len()}}";
    let main = "import std::collections::Array; import worker; fn total(xs:Array<worker::P>)->i64 {let mut n=0;for p in xs {n+=worker::size(p);}n} fn main(){println(total([worker::P::Blob([1,2])]));}";
    let (out, ok) =
        compile_temp_project_and_run(&[("worker.wi", worker), ("main.wi", main)], "main.wi");
    assert!(ok, "{out}");
    assert_eq!(out, "2\n");
    let worker = "import std::collections::Array; pub enum P { Blob(Array<i64>) } pub fn size(p:P)->i64 {match p {P::Blob(xs)=>{xs.push(9);}};0}";
    let error =
        compile_temp_project_error_stderr(&[("worker.wi", worker), ("main.wi", main)], "main.wi");
    assert!(error.contains("read-only"), "{error}");
}

#[test]
fn array_aggregate_static_store_rejection_and_copy_execution() {
    for body in [
        "Global::rows.push(xs);",
        "let rows=Global::rows;rows.push(xs);",
        "Global::rows[0]=xs;",
        "Global::rows.fill(xs);",
        "Global::rows.insert(0,xs);",
    ] {
        let source = format!(
            "import std::collections::Array;class Global{{pub static mut rows:Array<Array<i64>>=[[0]];}}fn store(xs:&Array<i64>){{{body}}}fn main(){{let xs=[1];store(&xs);}}"
        );
        let error = compile_error_stderr(&source);
        assert!(
            error.contains("E2408") && error.contains("writable storage"),
            "{error}"
        );
    }
    let source = "import std::collections::Array;class Global{pub static mut rows:Array<Array<i64>>=[[0]];}fn store(xs:Array<i64>){Global::rows.push(xs.slice(0,xs.len()));let rows=Global::rows;rows[0]=xs.slice(0,xs.len());Global::rows.fill(xs.slice(0,xs.len()));Global::rows.insert(0,xs.slice(0,xs.len()));}fn main(){let xs=[1];store(xs);Global::rows[0][0]=7;Global::rows[1][0]=9;println(xs[0]);println(Global::rows[0][0]);println(Global::rows[1][0]);}";
    let (out, ok) = compile_and_run(source);
    assert!(ok, "{out}");
    assert_eq!(out, "1\n7\n9\n");
}

#[test]
fn array_argument_access_local_task_select_preserves_copies() {
    let (out, ok) = compile_and_run(
        "import std::collections::Array;
         fn cp(a:Array<i64>)->Array<i64>{[a[0]]}
         fn test(a:Array<i64>){
             local {
                 let t=spawn cp(a);
                 select{let y=t.join_result()=>{let row=y.unwrap();row[0]=42;println(row);}}
             }
         }
         fn main(){let a=[1];test(a);println(a);}",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "[42]\n[1]\n");
}

#[test]
fn array_argument_access_generic_results_keep_receiver_types() {
    let item = |name: &str, write: &str| {
        let mode = if write.is_empty() { "" } else { "&mut " };
        format!(
            "{name} Item{{pub n:i64;pub fn change(&mut self){{self.n=3;}}pub fn to_string({mode}self)->String{{{write}return self.n.to_string();}}}}"
        )
    };
    // A local generic identity resolves to the caller's class, so a field
    // read and a reading display are accepted.
    let (out, ok) = compile_and_run(&format!(
        "import std::collections::Array;{}fn id<T>(x:T)->T{{x}}fn show(x:Item){{let y=id(x);println(y.n);println(y);}}fn test(a:Array<Item>){{show(a[0]);}}fn main(){{let x=new Item(7);test([x]);println(x.n);}}",
        item("class", "")
    ));
    assert!(ok, "{out}");
    assert_eq!(out, "7\n7\n7\n");
    let main = "import std::collections::Array;import util;import models;fn show(x:models::Item){let y=util::id(x);println(y.n);println(y);}fn test(a:Array<models::Item>){show(a[0]);}fn main(){let x=new models::Item(7);test([x]);println(x.n);}";
    let util = format!(
        "pub fn id<T>(x:T)->T{{x}}{}",
        item("pub class", "self.n=5;")
    );
    // The provider's namesake writer must not be attributed to the caller's
    // class, and the caller's writer must be reported through the identity.
    for (write, accepted) in [("", true), ("self.n=2;", false)] {
        let models = item("pub class", write);
        let files = [
            ("util.wi", util.as_str()),
            ("models.wi", models.as_str()),
            ("main.wi", main),
        ];
        if accepted {
            let (out, ok) = compile_temp_project_and_run(&files, "main.wi");
            assert!(ok, "{out}");
            assert_eq!(out, "7\n7\n7\n");
        } else {
            let error = compile_temp_project_error_stderr(&files, "main.wi");
            assert!(
                error.contains("E0301") && error.contains("field `n`"),
                "{error}"
            );
            assert!(error.contains("models.wi"), "{error}");
        }
    }
    // A root-module class has a bare identity. It must not resolve to the
    // provider's namesake declared in the generic function's own file.
    for (write, accepted) in [("", true), ("self.n=2;", false)] {
        let main = format!(
            "import std::collections::Array;import util;{}fn show(x:Item){{let y=util::id(x);println(y.n);println(y);}}fn test(a:Array<Item>){{show(a[0]);}}fn main(){{let x=new Item(7);test([x]);println(x.n);}}",
            item("class", write)
        );
        let files = [("util.wi", util.as_str()), ("main.wi", main.as_str())];
        if accepted {
            let (out, ok) = compile_temp_project_and_run(&files, "main.wi");
            assert!(ok, "{out}");
            assert_eq!(out, "7\n7\n7\n");
        } else {
            let error = compile_temp_project_error_stderr(&files, "main.wi");
            assert!(
                error.contains("E0301") && error.contains("field `n`"),
                "{error}"
            );
            // The primary location is the call in `main.wi`; the witness is
            // the caller's own `self.n=2`, never util's `self.n=5`.
            assert!(!error.contains("util.wi"), "{error}");
            let call = main.find("show(a[0])").unwrap() + 1;
            assert!(error.contains(&format!("main.wi:1:{call}")), "{error}");
            let lines: Vec<&str> = error.lines().collect();
            let gutter = lines
                .iter()
                .find_map(|l| l.strip_suffix(main.as_str()).filter(|g| g.ends_with("| ")))
                .unwrap_or_else(|| panic!("{error}"))
                .len();
            let witness = lines
                .iter()
                .find(|l| l.ends_with("field `n` is written here"))
                .unwrap_or_else(|| panic!("{error}"));
            let marker = witness[gutter..].trim_end_matches("field `n` is written here");
            let start = marker.find('-').unwrap_or_else(|| panic!("{error}"));
            assert_eq!(start, main.find("self.n=2").unwrap(), "{error}");
            assert_eq!(marker.trim().len(), "self.n=2".len() + 1, "{error}");
        }
    }
}

#[test]
fn array_argument_access_recover_resolution_across_modules() {
    // A frame whose deferred `recover()` is the builtin rejoins the caller
    // after the panic with the alias made before it, so the caller's later
    // write reaches the read-only argument. Without recovery, the reset after
    // the panic is the only exit. A declaration or import named `recover` in
    // the same file replaces the builtin; one in another module does not.
    let worker = |imports: &str, defer: &str| {
        format!(
            "import std::collections::Array; {imports} class V {{ pub row: Array<i64>; }} class W {{ pub x: V; }} \
             fn run(w: &mut W, b: &mut W) {{ {defer} w.x = b.x; panic(\"stop\"); w.x.row = [0]; }} \
             pub fn test(a: Array<i64>) {{ let mut w = new W(new V([0])); let mut b = new W(new V([0])); b.x.row = a; run(&mut w, &mut b); w.x.row[0] = 42; }}"
        )
    };
    let builtin = "defer { let r = recover(); }";
    let util = "pub fn recover() -> i64 { return 1; } pub fn f() -> i64 { return 1; }";
    let rejected = |files: &[(&str, &str)]| {
        let error = compile_temp_project_error_stderr(files, "main.wi");
        assert!(error.contains("E0301"), "{error}");
    };
    let accepted = |files: &[(&str, &str)]| {
        let (out, ok) = compile_temp_project_and_run(files, "main.wi");
        assert!(
            !ok && !out.contains("E0301") && out.contains("stop"),
            "{out}"
        );
    };
    let main = "import worker; fn main() { worker::test([1]); }";
    // The builtin, also when the entry module declares its own `recover`.
    rejected(&[("worker.wi", &worker("", builtin)), ("main.wi", main)]);
    rejected(&[
        ("worker.wi", &worker("", builtin)),
        (
            "main.wi",
            "import worker; fn recover() -> i64 { return 1; } fn main() { println(recover()); worker::test([1]); }",
        ),
    ]);
    // A nested defer's builtin call makes the enclosing defer recover.
    rejected(&[
        (
            "worker.wi",
            &worker("", "defer { defer { let r = recover(); } }"),
        ),
        ("main.wi", main),
    ]);
    // An imported module named `recover` leaves the builtin visible.
    rejected(&[
        ("recover.wi", util),
        ("worker.wi", &worker("import recover;", builtin)),
        ("main.wi", main),
    ]);
    // Imported functions, source or std, and a module-qualified call replace it.
    for (imports, defer) in [
        ("import util::recover;", builtin),
        ("import util::f as recover;", builtin),
        ("import std::env::args as recover;", builtin),
        ("import util;", "defer { let r = util::recover(); }"),
        ("import util;", "defer { let r = util::f(); }"),
    ] {
        accepted(&[
            ("util.wi", util),
            ("worker.wi", &worker(imports, defer)),
            ("main.wi", main),
        ]);
    }
}

#[test]
fn array_argument_access_module_qualified_calls_keep_summaries() {
    // A module-qualified call is the same function call as an imported one:
    // it does not make the calling body opaque. Readers are accepted and
    // writers keep their diagnostic.
    let util = "import std::collections::Array; pub fn f() -> i64 { return 1; } pub fn rd(a: Array<i64>) -> i64 { return a[0]; } pub fn keep(a: Array<i64>) -> Array<i64> { return a; }";
    let program = |body: &str| {
        format!(
            "import std::collections::Array; import util; class V {{ pub row: Array<i64>; }} class W {{ pub x: V; }} \
             fn run(w: &mut W, b: &mut W) {{ {body} }} \
             fn helper(a: Array<i64>) -> i64 {{ return util::f() + util::rd(a) + util::keep(a)[0]; }} \
             pub fn test(a: Array<i64>) {{ let mut w = new W(new V([0])); let mut b = new W(new V([0])); b.x.row = a; run(&mut w, &mut b); w.x.row[0] = 42; println(helper(a)); }} \
             fn main() {{ test([1]); }}"
        )
    };
    for body in [
        "let r = util::f(); w.x = b.x; w.x.row = [0];",
        "w.x = b.x; let r = util::f(); w.x.row = [0];",
    ] {
        let (out, ok) = compile_temp_project_and_run(
            &[("util.wi", util), ("main.wi", &program(body))],
            "main.wi",
        );
        assert!(ok, "{body}: {out}");
        assert_eq!(out, "3\n", "{body}");
    }
    let error = compile_temp_project_error_stderr(
        &[
            ("util.wi", util),
            ("main.wi", &program("let r = util::f(); w.x = b.x;")),
        ],
        "main.wi",
    );
    assert!(error.contains("E0301"), "{error}");
    let error = compile_temp_project_error_stderr(
        &[
            ("util.wi", util),
            (
                "main.wi",
                "import std::collections::Array; import util; fn helper(a: Array<i64>) -> i64 { let k = util::keep(a); k.push(2); return util::f(); } fn main() { println(helper([1])); }",
            ),
        ],
        "main.wi",
    );
    assert!(error.contains("E0301"), "{error}");
}
