use super::support::*;

#[test]
fn test_diagnostics_include_codes_and_help() {
    let cases: Vec<(&str, &[&str])> = vec![
        (
            r#"
fn main() {
    let x = 1;
    x = 2;
}
"#,
            &[
                "error[E0301]",
                "cannot assign to immutable variable `x`",
                "help: declare it as mutable",
            ],
        ),
        (
            r#"
fn main() {
    let x = 1
}
"#,
            &["error[E0102]", "expected `;` after statement"],
        ),
        (
            r#"
fn main() {
    let x: i64 = true;
}
"#,
            &["error[E0201]", "expected `i64`, found `bool`"],
        ),
        (
            r#"
fn main() {
    if 1 {
        println(1);
    }
}
"#,
            &[
                "error[E0201]",
                "condition must be `bool`",
                "help: use an explicit comparison",
            ],
        ),
        (
            r#"
fn main() {
    println(missing);
}
"#,
            &["error[E0350]", "cannot find variable `missing`"],
        ),
        (
            r#"
fn main() {
    let $x = 1;
}
"#,
            &["error[E0050]", "invalid character `$`"],
        ),
        (
            r#"
fn add(a: i64, b: i64) -> i64 {
    return a + b;
}

fn main() {
    println(add(1));
}
"#,
            &[
                "error[E0201]",
                "function `add` takes 2 argument(s) but 1 were supplied",
                "wrong number of arguments",
            ],
        ),
        (
            r#"
fn main() {
    missing();
}
"#,
            &[
                "error[E0350]",
                "cannot find function `missing`",
                "not found in this scope",
            ],
        ),
        (
            r#"
fn main() {
    println("hello);
}
"#,
            &[
                "error[E0050]",
                "unterminated string literal",
                "string starts here but never ends",
            ],
        ),
    ];

    for (source, expected_parts) in cases {
        let stderr = compile_error_stderr(source);
        for part in expected_parts {
            assert!(
                stderr.contains(part),
                "stderr did not contain `{part}`:\n{stderr}"
            );
        }
    }
}

#[test]
fn test_diagnostic_wrong_argument_type_details() {
    assert_compile_error_contains(
        r#"
fn takes_i64(x: i64) -> i64 {
    return x;
}

fn main() {
    println(takes_i64(true));
}
"#,
        &["error[E0201]", "expected `i64`", "found `bool`"],
    );
}

#[test]
fn test_diagnostic_return_type_mismatch_details() {
    assert_compile_error_contains(
        r#"
fn bad() -> i64 {
    return false;
}

fn main() {
    println(1);
}
"#,
        &["error[E0201]", "expected `i64`", "found `bool`"],
    );
}

#[test]
fn test_diagnostic_arithmetic_type_mismatch_details() {
    assert_compile_error_contains(
        r#"
fn main() {
    println(1 + true);
}
"#,
        &["error[E0202]", "operator `+`", "`i64`", "`bool`"],
    );
}

#[test]
fn test_diagnostic_logical_operand_details() {
    assert_compile_error_contains(
        r#"
fn main() {
    println(true && 1);
}
"#,
        &["error[E0202]", "logical operator requires `bool` operands"],
    );
}

#[test]
fn test_diagnostic_unary_not_requires_bool_or_integer_details() {
    // `!` is logical on `bool` and bitwise on integers.
    assert_compile_error_contains(
        r#"
fn main() {
    println(!1.0);
}
"#,
        &[
            "error[E0202]",
            "unary `!`",
            "requires `bool` or an integer, found `f64`",
        ],
    );
}

#[test]
fn test_diagnostic_while_condition_details() {
    assert_compile_error_contains(
        r#"
fn main() {
    while 1 {
        println(1);
    }
}
"#,
        &[
            "error[E0201]",
            "condition must be `bool`",
            "found `i64`",
            "use an explicit comparison",
        ],
    );
}

#[test]
fn test_diagnostic_assignment_type_mismatch_details() {
    assert_compile_error_contains(
        r#"
fn main() {
    let mut x = 1;
    x = false;
}
"#,
        &["error[E0201]", "expected `i64`", "found `bool`"],
    );
}

#[test]
fn test_diagnostic_immutable_assignment_points_to_declaration() {
    assert_compile_error_contains(
        r#"
fn main() {
    let x = 1;
    x = 2;
}
"#,
        &[
            "error[E0301]",
            "cannot assign to immutable variable `x`",
            "4 |     x = 2;",
            "^ cannot assign",
            "3 |     let x = 1;",
            "declared immutable here",
            "help: declare it as mutable: `let mut x = ...`",
        ],
    );
}

#[test]
fn test_diagnostic_parameter_assignment_has_parameter_code() {
    assert_compile_error_contains(
        r#"
fn reset(x: i64) {
    x = 0;
}

fn main() {
    reset(1);
}
"#,
        &[
            "error[E0301]",
            "cannot assign to immutable parameter `x`",
            "introduce a mutable local variable",
        ],
    );
}

#[test]
fn test_diagnostic_duplicate_variable_points_to_redefinition() {
    assert_compile_error_contains(
        r#"
fn main() {
    let x = 1;
    let x = 2;
    println(x);
}
"#,
        &[
            "error[E0351]",
            "variable `x` is already defined",
            "previous definition",
        ],
    );
}

#[test]
fn test_diagnostic_local_scope_does_not_leak() {
    assert_compile_error_contains(
        r#"
fn main() {
    if true {
        let inside = 1;
    }

    println(inside);
}
"#,
        &["error[E0350]", "cannot find variable `inside`"],
    );
}

#[test]
fn test_diagnostic_invalid_character_is_source_aware() {
    let stderr = compile_error_stderr(
        r#"
fn main() {
    let $x = 1;
}
"#,
    );
    let temp_diag_prefix = format!(" --> {}", temp_path("willow_diag_"));
    for part in [
        "error[E0050]",
        "invalid character `$`",
        temp_diag_prefix.as_str(),
        ":3:9",
        "3 |     let $x = 1;",
        "        ^ invalid character",
    ] {
        assert!(
            stderr.contains(part),
            "stderr did not contain `{part}`:\n{stderr}"
        );
    }
}

#[test]
fn test_diagnostic_bitwise_and_on_bool_suggests_logical_and() {
    // Binary `&` is the integer bitwise operator; on `bool`
    // operands it points at `&&`.
    assert_compile_error_contains(
        r#"
fn main() {
    println(true & false);
}
"#,
        &[
            "error[E0202]",
            "cannot apply operator `&` to `bool` and `bool`",
            ":3:18",
            "3 |     println(true & false);",
            "                 ^ `&` requires two operands of the same integer type",
            "for `bool` operands, use `&&`",
        ],
    );
}

#[test]
fn test_reference_escape_return_expression_is_rejected() {
    assert_compile_error_contains(
        r#"
fn leak() -> i64 {
    let value = 1;
    return &value;
}

fn main() {
    println(1);
}
"#,
        &["error[E0102]", "`&` is only valid before a call argument"],
    );
}

#[test]
fn test_diagnostic_single_pipe_on_bool_is_an_error() {
    // Binary `|` is the `i64` bitwise operator, so
    // `true | false` is a type error; logical or is `||`.
    assert!(expect_compile_error(
        r#"
fn main() {
    println(true | false);
}
"#
    ));
}

#[test]
fn test_diagnostic_unterminated_string_is_source_aware() {
    assert_compile_error_contains(
        r#"
fn main() {
    println("hello);
}
"#,
        &[
            "error[E0050]",
            "unterminated string literal",
            ":3:13",
            "3 |     println(\"hello);",
            "string starts here but never ends",
        ],
    );
}

#[test]
fn test_diagnostic_missing_return_value_from_non_void_function() {
    assert_compile_error_contains(
        r#"
fn bad() -> i64 {
    return;
}

fn main() {
    println(1);
}
"#,
        &["error[E0201]", "expected `i64`", "found `void`"],
    );
}

#[test]
fn test_diagnostic_return_value_from_void_function() {
    assert_compile_error_contains(
        r#"
fn bad() {
    return 1;
}

fn main() {
    bad();
}
"#,
        &["error[E0201]", "expected `void`", "found `i64`"],
    );
}

#[test]
fn test_error_immutable_assign() {
    assert!(expect_compile_error(
        r#"
fn main() {
    let x = 1;
    x = 2;
}
"#
    ));
}

#[test]
fn test_error_type_mismatch() {
    assert!(expect_compile_error(
        r#"
fn main() {
    let x: i64 = true;
}
"#
    ));
}

#[test]
fn test_error_condition_not_bool() {
    assert!(expect_compile_error(
        r#"
fn main() {
    let x = 5;
    if x { println(x); }
}
"#
    ));
}

#[test]
fn test_error_undefined_variable() {
    assert!(expect_compile_error(
        r#"
fn main() {
    println(undefined_var);
}
"#
    ));
}

#[test]
fn test_error_invalid_char() {
    assert!(expect_compile_error(
        r#"
fn main() {
    let $x = 1;
}
"#
    ));
}

#[test]
fn test_error_missing_semicolon() {
    assert!(expect_compile_error(
        r#"
fn main() {
    let x = 1
}
"#
    ));
}

#[test]
fn test_error_wrong_argument_count() {
    assert!(expect_compile_error(
        r#"
fn add(a: i64, b: i64) -> i64 {
    return a + b;
}

fn main() {
    println(add(1));
}
"#
    ));
}

#[test]
fn test_error_wrong_argument_type() {
    assert!(expect_compile_error(
        r#"
fn takes_i64(x: i64) -> i64 {
    return x;
}

fn main() {
    println(takes_i64(true));
}
"#
    ));
}

#[test]
fn test_error_unknown_function() {
    assert!(expect_compile_error(
        r#"
fn main() {
    missing();
}
"#
    ));
}

#[test]
fn test_error_return_type_mismatch() {
    assert!(expect_compile_error(
        r#"
fn bad() -> i64 {
    return false;
}

fn main() {
    println(1);
}
"#
    ));
}

#[test]
fn test_error_arithmetic_type_mismatch() {
    assert!(expect_compile_error(
        r#"
fn main() {
    println(1 + true);
}
"#
    ));
}

#[test]
fn test_error_logical_operand_not_bool() {
    assert!(expect_compile_error(
        r#"
fn main() {
    println(true && 1);
}
"#
    ));
}

#[test]
fn test_error_unary_not_rejects_string() {
    assert!(expect_compile_error(
        r#"
fn main() {
    println(!"text");
}
"#
    ));
}

#[test]
fn test_error_while_condition_not_bool() {
    assert!(expect_compile_error(
        r#"
fn main() {
    while 1 {
        println(1);
    }
}
"#
    ));
}

#[test]
fn test_error_assign_to_parameter() {
    assert!(expect_compile_error(
        r#"
fn reset(x: i64) {
    x = 0;
}

fn main() {
    reset(1);
}
"#
    ));
}

#[test]
fn test_error_unterminated_string() {
    assert!(expect_compile_error(
        r#"
fn main() {
    println("hello);
}
"#
    ));
}

// ── Function values and lambdas ───────────────────────────────────────────────

#[test]
fn test_named_function_passed_as_argument() {
    let (out, ok) = compile_and_run(
        r#"
fn double(x: i64) -> i64 {
    return x * 2;
}
fn apply(x: i64, f: fn(i64) -> i64) -> i64 {
    return f(x);
}
fn main() {
    println(apply(10, double));
}
"#,
    );
    assert!(ok, "compilation failed");
    assert_eq!(out, "20\n");
}

#[test]
fn test_non_capturing_lambda_as_argument() {
    let (out, ok) = compile_and_run(
        r#"
fn apply(x: i64, f: fn(i64) -> i64) -> i64 {
    return f(x);
}
fn main() {
    println(apply(10, |x: i64| x * 2));
}
"#,
    );
    assert!(ok, "compilation failed");
    assert_eq!(out, "20\n");
}

#[test]
fn test_lambda_stored_in_variable_and_called() {
    let (out, ok) = compile_and_run(
        r#"
fn main() {
    let f: fn(i64) -> i64 = |x: i64| x + 5;
    println(f(10));
    println(f(20));
}
"#,
    );
    assert!(ok, "compilation failed");
    assert_eq!(out, "15\n25\n");
}

#[test]
fn test_zero_param_lambda() {
    let (out, ok) = compile_and_run(
        r#"
fn call(f: fn() -> i64) -> i64 {
    return f();
}
fn main() {
    println(call(|| 42));
}
"#,
    );
    assert!(ok, "compilation failed");
    assert_eq!(out, "42\n");
}

#[test]
fn test_lambda_with_block_body() {
    let (out, ok) = compile_and_run(
        r#"
fn apply(x: i64, f: fn(i64) -> i64) -> i64 {
    return f(x);
}
fn main() {
    let result = apply(5, |x: i64| {
        let y = x * x;
        return y + 1;
    });
    println(result);
}
"#,
    );
    assert!(ok, "compilation failed");
    assert_eq!(out, "26\n");
}

// ── Parser error focused tests ───────────────────────────────────────────────

#[test]
fn test_diagnostic_missing_closing_brace() {
    assert_compile_error_contains(
        r#"
fn main() {
    let x = 1;
"#,
        &["error[E0102]", "expected `}` to close block"],
    );
}

#[test]
fn test_diagnostic_missing_closing_paren() {
    assert_compile_error_contains(
        r#"
fn main() {
    println(1;
}
"#,
        &["error[E0102]", "expected `)` to close parenthesis"],
    );
}

#[test]
fn test_diagnostic_invalid_function_name() {
    assert_compile_error_contains(
        r#"
fn () {
}
fn main() {}
"#,
        &["error[E0102]", "expected identifier"],
    );
}

#[test]
fn test_diagnostic_invalid_type_annotation() {
    assert_compile_error_contains(
        r#"
fn main() {
    let x: = 1;
}
"#,
        &["error[E0102]"],
    );
}

#[test]
fn test_diagnostic_missing_semicolon_has_code() {
    assert_compile_error_contains(
        r#"
fn main() {
    let x = 1
}
"#,
        &["error[E0102]", "expected `;` after statement"],
    );
}

// ── Multiple independent diagnostics ─────────────────────────────────────────

#[test]
fn test_multiple_type_errors_in_different_functions_all_reported() {
    // Two independent arithmetic type mismatches in separate functions.
    // Both should be reported in a single compile run.
    let stderr = compile_error_stderr(
        r#"
fn bad_add(a: i64, b: bool) -> i64 {
    return a + b;
}

fn bad_mul(x: bool, y: i64) -> i64 {
    return x * y;
}

fn main() {
    bad_add(1, true);
    bad_mul(false, 2);
}
"#,
    );
    let error_count = stderr.matches("error[").count();
    assert!(
        error_count >= 2,
        "expected at least 2 independent errors, got {error_count}:\n{stderr}"
    );
}

#[test]
fn test_multiple_parse_errors_all_reported() {
    // Two functions with missing closing braces.
    // The parser recovers after each item and should surface both errors.
    let stderr = compile_error_stderr(
        r#"
fn a() -> i64 {
    return $

fn b() -> i64 {
    return #
}

fn main() {}
"#,
    );
    let error_count = stderr.matches("error[").count();
    assert!(
        error_count >= 2,
        "expected at least 2 parse errors, got {error_count}:\n{stderr}"
    );
}

#[test]
fn test_parse_errors_precede_semantic_checks() {
    // One function has a parse error (missing RHS); another has a type error.
    // Semantic checks wait for complete syntax to avoid misleading cascades.
    let stderr = compile_error_stderr(
        r#"
fn bad_parse() -> i64 {
    return 1 +;
}

fn bad_type(x: bool) -> i64 {
    return x + 1;
}

fn main() {}
"#,
    );
    let error_count = stderr.matches("error[").count();
    assert!(
        error_count == 1,
        "expected only the parse error, got {error_count}:\n{stderr}"
    );
}

// ── Fix suggestions ───────────────────────────────────────────────────────────

#[test]
fn test_fix_suggestion_immutable_shows_mut_insertion() {
    // E0301 must show a code fix block with `mut ` inserted after `let `.
    assert_compile_error_contains(
        r#"
fn main() {
    let count = 0;
    count = count + 1;
}
"#,
        &[
            "error[E0301]",
            "cannot assign to immutable variable `count`",
            "help: declare it as mutable",
            // fix block: modified source line and `+` markers
            "let mut count = 0;",
            "++++",
        ],
    );
}

#[test]
fn test_fix_suggestion_secondary_label_shown_before_fix() {
    // The secondary "declared immutable here" label must appear in the error
    // body, and the fix block must appear after the help line.
    let stderr = compile_error_stderr(
        r#"
fn main() {
    let x = 1;
    x = 2;
}
"#,
    );
    let label_pos = stderr
        .find("declared immutable here")
        .expect("missing secondary label");
    let fix_pos = stderr.find("let mut x = 1;").expect("missing fix line");
    assert!(
        label_pos < fix_pos,
        "secondary label should appear before the fix block:\n{stderr}"
    );
}

// ── Option-only access and interface defense ────────────────────────────────

/// Direct class fields are statically non-optional after the Option migration.
#[test]
fn test_direct_class_field_access_runs_without_nullable_guard() {
    let src = r#"
class Box {
    pub value: i64;
}

fn read(b: Box) -> i64 {
    return b.value;
}

fn main() {
    let b = new Box(42);
    println(read(b));
}
"#;
    let (out, ok) = compile_and_run(src);
    assert!(ok, "field access in debug mode should compile and run");
    assert_eq!(out, "42\n");
}

/// Direct class method receivers are likewise statically non-optional.
#[test]
fn test_direct_class_method_call_runs_without_nullable_guard() {
    let src = r#"
class Counter {
    pub count: i64;

    pub fn get(self) -> i64 {
        return self.count;
    }
}

fn main() {
    let c = new Counter(7);
    println(c.get());
}
"#;
    let (out, ok) = compile_and_run(src);
    assert!(ok, "method call in debug mode should compile and run");
    assert_eq!(out, "7\n");
}

/// Opening Option values yields an ordinary non-optional payload.
#[test]
fn test_option_match_exposes_valid_class_payload() {
    let src = r#"
class Node {
    pub value: i64;
    pub next: Option<Node>;
}

fn sum_chain(n: Option<Node>) -> i64 {
    match n {
        Some(value) => match value.next {
            Some(next) => return value.value + next.value,
            None => return value.value,
        },
        None => return 0,
    }
}

fn main() {
    let b = new Node(20, None);
    let a = new Node(10, Some(b));
    println(sum_chain(Some(a)));   // 30
    println(sum_chain(Some(b)));   // 20
    let c: Option<Node> = None;
    println(sum_chain(c));   // 0
}
"#;
    let (out, ok) = compile_and_run(src);
    assert!(
        ok,
        "Option match should not trigger invalid-reference check"
    );
    assert_eq!(out, "30\n20\n0\n");
}

/// Release direct access has the same Option-free class behavior.
#[test]
fn test_release_direct_class_access_runs_normally() {
    let id = unique_test_id();
    let src_path = temp_path(format!("willow_nil_rel_{}.wi", id));
    let bin_path = temp_path(format!("willow_nil_rel_{}", id));

    let source = r#"
class Box { pub value: i64; }
fn read(b: Box) -> i64 { return b.value; }
fn main() { println(read(new Box(99))); }
"#;
    std::fs::write(&src_path, source).unwrap();

    let compiler = env!("CARGO_BIN_EXE_willow");
    let output = std::process::Command::new(compiler)
        .args(["build", &src_path, "-o", &bin_path, "--release"])
        .test_output()
        .expect("failed to run compiler");

    assert!(output.status.success(), "release build should succeed");

    let run_output = std::process::Command::new(&bin_path)
        .test_output()
        .expect("failed to run binary");

    let _ = std::fs::remove_file(&src_path);
    let _ = std::fs::remove_file(&bin_path);
    let _ = std::fs::remove_file(format!("{bin_path}.wsmap"));

    let stdout = String::from_utf8_lossy(&run_output.stdout);
    let stderr = String::from_utf8_lossy(&run_output.stderr);

    assert_eq!(
        stdout.trim(),
        "99",
        "release binary should print correct output"
    );
    assert!(
        !stderr.contains("nil dereference"),
        "release binary should not print nil dereference message; stderr: {stderr}"
    );
}

/// The interface-dispatch defense remains linked even though safe source cannot
/// construct an invalid two-word interface box.
#[test]
fn test_interface_nil_defense_message_is_embedded_in_binary() {
    let source = r#"
interface Reader { fn read(self) -> i64; }
class Box implements Reader { pub value: i64; pub fn read(self) -> i64 { return self.value; } }
fn main() { let reader: Reader = new Box(1); println(reader.read()); }
"#;
    let id = unique_test_id();
    let src_path = temp_path(format!("willow_nil_msg_{}.wi", id));
    let bin_path = temp_path(format!("willow_nil_msg_{}", id));

    std::fs::write(&src_path, source).unwrap();

    let compiler = env!("CARGO_BIN_EXE_willow");
    let output = std::process::Command::new(compiler)
        .args(["build", &src_path, "-o", &bin_path])
        .test_output()
        .expect("failed to compile");
    assert!(output.status.success(), "should compile");

    let binary = std::fs::read(&bin_path).expect("binary should exist");
    let content = String::from_utf8_lossy(&binary);

    let _ = std::fs::remove_file(&src_path);
    let _ = std::fs::remove_file(&bin_path);
    let _ = std::fs::remove_file(format!("{bin_path}.wsmap"));

    assert!(
        content.contains("nil dereference"),
        "binary should contain nil dereference diagnostic message"
    );
}

// ── Match expression tests ─────────────────────────────────────────────────────

#[test]
fn frozen_array_import() {
    let source = include_str!("../../tests/regressions/diagnostic_collections.wi");
    let (out, ok) = compile_and_run(source);
    assert!(ok, "{out}");
    assert_eq!(out, "2\nb\n");
    let error = compile_error_stderr("import std::collections::FrozenArry; fn main() {}");
    assert!(error.contains("FrozenArray"), "{error}");
}

#[test]
fn substring_panic_values() {
    for (text, start, end, len) in [
        ("s", 5, 100, 1),
        ("abc", -1, 1, 3),
        ("abc", 2, 1, 3),
        ("日本", 1, 3, 6),
        ("日本", 0, 4, 6),
        ("", 0, 1, 0),
        ("s", 0, i64::MAX, 1),
        ("s", i64::MIN, 0, 1),
    ] {
        // The lexer bounds positive literals before unary negation.
        let start_expr = if start == i64::MIN {
            "(-9223372036854775807 - 1)".to_owned()
        } else {
            start.to_string()
        };
        let source = format!(
            r#"fn main() {{ defer match recover() {{ Some(info) => println(info.message), None => {{}} }} "{text}".substring({start_expr}, {end}); }}"#
        );
        let (out, ok) = compile_and_run(&source);
        assert!(ok, "{out}");
        assert!(
            out.contains(&format!("start={start}, end={end}, len={len}")),
            "{out}"
        );
        assert!(out.contains("UTF-8 boundaries"), "{out}");
    }
}

#[test]
fn generic_interface_extends_has_one_dedicated_diagnostic() {
    let stderr = compile_error_stderr(
        "interface Predicate<T> { fn accepts(self, value: T) -> bool; }\n\
         pub interface Filter extends Predicate<i64> {\n\
             fn describe(self) -> String;\n\
             fn extra(self) -> i64 { if true { return 1; } return 0; }\n\
         }\n\
         fn main() {}",
    );
    assert!(stderr.contains("error[E0427]"), "{stderr}");
    assert!(
        stderr.contains("generic interface instantiation in `extends` is not supported yet"),
        "{stderr}"
    );
    assert_eq!(stderr.matches("error[E").count(), 1, "{stderr}");
    assert!(!stderr.contains("reserved keyword"), "{stderr}");
}

#[test]
fn diagnostic_workarounds_run() {
    let (output, ok) = compile_and_run(include_str!(
        "../../tests/regressions/diagnostic_workarounds.wi"
    ));
    assert!(ok, "{output}");
    assert_eq!(output, "9\n6\n2\n4\n7\n");
}

#[test]
fn unused_import_warning_is_successful_check() {
    let source = temp_path(format!("willow_unused_import_{}.wi", unique_test_id()));
    fs::write(&source, "import std::collections::Array; fn main() {}\n").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_willow"))
        .args(["check", &source])
        .test_output()
        .unwrap();
    fs::remove_file(&source).unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("warning[W2003]"), "{stderr}");
    assert!(stderr.contains("unused import `Array`"), "{stderr}");
}

#[test]
fn enum_alias_checks_have_no_unused_warning() {
    for body in [
        "fn f() -> Result<i64, String> { return res::Result::Ok(1); }",
        "fn f(r: Result<i64, String>) { match r { res::Result::Ok(n) => println(n), res::Result::Err(e) => println(e) } }",
    ] {
        let source = temp_path(format!("willow_enum_alias_{}.wi", unique_test_id()));
        fs::write(
            &source,
            format!("import std::result as res; {body} fn main() {{}}"),
        )
        .unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_willow"))
            .args(["check", &source])
            .test_output()
            .unwrap();
        fs::remove_file(&source).unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert!(!stderr.contains("W2003"), "{stderr}");
    }
}

#[test]
fn match_arm_actionable_diagnostics() {
    for (body, message, help) in [
        (
            "break",
            "`break` in a match arm requires a block",
            "{ break; }",
        ),
        (
            "continue",
            "`continue` in a match arm requires a block",
            "{ continue; }",
        ),
        (
            "n += 1",
            "assignment in a match arm requires a block",
            "_ => { n += 1; } }",
        ),
        (
            "{ let y = 1; y }",
            "block arms cannot yield a value",
            "helper function and call it as an expression arm",
        ),
    ] {
        let source =
            format!("fn main() {{ let mut n = 0; while true {{ match true {{ _ => {body} }} }} }}");
        let stderr = compile_error_stderr(&source);
        assert!(stderr.contains(message), "{stderr}");
        assert!(stderr.contains(help), "{stderr}");
        assert!(!stderr.contains("rename it"), "{stderr}");
    }
}

#[test]
fn match_arm_diagnostic_workarounds_run() {
    let (out, ok) = compile_and_run(include_str!("../../example/match_arm_diagnostics.wi"));
    assert!(ok, "{out}");
    assert_eq!(out, "3\n7\n9\n");
}

#[test]
fn import_usage_generic_import_warnings_are_source_owned() {
    for (kind, declaration, call) in [
        (
            "function",
            "pub fn seven<T>(x: T) -> i64 { return other::seven(); }",
            "println(util::seven(0));",
        ),
        (
            "class",
            "pub class Box<T> { pub fn seven(self) -> i64 { return other::seven(); } }",
            "let b = new util::Box<i64>(); println(b.seven());",
        ),
        (
            "interface",
            "pub interface Seven<T> { fn seven(self) -> i64 { return other::seven(); } }",
            "let r = new Reader(); println(r.seven());",
        ),
    ] {
        for instantiated in [false, true] {
            let receiver = if kind == "interface" && instantiated {
                "class Reader implements util::Seven<i64> {}"
            } else {
                ""
            };
            let main = format!(
                "import util; {receiver} fn main() {{ {} }}",
                if instantiated { call } else { "" }
            );
            let util = format!("module util; import other; import other as unused; {declaration}");
            let project = TestProject::new(
                "generic_imports",
                &[
                    ("main.wi", &main),
                    ("util.wi", &util),
                    (
                        "other.wi",
                        "module other; pub fn seven() -> i64 { return 7; }",
                    ),
                ],
            );
            let output = project.compile("main.wi");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{kind}/{instantiated}: {stderr}");
            assert!(
                !stderr.contains("unused import `other`"),
                "{kind}/{instantiated}: {stderr}"
            );
            assert_eq!(
                stderr.matches("unused import `unused`").count(),
                1,
                "{kind}/{instantiated}: {stderr}"
            );
            if instantiated {
                let output = project.run();
                assert!(output.status.success());
                assert_eq!(String::from_utf8_lossy(&output.stdout), "7\n");
            }
        }
    }
}

#[test]
fn import_usage_generic_import_example_runs_without_warnings() {
    let project = TestProject::new(
        "generic_import_example",
        &[
            (
                "main.wi",
                include_str!("../../tests/regressions/generic_import_usage.wi"),
            ),
            (
                "generic_import_usage_support/util.wi",
                include_str!("../../tests/regressions/generic_import_usage_support/util.wi"),
            ),
            (
                "generic_import_usage_support/numbers.wi",
                include_str!("../../tests/regressions/generic_import_usage_support/numbers.wi"),
            ),
        ],
    );
    let compiled = project.compile("main.wi");
    let stderr = String::from_utf8_lossy(&compiled.stderr);
    assert!(compiled.status.success(), "{stderr}");
    assert!(!stderr.contains("W2003"), "{stderr}");
    let output = project.run();
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "7\n7\n7\n");
}

#[test]
fn import_usage_type_parameters_do_not_shadow_imported_values() {
    for (item, body) in [
        ("other::seven", "return T();"),
        ("other::generic", "return T<i64>();"),
        ("other::seven", "let f = T; return f();"),
        ("other", "return T::generic<i64>();"),
        ("other", "let T = 1; return T::generic<i64>();"),
    ] {
        for instantiated in [false, true] {
            let util = format!(
                "module util; import {item} as T; import other as unused; pub interface I<T> {{ fn f(self) -> i64 {{ {body} }} }}"
            );
            let main = if instantiated {
                "import util; class C implements util::I<i64> {} fn main() { let c = new C(); println(c.f()); }"
            } else {
                "import util; fn main() {}"
            };
            let project = TestProject::new(
                "generic_import_namespaces",
                &[
                    ("main.wi", main),
                    ("util.wi", &util),
                    (
                        "other.wi",
                        "module other; pub fn seven() -> i64 { return 7; } pub fn generic<U>() -> i64 { return 7; }",
                    ),
                ],
            );
            let compiled = project.compile("main.wi");
            let stderr = String::from_utf8_lossy(&compiled.stderr);
            assert!(compiled.status.success(), "{body}/{instantiated}: {stderr}");
            assert!(
                !stderr.contains("unused import `T`"),
                "{body}/{instantiated}: {stderr}"
            );
            assert_eq!(
                stderr.matches("unused import `unused`").count(),
                1,
                "{body}/{instantiated}: {stderr}"
            );
            if instantiated {
                let output = project.run();
                assert!(output.status.success());
                assert_eq!(String::from_utf8_lossy(&output.stdout), "7\n");
            }
        }
    }
}

// value tails, statement boundaries, and recovery.
#[test]
fn block_arm_control_value_tail_diagnostics() {
    for body in [
        "{ match false { _ => 1 } }",
        "{ let id = 1; match false { true => id, false => 2 } }",
        "{ match false { _ => if true { 1 } else { 2 } } }",
        "{ if true { 1 } else { 2 } }",
        "{ let r = 1; if r > 0 { r } else { 0 } }",
        "{ if true { if false { 1 } else { 2 } } else { 3 } }",
        "{ if true { 1 } else if false { 2 } else { 3 } }",
        "{ if true { match false { _ => 1 } } else { 2 } }",
        "{ (match false { _ => 1 }) }",
        "{ (if true { 1 } else { 2 }) }",
        "{ match false { _ => { match true { _ => 1 } } } }",
        "{ let (a, b) = (1, 2); match false { _ => a + b } }",
        "{ match false { _ => value() } }",
        "{ if let Some(n) = Option::Some(1) { n } else { 2 } }",
    ] {
        for arms in [
            format!("true => {body}, false => 0"),
            format!("false => 0, true => {body}"),
        ] {
            let source = format!(
                "fn value() -> i64 {{ return 1; }} fn main() {{ let x = match true {{ {arms} }}; }}"
            );
            let stderr = compile_error_stderr(&source);
            assert!(stderr.contains("error[E0102]"), "{body}: {stderr}");
            assert!(
                stderr.contains("block arms cannot yield a value"),
                "{body}: {stderr}"
            );
            assert!(
                stderr.contains("move the block arm logic into a helper function and call it as an expression arm"),
                "{stderr}"
            );
            assert!(!stderr.contains("error[E0201]"), "{body}: {stderr}");
        }
    }
}

#[test]
fn block_arm_control_statement_workarounds_run() {
    let (out, ok) = compile_and_run(include_str!("../../example/block_arm_control_tails.wi"));
    assert!(ok, "{out}");
    assert_eq!(out, "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n");
}

#[test]
fn block_arm_control_explicit_discard_keeps_type_mismatch() {
    for body in [
        "{ match true { _ => 1 }; }",
        "{}",
        "{ if true { println(1); } }",
    ] {
        let stderr = compile_error_stderr(&format!(
            "fn main() {{ let x = match true {{ true => {body}, false => 0 }}; }}"
        ));
        assert!(stderr.contains("error[E0201]"), "{stderr}");
        assert!(
            !stderr.contains("block arms cannot yield a value"),
            "{stderr}"
        );
    }
}

#[test]
fn block_arm_control_enum_payload_repro() {
    let stderr = compile_error_stderr(
        "enum Outcome { Valid(i64), Invalid(i64, i64), Malformed(i64) }
         fn main() {
             let result: Result<i64, i64> = Result::Ok(1);
             let out = match result {
                 Ok(v) => {
                     let id = v;
                     let checked: Result<i64, i64> = Result::Ok(v);
                     match checked {
                         Ok(_) => Outcome::Valid(id),
                         Err(e) => Outcome::Invalid(id, e),
                     }
                 },
                 Err(e) => Outcome::Malformed(e),
             };
         }",
    );
    assert!(stderr.contains("error[E0102]"), "{stderr}");
    assert!(
        stderr.contains("block arms cannot yield a value"),
        "{stderr}"
    );
    assert!(!stderr.contains("error[E0201]"), "{stderr}");
}

#[test]
fn source_diagnostics_missing_constructor_check_has_one_help_and_no_arity_cascade() {
    for imported in [false, true] {
        let base = "open class Base { pub x: i64; pub init(self) { self.x = 42; } }";
        let main = format!(
            "{} open class Missing extends {}Base {{}}
             class Leaf extends Missing {{ pub init(self) {{ super.init(); }} }}
             fn main() {{ let x = new Missing(); }}",
            if imported { "import base;" } else { base },
            if imported { "base::" } else { "" },
        );
        let base_module = format!("module base; pub {base}");
        let project = TestProject::new(
            "missing_constructor_diagnostic",
            &[("main.wi", &main), ("base.wi", &base_module)],
        );
        let output = project.check("main.wi");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert_eq!(stderr.matches("error[E0848]").count(), 1, "{stderr}");
        assert_eq!(
            stderr.matches("help: declare `init(self, ...)`").count(),
            1,
            "{stderr}"
        );
        assert!(!stderr.contains("argument(s)"), "{stderr}");
        assert_eq!(stderr.matches("error[").count(), 1, "{stderr}");
    }
}

#[test]
fn source_diagnostics_misplaced_import_check_has_actionable_help() {
    let project = TestProject::new(
        "misplaced_import_diagnostic",
        &[(
            "main.wi",
            "class C {} import std::io::println; fn main() {}",
        )],
    );
    let output = project.check("main.wi");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("imports must appear before"), "{stderr}");
    assert_eq!(
        stderr.matches("help: move this import").count(),
        1,
        "{stderr}"
    );
    assert_eq!(stderr.matches("error[").count(), 1, "{stderr}");
}

#[test]
fn diagnostic_recovery_end_to_end() {
    for (source, expected, count) in [
        (
            "fn main() { loop { break; } }",
            "use `while true { ... }`",
            1,
        ),
        (
            "fn main() { match f64::parse(\"1\") { Option::Some(x) => println(x), Option::None => println(0) } }",
            "error[E0201]",
            2,
        ),
        (
            "import std::collections::Missing; fn main() {}",
            "error[E0350]",
            1,
        ),
    ] {
        let errors = compile_error_stderr(source);
        assert!(errors.contains(expected), "{errors}");
        assert_eq!(errors.matches("error[").count(), count, "{errors}");
        for cascade in ["error[E1202]", "warning[W2003]"] {
            assert!(!errors.contains(cascade), "{errors}");
        }
    }
}

#[test]
fn supported_example_runs() {
    let (output, success) = compile_and_run(include_str!(
        "../../tests/regressions/match_import_diagnostics.wi"
    ));
    assert!(success, "{output}");
    assert_eq!(output, "7\n42\n2.5\n");
}

#[test]
fn match_arm_multiple_errors_in_one_check() {
    let source = r#"fn main() {
        let xs: Array<Result<i64, String>> = [Ok(1), Err("x")];
        let mut n = 0;
        for r in xs {
            match r { Ok(v) => n = n + v, Err(_) => break, }
        }
        println(n);
    }"#;
    let path = temp_path(format!("match_arm_recovery_{}.wi", unique_test_id()));
    fs::write(&path, source).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_willow"))
        .arg("check")
        .arg(&path)
        .test_output()
        .unwrap();
    fs::remove_file(&path).unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stderr.matches("error[E0102]").count(), 2, "{stderr}");
    assert!(
        stderr.contains("assignment in a match arm requires a block"),
        "{stderr}"
    );
    assert!(
        stderr.contains("`break` in a match arm requires a block"),
        "{stderr}"
    );
    assert!(stderr.contains("{ break; }"), "{stderr}");
}

#[test]
fn primitive_type_names_cli_diagnostic_explains_reservation() {
    for name in [
        "i8", "i16", "i32", "i64", "u8", "u16", "u32", "u64", "f64", "bool", "char",
    ] {
        let stderr = compile_error_stderr(&format!("fn {name}() {{}} fn main() {{}}"));
        for expected in [
            "error[E0102]".to_string(),
            format!("'{name}' is a reserved keyword"),
            format!("'{name}' is a type name"),
            "rename it to a non-keyword identifier".to_string(),
        ] {
            assert!(stderr.contains(&expected), "{name}: {stderr}");
        }
    }
}

#[test]
fn consolidated_diagnostic_rules_example_runs() {
    let (output, success) = compile_and_run(include_str!("../../example/diagnostic_rules.wi"));
    assert!(success, "{output}");
    assert_eq!(output, "42\n");
}
