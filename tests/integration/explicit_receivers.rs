use super::support::{compile_and_run, compile_error_stderr};

#[test]
fn explicit_receivers_example_preserves_dispatch_and_tasks() {
    let (output, success) = compile_and_run(include_str!("../../example/explicit_receivers.wi"));
    assert!(success, "{output}");
    assert_eq!(output, "22\n44\nexplicit\n22\n7\n22\n");
}

#[test]
fn explicit_receivers_diagnostic_and_static_body() {
    for source in [
        "class C { pub fn value() -> i64 { 1 } } fn main() {}",
        "interface I { fn value() -> i64; } fn main() {}",
        "interface I { fn value() -> i64 { 1 } } fn main() {}",
    ] {
        let error = compile_error_stderr(source);
        assert!(error.contains("E0550"), "{error}");
        assert!(error.contains("expected `self` here"), "{error}");
        assert!(
            error.contains("add `self` as the first parameter"),
            "{error}"
        );
        assert!(error.contains("static fn"), "{error}");
    }
    let error = compile_error_stderr(
        "class C { pub static fn value() -> i64 { self.value() } } fn main() {}",
    );
    assert!(error.contains("E0550"), "{error}");
}
