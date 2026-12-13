#![allow(
    clippy::unwrap_used,
    reason = "Focused compiler/runtime regression fixtures"
)]
#[allow(dead_code, reason = "Reuse the integration process harness")]
#[path = "integration/support.rs"]
mod support;

fn runs(source: &str, expected: &str) {
    let source = format!("import std::collections::Array; {source}");
    for workers in ["1", "4"] {
        let (out, ok, timed_out) = support::compile_and_run_with_env_timeout(
            &source,
            &[("WILLOW_WORKERS", workers)],
            std::time::Duration::from_secs(30),
        );
        assert!(ok && !timed_out, "workers={workers}: {out}");
        assert_eq!(out, expected, "workers={workers}");
    }
}

const CHILD: &str = r#"
fn child(xs:Array<i64>, ready:Channel<i64>, gate:Channel<i64>, done:Channel<i64>) {
    let n=xs.len();defer { done.send(n); }
    ready.send(1); gate.recv();let after=xs.len();
}
"#;

#[test]
fn shared_array_cleanup_early_return_break_continue_and_scope_exit() {
    runs(
        &format!(
            r#"{CHILD}
fn early(xs:Array<i64>, ready:Channel<i64>, gate:Channel<i64>, done:Channel<i64>) {{
    let t=spawn child(xs,ready,gate,done); ready.recv(); return;
}}
fn main() {{
    let ready=Channel<i64>::new();let gate=Channel<i64>::new();let done=Channel<i64>::new();
    let xs=[1,2,3];early(xs,ready,gate,done);println(done.recv());
    if true {{ let t=spawn child(xs,ready,gate,done);ready.recv(); }}
    println(done.recv());xs.push(4);
    for i in 0..2 {{let ys=[i];let t=spawn child(ys,ready,gate,done);ready.recv();continue;}}
    println(done.recv());println(done.recv());
    while true {{let ys=[1,2];let t=spawn child(ys,ready,gate,done);ready.recv();break;}}
    println(done.recv());
}}
"#
        ),
        "3\n3\n1\n1\n2\n",
    );
}

#[test]
fn shared_array_cleanup_parent_panic_preserves_message() {
    runs(
        &format!(
            r#"{CHILD}
fn main() {{
    let ready=Channel<i64>::new();let gate=Channel<i64>::new();let done=Channel<i64>::new();
    let xs=[1,2,3];
    if true {{
        defer match recover() {{Some(info)=>println(info.message),None=>{{}}}}
        let a=spawn child(xs,ready,gate,done);ready.recv();
        let b=spawn child(xs,ready,gate,done);ready.recv();panic("owner");
    }}
    println(done.recv());println(done.recv());xs.push(4);println(xs.len());
}}
"#
        ),
        "owner\n3\n3\n4\n",
    );
}

#[test]
fn shared_array_cleanup_parent_cancellation_drains_children() {
    runs(
        &format!(
            r#"{CHILD}
fn parent(xs:Array<i64>,ready:Channel<i64>,gate:Channel<i64>,done:Channel<i64>) {{
    let a=spawn child(xs,ready,gate,done);gate.recv();
}}
fn main() {{
    let ready=Channel<i64>::new();let gate=Channel<i64>::new();let done=Channel<i64>::new();let xs=[1,2,3];
    let p=spawn parent(xs,ready,gate,done);ready.recv();p.cancel();
    println(match p.join_result() {{Ok(_)=>0,Err(Cancelled)=>1}});
    println(done.recv());xs.push(4);println(xs.len());
}}
"#
        ),
        "1\n3\n4\n",
    );
}

#[test]
fn shared_array_cleanup_preserves_joined_child_panic_and_gc_roots() {
    runs(
        r#"
fn child(xs:Array<String>)->i64 { gc_collect();panic(xs[0]);return 0; }
fn main(){let xs=["child" + " panic"];if true{
    defer match recover(){Some(info)=>println(info.message),None=>{}}
    let a=spawn child(xs);let b=spawn child(xs);gc_minor_collect();a.join();b.join();
}println(xs.len());}
"#,
        "child panic\n1\n",
    );
}

#[test]
fn shared_array_cleanup_code_scales_with_tasks_and_exits() {
    for count in [1, 8, 32] {
        let mut source="import std::collections::Array;fn read(xs:Array<i64>)->i64{return xs.len();}fn report(xs:Array<i64>,n:i64){".to_owned();
        for i in 0..count {
            source.push_str(&format!("let t{i}=spawn read(xs);"));
        }
        for i in 0..count {
            source.push_str(&format!("if n=={i}{{return;}}"));
        }
        source.push_str("}fn main(){report([1],0);}");
        let symbols = support::compile_and_collect_relocations_by_section(&source, &[], false);
        let finishes = symbols
            .iter()
            .filter(|(section, name)| {
                section == "text" && name.trim_start_matches('_') == "willow_shared_array_finish"
            })
            .count();
        assert_eq!(
            finishes,
            3 * count,
            "native and task entry variants must share cleanup across exits"
        );
        println!("shared readers={count} early_exits={count} cleanup_calls={finishes}");
    }
}

#[test]
fn shared_array_cleanup_later_argument_panic_and_cpu_reader() {
    runs(
        &format!(
            r#"{CHILD}
fn fail()->i64{{panic("argument");return 0;}}
fn later(xs:Array<i64>,n:i64)->i64{{return xs.len()+n;}}
fn spin(xs:Array<i64>,ready:Channel<i64>,done:Channel<i64>){{
    let n=xs.len();defer {{done.send(n);}}ready.send(1);
    while true{{let observed=xs.len();}}
}}
fn main(){{
    let ready=Channel<i64>::new();let gate=Channel<i64>::new();let done=Channel<i64>::new();let xs=[1,2];
    if true{{defer match recover(){{Some(info)=>println(info.message),None=>{{}}}}
        let a=spawn child(xs,ready,gate,done);ready.recv();let b=spawn later(xs,fail());b.join();
    }}println(done.recv());
    if true{{let a=spawn spin(xs,ready,done);ready.recv();}}println(done.recv());
    xs.push(3);println(xs.len());
}}
"#
        ),
        "argument\n2\n2\n3\n",
    );
}

#[test]
fn shared_array_cleanup_lambda_parameter_and_underscore_binding() {
    runs(
        &format!(
            r#"{CHILD}
fn main(){{
    let ready=Channel<i64>::new();let gate=Channel<i64>::new();let done=Channel<i64>::new();
    let run=|xs:Array<i64>|{{let _=spawn child(xs,ready,gate,done);ready.recv();}};
    run([1,2]);println(done.recv());
}}
"#
        ),
        "2\n",
    );
}

#[test]
fn shared_array_cleanup_match_and_select_arms() {
    runs(
        &format!(
            r#"{CHILD}
fn seed()->i64{{return 4;}}
fn main(){{
    let ready=Channel<i64>::new();let gate=Channel<i64>::new();let done=Channel<i64>::new();
    match 1{{1=>{{let xs=[1];let t=spawn child(xs,ready,gate,done);ready.recv();}} _=>{{}}}}
    println(done.recv());
    ready.send(2);
    select{{let n=ready.recv()=>{{let xs=[n,n];let t=spawn child(xs,ready,gate,done);ready.recv();}}}}
    println(done.recv());
    let seed_task=spawn seed();
    select{{let n=seed_task.join()=>{{let xs=[n,n,n];let t=spawn child(xs,ready,gate,done);ready.recv();}}}}
    println(done.recv());
}}
"#
        ),
        "1\n2\n3\n",
    );
}

#[test]
fn shared_array_cleanup_captures_original_rebound_handle() {
    runs(
        &format!(
            r#"{CHILD}
fn empty(){{}}
fn main(){{
    let ready=Channel<i64>::new();let gate=Channel<i64>::new();let done=Channel<i64>::new();let xs=[1,2];
    if true{{let mut task=spawn child(xs,ready,gate,done);ready.recv();task=spawn empty();task.join();}}
    println(done.recv());xs.push(3);println(xs.len());
}}
"#
        ),
        "2\n3\n",
    );
}
