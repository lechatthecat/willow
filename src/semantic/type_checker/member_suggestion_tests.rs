use crate::diagnostics::{Diagnostic, Severity};

fn check(source: &str) -> Vec<Diagnostic> {
    let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
    let (mut program, errors) = crate::parser::Parser::new(tokens).parse();
    assert!(errors.is_empty(), "{source}: {errors:?}");
    crate::desugar::DesugarPass::run(&mut program, &mut []);
    let mut checker = super::TypeChecker::new();
    crate::register_prelude(&mut checker).unwrap();
    checker.check_program(&program);
    checker
        .errors
        .into_iter()
        .filter(|d| d.severity == Severity::Error)
        .collect()
}

#[test]
fn member_suggestion_receiver_matrix() {
    for (source, expected) in [
        ("fn f() { Channel<i64>::neww(); }", "new"),
        (
            "open class Base { pub fn greet(self) {} } class Child extends Base {} fn f(c: Child) { c.grett(); }",
            "greet",
        ),
        (
            "open class Base { pub value: i64; } class Child extends Base {} fn f(c: Child) { println(c.valu); }",
            "value",
        ),
        ("fn f(a: Array<Option<i64>>) { a.lenn(); }", "len"),
        ("fn f(a: Option<Array<i64>>) { a.is_som(); }", "is_some"),
        ("fn f(ch: Channel<i64>) { ch.recv_option(); }", "recv_opt"),
        ("fn f(ch: Channel<String>) { ch.recvo(); }", "recv"),
        ("fn f(s: String) { s.contain(\"x\"); }", "contains"),
        ("fn f(s: String) { s.substing(0, 1); }", "substring"),
        ("fn f(a: Array<i64>) { a.lenn(); }", "len"),
        ("fn f(a: Array<String>) { a.puh(\"x\"); }", "push"),
        (
            "fn f(m: Map<String, i64>) { m.contain(\"x\"); }",
            "contains",
        ),
        ("fn f(m: Map<i64, String>) { m.is_empt(); }", "is_empty"),
        ("fn f(a: FrozenArray<i64>) { a.lenn(); }", "len"),
        (
            "fn f(m: FrozenMap<i64, String>) { m.contain(1); }",
            "contains",
        ),
        ("fn f(x: Option<i64>) { x.is_som(); }", "is_some"),
        ("fn f(x: Result<i64, String>) { x.is_okk(); }", "is_ok"),
        (
            "class C { pub fn greet(self) {} } fn f(c: C) { c.grett(); }",
            "greet",
        ),
        (
            "class C { pub value: i64; } fn f(c: C) { println(c.valu); }",
            "value",
        ),
        (
            "class C { pub static fn build() {} } fn f() { C::buil(); }",
            "build",
        ),
        (
            "interface I { fn greet(self); } fn f(i: I) { i.grett(); }",
            "greet",
        ),
        (
            "interface I<T> { fn greet(self); } fn f(i: I<i64>) { i.grett(); }",
            "greet",
        ),
        (
            "interface I { fn greet(self); } fn f<T: I>(i: T) { i.grett(); }",
            "greet",
        ),
        ("enum E { Alpha, Beta } fn f() { E::Alph(); }", "Alpha"),
        (
            "enum E { Alpha, Beta } fn f() { let x = E::Alph; }",
            "Alpha",
        ),
        (
            "enum E { Alpha, Beta } fn f(e: E) -> i64 { return match e { E::Alph => 1, _ => 0 }; }",
            "Alpha",
        ),
        (
            "class C { pub static value: i64 = 1; } fn f() { println(C::valu); }",
            "value",
        ),
        (
            "enum E<T> { Alpha(T), Beta } fn f() { E<i64>::Alph(1); }",
            "Alpha",
        ),
        ("fn f() { let r = 0..2; println(r.star); }", "start"),
    ] {
        let errors = check(source);
        assert!(
            errors.iter().any(|d| d
                .helps
                .iter()
                .any(|h| h == &format!("did you mean `{expected}`?"))),
            "{source}: {errors:#?}"
        );
        let json = serde_json::to_value(&errors).unwrap();
        assert!(
            json.to_string()
                .contains(&format!("did you mean `{expected}`?"))
        );
        for fix in errors.iter().flat_map(|d| &d.fix_suggestions) {
            let replaced = &source[fix.span.start..fix.span.end];
            assert!(
                !replaced.is_empty() && replaced.chars().all(|c| c.is_alphanumeric() || c == '_'),
                "unsafe whole-expression fix: {errors:?}"
            );
            assert_eq!(fix.replacement, expected, "{source}: {errors:?}");
        }
    }
}

#[test]
fn member_suggestion_controls_and_bounds() {
    for source in [
        "fn f(s: String) { s.contains(\"x\"); }",
        "fn f(ch: Channel<i64>) { ch.recv_opt(); }",
        "class C { pub fn greet(self) {} } fn f(c: C) { c.greet(); }",
    ] {
        assert!(check(source).is_empty(), "{source}");
    }
    let errors = check("fn f(s: String) { println(1); s.zzzzzzzz(); println(2); }");
    assert_eq!(errors.len(), 1);
    assert!(
        errors[0]
            .helps
            .iter()
            .any(|h| h.starts_with("available members:"))
    );
    use super::diagnostics::{EDIT_CELLS, member_help};
    for count in [8, 64, 256, 1024] {
        let names: Vec<_> = (0..count).map(|i| format!("candidate{i}")).collect();
        EDIT_CELLS.set(0);
        let help = member_help("unrelated", names.iter().map(String::as_str));
        let cells = EDIT_CELLS.get();
        assert!(cells <= 256 * 128 * 128);
        assert!(help.len() < 1024);
        eprintln!("fanout={count} cells={cells} help_bytes={}", help.len());
    }
    EDIT_CELLS.set(0);
    member_help(&"x".repeat(10000), ["len"].into_iter());
    assert_eq!(EDIT_CELLS.get(), 0);
}

#[test]
fn member_suggestion_depth_and_unrelated_members() {
    for depth in [1, 8, 32, 64] {
        let mut source = String::from("open class Base { pub fn greet(self) {} }\n");
        let mut parent = "Base".to_string();
        for i in 0..depth {
            source.push_str(&format!("open class Child{i} extends {parent} {{}}\n"));
            parent = format!("Child{i}");
        }
        source.push_str(&format!(
            "fn f(c: {parent}) {{ println(1); c.grett(); println(2); }}"
        ));
        let errors = check(&source);
        assert_eq!(errors.len(), 1, "{errors:?}");
        let help = &errors[0].helps;
        if depth < 64 {
            assert!(help.iter().any(|h| h == "did you mean `greet`?"));
        } else {
            assert!(help.iter().any(|h| h.contains("documentation")));
        }
        eprintln!(
            "depth={depth} diagnostics={} help_bytes={}",
            errors.len(),
            help.iter().map(String::len).sum::<usize>()
        );
    }
    let errors = check(
        "class Other { pub fn zzzzzz(self) {} } class Empty {} fn f(x: Empty) { x.zzzzz(); }",
    );
    assert!(
        errors
            .iter()
            .all(|d| !d.helps.iter().any(|h| h.contains("did you mean")))
    );
}

#[test]
fn member_suggestion_init_is_only_excluded_for_constructors() {
    for source in [
        "class C { pub init: i64; } fn f(c: C) { println(c.ini); }",
        "class C { pub static init: i64 = 1; } fn f() { println(C::ini); }",
        "open class Base { pub init: i64; } class C extends Base {} fn f(c: C) { println(c.ini); }",
        "open class Base { pub static init: i64 = 1; } class C extends Base {} fn f() { println(C::ini); }",
        "class C<T> { pub init: T; } fn f(c: C<i64>) { println(c.ini); }",
    ] {
        let errors = check(source);
        assert_eq!(errors.len(), 1, "{source}: {errors:?}");
        assert!(
            errors[0].helps.iter().any(|h| h == "did you mean `init`?"),
            "{source}: {errors:?}"
        );
        assert!(
            serde_json::to_string(&errors)
                .unwrap()
                .contains("did you mean `init`?")
        );
        let corrected = source
            .replace(".ini)", ".init)")
            .replace("::ini)", "::init)");
        assert!(check(&corrected).is_empty(), "{corrected}");
    }
    for source in [
        "class C { pub init(self) {} } fn f(c: C) { c.ini(); }",
        "class C { pub init(self) {} } fn f() { C::ini(); }",
        "fn f(c: Array<i64>) { c.ini(); }",
    ] {
        let errors = check(source);
        assert!(!errors.is_empty(), "{source}");
        assert!(
            errors.iter().all(|d| d
                .helps
                .iter()
                .all(|h| !h.contains("`init`") && !h.contains("members: init"))),
            "{source}: {errors:?}"
        );
    }
    // The category-neutral formatter also retains the name in fallback lists.
    assert_eq!(
        super::diagnostics::member_help("zzzzzz", ["init"].into_iter()),
        "available members: init"
    );
}
