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
    let model = "pub class G {pub c:i64;pub fn cost(self)->i64 {return self.c;} pub fn change(self) {self.c=7;}} pub fn write(g:G) {g.c=2;}";
    let (out, ok) = compile_temp_project_and_run(
        &[
            ("model.wi", model),
            (
                "main.wi",
                "import std::collections::Array; import model; fn total(gs:Array<model::G>)->i64 {return gs[0].cost();} fn main(){let g=new model::G(3);model::write(g);println(total([g]));}",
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
