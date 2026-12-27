// Release calls publish no trace sites on the successful path. Runtime faults
// receive source metadata on the cold panic edge before cleanup or propagation;
// debug builds additionally preserve the full synchronous call chain.

use super::support::*;
use std::process::Command;

const TRACE_SITE: &str = "willow_trace_site_set";

#[test]
fn release_async_ping_pong_has_no_trace_sites() {
    let source = include_str!("../../benches/go_vs_willow/willow/ping_pong.wi");
    assert_eq!(trace_site_calls(source, true), 0);
    assert!(trace_site_calls(source, false) > 0);
}

#[test]
fn release_async_trace_sites_stay_zero_as_suspending_calls_grow() {
    let mut debug_counts = Vec::new();
    for count in [1, 8, 32] {
        let calls = "    yield();\n".repeat(count);
        let source = format!(
            "fn work() {{\n{calls}}}\nfn main() {{ let task = spawn work(); task.join(); }}\n"
        );
        assert_eq!(trace_site_calls(&source, true), 0, "count {count}");
        debug_counts.push(trace_site_calls(&source, false));
    }
    assert!(debug_counts[0] > 0, "{debug_counts:?}");
    assert!(
        debug_counts.windows(2).all(|pair| pair[0] < pair[1]),
        "debug sites must retain the additional positions: {debug_counts:?}"
    );
}

fn trace_site_calls(source: &str, release: bool) -> usize {
    compile_and_collect_relocations_by_section(source, &[], release)
        .into_iter()
        .filter(|(section, name)| section == "text" && name == TRACE_SITE)
        .count()
}

/// Build in the requested mode and return `(stdout+stderr, exit ok)`.
fn run_mode(source: &str, release: bool) -> (String, bool) {
    run_flags(source, if release { &["--release"] } else { &[] })
}

/// Build with `flags` and return `(stdout+stderr, exit ok)`.
fn run_flags(source: &str, flags: &[&str]) -> (String, bool) {
    let id = unique_test_id();
    let src_path = temp_path(format!("willow_fault_site_{id}.wi"));
    let bin_path = temp_path(format!("willow_fault_site_{id}"));
    std::fs::write(&src_path, source).unwrap();
    let mut args = vec!["build", &src_path, "-o", &bin_path];
    args.extend_from_slice(flags);
    let build = Command::new(env!("CARGO_BIN_EXE_willow"))
        .args(&args)
        .test_output()
        .expect("failed to run compiler");
    assert!(
        build.status.success(),
        "compile failed: {}",
        String::from_utf8_lossy(&build.stderr)
    );
    let out = Command::new(&bin_path)
        .test_output()
        .expect("failed to run binary");
    let _ = std::fs::remove_file(&src_path);
    remove_output_artifacts(&bin_path);
    (
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
        out.status.success(),
    )
}

/// The `runtime panic:` header line of an unhandled fault.
fn panic_header(source: &str, release: bool, message: &str) -> (String, String) {
    let (out, ok) = run_mode(source, release);
    assert!(!ok, "expected a runtime fault: {out}");
    let header = out
        .lines()
        .find(|line| line.starts_with("runtime panic:"))
        .unwrap_or_else(|| panic!("no panic header: {out}"))
        .to_string();
    assert!(header.contains(message), "unexpected fault: {out}");
    (header, out)
}

fn assert_release_fault_located(source: &str, message: &str) -> String {
    let (header, out) = panic_header(source, true, message);
    assert!(
        header.contains(" at "),
        "release fault lost its location: {out}"
    );
    let (debug_header, _) = panic_header(source, false, message);
    assert_eq!(
        without_path(&header),
        without_path(&debug_header),
        "release leaf differs: {out}"
    );
    out
}

const SYNC_ARRAY_LOOP: &str = r#"
import std::collections::Array;
fn main() {
    let values: Array<i64> = [];
    let mut i = 0;
    while i < 64 { values.push(i); i = i + 1; }
    let mut sum = 0;
    i = 0;
    while i < 64 { values[i] = values[i] + 1; sum = sum + values[i]; i = i + 1; }
    println(sum);
}
"#;

const SYNC_MAP_LOOP: &str = r#"
import std::collections::Map;
fn main() {
    let mut table: Map<i64, i64> = Map::new();
    let mut i: i64 = 0;
    while i < 1000 { table.insert(i * 2654435761, i); i = i + 1; }
    let mut sum: i64 = 0;
    i = 0;
    while i < 2000 {
        let found = match table.get(i * 2654435761) {
            Option::Some(value) => value,
            Option::None => 1,
        };
        sum = sum + found;
        i = i + 1;
    }
    println(sum);
}
"#;

const SYNC_CALLS: &str = r#"
import std::collections::Array;
interface Reader { fn read(self, i: i64) -> i64; }
class Box implements Reader {
    pub values: Array<i64>;
    pub fn read(self, i: i64) -> i64 { return self.values[i]; }
}
fn adder(n: i64) -> fn(i64) -> i64 { return |x| x + n; }
fn get(values: Array<i64>, i: i64) -> i64 { return values[i]; }
fn main() {
    let values: Array<i64> = [3, 4];
    let b = new Box(values);
    let r: Reader = b;
    let f = adder(2);
    println(get(values, 1) + b.read(0) + r.read(1) + f(5));
}
"#;

#[test]
fn rfs_01_release_sync_array_loop_publishes_no_site() {
    assert_eq!(trace_site_calls(SYNC_ARRAY_LOOP, true), 0);
    let (out, ok) = run_mode(SYNC_ARRAY_LOOP, true);
    assert!(ok, "{out}");
    assert_eq!(out, "2080\n");
}

#[test]
fn rfs_02_release_sync_map_loop_publishes_no_site() {
    assert_eq!(trace_site_calls(SYNC_MAP_LOOP, true), 0);
    let (out, ok) = run_mode(SYNC_MAP_LOOP, true);
    assert!(ok, "{out}");
    assert_eq!(out, "500500\n");
}

#[test]
fn rfs_03_release_sync_calls_publish_no_site() {
    assert_eq!(trace_site_calls(SYNC_CALLS, true), 0);
    let (out, ok) = run_mode(SYNC_CALLS, true);
    assert!(ok, "{out}");
    assert_eq!(out, "18\n");
}

#[test]
fn rfs_04_release_sync_site_count_stays_zero_as_raising_operations_grow() {
    for count in [1usize, 16, 64] {
        let body: String = (0..count)
            .map(|i| format!("    sum = sum + values[{}];\n", i % 2))
            .collect();
        let source = format!(
            "import std::collections::Array;\nfn main() {{\n    let values: Array<i64> = [1, 2];\n    let mut sum = 0;\n{body}    println(sum);\n}}\n"
        );
        assert_eq!(trace_site_calls(&source, true), 0, "count {count}");
    }
}

#[test]
fn rfs_05_debug_sync_code_still_publishes_its_leaf() {
    assert!(trace_site_calls(SYNC_ARRAY_LOOP, false) > 0);
    assert!(trace_site_calls(SYNC_MAP_LOOP, false) > 0);
}

#[test]
fn rfs_06_release_task_bodies_publish_no_site() {
    let source = r#"
import std::collections::Array;
fn work(i: i64) -> i64 {
    let values: Array<i64> = [1, 2];
    return values[i];
}
fn main() { println(work(1)); }
"#;
    assert_eq!(trace_site_calls(source, true), 0);
    assert!(trace_site_calls(source, false) > 0);
}

#[test]
fn rfs_07_release_sync_fault_is_located() {
    assert_release_fault_located(
        r#"
import std::collections::Array;
fn main() {
    let values: Array<i64> = [1, 2];
    let i = 7;
    println(values[i]);
}
"#,
        "index out of bounds",
    );
}

#[test]
fn rfs_08_release_awaited_direct_fault_is_located() {
    let out = assert_release_fault_located(
        r#"
import std::collections::Array;
fn work() -> i64 {
    let values: Array<i64> = [1, 2];
    return values[5];
}
fn main() { println(work()); }
"#,
        "index out of bounds",
    );
    assert!(out.contains("0: async main at "), "{out}");
    assert!(out.contains("[task 1]"), "{out}");
}

#[test]
fn rfs_09_release_task_row_carries_no_stale_site() {
    let out = assert_release_fault_located(
        r#"
fn boom(ch: &mut Channel<i64>) -> i64 { return ch.recv(); }
fn work() -> i64 {
    let ch = Channel<i64>::new();
    ch.close();
    return (match ch { captured_argument0 => (|| { let mut local_channel0=captured_argument0; boom(&mut local_channel0) })() });
}
fn main() { println(work()); }
"#,
        "recv on closed empty channel",
    );
    assert!(out.contains("0: async main at "), "{out}");
    assert!(out.contains("[task 1]"), "{out}");
    assert!(!out.contains("async work"), "{out}");
}

#[test]
fn rfs_10_release_async_function_value_call_fault_is_located() {
    assert_release_fault_located(
        r#"
import std::collections::Array;
fn get(values: Array<i64>, i: i64) -> i64 { return values[i]; }
fn work() -> i64 {
    let values: Array<i64> = [1, 2];
    let f: fn(Array<i64>, i64) -> i64 = get;
    return f(values, 9);
}
fn main() { println(work()); }
"#,
        "index out of bounds",
    );
}

#[test]
fn rfs_11_release_async_method_call_fault_is_located() {
    assert_release_fault_located(
        r#"
import std::collections::Array;
class Box {
    pub values: Array<i64>;
    pub fn read(self, i: i64) -> i64 { return self.values[i]; }
}
fn work() -> i64 {
    let b = new Box([1, 2]);
    return b.read(4);
}
fn main() { println(work()); }
"#,
        "index out of bounds",
    );
}

#[test]
fn rfs_12_release_async_interface_call_fault_is_located() {
    assert_release_fault_located(
        r#"
import std::collections::Array;
interface Reader { fn read(self, i: i64) -> i64; }
class Box implements Reader {
    pub values: Array<i64>;
    pub fn read(self, i: i64) -> i64 { return self.values[i]; }
}
fn make() -> Reader { return new Box([1, 2]); }
fn work() -> i64 {
    return make().read(4);
}
fn main() { println(work()); }
"#,
        "index out of bounds",
    );
}

#[test]
fn rfs_13_release_sync_fault_after_an_await_is_located() {
    assert_release_fault_located(
        r#"
import std::collections::Array;
fn boom(values: Array<i64>) -> i64 { return values[3]; }
fn work() -> i64 {
    let values: Array<i64> = [1, 2];
    return values[1];
}
fn main() {
    println(work());
    let values: Array<i64> = [1, 2];
    println(boom(values));
}
"#,
        "index out of bounds",
    );
}

#[test]
fn rfs_14_release_nested_sync_callees_keep_the_leaf_location() {
    assert_release_fault_located(
        r#"
import std::collections::Array;
fn inner(values: Array<i64>, i: i64) -> i64 { return values[i]; }
fn outer(values: Array<i64>) -> i64 { return inner(values, 1) + inner(values, 8); }
fn work() -> i64 {
    let values: Array<i64> = [1, 2];
    return outer(values);
}
fn main() { println(work()); }
"#,
        "index out of bounds",
    );
}

#[test]
fn rfs_15_release_parallel_mapper_fault_is_located() {
    assert_release_fault_located(
        r#"
import std::collections::Array;
import std::parallel;
fn bad(n: i64) -> i64 {
    let values: Array<i64> = [1, 2];
    return values[n];
}
fn main() {
    let xs: Array<i64> = [0, 1, 7];
    let out = parallel::map(xs.freeze(), bad).join();
    println(out[0]);
}
"#,
        "index out of bounds",
    );
}

#[test]
fn rfs_16_release_fault_after_a_sync_call_is_located() {
    let out = assert_release_fault_located(
        r#"
import std::collections::Array;
fn helper(values: Array<i64>) -> i64 { return values[0]; }
fn work() -> i64 {
    let values: Array<i64> = [1, 2];
    let first = helper(values);
    return first + values[6];
}
fn main() { println(work()); }
"#,
        "index out of bounds",
    );
    assert!(!out.contains(MISSING_LOCATION), "{out}");
}

#[test]
fn rfs_17_debug_sync_callee_of_async_keeps_its_own_location() {
    let (header, out) = panic_header(
        r#"
import std::collections::Array;
fn boom(values: Array<i64>) -> i64 {
    return values[3];
}
fn work() -> i64 {
    let values: Array<i64> = [1, 2];
    return boom(values);
}
fn main() { println(work()); }
"#,
        false,
        "index out of bounds",
    );
    assert!(header.ends_with(":4:18"), "{out}");
    assert!(out.contains("0: boom at "), "{out}");
}

#[test]
fn rfs_18_debug_sync_fault_keeps_its_location() {
    let (header, out) = panic_header(
        r#"
fn main() {
    let ch = Channel<i64>::new();
    ch.close();
    println(ch.recv());
}
"#,
        false,
        "recv on closed empty channel",
    );
    assert!(header.ends_with(":5:16"), "{out}");
}

#[test]
fn rfs_19_release_and_debug_sync_programs_agree() {
    for source in [SYNC_ARRAY_LOOP, SYNC_MAP_LOOP, SYNC_CALLS] {
        assert_eq!(run_mode(source, true), run_mode(source, false));
    }
}

#[test]
fn rfs_20_release_sync_main_after_spawned_tasks_is_located() {
    assert_release_fault_located(
        r#"
import std::collections::Array;
fn work(i: i64) -> i64 {
    let values: Array<i64> = [1, 2, 3];
    return values[i];
}
fn boom() -> i64 {
    let ch = Channel<i64>::new();
    ch.close();
    return ch.recv();
}
fn main() {
    let a = spawn work(0);
    let b = spawn work(2);
    println(a.join() + b.join());
    println(boom());
}
"#,
        "recv on closed empty channel",
    );
}

const DEBUG_INFO: &[&str] = &["--release", "--debug-info"];
const MISSING_LOCATION: &str = "rebuild with `--release --debug-info`";
const CALL_LABEL: &str = "(in a call made here)";

/// The reported example: a method fault two plain calls below `main`.
const NESTED_METHOD: &str = r#"
import std::collections::Array;
class Box { pub xs: Array<i64>; pub fn at(self, i: i64) -> i64 { return self.xs[i]; } }
fn inner(b: Box) -> i64 {
    return b.at(5);
}
fn outer(b: Box) -> i64 {
    return inner(b) + 1;
}
fn main() {
    let b = new Box([1, 2]);
    println(outer(b));
}
"#;

/// An async task whose plain helper calls a faulting method.
const ASYNC_INTO_SYNC: &str = r#"
import std::collections::Array;
class Checker {
    pub logs: Array<i64>;
    pub fn check_logs(self) -> i64 { return self.logs[7]; }
}
fn helper(c: Checker) -> i64 { return c.check_logs(); }
fn step() -> i64 { let c = new Checker([3]); return helper(c) + 1; }
fn main() {
    println(step());
}
"#;

fn fault(source: &str, flags: &[&str], message: &str) -> (String, String) {
    let (out, ok) = run_flags(source, flags);
    assert!(!ok, "expected a runtime fault: {out}");
    let header = out
        .lines()
        .find(|line| line.starts_with("runtime panic:"))
        .unwrap_or_else(|| panic!("no panic header: {out}"))
        .to_string();
    assert!(header.contains(message), "unexpected fault: {out}");
    (header, out)
}

/// A located header with its temporary file path removed.
fn without_path(header: &str) -> String {
    let (message, location) = header.rsplit_once(" at ").expect("located header");
    let position: Vec<_> = location.rsplitn(3, ':').take(2).collect();
    format!("{message} :{}:{}", position[1], position[0])
}

/// The `N: name at file:line:col` frames of the call stack, file stripped.
fn call_frames(out: &str) -> Vec<String> {
    out.lines()
        .skip_while(|line| !line.starts_with("call stack"))
        .skip(1)
        .take_while(|line| line.starts_with("  "))
        .map(|line| {
            let (head, location) = line.trim().rsplit_once(" at ").expect("frame location");
            let position = location.rsplitn(3, ':').take(2).collect::<Vec<_>>();
            format!("{head} :{}:{}", position[1], position[0])
        })
        .collect()
}

#[test]
fn rfs_21_debug_info_sync_fault_reports_the_true_site_and_every_frame() {
    let (header, out) = fault(NESTED_METHOD, DEBUG_INFO, "index out of bounds");
    assert!(header.ends_with(":3:80"), "{out}");
    assert_eq!(
        call_frames(&out),
        [
            "0: Box::at :3:80",
            "1: inner :5:14",
            "2: outer :8:12",
            "3: main :12:13"
        ],
        "{out}"
    );
    assert!(!out.contains(MISSING_LOCATION), "{out}");
}

#[test]
fn rfs_22_debug_info_matches_the_debug_build_report() {
    for source in [NESTED_METHOD, ASYNC_INTO_SYNC] {
        let (debug_header, debug) = fault(source, &[], "index out of bounds");
        let (header, out) = fault(source, DEBUG_INFO, "index out of bounds");
        assert_eq!(
            without_path(&header),
            without_path(&debug_header),
            "{out}\n---\n{debug}"
        );
        assert_eq!(
            call_frames(&out),
            call_frames(&debug),
            "{out}\n---\n{debug}"
        );
    }
}

#[test]
fn rfs_23_debug_info_async_fault_inside_a_sync_helper_is_located() {
    let (header, out) = fault(ASYNC_INTO_SYNC, DEBUG_INFO, "index out of bounds");
    assert!(header.ends_with(":5:54"), "{out}");
    assert_eq!(
        call_frames(&out),
        [
            "0: Checker::check_logs :5:54",
            "1: helper :7:41",
            "2: step :8:53",
            "3: main :10:13"
        ],
        "{out}"
    );
    // `await step()` runs `step` inside main's task: no spawn site.
    assert!(out.contains("0: async main at "), "{out}");
    assert!(out.contains("[task 1]"), "{out}");
    assert!(!out.contains(", spawned at "), "{out}");
    assert!(!out.contains(CALL_LABEL), "{out}");
}

#[test]
fn rfs_24_release_sync_fault_keeps_location_without_debug_info() {
    let (header, out) = fault(NESTED_METHOD, &["--release"], "index out of bounds");
    let (debug_header, _) = fault(NESTED_METHOD, DEBUG_INFO, "index out of bounds");
    assert_eq!(without_path(&header), without_path(&debug_header), "{out}");
    assert!(!out.contains(MISSING_LOCATION), "{out}");
    assert!(call_frames(&out).is_empty(), "{out}");
}

#[test]
fn rfs_25_release_task_fault_below_calls_keeps_the_leaf() {
    let (header, out) = fault(ASYNC_INTO_SYNC, &["--release"], "index out of bounds");
    assert!(header.contains(" at "), "{out}");
    assert!(!out.contains(MISSING_LOCATION), "{out}");
    assert!(out.contains("0: async main at "), "{out}");
    assert!(out.contains("[task 1]"), "{out}");
    assert!(!out.contains(CALL_LABEL), "{out}");
}

#[test]
fn rfs_26_release_explicit_panic_in_an_awaited_body_keeps_its_location() {
    let (header, out) = fault(
        r#"
fn work() -> i64 {
    panic("stop");
}
fn main() { println(work()); }
"#,
        &["--release"],
        "stop",
    );
    assert!(header.ends_with(":3:5"), "{out}");
    assert!(!out.contains(CALL_LABEL), "{out}");
    assert!(!out.contains(MISSING_LOCATION), "{out}");
}

#[test]
fn rfs_27_debug_info_fault_after_the_call_returns_is_located() {
    let (header, out) = fault(
        r#"
import std::collections::Array;
fn helper(values: Array<i64>) -> i64 { return values[0]; }
fn work() -> i64 {
    let values: Array<i64> = [1, 2];
    let first = helper(values);
    return first + values[6];
}
fn main() { println(work()); }
"#,
        DEBUG_INFO,
        "index out of bounds",
    );
    assert!(header.ends_with(":7:26"), "{out}");
    assert!(call_frames(&out)[0].starts_with("0: work "), "{out}");
    assert!(!out.contains(CALL_LABEL), "{out}");
}

#[test]
fn rfs_28_every_call_shape_keeps_the_leaf_in_release_and_debug_info() {
    for (name, body) in [
        ("function", "return helper(values);"),
        (
            "function value",
            "let f: fn(Array<i64>) -> i64 = helper; return f(values);",
        ),
        (
            "closure",
            "let g = |v: Array<i64>| helper(v); return g(values);",
        ),
        ("method", "let b = new Box(values); return b.read();"),
        (
            "interface",
            "let r: Reader = new Box(values); return r.read();",
        ),
        ("nested argument", "return [helper(values)][0];"),
        ("condition", "if helper(values) > 0 { return 1; } return 0;"),
    ] {
        let source = format!(
            "import std::collections::Array;\ninterface Reader {{ fn read(self) -> i64; }}\nclass Box implements Reader {{ pub values: Array<i64>; pub fn read(self) -> i64 {{ return helper(self.values); }} }}\nfn helper(values: Array<i64>) -> i64 {{ return values[9]; }}\nfn work() -> i64 {{ let values: Array<i64> = [1]; {body} }}\nfn main() {{ println(work()); }}\n"
        );
        let (header, out) = fault(&source, &["--release"], "index out of bounds");
        assert!(header.ends_with(":4:53"), "{name}: {out}");
        assert!(!out.contains(MISSING_LOCATION), "{name}: {out}");
        assert!(!out.contains(CALL_LABEL), "{name}: {out}");
        let (header, out) = fault(&source, DEBUG_INFO, "index out of bounds");
        assert!(header.ends_with(":4:53"), "{name}: {out}");
        assert!(
            call_frames(&out)[0].starts_with("0: helper "),
            "{name}: {out}"
        );
    }
}

#[test]
fn rfs_29_debug_build_has_neither_label_nor_note() {
    for source in [NESTED_METHOD, ASYNC_INTO_SYNC] {
        let (header, out) = fault(source, &[], "index out of bounds");
        assert!(header.contains(" at "), "{out}");
        assert!(!out.contains(CALL_LABEL), "{out}");
        assert!(!out.contains(MISSING_LOCATION), "{out}");
    }
}

#[test]
fn rfs_30_explicit_release_panic_keeps_its_location_without_a_note() {
    let (header, out) = fault(
        "fn check(n: i64) { if n > 1 { panic(\"too big\"); } }\nfn main() { check(4); }\n",
        &["--release"],
        "too big",
    );
    assert!(header.contains(".wi:1:"), "{out}");
    assert!(!out.contains(MISSING_LOCATION), "{out}");
}

#[test]
fn rfs_31_debug_info_keeps_release_semantics() {
    for source in [SYNC_ARRAY_LOOP, SYNC_MAP_LOOP, SYNC_CALLS] {
        assert_eq!(run_flags(source, DEBUG_INFO), run_mode(source, true));
    }
    // Debug info changes neither overflow policy: the default checks in both,
    // and `--overflow-checks=false` wraps in both.
    let overflow = "fn main() { let mut x = 9223372036854775807; x = x + 1; println(x < 0); }\n";
    for (out, ok) in [run_flags(overflow, DEBUG_INFO), run_mode(overflow, true)] {
        assert!(!ok, "{out}");
        assert!(out.contains("integer overflow: `+`"), "{out}");
    }
    let unchecked = ["--release", "--debug-info", "--overflow-checks=false"];
    assert_eq!(
        run_flags(overflow, &unchecked),
        run_flags(overflow, &["--release", "--overflow-checks=false"])
    );
    assert_eq!(
        run_flags(overflow, &unchecked),
        ("true\n".to_string(), true)
    );
}

#[test]
fn rfs_32_debug_info_parallel_mapper_fault_is_located() {
    let (header, out) = fault(
        r#"
import std::collections::Array;
import std::parallel;
fn bad(n: i64) -> i64 {
    let values: Array<i64> = [1, 2];
    return values[n];
}
fn main() {
    let xs: Array<i64> = [0, 1, 7];
    let out = parallel::map(xs.freeze(), bad).join();
    println(out[0]);
}
"#,
        DEBUG_INFO,
        "index out of bounds",
    );
    assert!(header.ends_with(":6:18"), "{out}");
    assert!(call_frames(&out)[0].starts_with("0: bad "), "{out}");
}

#[test]
fn rfs_33_debug_info_recursion_lists_each_frame() {
    let (_, out) = fault(
        r#"
import std::collections::Array;
fn down(values: Array<i64>, n: i64) -> i64 {
    if n == 0 { return values[4]; }
    return down(values, n - 1);
}
fn main() { println(down([1], 3)); }
"#,
        DEBUG_INFO,
        "index out of bounds",
    );
    let frames = call_frames(&out);
    assert_eq!(
        frames.iter().filter(|f| f.contains(": down ")).count(),
        4,
        "{out}"
    );
    assert!(frames.last().unwrap().contains(": main "), "{out}");
}
