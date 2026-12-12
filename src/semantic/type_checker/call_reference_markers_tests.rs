use super::*;

fn check(source: &str) -> Vec<Diagnostic> {
    let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
    let (program, errors) = crate::parser::Parser::new(tokens).parse();
    assert!(errors.is_empty(), "{source}\n{errors:#?}");
    let mut checker = TypeChecker::new();
    checker.check_program(&program);
    checker
        .errors
        .into_iter()
        .filter(|d| d.severity == Severity::Error)
        .collect()
}

#[test]
fn call_reference_markers_call_form_matrix() {
    // Every form exercises read/read, read/mut, mut/mut and mut/read.
    for (form, declarations, call) in [
        ("direct", "fn use_ref(x: MODE i64) {}", "use_ref(ARG x);"),
        (
            "method",
            "class C { pub fn use_ref(self, x: MODE i64) {} }",
            "let c = new C(); c.use_ref(ARG x);",
        ),
        (
            "static",
            "class C { pub static fn use_ref(x: MODE i64) {} }",
            "C::use_ref(ARG x);",
        ),
        (
            "constructor",
            "class C { pub init(self, x: MODE i64) {} }",
            "let c = new C(ARG x);",
        ),
        ("generic", "fn use_ref<T>(x: MODE T) {}", "use_ref(ARG x);"),
        (
            "explicit generic",
            "fn use_ref<T>(x: MODE T) {}",
            "use_ref<i64>(ARG x);",
        ),
        (
            "spawn",
            "fn use_ref(x: MODE i64) { yield(); }",
            "let t = spawn use_ref(ARG x); t.join();",
        ),
        (
            "scope",
            "fn use_ref(x: MODE i64) { yield(); }",
            "let s = TaskScope::new(); s.add(spawn use_ref(ARG x)); s.finish().join();",
        ),
        (
            "closure body",
            "fn use_ref(x: MODE i64) {}",
            "let f = || { let mut x = 0; use_ref(ARG x); }; f();",
        ),
        (
            "function value",
            "fn use_ref(x: MODE i64) {}",
            "let f = use_ref; f(ARG x);",
        ),
        (
            "closure parameter",
            "",
            "let f = |x: MODE i64| {}; f(ARG x);",
        ),
        (
            "spawned function value",
            "fn use_ref(x: MODE i64) { yield(); }",
            "let f = use_ref; let t = spawn f(ARG x); t.join();",
        ),
        (
            "scoped closure",
            "",
            "let f = |x: MODE i64| { yield(); }; let s = TaskScope::new(); s.add(spawn f(ARG x)); s.finish().join();",
        ),
        (
            "higher order generic",
            "fn use_ref<T>(f: fn(MODE T), x: MODE T) { f(ARG x); }",
            "let f = |x: MODE i64| {}; use_ref(f, MODE x);",
        ),
        (
            "function value body",
            "fn use_ref(x: MODE i64) {} fn run() { let mut x = 0; use_ref(ARG x); }",
            "let f = run; f();",
        ),
        (
            "interface",
            "interface I { fn use_ref(self, x: MODE i64); } class C implements I { pub fn use_ref(self, x: MODE i64) {} }",
            "let c: I = new C(); c.use_ref(ARG x);",
        ),
        (
            "virtual",
            "open class C { pub open fn use_ref(self, x: MODE i64) {} } class D extends C { pub override fn use_ref(self, x: MODE i64) {} }",
            "let c: C = new D(); c.use_ref(ARG x);",
        ),
    ] {
        for (mode, arg, valid) in [
            ("&", "&", true),
            ("&", "&mut", true),
            ("&mut", "&mut", true),
            ("&mut", "&", false),
        ] {
            let source = format!("{declarations} fn main() {{ let mut x = 0; {call} }}")
                .replace("MODE", mode)
                .replace("ARG", arg);
            let errors = check(&source);
            if valid {
                assert!(
                    errors.is_empty(),
                    "{form} {mode}/{arg}: {errors:#?}\n{source}"
                );
            } else {
                assert!(
                    errors.iter().any(
                        |d| d.code == ErrorCode::E1702 && d.message.contains("requires `&mut`")
                    ),
                    "{form}: {errors:#?}"
                );
            }
        }
    }
}

#[test]
fn call_reference_markers_nested_reborrows() {
    for (mode, arg, valid) in [
        ("&", "&mut", false),
        ("&mut", "&", false),
        ("&mut", "&mut", true),
    ] {
        let errors = check(&format!(
            "fn write(x: &mut i64) {{ x = 1; }} fn forward(x: {mode} i64) {{ write({arg} x); }}"
        ));
        assert_eq!(errors.is_empty(), valid, "{mode}/{arg}: {errors:#?}");
    }
    assert!(check("fn read(x: &i64) {} fn forward(x: &i64) { read(&mut x); }").is_empty());
    let errors = check("fn read(x: &i64) { x = 1; } fn main() { let mut x = 0; read(&mut x); }");
    assert!(errors.iter().any(|d| d.code == ErrorCode::E0302));
}

#[test]
fn call_reference_markers_value_parameters_reject_both_markers() {
    for arg in ["&", "&mut"] {
        for body in [
            "fn take(x: i64) {} fn main() { let x = 0; take(ARG x); }",
            "fn main() { let f = |x: i64| x; let x = 0; f(ARG x); }",
        ] {
            assert!(
                check(&body.replace("ARG", arg))
                    .iter()
                    .any(|d| d.code == ErrorCode::E1703)
            );
        }
    }
}

#[test]
fn call_reference_markers_places_and_aliases() {
    for place in ["x", "c.value", "a[0]"] {
        let source = format!(
            "class C {{ pub value: i64; }} fn write(x: &mut i64) {{ x = 1; }} fn main() {{ let mut x = 0; let c = new C(0); let a = [0]; write(&mut {place}); }}"
        );
        assert!(check(&source).is_empty(), "{source}");
        assert!(
            check(&source.replace("write(&mut", "write(&"))
                .iter()
                .any(|d| d.code == ErrorCode::E1702)
        );
    }
    assert!(
        check("fn read(a: &i64, b: &i64) {} fn main() { let x = 0; read(&mut x, &mut x); }")
            .is_empty()
    );
    assert!(
        check(
            "fn write(a: &mut i64, b: &i64) {} fn main() { let mut x = 0; write(&mut x, &mut x); }"
        )
        .iter()
        .any(|d| d.code == ErrorCode::E1706)
    );
}

#[test]
fn call_reference_markers_callable_contracts_are_invariant() {
    for (expected, declared) in [("&", "&mut"), ("&mut", "&"), ("", "&mut"), ("&mut", "")] {
        let source = format!(
            "fn target(x: {declared} i64) {{}} fn main() {{ let f: fn({expected} i64) = target; }}"
        );
        assert!(!check(&source).is_empty(), "{source}");
    }
    assert!(check("fn apply(f: fn(&mut i64), x: &mut i64) { f(&mut x); } fn main() { let mut x = 0; apply(|v| { v = 1; }, &mut x); }").is_empty());
}

#[test]
fn call_reference_markers_argument_counts_scale_linearly() {
    for n in [16, 64, 256] {
        let parameters = (0..n)
            .map(|i| format!("x{i}: &mut i64"))
            .collect::<Vec<_>>()
            .join(",");
        let locals = (0..n)
            .map(|i| format!("let mut x{i} = 0;"))
            .collect::<String>();
        for marker in ["&mut", "&"] {
            let args = (0..n)
                .map(|i| format!("{marker} x{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let source =
                format!("fn take({parameters}) {{}} fn main() {{ {locals} take({args}); }}");
            let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
            let (program, errors) = crate::parser::Parser::new(tokens).parse();
            assert!(errors.is_empty());
            let mut checker = TypeChecker::new();
            checker.check_program(&program);
            assert_eq!(checker.reference_arg_modes.len(), n);
            assert_eq!(checker.errors.len(), if marker == "&mut" { 0 } else { n });
            assert!(checker.errors.iter().all(|d| d.code == ErrorCode::E1702));
            println!(
                "reference arguments n={n} marker={marker}: modes={} diagnostics={}",
                checker.reference_arg_modes.len(),
                checker.errors.len()
            );
        }
    }
}

#[test]
fn call_reference_markers_lambda_array_permissions() {
    for mode in ["", "&", "&mut"] {
        for operation in ["a[0] = 1;", "a.push(1);", "write(&mut a);"] {
            let source = format!(
                "import std::collections::Array; fn write(a: &mut Array<i64>) {{}} fn main() {{ let f = |a: {mode} Array<i64>| {{ {operation} }}; }}"
            );
            let errors = check(&source);
            assert_eq!(errors.is_empty(), mode == "&mut", "{source}: {errors:?}");
        }
    }
}
