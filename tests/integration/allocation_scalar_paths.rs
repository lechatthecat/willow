//! Allocation loops retain precise roots, scalar widths, and poll debt.
use super::support::*;
use std::time::Duration;

#[test]
fn allocation_scalar_paths_all_storage_widths() {
    for (ty, value, expected) in [
        ("i8", "-127", "-127"),
        ("i16", "-30000", "-30000"),
        ("i32", "-70000", "-70000"),
        ("i64", "-5000000000", "-5000000000"),
        ("u8", "255", "255"),
        ("u16", "65535", "65535"),
        ("u32", "4294967295", "4294967295"),
        ("u64", "18446744073709551615", "18446744073709551615"),
        ("f64", "-2.5", "-2.5"),
        ("bool", "true", "true"),
        ("char", "'λ'", "λ"),
    ] {
        let source = format!(
            "import std::collections::Array; fn main() {{ let xs: Array<{ty}> = []; let mut i = 0; while i < 130 {{ xs.push({value}); i = i + 1; }} println(xs.len()); println(xs[0]); println(xs[129]); }}"
        );
        let (out, ok) = compile_and_run_release(&source);
        assert!(ok, "{ty}: {out}");
        assert_eq!(out, format!("130\n{expected}\n{expected}\n"), "{ty}");
    }
}

#[test]
fn allocation_scalar_paths_example_modes_and_relocation() {
    let source = include_str!("../../example/allocation_scalar_paths.wi");
    for (out, ok) in [
        compile_and_run(source),
        compile_and_run_release(source),
        compile_and_run_release_unchecked(source),
    ] {
        assert!(ok, "{out}");
        assert_eq!(out, "8128\n128\n8128\n");
    }
    let project = TestProject::new("allocation_scalar_paths", &[("app.wi", source)]);
    let built = project.compile_with_args("app.wi", &["--release"]);
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    for stress in ["minor", "alloc", "relocate", "scheduler"] {
        let out = project.run_with_env_timeout(
            &[
                ("WILLOW_GC_STRESS", stress),
                ("WILLOW_TASK_BUDGET", "1"),
                ("WILLOW_WORKERS", "2"),
            ],
            Duration::from_secs(60),
        );
        assert!(
            out.status.success(),
            "{stress}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "8128\n128\n8128\n",
            "{stress}"
        );
    }
}

#[test]
fn allocation_scalar_paths_argument_order_and_aliases() {
    let source = r#"
import std::collections::Array;
fn grow(xs: &mut Array<i64>) -> i64 { xs.push(10); gc_minor_collect(); return 20; }
fn main() {
    let xs: Array<i64> = []; let mut alias = xs;
    xs.push(grow(&mut alias)); println(xs.len()); println(xs[0]); println(xs[1]);
    let mut i = 0; while i < 100 { alias.push(i); i = i + 1; }
    println(xs[101]);
}
"#;
    let (out, ok) = compile_and_run_release(source);
    assert!(ok, "{out}");
    assert_eq!(out, "2\n10\n20\n99\n");
}

#[test]
fn allocation_scalar_paths_preserve_live_float_and_integer_registers() {
    let source = r#"
import std::collections::Array;
class Box { pub value: i64; }
fn work(n: i64) -> f64 {
    let xs: Array<Box> = [new Box(0), new Box(1)];
    let mut i = 0; let mut a = 0.5; let mut b = 1.5; let mut c = 2.5;
    let mut d = 3.5; let mut e = 4.5; let mut sum = 0;
    while i < n { xs[i % 2] = new Box(i); sum = sum + xs[i % 2].value;
        a = a + 1.0; b = b + 2.0; c = c + 3.0; d = d + 4.0; e = e + 5.0; i = i + 1; }
    println(sum); return a + b + c + d + e;
}
fn main() { let t = spawn work(200); println(t.join()); }
"#;
    let project = TestProject::new("allocation_registers", &[("app.wi", source)]);
    let built = project.compile_with_args("app.wi", &["--release"]);
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let out = project.run_with_env_timeout(
        &[
            ("WILLOW_GC_STRESS", "alloc,scheduler"),
            ("WILLOW_TASK_BUDGET", "1"),
            ("WILLOW_WORKERS", "2"),
        ],
        Duration::from_secs(60),
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "19900\n3012.5\n");
}

#[test]
fn allocation_array_cache_refreshes_nested_and_object_owners() {
    let source = r#"
import std::collections::Array;
class Box { pub n: i64; }
fn work(n: i64) {
    let nested = [[0], [0]]; let objects = [new Box(0), new Box(0)];
    let mut i = 0; let mut sum = 0;
    while i < n { nested[i % 2] = [i, i + 1]; sum = sum + nested[i % 2][0]; i = i + 1; }
    i = 0;
    while i < n { objects[i % 2] = new Box(i); sum = sum + objects[i % 2].n; i = i + 1; }
    println(sum); println(nested[1][1]); println(objects[1].n);
}
fn main() { let task = spawn work(130); task.join(); }
"#;
    let project = TestProject::new("allocation_array_cache", &[("app.wi", source)]);
    let built = project.compile_with_args("app.wi", &["--release"]);
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    for stress in [
        "",
        "minor",
        "alloc",
        "relocate",
        "scheduler",
        "alloc,scheduler",
    ] {
        let out = project.run_with_env_timeout(
            &[
                ("WILLOW_GC_STRESS", stress),
                ("WILLOW_TASK_BUDGET", "1"),
                ("WILLOW_WORKERS", "2"),
            ],
            Duration::from_secs(60),
        );
        assert!(
            out.status.success(),
            "{stress}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "16770\n130\n129\n",
            "{stress}"
        );
    }
}

#[test]
fn allocation_reference_array_faults_keep_recovery_and_cleanup() {
    let mut source =
        String::from("import std::collections::Array; class Box { pub n: i64; } fn main() {");
    for (array, index) in [("[new Box(1)]", -1), ("[new Box(1)]", 1), ("[]", 0)] {
        source.push_str(&format!(r#"
        if true {{
            defer match recover() {{ Some(info) => println(info.message), None => println("missing") }}
            defer println("cleanup");
            let xs: Array<Box> = {array}; xs[{index}] = new Box(2); println("unreachable");
        }}"#));
    }
    source.push('}');
    let expected = "cleanup\narray index out of bounds: the length is 1 but the index is -1\ncleanup\narray index out of bounds: the length is 1 but the index is 1\ncleanup\narray index out of bounds: the length is 0 but the index is 0\n";
    for (out, ok) in [compile_and_run(&source), compile_and_run_release(&source)] {
        assert!(ok, "{out}");
        assert_eq!(out, expected);
    }
}

#[test]
fn fixed_array_bounds_do_not_transfer_to_changed_indices_or_other_arrays() {
    let source = r#"
import std::collections::Array;
fn changed() {
    let xs: Array<Array<i64>> = [[0]];
    let mut i = 0;
    while i < 2 { let v = xs[0][0]; xs[i + 1] = [v]; i = i + 1; }
}

fn other() {
    let xs: Array<Array<i64>> = [[0]]; let ys: Array<Array<i64>> = [];
    let mut i = 0;
    while i < 2 { let v = xs[0][0]; ys[0] = [v]; i = i + 1; }
}
fn main() {
    if true { defer match recover() { Some(p) => println(p.message), None => println("missing") } changed(); }
    if true { defer match recover() { Some(p) => println(p.message), None => println("missing") } other(); }
}
"#;
    let (out, ok) = compile_and_run_release(source);
    assert!(ok, "{out}");
    assert_eq!(
        out,
        "array index out of bounds: the length is 1 but the index is 1\narray index out of bounds: the length is 0 but the index is 0\n"
    );
}

#[test]
fn allocation_loop_cache_does_not_override_later_scalar_loop_facts() {
    for sites in [1, 4, 16] {
        let source = format!(
            r#"
import std::collections::Array;
fn work(n: i64) {{
    let xs: Array<i64> = [];
    let mut i = 0;
    while i < n {{ xs.push(i); i = i + 1; }}
    let mut sum = 0;
    {}
    println(sum);
}}
fn main() {{ work(130); }}
"#,
            "i = 0; while i < xs.len() { sum = sum + xs[i]; i = i + 1; }".repeat(sites)
        );
        let targets = compile_and_collect_relocation_targets_mode(&source, &[], true);
        let guards = targets
            .iter()
            .filter(|name| name.as_str() == "willow_array_get")
            .count();
        assert_eq!(
            guards, 0,
            "{sites} proven scalar loops acquired redundant bounds faults"
        );
        eprintln!("scalar_loops={sites} redundant_bounds_faults={guards}");
        let (out, ok) = compile_and_run_release(&source);
        assert!(ok, "{out}");
        assert_eq!(out, format!("{}\n", sites * 8385));
    }
}

#[test]
fn allocation_loop_cache_cannot_reuse_replaced_owner_in_outlined_reads() {
    let source = r#"
import std::collections::Array;
fn work(n: i64) {
    let mut xs: Array<i64> = [];
    let mut i = 0;
    while i < n { xs.push(i); i = i + 1; }
    xs = [11, 12, 13, 14, 15];
    gc_minor_collect();
    let mut sum = 0;
    i = 0;
    while i < xs.len() { sum = sum + xs[i]; i = i + 1; }
    println(sum);
}
fn main() { let task = spawn work(130); task.join(); }
"#;
    let project = TestProject::new("allocation_replaced_owner", &[("app.wi", source)]);
    let built = project.compile_with_args("app.wi", &["--release"]);
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    for stress in ["", "relocate", "alloc,scheduler"] {
        for budget in ["1", "256"] {
            let out = project.run_with_env_timeout(
                &[
                    ("WILLOW_GC_STRESS", stress),
                    ("WILLOW_TASK_BUDGET", budget),
                    ("WILLOW_WORKERS", "2"),
                ],
                Duration::from_secs(60),
            );
            assert!(
                out.status.success(),
                "stress={stress} budget={budget}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                "65\n",
                "stress={stress} budget={budget}"
            );
        }
    }
}

#[test]
fn fresh_object_initialization_keeps_reference_barriers_and_relocation() {
    let source = r#"
class Node { pub value: i64; pub next: Option<Node>; }
fn moved(next: Option<Node>) -> Option<Node> { gc_minor_collect(); return next; }
fn work() -> i64 {
    let mut head: Option<Node> = None;
    let mut i = 0;
    while i < 64 {
        head = Some(new Node(i, head));
        i = i + 1;
    }
    head = Some(new Node(64, moved(head)));
    gc_minor_collect();
    let mut sum = 0;
    while head.is_some() { let n = head.unwrap(); sum = sum + n.value; head = n.next; }
    return sum;
}
fn main() { let task = spawn work(); println(task.join()); }
"#;
    let project = TestProject::new("object_initialization", &[("app.wi", source)]);
    let built = project.compile_with_args("app.wi", &["--release"]);
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    for stress in ["", "relocate", "alloc,scheduler", "all"] {
        let out = project.run_with_env_timeout(
            &[
                ("WILLOW_GC_STRESS", stress),
                ("WILLOW_TASK_BUDGET", "1"),
                ("WILLOW_WORKERS", "2"),
            ],
            Duration::from_secs(60),
        );
        assert!(
            out.status.success(),
            "{stress}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), "2080\n", "{stress}");
    }
    for (argument, expected_publication_filter) in [("next", false), ("moved(next)", true)] {
        let source = format!(
            "class Node {{ pub value: i64; pub next: Option<Node>; }} fn moved(n: Option<Node>) -> Option<Node> {{ gc_minor_collect(); return n; }} fn make(next: Option<Node>) -> i64 {{ let node = new Node(7, {argument}); return node.value; }} fn main() {{ println(make(None)); }}"
        );
        let targets = compile_and_collect_relocation_targets_mode(&source, &[], true);
        let expanded = targets
            .iter()
            .filter(|name| name.as_str() == "willow_gc_publish_stored_value")
            .count();
        assert_eq!(
            expanded > 0,
            expected_publication_filter,
            "{argument}: {targets:?}"
        );
        let (out, ok) = compile_and_run_release(&source);
        assert!(ok, "{out}");
        assert_eq!(out, "7\n");
    }
}

#[test]
fn unrolled_scalar_stores_keep_remainder_tails_and_poll_debt() {
    let source = r#"
import std::collections::Array;
fn work(n: i64) -> i64 {
    let xs: Array<i64> = []; let mut i = 0;
    while i < n { xs.push(0); i = i + 1; }
    i = 0;
    while i < xs.len() { xs[i] = i % 7 + 1; i = i + 1; }
    let mut sum = 0; i = 0;
    while i < xs.len() { sum = sum + xs[i]; i = i + 1; }
    return sum;
}
fn all() -> i64 { let mut n = 0; let mut sum = 0;
    while n < 34 { sum = sum + work(n); n = n + 1; } return sum; }
fn main() { let a = spawn all(); let b = spawn all(); println(a.join()); println(b.join()); }
"#;
    let expected: i64 = (0..34)
        .map(|n| (0..n).map(|i| i % 7 + 1).sum::<i64>())
        .sum();
    let project = TestProject::new("scalar_store_tails", &[("app.wi", source)]);
    for args in [
        &["--release"][..],
        &["--release", "--overflow-checks=false"][..],
    ] {
        let built = project.compile_with_args("app.wi", args);
        assert!(
            built.status.success(),
            "{}",
            String::from_utf8_lossy(&built.stderr)
        );
        for budget in ["1", "2", "3", "4", "5", "7", "8", "9", "32"] {
            let out = project.run_with_env_timeout(
                &[
                    ("WILLOW_TASK_BUDGET", budget),
                    ("WILLOW_WORKERS", "2"),
                    ("WILLOW_GC_STRESS", "scheduler,relocate"),
                ],
                Duration::from_secs(60),
            );
            assert!(
                out.status.success(),
                "{budget}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                format!("{expected}\n{expected}\n"),
                "budget={budget}"
            );
        }
    }
}

#[test]
fn proven_nonnegative_reference_indices_keep_faults_and_unknown_signs() {
    let source = r#"
import std::collections::Array;
class Box { pub value: i64; }
fn read(xs: Array<Box>) -> i64 {
    let mut i = 0; let mut sum = 0;
    while i < 3 { sum = sum + xs[i].value; i = i + 1; }
    return sum;
}
fn signed(xs: Array<Box>, i: i64) -> i64 { return xs[i % 7].value; }
fn main() {
    let xs = [new Box(7), new Box(11), new Box(13)];
    println(read(xs));
    if true { defer match recover() { Some(p) => println(p.message), None => println("missing") } println(read([new Box(2)])); }
    if true { defer match recover() { Some(p) => println(p.message), None => println("missing") } println(signed(xs, -1)); }
}
"#;
    for (out, ok) in [
        compile_and_run(source),
        compile_and_run_release(source),
        compile_and_run_release_unchecked(source),
    ] {
        assert!(ok, "{out}");
        assert_eq!(
            out,
            "31\narray index out of bounds: the length is 1 but the index is 1\narray index out of bounds: the length is 3 but the index is -1\n"
        );
    }
}
