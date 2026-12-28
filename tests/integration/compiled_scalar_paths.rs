//! Cross-path checks for cached array headers, scalar leaf expansion, and
//! register-preserving cold polls. Existing bounds/overflow/GC/cancellation
//! regressions also exercise these paths without altered expectations.
use super::support::*;

#[test]
fn compiled_scalar_example_checked_unchecked_and_debug() {
    let source = include_str!("../../example/compiled_scalar_paths.wi");
    for (out, ok) in [
        compile_and_run(source),
        compile_and_run_release(source),
        compile_and_run_release_unchecked(source),
    ] {
        assert!(ok, "{out}");
        assert_eq!(out, "20\n2.5\n3.5\n4.5\n4.5\n20\n");
    }
}

#[test]
fn cached_array_scalar_widths_and_empty_loops() {
    for (ty, values, expected) in [
        ("i8", "-1, 2, 3", "3"),
        ("i16", "-1, 2, 300", "300"),
        ("i32", "-1, 2, 70000", "70000"),
        ("i64", "-1, 2, 5000000000", "5000000000"),
        ("u8", "1, 2, 255", "255"),
        ("u16", "1, 2, 65535", "65535"),
        ("u32", "1, 2, 4294967295", "4294967295"),
        ("u64", "1, 2, 18446744073709551615", "18446744073709551615"),
        ("f64", "1.0, -0.0, 2.5", "2.5"),
        ("bool", "false, true, false", "false"),
    ] {
        let source = format!(
            "import std::collections::Array; fn main() {{ let xs: Array<{ty}> = [{values}]; let mut i = 0; let mut last = xs[0]; while i < xs.len() {{ last = xs[i]; xs[i] = last; i = i + 1; }} println(last); let empty: Array<{ty}> = []; i = 0; while i < empty.len() {{ println(empty[i]); i = i + 1; }} println(i); }}"
        );
        let (out, ok) = compile_and_run_release(&source);
        assert!(ok, "{ty}: {out}");
        assert_eq!(out, format!("{expected}\n0\n"), "{ty}");
    }
}

#[test]
fn captured_scalar_leaf_layouts_and_checked_fallback() {
    for (ty, captured, argument, body, expected) in [
        ("i64", "7", "3", "x + n", "10"),
        ("f64", "0.5", "2.0", "x + n", "2.5"),
        ("i8", "-3", "2", "x > n", "true"),
        ("u64", "18446744073709551615", "1", "x < n", "true"),
        ("bool", "true", "false", "x == n", "false"),
    ] {
        let ret = if matches!(body, "x + n") { ty } else { "bool" };
        let source = format!(
            "import std::collections::Array; fn make(n: {ty}) -> fn({ty}) -> {ret} {{ return |x| {body}; }} fn main() {{ let fs: Array<fn({ty}) -> {ret}> = [make({captured})]; let f = fs[0]; println(f({argument})); }}"
        );
        for (out, ok) in [
            compile_and_run_release(&source),
            compile_and_run_release_unchecked(&source),
        ] {
            assert!(ok, "{ty}: {out}");
            assert_eq!(out, format!("{expected}\n"));
        }
    }
}

#[test]
fn preserving_poll_keeps_float_and_integer_state_under_budget_one() {
    let source = r#"
fn calculate(n: i64) -> f64 {
    let mut i = 0; let mut a = 0.0; let mut b = 1.0; let mut c = 2.0;
    let mut d = 3.0; let mut e = 4.0; let mut f = 5.0;
    while i < n { a = a + b; b = b + 1.0; c = c + 2.0;
        d = d + 3.0; e = e + 4.0; f = f + 5.0; i = i + 1; }
    return a + b + c + d + e + f;
}
fn main() { let a = spawn calculate(1000); let b = spawn calculate(2000);
    println(a.join()); println(b.join()); }
"#;
    let project = TestProject::new("preserving_poll_state", &[("app.wi", source)]);
    let built = project.compile_with_args("app.wi", &["--release"]);
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let output = project.run_with_env(&[
        ("WILLOW_WORKERS", "2"),
        ("WILLOW_TASK_BUDGET", "1"),
        ("WILLOW_GC_STRESS", "scheduler"),
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "515515.0\n2031015.0\n"
    );
}

#[test]
fn cached_header_reloads_after_runtime_collection_and_loop_reentry() {
    let source = r#"
import std::collections::Array;
fn local() -> i64 {
    let xs: Array<i64> = []; let mut i = 0;
    while i < 4096 { xs.push(i); i = i + 1; }
    let mut n = 0; let mut total = 0;
    while n < 3 { i = 0; while i < xs.len() { total = total + xs[i]; i = i + 1; }
        xs.push(n); n = n + 1; }
    i = 0; while i < xs.len() { total = total + xs[i]; i = i + 1; }
    return total;
}
fn main() { let a = spawn local(); println(a.join()); }
"#;
    let project = TestProject::new("cached_header_reentry", &[("app.wi", source)]);
    let built = project.compile_with_args("app.wi", &["--release"]);
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let output = project.run_with_env(&[
        ("WILLOW_WORKERS", "2"),
        ("WILLOW_TASK_BUDGET", "1"),
        ("WILLOW_GC_STRESS", "scheduler"),
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "33546244\n");
}

#[test]
fn cached_counter_unknown_target_collects_and_resumes() {
    let source = r#"
import std::collections::Array;
fn make(n: i64) -> fn(i64) -> i64 { return |x| x + n; }
fn other(x: i64) -> i64 { gc_minor_collect(); return x + 2; }
fn work() -> i64 {
    let fs: Array<fn(i64) -> i64> = [make(1), other];
    let mut i = 0; let mut total = 0;
    while i < 128 { let f = fs[i % 2]; total = total + f(i); i = i + 1; }
    return total;
}
fn main() { let a = spawn work(); println(a.join()); }
"#;
    let project = TestProject::new("counter_fallback_collection", &[("app.wi", source)]);
    let built = project.compile_with_args("app.wi", &["--release", "--overflow-checks=false"]);
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let output = project.run_with_env(&[
        ("WILLOW_WORKERS", "2"),
        ("WILLOW_TASK_BUDGET", "1"),
        ("WILLOW_GC_STRESS", "scheduler"),
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "8320\n");
}

#[test]
fn rolling_remainders_keep_wrap_partial_loop_and_fallback_results() {
    let mut source = String::from("import std::collections::Array;");
    let mut expected = String::new();
    let mut calls = String::new();
    let mut case = 0;
    for divisor in [2i64, 3, 7, 1000, i64::MAX] {
        for (start, step) in [(0i64, 1i64), (1, 1), (999, 1), (1000, 1), (2047, 1), (0, 2)] {
            source.push_str(&format!("fn work_{case}() {{ let xs: Array<i64> = []; let mut i = 0; while i < 2050 {{ xs.push(0); i = i + 1; }} i = {start}; while i < xs.len() {{ xs[i] = i % {divisor}; i = i + {step}; }} i = 0; let mut sum = 0; while i < xs.len() {{ sum = sum + xs[i]; i = i + 1; }} println(sum); }}"));
            let sum: i64 = (start..2050)
                .step_by(step as usize)
                .map(|i| i % divisor)
                .sum();
            expected.push_str(&format!("{sum}\n"));
            calls.push_str(&format!("work_{case}();"));
            case += 1;
        }
    }
    source.push_str(&format!("fn main() {{ {calls} }}"));
    for (out, ok) in [
        compile_and_run_release(&source),
        compile_and_run_release_unchecked(&source),
    ] {
        assert!(ok, "{out}");
        assert_eq!(out, expected);
    }
}

#[test]
fn scalar_capture_slots_keep_order_and_width() {
    let source = r#"
import std::collections::Array;
fn affine(a: f64, b: f64) -> fn(f64) -> f64 { return |x| x * a + b; }
fn equal(n: i8, flag: bool) -> fn(i8) -> bool { return |x| (x == n) == flag; }
fn main() {
    let fs: Array<fn(f64) -> f64> = [affine(3.0, 0.25)];
    let gs: Array<fn(i8) -> bool> = [equal(-3, false)];
    let f = fs[0]; println(f(2.0)); let g = gs[0]; println(g(-3));
}
"#;
    for (out, ok) in [
        compile_and_run_release(source),
        compile_and_run_release_unchecked(source),
    ] {
        assert!(ok, "{out}");
        assert_eq!(out, "6.25\nfalse\n");
    }
}

#[test]
fn cached_counter_rearms_main_spare_after_two_billion_polls() {
    let source = r#"
import std::collections::Array;
fn make(n: i64) -> fn(i64) -> i64 { return |x| x + n; }
fn main() {
    let fs: Array<fn(i64) -> i64> = [make(1)]; let mut i = 0; let mut last = 0;
    while i < 2200000000 { let f = fs[0]; last = f(i); i = i + 1; }
    println(last);
}
"#;
    let (out, ok) = compile_and_run_release_unchecked(source);
    assert!(ok, "{out}");
    assert_eq!(out, "2200000000\n");
}

#[test]
fn rolling_remainder_reloads_across_collections() {
    let source = r#"
import std::collections::Array;
fn residues() -> i64 {
    let xs: Array<i64> = []; let mut i = 0;
    while i < 2050 { xs.push(0); i = i + 1; }
    i = 0; while i < xs.len() { xs[i] = i % 7; i = i + 1; }
    i = 0; let mut total = 0;
    while i < xs.len() { total = total + xs[i]; i = i + 1; }
    return total;
}
fn main() { let a = spawn residues(); println(a.join()); }
"#;
    let project = TestProject::new("rolling_remainder_collection", &[("app.wi", source)]);
    let built = project.compile_with_args("app.wi", &["--release"]);
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let output = project.run_with_env(&[
        ("WILLOW_WORKERS", "2"),
        ("WILLOW_TASK_BUDGET", "7"),
        ("WILLOW_GC_STRESS", "scheduler"),
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "6147\n");
}

#[test]
fn guarded_method_field_widths_and_distinct_layouts() {
    for (ty, a, b) in [
        ("i8", "-3", "-4"),
        ("u64", "18446744073709551615", "1"),
        ("bool", "true", "false"),
    ] {
        let source = format!(
            r#"
import std::collections::Array;
interface Read {{ fn get(self) -> {ty}; }}
class First implements Read {{ pub n: {ty}; pub fn get(self) -> {ty} {{ return self.n; }} }}
class Second implements Read {{ pub pad: i64; pub n: {ty}; pub fn get(self) -> {ty} {{ return self.n; }} }}
fn main() {{ let xs: Array<Read> = [new First({a}), new Second(99, {b})]; let mut i = 0;
    while i < xs.len() {{ println(xs[i].get()); i = i + 1; }} }}
"#
        );
        let (out, ok) = compile_and_run_release(&source);
        assert!(ok, "{ty}: {out}");
        assert_eq!(out, format!("{a}\n{b}\n"));
    }
}

#[test]
fn confined_array_poll_induction_boundaries_and_fallbacks() {
    let source = r#"
import std::collections::Array;
fn work() -> i64 {
    let xs: Array<i64> = [1,2,3,4,5,6,7,8,9];
    let mut i = 9223372036854775807; let mut sum = 0;
    while i < xs.len() { sum = sum + xs[i]; i = i + 1; }
    i = 1; while i < xs.len() { sum = sum + xs[i]; i = i + 1; }
    i = 0; while i < xs.len() { sum = sum + xs[i]; i = i + 2; }
    i = 0; while i < xs.len() { i = i + 1; sum = sum + xs[i - 1]; }
    return sum;
}
fn main() { let a = spawn work(); let b = spawn work(); println(a.join()); println(b.join()); }
"#;
    let project = TestProject::new("array_poll_induction", &[("app.wi", source)]);
    for flags in [
        &["--release"][..],
        &["--release", "--overflow-checks=false"][..],
    ] {
        let built = project.compile_with_args("app.wi", flags);
        assert!(
            built.status.success(),
            "{}",
            String::from_utf8_lossy(&built.stderr)
        );
        for budget in ["1", "2", "7", "2147483647"] {
            let output = project.run_with_env(&[
                ("WILLOW_WORKERS", "2"),
                ("WILLOW_TASK_BUDGET", budget),
                ("WILLOW_GC_STRESS", "scheduler"),
            ]);
            assert!(
                output.status.success(),
                "{budget}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&output.stdout), "114\n114\n");
        }
    }
}

#[test]
fn confined_array_exits_observe_merged_index_and_header() {
    for (step, expected) in [(1, 13), (2, 12)] {
        let source = format!(
            "import std::collections::Array; fn work() -> i64 {{ let xs = [1,2,3]; let mut i = 0; let mut sum = 0; while i < xs.len() {{ sum = sum + xs[i]; i = i + {step}; }} return i + sum + xs.len() + xs[0]; }} fn main() {{ println(work()); }}"
        );
        let project = TestProject::new("array_exit_order", &[("app.wi", &source)]);
        for order in ["reverse", "index"] {
            let built = project.compile_release_unchecked_with_env(
                "app.wi",
                &[("WILLOW_TEST_LIR_BLOCK_ORDER", order)],
            );
            assert!(
                built.status.success(),
                "{order}: {}",
                String::from_utf8_lossy(&built.stderr)
            );
            let output = project.run();
            assert!(
                output.status.success(),
                "{order}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                format!("{expected}\n")
            );
        }
        for (out, ok) in [
            compile_and_run_release(&source),
            compile_and_run_release_unchecked(&source),
        ] {
            assert!(ok, "{out}");
            assert_eq!(out, format!("{expected}\n"));
        }
    }
}

#[test]
fn unrolled_array_reads_keep_tails_and_budget_boundaries() {
    let source = r#"
import std::collections::Array;
fn read(n: i64) -> i64 {
    let xs: Array<i64> = []; let mut i = 0;
    while i < n { xs.push(i); i = i + 1; }
    i = 0; let mut sum = 0;
    while i < xs.len() { sum = sum + xs[i]; i = i + 1; }
    return sum * 100 + i;
}
fn all() -> i64 { let mut n = 0; let mut total = 0;
    while n < 18 { total = total + read(n); n = n + 1; } return total; }
fn main() { let a = spawn all(); let b = spawn all(); println(a.join()); println(b.join()); }
"#;
    let expected: i64 = (0..18).map(|n| n * (n - 1) / 2 * 100 + n).sum();
    let project = TestProject::new("unrolled_array_tails", &[("app.wi", source)]);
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
        for budget in ["1", "2", "3", "4", "5", "6", "7", "8", "9"] {
            let out = project.run_with_env(&[
                ("WILLOW_WORKERS", "2"),
                ("WILLOW_TASK_BUDGET", budget),
                ("WILLOW_GC_STRESS", "scheduler"),
            ]);
            assert!(
                out.status.success(),
                "{budget}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                format!("{expected}\n{expected}\n"),
                "budget {budget}"
            );
        }
    }
}

#[test]
fn unrolled_array_reads_preserve_scalar_widths() {
    for (ty, values, expected) in [
        ("i8", "-1, 2, 3", "3"),
        ("i16", "-1, 2, 300", "300"),
        ("i32", "-1, 2, 70000", "70000"),
        ("i64", "-1, 2, 5000000000", "5000000000"),
        ("u8", "1, 2, 255", "255"),
        ("u16", "1, 2, 65535", "65535"),
        ("u32", "1, 2, 4294967295", "4294967295"),
        ("u64", "1, 2, 18446744073709551615", "18446744073709551615"),
        ("f64", "1.0, -0.0, 2.5", "2.5"),
        ("bool", "false, true, false", "false"),
    ] {
        let source = format!(
            "import std::collections::Array; fn main() {{ let xs: Array<{ty}> = [{values},{values},{values}]; let mut i = 0; let mut last = xs[0]; while i < xs.len() {{ last = xs[i]; i = i + 1; }} println(last); println(i); }}"
        );
        let (out, ok) = compile_and_run_release(&source);
        assert!(ok, "{ty}: {out}");
        assert_eq!(out, format!("{expected}\n9\n"));
    }
}

#[test]
fn rolling_remainder_survives_allocating_indirect_calls() {
    let source = r#"
import std::collections::Array;
fn make(bias: i64) -> fn(i64) -> i64 {
    return |x| {
        let live: Array<i64> = [x, bias];
        gc_minor_collect();
        return live[0] + live[1];
    };
}
fn run() -> i64 {
    let fs: Array<fn(i64) -> i64> = [make(0)]; let mut i = 0; let mut total = 0;
    while i < 2050 { let f = fs[0]; total = total + f(i % 7); i = i + 1; }
    return total;
}
fn main() { let a = spawn run(); println(a.join()); }
"#;
    let project = TestProject::new("remainder_allocating_call", &[("app.wi", source)]);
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
        let out = project.run_with_env(&[("WILLOW_WORKERS", "2"), ("WILLOW_TASK_BUDGET", "1")]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), "6147\n");
    }
}

#[test]
fn debug_register_pressure_preserves_values_across_calls() {
    let source = include_str!("../../example/debug_register_pressure.wi");
    for (output, success) in [compile_and_run(source), compile_and_run_release(source)] {
        assert!(success, "{output}");
        assert_eq!(output, "56\n");
    }
}
