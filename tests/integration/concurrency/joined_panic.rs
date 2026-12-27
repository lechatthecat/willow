use super::*;

#[test]
fn joined_panic_source_order_and_repeated_recovery() {
    let source = r#"
fn first(gate: &mut Channel<i64>) -> i64 { gate.recv(); panic("first"); }
fn second(gate: &mut Channel<i64>) -> i64 { gate.send(1); panic("second"); }
fn main() {
    let gate = Channel<i64>::with_capacity(1);
    let a = spawn (|| { let mut local_channel0 = gate; first(&mut local_channel0) })();
    let b = spawn (|| { let mut local_channel0 = gate; second(&mut local_channel0) })();
    if true {
        defer match recover() { Some(info) => println(info.message), None => {} }
        println(a.join());
        println(b.join());
    }
    if true {
        defer match recover() { Some(info) => println(info.message), None => {} }
        println(b.join());
    }
    if true {
        defer match recover() { Some(info) => println(info.message), None => {} }
        println(a.join());
    }
    println("after");
}
"#;
    for workers in ["1", "4"] {
        let (out, ok) = compile_and_run_with_env(source, &[("WILLOW_WORKERS", workers)]);
        assert!(ok, "workers={workers}: {out}");
        assert_eq!(out, "first\nsecond\nfirst\nafter\n");
    }
}

#[test]
fn joined_panic_faults_and_join_result() {
    for body in [
        "panic(\"explicit\");",
        "let x = [1]; return x[9];",
        "return 9223372036854775807 + n;",
        "return 1 / n;",
    ] {
        for join in ["join", "join_result"] {
            let source = format!(
                r#"
fn work(n:i64)->i64 {{ {body} }}
fn main() {{
    let t = spawn work({argument});
    if true {{
        defer match recover() {{ Some(info) => {{
            println(info.message != "");
            println(info.file != "");
            println(info.line > 0);
        }}, None => {{}} }}
        t.{join}();
        println("unreachable");
    }}
    println("after");
}}
"#,
                argument = if body.contains("922337") { 1 } else { 0 }
            );
            let (out, ok) = compile_and_run(&source);
            assert!(ok, "{body} {join}: {out}");
            assert_eq!(out, "true\ntrue\ntrue\nafter\n", "{body} {join}");
        }
    }
}

#[test]
fn joined_panic_nested_and_release() {
    let source = r#"
fn leaf()->String { panic("leaf"); }
fn parent()->String { let t=spawn leaf(); return t.join(); }
fn main() {
    if true {
        defer match recover() { Some(info)=>println(info.message), None=>{} }
        let t=spawn parent();
        println(t.join());
    }
    println("after");
}
"#;
    let (out, ok) = compile_and_run_release(source);
    assert!(ok, "{out}");
    assert_eq!(out, "leaf\nafter\n");
}

#[test]
fn joined_panic_unhandled_first_join_wins() {
    let (out, ok) = compile_and_run_check_exit(
        r#"
fn work(text:String)->i64 { panic(text); }
fn main() {
    let a=spawn work("first");
    let b=spawn work("second");
    println(a.join());
    println(b.join());
}
"#,
    );
    assert!(!ok, "{out}");
    assert!(out.contains("runtime panic: first"), "{out}");
    assert!(!out.contains("runtime panic: second"), "{out}");
}

#[test]
fn joined_panic_later_task_finishes_first_and_survives_gc() {
    let source = r#"
fn first(gate:&mut Channel<i64>)->i64 { gate.recv(); panic("first"); }
fn second(ready:&mut Channel<i64>)->i64 { ready.send(test_current_task()); panic("second"); }
fn main() {
    let gate=Channel<i64>::with_capacity(1);
    let ready=Channel<i64>::with_capacity(1);
    let a=spawn (|| { let mut local_channel0 = gate; first(&mut local_channel0) })();
    let b=spawn (|| { let mut local_channel0 = ready; second(&mut local_channel0) })();
    let id=ready.recv();
    while !test_task_finished(id) { yield(); }
    for i in 0..32 { let noise="allocation-"+i.to_string(); }
    gate.send(1);
    if true {
        defer match recover() { Some(info)=>println(info.message), None=>{} }
        println(a.join()); println(b.join());
    }
    if true {
        defer match recover() { Some(info)=>println(info.message), None=>{} }
        println(b.join());
    }
}
"#;
    for workers in ["1", "4"] {
        let (out, ok) = compile_and_run_with_test_sync(
            source,
            &[("WILLOW_WORKERS", workers), ("WILLOW_GC_STRESS", "alloc")],
        );
        assert!(ok, "workers={workers}: {out}");
        assert_eq!(out, "first\nsecond\n");
    }
}

#[test]
fn joined_panic_local_task_and_cancelled_result() {
    let source = r#"
fn fail()->i64 { panic("local"); }
fn wait(gate:&mut Channel<i64>)->i64 { gate.recv(); return 1; }
fn main() {
    local {
        if true {
            defer match recover() { Some(info)=>println(info.message), None=>{} }
            let t=spawn fail(); println(t.join());
        }
    }
    let gate=Channel<i64>::new();
    let t=spawn (|| { let mut local_channel0 = gate; wait(&mut local_channel0) })(); t.cancel();
    match t.join_result() { Ok(v)=>println(v), Err(_)=>println("cancelled") }
}
"#;
    let (out, ok) = compile_and_run(source);
    assert!(ok, "{out}");
    assert_eq!(out, "local\ncancelled\n");
}

#[test]
fn joined_panic_does_not_wait_for_later_divergence() {
    let source = r#"
fn first(x:i64)->i64 { return 1/x; }
fn later()->i64 { while true {} return 1; }
fn main() {
    if true {
        defer match recover() { Some(info)=>println("first failed"), None=>{} }
        let a=spawn first(0); let b=spawn later();
        println(a.join()); println(b.join());
    }
    println("after");
}
"#;
    for workers in ["1", "4"] {
        let (out, ok, timed_out) = compile_and_run_with_env_timeout(
            source,
            &[("WILLOW_WORKERS", workers)],
            std::time::Duration::from_secs(30),
        );
        assert!(!timed_out, "later divergence delayed earlier panic: {out}");
        assert!(ok, "{out}");
        assert_eq!(out, "first failed\nafter\n");
    }
}

#[test]
fn joined_panic_select_result_raises_before_arm_body() {
    let (out, ok) = compile_and_run(
        r#"
fn fail()->i64 { panic("selected"); }
fn main() {
    if true {
        defer match recover() { Some(info)=>println(info.message), None=>{} }
        let t=spawn fail();
        select { let result=t.join_result()=>{println("unreachable");} }
    }
    println("after");
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "selected\nafter\n");
}

#[test]
fn joined_panic_cancellation_cleanup_is_observed_at_join() {
    let source = r#"
fn work(ready:&mut Channel<i64>, gate:&mut Channel<i64>)->i64 {
    defer panic("cleanup");
    ready.send(test_current_task());
    gate.recv();
    return 1;
}
fn main() {
    let ready=Channel<i64>::new(); let gate=Channel<i64>::new();
    let t=spawn (|| { let mut local_channel0 = ready; let mut local_channel1 = gate; work(&mut local_channel0, &mut local_channel1) })();
    let id=ready.recv();
    while !test_task_parked(id) { yield(); }
    t.cancel();
    if true {
        defer match recover() { Some(info)=>println(info.message), None=>{} }
        t.join_result(); println("unreachable");
    }
    println("after");
}
"#;
    for workers in ["1", "4"] {
        let (out, ok) = compile_and_run_with_test_sync(source, &[("WILLOW_WORKERS", workers)]);
        assert!(ok, "workers={workers}: {out}");
        assert_eq!(out, "cleanup\nafter\n");
    }
}

#[test]
fn joined_panic_scope_completion_preserves_handle_failure() {
    let (out, ok) = compile_and_run(
        r#"
fn fail()->i64 { panic("scoped"); }
fn main() {
    let scope=TaskScope::new();
    let task=scope.add(spawn fail());
    scope.finish().join();
    println("finished");
    if true {
        defer match recover() { Some(info)=>println(info.message), None=>{} }
        println(task.join());
    }
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(out, "finished\nscoped\n");
}
