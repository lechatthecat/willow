//! Inline reference-element array stores: bounds check,
//! header-flag barrier filter, and no per-store root or panic bracket.

use super::support::*;
use std::time::Duration;

const EXAMPLE_OUTPUT: &str = "33\n200\n2101\nleft-right\n36\n9\n5\n8\n42\n12\n79990\ncaught\n";

#[test]
fn array_reference_store_example_in_debug_release_and_gc_stress() {
    let source = include_str!("../../tests/regressions/array_reference_store.wi");
    for (out, ok) in [
        compile_and_run(source),
        compile_and_run_release(source),
        compile_and_run_gc_stress(source),
        compile_and_run_gc_stress_mode(source, "minor"),
    ] {
        assert!(ok, "{out}");
        assert_eq!(out, EXAMPLE_OUTPUT);
    }
}

#[test]
fn array_reference_store_example_passes_barrier_verification() {
    let source = include_str!("../../tests/regressions/array_reference_store.wi");
    for env in [
        &[("WILLOW_GC_VERIFY_BARRIER", "1")][..],
        &[
            ("WILLOW_GC_VERIFY_BARRIER", "1"),
            ("WILLOW_GC_STRESS", "minor"),
        ][..],
    ] {
        let (out, ok) = compile_and_run_with_runtime_env(source, env, Duration::from_secs(60));
        assert!(ok, "{out}");
        assert_eq!(out, EXAMPLE_OUTPUT);
    }
}

const CARD_EXAMPLE_OUTPUT: &str = "true\ntrue\n-4030\ntrue\n-4000\n9096\n8383500\n8033426\n";

#[test]
fn array_card_inline_hits_count_cards_and_invalidate_after_minor() {
    for slots in [64, 128, 512, 4096] {
        let source = format!(
            r#"
import std::collections::Array;
class Node {{ pub value: i64; }}
fn main() {{
    let xs: Array<Node> = [];
    let old = new Node(0);
    let mut i = 0;
    while i < 8192 {{ xs.push(old); i = i + 1; }}
    gc_collect();
    let mut round = 0;
    while round < 3 {{
        let child = new Node(42);
        i = 0;
        while i < {slots} {{ xs[i] = child; i = i + 1; }}
        gc_minor_collect();
        println(xs[{slots} - 1].value);
        round = round + 1;
    }}
}}
"#
        );
        let trace = std::env::temp_dir().join(format!(
            "willow-card-proof-{}-{slots}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&trace);
        let (out, ok) = compile_and_run_with_runtime_env(
            &source,
            &[
                ("WILLOW_GC_TRACE", trace.to_str().unwrap()),
                ("WILLOW_GC_TRACE_VERSION", "3"),
                ("WILLOW_GC_VERIFY_BARRIER", "1"),
            ],
            Duration::from_secs(30),
        );
        assert!(ok, "{out}");
        assert_eq!(out, "42\n42\n42\n", "slots={slots}");
        let records = std::fs::read_to_string(&trace).unwrap();
        std::fs::remove_file(trace).unwrap();
        let counts: Vec<_> = records
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|record| record["event"] == "gc_verification")
            .map(|record| {
                assert_eq!(record["barrier_variants_valid"], true);
                record["barrier_variants"]
                    [willow_abi::GcStoreDestination::ArrayElement as usize - 1]
                    .as_u64()
                    .unwrap()
            })
            .collect();
        assert!(counts.len() >= 4, "{records}");
        for pair in counts[counts.len() - 4..].windows(2) {
            assert_eq!(pair[1] - pair[0], slots / 64, "slots={slots}: {counts:?}");
        }
        println!(
            "stores={slots} barrier_calls={} inline_hits={}",
            slots / 64,
            slots - slots / 64
        );
    }
}

#[test]
fn array_card_inline_proofs_distinguish_owners_and_card_boundaries() {
    let source = r#"
import std::collections::Array;
class Node { pub value: i64; }
fn main() {
    let a: Array<Node> = [];
    let b: Array<Node> = [];
    let old = new Node(0);
    let mut i = 0;
    while i < 512 { a.push(old); b.push(old); i = i + 1; }
    gc_collect();
    let child = new Node(42);
    a[63] = child;
    a[64] = child;
    b[64] = child;
    a[65] = child;
    b[65] = child;
    gc_minor_collect();
    println(a[63].value + a[64].value + a[65].value + b[64].value + b[65].value);
}
"#;
    let (out, ok) = compile_and_run_with_runtime_env(
        source,
        &[("WILLOW_GC_VERIFY_BARRIER", "1")],
        Duration::from_secs(30),
    );
    assert!(ok, "{out}");
    assert_eq!(out, "210\n");
}

#[test]
fn array_card_remembering_example_in_debug_release_stress_and_verification() {
    // Large old buffers are remembered per written card: several cards of one
    // buffer add one remembered entry, children survive across minors and
    // growth, and the barrier verifier accepts the recorded cards.
    let source = include_str!("../../tests/regressions/array_card_remembering.wi");
    for (out, ok) in [
        compile_and_run(source),
        compile_and_run_release(source),
        compile_and_run_gc_stress_mode(source, "minor"),
        compile_and_run_with_runtime_env(
            source,
            &[("WILLOW_GC_VERIFY_BARRIER", "1")],
            Duration::from_secs(60),
        ),
        compile_and_run_with_runtime_env(
            source,
            &[
                ("WILLOW_GC_VERIFY_BARRIER", "1"),
                ("WILLOW_GC_STRESS", "minor"),
            ],
            Duration::from_secs(60),
        ),
    ] {
        assert!(ok, "{out}");
        assert_eq!(out, CARD_EXAMPLE_OUTPUT);
    }
}

#[test]
fn array_reference_store_bounds_panic_for_every_reference_kind() {
    let mut source = String::from(
        "import std::collections::Array;\n\
         interface Shape { fn area(self) -> i64; }\n\
         class Square implements Shape { pub side: i64; pub fn area(self) -> i64 { return self.side; } }\n\
         fn main() {\n",
    );
    let mut expected = String::new();
    for (ty, array, value, index) in [
        ("Array<Square>", "[new Square(1)]", "new Square(2)", "-1"),
        ("Array<Square>", "[new Square(1)]", "new Square(2)", "1"),
        ("Array<Square>", "[]", "new Square(2)", "0"),
        ("Array<String>", "[\"a\"]", "\"b\"", "1"),
        ("Array<String>", "[\"a\"]", "\"b\"", "-9223372036854775807"),
        ("Array<Shape>", "[new Square(1)]", "new Square(2)", "5"),
        (
            "Array<Option<Square>>",
            "[Option::None]",
            "Option::Some(new Square(2))",
            "1",
        ),
        ("Array<Array<i64>>", "[[1]]", "[2]", "1"),
    ] {
        source.push_str(&format!(
            r#"
    if true {{
        defer match recover() {{ Some(_) => println("caught"), None => println("missing") }}
        defer println("cleanup");
        let xs: {ty} = {array};
        let i = {index};
        xs[i] = {value};
        println("unreachable");
    }}
"#
        ));
        expected.push_str("cleanup\ncaught\n");
    }
    source.push('}');
    for (out, ok) in [
        compile_and_run(&source),
        compile_and_run_release(&source),
        compile_and_run_gc_stress(&source),
    ] {
        assert!(ok, "{out}");
        assert_eq!(out, expected);
    }
}

#[test]
fn array_reference_store_remembers_old_buffer_and_tenures_child() {
    // The buffer is old. A young store must remember it (flag + set entry);
    // a repeated store into the remembered buffer stays on the inline path
    // and the remembered child survives minor collections until it tenures.
    let source = r#"
import std::collections::Array;
class Node { pub value: i64; }
fn main() {
    let xs: Array<Node> = [new Node(0)];
    gc_minor_collect();
    gc_minor_collect();
    let hits = gc_write_barrier_hits();
    let remembered = gc_remembered_set_size();
    xs[0] = new Node(7);
    println(gc_write_barrier_hits() == hits + 1);
    println(gc_remembered_set_size() == remembered + 1);
    xs[0] = new Node(8);
    println(gc_write_barrier_hits() == hits + 1);
    let mut i = 0;
    while i < 8 {
        gc_minor_collect();
        i = i + 1;
    }
    println(xs[0].value);
    println(gc_remembered_set_size());
    xs[0] = new Node(9);
    println(gc_write_barrier_hits() == hits + 2);
    gc_minor_collect();
    println(xs[0].value);
}
"#;
    for (out, ok) in [
        compile_and_run(source),
        compile_and_run_release(source),
        compile_and_run_with_runtime_env(
            source,
            &[("WILLOW_GC_VERIFY_BARRIER", "1")],
            Duration::from_secs(30),
        ),
    ] {
        assert!(ok, "{out}");
        assert_eq!(out, "true\ntrue\ntrue\n8\n0\ntrue\n9\n");
    }
}

#[test]
fn array_reference_store_old_values_and_deletions_keep_heap_consistent() {
    // Old-to-old stores, deletions through Option::None, and self-aliasing
    // stores all take the inline path outside marking.
    let source = r#"
import std::collections::Array;
class Node { pub value: i64; }
fn main() {
    let keep = new Node(5);
    let xs: Array<Option<Node>> = [Option::Some(new Node(1)), Option::None];
    gc_collect();
    xs[1] = xs[0];
    xs[0] = Option::None;
    xs[0] = Option::Some(keep);
    xs[0] = xs[0];
    gc_minor_collect();
    gc_collect();
    match xs[0] { Some(n) => println(n.value), None => println("none") }
    match xs[1] { Some(n) => println(n.value), None => println("none") }
}
"#;
    for (out, ok) in [
        compile_and_run(source),
        compile_and_run_release(source),
        compile_and_run_with_runtime_env(
            source,
            &[
                ("WILLOW_GC_VERIFY_BARRIER", "1"),
                ("WILLOW_GC_STRESS", "minor"),
            ],
            Duration::from_secs(30),
        ),
    ] {
        assert!(ok, "{out}");
        assert_eq!(out, "5\n1\n");
    }
}

#[test]
fn array_reference_store_during_concurrent_marking_preserves_snapshot() {
    // Workers overwrite and delete elements while main runs major
    // collections, so stores observe an active SATB phase and must call the
    // runtime barrier to log the overwritten values.
    let source = r#"
import std::collections::Array;
class Node { pub value: i64; }
fn churn(seed: i64) -> i64 {
    // A large old buffer exercises a cached card while marking activates.
    let xs: Array<Node> = [];
    let mut fill = 0;
    while fill < 512 { xs.push(new Node(0)); fill = fill + 1; }
    let mut i = 0;
    while i < 20000 {
        let moved = xs[(i + 1) % 4];
        xs[i % 4] = new Node(seed + i);
        xs[(i + 2) % 4] = moved;
        i = i + 1;
    }
    let mut total = 0;
    let mut j = 0;
    while j < 4 {
        total = total + xs[j].value % 1000;
        j = j + 1;
    }
    return total;
}
fn main() {
    let a = spawn churn(0);
    let b = spawn churn(1000000);
    let c = spawn churn(2000000);
    let mut k = 0;
    while k < 20 {
        gc_collect();
        sleep(1);
        k = k + 1;
    }
    let x = a.join();
    let y = b.join();
    let z = c.join();
    println(x == y && y == z);
}
"#;
    for env in [
        &[("WILLOW_WORKERS", "4")][..],
        &[("WILLOW_WORKERS", "4"), ("WILLOW_GC_VERIFY_BARRIER", "1")][..],
        &[("WILLOW_WORKERS", "4"), ("WILLOW_TASK_BUDGET", "1")][..],
    ] {
        let (out, ok) = compile_and_run_with_runtime_env(source, env, Duration::from_secs(60));
        assert!(ok, "{out}");
        assert_eq!(out, "true\n");
    }
}

#[test]
fn array_reference_store_sites_match_scalar_store_runtime_calls() {
    // Count relocation targets and inline context reads (the per-site
    // mark-phase byte load through the pinned context's gate cell) for 1/8/32
    // store sites of `Array<i64>` and `Array<Node>`. The reference store must add exactly the per-site calls
    // of the i64 store (its cold `willow_array_set` slow path) plus one cold
    // barrier call and two mark-phase loads (the hot filter's, and the cold
    // re-read after publishing a private value): no extra root pair and no
    // hot panic-depth bracket. The loaded array temporaries of successive sites
    // share one reused entry root slot, so roots stay flat.
    // Scalar stores form one GC-free run, so their array temporaries need no
    // root at all.
    const TRACKED: [&str; 6] = [
        "root_push",
        "root_pop",
        "inline_panic_depth",
        "willow_array_set",
        "willow_gc_array_write_barrier",
        "inline_mark_phase",
    ];
    let counts = |element: &str, array: &str, value: &str, sites: usize| {
        let source = format!(
            "import std::collections::Array; class Node {{ pub v: i64; }} \
             fn work(xs: &mut Array<{element}>, n: {element}, i: i64) {{ {} }} \
             fn main() {{ let mut xs = {array}; work(&mut xs, {value}, 0); }}",
            "xs[i] = n;".repeat(sites),
        );
        let names: Vec<_> = compile_and_collect_operation_events(&source, true)
            .into_iter()
            .map(|(_, name)| name)
            .collect();
        TRACKED.map(|target| names.iter().filter(|name| *name == target).count())
    };
    let scalar = [1, 8, 32].map(|sites| counts("i64", "[1]", "2", sites));
    let reference = [1, 8, 32].map(|sites| counts("Node", "[new Node(1)]", "new Node(2)", sites));
    for sites in 1..3 {
        let per_site =
            |rows: &[[usize; 6]; 3], column: usize| rows[sites][column] - rows[0][column];
        for (column, target) in TRACKED.iter().enumerate().take(4).skip(1) {
            assert_eq!(
                per_site(&reference, column),
                per_site(&scalar, column),
                "{target}: scalar={scalar:?} reference={reference:?}"
            );
        }
        assert_eq!(
            per_site(&reference, 1),
            0,
            "per-store pop_roots: {reference:?}"
        );
        let added = [1, 8, 32][sites] - 1;
        assert_eq!(per_site(&scalar, 0), 0, "scalar store roots: {scalar:?}");
        assert_eq!(
            per_site(&reference, 0),
            0,
            "reused store roots: {reference:?}"
        );
        assert_eq!(per_site(&reference, 4), added, "{reference:?}");
        assert_eq!(per_site(&reference, 5), 2 * added, "{reference:?}");
    }
    assert_eq!(scalar[0][5], 0, "scalar stores never read the mark phase");
}
