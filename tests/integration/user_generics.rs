//! Concrete user generics: runtime behavior, diagnostics, modules, GC and reuse.
use super::support::*;

#[track_caller]
fn runs(source: &str, expected: &str) {
    let (output, ok) = compile_and_run(source);
    assert!(ok, "{output}");
    assert_eq!(output, expected);
}

#[track_caller]
fn rejects(source: &str, relevant_name: &str) {
    let stderr = compile_error_stderr(source);
    assert!(stderr.contains("error["), "{stderr}");
    assert!(stderr.contains(relevant_name), "{stderr}");
    assert!(!stderr.contains("internal compiler error"), "{stderr}");
    assert!(!stderr.contains("panicked at"), "{stderr}");
}

const BOX: &str = "class Box<T> { pub value: T; pub fn get(self) -> T { return self.value; } }";

#[test]
fn nominal_alias_example_runs() {
    runs(
        include_str!("../../tests/regressions/generic_nominal_bindings.wi"),
        "17\n79\n80\n",
    );
}

#[test]
fn nominal_aliases_cover_twenty_scope_storage_and_gc_cases() {
    let templates = "pub class Box<T> { pub value: T; pub fn get(self) -> T { return self.value; } } pub fn id<T>(value: T) -> T { return value; }";
    let cases = [
        (
            "class Item { pub value: i64; }",
            "Item",
            "new Item(17)",
            "println(b.get().value);",
            "17\n",
        ),
        (
            "open class Base { pub open fn value(self) -> i64 { return 1; } } class Child extends Base { pub override fn value(self) -> i64 { return 79; } }",
            "Base",
            "new Child()",
            "println(b.get().value());",
            "79\n",
        ),
        (
            "interface Answer { fn value(self) -> i64; } class Concrete implements Answer { pub fn value(self) -> i64 { return 80; } }",
            "Answer",
            "new Concrete()",
            "println(b.get().value());",
            "80\n",
        ),
        (
            "enum Tag { First, Second }",
            "Tag",
            "Tag::Second",
            "println(b.get() == Tag::Second);",
            "true\n",
        ),
        (
            "enum Payload { Text(String), Empty }",
            "Payload",
            "Payload::Text(\"kept\")",
            "match b.get() { Payload::Text(text) => println(text), Payload::Empty => println(\"bad\"), }",
            "kept\n",
        ),
    ];
    for (decls, ty, value, print, expected) in cases {
        for imported in [false, true] {
            for collect in [false, true] {
                let prefix = if imported { "util::" } else { "" };
                let imports = if imported { "import util;" } else { "" };
                let local = if imported { "" } else { templates };
                let gc = if collect {
                    "gc_collect(); gc_minor_collect();"
                } else {
                    ""
                };
                let source = format!(
                    "{imports} {local} {decls} fn main() {{ let b = new {prefix}Box<{ty}>({prefix}id<{ty}>({value})); {gc} {print} }}"
                );
                if imported {
                    custom_module_runs(templates, &source, expected);
                } else {
                    runs(&source, expected);
                }
            }
        }
    }
}

#[test]
fn p01_example_runs() {
    runs(
        include_str!("../../example/user_generics.wi"),
        "42\nhello\n7\nwillow\n20\n",
    );
}

#[test]
fn p02_inferred_function_scalar_and_string() {
    runs(
        "fn identity<T>(x: T) -> T { return x; } fn main() { println(identity(42)); println(identity(\"text\")); println(identity(true)); }",
        "42\ntext\ntrue\n",
    );
}

#[test]
fn p03_explicit_multiple_function_parameters() {
    runs(
        "fn second<T, U>(a: T, b: U) -> U { return b; } fn main() { println(second<i64, String>(3, \"second\")); }",
        "second\n",
    );
}

#[test]
fn p04_inferred_multiple_function_parameters() {
    runs(
        "fn second<T, U>(a: T, b: U) -> U { return b; } fn main() { println(second(false, 71)); }",
        "71\n",
    );
}

#[test]
fn p05_repeated_consistent_parameter() {
    runs(
        "fn first<T>(a: T, b: T) -> T { return a; } fn main() { println(first(12, 19)); }",
        "12\n",
    );
}

#[test]
fn p06_repeated_parameter_conflict() {
    rejects(
        "fn first<T>(a: T, b: T) -> T { return a; } fn main() { first(1, \"bad\"); }",
        "T",
    );
}

#[test]
fn p07_recursive_function_reuses_concrete_instance() {
    runs(
        "fn descend<T>(x: T, n: i64) -> T { if n == 0 { return x; } return descend(x, n - 1); } fn main() { println(descend(\"recursive\", 20)); println(descend(9, 20)); }",
        "recursive\n9\n",
    );
}

#[test]
fn p08_class_scalar_field_and_method() {
    runs(
        &format!(
            "{BOX} fn main() {{ let b = new Box<i64>(31); println(b.value); println(b.get()); }}"
        ),
        "31\n31\n",
    );
}

#[test]
fn p09_class_string_field_and_method() {
    runs(
        &format!("{BOX} fn main() {{ let b = new Box<String>(\"stored\"); println(b.get()); }}"),
        "stored\n",
    );
}

#[test]
fn p10_class_object_payload() {
    runs(
        &format!(
            "{BOX} class Item {{ pub value: i64; }} fn main() {{ let b = new Box<Item>(new Item(17)); println(b.get().value); }}"
        ),
        "17\n",
    );
}

#[test]
fn p11_class_object_literal() {
    rejects(
        &format!(
            "{BOX} fn main() {{ let b = Box<String> {{ value: \"literal\" }}; println(b.get()); }}"
        ),
        "error[E0102]",
    );
}

#[test]
fn p12_generic_class_parameter_inference() {
    runs(
        &format!(
            "{BOX} fn unwrap<T>(b: Box<T>) -> T {{ return b.get(); }} fn main() {{ println(unwrap(new Box<i64>(52))); println(unwrap(new Box<String>(\"unwrapped\"))); }}"
        ),
        "52\nunwrapped\n",
    );
}

#[test]
fn p13_nested_enum_payload_inference() {
    runs(
        "import std::collections::Array; enum Packet<T> { Items(Array<T>), Empty } fn main() { let p = Packet::Items([4, 8]); match p { Packet::Items(items) => println(items[1]), Packet::Empty => println(0), } }",
        "8\n",
    );
}

#[test]
fn p14_repeated_enum_payload_conflict() {
    rejects(
        "enum Pair<T> { Both(T, T) } fn main() { let p = Pair::Both(1, \"wrong\"); }",
        "T",
    );
}

#[test]
fn p15_explicit_function_wrong_type_arity() {
    rejects(
        "fn id<T>(x: T) -> T { return x; } fn main() { id<i64, String>(1); }",
        "type argument",
    );
}

#[test]
fn p16_explicit_unknown_type() {
    rejects(
        "fn id<T>(x: T) -> T { return x; } fn main() { id<Missing>(1); }",
        "Missing",
    );
}

#[test]
fn p17_duplicate_function_type_parameter() {
    rejects(
        "fn id<T, T>(x: T) -> T { return x; } fn main() { id(1); }",
        "T",
    );
}

#[test]
fn p18_unconstrained_function_parameter() {
    rejects(
        "fn keep<T, U>(x: T) -> T { return x; } fn main() { keep(1); }",
        "U",
    );
}

#[test]
fn p19_local_callable_shadows_generic_function() {
    runs(
        "fn pick<T>(x: T) -> T { return x; } fn main() { let pick = |x: i64| x + 10; println(pick(2)); }",
        "12\n",
    );
}

#[test]
fn p20_bare_generic_class_rejected() {
    rejects(&format!("{BOX} fn take(b: Box) {{}} fn main() {{}}"), "Box");
}

#[test]
fn p21_void_type_argument_rejected() {
    rejects(
        "fn keep<T>(n: i64) -> i64 { return n; } fn main() { keep<void>(1); }",
        "type argument",
    );
}

#[test]
fn p22_explicit_argument_type_conflict() {
    rejects(
        "fn id<T>(x: T) -> T { return x; } fn main() { id<i64>(\"wrong\"); }",
        "error[",
    );
}

const MODULE: &str = "module util; pub fn id<T>(x: T) -> T { return x; } pub class Box<T> { pub value: T; pub fn get(self) -> T { return self.value; } }";

#[track_caller]
fn module_runs(entry: &str, expected: &str) {
    let project = TestProject::new("user_generics", &[("main.wi", entry), ("util.wi", MODULE)]);
    let compilation = project.compile("main.wi");
    assert!(
        compilation.status.success(),
        "{}",
        String::from_utf8_lossy(&compilation.stderr)
    );
    let execution = project.run();
    assert!(
        execution.status.success(),
        "{}",
        String::from_utf8_lossy(&execution.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&execution.stdout), expected);
}

#[test]
fn p23_qualified_generic_function() {
    module_runs(
        "import util; fn main() { println(util::id(61)); println(util::id<String>(\"qualified\")); }",
        "61\nqualified\n",
    );
}

#[test]
fn p24_imported_generic_function_alias() {
    module_runs(
        "import util::id as identity; fn main() { println(identity(73)); }",
        "73\n",
    );
}

#[test]
fn p25_qualified_generic_class() {
    module_runs(
        "import util; fn main() { let b = new util::Box<String>(\"module\"); println(b.get()); }",
        "module\n",
    );
}

#[test]
fn p26_imported_generic_class_alias() {
    module_runs(
        "import util::Box as Holder; fn main() { let b = new Holder<i64>(81); println(b.get()); }",
        "81\n",
    );
}

#[test]
fn p27_generic_payload_survives_gc_stress() {
    let source = format!(
        "{BOX} class Item {{ pub text: String; }} fn id<T>(x: T) -> T {{ return x; }} fn main() {{ let b = new Box<Item>(new Item(\"alive\")); let text = new Box<String>(\"rooted\"); let extra = new Box<String>(\"allocation\"); println(id(b).get().text); println(text.get()); println(extra.get()); }}"
    );
    let (output, ok) = compile_and_run_gc_stress(&source);
    assert!(ok, "{output}");
    assert_eq!(output, "alive\nrooted\nallocation\n");
}

#[test]
fn p28_repeated_calls_emit_one_instance_per_type() {
    let symbols = compile_and_collect_defined_symbols(
        "fn descend<T>(x: T, n: i64) -> T { if n == 0 { return x; } return descend(x, n - 1); } fn main() { println(descend(1, 4)); println(descend(2, 4)); println(descend(\"x\", 4)); println(descend(\"y\", 4)); }",
        &[],
    );
    let instances: Vec<_> = symbols
        .iter()
        .filter(|name| name.starts_with("descend$mono$"))
        .collect();
    assert_eq!(instances.len(), 2, "{symbols:#?}");
}

#[test]
fn p29_class_wrong_type_arity_rejected() {
    rejects(
        &format!("{BOX} fn main() {{ let b = new Box<i64, String>(1); }}"),
        "Box",
    );
}

#[test]
fn p30_class_void_type_argument_rejected() {
    rejects(
        "class Marker<T> { pub value: i64; } fn main() { let x = new Marker<void>(1); }",
        "type argument",
    );
}

#[test]
fn p31_nested_function_array_inference() {
    runs(
        "import std::collections::Array; fn first<T>(items: Array<T>) -> T { return items[0]; } fn main() { println(first([3, 5])); println(first([\"nested\"])); }",
        "3\nnested\n",
    );
}

#[test]
fn p32_instantiated_body_is_type_checked() {
    rejects(
        "fn add<T>(x: T) -> T { return x + 1; } fn main() { add(true); }",
        "error[",
    );
}

#[test]
fn p33_explicit_constructor_and_mutating_method() {
    runs(
        "class Cell<T> { pub value: T; pub init(self, value: T) { self.value = value; } pub fn set(&mut self, value: T) { self.value = value; } } fn main() { let c = new Cell<i64>(1); c.set(22); println(c.value); }",
        "22\n",
    );
}

#[test]
fn p34_unused_generic_body_rejects_unconstrained_arithmetic() {
    rejects(
        "fn invalid<T>(x: T) -> T { return x + 1; } fn main() {}",
        "T",
    );
}

#[test]
fn p35_type_parameter_cannot_shadow_concrete_type() {
    rejects(
        "class Payload { pub value: i64; } fn identity<Payload>(x: Payload) -> Payload { return x; } fn main() {}",
        "Payload",
    );
}

#[test]
fn p36_uninstantiated_generic_function_value_is_rejected() {
    rejects(
        "fn identity<T>(x: T) -> T { return x; } fn main() { let f = identity; }",
        "identity",
    );
}

#[track_caller]
fn compile_expansion_promptly(source: &str) -> (std::process::Output, String) {
    // Bound the compiler itself: this regression used to grow the instance
    // queue forever, so a diagnostic-only helper could hang the entire suite.
    // Provision the runtime outside the compiler deadline so concurrent Cargo
    // work cannot turn an artifact-lock wait into an expansion timeout.
    let runtime = build_runtime_staticlib(false);
    let id = unique_test_id();
    let source_path = temp_path(format!("generic_growth_{id}.wi"));
    let binary_path = temp_path(format!("generic_growth_{id}"));
    std::fs::write(&source_path, source).unwrap();
    let child = std::process::Command::new(env!("CARGO_BIN_EXE_willow"))
        .args(["build", &source_path, "-o", &binary_path])
        .arg("--runtime-lib")
        .arg(&*runtime)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .test_spawn_timeout(std::time::Duration::from_secs(20))
        .unwrap();
    let (output, timed_out) = wait_promptly(child);
    let _ = std::fs::remove_file(source_path);
    if timed_out {
        remove_output_artifacts(&binary_path);
    }
    assert!(
        !timed_out,
        "generic compilation did not terminate within 20 seconds"
    );
    (output, binary_path)
}

fn wait_promptly(child: TestChild) -> (std::process::Output, bool) {
    wait_with_timeout(child, std::time::Duration::from_secs(20))
}

#[track_caller]
fn rejects_expansion_promptly(source: &str, expected_fragments: &[&str]) {
    let (output, binary_path) = compile_expansion_promptly(source);
    remove_output_artifacts(&binary_path);
    assert!(
        !output.status.success(),
        "growing generic expansion must be rejected"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("error["), "{stderr}");
    assert!(
        expected_fragments
            .iter()
            .any(|fragment| stderr.contains(fragment)),
        "{stderr}"
    );
    assert!(!stderr.contains("internal compiler error"), "{stderr}");
}

#[test]
fn p37_recursive_growing_class_reports_non_finite_expansion() {
    rejects_expansion_promptly(
        "import std::collections::Array; class Nest<T> { pub next: Nest<Array<T>>; } fn take(x: Nest<i64>) {} fn main() {}",
        &["recursive"],
    );
}

#[test]
fn p38_unused_generic_preserves_interface_default_methods() {
    runs(
        "fn identity<T>(x: T) -> T { return x; } interface Answer { fn answer(self) -> i64 { return 42; } } class Value implements Answer {} fn main() { println(new Value().answer()); }",
        "42\n",
    );
}

#[test]
fn p39_explicit_function_arguments_contextually_type_lambda() {
    runs(
        "fn apply<T, U>(x: T, f: fn(T) -> U) -> U { return f(x); } fn main() { println(apply<i64, i64>(4, |x| x + 6)); }",
        "10\n",
    );
}

#[track_caller]
fn custom_module_runs(module: &str, entry: &str, expected: &str) {
    let project = TestProject::new(
        "generic_module_scope",
        &[("util.wi", module), ("main.wi", entry)],
    );
    let compiled = project.compile("main.wi");
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let output = project.run();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
}

#[test]
fn p40_imported_generic_retains_private_helper_scope() {
    custom_module_runs(
        "module util; fn marker() -> i64 { return 19; } pub fn touch<T>(x: T) -> T { println(marker()); return x; }",
        "import util; fn main() { println(util::touch(\"kept\")); }",
        "19\nkept\n",
    );
}

#[test]
fn p41_imported_generic_accepts_module_local_enum() {
    custom_module_runs(
        "module util; pub enum Color { Red, Blue } pub fn choose<T>(color: Color, x: T) -> T { return x; }",
        "import util; fn main() { println(util::choose(util::Color::Red, 28)); }",
        "28\n",
    );
}

#[test]
fn p42_imported_generic_accepts_module_local_class() {
    custom_module_runs(
        "module util; pub class Data { pub value: i64; } pub fn choose<T>(data: Data, x: T) -> T { println(data.value); return x; }",
        "import util; fn main() { println(util::choose(new util::Data(18), \"scoped\")); }",
        "18\nscoped\n",
    );
}

#[test]
fn p43_imported_generic_accepts_caller_local_class_argument() {
    module_runs(
        "import util; class Local { pub value: i64; } fn main() { println(util::id<Local>(new Local(67)).value); let b = new util::Box<Local>(new Local(68)); println(b.get().value); }",
        "67\n68\n",
    );
}

#[test]
fn p44_import_aliases_share_one_specialization() {
    let project = TestProject::new(
        "generic_alias_reuse",
        &[
            (
                "util.wi",
                "module util; pub fn descend<T>(x: T, n: i64) -> T { if n == 0 { return x; } return descend(x, n - 1); }",
            ),
            (
                "main.wi",
                "import util::descend as first; import util::descend as second; fn main() { println(first(1, 3)); println(second(2, 3)); }",
            ),
        ],
    );
    let compiled = project.compile_with_env("main.wi", &[("WILLOW_KEEP_OBJECT", "1")]);
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let symbols = project.defined_object_symbols();
    let instances: Vec<_> = symbols
        .iter()
        .filter(|name| name.contains("descend$mono$"))
        .collect();
    assert_eq!(instances.len(), 1, "{symbols:#?}");
    let output = project.run();
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "1\n2\n");
}

#[test]
fn p76_generic_classes_preserve_local_interface_default_body_identity() {
    runs(
        "interface Answer { fn answer(self) -> i64 { return 76; } } class Box<T> implements Answer { pub value: T; } fn read(answer: Answer) -> i64 { return answer.answer(); } fn main() { let number = new Box<i64>(1); let text = new Box<String>(\"stored\"); println(number.answer()); println(text.answer()); println(read(text)); }",
        "76\n76\n76\n",
    );
}

#[test]
fn p77_generic_classes_preserve_imported_default_private_helper_scope() {
    custom_module_runs(
        "module util; fn helper() -> i64 { return 77; } pub interface Answer { fn answer(self) -> i64 { return helper(); } }",
        "import util; class Box<T> implements util::Answer { pub value: T; } fn read(answer: util::Answer) -> i64 { return answer.answer(); } fn main() { println(new Box<i64>(1).answer()); println(read(new Box<String>(\"stored\"))); }",
        "77\n77\n",
    );
}

#[test]
fn p78_generic_classes_preserve_imported_default_generic_helper_calls() {
    custom_module_runs(
        "module util; fn identity<T>(x: T) -> T { return x; } pub interface Answer { fn answer(self) -> i64 { return identity(78); } }",
        "import util; class Box<T> implements util::Answer { pub value: T; } fn read(answer: util::Answer) -> i64 { return answer.answer(); } fn main() { println(new Box<i64>(1).answer()); println(read(new Box<String>(\"stored\"))); }",
        "78\n78\n",
    );
}

#[test]
fn p45_nested_array_and_option_class_payloads_survive_gc_stress() {
    let source = format!(
        "import std::collections::Array; {BOX} fn main() {{ let values: Array<Box<String>> = [new Box<String>(\"array\")]; let maybe: Option<Box<String>> = Some(new Box<String>(\"option\")); let extra = new Box<String>(\"allocate\"); println(values[0].get()); println(maybe.unwrap().get()); println(extra.get()); }}"
    );
    let (output, ok) = compile_and_run_gc_stress(&source);
    assert!(ok, "{output}");
    assert_eq!(output, "array\noption\nallocate\n");
}

#[test]
fn p46_specialization_symbols_are_deterministic_across_builds() {
    let source = "fn descend<T>(x: T, n: i64) -> T { if n == 0 { return x; } return descend(x, n - 1); } fn main() { println(descend(1, 2)); println(descend(\"a\", 2)); }";
    let first: Vec<_> = compile_and_collect_defined_symbols(source, &[])
        .into_iter()
        .filter(|name| name.starts_with("descend$mono$"))
        .collect();
    let second: Vec<_> = compile_and_collect_defined_symbols(source, &[])
        .into_iter()
        .filter(|name| name.starts_with("descend$mono$"))
        .collect();
    assert_eq!(first.len(), 2);
    assert_eq!(first, second);
}

#[test]
fn p47_duplicate_enum_type_parameters_rejected() {
    rejects("enum Pair<T, T> { Value(T) } fn main() {}", "T");
}

#[test]
fn p48_unknown_explicit_enum_type_argument_rejected() {
    rejects(
        "enum Value<T> { Item(T) } fn main() { let x = Value<Missing>::Item(1); }",
        "Missing",
    );
}

#[test]
fn p49_repeated_call_growth_keeps_one_generated_instance() {
    for count in [1, 16, 256] {
        let mut source = String::from("fn id<T>(x: T) -> T { return x; } fn main() {");
        for _ in 0..count {
            source.push_str("id(1);");
        }
        source.push('}');
        let symbols = compile_and_collect_defined_symbols(&source, &[]);
        let instances = symbols.iter().filter(|s| s.starts_with("id$mono$")).count();
        assert_eq!(instances, 1, "calls={count}, symbols={symbols:?}");
    }
}

#[test]
fn p50_imported_generics_preserve_caller_enum_identity_and_payloads() {
    custom_module_runs(
        MODULE,
        r#"
import util;
enum Local { Text(String), Count(i64) }
fn main() {
    let direct = util::id<Local>(Local::Text("enum"));
    match direct {
        Local::Text(text) => println(text),
        Local::Count(number) => println(number),
    }
    let boxed = new util::Box<Local>(Local::Count(45));
    match boxed.get() {
        Local::Text(text) => println(text),
        Local::Count(number) => println(number),
    }
}
"#,
        "enum\n45\n",
    );
}

#[test]
fn p51_imported_generics_do_not_rebind_caller_class_to_provider_namesake() {
    custom_module_runs(
        &format!("{MODULE} pub class Local {{ pub provider_only: bool; }}"),
        r#"
import util;
class Local { pub text: String; pub count: i64; }
fn main() {
    let direct = util::id<Local>(new Local("caller", 17));
    println(direct.text);
    println(direct.count);
    let boxed = new util::Box<Local>(new Local("boxed", 23));
    println(boxed.get().text);
    println(boxed.get().count);
}
"#,
        "caller\n17\nboxed\n23\n",
    );
}

#[test]
fn p52_imported_generic_nested_caller_payloads_survive_gc_stress() {
    let project = TestProject::new(
        "generic_caller_nested_gc",
        &[
            ("util.wi", MODULE),
            (
                "main.wi",
                r#"
import util;
class Leaf { pub text: String; }
class Branch { pub leaf: Leaf; pub other: Option<Leaf>; }
fn main() {
    let boxed = new util::Box<Branch>(new Branch(new Leaf("leaf"), Some(new Leaf("option"))));
    let extra = new util::Box<String>("allocated");
    let branch = util::id(boxed).get();
    println(branch.leaf.text);
    println(branch.other.unwrap().text);
    println(extra.get());
}

"#,
            ),
        ],
    );
    let compiled = project.compile("main.wi");
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let output = project.run_with_env(&[("WILLOW_GC_STRESS", "alloc")]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "leaf\noption\nallocated\n"
    );
}

#[track_caller]
fn consumer_local_identities_remain_distinct(aliases: bool) {
    let (imports, identity, holder) = if aliases {
        (
            "import util::id as identity; import util::Box as Holder;",
            "identity",
            "Holder",
        )
    } else {
        ("import util;", "util::id", "util::Box")
    };
    let first = format!(
        "module a; {imports} class Local {{ pub text: String; }} pub fn run() {{ let direct = {identity}<Local>(new Local(\"a-id\")); println(direct.text); let boxed = new {holder}<Local>(new Local(\"a-box\")); println(boxed.get().text); }}"
    );
    let second = format!(
        "module b; {imports} class Local {{ pub leading: i64; pub label: String; pub trailing: bool; }} pub fn run() {{ let direct = {identity}<Local>(new Local(101, \"b-id\", true)); println(direct.leading); println(direct.label); println(direct.trailing); let boxed = new {holder}<Local>(new Local(202, \"b-box\", false)); println(boxed.get().leading); println(boxed.get().label); println(boxed.get().trailing); }}"
    );
    let project = TestProject::new(
        "generic_consumer_identities",
        &[
            ("util.wi", MODULE),
            ("a.wi", &first),
            ("b.wi", &second),
            (
                "main.wi",
                "import a; import b; fn main() { a::run(); b::run(); }",
            ),
        ],
    );
    let compiled = project.compile("main.wi");
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let output = project.run_with_env(&[("WILLOW_GC_STRESS", "alloc")]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "a-id\na-box\n101\nb-id\ntrue\n202\nb-box\nfalse\n"
    );
}

#[test]
fn p53_same_named_consumer_classes_have_distinct_build_wide_specializations() {
    consumer_local_identities_remain_distinct(false);
}

#[test]
fn p54_aliases_preserve_distinct_consumer_class_specializations() {
    consumer_local_identities_remain_distinct(true);
}

#[test]
fn p58_duplicate_generic_functions_are_rejected() {
    rejects(
        "fn id<T>(x: T) -> T { return x; } fn id<U>(x: U) -> U { return x; } fn main() {}",
        "already declared",
    );
}

#[test]
fn p59_duplicate_generic_classes_are_rejected() {
    rejects(
        "class Box<T> { pub value: T; } class Box<U> { pub other: U; } fn main() {}",
        "already declared",
    );
}

#[test]
fn p60_generic_and_concrete_function_collisions_are_order_independent() {
    for declarations in [
        "fn id<T>(x: T) -> T { return x; } fn id(x: i64) -> i64 { return x; }",
        "fn id(x: i64) -> i64 { return x; } fn id<T>(x: T) -> T { return x; }",
        "const id: i64 = 1; fn id<T>(x: T) -> T { return x; }",
        "fn id<T>(x: T) -> T { return x; } const id: i64 = 1;",
    ] {
        rejects(
            &format!("{declarations} fn main() {{}}"),
            "already declared",
        );
    }
}

#[test]
fn p61_generic_and_concrete_class_collisions_are_order_independent() {
    for declarations in [
        "class Box<T> { pub value: T; } class Box { pub value: i64; }",
        "class Box { pub value: i64; } class Box<T> { pub value: T; }",
        "class Box<T> { pub value: T; } fn Box() {}",
    ] {
        rejects(
            &format!("{declarations} fn main() {{}}"),
            "already declared",
        );
    }
}

#[test]
fn reserved_runtime_types_cannot_be_generic_templates() {
    rejects(
        "class PanicInfo<T> { pub value: T; } fn main() {}",
        "reserved runtime type",
    );
    // Builtin callable names may be shadowed by user generics. The native
    // invocation perspectives live in builtin_name_resolution.
    let (output, ok) = compile_and_run(
        "fn recover<T>(x: T) -> T { return x; } fn main() { println(recover(42)); }",
    );
    assert!(ok, "{output}");
    assert_eq!(output, "42\n");
}

#[test]
fn p63_generic_declarations_cannot_shadow_imported_names() {
    for entry in [
        "import util::id; fn id<T>(x: T) -> T { return x; } fn main() {}",
        "import util::Box; class Box<T> { pub value: T; } fn main() {}",
    ] {
        let stderr = compile_temp_project_error_stderr(
            &[("util.wi", MODULE), ("main.wi", entry)],
            "main.wi",
        );
        assert!(
            stderr.contains("defined both by an import and a local declaration"),
            "{stderr}"
        );
        assert!(!stderr.contains("internal compiler error"), "{stderr}");
    }
}

#[test]
fn p64_function_values_reject_explicit_type_arguments() {
    rejects(
        "fn main() { let f = |x: i64| x; f<String>(1); }",
        "does not accept type arguments",
    );
    rejects(
        "fn pick<T>(x: T) -> T { return x; } fn main() { let pick = |x: i64| x; pick<i64>(1); }",
        "does not accept type arguments",
    );
}

#[test]
fn p65_non_generic_class_constructor_rejects_type_arguments() {
    rejects(
        "class C { pub value: i64; } fn main() { let c = new C<i64>(1); }",
        "does not accept type arguments",
    );
}

#[test]
fn p66_non_generic_class_literal_rejects_type_arguments() {
    rejects(
        "class C { pub value: i64; } fn main() { let c = C<i64> { value: 1 }; }",
        "error[E0102]",
    );
}

#[test]
fn p67_unused_generic_body_checks_reference_argument_modes() {
    rejects(
        "fn id<T>(x: T) -> T { return x; } fn bad<T>(x: T) -> T { return id(&x); } fn main() {}",
        "reference",
    );
}

#[test]
fn p68_generic_mutable_reference_writes_back_scalar_value() {
    runs(
        "fn replace<T>(target: &mut T, value: T) { target = value; } fn main() { let mut value = 1; replace(&mut value, 29); println(value); }",
        "29\n",
    );
}

#[test]
fn p69_generic_mutable_reference_arguments_must_not_alias() {
    rejects(
        "fn copy<T>(target: &mut T, source: &mut T) { target = source; } fn main() { let mut value = 1; copy(&mut value, &mut value); }",
        "aliases a mutable reference",
    );
}

#[test]
fn p55_repeated_generic_parameter_unifies_nominal_import_aliases() {
    let project = TestProject::new(
        "generic_nominal_alias_constraints",
        &[
            (
                "shapes.wi",
                "module shapes; pub class Data { pub value: i64; }",
            ),
            (
                "util.wi",
                "module util; pub fn first<T>(a: T, b: T) -> T { return a; }",
            ),
            (
                "main.wi",
                "import shapes as left; import shapes as right; import shapes::Data as Item; import util; fn main() { println(util::first(new left::Data(10), new right::Data(20)).value); println(util::first<Item>(new right::Data(30), new left::Data(40)).value); }",
            ),
        ],
    );
    let compiled = project.compile("main.wi");
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let output = project.run();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "10\n30\n");
}

#[test]
fn p56_finite_recursive_generic_class_specializations_survive_gc() {
    let source = "class Link<T> { pub next: Option<Link<i64>>; } fn main() { let string_link = new Link<String>(None); let integer_link = new Link<i64>(None); let rooted = new Link<String>(Some(integer_link)); let extra = new Link<i64>(None); println(string_link.next.is_none()); println(rooted.next.unwrap().next.is_none()); println(extra.next.is_none()); }";
    let (output, ok) = compile_and_run_gc_stress(source);
    assert!(ok, "{output}");
    assert_eq!(output, "true\ntrue\ntrue\n");
}

#[test]
fn p57_imported_generics_transport_caller_generic_enum_heads() {
    custom_module_runs(
        MODULE,
        r#"
import util;
enum Payload<U> { Value(U) }
fn main() {
    let direct = util::id<Payload<String>>(Payload<String>::Value("direct"));
    match direct { Payload::Value(text) => println(text), }
    let boxed = new util::Box<Payload<String>>(Payload<String>::Value("boxed"));
    match boxed.get() { Payload::Value(text) => println(text), }
}
"#,
        "direct\nboxed\n",
    );
}

#[test]
fn p70_inferred_generic_contextually_types_fixed_enum_argument() {
    runs(
        "fn choose<T>(flag: Option<i64>, x: T) -> T { return x; } fn main() { println(choose(None, 71)); }",
        "71\n",
    );
}

#[test]
fn p71_inferred_generic_preserves_fixed_parameter_class_upcast() {
    runs(
        "open class Base {} class Child extends Base {} fn choose<T>(base: Base, x: T) -> T { return x; } fn main() { println(choose(new Child(), 72)); }",
        "72\n",
    );
}

#[test]
fn p72_nested_generic_reference_indices_preserve_results() {
    runs(
        "import std::collections::Array; fn index<T>(x: &T) -> i64 { return 0; } fn main() { let a = [1]; println(index(&a[index(&a[index(&a[0])])])); }",
        "0\n",
    );
}

#[test]
fn p73_exponentially_growing_function_type_arguments_are_bounded() {
    rejects_expansion_promptly(
        "enum Pair<A, B> { Both(A, B) } fn grow<T>() { grow<Pair<T, T>>(); } fn main() { grow<i64>(); }",
        &["recurs", "resource"],
    );
}

#[test]
fn p74_generic_wrapper_preserves_imported_template_definition_scope() {
    custom_module_runs(
        "module util; pub enum Color { Red } fn helper(x: i64) -> i64 { return x; } pub fn choose<T>(color: Color, x: T) -> T { println(helper(74)); return x; }",
        "import util; fn relay<T>(x: T) -> T { return util::choose(util::Color::Red, x); } fn main() { println(relay(75)); }",
        "74\n75\n",
    );
}

#[test]
fn p79_explicit_generic_value_argument_preserves_class_upcasts() {
    runs(
        "open class Base { pub open fn value(self) -> i64 { return 1; } } class Child extends Base { pub override fn value(self) -> i64 { return 79; } } fn id<T>(x: T) -> T { return x; } fn main() { println(id<Base>(new Child()).value()); }",
        "79\n",
    );
}

#[test]
fn p80_explicit_generic_value_argument_preserves_interface_boxing() {
    runs(
        "interface Answer { fn value(self) -> i64; } class Concrete implements Answer { pub fn value(self) -> i64 { return 80; } } fn id<T>(x: T) -> T { return x; } fn main() { let answer = id<Answer>(new Concrete()); println(answer.value()); }",
        "80\n",
    );
}

#[test]
fn p81_explicit_generic_reference_argument_does_not_upcast_storage() {
    rejects(
        "open class Base {} class Child extends Base {} fn read<T>(x: &T) -> T { return x; } fn main() { let child = new Child(); read<Base>(&child); }",
        "conflicting types",
    );
}

#[test]
fn p82_explicit_generic_reference_argument_does_not_box_storage() {
    rejects(
        "interface Answer { fn value(self) -> i64; } class Concrete implements Answer { pub fn value(self) -> i64 { return 1; } } fn read<T>(x: &T) -> T { return x; } fn main() { let concrete = new Concrete(); read<Answer>(&concrete); }",
        "conflicting types",
    );
}

#[test]
fn p75_nonregular_recursive_enum_has_finite_value_layouts() {
    let source = r#"
import std::collections::Array;
enum Grow<T> { End, Next(Grow<Array<T>>) }
fn main() {
    let end = Grow<i64>::End();
    match end { Grow::End => println(1), Grow::Next(next) => println(0), }
    let nested = Grow<i64>::Next(Grow<Array<i64>>::End());
    match nested {
        Grow::End => println(0),
        Grow::Next(next) => {
            match next { Grow::End => println(2), Grow::Next(deeper) => println(0), }
        },
    }
}
"#;
    let (compiled, binary_path) = compile_expansion_promptly(source);
    if !compiled.status.success() {
        remove_output_artifacts(&binary_path);
        panic!("{}", String::from_utf8_lossy(&compiled.stderr));
    }
    let child = std::process::Command::new(&binary_path)
        .env("WILLOW_GC_STRESS", "alloc")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .test_spawn_timeout(std::time::Duration::from_secs(20))
        .unwrap();
    let (output, timed_out) = wait_promptly(child);
    remove_output_artifacts(&binary_path);
    assert!(
        !timed_out,
        "finite recursive enum execution exceeded 20 seconds"
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "1\n2\n");
}

#[test]
fn p83_generic_class_default_preserves_provider_generic_allocation() {
    custom_module_runs(
        "module util; class Payload<T> { pub value: T; pub fn get(self) -> T { return self.value; } } pub interface Answer { fn answer(self) -> i64 { return new Payload<i64>(83).get(); } }",
        "import util; class Box<T> implements util::Answer { pub value: T; } fn main() { println(new Box<String>(\"stored\").answer()); }",
        "83\n",
    );
}

#[test]
fn p84_generic_classes_receive_imported_interface_defaults() {
    custom_module_runs(
        "module util; pub interface Answer { fn base(self) -> i64; fn answer(self) -> i64 { return self.base() + 1; } }",
        "import util; class Box<T> implements util::Answer { pub value: T; pub fn base(self) -> i64 { return 83; } } fn read(answer: util::Answer) -> i64 { return answer.answer(); } fn main() { println(new Box<i64>(1).answer()); println(read(new Box<String>(\"stored\"))); }",
        "84\n84\n",
    );
}

#[test]
fn p85_generic_class_imported_default_resolves_provider_scope_like_nongeneric() {
    for (class, ctor) in [
        (
            "class Box<T> implements util::Answer { pub value: T; }",
            "new Box<i64>(1)",
        ),
        (
            "class Box implements util::Answer { pub value: i64; }",
            "new Box(1)",
        ),
    ] {
        let project = TestProject::new(
            "generic_module_scope",
            &[
                (
                    "util.wi",
                    "module util; fn helper() -> i64 { return 77; } pub interface Answer { fn answer(self) -> i64 { return helper(); } }",
                ),
                (
                    "main.wi",
                    &format!("import util; {class} fn main() {{ println({ctor}.answer()); }}"),
                ),
            ],
        );
        let compiled = project.compile("main.wi");
        assert!(
            compiled.status.success(),
            "{class}: {}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        let output = project.run();
        assert!(output.status.success(), "{class}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "77\n", "{class}");
    }
}

#[test]
fn generic_lambda_inference_example_runs() {
    runs(
        include_str!("../../example/generic_lambda_inference.wi"),
        "6\n102\nneg\n210\ntrue\n",
    );
}

#[test]
fn generic_lambda_generic_callers_example_runs() {
    runs(
        include_str!("../../example/generic_lambda_generic_callers.wi"),
        "3\n2\n2\n6\n",
    );
}

#[test]
fn imported_generic_function_types_lambda_arguments() {
    custom_module_runs(
        "import std::collections::Array; pub class Cell<T> { pub value: T; } pub fn map<T, U>(xs: Array<T>, f: fn(T) -> U) -> Array<U> { let out: Array<U> = []; for x in xs { out.push(f(x)); } return out; } pub fn apply<T, U>(c: Cell<T>, f: fn(T) -> U) -> U { return f(c.value); }",
        "import std::collections::Array; import util; fn main() { let k = 5; let ys = util::map([1, 2], |x| x * 3); println(ys[1]); println(util::apply(new util::Cell<i64>(4), |v| v + k)); }",
        "6\n9\n",
    );
}

#[test]
fn literal_policy_diagnostics_regression() {
    let stderr = compile_error_stderr(
        "class Box<T> { pub value: T; } fn main() { let b = Box { value: 3 }; }",
    );
    assert!(!stderr.contains("diagnostic-error"), "{stderr}");
    assert!(
        stderr.contains("object literal construction for `Box`"),
        "{stderr}"
    );
    assert!(stderr.contains("aborting due to 1 error(s)"), "{stderr}");
}

#[track_caller]
fn assert_literal_diagnostic(stderr: &str, name: &str, count: usize) {
    assert_eq!(stderr.matches("error[E0102]").count(), count, "{stderr}");
    assert!(
        stderr.contains(&format!("object literal construction for `{name}`")),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!("use `new {name}(...)`")),
        "{stderr}"
    );
    for internal in [
        "diagnostic-error",
        "$mono$",
        "generic checking failed",
        "internal compiler error",
        "panicked at",
    ] {
        assert!(!stderr.contains(internal), "{stderr}");
    }
}

#[test]
fn literal_policy_source_shapes() {
    // Each case is an independent diagnostic/recovery perspective.
    let cases = [
        ("plain", "class Box { pub value: i64; }", "Box { value: 1 }"),
        ("generic explicit", BOX, "Box<i64> { value: 1 }"),
        ("generic missing args", BOX, "Box { value: 1 }"),
        ("generic extra args", BOX, "Box<i64, String> { value: 1 }"),
        ("unknown type arg", BOX, "Box<Missing> { value: 1 }"),
        (
            "plain extra args",
            "class Box { pub value: i64; }",
            "Box<i64> { value: 1 }",
        ),
        ("empty plain", "class Box {}", "Box {}"),
        ("empty generic", "class Box<T> {}", "Box<i64> {}"),
        (
            "explicit constructor",
            "class Box<T> { pub value: T; pub init(self, value: T) { self.value = value; } }",
            "Box<i64> { value: 1 }",
        ),
        (
            "private field",
            "class Box<T> { value: T; }",
            "Box<i64> { value: 1 }",
        ),
        ("missing field", BOX, "Box<i64> {}"),
        ("unknown field", BOX, "Box<i64> { other: 1 }"),
        ("duplicate field", BOX, "Box<i64> { value: 1, value: 2 }"),
        ("wrong field type", BOX, "Box<i64> { value: true }"),
        ("member recovery", BOX, "Box<i64> { value: 1 }.missing"),
        ("method recovery", BOX, "Box<i64> { value: 1 }.missing()"),
    ];
    for (perspective, declaration, expression) in cases {
        let stderr = compile_error_stderr(&format!(
            "{declaration} fn main() {{ let b = {expression}; }}"
        ));
        assert_literal_diagnostic(&stderr, "Box", 1);
        assert!(
            stderr.contains("aborting due to 1 error(s)"),
            "{perspective}: {stderr}"
        );
    }
}

#[test]
fn literal_policy_imported_classes_and_module_bodies() {
    for (declaration, ty) in [
        ("pub class Box { pub value: i64; }", ""),
        ("pub class Box<T> { pub value: T; }", "<i64>"),
    ] {
        for (import, name) in [
            ("import util;", "util::Box"),
            ("import util::Box as Holder;", "Holder"),
        ] {
            let source = format!("{import} fn main() {{ let b = {name}{ty} {{ value: 1 }}; }}");
            let stderr = compile_temp_project_error_stderr(
                &[("util.wi", declaration), ("main.wi", &source)],
                "main.wi",
            );
            // Import resolution may canonicalize the public alias; neither
            // specialization names nor recovery markers may be displayed.
            assert_eq!(stderr.matches("error[E0102]").count(), 1, "{stderr}");
            assert!(
                !stderr.contains("diagnostic-error") && !stderr.contains("$mono$"),
                "{stderr}"
            );
            assert!(stderr.contains("aborting due to 1 error(s)"), "{stderr}");
        }
    }
    let stderr = compile_temp_project_error_stderr(
        &[
            (
                "util.wi",
                "pub class Box<T> { pub value: T; } pub fn bad() { let b = Box<i64> { value: 1 }; }",
            ),
            ("main.wi", "import util; fn main() { util::bad(); }"),
        ],
        "main.wi",
    );
    assert_literal_diagnostic(&stderr, "Box", 1);
    assert!(stderr.contains("aborting due to 1 error(s)"), "{stderr}");
}

#[test]
fn literal_policy_nested_fields_and_generic_bodies() {
    let stderr = compile_error_stderr(
        "class Box<T> { pub value: T; } fn main() { let b = Box<i64> { value: Box<i64> { value: unknown } }; }",
    );
    assert_literal_diagnostic(&stderr, "Box", 2);
    assert!(stderr.contains("unknown"), "{stderr}");
    assert!(stderr.contains("aborting due to 3 error(s)"), "{stderr}");
    for call in ["", "bad<i64>(1);"] {
        let stderr = compile_error_stderr(&format!(
            "{BOX} fn bad<T>(v: T) {{ let b = Box<T> {{ value: v }}; }} fn main() {{ {call} }}"
        ));
        assert_literal_diagnostic(&stderr, "Box", 1);
        assert!(stderr.contains("aborting due to 1 error(s)"), "{stderr}");
    }
}

#[test]
fn literal_policy_summary_counts_and_linear_diagnostics() {
    for count in [1, 8, 32] {
        let mut source = format!("{BOX} fn main() {{");
        for i in 0..count {
            source.push_str(&format!("let b{i} = Box<i64> {{ value: {i} }};"));
        }
        source.push('}');
        let stderr = compile_error_stderr(&source);
        assert_literal_diagnostic(&stderr, "Box", count);
        assert!(
            stderr.contains(&format!("aborting due to {count} error(s)")),
            "{stderr}"
        );
    }
    for source in [
        "fn main() { let n: i64 = true; }",
        "fn id<T>(v: T) -> T { return v; } fn main() { id<i64>(true); }",
    ] {
        let stderr = compile_error_stderr(source);
        assert!(stderr.contains("aborting due to 1 error(s)"), "{stderr}");
        assert!(!stderr.contains("generic checking failed"), "{stderr}");
    }
}

#[test]
fn literal_policy_failed_match_does_not_infer_from_surviving_arm() {
    for tail in ["0", "other()"] {
        let stderr = compile_error_stderr(&format!(
            "{BOX} fn main() {{ let r = match true {{ true => Ok(Box<i64> {{ value: 1 }}), false => Err(\"bad\") }}; println(match r {{ Ok(n) => n, Err(e) => {tail} }}); }}"
        ));
        assert_literal_diagnostic(&stderr, "Box", 1);
        let count = if tail == "0" { 1 } else { 2 };
        assert!(
            stderr.contains(&format!("aborting due to {count} error(s)")),
            "{stderr}"
        );
        assert!(!stderr.contains("E0201"), "{stderr}");
        if tail == "other()" {
            assert!(stderr.contains("cannot find function `other`"), "{stderr}");
        }
    }
}

#[test]
fn generic_lambda_annotations_example_runs() {
    runs(
        include_str!("../../example/generic_lambda_annotations.wi"),
        "1\n2\n3\n14\n",
    );
}

#[test]
fn generic_lambda_annotations_imported_types_run() {
    custom_module_runs(
        "pub class Wrap<T> { pub v: T; }",
        "import util; fn main() { let f = |x: util::Wrap<i64>| x.v; println(f(new util::Wrap<i64>(9))); }",
        "9\n",
    );
}

#[test]
fn generic_lambda_annotations_private_import_rejected() {
    let project = TestProject::new(
        "private_lambda_annotation",
        &[
            ("util.wi", "class Wrap<T> { pub v: T; }"),
            (
                "main.wi",
                "import util; fn main() { let f = |x: util::Wrap<i64>| x; }",
            ),
        ],
    );
    let output = project.check("main.wi");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("private"), "{stderr}");
}

#[test]
fn diagnostic_recovery_valid_example_runs() {
    runs(
        include_str!("../../tests/regressions/diagnostic_recovery_if.wi"),
        "7\na.b\nnone\n",
    );
}

#[test]
fn generic_variant_context_example_runs() {
    runs(
        include_str!("../../tests/regressions/generic_variant_context.wi"),
        "7\n9\nhello\ntrue\n11\n13\n15\n16\n18\n19\ntrue\n",
    );
}

#[test]
fn generic_variant_context_imported_function_runs() {
    custom_module_runs(
        "pub fn choose<T>(o: Option<T>, d: T) -> T { return match o { Some(v) => v, None => d }; }",
        "import util; fn main() { println(util::choose(Some(21), 0)); println(util::choose(None, 22)); }",
        "21\n22\n",
    );
}

#[test]
fn generic_variant_context_rejects_concrete_void_payload() {
    rejects(
        "fn f<T>(o: Option<Result<i64,T>>, e: T) -> bool { return true; } fn main() { let r: Result<void,String> = Ok(); let x = f(Some(r), \"error\"); }",
        "argument 1",
    );
}

#[test]
fn generic_parameter_method_diagnostics_specializations() {
    let declarations = [
        "fn first<T>(xs: Array<T>) -> T { return xs[0]; } pub fn bad<T>(xs: Array<T>) -> T { return first(xs).unwrap(); }",
        "fn first<T>(xs: Array<T>) -> T { return xs[0]; } pub class Bad<T> { pub xs: Array<T>; pub fn get(self) -> T { return first(self.xs).unwrap(); } }",
    ];
    for (index, declaration) in declarations.iter().enumerate() {
        for imported in [false, true] {
            for called in [false, true] {
                let prefix = if imported { "util::" } else { "" };
                let calls = if !called {
                    String::new()
                } else if index == 0 {
                    format!(
                        "{prefix}bad([5, 6]); {prefix}bad([true]); {prefix}bad<Option<i64>>([Some(1)]);"
                    )
                } else {
                    format!(
                        "new {prefix}Bad<i64>([5, 6]).get(); new {prefix}Bad<bool>([true]).get(); new {prefix}Bad<Option<i64>>([Option::Some(1)]).get();"
                    )
                };
                let template = format!("import std::collections::Array; {declaration}");
                let source = if imported {
                    format!("import util; fn main() {{ {calls} }}")
                } else {
                    format!("{template} fn main() {{ {calls} }}")
                };
                let stderr = if imported {
                    compile_temp_project_error_stderr(
                        &[("util.wi", &template), ("main.wi", &source)],
                        "main.wi",
                    )
                } else {
                    compile_error_stderr(&source)
                };
                assert_eq!(stderr.matches("error[E0350]").count(), 1, "{stderr}");
                assert!(
                    stderr.contains("type parameter `T` has no method `unwrap`"),
                    "{stderr}"
                );
                assert!(
                    stderr.contains("this call returns `T`, the receiver type"),
                    "{stderr}"
                );
                assert!(stderr.contains("aborting due to 1 error(s)"), "{stderr}");
                assert!(
                    !stderr.contains("no method `unwrap` on type `i64`"),
                    "{stderr}"
                );
            }
        }
    }
}

#[test]
fn inferred_array_provider_preserves_frozen_type_identity() {
    for kind in ["FrozenMap", "FrozenArray"] {
        for ty in ["Array", "Array<i64>"] {
            runs(
                &format!(
                    "import std::collections::Array;
                    class {kind}<T>{{pub value:T;pub fn get(self,i:i64)->T{{self.value}}}}
                    fn test(xs:{ty}){{println(xs.len());}}
                    fn main(){{let c=new {kind}(test);let f=c.get(0);f([1]);}}"
                ),
                "1\n",
            );
        }
    }
}

#[test]
fn imported_template_collection_spelling_follows_provider_imports() {
    let provider = "import std::collections::Array; pub class Bag<T> { pub xs: Array<T>; pub fn last(&mut self) -> T { return self.xs.pop(); } }";
    for entry in [
        "import util; fn main() { println(new util::Bag<i64>([5, 6]).last()); }",
        "import util::Bag; fn main() { println(new Bag<i64>([5, 6]).last()); }",
    ] {
        let (out, ok) =
            compile_temp_project_and_run(&[("util.wi", provider), ("main.wi", entry)], "main.wi");
        assert!(ok, "{out}");
        assert_eq!(out, "6\n");
    }
    let implicit = &provider["import std::collections::Array; ".len()..];
    let (out, ok) = compile_temp_project_and_run(
        &[
            ("util.wi", implicit),
            (
                "main.wi",
                "import util; fn main() { println(new util::Bag<i64>([5, 6]).last()); }",
            ),
        ],
        "main.wi",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "6\n");
    let stderr = compile_temp_project_error_stderr(
        &[
            ("util.wi", "pub class Bag<T> { pub xs: Items<T>; }"),
            ("main.wi", "import util; fn main() {}"),
        ],
        "main.wi",
    );
    assert_eq!(stderr.matches("error[E0350]").count(), 1, "{stderr}");
    assert!(stderr.contains("util.wi"), "{stderr}");
}

#[test]
fn generic_parameter_method_diagnostics_example_runs() {
    runs(
        include_str!("../../tests/regressions/generic_parameter_methods.wi"),
        "6\nhello\n9\n",
    );
}

#[test]
fn generic_parameter_method_diagnostics_builtin_identity_preserved() {
    let template = "pub fn identity<T>(x: T) -> T { return x; }";
    for imported in [false, true] {
        let prefix = if imported { "util::" } else { "" };
        let body = format!(
            "fn main() {{ let o: Option<i64> = Some(7); let r: Result<i64,String> = Ok(8); println({prefix}identity(o).unwrap()); println({prefix}identity(r).unwrap()); }}"
        );
        if imported {
            custom_module_runs(template, &format!("import util; {body}"), "7\n8\n");
        } else {
            runs(&format!("{template} {body}"), "7\n8\n");
        }
    }
}

#[test]
fn generic_parameter_method_diagnostics_distinct_errors_preserved() {
    let stderr = compile_error_stderr(
        "fn bad<T,U>(x: T, y: U) { x.missing(); y.missing(); } fn main() { bad(1, true); bad(2.0, false); unknown(); }",
    );
    assert_eq!(stderr.matches("error[E0350]").count(), 3, "{stderr}");
    assert!(
        stderr.contains("type parameter `T` has no method `missing`"),
        "{stderr}"
    );
    assert!(
        stderr.contains("type parameter `U` has no method `missing`"),
        "{stderr}"
    );
    assert!(
        stderr.contains("cannot find function `unknown`"),
        "{stderr}"
    );
    assert!(stderr.contains("aborting due to 3 error(s)"), "{stderr}");
}

const ENUM_STACK: &str = r#"module stk;
import std::collections::Array;
pub class Stack<T> {
    items: Array<T>;
    pub init(self) { self.items = []; }
    pub fn push(&mut self, value: T) { self.items.push(value); }
    pub fn pop(&mut self) -> Option<T> { if self.items.len() == 0 { return None; } return Some(self.items.pop()); }
    pub fn len(self) -> i64 { return self.items.len(); }
}
"#;

#[test]
fn imported_enum_stack_round_trip() {
    let (output, ok) = compile_temp_project_and_run(
        &[
            ("stk.wi", ENUM_STACK),
            (
                "main.wi",
                r#"import stk::Stack;
enum Op { A(i64), B }
fn main() {
    let s = new Stack<Op>(); s.push(Op::A(1)); println(s.len());
    match s.pop().unwrap() { Op::A(n) => println(n), Op::B => println(0), }
}"#,
            ),
        ],
        "main.wi",
    );
    assert!(ok, "{output}");
    assert_eq!(output, "1\n1\n");
}

#[test]
fn imported_enum_stack_twenty_payload_scope_and_gc_cases() {
    for (declaration, ty, value, read, expected) in [
        (
            "pub enum Op { A, B }",
            "Op",
            "Op::B",
            "println(value == Op::B);",
            "true\n",
        ),
        (
            "pub enum Op { A(i64), B }",
            "Op",
            "Op::A(37)",
            "match value { Op::A(n) => println(n), Op::B => println(0), }",
            "37\n",
        ),
        (
            "pub enum Op { A(String), B }",
            "Op",
            "Op::A(\"kept\")",
            "match value { Op::A(s) => println(s), Op::B => println(\"bad\"), }",
            "kept\n",
        ),
        (
            "pub enum Op { A(Option<String>), B }",
            "Op",
            "Op::A(Some(\"nested\"))",
            "match value { Op::A(s) => println(s.unwrap()), Op::B => println(\"bad\"), }",
            "nested\n",
        ),
        (
            "pub enum Op<T> { A(T), B }",
            "Op<String>",
            "Op<String>::A(\"generic\")",
            "match value { Op::A(s) => println(s), Op::B => println(\"bad\"), }",
            "generic\n",
        ),
    ] {
        for intermediate in [false, true] {
            for collect in [false, true] {
                let gc = if collect {
                    "gc_collect(); gc_minor_collect();"
                } else {
                    ""
                };
                let body = format!(
                    "let s = new Stack<{ty}>(); println(s.pop().is_none()); s.push({value}); println(s.len()); {gc} let value = s.pop().unwrap(); {read} println(s.len());"
                );
                let consumer =
                    format!("import stk::Stack; {declaration} pub fn exercise() {{ {body} }}");
                let direct = format!("{consumer} fn main() {{ exercise(); }}");
                let (output, ok) = if intermediate {
                    compile_temp_project_and_run(
                        &[
                            ("stk.wi", ENUM_STACK),
                            ("mid.wi", &format!("module mid; {consumer}")),
                            ("main.wi", "import mid::exercise; fn main() { exercise(); }"),
                        ],
                        "main.wi",
                    )
                } else {
                    compile_temp_project_and_run(
                        &[("stk.wi", ENUM_STACK), ("main.wi", &direct)],
                        "main.wi",
                    )
                };
                assert!(
                    ok,
                    "{ty}, intermediate={intermediate}, collect={collect}: {output}"
                );
                assert_eq!(output, format!("true\n1\n{expected}0\n"));
            }
        }
    }
}

#[test]
fn imported_enum_stack_diagnostics_use_source_types() {
    for (provider, body) in [
        (
            ENUM_STACK.to_owned(),
            "let s = new Stack<Op>(); s.push(Other::A(1));",
        ),
        (
            ENUM_STACK.to_owned(),
            "let s = new Stack<Op>(); let value: Other = s.pop().unwrap();",
        ),
        (
            ENUM_STACK.replace("self.items.push(value)", "self.items.push(1)"),
            "let s = new Stack<Op>(); s.push(Op::A(1));",
        ),
        (
            ENUM_STACK.replace("Some(self.items.pop())", "Some(1)"),
            "let s = new Stack<Op>(); s.pop();",
        ),
        (
            ENUM_STACK.replace("Some(self.items.pop())", "self.items.pop()"),
            "let s = new Stack<Op>(); s.pop();",
        ),
    ] {
        let source = format!(
            "import stk::Stack; enum Op {{ A(i64), B }} enum Other {{ A(i64), B }} fn main() {{ {body} }}"
        );
        let error = compile_temp_project_error_stderr(
            &[("stk.wi", &provider), ("main.wi", &source)],
            "main.wi",
        );
        assert!(error.contains("error[E0201]"), "{error}");
        assert!(!error.contains("$type"), "{error}");
    }
}

#[test]
fn imported_enum_stack_repeated_calls_share_specialization() {
    for count in [1, 16, 64] {
        let calls = "s.push(Op::A(1));".repeat(count);
        let source = format!(
            "import stk::Stack; enum Op {{ A(i64), B }} fn main() {{ let s = new Stack<Op>(); {calls} println(s.len()); }}"
        );
        let project = TestProject::new(
            "enum_stack_reuse",
            &[("stk.wi", ENUM_STACK), ("main.wi", &source)],
        );
        let compiled = project.compile_with_env("main.wi", &[("WILLOW_KEEP_OBJECT", "1")]);
        assert!(
            compiled.status.success(),
            "{}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        let symbols = project.defined_object_symbols();
        let pushes: Vec<_> = symbols
            .iter()
            .filter(|symbol| symbol.contains("Stack$mono$") && symbol.ends_with(".push"))
            .collect();
        assert_eq!(pushes.len(), 1, "{symbols:#?}");
        let result = project.run();
        assert!(result.status.success());
        assert_eq!(
            String::from_utf8_lossy(&result.stdout),
            format!("{count}\n")
        );
        println!("push_calls={count} stack_push_definitions={}", pushes.len());
    }
}

#[test]
fn imported_enum_stack_provider_namesake_keeps_caller_identity() {
    let provider = format!("{ENUM_STACK} enum Op {{ A(String), B }}");
    let (output, ok) = compile_temp_project_and_run(
        &[
            ("stk.wi", &provider),
            (
                "main.wi",
                "import stk::Stack as Store; enum Op { A(i64), B } fn main() { let s = new Store<Op>(); s.push(Op::A(91)); match s.pop().unwrap() { Op::A(n) => println(n), Op::B => println(0), } }",
            ),
        ],
        "main.wi",
    );
    assert!(ok, "{output}");
    assert_eq!(output, "91\n");
}

#[test]
fn imported_enum_stack_direct_and_intermediate_print_one() {
    for intermediate in [false, true] {
        let consumer = "import stk::Stack; pub enum Op { A(i64), B } pub fn make() -> i64 { let s = new Stack<Op>(); s.push(Op::A(1)); return s.len(); }";
        let direct = format!("{consumer} fn main() {{ println(make()); }}");
        let mid = format!("module mid; {consumer}");
        let entry = if intermediate {
            "import mid::make; fn main() { println(make()); }"
        } else {
            &direct
        };
        let (output, ok) = compile_temp_project_and_run(
            &[("stk.wi", ENUM_STACK), ("mid.wi", &mid), ("main.wi", entry)],
            "main.wi",
        );
        assert!(ok, "{output}");
        assert_eq!(output, "1\n");
    }
}

#[test]
fn imported_enum_stack_distinct_module_enums_are_rejected() {
    let error = compile_temp_project_error_stderr(
        &[
            ("stk.wi", ENUM_STACK),
            ("left.wi", "module left; pub enum Op { A(i64), B }"),
            ("right.wi", "module right; pub enum Op { A(i64), B }"),
            (
                "main.wi",
                "import stk::Stack; import left::Op; import right::Op as Other; fn main() { let s = new Stack<Op>(); s.push(Other::A(1)); }",
            ),
        ],
        "main.wi",
    );
    assert!(error.contains("error[E0201]"), "{error}");
    assert!(
        error.contains("left::Op") && error.contains("right::Op"),
        "{error}"
    );
    assert!(!error.contains("$type"), "{error}");
}

#[test]
fn imported_enum_stack_reference_diagnostic_uses_source_types() {
    let provider = ENUM_STACK.replace("self.items.push(value)", "self.items.push(&value)");
    let error = compile_temp_project_error_stderr(
        &[
            ("stk.wi", &provider),
            (
                "main.wi",
                "import stk::Stack; enum Op { A(i64), B } fn main() { let s = new Stack<Op>(); s.push(Op::A(1)); }",
            ),
        ],
        "main.wi",
    );
    assert!(error.contains("error[E1702]"), "{error}");
    assert!(!error.contains("$type"), "{error}");
    assert!(
        error.contains("parameter expects `Op`, not `& Op`"),
        "{error}"
    );
}

#[test]
fn imported_enum_stack_condition_diagnostics_use_source_types() {
    for (body, code) in [
        ("if value { self.items.push(value); }", "E0201"),
        ("while value { self.items.push(value); }", "E0201"),
        ("let n = value ? 1 : 2; self.items.push(value);", "E0201"),
        (
            "let n: i64 = value ? 1 : 2; self.items.push(value);",
            "E0201",
        ),
    ] {
        let provider = ENUM_STACK.replace("self.items.push(value);", body);
        for intermediate in [false, true] {
            let consumer = "import stk::Stack; pub enum Op { A(i64), B } pub fn exercise() { let s = new Stack<Op>(); s.push(Op::A(1)); }";
            let direct = format!("{consumer} fn main() {{ exercise(); }}");
            let mid = format!("module mid; {consumer}");
            let entry = if intermediate {
                "import mid::exercise; fn main() { exercise(); }"
            } else {
                &direct
            };
            let error = compile_temp_project_error_stderr(
                &[("stk.wi", &provider), ("mid.wi", &mid), ("main.wi", entry)],
                "main.wi",
            );
            assert!(error.contains(&format!("error[{code}]")), "{body}: {error}");
            assert!(!error.contains("$type"), "{body}: {error}");
            let name = if intermediate { "mid::Op" } else { "Op" };
            assert!(
                error.contains(&format!("condition must be `bool`, found `{name}`")),
                "{body}: {error}"
            );
            assert!(
                error.contains(&format!("expected `bool`, found `{name}`")),
                "{body}: {error}"
            );
        }
    }
}

#[test]
fn imported_enum_stack_expression_diagnostics_use_source_types() {
    for (body, code, label) in [
        ("let n = -value;", "E0202", "requires `i64` or `f64`, found"),
        (
            "let n = !value;",
            "E0202",
            "requires `bool` or an integer, found",
        ),
        ("let mut x = value; x = 1;", "E0201", "expected"),
        ("let x = true ? value : 1;", "E0201", "this branch has type"),
        (
            "let x: i64 = true ? value : 1;",
            "E0201",
            "this branch has type",
        ),
    ] {
        let provider = ENUM_STACK.replace("self.items.push(value);", body);
        for intermediate in [false, true] {
            let consumer = "import stk::Stack; pub enum Op { A(i64), B } pub fn exercise() { let s = new Stack<Op>(); s.push(Op::A(1)); }";
            let direct = format!("{consumer} fn main() {{ exercise(); }}");
            let mid = format!("module mid; {consumer}");
            let entry = if intermediate {
                "import mid::exercise; fn main() { exercise(); }"
            } else {
                &direct
            };
            let error = compile_temp_project_error_stderr(
                &[("stk.wi", &provider), ("mid.wi", &mid), ("main.wi", entry)],
                "main.wi",
            );
            assert!(error.contains(&format!("error[{code}]")), "{body}: {error}");
            assert!(!error.contains("$type"), "{body}: {error}");
            let name = if intermediate { "mid::Op" } else { "Op" };
            assert!(
                error.contains(&format!("{label} `{name}`")),
                "{body}: {error}"
            );
        }
    }
}

#[test]
fn imported_enum_stack_neighboring_diagnostics_use_source_types() {
    for body in [
        "let n = value + 1;",
        "let n = value * 1;",
        "let n = value && true;",
        "let n = value < 1;",
        "let n = value == 1;",
        "let n = \"text\" + value;",
        "self.items = value;",
        "let n = self.items[value];",
        "self.items[value] = value;",
        "self.items[0] = 1;",
        "let n = value[0];",
        "let n = [value, 1];",
        "for x in value {}",
        "let n = value..1;",
        "println(value);",
        "value.missing();",
        "let n = value.missing;",
        "let option: Option<T> = Some(value); let n = option.unwrap_or(1);",
        "let n = match true { true if value => 1, _ => 2 };",
        "let n = match true { true => value, false => 1 };",
    ] {
        let provider = ENUM_STACK.replace("self.items.push(value);", body);
        for intermediate in [false, true] {
            let consumer = "import stk::Stack; pub enum Op { A(i64), B } pub fn exercise() { let s = new Stack<Op>(); s.push(Op::A(1)); }";
            let direct = format!("{consumer} fn main() {{ exercise(); }}");
            let mid = format!("module mid; {consumer}");
            let entry = if intermediate {
                "import mid::exercise; fn main() { exercise(); }"
            } else {
                &direct
            };
            let error = compile_temp_project_error_stderr(
                &[("stk.wi", &provider), ("mid.wi", &mid), ("main.wi", entry)],
                "main.wi",
            );
            assert!(error.contains("error["), "{body}: {error}");
            assert!(!error.contains("$type"), "{body}: {error}");
            let name = if intermediate { "mid::Op" } else { "Op" };
            // Unknown members can be rejected while checking the template,
            // before any concrete method is requested.
            assert!(
                error.contains(name) || error.contains("`T`"),
                "{body}: {error}"
            );
        }
    }
}
