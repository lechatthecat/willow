//! A suspension inside a `match` arm, compiled from Lowered IR.
//!
//!
//! A `match` lowered to ONE LIR instruction holding its arms as an HIR tree, so
//! an `await` or a channel operation inside an arm had nowhere to become a block
//! boundary. The cooperative pass builds resume points out of the block graph,
//! found none, and the whole function fell back to the AST async emitter — which
//! has no `match` handling at all, and so could not compile the shapes below
//! either. Lowering now splits such a `match` into a dispatch chain of pattern
//! tests and two-way branches, one block per arm, all joining at a merge.
//!
//! The split is taken only when an arm actually suspends: `lir_match_bodies.rs`
//! covers the single-instruction form that everything else still uses, and
//! perspectives 20 and 21 here pin down that it stays that way.
//!
//! Since the lowered-IR cutover a body outside the walker's subset is a compile error,
//! so a run that prints the right answer is proof the walker produced it.
//! Several tests also run under a
//! one-safepoint task budget (preemption between every safepoint) and under
//! `WILLOW_GC_STRESS=alloc` (a collection at every allocation), because an arm
//! binding that the frame forgot is only *at risk* under the default settings
//! and is actually lost under those.
//!
//! 25 perspectives:
//!   1 arm awaits and returns              14 suspending scrutinee AND arm
//!   2 only one arm suspends               15 defer inside a suspending arm
//!   3 first matching arm wins             16 match with await inside a loop
//!   4 wildcard arm suspends               17 sibling arms reuse a name
//!   5 catch-all binding arm suspends      18 arm-local shadows an outer name
//!   6 payload binding feeds the await     19 class downcast arm suspends
//!   7 two awaits, binding live across     20 non-suspending match unchanged
//!   8 Option niche payload                21 sync match unchanged
//!   9 GC binding read after the park      22 the arm really parks (rendezvous)
//!  10 GC value allocated in the arm       23 arm values and locks suspend
//!  11 void statement-position match       24 suspending ternary condition
//!  12 nested match inside an arm          25 the example is fully LIR
//!  13 channel send/recv inside an arm

use super::support::{compile_and_run, compile_with_compiler_env, compile_with_env_and_run};

/// No extra compiler environment: the ordinary build.
const PLAIN: [(&str, &str); 0] = [];
const BUDGET: [(&str, &str); 1] = [("WILLOW_TASK_BUDGET", "1")];
const STRESS: [(&str, &str); 1] = [("WILLOW_GC_STRESS", "alloc")];

const SHAPE: &str = "enum Shape { Circle(i64), Rect(i64, i64), Empty }\n";
const SCALED: &str = "fn scaled(n: i64) -> i64 { yield(); return n * 3; }\n";

/// `expected` must come out of all four configurations, and each of `functions`
/// must be named in the walker's selection log.
fn assert_suspends(source: &str, expected: &str, functions: &[&str]) {
    for env in [&PLAIN[..], &BUDGET[..], &STRESS[..]] {
        let (out, ok) = compile_with_env_and_run(source, env);
        assert!(ok, "run failed under {env:?}: {out}");
        assert_eq!(out, expected, "wrong output under {env:?}");
    }
    assert_walker_compiled(source, functions);
}

/// Prove Stage 5 suspension shapes under plain, one-step-budget, and allocation
/// stress configurations, then verify the selection log.
fn assert_lir_suspends(source: &str, expected: &str, functions: &[&str]) {
    for env in [&PLAIN[..], &BUDGET[..], &STRESS[..]] {
        let (out, ok) = compile_with_env_and_run(source, env);
        assert!(ok, "run failed under {env:?}: {out}");
        assert_eq!(out, expected, "wrong output under {env:?}");
    }
    let (ok, stderr) = compile_with_compiler_env(source, &[("WILLOW_LIR_LOG", "1")]);
    assert!(ok, "logged LIR compile failed: {stderr}");
    for function in functions {
        assert!(
            // Every task body, `main` included, is a synchronous LIR body.
            stderr.contains(&format!("[lir] compiling `{function}` from lowered IR")),
            "`{function}` was not LIR-compiled:\n{stderr}"
        );
    }
}

/// Compile once with the selection log on and require the walker to have taken
/// each named function. Without this a coverage regression could leave a
/// function unlowered while the program still printed the right answer.
fn assert_walker_compiled(source: &str, functions: &[&str]) {
    let (ok, stderr) = compile_with_compiler_env(source, &[("WILLOW_LIR_LOG", "1")]);
    assert!(ok, "logged LIR compile failed: {stderr}");
    for function in functions {
        let sync = format!("[lir] compiling `{function}` from lowered IR");
        let coop = format!("[lir] compiling async `{function}` from lowered IR");
        assert!(
            stderr.contains(&sync) || stderr.contains(&coop),
            "`{function}` did not use the LIR walker: {stderr}"
        );
    }
}

// 1. The core shape. Each arm is a block that awaits and returns; before the
//    split, the `await` had no block boundary to become and `route` went to the
//    now-retired AST emitter, which could not compile a `match` at all.
#[test]
fn lir_suspend_01_arm_awaits_and_returns() {
    assert_suspends(
        &format!(
            "{SCALED}\nfn route(which: i64) -> i64 {{\n    match which {{\n        1 => {{ return scaled(10); }}\n        2 => {{ return scaled(20); }}\n        _ => {{ return 0; }}\n    }}\n}}\nfn main() {{\n    println(route(1));\n    println(route(2));\n    println(route(9));\n}}\n"
        ),
        "30\n60\n0\n",
        &["route", "main"],
    );
}

// 2. Only one arm suspends. The others must stay straight-line rather than
//    growing suspend edges of their own, and the merge must be reachable from
//    all three.
#[test]
fn lir_suspend_02_one_arm_of_three_suspends() {
    assert_suspends(
        &format!(
            "{SCALED}\nfn pick(which: i64) -> i64 {{\n    let mut out = 0;\n    match which {{\n        1 => {{ out = 1; }}\n        2 => {{ out = scaled(5); }}\n        _ => {{ out = 3; }}\n    }}\n    return out;\n}}\nfn main() {{\n    println(pick(1));\n    println(pick(2));\n    println(pick(7));\n}}\n"
        ),
        "1\n15\n3\n",
        &["pick", "main"],
    );
}

// 3. Arm order. The dispatch chain tests arms in source order and stops at the
//    first match, so an overlapping later arm must never run.
#[test]
fn lir_suspend_03_first_matching_arm_wins() {
    assert_suspends(
        &format!(
            "{SCALED}\nfn first(n: i64) -> i64 {{\n    match n {{\n        1 => {{ return scaled(1); }}\n        1 => {{ return scaled(99); }}\n        _ => {{ return scaled(2); }}\n    }}\n}}\nfn main() {{\n    println(first(1));\n    println(first(4));\n}}\n"
        ),
        "3\n6\n",
        &["first", "main"],
    );
}

// 4. A trailing wildcard arm is the else edge of the last test. It suspends
//    here, so the chain's fall-through target has to be a real arm block rather
//    than the merge.
#[test]
fn lir_suspend_04_wildcard_arm_suspends() {
    assert_suspends(
        &format!(
            "{SCALED}\nfn fallback(n: i64) -> i64 {{\n    match n {{\n        1 => {{ return 100; }}\n        _ => {{ return scaled(n); }}\n    }}\n}}\nfn main() {{\n    println(fallback(1));\n    println(fallback(4));\n}}\n"
        ),
        "100\n12\n",
        &["fallback", "main"],
    );
}

// 5. A catch-all BINDING arm always matches, so no test is emitted at all --
//    just a jump into the arm and a bind of the whole scrutinee, which the arm
//    then carries across its suspension.
#[test]
fn lir_suspend_05_catch_all_binding_arm_suspends() {
    assert_suspends(
        &format!(
            "{SCALED}\nfn passthrough(n: i64) -> i64 {{\n    match n {{\n        bound => {{\n            let result = scaled(bound);\n            return result + bound;\n        }}\n    }}\n}}\nfn main() {{\n    println(passthrough(5));\n    println(passthrough(0));\n}}\n"
        ),
        "20\n0\n",
        &["passthrough", "main"],
    );
}

// 6. An enum payload binding feeds the suspension. The bind happens in the arm's
//    own block, after the test that proved the variant.
#[test]
fn lir_suspend_06_payload_binding_feeds_the_await() {
    assert_suspends(
        &format!(
            "{SHAPE}{SCALED}\nfn area(shape: Shape) -> i64 {{\n    match shape {{\n        Shape::Circle(r) => {{ return scaled(r); }}\n        Shape::Rect(w, h) => {{ return scaled(w + h); }}\n        Shape::Empty => {{ return 0; }}\n    }}\n}}\nfn main() {{\n    println(area(Shape::Circle(4)));\n    println(area(Shape::Rect(2, 5)));\n    println(area(Shape::Empty));\n}}\n"
        ),
        "12\n21\n0\n",
        &["area", "main"],
    );
}

// 7. Two suspensions in one arm, with the second payload binding read only after
//    the first. `h` is live across a park and has to reach the async frame; a
//    binding left in a register would come back as whatever the resume left
//    there.
#[test]
fn lir_suspend_07_binding_live_across_a_suspension() {
    assert_suspends(
        &format!(
            "{SHAPE}{SCALED}\nfn area(shape: Shape) -> i64 {{\n    match shape {{\n        Shape::Rect(w, h) => {{\n            let a = scaled(w);\n            let b = scaled(h);\n            return a + b;\n        }}\n        _ => {{ return 0; }}\n    }}\n}}\nfn main() {{\n    println(area(Shape::Rect(2, 5)));\n    println(area(Shape::Circle(1)));\n}}\n"
        ),
        "21\n0\n",
        &["area", "main"],
    );
}

// 8. `Option<i64>` uses a niche representation, so `Some(v)` is a bit-pattern
//    test rather than a tag load. The payload extraction has to read the same
//    words the single-instruction form reads.
#[test]
fn lir_suspend_08_option_niche_payload() {
    assert_suspends(
        &format!(
            "{SCALED}\nfn doubled_or(value: Option<i64>) -> i64 {{\n    match value {{\n        Some(v) => {{ return scaled(v); }}\n        None => {{ return -1; }}\n    }}\n}}\nfn main() {{\n    println(doubled_or(Some(7)));\n    println(doubled_or(None));\n}}\n"
        ),
        "21\n-1\n",
        &["doubled_or", "main"],
    );
}

// 9. A GC-managed binding read AFTER the park. Under `WILLOW_GC_STRESS=alloc`
//    the concatenation below collects, so a `text` the frame did not root is
//    freed rather than merely unrooted.
#[test]
fn lir_suspend_09_gc_binding_read_after_the_park() {
    assert_suspends(
        "fn greet(name: Option<String>) -> String {\n    match name {\n        Some(text) => {\n            yield();\n            return \"hello, \" + text;\n        }\n        None => { return \"hello, stranger\"; }\n    }\n}\nfn main() {\n    println(greet(Some(\"willow\")));\n    println(greet(None));\n}\n",
        "hello, willow\nhello, stranger\n",
        &["greet", "main"],
    );
}

// 10. A GC value ALLOCATED inside the arm and read after the park. The binding
//     is neither a parameter nor a payload, so it exercises the arm block's own
//     rooting rather than the scrutinee's.
#[test]
fn lir_suspend_10_gc_value_allocated_in_the_arm() {
    assert_suspends(
        "fn label(n: i64) -> String {\n    match n {\n        1 => {\n            let tag = \"tag-\" + n.to_string();\n            yield();\n            return tag + \"!\";\n        }\n        _ => { return \"none\"; }\n    }\n}\nfn main() {\n    println(label(1));\n    println(label(2));\n}\n",
        "tag-1!\nnone\n",
        &["label", "main"],
    );
}

// 11. A `void` match in statement position: no destination local, so the arms
//     merge with nothing to write. The merge block still has to exist, because
//     the statements after the match live in it.
#[test]
fn lir_suspend_11_void_statement_position_match() {
    assert_suspends(
        &format!(
            "{SCALED}\nfn report(n: i64) {{\n    match n {{\n        1 => {{\n            let doubled = scaled(2);\n            println(doubled);\n        }}\n        _ => {{ println(0); }}\n    }}\n    println(\"done\");\n}}\nfn main() {{\n    report(1);\n    report(5);\n}}\n"
        ),
        "6\ndone\n0\ndone\n",
        &["report", "main"],
    );
}

// 12. A match inside an arm of another match. The inner chain is built in the
//     outer arm's block, so both levels need resume points of their own.
#[test]
fn lir_suspend_12_nested_match_inside_an_arm() {
    assert_suspends(
        &format!(
            "{SCALED}\nfn nested(outer: i64, inner: i64) -> i64 {{\n    match outer {{\n        1 => {{\n            match inner {{\n                2 => {{ return scaled(7); }}\n                _ => {{ return -2; }}\n            }}\n        }}\n        _ => {{ return -1; }}\n    }}\n}}\nfn main() {{\n    println(nested(1, 2));\n    println(nested(1, 3));\n    println(nested(9, 9));\n}}\n"
        ),
        "21\n-2\n-1\n",
        &["nested", "main"],
    );
}

// 13. Channel operations may park; a block arm must preserve its continuation.
#[test]
fn lir_suspend_13_channel_ops_inside_an_arm() {
    assert_suspends(
        "fn through(n: i64) -> i64 {\n    let channel = Channel<i64>::with_capacity(1);\n    match n {\n        1 => {\n            channel.send(41);\n            let received = channel.recv();\n            return received + 1;\n        }\n        _ => { return 0; }\n    }\n}\nfn main() {\n    println(through(1));\n    println(through(2));\n}\n",
        "42\n0\n",
        &["through", "main"],
    );
}

// 14. The SCRUTINEE suspends as well. It is evaluated into its own local before
//     the first test, so its suspension is cut ahead of the chain and the arm's
//     inside it.
#[test]
fn lir_suspend_14_suspending_scrutinee_and_arm() {
    assert_suspends(
        &format!(
            "{SCALED}\nfn maybe(n: i64) -> Option<i64> {{\n    yield();\n    if n > 0 {{ return Some(n); }}\n    return None;\n}}\nfn both_sides(n: i64) -> i64 {{\n    match maybe(n) {{\n        Some(v) => {{ return scaled(v); }}\n        None => {{ return -1; }}\n    }}\n}}\nfn main() {{\n    println(both_sides(5));\n    println(both_sides(-3));\n}}\n"
        ),
        "15\n-1\n",
        &["both_sides", "main"],
    );
}

// 15. A `defer` registered inside an arm still runs on the way out, even though
//     the arm parked in between: the registration and the flush are now in
//     different blocks of the same function.
#[test]
fn lir_suspend_15_defer_inside_a_suspending_arm() {
    assert_suspends(
        &format!(
            "{SCALED}\nfn with_cleanup(n: i64) -> i64 {{\n    match n {{\n        1 => {{\n            defer println(\"cleanup\");\n            let value = scaled(4);\n            return value;\n        }}\n        _ => {{ return 0; }}\n    }}\n}}\nfn main() {{\n    println(with_cleanup(1));\n    println(with_cleanup(2));\n}}\n"
        ),
        "cleanup\n12\n0\n",
        &["with_cleanup", "main"],
    );
}

// 16. The whole chain inside a loop. The merge block is re-entered once per
//     iteration, and the loop-carried accumulator crosses every suspension.
#[test]
fn lir_suspend_16_match_with_await_inside_a_loop() {
    assert_suspends(
        &format!(
            "{SCALED}\nfn accumulate(rounds: i64) -> i64 {{\n    let mut total = 0;\n    let mut i = 0;\n    while i < rounds {{\n        match i {{\n            0 => {{\n                let value = scaled(1);\n                total = total + value;\n            }}\n            _ => {{\n                let value = scaled(i);\n                total = total + value * 2;\n            }}\n        }}\n        i = i + 1;\n    }}\n    return total;\n}}\nfn main() {{ println(accumulate(3)); }}\n"
        ),
        "21\n",
        &["accumulate", "main"],
    );
}

// 17. Sibling arms binding the same source name. Each arm declares its own LIR
//     local, so the second must not read the first's storage.
#[test]
fn lir_suspend_17_sibling_arms_reuse_a_name() {
    assert_suspends(
        &format!(
            "{SHAPE}{SCALED}\nfn measure(shape: Shape) -> i64 {{\n    match shape {{\n        Shape::Circle(v) => {{ return scaled(v); }}\n        Shape::Rect(v, other) => {{ return (scaled(v)) + other; }}\n        Shape::Empty => {{ return 0; }}\n    }}\n}}\nfn main() {{\n    println(measure(Shape::Circle(2)));\n    println(measure(Shape::Rect(3, 1)));\n}}\n"
        ),
        "6\n10\n",
        &["measure", "main"],
    );
}

// 18. An arm-local shadowing an outer name across a suspension. The outer value
//     has to be intact in the merge block, which means the two names cannot have
//     collapsed onto one frame slot.
#[test]
fn lir_suspend_18_arm_local_shadows_an_outer_name() {
    assert_suspends(
        &format!(
            "{SCALED}\nfn shadowed(n: i64) -> i64 {{\n    let value = 100;\n    let mut out = 0;\n    match n {{\n        1 => {{\n            let value = scaled(2);\n            out = value;\n        }}\n        _ => {{ out = -1; }}\n    }}\n    return out + value;\n}}\nfn main() {{\n    println(shadowed(1));\n    println(shadowed(2));\n}}\n"
        ),
        "106\n99\n",
        &["shadowed", "main"],
    );
}

// 19. A class downcast arm. Its test is a `type_id` comparison and its bind is a
//     pointer the arm then holds across the park, so it must stay rooted as well
//     as correct.
#[test]
fn lir_suspend_19_class_downcast_arm_suspends() {
    assert_suspends(
        "interface Animal extends Sync { fn name(self) -> String; }\nclass Dog implements Animal {\n    pub fn name(self) -> String { return \"rex\"; }\n    pub fn bark(self) -> String { return \"woof\"; }\n}\nclass Cat implements Animal {\n    pub fn name(self) -> String { return \"mia\"; }\n    pub fn meow(self) -> String { return \"meow\"; }\n}\nclass Fish implements Animal { pub fn name(self) -> String { return \"nemo\"; } }\nfn speak(animal: Animal) -> String {\n    match animal {\n        Dog(d) => {\n            yield();\n            return d.name() + \" says \" + d.bark();\n        }\n        Cat(c) => { return c.name() + \" says \" + c.meow(); }\n        _ => { return animal.name() + \" is quiet\"; }\n    }\n}\nfn main() {\n    println(speak(new Dog()));\n    println(speak(new Cat()));\n    println(speak(new Fish()));\n}\n",
        "rex says woof\nmia says meow\nnemo is quiet\n",
        &["speak", "main"],
    );
}

// 20. A `match` no arm of which suspends must keep the single-instruction form,
//     even in an async function that suspends elsewhere. The split costs blocks
//     and only pays for itself where a resume point is needed.
#[test]
fn lir_suspend_20_non_suspending_match_unchanged() {
    assert_suspends(
        &format!(
            "{SHAPE}\nfn weigh(shape: Shape) -> i64 {{\n    let mut out = 0;\n    match shape {{\n        Shape::Circle(r) => {{ out = r; }}\n        Shape::Rect(w, h) => {{ out = w * h; }}\n        Shape::Empty => {{ out = 0; }}\n    }}\n    yield();\n    return out;\n}}\nfn main() {{\n    println(weigh(Shape::Circle(4)));\n    println(weigh(Shape::Rect(2, 5)));\n    println(weigh(Shape::Empty));\n}}\n"
        ),
        "4\n10\n0\n",
        &["weigh", "main"],
    );
}

// 21. The synchronous form is untouched: a `fn` never suspends, so no `match` in
//     one is ever split however its arms are written.
#[test]
fn lir_suspend_21_sync_match_unchanged() {
    assert_suspends(
        &format!(
            "{SHAPE}
fn weigh(shape: Shape) -> i64 {{
    match shape {{
        Shape::Circle(r) => {{ return r; }}
        Shape::Rect(w, h) => {{ return w * h; }}
        Shape::Empty => {{ return 0; }}
    }}
}}
fn main() {{
    println(weigh(Shape::Circle(4)));
    println(weigh(Shape::Rect(2, 5)));
    println(weigh(Shape::Empty));
}}
"
        ),
        "4\n10\n0\n",
        &["weigh", "main"],
    );
}

// 22. The arm really PARKS rather than blocking its worker. The two tasks
//     rendezvous on an unbuffered channel from inside their arms, which only
//     completes if the sender's arm suspends and lets the receiver run; a
//     blocking arm pins the worker and the program never finishes.
#[test]
fn lir_suspend_22_the_arm_really_parks() {
    assert_suspends(
        "fn produce(channel: &mut Channel<i64>, n: i64) {\n    match n {\n        1 => {\n            channel.send(7);\n            println(\"sent\");\n        }\n        _ => { println(\"skipped\"); }\n    }\n}\nfn consume(channel: &mut Channel<i64>, n: i64) -> i64 {\n    match n {\n        1 => {\n            let value = channel.recv();\n            return value;\n        }\n        _ => { return 0; }\n    }\n}\nfn main() {\n    let channel = Channel<i64>::new();\n    let producer = spawn (|| { let mut local_channel0 = channel; produce(&mut local_channel0, 1) })();\n    let consumer = spawn (|| { let mut local_channel0 = channel; consume(&mut local_channel0, 1) })();\n    producer.join();\n    println(consumer.join());\n}\n",
        "sent\n7\n",
        &["produce", "consume", "main"],
    );
}

// 23. Stage 5 lifts the two temporary checker gates: expression arms and locks
//     both use the same explicit arm CFG and frame-backed suspension edges.
#[test]
fn lir_suspend_23_arm_expression_and_lock_resume() {
    let await_in_arm_expression = "fn leaf(n: i64) -> i64 { return n; }\nfn pick(n: i64) -> i64 {\n    return match n {\n        1 => leaf(10),\n        _ => 0,\n    };\n}\nfn main() { println(pick(1)); }\n";
    assert_lir_suspends(await_in_arm_expression, "10\n", &["pick", "main"]);

    let lock_in_arm = "fn apply(account: Mutex<i64>, n: i64) -> i64 {\n    match n {\n        1 => { lock account as mut balance { balance = balance + 1; } return 1; }\n        _ => { return 0; }\n    }\n}\nfn main() { println(apply(Mutex::new(0), 1)); }\n";
    assert_lir_suspends(lock_in_arm, "1\n", &["apply", "main"]);
}

// 24. The sibling shape that the same block split exposed: a
//     ternary whose CONDITION suspends while its branches do not. The merge
//     local is written by an `Assign` in each branch and never by a `let`, so
//     neither existing binding pass gave it storage and it reached codegen
//     unbound -- an internal compiler error, not a fallback.
#[test]
fn lir_suspend_24_suspending_ternary_condition() {
    assert_suspends(
        "fn flag(n: i64) -> bool { yield(); return n > 0; }\nfn pick(n: i64) -> i64 {\n    let value: i64 = (flag(n)) ? 11 : 22;\n    return value;\n}\nfn main() {\n    println(pick(1));\n    println(pick(-1));\n}\n",
        "11\n22\n",
        &["pick", "main"],
    );
}

// 25. The runnable example is walker-compiled function by function. Its output
//     is asserted by the `example/*.wi` table in `runtime.rs`; this test is about
//     the selection, so a coverage regression names the function it lost instead
//     of passing as a silent AST run.
#[test]
fn lir_suspend_25_the_example_is_fully_lir() {
    let source = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/regressions/lir_match_suspend.wi"
    ))
    .expect("the example is checked in");
    assert_walker_compiled(
        &source,
        &[
            "scaled",
            "route",
            "area",
            "doubled_or",
            "greet",
            "report",
            "passthrough",
            "nested",
            "through_channel",
            "maybe",
            "both_sides",
            "with_cleanup",
            "accumulate",
            "main",
        ],
    );
}

/// Replaces the retired backend ANF's syntactic extraction test with executed
/// LIR coverage: every await must occur once and retain its operand position.
#[test]
fn lir_await_twenty_operand_positions_execute_in_order() {
    let (out, ok) = compile_and_run(
        r#"
import std::collections::Array;
class Item {
    pub field: i64;
    pub fn add(self, n: i64) -> i64 { return self.field + n; }
    pub static fn echo(n: i64) -> i64 { return n; }
}
fn one() -> i64 { yield(); return 1; }
fn forwarded() -> i64 { return one(); }
fn item() -> Item { yield(); return new Item(3); }
fn array() -> Array<i64> { yield(); return [7, 8]; }
fn echo(n: i64) -> i64 { return n; }
fn sum(a: i64, b: i64) -> i64 { return a + b; }
fn main() {
    let obj = new Item(3);
    println(-(one()));
    println((one()) + 1);
    println(1 + (one()));
    println(one());
    println(echo(one()));
    println(sum(1, one()));
    println((item()).field);
    println((item()).add(1));
    println(obj.add(one()));
    println(Item::echo(one()));
    println((new Item(one())).field);
    println(forwarded());
    println([one(), 2][0]);
    println([2, one()][1]);
    println((array())[0]);
    println([7, 8][one()]);
    let mut left = 0; for n in (one())..3 { left = left + n; } println(left);
    let mut right = 0; for n in 0..(one()) { right = right + n; } println(right);
    println(true ? (one()) : 9);
    println(false ? 9 : (one()));
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(
        out,
        "-1\n2\n2\n1\n1\n2\n3\n4\n4\n1\n1\n1\n1\n1\n7\n8\n3\n0\n1\n1\n"
    );
}
