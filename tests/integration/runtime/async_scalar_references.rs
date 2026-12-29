use super::*;

const EXAMPLE: &str = include_str!("../../../tests/regressions/async_scalar_reference.wi");
const SCALARS: [(&str, &str, &str, &str); 3] = [
    ("i64", "42", "81", "81\n"),
    ("f64", "2.5", "4.25", "4.25\n"),
    ("bool", "false", "true", "true\n"),
];

#[test]
fn async_scalar_reference_example() {
    let (out, ok) = compile_and_run(EXAMPLE);
    assert!(ok, "{out}");
    assert_eq!(out, "42\n2.5\ntrue\n43\n4.25\nfalse\n");
}

#[test]
fn async_scalar_reference_release() {
    let (out, ok) = compile_and_run_release(EXAMPLE);
    assert!(ok, "{out}");
    assert_eq!(out, "42\n2.5\ntrue\n43\n4.25\nfalse\n");
}

// Eight distinct paths for each scalar representation (24 perspectives).
#[test]
fn async_scalar_reference_paths() {
    for (ty, _, value, expected) in SCALARS {
        for shape in 0..8 {
            let read = format!("fn read(x: &{ty}) -> {ty} {{ yield(); return x; }}");
            let source = match shape {
                0 => format!(
                    "{read} fn main() {{ let x = {value}; let task = spawn read(&x); yield(); let y = task.join(); println(y); }}"
                ),
                1 => format!(
                    "{read} fn forward(x: &{ty}) -> {ty} {{ yield(); return read(&x); }} fn main() {{ let x = {value}; let y = forward(&x); println(y); }}"
                ),
                2 => format!(
                    "fn sync_read(x: &{ty}) -> {ty} {{ return x; }} fn read(x: &{ty}) -> {ty} {{ yield(); return sync_read(&x); }} fn main() {{ let x = {value}; let y = read(&x); println(y); }}"
                ),
                3 => format!(
                    "fn read(x: &{ty}) {{ defer {{ println(x); }} yield(); }} fn main() {{ let x = {value}; read(&x); }}"
                ),
                4 => format!(
                    "{read} fn main() {{ let x = {value}; let mut i = 0; while i < 3 {{ let y = read(&x); if i == 2 {{ println(y); }} i = i + 1; }} }}"
                ),
                5 => format!(
                    "{read} fn main() {{ let x = {value}; if true {{ let z = read(&x); println(z); }} else {{ println(x); }} }}"
                ),
                6 => format!(
                    "fn read(a: i64, x: &{ty}, b: String, y: &{ty}) -> {ty} {{ yield(); println(a); println(b); return y; }} fn main() {{ let x = {value}; let y = read(7, &x, \"kept\", &x); println(y); }}"
                ),
                _ => format!(
                    "{read} fn main() {{ let x = {value}; let first = spawn read(&x); let second = spawn read(&x); let a = first.join(); let b = second.join(); println(b); }}"
                ),
            };
            let (out, ok) = compile_and_run(&source);
            assert!(ok, "type={ty}, shape={shape}: {source}\n{out}");
            let expected = if shape == 6 {
                format!("7\nkept\n{expected}")
            } else {
                expected.to_string()
            };
            assert_eq!(out, expected, "type={ty}, shape={shape}");
        }
    }
}

#[test]
fn async_scalar_reference_observes_caller_storage() {
    for (ty, initial, updated, expected) in SCALARS {
        // The gate orders the caller's mutation before the callee's second
        // read. No timing assumptions or concurrent read/write race.
        let source = format!(
            "fn read(x: &{ty}, ready: Channel<i64>, gate: Channel<i64>) -> {ty} {{ let before = x; ready.send(1); gate.recv(); yield(); return x; }} fn main() {{ let mut x = {initial}; let ready = Channel<i64>::new(); let gate = Channel<i64>::new(); let task = spawn read(&x, ready, gate); ready.recv(); x = {updated}; gate.send(1); let result = task.join(); println(result); }}"
        );
        for release in [false, true] {
            let (out, ok) = if release {
                compile_and_run_release(&source)
            } else {
                compile_and_run(&source)
            };
            assert!(ok, "type={ty}, release={release}: {out}");
            assert_eq!(out, expected, "type={ty}, release={release}");
        }
    }
}

#[test]
fn async_scalar_reference_gc_stress() {
    for mode in ["minor", "all", "relocate"] {
        let (out, ok) = compile_and_run_gc_stress_mode(EXAMPLE, mode);
        assert!(ok, "mode={mode}: {out}");
        assert_eq!(out, "42\n2.5\ntrue\n43\n4.25\nfalse\n");
    }
}

#[test]
fn async_scalar_reference_diagnostics() {
    for (ty, _, value, _) in SCALARS {
        for (body, call, code) in [
            (
                format!("x = {value};"),
                format!("let x = {value}; read(&x);"),
                "E0301",
            ),
            (String::new(), format!("let x = {value}; read(x);"), "E1702"),
            (
                String::new(),
                format!("let x = {value}; let task = spawn read(&x);"),
                "E1708",
            ),
            (String::new(), format!("read(&({value}));"), "E1704"),
        ] {
            let source = format!("fn read(x: &{ty}) {{ yield(); {body} }} fn main() {{ {call} }}");
            let diagnostics = compile_error_stderr(&source);
            assert!(diagnostics.contains(code), "{source}\n{diagnostics}");
            assert!(!diagnostics.contains("E1707"), "{diagnostics}");
        }
    }
}

#[test]
fn async_scalar_reference_methods_and_imports() {
    let source = "class Reader { pub fn read(self, x: &f64) -> f64 { yield(); return x; } pub static fn flag(x: &bool) -> bool { yield(); return x; } } fn main() { let reader = new Reader(); let x = 2.5; let flag = true; let y = reader.read(&x); println(y); let z = Reader::flag(&flag); println(z); }";
    let (out, ok) = compile_and_run(source);
    assert!(ok, "{out}");
    assert_eq!(out, "2.5\ntrue\n");
    let (out, ok) = compile_temp_project_and_run(
        &[
            (
                "reader.wi",
                "module reader; pub fn read(x: &i64) -> i64 { yield(); return x; }",
            ),
            (
                "main.wi",
                "import reader::read; fn main() { let x = 42; let y = read(&x); println(y); }",
            ),
        ],
        "main.wi",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "42\n");
}

#[test]
fn async_scalar_reference_heap_places_relocate() {
    let source = "import std::collections::Array; class Box { pub value: i64; } fn read(x: &i64) -> i64 { yield(); gc_collect(); return x; } fn main() { let b = new Box(42); let values: Array<i64> = [81]; let a = read(&b.value); println(a); let v = read(&values[0]); println(v); }";
    for mode in ["all", "relocate"] {
        let (out, ok) = compile_and_run_gc_stress_mode(source, mode);
        assert!(ok, "{mode}: {out}");
        assert_eq!(out, "42\n81\n");
    }
}

#[test]
fn async_scalar_reference_forwarding_chain() {
    for depth in [1, 8, 32] {
        let mut source = String::from("fn f0(x: &i64) -> i64 { yield(); return x; }");
        for i in 1..depth {
            source.push_str(&format!(
                "fn f{i}(x: &i64) -> i64 {{ yield(); return f{}(&x); }}",
                i - 1
            ));
        }
        source.push_str(&format!(
            "fn main() {{ let x = 42; let y = f{}(&x); println(y); }}",
            depth - 1
        ));
        let (out, ok) = compile_and_run_gc_stress_mode(&source, "relocate");
        assert!(ok, "depth={depth}: {out}");
        assert_eq!(out, "42\n");
    }
}

#[test]
fn async_scalar_reference_preserves_reference_errors() {
    for (source, code) in [
        (
            "fn update(x: &mut i64) {} fn read(x: &i64) { yield(); update(&mut x); } fn main() {}",
            "E0301",
        ),
        (
            "fn read(x: i64) {} fn main() { let x = 42; read(&x); }",
            "E1702",
        ),
        (
            "fn read(x: &i64) {} fn main() { let x = true; read(&x); }",
            "E0201",
        ),
    ] {
        let diagnostics = compile_error_stderr(source);
        assert!(diagnostics.contains(code), "{diagnostics}");
    }
}

// Eight writeback paths for each of three scalar representations.
#[test]
fn async_mut_scalar_reference_paths() {
    for (ty, initial, updated, expected) in SCALARS {
        for shape in 0..8 {
            let update = format!("fn update(x: &mut {ty}) {{ yield(); x = {updated}; }}");
            let body = match shape {
                0 => "update(&mut x);".to_string(),
                1 => "let task = spawn update(&mut x); yield(); task.join();".to_string(),
                2 => "forward(&mut x);".to_string(),
                3 => "sync_forward(&mut x);".to_string(),
                4 => "deferred(&mut x);".to_string(),
                5 => "let mut i = 0; while i < 3 { update(&mut x); i = i + 1; }".to_string(),
                6 => "if true { update(&mut x); }".to_string(),
                _ => "immediate(&mut x);".to_string(),
            };
            let source = format!(
                "{update}\n                fn forward(x: &mut {ty}) {{ yield(); update(&mut x); }}\n                fn sync_update(x: &mut {ty}) {{ x = {updated}; }}\n                fn sync_forward(x: &mut {ty}) {{ yield(); sync_update(&mut x); }}\n                fn deferred(x: &mut {ty}) {{ defer {{ x = {updated}; }} yield(); }}\n                fn immediate(x: &mut {ty}) {{ x = {updated}; }}\n                fn main() {{ let mut x = {initial}; {body} println(x); }}"
            );
            let (out, ok) = compile_and_run(&source);
            assert!(ok, "type={ty}, shape={shape}: {out}");
            assert_eq!(out, expected, "type={ty}, shape={shape}");
        }
    }
}

#[test]
fn async_mut_scalar_reference_alias_diagnostics() {
    for (ty, initial, _, _) in SCALARS {
        for modes in [
            ("&mut", "&mut"),
            ("&mut", "&"),
            ("&", "&mut"),
            ("&mut", ""),
            ("", "&mut"),
        ] {
            let a = if modes.0.is_empty() { "x" } else { "&x" };
            let b = if modes.1.is_empty() { "x" } else { "&x" };
            let source = format!(
                "fn update(a: {} {ty}, b: {} {ty}) {{ yield(); }} fn main() {{ let mut x = {initial}; update({a}, {b}); }}",
                modes.0, modes.1
            );
            let errors = compile_error_stderr(&source);
            assert!(errors.contains("E1706"), "{source}\n{errors}");
            assert!(!errors.contains("E1707"), "{errors}");
        }
    }
}

#[test]
fn async_mut_scalar_reference_heap_places_and_methods() {
    let source = "import std::collections::Array;\n        class Box { pub value: i64; pub fn update(self, x: &mut f64) { yield(); gc_collect(); x = 4.25; } pub static fn flag(x: &mut bool) { yield(); x = true; } }\n        fn update(x: &mut i64) { yield(); gc_collect(); x = 81; }\n        fn main() { let b = new Box(42); let values: Array<i64> = [42]; let mut f = 2.5; let mut flag = false; update(&mut b.value); update(&mut values[0]); b.update(&mut f); Box::flag(&mut flag); println(b.value); println(values[0]); println(f); println(flag); }";
    for mode in ["minor", "all", "relocate"] {
        let (out, ok) = compile_and_run_gc_stress_mode(source, mode);
        assert!(ok, "{mode}: {out}");
        assert_eq!(out, "81\n81\n4.25\ntrue\n");
    }
}

#[test]
fn async_mut_scalar_reference_pending_conflicts() {
    for place in ["x", "b.value", "values[0]"] {
        let source = format!(
            "import std::collections::Array; class Box {{ pub value: i64; }} fn update(x: &mut i64) {{ yield(); x = 2; }} fn main() {{ let mut x = 1; let b = new Box(1); let values: Array<i64> = [1]; let a = spawn update(&mut {place}); let second = spawn update(&mut {place}); a.join(); second.join(); }}"
        );
        let errors = compile_error_stderr(&source);
        let code = if place == "x" { "E1706" } else { "E2408" };
        assert!(errors.contains(code), "{source}\n{errors}");
    }
}

#[test]
fn async_mut_scalar_reference_import_and_distinct_places() {
    let (out, ok) = compile_temp_project_and_run(
        &[
            (
                "update.wi",
                "module update; pub fn update(a: &mut i64, b: &mut i64) { yield(); a = a + 1; b = b + 2; }",
            ),
            (
                "main.wi",
                "import update::update; fn main() { let mut a = 1; let mut b = 2; update(&mut a, &mut b); println(a); println(b); }",
            ),
        ],
        "main.wi",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "2\n4\n");
}

#[test]
fn async_mut_scalar_reference_forwarding_chain() {
    for depth in [1, 8, 32] {
        let mut source = String::from("fn f0(x: &mut i64) { yield(); x = x + 1; }");
        for i in 1..depth {
            source.push_str(&format!(
                "fn f{i}(x: &mut i64) {{ yield(); f{}(&mut x); x = x + 1; }}",
                i - 1
            ));
        }
        source.push_str(&format!(
            "fn main() {{ let mut x = 0; f{}(&mut x); println(x); }}",
            depth - 1
        ));
        let (out, ok) = compile_and_run_gc_stress_mode(&source, "relocate");
        assert!(ok, "depth={depth}: {out}");
        assert_eq!(out, format!("{depth}\n"));
    }
}

#[test]
fn async_mut_scalar_reference_preserves_diagnostics() {
    for (ty, initial, _, _) in SCALARS {
        for (body, code) in [
            (format!("let x = {initial}; update(&mut x);"), "E0301"),
            (format!("let mut x = {initial}; update(x);"), "E1702"),
            (
                format!("let mut x = {initial}; let task = spawn update(&mut x);"),
                "E1708",
            ),
            (format!("update(&mut ({initial}));"), "E1704"),
        ] {
            let errors = compile_error_stderr(&format!(
                "fn update(x: &mut {ty}) {{ yield(); }} fn main() {{ {body} }}"
            ));
            assert!(errors.contains(code), "{body}: {errors}");
            assert!(!errors.contains("E1707"), "{errors}");
        }
    }
}

#[test]
fn async_mut_scalar_reference_sync_overlap_diagnostics() {
    for (ty, initial, _, _) in SCALARS {
        for (async_mode, sync_mode) in [("&mut", "&mut"), ("&mut", "&"), ("&", "&mut")] {
            // Each call site spells its parameter's mode: `&mut place` or `&place`.
            let marker = |mode: &str| if mode == "&mut" { "&mut " } else { "&" };
            let (async_arg, sync_arg) = (marker(async_mode), marker(sync_mode));
            let source = format!(
                "fn borrow(x: {async_mode} {ty}) {{ yield(); }} fn sync_use(x: {sync_mode} {ty}) {{}} fn main() {{ let mut x = {initial}; let t = spawn borrow({async_arg}x); sync_use({sync_arg}x); t.join(); }}"
            );
            let errors = compile_error_stderr(&source);
            assert!(errors.contains("E1706"), "{source}\n{errors}");
            assert!(
                errors.contains("task borrowing this place has not been joined"),
                "{errors}"
            );
        }
    }
}

#[test]
fn async_mut_scalar_reference_sync_after_discharge_and_distinct_places() {
    for (ty, initial, updated, expected) in SCALARS {
        let source = format!(
            "fn update(x: &mut {ty}) {{ yield(); x = {updated}; }} fn sync_update(x: &mut {ty}) {{ x = {updated}; }} fn sync_read(x: &{ty}) -> {ty} {{ return x; }} fn main() {{ let mut x = {initial}; let mut y = {initial}; let task = spawn update(&mut x); sync_update(&mut y); let before = sync_read(&y); task.join(); sync_update(&mut x); let after = sync_read(&x); println(after); println(y); }}"
        );
        let (out, ok) = compile_and_run(&source);
        assert!(ok, "{source}\n{out}");
        assert_eq!(out, format!("{expected}{expected}"));
    }
}

#[test]
fn async_mut_scalar_reference_sync_import_overlap() {
    for pending in [true, false] {
        let middle = if pending {
            "sync_update(&mut x); t.join();"
        } else {
            "t.join(); sync_update(&mut x);"
        };
        let main = format!(
            "import writer::sync_update; fn update(x: &mut i64) {{ yield(); x = 2; }} fn main() {{ let mut x = 1; let t = spawn update(&mut x); {middle} println(x); }}"
        );
        let files = [
            (
                "writer.wi",
                "module writer; pub fn sync_update(x: &mut i64) { x = 3; }",
            ),
            ("main.wi", main.as_str()),
        ];
        if pending {
            let errors = compile_temp_project_error_stderr(&files, "main.wi");
            assert!(errors.contains("E1706"), "{errors}");
            assert!(!errors.contains("E0351"), "{errors}");
        } else {
            let (out, ok) = compile_temp_project_and_run(&files, "main.wi");
            assert!(ok, "{out}");
            assert_eq!(out, "3\n");
        }
    }
}

const SCOPED_EXAMPLE: &str = include_str!("../../../example/async_scoped_borrow.wi");

#[test]
fn async_scoped_borrow_example() {
    let (out, ok) = compile_and_run(SCOPED_EXAMPLE);
    assert!(ok, "{out}");
    assert_eq!(out, "40\n80\n3\n42\n");
}

#[test]
fn async_scoped_borrow_release_and_gc() {
    let (out, ok) = compile_and_run_release(SCOPED_EXAMPLE);
    assert!(ok, "{out}");
    assert_eq!(out, "40\n80\n3\n42\n");
    for mode in ["minor", "all", "relocate"] {
        let (out, ok) = compile_and_run_gc_stress_mode(SCOPED_EXAMPLE, mode);
        assert!(ok, "{mode}: {out}");
        assert_eq!(out, "40\n80\n3\n42\n");
    }
}

#[test]
fn async_scoped_borrow_scalar_paths() {
    for (ty, initial, updated, expected) in SCALARS {
        for nested in [false, true] {
            let scope = if nested {
                "let c = s.child();"
            } else {
                "let c = TaskScope::new();"
            };
            let finish = if nested {
                "s.finish().join();"
            } else {
                "c.finish().join();"
            };
            let source = format!(
                "fn update(x: &mut {ty}) {{ yield(); x = {updated}; }} fn read(x: &{ty}) -> {ty} {{ yield(); return x; }} fn main() {{ let mut x = {initial}; let s = TaskScope::new(); {scope} c.add(spawn update(&mut x)); {finish} let y = read(&x); println(y); }}"
            );
            let (out, ok) = compile_and_run(&source);
            assert!(ok, "{source}\n{out}");
            assert_eq!(out, expected);
        }
    }
}

#[test]
fn async_scoped_borrow_return_rejected() {
    for ret in [
        "return spawn read(&x);",
        "let t = spawn read(&x); return t;",
        "let s = TaskScope::new(); return s.add(spawn read(&x));",
    ] {
        let errors = compile_error_stderr(&format!(
            "fn read(x: &i64) -> i64 {{ return x; }} fn escape(x: &i64) -> Task<i64> {{ {ret} }} fn main() {{}}"
        ));
        assert!(errors.contains("E1708"), "{ret}: {errors}");
    }
}

#[test]
fn async_scoped_borrow_heap_and_imported_forwarding() {
    let source = "import std::collections::Array;\n        class Box { pub value: i64; pub fn read(self, x: &i64) -> i64 { yield(); gc_collect(); return x; } }\n        fn update(x: &mut i64) { yield(); gc_collect(); x = x + 1; }\n        fn main() { let b = new Box(40); let values: Array<i64> = [41]; let s = TaskScope::new(); let c = s.child(); c.add(spawn update(&mut values[0])); let t = s.add(spawn b.read(&b.value)); s.finish().join(); println(t.join()); println(values[0]); }";
    let (out, ok) = compile_and_run_gc_stress_mode(source, "relocate");
    assert!(ok, "{out}");
    assert_eq!(out, "40\n42\n");
    let (out, ok) = compile_temp_project_and_run(
        &[
            (
                "worker.wi",
                "module worker; fn update(x: &mut i64) { yield(); x = x + 1; } pub fn scoped(x: &mut i64) { let s = TaskScope::new(); let c = s.child(); c.add(spawn update(&mut x)); s.finish().join(); }",
            ),
            (
                "main.wi",
                "import worker::scoped; fn main() { let mut x = 41; let s = TaskScope::new(); s.add(spawn scoped(&mut x)); s.finish().join(); println(x); }",
            ),
        ],
        "main.wi",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "42\n");
}

// Panic/cancel cleanup must keep the same reference cell through the last defer.
#[test]
fn async_borrow_unwind_scalar_matrix() {
    for (ty, initial, updated, expected) in SCALARS {
        for exit in ["normal", "panic", "cancel"] {
            for mutable in [false, true] {
                let mode = if mutable { "&mut" } else { "&" };
                let cleanup = if mutable {
                    format!("x = {updated}; println(x);")
                } else {
                    "println(x);".to_owned()
                };
                let trigger = match exit {
                    "panic" => "panic(\"borrow-unwind\");",
                    "cancel" => {
                        "ready.channel.send(1); let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv();"
                    }
                    _ => "yield();",
                };
                let join = if exit == "cancel" {
                    "observer.recv(); scope.cancel(); let _ = scope.finish().join();"
                } else {
                    "scope.finish().join();"
                };
                let source = format!(
                    "class Ready {{ pub channel:Channel<i64>; }} fn worker(x: {mode} {ty}, ready: &mut Ready) {{\n                        defer match recover() {{ Some(_) => {{}}, None => {{}} }};\n                        defer {{ gc_collect(); println(x); }}\n                        defer {{ gc_collect(); {cleanup} }}\n                        {trigger}\n                    }}\n                    fn main() {{ let mut x = {initial}; let mut ready = new Ready(Channel<i64>::new());let observer=ready.channel;\n                        let scope = TaskScope::new(); scope.add(spawn worker({mode} x, &mut ready)); {join} println(x); }}"
                );
                let (out, ok) = compile_and_run(&source);
                assert!(ok, "{ty}/{exit}/{mutable}: {out}");
                let value = if mutable {
                    expected.to_string()
                } else {
                    format!("{initial}\n")
                };
                assert_eq!(out, value.repeat(3), "{ty}/{exit}/{mutable}");
            }
        }
    }
}

const UNWIND_EXAMPLE: &str = include_str!("../../../example/async_borrow_unwind.wi");

#[test]
fn async_borrow_unwind_example_modes() {
    for mode in ["debug", "release", "minor", "all", "relocate"] {
        let (out, ok) = match mode {
            "debug" => compile_and_run(UNWIND_EXAMPLE),
            "release" => compile_and_run_release(UNWIND_EXAMPLE),
            mode => compile_and_run_gc_stress_mode(UNWIND_EXAMPLE, mode),
        };
        assert!(ok, "{mode}: {out}");
        assert_eq!(out, "41\n41\n42\n42\n", "{mode}");
    }
}

#[test]
fn async_borrow_unwind_heap_and_forwarding() {
    for place in ["b.value", "values[0]"] {
        for exit in ["panic", "cancel"] {
            let trigger = if exit == "panic" {
                "panic(\"unwind\");"
            } else {
                "ready.send(1); let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv();"
            };
            let join = if exit == "panic" {
                "s.finish().join();"
            } else {
                "ready.recv(); s.cancel(); s.finish().join();"
            };
            let source = format!(
                "import std::collections::Array;\n                class Box {{ pub value: i64; }}\n                fn cleanup(x: &mut i64) {{ gc_collect(); x = x + 1; }}\n                fn worker(x: &mut i64, ready: Channel<i64>) {{\n                    defer match recover() {{ Some(_) => {{}}, None => {{}} }};\n                    defer {{ gc_collect(); println(x); }}\n                    defer {{ cleanup(&mut x); }}\n                    x = 40; yield(); {trigger}\n                }}\n                fn main() {{ let b = new Box(0); let values: Array<i64> = [0];\n                    let ready = Channel<i64>::new(); let s = TaskScope::new();\n                    s.add(spawn worker(&mut {place}, ready)); {join} println({place}); }}"
            );
            let (out, ok) = compile_and_run_gc_stress_mode(&source, "relocate");
            assert!(ok, "{place}/{exit}: {out}");
            assert_eq!(out, "41\n41\n", "{place}/{exit}");
        }
    }
}

#[test]
fn async_borrow_unwind_unhandled_panic_keeps_older_defers() {
    let (out, ok) = compile_and_run_check_exit(
        "fn worker(x: &mut i64) {\n            defer { gc_collect(); println(x); }\n            defer { x = 42; panic(\"cleanup-panic\"); }\n            yield(); panic(\"body-panic\");\n        }\n        fn main() { let mut x = 0; worker(&mut x); }",
    );
    assert!(!ok, "{out}");
    assert!(out.lines().any(|line| line == "42"), "{out}");
    assert!(out.contains("cleanup-panic"), "{out}");
}

#[test]
fn preemption_acceptance_example() {
    let source = include_str!("../../../tests/regressions/preemption_acceptance.wi");
    let project = TestProject::new("preemption_acceptance", &[("main.wi", source)]);
    for args in [vec![], vec!["--release"]] {
        let compiled = project.compile_with_args("main.wi", &args);
        assert!(compiled.status.success(), "{compiled:?}");
        for (workers, budget) in [("1", "1"), ("1", "1024"), ("4", "64")] {
            let output = project.run_with_env_timeout(
                &[("WILLOW_WORKERS", workers), ("WILLOW_TASK_BUDGET", budget)],
                std::time::Duration::from_secs(30),
            );
            assert!(output.status.success(), "{output:?}");
            assert_eq!(String::from_utf8_lossy(&output.stdout), "true\ntrue\n");
        }
    }
}

#[test]
fn async_mut_sync_preemption_example_modes() {
    let source = include_str!("../../../tests/regressions/async_mut_sync_preemption.wi");
    let project = TestProject::new("mut_sync_example", &[("main.wi", source)]);
    for release in [false, true] {
        let args = if release { vec!["--release"] } else { vec![] };
        let compiled = project.compile_with_args("main.wi", &args);
        assert!(
            compiled.status.success(),
            "{}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        for (workers, budget, stress) in
            [("1", "3", ""), ("4", "65", ""), ("2", "1024", "relocate")]
        {
            let out = project.run_with_env_timeout(
                &[
                    ("WILLOW_WORKERS", workers),
                    ("WILLOW_TASK_BUDGET", budget),
                    ("WILLOW_GC_STRESS", stress),
                ],
                // A hang guard, not a speed bound: budget 3 preempts ~333k
                // times, 2.5s in a Linux debug build and over 30s on a loaded
                // macOS Intel runner.
                std::time::Duration::from_secs(180),
            );
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&out.stdout), "1000000\n1000000\n");
        }
    }
}

#[test]
fn async_mut_sync_preemption_fairness_and_storage() {
    // The controller is the only way out of the synchronous loop. A missing poll
    // deterministically times out on one worker, regardless of machine speed.
    for (ty, initial, update, expected) in [
        ("i64", "0", "x + 1", "true"),
        ("f64", "0.0", "x + 1.0", "true"),
        ("bool", "false", "true", "true"),
    ] {
        let check = match ty {
            "bool" => "x",
            "f64" => "x > 0.0",
            _ => "x > 0",
        };
        let source = format!(
            "fn heavy(x: &mut {ty}, started: AtomicBool, done: AtomicBool) {{\n            x = {update}; started.store(true);\n            while !done.load() {{ x = {update}; }}\n        }}\n        fn work(x: &mut {ty}, started: AtomicBool, done: AtomicBool) -> bool {{\n            heavy(&mut x, started, done); yield(); return {check};\n        }}\n        fn main() {{ let mut x = {initial}; let started = AtomicBool::new(false); let done = AtomicBool::new(false);\n            let t = spawn work(&mut x, started, done); while !started.load() {{ yield(); }}\n            done.store(true); let result = t.join(); println(result); println({check}); }}"
        );
        let project = TestProject::new("mut_sync_fair", &[("main.wi", &source)]);
        let compiled = project.compile("main.wi");
        assert!(
            compiled.status.success(),
            "{}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        for (budget, quantum) in [("1", "100000"), ("65", "100000"), ("1000000000000", "1")] {
            let out = project.run_with_env_timeout(
                &[
                    ("WILLOW_WORKERS", "1"),
                    ("WILLOW_TASK_BUDGET", budget),
                    ("WILLOW_TIME_QUANTUM_MS", quantum),
                ],
                std::time::Duration::from_secs(20),
            );
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                format!("{expected}\n{expected}\n")
            );
        }
    }
}

#[test]
fn async_mut_sync_preemption_cancel_releases_lock_and_borrow() {
    let source = r#"
        fn heavy(x: &mut i64, started: AtomicBool) {
            defer { x = x + 1; println("sync defer"); }
            x = 40; started.store(true);
            while true {}
        }
        fn work(x: &mut i64, started: AtomicBool, m: Mutex<i64>) {
            defer { x = x + 1; println("async defer"); }
            lock m as mut value {
                value = 7;
                heavy(&mut x, started);
                println("unreachable");
            }
        }
        fn main() {
            let mut x = 0; let m = Mutex::new(0); let started = AtomicBool::new(false);
            let scope = TaskScope::new(); scope.add(spawn work(&mut x, started, m));
            while !started.load() { yield(); }
            scope.cancel(); scope.finish().join();
            println(x); lock m as value { println(value); }
        }
    "#;
    let project = TestProject::new("mut_sync_cancel", &[("main.wi", source)]);
    for release in [false, true] {
        let args = if release { vec!["--release"] } else { vec![] };
        let compiled = project.compile_with_args("main.wi", &args);
        assert!(
            compiled.status.success(),
            "{}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        for (workers, stress) in [("1", ""), ("4", "relocate")] {
            let out = project.run_with_env_timeout(
                &[
                    ("WILLOW_WORKERS", workers),
                    ("WILLOW_TASK_BUDGET", "3"),
                    ("WILLOW_GC_STRESS", stress),
                ],
                std::time::Duration::from_secs(20),
            );
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                "sync defer\nasync defer\n42\n7\n"
            );
        }
    }
}

#[test]
fn async_mut_sync_preemption_nested_heap_and_repeated_calls() {
    // Increasing native depth and repeated calls retain one reference cell.
    for count in [1, 8, 32] {
        for place in ["x", "b.value", "values[0]"] {
            let source = format!(
                "import std::collections::Array;\n                class Box {{ pub value: i64; }}\n                fn heavy(x: &mut i64, depth: i64) {{\n                    if depth > 1 {{ heavy(&mut x, depth - 1); }}\n                    let mut i = 0; while i < 1000 {{ x = x + 1; i = i + 1; }}\n                    gc_collect();\n                }}\n                fn work(x: &mut i64) {{\n                    let mut i = 0; while i < {count} {{ heavy(&mut x, {count}); yield(); i = i + 1; }}\n                }}\n                fn main() {{ let mut x = 0; let b = new Box(0); let values: Array<i64> = [0];\n                    work(&mut {place}); println({place}); }}"
            );
            let (out, ok) = super::super::support::compile_and_run_with_runtime_env(
                &source,
                &[
                    ("WILLOW_WORKERS", "2"),
                    ("WILLOW_TASK_BUDGET", "3"),
                    ("WILLOW_GC_STRESS", "relocate"),
                ],
                // count=32 runs 1024 relocating collections: ~3.5s on a Linux
                // host, but over 30s on a loaded macos-15-intel debug runner.
                std::time::Duration::from_secs(120),
            );
            assert!(ok, "count={count} place={place}: {out}");
            assert_eq!(out, format!("{}\n", 1000 * count * count));
        }
    }
}

#[test]
fn async_reference_gate_b9_example_and_unsupported_types() {
    let (out, ok) = compile_and_run(include_str!("../../../example/async_reference_lifetime.wi"));
    assert!(ok, "{out}");
    assert_eq!(out, "42\n");
    for ty in ["Choice", "Readable", "Option<String>", "fn(i64) -> i64"] {
        for mode in ["&", "&mut"] {
            for (declaration, call) in [
                (format!("fn read(x: {mode} {ty}) {{}}"), "read(&mut x)"),
                (
                    format!("class Reader {{ pub fn read(self, x: {mode} {ty}) {{}} }}"),
                    "new Reader().read(&mut x)",
                ),
            ] {
                let source = format!(
                    "enum Choice {{ A, B }} interface Readable {{ fn read(self); }} {declaration} fn launch(x: {mode} {ty}) {{ let task = spawn {call}; task.join(); }} fn main() {{}}"
                );
                let errors = compile_error_stderr(&source);
                assert!(errors.contains("E1707"), "{source}: {errors}");
                assert!(errors.contains("unsupported type"), "{source}: {errors}");
                assert!(
                    errors.contains("no supported task borrow representation"),
                    "{source}: {errors}"
                );
            }
        }
    }
}
