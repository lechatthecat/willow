//! Qualified paths, aliases, and ordinary function-value calling conventions.
use super::support::*;

#[test]
fn std_function_values_qualified_and_alias_calls_run() {
    let (out, ok) = compile_and_run(
        r#"
import std::env as environment;
import std::text as letters;
fn apply(f: fn(i64) -> String, n: i64) -> String { f(n) }
fn main() {
    println(std::env::arg(0).is_none());
    println(environment::arg(0).is_none());
    let direct = std::text::from_scalar;
    let alias = letters::from_scalar;
    println(direct(65));
    println(apply(alias, 66));
    println((spawn alias(67)).join());
    println((spawn std::text::from_scalar(68)).join());
    println((spawn letters::from_scalar(69)).join());
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "true\ntrue\nA\nB\nC\nD\nE\n");
}

#[test]
fn std_function_values_example_runs() {
    let (out, ok) = compile_and_run(include_str!("../../example/std_function_values.wi"));
    assert!(ok, "{out}");
    assert_eq!(out, "true\nA\nB\nfalse\n");
}

#[test]
fn std_function_values_every_export_has_native_entries() {
    let mut source = String::from("fn main() {\n");
    for module in willow_compiler::stdlib_schema::FUNCTION_MODULES {
        for item in willow_compiler::stdlib_schema::module(module)
            .unwrap()
            .items
        {
            if matches!(
                item.kind,
                willow_compiler::stdlib_schema::StdItemKind::Function { .. }
            ) {
                source.push_str(&format!(
                    "let {module}_{} = std::{module}::{};\n",
                    item.name, item.name
                ));
            }
        }
    }
    source.push_str("println(42); }");
    let (out, ok) = compile_and_run(&source);
    assert!(ok, "{out}");
    assert_eq!(out, "42\n");
}

const CALLBACKS: &str = r#"
import std::collections::Array;
import std::collections::FrozenArray;
fn text(f: fn(i64) -> String) -> String { f(68) }
fn flag(f: fn(String) -> bool, s: String) -> bool { f(s) }
fn clock(f: fn() -> i64) -> bool { f() >= 0 }
fn argument(f: fn(i64) -> Option<String>) -> bool { f(-1).is_none() }
fn arrays(f: fn() -> Array<String>) -> i64 { f().len() }
fn names(f: fn(String) -> Option<String>) -> String { f("a.txt").unwrap() }
fn join_path(f: fn(String, String) -> String) -> String { f("", "b") }
fn future(f: fn(String) -> Task<bool>) -> bool { f("/willow-absent-std-function-values").join() }
fn main() {
    println(text(std::text::from_scalar));
    println(flag(std::path::is_absolute, "relative"));
    println(flag(std::fs::exists, "/willow-absent-std-function-values"));
    println(clock(std::time::now_ns));
    println(argument(std::env::arg));
    println(arrays(std::env::args));
    println(names(std::path::file_name));
    println(join_path(std::path::join));
    println(future(std::fs::exists_async));
    let mapping = std::parallel::map;
    let mapped = mapping([1, 2, 3].freeze(), |n: i64| n + 1).join();
    println(mapped[2]);
}
"#;

#[test]
fn std_function_values_indirect_abi_debug_release_and_gc() {
    for run in [
        compile_and_run,
        compile_and_run_release,
        compile_and_run_gc_stress_all,
    ] {
        let (out, ok) = run(CALLBACKS);
        assert!(ok, "{out}");
        assert_eq!(out, "D\nfalse\nfalse\ntrue\ntrue\n0\na.txt\nb\nfalse\n4\n");
    }
}

#[test]
fn std_function_values_user_shadow_and_cross_unit_aliases() {
    let (out, ok) = compile_temp_project_and_run(
        &[
            ("text.wi", "pub fn from_scalar(n: i64) -> i64 { n + 1 }"),
            (
                "first.wi",
                "import std::text as letters; pub fn value() -> fn(i64) -> String { letters::from_scalar }",
            ),
            (
                "second.wi",
                "pub fn value() -> fn(i64) -> String { std::text::from_scalar }",
            ),
            (
                "main.wi",
                r#"import text; import first; import second;
            fn main() { let user = text::from_scalar; let a = first::value(); let b = second::value();
                println(user(40)); println(a(65)); println(b(66)); println(std::text::from_scalar(67)); }"#,
            ),
        ],
        "main.wi",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "41\nA\nB\nC\n");
}

#[test]
fn std_function_values_network_result_and_filesystem_roundtrip() {
    let (out, ok) = compile_and_run(
        r#"
        import std::net::TcpListener;
        fn listener(f: fn(String) -> Result<TcpListener, IoError>) -> TcpListener { f("127.0.0.1:0").unwrap() }
        fn main() {
            let socket = listener(std::net::bind);
            let address = std::net::local_addr;
            println(address(socket).is_ok());
            let temporary = std::fs::temp_path;
            let path = temporary("std-values");
            let write = std::fs::write_string;
            let read = std::fs::read_to_string;
            let present = std::fs::exists;
            let remove = std::fs::remove_file;
            println(write(path, "value").is_ok());
            println(present(path));
            println(read(path).unwrap());
            println(remove(path).is_ok());
            println(present(path));
        }
    "#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "true\ntrue\ntrue\nvalue\ntrue\nfalse\n");
}

#[test]
fn std_function_values_mutable_selection_and_storage() {
    let (out, ok) = compile_and_run(
        r#"
        import std::collections::Array;
        fn choose(flag: bool) -> fn(String) -> Option<String> {
            let mut f = std::path::file_name;
            if flag { f = std::path::extension; }
            f
        }
        class Holder { pub callback: fn(i64) -> String; }
        fn main() {
            let f = choose(true);
            println(f("a.txt").unwrap());
            let functions = [std::text::from_scalar, std::text::from_scalar];
            let g = functions[1]; println(g(69));
            let holder = new Holder(std::text::from_scalar);
            let callback = holder.callback; println(callback(70));
            let captured = std::text::from_scalar;
            let closure = || captured(71); println(closure());
        }
    "#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "txt\nE\nF\nG\n");
}

#[test]
fn std_function_values_signature_and_effect_diagnostics() {
    for (name, source, expected) in [
        ("arity", "fn main() { std::env::arg(); }", "E0201"),
        ("argument", "fn main() { std::env::arg(true); }", "E0201"),
        (
            "value_signature",
            "fn main() { let f: fn(String) -> String = std::text::from_scalar; }",
            "E0201",
        ),
        (
            "missing_call",
            "fn main() { std::env::missing(); }",
            "E0350",
        ),
        (
            "missing_value",
            "fn main() { let f = std::env::missing; }",
            "E0350",
        ),
        (
            "direct_io",
            "@effects(no_io) fn f() { std::env::arg(0); } fn main() { f(); }",
            "E2610",
        ),
        (
            "indirect_io",
            "@effects(no_io) fn f() { let g = std::env::arg; g(0); } fn main() { f(); }",
            "E2610",
        ),
        (
            "alias_io",
            "import std::env as environment; @effects(no_io) fn f() { let g = environment::arg; g(0); } fn main() { f(); }",
            "E2610",
        ),
        (
            "indirect_block",
            "@effects(no_block) fn f() { let g = std::fs::exists; g(\"absent\"); } fn main() { f(); }",
            "E2610",
        ),
    ] {
        let project = TestProject::new(name, &[("main.wi", source)]);
        let result = project.check("main.wi");
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(!result.status.success(), "{name}: unexpectedly accepted");
        assert!(stderr.contains(expected), "{name}: {stderr}");
        assert!(!stderr.contains("E1001"), "{name}: {stderr}");
    }
}

#[test]
fn std_function_values_reference_is_not_an_invocation() {
    let project = TestProject::new(
        "std_reference_effect",
        &[(
            "main.wi",
            r#"
        @effects(no_io,no_block) fn reference() { let f = std::fs::exists; }
        fn main() { reference(); }
    "#,
        )],
    );
    let result = project.check("main.wi");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn std_function_values_shadowed_filesystem_function_keeps_user_effects() {
    let project = TestProject::new(
        "std_shadow_effect",
        &[
            (
                "fs.wi",
                "pub fn read_to_string(s: String) -> bool { false }",
            ),
            (
                "main.wi",
                r#"import fs;
            @effects(no_block) fn probe() -> bool { fs::read_to_string("x") }
            fn main() { println(probe()); }"#,
            ),
        ],
    );
    let result = project.check("main.wi");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn std_function_values_item_imports_and_local_shadow() {
    let (out, ok) = compile_and_run(
        r#"
        import std::env::arg as argument;
        import std::text::from_scalar;
        import std::path::is_absolute as absolute;
        import std::text::from_scalar as pow;
        fn apply(f: fn(i64) -> String) -> String { f(65) }
        fn main() {
            println(argument(0).is_none());
            let a = argument; println(a(-1).is_none());
            println(from_scalar(66));
            let aliased_builtin = pow; println(pow(67)); println(aliased_builtin(68));
            println(apply(from_scalar));
            println((spawn from_scalar(72)).join());
            let b = absolute; println(b("relative"));
            let from_scalar = |n: i64| n + 1; println(from_scalar(41));
        }
    "#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "true\ntrue\nB\nC\nD\nA\nH\nfalse\n42\n");
}

#[test]
fn std_function_values_argument_paths_observe_the_same_process_arguments() {
    let (out, ok) = compile_and_run_with_program_args(
        r#"
        import std::env as environment;
        import std::env::arg as argument;
        fn main() {
            println(std::env::arg(0).unwrap());
            println(environment::arg(0).unwrap());
            let f = environment::arg; println(f(0).unwrap());
            println(argument(0).unwrap());
        }
    "#,
        &["payload"],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "payload\npayload\npayload\npayload\n");
}

#[test]
fn std_function_values_spawn_return_shapes() {
    let (out, ok) = compile_and_run(
        r#"
        fn main() {
            let count = spawn std::env::args_len(); println(count.join());
            let arguments = spawn std::env::args(); println(arguments.join().len());
            let flag = spawn std::path::is_absolute("relative"); println(flag.join());
            let argument = spawn std::env::arg(-1); println(argument.join().is_none());
            let pending = spawn std::fs::exists_async("/willow-absent-std-function-values");
            println(pending.join().join());
            let result = spawn std::fs::read_to_string("/willow-absent-std-function-values");
            println(result.join().is_err());
        }
    "#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "0\n0\nfalse\ntrue\nfalse\ntrue\n");
}
