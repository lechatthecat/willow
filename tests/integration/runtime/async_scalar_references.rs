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
            let read = format!("async fn read(x: &{ty}) -> {ty} {{ await yield(); return x; }}");
            let source = match shape {
                0 => format!(
                    "{read} async fn main() {{ let x = {value}; let task = spawn read(&x); await yield(); let y = await task; println(y); }}"
                ),
                1 => format!(
                    "{read} async fn forward(x: &{ty}) -> {ty} {{ await yield(); return await read(&x); }} async fn main() {{ let x = {value}; let y = await forward(&x); println(y); }}"
                ),
                2 => format!(
                    "fn sync_read(x: &{ty}) -> {ty} {{ return x; }} async fn read(x: &{ty}) -> {ty} {{ await yield(); return sync_read(&x); }} async fn main() {{ let x = {value}; let y = await read(&x); println(y); }}"
                ),
                3 => format!(
                    "async fn read(x: &{ty}) {{ defer {{ println(x); }} await yield(); }} async fn main() {{ let x = {value}; await read(&x); }}"
                ),
                4 => format!(
                    "{read} async fn main() {{ let x = {value}; let mut i = 0; while i < 3 {{ let y = await read(&x); if i == 2 {{ println(y); }} i = i + 1; }} }}"
                ),
                5 => format!(
                    "{read} async fn main() {{ let x = {value}; if true {{ let z = await read(&x); println(z); }} else {{ println(x); }} }}"
                ),
                6 => format!(
                    "async fn read(a: i64, x: &{ty}, b: String, y: &{ty}) -> {ty} {{ await yield(); println(a); println(b); return y; }} async fn main() {{ let x = {value}; let y = await read(7, &x, \"kept\", &x); println(y); }}"
                ),
                _ => format!(
                    "{read} async fn main() {{ let x = {value}; let first = spawn read(&x); let second = spawn read(&x); let a = await first; let b = await second; println(b); }}"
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
            "async fn read(x: &{ty}, ready: Channel<i64>, gate: Channel<i64>) -> {ty} {{ let before = x; ready.send(1); gate.recv(); await yield(); return x; }} async fn main() {{ let mut x = {initial}; let ready = Channel<i64>::new(); let gate = Channel<i64>::new(); let task = spawn read(&x, ready, gate); ready.recv(); x = {updated}; gate.send(1); let result = await task; println(result); }}"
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
                format!("let x = {value}; await read(&x);"),
                "E0302",
            ),
            (
                String::new(),
                format!("let x = {value}; await read(x);"),
                "E1702",
            ),
            (
                String::new(),
                format!("let x = {value}; let task = spawn read(&x);"),
                "E1708",
            ),
            (String::new(), format!("await read(&({value}));"), "E1704"),
        ] {
            let source = format!(
                "async fn read(x: &{ty}) {{ await yield(); {body} }} async fn main() {{ {call} }}"
            );
            let diagnostics = compile_error_stderr(&source);
            assert!(diagnostics.contains(code), "{source}\n{diagnostics}");
            assert!(!diagnostics.contains("E1707"), "{diagnostics}");
        }
    }
}

#[test]
fn async_scalar_reference_methods_and_imports() {
    let source = "class Reader { pub async fn read(self, x: &f64) -> f64 { await yield(); return x; } pub static async fn flag(x: &bool) -> bool { await yield(); return x; } } async fn main() { let reader = new Reader(); let x = 2.5; let flag = true; let y = await reader.read(&x); println(y); let z = await Reader::flag(&flag); println(z); }";
    let (out, ok) = compile_and_run(source);
    assert!(ok, "{out}");
    assert_eq!(out, "2.5\ntrue\n");
    let (out, ok) = compile_temp_project_and_run(
        &[
            (
                "reader.wi",
                "module reader; pub async fn read(x: &i64) -> i64 { await yield(); return x; }",
            ),
            (
                "main.wi",
                "import reader::read; async fn main() { let x = 42; let y = await read(&x); println(y); }",
            ),
        ],
        "main.wi",
    );
    assert!(ok, "{out}");
    assert_eq!(out, "42\n");
}

#[test]
fn async_scalar_reference_heap_places_relocate() {
    let source = "import std::collections::Array; class Box { pub value: i64; } async fn read(x: &i64) -> i64 { await yield(); gc_collect(); return x; } async fn main() { let b = new Box(42); let values: Array<i64> = [81]; let a = await read(&b.value); println(a); let v = await read(&values[0]); println(v); }";
    for mode in ["all", "relocate"] {
        let (out, ok) = compile_and_run_gc_stress_mode(source, mode);
        assert!(ok, "{mode}: {out}");
        assert_eq!(out, "42\n81\n");
    }
}

#[test]
fn async_scalar_reference_forwarding_chain() {
    for depth in [1, 8, 32] {
        let mut source = String::from("async fn f0(x: &i64) -> i64 { await yield(); return x; }");
        for i in 1..depth {
            source.push_str(&format!(
                "async fn f{i}(x: &i64) -> i64 {{ await yield(); return await f{}(&x); }}",
                i - 1
            ));
        }
        source.push_str(&format!(
            "async fn main() {{ let x = 42; let y = await f{}(&x); println(y); }}",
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
            "fn update(x: &mut i64) {} async fn read(x: &i64) { await yield(); update(&x); } fn main() {}",
            "E1701",
        ),
        (
            "async fn read(x: i64) {} async fn main() { let x = 42; await read(&x); }",
            "E1703",
        ),
        (
            "async fn read(x: &i64) {} async fn main() { let x = true; await read(&x); }",
            "E1705",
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
            let update =
                format!("async fn update(x: &mut {ty}) {{ await yield(); x = {updated}; }}");
            let body = match shape {
                0 => "await update(&x);".to_string(),
                1 => "let task = spawn update(&x); await yield(); await task;".to_string(),
                2 => "await forward(&x);".to_string(),
                3 => "await sync_forward(&x);".to_string(),
                4 => "await deferred(&x);".to_string(),
                5 => "let mut i = 0; while i < 3 { await update(&x); i = i + 1; }".to_string(),
                6 => "if true { await update(&x); }".to_string(),
                _ => "await immediate(&x);".to_string(),
            };
            let source = format!(
                "{update}
                async fn forward(x: &mut {ty}) {{ await yield(); await update(&x); }}
                fn sync_update(x: &mut {ty}) {{ x = {updated}; }}
                async fn sync_forward(x: &mut {ty}) {{ await yield(); sync_update(&x); }}
                async fn deferred(x: &mut {ty}) {{ defer {{ x = {updated}; }} await yield(); }}
                async fn immediate(x: &mut {ty}) {{ x = {updated}; }}
                async fn main() {{ let mut x = {initial}; {body} println(x); }}"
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
                "async fn update(a: {} {ty}, b: {} {ty}) {{ await yield(); }} async fn main() {{ let mut x = {initial}; await update({a}, {b}); }}",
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
    let source = "import std::collections::Array;
        class Box { pub value: i64; pub async fn update(self, x: &mut f64) { await yield(); gc_collect(); x = 4.25; } pub static async fn flag(x: &mut bool) { await yield(); x = true; } }
        async fn update(x: &mut i64) { await yield(); gc_collect(); x = 81; }
        async fn main() { let b = new Box(42); let values: Array<i64> = [42]; let mut f = 2.5; let mut flag = false; await update(&b.value); await update(&values[0]); await b.update(&f); await Box::flag(&flag); println(b.value); println(values[0]); println(f); println(flag); }";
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
            "import std::collections::Array; class Box {{ pub value: i64; }} async fn update(x: &mut i64) {{ await yield(); x = 2; }} async fn main() {{ let mut x = 1; let b = new Box(1); let values: Array<i64> = [1]; let a = spawn update(&{place}); let second = spawn update(&{place}); await a; await second; }}"
        );
        let errors = compile_error_stderr(&source);
        assert!(errors.contains("E1706"), "{source}\n{errors}");
    }
}

#[test]
fn async_mut_scalar_reference_import_and_distinct_places() {
    let (out, ok) = compile_temp_project_and_run(
        &[
            (
                "update.wi",
                "module update; pub async fn update(a: &mut i64, b: &mut i64) { await yield(); a = a + 1; b = b + 2; }",
            ),
            (
                "main.wi",
                "import update::update; async fn main() { let mut a = 1; let mut b = 2; await update(&a, &b); println(a); println(b); }",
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
        let mut source = String::from("async fn f0(x: &mut i64) { await yield(); x = x + 1; }");
        for i in 1..depth {
            source.push_str(&format!(
                "async fn f{i}(x: &mut i64) {{ await yield(); await f{}(&x); x = x + 1; }}",
                i - 1
            ));
        }
        source.push_str(&format!(
            "async fn main() {{ let mut x = 0; await f{}(&x); println(x); }}",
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
            (format!("let x = {initial}; await update(&x);"), "E1701"),
            (format!("let mut x = {initial}; await update(x);"), "E1702"),
            (
                format!("let mut x = {initial}; let task = spawn update(&x);"),
                "E1708",
            ),
            (format!("await update(&({initial}));"), "E1704"),
        ] {
            let errors = compile_error_stderr(&format!(
                "async fn update(x: &mut {ty}) {{ await yield(); }} async fn main() {{ {body} }}"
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
            let source = format!(
                "async fn borrow(x: {async_mode} {ty}) {{ await yield(); }} fn sync_use(x: {sync_mode} {ty}) {{}} async fn main() {{ let mut x = {initial}; let t = spawn borrow(&x); sync_use(&x); await t; }}"
            );
            let errors = compile_error_stderr(&source);
            assert!(errors.contains("E1706"), "{source}\n{errors}");
            assert!(
                errors.contains("task borrowing this place has not been awaited"),
                "{errors}"
            );
        }
    }
}

#[test]
fn async_mut_scalar_reference_sync_after_discharge_and_distinct_places() {
    for (ty, initial, updated, expected) in SCALARS {
        let source = format!(
            "async fn update(x: &mut {ty}) {{ await yield(); x = {updated}; }} fn sync_update(x: &mut {ty}) {{ x = {updated}; }} fn sync_read(x: &{ty}) -> {ty} {{ return x; }} async fn main() {{ let mut x = {initial}; let mut y = {initial}; let task = spawn update(&x); sync_update(&y); let before = sync_read(&y); await task; sync_update(&x); let after = sync_read(&x); println(after); println(y); }}"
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
            "sync_update(&x); await t;"
        } else {
            "await t; sync_update(&x);"
        };
        let main = format!(
            "import writer::sync_update; async fn update(x: &mut i64) {{ await yield(); x = 2; }} async fn main() {{ let mut x = 1; let t = spawn update(&x); {middle} println(x); }}"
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
            assert!(!errors.contains("E2003"), "{errors}");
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
                "await s.finish();"
            } else {
                "await c.finish();"
            };
            let source = format!(
                "async fn update(x: &mut {ty}) {{ await yield(); x = {updated}; }} async fn read(x: &{ty}) -> {ty} {{ await yield(); return x; }} async fn main() {{ let mut x = {initial}; let s = TaskScope::new(); {scope} c.add(spawn update(&x)); {finish} let y = await read(&x); println(y); }}"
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
            "async fn read(x: &i64) -> i64 {{ return x; }} fn escape(x: &i64) -> Task<i64> {{ {ret} }} fn main() {{}}"
        ));
        assert!(errors.contains("E1708"), "{ret}: {errors}");
    }
}

#[test]
fn async_scoped_borrow_heap_and_imported_forwarding() {
    let source = "import std::collections::Array;
        class Box { pub value: i64; pub async fn read(self, x: &i64) -> i64 { await yield(); gc_collect(); return x; } }
        async fn update(x: &mut i64) { await yield(); gc_collect(); x = x + 1; }
        async fn main() { let b = new Box(40); let values: Array<i64> = [41]; let s = TaskScope::new(); let c = s.child(); c.add(spawn update(&values[0])); let t = s.add(spawn b.read(&b.value)); await s.finish(); println(await t); println(values[0]); }";
    let (out, ok) = compile_and_run_gc_stress_mode(source, "relocate");
    assert!(ok, "{out}");
    assert_eq!(out, "40\n42\n");
    let (out, ok) = compile_temp_project_and_run(
        &[
            (
                "worker.wi",
                "module worker; async fn update(x: &mut i64) { await yield(); x = x + 1; } pub async fn scoped(x: &mut i64) { let s = TaskScope::new(); let c = s.child(); c.add(spawn update(&x)); await s.finish(); }",
            ),
            (
                "main.wi",
                "import worker::scoped; async fn main() { let mut x = 41; let s = TaskScope::new(); s.add(spawn scoped(&x)); await s.finish(); println(x); }",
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
                        "ready.send(1); let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv();"
                    }
                    _ => "await yield();",
                };
                let join = if exit == "cancel" {
                    "ready.recv(); scope.cancel(); let _ = await scope.finish();"
                } else {
                    "await scope.finish();"
                };
                let source = format!(
                    "async fn worker(x: {mode} {ty}, ready: Channel<i64>) {{
                        defer match recover() {{ Some(_) => {{}}, None => {{}} }};
                        defer {{ gc_collect(); println(x); }}
                        defer {{ gc_collect(); {cleanup} }}
                        {trigger}
                    }}
                    async fn main() {{ let mut x = {initial}; let ready = Channel<i64>::new();
                        let scope = TaskScope::new(); scope.add(spawn worker(&x, ready)); {join} println(x); }}"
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
                "await s.finish();"
            } else {
                "ready.recv(); s.cancel(); await s.finish();"
            };
            let source = format!(
                "import std::collections::Array;
                class Box {{ pub value: i64; }}
                fn cleanup(x: &mut i64) {{ gc_collect(); x = x + 1; }}
                async fn worker(x: &mut i64, ready: Channel<i64>) {{
                    defer match recover() {{ Some(_) => {{}}, None => {{}} }};
                    defer {{ gc_collect(); println(x); }}
                    defer {{ cleanup(&x); }}
                    x = 40; await yield(); {trigger}
                }}
                async fn main() {{ let b = new Box(0); let values: Array<i64> = [0];
                    let ready = Channel<i64>::new(); let s = TaskScope::new();
                    s.add(spawn worker(&{place}, ready)); {join} println({place}); }}"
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
        "async fn worker(x: &mut i64) {
            defer { gc_collect(); println(x); }
            defer { x = 42; panic(\"cleanup-panic\"); }
            await yield(); panic(\"body-panic\");
        }
        async fn main() { let mut x = 0; await worker(&x); }",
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
        let source = format!("fn heavy(x: &mut {ty}, started: AtomicBool, done: AtomicBool) {{
            x = {update}; started.store(true);
            while !done.load() {{ x = {update}; }}
        }}
        async fn work(x: &mut {ty}, started: AtomicBool, done: AtomicBool) -> bool {{
            heavy(&x, started, done); await yield(); return {check};
        }}
        async fn main() {{ let mut x = {initial}; let started = AtomicBool::new(false); let done = AtomicBool::new(false);
            let t = spawn work(&x, started, done); while !started.load() {{ await yield(); }}
            done.store(true); let result = await t; println(result); println({check}); }}");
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
        async fn work(x: &mut i64, started: AtomicBool, m: Mutex<i64>) {
            defer { x = x + 1; println("async defer"); }
            lock m as mut value {
                value = 7;
                heavy(&x, started);
                println("unreachable");
            }
        }
        async fn main() {
            let mut x = 0; let m = Mutex::new(0); let started = AtomicBool::new(false);
            let scope = TaskScope::new(); scope.add(spawn work(&x, started, m));
            while !started.load() { await yield(); }
            scope.cancel(); await scope.finish();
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
            let source = format!("import std::collections::Array;
                class Box {{ pub value: i64; }}
                fn heavy(x: &mut i64, depth: i64) {{
                    if depth > 1 {{ heavy(&x, depth - 1); }}
                    let mut i = 0; while i < 1000 {{ x = x + 1; i = i + 1; }}
                    gc_collect();
                }}
                async fn work(x: &mut i64) {{
                    let mut i = 0; while i < {count} {{ heavy(&x, {count}); await yield(); i = i + 1; }}
                }}
                async fn main() {{ let mut x = 0; let b = new Box(0); let values: Array<i64> = [0];
                    await work(&{place}); println({place}); }}");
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
            for declaration in [
                format!("async fn read(x: {mode} {ty}) {{}}"),
                format!("class Reader {{ async fn read(self, x: {mode} {ty}) {{}} }}"),
            ] {
                let source = format!(
                    "enum Choice {{ A, B }} interface Readable {{ fn read(self); }} {declaration} fn main() {{}}"
                );
                let errors = compile_error_stderr(&source);
                assert!(errors.contains("E1707"), "{source}: {errors}");
                assert!(errors.contains("unsupported type"), "{source}: {errors}");
                assert!(
                    errors.contains("no supported async borrow representation"),
                    "{source}: {errors}"
                );
            }
        }
    }
}
