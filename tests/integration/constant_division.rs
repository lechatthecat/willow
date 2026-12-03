use super::support::*;

#[test]
fn constant_division_check_and_build_reject_faults_in_every_policy() {
    for expression in [
        "1 / 0",
        "1 % (2 - 2)",
        "-9223372036854775808 / -1",
        "-9223372036854775808 % -1",
        "1 / (0 ** 4294967295)",
        "1 % (0 ** 4294967295)",
        "1 / (0 ** 4294967296)",
        "1 % (0 ** 4294967296)",
        "-9223372036854775808 / ((-1) ** 4294967295)",
        "-9223372036854775808 / ((-1) ** 4294967297)",
        "-9223372036854775808 % ((-1) ** 4294967297)",
    ] {
        let source = format!("fn main() {{ let result = {expression}; }}");
        let project = TestProject::new("constant_division", &[("main.wi", &source)]);
        let output = project.check("main.wi");
        assert!(!output.status.success());
        let message = if expression.contains("922") {
            "constant integer overflow"
        } else {
            "by constant zero"
        };
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(message),
            "{output:?}"
        );
        for mode in ["--debug", "--release"] {
            for checks in ["true", "false"] {
                let output =
                    project.compile_with_args("main.wi", &[mode, "--overflow-checks", checks]);
                assert!(!output.status.success(), "{expression} {mode} {checks}");
                assert!(
                    String::from_utf8_lossy(&output.stderr).contains(message),
                    "{output:?}"
                );
            }
        }
    }
}

#[test]
fn constant_division_large_powers_preserve_runtime_overflow_policy() {
    let source = r#"
fn main() {
    println(0 ** 0);
    println(0 ** 4294967296);
    println(1 ** 9223372036854775807);
    println((-1) ** 4294967296);
    println((-1) ** 4294967297);
    let unsigned_one: u64 = 1 ** 18446744073709551615;
    println(unsigned_one);
    if true {
        defer match recover() { Some(info) => println(info.message), None => {} }
        println(1 / ((2 ** 4294967296) * 0));
    }
}
"#;
    let prefix = "1\n0\n1\n1\n-1\n1\n";
    let (out, ok) = compile_and_run(source);
    assert!(ok, "{out}");
    assert_eq!(out, format!("{prefix}integer overflow: `**`\n"));
    let (out, ok) = compile_and_run_release_unchecked(source);
    assert!(ok, "{out}");
    assert_eq!(out, format!("{prefix}division by zero\n"));
}

#[test]
fn constant_division_resolves_imports_aliases_and_qualified_constants() {
    let constants = "module numbers; pub const ZERO: i64 = 0; pub const MIN: i64 = -9223372036854775808; pub const NEG: i64 = -1;";
    for (imports, expression, message) in [
        (
            "import numbers;",
            "1 / numbers::ZERO",
            "division by constant zero",
        ),
        (
            "import numbers as n;",
            "1 % n::ZERO",
            "remainder by constant zero",
        ),
        (
            "import numbers::ZERO;",
            "1 / ZERO",
            "division by constant zero",
        ),
        (
            "import numbers::ZERO as Z;",
            "1 / (Z + 0)",
            "division by constant zero",
        ),
        (
            "import numbers;",
            "numbers::MIN / numbers::NEG",
            "constant integer overflow",
        ),
    ] {
        let source = format!("{imports} fn main() {{ let result = {expression}; }}");
        let project = TestProject::new(
            "constant_division_import",
            &[("numbers.wi", constants), ("main.wi", &source)],
        );
        let output = project.check("main.wi");
        assert!(!output.status.success(), "{source}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(message),
            "{source}: {output:?}"
        );
    }
}

#[test]
fn constant_division_dynamic_guards_survive_unchecked_release() {
    let source = r#"
fn divide(a: i64, b: i64) -> i64 { return a / b; }
fn remainder(a: i64, b: i64) -> i64 { return a % b; }
fn main() {
    if true { defer match recover() { Some(info) => println(info.message), None => {} } divide(1, 0); }
    if true { defer match recover() { Some(info) => println(info.message), None => {} } remainder(1, 0); }
    if true { defer match recover() { Some(info) => println(info.message), None => {} } divide(-9223372036854775808, -1); }
    if true { defer match recover() { Some(info) => println(info.message), None => {} } remainder(-9223372036854775808, -1); }
    println(divide(-7, 2));
}
"#;
    let (out, ok) = compile_and_run_release_unchecked(source);
    assert!(ok, "{out}");
    assert_eq!(
        out,
        "division by zero\nremainder by zero\ninteger overflow: `i64::MIN / -1`\ninteger overflow: `i64::MIN % -1`\n-3\n"
    );
}
