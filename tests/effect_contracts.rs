#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

//! End-to-end contract checks through the compiler driver, including cache reuse.
use std::{fs, path::PathBuf, process::Command};

struct Fixture(PathBuf);
impl Fixture {
    fn new(source: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "willow-effect-contracts-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("main.wi"), source).unwrap();
        fs::write(root.join("native.rs"), "pub fn foreign() {}\n").unwrap();
        Self(root)
    }
    fn command(&self, command: &str) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(&self.0)
            .args([command, "main.wi"])
            .output()
            .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn purity_driver_try_propagation() {
    for (declarations, params, args, result, body, main, output_line) in [
        (
            "",
            "x:Option<i64>",
            "x",
            "Option<i64>",
            "let n = x?; return x;",
            "f(None);",
            None,
        ),
        (
            "class Dest {} class Source implements Into<Dest> { pub dest:Dest; pub fn into(self)->Dest { println(97); return self.dest; } }",
            "x:Result<i64,Source>, y:Result<i64,Dest>",
            "x,y",
            "Result<i64,Dest>",
            "let n = x?; return y;",
            "f(Err(new Source(new Dest())), Ok(7));",
            Some("97"),
        ),
    ] {
        for transitive in [false, true] {
            let functions = if transitive {
                format!(
                    "@pure fn f({params})->{result} {{ return helper({args}); }} fn helper({params})->{result} {{ {body} }}"
                )
            } else {
                format!("@pure fn f({params})->{result} {{ {body} }}")
            };
            let source = format!("{declarations} {functions} fn main() {{ {main} }}");
            let fixture = Fixture::new(&source);
            for command in ["check", "build", "check"] {
                let output = fixture.command(command);
                let text = String::from_utf8_lossy(&output.stderr);
                assert!(!output.status.success(), "{command}: {source}: {text}");
                assert!(text.contains("E2610") && text.contains("UNKNOWN"), "{text}");
                if transitive {
                    assert!(text.contains("f -> helper"), "{text}");
                }
            }
            fs::write(fixture.0.join("main.wi"), source.replace("@pure ", "")).unwrap();
            for command in ["check", "run"] {
                let output = fixture.command(command);
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                if command == "run"
                    && let Some(line) = output_line
                {
                    assert!(
                        String::from_utf8_lossy(&output.stdout)
                            .lines()
                            .any(|s| s == line),
                        "{:?}",
                        output
                    );
                }
            }
        }
    }
}

#[test]
fn purity_driver_string_and_enum_allocations() {
    for (declarations, result, body) in [
        ("", "String", "return a + b;"),
        (
            "enum Pair { Values(i64,i64) }",
            "Pair",
            "return Pair::Values(1,2);",
        ),
        (
            "enum Pair { Values(i64,i64) }",
            "Pair",
            "return Values(1,2);",
        ),
    ] {
        for transitive in [false, true] {
            let functions = if transitive {
                format!(
                    "@pure fn f(a:String,b:String)->{result} {{ return helper(a,b); }} fn helper(a:String,b:String)->{result} {{ {body} }}"
                )
            } else {
                format!("@pure fn f(a:String,b:String)->{result} {{ {body} }}")
            };
            let source = format!("{declarations} {functions} fn main() {{}}");
            let fixture = Fixture::new(&source);
            for command in ["check", "build", "check"] {
                let output = fixture.command(command);
                let text = String::from_utf8_lossy(&output.stderr);
                assert!(!output.status.success(), "{command}: {source}: {text}");
                assert!(text.contains("E2610") && text.contains("UNKNOWN"), "{text}");
                if transitive {
                    assert!(text.contains("f -> helper"), "{text}");
                }
            }
            fs::write(fixture.0.join("main.wi"), source.replace("@pure ", "")).unwrap();
            for command in ["check", "build"] {
                let output = fixture.command(command);
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
    }
}

#[test]
fn purity_driver_closure_allocation() {
    for (body, accepted) in [
        ("let g = || x;", false),
        // One function type: an annotation does not make an empty capture allocate.
        ("let g: fn() -> i64 = || 1;", true),
        ("let g = || 1;", true),
        ("let g: fn() -> i64 = || { println(1); return 1; };", true),
    ] {
        for transitive in [false, true] {
            let functions = if transitive {
                format!("@pure fn f(x:i64) {{ helper(x); }} fn helper(x:i64) {{ {body} }}")
            } else {
                format!("@pure fn f(x:i64) {{ {body} }}")
            };
            let fixture = Fixture::new(&format!("{functions} fn main() {{}}"));
            for command in ["check", "build", "check"] {
                let output = fixture.command(command);
                let text = String::from_utf8_lossy(&output.stderr);
                assert_eq!(
                    output.status.success(),
                    accepted,
                    "{command}: {functions}: {text}"
                );
                if !accepted {
                    assert!(text.contains("E2610") && text.contains("UNKNOWN"), "{text}");
                    if transitive {
                        assert!(text.contains("f -> helper"), "{text}");
                    }
                }
            }
        }
    }
}

#[test]
fn purity_driver_array_allocation_rejected() {
    for functions in [
        "@pure fn f() { let xs = [1, 2]; }",
        "@pure fn f() { helper(); } fn helper() { let xs = [1, 2]; }",
    ] {
        let fixture = Fixture::new(&format!(
            "import std::collections::Array; {functions} fn main() {{}}"
        ));
        for command in ["check", "build", "check"] {
            let output = fixture.command(command);
            let text = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{command}: {text}");
            assert!(
                text.contains("E2610") && text.contains("UNKNOWN"),
                "{command}: {text}"
            );
            if functions.contains("helper") {
                assert!(text.contains("f -> helper"), "{command}: {text}");
            }
        }
    }
}

#[test]
fn purity_driver_module_revisions() {
    let fixture =
        Fixture::new("import worker; @pure fn f()->i64 { return worker::value(); } fn main() {}");
    for (body, accepted) in [
        ("@pure pub fn value()->i64 { return 7; }", true),
        ("pub fn value()->i64 { println(7); return 7; }", false),
        ("pub fn value()->i64 { return 7; }", true),
    ] {
        fs::write(fixture.0.join("worker.wi"), body).unwrap();
        for _ in 0..2 {
            let output = fixture.command("check");
            let text = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.success(), accepted, "{text}");
            if !accepted {
                assert!(text.contains("E2610"), "{text}");
            }
        }
    }
}

#[test]
fn purity_driver_templates_and_foreign() {
    for (source, accepted, code) in [
        (
            "import std::time; @pure fn f()->i64 { return time::now_ns(); } fn main() {}",
            false,
            "E2610",
        ),
        (
            "@pure fn f()->i64 { return identity(3); } @pure fn identity<T>(x:T)->T { return x; } fn main() {}",
            true,
            "",
        ),
        (
            "@pure fn identity<T>(x:T)->T { return x; } fn main() {}",
            true,
            "",
        ),
        (
            "@pure fn identity<T>(x:T)->T { return x; } fn main() { println(identity(3)); }",
            true,
            "",
        ),
        (
            "@pure fn bad<T>(x:T) { println(1); } fn main() {}",
            false,
            "E2610",
        ),
        (
            "import native::foreign; @pure fn f() { foreign(); } fn main() {}",
            false,
            "E2610",
        ),
        (
            "extern rust { @pure fn foreign(); } fn main() {}",
            false,
            "E0102",
        ),
        (
            "interface I { @pure fn f(self); } class C implements I { pub fn f(self) { println(1); } } fn main() {}",
            false,
            "E2610",
        ),
        ("@pure fn f() { println(1); } fn main() {}", false, "E2610"),
    ] {
        let fixture = Fixture::new(source);
        for command in ["check", "check"] {
            let output = fixture.command(command);
            let text = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.success(), accepted, "{source}: {text}");
            if !accepted {
                assert!(text.contains(code), "{text}");
            }
        }
    }
}

#[test]
fn purity_driver_example_runs() {
    let fixture = Fixture::new(include_str!("../example/pure_functions.wi"));
    let output = fixture.command("run");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|s| s == "30")
    );
}

#[test]
fn effect_contract_check_and_build_reject_and_recheck() {
    let fixture = Fixture::new(
        "fn helper(c: BlockingCell<i64>) { c.get(); } @effects(no_wait) fn guarded(c: BlockingCell<i64>) { helper(c); } fn main() {}",
    );
    for command in ["check", "build", "check"] {
        let out = fixture.command(command);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!out.status.success(), "{command}: {text}");
        for expected in [
            "E2610",
            "no_wait",
            "BlockingCell.get",
            "compiler-proven",
            "guarded",
            "helper",
        ] {
            assert!(
                text.contains(expected),
                "{command}: missing {expected}: {text}"
            );
        }
    }
    fs::write(
        fixture.0.join("main.wi"),
        "@effects(no_wait) fn guarded() -> i64 { return 42; } fn main() { println(guarded()); }",
    )
    .unwrap();
    let out = fixture.command("check");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn effect_contract_generic_template_and_instance() {
    for source in [
        "fn helper<T>(x: T, c: BlockingCell<i64>) { c.get(); } @effects(no_wait) fn f<T>(x: T, c: BlockingCell<i64>) { helper(x, c); } fn main() {}",
        "class C<T> { @effects(no_wait) pub fn f(self, c: BlockingCell<i64>) { c.get(); } } fn main() {}",
        "@effects(no_wait) fn f<T>(x: T, c: BlockingCell<i64>) { c.get(); } fn main() {}",
        "fn helper(c: BlockingCell<i64>) { c.get(); } @effects(no_wait) fn f<T>(x: T, c: BlockingCell<i64>) { helper(c); } fn main() {}",
        "@effects(no_wait) fn f<T>(x: T, c: BlockingCell<i64>) { c.get(); } fn main() { f(1, BlockingCell::new(0)); }",
    ] {
        let fixture = Fixture::new(source);
        let out = fixture.command("check");
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("E2610"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn effect_contract_example_runs() {
    let fixture = Fixture::new(include_str!("../example/effect_contracts.wi"));
    let out = fixture.command("run");
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .any(|line| line == "42")
    );
}

#[test]
fn effect_contract_unannotated_execution_is_unchanged() {
    let source = include_str!("../example/effect_contracts.wi");
    let plain = source
        .lines()
        .filter(|line| {
            !line.starts_with("@effects(") && !line.trim_start().starts_with("@effects(")
        })
        .collect::<Vec<_>>()
        .join("\n");
    let fixture = Fixture::new(&plain);
    let out = fixture.command("run");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .any(|line| line == "42")
    );
}

#[test]
fn effect_contract_mixed_waits_survive_driver_body_queries() {
    for reverse in [false, true] {
        for (contract, root) in [("no_suspend", "sleep"), ("no_block", "BlockingCell.get")] {
            let body = if reverse {
                "sleep(1); c.get();"
            } else {
                "c.get(); sleep(1);"
            };
            let fixture = Fixture::new(&format!(
                "@effects({contract}) fn f(c: BlockingCell<i64>) {{ {body} }} fn main() {{}}"
            ));
            for command in ["check", "check", "build"] {
                let output = fixture.command(command);
                let text = String::from_utf8_lossy(&output.stderr);
                assert!(!output.status.success(), "{contract}: {text}");
                assert!(
                    text.contains("E2610") && text.contains(&format!("root operation `{root}`")),
                    "{text}"
                );
            }
            let body = if reverse {
                "ch.recv(); c.get();"
            } else {
                "c.get(); ch.recv();"
            };
            let root = if contract == "no_suspend" {
                "Channel.recv"
            } else {
                root
            };
            let fixture = Fixture::new(&format!(
                "fn leaf(c: BlockingCell<i64>, ch: &mut Channel<i64>) {{ {body} }} fn middle(c: BlockingCell<i64>, ch: &mut Channel<i64>) {{ leaf(c, &mut ch); }} @effects({contract}) fn f(c: BlockingCell<i64>, ch: &mut Channel<i64>) {{ middle(c, &mut ch); }} fn main() {{}}"
            ));
            let output = fixture.command("check");
            let text = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success());
            assert!(
                text.contains("E2610")
                    && text.contains(&format!("root operation `{root}`"))
                    && text.contains("f -> middle -> leaf"),
                "{text}"
            );
        }
    }
}

#[test]
fn effect_contract_generic_interface_defaults_check_and_build() {
    for declaration in [
        "interface I<T> { @effects(no_wait) fn f(self, c: BlockingCell<i64>) { c.get(); } }",
        "fn leaf(c: BlockingCell<i64>) { c.get(); } fn middle(c: BlockingCell<i64>) { leaf(c); } interface I<T> { @effects(no_wait) fn f(self, c: BlockingCell<i64>) { middle(c); } }",
        "interface I<T> { fn helper(self, c: BlockingCell<i64>) { c.get(); } @effects(no_wait) fn f(self, c: BlockingCell<i64>) { self.helper(c); } }",
    ] {
        for implementation in ["", "class C implements I<i64> {}"] {
            let fixture = Fixture::new(&format!("{declaration} {implementation} fn main() {{}}"));
            for command in ["check", "build"] {
                let output = fixture.command(command);
                let text = String::from_utf8_lossy(&output.stderr);
                assert!(!output.status.success(), "{command}: {text}");
                assert!(
                    text.contains("E2610") && text.contains("root operation `BlockingCell.get`"),
                    "{command}: {text}"
                );
            }
        }
    }
    let fixture = Fixture::new(
        "interface I<T> { @effects(no_wait) fn f(self, x: T) -> T { return x; } } fn main() {}",
    );
    let output = fixture.command("check");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn effect_contract_polymorphic_module_revisions() {
    let fixture = Fixture::new(
        "import worker; @effects(no_wait) fn guard(c: BlockingCell<i64>) { worker::run(c); } fn main() {}",
    );
    let module = fixture.0.join("worker.wi");
    for (body, expected) in [
        ("pub fn run(c: BlockingCell<i64>) {}", None),
        (
            "pub fn run(c: BlockingCell<i64>) { c.get(); }",
            Some("E2610"),
        ),
        (
            "import native::foreign; pub fn run(c: BlockingCell<i64>) { foreign(); }",
            Some("E2610"),
        ),
        ("pub fn run(c: BlockingCell<i64>) {}", None),
    ] {
        fs::write(&module, body).unwrap();
        for _ in 0..2 {
            let out = fixture.command("check");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.success(), expected.is_none(), "{body}: {stderr}");
            if let Some(code) = expected {
                assert!(stderr.contains(code), "{stderr}");
            }
        }
    }
}

#[test]
fn imported_higher_order_values_preserve_effect_contracts() {
    for (contract, effect) in [
        ("no_block", "c.get();"),
        ("no_suspend", "sleep(1);"),
        ("no_io", "println(1);"),
        ("no_alloc", "let values=[1];values.len();"),
    ] {
        for invocation in [
            "worker::apply(f)",
            "let invoke=worker::apply;invoke(f)",
            "let first=worker::apply;let invoke=first;invoke(f)",
            "let invoke=(worker::apply);invoke(f)",
            "let invoke=flag?worker::apply:worker::apply;invoke(f)",
        ] {
            for violates in [false, true] {
                let body = if violates { effect } else { "" };
                let fixture = Fixture::new(&format!(
                    "import worker; @effects({contract}) fn guard(c:BlockingCell<i64>,flag:bool)->i64 {{let f=||->i64{{{body}return 1;}};{invocation}}} fn main(){{}}"
                ));
                fs::write(
                    fixture.0.join("worker.wi"),
                    "pub fn apply(f:fn()->i64)->i64{return f();}",
                )
                .unwrap();
                let output = fixture.command("check");
                let diagnostics = String::from_utf8_lossy(&output.stderr);
                assert_eq!(
                    output.status.success(),
                    !violates,
                    "{contract} {invocation} violates={violates}: {diagnostics}"
                );
                if violates {
                    assert!(diagnostics.contains("E2610"), "{diagnostics}");
                }
            }
        }
    }
}

#[test]
fn effect_contract_polymorphic_imported_obligations() {
    let fixture = Fixture::new(
        "import worker; class C implements worker::I { pub fn run(self, c: BlockingCell<i64>) { c.get(); } } fn main() {}",
    );
    fs::write(
        fixture.0.join("worker.wi"),
        "pub interface I { @effects(no_wait) fn run(self, c: BlockingCell<i64>); }",
    )
    .unwrap();
    for command in ["check", "build"] {
        let out = fixture.command(command);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && stderr.contains("E2610"),
            "{command}: {stderr}"
        );
    }
    fs::write(
        fixture.0.join("worker.wi"),
        "pub open class B { @effects(no_wait) pub open fn run(self) {} }",
    )
    .unwrap();
    fs::write(fixture.0.join("main.wi"), "import worker; class C extends worker::B { @effects(no_suspend) pub override fn run(self) {} } fn main() {}").unwrap();
    let out = fixture.command("check");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && stderr.contains("E2611"),
        "{stderr}"
    );
}

#[test]
fn effect_contract_polymorphic_generics_and_defaults() {
    for (source, expected) in [
        (
            "interface I { @effects(no_wait) fn run(self, c: BlockingCell<i64>); } interface J<T> extends I { fn run(self, c: BlockingCell<i64>) { c.get(); } } fn main() {}",
            Some("E2610"),
        ),
        (
            "interface I { @effects(no_wait) fn run(self, c: BlockingCell<i64>); } class C<T> implements I { pub fn run(self, c: BlockingCell<i64>) { c.get(); } } fn main() {}",
            Some("E2610"),
        ),
        (
            "interface I<T> { @effects(no_wait) fn run(self, c: BlockingCell<i64>); } class C implements I<i64> { pub fn run(self, c: BlockingCell<i64>) { c.get(); } } fn main() {}",
            Some("E2610"),
        ),
        (
            "interface I { @effects(no_wait) fn run(self) {} } class C implements I {} @effects(no_wait) fn guard(c: C) { c.run(); } fn main() {}",
            None,
        ),
        (
            "interface I { @effects(no_wait) fn run(self); } interface J extends I { @effects(no_suspend) fn run(self); } fn main() {}",
            Some("E2611"),
        ),
        (
            "extern rust { @effects(no_wait) fn foreign(); } @effects(no_wait) fn guard() { foreign(); } fn main() {}",
            Some("E0102"),
        ),
    ] {
        let fixture = Fixture::new(source);
        let out = fixture.command("check");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.success(),
            expected.is_none(),
            "{source}: {stderr}"
        );
        if let Some(code) = expected {
            assert!(stderr.contains(code), "{source}: {stderr}");
        }
    }
}

#[test]
fn effect_contract_polymorphic_example_runs() {
    let fixture = Fixture::new(include_str!(
        "../tests/regressions/effect_contract_dispatch.wi"
    ));
    let out = fixture.command("run");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .any(|line| line.trim() == "42")
    );
}

#[test]
fn effect_contract_polymorphic_imported_virtual_caller() {
    let fixture = Fixture::new(
        "import worker; class C extends worker::B { pub override fn run(self, c: BlockingCell<i64>) { c.get(); } } fn main() { worker::guard(new C(), BlockingCell::new(0)); }",
    );
    fs::write(fixture.0.join("worker.wi"), "pub open class B { pub open fn run(self, c: BlockingCell<i64>) {} } @effects(no_wait) pub fn guard(b: B, c: BlockingCell<i64>) { b.run(c); }").unwrap();
    let out = fixture.command("check");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && (stderr.contains("E2610")),
        "{stderr}"
    );
}

#[test]
fn io_contract_driver_imports_builtins_and_cache() {
    let fixture =
        Fixture::new("import worker; @effects(no_io) fn guard() { worker::run(); } fn main() {}");
    for body in ["println(1);", "", "println(2);"] {
        fs::write(
            fixture.0.join("worker.wi"),
            format!("pub fn run() {{ {body} }}"),
        )
        .unwrap();
        for _ in 0..2 {
            let output = fixture.command("check");
            let text = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.success(), body.is_empty(), "{text}");
            if !body.is_empty() {
                assert!(
                    text.contains("E2610") && text.contains("worker::run"),
                    "{text}"
                );
            }
        }
    }
    for (import, call) in [
        ("import std::fs;", "fs::exists(\"missing\");"),
        ("import std::fs as files;", "files::exists(\"missing\");"),
        ("import std::fs;", "fs::exists_async(\"missing\").join();"),
        ("import std::net;", "net::bind(\"127.0.0.1:0\");"),
        (
            "import std::net;",
            "net::connect_async(\"127.0.0.1:1\").join();",
        ),
    ] {
        fs::write(
            fixture.0.join("main.wi"),
            format!("{import} @effects(no_io) fn guard() {{ {call} }} fn main() {{}}"),
        )
        .unwrap();
        let output = fixture.command("check");
        let text = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && text.contains("E2610"),
            "{call}: {text}"
        );
    }
}

#[test]
fn io_contract_example_runs() {
    let fixture = Fixture::new(include_str!("../example/io_contracts.wi"));
    let output = fixture.command("run");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("value=42"));
}

#[test]
fn io_contract_driver_inherited_default_and_generic_body() {
    for source in [
        "interface I { fn out(self) { println(1); } } class C implements I {} @effects(no_io) fn f(c:C) { c.out(); } fn main() {}",
        "fn out<T>(x:T) { println(1); } @effects(no_io) fn f() { out(1); } fn main() {}",
    ] {
        let fixture = Fixture::new(source);
        let output = fixture.command("check");
        let text = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && text.contains("E2610") && text.contains("root operation"),
            "{text}"
        );
    }
}

#[test]
fn panic_allocation_imported_contracts() {
    for (contract, body, root) in [
        ("no_panic", "panic(\"bad\");", "panic"),
        ("no_alloc", "let a=[1];", "allocation"),
    ] {
        let fixture = Fixture::new(&format!(
            "import worker; @effects({contract}) fn guard() {{ worker::middle(); }} fn main() {{}}"
        ));
        fs::write(
            fixture.0.join("worker.wi"),
            format!("fn leaf() {{ {body} }} pub fn middle() {{ leaf(); }}"),
        )
        .unwrap();
        for command in ["check", "build", "check"] {
            let out = fixture.command(command);
            let text = String::from_utf8_lossy(&out.stderr);
            assert!(
                !out.status.success() && text.contains("E2610"),
                "{command}: {text}"
            );
            assert!(
                text.contains("guard")
                    && text.contains("middle")
                    && text.contains(root)
                    && text.contains("call chain"),
                "{text}"
            );
        }
        fs::write(fixture.0.join("worker.wi"), "pub fn middle() {}").unwrap();
        let out = fixture.command("check");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn panic_allocation_example_runs() {
    let out = Command::new(env!("CARGO_BIN_EXE_willow"))
        .args(["run", "tests/regressions/panic_allocation_contracts.wi"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .any(|line| line == "42")
    );
}

#[test]
fn panic_allocation_checked_profiles() {
    let fixture = Fixture::new(
        "fn helper(x:i64)->i64 { return x+1; } @effects(no_panic) fn guard(x:i64)->i64 { return helper(x); } fn main() {}",
    );
    for profile in ["--debug", "--release"] {
        let out = Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(&fixture.0)
            .args(["build", "main.wi", profile])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && text.contains("E2610") && text.contains("guard -> helper"),
            "{profile}: {text}"
        );
    }
}

#[test]
fn panic_allocation_imported_string_constant() {
    for expression in ["worker::MESSAGE", "MESSAGE"] {
        let import = if expression == "MESSAGE" {
            "import worker::MESSAGE;"
        } else {
            "import worker;"
        };
        let fixture = Fixture::new(&format!(
            "{import} @effects(no_alloc) fn value()->String {{ return {expression}; }} fn main() {{}}"
        ));
        fs::write(
            fixture.0.join("worker.wi"),
            "pub const MESSAGE:String=\"hello\";",
        )
        .unwrap();
        let out = fixture.command("check");
        let text = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && text.contains("E2610"),
            "{expression}: {text}"
        );
    }
}

#[test]
fn panic_allocation_imported_dispatch_and_obligations() {
    for (contract, other, body) in [
        ("no_panic", "no_alloc", "panic(\"bad\");"),
        ("no_alloc", "no_panic", "let a=[1];"),
    ] {
        let fixture = Fixture::new(&format!(
            "import worker; class C implements worker::I {{ pub fn run(self) {{ {body} }} }} @effects({contract}) fn guard(i:worker::I) {{ i.run(); }} fn main() {{}}"
        ));
        fs::write(
            fixture.0.join("worker.wi"),
            "pub interface I { fn run(self); }",
        )
        .unwrap();
        let out = fixture.command("check");
        let text = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success()
                && text.contains("E2610")
                && text.contains("guard")
                && text.contains("call chain"),
            "{text}"
        );
        fs::write(
            fixture.0.join("worker.wi"),
            format!("pub interface I {{ @effects({contract}) fn run(self); }}"),
        )
        .unwrap();
        let out = fixture.command("check");
        let text = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && text.contains("E2610"), "{text}");
        fs::write(fixture.0.join("main.wi"), format!("import worker; class C implements worker::I {{ @effects({other}) pub fn run(self) {{}} }} fn main() {{}}")).unwrap();
        let out = fixture.command("check");
        let text = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && text.contains("E2611"), "{text}");
    }
}

#[test]
fn no_alloc_imported_ranges_and_typed_storage() {
    for (params, args, body) in [
        ("", "", "let r=0..10;"),
        ("c:BlockingCell<I>,v:&mut I", "c,&mut v", "c.set(v);"),
        (
            "c:BlockingCell<Option<i64>>,v:Option<i64>",
            "c,v",
            "c.set(v);",
        ),
        (
            "c:BlockingRwCell<Result<i64,bool>>,v:Result<i64,bool>",
            "c,v",
            "c.write(v);",
        ),
    ] {
        let source = format!(
            "import worker; import worker::I; @effects(no_alloc) fn guard({params}) {{ worker::helper({args}); }} fn main() {{}}"
        );
        let fixture = Fixture::new(&source);
        fs::write(
            fixture.0.join("worker.wi"),
            format!("pub interface I extends Sync {{}} pub fn helper({params}) {{ {body} }}"),
        )
        .unwrap();
        for command in ["check", "build", "check"] {
            let output = fixture.command(command);
            let text = String::from_utf8_lossy(&output.stderr);
            assert!(
                !output.status.success()
                    && text.contains("E2610")
                    && text.contains("allocation")
                    && text.contains("guard -> worker::helper"),
                "{body} {command}: {text}"
            );
        }
    }
}

#[test]
fn no_alloc_generic_typed_storage_helper() {
    let fixture = Fixture::new(
        "interface I extends Sync {} @effects(no_alloc) fn guard(c:BlockingCell<I>,v:&mut I) { helper(0,c,&mut v); } fn helper<T>(tag:T,c:BlockingCell<I>,v:&mut I) { c.set(v); } fn main() {}",
    );
    for command in ["check", "build"] {
        let output = fixture.command(command);
        let text = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success()
                && text.contains("E2610")
                && text.contains("guard")
                && text.contains("helper"),
            "{command}: {text}"
        );
    }
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "the enum-representation matrix keeps source inputs and expected allocation effects in one table consumed by the same check/build assertions"
)]
fn no_alloc_enum_representations_and_propagation() {
    for (label, declarations, params, result, body, allocates) in [
        (
            "tag",
            "enum Color { Red, Blue }",
            "",
            "Color",
            "return Color::Red;",
            false,
        ),
        (
            "discarded tag",
            "enum Color { Red, Blue }",
            "",
            "Color",
            "Color::Blue; return Color::Red;",
            false,
        ),
        (
            "bare tag",
            "enum Color { Red, Blue }",
            "",
            "Color",
            "return Red;",
            false,
        ),
        (
            "scalar some",
            "",
            "",
            "Option<i64>",
            "return Some(1);",
            false,
        ),
        ("scalar none", "", "", "Option<i64>", "return None;", false),
        (
            "float some",
            "",
            "",
            "Option<f64>",
            "return Some(1.5);",
            false,
        ),
        (
            "bool some",
            "",
            "",
            "Option<bool>",
            "return Some(true);",
            false,
        ),
        (
            "scalar ok",
            "",
            "",
            "Result<i64,bool>",
            "return Ok(1);",
            false,
        ),
        (
            "scalar err",
            "",
            "",
            "Result<i64,bool>",
            "return Err(false);",
            false,
        ),
        (
            "nullable some",
            "",
            "s:String",
            "Option<String>",
            "return Some(s);",
            false,
        ),
        (
            "nullable none",
            "",
            "",
            "Option<String>",
            "return None;",
            false,
        ),
        (
            "nullable class",
            "class C {}",
            "c:C",
            "Option<C>",
            "return Some(c);",
            false,
        ),
        (
            "boxed variant",
            "enum E { A(i64), B }",
            "",
            "E",
            "return E::A(1);",
            true,
        ),
        (
            "boxed empty variant",
            "enum E { A(i64), B }",
            "",
            "E",
            "return E::B;",
            true,
        ),
        (
            "nested option",
            "",
            "x:Option<i64>",
            "Option<Option<i64>>",
            "return Some(x);",
            true,
        ),
        (
            "nested none",
            "",
            "",
            "Option<Option<i64>>",
            "return None;",
            true,
        ),
        (
            "boxed result",
            "",
            "s:String",
            "Result<String,bool>",
            "return Ok(s);",
            true,
        ),
        (
            "allocating payload",
            "",
            "",
            "Option<String>",
            "return Some(\"hello\");",
            true,
        ),
        (
            "pair propagation",
            "",
            "x:Result<i64,bool>",
            "Result<i64,bool>",
            "x?; return x;",
            false,
        ),
        (
            "boxed propagation",
            "",
            "x:Result<String,bool>",
            "Result<String,bool>",
            "x?; return x;",
            false,
        ),
        (
            "boxed rebind",
            "",
            "x:Result<String,bool>,y:Result<Option<i64>,bool>",
            "Result<Option<i64>,bool>",
            "x?; return y;",
            false,
        ),
        (
            "pair to box",
            "",
            "x:Result<i64,bool>,y:Result<String,bool>",
            "Result<String,bool>",
            "x?; return y;",
            true,
        ),
        (
            "box to pair",
            "",
            "x:Result<String,bool>,y:Result<i64,bool>",
            "Result<i64,bool>",
            "x?; return y;",
            false,
        ),
        (
            "option pair propagation",
            "",
            "x:Option<i64>",
            "Option<i64>",
            "x?; return x;",
            false,
        ),
        (
            "option nullable propagation",
            "",
            "x:Option<String>",
            "Option<String>",
            "x?; return x;",
            false,
        ),
        (
            "option boxed propagation",
            "",
            "x:Option<Option<i64>>",
            "Option<Option<i64>>",
            "x?; return x;",
            true,
        ),
        (
            "option to nullable",
            "",
            "x:Option<i64>,y:Option<String>",
            "Option<String>",
            "x?; return y;",
            false,
        ),
        (
            "option to box",
            "",
            "x:Option<i64>,y:Option<Option<i64>>",
            "Option<Option<i64>>",
            "x?; return y;",
            true,
        ),
    ] {
        let fixture = Fixture::new(&format!(
            "{declarations} @effects(no_alloc) fn f({params})->{result} {{ {body} }} fn main() {{}}"
        ));
        for command in ["check", "build"] {
            let out = fixture.command(command);
            let text = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                out.status.success(),
                !allocates,
                "{label} {command}: {text}"
            );
            if allocates {
                assert!(text.contains("E2610"), "{label}: {text}");
            }
        }
    }
}

#[test]
fn no_alloc_propagation_conversion_effects() {
    for (label, declarations, target, allocates) in [
        (
            "pure scalar conversion",
            "class Source implements Into<i64> { pub fn into(self)->i64 { return 7; } }",
            "i64",
            false,
        ),
        (
            "allocating scalar conversion",
            "class Source implements Into<i64> { pub fn into(self)->i64 { let a=[1]; return 7; } }",
            "i64",
            true,
        ),
        (
            "virtual scalar conversion",
            "open class Source implements Into<i64> { pub open fn into(self)->i64 { return 7; } } class Child extends Source { pub override fn into(self)->i64 { let a=[1]; return 8; } }",
            "i64",
            true,
        ),
        (
            "boxed converted result",
            "class Dest {} class Source implements Into<Dest> { pub dest:Dest; pub fn into(self)->Dest { return self.dest; } }",
            "Dest",
            true,
        ),
    ] {
        for helper in [false, true] {
            let functions = if helper {
                format!(
                    "@effects(no_alloc) fn f(x:Result<i64,Source>,y:Result<i64,{target}>)->Result<i64,{target}> {{ return helper(x,y); }} fn helper(x:Result<i64,Source>,y:Result<i64,{target}>)->Result<i64,{target}> {{ x?; return y; }}"
                )
            } else {
                format!(
                    "@effects(no_alloc) fn f(x:Result<i64,Source>,y:Result<i64,{target}>)->Result<i64,{target}> {{ x?; return y; }}"
                )
            };
            let fixture = Fixture::new(&format!("{declarations} {functions} fn main() {{}}"));
            for command in ["check", "build"] {
                let out = fixture.command(command);
                let text = String::from_utf8_lossy(&out.stderr);
                assert_eq!(
                    out.status.success(),
                    !allocates,
                    "{label} helper={helper} {command}: {text}"
                );
                if allocates {
                    assert!(text.contains("E2610"), "{label}: {text}");
                }
            }
        }
    }
}

#[test]
fn no_alloc_imported_enum_propagation() {
    for allocates in [false, true] {
        let result = if allocates {
            "Result<String,bool>"
        } else {
            "Result<i64,bool>"
        };
        let fixture = Fixture::new(&format!(
            "import worker; @effects(no_alloc) fn f(x:Result<i64,bool>,y:{result})->{result} {{ return worker::helper(x,y); }} fn main() {{}}"
        ));
        fs::write(
            fixture.0.join("worker.wi"),
            format!("pub fn helper(x:Result<i64,bool>,y:{result})->{result} {{ x?; return y; }}"),
        )
        .unwrap();
        for command in ["check", "build", "check"] {
            let out = fixture.command(command);
            let text = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.success(), !allocates, "{command}: {text}");
            if allocates {
                assert!(
                    text.contains("E2610") && text.contains("f -> worker::helper"),
                    "{text}"
                );
            }
        }
    }
}

#[test]
fn no_alloc_imported_enum_and_conversion_dispatch() {
    for (provider, params, result, body, allocates) in [
        (
            "pub enum Color { Red, Blue }",
            "",
            "worker::Color",
            "return worker::Color::Red;",
            false,
        ),
        (
            "pub class Source implements Into<i64> { pub fn into(self)->i64 { return 1; } }",
            "x:Result<i64,worker::Source>,y:Result<i64,i64>",
            "Result<i64,i64>",
            "x?; return y;",
            false,
        ),
        (
            "pub class Source implements Into<i64> { pub fn into(self)->i64 { let a=[1]; return 1; } }",
            "x:Result<i64,worker::Source>,y:Result<i64,i64>",
            "Result<i64,i64>",
            "x?; return y;",
            true,
        ),
    ] {
        let fixture = Fixture::new(&format!(
            "import worker; @effects(no_alloc) fn f({params})->{result} {{ {body} }} fn main() {{}}"
        ));
        fs::write(fixture.0.join("worker.wi"), provider).unwrap();
        for command in ["check", "build", "check"] {
            let out = fixture.command(command);
            let text = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                out.status.success(),
                !allocates,
                "{provider} {command}: {text}"
            );
            if allocates {
                assert!(text.contains("E2610") && text.contains("into"), "{text}");
            }
            assert!(
                !text.contains("$contract$into$"),
                "synthetic node exposed: {text}"
            );
        }
    }
}

#[test]
fn no_alloc_interface_option_boxes() {
    for (declaration, payload) in [
        ("pub interface I {}", "I"),
        ("pub interface I<T> {}", "I<i64>"),
    ] {
        for body in ["return Some(x);", "return None;", "v?; return v;"] {
            for route in ["direct", "helper", "imported"] {
                let params = format!("x:{payload},v:Option<{payload}>");
                let result = format!("Option<{payload}>");
                let source = match route {
                    "direct" => format!(
                        "{declaration} @effects(no_alloc) fn guard({params})->{result} {{ {body} }} fn main() {{}}"
                    ),
                    "helper" => format!(
                        "{declaration} fn helper({params})->{result} {{ {body} }} @effects(no_alloc) fn guard({params})->{result} {{ return helper(x,v); }} fn main() {{}}"
                    ),
                    _ => format!(
                        "import worker; import worker::I; @effects(no_alloc) fn guard({params})->{result} {{ return worker::helper(x,v); }} fn main() {{}}"
                    ),
                };
                let fixture = Fixture::new(&source);
                if route == "imported" {
                    fs::write(
                        fixture.0.join("worker.wi"),
                        format!("{declaration} pub fn helper({params})->{result} {{ {body} }}"),
                    )
                    .unwrap();
                }
                for command in ["check", "build", "check"] {
                    let output = fixture.command(command);
                    let text = String::from_utf8_lossy(&output.stderr);
                    let chain = match route {
                        "direct" => "guard -> allocation",
                        "helper" => "guard -> helper -> allocation",
                        _ => "guard -> worker::helper -> allocation",
                    };
                    assert!(
                        !output.status.success() && text.contains("E2610") && text.contains(chain),
                        "{payload} {body} {route} {command}: {text}"
                    );
                }
            }
        }
    }
}

#[test]
fn no_alloc_map_iteration_snapshot() {
    for (ty, body, allocates) in [
        ("Map<i64,i64>", "for item in value {}", true),
        ("Map<String,bool>", "for item in value { break; }", true),
        ("Array<i64>", "for item in value {}", false),
        ("Range<i64>", "for item in value {}", false),
        ("i64", "for item in 0..value {}", false),
    ] {
        for route in ["direct", "helper", "imported"] {
            let imports = "import std::collections::Map; import std::collections::Array;";
            let source = match route {
                "direct" => format!(
                    "{imports} @effects(no_alloc) fn guard(value:{ty}) {{ {body} }} fn main() {{}}"
                ),
                "helper" => format!(
                    "{imports} fn helper(value:{ty}) {{ {body} }} @effects(no_alloc) fn guard(value:{ty}) {{ helper(value); }} fn main() {{}}"
                ),
                _ => format!(
                    "{imports} import worker; @effects(no_alloc) fn guard(value:{ty}) {{ worker::helper(value); }} fn main() {{}}"
                ),
            };
            let fixture = Fixture::new(&source);
            if route == "imported" {
                fs::write(
                    fixture.0.join("worker.wi"),
                    format!("{imports} pub fn helper(value:{ty}) {{ {body} }}"),
                )
                .unwrap();
            }
            for command in ["check", "build", "check"] {
                let output = fixture.command(command);
                let text = String::from_utf8_lossy(&output.stderr);
                assert_eq!(
                    output.status.success(),
                    !allocates,
                    "{ty} {route} {command}: {text}"
                );
                if allocates {
                    let chain = match route {
                        "direct" => "guard -> allocation",
                        "helper" => "guard -> helper -> allocation",
                        _ => "guard -> worker::helper -> allocation",
                    };
                    assert!(
                        text.contains("E2610") && text.contains(chain),
                        "{ty} {route} {command}: {text}"
                    );
                }
            }
        }
    }
}

#[test]
fn panic_allocation_generic_error_conversion() {
    for generic in [false, true] {
        let (decl, ty) = if generic {
            (
                "class Wrap<T> implements Into<Other> { pub o: Other; pub v: T;",
                "Wrap<i64>",
            )
        } else {
            (
                "class Wrap implements Into<Other> { pub o: Other; pub v: i64;",
                "Wrap",
            )
        };
        for (contract, into, chain) in [
            ("no_alloc", "return new Other(1);", Some("g -> allocation")),
            (
                "no_panic",
                "panic(\"boom\");",
                Some("g -> Wrap::into -> panic"),
            ),
            ("no_panic", "return self.o;", None),
        ] {
            let source = format!(
                "interface Into<T> {{ fn into(self) -> T; }} class Other {{ pub v: i64; }} {decl} pub fn into(self) -> Other {{ {into} }} }} @effects({contract}) fn g(x: Result<i64, {ty}>, y: Result<i64, Other>) -> Result<i64, Other> {{ x?; return y; }} fn main() {{}}"
            );
            let output = Fixture::new(&source).command("check");
            let text = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                output.status.success(),
                chain.is_none(),
                "{ty} {contract}: {text}"
            );
            if let Some(chain) = chain {
                assert!(
                    text.contains("E2610") && text.contains(chain),
                    "{ty} {contract}: {text}"
                );
            }
        }
    }
}

#[test]
fn no_alloc_spawn_through_dispatch() {
    for (receiver, overridden) in [("Base", true), ("D", true), ("Base", false)] {
        let (modifier, body) = if overridden {
            ("open", "pub override fn run(self) -> i64 { return 2; }")
        } else {
            ("", "")
        };
        let source = format!(
            "open class Base {{ pub {modifier} fn run(self) -> i64 {{ return 1; }} }} class D extends Base {{ {body} }} @effects(no_alloc) fn f(x: {receiver}) {{ let _ = spawn x.run(); }} @effects(no_alloc) fn sync_ok(x: {receiver}) {{ x.run(); }} fn main() {{}}"
        );
        for command in ["check", "build"] {
            let output = Fixture::new(&source).command(command);
            let text = String::from_utf8_lossy(&output.stderr);
            assert!(
                !output.status.success()
                    && text.contains("E2610")
                    && text.contains("f -> allocation")
                    && !text.contains("violated by `sync_ok`"),
                "{receiver} {overridden} {command}: {text}"
            );
        }
    }
}

#[test]
fn contract_diagnostics_locate_offset_witnesses() {
    for (source, line, chain) in [
        (
            "import std::collections::Map;\n@effects(no_alloc) fn f(m: Map<i64,i64>) {\n  for i in m {}\n}\nfn main() {}",
            "main.wi:3:3",
            "f -> allocation",
        ),
        (
            "fn h() -> i64 { return 1; }\n@effects(no_alloc) fn k() {\n  let _ = spawn h();\n}\nfn main() {}",
            "main.wi:3:",
            "k -> allocation",
        ),
        (
            "fn boom() { panic(\"x\"); }\n@effects(no_panic) fn p() {\n  boom();\n}\nfn main() {}",
            "main.wi:",
            "p -> boom -> panic",
        ),
    ] {
        let output = Fixture::new(source).command("check");
        let text = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success()
                && text.contains("E2610")
                && text.contains(chain)
                && text.contains(line)
                && !text.contains("main.wi:0:0"),
            "{source}: {text}"
        );
    }
}

#[test]
fn contract_injected_defaults_and_enum_members_fail_closed() {
    for (source, ok) in [
        // A class copy of an interface default is not re-scanned with the
        // copy's missing checked types; the canonical default decides.
        (
            "enum Result<T,E> { Ok(T), Err(E) } interface I { fn m(self, x: Result<i64,i64>) -> Result<i64,i64> { x?; return x; } } class C implements I {} @effects(no_alloc) fn f(c: C, x: Result<i64,i64>) { let _ = c.m(x); } fn main() {}",
            true,
        ),
        (
            "interface I { fn m(self) -> String { return \"s\"; } } class C implements I {} @effects(no_alloc) fn f(c: C) { let _ = c.m(); } fn main() {}",
            false,
        ),
        // Variants are values; a non-variant member is not silently dropped.
        (
            "enum Color { Red, Green(i64) } @effects(no_panic) fn f() -> Color { return Color::Red; } @effects(no_panic) fn g() -> Color { return Color::Green(1); } fn main() {}",
            true,
        ),
    ] {
        let output = Fixture::new(source).command("check");
        let text = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.success(), ok, "{source}: {text}");
        if !ok {
            assert!(text.contains("E2610"), "{source}: {text}");
        }
    }
}

#[test]
fn no_alloc_fault_reporting_and_proof_only_clauses() {
    let prelude = "import std::collections::Array;";
    for (body, contract, expected) in [
        // Typed array length is total; other checked operations allocate only
        // while reporting a fault.
        (
            "fn f(a: FrozenArray<i64>) -> i64 { return a.len(); }",
            "no_alloc",
            None,
        ),
        (
            "fn f(a: Array<i64>) -> i64 { return a.len(); }",
            "no_alloc",
            None,
        ),
        (
            "fn f(a: Array<i64>) -> i64 { return a[0]; }",
            "no_alloc",
            None,
        ),
        (
            "fn f(s: String) -> i64 { return s.byte_at(0); }",
            "no_alloc",
            None,
        ),
        (
            "fn f(o: Option<i64>) -> i64 { return o.unwrap(); }",
            "no_alloc",
            None,
        ),
        // A length read cannot fault on a valid typed array.
        (
            "fn f(a: Array<i64>) -> i64 { return a.len(); }",
            "no_panic, no_alloc",
            None,
        ),
        (
            "fn f(a: FrozenArray<i64>) -> i64 { return a.len(); }",
            "no_panic, no_alloc",
            None,
        ),
        // Indexing and unwrap still have real panic paths.
        (
            "fn f(a: Array<i64>) -> i64 { return a[0]; }",
            "no_panic",
            Some("E2610"),
        ),
        (
            "fn f(o: Option<i64>) -> i64 { return o.unwrap(); }",
            "no_panic",
            Some("E2610"),
        ),
        // Success-path allocation and the expect message literal still count.
        (
            "fn f(s: String) -> String { return s + s; }",
            "no_alloc",
            Some("E2610"),
        ),
        (
            "fn f(o: Option<i64>) -> i64 { return o.expect(\"x\"); }",
            "no_alloc",
            Some("E2610"),
        ),
        // Inferred annotations must not contribute runtime effects either.
        (
            "@pure @verified fn f(a: FrozenArray<i64>) -> i64 { for v in a {} return 0; }",
            "no_panic, no_alloc",
            None,
        ),
        (
            "@pure @verified fn f(n: i64) -> i64 requires n >= 0 { for i in 0..n {} return 0; }",
            "no_alloc",
            None,
        ),
        // Loop invariants/variants are dropped by lowering.
        (
            "fn f(a: FrozenArray<i64>) -> i64 { let mut t = 0; for v in a invariant t >= 0 && t <= a.len() variant a.len() - t { t = t + 1; } return t; }",
            "no_alloc",
            None,
        ),
        (
            "fn f(a: FrozenArray<i64>) -> i64 { let mut t = 0; for v in a invariant t <= a.len() { t = 1; } return t; }",
            "no_panic",
            None,
        ),
        (
            "fn f(n: i64) -> i64 { let mut i = 0; while i < n invariant i >= 0 variant n - i { i = i + 1; } return i; }",
            "no_alloc",
            None,
        ),
        // Checked arithmetic in a variant is not a runtime panic site; the
        // same arithmetic in the loop body still is.
        (
            "fn f(n: i64) { let mut i = 0; while i < n invariant i >= 0 variant n - i { break; } }",
            "no_panic",
            None,
        ),
        (
            "fn f(n: i64) { let mut i = 0; while i < n invariant i >= 0 variant n - i { i = i + 1; } }",
            "no_panic",
            Some("E2610"),
        ),
        // Generic Option payloads may need the boxed representation.
        (
            "fn f<T>(x: T) -> Option<T> { return Some(x); }",
            "no_alloc",
            Some("E2610"),
        ),
        (
            "fn f(x: String) -> Option<String> { return Some(x); }",
            "no_alloc",
            None,
        ),
    ] {
        let source = format!("{prelude} @effects({contract}) {body} fn main() {{}}");
        let output = Fixture::new(&source).command("check");
        let text = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.success(),
            expected.is_none(),
            "{source}: {text}"
        );
        if let Some(code) = expected {
            assert!(text.contains(code), "{source}: {text}");
        }
    }
}

#[test]
fn proof_no_panic_driver_example_and_retained_guard() {
    let fixture = Fixture::new(include_str!("../example/proven_no_panic.wi"));
    for command in ["check", "run", "check"] {
        let out = fixture.command(command);
        assert!(
            out.status.success(),
            "{command}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        if command == "run" {
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "42\n9\n99");
        }
    }
    let source = include_str!("../example/proven_no_panic.wi").replace("inc(41)", "inc(100)");
    fs::write(fixture.0.join("main.wi"), source).unwrap();
    let check = fixture.command("check");
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    let run = fixture.command("run");
    assert!(!run.status.success(), "requires guard must remain");
}

#[test]
fn proof_no_panic_driver_queries_and_invalidation() {
    let source = "@pure @verified @effects(no_panic) fn f(x:i64)->i64 requires x>=0 && x<100 {return x+1;} @effects(no_panic) fn plain(x:i64)->i64 {return x;} fn main() {}";
    let fixture = Fixture::new(source);
    for _ in 0..2 {
        for (name, basis) in [("f", "solver-proof"), ("plain", "effect-analysis")] {
            let out = Command::new(env!("CARGO_BIN_EXE_willow"))
                .current_dir(&fixture.0)
                .args([
                    "effects",
                    &format!("main::{name}"),
                    "--source",
                    "main.wi",
                    "--format=json",
                ])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            assert!(value.to_string().contains(basis), "{value}");
        }
    }
    fs::write(fixture.0.join("main.wi"), source.replace("x<100", "x>=0")).unwrap();
    for _ in 0..2 {
        let out = fixture.command("check");
        let text = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && text.contains("E2610"), "{text}");
        assert!(
            text.contains("@verified") && text.contains("requires"),
            "{text}"
        );
    }
}

#[cfg(unix)]
#[test]
fn proof_no_panic_driver_unknown_and_timeout_fail_closed() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new(
        "@pure @verified @effects(no_panic) fn f(x:i64)->i64 requires x>=0 && x<100 {return x+1;} fn main() {}",
    );
    assert!(fixture.command("check").status.success());
    let solver = fixture.0.join("solver.py");
    for (action, message) in [
        ("print('unknown', flush=True)", "UNKNOWN"),
        ("silent = True", "timeout"),
    ] {
        fs::write(&solver, format!("#!/usr/bin/env python3\nimport sys\nsilent = False\nfor line in sys.stdin:\n if 'get-info' in line: print('(:version \"4.15.4\")', flush=True)\n elif 'check-sat' in line: {action}\n elif 'echo' in line and not silent: print('willow-end', flush=True)\n")).unwrap();
        fs::set_permissions(&solver, fs::Permissions::from_mode(0o700)).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(&fixture.0)
            .args(["check", "main.wi"])
            .env("WILLOW_Z3", &solver)
            .env("WILLOW_VERIFICATION_TIMEOUT_MS", "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && text.contains("E2610") && text.contains(message),
            "{text}"
        );
    }
}

#[test]
fn lock_wait_scalar_arguments_select_reachable_effects() {
    for (argument, rejected) in [("false", false), ("true", true), ("unknown", true)] {
        let fixture = Fixture::new(&format!(
            "fn maybe(c: BlockingCell<i64>, wait: bool) {{ if wait {{ c.get(); }} }}              fn outer(c: BlockingCell<i64>, unknown: bool) {{              let m = Mutex::new(0); lock m as value {{ maybe(c, {argument}); }} }} fn main() {{}}"
        ));
        let output = fixture.command("check");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.contains("E2604"), rejected, "{argument}: {stderr}");
        if !rejected {
            assert!(output.status.success(), "{stderr}");
        }
    }
}

#[test]
fn lock_wait_scalar_equivalent_guards_and_forwarding() {
    for (guard, safe, waiting) in [
        ("wait", "false", "true"),
        ("!wait", "true", "false"),
        ("wait == true", "false", "true"),
        ("wait != false", "false", "true"),
        ("wait && true", "false", "true"),
        ("false || wait", "false", "true"),
    ] {
        for (argument, rejected) in [(safe, false), (waiting, true)] {
            let fixture = Fixture::new(&format!(
                "fn leaf(c:BlockingCell<i64>, wait:bool) {{ if {guard} {{ c.get(); }} }}                  fn middle(c:BlockingCell<i64>, flag:bool) {{ leaf(c,flag); }}                  fn outer(c:BlockingCell<i64>) {{ let m=Mutex::new(0); lock m as x {{ middle(c,{argument}); }} }} fn main() {{}}"
            ));
            let output = fixture.command("check");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                stderr.contains("E2604"),
                rejected,
                "{guard}/{argument}: {stderr}"
            );
            if !rejected {
                assert!(output.status.success(), "{stderr}");
            }
        }
    }
}

#[test]
fn lock_wait_scalar_enum_and_alias_arguments() {
    for (argument, rejected) in [
        ("Mode::Poll", false),
        ("Mode::Wait", true),
        ("unknown", true),
    ] {
        let fixture = Fixture::new(&format!(
            "enum Mode {{ Poll, Wait }}              fn leaf(c:BlockingCell<i64>, mode:Mode) {{ if mode == Mode::Wait {{ c.get(); }} }}              fn outer(c:BlockingCell<i64>, unknown:Mode) {{ let selected={argument}; let m=Mutex::new(0); lock m as x {{ leaf(c,selected); }} }} fn main() {{}}"
        ));
        let output = fixture.command("check");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.contains("E2604"), rejected, "{argument}: {stderr}");
        if !rejected {
            assert!(output.status.success(), "{stderr}");
        }
    }
}

#[test]
fn lock_wait_scalar_callback_arguments() {
    for (argument, rejected) in [("false", false), ("true", true)] {
        for invocation in [
            "let callback=leaf; callback(c,FLAG);",
            "apply(leaf,c,FLAG);",
        ] {
            let invocation = invocation.replace("FLAG", argument);
            let fixture = Fixture::new(&format!(
                "fn leaf(c:BlockingCell<i64>, wait:bool) {{ if wait {{ c.get(); }} }}                  fn apply(callback:fn(BlockingCell<i64>,bool), c:BlockingCell<i64>, flag:bool) {{ callback(c,flag); }}                  fn outer(c:BlockingCell<i64>) {{ let m=Mutex::new(0); lock m as x {{ {invocation} }} }} fn main() {{}}"
            ));
            let output = fixture.command("check");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(stderr.contains("E2604"), rejected, "{invocation}: {stderr}");
            if !rejected {
                assert!(output.status.success(), "{stderr}");
            }
        }
    }
}

#[test]
fn lock_wait_scalar_virtual_targets() {
    for (argument, rejected) in [("false", false), ("true", true)] {
        let fixture = Fixture::new(&format!(
            "open class Base {{ pub open fn run(self,c:BlockingCell<i64>,wait:bool) {{}} }}              class Child extends Base {{ pub override fn run(self,c:BlockingCell<i64>,wait:bool) {{ if wait {{ c.get(); }} }} }}              fn outer(b:Base,c:BlockingCell<i64>) {{ let m=Mutex::new(0); lock m as x {{ b.run(c,{argument}); }} }} fn main() {{}}"
        ));
        let output = fixture.command("check");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.contains("E2604"), rejected, "{argument}: {stderr}");
        if !rejected {
            assert!(output.status.success(), "{stderr}");
        }
    }
}

#[test]
fn lock_wait_scalar_enum_match() {
    for prefix in ["Mode::", ""] {
        for (argument, rejected) in [
            ("Mode::Poll", false),
            ("Mode::Wait", true),
            ("unknown", true),
        ] {
            let fixture = Fixture::new(&format!(
                "enum Mode {{ Poll, Wait }}              fn leaf(c:BlockingCell<i64>,mode:Mode) {{ match mode {{ {prefix}Poll => {{}}, {prefix}Wait => {{ c.get(); }} }} }}              fn outer(c:BlockingCell<i64>,unknown:Mode) {{ let m=Mutex::new(0); lock m as x {{ leaf(c,{argument}); }} }} fn main() {{}}"
            ));
            let output = fixture.command("check");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(stderr.contains("E2604"), rejected, "{argument}: {stderr}");
            if !rejected {
                assert!(output.status.success(), "{stderr}");
            }
        }
    }
}

#[test]
fn lock_wait_scalar_preserves_unrelated_waits_and_mutation() {
    for body in [
        "c.get(); if wait { c.get(); }",
        "if wait { c.get(); } c.get();",
        "let mut changed = wait; changed = true; if changed { c.get(); }",
        "let changed = !wait; if changed { c.get(); }",
        "if wait { } else { c.get(); }",
    ] {
        let fixture = Fixture::new(&format!(
            "fn leaf(c:BlockingCell<i64>,wait:bool) {{ {body} }}              fn outer(c:BlockingCell<i64>) {{ let m=Mutex::new(0); lock m as x {{ leaf(c,false); }} }} fn main() {{}}"
        ));
        let output = fixture.command("check");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("E2604"), "{body}: {stderr}");
    }
}

#[test]
fn lock_wait_scalar_imported_summary() {
    for (argument, rejected) in [("false", false), ("true", true)] {
        let fixture = Fixture::new(&format!(
            "import worker; fn outer(c:BlockingCell<i64>) {{ let m=Mutex::new(0); lock m as x {{ worker::maybe(c,{argument}); }} }} fn main() {{}}"
        ));
        fs::write(
            fixture.0.join("worker.wi"),
            "pub fn maybe(c:BlockingCell<i64>,wait:bool) { if wait { c.get(); } }",
        )
        .unwrap();
        let output = fixture.command("check");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.contains("E2604"), rejected, "{argument}: {stderr}");
        if !rejected {
            assert!(output.status.success(), "{stderr}");
        }
    }
}

#[test]
fn lock_wait_scalar_imported_callbacks_and_guard_edits() {
    let fixture = Fixture::new(
        "import worker; fn leaf(c:BlockingCell<i64>,flag:bool) { if flag { c.get(); } }          fn outer(c:BlockingCell<i64>) { let m=Mutex::new(0); lock m as x { worker::apply(leaf,c,false); } } fn main() {}",
    );
    for (flag, rejected) in [("false", false), ("true", true), ("false", false)] {
        fs::write(fixture.0.join("worker.wi"), format!(
            "fn leaf(c:BlockingCell<i64>,flag:bool) {{ c.get(); }}              pub fn apply(callback:fn(BlockingCell<i64>,bool), c:BlockingCell<i64>, flag:bool) {{ callback(c,{flag}); }}"
        )).unwrap();
        let output = fixture.command("check");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.contains("E2604"), rejected, "{flag}: {stderr}");
        if !rejected {
            assert!(output.status.success(), "{stderr}");
        }
    }
}

#[test]
fn lock_wait_scalar_existing_pure_callback_paths() {
    for expression in [
        "Option::Some(7).map(|x: i64| x * 2).unwrap_or(0)",
        "apply(inc,1)",
    ] {
        let fixture = Fixture::new(&format!(
            "fn inc(x:i64)->i64 {{ return x+1; }} fn apply(f:fn(i64)->i64,x:i64)->i64 {{ return f(x); }}              fn main() {{ let m=Mutex::new(0); lock m as x {{ println({expression}); }} }}"
        ));
        let output = fixture.command("check");
        assert!(
            output.status.success(),
            "{expression}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn lock_wait_scalar_names_selected_waiting_path() {
    for (flag, selected, excluded) in [
        ("true", "selected", "other"),
        ("false", "other", "selected"),
    ] {
        let fixture = Fixture::new(&format!(
            "fn selected(c:BlockingCell<i64>) {{ c.get(); }} fn other(c:BlockingCell<i64>) {{ c.get(); }}          fn choose(c:BlockingCell<i64>,flag:bool) {{ if flag {{ selected(c); }} else {{ other(c); }} }}          fn outer(c:BlockingCell<i64>) {{ let m=Mutex::new(0); lock m as x {{ choose(c,{flag}); }} }} fn main() {{}}",
        ));
        let output = fixture.command("check");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{stderr}");
        assert!(stderr.contains("error[E2604]"), "{stderr}");
        assert!(
            stderr.contains(&format!(
                "argument-selected waiting path reaches `outer -> choose -> {selected} (BlockingCell.get)`"
            )),
            "{stderr}"
        );
        assert!(
            !stderr.contains(&format!("outer -> choose -> {excluded} (BlockingCell.get)")),
            "{stderr}"
        );
    }
}

#[test]
fn lock_wait_scalar_selected_witness_location_survives_import_edits() {
    let fixture = Fixture::new(
        "import worker; fn outer(c:BlockingCell<i64>) { let m=Mutex::new(0); lock m as x { worker::choose(c,true); } } fn main() {}",
    );
    for padding in ["", "\n\n"] {
        let source = format!(
            "{padding}pub fn choose(c:BlockingCell<i64>,flag:bool) {{\n if flag {{ c.get(); }}\n else {{ c.get(); }}\n}}\n"
        );
        fs::write(fixture.0.join("worker.wi"), &source).unwrap();
        for flag in ["false", "true"] {
            fs::write(fixture.0.join("main.wi"), format!("import worker; fn outer(c:BlockingCell<i64>) {{ let m=Mutex::new(0); lock m as x {{ worker::choose(c,{flag}); }} }} fn main() {{}}" )).unwrap();
            for _ in 0..2 {
                let output = Command::new(env!("CARGO_BIN_EXE_willow"))
                    .current_dir(&fixture.0)
                    .args(["check", "main.wi", "--format", "ndjson"])
                    .output()
                    .unwrap();
                let text = String::from_utf8_lossy(&output.stdout);
                assert!(!output.status.success(), "{text}");
                let events: Vec<serde_json::Value> = text
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect();
                let diagnostic = events
                    .iter()
                    .find(|event| event["code"] == "E2604")
                    .unwrap_or_else(|| panic!("{text}"));
                let labels = diagnostic["data"]["labels"].as_array().unwrap();
                let selected = labels
                    .iter()
                    .find(|label| label["message"] == "the argument-selected path may wait here")
                    .unwrap_or_else(|| panic!("{text}"));
                assert!(
                    std::path::Path::new(selected["path"].as_str().unwrap()).ends_with("worker.wi"),
                    "{text}"
                );
                assert_eq!(
                    selected["span"]["line"],
                    padding.len() + if flag == "true" { 2 } else { 3 },
                    "{text}"
                );
            }
        }
    }
}

#[test]
fn lock_wait_scalar_advice_requires_safe_alternative() {
    for (extra, advice) in [("", true), ("c.get();", false)] {
        let fixture = Fixture::new(&format!(
            "fn leaf(c:BlockingCell<i64>,wait:bool) {{ {extra} if wait {{ c.get(); }} }}              fn outer(c:BlockingCell<i64>) {{ let m=Mutex::new(0); lock m as x {{ leaf(c,true); }} }} fn main() {{}}"
        ));
        let output = fixture.command("check");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{stderr}");
        assert_eq!(
            stderr.contains("passing false for argument 2 selects a non-waiting path"),
            advice,
            "{stderr}"
        );
    }
}

#[test]
fn lock_wait_scalar_typed_enum_advice() {
    let fixture = Fixture::new(
        "enum Mode { Poll, Wait } fn leaf(c:BlockingCell<i64>,mode:Mode) { if mode == Mode::Wait { c.get(); } }          fn outer(c:BlockingCell<i64>,unknown:Mode) { let m=Mutex::new(0); lock m as x { leaf(c,unknown); } } fn main() {}",
    );
    let output = fixture.command("check");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("passing Mode::Poll for argument 2 selects a non-waiting path"),
        "{stderr}"
    );
}

#[test]
fn lock_wait_scalar_payload_equality_remains_unknown() {
    for comparison in ["mode == Mode::Value(0)", "mode != Mode::Value(1)"] {
        let fixture = Fixture::new(&format!(
            "enum Mode {{ Value(i64), Empty }} fn leaf(c:BlockingCell<i64>,mode:Mode) {{ if {comparison} {{ }} else {{ c.get(); }} }} fn outer(c:BlockingCell<i64>) {{ let m=Mutex::new(0); lock m as x {{ leaf(c,Mode::Value(1)); }} }} fn main() {{}}"
        ));
        let output = fixture.command("check");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("E2604"), "{comparison}: {stderr}");
    }
}

#[test]
fn lock_wait_scalar_lambda_arguments() {
    for (argument, rejected) in [("false", false), ("true", true), ("unknown", true)] {
        let fixture = Fixture::new(&format!(
            "fn outer(c:BlockingCell<i64>,unknown:bool) {{ let helper=|cell:BlockingCell<i64>,wait:bool| {{ if wait {{ cell.get(); }} }}; let m=Mutex::new(0); lock m as x {{ helper(c,{argument}); }} }} fn main() {{}}"
        ));
        let output = fixture.command("check");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.contains("E2604"), rejected, "{argument}: {stderr}");
        if !rejected {
            assert!(output.status.success(), "{stderr}");
        }
    }
}

#[test]
fn lock_wait_scalar_nested_lambda_forwarding() {
    for (argument, rejected) in [("false", false), ("true", true)] {
        let fixture = Fixture::new(&format!(
            "fn outer(c:BlockingCell<i64>) {{ let helper=|cell:BlockingCell<i64>,wait:bool| {{ let nested=|value:BlockingCell<i64>,flag:bool| {{ if flag {{ value.get(); }} }}; nested(cell,wait); }}; let m=Mutex::new(0); lock m as x {{ helper(c,{argument}); }} }} fn main() {{}}"
        ));
        let output = fixture.command("check");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.contains("E2604"), rejected, "{argument}: {stderr}");
        if !rejected {
            assert!(output.status.success(), "{stderr}");
        }
    }
}

#[test]
fn lock_wait_scalar_lambda_mutation_ranges() {
    for (assignment, rejected) in [("", false), ("selected=true;", true)] {
        let fixture = Fixture::new(&format!(
            "fn outer(c:BlockingCell<i64>) {{ let sibling=|wait:bool| {{ let mut selected=wait; selected=true; }}; let helper=|cell:BlockingCell<i64>,wait:bool| {{ let mut selected=wait; {assignment} if selected {{ cell.get(); }} }}; let m=Mutex::new(0); lock m as x {{ helper(c,false); }} }} fn main() {{}}"
        ));
        let output = fixture.command("check");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.contains("E2604"), rejected, "{assignment}: {stderr}");
        if !rejected {
            assert!(output.status.success(), "{stderr}");
        }
    }
}

#[test]
fn lock_wait_scalar_payload_construction_is_not_a_wait() {
    let fixture = Fixture::new(
        "enum Mode { Value(i64), Empty } fn helper(c:BlockingCell<i64>,wait:bool) { let value=Mode::Value(1); if wait { c.get(); } } fn outer(c:BlockingCell<i64>) { let m=Mutex::new(0); lock m as x { helper(c,false); } } fn main() {}",
    );
    let output = fixture.command("check");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn lock_wait_scalar_callable_union_keeps_independent_safe_proof() {
    for (second, rejected) in [("", false), ("c.get();", true)] {
        let fixture = Fixture::new(&format!(
            "fn first(c:BlockingCell<i64>) {{}} fn second(c:BlockingCell<i64>) {{ {second} }} fn outer(c:BlockingCell<i64>,choice:bool) {{ let callback=choice ? first : second; let m=Mutex::new(0); lock m as x {{ callback(c); }} }} fn main() {{}}"
        ));
        let output = fixture.command("check");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.contains("E2604"), rejected, "{second}: {stderr}");
        if !rejected {
            assert!(output.status.success(), "{stderr}");
        }
    }
}

#[test]
fn lock_wait_scalar_imported_enum_aliases() {
    for (argument, rejected) in [
        ("Rank::Poll", false),
        ("worker::Mode::Poll", false),
        ("Rank::Wait", true),
        ("unknown", true),
    ] {
        let fixture = Fixture::new(&format!(
            "import worker; import worker::Mode as Rank; fn outer(c:BlockingCell<i64>,unknown:Rank) {{ let m=Mutex::new(0); lock m as x {{ worker::helper(c,{argument}); }} }} fn main() {{}}"
        ));
        fs::write(fixture.0.join("worker.wi"), "pub enum Mode { Poll, Wait } pub fn helper(c:BlockingCell<i64>,mode:Mode) { if mode == Mode::Wait { c.get(); } }").unwrap();
        let output = fixture.command("check");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.contains("E2604"), rejected, "{argument}: {stderr}");
        if !rejected {
            assert!(output.status.success(), "{stderr}");
        }
    }
}

#[test]
fn lock_wait_scalar_callable_union_forwards_arguments() {
    for (flag, rejected) in [("false", false), ("true", true), ("choice", true)] {
        let fixture = Fixture::new(&format!(
            "fn first(c:BlockingCell<i64>,wait:bool) {{ if wait {{ c.get(); }} }} fn second(c:BlockingCell<i64>,wait:bool) {{ if wait {{ c.get(); }} }} fn apply(f:fn(BlockingCell<i64>,bool),c:BlockingCell<i64>,wait:bool) {{ f(c,wait); }} fn outer(c:BlockingCell<i64>,choice:bool) {{ let callback=choice ? first : second; let m=Mutex::new(0); lock m as x {{ apply(callback,c,{flag}); }} }} fn main() {{}}"
        ));
        let output = fixture.command("check");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.contains("E2604"), rejected, "{flag}: {stderr}");
        if !rejected {
            assert!(output.status.success(), "{stderr}");
        }
    }
}

#[test]
fn lock_wait_scalar_imported_callable_union() {
    for (flag, rejected) in [("false", false), ("true", true), ("choice", true)] {
        let fixture = Fixture::new(&format!(
            "import worker; fn first(c:BlockingCell<i64>,wait:bool) {{ if wait {{ c.get(); }} }} fn second(c:BlockingCell<i64>,wait:bool) {{ if wait {{ c.get(); }} }} fn outer(c:BlockingCell<i64>,choice:bool) {{ let callback=choice ? first : second; let m=Mutex::new(0); lock m as x {{ worker::apply(callback,c,{flag}); }} }} fn main() {{}}"
        ));
        fs::write(fixture.0.join("worker.wi"), "pub fn apply(f:fn(BlockingCell<i64>,bool),c:BlockingCell<i64>,flag:bool) { f(c,flag); }").unwrap();
        let output = fixture.command("check");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.contains("E2604"), rejected, "{flag}: {stderr}");
        if !rejected {
            assert!(output.status.success(), "{stderr}");
        }
    }
}

#[test]
fn lock_wait_scalar_reference_invalidation() {
    for (prelude, rejected) in [("", false), ("change(&mut wait);", true)] {
        let fixture = Fixture::new(&format!(
            "fn change(flag:&mut bool) {{ flag=true; }} fn leaf(c:BlockingCell<i64>,flag:bool) {{ if flag {{ c.get(); }} }} fn outer(c:BlockingCell<i64>) {{ let mut wait=false; {prelude} let m=Mutex::new(0); lock m as x {{ leaf(c,wait); }} }} fn main() {{}}"
        ));
        let output = fixture.command("check");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.contains("E2604"), rejected, "{prelude}: {stderr}");
        assert!(!stderr.contains("E0301"), "{stderr}");
        if !rejected {
            assert!(output.status.success(), "{stderr}");
        }
    }
}

#[test]
fn lock_wait_scalar_early_return_selects_path() {
    for (flag, rejected) in [("false", false), ("true", true), ("unknown", true)] {
        let fixture = Fixture::new(&format!(
            "fn leaf(c:BlockingCell<i64>,wait:bool) {{ if !wait {{ return; }} c.get(); }} fn outer(c:BlockingCell<i64>,unknown:bool) {{ let m=Mutex::new(0); lock m as x {{ leaf(c,{flag}); }} }} fn main() {{}}"
        ));
        let output = fixture.command("check");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.contains("E2604"), rejected, "{flag}: {stderr}");
        if !rejected {
            assert!(output.status.success(), "{stderr}");
        }
    }
}

#[test]
fn lock_wait_scalar_match_arm_early_return() {
    for (flag, rejected) in [("false", false), ("true", true), ("unknown", true)] {
        let fixture = Fixture::new(&format!(
            "enum Mode {{ Run, Skip }} fn leaf(c:BlockingCell<i64>,wait:bool) {{ match Mode::Run {{ Mode::Run => {{ if !wait {{ return; }} c.get(); }}, Mode::Skip => {{}} }} }} fn outer(c:BlockingCell<i64>,unknown:bool) {{ let m=Mutex::new(0); lock m as x {{ leaf(c,{flag}); }} }} fn main() {{}}"
        ));
        let output = fixture.command("check");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.contains("E2604"), rejected, "{flag}: {stderr}");
        if !rejected {
            assert!(output.status.success(), "{stderr}");
        }
    }
}

#[test]
fn lock_wait_scalar_match_return_gates_following_statements() {
    for (flag, rejected) in [("false", false), ("true", true), ("unknown", true)] {
        let fixture = Fixture::new(&format!(
            "fn leaf(c:BlockingCell<i64>,wait:bool) {{ match wait {{ false => {{ return; }}, true => {{}} }} c.get(); }} fn outer(c:BlockingCell<i64>,unknown:bool) {{ let m=Mutex::new(0); lock m as x {{ leaf(c,{flag}); }} }} fn main() {{}}"
        ));
        let output = fixture.command("check");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.contains("E2604"), rejected, "{flag}: {stderr}");
        if !rejected {
            assert!(output.status.success(), "{stderr}");
        }
    }
}

#[test]
fn lock_wait_scalar_checked_returned_and_stored_targets() {
    for setup in [
        "let callback=make();",
        "let holder=new Holder(leaf); let callback=holder.callback;",
        "let callbacks=[leaf]; let callback=callbacks[0];",
    ] {
        for (flag, rejected) in [("false", false), ("true", true), ("unknown", true)] {
            let fixture = Fixture::new(&format!(
                "class Holder {{ pub callback:fn(BlockingCell<i64>,bool); }} fn leaf(c:BlockingCell<i64>,wait:bool) {{ if wait {{ c.get(); }} }} fn make()->fn(BlockingCell<i64>,bool) {{ return leaf; }} fn outer(c:BlockingCell<i64>,unknown:bool) {{ {setup} let m=Mutex::new(0); lock m as x {{ callback(c,{flag}); }} }} fn main() {{}}"
            ));
            let output = fixture.command("check");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                stderr.contains("E2604"),
                rejected,
                "{setup} {flag}: {stderr}"
            );
            if !rejected {
                assert!(output.status.success(), "{stderr}");
            }
        }
    }
}

#[test]
fn lock_wait_scalar_stored_targets_inside_forwarding_helper() {
    for (storage, parameter, argument, setup, pass) in [
        (
            "class Holder { pub callback:fn(BlockingCell<i64>,bool); }",
            "holder:Holder",
            "new Holder(leaf)",
            "let callback=holder.callback;",
            "value",
        ),
        (
            "import std::collections::Array;",
            "callbacks:&mut Array<fn(BlockingCell<i64>,bool)>",
            "[leaf]",
            "let callback=callbacks[0];",
            "&mut value",
        ),
    ] {
        for (flag, rejected) in [("false", false), ("true", true), ("unknown", true)] {
            let fixture = Fixture::new(&format!(
                "{storage} fn leaf(c:BlockingCell<i64>,wait:bool) {{ if wait {{ c.get(); }} }} fn apply({parameter},c:BlockingCell<i64>,wait:bool) {{ {setup} callback(c,wait); }} fn outer(c:BlockingCell<i64>,unknown:bool) {{ let mut value={argument}; let m=Mutex::new(0); lock m as x {{ apply({pass},c,{flag}); }} }} fn main() {{}}"
            ));
            let output = fixture.command("check");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                stderr.contains("E2604"),
                rejected,
                "{setup} {flag}: {stderr}"
            );
            if !rejected {
                assert!(output.status.success(), "{stderr}");
            }
        }
    }
}

#[test]
fn lock_wait_scalar_captured_flags() {
    for (flag, rejected) in [("false", false), ("true", true), ("unknown", true)] {
        for body in [
            "let callback=|| { if wait { c.get(); } }; callback();",
            "let outer=|| { let inner=|| { if wait { c.get(); } }; inner(); }; outer();",
        ] {
            let fixture = Fixture::new(&format!(
                "fn helper(c:BlockingCell<i64>,wait:bool) {{ {body} }} fn outer(c:BlockingCell<i64>,unknown:bool) {{ let m=Mutex::new(0); lock m as x {{ helper(c,{flag}); }} }} fn main() {{}}"
            ));
            let output = fixture.command("check");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                stderr.contains("E2604"),
                rejected,
                "{body} {flag}: {stderr}"
            );
            if !rejected {
                assert!(output.status.success(), "{stderr}");
            }
        }
    }
}

#[test]
fn lock_wait_scalar_captured_unions_and_imports() {
    for imported in [false, true] {
        for (flag, rejected) in [("false", false), ("true", true), ("unknown", true)] {
            let helper = "pub fn helper(c:BlockingCell<i64>,wait:bool,choice:bool) { let first=|| { if wait { c.get(); } }; let second=|| { if wait { c.get(); } }; let callback=choice ? first : second; callback(); }";
            let (prefix, call) = if imported {
                ("import worker;", "worker::helper")
            } else {
                (helper, "helper")
            };
            let fixture = Fixture::new(&format!(
                "{prefix} fn outer(c:BlockingCell<i64>,unknown:bool) {{ let m=Mutex::new(0); lock m as x {{ {call}(c,{flag},unknown); }} }} fn main() {{}}"
            ));
            if imported {
                fs::write(fixture.0.join("worker.wi"), helper).unwrap();
            }
            let output = fixture.command("check");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                stderr.contains("E2604"),
                rejected,
                "imported={imported}, flag={flag}: {stderr}"
            );
            if !rejected {
                assert!(output.status.success(), "{stderr}");
            }
        }
    }
}

#[test]
fn lock_wait_scalar_returned_closure_capture_stages() {
    for imported in [false, true] {
        for (flag, rejected) in [("false", false), ("true", true), ("unknown", true)] {
            let helper = "pub fn make(c:BlockingCell<i64>,wait:bool)->fn() { return || { if wait { c.get(); } }; } pub fn forward(c:BlockingCell<i64>,wait:bool)->fn() { return make(c,wait); }";
            let (prefix, call) = if imported {
                ("import worker;", "worker::forward")
            } else {
                (helper, "forward")
            };
            let fixture = Fixture::new(&format!(
                "{prefix} fn outer(c:BlockingCell<i64>,unknown:bool) {{ let callback={call}(c,{flag}); let m=Mutex::new(0); lock m as x {{ callback(); }} }} fn main() {{}}"
            ));
            if imported {
                fs::write(fixture.0.join("worker.wi"), helper).unwrap();
            }
            let output = fixture.command("check");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                stderr.contains("E2604"),
                rejected,
                "imported={imported} {flag}: {stderr}"
            );
            if !rejected {
                assert!(output.status.success(), "{stderr}");
            }
        }
    }
}

#[test]
fn lock_wait_scalar_returned_closures_follow_guards_and_nested_stages() {
    for (helper, setup) in [
        (
            "fn make(c:BlockingCell<i64>,wait:bool)->fn() { if wait { return || { c.get(); }; } return || {}; }",
            "let callback=make(c,FLAG);",
        ),
        (
            "fn make(c:BlockingCell<i64>,wait:bool)->fn()->fn() { return || { return || { if wait { c.get(); } }; }; }",
            "let stage=make(c,FLAG); let callback=stage();",
        ),
    ] {
        for (flag, rejected) in [("false", false), ("true", true), ("unknown", true)] {
            let setup = setup.replace("FLAG", flag);
            let fixture = Fixture::new(&format!(
                "{helper} fn outer(c:BlockingCell<i64>,unknown:bool) {{ {setup} let m=Mutex::new(0); lock m as x {{ callback(); }} }} fn main() {{}}"
            ));
            let output = fixture.command("check");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                stderr.contains("E2604"),
                rejected,
                "{helper} {flag}: {stderr}"
            );
            if !rejected {
                assert!(output.status.success(), "{stderr}");
            }
        }
    }
}

#[test]
fn lock_wait_scalar_imported_capture_only_edits_invalidate() {
    let fixture = Fixture::new(
        "import worker; fn outer(c:BlockingCell<i64>) { let callback=worker::make(c); let m=Mutex::new(0); lock m as x { callback(); } } fn main() {}",
    );
    for (flag, rejected) in [("false", false), ("true", true), ("false", false)] {
        fs::write(fixture.0.join("worker.wi"),format!("fn unrelated(c:BlockingCell<i64>) {{ c.get(); }} pub fn make(c:BlockingCell<i64>)->fn() {{ let wait={flag}; return || {{ if wait {{ c.get(); }} }}; }}")).unwrap();
        for _ in 0..2 {
            let output = fixture.command("check");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(stderr.contains("E2604"), rejected, "{flag}: {stderr}");
            if !rejected {
                assert!(output.status.success(), "{stderr}");
            }
        }
    }
}

#[test]
fn lock_wait_scalar_nested_expression_returns_gate_effects() {
    for expression in [
        "true ? (match wait { false => { return; }, true => true }) : true",
        "true && (match wait { false => { return; }, true => true })",
        "false || (match wait { false => { return; }, true => true })",
        "!(match wait { false => { return; }, true => true })",
    ] {
        for (flag, rejected) in [("false", false), ("true", true), ("unknown", true)] {
            let fixture = Fixture::new(&format!(
                "fn leaf(c:BlockingCell<i64>,wait:bool) {{ let result={expression}; c.get(); }} fn outer(c:BlockingCell<i64>,unknown:bool) {{ let m=Mutex::new(0); lock m as x {{ leaf(c,{flag}); }} }} fn main() {{}}"
            ));
            let output = fixture.command("check");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                stderr.contains("E2604"),
                rejected,
                "{expression}, {flag}: {stderr}"
            );
            if !rejected {
                assert!(output.status.success(), "{expression}: {stderr}");
            }
        }
    }
}

#[test]
fn lock_wait_scalar_returns_do_not_erase_possible_waits() {
    for body in [
        "while wait { return; } c.get();",
        "if wait { return; } c.get();",
        "let value = wait ? (match wait { true => { return; }, false => true }) : true; c.get();",
        "let value = wait && (match wait { true => { return; }, false => true }); c.get();",
    ] {
        for flag in ["false", "unknown"] {
            let fixture = Fixture::new(&format!(
                "fn leaf(c:BlockingCell<i64>,wait:bool) {{ {body} }} fn outer(c:BlockingCell<i64>,unknown:bool) {{ let m=Mutex::new(0); lock m as x {{ leaf(c,{flag}); }} }} fn main() {{}}"
            ));
            let output = fixture.command("check");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains("E2604"), "{body}, {flag}: {stderr}");
        }
    }
}

#[test]
fn lock_wait_scalar_deferred_imported_call_keeps_arguments() {
    let fixture = Fixture::new(
        "import worker; fn target(c:BlockingCell<i64>,wait:bool) { if wait { c.get(); } } fn outer(c:BlockingCell<i64>,unknown:bool) { worker::locked(target,c,unknown); } fn main() {}",
    );
    for (argument, rejected) in [
        ("false", false),
        ("true", true),
        ("unknown", true),
        ("false", false),
    ] {
        fs::write(fixture.0.join("worker.wi"), format!("pub fn locked(f:fn(BlockingCell<i64>,bool),c:BlockingCell<i64>,unknown:bool) {{ let m=Mutex::new(0); lock m as x {{ f(c,{argument}); }} }}")).unwrap();
        for _ in 0..2 {
            let output = fixture.command("check");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(stderr.contains("E2604"), rejected, "{argument}: {stderr}");
            if !rejected {
                assert!(output.status.success(), "{argument}: {stderr}");
            }
        }
    }
}

#[test]
fn lock_wait_scalar_deferred_discovery_order_and_forwarding() {
    for reverse in [false, true] {
        for (argument, rejected) in [("false", false), ("true", true)] {
            let imports = if reverse {
                "import waiting; import safe;"
            } else {
                "import safe; import waiting;"
            };
            let fixture = Fixture::new(&format!("{imports} fn main() {{}}"));
            fs::write(fixture.0.join("worker.wi"), format!("fn forward(f:fn(BlockingCell<i64>,bool),c:BlockingCell<i64>,wait:bool) {{ f(c,wait); }} pub fn locked(f:fn(BlockingCell<i64>,bool),c:BlockingCell<i64>) {{ let m=Mutex::new(0); lock m as x {{ forward(f,c,{argument}); }} }}")).unwrap();
            for (module, body) in [("safe", ""), ("waiting", "if wait { c.get(); }")] {
                fs::write(fixture.0.join(format!("{module}.wi")), format!("import worker; fn target(c:BlockingCell<i64>,wait:bool) {{ {body} }} pub fn supply(c:BlockingCell<i64>) {{ worker::locked(target,c); }}")).unwrap();
            }
            for _ in 0..2 {
                let output = fixture.command("check");
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert_eq!(
                    stderr.contains("E2604"),
                    rejected,
                    "reverse={reverse}, {argument}: {stderr}"
                );
                if !rejected {
                    assert!(output.status.success(), "{stderr}");
                }
            }
        }
    }
}

#[test]
fn lock_wait_scalar_stored_captures_keep_checked_projections() {
    for storage in [
        "let values=[callback]; let selected=values[0];",
        "let holder=new Holder(callback); let selected=holder.callback;",
        "let holders=[new Holder(callback)]; let selected=holders[0].callback;",
        "let holder=new Nested(new Holder(callback)); let selected=holder.inner.callback;",
        "let holder=unknown ? new Holder(callback) : new Holder(|| {}); let selected=holder.callback;",
        "let holder=unknown ? new Nested(new Holder(callback)) : new Nested(new Holder(|| {})); let selected=holder.inner.callback;",
    ] {
        for (flag, rejected) in [("false", false), ("true", true), ("unknown", true)] {
            let fixture = Fixture::new(&format!(
                "class Holder {{ pub callback:fn(); }} class Nested {{ pub inner:Holder; }} fn outer(c:BlockingCell<i64>,unknown:bool) {{ let wait={flag}; let callback=|| {{ if wait {{ c.get(); }} }}; {storage} let m=Mutex::new(0); lock m as x {{ selected(); }} }} fn main() {{}}"
            ));
            let output = fixture.command("check");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                stderr.contains("E2604"),
                rejected,
                "{storage}, {flag}: {stderr}"
            );
            if !rejected {
                assert!(output.status.success(), "{storage}: {stderr}");
            }
        }
    }
}

#[test]
fn lock_wait_scalar_match_values_preserve_selected_captures() {
    for selection in [
        "let selected=match wait { false => quiet, true => waiting };",
        "let selected=match Mode::Skip { Mode::Skip => quiet, Mode::Run => waiting };",
    ] {
        for (flag, rejected) in [("false", false), ("true", true), ("unknown", true)] {
            let expected = rejected && !selection.contains("Mode::Skip");
            let fixture = Fixture::new(&format!(
                "enum Mode {{ Skip, Run }} fn outer(c:BlockingCell<i64>,unknown:bool) {{ let wait={flag}; let quiet=|| {{}}; let waiting=|| {{ c.get(); }}; {selection} let m=Mutex::new(0); lock m as x {{ selected(); }} }} fn main() {{}}"
            ));
            let output = fixture.command("check");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                stderr.contains("E2604"),
                expected,
                "{selection}, {flag}: {stderr}"
            );
            if !expected {
                assert!(output.status.success(), "{stderr}");
            }
        }
    }
}

#[test]
fn lock_wait_scalar_stored_capture_mutations_remain_conservative() {
    for storage in [
        "let mut holder=new Nested(new Holder(quiet)); holder.inner.callback=waiting; let selected=holder.inner.callback;",
        "let mut values:Array<fn()>=[quiet]; values[0]=waiting; let selected=values[0];",
    ] {
        let fixture = Fixture::new(&format!(
            "import std::collections::Array; class Holder {{ pub callback:fn(); }} class Nested {{ pub inner:Holder; }} fn outer(c:BlockingCell<i64>) {{ let quiet=|| {{}}; let waiting=|| {{ c.get(); }}; {storage} let m=Mutex::new(0); lock m as x {{ selected(); }} }} fn main() {{}}"
        ));
        let output = fixture.command("check");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("E2604"), "{storage}: {stderr}");
    }
}

#[test]
fn lock_wait_scalar_spawn_masks_only_the_invocation() {
    for (body, rejected) in [
        ("let task=spawn waiting(c);", false),
        ("let callback=waiting; let task=spawn callback(c);", false),
        ("let task=spawn consume(c.get());", true),
    ] {
        let fixture = Fixture::new(&format!(
            "fn waiting(c:BlockingCell<i64>) {{ c.get(); }} fn consume(value:i64) {{}} fn launch(c:BlockingCell<i64>) {{ {body} }} fn outer(c:BlockingCell<i64>) {{ let m=Mutex::new(0); lock m as x {{ launch(c); }} }} fn main() {{}}"
        ));
        let output = fixture.command("check");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.contains("E2604"), rejected, "{body}: {stderr}");
        if !rejected {
            assert!(output.status.success(), "{stderr}");
        }
    }
}

#[test]
fn lock_wait_scalar_builtin_callbacks_keep_captured_arguments() {
    for (flag, rejected) in [("false", false), ("true", true), ("unknown", true)] {
        let fixture = Fixture::new(&format!(
            "fn leaf(c:BlockingCell<i64>,wait:bool) {{ if wait {{ c.get(); }} }} fn helper(c:BlockingCell<i64>,wait:bool) {{ let result=Option::Some(7).map(|value:i64| {{ leaf(c,wait); return value; }}).unwrap_or(0); }} fn outer(c:BlockingCell<i64>,unknown:bool) {{ let m=Mutex::new(0); lock m as x {{ helper(c,{flag}); }} }} fn main() {{}}"
        ));
        let output = fixture.command("check");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.contains("E2604"), rejected, "{flag}: {stderr}");
        if !rejected {
            assert!(output.status.success(), "{stderr}");
        }
    }
}

#[test]
fn lock_wait_scalar_constructors_and_default_methods() {
    for (declaration, invocation) in [
        (
            "class Worker { pub init(self,c:BlockingCell<i64>,wait:bool) { if wait { c.get(); } } }",
            "new Worker(c,FLAG)",
        ),
        (
            "interface Work { fn apply(self,c:BlockingCell<i64>,wait:bool) { if wait { c.get(); } } } class Worker implements Work {}",
            "worker.apply(c,FLAG)",
        ),
    ] {
        for (flag, rejected) in [("false", false), ("true", true), ("unknown", true)] {
            let call = invocation.replace("FLAG", flag);
            let fixture = Fixture::new(&format!(
                "{declaration} fn outer(worker:Worker,c:BlockingCell<i64>,unknown:bool) {{ let m=Mutex::new(0); lock m as x {{ {call}; }} }} fn main() {{}}"
            ));
            let output = fixture.command("check");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                stderr.contains("E2604"),
                rejected,
                "{declaration} {flag}: {stderr}"
            );
            if !rejected {
                assert!(output.status.success(), "{stderr}");
            }
        }
    }
}

#[test]
fn relative_io_contract_driver_modules() {
    for own_io in [false, true] {
        for callback_io in [false, true] {
            for caller_contract in [false, true] {
                let fixture = Fixture::new(&format!(
                    "import helper::apply; {} fn user()->i64{{return apply(|v:i64|{{{} return v;}},1);}} fn main(){{user();}}",
                    if caller_contract {
                        "@effects(no_io)"
                    } else {
                        ""
                    },
                    if callback_io { "println(v);" } else { "" }
                ));
                fs::write(fixture.0.join("helper.wi"), format!("@effects(no_io_except_callbacks) pub fn apply(f:fn(i64)->i64,x:i64)->i64{{{} return f(x);}}", if own_io {"println(x);"} else {""})).unwrap();
                let output = fixture.command("check");
                assert_eq!(
                    output.status.success(),
                    !(own_io || callback_io && caller_contract),
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
    }
}

#[test]
fn fault_only_no_alloc_surface_matrix() {
    for (params, result, expression) in [
        ("x:i64", "i64", "i64::abs(x)"),
        ("x:i64", "i64", "i64::clamp(x,0,9)"),
        ("x:f64", "f64", "f64::clamp(x,0.0,9.0)"),
        ("x:i64", "i64", "i64::min(x,9)"),
        ("x:i64", "i64", "i64::max(x,0)"),
        ("x:Array<i64>", "i64", "x.len()"),
        ("x:FrozenArray<i64>", "i64", "x.len()"),
        ("x:Array<i64>", "i64", "x[0]"),
        ("x:&mut Array<i64>", "i64", "x[0] = 4; return x[0];"),
        ("x:&mut Array<i64>", "i64", "write(&mut x[0]); return x[0];"),
        ("x:String", "i64", "x.byte_at(0)"),
        (
            "x:String",
            "i64",
            "let f = |y:String| -> i64 { return y.byte_at(0); }; return f(x);",
        ),
        (
            "x:Array<i64>",
            "i64",
            "let f = |y:Array<i64>| -> i64 { return y.len(); }; return f(x);",
        ),
        (
            "x:Array<i64>",
            "i64",
            "let f = |y:Array<i64>| -> i64 { return y[0]; }; return f(x);",
        ),
        ("x:i64", "i64", "i64::abs(i64::clamp(x,0,9))"),
        (
            "x:i64",
            "i64",
            "let f = |y:i64| -> i64 { return i64::abs(y); }; return f(x);",
        ),
        (
            "x:i64",
            "i64",
            "let f = |y:i64| -> i64 { return i64::clamp(y,0,9); }; return f(x);",
        ),
        (
            "x:f64",
            "f64",
            "let f = |y:f64| -> f64 { return f64::clamp(y,0.0,9.0); }; return f(x);",
        ),
    ] {
        let expression = if expression.contains("return") {
            expression.to_owned()
        } else {
            format!("return {expression};")
        };
        let arg = if params.contains("&mut") {
            "&mut x"
        } else {
            "x"
        };
        for wrapper in [false, true] {
            let body = if wrapper {
                format!(
                    "fn helper({params})->{result} {{ {expression} }} @effects(no_alloc) fn f({params})->{result} {{ return helper({arg}); }}"
                )
            } else {
                format!("@effects(no_alloc) fn f({params})->{result} {{ {expression} }}")
            };
            let fixture = Fixture::new(&format!(
                "import std::collections::Array; fn write(r:&mut i64) {{ r = 4; }} {body} fn main() {{}}"
            ));
            let out = fixture.command("check");
            assert!(
                out.status.success(),
                "{body}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}

#[test]
fn fault_only_no_alloc_example_runs() {
    let fixture = Fixture::new(include_str!("../example/fault_only_no_alloc.wi"));
    let out = fixture.command("run");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(text.lines().take(3).collect::<Vec<_>>(), ["3", "9", "0.0"]);
}

#[test]
fn fault_only_contract_negative_controls() {
    for source in [
        "@effects(no_alloc) fn f(x:i64)->String { return x.to_string(); }",
        "@effects(no_alloc) fn f(x:String)->String { return x+x; }",
        "@effects(no_panic) fn f(x:i64)->i64 { return i64::abs(x); }",
        "@effects(no_panic) fn f(x:i64)->i64 { return i64::clamp(x,0,9); }",
        "@effects(no_panic) fn f(x:f64)->f64 { return f64::clamp(x,0.0,9.0); }",
        "@effects(no_alloc) fn f(x:i64)->i64 { println(x); return i64::abs(x.to_string().len()); }",
    ] {
        let fixture = Fixture::new(&format!("{source} fn main() {{}}"));
        let out = fixture.command("check");
        assert!(!out.status.success(), "{source}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("E2610"),
            "{out:?}"
        );
    }
    for (expression, message) in [
        (
            "i64::abs(-9223372036854775807 - 1)",
            "integer overflow: i64::abs",
        ),
        ("i64::clamp(1,9,0)", "invalid bounds: i64::clamp"),
        ("f64::clamp(1.0,9.0,0.0)", "invalid bounds: f64::clamp"),
    ] {
        let fixture = Fixture::new(&format!(
            "@effects(no_alloc) fn f() {{ {expression}; }} fn main() {{ f(); }}"
        ));
        assert!(fixture.command("check").status.success());
        let out = fixture.command("run");
        assert!(!out.status.success(), "fault was lost: {expression}");
        assert!(!String::from_utf8_lossy(&out.stderr).contains("E2610"));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(message),
            "{out:?}"
        );
    }
}
