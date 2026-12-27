use super::support::*;
use std::time::Duration;

// Non-recovery regression coverage for the runtime/compiler changes currently
// in flight. These tests deliberately avoid recover(); runtime faults are
// observed only through process exit and diagnostics.

const ASYNC_TIMEOUT: Duration = Duration::from_secs(30);

fn compile_and_run_release_check_exit(source: &str) -> (String, bool) {
    let id = unique_test_id();
    let src_path = temp_path(format!("willow_release_exit_{id}.wi"));
    let bin_path = temp_path(format!("willow_release_exit_{id}"));
    fs::write(&src_path, source).expect("write release fixture");

    let compiler = env!("CARGO_BIN_EXE_willow");
    let compiled = Command::new(compiler)
        .args(["build", &src_path, "-o", &bin_path, "--release"])
        .test_output()
        .expect("compile release fixture");
    if !compiled.status.success() {
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&compiled.stdout),
            String::from_utf8_lossy(&compiled.stderr)
        );
        let _ = fs::remove_file(&src_path);
        remove_output_artifacts(&bin_path);
        return (combined, false);
    }

    let output = Command::new(&bin_path)
        .test_output()
        .expect("run release fixture");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let _ = fs::remove_file(&src_path);
    remove_output_artifacts(&bin_path);
    (combined, output.status.success())
}

fn assert_unhandled_fault(source: &str, release: bool, expected: &str) -> String {
    let (out, ok) = if release {
        compile_and_run_release_check_exit(source)
    } else {
        compile_and_run_check_exit(source)
    };
    assert!(!ok, "expected runtime failure, got success: {out}");
    assert!(
        out.contains(expected),
        "failure did not contain `{expected}`: {out}"
    );
    out
}

fn assert_async_output(source: &str, env: &[(&str, &str)], expected: &str) {
    let (out, ok, timed_out) = compile_and_run_with_env_timeout(source, env, ASYNC_TIMEOUT);
    assert!(!timed_out, "async fixture timed out: {out}");
    assert!(ok, "async fixture failed: {out}\nsource:\n{source}");
    assert_eq!(out, expected);
}

fn assert_async_output_with_test_sync(source: &str, env: &[(&str, &str)], expected: &str) {
    let (out, ok) = compile_and_run_with_test_sync(source, env);
    assert!(ok, "async fixture failed: {out}\nsource:\n{source}");
    assert_eq!(out, expected);
}

const CLOSED_RECV_SOURCE: &str = r#"
fn main() {
    let channel = Channel<i64>::new();
    channel.close();
    println(channel.recv());
}
"#;

#[test]
fn rsm_01_release_closed_empty_channel_recv_fails() {
    let out = assert_unhandled_fault(CLOSED_RECV_SOURCE, true, "recv on closed empty channel");
    assert!(
        out.contains(" at ") && out.contains(".wi:"),
        "release runtime faults preserve originating fault coordinates: {out}"
    );
}

#[test]
fn rsm_02_release_option_unwrap_before_method_call_fails() {
    let out = assert_unhandled_fault(
        r#"
class MaybeCounter {
    pub value: i64;
    pub fn read(self) -> i64 { return self.value; }
}
fn main() {
    let counter: Option<MaybeCounter> = None;
    println(counter.unwrap().read());
}
"#,
        true,
        "called `Option::unwrap()` on a `None` value",
    );
    assert!(out.contains(" at "), "missing source location: {out}");
}

#[test]
fn rsm_03_release_option_unwrap_before_interface_dispatch_fails() {
    let out = assert_unhandled_fault(
        r#"
interface MaybeReader { fn read(self) -> i64; }
class MaybeReaderImpl implements MaybeReader {
    pub value: i64;
    pub fn read(self) -> i64 { return self.value; }
}
fn main() {
    let reader: Option<MaybeReader> = None;
    println(reader.unwrap().read());
}
"#,
        true,
        "called `Option::unwrap()` on a `None` value",
    );
    assert!(out.contains(" at "), "missing source location: {out}");
}

#[test]
fn rsm_04_closed_recv_diagnostic_obeys_build_mode_location_policy() {
    let debug = assert_unhandled_fault(CLOSED_RECV_SOURCE, false, "recv on closed empty channel");
    let release = assert_unhandled_fault(CLOSED_RECV_SOURCE, true, "recv on closed empty channel");
    assert!(
        debug.contains(" at "),
        "debug missing source location: {debug}"
    );
    assert!(debug.contains(".wi:"), "debug missing source file: {debug}");
    assert!(
        release.contains(" at ") && release.contains(".wi:"),
        "release missing originating fault coordinates: {release}"
    );
}

#[test]
fn rsm_05_select_recv_arm_flushes_lexical_defer() {
    assert_async_output_with_test_sync(
        r#"
fn feed(channel: &mut Channel<i64>, selecting: i64) { while !test_task_parked(selecting) { yield(); } channel.send(7); }
fn main() {
    let channel = Channel<i64>::new();
    let feeder = (match channel { captured_argument0 => match test_current_task() { captured_argument1 => spawn (|| { let mut local_channel0=captured_argument0; feed(&mut local_channel0, captured_argument1) })() } });
    select {
        let value = channel.recv() => {
            defer println("recv-defer");
            println(value);
        }
        sleep(60000) => { println("timeout"); }
    }
    feeder.join();
    println("after");
}
"#,
        &[],
        "7\nrecv-defer\nafter\n",
    );
}

#[test]
fn rsm_06_select_send_arm_flushes_lexical_defer() {
    assert_async_output(
        r#"
fn main() {
    let channel = Channel<i64>::with_capacity(1);
    select {
        channel.send(8) => {
            defer println("send-defer");
            println("send-body");
        }
    }
    println(channel.recv());
}
"#,
        &[],
        "send-body\nsend-defer\n8\n",
    );
}

#[test]
fn rsm_07_select_timeout_arm_flushes_lexical_defer() {
    assert_async_output(
        r#"
fn main() {
    let channel = Channel<i64>::new();
    select {
        let value = channel.recv() => { println(value); }
        sleep(1) => {
            defer println("timeout-defer");
            println("timeout-body");
        }
    }
    println("after");
}
"#,
        &[],
        "timeout-body\ntimeout-defer\nafter\n",
    );
}

#[test]
fn rsm_08_select_task_arm_flushes_lexical_defer() {
    assert_async_output_with_test_sync(
        r#"
fn value(selecting: i64) -> i64 { while !test_task_parked(selecting) { yield(); } return 9; }
fn main() {
    let task = spawn value(test_current_task());
    select {
        let result = task.join() => {
            defer println("task-defer");
            println(result);
        }
        sleep(60000) => { println("timeout"); }
    }
    println("after");
}
"#,
        &[],
        "9\ntask-defer\nafter\n",
    );
}

#[test]
fn rsm_09_select_default_arm_flushes_lexical_defer() {
    assert_async_output(
        r#"
fn main() {
    let channel = Channel<i64>::new();
    select {
        let value = channel.recv() => { println(value); }
        default => {
            defer println("default-defer");
            println("default-body");
        }
    }
    println("after");
}
"#,
        &[],
        "default-body\ndefault-defer\nafter\n",
    );
}

#[test]
fn rsm_10_non_selected_select_arm_does_not_register_defer() {
    assert_async_output(
        r#"
fn main() {
    let channel = Channel<i64>::with_capacity(1);
    channel.send(3);
    select {
        let value = channel.recv() => {
            defer println("selected-defer");
            println(value);
        }
        sleep(60000) => { defer println("wrong-timeout-defer"); }
    }
}
"#,
        &[],
        "3\nselected-defer\n",
    );
}

#[test]
fn rsm_11_select_string_binding_survives_gc_stress_until_defer() {
    assert_async_output_with_test_sync(
        r#"
fn feed(channel: &mut Channel<String>, selecting: i64) {
    while !test_task_parked(selecting) { yield(); }
    channel.send("sel" + "ect");
}
fn main() {
    let channel = Channel<String>::new();
    let feeder = (match channel { captured_argument0 => match test_current_task() { captured_argument1 => spawn (|| { let mut local_channel0=captured_argument0; feed(&mut local_channel0, captured_argument1) })() } });
    select {
        let value = channel.recv() => {
            defer println(value);
            let noise = "g" + "c";
            println(noise);
        }
        sleep(60000) => { println("timeout"); }
    }
    feeder.join();
}
"#,
        &[("WILLOW_GC_STRESS", "alloc"), ("WILLOW_TASK_BUDGET", "1")],
        "gc\nselect\n",
    );
}

#[test]
fn rsm_12_cancel_inside_selected_arm_runs_pending_defer() {
    assert_async_output_with_test_sync(
        r#"
fn selected(ready: &mut Channel<i64>) {
    let channel = Channel<i64>::with_capacity(1);
    channel.send(1);
    select {
        let value = channel.recv() => {
            defer println("selected-cleanup");
            println(value);
            ready.send(1); ready.send(test_current_task());
            let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv();
        }
    }
}
fn main() {
    let ready = Channel<i64>::with_capacity(2);
    let task = spawn (|| { let mut local_channel0 = ready; selected(&mut local_channel0) })();
    ready.recv();
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    task.cancel();
    task.join_result();
    println(task.is_cancelled());
}
"#,
        &[("WILLOW_WORKERS", "4")],
        "1\nselected-cleanup\ntrue\n",
    );
}

#[test]
fn rsm_13_completed_select_arm_defer_is_not_rerun_on_cancel() {
    assert_async_output_with_test_sync(
        r#"
fn selected(ready: &mut Channel<i64>) {
    let channel = Channel<i64>::with_capacity(1);
    channel.send(1);
    select {
        let value = channel.recv() => {
            defer println("once");
            println(value);
        }
    }
    ready.send(1); ready.send(test_current_task());
    let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv();
}
fn main() {
    let ready = Channel<i64>::with_capacity(2);
    let task = spawn (|| { let mut local_channel0 = ready; selected(&mut local_channel0) })();
    ready.recv();
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    task.cancel();
    task.join_result();
    println(task.is_cancelled());
}
"#,
        &[("WILLOW_WORKERS", "4")],
        "1\nonce\ntrue\n",
    );
}

#[test]
fn rsm_14_while_normal_iterations_flush_per_iteration() {
    assert_async_output(
        r#"
fn show(value: i64) { println(value); }
fn main() {
    let mut i = 0;
    while i < 3 {
        defer show(i);
        yield();
        i = i + 1;
    }
    println(9);
}
"#,
        &[("WILLOW_TASK_BUDGET", "1")],
        "0\n1\n2\n9\n",
    );
}

#[test]
fn rsm_15_while_continue_flushes_current_iteration() {
    assert_async_output(
        r#"
fn show(value: i64) { println(value); }
fn main() {
    let mut i = 0;
    while i < 3 {
        let current = i;
        i = i + 1;
        defer show(current);
        if current == 1 { continue; }
        println(7);
    }
}
"#,
        &[],
        "7\n0\n1\n7\n2\n",
    );
}

#[test]
fn rsm_16_while_break_flushes_before_outer_scope() {
    assert_async_output(
        r#"
fn show(value: i64) { println(value); }
fn main() {
    defer show(9);
    let mut i = 0;
    while i < 3 {
        defer show(i);
        if i == 1 { break; }
        i = i + 1;
    }
    println(8);
}
"#,
        &[],
        "0\n1\n8\n9\n",
    );
}

#[test]
fn rsm_17_cancel_inside_while_runs_active_iteration_defer() {
    assert_async_output_with_test_sync(
        r#"
fn waiting(ready: &mut Channel<i64>) {
    let mut i = 0;
    while i < 2 {
        defer println("while-cleanup");
        ready.send(1); ready.send(test_current_task());
        let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv();
        i = i + 1;
    }
}
fn main() {
    let ready = Channel<i64>::with_capacity(2);
    let task = spawn (|| { let mut local_channel0 = ready; waiting(&mut local_channel0) })();
    ready.recv();
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    task.cancel();
    task.join_result();
    println(task.is_cancelled());
}
"#,
        &[("WILLOW_WORKERS", "4")],
        "while-cleanup\ntrue\n",
    );
}

#[test]
fn rsm_18_nested_while_scopes_unwind_inner_before_outer() {
    assert_async_output(
        r#"
fn show(value: i64) { println(value); }
fn main() {
    let mut outer = 0;
    while outer < 2 {
        defer show(100 + outer);
        let mut inner = 0;
        while inner < 2 {
            defer show(10 * outer + inner);
            inner = inner + 1;
        }
        outer = outer + 1;
    }
}
"#,
        &[],
        "0\n1\n100\n10\n11\n101\n",
    );
}

#[test]
fn rsm_19_cancel_before_while_defer_registration_runs_nothing() {
    assert_async_output_with_test_sync(
        r#"
fn waiting(ready: &mut Channel<i64>) {
    let mut active = true;
    while active {
        ready.send(1); ready.send(test_current_task());
        let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv();
        defer println("not-registered");
        active = false;
    }
}
fn main() {
    let ready = Channel<i64>::with_capacity(2);
    let task = spawn (|| { let mut local_channel0 = ready; waiting(&mut local_channel0) })();
    ready.recv();
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    task.cancel();
    task.join_result();
    println(task.is_cancelled());
}
"#,
        &[("WILLOW_WORKERS", "4")],
        "true\n",
    );
}

#[test]
fn rsm_20_while_string_capture_survives_gc_stress() {
    assert_async_output(
        r#"
fn main() {
    let mut i = 0;
    while i < 3 {
        let text = "item-" + i.to_string();
        defer println(text);
        let noise = "a" + "b";
        println(noise);
        yield();
        i = i + 1;
    }
}
"#,
        &[("WILLOW_GC_STRESS", "alloc"), ("WILLOW_TASK_BUDGET", "1")],
        "ab\nitem-0\nab\nitem-1\nab\nitem-2\n",
    );
}

fn absent_i64_array_program(operation: &str) -> String {
    format!(
        r#"
import std::collections::Array;
fn missing_array() -> Option<Array<i64>> {{
    return None;
}}
fn main() {{
    let values = missing_array().unwrap();
    {operation}
}}
"#,
    )
}

#[test]
fn rsm_21_absent_array_must_be_unwrapped_before_len() {
    assert_unhandled_fault(
        &absent_i64_array_program("println(values.len());"),
        false,
        "called `Option::unwrap()` on a `None` value",
    );
}

#[test]
fn rsm_22_absent_array_must_be_unwrapped_before_index_read() {
    assert_unhandled_fault(
        &absent_i64_array_program("println(values[0]);"),
        false,
        "called `Option::unwrap()` on a `None` value",
    );
}

#[test]
fn rsm_23_absent_array_must_be_unwrapped_before_index_assignment() {
    assert_unhandled_fault(
        &absent_i64_array_program("values[0] = 9;"),
        false,
        "called `Option::unwrap()` on a `None` value",
    );
}

#[test]
fn rsm_24_absent_array_must_be_unwrapped_before_push() {
    assert_unhandled_fault(
        &absent_i64_array_program("values.push(9);"),
        false,
        "called `Option::unwrap()` on a `None` value",
    );
}

#[test]
fn rsm_25_absent_array_must_be_unwrapped_before_pop() {
    assert_unhandled_fault(
        &absent_i64_array_program("println(values.pop());"),
        false,
        "called `Option::unwrap()` on a `None` value",
    );
}

#[test]
fn rsm_26_absent_array_must_be_unwrapped_before_freeze() {
    assert_unhandled_fault(
        &absent_i64_array_program("println(values.freeze().len());"),
        false,
        "called `Option::unwrap()` on a `None` value",
    );
}

#[test]
fn rsm_27_absent_array_must_be_unwrapped_before_to_string() {
    assert_unhandled_fault(
        &absent_i64_array_program("println(values.to_string());"),
        false,
        "called `Option::unwrap()` on a `None` value",
    );
}

#[test]
fn rsm_28_absent_array_must_be_unwrapped_before_element_reference() {
    assert_unhandled_fault(
        &absent_i64_array_program("write(&mut values[0]);").replacen(
            "fn main()",
            "fn write(value: &mut i64) { value = 9; }\nfn main()",
            1,
        ),
        false,
        "called `Option::unwrap()` on a `None` value",
    );
}

#[test]
fn rsm_29_absent_reference_array_must_be_unwrapped_before_pop() {
    assert_unhandled_fault(
        r#"
import std::collections::Array;
fn main() {
    let maybe_values: Option<Array<String>> = None;
    let values = maybe_values.unwrap();
    println(values.pop());
}
"#,
        false,
        "called `Option::unwrap()` on a `None` value",
    );
}

#[test]
fn rsm_30_release_absent_array_must_be_unwrapped_before_len() {
    assert_unhandled_fault(
        &absent_i64_array_program("println(values.len());"),
        true,
        "called `Option::unwrap()` on a `None` value",
    );
}

#[test]
fn rsm_31_indexing_an_absent_array_faults_on_the_unwrap() {
    let source = absent_i64_array_program("println(values[0]);");
    let (out, ok) = compile_with_env_and_run_combined(&source, &[]);
    assert!(!ok, "the program must fault: {out}");
    assert!(
        out.contains("called `Option::unwrap()` on a `None` value"),
        "wrong failure: {out}"
    );
}

#[test]
fn rsm_32_direct_full_bounded_send_fails_without_recovery() {
    assert_unhandled_fault(
        r#"
fn main() {
    let channel = Channel<i64>::with_capacity(1);
    channel.send(1);
    channel.send(2);
}
"#,
        false,
        "runtime deadlock: task 1 (main) blocked on channel/select",
    );
}

#[test]
fn rsm_33_async_match_payload_can_be_captured_by_defer() {
    assert_async_output(
        r#"
fn show(value: Option<String>) {
    match value {
        Some(text) => {
            defer println(text);
            let noise = "g" + "c";
            println(noise);
        },
        None => { println("none"); }
    }
    yield();
}
fn main() { show(Some("pay" + "load")); }
"#,
        &[("WILLOW_GC_STRESS", "alloc")],
        "gc\npayload\n",
    );
}

#[test]
fn rsm_34_async_match_object_receiver_can_be_captured_by_defer() {
    assert_async_output(
        r#"
class Label {
    pub text: String;
    pub fn show(self) { println(self.text); }
}
fn show(value: Option<Label>) {
    match value {
        Some(label) => { defer label.show(); println("body"); },
        None => { println("none"); }
    }
    yield();
}
fn main() { show(Some(new Label("object" + "-root"))); }
"#,
        &[("WILLOW_GC_STRESS", "alloc")],
        "body\nobject-root\n",
    );
}

#[test]
fn rsm_35_multiple_gc_operands_survive_nested_cancel_cleanup() {
    assert_async_output_with_test_sync(
        r#"
fn cleanup(first: String, second: String) { println(first + second); }
fn waiting(ready: &mut Channel<i64>) {
    if true {
        let first = "left" + "-";
        let second = "right" + "!";
        defer cleanup(first, second);
        ready.send(1); ready.send(test_current_task());
        let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv();
    }
}
fn main() {
    let ready = Channel<i64>::with_capacity(2);
    let task = spawn (|| { let mut local_channel0 = ready; waiting(&mut local_channel0) })();
    ready.recv();
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    task.cancel();
    task.join_result();
    println(task.is_cancelled());
}
"#,
        &[("WILLOW_WORKERS", "4"), ("WILLOW_GC_STRESS", "alloc")],
        "left-right!\ntrue\n",
    );
}

#[test]
fn rsm_36_async_lexical_defer_works_in_release_mode() {
    let (out, ok) = compile_and_run_release(
        r#"
fn main() {
    let mut i = 0;
    while i < 3 {
        defer println(i);
        yield();
        i = i + 1;
    }
}
"#,
    );
    assert!(ok, "release async defer failed: {out}");
    assert_eq!(out, "0\n1\n2\n");
}

#[test]
fn rsm_37_eight_workers_run_each_task_defer_once() {
    let source = r#"
fn worker(tag: i64) -> i64 {
    defer println(tag);
    yield();
    return tag;
}
fn main() {
    let a = spawn worker(1);
    let b = spawn worker(2);
    let c = spawn worker(3);
    let d = spawn worker(4);
    let e = spawn worker(5);
    let f = spawn worker(6);
    let g = spawn worker(7);
    let h = spawn worker(8);
    println(a.join() + b.join() + c.join() + d.join() + e.join() + f.join() + g.join() + h.join());
}
"#;
    let (out, ok, timed_out) =
        compile_and_run_with_env_timeout(source, &[("WILLOW_WORKERS", "8")], ASYNC_TIMEOUT);
    assert!(!timed_out, "worker fixture timed out: {out}");
    assert!(ok, "worker fixture failed: {out}");
    let mut lines = out.lines().collect::<Vec<_>>();
    let total = lines.pop().expect("sum output");
    assert_eq!(total, "36");
    lines.sort_unstable();
    assert_eq!(lines, ["1", "2", "3", "4", "5", "6", "7", "8"]);
}

#[test]
fn rsm_38_gc_all_and_one_poll_budget_keep_defer_operands_alive() {
    assert_async_output(
        r#"
fn main() {
    let mut i = 0;
    while i < 5 {
        let value = "v" + i.to_string();
        defer println(value);
        yield();
        i = i + 1;
    }
}
"#,
        &[("WILLOW_GC_STRESS", "all"), ("WILLOW_TASK_BUDGET", "1")],
        "v0\nv1\nv2\nv3\nv4\n",
    );
}

#[test]
fn rsm_39_tiny_quantum_preserves_while_defer_scope() {
    assert_async_output(
        r#"
fn main() {
    let mut total = 0;
    let mut i = 0;
    while i < 2000 {
        if i % 500 == 0 { defer println(i); }
        total = total + i;
        i = i + 1;
    }
    println(total);
}
"#,
        &[("WILLOW_WORKERS", "4"), ("WILLOW_TIME_QUANTUM_MS", "1")],
        "0\n500\n1000\n1500\n1999000\n",
    );
}

#[test]
fn rsm_40_selected_arm_gc_binding_survives_workers_and_preemption() {
    assert_async_output_with_test_sync(
        r#"
fn feed(channel: &mut Channel<String>, ready: &mut Channel<i64>) {
    let selecting = ready.recv();
    while !test_task_parked(selecting) { yield(); }
    channel.send("multi" + "worker");
}
fn choose(channel: &mut Channel<String>, ready: &mut Channel<i64>) {
    ready.send(test_current_task());
    select {
        let value = channel.recv() => {
            defer println(value);
            let noise = "pre" + "empt";
            println(noise);
        }
        sleep(60000) => { println("timeout"); }
    }
}
fn main() {
    let channel = Channel<String>::new();
    let ready = Channel<i64>::new();
    let producer = spawn (|| { let mut local_channel0 = channel; let mut local_channel1 = ready; feed(&mut local_channel0, &mut local_channel1) })();
    let consumer = spawn (|| { let mut local_channel0 = channel; let mut local_channel1 = ready; choose(&mut local_channel0, &mut local_channel1) })();
    consumer.join();
    producer.join();
}
"#,
        &[
            ("WILLOW_WORKERS", "4"),
            ("WILLOW_TIME_QUANTUM_MS", "1"),
            ("WILLOW_GC_STRESS", "alloc"),
        ],
        "preempt\nmultiworker\n",
    );
}

#[test]
fn rsm_41_option_unwrap_before_field_assignment_fails() {
    let out = assert_unhandled_fault(
        r#"
class AssignNode { pub value: i64; }
fn main() {
    let node: Option<AssignNode> = None;
    node.unwrap().value = 3;
}
"#,
        false,
        "called `Option::unwrap()` on a `None` value",
    );
    assert!(out.contains(" at "), "missing assignment location: {out}");
}

#[test]
fn rsm_42_release_none_returned_from_helper_requires_unwrap() {
    assert_unhandled_fault(
        r#"
class ReturnNode { pub value: i64; }
fn missing() -> Option<ReturnNode> {
    return None;
}
fn main() { println(missing().unwrap().value); }
"#,
        true,
        "called `Option::unwrap()` on a `None` value",
    );
}

#[test]
fn rsm_43_async_none_unwrap_after_suspension_fails() {
    assert_unhandled_fault(
        r#"
class AsyncNilNode { pub value: i64; }
fn main() {
    yield();
    let node: Option<AsyncNilNode> = None;
    println(node.unwrap().value);
}
"#,
        false,
        "called `Option::unwrap()` on a `None` value",
    );
}

#[test]
fn rsm_44_nested_optional_field_requires_inner_unwrap() {
    let out = assert_unhandled_fault(
        r#"
class ChildNode { pub value: i64; }
class ParentNode { pub child: Option<ChildNode>; }
fn main() {
    let parent = new ParentNode(None);
    println(parent.child.unwrap().value);
}
"#,
        false,
        "called `Option::unwrap()` on a `None` value",
    );
    assert!(out.contains(" at "), "missing unwrap location: {out}");
}

#[test]
fn rsm_45_release_option_method_after_match_does_not_false_positive() {
    let (out, ok) = compile_and_run_release(
        r#"
class NarrowNode {
    pub value: i64;
    pub fn read(self) -> i64 { return self.value; }
}
fn read(node: Option<NarrowNode>) -> i64 {
    match node {
        Some(value) => return value.read(),
        None => return -1,
    }
}
fn main() {
    println(read(Some(new NarrowNode(7))));
    println(read(None));
}
"#,
    );
    assert!(ok, "release Option match failed: {out}");
    assert_eq!(out, "7\n-1\n");
}

#[test]
fn rsm_46_option_unwrap_fault_names_the_unwrap() {
    let source = r#"
class BackendNilNode { pub value: i64; }
fn read(node: Option<BackendNilNode>) -> i64 { return node.unwrap().value; }
fn main() {
    println(read(None));
}
"#;
    let (out, ok) = compile_with_env_and_run_combined(source, &[]);
    assert!(!ok, "the unwrap of a `None` unexpectedly succeeded: {out}");
    assert!(out.contains("Option::unwrap"), "wrong failure: {out}");
}

#[test]
fn rsm_48_option_unwrap_precedes_field_load_under_gc_stress() {
    assert_unhandled_fault(
        r#"
class StressNilNode { pub text: String; }
fn main() {
    let noise = "before" + "-fault";
    println(noise);
    let node: Option<StressNilNode> = None;
    println(node.unwrap().text);
}
"#,
        false,
        "called `Option::unwrap()` on a `None` value",
    );
}

#[test]
fn rsm_49_select_arm_multiple_defers_are_lifo() {
    assert_async_output(
        r#"
fn main() {
    let channel = Channel<i64>::with_capacity(1);
    channel.send(1);
    select {
        let value = channel.recv() => {
            defer println("first");
            defer println("second");
            println(value);
        }
    }
}
"#,
        &[],
        "1\nsecond\nfirst\n",
    );
}

#[test]
fn rsm_50_return_from_select_arm_unwinds_arm_and_function_scopes() {
    assert_async_output(
        r#"
fn choose() -> i64 {
    defer println("function");
    let channel = Channel<i64>::with_capacity(1);
    channel.send(5);
    select {
        let value = channel.recv() => {
            defer println("arm");
            return value;
        }
    }
    return 0;
}
fn main() { println(choose()); }
"#,
        &[],
        "arm\nfunction\n5\n",
    );
}

#[test]
fn rsm_51_try_from_select_arm_unwinds_arm_and_function_scopes() {
    assert_async_output(
        r#"
fn fail() -> Result<i64, String> { return Err("select-error"); }
fn choose() -> Result<i64, String> {
    defer println("function");
    let channel = Channel<i64>::new();
    select {
        let value = channel.recv() => { return Ok(value); }
        default => {
            defer println("arm");
            let value = fail()?;
            return Ok(value);
        }
    }
    return Ok(0);
}
fn main() {
    match choose() {
        Ok(value) => println(value),
        Err(error) => println(error)
    }
}
"#,
        &[],
        "arm\nfunction\nselect-error\n",
    );
}

#[test]
fn rsm_52_continue_from_select_arm_flushes_before_next_iteration() {
    assert_async_output(
        r#"
fn main() {
    let mut i = 0;
    while i < 3 {
        let channel = Channel<i64>::with_capacity(1);
        channel.send(i);
        i = i + 1;
        select {
            let value = channel.recv() => {
                defer println(value);
                continue;
            }
        }
    }
    println("done");
}
"#,
        &[],
        "0\n1\n2\ndone\n",
    );
}

#[test]
fn rsm_53_break_from_select_arm_flushes_before_loop_exit() {
    assert_async_output(
        r#"
fn main() {
    let channel = Channel<i64>::with_capacity(1);
    channel.send(4);
    while true {
        defer println("loop");
        select {
            let value = channel.recv() => {
                defer println(value);
                break;
            }
        }
    }
    println("done");
}
"#,
        &[],
        "4\nloop\ndone\n",
    );
}

#[test]
fn rsm_54_nested_select_arms_unwind_inner_before_outer() {
    assert_async_output(
        r#"
fn main() {
    let first = Channel<i64>::with_capacity(1);
    let second = Channel<i64>::with_capacity(1);
    first.send(1);
    second.send(2);
    select {
        let one = first.recv() => {
            defer println(one);
            select {
                let two = second.recv() => {
                    defer println(two);
                    println("body");
                }
            }
        }
    }
}
"#,
        &[],
        "body\n2\n1\n",
    );
}

#[test]
fn rsm_55_repeated_select_site_consumes_each_defer_instance() {
    assert_async_output(
        r#"
fn main() {
    let mut i = 0;
    while i < 3 {
        let channel = Channel<i64>::with_capacity(1);
        channel.send(i);
        select {
            let value = channel.recv() => {
                defer println(value);
                println("body");
            }
        }
        i = i + 1;
    }
}
"#,
        &[],
        "body\n0\nbody\n1\nbody\n2\n",
    );
}

#[test]
fn rsm_56_cancel_inside_timeout_arm_runs_pending_defer() {
    assert_async_output_with_test_sync(
        r#"
fn waiting(ready: &mut Channel<i64>) {
    let channel = Channel<i64>::new();
    select {
        let value = channel.recv() => { println(value); }
        sleep(1) => {
            defer println("timeout-cleanup");
            ready.send(1); ready.send(test_current_task());
            let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv();
        }
    }
}
fn main() {
    let ready = Channel<i64>::with_capacity(2);
    let task = spawn (|| { let mut local_channel0 = ready; waiting(&mut local_channel0) })();
    ready.recv();
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    task.cancel();
    task.join_result();
    println(task.is_cancelled());
}
"#,
        &[("WILLOW_WORKERS", "4")],
        "timeout-cleanup\ntrue\n",
    );
}

#[test]
fn rsm_57_cancel_inside_default_arm_runs_pending_defer() {
    assert_async_output_with_test_sync(
        r#"
fn waiting(ready: &mut Channel<i64>) {
    let channel = Channel<i64>::new();
    select {
        let value = channel.recv() => { println(value); }
        default => {
            defer println("default-cleanup");
            ready.send(1); ready.send(test_current_task());
            let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv();
        }
    }
}
fn main() {
    let ready = Channel<i64>::with_capacity(2);
    let task = spawn (|| { let mut local_channel0 = ready; waiting(&mut local_channel0) })();
    ready.recv();
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    task.cancel();
    task.join_result();
    println(task.is_cancelled());
}
"#,
        &[("WILLOW_WORKERS", "4")],
        "default-cleanup\ntrue\n",
    );
}

#[test]
fn rsm_58_non_selected_gc_arm_does_not_keep_stale_defer() {
    assert_async_output(
        r#"
fn main() {
    let ready = Channel<String>::with_capacity(1);
    let blocked = Channel<String>::new();
    ready.send("chosen" + "-value");
    select {
        let value = ready.recv() => { defer println(value); }
        let value = blocked.recv() => { defer println(value); }
    }
    let noise = "after" + "-gc";
    println(noise);
}
"#,
        &[("WILLOW_GC_STRESS", "alloc")],
        "chosen-value\nafter-gc\n",
    );
}

#[test]
fn rsm_59_select_send_arm_defer_keeps_string_operand_alive() {
    assert_async_output(
        r#"
fn main() {
    let channel = Channel<String>::with_capacity(1);
    let payload = "send" + "-value";
    select {
        channel.send(payload) => {
            defer println(payload);
            let noise = "g" + "c";
            println(noise);
        }
    }
    println(channel.recv());
}
"#,
        &[("WILLOW_GC_STRESS", "alloc")],
        "gc\nsend-value\nsend-value\n",
    );
}

#[test]
fn rsm_60_select_task_string_binding_survives_gc_stress() {
    assert_async_output_with_test_sync(
        r#"
fn value(selecting: i64) -> String { while !test_task_parked(selecting) { yield(); } return "task" + "-value"; }
fn main() {
    let task = spawn value(test_current_task());
    select {
        let result = task.join() => {
            defer println(result);
            let noise = "g" + "c";
            println(noise);
        }
        sleep(60000) => { println("timeout"); }
    }
}
"#,
        &[("WILLOW_GC_STRESS", "alloc"), ("WILLOW_TASK_BUDGET", "1")],
        "gc\ntask-value\n",
    );
}

#[test]
fn rsm_61_zero_iteration_while_registers_no_defer() {
    assert_async_output(
        r#"
fn main() {
    let mut active = false;
    while active {
        defer println("wrong");
        active = false;
    }
    println("done");
}
"#,
        &[],
        "done\n",
    );
}

#[test]
fn rsm_62_return_from_while_unwinds_iteration_and_function() {
    assert_async_output(
        r#"
fn value() -> i64 {
    defer println("function");
    while true {
        defer println("iteration");
        return 12;
    }
    return 0;
}
fn main() { println(value()); }
"#,
        &[],
        "iteration\nfunction\n12\n",
    );
}

#[test]
fn rsm_63_try_from_while_unwinds_iteration_and_function() {
    assert_async_output(
        r#"
fn fail() -> Result<i64, String> { return Err("while-error"); }
fn value() -> Result<i64, String> {
    defer println("function");
    let mut active = true;
    while active {
        defer println("iteration");
        let number = fail()?;
        active = false;
        return Ok(number);
    }
    return Ok(0);
}
fn main() {
    match value() {
        Ok(number) => println(number),
        Err(error) => println(error)
    }
}
"#,
        &[],
        "iteration\nfunction\nwhile-error\n",
    );
}

#[test]
fn rsm_64_while_iteration_multiple_defers_are_lifo() {
    assert_async_output(
        r#"
fn main() {
    let mut i = 0;
    while i < 2 {
        defer println("first");
        defer println("second");
        println(i);
        i = i + 1;
    }
}
"#,
        &[],
        "0\nsecond\nfirst\n1\nsecond\nfirst\n",
    );
}

#[test]
fn rsm_65_inner_while_break_does_not_flush_outer_early() {
    assert_async_output(
        r#"
fn main() {
    let mut outer = 0;
    while outer < 1 {
        defer println("outer");
        while true {
            defer println("inner");
            break;
        }
        println("after-inner");
        outer = outer + 1;
    }
}
"#,
        &[],
        "inner\nafter-inner\nouter\n",
    );
}

#[test]
fn rsm_66_cancel_second_while_iteration_does_not_rerun_first() {
    assert_async_output_with_test_sync(
        r#"
fn waiting(ready: &mut Channel<i64>) {
    let mut i = 0;
    while i < 3 {
        defer println(i);
        if i == 1 { ready.send(1); ready.send(test_current_task()); let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv(); }
        i = i + 1;
    }
}
fn main() {
    let ready = Channel<i64>::with_capacity(2);
    let task = spawn (|| { let mut local_channel0 = ready; waiting(&mut local_channel0) })();
    ready.recv();
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    task.cancel();
    task.join_result();
    println(task.is_cancelled());
}
"#,
        &[("WILLOW_WORKERS", "4")],
        "0\n1\ntrue\n",
    );
}

#[test]
fn rsm_67_cancel_nested_while_unwinds_inner_then_outer() {
    assert_async_output_with_test_sync(
        r#"
fn waiting(ready: &mut Channel<i64>) {
    let mut outer = 0;
    while outer < 1 {
        defer println("outer");
        while true {
            defer println("inner");
            ready.send(1); ready.send(test_current_task());
            let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv();
        }
    }
}
fn main() {
    let ready = Channel<i64>::with_capacity(2);
    let task = spawn (|| { let mut local_channel0 = ready; waiting(&mut local_channel0) })();
    ready.recv();
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    task.cancel();
    task.join_result();
    println(task.is_cancelled());
}
"#,
        &[("WILLOW_WORKERS", "4")],
        "inner\nouter\ntrue\n",
    );
}

#[test]
fn rsm_68_while_class_receiver_survives_gc_stress_cancel() {
    assert_async_output_with_test_sync(
        r#"
class CleanupLabel {
    pub text: String;
    pub fn show(self) { println(self.text); }
}
fn waiting(ready: &mut Channel<i64>) {
    let mut active = true;
    while active {
        let label = new CleanupLabel("class" + "-cleanup");
        defer label.show();
        ready.send(1); ready.send(test_current_task());
        let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv();
        active = false;
    }
}
fn main() {
    let ready = Channel<i64>::with_capacity(2);
    let task = spawn (|| { let mut local_channel0 = ready; waiting(&mut local_channel0) })();
    ready.recv();
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    task.cancel();
    task.join_result();
    println(task.is_cancelled());
}
"#,
        &[("WILLOW_WORKERS", "4"), ("WILLOW_GC_STRESS", "alloc")],
        "class-cleanup\ntrue\n",
    );
}

#[test]
fn rsm_69_while_array_operand_survives_gc_stress() {
    assert_async_output(
        r#"
import std::collections::Array;
fn show(values: Array<String>) { println(values.to_string()); }
fn main() {
    let mut i = 0;
    while i < 2 {
        let values: Array<String> = ["v" + i.to_string()];
        defer show(values);
        let noise = "g" + "c";
        println(noise);
        yield();
        i = i + 1;
    }
}
"#,
        &[("WILLOW_GC_STRESS", "alloc"), ("WILLOW_TASK_BUDGET", "1")],
        "gc\n[\"v0\"]\ngc\n[\"v1\"]\n",
    );
}

#[test]
fn rsm_70_release_while_break_continue_scope_is_correct() {
    let (out, ok) = compile_and_run_release(
        r#"
fn main() {
    let mut i = 0;
    while i < 4 {
        let current = i;
        i = i + 1;
        defer println(current);
        if current == 1 { continue; }
        if current == 2 { break; }
        println("body");
    }
    println("done");
}
"#,
    );
    assert!(ok, "release loop defer failed: {out}");
    assert_eq!(out, "body\n0\n1\n2\ndone\n");
}

#[test]
fn rsm_71_release_absent_array_index_requires_unwrap() {
    assert_unhandled_fault(
        &absent_i64_array_program("println(values[0]);"),
        true,
        "called `Option::unwrap()` on a `None` value",
    );
}

#[test]
fn rsm_72_release_absent_array_to_string_requires_unwrap() {
    assert_unhandled_fault(
        &absent_i64_array_program("println(values.to_string());"),
        true,
        "called `Option::unwrap()` on a `None` value",
    );
}

#[test]
fn rsm_73_async_absent_array_after_await_requires_unwrap() {
    assert_unhandled_fault(
        r#"
import std::collections::Array;
fn main() {
    yield();
    let maybe_values: Option<Array<i64>> = None;
    let values = maybe_values.unwrap();
    println(values.len());
}
"#,
        false,
        "called `Option::unwrap()` on a `None` value",
    );
}

#[test]
fn rsm_74_absent_array_must_be_unwrapped_before_helper_call() {
    assert_unhandled_fault(
        r#"
import std::collections::Array;
fn read(values: Array<i64>) -> i64 { return values[0]; }
fn main() {
    let values: Option<Array<i64>> = None;
    println(read(values.unwrap()));
}
"#,
        false,
        "called `Option::unwrap()` on a `None` value",
    );
}

#[test]
fn rsm_75_absence_check_precedes_negative_index_check() {
    let out = assert_unhandled_fault(
        &absent_i64_array_program("println(values[-1]);"),
        false,
        "called `Option::unwrap()` on a `None` value",
    );
    assert!(
        !out.contains("length is"),
        "absence must be diagnosed before bounds: {out}"
    );
}

#[test]
fn rsm_76_absent_reference_array_to_string_requires_unwrap() {
    assert_unhandled_fault(
        r#"
import std::collections::Array;
fn main() {
    let values: Option<Array<String>> = None;
    println(values.unwrap().to_string());
}
"#,
        false,
        "called `Option::unwrap()` on a `None` value",
    );
}

#[test]
fn rsm_77_release_empty_open_channel_recv_fails() {
    assert_unhandled_fault(
        r#"
// A helper hides the fresh channel from the compile-time permanent-wait
// check so the permanent wait is reported by the runtime deadlock detector.
fn empty_channel() -> Channel<i64> {
    return Channel<i64>::new();
}

fn main() {
    let channel = empty_channel();
    println(channel.recv());
}
"#,
        true,
        "runtime deadlock: task 1 (main) blocked on channel/select",
    );
}

#[test]
fn rsm_78_release_invalid_channel_capacity_fails() {
    assert_unhandled_fault(
        "fn main() { let channel = Channel<i64>::with_capacity(0); channel.send(1); }",
        true,
        "channel capacity must be positive",
    );
}

#[test]
fn rsm_79_release_full_bounded_channel_send_fails() {
    assert_unhandled_fault(
        r#"
fn main() {
    let channel = Channel<i64>::with_capacity(1);
    channel.send(1);
    channel.send(2);
}
"#,
        true,
        "runtime deadlock: task 1 (main) blocked on channel/select",
    );
}

#[test]
fn rsm_80_release_bounded_channel_success_has_no_false_fault() {
    let (out, ok) = compile_and_run_release(
        r#"
fn main() {
    let channel = Channel<i64>::with_capacity(1);
    channel.send(7);
    println(channel.recv());
    channel.send(8);
    println(channel.recv());
}
"#,
    );
    assert!(ok, "release bounded channel failed: {out}");
    assert_eq!(out, "7\n8\n");
}

#[test]
fn rsm_81_release_send_on_closed_channel_panics() {
    let out = assert_unhandled_fault(
        r#"
fn main() {
    let channel = Channel<i64>::with_capacity(1);
    channel.close();
    channel.send(7);
    println("unreachable");
}
"#,
        true,
        "send on closed channel",
    );
    assert!(!out.contains("unreachable"), "{out}");
}

#[test]
fn rsm_82_full_reference_channel_send_fails_without_corrupting_diagnostic() {
    assert_unhandled_fault(
        r#"
fn main() {
    let channel = Channel<String>::with_capacity(1);
    channel.send("first" + "-value");
    channel.send("second" + "-value");
}
"#,
        false,
        "runtime deadlock: task 1 (main) blocked on channel/select",
    );
}

#[test]
fn rsm_83_async_bounded_send_parks_instead_of_raising() {
    assert_async_output_with_test_sync(
        r#"
fn producer(channel: &mut Channel<i64>, ready: &mut Channel<i64>) {
    channel.send(1);
    ready.send(test_current_task());
    channel.send(2);
}
fn main() {
    let channel = Channel<i64>::with_capacity(1);
    let ready = Channel<i64>::new();
    let task = spawn (|| { let mut local_channel0 = channel; let mut local_channel1 = ready; producer(&mut local_channel0, &mut local_channel1) })();
    let sending = ready.recv();
    while !test_task_parked(sending) { yield(); }
    println(channel.recv());
    println(channel.recv());
    task.join();
}
"#,
        &[("WILLOW_WORKERS", "8"), ("WILLOW_GC_STRESS", "scheduler")],
        "1\n2\n",
    );
}

#[test]
fn rsm_84_full_send_fault_names_the_blocked_send() {
    let source = r#"
fn main() {
    let channel = Channel<i64>::with_capacity(1);
    channel.send(1);
    channel.send(2);
}
"#;
    let (out, ok) = compile_with_env_and_run_combined(source, &[]);
    assert!(
        !ok,
        "the send on a full channel unexpectedly succeeded: {out}"
    );
    assert!(
        out.contains("runtime deadlock: task 1 (main) blocked on channel/select")
            && out.contains("SendWait"),
        "{out}"
    );
}

#[test]
fn rsm_85_absent_bool_array_to_string_requires_unwrap() {
    assert_unhandled_fault(
        r#"
import std::collections::Array;
fn main() {
    let values: Option<Array<bool>> = None;
    println(values.unwrap().to_string());
}
"#,
        false,
        "called `Option::unwrap()` on a `None` value",
    );
}

#[test]
fn rsm_86_select_defer_works_in_release_mode() {
    let (out, ok) = compile_and_run_release(
        r#"
fn main() {
    let channel = Channel<i64>::with_capacity(1);
    channel.send(6);
    select {
        let value = channel.recv() => { defer println("cleanup"); println(value); }
    }
}
"#,
    );
    assert!(ok, "release select defer failed: {out}");
    assert_eq!(out, "6\ncleanup\n");
}

#[test]
fn rsm_87_select_cancel_cleanup_survives_workers_and_scheduler_stress() {
    assert_async_output_with_test_sync(
        r#"
fn waiting(ready: &mut Channel<i64>) {
    let channel = Channel<i64>::with_capacity(1);
    channel.send(1);
    select {
        let value = channel.recv() => {
            defer println(value);
            ready.send(1); ready.send(test_current_task());
            let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv();
        }
    }
}
fn main() {
    let ready = Channel<i64>::with_capacity(2);
    let task = spawn (|| { let mut local_channel0 = ready; waiting(&mut local_channel0) })();
    ready.recv();
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    task.cancel();
    task.join_result();
    println(task.is_cancelled());
}
"#,
        &[("WILLOW_WORKERS", "8"), ("WILLOW_GC_STRESS", "scheduler")],
        "1\ntrue\n",
    );
}

#[test]
fn rsm_88_while_cancel_cleanup_survives_full_gc_stress() {
    assert_async_output_with_test_sync(
        r#"
fn waiting(ready: &mut Channel<i64>) {
    let mut active = true;
    while active {
        let value = "while" + "-gc";
        defer println(value);
        ready.send(1); ready.send(test_current_task());
        let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv();
        active = false;
    }
}
fn main() {
    let ready = Channel<i64>::with_capacity(2);
    let task = spawn (|| { let mut local_channel0 = ready; waiting(&mut local_channel0) })();
    ready.recv();
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    task.cancel();
    task.join_result();
    println(task.is_cancelled());
}
"#,
        &[("WILLOW_WORKERS", "4"), ("WILLOW_GC_STRESS", "all")],
        "while-gc\ntrue\n",
    );
}

#[test]
fn rsm_89_async_match_defer_works_in_release_mode() {
    let (out, ok) = compile_and_run_release(
        r#"
fn show(value: Option<String>) {
    match value {
        Some(text) => { defer println(text); println("body"); },
        None => { println("none"); }
    }
    yield();
}
fn main() { show(Some("release-match")); }
"#,
    );
    assert!(ok, "release match defer failed: {out}");
    assert_eq!(out, "body\nrelease-match\n");
}

#[test]
fn rsm_90_object_receiver_defers_survive_multiworker_gc_stress() {
    let source = r#"
class WorkerLabel {
    pub value: i64;
    pub fn show(self) { println(self.value); }
}
fn worker(tag: i64) -> i64 {
    let label = new WorkerLabel(tag);
    defer label.show();
    yield();
    return tag;
}
fn main() {
    let a = spawn worker(1);
    let b = spawn worker(2);
    let c = spawn worker(3);
    let d = spawn worker(4);
    let e = spawn worker(5);
    let f = spawn worker(6);
    let g = spawn worker(7);
    let h = spawn worker(8);
    println(a.join() + b.join() + c.join() + d.join() + e.join() + f.join() + g.join() + h.join());
}
"#;
    let (out, ok, timed_out) = compile_and_run_with_env_timeout(
        source,
        &[("WILLOW_WORKERS", "8"), ("WILLOW_GC_STRESS", "alloc")],
        ASYNC_TIMEOUT,
    );
    assert!(!timed_out, "object receiver fixture timed out: {out}");
    assert!(ok, "object receiver fixture failed: {out}");
    let mut lines = out.lines().collect::<Vec<_>>();
    let total = lines.pop().expect("sum output");
    assert_eq!(total, "36");
    lines.sort_unstable();
    assert_eq!(lines, ["1", "2", "3", "4", "5", "6", "7", "8"]);
}

// Cancellation tests use observed registration and completion handshakes.
// In the cases below, a channel identifies the exact construct:
// main cannot issue cancel until the child has reached the exact construct the
// test is about.  This keeps race regressions reproducible on slow CI hosts.

#[test]
fn rsm_91_cancel_after_sleep_registration_is_deterministic() {
    let (out, ok) = compile_and_run_with_virtual_time(
        r#"
fn waiting(ready: &mut Channel<i64>) {
    defer println("sleep-cleanup");
    ready.send(1); ready.send(test_current_task());
    sleep(30);
}
fn main() {
    test_set_time(0);
    let ready = Channel<i64>::with_capacity(2);
    let task = spawn (|| { let mut local_channel0 = ready; waiting(&mut local_channel0) })();
    println(ready.recv());
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    task.cancel();
    match task.join_result() {
        Ok(_) => println("completed"),
        Err(_) => println("cancelled")
    }
}
"#,
        &[("WILLOW_WORKERS", "1")],
    );
    assert!(ok, "{out}");
    assert_eq!(out, "1\nsleep-cleanup\ncancelled\n");
}

#[test]
fn rsm_92_cancel_after_recv_registration_is_deterministic() {
    assert_async_output_with_test_sync(
        r#"
fn waiting(ready: &mut Channel<i64>, blocked: &mut Channel<i64>) {
    defer println("recv-cleanup");
    ready.send(1); ready.send(test_current_task());
    println(blocked.recv());
}
fn main() {
    let ready = Channel<i64>::with_capacity(2);
    let blocked = Channel<i64>::new();
    let task = spawn (|| { let mut local_channel0 = ready; let mut local_channel1 = blocked; waiting(&mut local_channel0, &mut local_channel1) })();
    println(ready.recv());
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    task.cancel();
    match task.join_result() {
        Ok(_) => println("completed"),
        Err(_) => println("cancelled")
    }
}
"#,
        &[("WILLOW_WORKERS", "1")],
        "1\nrecv-cleanup\ncancelled\n",
    );
}

#[test]
fn rsm_93_cancelled_bounded_sender_releases_its_handoff() {
    assert_async_output_with_test_sync(
        r#"
fn waiting(ready: &mut Channel<i64>, target: &mut Channel<i64>) {
    defer println("send-cleanup");
    ready.send(1); ready.send(test_current_task());
    target.send(2);
}
fn main() {
    let ready = Channel<i64>::with_capacity(2);
    let target = Channel<i64>::with_capacity(1);
    target.send(7);
    let task = spawn (|| { let mut local_channel0 = ready; let mut local_channel1 = target; waiting(&mut local_channel0, &mut local_channel1) })();
    println(ready.recv());
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    task.cancel();
    match task.join_result() {
        Ok(_) => println("completed"),
        Err(_) => println("cancelled")
    }
    println(target.recv());
    target.send(9);
    println(target.recv());
}
"#,
        &[("WILLOW_WORKERS", "1")],
        "1\nsend-cleanup\ncancelled\n7\n9\n",
    );
}

#[test]
fn rsm_94_cancel_after_select_waiter_registration_is_deterministic() {
    assert_async_output_with_test_sync(
        r#"
fn waiting(ready: &mut Channel<i64>, blocked: &mut Channel<i64>) {
    defer println("function-cleanup");
    ready.send(1); ready.send(test_current_task());
    select {
        let value = blocked.recv() => { println(value); }
    }
}
fn main() {
    let ready = Channel<i64>::with_capacity(2);
    let blocked = Channel<i64>::new();
    let task = spawn (|| { let mut local_channel0 = ready; let mut local_channel1 = blocked; waiting(&mut local_channel0, &mut local_channel1) })();
    println(ready.recv());
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    task.cancel();
    match task.join_result() {
        Ok(_) => println("completed"),
        Err(_) => println("cancelled")
    }
}
"#,
        &[("WILLOW_WORKERS", "1")],
        "1\nfunction-cleanup\ncancelled\n",
    );
}

#[test]
fn rsm_95_cancel_after_entering_select_arm_is_deterministic() {
    assert_async_output_with_test_sync(
        r#"
fn waiting(ready: &mut Channel<i64>) {
    let selected = Channel<i64>::with_capacity(1);
    selected.send(4);
    select {
        let value = selected.recv() => {
            defer println("arm-cleanup");
            println(value);
            ready.send(1); ready.send(test_current_task());
            let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv();
        }
    }
}
fn main() {
    let ready = Channel<i64>::with_capacity(2);
    let task = spawn (|| { let mut local_channel0 = ready; waiting(&mut local_channel0) })();
    println(ready.recv());
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    task.cancel();
    match task.join_result() {
        Ok(_) => println("completed"),
        Err(_) => println("cancelled")
    }
}
"#,
        &[("WILLOW_WORKERS", "1")],
        "4\n1\narm-cleanup\ncancelled\n",
    );
}

#[test]
fn rsm_96_cancel_after_entering_while_iteration_is_deterministic() {
    assert_async_output_with_test_sync(
        r#"
fn waiting(ready: &mut Channel<i64>) {
    let mut active = true;
    while active {
        defer println("iteration-cleanup");
        ready.send(1); ready.send(test_current_task());
        let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv();
        active = false;
    }
}
fn main() {
    let ready = Channel<i64>::with_capacity(2);
    let task = spawn (|| { let mut local_channel0 = ready; waiting(&mut local_channel0) })();
    println(ready.recv());
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    task.cancel();
    match task.join_result() {
        Ok(_) => println("completed"),
        Err(_) => println("cancelled")
    }
}
"#,
        &[("WILLOW_WORKERS", "1")],
        "1\niteration-cleanup\ncancelled\n",
    );
}

#[test]
fn rsm_97_cancel_unwinds_nested_scopes_in_lifo_order() {
    assert_async_output_with_test_sync(
        r#"
fn waiting(ready: &mut Channel<i64>) {
    defer println("function-cleanup");
    if true {
        defer println("outer-cleanup");
        if true {
            defer println("inner-cleanup");
            ready.send(1); ready.send(test_current_task());
            let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv();
        }
    }
}
fn main() {
    let ready = Channel<i64>::with_capacity(2);
    let task = spawn (|| { let mut local_channel0 = ready; waiting(&mut local_channel0) })();
    println(ready.recv());
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    task.cancel();
    match task.join_result() {
        Ok(_) => println("completed"),
        Err(_) => println("cancelled")
    }
}
"#,
        &[("WILLOW_WORKERS", "1")],
        "1\ninner-cleanup\nouter-cleanup\nfunction-cleanup\ncancelled\n",
    );
}

#[test]
fn rsm_98_repeated_cancel_runs_cleanup_exactly_once() {
    assert_async_output_with_test_sync(
        r#"
fn waiting(ready: &mut Channel<i64>) {
    defer println("once");
    ready.send(1); ready.send(test_current_task());
    let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv();
}
fn main() {
    let ready = Channel<i64>::with_capacity(2);
    let task = spawn (|| { let mut local_channel0 = ready; waiting(&mut local_channel0) })();
    println(ready.recv());
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    task.cancel();
    task.cancel();
    task.cancel();
    match task.join_result() {
        Ok(_) => println("completed"),
        Err(_) => println("cancelled")
    }
    task.cancel();
    println(task.is_cancelled());
}
"#,
        &[("WILLOW_WORKERS", "1")],
        "1\nonce\ncancelled\ntrue\n",
    );
}

#[test]
fn rsm_99_held_task_result_adapter_observes_cancellation() {
    assert_async_output_with_test_sync(
        r#"
fn waiting(ready: &mut Channel<i64>) -> i64 {
    defer println("cleanup");
    ready.send(1); ready.send(test_current_task());
    let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv();
    return 7;
}
fn main() {
    let ready = Channel<i64>::with_capacity(2);
    let task = spawn (|| { let mut local_channel0 = ready; waiting(&mut local_channel0) })();
    let result = task;
    println(ready.recv());
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    task.cancel();
    match result.join_result() {
        Ok(value) => println(value),
        Err(_) => println("cancelled")
    }
}
"#,
        &[("WILLOW_WORKERS", "1")],
        "1\ncleanup\ncancelled\n",
    );
}

#[test]
fn rsm_100_many_handshaken_cancellations_finish_without_stale_waiters() {
    assert_async_output_with_test_sync(
        r#"
fn waiting(ready: &mut Channel<i64>, tag: i64) {
    defer println(tag);
    ready.send(tag); ready.send(test_current_task());
    let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv();
}
fn cancel_one(tag: i64) {
    let ready = Channel<i64>::with_capacity(2);
    let task = (match ready { captured_argument0 => match tag { captured_argument1 => spawn (|| { let mut local_channel0=captured_argument0; waiting(&mut local_channel0, captured_argument1) })() } });
    let observed = ready.recv();
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    task.cancel();
    match task.join_result() {
        Ok(_) => println(-1),
        Err(_) => println(observed + 100)
    }
}
fn main() {
    let mut i = 0;
    while i < 8 {
        cancel_one(i);
        i = i + 1;
    }
}
"#,
        &[("WILLOW_WORKERS", "4"), ("WILLOW_TASK_BUDGET", "1")],
        "0\n100\n1\n101\n2\n102\n3\n103\n4\n104\n5\n105\n6\n106\n7\n107\n",
    );
}

#[test]
fn rsm_101_cancelled_string_defer_survives_gc_stress() {
    assert_async_output_with_test_sync(
        r#"
fn waiting(ready: &mut Channel<i64>) {
    let payload = "cancelled" + "-string";
    defer println(payload);
    ready.send(1); ready.send(test_current_task());
    let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv();
}
fn main() {
    let ready = Channel<i64>::with_capacity(2);
    let task = spawn (|| { let mut local_channel0 = ready; waiting(&mut local_channel0) })();
    println(ready.recv());
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    let noise = "force" + "-collection";
    println(noise);
    task.cancel();
    match task.join_result() {
        Ok(_) => println("completed"),
        Err(_) => println("cancelled")
    }
}
"#,
        &[
            ("WILLOW_WORKERS", "4"),
            ("WILLOW_GC_STRESS", "all"),
            ("WILLOW_TASK_BUDGET", "1"),
        ],
        "1\nforce-collection\ncancelled-string\ncancelled\n",
    );
}

#[test]
fn rsm_102_cancelled_array_defer_survives_gc_stress() {
    assert_async_output_with_test_sync(
        r#"
import std::collections::Array;
fn show(values: Array<String>) { println(values.to_string()); }
fn waiting(ready: &mut Channel<i64>) {
    let values: Array<String> = ["left" + "-value", "right" + "-value"];
    defer show(values);
    ready.send(1); ready.send(test_current_task());
    let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv();
}
fn main() {
    let ready = Channel<i64>::with_capacity(2);
    let task = spawn (|| { let mut local_channel0 = ready; waiting(&mut local_channel0) })();
    println(ready.recv());
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    task.cancel();
    match task.join_result() {
        Ok(_) => println("completed"),
        Err(_) => println("cancelled")
    }
}
"#,
        &[("WILLOW_GC_STRESS", "alloc"), ("WILLOW_TASK_BUDGET", "1")],
        "1\n[\"left-value\", \"right-value\"]\ncancelled\n",
    );
}

#[test]
fn rsm_103_cancelled_map_defer_survives_gc_stress() {
    assert_async_output_with_test_sync(
        r#"
import std::collections::Map;
fn show(values: Map<String, String>) {
    match values.get("key") {
        Some(value) => println(value),
        None => println("missing")
    }
}
fn waiting(ready: &mut Channel<i64>) {
    let mut values: Map<String, String> = Map::new();
    values.insert("key", "map" + "-value");
    defer show(values);
    ready.send(1); ready.send(test_current_task());
    let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv();
}
fn main() {
    let ready = Channel<i64>::with_capacity(2);
    let task = spawn (|| { let mut local_channel0 = ready; waiting(&mut local_channel0) })();
    println(ready.recv());
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    task.cancel();
    match task.join_result() {
        Ok(_) => println("completed"),
        Err(_) => println("cancelled")
    }
}
"#,
        &[("WILLOW_GC_STRESS", "alloc"), ("WILLOW_TASK_BUDGET", "1")],
        "1\nmap-value\ncancelled\n",
    );
}

#[test]
fn rsm_104_cancelled_interface_receiver_survives_gc_stress() {
    assert_async_output_with_test_sync(
        r#"
interface Cleanup extends Send { fn run(self); }
class CleanupImpl implements Cleanup {
    pub text: String;
    pub fn run(self) { println(self.text); }
}
fn waiting(ready: &mut Channel<i64>) {
    let cleanup: Cleanup = new CleanupImpl("interface" + "-cleanup");
    defer cleanup.run();
    ready.send(1); ready.send(test_current_task());
    let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv();
}
fn main() {
    let ready = Channel<i64>::with_capacity(2);
    let task = spawn (|| { let mut local_channel0 = ready; waiting(&mut local_channel0) })();
    println(ready.recv());
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    task.cancel();
    match task.join_result() {
        Ok(_) => println("completed"),
        Err(_) => println("cancelled")
    }
}
"#,
        &[("WILLOW_GC_STRESS", "alloc"), ("WILLOW_TASK_BUDGET", "1")],
        "1\ninterface-cleanup\ncancelled\n",
    );
}

#[test]
fn rsm_105_successful_task_publishes_result_after_cleanup() {
    assert_async_output(
        r#"
fn work() -> String {
    defer println("cleanup");
    yield();
    return "result" + "-value";
}
fn main() {
    match (spawn work()).join_result() {
        Ok(value) => println(value),
        Err(_) => println("cancelled")
    }
}
"#,
        &[("WILLOW_GC_STRESS", "alloc"), ("WILLOW_TASK_BUDGET", "1")],
        "cleanup\nresult-value\n",
    );
}

#[test]
fn rsm_106_task_result_adapter_can_outlive_task_completion() {
    assert_async_output(
        r#"
fn work(done: &mut Channel<i64>) -> String {
    let value = "held" + "-result";
    done.send(1);
    return value;
}
fn main() {
    let done = Channel<i64>::with_capacity(1);
    let task = spawn (|| { let mut local_channel0 = done; work(&mut local_channel0) })();
    let result = task;
    println(done.recv());
    task.join();
    let noise = "g" + "c";
    println(noise);
    match result.join_result() {
        Ok(value) => println(value),
        Err(_) => println("cancelled")
    }
}
"#,
        &[("WILLOW_GC_STRESS", "alloc"), ("WILLOW_TASK_BUDGET", "1")],
        "1\ngc\nheld-result\n",
    );
}

#[test]
fn rsm_107_repeated_task_result_awaits_preserve_gc_value() {
    assert_async_output(
        r#"
fn work() -> String {
    yield();
    return "repeat" + "-value";
}
fn main() {
    let task = spawn work();
    match task.join_result() {
        Ok(value) => println(value),
        Err(_) => println("cancelled")
    }
    let noise = "g" + "c";
    println(noise);
    match task.join_result() {
        Ok(value) => println(value),
        Err(_) => println("cancelled")
    }
}
"#,
        &[("WILLOW_GC_STRESS", "alloc"), ("WILLOW_TASK_BUDGET", "1")],
        "repeat-value\ngc\nrepeat-value\n",
    );
}

#[test]
fn rsm_108_select_accepts_a_held_cancel_aware_adapter() {
    assert_async_output_with_test_sync(
        r#"
fn waiting(ready: &mut Channel<i64>) -> i64 {
    ready.send(1); ready.send(test_current_task());
    let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv();
    return 7;
}
fn main() {
    let ready = Channel<i64>::with_capacity(2);
    let task = spawn (|| { let mut local_channel0 = ready; waiting(&mut local_channel0) })();
    let result = task;
    println(ready.recv());
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    task.cancel();
    select {
        let value = result.join_result() => {
            match value {
                Ok(number) => println(number),
                Err(_) => println("cancelled")
            }
        }
        sleep(60000) => { println("timeout"); }
    }
}
"#,
        &[("WILLOW_WORKERS", "4")],
        "1\ncancelled\n",
    );
}

#[test]
fn rsm_109_thousands_of_completed_loop_defers_do_not_accumulate() {
    assert_async_output(
        r#"
fn cleanup() {}
fn main() {
    let mut i = 0;
    while i < 5000 {
        defer cleanup();
        if i % 127 == 0 { yield(); }
        i = i + 1;
    }
    println(i);
}
"#,
        &[
            ("WILLOW_TASK_BUDGET", "1"),
            ("WILLOW_GC_STRESS", "scheduler"),
        ],
        "5000\n",
    );
}

#[test]
fn rsm_110_handshaken_cancel_cleanup_works_in_release_mode() {
    let (out, ok) = compile_and_run_with_test_sync_release(
        r#"
fn waiting(ready: &mut Channel<i64>) {
    defer println("release-cleanup");
    ready.send(1); ready.send(test_current_task());
    let hold_until_cancel = Channel<i64>::new(); hold_until_cancel.recv();
}
fn main() {
    let ready = Channel<i64>::with_capacity(2);
    let task = spawn (|| { let mut local_channel0 = ready; waiting(&mut local_channel0) })();
    println(ready.recv());
    let pending = ready.recv();
    while !test_task_parked(pending) { yield(); }
    task.cancel();
    match task.join_result() {
        Ok(_) => println("completed"),
        Err(_) => println("cancelled")
    }
}
"#,
        &[],
    );
    assert!(ok, "release cancellation fixture failed: {out}");
    assert_eq!(out, "1\nrelease-cleanup\ncancelled\n");
}
