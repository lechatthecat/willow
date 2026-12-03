use super::support::*;

#[test]
fn lexer_diag_unicode_characters_e0050() {
    let stderr = compile_error_stderr("fn main() {\n    let 変数 = 1; 😀e\u{301}$\n}\n");
    assert_eq!(stderr.matches("error[E0050]").count(), 5, "{stderr}");
    assert_eq!(stderr.matches("error[").count(), 5, "{stderr}");
    for (glyph, col) in [
        ('変', 9),
        ('数', 10),
        ('😀', 17),
        ('\u{301}', 19),
        ('$', 20),
    ] {
        assert!(
            stderr.contains(&format!("invalid character `{glyph}`")),
            "{stderr}"
        );
        assert!(stderr.contains(&format!(":2:{col}\n")), "{stderr}");
        assert!(
            stderr.contains(&format!(" | {}^ invalid character\n", " ".repeat(col - 1))),
            "{stderr}"
        );
    }
}

#[test]
fn lexer_unicode_literals_example_compiles_and_runs() {
    let (output, ok) = compile_and_run(include_str!("../../example/unicode_literals.wi"));
    assert!(ok, "Unicode literals should compile: {output}");
    assert_eq!(output, "変数 😀 e\u{301}\n😀\n42\n");
}

#[test]
fn lexer_diag_integer_overflow_e0052() {
    assert_compile_error_contains(
        r#"
fn main() {
    let x = 99999999999999999999;
    println(x);
}
"#,
        &["error[E0052]", "out of range for `u64`"],
    );
}

// End-to-end: an unterminated block comment surfaces as E0053.
#[test]
fn lexer_diag_unterminated_block_comment_e0053() {
    assert_compile_error_contains(
        r#"
fn main() {
    /* this comment never closes
    println(1);
}
"#,
        &["error[E0053]", "unterminated block comment"],
    );
}

// End-to-end: a valid (nested) block comment compiles and runs.
#[test]
fn lexer_diag_block_comment_compiles_and_runs() {
    let (out, ok) = compile_and_run(
        r#"
/* header /* nested */ comment */
fn main() {
    let a = 10; /* inline */ let b = 20;
    println(a + b);
}
"#,
    );
    assert!(ok, "block comments should compile");
    assert_eq!(out, "30\n");
}

// ── Radix prefixes and digit separators ────────────────────

// End-to-end: prefixed and separated literals reach every literal position —
// expressions, `const` initializers, (negated) match patterns, compound
// assignment and call arguments — with their decimal values.
#[test]
fn lexer_radix_literals_compile_and_run() {
    let (out, ok) = compile_and_run(
        r#"
const MASK: i64 = 0xFF_00;
const BIG: i64 = 1_000_000;

fn classify(x: i64) -> String {
    return match x {
        0x10 => "sixteen",
        -0b1 => "minus one",
        0o777 => "five-eleven",
        _ => "other",
    };
}

fn main() {
    println(0xFF + 0o17 + 0b1010);
    println(0x1234 & MASK);
    println(BIG + 2_500);
    println(-0x7FFF_FFFF_FFFF_FFFF);
    println(0x7FFF_FFFF_FFFF_FFFF);
    println(classify(16));
    println(classify(-1));
    println(classify(511));
    println(classify(0b0));
    let mut flags = 0b0000;
    flags |= 0b0101;
    println(flags);
    println(1_000.25 + 0.5);
    println(!0x0 == -1);
}
"#,
    );
    assert!(ok, "radix literals should compile: {out}");
    assert_eq!(
        out,
        "280\n4608\n1002500\n-9223372036854775807\n9223372036854775807\n\
         sixteen\nminus one\nfive-eleven\nother\n5\n1000.75\ntrue\n"
    );
}

// End-to-end: an invalid digit surfaces as E0054 with the help line.
#[test]
fn lexer_diag_invalid_binary_digit_e0054() {
    assert_compile_error_contains(
        r#"
fn main() {
    println(0b1012);
}
"#,
        &[
            "error[E0054]",
            "invalid digit `2` in binary literal `0b1012`",
            "binary digits are `0` and `1`",
        ],
    );
}

// End-to-end: a misplaced separator surfaces as E0054.
#[test]
fn lexer_diag_misplaced_separator_e0054() {
    assert_compile_error_contains(
        "fn main() { println(1__000); }\n",
        &["error[E0054]", "misplaced `_` in numeric literal `1__000`"],
    );
}

// End-to-end: a hex literal with the sign bit set is an `i64` range error
// (E0201), not `-1`.
#[test]
fn lexer_diag_hex_sign_bit_is_i64_range_error() {
    assert_compile_error_contains(
        "fn main() { println(0xFFFF_FFFF_FFFF_FFFF); }\n",
        &[
            "error[E0201]",
            "integer literal `18446744073709551615` is outside -9223372036854775808..=9223372036854775807 for `i64`",
        ],
    );
}

// ── Float exponents ────────────────────────────────────────

// End-to-end: exponent literals reach `let`, `const`, call arguments and
// arithmetic, are `f64`, and equal the runtime `f64::parse` of their text.
#[test]
fn lexer_float_exponent_literals_compile_and_run() {
    let (out, ok) = compile_and_run(
        r#"
const EPS: f64 = 1.0e-3;

fn half(x: f64) -> f64 {
    return x / 2.0;
}

fn same(text: String, lit: f64) -> bool {
    return match f64::parse(text) {
        Ok(v) => v == lit,
        Err(_) => false,
    };
}

fn main() {
    let a = 1e3;
    let b: f64 = 2.5E-4;
    println(a);
    println(b * 1e4);
    println(half(1.0e-3) == 5e-4);
    println(EPS + 2.0e+0);
    println(1_000e-3);
    println(same("1.5e-3", 1.5e-3));
    println(same("5e-324", 5e-324));
    println(same("1.7976931348623157e308", 1.7976931348623157e308));
    println(1e3 - 1.0);
}
"#,
    );
    assert!(ok, "exponent literals should compile: {out}");
    assert_eq!(
        out,
        "1000.0\n2.5\ntrue\n2.001\n1.0\ntrue\ntrue\ntrue\n999.0\n"
    );
}

// End-to-end: a missing exponent is a dedicated E0054, not E0101.
#[test]
fn lexer_diag_float_missing_exponent_e0054() {
    assert_compile_error_contains(
        "fn main() { let a = 1e; println(a); }\n",
        &["error[E0054]", "float literal `1e` has no exponent digits"],
    );
}

// End-to-end: inside a call, `1.e3` is a dedicated E0054, not E0104.
#[test]
fn lexer_diag_float_missing_fraction_e0054() {
    assert_compile_error_contains(
        "fn f(x: f64) -> f64 { return x; }\nfn main() { println(f(1.e3)); }\n",
        &[
            "error[E0054]",
            "float literal `1.e3` has no digits after `.`",
            "write `1.0e3`",
        ],
    );
}

// End-to-end: a literal that rounds to infinity is E0055.
#[test]
fn lexer_diag_float_overflow_e0055() {
    assert_compile_error_contains(
        "fn main() { println(1e309); }\n",
        &[
            "error[E0055]",
            "float literal `1e309` out of range for `f64`",
        ],
    );
}
