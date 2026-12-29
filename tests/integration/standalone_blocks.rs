//! Standalone lexical scopes: syntax, exits, cleanup, captures and lifetime.
use super::support::*;
use willow_compiler::{lexer::Lexer, parser::Parser};

fn runs(source: &str, expected: &str) {
    let (out, ok) = compile_and_run(source);
    assert!(ok, "{out}");
    assert_eq!(out, expected);
}

macro_rules! run_case {
    ($name:ident, $source:expr, $expected:expr) => {
        #[test]
        fn $name() {
            runs($source, $expected);
        }
    };
}

run_case!(
    empty_and_sibling_blocks,
    "fn main() { {} { {} } { println(1); } { println(2); } }",
    "1\n2\n"
);
run_case!(
    shadowing_restores_outer_binding,
    "fn main() { let x = 1; { let x = x + 1; { let x = x + 1; println(x); } println(x); } println(x); }",
    "3\n2\n1\n"
);
run_case!(
    outer_assignment_survives,
    "fn main() { let mut x = 1; { x += 2; } println(x); }",
    "3\n"
);
run_case!(
    defer_lifo_and_sibling_scopes,
    r#"fn main() { defer println("outer"); { defer println("a"); defer println("b"); println("body"); } { defer println("sibling"); } println("after"); }"#,
    "body\nb\na\nsibling\nafter\nouter\n"
);
run_case!(
    deferred_block_observes_its_binding,
    "fn main() { let x = 1; { let mut x = 2; defer { { println(x); } } x = 3; } println(x); }",
    "3\n1\n"
);
run_case!(
    return_unwinds_nested_scopes,
    "fn f() -> i64 { defer println(1); { defer println(2); { defer println(3); return 42; } } } fn main() { println(f()); }",
    "3\n2\n1\n42\n"
);
run_case!(
    callable_tail_through_blocks_and_if,
    "fn f(b: bool) -> i64 { { if b { { 7 } } else { { 8 } } } } fn main() { println(f(true)); println(f(false)); }",
    "7\n8\n"
);
run_case!(
    break_unwinds_only_exited_scopes,
    "fn main() { defer println(9); for i in 0..3 { { defer println(i); break; } } println(8); }",
    "0\n8\n9\n"
);
run_case!(
    continue_unwinds_each_iteration,
    "fn main() { for i in 0..3 { { defer println(i); continue; } println(99); } }",
    "0\n1\n2\n"
);
run_case!(
    nested_loop_break_stays_in_inner_loop,
    "fn main() { for i in 0..2 { { while true { { break; } } println(i); } } }",
    "0\n1\n"
);
run_case!(
    unreachable_block_does_not_register_cleanup,
    "fn f() -> i64 { { return 4; } { defer println(99); } } fn main() { println(f()); }",
    "4\n"
);
run_case!(
    lock_scope_releases_and_restores_names,
    "fn main() { let m = Mutex::new(1); { lock m as mut n { { n += 1; } } } lock m as n { println(n); } }",
    "2\n"
);
run_case!(
    block_return_releases_lock,
    "fn f(m: Mutex<i64>) -> i64 { lock m as n { { return n; } } } fn main() { let m = Mutex::new(3); println(f(m)); lock m as n { println(n); } }",
    "3\n3\n"
);
run_case!(
    spawn_captures_block_local,
    "fn main() { { let n = 6; let t = spawn (|| -> i64 { { n + 1 } })(); println(t.join()); } }",
    "7\n"
);
run_case!(
    joined_loans_end_before_block_exit,
    "import std::collections::Array; fn read(a: Array<i64>) -> i64 { return a[0]; } fn main() { let a = [5]; { let t = spawn read(a); println(t.join()); } a.push(6); println(a.len()); }",
    "5\n2\n"
);
run_case!(
    borrowed_task_join_releases_outer_reference,
    "fn increment(n: &mut i64) { n += 1; } fn main() { let mut n = 3; { let t = spawn increment(&mut n); t.join(); } println(n); }",
    "4\n"
);
run_case!(
    constructor_initialization_is_unconditional,
    "class C { pub x: i64; pub init(self) { { self.x = 9; } } } fn main() { println(new C().x); }",
    "9\n"
);
run_case!(
    match_and_select_statement_positions,
    "fn main() { match 1 { _ => { { println(1); } } } let c = Channel<i64>::new(); c.send(2); select { let v = c.recv() => { { println(v); } } } }",
    "1\n2\n"
);
run_case!(
    if_match_values_and_new_map_are_unambiguous,
    "import std::collections::Map; class C { pub n: i64; } fn main() { { let c = new C(3); let m = Map<i64, i64>::new(); m.insert(1, c.n); println(m.get(1).unwrap()); } let x = if true { 4 } else { 5 }; println(x); println(match x { _ => 6 }); }",
    "3\n4\n6\n"
);
run_case!(
    tuple_binding_and_default_import_shadowing,
    "fn main() { { let (a, b) = (2, 3); let println = |n: i64| n + 1; std::io::println(println(a + b)); } println(7); }",
    "6\n7\n"
);
run_case!(
    try_exit_flushes_block_defer,
    "fn f() -> Option<i64> { { defer println(1); let n: Option<i64> = None; let v = n?; return Some(v); } } fn main() { println(f().is_none()); }",
    "1\ntrue\n"
);
run_case!(
    recovered_panic_resumes_after_block,
    "fn main() { { defer match recover() { Some(_) => println(1), None => {} }; panic(\"stop\"); } println(2); }",
    "1\n2\n"
);

#[test]
fn local_and_lock_bindings_cannot_escape() {
    for source in [
        "fn main() { { let hidden = 1; } println(hidden); }",
        "fn main() { let m = Mutex::new(1); { lock m as hidden { {} } } println(hidden); }",
    ] {
        let error = compile_error_stderr(source);
        assert!(error.contains("E0350"), "{error}");
    }
}

#[test]
fn parser_rejects_blocks_in_value_positions_and_ambiguous_literals() {
    for source in [
        "fn main() { let x = { 1 }; }",
        "fn main() { println({ 1 }); }",
        "fn f() -> i64 { return { 1 }; }",
        "fn main() { { key: 1 }; }",
    ] {
        let (_, errors) = Parser::new(Lexer::new(source).tokenize().unwrap()).parse();
        assert!(!errors.is_empty(), "unexpectedly accepted: {source}");
    }
}

#[test]
fn parser_preserves_control_head_and_constructor_delimiters() {
    for source in [
        "fn main() { let b = true; if b { { println(1); } } }",
        "fn main() { while false { {} } for n in [1] { {} } }",
        "class C { pub n: i64; } fn main() { { let c = new C(1); } }",
        "fn main() { { let m = Map<i64, i64>::new(); } }",
    ] {
        let (_, errors) = Parser::new(Lexer::new(source).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{source}: {errors:?}");
    }
}

#[test]
fn tails_require_callable_tail_position_and_do_not_change_match_block_values() {
    for (source, expected) in [
        (
            "fn f() -> i64 { { 1 } return 2; } fn main() {}",
            "tail position",
        ),
        ("fn main() { while false { { 1 } } }", "tail position"),
        ("fn main() { defer { { 1 } } }", "tail position"),
        (
            "fn main() { match true { _ => { { 1 } } } }",
            "block arms cannot yield a value",
        ),
        ("fn f() -> i64 { { 1; } } fn main() {}", "E0205"),
        (
            "fn f(b: bool) -> i64 { { if b { return 1; } } } fn main() {}",
            "E0205",
        ),
        (
            "fn f() -> i64 { if false { return 1; } } fn main() {}",
            "E0205",
        ),
    ] {
        let error = compile_error_stderr(source);
        assert!(error.contains(expected), "{source}: {error}");
    }
}

#[test]
fn gc_roots_end_at_block_exit_but_escaped_closure_survives() {
    let source = r#"
class C { pub n: i64; }
fn reclaimed() -> i64 {
    gc_collect(); let before = gc_allocated_bytes();
    { let c = new C(3); println(c.n); }
    gc_collect(); return gc_allocated_bytes() - before;
}
fn make() -> fn() -> i64 { { let c = new C(7); return || c.n; } }
fn main() { println(reclaimed()); let f = make(); gc_collect(); println(f()); }
"#;
    for mode in ["alloc", "minor"] {
        let (out, ok) = compile_and_run_gc_stress_mode(source, mode);
        assert!(ok, "{mode}: {out}");
        assert_eq!(out, "3\n0\n7\n");
    }
}

#[test]
fn gc_shadowed_outer_and_returned_value_survive_cleanup() {
    let source = r#"
class C { pub n: i64; }
fn make() -> C { { let c = new C(5); defer { let temporary = new C(9); println(temporary.n); } return c; } }
fn main() { let c = new C(1); { let c = new C(2); println(c.n); } gc_collect(); println(c.n); println(make().n); }
"#;
    let (out, ok) = compile_and_run_gc_stress(source);
    assert!(ok, "{out}");
    assert_eq!(out, "2\n1\n9\n5\n");
}

#[test]
fn runnable_example_debug_and_release() {
    let source = include_str!("../../example/standalone_blocks.wi");
    runs(source, "inner=42\nleaving inner\nouter=40\n42\n");
    let (out, ok) = compile_and_run_release(source);
    assert!(ok, "{out}");
    assert_eq!(out, "inner=42\nleaving inner\nouter=40\n42\n");
}

#[test]
fn object_literal_keeps_its_existing_diagnostic_inside_block() {
    let error = compile_error_stderr("class C { pub n: i64; } fn main() { { C { n: 1 }; } }");
    assert!(error.contains("object literal construction"), "{error}");
}

#[test]
fn unjoined_reference_loan_cannot_escape_block() {
    let error = compile_error_stderr(
        "fn increment(n: &mut i64) { n += 1; } fn main() { let mut n = 3; { let t = spawn increment(&mut n); } println(n); }",
    );
    assert!(error.contains("E1708"), "{error}");
}

#[test]
fn unconditional_recursion_inside_block_is_diagnosed() {
    let project = TestProject::new(
        "block_recursion",
        &[("main.wi", "fn recurse() { { recurse(); } } fn main() {}")],
    );
    let result = project.check("main.wi");
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{stderr}");
    assert!(stderr.contains("W0206"), "{stderr}");
}

#[test]
fn nested_blocks_add_no_native_text_bytes() {
    let mut baseline = None;
    for depth in [0, 1, 16, 128] {
        let source = format!(
            "fn value(n: i64) -> i64 {{ {}return n + 1;{} }} fn main() {{ println(value(3)); }}",
            "{ ".repeat(depth),
            " }".repeat(depth)
        );
        let bytes = compile_and_measure_text_bytes(&source, true);
        assert_eq!(*baseline.get_or_insert(bytes), bytes, "depth={depth}");
        eprintln!("standalone blocks: depth={depth} native_text_bytes={bytes}");
    }
}

run_case!(
    match_value_arm_and_block_return,
    "fn f(n: i64) -> i64 { let value = match n { 0 => 2, _ => { { return 3; } } }; return value; } fn main() { println(f(0)); println(f(1)); }",
    "2\n3\n"
);
run_case!(
    match_value_arm_and_block_loop_exits,
    "fn main() { for i in 0..3 { let n = match i { 0 => 4, 1 => { { continue; } }, _ => { { break; } } }; println(n); } }",
    "4\n"
);
run_case!(
    match_callable_tail_in_final_block,
    "fn f() -> i64 { { match true { true => 1, false => 2 } } } fn main() { println(f()); }",
    "1\n"
);

run_case!(
    unconditional_block_replacement_has_fresh_ownership,
    "class Cell { pub n: i64; pub fn set(&mut self, n: i64) { self.n = n; } } fn f(original: &mut Cell) { let mut value = original; { value = new Cell(1); } let c = Channel<Cell>::new(); c.send(value); println(c.recv().n); } fn main() { let mut original = new Cell(9); f(&mut original); }",
    "1\n"
);

#[test]
fn conditional_outer_block_cannot_claim_fresh_ownership() {
    let error = compile_error_stderr(
        "class Cell { pub n: i64; pub fn set(&mut self, n: i64) { self.n = n; } } fn f(original: &mut Cell, flag: bool) { let mut value = original; if flag { { value = new Cell(1); } } let c = Channel<Cell>::new(); c.send(value); } fn main() {}",
    );
    assert!(
        error.contains("cannot transfer a borrowed non-Sync value"),
        "{error}"
    );
}

#[test]
fn read_only_array_capabilities_remain_binding_constraints() {
    // Array capability inference is deliberately binding-based. A scope must
    // neither relax that contract nor add a second ownership diagnostic.
    for assignment in ["xs = [1];", "{ xs = [1]; }"] {
        let source = format!(
            "import std::collections::Array; fn f(original: Array<i64>) {{ let mut xs = original; {assignment} let c = Channel<Array<i64>>::new(); c.send(xs); }} fn main() {{}}"
        );
        let error = compile_error_stderr(&source);
        assert!(
            error.contains("cannot transfer a read-only array argument"),
            "{error}"
        );
        assert!(
            !error.contains("cannot transfer a borrowed non-Sync value"),
            "{error}"
        );
    }
}

#[test]
fn recovered_fallthrough_requires_a_return_after_the_block() {
    for body in [
        "{ defer match recover() { Some(_) => println(1), None => {} }; panic(\"stop\"); }",
        "{ defer match recover() { Some(_) => {}, None => {} }; { panic(\"stop\"); } }",
        "if true { defer match recover() { Some(_) => {}, None => {} }; panic(\"stop\"); }",
        "{ defer match recover() { Some(_) => {}, None => {} }; return 1; }",
    ] {
        let error = compile_error_stderr(&format!("fn f() -> i64 {{ {body} }} fn main() {{}}"));
        assert!(error.contains("E0205"), "{body}: {error}");
    }
}

run_case!(
    recovery_followed_by_return_is_valid,
    "fn f() -> i64 { { defer match recover() { Some(_) => println(1), None => {} }; panic(\"stop\"); } return 7; } fn main() { println(f()); }",
    "1\n7\n"
);
run_case!(
    recovery_followed_by_callable_tail_is_valid,
    "fn f() -> i64 { { defer match recover() { Some(_) => {}, None => {} }; panic(\"stop\"); } { 8 } } fn main() { println(f()); }",
    "8\n"
);

#[test]
fn genuinely_diverging_blocks_remain_valid() {
    for body in [
        "{ panic(\"stop\"); }",
        "{ while true {} }",
        "{ return 9; }",
        "{ panic(\"stop\"); defer match recover() { Some(_) => {}, None => {} }; }",
    ] {
        let source = format!("fn f() -> i64 {{ {body} }} fn main() {{}}");
        let project = TestProject::new("block_divergence", &[("main.wi", &source)]);
        let out = project.check("main.wi");
        assert!(
            out.status.success(),
            "{body}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

run_case!(
    nested_block_joins_outer_mutable_reference_task,
    "fn increment(n: &mut i64) { n += 1; } fn main() { let mut n = 3; let t = spawn increment(&mut n); { t.join(); } println(n); }",
    "4\n"
);
run_case!(
    nested_block_join_binding_releases_outer_loan,
    "fn increment(n: &mut i64) -> i64 { n += 1; return n; } fn main() { let mut n = 3; let t = spawn increment(&mut n); { let r = t.join(); println(r); } println(n); }",
    "4\n4\n"
);
run_case!(
    nested_block_finishes_outer_task_scope,
    "fn increment(n: &mut i64) { n += 1; } fn main() { let mut n = 3; let s = TaskScope::new(); s.add(spawn increment(&mut n)); { s.finish().join(); } println(n); }",
    "4\n"
);
run_case!(
    nested_block_attaches_outer_task_to_scope,
    "fn increment(n: &mut i64) { n += 1; } fn main() { let mut n = 3; let s = TaskScope::new(); let t = spawn increment(&mut n); { let h = s.add(t); } { s.finish().join(); } println(n); }",
    "4\n"
);
run_case!(
    nested_block_joins_outer_value_loan,
    "import std::collections::Array; fn read(a: Array<i64>) -> i64 { return a[0]; } fn main() { let a = [5]; let t = spawn read(a); { println(t.join()); } a.push(6); println(a.len()); }",
    "5\n2\n"
);

#[test]
fn nested_conditional_loop_and_defer_joins_remain_rejected() {
    for join in [
        "let flag = true; if flag { { t.join(); } }",
        "while false { { t.join(); } }",
        "defer { { t.join(); } }",
    ] {
        let source = format!(
            "fn increment(n: &mut i64) {{ n += 1; }} fn main() {{ let mut n = 3; let t = spawn increment(&mut n); {join} println(n); }}"
        );
        let error = compile_error_stderr(&source);
        assert!(error.contains("E1708"), "{join}: {error}");
    }
}

run_case!(
    nested_block_finishes_outer_value_loan_scope,
    "import std::collections::Array; fn read(a: Array<i64>) -> i64 { return a[0]; } fn main() { let a = [5]; let s = TaskScope::new(); let t = s.add(spawn read(a)); { s.finish().join(); } println(t.join()); a.push(6); println(a.len()); }",
    "5\n2\n"
);

#[test]
fn recovering_match_block_cannot_claim_a_value_by_returning_early() {
    let error = compile_error_stderr(
        "fn f(flag: bool) -> i64 { let value = match flag { true => 2, false => { { defer match recover() { Some(_) => {}, None => {} }; defer panic(\"stop\"); return 1; } } }; return value; } fn main() {}",
    );
    assert!(error.contains("E0201"), "{error}");
}

#[test]
fn recovery_resume_cannot_skip_an_outer_loan_join() {
    let error = compile_error_stderr(
        "fn increment(n: &mut i64) { n += 1; } fn main() { let mut n = 3; let t = spawn increment(&mut n); { defer match recover() { Some(_) => {}, None => {} }; panic(\"stop\"); t.join(); } println(n); }",
    );
    assert!(error.contains("E1708"), "{error}");
}

run_case!(
    join_after_recovery_releases_the_outer_loan,
    "fn increment(n: &mut i64) { n += 1; } fn main() { let mut n = 3; let t = spawn increment(&mut n); { defer match recover() { Some(_) => {}, None => {} }; panic(\"stop\"); t.join(); } t.join(); println(n); }",
    "4\n"
);

run_case!(
    scope_attachment_can_shadow_its_task_name,
    "fn increment(n: &mut i64) { n += 1; } fn main() { let mut n = 3; let s = TaskScope::new(); let t = spawn increment(&mut n); { let t = s.add(t); { t.join(); } } println(n); }",
    "4\n"
);

#[test]
fn recovery_exits_reject_inner_reference_joins_that_can_be_skipped() {
    for work in [
        "let t = spawn increment(&mut n); panic(\"stop\"); t.join();",
        "let s = TaskScope::new(); s.add(spawn increment(&mut n)); panic(\"stop\"); s.finish().join();",
        "{ let t = spawn increment(&mut n); panic(\"stop\"); t.join(); }",
        "let t = spawn increment(&mut n); fail(); t.join();",
        "let t = spawn increment(&mut n); defer println(fail()); t.join();",
        "let values = [1]; let t = spawn increment(&mut n); values[9] = 2; t.join();",
        "let t = spawn increment(&mut n); let values = [1]; println(values[9]); t.join();",
        "let t = spawn increment(&mut n); { defer panic(\"cleanup\"); } t.join();",
    ] {
        let source = format!(
            "fn increment(n: &mut i64) {{ n += 1; }} fn fail() -> i64 {{ panic(\"helper\"); }} fn main() {{ let mut n = 3; {{ defer match recover() {{ Some(_) => {{}}, None => {{}} }}; {work} }} println(n); }}"
        );
        let error = compile_error_stderr(&source);
        assert!(error.contains("E1708"), "{work}: {error}");
    }
}

#[test]
fn recovery_exits_reject_inner_value_joins_that_can_be_skipped() {
    for work in [
        "let t = spawn a.write(); panic(\"stop\"); t.join();",
        "let s = TaskScope::new(); s.add(spawn a.write()); panic(\"stop\"); s.finish().join();",
        "let t = spawn a.write(); fail(); t.join();",
        "let t = spawn a.write(); defer println(fail()); t.join();",
        "let values = [1]; let t = spawn a.write(); values[9] = 2; t.join();",
        "let t = spawn a.write(); { defer panic(\"cleanup\"); } t.join();",
    ] {
        // An exclusive loan: a shared read-only array bound by `let t` would
        // be drained by its lexical cleanup when the block exits.
        let source = format!(
            "class Box {{ pub n: i64; pub fn write(&mut self) -> i64 {{ self.n = 2; return self.n; }} }} fn fail() -> i64 {{ panic(\"helper\"); }} fn main() {{ let mut a = new Box(5); {{ defer match recover() {{ Some(_) => {{}}, None => {{}} }}; {work} }} a.n = 6; println(a.n); }}"
        );
        let error = compile_error_stderr(&source);
        assert!(error.contains("E2408"), "{work}: {error}");
    }
}

run_case!(
    recovery_exits_preserve_reference_join_before_panic,
    "fn increment(n: &mut i64) { n += 1; } fn main() { let mut n = 3; { defer match recover() { Some(_) => {}, None => {} }; let t = spawn increment(&mut n); t.join(); panic(\"stop\"); } println(n); }",
    "4\n"
);
run_case!(
    recovery_exits_preserve_reference_scope_finish_before_panic,
    "fn increment(n: &mut i64) { n += 1; } fn main() { let mut n = 3; { defer match recover() { Some(_) => {}, None => {} }; let s = TaskScope::new(); s.add(spawn increment(&mut n)); s.finish().join(); panic(\"stop\"); } println(n); }",
    "4\n"
);
run_case!(
    recovery_exits_preserve_value_join_before_panic,
    "import std::collections::Array; fn read(a: Array<i64>) -> i64 { return a[0]; } fn main() { let a = [5]; { defer match recover() { Some(_) => {}, None => {} }; let t = spawn read(a); t.join(); panic(\"stop\"); } a.push(6); println(a.len()); }",
    "2\n"
);
run_case!(
    recovery_exits_preserve_value_scope_finish_before_panic,
    "import std::collections::Array; fn read(a: Array<i64>) -> i64 { return a[0]; } fn main() { let a = [5]; { defer match recover() { Some(_) => {}, None => {} }; let s = TaskScope::new(); s.add(spawn read(a)); s.finish().join(); panic(\"stop\"); } a.push(6); println(a.len()); }",
    "2\n"
);
run_case!(
    recovery_exits_preserve_outer_scope_finish_after_recovery,
    "fn increment(n: &mut i64) { n += 1; } fn main() { let mut n = 3; let s = TaskScope::new(); s.add(spawn increment(&mut n)); { defer match recover() { Some(_) => {}, None => {} }; panic(\"stop\"); } s.finish().join(); println(n); }",
    "4\n"
);
run_case!(
    recovery_exits_preserve_outer_value_join_after_recovery,
    "import std::collections::Array; fn read(a: Array<i64>) -> i64 { return a[0]; } fn main() { let a = [5]; let t = spawn read(a); { defer match recover() { Some(_) => {}, None => {} }; panic(\"stop\"); } t.join(); a.push(6); println(a.len()); }",
    "2\n"
);
run_case!(
    recovery_exits_preserve_join_before_deferred_panic,
    "fn increment(n: &mut i64) { n += 1; } fn main() { let mut n = 3; { defer match recover() { Some(_) => {}, None => {} }; let t = spawn increment(&mut n); defer panic(\"cleanup\"); t.join(); } println(n); }",
    "4\n"
);

#[test]
fn recovery_exits_include_implicit_error_conversion() {
    let error = compile_error_stderr(
        r#"
class Box { pub n: i64; pub fn write(&mut self) -> i64 { self.n = 2; return self.n; } }
class HighErr { pub code: i64; }
class LowErr implements Into<HighErr> { pub code: i64; pub fn into(self) -> HighErr { panic("conversion"); } }
fn main() -> Result<void, HighErr> {
    let mut a = new Box(5); let r: Result<i64, LowErr> = Result::Err(new LowErr(1));
    { defer match recover() { Some(_) => {}, None => {} }; let t = spawn a.write(); let value = r?; t.join(); }
    a.n = 6; return Result::Ok();
}
"#,
    );
    assert!(error.contains("E2408"), "{error}");
}

#[test]
fn early_cleanup_recovery_rejects_value_joins_after_exits() {
    for scoped in [false, true] {
        for exit in ["return;", "if leave { return; }", "break;", "continue;"] {
            let (start, join) = if scoped {
                (
                    "let s = TaskScope::new(); s.add(spawn a.write());",
                    "s.finish().join();",
                )
            } else {
                ("let t = spawn a.write();", "t.join();")
            };
            // An exclusive loan: a shared read-only array bound by `let t`
            // would be drained by its lexical cleanup on every exit.
            let body = format!(
                "let mut a = new Box(5); let leave = true; {{ defer match recover() {{ Some(_) => {{}}, None => {{}} }}; defer panic(\"cleanup\"); {start} {exit} {join} }} a.n = 6;"
            );
            let body = if matches!(exit, "break;" | "continue;") {
                format!("for i in 0..1 {{ {body} }}")
            } else {
                body
            };
            let source = format!(
                "class Box {{ pub n: i64; pub fn write(&mut self) -> i64 {{ self.n = 2; return self.n; }} }} fn main() {{ {body} }}"
            );
            let error = compile_error_stderr(&source);
            assert!(error.contains("E2408"), "{scoped}: {exit}: {error}");
        }
    }
}

#[test]
fn early_cleanup_recovery_preserves_completion_before_exits() {
    for scoped in [false, true] {
        for exit in ["return;", "if leave { return; }", "break;", "continue;"] {
            let work = if scoped {
                "let s = TaskScope::new(); s.add(spawn read(a)); s.finish().join();"
            } else {
                "let t = spawn read(a); t.join();"
            };
            let body = format!(
                "let a = [5]; let leave = true; {{ defer match recover() {{ Some(_) => {{}}, None => {{}} }}; defer panic(\"cleanup\"); {work} {exit} }} a.push(6); println(a.len());"
            );
            let body = if matches!(exit, "break;" | "continue;") {
                format!("for i in 0..1 {{ {body} }}")
            } else {
                body
            };
            runs(
                &format!(
                    "import std::collections::Array; fn read(a: Array<i64>) -> i64 {{ return a[0]; }} fn main() {{ {body} }}"
                ),
                "2\n",
            );
        }
    }
}

#[test]
fn early_cleanup_recovery_does_not_run_cleanup_outside_loop_exit() {
    for exit in ["break;", "continue;"] {
        runs(
            &format!(
                "import std::collections::Array; fn read(a: Array<i64>) -> i64 {{ return a[0]; }} fn main() {{ let a = [5]; {{ defer match recover() {{ Some(_) => {{}}, None => {{}} }}; defer panic(\"cleanup\"); let t = spawn read(a); for i in 0..1 {{ {exit} }} t.join(); }} a.push(6); println(a.len()); }}"
            ),
            "2\n",
        );
    }
}

run_case!(
    early_cleanup_recovery_preserves_join_in_return_operand,
    "import std::collections::Array; fn read(a: Array<i64>) -> i64 { return a[0]; } fn f() -> i64 { let a = [5]; { defer match recover() { Some(_) => {}, None => {} }; defer panic(\"cleanup\"); let t = spawn read(a); return t.join(); } a.push(6); return a.len(); } fn main() { println(f()); }",
    "2\n"
);
run_case!(
    early_cleanup_recovery_preserves_join_in_propagation_operand,
    "import std::collections::Array; fn read(a: Array<i64>) -> Option<i64> { return None; } fn f() -> Option<i64> { let a = [5]; { defer match recover() { Some(_) => {}, None => {} }; defer panic(\"cleanup\"); let t = spawn read(a); let n = t.join()?; } a.push(6); return Some(a.len()); } fn main() { println(f().unwrap()); }",
    "2\n"
);
