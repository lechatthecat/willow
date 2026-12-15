//! Resolved free builtin identity: every catalog name; zero/one/many arguments;
//! integer/string results; local/parameter/capturing shadows; generic declarations;
//! direct/aliased/qualified/nested imports; methods/static methods; defer recovery;
//! genuine interpolation, panic, waits, join, statistics; debug/release parity.
use super::support::*;
use willow_compiler::semantic::intrinsics::FreeBuiltin;

fn runs(source: &str, expected: &str) {
    let (out, ok) = compile_and_run(source);
    assert!(ok, "{out}");
    assert_eq!(out, expected);
}

#[test]
fn builtin_name_resolution_every_free_name_uses_user_type_and_body() {
    let mut source = String::new();
    let mut calls = String::new();
    // `$`-prefixed names are compiler-internal and not source identifiers.
    let names: Vec<_> = FreeBuiltin::ALL
        .iter()
        .map(|builtin| builtin.name())
        .filter(|name| !name.starts_with('$'))
        .collect();
    for name in &names {
        source.push_str(&format!("fn {name}(x: i64) -> i64 {{ return x + 1; }}\n"));
        calls.push_str(&format!("println({name}(41) + 0);\n"));
    }
    source.push_str(&format!("fn main() {{ {calls} }}"));
    runs(&source, &"42\n".repeat(names.len()));
}

#[test]
fn builtin_name_resolution_original_repros_and_arities() {
    runs(
        "fn format(x: i64) -> i64 { return x + 1; } fn main() { println(format(41)); }",
        "42\n",
    );
    runs(
        "fn panic(a: i64, b: i64) -> i64 { return a + b; } fn main() { println(panic(40, 2)); }",
        "42\n",
    );
    runs(
        r#"fn format(a: String, b: i64) -> i64 { return b + 41; } fn main() { let v = format("x{}", 1); println(v + 0); }"#,
        "42\n",
    );
    runs(
        r#"fn format(a: String, b: i64) -> String { return "user"; } fn main() { println(format("x{}", 1)); }"#,
        "user\n",
    );
    runs(
        "fn format() -> i64 { return 42; } fn panic() -> i64 { return 7; } fn main() { println(format()); println(panic()); }",
        "42\n7\n",
    );
    assert_compile_error_contains(
        "fn format(n: i64) -> i64 { return n; } fn main() { format(); }",
        &["E0201", "takes 1 argument"],
    );
    assert_compile_error_contains(
        "fn panic(a: i64, b: i64) {} fn main() { panic(1); }",
        &["E0201", "takes 2 argument"],
    );
}

#[test]
fn builtin_name_resolution_generics_methods_and_lexical_values() {
    runs(
        r#"
fn format<T>(x: T) -> T { return x; }
fn panic<T>(x: T, y: T) -> T { return y; }
fn recover<T>(x: T) -> T { return x; }
class Printer {
    pub fn format(self, x: i64) -> i64 { return x + 1; }
    pub static fn panic(x: i64) -> i64 { return x + 2; }
    pub fn recover(self) -> i64 { return 3; }
}
fn invoke(recover: fn(i64) -> i64) -> i64 { return recover(40); }
fn main() {
    println(format<i64>(42)); println(panic(1, 42)); println(recover(42));
    println(new Printer().format(41)); println(Printer::panic(40));
    println(new Printer().recover());
    let n = 2;
    let format = |x: i64| x + n;
    let panic = |x: i64| x + n;
    let recover = |x: i64| x + n;
    println(format(40)); println(panic(40)); println(recover(40));
    println(invoke(|x: i64| x + 2));
}
"#,
        "42\n42\n42\n42\n42\n3\n42\n42\n42\n42\n",
    );
}

#[test]
fn builtin_name_resolution_imported_and_nested_module_functions() {
    let (out, ok) = compile_temp_project_and_run(
        &[
            (
                "main.wi",
                r#"import helpers::format; import helpers::panic; import helpers::value as recover; import nested::worker; import native_ops; fn pow(x: i64) -> i64 { return x + 1; } fn powf(x: i64) -> i64 { return x + 2; } fn main() { println(format(41)); println(panic(40, 2)); println(recover(42)); println(worker::run()); println(native_ops::run()); println(pow(41)); println(powf(40)); println(gc_allocated_bytes() >= 0); }"#,
            ),
            (
                "helpers.wi",
                "module helpers; pub fn format(x: i64) -> i64 { return x + 1; } pub fn panic(a: i64, b: i64) -> i64 { return a + b; } pub fn value(n: i64) -> i64 { return n; }",
            ),
            (
                "native_ops.wi",
                r#"module native_ops; pub fn run() -> String { sleep(0); println(pow(2.0, 3.0)); println(powf(2.0, 3.0)); let f = pow; println(f(2.0, 3.0)); println((spawn powf(2.0, 3.0)).join()); return format("native:{}", 42); }"#,
            ),
            (
                "nested/worker.wi",
                "module nested::worker; import helpers::format; pub fn run() -> i64 { return format(41); }",
            ),
        ],
        "main.wi",
    );
    assert!(ok, "{out}");
    assert_eq!(
        out,
        "42\n42\n42\n42\n8.0\n8.0\n8.0\n8.0\nnative:42\n42\n42\ntrue\n"
    );
}

#[test]
fn builtin_name_resolution_shadowed_recover_has_no_recovery_capability() {
    runs(
        r#"fn recover() { println("user"); } fn run() -> i64 { defer recover(); return 42; } fn main() { println(run()); }"#,
        "user\n42\n",
    );
    runs(
        r#"fn run() -> i64 { defer { let recover = || { println("local"); }; recover(); } return 42; } fn main() { println(run()); }"#,
        "local\n42\n",
    );
    runs(
        r#"fn recover() {} class C { x: i64; pub init(self) { defer recover(); self.x = 42; } pub fn value(self) -> i64 { return self.x; } } fn main() { println(new C().value()); }"#,
        "42\n",
    );
}

#[test]
fn builtin_name_resolution_genuine_builtins_and_example() {
    let source = include_str!("../../example/builtin_name_resolution.wi");
    runs(source, "user:42\nbuiltin:42\nrecovered:message 42\n42\n");
    let (out, ok) = compile_and_run_release(source);
    assert!(ok, "{out}");
    assert_eq!(out, "user:42\nbuiltin:42\nrecovered:message 42\n42\n");
}

#[test]
fn builtin_name_resolution_spawn_preserves_builtin_identity_and_parent_evaluation() {
    runs(
        r#"
fn argument() -> i64 { println("argument"); return 42; }
fn main() {
    let formatted = spawn format("value:{}", argument());
    println(formatted.join());
    (spawn sleep(0)).join();
    (spawn yield()).join();
    (spawn gc_collect()).join();
    let recovered = spawn recover();
    match recovered.join() { Some(_) => println("unexpected"), None => println("none") }
    println((spawn pow(2.0, 3.0)).join());
}
"#,
        "argument\nvalue:42\nnone\n8.0\n",
    );
}

#[test]
fn builtin_name_resolution_output_prelude_keeps_ordinary_shadowing() {
    runs(
        r#"fn print(n: i64) -> i64 { return n + 1; } fn println(n: i64) -> i64 { return n + 2; } fn main() { std::io::println(print(41)); std::io::println(println(40)); }"#,
        "42\n42\n",
    );
}

#[test]
fn output_identity_example_debug_and_release() {
    let source = include_str!("../../example/output_identity.wi");
    let expected = "text:hello\n4243\n2.53.5\ntruefalse\n\n日本語!\n1844674407370955161518446744073709551615\nλ!\n255255\n9\nargument:78\ndone\n";
    runs(source, expected);
    let (out, ok) = compile_and_run_release(source);
    assert!(ok, "{out}");
    assert_eq!(out, expected);
}

#[test]
fn output_identity_methods_generics_and_callbacks_remain_user_calls() {
    runs(
        r#"
fn print<T>(x: T) -> T { return x; }
fn println(x: i64) -> i64 { return x + 1; }
fn apply(println: fn(i64) -> i64) -> i64 { return println(40); }
class Printer {
    pub fn print(self, x: i64) -> i64 { return x + 2; }
    pub static fn println(x: i64) -> i64 { return x + 3; }
}
fn main() {
    std::io::println(print(42));
    std::io::println(println(41));
    std::io::println(new Printer().print(40));
    std::io::println(Printer::println(39));
    let extra = 2;
    let println = |n: i64| n + extra;
    std::io::println(apply(println));
}
"#,
        "42\n42\n42\n42\n42\n",
    );
}

#[test]
fn output_identity_mixed_runtime_calls_scale_linearly() {
    for count in [1, 8, 64, 256] {
        let source = format!(
            "import std::io::print as println; import std::io::println as print; fn main() {{ {} }}",
            "println(2.0); print(3.0);".repeat(count)
        );
        let targets = compile_and_collect_relocation_targets_all(&source, &[]);
        for symbol in ["willow_print_f64", "willow_println_f64"] {
            let actual = targets.iter().filter(|name| name.contains(symbol)).count();
            assert_eq!(actual, count, "{symbol}");
            eprintln!("pairs={count} {symbol} calls={actual}");
        }
    }
}

#[test]
fn output_identity_imported_calls_survive_cache_and_alias_changes() {
    let project = TestProject::new(
        "output_identity",
        &[
            ("main.wi", "import worker; fn main() { worker::run(); }"),
            (
                "worker.wi",
                "import std::io::print as line; pub fn run() { line(1); line(2); }",
            ),
        ],
    );
    for (import, expected) in [("print", "12"), ("println", "1\n2\n"), ("print", "12")] {
        project.write_file(
            "worker.wi",
            &format!("import std::io::{import} as line; pub fn run() {{ line(1); line(2); }}"),
        );
        for _ in 0..2 {
            let build = project.compile("main.wi");
            assert!(
                build.status.success(),
                "{}",
                String::from_utf8_lossy(&build.stderr)
            );
            let out = project.run();
            assert!(out.status.success(), "{out:?}");
            assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
        }
    }
}

#[test]
fn builtin_constructor_catalog_example_debug_and_release() {
    let source = include_str!("../../example/builtin_constructors.wi");
    let expected = "11\nchannel\nbounded\nmutex\nrwlock\ncell\nrwcell\n42\ntrue\nfalse\nfalse\n7\n";
    runs(source, expected);
    let (out, ok) = compile_and_run_release(source);
    assert!(ok, "{out}");
    assert_eq!(out, expected);
}
