//! Regression perspectives for loan reason merging and causal recovery.
use crate::diagnostics::{Diagnostic, ErrorCode, Severity};

fn errors(source: &str) -> Vec<Diagnostic> {
    let tokens = crate::lexer::Lexer::new(source).tokenize().expect("lex");
    let (program, parse_errors) = crate::parser::Parser::new(tokens).parse();
    assert!(parse_errors.is_empty(), "{source}: {parse_errors:?}");
    let mut checker = crate::semantic::TypeChecker::new();
    checker.set_enforce_send_sync(true);
    crate::register_prelude(&mut checker).expect("prelude");
    checker.check_program(&program);
    checker
        .errors
        .into_iter()
        .filter(|d| d.severity == Severity::Error)
        .collect()
}

fn loans(found: &[Diagnostic]) -> Vec<&Diagnostic> {
    found
        .iter()
        .filter(|d| d.task_loan_origin.is_some())
        .collect()
}

fn reason(d: &Diagnostic, text: &str) -> bool {
    d.message.contains(text) || d.notes.iter().any(|note| note.contains(text))
}

#[test]
fn task_loan_diagnostics_borrowed_sources_payloads_loops_and_joins() {
    for (ty, fresh) in [
        ("Array<i64>", "[1]"),
        ("Map<i64, i64>", "Map::new()"),
        ("Payload", "new Payload([1])"),
    ] {
        for source in ["input", "holder.value", "Global::VALUE", "plain()"] {
            for in_loop in [false, true] {
                for join in [false, true] {
                    let spawn = format!(
                        "let task = spawn retain(value, out); {}",
                        if join { "task.join();" } else { "" }
                    );
                    let spawn = if in_loop {
                        format!("for i in 0..2 {{ {spawn} }}")
                    } else {
                        spawn
                    };
                    let readonly_parameter = source == "input";
                    let readonly_transfers =
                        1 + usize::from(matches!(source, "input" | "holder.value"));
                    let source = format!(
                        r#"
import std::collections::{{Array, Map}};
class Payload {{ pub items: Array<i64>; }}
class Holder {{ pub value: {ty}; }}
class Global {{ pub static mut VALUE: {ty} = {fresh}; }}
fn plain() -> {ty} {{ return {fresh}; }}
fn retain(value: {ty}, out: Channel<{ty}>) {{ out.send(value); }}
fn observe(value: {ty}) {{}}
fn scenario(input: {ty}, holder: Holder) {{
    let out: Channel<{ty}> = Channel::new();
    let value = {source};
    let alias = value;
    {spawn}
    observe(alias);
}}
fn main() {{}}
"#
                    );
                    let found = errors(&source);
                    let lent = loans(&found);
                    assert_eq!(lent.len(), 1, "{source}: {found:?}");
                    assert!(reason(lent[0], "may keep this value"), "{found:?}");
                    assert_eq!(
                        reason(lent[0], "cannot lend a borrowed"),
                        !readonly_parameter,
                        "{source}: {found:?}"
                    );
                    assert_eq!(
                        found
                            .iter()
                            .filter(|d| d.code == ErrorCode::E2408
                                && d.task_loan_origin.is_none()
                                && !d.message.contains("read-only"))
                            .count(),
                        1,
                        "{found:?}"
                    );
                    // Read-only parameter capabilities also reject the transfer
                    // inside retain; that independent error must survive.
                    let readonly = found
                        .iter()
                        .filter(|d| d.message.contains("read-only"))
                        .count();
                    assert_eq!(readonly, readonly_transfers, "{source}: {found:?}");
                    assert_eq!(found.len(), 2 + readonly, "{found:?}");
                    assert_eq!(
                        lent[0]
                            .notes
                            .iter()
                            .collect::<std::collections::HashSet<_>>()
                            .len(),
                        lent[0].notes.len()
                    );
                    assert_eq!(
                        lent[0]
                            .helps
                            .iter()
                            .collect::<std::collections::HashSet<_>>()
                            .len(),
                        lent[0].helps.len()
                    );
                }
            }
        }
    }
}

const PRELUDE: &str = "import std::collections::Array;
fn take(a: Array<i64>) {}
fn two(a: Array<i64>, b: Array<i64>) {}
fn retain(a: Array<i64>) { let saved = || a[0]; }
fn plain() -> Array<i64> { return [1]; }
@sending fn fresh() -> Array<i64> { return [1]; }
";

#[test]
fn task_loan_diagnostics_preserve_independent_errors() {
    // Literal true without an else is a straight-line scope. Only a
    // conditional join leaves a second loan outstanding.
    for (body, count) in [
        (
            "let a = [1]; let t = spawn take(a); if true { t.join(); } println(a[0]);",
            0,
        ),
        (
            "let a = plain(); let b = [1]; spawn take(a); let t = spawn take(b); if true { t.join(); } println(b[0]);",
            1,
        ),
        (
            "let a = plain(); let b = plain(); spawn take(a); spawn take(b);",
            2,
        ),
        ("let a = plain(); let b = plain(); spawn two(a, b);", 2),
        ("let a = plain(); let b = a; spawn two(a, b);", 2),
        ("let a = plain(); spawn take(a); spawn take(a);", 2),
        (
            "let a = plain(); for i in 0..2 { spawn take(a); for j in 0..2 { spawn take(a); } }",
            2,
        ),
        (
            "let a = plain(); let b = [1]; spawn take(a); let t = spawn take(b); let flag = true; if flag { t.join(); } println(b[0]);",
            2,
        ),
        (
            "let a = [1]; let t = spawn take(a); let flag = true; if flag { t.join(); } println(a[0]);",
            1,
        ),
        (
            "let a = [1]; let t = spawn take(a); println(a[0]); t.join();",
            1,
        ),
        (
            "let a = [1]; let t = spawn take(true ? a : a); let u = spawn take(a); t.join(); u.join();",
            1,
        ),
        ("let a = [1]; spawn retain(a); let b = a; println(b[0]);", 1),
        (
            "let mut a = plain(); spawn take(a); a = [1]; let t = spawn take(a); let flag = true; if flag { t.join(); } println(a[0]);",
            2,
        ),
        (
            "let a = [1]; spawn retain(a); let b = [2]; spawn take(b); println(b[0]);",
            2,
        ),
    ] {
        let source = format!("{PRELUDE} fn main() {{ {body} }}");
        let found = errors(&source);
        assert_eq!(loans(&found).len(), count, "{source}: {found:?}");
        assert_eq!(found.len(), count, "{source}: {found:?}");
    }
}

#[test]
fn task_loan_diagnostics_sending_fix_restores_valid_loans() {
    for body in [
        "let a = fresh(); let t = spawn take(a); t.join(); println(a[0]);",
        "for i in 0..2 { let a = fresh(); let t = spawn take(a); t.join(); println(a[0]); }",
        "for i in 0..2 { for j in 0..2 { let a = fresh(); (spawn take(a)).join(); } }",
        "(spawn take(fresh())).join();",
    ] {
        let found = errors(&format!("{PRELUDE} fn main() {{ {body} }}"));
        assert!(found.is_empty(), "{body}: {found:?}");
    }
}

#[test]
fn task_loan_diagnostics_call_result_points_to_transfer_site() {
    for sending in ["", "@sending"] {
        let source = format!(
            r#"
import std::collections::Array;
class Song {{ pub notes: Array<i64>; }}
class Out {{ pub data: Array<i64>; }}
{sending} fn render(s: Song) -> Array<i64> {{ let out = [1]; return out; }}
fn play(s: Song, ch: Channel<Out>) {{ ch.send(new Out(render(s))); }}
fn main() {{
    let song = new Song([1]);
    let ch: Channel<Out> = Channel::new();
    let task = spawn play(song, ch);
    task.join();
}}
"#
        );
        let found = errors(&source);
        if !sending.is_empty() {
            assert!(found.is_empty(), "{found:?}");
            continue;
        }
        assert_eq!(found.len(), 2, "{found:?}");
        let transfer = found
            .iter()
            .find(|d| d.code == ErrorCode::E2408)
            .expect("transfer");
        let lent = loans(&found);
        assert_eq!(lent.len(), 1, "{found:?}");
        assert!(
            lent[0].labels.iter().any(|label| label.kind
                == crate::diagnostics::label::LabelKind::Secondary
                && Some(label.span) == transfer.primary_span()),
            "{found:?}"
        );
    }
}

#[test]
fn task_loan_diagnostics_merge_work_is_linear() {
    use crate::diagnostics::{Label, Span};
    for same_span in [false, true] {
        for size in [8, 32, 128] {
            let mut found = Vec::new();
            for i in 0..size {
                let span = Span::new(if same_span { 0 } else { i }, i + 1, 1, 1);
                let span = if same_span {
                    Span::new(0, 1, 1, 1)
                } else {
                    span
                };
                for reason in ["borrowed", "retaining"] {
                    let mut d = Diagnostic::new(Severity::Error, ErrorCode::E2408, "cannot lend")
                        .with_label(Label::primary(span, reason))
                        .with_label(Label::secondary(
                            Span::new(i + size, i + size + 1, 1, 1),
                            "cause",
                        ))
                        .with_note(format!("{reason} {i}"))
                        .with_help("repair");
                    d.task_loan_origin = Some(span);
                    found.push(d);
                }
            }
            super::task_loan_diagnostics::coalesce(&mut found);
            let work = super::task_loan_diagnostics::ITEMS.with(|n| n.get());
            assert_eq!(work, 12 * size);
            assert_eq!(found.len(), if same_span { 1 } else { size });
            if same_span {
                assert_eq!(found[0].notes.len(), 2 * size);
                assert_eq!(found[0].labels.len(), size + 1);
            }
            eprintln!(
                "loan merge same_span={same_span} n={size}: visited={work} emitted={}",
                found.len()
            );
        }
    }
}

#[test]
fn task_loan_diagnostics_unmarked_errors_and_other_files_are_independent() {
    use crate::diagnostics::{Label, Span};
    let span = Span::new(1, 2, 1, 2);
    let mut a = Diagnostic::new(Severity::Error, ErrorCode::E2408, "borrowed")
        .with_label(Label::primary(span, "borrowed"));
    a.task_loan_origin = Some(span);
    let unmarked = Diagnostic::new(Severity::Error, ErrorCode::E2408, "independent")
        .with_label(Label::primary(span, "independent"));
    let mut b = a.clone();
    b.labels[0].span.file_id.0 += 1;
    b.task_loan_origin = Some(b.labels[0].span);
    let mut found = vec![a, unmarked, b];
    super::task_loan_diagnostics::coalesce(&mut found);
    assert_eq!(found.len(), 3);
}

#[test]
fn task_loan_diagnostics_indirect_calls_recover_each_operand_and_alias() {
    for (body, count) in [
        ("let f = take; let a = [1]; spawn f(a); println(a[0]);", 1),
        (
            "let f = take; let a = [1]; let alias = a; spawn f(a); println(alias[0]);",
            1,
        ),
        (
            "let f = take; let a = [1]; spawn f(a); let alias = a; println(alias[0]);",
            1,
        ),
        (
            "let f = two; let a = [1]; let b = [2]; spawn f(a, b); println(a[0]); println(b[0]);",
            2,
        ),
        (
            "let f = two; let a = [1]; let b = a; spawn f(a, b); println(a[0]); println(b[0]);",
            2,
        ),
        (
            "let f = take; for i in 0..2 { let a = [i]; let alias = a; let t = spawn f(a); if true { t.join(); } println(alias[0]); }",
            1,
        ),
        (
            "let f = take; for i in 0..2 { let a = [i]; spawn f(a); for j in 0..2 { let b = [j]; spawn f(b); println(b[0]); } println(a[0]); }",
            2,
        ),
        (
            "let f = take; let a = plain(); spawn f(a); println(a[0]);",
            1,
        ),
    ] {
        let found = errors(&format!("{PRELUDE} fn main() {{ {body} }}"));
        assert_eq!(found.len(), count, "{body}: {found:?}");
        assert_eq!(loans(&found).len(), count, "{body}: {found:?}");
        for d in &found {
            assert!(reason(d, "statically known callee"), "{found:?}");
            assert!(
                !reason(d, "unavailable until") && !reason(d, "stays lent"),
                "{found:?}"
            );
        }
    }
    // Failure of one indirect loan must not hide a later misuse of a valid one.
    let found = errors(&format!(
        "{PRELUDE} fn main() {{ let f = take; let a = [1]; spawn f(a); let b = [2]; spawn take(b); println(b[0]); }}"
    ));
    assert_eq!(loans(&found).len(), 2, "{found:?}");
    assert!(
        found.iter().any(|d| reason(d, "unavailable until")),
        "{found:?}"
    );
}

#[test]
fn task_loan_diagnostics_transitive_transfer_witness() {
    for depth in [1, 2, 8] {
        for reverse in [false, true] {
            for recursive in [false, true] {
                for sending in ["", "@sending"] {
                    let mut helpers = Vec::new();
                    for i in 0..depth {
                        let next = if i + 1 == depth {
                            "helper".to_owned()
                        } else {
                            format!("relay{}", i + 1)
                        };
                        helpers.push(format!(
                            "fn relay{i}(s: Song, ch: Channel<Out>) {{ {next}(s, ch); }}"
                        ));
                    }
                    if reverse {
                        helpers.reverse();
                    }
                    let recurse = if recursive {
                        "if false { relay0(s, ch); }"
                    } else {
                        ""
                    };
                    let source = format!(
                        r#"
import std::collections::Array;
class Song {{ pub notes: Array<i64>; }}
class Out {{ pub data: Array<i64>; }}
{sending} fn render(s: Song) -> Array<i64> {{ return [1]; }}
fn helper(s: Song, ch: Channel<Out>) {{ {recurse} ch.send(new Out(render(s))); }}
{}
fn main() {{ let song = new Song([1]); let ch: Channel<Out> = Channel::new(); (spawn relay0(song, ch)).join(); }}
"#,
                        helpers.join("\n")
                    );
                    let found = errors(&source);
                    if !sending.is_empty() {
                        assert!(found.is_empty(), "{source}: {found:?}");
                        continue;
                    }
                    assert_eq!(found.len(), 2, "{source}: {found:?}");
                    let transfer = found
                        .iter()
                        .find(|d| d.code == ErrorCode::E2408)
                        .expect("transfer");
                    let lent = loans(&found);
                    assert_eq!(lent.len(), 1, "{found:?}");
                    assert!(
                        lent[0].labels.iter().any(|label| label.kind
                            == crate::diagnostics::label::LabelKind::Secondary
                            && Some(label.span) == transfer.primary_span()),
                        "{source}: {found:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn task_loan_diagnostics_same_origin_cascade() {
    for uses in [1, 3, 8, 32] {
        for alias in [false, true] {
            for method in [false, true] {
                let binding = if alias { "let alias = s;" } else { "" };
                let name = if alias { "alias" } else { "s" };
                let call = if method {
                    format!("{name}.record()")
                } else {
                    format!("worker({name})")
                };
                let source = format!(
                    "class Stats {{ pub count: i64; pub fn record(self) {{ self.count = self.count + 1; }} }}
                     fn worker(s: Stats) {{ s.record(); }}
                     fn main() {{ println(0); let s = new Stats(0); {binding}
                     let ws = [spawn {call}, spawn {call}]; for w in ws {{ w.join(); }}
                     {} println(1); }}",
                    format!("println({name}.count);").repeat(uses)
                );
                let found = errors(&source);
                assert!(
                    found
                        .iter()
                        .all(|d| matches!(d.code, ErrorCode::E2408 | ErrorCode::E0301)),
                    "{found:?}"
                );
                let lent = loans(&found);
                assert_eq!(lent.len(), 1, "{source}: {found:?}");
                let d = lent[0];
                assert!(d.helps[0].contains("Mutex<Stats>"), "{d:?}");
                assert!(
                    d.labels
                        .iter()
                        .filter(|l| l.kind == crate::diagnostics::label::LabelKind::Secondary)
                        .count()
                        >= uses,
                    "{d:?}"
                );
                assert_eq!(
                    d.notes
                        .iter()
                        .collect::<std::collections::HashSet<_>>()
                        .len(),
                    d.notes.len()
                );
                assert_eq!(
                    d.helps
                        .iter()
                        .collect::<std::collections::HashSet<_>>()
                        .len(),
                    d.helps.len()
                );
            }
        }
    }
}

#[test]
fn task_loan_diagnostics_distinct_origins_and_join_controls() {
    for (body, count) in [
        (
            "let a = new Stats(0); let b = new Stats(0); spawn worker(a); spawn worker(b); println(a.count, b.count); println(a.count, b.count);",
            2,
        ),
        (
            "let a = new Stats(0); let t = spawn worker(a); t.join(); println(a.count); let u = spawn worker(a); u.join(); println(a.count);",
            0,
        ),
        (
            "let a = Mutex::new(new Stats(0)); let t = spawn safe(a); let u = spawn safe(a); t.join(); u.join(); lock a as s { println(s.count); }",
            0,
        ),
        (
            "let a = new Stats(0); let t = spawn worker(a); println(a.count); t.join(); let u = spawn worker(a); println(a.count); u.join();",
            2,
        ),
    ] {
        let found = errors(&format!(
            "class Stats {{ pub count: i64; pub fn record(&mut self) {{ self.count = self.count + 1; }} }} fn worker(s: Stats) {{ let n = s.count; }} fn safe(m: Mutex<Stats>) {{ lock m as s {{ worker(s); }} }} fn main() {{ {body} }}"
        ));
        assert_eq!(found.len(), count, "{body}: {found:?}");
    }
}

#[test]
fn task_loan_diagnostics_cascade_work_and_witnesses_scale_linearly() {
    use crate::diagnostics::{Label, Span};
    for origins in [1, 8, 32] {
        for uses in [1, 8, 32] {
            let mut found = Vec::new();
            for origin in 0..origins {
                for usage in 0..uses {
                    let span = Span::new(
                        1000 + origin * uses + usage,
                        2000 + origin * uses + usage,
                        1,
                        1,
                    );
                    let mut d = Diagnostic::new(Severity::Error, ErrorCode::E2408, "unavailable")
                        .with_label(Label::primary(span, "use"))
                        .with_note("one cause")
                        .with_help("Mutex");
                    d.task_loan_origin = Some(Span::new(origin, origin + 1, 1, 1));
                    found.push(d);
                }
            }
            super::task_loan_diagnostics::coalesce(&mut found);
            let work = super::task_loan_diagnostics::ITEMS.with(|n| n.get());
            assert_eq!(found.len(), origins);
            assert!(work <= 6 * origins * uses);
            for diagnostic in &found {
                assert_eq!(diagnostic.labels.len(), uses);
                assert_eq!(diagnostic.notes.len(), 1);
                assert_eq!(diagnostic.helps.len(), 1);
            }
            eprintln!(
                "cascade origins={origins} uses={uses} visited={work} retained_labels={}",
                origins * uses
            );
        }
    }
}

#[test]
fn task_loan_diagnostics_overlapping_spawn_chains_and_join_boundaries() {
    // A plain bound value argument permits shared readers. A conditional
    // operand exercises exclusive loans, as do receiver calls and array-held
    // spawns in the CLI regression, while retaining explicit join handles.
    for count in [2, 3, 8, 32] {
        for alias in [false, true] {
            for method in [false, true] {
                for groups in [1, 2] {
                    for values in [1, 2] {
                        let mut body = String::from("println(0);");
                        for value in 0..values {
                            body.push_str(&format!(
                                "let s{value} = new Stats(0); let alias{value} = s{value};"
                            ));
                        }
                        for group in 0..groups {
                            for value in 0..values {
                                for task in 0..count {
                                    let name = if alias && task % 2 != 0 {
                                        format!("alias{value}")
                                    } else {
                                        format!("s{value}")
                                    };
                                    let call = if method {
                                        format!("{name}.record()")
                                    } else {
                                        format!("worker(true ? {name} : {name})")
                                    };
                                    body.push_str(&format!(
                                        "let t{group}_{value}_{task} = spawn {call};"
                                    ));
                                }
                            }
                            for value in 0..values {
                                body.push_str(&format!("println(s{value}.count);"));
                                for task in 0..count {
                                    body.push_str(&format!("t{group}_{value}_{task}.join();"));
                                }
                            }
                            body.push_str("println(1);");
                        }
                        let source = format!(
                            "class Stats {{ pub count: i64; pub fn record(self) {{ self.count = self.count + 1; }} }} fn worker(s: Stats) {{ s.record(); }} fn main() {{ {body} }}"
                        );
                        let found = errors(&source);
                        let lent = loans(&found);
                        assert_eq!(
                            lent.len(),
                            groups * values,
                            "count={count} alias={alias} method={method} groups={groups} values={values}: {found:?}"
                        );
                        for diagnostic in lent {
                            assert!(diagnostic.helps[0].contains("Mutex<Stats>"));
                            assert!(diagnostic.labels.len() >= count, "{diagnostic:?}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn task_loan_diagnostics_canonical_origin_work_and_cycles() {
    use crate::diagnostics::Span;
    let span = |n| Span::new(n, n + 1, 1, n + 1);
    for count in [8, 32, 128, 1024] {
        for reverse in [false, true] {
            let mut edges: Vec<_> = (1..=count).map(|n| (span(n), span(n - 1))).collect();
            if reverse {
                edges.reverse();
            }
            super::task_loan_diagnostics::ITEMS.with(|n| n.set(0));
            let roots = super::task_loan_diagnostics::canonical_origins(&edges);
            let work = super::task_loan_diagnostics::ITEMS.with(|n| n.get());
            assert_eq!(roots.len(), count + 1);
            assert!(roots.values().all(|root| *root == span(0)));
            assert_eq!(work, count + 1);
            eprintln!(
                "origin chain count={count} reverse={reverse} visits={work} retained={}",
                roots.len()
            );
        }
    }
    let roots = super::task_loan_diagnostics::canonical_origins(&[
        (span(1), span(2)),
        (span(2), span(1)),
        (span(3), span(3)),
    ]);
    assert_eq!(roots[&span(1)], roots[&span(2)]);
    assert_eq!(roots[&span(3)], span(3));
}

#[test]
fn task_loan_unknown_reference_uses_share_only_the_live_boundary() {
    for uses in [1, 2, 8, 16, 32] {
        for first_joined in [false, true] {
            for second_joined in [false, true] {
                let first_join = if first_joined { "first.join();" } else { "" };
                let second_join = if second_joined { "second.join();" } else { "" };
                let reads = "println(a.value);".repeat(uses);
                let found = errors(&format!(
                    "class Cell{{pub value:i64;pub fn put(&mut self){{self.value=7;}}}}fn replace(x:&mut Cell,y:Cell){{x=y;}}fn main(){{let mut a=new Cell(1);let b=new Cell(2);let c=new Cell(3);replace(&mut a,b);let first=spawn c.put();let second=spawn b.put();{first_join}{second_join}{reads}}}"
                ));
                let count = usize::from(!first_joined || !second_joined);
                assert_eq!(
                    found.len(),
                    count,
                    "{uses} {first_joined} {second_joined}: {found:?}"
                );
                assert_eq!(loans(&found).len(), count);
                if let Some(diagnostic) = found.first() {
                    assert!(reason(diagnostic, "identity"));
                    assert!(diagnostic.labels.len() >= uses);
                }
            }
        }
    }
}
