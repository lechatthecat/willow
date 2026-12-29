//! Task loans inside blocks, branches and loops.
//!
//! These cases use `spawn`: a direct `f(x)` runs in the same task and
//! only borrows its arguments for the call instead of taking task loans.
//!
//! A loan ends at a join that runs unconditionally before the lending block
//! exits, including through a nested straight-line scope. Inside a loop only values created
//! in the current iteration can be lent.
use crate::diagnostics::{Diagnostic, ErrorCode, Severity};

const PRELUDE: &str = "import std::collections::Array;
class Box { pub n: i64; pub fn set(&mut self) { self.n = 2; } }
class SharedBoxes { pub static mut values: Array<Box> = []; }
@sending fn mk() -> Array<i64> { return [1, 2, 3]; }
fn plain() -> Array<i64> { return [1, 2, 3]; }
fn take(xs: Array<i64>) -> i64 { return xs.len(); }
fn boxed(b: Box) -> i64 { return b.n; }
";

fn errors(body: &str) -> Vec<Diagnostic> {
    let source = format!("{PRELUDE}\nfn main() {{ {body} }}");
    let tokens = crate::lexer::Lexer::new(&source).tokenize().expect("lex");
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

#[test]
fn task_loans_block_lambdas_audit_whole_body_once() {
    for body in [
        "let f = |c: Array<i64>| { let t = spawn take(c); t.join(); };",
        "let f = || { let c: Array<i64> = [1]; let t = spawn take(c); t.join(); println(c.len()); }; f();",
        "let f = || { let c: Array<i64> = [1]; if true { println(c.len()); } let t = spawn take(c); t.join(); }; f();",
        "let f = || { for i in 0..2 { let c: Array<i64> = [i]; let t = spawn take(c); t.join(); } }; f();",
    ] {
        assert!(errors(body).is_empty(), "{body}: {:?}", errors(body));
    }
    for body in [
        "let f = || { let c: Array<i64> = [1]; let t = spawn take(c); println(c.len()); t.join(); };",
        "let f = || { let c: Array<i64> = [1]; spawn take(c); println(c.len()); };",
        "let f = || { let c: Array<i64> = [1]; let t = spawn take(c); let flag = true; if flag { t.join(); } println(c.len()); };",
    ] {
        let diagnostics = errors(body);
        assert!(
            diagnostics.iter().any(|d| d.code == ErrorCode::E2408),
            "{body}: {diagnostics:?}"
        );
    }
}

#[test]
fn task_loans_follow_blocks_and_iterations() {
    for (name, body) in [
        (
            "iteration literal",
            "for i in 0..2 { let c: Array<i64> = [i]; println((spawn take(c)).join()); }",
        ),
        (
            "iteration task joined later",
            "for i in 0..2 { let c = [i]; let t = spawn take(c); println(i); println(t.join()); println(c[0]); }",
        ),
        (
            "while iteration",
            "let mut i = 0; while i < 2 { let c = [i]; (spawn take(c)).join(); c.push(1); i += 1; }",
        ),
        (
            "nested loop value",
            "for i in 0..2 { for j in 0..2 { let c = [i, j]; (spawn take(c)).join(); println(c[1]); } }",
        ),
        (
            "branch loan",
            "let a = [1]; if a.len() > 0 { (spawn take(a)).join(); } println(a[0]);",
        ),
        (
            "else branch loan",
            "let a = [1]; if a.len() > 5 { println(0); } else { let t = spawn take(a); t.join(); } println(a[0]);",
        ),
        (
            "match arm loan",
            "let a = [1]; match a.len() { 1 => { (spawn take(a)).join(); } _ => {} } println(a[0]);",
        ),
        (
            "detached iteration task",
            "let tasks: Array<Task<i64>> = []; for i in 0..3 { let c = [i]; tasks.push(spawn take(c)); } for t in tasks { println(t.join()); }",
        ),
        (
            "sending result",
            "let a = mk(); println((spawn take(a)).join()); println(a[0]);",
        ),
        ("sending argument", "println((spawn take(mk())).join());"),
        (
            "sending result per iteration",
            "for i in 0..2 { let a = mk(); (spawn take(a)).join(); a.push(i); }",
        ),
        (
            "continue before join",
            "for i in 0..3 { let c = [i]; let t = spawn take(c); if i == 1 { continue; } t.join(); println(c[0]); }",
        ),
        (
            "break after join",
            "for i in 0..3 { let c = [i]; (spawn take(c)).join(); if c[0] == 1 { break; } }",
        ),
        (
            "class per iteration",
            "for i in 0..2 { let b = new Box(i); println((spawn boxed(b)).join()); println(b.n); }",
        ),
        (
            "if-let branch value",
            "if let Option::Some(n) = Option::Some(1) { let a = [n]; let t = spawn take(a); t.join(); println(a[0]); }",
        ),
    ] {
        let found = errors(body);
        assert!(found.is_empty(), "{name}: {found:?}");
    }
}

#[test]
fn task_loans_reject_unsound_paths_with_a_specific_reason() {
    // A shared read-only loan may retain other local aliases. A writing
    // receiver below still requires exclusive ownership of its object.
    let shared = errors(
        "let a=[1];let h:Array<Array<i64>>=[];if a.len()>0{h.push(a);(spawn take(a)).join();}",
    );
    assert!(shared.is_empty(), "{shared:?}");
    for (name, body, message, help) in [
        (
            "outer value in loop",
            "let a = [1]; for i in 0..2 { (spawn take(a)).join(); }",
            "created outside this loop iteration",
            "inside the loop body",
        ),
        (
            "outer iteration value in inner loop",
            "for i in 0..2 { let c = [i]; for j in 0..2 { (spawn take(c)).join(); } }",
            "created outside this loop iteration",
            "inside the loop body",
        ),
        (
            "outer class value in loop",
            "let b = new Box(0); for i in 0..2 { println((spawn boxed(b)).join()); }",
            "created outside this loop iteration",
            "inside the loop body",
        ),
        (
            "iteration value joined with outer alias",
            "let mut o = [0]; for i in 0..2 { let c = [i]; o = c; (spawn take(c)).join(); }",
            "created outside this loop iteration",
            "inside the loop body",
        ),
        (
            "join only in nested branch",
            "for i in 0..2 { let c = [i]; let t = spawn take(c); if i > 0 { t.join(); } println(c[0]); }",
            "stays lent",
            "nested straight-line block",
        ),
        (
            "branch loan joined after branch",
            "let a = [1]; let mut t = spawn take([0]); if a.len() > 0 { t = spawn take(a); } t.join(); println(a[0]);",
            "stays lent",
            "nested straight-line block",
        ),
        (
            "lent task variable reassigned before join",
            "let a = [1]; let mut t = spawn take(a); t = spawn take([0]); t.join(); a.push(2);",
            "unavailable until its task has been joined",
            "join the task",
        ),
        (
            "recovery may skip nested join",
            "let a = [1]; let t = spawn take(a); { defer { let info = recover(); } panic(\"stop\"); t.join(); } println(a[0]);",
            "stays lent",
            "nested straight-line block",
        ),
        (
            "join in short-circuit operand",
            "let a = [1]; let t = spawn take(a); let ok = a.len() > 5 && (t.join()) > 0; println(a[0]);",
            "",
            "",
        ),
        (
            "use before join in iteration",
            "for i in 0..2 { let c = [i]; let t = spawn take(c); println(c[0]); t.join(); }",
            "unavailable until its task has been joined",
            "join the task",
        ),
        (
            "conflicting exclusive loan in iteration",
            "for i in 0..2 { let c = [i]; let t = spawn take(true ? c : c); let u = spawn take(true ? c : c); t.join(); u.join(); }",
            "outstanding task loan",
            "join the task",
        ),
        (
            "unannotated call result",
            "let d = plain(); println((spawn take(d)).join());",
            "cannot lend a borrowed non-Sync value",
            "`@sending`",
        ),
        (
            "unannotated argument",
            "println((spawn take(plain())).join());",
            "cannot lend a borrowed non-Sync value",
            "`@sending`",
        ),
        (
            "escaped alias in branch",
            "let a = new Box(1); if a.n > 0 { SharedBoxes::values.push(a); (spawn a.set()).join(); }",
            "cannot lend a borrowed non-Sync value",
            "`@sending`",
        ),
    ] {
        let found = errors(body);
        let hit = found.iter().find(|d| {
            matches!(d.code, ErrorCode::E2402 | ErrorCode::E2408)
                && (d.message.contains(message) || d.notes.iter().any(|n| n.contains(message)))
        });
        let Some(hit) = hit else {
            panic!("{name}: {found:?}");
        };
        let helps = hit.helps.join("\n");
        assert!(helps.contains(help), "{name}: {helps}");
        assert!(
            !helps.contains("use a fresh local Array/Map and join its task"),
            "{name}: help recommends the rejected shape: {helps}"
        );
    }
}

#[test]
fn task_loans_report_one_primary_error_per_value() {
    for body in [
        "let a = [1]; for i in 0..2 { (spawn take(a)).join(); }",
        "for i in 0..2 { let c = [i]; let t = spawn take(c); let u = spawn take(true ? c : c); t.join(); u.join(); }",
        "let d = plain(); for i in 0..2 { (spawn take(d)).join(); }",
    ] {
        let found = errors(body);
        let mut spans: Vec<_> = found
            .iter()
            .filter(|d| d.code == ErrorCode::E2408)
            .map(|d| d.labels[0].span)
            .collect();
        let total = spans.len();
        spans.sort_by_key(|s| (s.start, s.end));
        spans.dedup();
        assert!(total >= 1 && total == spans.len(), "{body}: {found:?}");
    }
}

#[test]
fn task_loan_flow_scales_linearly() {
    let mut per_size = Vec::new();
    for size in [8usize, 32, 128] {
        let mut body = String::new();
        // Many loops, each with a branch loan and an iteration loan, plus one
        // loop nest `size` deep.
        for i in 0..size {
            body.push_str(&format!(
                "for k{i} in 0..2 {{ let c{i} = [k{i}]; let t{i} = spawn take(c{i}); t{i}.join(); if c{i}[0] > 0 {{ (spawn take(c{i})).join(); }} }}"
            ));
        }
        for i in 0..size {
            body.push_str(&format!("for d{i} in 0..2 {{ "));
        }
        body.push_str("let deep = [1]; (spawn take(deep)).join();");
        for _ in 0..size {
            body.push('}');
        }
        super::transfer_ownership::TOTAL_COUNTS.with(|c| c.set((0, 0, 0)));
        let found = errors(&body);
        assert!(found.is_empty(), "{found:?}");
        let counts = super::transfer_ownership::TOTAL_COUNTS.with(|c| c.get());
        eprintln!(
            "loan flow n={size}: events={} nodes={} root_steps={}",
            counts.0, counts.1, counts.2
        );
        per_size.push((size, counts));
    }
    let (base, (t0, n0, r0)) = per_size[0];
    for (size, (ticks, nodes, roots)) in &per_size[1..] {
        let factor = size / base;
        assert!(
            *ticks <= factor * t0 && *nodes <= factor * n0 && *roots <= factor * r0.max(1),
            "superlinear growth: {per_size:?}"
        );
    }
}

#[test]
fn task_scope_join_discharges_only_completed_local_loans() {
    for body in [
        "let a=[1]; let s=TaskScope::new(); s.add(spawn take(a)); s.finish().join(); println(a[0]);",
        "let a=[1]; let s=TaskScope::new(); let task=s.add(spawn take(a)); task.join(); println(a[0]);",
        "let a=[1]; let s=TaskScope::new(); s.add(spawn take(a)); let finished=s.finish(); finished.join(); println(a[0]);",
        "let a=[1]; let s=TaskScope::new(); s.add(spawn take(a)); s.cancel(); s.finish().join(); println(a[0]);",
        "let a=[1]; let s=TaskScope::new(); s.add(spawn take(a)); println(s.is_cancelled()); s.finish().join(); println(a[0]);",
        "let s=TaskScope::new(); let m=Mutex::new(s); println(s.is_cancelled());",
        "let s=TaskScope::new(); let values=[s]; let m=Mutex::new(values); println(s.is_cancelled());",
        "let a=[1]; let s=TaskScope::new(); let child=s.child(); child.add(spawn take(a)); s.finish().join(); println(a[0]);",
        "let a=[1]; let s=TaskScope::new(); s.add(spawn take(a)); let first=s.finish(); s.finish().join(); println(a[0]);",
    ] {
        let found = errors(body);
        assert!(found.is_empty(), "{body}: {found:?}");
    }
    for body in [
        "let a=[1]; let s=TaskScope::new(); s.add(spawn take(a)); s.finish(); println(a[0]);",
        "let a=[1]; let s=TaskScope::new(); s.add(spawn take(a)); s.cancel(); println(a[0]);",
        "let a=[1]; let s=TaskScope::new(); s.add(spawn take(a)); let flag = true; if flag { s.finish().join(); } println(a[0]);",
        "let a=[1]; let s=TaskScope::new(); let child=s.child(); s.add(spawn take(a)); child.finish().join(); println(a[0]);",
        "let a=[1]; let s=TaskScope::new(); s.finish(); s.add(spawn take(a)); s.finish().join(); println(a[0]);",
        "let a=[1]; let mut s=TaskScope::new(); s.add(spawn take(a)); s=TaskScope::new(); s.finish().join(); println(a[0]);",
        "let a=[1]; let s=TaskScope::new(); s.add(spawn take(a)); let copy=[s]; s.finish().join(); println(a[0]);",
        "let a=[1]; let s=TaskScope::new(); let child=s.child(); child.add(spawn take(a)); let copy=[s]; child.finish().join(); println(a[0]);",
        "let a=[1]; let s=TaskScope::new(); s.add(spawn take(a)); let finished=spawn s.finish(); finished.join(); println(a[0]);",
    ] {
        let found = errors(body);
        assert!(
            found.iter().any(|error| error.code == ErrorCode::E2408),
            "{body}: {found:?}"
        );
    }
}

#[test]
fn scope_identity_tracking_does_not_make_its_container_shareable() {
    let found = errors(
        "let scope=TaskScope::new(); let values=[scope]; let owner=Mutex::new(values); println(values.len());",
    );
    assert!(
        found.iter().any(|error| error.code == ErrorCode::E2408),
        "{found:?}"
    );
}

#[test]
fn task_scope_loan_completion_scales_linearly() {
    for shape in ["independent", "children", "finishes"] {
        let mut counts = Vec::new();
        for size in [8, 32, 128] {
            let mut body = String::new();
            if shape == "independent" {
                for i in 0..size {
                    body.push_str(&format!(
                        "let a{i}=[{i}]; let s{i}=TaskScope::new(); s{i}.add(spawn take(a{i}));"
                    ));
                }
                for i in 0..size {
                    body.push_str(&format!("s{i}.finish().join(); println(a{i}[0]);"));
                }
            } else {
                body.push_str("let a=[1]; let s0=TaskScope::new();");
                if shape == "children" {
                    for i in 1..size {
                        body.push_str(&format!("let s{i}=s{}.child();", i - 1));
                    }
                    body.push_str(&format!(
                        "s{}.add(spawn take(a)); s0.finish().join();",
                        size - 1
                    ));
                } else {
                    body.push_str("s0.add(spawn take(a));");
                    for _ in 0..size {
                        body.push_str("s0.finish().join();");
                    }
                }
                body.push_str("println(a[0]);");
            }
            super::transfer_ownership::TOTAL_COUNTS.with(|value| value.set((0, 0, 0)));
            let found = errors(&body);
            assert!(found.is_empty(), "{shape}: {found:?}");
            let measured = super::transfer_ownership::TOTAL_COUNTS.with(|value| value.get());
            eprintln!("scope loans {shape} n={size}: {measured:?}");
            counts.push((size, measured));
        }
        let [(n0, c0), (n1, c1), (n2, c2)] = counts.as_slice() else {
            unreachable!()
        };
        for (a, b, c) in [(c0.0, c1.0, c2.0), (c0.1, c1.1, c2.1), (c0.2, c1.2, c2.2)] {
            assert!(
                (c - b) * (n1 - n0) <= (b - a) * (n2 - n1),
                "{shape}: {counts:?}"
            );
        }
    }
}

#[test]
fn recovery_exits_limit_value_loan_completion() {
    for body in [
        "let a = [5]; { defer { let info = recover(); } let t = spawn take(a); panic(\"stop\"); t.join(); } a.push(6);",
        "let a = [5]; { defer { let info = recover(); } let s = TaskScope::new(); s.add(spawn take(a)); panic(\"stop\"); s.finish().join(); } a.push(6);",
        "let a = [5]; { defer { let info = recover(); } let t = spawn take(a); { defer panic(\"cleanup\"); } t.join(); } a.push(6);",
        "let a = [5]; { defer { let info = recover(); } let t = spawn take(a); let n = [1][9]; t.join(); } a.push(6);",
        "let a = [5]; { defer { let info = recover(); } let t = spawn take(a); defer println(plain().len()); t.join(); } a.push(6);",
    ] {
        for shared in [false, true] {
            // Named read-only task loans drain at lexical scope exit for
            // arrays and non-Sync classes alike. TaskScope ownership still
            // requires its explicit completion before a recovering exit.
            let body = reader_loan(body, shared);
            let found = errors(&body);
            if body.contains("let t = spawn") {
                assert!(found.is_empty(), "{body}: {found:?}");
            } else {
                assert!(
                    found.iter().any(|d| d.code == ErrorCode::E2408),
                    "{body}: {found:?}"
                );
            }
        }
    }
    for body in [
        "let a = [5]; { defer { let info = recover(); } let t = spawn take(a); t.join(); panic(\"stop\"); } a.push(6);",
        "let a = [5]; { defer { let info = recover(); } let s = TaskScope::new(); s.add(spawn take(a)); s.finish().join(); panic(\"stop\"); } a.push(6);",
        "let a = [5]; let t = spawn take(a); { defer { let info = recover(); } panic(\"stop\"); } t.join(); a.push(6);",
        "let a = [5]; let s = TaskScope::new(); s.add(spawn take(a)); { defer { let info = recover(); } panic(\"stop\"); } s.finish().join(); a.push(6);",
    ] {
        for shared in [false, true] {
            let body = reader_loan(body, shared);
            let found = errors(&body);
            assert!(found.is_empty(), "{body}: {found:?}");
        }
    }
}

/// Compare array readers with read-only loans of a non-Sync class.
fn reader_loan(body: &str, shared: bool) -> String {
    if shared {
        return body.to_owned();
    }
    body.replace("let a = [5];", "let a = new Box(5);")
        .replace("take(a)", "boxed(a)")
        .replace("a.push(6);", "a.n = 6;")
}

#[test]
fn early_cleanup_recovery_limits_value_joins_at_each_exit() {
    for scoped in [false, true] {
        for exit in ["return;", "if leave { return; }", "break;", "continue;"] {
            let (start, join) = if scoped {
                (
                    "let s = TaskScope::new(); s.add(spawn take(a));",
                    "s.finish().join();",
                )
            } else {
                ("let t = spawn take(a);", "t.join();")
            };
            for complete_first in [false, true] {
                let work = if complete_first {
                    format!("{start} {join} {exit}")
                } else {
                    format!("{start} {exit} {join}")
                };
                let body = format!(
                    "let a = [5]; let leave = true; {{ defer {{ let info = recover(); }} defer panic(\"cleanup\"); {work} }} a.push(6);"
                );
                let body = if matches!(exit, "break;" | "continue;") {
                    format!("for i in 0..1 {{ {body} }}")
                } else {
                    body
                };
                for shared in [false, true] {
                    let body = reader_loan(&body, shared);
                    let found = errors(&body);
                    // Named reader cleanup drains both types at every block exit.
                    if complete_first || !scoped {
                        assert!(found.is_empty(), "{body}: {found:?}");
                    } else {
                        assert!(
                            found.iter().any(|d| d.code == ErrorCode::E2408),
                            "{body}: {found:?}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn unconditional_loop_loan_controls() {
    for spelling in ["loop", "while true"] {
        for (body, valid) in [
            (
                "LOOP { let c = [1]; let t = spawn take(c); t.join(); println(c[0]); break; }",
                true,
            ),
            (
                "LOOP { let c = [1]; let t = spawn take(c); println(c[0]); t.join(); break; }",
                false,
            ),
            (
                "let c = [1]; LOOP { let t = spawn take(c); t.join(); break; }",
                false,
            ),
            (
                "LOOP { let c = [1]; (spawn take(c)).join(); continue; }",
                true,
            ),
        ] {
            let found = errors(&body.replace("LOOP", spelling));
            assert_eq!(found.is_empty(), valid, "{spelling}: {body}: {found:?}");
        }
    }
}
