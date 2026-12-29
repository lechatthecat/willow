use super::*;

const EXAMPLE: &str = include_str!("../../../tests/regressions/async_string_reference.wi");

// Both dispatch paths can select an async body despite a synchronous signature.
fn dispatch_reference_source(interface: bool, mode: &str, ty: &str, body: &str) -> String {
    let declarations = if interface {
        format!(
            "interface Reading extends Sync {{ fn read(self, text: {mode} {ty}) -> String; }}\n            open class Parent {{ pub fn read(self, text: {mode} {ty}) -> String {{ yield(); return \"done\"; }} }}\n            class Reader extends Parent implements Reading {{}}"
        )
    } else {
        format!(
            "open class Reading {{ pub open fn read(self, text: {mode} {ty}) -> String {{ return value(); }} }}\n            class Reader extends Reading {{ pub override fn read(self, text: {mode} {ty}) -> String {{ yield(); return \"done\"; }} }}"
        )
    };
    format!(
        "fn inspect(x: &String) {{}} fn replace(x: &mut String) {{ x = \"changed\"; }} fn consume(t: Task<String>) {{}} fn value() -> String {{ return \"done\"; }} {declarations}\n        fn main() {{ let reader: Reading = new Reader(); {body} }}"
    )
}

fn importer_dispatch_project(
    interface: bool,
    mode: &str,
    ty: &str,
    body: &str,
) -> (String, String) {
    let declaration = if interface {
        format!(
            "pub interface Reading extends Sync {{ fn read(self, text: {mode} {ty}) -> String; }}"
        )
    } else {
        format!(
            "pub open class Reading {{ pub open fn read(self, text: {mode} {ty}) -> String {{ return value(); }} }} fn value() -> String {{ return \"independent\"; }}"
        )
    };
    let api = format!(
        "module api; import std::collections::Array; {declaration} fn inspect(x: &String) {{}} fn replace(x: &mut String) {{ x = \"changed\"; }}\n        pub fn use_reader(reader: Reading) {{ {body} }}"
    );
    let relation = if interface { "implements" } else { "extends" };
    let modifier = if interface { "" } else { "override" };
    let result = if ty == "String" { "text" } else { "\"done\"" };
    let main = format!(
        "import std::collections::Array; import api::Reading; import api::use_reader;\n        class Reader {relation} Reading {{ pub {modifier} fn read(self, text: {mode} {ty}) -> String {{ yield(); gc_minor_collect(); gc_collect(); return {result}; }} }}\n        fn main() {{ use_reader(new Reader()); }}"
    );
    (api, main)
}

#[test]
fn async_gc_reference_importer_dispatch_diagnostics() {
    for interface in [false, true] {
        for (body, code) in [
            ("let task = spawn reader.read(&mut text);", "E1708"),
            ("spawn reader.read(&mut text);", "E1708"),
            (
                "let task = spawn reader.read(&mut text); inspect(&text); task.join();",
                "E1706",
            ),
            (
                "let task = spawn reader.read(&mut text); replace(&mut text); task.join();",
                "E1706",
            ),
            (
                "let task = spawn reader.read(&mut text); let other = spawn reader.read(&mut text); task.join(); other.join();",
                "E1706",
            ),
        ] {
            let (api, main) = importer_dispatch_project(
                interface,
                "&mut",
                "String",
                &format!("let mut text = \"local\" + \" string\"; {body}"),
            );
            let out = compile_temp_project_error_stderr(
                &[("api.wi", &api), ("main.wi", &main)],
                "main.wi",
            );
            assert!(out.contains(code), "interface={interface} {body}: {out}");
        }
        for mode in ["&", "&mut", ""] {
            let arg = match mode {
                "" => "text",
                "&" => "&text",
                _ => "&mut text",
            };
            let (api, main) = importer_dispatch_project(
                interface,
                mode,
                "Array<String>",
                &format!("let mut text: Array<String> = [\"value\"]; spawn reader.read({arg});"),
            );
            let out = compile_temp_project_error_stderr(
                &[("api.wi", &api), ("main.wi", &main)],
                "main.wi",
            );
            // A by-value non-Sync argument is a task loan: it needs a
            // statically known async target, which dynamic dispatch lacks.
            // A reference argument is a structural `Sync` error instead.
            let (code, expected) = if mode.is_empty() {
                (
                    "E2408",
                    "non-Sync task loans require a statically known callee",
                )
            } else {
                ("E2402", "to a spawned task")
            };
            assert!(
                out.contains(code)
                    && out.contains("not `Sync`")
                    && out.contains(expected)
                    && out.contains("api.wi"),
                "interface={interface} mode={mode}: {out}"
            );
        }
    }
}

#[test]
fn async_gc_reference_importer_dispatch_relocation() {
    for interface in [false, true] {
        for mode in ["&", "&mut"] {
            let (api, main) = importer_dispatch_project(
                interface,
                mode,
                "String",
                "let mut text = \"borrowed\" + \" string\"; let task = spawn reader.read(&mut text); let result = task.join(); println(result);",
            );
            let (out, ok) = compile_temp_project_with_env_and_run_under(
                &[("api.wi", &api), ("main.wi", &main)],
                "main.wi",
                &[],
                &[("WILLOW_GC_STRESS", "relocate")],
            );
            assert!(ok, "interface={interface} mode={mode}: {out}");
            assert_eq!(
                out, "borrowed string\n",
                "interface={interface} mode={mode}"
            );
        }
    }
}

#[test]
fn async_gc_reference_dispatch_diagnostics() {
    for interface in [false, true] {
        for (body, code) in [
            ("let task = spawn reader.read(&mut text);", "E1708"),
            ("spawn reader.read(&mut text);", "E1708"),
            (
                "let task = spawn reader.read(&mut text); consume(task);",
                "E1708",
            ),
            (
                "let task = spawn reader.read(&mut text); inspect(&text); task.join();",
                "E1706",
            ),
            (
                "let task = spawn reader.read(&mut text); replace(&mut text); task.join();",
                "E1706",
            ),
            (
                "let task = spawn reader.read(&mut text); let other = spawn reader.read(&mut text); task.join(); other.join();",
                "E1706",
            ),
        ] {
            let source = dispatch_reference_source(
                interface,
                "&mut",
                "String",
                &format!("let mut text = \"borrowed\" + \" string\"; {body}"),
            );
            let out = compile_error_stderr(&source);
            assert!(out.contains(code), "interface={interface} {body}: {out}");
        }
        for mode in ["&", "&mut"] {
            let source = dispatch_reference_source(
                interface,
                mode,
                "String",
                "let mut text = \"local\"; return spawn reader.read(&mut text);",
            )
            .replace("fn main()", "fn escape() -> Task<String>")
                + " fn main() {}";
            let out = compile_error_stderr(&source);
            assert!(
                out.contains("E1708"),
                "interface={interface} mode={mode} return escape: {out}"
            );
        }
        for (bound, code) in [("", "E2402"), ("extends Send", "E2402")] {
            let source = format!(
                "interface Payload {bound} {{}} class Data implements Payload {{}} {}",
                dispatch_reference_source(
                    interface,
                    "",
                    "Payload",
                    "let text: Payload = new Data(); spawn reader.read(text);"
                )
            );
            let out = compile_error_stderr(&source);
            assert!(
                out.contains(code),
                "interface={interface} bound={bound}: {out}"
            );
        }
        for mode in ["&", "&mut", ""] {
            let arg = match mode {
                "&" => "&text",
                "&mut" => "&mut text",
                _ => "text",
            };
            let source = dispatch_reference_source(
                interface,
                mode,
                "Array<String>",
                &format!("let mut text: Array<String> = [\"borrowed\"]; spawn reader.read({arg});"),
            );
            let source = format!("import std::collections::Array; {source}");
            let out = compile_error_stderr(&source);
            let code = if mode.is_empty() { "E2408" } else { "E2402" };
            assert!(!out.contains("E0350"), "{out}");
            assert!(
                out.contains(code) && out.contains("not `Sync`"),
                "interface={interface} mode={mode}: {out}"
            );
        }
    }
}

#[test]
fn async_gc_reference_dispatch_independent_tasks() {
    for interface in [false, true] {
        let source = dispatch_reference_source(
            interface,
            "&mut",
            "String",
            "let mut text = \"local\"; let task = reader.read(&mut text); inspect(&text); replace(&mut text); println(text); consume(task);",
        );
        let source = source
            .replace(
                "fn read(self, text: &mut String) -> String",
                "fn read(self, text: &mut String) -> Task<String>",
            )
            .replace("return value();", "return spawn value();")
            .replace("yield(); return \"done\";", "return spawn value();");
        let (out, ok) = compile_and_run_gc_stress_mode(&source, "relocate");
        assert!(ok, "interface={interface}: {out}");
        assert_eq!(out, "changed\n");
    }
    let source = r#"
        fn value() -> String { return "done"; }
        open class Base { pub open fn read(self, text: &mut String) -> Task<String> { return spawn value(); } }
        class Child extends Base {
            pub override fn read(self, text: &mut String) -> Task<String> { return spawn value(); }
            pub fn independent(self, text: &mut String) -> Task<String> { return super.read(&mut text); }
        }
        fn main() { let child = new Child(); let mut text = "local";
            let task = child.independent(&mut text); let other = child.independent(&mut text);
            println(task.join()); println(other.join());
        }
    "#;
    let (out, ok) = compile_and_run_gc_stress_mode(source, "relocate");
    assert!(ok, "{out}");
    assert_eq!(out, "done\ndone\n");
}

#[test]
fn async_gc_reference_method_without_later_caller_read() {
    for mode in ["&", "&mut"] {
        for shape in ["instance", "inherited", "suspending_argument", "static"] {
            let (declaration, receiver, call) = match shape {
                "static" => (
                    "static fn read(text",
                    "",
                    "spawn Reader::read(&mut text, 0)",
                ),
                "inherited" => (
                    "fn read(self, text",
                    "let reader = new Child();",
                    "spawn reader.read(&mut text, 0)",
                ),
                "suspending_argument" => (
                    "fn read(self, text",
                    "let reader = new Reader();",
                    "spawn reader.read(&mut text, token())",
                ),
                _ => (
                    "fn read(self, text",
                    "let reader = new Reader();",
                    "spawn reader.read(&mut text, 0)",
                ),
            };
            let source = format!(
                "open class Reader {{
                pub {declaration}: {mode} String, unused: i64) -> String {{
                    yield(); gc_minor_collect(); gc_collect(); return text;
                }}
            }} class Child extends Reader {{}}
            fn token() -> i64 {{ yield(); return 0; }}
            fn main() {{
                {receiver} let mut text = \"borrowed\" + \" string\";
                let task = {call}; let result = task.join(); println(result);
            }}"
            );
            let (out, ok) = compile_and_run_gc_stress_mode(&source, "relocate");
            assert!(ok, "{mode}/{shape}: {out}");
            assert_eq!(out, "borrowed string\n", "{mode}/{shape}");
        }
    }
    let (out, ok) = compile_temp_project_and_run(
        &[
            (
                "reader.wi",
                "module reader; pub fn read(text: &String) -> String { yield(); gc_minor_collect(); gc_collect(); return text; }",
            ),
            (
                "main.wi",
                "import reader; fn main() { let text = \"module\" + \" string\"; let task = spawn reader::read(&mut text); let result = task.join(); println(result); }",
            ),
        ],
        "main.wi",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "module string\n");
    let source = r#"
        fn value(text: String) -> String { return text; }
        open class Base {
            pub open fn read(self, text: &String) -> String { return value(text); }
        }
        class Reader extends Base {
            pub override fn read(self, text: &String) -> String {
                yield(); gc_collect(); return text;
            }
        }
        fn main() {
            let reader: Base = new Reader(); let text = "virtual" + " string";
            let task = spawn reader.read(&text); let result = task.join(); println(result);
        }
    "#;
    let (out, ok) = compile_and_run_gc_stress_mode(source, "relocate");
    assert!(ok, "{out}");
    assert_eq!(out, "virtual string\n");
    let source = r#"
        interface Reading extends Sync { fn read(self, text: &String) -> String; }
        open class AsyncParent {
            pub fn read(self, text: &String) -> String {
                yield(); gc_collect(); return text;
            }
        }
        class Child extends AsyncParent implements Reading {}
        fn main() {
            let reader: Reading = new Child(); let text = "interface" + " string";
            let task = spawn reader.read(&text); let result = task.join(); println(result);
        }
    "#;
    let (out, ok) = compile_and_run_gc_stress_mode(source, "relocate");
    assert!(ok, "{out}");
    assert_eq!(out, "interface string\n");
}

#[test]
fn async_gc_reference_example_modes() {
    for mode in ["debug", "release", "minor", "all", "relocate"] {
        let (out, ok) = match mode {
            "debug" => compile_and_run(EXAMPLE),
            "release" => compile_and_run_release(EXAMPLE),
            mode => compile_and_run_gc_stress_mode(EXAMPLE, mode),
        };
        assert!(ok, "{mode}: {out}");
        assert_eq!(
            out, "moved string\nmoved string\nreplacement\nold alias\n",
            "{mode}"
        );
    }
}

// 24 independent storage/path perspectives under relocating GC stress.
#[test]
fn async_gc_reference_paths() {
    for (ty, initial, updated, print) in [
        ("String", "\"old\"", "\"new\" + \" value\"", "x"),
        ("Element", "\"old\"", "\"new\" + \" value\"", "x"),
        (
            "Box",
            "new Box(\"old\")",
            "new Box(\"new\" + \" value\")",
            "x.value",
        ),
    ] {
        let element = ty == "Element";
        let ty = if element { "String" } else { ty };
        for shape in 0..8 {
            let body = match shape {
                0 => "update(&mut x);",
                1 => "let t = spawn update(&mut x); yield(); t.join();",
                2 => "forward(&mut x);",
                3 => "sync_forward(&mut x);",
                4 => "deferred(&mut x);",
                5 => "let s = TaskScope::new(); s.add(spawn update(&mut x)); s.finish().join();",
                6 => "let mut i = 0; while i < 3 { update(&mut x); i = i + 1; }",
                _ => "update(&mut x); read(&x);",
            };
            let main = if element {
                format!(
                    "let mut values: Array<String> = [\"old\"]; {} gc_collect(); println(values[0]);",
                    body.replace("&mut x", "&mut values[0]")
                        .replace("&x", "&values[0]")
                )
            } else {
                format!("let mut x: {ty} = {initial}; {body} gc_collect(); println({print});")
            };
            let source = format!(
                "import std::collections::Array;\n                class Box {{ pub value: String; }}\n                fn update(x: &mut {ty}) {{ yield(); x = {updated}; gc_collect(); yield(); }}\n                fn forward(x: &mut {ty}) {{ yield(); update(&mut x); }}\n                fn sync_update(x: &mut {ty}) {{ x = {updated}; gc_collect(); }}\n                fn sync_forward(x: &mut {ty}) {{ yield(); sync_update(&mut x); }}\n                fn deferred(x: &mut {ty}) {{ defer {{ sync_update(&mut x); }} yield(); }}\n                fn read(x: &{ty}) {{ yield(); gc_collect(); println({print}); }}\n                fn main() {{ {main} }}"
            );
            let (out, ok) = compile_and_run_gc_stress_mode(&source, "relocate");
            assert!(ok, "{ty}/{shape}/element={element}: {out}");
            assert_eq!(
                out,
                "new value\n".repeat(if shape == 7 { 2 } else { 1 }),
                "{ty}/{shape}"
            );
        }
    }
}

#[test]
fn async_gc_reference_moving_writeback() {
    for collect in ["gc_minor_collect", "gc_collect"] {
        let counter = if collect == "gc_minor_collect" {
            "gc_moved_objects"
        } else {
            "gc_major_collections"
        };
        let source = format!(
            "fn update(x: &mut String) {{\n            yield(); x = \"fresh\" + \" string\";\n            let before = {counter}(); {collect}();\n            println({counter}() > before); println(x);\n            yield(); println(x);\n        }} fn main() {{ let mut x = \"old\"; update(&mut x); println(x); }}"
        );
        let project = TestProject::new("gc_ref_writeback", &[("main.wi", &source)]);
        let compiled = project.compile("main.wi");
        assert!(compiled.status.success(), "{compiled:?}");
        // Minor proves movement; the current major collector marks/sweeps without moving.
        let mode = if collect == "gc_minor_collect" {
            ""
        } else {
            "relocate"
        };
        let out = project.run_with_env(&[
            ("WILLOW_GC_STRESS", mode),
            ("WILLOW_WORKERS", "1"),
            ("WILLOW_GC_VERIFY_NO_PIN", "1"),
            ("WILLOW_GC_VERIFY_BARRIER", "1"),
            ("WILLOW_GC_VERIFY_REGIONS", "1"),
        ]);
        assert!(out.status.success(), "{collect}: {out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "true\nfresh string\nfresh string\nfresh string\n",
            "{collect}"
        );
    }
}

#[test]
fn async_gc_reference_heap_places_and_aliases() {
    let source = r#"import std::collections::Array;
        class Box { pub value: String; }
        fn update(x: &mut String) { yield(); x = "new" + " value"; gc_collect(); }
        fn mutate(x: &mut Box) { x.value = "aliased"; }
        fn main() {
            let mut b = new Box("old"); let alias = b;
            mutate(&mut b); println(alias.value);
            update(&mut b.value); println(alias.value);
            let values: Array<String> = ["old", "untouched"];
            update(&mut values[0]); println(values[0]); println(values[1]);
        }"#;
    let (out, ok) = compile_and_run_gc_stress_mode(source, "relocate");
    assert!(ok, "{out}");
    assert_eq!(out, "aliased\nnew value\nnew value\nuntouched\n");
}

#[test]
fn async_gc_reference_diagnostics() {
    for (body, code) in [
        ("let x = \"old\"; update(&mut x);", "E0301"),
        ("let mut x = \"old\"; update(x);", "E1702"),
        ("update(&mut (\"old\"));", "E1704"),
        (
            "let mut x = \"old\"; let t = spawn update(&mut x);",
            "E1708",
        ),
        (
            "let mut x = \"old\"; let t = spawn update(&mut x); let u = spawn update(&mut x); t.join(); u.join();",
            "E1706",
        ),
    ] {
        let out = compile_error_stderr(&format!(
            "fn update(x: &mut String) {{ yield(); }} fn main() {{ {body} }}"
        ));
        assert!(out.contains(code), "{body}: {out}");
        assert!(!out.contains("E1707"), "{out}");
    }
    // Non-Sync references are only rejected at a task boundary: a direct await
    // runs in the current task, while `spawn` still reports E2402.
    for mode in ["&", "&mut"] {
        let callee = format!(
            "import std::collections::Array; fn use_array(x: {mode} Array<String>) -> i64 {{ yield(); return x.len(); }}"
        );
        let (out, ok) = compile_and_run(&format!(
            "{callee} fn main() {{ let mut x: Array<String> = [\"old\"]; println(use_array({mode} x)); }}"
        ));
        assert!(ok, "{out}");
        assert_eq!(out, "1\n");
        let out = compile_error_stderr(&format!(
            "{callee} fn main() {{ let mut x: Array<String> = [\"old\"]; let t = spawn use_array({mode} x); t.join(); }}"
        ));
        assert!(out.contains("E2402") && out.contains("not `Sync`"), "{out}");
        assert!(!out.contains("E1707"), "{out}");
    }
    let class =
        "class Box { pub value: String; } fn update(x: &mut Box) { x.value = \"changed\"; }";
    let (out, ok) = compile_and_run(&format!(
        "{class} fn main() {{ let mut x = new Box(\"old\"); update(&mut x); println(x.value); }}"
    ));
    assert!(ok, "{out}");
    assert_eq!(out, "changed\n");
    let out = compile_error_stderr(&format!(
        "{class} fn main() {{ let mut x = new Box(\"old\"); let t = spawn update(&mut x); t.join(); }}"
    ));
    assert!(out.contains("E2402"), "{out}");
}

#[test]
fn async_gc_reference_methods_and_imports() {
    let (out, ok) = compile_temp_project_and_run(
        &[
            (
                "model.wi",
                "module model; pub class Box { pub value: String; pub fn update(self, x: &mut String) { yield(); x = self.value; gc_collect(); } } pub fn replace(x: &mut Box) { yield(); x = new Box(\"replaced\"); gc_collect(); }",
            ),
            (
                "main.wi",
                "import model::Box; import model::replace; fn local(x: &mut Box) { replace(&mut x); } fn main() { let mut b = new Box(\"method\"); let mut text = \"old\"; b.update(&mut text); println(text); local(&mut b); println(b.value); }",
            ),
        ],
        "main.wi",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "method\nreplaced\n");
    let (out, ok) = compile_temp_project_and_run(
        &[
            (
                "model.wi",
                "module model; pub class Box { pub value: String; }",
            ),
            (
                "main.wi",
                "import model; fn replace(x: &mut model::Box) { yield(); x = new model::Box(\"qualified\"); gc_collect(); } fn main() { let mut b = new model::Box(\"old\"); replace(&mut b); println(b.value); }",
            ),
        ],
        "main.wi",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "qualified\n");
}

#[test]
fn async_gc_reference_shared_aliases() {
    let source = r#"
        class Box { pub value: String; }
        fn replace(x: &mut Box, alias: Box) {
            yield(); x = new Box("new"); gc_collect(); println(alias.value);
        }
        fn read(x: &String) -> String { yield(); gc_collect(); return x; }
        fn main() {
            let mut b = new Box("old"); let alias = b;
            replace(&mut b, alias); println(b.value); println(alias.value);
            let text = "shared" + " string";
            let a = spawn read(&text); let c = spawn read(&text);
            let first = a.join(); let second = c.join(); println(first); println(second);
        }
    "#;
    let (out, ok) = compile_and_run_gc_stress_mode(source, "relocate");
    assert!(ok, "{out}");
    assert_eq!(out, "old\nnew\nold\nshared string\nshared string\n");
}

#[test]
fn async_gc_reference_forwarding_scaling() {
    for depth in [1, 8, 32] {
        let mut source = String::from(
            "fn f0(x: &mut String) { yield(); x = \"new\" + \" value\"; gc_collect(); }",
        );
        for i in 1..depth {
            source.push_str(&format!(
                "fn f{i}(x: &mut String) {{ yield(); f{}(&mut x); gc_collect(); }}",
                i - 1
            ));
        }
        source.push_str(&format!(
            "fn main() {{ let mut x = \"old\"; f{}(&mut x); println(x); }}",
            depth - 1
        ));
        let (out, ok) = compile_and_run_gc_stress_mode(&source, "relocate");
        assert!(ok, "depth={depth}: {out}");
        assert_eq!(out, "new value\n");
    }
}

#[test]
fn async_gc_reference_panic_and_cancel() {
    for cancel in [false, true] {
        let trigger = if cancel {
            "ready.send(1); let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv();"
        } else {
            "panic(\"stop\");"
        };
        let join = if cancel {
            "ready.recv(); s.cancel(); s.finish().join();"
        } else {
            "s.finish().join();"
        };
        let source = format!(
            "class Signals {{ pub ready:Channel<i64>; }} fn work(x: &mut String, signals: &mut Signals) {{\n            defer match recover() {{ Some(_) => {{}}, None => {{}} }};\n            defer {{ x = \"cleanup\" + \" value\"; gc_collect(); println(x); }}\n            let ready=signals.ready; yield(); {trigger}\n        }} fn main() {{ let mut x = \"old\"; let ready = Channel<i64>::new();\n            let s = TaskScope::new(); let mut signals=new Signals(ready); s.add(spawn work(&mut x, &mut signals)); {join} println(x); }}"
        );
        let (out, ok) = compile_and_run_gc_stress_mode(&source, "relocate");
        assert!(ok, "cancel={cancel}: {out}");
        assert_eq!(out, "cleanup value\ncleanup value\n");
    }
}
