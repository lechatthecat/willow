use super::*;

#[test]
fn async_retention_dead_locals_run() {
    let (output, ok) = compile_and_run(include_str!(
        "../../../tests/regressions/async_dead_locals.wi"
    ));
    assert!(ok, "{output}");
    assert_eq!(output.trim(), "42\n42\n2\n3");
}

#[test]
fn async_retention_live_interface_array_rejected() {
    let source = r#"
import std::collections::Array;
interface Value { fn get(self) -> i64; }
class Number implements Value {
    pub value: i64;
    pub fn get(self) -> i64 { return self.value; }
}
fn main() {
    let mut values: Array<Value> = [new Number(42)];
    sleep(0);
    println(values[0].get());
}
"#;
    assert_same_task_retention(source, "42");
    let transfer = source.replace(
        "sleep(0);",
        "let task = spawn consume(&mut values); task.join();",
    );
    let transfer =
        format!("{transfer} fn consume(values: &mut Array<Value>) {{ println(values[0].get()); }}");
    assert_spawn_rejected(&transfer);
}

#[test]
fn async_retention_no_await_forced_preemption() {
    let (output, ok) = compile_and_run_with_runtime_env(
        include_str!("../../../tests/regressions/async_dead_locals.wi"),
        &[
            ("WILLOW_WORKERS", "4"),
            ("WILLOW_TASK_BUDGET", "1"),
            ("WILLOW_GC_STRESS", "relocate"),
        ],
        std::time::Duration::from_secs(30),
    );
    assert!(ok, "{output}");
    assert_eq!(output.trim(), "42\n42\n2\n3");
}

#[test]
fn async_retention_intermediate_rejections() {
    for operand in [
        "identity(op)",
        "identity(identity(op))",
        "holder.value",
        "ops[0]",
    ] {
        let source = format!(
            r#"
import std::collections::Array;
class Holder {{ pub value: fn(i64) -> i64; }}
fn identity(op: fn(i64) -> i64) -> fn(i64) -> i64 {{ return op; }}
fn consume(op: &mut fn(i64) -> i64, n: i64) {{ println(op(n)); }}
fn number() -> i64 {{ return 1; }}
fn main() {{
    let mut base = 1;
    let op: fn(i64) -> i64 = |x| {{ base = base + x; return base; }};
    let holder = new Holder(op);
    let ops: Array<fn(i64) -> i64> = [op];
    let mut selected = {operand};
    consume(&mut selected, number());
}}
"#
        );
        assert_same_task_retention(&source, "2");
        assert_spawn_rejected(&source.replace("    consume(", "    spawn consume("));
    }
}

#[test]
fn async_retention_patterns_and_saved_callee_rejected() {
    for (body, spawned) in [
        (
            "match op { f => { sleep(0); println(f(1)); } }",
            "match op { f => { sleep(0); spawn consume(f); } }",
        ),
        (
            "match op { f if choose() => {}, g => { println(g(1)); } }",
            "match op { f if choose() => {}, g => { spawn consume(g); } }",
        ),
        (
            "defer op(1); sleep(0);",
            "defer spawn consume(op); sleep(0);",
        ),
        (
            "defer op(1); op = |x| x + 2; sleep(0);",
            "defer spawn consume(op); op = |x| x + 2; sleep(0);",
        ),
    ] {
        let prefix = "fn choose() -> bool { yield(); return false; } fn consume(op: fn(i64) -> i64) { println(op(1)); } fn main() { let mut base = 0; let mut op: fn(i64) -> i64 = |x| { base = base + x; println(base); return base; };";
        let source = format!("{prefix} {body} }}");
        let expected = if body.starts_with("defer") {
            "1"
        } else {
            "1\n1"
        };
        assert_same_task_retention(&source, expected);
        assert_spawn_rejected(&format!("{prefix} {spawned} }}"));
    }
}

#[test]
fn async_retention_ordered_cleanup_run_and_reject() {
    let (output, ok) = compile_and_run_with_runtime_env(
        r#"
fn work(flag: bool) {
    let mut op: fn(i64) -> i64 = |x| x + 90;
    defer { if flag { op = |x| x + 1; } else { op = |x| x + 2; } println(op(1)); }
    sleep(0);
}
fn main() { work(true); work(false); }
"#,
        &[
            ("WILLOW_WORKERS", "4"),
            ("WILLOW_TASK_BUDGET", "1"),
            ("WILLOW_GC_STRESS", "relocate"),
        ],
        std::time::Duration::from_secs(30),
    );
    assert!(ok, "{output}");
    assert_eq!(output.trim(), "2\n3");
    assert_same_task_retention(
        "fn work(flag: bool) { let mut base = 0; let mut op: fn(i64) -> i64 = |x| { base = base + x; return base; }; defer { if flag { op = |x| x + 1; } println(op(1)); } sleep(0); } fn main() { work(false); }",
        "1",
    );
    assert_spawn_rejected(
        "fn consume(op: fn(i64) -> i64) { println(op(1)); } fn main() { let mut base = 0; let op: fn(i64) -> i64 = |x| { base = base + x; return base; }; defer spawn consume(op); sleep(0); }",
    );
}

#[test]
fn async_retention_cleanup_continuations_run() {
    let source = r#"
fn main() {
    let mut op: fn(i64) -> i64 = |x| x;
    sleep(0);
    if true { defer { op = |x| x + 1; } }
    println(op(1));
    while true { sleep(0); defer { op = |x| x + 1; } break; }
    println(op(1));
    op = |x| x;
    let mut i = 0;
    while i < 2 {
        println(op(1));
        sleep(0);
        defer { op = |x| x + 1; }
        i = i + 1;
        continue;
    }
}
"#;
    let (ok, errors) = compile_with_data_race_check(source);
    assert!(ok, "{errors}");
    let (output, ok) = compile_and_run_with_runtime_env(
        source,
        &[
            ("WILLOW_WORKERS", "4"),
            ("WILLOW_TASK_BUDGET", "1"),
            ("WILLOW_GC_STRESS", "relocate"),
        ],
        std::time::Duration::from_secs(30),
    );
    assert!(ok, "{output}");
    assert_eq!(output.trim(), "2\n2\n1\n2");
}

#[test]
fn async_retention_exhaustive_match_overwrites_run() {
    let source = r#"
enum Tag { A, B }
fn work(flag: bool, tag: Tag) {
    let mut op: fn(i64) -> i64 = |x| x;
    sleep(0);
    match flag { true => { op = |x| x + 1; }, false => { op = |x| x + 2; } }
    println(op(1));
    sleep(0);
    match tag { Tag::A => { op = |x| x + 3; }, Tag::B => { op = |x| x + 4; } }
    println(op(1));
    defer {
        match flag { true => { op = |x| x + 5; }, false => { op = |x| x + 6; } }
        println(op(1));
        match tag { Tag::A => { op = |x| x + 7; }, Tag::B => { op = |x| x + 8; } }
        println(op(1));
    }
    sleep(0);
}
fn main() { work(true, Tag::A); work(false, Tag::B); }
"#;
    let (ok, errors) = compile_with_data_race_check(source);
    assert!(ok, "{errors}");
    let (output, ok) = compile_and_run_with_runtime_env(
        source,
        &[
            ("WILLOW_WORKERS", "4"),
            ("WILLOW_TASK_BUDGET", "1"),
            ("WILLOW_GC_STRESS", "relocate"),
        ],
        std::time::Duration::from_secs(30),
    );
    assert!(ok, "{output}");
    assert_eq!(output.trim(), "2\n4\n6\n8\n3\n5\n7\n9");
}

#[test]
fn async_retention_literal_expression_branches_run() {
    let source = r#"
fn choose() -> bool { println(99); return true; }
fn main() {
    let mut op: fn(i64) -> i64 = |x| x;
    let a = false && choose();
    let b = true || choose();
    let c = true ? false : choose();
    let d = false ? choose() : true;
    println(op(1));
    println(a); println(b); println(c); println(d);
}
"#;
    let (ok, errors) = compile_with_data_race_check(source);
    assert!(ok, "{errors}");
    let (output, ok) = compile_and_run_with_runtime_env(
        source,
        &[
            ("WILLOW_WORKERS", "4"),
            ("WILLOW_TASK_BUDGET", "1"),
            ("WILLOW_GC_STRESS", "relocate"),
        ],
        std::time::Duration::from_secs(30),
    );
    assert!(ok, "{output}");
    assert_eq!(output.trim(), "1\nfalse\ntrue\nfalse\ntrue");
    for expr in [
        "true && choose()",
        "false || choose()",
        "false ? false : choose()",
    ] {
        let source = format!(
            "fn choose() -> bool {{ return true; }} fn main() {{ let mut op: fn(i64) -> i64 = |x| x; let b = {expr}; println(op(1)); }}"
        );
        assert_same_task_retention(&source, "1");
        let transfer = source.replace("let mut op: fn(i64) -> i64 = |x| x;", "let mut base = 0; let mut op: fn(i64) -> i64 = |x| { base = base + x; return base; };").replace("println(op(1));", "spawn consume(op);");
        assert_spawn_rejected(&format!(
            "fn consume(op: fn(i64) -> i64) {{ println(op(1)); }} {transfer}"
        ));
    }
}

#[test]
fn async_retention_bare_variant_rejections() {
    for (a, b) in [("A", "B"), ("Tag::A", "Tag::B")] {
        for cleanup in [false, true] {
            let body = if cleanup {
                format!(
                    "defer {{ match tag {{ {a} => {{}}, {b} => {{ println(op(1)); }} }} }} sleep(0);"
                )
            } else {
                format!("match tag {{ {a} => {{}}, {b} => {{ sleep(0); println(op(1)); }} }}")
            };
            let source = format!(
                "enum Tag {{ A, B }} fn work(tag: Tag) {{ let mut op: fn(i64) -> i64 = |x| x; {body} }} fn main() {{ work(Tag::B); }}"
            );
            assert_same_task_retention(&source, "1");
            let transfer = source.replace("let mut op: fn(i64) -> i64 = |x| x;", "let mut base = 0; let mut op: fn(i64) -> i64 = |x| { base = base + x; return base; };").replace("println(op(1));", "spawn consume(op);");
            assert_spawn_rejected(&format!(
                "fn consume(op: fn(i64) -> i64) {{ println(op(1)); }} {transfer}"
            ));
        }
    }
}

#[test]
fn async_retention_literal_match_guards_run() {
    let source = r#"
fn main() {
    let mut op: fn(i64) -> i64 = |x| x;
    match true { _ if false => { sleep(0); println(op(99)); }, _ => {} }
    match true { _ if true => {}, _ => { sleep(0); println(op(99)); } }
    println(op(1));
    sleep(0);
    match true { _ if true => { op = |x| x + 1; }, _ => { println(op(99)); } }
    println(op(1));
    defer {
        match true { _ if false => { println(op(99)); }, _ => { op = |x| x + 2; } }
        println(op(1));
        match true { _ if true => { op = |x| x + 3; }, _ => { println(op(99)); } }
        println(op(1));
    }
    sleep(0);
}
"#;
    let (ok, errors) = compile_with_data_race_check(source);
    assert!(ok, "{errors}");
    let (output, ok) = compile_and_run_with_runtime_env(
        source,
        &[
            ("WILLOW_WORKERS", "4"),
            ("WILLOW_TASK_BUDGET", "1"),
            ("WILLOW_GC_STRESS", "relocate"),
        ],
        std::time::Duration::from_secs(30),
    );
    assert!(ok, "{output}");
    assert_eq!(output.trim(), "1\n2\n3\n4");
}

#[test]
fn async_retention_never_cli_diagnostics() {
    for (body, bad) in [
        (r#"panic("stop"); sleep(0); println(op(1));"#, false),
        (r#"sleep(0); panic("stop"); println(op(1));"#, false),
        (r#"sleep(0); println(op(1)); panic("stop");"#, true),
        (
            r#"defer { panic("stop"); println(op(1)); } sleep(0);"#,
            false,
        ),
        (
            r#"defer { println(op(1)); } defer panic("stop"); sleep(0);"#,
            true,
        ),
    ] {
        let source = format!(
            "fn main() {{ defer {{ recover(); }} let mut op: fn(i64) -> i64 = |x| x; {body} }}"
        );
        assert_same_task_retention(&source, if bad { "1" } else { "" });
        let body = body.replace("println(op(1));", "spawn consume(op);");
        let source = format!(
            "fn consume(op: fn(i64) -> i64) {{ println(op(1)); }} fn main() {{ let mut base = 0; let mut op: fn(i64) -> i64 = |x| {{ base = base + x; return base; }}; {body} }}"
        );
        // Capture validation is static, including unreachable spawn sites.
        assert_spawn_rejected(&source);
    }
}

#[test]
fn async_retention_never_cleanup_recovery_run() {
    let source = r#"
fn unreachable() {
    let op: fn(i64) -> i64 = |x| x;
    if true {
        defer { recover(); }
        panic("recovered");
        sleep(0);
        println(op(99));
    }
}
fn main() {
    unreachable();
    let mut op: fn(i64) -> i64 = |x| x;
    sleep(0);
    if true {
        defer { recover(); }
        defer { op = |x| x + 1; panic("cleanup"); println(op(99)); }
    }
    println(op(1));
}
"#;
    let (ok, errors) = compile_with_data_race_check(source);
    assert!(ok, "{errors}");
    let (output, ok) = compile_and_run_with_runtime_env(
        source,
        &[
            ("WILLOW_WORKERS", "4"),
            ("WILLOW_TASK_BUDGET", "1"),
            ("WILLOW_GC_STRESS", "relocate"),
        ],
        std::time::Duration::from_secs(30),
    );
    assert!(ok, "{output}");
    assert_eq!(output.trim(), "2");
}

#[test]
fn async_retention_exceptional_cleanup_cli() {
    for operation in [
        "fail();",
        "println(values[zero]);",
        "println(1 / zero);",
        "values[zero] = 2;",
    ] {
        for overwrite_first in [false, true] {
            let cleanup = if overwrite_first {
                format!("op = |x| x + 1; {operation}")
            } else {
                format!("{operation} op = |x| x + 1;")
            };
            let source = format!(
                "fn fail() {{ panic(\"stop\"); }} fn main() {{ let zero = 0; let mut values = [1]; let mut op: fn(i64) -> i64 = |x| x; defer {{ println(op(1)); }} defer {{ {cleanup} }} sleep(0); }}"
            );
            let source = source.replace("fn main() {", "fn main() { defer { recover(); }");
            let expected = if overwrite_first
                || operation == "println(values[zero]);"
                || operation == "values[zero] = 2;"
            {
                "2"
            } else {
                "1"
            };
            let expected = if operation == "println(values[zero]);" {
                format!("1\n{expected}")
            } else {
                expected.to_string()
            };
            assert_same_task_retention(&source, &expected);
        }
    }
}

#[test]
fn async_retention_exceptional_cleanup_overwrite_run() {
    let source = r#"
fn fail() { panic("cleanup"); }
fn main() {
    let mut op: fn(i64) -> i64 = |x| x;
    defer { recover(); }
    defer { println(op(1)); }
    defer { op = |x| x + 1; fail(); }
    sleep(0);
}
"#;
    let (ok, errors) = compile_with_data_race_check(source);
    assert!(ok, "{errors}");
    let (output, ok) = compile_and_run_with_runtime_env(
        source,
        &[
            ("WILLOW_WORKERS", "4"),
            ("WILLOW_TASK_BUDGET", "1"),
            ("WILLOW_GC_STRESS", "relocate"),
        ],
        std::time::Duration::from_secs(30),
    );
    assert!(ok, "{output}");
    assert_eq!(output.trim(), "2");
}

#[test]
fn async_retention_cancelled_select_commit() {
    let source = r#"
fn slow() -> i64 { let gate = Channel<i64>::new(); gate.recv(); return 1; }
fn main() {
    let t = spawn slow();
    t.cancel();
    // `is_cancelled` reports only the request; `select` sees `t` ready once a
    // worker has finalized it. Awaiting it first blocks until then.
    if true {
        defer { recover(); }
        t.join();
    }
    let mut op: fn(i64) -> i64 = |x| x;
    sleep(0);
    if true {
        defer { recover(); }
        // OVERWRITE
        select {
            let value = t.join() => { op = |x| x + value; }
            default => { op = |x| x + 2; }
        }
    }
    println(op(1));
}
"#;
    assert_same_task_retention(source, "1");
    let positive = source.replace("// OVERWRITE", "op = |x| x + 1;");
    let (ok, errors) = compile_with_data_race_check(&positive);
    assert!(ok, "{errors}");
    let (output, ok) = compile_and_run_with_runtime_env(
        &positive,
        &[
            ("WILLOW_WORKERS", "4"),
            ("WILLOW_TASK_BUDGET", "1"),
            ("WILLOW_GC_STRESS", "relocate"),
        ],
        std::time::Duration::from_secs(30),
    );
    assert!(ok, "{output}");
    assert_eq!(output.trim(), "2");
}

// Retention stays in the same logical task even when its continuation moves
// between workers. Run the original observations under relocation/preemption;
// separately assert the E2402 boundary on the same values when published.
fn assert_same_task_retention(source: &str, expected: &str) {
    let (ok, errors) = compile_with_data_race_check(source);
    assert!(ok, "{source}\n{errors}");
    let (out, ok) = compile_and_run_with_runtime_env(
        source,
        &[
            ("WILLOW_WORKERS", "4"),
            ("WILLOW_TASK_BUDGET", "1"),
            ("WILLOW_GC_STRESS", "relocate"),
        ],
        std::time::Duration::from_secs(30),
    );
    assert!(ok, "{source}\n{out}");
    assert_eq!(out.trim(), expected, "{source}");
}
fn assert_spawn_rejected(source: &str) {
    let (ok, errors) = compile_with_data_race_check(source);
    assert!(!ok && errors.contains("E2402"), "{source}\n{errors}");
}
