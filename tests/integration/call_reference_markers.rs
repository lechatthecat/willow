use super::support::{
    TestProject, compile_and_run, compile_and_run_release, compile_and_run_with_env,
};

#[test]
fn call_reference_markers_example_debug_release() {
    let source = include_str!("../../example/explicit_reference_calls.wi");
    for run in [compile_and_run, compile_and_run_release] {
        let (out, ok) = run(source);
        assert!(ok, "{out}");
        assert_eq!(out, "42\n42\n43\n");
    }
}

#[test]
fn call_reference_markers_indirect_storage_and_gc() {
    let source = r#"
fn read(x: &String) -> String { gc_collect(); yield(); return x; }
fn write(x: &mut String) { gc_collect(); yield(); x = x + "!"; }
fn other(x: &mut String) { x = x + "?"; }
fn apply<T>(f: fn(&mut T), x: &mut T) { f(&mut x); }
fn choose(flag: bool) -> fn(&mut String) { return flag ? write : other; }
fn main() {
    let mut text = "hello";
    let f = choose(true);
    f(&mut text);
    apply(f, &mut text);
    let readers = [read];
    let reader = readers[0];
    println(reader(&mut text));
    let suffix = "?";
    let append = |x: &mut String| { yield(); gc_collect(); x = x + suffix; };
    let s = TaskScope::new();
    s.add(spawn append(&mut text));
    s.finish().join();
    println(text);
    let mut fraction = 1.5;
    let scale = |x: &mut f64| { x = x * 2.0; };
    scale(&mut fraction);
    println(fraction);
    let mut stored = write;
    let invoke_stored = |x: &mut String| { stored = other; stored(&mut x); };
    stored = other;
    invoke_stored(&mut text);
    println(text);
}
"#;
    let (out, ok) = compile_and_run_with_env(source, &[("WILLOW_GC_STRESS", "alloc")]);
    assert!(ok, "{out}");
    assert_eq!(out, "hello!!\nhello!!?\n3.0\nhello!!??\n");
}

#[test]
fn call_reference_markers_imported_forms() {
    for mode in ["&", "&mut"] {
        for arg in ["&", "&mut"] {
            for call in [
                "use_ref(ARG value)",
                "worker::use_ref(ARG value)",
                "f(ARG value)",
            ] {
                let worker = format!("pub fn use_ref(x: {mode} i64) -> i64 {{ return x; }}");
                let main = format!("import worker; import worker::use_ref; fn main() {{ let mut value = 42; let f = worker::use_ref; println({call}); }}").replace("ARG", arg);
                let project = TestProject::new(
                    "call_markers_import",
                    &[("main.wi", &main), ("worker.wi", &worker)],
                );
                let out = project.compile("main.wi");
                let errors = String::from_utf8_lossy(&out.stderr);
                if mode == "&mut" && arg == "&" {
                    assert!(!out.status.success());
                    assert!(
                        errors.contains("E1702") && errors.contains("requires `&mut`"),
                        "{errors}"
                    );
                } else {
                    assert!(out.status.success(), "{main}\n{errors}");
                    let out = project.run();
                    assert!(
                        out.status.success(),
                        "{}",
                        String::from_utf8_lossy(&out.stderr)
                    );
                    assert_eq!(String::from_utf8_lossy(&out.stdout), "42\n");
                }
            }
        }
    }
}

#[test]
fn call_reference_markers_indirect_cleanup_and_control_flow() {
    let source = r#"
fn touch(x: &mut String) { gc_collect(); x = x + "!"; }
fn fail(x: &mut String) { x = x + "?"; panic("expected"); }
fn guarded(f: fn(&mut String), x: &mut String) {
    defer match recover() { Some(_) => {}, None => {} };
    defer { gc_collect(); touch(&mut x); }
    f(&mut x);
}
fn main() {
    let mut text = "hello";
    guarded(fail, &mut text);
    let f = touch;
    for i in 0..3 { if i > 0 { f(&mut text); } }
    println(text);
}
"#;
    for run in [compile_and_run, compile_and_run_release] {
        let (out, ok) = run(source);
        assert!(ok, "{out}");
        assert_eq!(out, "hello?!!!\n");
    }
}
