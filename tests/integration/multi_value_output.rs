//! Output perspectives: zero/one/many values; print vs println; each signed and
//! unsigned width, char, bool, float boundaries, Unicode/spaces/empty String;
//! arrays, maps, record display; aliases/qualified/prelude names; nested calls,
//! evaluation order, lambdas, await, spawned output, synchronized concurrency;
//! GC stress, cache reuse, rejection spans, effects, and generated call counts.
use super::support::*;

fn runs(source: &str, expected: &str) {
    let (out, ok) = compile_and_run(source);
    assert!(ok, "{out}");
    assert_eq!(out, expected);
}

#[test]
fn multi_output_scalar_types_and_spacing() {
    let source = r#"
import std::io::{print, println};
fn main() {
    print(); println(); println(42);
    print("a", 2, true); println("b", false, 2.0);
    println("", "two words", "日本語", "");
    let a: i8 = -128; let b: i16 = -32768; let c: i32 = -2147483648;
    let d: i64 = -9223372036854775808;
    let e: u8 = 255; let f: u16 = 65535; let g: u32 = 4294967295;
    let h: u64 = 18446744073709551615; let ch: char = '界';
    println(a, b, c, d, e, f, g, h, ch);
    println(0.0, -0.0, 2.0, 1.25, 0.000001, 1e21, 5e-324);
    println(1.0 / 0.0, -1.0 / 0.0, 0.0 / 0.0);
}
"#;
    let expected = "\n42\na 2 trueb false 2.0\n two words 日本語 \n-128 -32768 -2147483648 -9223372036854775808 255 65535 4294967295 18446744073709551615 界\n0.0 -0.0 2.0 1.25 0.000001 1e21 5e-324\nInfinity -Infinity NaN\n";
    runs(source, expected);
    let (out, ok) = compile_and_run_release(source);
    assert!(ok, "{out}");
    assert_eq!(out, expected);
}

#[test]
fn multi_output_names_and_single_argument_compatibility() {
    for (imports, print, println) in [
        ("", "print", "println"),
        ("", "std::io::print", "std::io::println"),
        ("import std::io;", "io::print", "io::println"),
        ("import std::io as out;", "out::print", "out::println"),
        (
            "import std::io::print as write; import std::io::println as line;",
            "write",
            "line",
        ),
        (
            "import std::io::print as println; import std::io::println as print;",
            "println",
            "print",
        ),
    ] {
        runs(
            &format!(
                "{imports} fn main() {{ {print}(); {println}(); {print}(2.0); {println}(true); {print}(1, 2); {println}(3, 4); }}"
            ),
            "\n2.0true\n1 23 4\n",
        );
    }
}

#[test]
fn multi_output_composites_and_cache() {
    let source = r#"
import std::collections::{Array, Map};
class Record { pub n: i64; pub fn to_string(self) -> String { return "record:" + self.n.to_string(); } }
fn main() {
    let a = [1, 2]; let m: Map<String, i64> = Map::new(); m.insert("a", 3);
    println(a, m, new Record(4));
    println(["a b", "c"], [true, false], [2.0, -0.0]);
}
"#;
    let expected = "[1, 2] {\"a\": 3} record:4\n[\"a b\", \"c\"] [true, false] [2.0, -0.0]\n";
    let project = TestProject::new("multi_output_cache", &[("main.wi", source)]);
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

#[test]
fn multi_output_evaluation_lambdas_await_and_gc() {
    let source = r#"
fn value(n: i64) -> i64 { println("arg", n); return n; }
fn text(n: i64) -> String { yield(); return "awaited" + n.to_string(); }
fn increment(n: &mut i64) -> i64 { n = n + 1; return n; }
fn main() {
    println(value(1), value(2), value(3));
    let show = |n: i64| { println("lambda", n, true); }; show(4);
    println(text(0), (spawn text(1)).join(), "after", (spawn text(2)).join());
    let mut n = 0; println(n, increment(&mut n), n);
    let task = spawn println("task", 5, false); task.join();
    println("done");
}
"#;
    let expected = "arg 1\narg 2\narg 3\n1 2 3\nlambda 4 true\nawaited0 awaited1 after awaited2\n0 1 1\ntask 5 false\ndone\n";
    let (out, ok) = compile_and_run_gc_stress(source);
    assert!(ok, "{out}");
    assert_eq!(out, expected);
}

#[test]
fn multi_output_concurrent_lines_are_atomic() {
    let source = r#"
fn worker(id: i64, ready: &mut Channel<i64>, gate: &mut Channel<i64>) {
    ready.send(id); gate.recv();
    let mut n = 0;
    while n < 40 { println("begin", id, n, true, 2.0, "end"); n = n + 1; }
}
fn main() {
    let ready = Channel<i64>::new(); let gate = Channel<i64>::new();
    let a = spawn (|| { let mut local_channel1 = ready; let mut local_channel2 = gate; worker(0, &mut local_channel1, &mut local_channel2) })(); let b = spawn (|| { let mut local_channel1 = ready; let mut local_channel2 = gate; worker(1, &mut local_channel1, &mut local_channel2) })();
    let c = spawn (|| { let mut local_channel1 = ready; let mut local_channel2 = gate; worker(2, &mut local_channel1, &mut local_channel2) })(); let d = spawn (|| { let mut local_channel1 = ready; let mut local_channel2 = gate; worker(3, &mut local_channel1, &mut local_channel2) })();
    ready.recv(); ready.recv(); ready.recv(); ready.recv();
    gate.send(1); gate.send(1); gate.send(1); gate.send(1);
    a.join(); b.join(); c.join(); d.join();
}
"#;
    let (out, ok) = compile_and_run_with_env(source, &[("WILLOW_WORKERS", "4")]);
    assert!(ok, "{out}");
    let mut lines: Vec<_> = out.lines().map(str::to_owned).collect();
    lines.sort();
    let mut expected: Vec<_> = (0..4)
        .flat_map(|id| (0..40).map(move |n| format!("begin {id} {n} true 2.0 end")))
        .collect();
    expected.sort();
    assert_eq!(lines, expected);
}

#[test]
fn multi_output_generated_calls_scale_without_scalar_strings() {
    for count in [2, 8, 32, 128] {
        let values = (0..count)
            .map(|n| match n % 3 {
                0 => "42",
                1 => "2.0",
                _ => "true",
            })
            .collect::<Vec<_>>()
            .join(", ");
        for output in ["println", "eprintln"] {
            let targets = compile_and_collect_relocation_targets_all(
                &format!("fn main() {{ {output}({values}); }}"),
                &[],
            );
            assert_eq!(
                targets
                    .iter()
                    .filter(|s| s.contains("willow_print_values"))
                    .count(),
                1
            );
            assert!(
                !targets
                    .iter()
                    .any(|s| s.contains("to_string") || s.contains("string_concat")),
                "{targets:?}"
            );
            eprintln!("stream={output} arguments={count} output_calls=1 scalar_string_calls=0");
        }
    }
}

#[test]
fn multi_output_runnable_example() {
    runs(
        include_str!("../../example/print_and_println.wi"),
        "1230\n42\ntrue\nfalsetrue\nx = 7 true 2.0\njoined values\n\n",
    );
}

#[test]
fn multi_output_display_dispatch_and_failure_before_output() {
    runs(
        r#"
interface Display { fn to_string(self) -> String; }
open class Base implements Display { pub open fn to_string(self) -> String { return "base"; } }
class Child extends Base { pub override fn to_string(self) -> String { return "child"; } }
class Bad { pub fn to_string(self) -> String { panic("display"); } }
fn show(value: Display) { println("display", value, "done"); }
fn failed() { defer { match recover() { Some(_) => println("recovered"), None => {} } } println("must not appear", new Bad()); }
fn main() { show(new Child()); failed(); }
"#,
        "display child done\nrecovered\n",
    );
}

#[test]
fn multi_output_nondisplayable_arguments_and_constructor_recovery() {
    assert_compile_error_contains(
        "class Missing {} fn main() { println(1, new Missing(), false); }",
        &["E1402", "cannot println"],
    );
    assert_compile_error_contains(
        "class Bad { pub fn to_string(self) -> i64 { return 1; } } fn main() { println(1, new Bad(), false); }",
        &["E1402", "cannot println"],
    );
    assert_compile_error_contains(
        "class Bad { pub fn to_string(self) -> String { panic(\"display\"); } } class C { pub x: i64; pub init(self) { let bad = new Bad(); defer { recover(); } println(1, bad); self.x = 1; } } fn main() {}",
        &["E0842", "not initialized"],
    );
}

#[test]
fn multi_output_stderr_and_inferred_array_streams() {
    for (name, source, stdout, stderr) in [
        (
            "report",
            include_str!("../../example/fresh_container_readers.wi"),
            "{\"/\": 1, \"/a\": 1}\n",
            "{\"/\": 1, \"/a\": 1}\n",
        ),
        (
            "qualified_collections",
            r#"
            import std::collections as c;
            fn show(a:c::Array) { eprintln(a[0]+1); }
            fn relay(ms:c::Array) { show(ms[0].get(1).unwrap()); }
            fn main() {
                let m=c::Map<i64,c::Array<i64>>::new();
                m.insert(1,[40]);
                relay([m]);
                show([m.len()]);
            }
            "#,
            "",
            "41\n2\n",
        ),
        (
            "streams",
            r#"
            import std::io::eprintln as warn;
            import std::io as console;
            import std::collections::Array;
            fn numeric(xs: Array) { eprintln(xs[0] + 1); }
            fn flags(xs: Array) { warn(xs[0], "日本語"); }
            fn main() {
                print("out"); eprintln(); numeric([6]); flags([true]);
                std::io::eprintln("err"); console::eprintln(2.5);
                let t=spawn eprintln("child"); t.join();
                println("put");
            }
        "#,
            "output\n",
            "\n7\ntrue 日本語\nerr\n2.5\nchild\n",
        ),
        (
            "failed_stderr",
            r#"class Bad {pub fn to_string(self)->String{panic("display");}}
            fn failed(){defer {match recover(){Some(_)=>eprintln("recovered"),None=>{}}} eprintln("incomplete",new Bad());}
            fn main(){failed();}"#,
            "",
            "recovered\n",
        ),
        (
            "shadow",
            r#"fn eprintln(n:i64) { println(n); } fn main(){ eprintln(5); }"#,
            "5\n",
            "",
        ),
    ] {
        let project = TestProject::new(name, &[("main.wi", source)]);
        let build = project.compile("main.wi");
        assert!(
            build.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&build.stderr)
        );
        let output = project.run();
        assert!(output.status.success(), "{name}: {output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), stdout, "{name}");
        assert_eq!(String::from_utf8_lossy(&output.stderr), stderr, "{name}");
    }
}
