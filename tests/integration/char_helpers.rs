use super::support::*;

#[test]
fn char_helpers_scalar_digit_offset_and_match_matrix() {
    // Each named perspective is checked in debug, release and GC-stress modes.
    let cases = [
        ("ascii code", "'a'.to_i64() == 97"),
        ("non-ascii code", "'λ'.to_u32() == 955"),
        (
            "supplementary roundtrip",
            "chars::from_scalar('🌲'.to_i64()).unwrap() == '🌲'",
        ),
        ("nul", "chars::from_scalar(0).unwrap() == '\\0'"),
        (
            "before surrogate",
            "chars::from_scalar(0xd7ff).unwrap() == '\u{d7ff}'",
        ),
        (
            "after surrogate",
            "chars::from_scalar(0xe000).unwrap() == '\u{e000}'",
        ),
        (
            "last scalar",
            "chars::from_scalar(0x10ffff).unwrap() == '\u{10ffff}'",
        ),
        ("first surrogate", "chars::from_scalar(0xd800).is_none()"),
        ("last surrogate", "chars::from_scalar(0xdfff).is_none()"),
        ("above unicode", "chars::from_scalar(0x110000).is_none()"),
        ("negative scalar", "chars::from_scalar(-1).is_none()"),
        (
            "max signed scalar",
            "chars::from_scalar(9223372036854775807).is_none()",
        ),
        (
            "min signed scalar",
            "chars::from_scalar(-9223372036854775808).is_none()",
        ),
        (
            "max unsigned scalar",
            "unsigned_max().checked_to_char().is_none()",
        ),
        ("decimal zero", "chars::to_digit('0', 10).unwrap() == 0"),
        ("binary one", "chars::is_digit('1', 2)"),
        ("binary rejected", "!chars::is_digit('2', 2)"),
        ("lower hex", "chars::to_digit('f', 16).unwrap() == 15"),
        ("upper hex", "chars::to_digit('F', 16).unwrap() == 15"),
        ("base36", "chars::to_digit('Z', 36).unwrap() == 35"),
        ("nonascii digit", "chars::to_digit('９', 10).is_none()"),
        ("arabic digit", "!chars::is_digit('٣', 10)"),
        (
            "punctuation",
            "chars::to_digit('/', 36).is_none() && chars::to_digit(':', 36).is_none()",
        ),
        (
            "letter gap",
            "chars::to_digit('@', 36).is_none() && chars::to_digit('[', 36).is_none() && chars::to_digit('`', 36).is_none()",
        ),
        (
            "radix low",
            "chars::to_digit('0', 1).is_none() && chars::from_digit(0, 1).is_none()",
        ),
        (
            "radix high",
            "chars::to_digit('z', 37).is_none() && chars::from_digit(35, 37).is_none()",
        ),
        (
            "radix extremes",
            "!chars::is_digit('0', -9223372036854775808) && !chars::is_digit('0', 9223372036854775807)",
        ),
        ("digit zero", "chars::from_digit(0, 2).unwrap() == '0'"),
        ("digit nine", "chars::from_digit(9, 10).unwrap() == '9'"),
        (
            "digit lower alpha",
            "chars::from_digit(10, 16).unwrap() == 'a' && chars::from_digit(35, 36).unwrap() == 'z'",
        ),
        ("digit negative", "chars::from_digit(-1, 10).is_none()"),
        ("digit at radix", "chars::from_digit(16, 16).is_none()"),
        (
            "digit overflow",
            "chars::from_digit(9223372036854775807, 36).is_none()",
        ),
        (
            "offset positive",
            "chars::checked_offset('a', 7).unwrap() == 'h'",
        ),
        (
            "offset negative",
            "chars::checked_offset('h', -7).unwrap() == 'a'",
        ),
        (
            "offset zero",
            "chars::checked_offset('🌲', 0).unwrap() == '🌲'",
        ),
        (
            "offset underflow",
            "chars::checked_offset('\\0', -1).is_none()",
        ),
        (
            "offset above max",
            "chars::checked_offset('\u{10ffff}', 1).is_none()",
        ),
        (
            "offset signed max",
            "chars::checked_offset('a', 9223372036854775807).is_none()",
        ),
        (
            "offset signed min",
            "chars::checked_offset('a', -9223372036854775808).is_none()",
        ),
        (
            "offset surrogate",
            "chars::checked_offset('\u{d7ff}', 1).is_none() && chars::checked_offset('\u{e000}', -1).is_none()",
        ),
        (
            "offset crosses gap",
            "chars::checked_offset('\u{d7ff}', 2049).unwrap() == '\u{e000}'",
        ),
        ("interval condition", "'d' >= 'a' && 'd' <= 'h'"),
        (
            "interval match",
            "match 'h' { c if c >= 'a' && c <= 'h' => true, _ => false }",
        ),
        ("unicode match", "match 'λ' { 'λ' => true, _ => false }"),
    ];
    let mut source = String::from(
        "import std::chars; fn unsigned_max() -> u64 { return 18446744073709551615; } fn main() {\n",
    );
    for (label, expression) in cases {
        source += &format!("if !({expression}) {{ panic(\"{label}\"); }}\n");
    }
    // Exhaust the small digit domain and both sides of each radix boundary.
    source += r#"
    for radix in 2..37 {
        for digit in 0..radix {
            let c = chars::from_digit(digit, radix).unwrap();
            if chars::to_digit(c, radix).unwrap() != digit { panic("digit roundtrip"); }
        }
        if chars::from_digit(radix, radix).is_some() { panic("radix boundary"); }
    }
    println("ok"); }
    "#;
    for run in [
        compile_and_run,
        compile_and_run_release,
        compile_and_run_gc_stress,
    ] {
        let (out, ok) = run(&source);
        assert!(ok, "{out}");
        assert_eq!(out, "ok\n");
    }
}

#[test]
fn char_helpers_board_example() {
    for run in [compile_and_run, compile_and_run_release] {
        let (out, ok) = run(include_str!("../../example/board_coordinates.wi"));
        assert!(ok, "{out}");
        assert_eq!(out, "a1\nh8\ntrue\ntrue\nfalse\nλ\n");
    }
}

#[test]
fn char_helpers_verified_summaries() {
    let source = r#"
import std::chars;
@pure @verified @effects(no_alloc, no_wait, no_panic)
fn scalar(c: char) -> char ensures result == c {
    return chars::from_scalar(c.to_i64()).unwrap();
}
@pure @verified @effects(no_alloc, no_wait, no_panic)
fn digit(c: char, radix: i64) -> bool
ensures result == (match chars::to_digit(c, radix) { Some(d) => true, None => false }) {
    return chars::is_digit(c, radix);
}
@pure @verified @effects(no_alloc, no_wait, no_panic)
fn make_digit(d: i64, radix: i64) -> Option<char> {
    return chars::from_digit(d, radix);
}
@pure @verified @effects(no_alloc, no_wait, no_panic)
fn offset(c: char, n: i64) -> Option<char> { return chars::checked_offset(c, n); }
@pure @verified fn boundary(n: i64) -> bool
ensures result == (n >= 0 && n <= 0x10ffff && (n < 0xd800 || n > 0xdfff)) {
    return n.checked_to_char().is_some();
}
@pure @verified fn narrowing(c: char) -> bool ensures result == (c <= '\u{ff}') {
    return c.checked_to_u8().is_some();
}
@pure @verified fn qualified(c: char) -> char ensures result == c {
    let a: Option<char> = Option::Some(c);
    let b: Option<char> = Option::None;
    return match a { Option::Some(v) if b.is_none() => v, _ => 'x' };
}
fn main() {
    println(qualified('λ'));
    println(scalar('🌲'));
    println(digit('F', 16));
    println(make_digit(35, 36).unwrap());
    println(offset('a', 7).unwrap());
    println(boundary(0xd800));
    println(narrowing('λ'));
}
"#;
    for run in [compile_and_run, compile_and_run_release] {
        let (out, ok) = run(source);
        assert!(ok, "{out}");
        assert_eq!(out, "λ\n🌲\ntrue\nz\nh\nfalse\nfalse\n");
    }
}

#[test]
fn char_helpers_invalid_operators_and_false_proofs() {
    for source in [
        "fn main() { println('a' + 1); }",
        "fn main() { println('a' - 1); }",
        "fn main() { println('a' < 97); }",
        "fn main() { println(55296.to_char()); }",
    ] {
        let (_, ok) = compile_and_run(source);
        assert!(!ok, "accepted {source}");
    }
    for source in [
        "@pure @verified fn f(c:char)->i64 ensures result==0 {return c.to_i64();} fn main() {}",
        "@pure @verified fn f(n:i64)->char {return n.checked_to_char().unwrap();} fn main() {}",
        "@pure @verified fn f()->bool ensures result {return 55296.checked_to_char().is_some();} fn main() {}",
    ] {
        assert_compile_error_contains(source, &["COUNTEREXAMPLE"]);
    }
}
