//! Explicit task start: `spawn f(args)` starts a task, `await f(args)` waits
//! for the call, and any other async call is E0814.

use super::{ErrorCode, check_source};
use crate::diagnostics::{Diagnostic, Severity};

const WORK: &str = "async fn work(n: i64) -> i64 { return n + 1; } \
    fn plain(n: i64) -> i64 { return n; } \
    class Svc { pub n: i64; pub init(self) { self.n = 1; } \
        pub async fn run(self) -> i64 { return self.n; } \
        pub static async fn make() -> i64 { return 2; } \
        pub static fn count() -> i64 { return 3; } \
        pub fn size(self) -> i64 { return self.n; } } \
    async fn pass<T>(value: T) -> T { return value; }";

fn diagnostics(body: &str) -> (String, Vec<Diagnostic>) {
    let source = format!("{WORK} async fn main() {{ {body} }}");
    let diagnostics = check_source(&source);
    (source, diagnostics)
}

fn codes(diagnostics: &[Diagnostic]) -> Vec<ErrorCode> {
    diagnostics.iter().map(|d| d.code).collect()
}

/// Parse only: `spawn` operand errors are reported by the parser.
fn parse_errors(source: &str) -> Vec<Diagnostic> {
    let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
    crate::parser::Parser::new(tokens).parse().1
}

/// Apply every fix of every diagnostic, back to front.
fn apply_fixes(source: &str, diagnostics: &[Diagnostic]) -> String {
    let mut fixes: Vec<_> = diagnostics
        .iter()
        .flat_map(|d| &d.fix_suggestions)
        .collect();
    fixes.sort_by_key(|fix| std::cmp::Reverse(fix.span.start));
    let mut out = source.to_owned();
    for fix in fixes {
        out.replace_range(fix.span.start..fix.span.end, &fix.replacement);
    }
    out
}

fn assert_one_bare_call(body: &str, callee: &str, fixed: &str) {
    let (source, diagnostics) = diagnostics(body);
    assert_eq!(
        codes(&diagnostics),
        [ErrorCode::E0814],
        "{body}: {diagnostics:?}"
    );
    let d = &diagnostics[0];
    assert_eq!(d.severity, Severity::Error);
    assert!(d.message.contains(&format!("`{callee}`")), "{}", d.message);
    let span = d.primary_span().unwrap();
    assert!(
        source[span.start..span.end].contains(callee),
        "{body}: {:?}",
        &source[span.start..span.end]
    );
    assert_eq!(
        d.helps,
        ["write `spawn f(args)` to start a task, or `await f(args)` to wait for it"]
    );
    assert_eq!(d.fix_suggestions.len(), 1, "{d:?}");
    assert_eq!(d.fix_suggestions[0].replacement, "spawn ");
    let repaired = apply_fixes(&source, &diagnostics);
    assert!(repaired.contains(fixed), "{repaired}");
    assert!(check_source(&repaired).is_empty(), "{repaired}");
}

// 1-6. Every call form: free, method, static, generic, generic with explicit
// type arguments, and a call on a parenthesized receiver.
#[test]
fn task_start_bare_call_forms_report_with_spawn_fix() {
    assert_one_bare_call(
        "let t = work(1); await t;",
        "work",
        "let t = spawn work(1);",
    );
    assert_one_bare_call(
        "let s = new Svc(); let t = s.run(); await t;",
        "run",
        "let t = spawn s.run();",
    );
    assert_one_bare_call(
        "let t = Svc::make(); await t;",
        "make",
        "let t = spawn Svc::make();",
    );
    assert_one_bare_call(
        "let t = pass(3); await t;",
        "pass",
        "let t = spawn pass(3);",
    );
    assert_one_bare_call(
        "let t = pass<i64>(3); await t;",
        "pass",
        "let t = spawn pass<i64>(3);",
    );
    assert_one_bare_call(
        "let t = (new Svc()).run(); await t;",
        "run",
        "let t = spawn (new Svc()).run();",
    );
}

// 7-11. Every value position: argument, return, lambda body, match arm,
// array element.
#[test]
fn task_start_bare_call_positions_report() {
    assert_one_bare_call(
        "let ts = [work(1)]; await ts[0];",
        "work",
        "[spawn work(1)]",
    );
    assert_one_bare_call(
        "let f = || { return work(1); }; await f();",
        "work",
        "return spawn work(1);",
    );
    assert_one_bare_call(
        "let t = match true { true => work(1), false => spawn work(2) }; await t;",
        "work",
        "true => spawn work(1)",
    );
    let source = format!(
        "{WORK} fn keep(t: Task<i64>) {{}} fn start() -> Task<i64> {{ return work(1); }} \
         async fn main() {{ keep(work(2)); await start(); }}"
    );
    let found = check_source(&source);
    assert_eq!(codes(&found), [ErrorCode::E0814; 2], "{found:?}");
    let repaired = apply_fixes(&source, &found);
    assert!(repaired.contains("return spawn work(1);"), "{repaired}");
    assert!(repaired.contains("keep(spawn work(2));"), "{repaired}");
    assert!(check_source(&repaired).is_empty(), "{repaired}");
}

// 12. A bare call as a method receiver has no single-insertion fix; the note
// says how to parenthesize it.
#[test]
fn task_start_bare_receiver_explains_parentheses() {
    let (_, found) = diagnostics("let r = await work(1).result();");
    assert_eq!(codes(&found), [ErrorCode::E0814], "{found:?}");
    assert!(found[0].fix_suggestions.is_empty(), "{found:?}");
    assert!(
        found[0]
            .notes
            .iter()
            .any(|note| note.contains("(spawn f(args))")),
        "{found:?}"
    );
    let (_, found) = diagnostics("let r = await (spawn work(1)).result();");
    assert!(found.is_empty(), "{found:?}");
}

// 13-19. Accepted forms: spawned let, direct await, await of a spawned call,
// detach statement, spawn as argument/element, nested spawn, spawn in a loop,
// select join on a spawned call, and a sync function that spawns.
#[test]
fn task_start_accepted_forms_are_quiet() {
    for body in [
        "let t = spawn work(1); println(await t);",
        "println(await work(1));",
        "println(await spawn work(1));",
        "spawn work(1);",
        "let s = new Svc(); spawn s.run(); spawn Svc::make(); spawn pass(1);",
        "let ts = [spawn work(1), spawn work(2)]; await ts[0]; await ts[1];",
        "let t = spawn work(await work(1)); await t;",
        "for i in 0..3 { spawn work(i); }",
        "let mut total = 0; for i in 0..3 { total = total + await work(i); }",
        "select { let v = await spawn work(1) => { println(v); } }",
        "let _t = spawn work(1);",
        "let s = TaskScope::new(); s.add(spawn work(1)); await s.finish();",
        "let x = plain(1); println(x);",
        "defer spawn work(1);",
    ] {
        let (_, found) = diagnostics(body);
        assert!(
            found.iter().all(|d| d.code != ErrorCode::E0814
                && d.code != ErrorCode::E0815
                && d.code != ErrorCode::W0803
                && d.code != ErrorCode::W0802),
            "{body}: {found:?}"
        );
    }
    let sync = format!("{WORK} fn main() {{ spawn work(1); let t = spawn work(2); t.cancel(); }}");
    assert!(check_source(&sync).is_empty(), "{sync}");
}

// 20. Select cases race, so a task case needs a task: a direct call there is
// E0814 with a select-specific explanation and a `spawn` fix, for every
// callee form. The spawned form is accepted.
#[test]
fn task_start_select_join_needs_spawn() {
    for call in ["work(1)", "new Svc().run()", "Svc::make()"] {
        let (source, found) = diagnostics(&format!(
            "select {{ let v = await {call} => {{ println(v); }} sleep(1) => {{}} }}"
        ));
        assert_eq!(codes(&found), [ErrorCode::E0814], "{call}: {found:?}");
        let d = &found[0];
        assert!(
            d.message.contains("`select` case needs a task"),
            "{}",
            d.message
        );
        assert!(d.notes.iter().any(|n| n.contains("race")), "{d:?}");
        let fixed = apply_fixes(&source, &found);
        assert!(fixed.contains(&format!("await spawn {call}")), "{fixed}");
        assert!(check_source(&fixed).is_empty(), "{fixed}");
    }
    // Outside a select the same direct await stays the ordinary E0814-free form.
    let (_, found) = diagnostics("let v = await work(1); println(v);");
    assert!(found.is_empty(), "{found:?}");
}

// 21. `spawn` before a non-async call is E0815 with a removal fix.
#[test]
fn task_start_spawn_of_sync_call_is_rejected() {
    for (body, callee) in [
        ("let x = spawn plain(1);", "plain"),
        ("let x = spawn Svc::count();", "count"),
        ("let s = new Svc(); let x = spawn s.size();", "size"),
        (
            "let s = new Svc(); let x = spawn s.n.to_string();",
            "to_string",
        ),
    ] {
        let (source, found) = diagnostics(body);
        assert_eq!(codes(&found), [ErrorCode::E0815], "{body}: {found:?}");
        assert!(
            found[0].message.contains(&format!("`{callee}`")),
            "{found:?}"
        );
        let repaired = apply_fixes(&source, &found);
        assert!(!repaired.contains("spawn"), "{repaired}");
        assert!(check_source(&repaired).is_empty(), "{repaired}");
    }
}

// 22-23. `spawn` of a non-call and a repeated `spawn` are parse errors that
// still let the rest of the program check.
#[test]
fn task_start_spawn_operand_errors_are_parse_errors() {
    let source = "async fn work() -> i64 { return 1; } async fn main() { let t = spawn work(); let u = spawn t; await t; }";
    let errors = parse_errors(source);
    assert_eq!(codes(&errors), [ErrorCode::E0815], "{errors:?}");
    assert!(errors[0].helps[0].contains("spawn f(args)"));

    let source = "async fn work() -> i64 { return 1; } async fn main() { let t = spawn spawn work(); await t; }";
    let errors = parse_errors(source);
    assert_eq!(codes(&errors), [ErrorCode::E0815], "{errors:?}");
    let repaired = apply_fixes(source, &errors);
    assert!(repaired.contains("let t = spawn work();"), "{repaired}");
    assert!(parse_errors(&repaired).is_empty(), "{repaired}");
    assert!(check_source(&repaired).is_empty(), "{repaired}");

    let errors = parse_errors("fn main() { let spawn = 1; }");
    assert!(!errors.is_empty(), "`spawn` is a keyword");
}

// 24. No cascades: an unknown callee, a wrong argument and a nested bare call
// each keep exactly their own error.
#[test]
fn task_start_errors_do_not_cascade() {
    let (_, found) = diagnostics("let t = spawn missing(1); await t;");
    assert!(
        !found
            .iter()
            .any(|d| d.code == ErrorCode::E0814 || d.code == ErrorCode::E0815),
        "{found:?}"
    );
    let (_, found) = diagnostics("let t = spawn work(true); await t;");
    assert!(
        !found
            .iter()
            .any(|d| d.code == ErrorCode::E0814 || d.code == ErrorCode::E0815),
        "{found:?}"
    );
    let (_, found) = diagnostics("let t = spawn work(1); let u = work(2); await t; await u;");
    assert_eq!(codes(&found), [ErrorCode::E0814], "{found:?}");
}

// 25. A generic body reports a bare call once, however many instantiations.
#[test]
fn task_start_generic_body_reports_once() {
    let source = "async fn inner<T>(value: T) -> T { return value; } \
        async fn outer<T>(value: T) -> T { let t = inner(value); return await t; } \
        async fn main() { await outer(1); await outer(\"a\"); await outer(true); }";
    let found = check_source(source);
    assert_eq!(codes(&found), [ErrorCode::E0814], "{found:?}");
    let source = "async fn work(n: i64) -> i64 { return n; } \
        async fn hold<T>(value: T) -> T { let t = spawn work(1); return value; } \
        async fn main() { await hold(1); await hold(\"a\"); await hold(true); }";
    let found = check_source(source);
    assert_eq!(codes(&found), [ErrorCode::W0803], "{found:?}");
}

// 26-28. W0803: an unused spawned local warns once at its binding; reading
// it, a `_` name, or the detach statement stays quiet; shadowing is per name.
#[test]
fn task_start_unused_spawned_local_warns() {
    let (source, found) = diagnostics("let t = spawn work(1);");
    assert_eq!(codes(&found), [ErrorCode::W0803], "{found:?}");
    assert_eq!(found[0].severity, Severity::Warning);
    let span = found[0].primary_span().unwrap();
    assert!(
        source[span.start..span.end].starts_with("let t"),
        "{found:?}"
    );
    assert!(found[0].helps[0].contains("await t"), "{found:?}");

    let (_, found) =
        diagnostics("let t = spawn work(1); if true { let t = spawn work(2); } await t;");
    assert_eq!(codes(&found), [ErrorCode::W0803], "{found:?}");

    let (_, found) = diagnostics("let f = || { let t = spawn work(1); return 1; }; f();");
    assert_eq!(codes(&found), [ErrorCode::W0803], "{found:?}");

    for body in [
        "let t = spawn work(1); let u = t;  await u;",
        "let t = spawn work(1); t.cancel();",
        "let t = spawn work(1); let f = || { return t; }; await f();",
        "let t = work; println(1);",
    ] {
        let (_, found) = diagnostics(body);
        assert!(
            !found.iter().any(|d| d.code == ErrorCode::W0803),
            "{body}: {found:?}"
        );
    }
}

// 29. Many bare calls and many unused locals: one diagnostic each, in source
// order, so the passes stay linear in the number of call sites.
#[test]
fn task_start_diagnostics_scale_with_call_sites() {
    for count in [1, 16, 128, 512] {
        let bare = "if true { let t = work(1); await t; }".repeat(count);
        let (_, found) = diagnostics(&bare);
        assert_eq!(found.len(), count, "{found:?}");
        assert!(found.iter().all(|d| d.code == ErrorCode::E0814));
        assert!(
            found
                .windows(2)
                .all(|w| w[0].primary_span().unwrap().start < w[1].primary_span().unwrap().start)
        );
        let unused = "if true { let t = spawn work(1); }".repeat(count);
        let (_, found) = diagnostics(&unused);
        assert_eq!(found.len(), count);
        assert!(found.iter().all(|d| d.code == ErrorCode::W0803));
    }
}

// 30. A deferred await keeps its own E0905 error and is not also a bare call.
#[test]
fn task_start_deferred_await_is_not_a_bare_call() {
    let (_, found) = diagnostics("defer await work(1);");
    assert_eq!(codes(&found), [ErrorCode::E0905], "{found:?}");
}
